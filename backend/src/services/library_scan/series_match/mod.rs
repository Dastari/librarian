//! Manual TV matching. Search never imports titles. A preview grants no write authority.
mod providers;
use super::*;
use crate::db::Database;
use crate::graphql::{
    auth::AuthExt,
    entities::{Library, Show, ShowWhereInput},
    mutations::authorized_media_file,
};
use async_graphql::{Context, InputObject, Object, Result as GqlResult, SimpleObject};
use providers::SeriesHit;

const PAGE: i64 = LibraryScanService::ENTITY_PAGE_SIZE;

#[derive(Default)]
pub struct SeriesQueries;
#[derive(SimpleObject)]
pub struct SeriesSearch {
    suggestion: String,
    hits: Vec<SeriesHit>,
    notices: Vec<String>,
}
#[derive(SimpleObject)]
pub struct SeriesPreview {
    folder: String,
    folder_revision: Option<String>,
    remembered_numbering: Option<RememberedNumbering>,
    rows: Vec<SeriesFile>,
    episodes: Vec<SeriesEpisode>,
}
#[derive(SimpleObject)]
struct RememberedNumbering {
    order: numbering::SeriesOrder,
    season_offset: i32,
    episode_offset: i32,
}
#[derive(SimpleObject)]
struct SeriesFile {
    file_id: String,
    path: String,
    revision: String,
    episode_id: Option<String>,
    episode_ids: Vec<String>,
    reason: String,
    excluded: bool,
}
#[derive(SimpleObject)]
struct SeriesEpisode {
    episode_id: String,
    label: String,
    revision: String,
}
#[derive(InputObject)]
#[graphql(name = "SeriesMatchSelection")]
pub struct Selection {
    file_id: String,
    revision: String,
    episode_id: String,
    episode_revision: String,
    extra_episode_ids: Option<Vec<String>>,
    extra_episode_revisions: Option<Vec<String>>,
}
#[derive(SimpleObject)]
#[graphql(name = "SeriesMatchOutcome")]
pub struct Outcome {
    file_id: String,
    success: bool,
    error: Option<String>,
}

async fn scope(ctx: &Context<'_>, id: &str) -> GqlResult<(MediaFile, Library)> {
    let user = ctx.require_member()?;
    let file = authorized_media_file(ctx, id).await?;
    let db = ctx.data::<Database>()?;
    let lib = Library::get(db.pool(), file.library_id.as_ref().ok_or("No library")?)
        .await?
        .filter(|l| user.is_admin() || l.user_id == user.user_id)
        .ok_or("Library unavailable")?;
    Ok((file, lib))
}
fn eq(s: &str) -> Option<StringFilter> {
    Some(StringFilter {
        eq: Some(s.into()),
        ..Default::default()
    })
}
#[graphql_orm::graphql_orm_root_fields]
#[Object]
impl SeriesQueries {
    async fn search_match_series(
        &self,
        ctx: &Context<'_>,
        file_id: String,
        query: String,
        online: bool,
    ) -> GqlResult<Option<SeriesSearch>> {
        let (file, lib) = scope(ctx, &file_id).await?;
        if LibraryScanService::normalize_library_type(&lib.library_type) != "tv" {
            return Ok(None);
        }
        let suggestion = LibraryScanService::parse_episode_hint(&file.path)
            .show_name
            .unwrap_or_default();
        let q = query.trim();
        if q.len() > 256 {
            return Err("Search term too long".into());
        }
        if q.is_empty() {
            return Ok(Some(SeriesSearch {
                suggestion,
                hits: vec![],
                notices: vec![],
            }));
        }
        let db = ctx.data::<Database>()?;
        let (mut remote, notices) = if online {
            providers::online(q).await
        } else {
            Default::default()
        };
        let id = providers::tvdb_id(q);
        let title = providers::slug(q)
            .map(|s| s.replace('-', " "))
            .unwrap_or_else(|| q.to_owned())
            .to_lowercase();
        let mut hits = Vec::new();
        let mut offset = 0;
        loop {
            let page = Show::query(db.pool())
                .filter(ShowWhereInput {
                    library_id: eq(&lib.id),
                    user_id: eq(&lib.user_id),
                    ..Default::default()
                })
                .offset(offset)
                .limit(PAGE)
                .fetch_all()
                .await?;
            let len = page.len();
            for s in page {
                let mut hit = SeriesHit {
                    show_id: Some(s.id),
                    name: s.name,
                    year: s.year,
                    network: s.network,
                    country: None,
                    artwork: s.poster_url,
                    tvmaze_id: s.tvmaze_id,
                    tvdb_id: s.tvdb_id,
                    imdb_id: s.imdb_id,
                };
                if hit.name.to_lowercase().contains(&title)
                    || (id.is_some() && hit.tvdb_id == id)
                    || remote.iter().any(|r| hit.overlaps(r))
                {
                    while let Some(i) = remote.iter().position(|r| hit.overlaps(r)) {
                        hit.merge(remote.remove(i))
                    }
                    hits.push(hit)
                }
            }
            if len < PAGE as usize {
                break;
            }
            offset += PAGE;
        }
        for hit in remote {
            if let Some(found) = hits.iter_mut().find(|h| h.overlaps(&hit)) {
                found.merge(hit)
            } else {
                hits.push(hit)
            }
        }
        Ok(Some(SeriesSearch {
            suggestion,
            hits,
            notices,
        }))
    }
    async fn preview_series_match(
        &self,
        ctx: &Context<'_>,
        file_id: String,
        show_id: String,
        numbering: Option<numbering::NumberingOptions>,
    ) -> GqlResult<SeriesPreview> {
        let (file, lib) = scope(ctx, &file_id).await?;
        preview(ctx.data::<Database>()?, &file, &lib, &show_id, numbering).await
    }
}

