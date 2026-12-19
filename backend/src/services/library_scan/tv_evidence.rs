//! Provider-independent evidence. Search rank and result position have no weight.
use super::{
    LibraryScanService as Scan,
    numbering::{Conflict, Number},
};
use regex::Regex;
use std::{
    collections::{HashMap, HashSet},
    path::Path,
    sync::LazyLock,
};

#[derive(Default, Clone, Debug)]
pub struct Identity {
    pub name: String,
    pub year: Option<i32>,
    pub aliases: Vec<String>,
    pub ids: HashMap<String, String>,
}

#[derive(Default, Clone, Debug)]
pub struct Evidence {
    pub series: Identity,
    pub numbers: Vec<Number>,
    pub title: String,
    pub conflict: bool,
}

fn acronym(short: &str, long: &str) -> bool {
    let compact = short.replace(' ', "");
    compact.len() >= 2
        && long.split_whitespace().count() > 1
        && compact
            == long
                .split_whitespace()
                .filter_map(|s| s.chars().next())
                .collect::<String>()
}

fn series(raw: &str) -> (String, Option<i32>) {
    let name = Scan::normalize_show_title(raw.trim_matches([' ', '.', '-', '_', '(', ')']));
    let forms = Scan::show_title_forms(&name);
    (
        forms.last().cloned().unwrap_or_default(),
        if forms.len() > 1 {
            name.split_whitespace()
                .last()
                .and_then(|year| year.parse().ok())
        } else {
            None
        },
    )
}

pub fn parse(path: &str) -> Evidence {
    static ID: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)[\[{](tvmaze|tvdb|imdb|tmdb)[ :=-]+(tt[0-9]+|[0-9]+)[\]}]").unwrap()
    });
    static MARK: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)(?:^|[ ._-])(?:s([0-9]{1,2})e|([0-9]{1,2})x)([0-9]{1,3})").unwrap()
    });
    static NEXT: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)^(?:(-)(?:s([0-9]{1,2})e|([0-9]{1,2})x|e)?|e)([0-9]{1,3})").unwrap()
    });
    static DATE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"\b([0-9]{4}[-.][0-9][0-9][-.][0-9][0-9])\b").unwrap());
    static BARE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)^(?:(.*?)\s+-\s+)?(?:episode|ep|e)?\s*([0-9]{1,3})(?:[ ._-]|$)").unwrap()
    });
    let mut out = Evidence::default();
    let path = Path::new(path);
    let stem = path
        .file_stem()
        .and_then(|p| p.to_str())
        .unwrap_or_default();
    let parent = path.parent().unwrap_or(Path::new(""));
    let folder_season = parent
        .file_name()
        .and_then(|p| p.to_str())
        .and_then(Scan::season_folder_number);
    let folder = if folder_season.is_some() {
        parent.parent()
    } else {
        Some(parent)
    }
    .and_then(Path::file_name)
    .and_then(|p| p.to_str())
    .unwrap_or_default();
    for c in ID.captures_iter(folder).chain(ID.captures_iter(stem)) {
        let value = c[2].to_lowercase();
        if out
            .series
            .ids
            .insert(c[1].to_lowercase(), value.clone())
            .is_some_and(|old| old != value)
        {
            out.conflict = true;
        }
    }
    let stem = ID.replace_all(stem, "");
    let (prefix, tail) = if let Some(c) = MARK.captures(&stem) {
        let season = c.get(1).or(c.get(2)).unwrap().as_str().parse().unwrap();
        let first = c[3].parse().unwrap();
        let m = c.get(0).unwrap();
        let mut tail = &stem[m.end()..];
        out.conflict |= folder_season.is_some_and(|s| s != season) || first == 0;
        out.numbers.push(Number::Season(season, first));
        let mut previous = first;
        while let Some(next) = NEXT.captures(tail) {
            let end_season = next
                .get(2)
                .or(next.get(3))
                .map_or(season, |n| n.as_str().parse().unwrap());
            let last: i32 = next[4].parse().unwrap();
            if season != end_season || last <= previous {
                out.conflict = true;
                break;
            }
            // E01E03 lists two episodes. E01-03 denotes the inclusive range.
            let start = if next.get(1).is_some() {
                previous + 1
            } else {
                last
            };
            out.numbers
                .extend((start..=last).map(|e| Number::Season(season, e)));
            previous = last;
            tail = &tail[next[0].len()..];
        }
        out.conflict |= tail.starts_with(|c: char| c.is_ascii_digit()) || MARK.is_match(tail);
        (&stem[..m.start()], tail)
    } else if let Some(m) = DATE.find(&stem) {
        if let Ok(date) = m.as_str().replace('.', "-").parse() {
            out.numbers.push(Number::Date(date));
        }
        (&stem[..m.start()], &stem[m.end()..])
    } else if let Some(c) = BARE.captures(&stem) {
        let n = c[2].parse().unwrap();
        out.numbers
            .push(folder_season.map_or(Number::Absolute(n), |s| Number::Season(s, n)));
        (
            c.get(1).map_or("", |m| m.as_str()),
            &stem[c.get(0).unwrap().end()..],
        )
    } else {
        return out;
    };
    let (mut name, mut year) = series(prefix);
    let folder_raw = folder;
    let (folder, fy) = series(&ID.replace_all(folder, ""));
    if name.is_empty() || acronym(&name, &folder) || name == folder {
        out.conflict |= year.is_some() && fy.is_some() && year != fy;
        year = year.or(fy);
        name = folder;
    } else if ID.is_match(folder_raw) {
        // A tagged folder naming another series cannot override an explicit file title.
        out.conflict = true;
    }
    out.series.name = name;
    out.series.year = year;
    out.title = Scan::normalize_show_title(tail);
    out
}

