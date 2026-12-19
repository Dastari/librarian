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
    rows: Vec<SeriesFile>,
    episodes: Vec<SeriesEpisode>,
}
#[derive(SimpleObject)]
struct SeriesFile {
    file_id: String,
    path: String,
    revision: String,
    episode_id: Option<String>,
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
    ) -> GqlResult<SeriesPreview> {
        let (file, lib) = scope(ctx, &file_id).await?;
        preview(ctx.data::<Database>()?, &file, &lib, &show_id).await
    }
}

fn folder(path: &str) -> &str {
    let Some((parent, _)) = path.rsplit_once(['/', '\\']) else {
        return "";
    };
    if let Some((root, last)) = parent.rsplit_once(['/', '\\'])
        && LibraryScanService::season_folder_number(last).is_some()
    {
        return root;
    }
    parent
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
fn revision(f: &MediaFile) -> String {
    hex::encode(Sha256::digest(
        serde_json::json!([
            f.id,
            f.path,
            f.library_id,
            f.updated_at,
            f.size,
            f.file_modified_at,
            f.episode_id,
            f.match_type
        ])
        .to_string(),
    ))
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
) -> GqlResult<SeriesPreview> {
    if LibraryScanService::normalize_library_type(&lib.library_type) != "tv" {
        return Err("TV library required".into());
    }
    let show = Show::get(db.pool(), &show_id.to_owned())
        .await?
        .filter(|s| s.library_id == lib.id && s.user_id == lib.user_id)
        .ok_or("Series unavailable")?;
    let root = folder(&anchor.path);
    let mut files = vec![anchor.clone()];
    if !root.is_empty()
        && root != lib.path.trim_end_matches(['/', '\\'])
        && Path::new(root).starts_with(Path::new(&lib.path))
    {
        let prefix = &anchor.path[..root.len() + 1];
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
            files.extend(
                page.into_iter()
                    .filter(|f| f.id != anchor.id && folder(&f.path) == root),
            );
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
    let mut rows = vec![];
    for f in files {
        let hint = LibraryScanService::parse_episode_hint(&f.path);
        let mut matches = episodes
            .iter()
            .filter(|e| Some(e.season) == hint.season && Some(e.episode) == hint.episode);
        let mut row = SeriesFile {
            file_id: f.id.clone(),
            path: f.path.clone(),
            revision: revision(&f),
            episode_id: None,
            excluded: protected(&f),
            reason: String::new(),
        };
        row.reason = if row.excluded {
            "Already linked · protected".into()
        } else if let Some(e) = matches.next() {
            if matches.next().is_some() {
                "Ambiguous episode number".into()
            } else if !available(e) {
                "Episode already linked or ignored".into()
            } else {
                row.episode_id = Some(e.id.clone());
                format!("Season {} · episode {} from path", e.season, e.episode)
            }
        } else {
            "No unique season and episode in this series".into()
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
        folder: root.into(),
        rows,
        episodes,
    })
}

pub async fn apply(
    ctx: &Context<'_>,
    file_id: String,
    show_id: String,
    rows: Vec<Selection>,
) -> GqlResult<Vec<Outcome>> {
    static APPLY: Mutex<()> = Mutex::const_new(());
    if rows.is_empty() || rows.len() > 200 {
        return Err("Select 1–200 files".into());
    }
    let _guard = APPLY.lock().await;
    let user = ctx.require_member()?;
    let (anchor, lib) = scope(ctx, &file_id).await?;
    let db = ctx.data::<Database>()?;
    let plan = preview(db, &anchor, &lib, &show_id).await?;
    let service = ctx
        .data::<Arc<ServicesManager>>()?
        .get_library_scan()
        .await
        .ok_or("Scanner unavailable")?;
    // As in match_media_file, generated MediaFile writes require the library service identity.
    let writer = service.system_auth_user(Some(&lib.user_id)).await?;
    let mut results = vec![];
    for r in &rows {
        let result: GqlResult<()> = async {
            if rows
                .iter()
                .filter(|s| s.file_id == r.file_id || s.episode_id == r.episode_id)
                .count()
                != 1
            {
                return Err("Duplicate file or episode".into());
            }
            let f = authorized_media_file(ctx, &r.file_id).await?;
            if protected(&f)
                || revision(&f) != r.revision
                || !plan
                    .rows
                    .iter()
                    .any(|p| p.file_id == r.file_id && !p.excluded && p.revision == r.revision)
                || !plan
                    .episodes
                    .iter()
                    .any(|e| e.episode_id == r.episode_id && e.revision == r.episode_revision)
            {
                return Err("Preview changed · review again".into());
            }
            let e = Episode::get(db.pool(), &r.episode_id)
                .await?
                .ok_or("Episode unavailable")?;
            if e.show_id != show_id
                || episode_revision(&e) != r.episode_revision
                || !MediaFile::query(db.pool())
                    .filter(MediaFileWhereInput {
                        episode_id: eq(&e.id),
                        ..Default::default()
                    })
                    .limit(1)
                    .fetch_all()
                    .await?
                    .is_empty()
            {
                return Err("Episode changed · review again".into());
            }
            commit_link(&service, &writer, &user.user_id, &lib.id, &f, &e).await?;
            Ok(())
        }
        .await;
        results.push(Outcome {
            file_id: r.file_id.clone(),
            success: result.is_ok(),
            error: result.err().map(|e| e.message),
        });
    }
    Ok(results)
}

// History integration point. Keep protection in the generated write predicate too.
async fn commit_link(
    service: &LibraryScanService,
    writer: &AuthUser,
    actor: &str,
    library_id: &str,
    file: &MediaFile,
    episode: &Episode,
) -> GqlResult<()> {
    use serde_json::json;
    let updated = file
        .updated_at
        .as_ref()
        .map_or_else(|| json!({"isNull":true}), |v| json!({"eq":v}));
    let variables = json!({
        "condition":{
            "id":{"eq":file.id}, "path":{"eq":file.path}, "libraryId":{"eq":library_id},
            "updatedAt":updated, "episodeId":{"isNull":true}, "movieId":{"isNull":true},
            "trackId":{"isNull":true}, "chapterId":{"isNull":true}
        },
        "input":{
            "episodeId":episode.id, "matchType":"manual", "matchedByUserId":actor,
            "matchConfirmedAt":Utc::now().to_rfc3339_opts(SecondsFormat::Millis,true)
        }
    });
    let result = service.execute_mutation(writer, r#"
        mutation LinkReviewedEpisode($condition: MediaFileWhereInput!, $input: UpdateMediaFileInput!) {
            updateMediaFiles(where: $condition, input: $input) { success error affectedCount }
        }"#, variables).await.map_err(|_|"Link failed · refresh before retrying")?;
    if result["updateMediaFiles"]["affectedCount"] != 1 {
        return Err("Preview changed · review again".into());
    }
    service
        .close_review_issues(&file.id, "Episode", &episode.id)
        .await;
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn groups_only_immediate_seasons() {
        assert_eq!(folder("/TV/Sample/Season 02/01.mkv"), "/TV/Sample");
        assert_eq!(folder("/TV/Sample/Specials/01.mkv"), "/TV/Sample");
        assert_ne!(folder("/TV/Sample/Extras/01.mkv"), "/TV/Sample");
        assert_eq!(folder(r"C:\TV\Sample\S01\01.mkv"), r"C:\TV\Sample");
    }
}
