use super::{
    LibraryScanService,
    numbering::{Catalogue, Number},
    tv_evidence::{self, Identity},
};
use crate::services::metadata::providers::TvShowSearchResult;
use std::collections::{HashMap, HashSet};

#[derive(Clone, Copy)]
pub(super) struct Target {
    pub season: i32,
    pub episode: i32,
    pub provider_id: Option<u32>,
}

pub(super) enum Choice {
    Validated(Box<TvShowSearchResult>, HashMap<Number, Target>),
    Review(String),
    Missing,
    MissingEpisode,
    LowConfidence,
    Synced,
}

impl LibraryScanService {
    pub(super) async fn select_tv_group(&self, paths: &[&str]) -> anyhow::Result<Choice> {
        let files: Vec<_> = paths.iter().map(|path| tv_evidence::parse(path)).collect();
        let Some(first) = files.first() else {
            return Ok(Choice::Missing);
        };
        if files
            .iter()
            .any(|f| f.conflict || matches!(f.numbers.first(), Some(Number::Absolute(_))))
        {
            return Ok(Choice::Review(
                "Conflicting series or season evidence, or absolute numbering without an order map.".into()
            ));
        }
        if files.iter().any(|f| f.numbers.len() > 1) {
            return Ok(Choice::Review(
                "Review all episodes in this file together before linking.".into(),
            ));
        }
        if first.series.name.is_empty() || files.iter().any(|f| f.numbers.is_empty()) {
            return Ok(Choice::Missing);
        }
        let mut constraints = HashMap::new();
        for (key, value) in files.iter().flat_map(|file| &file.series.ids) {
            if constraints
                .insert(key, value)
                .is_some_and(|old| old != value)
            {
                return Ok(Choice::Review(
                    "Files in this series name conflicting provider IDs.".into(),
                ));
            }
        }
        let requests = files
            .iter()
            .map(|file| file.numbers.clone())
            .collect::<Vec<_>>();
        let metadata = self.metadata_service().await?;
        let mut seen = HashSet::new();
        let mut ranked = Vec::new();
        let mut conflicts = Vec::new();
        let mut only_missing = true;
        for show in metadata.search_tv_shows(&first.series.name).await? {
            let mut candidate = Identity {
                name: show.name.clone(),
                year: show.year,
                ..Default::default()
            };
            candidate
                .ids
                .insert("tvmaze".into(), show.provider_id.to_string());
            if let Some(id) = show.tvdb_id {
                candidate.ids.insert("tvdb".into(), id.to_string());
            }
            if let Some(id) = &show.imdb_id {
                candidate.ids.insert("imdb".into(), id.clone());
            }
            if files
                .iter()
                .any(|f| tv_evidence::identity_match(&f.series, &candidate).is_none())
                || !seen.insert(show.provider_id)
            {
                continue;
            }
            let mut catalogue = Catalogue::default();
            let mut titles = HashMap::new();
            let mut by_id = HashMap::new();
            for episode in metadata.get_tv_show_episodes(show.provider_id).await? {
                // The importer skips unnumbered specials. A date must not bypass that rule.
                if episode.number == 0 {
                    continue;
                }
                let aired = (
                    i32::try_from(episode.season)?,
                    i32::try_from(episode.number)?,
                );
                let date = episode.air_date.and_then(|s| s.parse().ok());
                catalogue.insert(episode.id, aired, None, None, date);
                by_id.insert(
                    episode.id,
                    Target {
                        season: aired.0,
                        episode: aired.1,
                        provider_id: Some(episode.id),
                    },
                );
                titles.insert(episode.id, episode.name);
            }
            let mapping = catalogue.preview(&requests, None, None);
            if let Some(conflict) = mapping.iter().find_map(|result| result.as_ref().err()) {
                only_missing &= matches!(conflict, super::numbering::Conflict::Missing);
                let label = show
                    .year
                    .map_or_else(|| show.name.clone(), |y| format!("{} ({y})", show.name));
                conflicts.push(format!("{label} — {}", conflict.description()));
                continue;
            }
            if let Some(score) = tv_evidence::score(&files, &candidate, &mapping, &titles) {
                let coordinates = requests
                    .iter()
                    .zip(mapping.into_iter().flatten())
                    .map(|(request, ids)| (request[0].clone(), by_id[&ids[0]]))
                    .collect();
                ranked.push((score, Choice::Validated(Box::new(show), coordinates)));
            }
        }
        if ranked.is_empty() {
            if files.iter().any(|f| !f.series.ids.is_empty()) && seen.is_empty() {
                return Ok(Choice::Review(
                    "No provider result agrees with all series identifiers and years.".into(),
                ));
            }
            if conflicts.is_empty() {
                return Ok(if seen.is_empty() {
                    Choice::Missing
                } else {
                    Choice::LowConfidence
                });
            }
            if only_missing && files.len() == 1 && seen.len() == 1 {
                return Ok(Choice::MissingEpisode);
            }
            conflicts.sort();
            return Ok(Choice::Review(format!(
                "Episode numbering needs review. {}",
                conflicts.join(", ")
            )));
        }
        Ok(tv_evidence::unique_best(ranked).unwrap_or_else(|| {
            Choice::Review(format!(
                "Multiple series match {} and its episodes equally well. Check the year or provider ID.",
                first.series.name
            ))
        }))
    }
}