#[derive(Debug, PartialEq, Eq, PartialOrd, Ord, Clone, Copy)]
pub struct Score {
    pub exact_year: bool,
    pub exact_name: bool,
    pub titles: usize,
}

pub fn identity_match(file: &Identity, candidate: &Identity) -> Option<bool> {
    if file.year.zip(candidate.year).is_some_and(|(a, b)| a != b)
        || file
            .ids
            .iter()
            .any(|(k, v)| candidate.ids.get(k) != Some(v))
    {
        return None;
    }
    let exact = std::iter::once(&candidate.name)
        .chain(&candidate.aliases)
        .any(|n| series(n).0 == file.name && !file.name.is_empty());
    (exact
        || !file.ids.is_empty()
        || acronym(&file.name, &Scan::normalize_show_title(&candidate.name)))
    .then_some(exact)
}

/// Consume the same ordered mapping results as preview. Never award points for
/// provider result position, repeated titles, or missing episodes.
pub fn score(
    files: &[Evidence],
    candidate: &Identity,
    mapping: &[Result<Vec<u32>, Conflict>],
    titles: &HashMap<u32, String>,
) -> Option<Score> {
    let mut matched = HashSet::new();
    let mut score = Score {
        exact_year: false,
        exact_name: true,
        titles: 0,
    };
    if files.len() != mapping.len() {
        return None;
    }
    for (file, result) in files.iter().zip(mapping) {
        if file.conflict {
            return None;
        }
        score.exact_name &= identity_match(&file.series, candidate)?;
        score.exact_year |= file.series.year.is_some() && file.series.year == candidate.year;
        let id = *result.as_ref().ok()?.first()?;
        if !file.title.is_empty()
            && titles
                .get(&id)
                .is_some_and(|t| Scan::normalize_show_title(t) == file.title)
        {
            matched.insert(id);
        }
    }
    score.titles = matched.len();
    (!files.is_empty()
        && (score.exact_name || score.titles > 0 || files.iter().all(|f| !f.series.ids.is_empty())))
    .then_some(score)
}