fn protected(f: &MediaFile) -> bool {
    f.episode_id.is_some()
        || f.movie_id.is_some()
        || f.chapter_id.is_some()
        || f.track_id.is_some()
        || f.match_type
            .as_deref()
            .is_some_and(|m| m.eq_ignore_ascii_case("manual"))
}
fn episode_revision(e: &Episode) -> String {
    hex::encode(Sha256::digest(
        serde_json::json!([
            e.id,
            e.updated_at,
            e.show_id,
            e.season,
            e.episode,
            e.media_file_id,
            e.ignored
        ])
        .to_string(),
    ))
}
async fn preview(
    db: &Database,
    anchor: &MediaFile,
    lib: &Library,
    show_id: &str,
    options: Option<numbering::NumberingOptions>,
) -> GqlResult<SeriesPreview> {
    if LibraryScanService::normalize_library_type(&lib.library_type) != "tv" {
        return Err("TV library required".into());
    }
    let show = Show::get(db.pool(), &show_id.to_owned())
        .await?
        .filter(|s| s.library_id == lib.id && s.user_id == lib.user_id)
        .ok_or("Series unavailable")?;
    let root = decisions::folder(&lib.path, &anchor.path);
    let mut files = vec![anchor.clone()];
    if let Some(dir) = root.as_deref() {
        let prefix = &anchor.path[..dir.len() + 1];
        let mut offset = 0;
        loop {
            let page = MediaFile::query(db.pool())
                .filter(MediaFileWhereInput {
                    library_id: eq(&lib.id),
                    path: Some(StringFilter {
                        starts_with: Some(prefix.into()),
                        ..Default::default()
                    }),
                    ..Default::default()
                })
                .offset(offset)
                .limit(PAGE)
                .fetch_all()
                .await?;
            let len = page.len();
            files
                .extend(page.into_iter().filter(|f| {
                    f.id != anchor.id && decisions::folder(&lib.path, &f.path) == root
                }));
            if len < PAGE as usize {
                break;
            }
            offset += PAGE;
        }
    }
    files[1..].sort_by(|a, b| a.path.cmp(&b.path));
    let mut episodes = LibraryScanService::episodes_for_shows(db, &[show_id.to_owned()]).await?;
    episodes.sort_by_key(|e| (e.season, e.episode));
    let mut occupied = HashSet::new();
    for chunk in episodes.chunks(400) {
        let mut offset = 0;
        loop {
            let links = MediaFile::query(db.pool())
                .filter(MediaFileWhereInput {
                    episode_id: Some(StringFilter {
                        in_list: Some(chunk.iter().map(|e| e.id.clone()).collect()),
                        ..Default::default()
                    }),
                    ..Default::default()
                })
                .limit(PAGE)
                .offset(offset)
                .fetch_all()
                .await?;
            let len = links.len();
            occupied.extend(links.into_iter().filter_map(|f| f.episode_id));
            if len < PAGE as usize {
                break;
            }
            offset += PAGE;
        }
    }
    let available = |e: &Episode| {
        e.media_file_id.is_none() && e.ignored != Some(true) && !occupied.contains(&e.id)
    };
    let (files, revisions, folder_revision, saved) = {
        let library = lib.clone();
        let folder = root.clone();
        let series = show_id.to_owned();
        db.transaction_with_auth(TransactionMode::Default, None, move |tx| {
            Box::pin(async move {
                let (tokens, rule, saved) =
                    decisions::preview_decisions(tx, &library, &files, folder.as_deref(), &series)
                        .await?;
                Ok((files, tokens, rule, saved))
            })
        })
        .await?
    };
    let proposals = numbering::preview_files(&files, &episodes, options.or(saved));
    let mut rows = vec![];
    for ((f, revision), proposal) in files.into_iter().zip(revisions).zip(proposals) {
        let mut row = SeriesFile {
            file_id: f.id.clone(),
            path: f.path.clone(),
            revision,
            episode_id: None,
            episode_ids: vec![],
            excluded: protected(&f),
            reason: String::new(),
        };
        row.reason = if row.excluded {
            "Already linked or manually protected".into()
        } else {
            match proposal {
                Err(reason) => reason.description().into(),
                Ok(ids) if ids.is_empty() => "No matching episode".into(),
                Ok(ids)
                    if ids
                        .iter()
                        .all(|id| episodes.iter().any(|e| e.id == *id && available(e))) =>
                {
                    row.episode_id = ids.first().cloned();
                    row.episode_ids = ids;
                    "Episode numbering from path".into()
                }
                Ok(_) => "Episode already linked or ignored".into(),
            }
        };
        rows.push(row)
    }
    let episodes = episodes
        .iter()
        .filter(|e| available(e))
        .map(|e| SeriesEpisode {
            episode_id: e.id.clone(),
            revision: episode_revision(e),
            label: format!(
                "S{:02}E{:02} · {}",
                e.season,
                e.episode,
                e.title.as_deref().unwrap_or(&show.name)
            ),
        })
        .collect();
    Ok(SeriesPreview {
        folder: root.unwrap_or_default(),
        folder_revision,
        remembered_numbering: saved.map(|o| RememberedNumbering {
            order: o.order,
            season_offset: o.season_offset,
            episode_offset: o.episode_offset,
        }),
        rows,
        episodes,
    })
}

pub async fn apply(
    ctx: &Context<'_>,
    file_id: String,
    show_id: String,
    rows: Vec<Selection>,
    remember_folder_revision: Option<String>,
    numbering: Option<numbering::NumberingOptions>,
) -> GqlResult<Vec<Outcome>> {
    if rows.is_empty() || rows.len() > 200 {
        return Err("Select 1–200 files".into());
    }
    let user = ctx.require_member()?.clone();
    let (_, lib) = scope(ctx, &file_id).await?;
    let db = ctx.data::<Database>()?;
    let service = ctx
        .data::<Arc<ServicesManager>>()?
        .get_library_scan()
        .await
        .ok_or("Scanner unavailable")?;
    let targets: Vec<_> = rows
        .iter()
        .map(|r| (r.file_id.clone(), r.episode_id.clone()))
        .collect();
    let result = db
        .transaction_with_auth(
            TransactionMode::StateMachine,
            Some(&decisions::authority(&user)),
            move |tx| {
                Box::pin(async move {
                    let library = decisions::authorize(tx, &user, &lib.id).await?;
                    let anchor = tx
                        .find_by_id::<MediaFile>(&file_id)
                        .await?
                        .filter(|f| f.library_id.as_ref() == Some(&library.id))
                        .ok_or_else(decisions::conflict)?;
                    let root = decisions::folder(&library.path, &anchor.path);
                    let mut links = Vec::with_capacity(rows.len());
                    let mut seen = HashSet::new();
                    for row in rows {
                        let file = tx
                            .find_by_id::<MediaFile>(&row.file_id)
                            .await?
                            .filter(|f| f.library_id.as_ref() == Some(&library.id) && !protected(f))
                            .ok_or_else(decisions::conflict)?;
                        if file.id != anchor.id
                            && (root.is_none()
                                || decisions::folder(&library.path, &file.path) != root)
                        {
                            return Err(decisions::conflict());
                        }
                        let extras = row.extra_episode_ids.unwrap_or_default();
                        let revisions = row.extra_episode_revisions.unwrap_or_default();
                        if extras.len() != revisions.len() || extras.len() >= 32 {
                            return Err(decisions::conflict());
                        }
                        for (id, expected) in
                            std::iter::once((&row.episode_id, &row.episode_revision))
                                .chain(extras.iter().zip(&revisions))
                        {
                            if !seen.insert(id.clone()) {
                                return Err(decisions::conflict());
                            }
                            let episode = tx
                                .find_by_id::<Episode>(id)
                                .await?
                                .ok_or_else(decisions::conflict)?;
                            if episode.show_id != show_id
                                || episode.ignored == Some(true)
                                || episode.media_file_id.is_some()
                                || episode_revision(&episode) != *expected
                                || !tx
                                    .query::<MediaFile>()
                                    .filter(MediaFileWhereInput {
                                        episode_id: eq(id),
                                        ..Default::default()
                                    })
                                    .limit(1)
                                    .fetch_all()
                                    .await?
                                    .is_empty()
                            {
                                return Err(decisions::conflict());
                            }
                        }
                        links.push(decisions::EpisodeDecisionInput {
                            file_id: row.file_id,
                            expected: row.revision,
                            episode_id: Some(row.episode_id),
                            extra_episode_ids: Some(extras),
                            lock: Some(true),
                            reason: "Reviewed series match".into(),
                        });
                    }
                    let mut rules = vec![];
                    if let Some(expected) = remember_folder_revision {
                        rules.push(decisions::SeriesRuleInput {
                            folder: root.ok_or_else(decisions::conflict)?,
                            expected,
                            show_id: Some(show_id),
                            numbering,
                        });
                    }
                    decisions::record_batch(tx, &user, &library.id, links, rules).await
                })
            },
        )
        .await;
    let mut outcomes = vec![];
    for (file_id, episode_id) in targets {
        if result.is_ok() {
            service
                .close_review_issues(&file_id, "Episode", &episode_id)
                .await;
        }
        outcomes.push(Outcome {
            file_id,
            success: result.is_ok(),
            error: result
                .as_ref()
                .err()
                .map(|_| "Batch not saved. Refresh the preview and check for conflicts.".into()),
        });
    }
    Ok(outcomes)
}