pub fn unique_best<T>(mut ranked: Vec<(Score, T)>) -> Option<T> {
    ranked.sort_by_key(|(score, _)| *score);
    let (best, item) = ranked.pop()?;
    ranked
        .last()
        .is_none_or(|(s, _)| *s != best)
        .then_some(item)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn folders_years_aliases_and_conflicts() {
        let v = parse("V (2009)/Season 1/V.S01E01.mkv");
        assert_eq!((v.series.name.as_str(), v.series.year), ("v", Some(2009)));
        assert_eq!(
            parse("Deep Space Nine/Season 2/DSN.S02E03.mkv").series.name,
            "deep space nine"
        );
        assert_eq!(
            parse("Other (2020)/Season 2/Crisis.S02E03.mkv").series.year,
            None
        );
        assert!(parse("Crisis [tvmaze-1]/Season 2/Crisis [tvmaze-2] S02E03.mkv").conflict);
        assert!(parse("Crisis/Season 2/S01E03.mkv").conflict);
        assert!(parse("Crisis.mkv").numbers.is_empty());
        assert_eq!(
            identity_match(
                &v.series,
                &Identity {
                    name: "V".into(),
                    year: Some(1984),
                    ..Default::default()
                }
            ),
            None
        );
        let tagged = parse("V (2009) [tvmaze-1]/Season 1/E01.mkv");
        let mut candidate = Identity {
            name: "V".into(),
            year: Some(2009),
            ..Default::default()
        };
        assert_eq!(identity_match(&tagged.series, &candidate), None);
        candidate.ids.insert("tvmaze".into(), "2".into());
        assert_eq!(identity_match(&tagged.series, &candidate), None);
        candidate.ids.insert("tvmaze".into(), "1".into());
        assert_eq!(identity_match(&tagged.series, &candidate), Some(true));
        let alias = Identity {
            name: "Visitors".into(),
            aliases: vec!["V".into()],
            year: Some(2009),
            ..Default::default()
        };
        assert_eq!(identity_match(&v.series, &alias), Some(true));
        assert_eq!(
            parse("Crisis.S01E01E03E04.mkv").numbers,
            [
                Number::Season(1, 1),
                Number::Season(1, 3),
                Number::Season(1, 4)
            ]
        );
        assert_eq!(parse("Crisis.S01E01-03.mkv").numbers.len(), 3);
        assert!(parse("Crisis.S01E13-S02E01.mkv").conflict);
        assert_eq!(
            parse("Crisis.2014.04.05.mkv").numbers,
            [Number::Date("2014-04-05".parse().unwrap())]
        );
        assert_eq!(parse("Crisis - 014.mkv").numbers, [Number::Absolute(14)]);
        assert!(parse("Other [tvmaze-5]/Season 1/Crisis.S01E01.mkv").conflict);
        for tag in ["S01E04E05", "S01E04-05", "S01E04-E05", "1x04-1x05"] {
            assert_eq!(
                parse(&format!("Show.{tag}.mkv")).numbers,
                [Number::Season(1, 4), Number::Season(1, 5)]
            );
        }
    }
    #[test]
    fn ties_and_title_evidence_ignore_result_order() {
        let file = parse("Crisis.S01E13.World's.Best.Dad.mkv");
        let mut c = super::super::numbering::Catalogue::default();
        c.insert(13, (1, 13), None, None, None);
        let candidate = Identity {
            name: "Crisis".into(),
            ..Default::default()
        };
        let evaluate = |title: &str| {
            score(
                std::slice::from_ref(&file),
                &candidate,
                &c.preview(std::slice::from_ref(&file.numbers), None, None),
                &HashMap::from([(13, title.to_owned())]),
            )
            .unwrap()
        };
        let win = evaluate("World’s Best Dad");
        let other = evaluate("Different");
        for (a, b) in [(1, 2), (2, 1)] {
            assert_eq!(unique_best(vec![(win, a), (win, b)]), None);
            assert_eq!(unique_best(vec![(other, b), (win, a)]), Some(a));
        }
    }
}
