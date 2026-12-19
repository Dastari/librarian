//! TV decisions share one serialized transaction with the generated reciprocal link hooks.
use super::{
    LibraryScanService,
    numbering::{Number, NumberingOptions, SeriesOrder},
};
use crate::db::Database;
use crate::graphql::{AuthUser, auth::AuthExt, entities::*};
use crate::services::database::transaction_rows;
use async_graphql::{Context, InputObject, Object, SimpleObject};
use graphql_orm::graphql::{
    errors::{OrmErrorCode, OrmPublicError},
    filters::StringFilter,
    orm::{DbAuthContext, MutationContext, OrderDirection, TransactionMode},
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

// Only the exact secondary association being written by this transaction
// may skip the inverse primary-file assignment. Nested unrelated hooks still run.
tokio::task_local! {
    static SECONDARY_LINK: (String, String);
}
pub(crate) fn is_secondary_link(episode: &str, file: &str) -> bool {
    SECONDARY_LINK
        .try_with(|(e, f)| e == episode && f == file)
        .unwrap_or(false)
}

type Result<T> = std::result::Result<T, OrmPublicError>;
pub(super) fn conflict() -> OrmPublicError {
    OrmPublicError::with_message(
        OrmErrorCode::Conflict,
        "Match changed or target unavailable. Refresh and review again.",
    )
}
fn denied() -> OrmPublicError {
    OrmPublicError::forbidden()
}
fn eq(s: &str) -> Option<StringFilter> {
    Some(StringFilter {
        eq: Some(s.into()),
        ..Default::default()
    })
}

// Preserve case and the leading share/URI prefix. A rule covers exactly the
// directory and one recognized season level, never an arbitrary subtree.
pub(super) fn folder(root: &str, path: &str) -> Option<String> {
    let root = root.replace('\\', "/");
    let path = path.replace('\\', "/");
    let prefix = format!("{}/", root.trim_end_matches('/'));
    let relative = path.strip_prefix(&prefix)?;
    if relative
        .split('/')
        .any(|s| matches!(s, "" | "." | "..") || s.contains([':', '\0']))
    {
        return None;
    }
    let (mut dir, _) = relative.rsplit_once('/')?;
    if let Some((parent, last)) = dir.rsplit_once('/') {
        if LibraryScanService::season_folder_number(last).is_some() {
            dir = parent
        }
    } else if LibraryScanService::season_folder_number(dir).is_some() {
        return None;
    }
    Some(format!("{prefix}{dir}"))
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
struct State {
    #[serde(default)]
    numbering: Option<NumberingOptions>,
    #[serde(default)]
    secondary: Vec<String>,
    path: String,
    target: Option<String>,
    kind: Option<String>,
    actor: Option<String>,
    confirmed: Option<String>,
    version: Option<String>,
}
impl State {
    fn file(f: &MediaFile) -> Self {
        Self {
            numbering: None,
            secondary: vec![],
            path: f.path.clone(),
            target: f.episode_id.clone(),
            kind: f.match_type.clone(),
            actor: f.matched_by_user_id.clone(),
            confirmed: f.match_confirmed_at.clone(),
            version: Some(format!(
                "{:?}/{}/{:?}",
                f.updated_at, f.size, f.file_modified_at
            )),
        }
    }
    fn token(&self, l: &Library, key: &str, head: Option<&MatchDecision>) -> String {
        hex::encode(Sha256::digest(format!(
            "{:?}",
            (&l.id, &l.user_id, key, self, head.map(|h| &h.id))
        )))
    }
    fn decode(s: &str) -> Result<Self> {
        serde_json::from_str(s).map_err(|_| conflict())
    }
}
fn scope(l: &Library) -> MatchDecisionWhereInput {
    MatchDecisionWhereInput {
        library_id: eq(&l.id),
        owner_id: eq(&l.user_id),
        ..Default::default()
    }
}
async fn latest(
    tx: &mut MutationContext<'_>,
    l: &Library,
    key: &str,
) -> Result<Option<MatchDecision>> {
    Ok(tx
        .query::<MatchDecision>()
        .filter(MatchDecisionWhereInput {
            subject: eq(key),
            ..scope(l)
        })
        .order_by(MatchDecisionOrderByInput {
            revision: Some(OrderDirection::Desc),
            ..Default::default()
        })
        .limit(1)
        .fetch_all()
        .await?
        .pop())
}
async fn show(tx: &mut MutationContext<'_>, l: &Library, id: &String) -> Result<Show> {
    tx.find_by_id::<Show>(id)
        .await?
        .filter(|s| s.library_id == l.id && s.user_id == l.user_id)
        .ok_or_else(denied)
}
async fn episode(
    tx: &mut MutationContext<'_>,
    l: &Library,
    id: &String,
    file: &str,
) -> Result<Episode> {
    let ep = tx.find_by_id::<Episode>(id).await?.ok_or_else(conflict)?;
    show(tx, l, &ep.show_id).await?;
    if ep.media_file_id.as_deref().is_some_and(|v| v != file) {
        return Err(conflict());
    }
    Ok(ep)
}
// A folder must still be present in this catalogue. A conflicting series
// needs an explicit file exception before anonymous numbers are safe.
async fn validate_folder(
    tx: &mut MutationContext<'_>,
    l: &Library,
    dir: &str,
    series: &str,
) -> Result<()> {
    let prefix = |value: String| MediaFileWhereInput {
        path: Some(StringFilter {
            starts_with: Some(value),
            ..Default::default()
        }),
        ..Default::default()
    };
    let siblings = transaction_rows::<MediaFile, _>(
        tx,
        MediaFileWhereInput {
            library_id: eq(&l.id),
            or: Some(vec![
                prefix(format!("{dir}/")),
                prefix(format!("{dir}/").replace('/', "\\")),
            ]),
            ..Default::default()
        },
    )
    .await?;
    let mut present = false;
    let mut ids = Vec::new();
    for f in siblings {
        if folder(&l.path, &f.path).as_deref() != Some(dir) {
            continue;
        }
        present = true;
        if f.match_type.as_deref() != Some("manual")
            && let Some(id) = f.episode_id
        {
            ids.push(id)
        }
    }
    if !present {
        return Err(conflict());
    }
    for chunk in ids.chunks(100) {
        let episodes = transaction_rows::<Episode, _>(
            tx,
            EpisodeWhereInput {
                id: Some(StringFilter {
                    in_list: Some(chunk.to_vec()),
                    ..Default::default()
                }),
                ..Default::default()
            },
        )
        .await?;
        if episodes.iter().any(|ep| ep.show_id != series) {
            return Err(OrmPublicError::with_message(
                OrmErrorCode::Conflict,
                "Mixed series folder. Lock the exceptions before using a folder rule.",
            ));
        }
    }
    Ok(())
}

#[derive(Clone, InputObject)]
pub struct EpisodeDecisionInput {
    pub file_id: String,
    pub expected: String,
    pub episode_id: Option<String>,
    pub extra_episode_ids: Option<Vec<String>>,
    pub lock: Option<bool>,
    pub reason: String,
}
#[derive(Clone, InputObject)]
pub struct SeriesRuleInput {
    pub numbering: Option<NumberingOptions>,
    pub folder: String,
    pub expected: String,
    pub show_id: Option<String>,
}
enum Change {
    Link(EpisodeDecisionInput),
    Rule(SeriesRuleInput),
    Scan {
        file: String,
        target: String,
        kind: String,
        rule: Option<String>,
    },
    Undo(MatchDecision),
}
impl Change {
    fn key(&self) -> String {
        match self {
            Self::Link(i) => format!("file/{}", i.file_id),
            Self::Scan { file, .. } => format!("file/{file}"),
            Self::Rule(i) => format!("folder/{}", i.folder),
            Self::Undo(d) => d.subject.clone(),
        }
    }
}
async fn apply(
    tx: &mut MutationContext<'_>,
    l: &Library,
    actor: &str,
    batch: &str,
    change: Change,
) -> Result<()> {
    let key = change.key();
    let head = latest(tx, l, &key).await?;
    let mut file = None;
    let before = if let Some(id) = key.strip_prefix("file/") {
        let f = tx
            .find_by_id::<MediaFile>(&id.to_string())
            .await?
            .filter(|f| {
                f.library_id.as_ref() == Some(&l.id)
                    && f.movie_id.is_none()
                    && f.track_id.is_none()
                    && f.chapter_id.is_none()
            })
            .ok_or_else(denied)?;
        if let Some(old) = &f.episode_id {
            episode(tx, l, old, id).await?;
        }
        let state = State::file(&f);
        file = Some(f);
        state
    } else {
        head.as_ref()
            .map(|r| State::decode(&r.result))
            .transpose()?
            .unwrap_or_default()
    };
    let token = before.token(l, &key, head.as_ref());
    // The expected token binds the latest decision ID. Verify that every secondary
    // recorded there still belongs to this file before changing any links.
    let mut before = before;
    if let Some(f) = &file {
        let mut ids = transaction_rows::<Episode, _>(
            tx,
            EpisodeWhereInput {
                media_file_id: eq(&f.id),
                ..Default::default()
            },
        )
        .await?
        .into_iter()
        .map(|e| e.id)
        .filter(|id| Some(id) != before.target.as_ref())
        .collect::<Vec<_>>();
        ids.sort();
        if let Some(h) = &head {
            let prior = State::decode(&h.result)?;
            if prior.target == before.target && prior.secondary != ids {
                return Err(conflict());
            }
        }
        before.secondary = ids;
    }
    let now = chrono::Utc::now().to_rfc3339();
    let (mut after, reason) = match change {
        Change::Link(i) => {
            if token != i.expected || i.reason.trim().is_empty() || i.reason.len() > 500 {
                return Err(conflict());
            }
            let manual = i.lock.unwrap_or(i.episode_id.is_some());
            // Unlock is an explicit operation. A bulk automatic choice cannot
            // both clear an existing manual lock and change its target.
            if before.kind.as_deref() == Some("manual")
                && !manual
                && i.episode_id.is_some()
                && i.episode_id != before.target
            {
                return Err(conflict());
            }
            (
                State {
                    secondary: i.extra_episode_ids.unwrap_or_else(|| {
                        if i.episode_id == before.target {
                            before.secondary.clone()
                        } else {
                            vec![]
                        }
                    }),
                    target: i.episode_id,
                    kind: manual.then(|| "manual".into()),
                    actor: manual.then(|| actor.into()),
                    confirmed: manual.then(|| now.clone()),
                    ..before.clone()
                },
                i.reason,
            )
        }
        Change::Scan {
            file: _,
            target,
            kind,
            rule,
        } => {
            if before.kind.as_deref() == Some("manual") && kind != "manual" {
                return Err(conflict());
            }
            if before.target.as_ref() == Some(&target) && before.kind.as_ref() == Some(&kind) {
                return Ok(());
            }
            if let Some(rule) = rule {
                let dir = folder(&l.path, &before.path).ok_or_else(conflict)?;
                let current = latest(tx, l, &format!("folder/{dir}"))
                    .await?
                    .ok_or_else(conflict)?;
                let ep = episode(tx, l, &target, "").await?;
                let series = show(tx, l, &ep.show_id).await?;
                validate_folder(tx, l, &dir, &ep.show_id).await?;
                let decision = State::decode(&current.result)?;
                let filter =
                    rule_filter(&before.path, &series, decision.numbering).ok_or_else(conflict)?;
                let candidates = tx
                    .query::<Episode>()
                    .filter(filter)
                    .limit(2)
                    .fetch_all()
                    .await?;
                if candidates.len() != 1
                    || candidates[0].id != ep.id
                    || ep.ignored == Some(true)
                    || current.id != rule
                    || before.target.is_some()
                    || decision.target != Some(ep.show_id)
                {
                    return Err(conflict());
                }
            }
            let manual = kind == "manual";
            (
                State {
                    secondary: vec![],
                    target: Some(target),
                    kind: Some(kind.clone()),
                    actor: manual.then(|| actor.into()),
                    confirmed: manual.then(|| now.clone()),
                    ..before.clone()
                },
                if kind == "folder" {
                    format!(
                        "Confirmed series folder {}",
                        folder(&l.path, &before.path).ok_or_else(conflict)?
                    )
                } else {
                    format!("{kind} episode match")
                },
            )
        }
        Change::Rule(i) => {
            if token != i.expected {
                return Err(conflict());
            }
            if i.show_id.is_some()
                && folder(&l.path, &format!("{}/sample", i.folder)).as_ref() != Some(&i.folder)
            {
                return Err(conflict());
            }
            (
                State {
                    numbering: if i.show_id.is_some() {
                        if i.numbering.is_some_and(|n| {
                            n.order == SeriesOrder::Dvd
                                || (n.order == SeriesOrder::Absolute && n.season_offset != 0)
                        }) {
                            return Err(conflict());
                        }
                        i.numbering
                    } else {
                        None
                    },
                    path: i.folder,
                    target: i.show_id,
                    ..Default::default()
                },
                "Edit series folder".into(),
            )
        }
        Change::Undo(d) => {
            if head.as_ref().map(|h| &h.id) != Some(&d.id) || State::decode(&d.result)? != before {
                return Err(conflict());
            }
            (State::decode(&d.prior)?, format!("Undo {}", d.batch_id))
        }
    };
    if let Some(f) = file {
        let mut secondary = std::mem::take(&mut after.secondary);
        secondary.sort();
        if secondary.len() >= 32 || secondary.windows(2).any(|w| w[0] == w[1]) {
            return Err(conflict());
        }
        if let Some(id) = &after.target {
            let primary = episode(tx, l, id, &f.id).await?;
            for extra in &secondary {
                let e = episode(tx, l, extra, &f.id).await?;
                if extra == id || e.show_id != primary.show_id || e.ignored == Some(true) {
                    return Err(conflict());
                }
            }
        } else if !secondary.is_empty() {
            return Err(conflict());
        }
        for old in &before.secondary {
            episode(tx, l, old, &f.id).await?;
            if !secondary.contains(old) {
                tx.update_by_id::<Episode>(
                    old,
                    UpdateEpisodeInput {
                        media_file_id: Some(None),
                        wanted: Some(true),
                        ..Default::default()
                    },
                )
                .await?
                .ok_or_else(conflict)?;
            }
        }
        tx.update_by_id::<MediaFile>(
            &f.id,
            UpdateMediaFileInput {
                episode_id: Some(after.target),
                match_type: Some(after.kind),
                matched_by_user_id: Some(after.actor),
                match_confirmed_at: Some(after.confirmed),
                ..Default::default()
            },
        )
        .await?
        .ok_or_else(conflict)?;
        for extra in &secondary {
            SECONDARY_LINK
                .scope(
                    (extra.clone(), f.id.clone()),
                    tx.update_by_id::<Episode>(
                        extra,
                        UpdateEpisodeInput {
                            media_file_id: Some(Some(f.id.clone())),
                            wanted: Some(false),
                            ..Default::default()
                        },
                    ),
                )
                .await?
                .ok_or_else(conflict)?;
        }
        after = State::file(
            &tx.find_by_id::<MediaFile>(&f.id)
                .await?
                .ok_or_else(conflict)?,
        );
        after.secondary = secondary;
    } else {
        if let Some(id) = &after.target {
            show(tx, l, id).await?;
            validate_folder(tx, l, &after.path, id).await?;
        }
        // Private journal rows have no public events. Invalidate the library
        // through the same generated parent update used by the entity hooks.
        tx.update_by_id::<Library>(&l.id, UpdateLibraryInput::default())
            .await?
            .ok_or_else(conflict)?;
    }
    tx.insert::<MatchDecision>(CreateMatchDecisionInput {
        library_id: l.id.clone(),
        owner_id: l.user_id.clone(),
        subject: key,
        actor_id: actor.into(),
        batch_id: batch.into(),
        recorded_at: now,
        revision: head.map_or(1, |h| h.revision + 1),
        reason,
        prior: serde_json::to_string(&before).map_err(|_| conflict())?,
        result: serde_json::to_string(&after).map_err(|_| conflict())?,
    })
    .await?;
    Ok(())
}

/// Read the same decision heads used by record_batch. Avoid one read per
/// file when previewing an entire series.
pub(super) async fn preview_decisions(
    tx: &mut MutationContext<'_>,
    lib: &Library,
    files: &[MediaFile],
    dir: Option<&str>,
    show_id: &str,
) -> Result<(Vec<String>, Option<String>, Option<NumberingOptions>)> {
    let mut keys: Vec<_> = files.iter().map(|f| format!("file/{}", f.id)).collect();
    if let Some(dir) = dir {
        keys.push(format!("folder/{dir}"));
    }
    let mut heads = std::collections::HashMap::<String, MatchDecision>::new();
    for chunk in keys.chunks(100) {
        for d in transaction_rows::<MatchDecision, _>(
            tx,
            MatchDecisionWhereInput {
                subject: Some(StringFilter {
                    in_list: Some(chunk.to_vec()),
                    ..Default::default()
                }),
                ..scope(lib)
            },
        )
        .await?
        {
            if heads
                .get(&d.subject)
                .is_none_or(|prev| prev.revision < d.revision)
            {
                heads.insert(d.subject.clone(), d);
            }
        }
    }
    let tokens = files
        .iter()
        .zip(&keys)
        .map(|(f, key)| State::file(f).token(lib, key, heads.get(key)))
        .collect();
    let mut rule = None;
    let mut saved = None;
    if let Some(dir) = dir {
        let key = format!("folder/{dir}");
        let head = heads.get(&key);
        let state = head
            .map(|row| State::decode(&row.result))
            .transpose()?
            .unwrap_or_default();
        // Replacing an existing rule belongs in Series matches.
        if state.target.as_deref().is_none_or(|id| id == show_id) {
            rule = Some(state.token(lib, &key, head));
            saved = state.numbering;
        }
    }
    Ok((tokens, rule, saved))
}

/// Capture this token at preview time. Never recompute it just before commit.
/// The review query uses the same representation for a file's expected value.
pub async fn preview_link(
    tx: &mut MutationContext<'_>,
    actor: &AuthUser,
    library_id: &String,
    file_id: &String,
) -> Result<String> {
    let l = authorize(tx, actor, library_id).await?;
    let f = tx
        .find_by_id::<MediaFile>(file_id)
        .await?
        .filter(|f| f.library_id.as_ref() == Some(library_id))
        .ok_or_else(denied)?;
    let key = format!("file/{file_id}");
    let head = latest(tx, &l, &key).await?;
    Ok(State::file(&f).token(&l, &key, head.as_ref()))
}

/// Use this inside the preview commit transaction. All rows must come from
/// the same reviewed library. Propagate errors to roll back the entire batch.
pub async fn record_batch(
    tx: &mut MutationContext<'_>,
    actor: &AuthUser,
    library_id: &String,
    links: Vec<EpisodeDecisionInput>,
    rules: Vec<SeriesRuleInput>,
) -> Result<String> {
    let l = authorize(tx, actor, library_id).await?;
    commit(
        tx,
        &l,
        &actor.user_id,
        links
            .into_iter()
            .map(Change::Link)
            .chain(rules.into_iter().map(Change::Rule))
            .collect(),
    )
    .await
}
pub(super) async fn authorize(
    tx: &mut MutationContext<'_>,
    actor: &AuthUser,
    id: &String,
) -> Result<Library> {
    let l = tx.find_by_id::<Library>(id).await?.ok_or_else(denied)?;
    if LibraryScanService::normalize_library_type(&l.library_type) != "tv" {
        return Err(denied());
    }
    if actor.user_id != "system" || !actor.is_admin() {
        let user = tx
            .find_by_id::<User>(&actor.user_id)
            .await?
            .ok_or_else(denied)?;
        if crate::graphql::auth::Role::parse(&user.role).is_none()
            || !user.is_active
            || !(user.id == l.user_id
                || actor.is_admin() && user.role.eq_ignore_ascii_case("admin"))
        {
            return Err(denied());
        }
    }
    Ok(l)
}
async fn commit(
    tx: &mut MutationContext<'_>,
    l: &Library,
    actor: &str,
    changes: Vec<Change>,
) -> Result<String> {
    if changes.is_empty() || changes.len() > 500 {
        return Err(conflict());
    }
    let batch = Uuid::new_v4().to_string();
    let mut seen = std::collections::HashSet::new();
    for change in changes {
        if !seen.insert(change.key()) {
            return Err(conflict());
        }
        apply(tx, l, actor, &batch, change).await?;
    }
    Ok(batch)
}
pub(super) fn authority(actor: &AuthUser) -> DbAuthContext {
    DbAuthContext {
        user_id: Some(actor.user_id.clone()),
        actor_id: Some(actor.user_id.clone()),
        subject: Some(actor.user_id.clone()),
        roles: actor.role.iter().cloned().collect(),
        ..Default::default()
    }
}
pub(super) struct EpisodePlacement {
    pub library: String,
    pub file: String,
    pub target: String,
    pub source: String,
    pub path: String,
    pub relative: Option<String>,
    pub kind: String,
}

/// Materialization has already succeeded. Record the library location first,
/// in this transaction, so undo only restores the link and never moves bytes.
pub(super) async fn import_episode(
    db: &Database,
    import: &super::AuthorizedTorrentImport,
    placement: EpisodePlacement,
) -> anyhow::Result<()> {
    let actor = import.actor.clone();
    let owner = import.owner_id.clone();
    let source_id = import.info_hash.clone();
    db.transaction_with_auth(
        TransactionMode::StateMachine,
        Some(&authority(&actor)),
        move |tx| {
            Box::pin(async move {
                let EpisodePlacement {
                    library,
                    file,
                    target,
                    source,
                    path,
                    relative,
                    kind,
                } = placement;
                let l = authorize(tx, &actor, &library).await?;
                if l.user_id != owner {
                    return Err(denied());
                }
                let f = tx
                    .find_by_id::<MediaFile>(&file)
                    .await?
                    .ok_or_else(denied)?;
                if f.library_id.is_none() {
                    let metadata = f
                        .metadata
                        .as_deref()
                        .and_then(|m| serde_json::from_str(m).ok())
                        .ok_or_else(denied)?;
                    if f.path != source
                        || f.episode_id.is_some()
                        || !super::source_row_is_this_import(&metadata, &owner, &source_id)
                    {
                        return Err(denied());
                    }
                } else if f.library_id.as_ref() != Some(&library)
                    || (f.path != path && f.path != source)
                {
                    return Err(denied());
                }
                if f.library_id.is_none() || f.path != path {
                    tx.update_by_id::<MediaFile>(
                        &file,
                        UpdateMediaFileInput {
                            library_id: Some(Some(library)),
                            path: Some(path),
                            relative_path: Some(relative),
                            ..Default::default()
                        },
                    )
                    .await?
                    .ok_or_else(conflict)?;
                }
                commit(
                    tx,
                    &l,
                    &actor.user_id,
                    vec![Change::Scan {
                        file,
                        target,
                        kind,
                        rule: None,
                    }],
                )
                .await
            })
        },
    )
    .await?;
    Ok(())
}

pub(super) async fn scan_link(
    db: &Database,
    library: String,
    file: String,
    target: String,
    kind: String,
    actor: AuthUser,
    rule: Option<String>,
) -> anyhow::Result<()> {
    db.transaction_with_auth(
        TransactionMode::StateMachine,
        Some(&authority(&actor)),
        move |tx| {
            Box::pin(async move {
                let l = authorize(tx, &actor, &library).await?;
                commit(
                    tx,
                    &l,
                    &actor.user_id,
                    vec![Change::Scan {
                        file,
                        target,
                        kind,
                        rule,
                    }],
                )
                .await
            })
        },
    )
    .await?;
    Ok(())
}

#[derive(SimpleObject)]
struct MatchReview {
    files: Vec<ReviewedFile>,
    rules: Vec<ReviewedFolder>,
    history: Vec<ReviewedDecision>,
    shows: Vec<ReviewedShow>,
}
#[derive(SimpleObject)]
struct ReviewedFile {
    file_id: String,
    path: String,
    expected: String,
    episode_id: Option<String>,
    locked: bool,
    suspect: bool,
}
#[derive(SimpleObject)]
struct ReviewedFolder {
    folder: String,
    expected: String,
    show_id: Option<String>,
}
#[derive(SimpleObject)]
struct ReviewedShow {
    show_id: String,
    name: String,
    episodes: Vec<ReviewedEpisode>,
}
#[derive(SimpleObject)]
struct ReviewedEpisode {
    episode_id: String,
    season: i32,
    episode: i32,
}
#[derive(SimpleObject)]
struct ReviewedDecision {
    batch_id: String,
    actor_id: String,
    recorded_at: String,
    subject: String,
    reason: String,
    prior: Option<String>,
    result: Option<String>,
    locked: bool,
    current: bool,
}

async fn review(tx: &mut MutationContext<'_>, l: &Library) -> Result<MatchReview> {
    let mut log = transaction_rows::<MatchDecision, _>(tx, scope(l)).await?;
    log.sort_by(|a, b| b.recorded_at.cmp(&a.recorded_at));
    let mut heads = std::collections::HashMap::new();
    let mut dirs = std::collections::BTreeSet::new();
    for d in &log {
        let head = heads.entry(&d.subject).or_insert(d);
        if head.revision < d.revision {
            *head = d
        }
        if let Some(dir) = d.subject.strip_prefix("folder/") {
            dirs.insert(dir.to_owned());
        }
    }
    let mut shows = vec![];
    let mut numbers = std::collections::HashMap::new();
    let series = transaction_rows::<Show, _>(
        tx,
        ShowWhereInput {
            library_id: eq(&l.id),
            user_id: eq(&l.user_id),
            ..Default::default()
        },
    )
    .await?;
    let mut grouped = std::collections::HashMap::<String, Vec<ReviewedEpisode>>::new();
    for chunk in series.chunks(100) {
        let ids = chunk.iter().map(|s| s.id.clone()).collect();
        for e in transaction_rows::<Episode, _>(
            tx,
            EpisodeWhereInput {
                show_id: Some(StringFilter {
                    in_list: Some(ids),
                    ..Default::default()
                }),
                ..Default::default()
            },
        )
        .await?
        {
            numbers.insert(e.id.clone(), (e.season, e.episode));
            grouped.entry(e.show_id).or_default().push(ReviewedEpisode {
                episode_id: e.id,
                season: e.season,
                episode: e.episode,
            });
        }
    }
    for s in series {
        let mut episodes = grouped.remove(&s.id).unwrap_or_default();
        episodes.sort_by_key(|e| (e.season, e.episode));
        shows.push(ReviewedShow {
            show_id: s.id,
            name: s.name,
            episodes,
        });
    }
    shows.sort_by_key(|s| s.name.to_lowercase());
    let mut files = vec![];
    for f in transaction_rows::<MediaFile, _>(
        tx,
        MediaFileWhereInput {
            library_id: eq(&l.id),
            ..Default::default()
        },
    )
    .await?
    {
        if let Some(dir) = folder(&l.path, &f.path) {
            dirs.insert(dir);
        }
        let expected = State::file(&f).token(
            l,
            &format!("file/{}", f.id),
            heads.get(&format!("file/{}", f.id)).copied(),
        );
        let suspect = f.episode_id.as_ref().is_some_and(|id| {
            let hint = LibraryScanService::parse_episode_hint(&f.path.replace('\\', "/"));
            numbers.get(id).is_none_or(|&(s, e)| {
                hint.season.is_some_and(|n| n != s) || hint.episode.is_some_and(|n| n != e)
            })
        });
        files.push(ReviewedFile {
            file_id: f.id,
            path: f.path,
            expected,
            episode_id: f.episode_id,
            locked: f.match_type.as_deref() == Some("manual"),
            suspect,
        });
    }
    let mut rules = vec![];
    for folder in dirs {
        let head = heads.get(&format!("folder/{folder}")).copied();
        let state = head
            .map(|d| State::decode(&d.result))
            .transpose()?
            .unwrap_or_default();
        rules.push(ReviewedFolder {
            folder: folder.clone(),
            expected: state.token(l, &format!("folder/{folder}"), head),
            show_id: state.target,
        });
    }
    let mut history = vec![];
    for d in &log {
        let after = State::decode(&d.result)?;
        history.push(ReviewedDecision {
            batch_id: d.batch_id.clone(),
            actor_id: d.actor_id.clone(),
            recorded_at: d.recorded_at.clone(),
            subject: d.subject.clone(),
            reason: d.reason.clone(),
            prior: State::decode(&d.prior)?.target,
            result: after.target,
            locked: after.kind.as_deref() == Some("manual"),
            current: heads[&d.subject].id == d.id,
        });
    }
    Ok(MatchReview {
        files,
        rules,
        history,
        shows,
    })
}
#[derive(Default)]
pub struct MatchManagementQueries;
#[graphql_orm::graphql_orm_root_fields]
#[Object]
impl MatchManagementQueries {
    #[graphql(name = "matchReview")]
    async fn match_review(
        &self,
        ctx: &Context<'_>,
        library_id: String,
    ) -> async_graphql::Result<MatchReview> {
        let actor = ctx.require_member()?.clone();
        let db = ctx.data::<Database>()?;
        Ok(db
            .transaction_with_auth(
                TransactionMode::Default,
                Some(&authority(&actor)),
                move |tx| {
                    Box::pin(async move {
                        let l = authorize(tx, &actor, &library_id).await?;
                        review(tx, &l).await
                    })
                },
            )
            .await?)
    }
}
#[derive(Default)]
pub struct MatchManagementMutations;
#[graphql_orm::graphql_orm_root_fields]
#[Object]
impl MatchManagementMutations {
    #[graphql(name = "editMatches")]
    async fn edit_matches(
        &self,
        ctx: &Context<'_>,
        library_id: String,
        links: Vec<EpisodeDecisionInput>,
        rules: Vec<SeriesRuleInput>,
    ) -> async_graphql::Result<String> {
        let actor = ctx.require_member()?.clone();
        Ok(ctx
            .data::<Database>()?
            .transaction_with_auth(
                TransactionMode::StateMachine,
                Some(&authority(&actor)),
                move |tx| {
                    Box::pin(
                        async move { record_batch(tx, &actor, &library_id, links, rules).await },
                    )
                },
            )
            .await?)
    }
    #[graphql(name = "undoMatches")]
    async fn undo_matches(
        &self,
        ctx: &Context<'_>,
        library_id: String,
        batch_id: String,
    ) -> async_graphql::Result<String> {
        let actor = ctx.require_member()?.clone();
        Ok(ctx
            .data::<Database>()?
            .transaction_with_auth(
                TransactionMode::StateMachine,
                Some(&authority(&actor)),
                move |tx| {
                    Box::pin(async move {
                        let l = authorize(tx, &actor, &library_id).await?;
                        let rows = transaction_rows::<MatchDecision, _>(
                            tx,
                            MatchDecisionWhereInput {
                                batch_id: eq(&batch_id),
                                ..scope(&l)
                            },
                        )
                        .await?;
                        commit(
                            tx,
                            &l,
                            &actor.user_id,
                            rows.into_iter().map(Change::Undo).collect(),
                        )
                        .await
                    })
                },
            )
            .await?)
    }
}

pub(super) enum FolderTarget {
    Absent,
    Review,
    Link(String, String),
}

pub(super) async fn rule_target(
    db: &Database,
    lib: &super::LibraryRow,
    path: &str,
) -> anyhow::Result<FolderTarget> {
    let Some(dir) = folder(&lib.path, path) else {
        return Ok(FolderTarget::Absent);
    };
    let key = format!("folder/{dir}");
    let mut rows = MatchDecision::query(db.pool())
        .filter(MatchDecisionWhereInput {
            library_id: eq(&lib.id),
            owner_id: eq(&lib.user_id),
            subject: eq(&key),
            ..Default::default()
        })
        .order_by(MatchDecisionOrderByInput {
            revision: Some(OrderDirection::Desc),
            ..Default::default()
        })
        .limit(1)
        .fetch_all()
        .await?;
    let Some(row) = rows.pop() else {
        return Ok(FolderTarget::Absent);
    };
    let state = State::decode(&row.result)?;
    let Some(id) = state.target else {
        return Ok(FolderTarget::Absent);
    };
    let Some(show) = Show::get(db.pool(), &id)
        .await?
        .filter(|s| s.library_id == lib.id && s.user_id == lib.user_id)
    else {
        return Ok(FolderTarget::Review);
    };
    let Some(filter) = rule_filter(path, &show, state.numbering) else {
        return Ok(FolderTarget::Review);
    };
    let episodes = Episode::query(db.pool())
        .filter(filter)
        .limit(2)
        .fetch_all()
        .await?;
    let [ep] = episodes.as_slice() else {
        return Ok(FolderTarget::Review);
    };
    Ok(if ep.media_file_id.is_none() && ep.ignored != Some(true) {
        FolderTarget::Link(ep.id.clone(), row.id)
    } else {
        FolderTarget::Review
    })
}

// A rescan may apply only one unambiguous coordinate. Ranges and unsupported
// orders require review, never a best-effort first episode.
fn rule_filter(
    path: &str,
    show: &Show,
    options: Option<NumberingOptions>,
) -> Option<EpisodeWhereInput> {
    let mut filter = EpisodeWhereInput {
        show_id: eq(&show.id),
        ..Default::default()
    };
    let int = |n| {
        Some(graphql_orm::graphql::filters::IntFilter {
            eq: Some(n),
            ..Default::default()
        })
    };
    let preference = options
        .map(super::numbering::Preference::from)
        .unwrap_or_default();
    let offset = |n: i32| n.checked_add(preference.episode_offset).filter(|&v| v > 0);
    match preference.order {
        super::numbering::Order::Aired => {
            let (season, episode) = coordinates(path, &show.name)?;
            filter.season = int(season
                .checked_add(preference.season_offset)
                .filter(|&v| v >= 0)?);
            filter.episode = int(offset(episode)?);
        }
        super::numbering::Order::Absolute if preference.season_offset == 0 => {
            let parsed = super::tv_evidence::parse(&path.replace('\\', "/"));
            let [Number::Absolute(n)] = parsed.numbers.as_slice() else {
                return None;
            };
            if parsed.conflict
                || LibraryScanService::normalize_show_title(&parsed.series.name)
                    != LibraryScanService::normalize_show_title(&show.name)
            {
                return None;
            }
            filter.absolute_number = int(offset(*n)?);
        }
        _ => return None,
    }
    Some(filter)
}
fn coordinates(path: &str, name: &str) -> Option<(i32, i32)> {
    let path = path.replace('\\', "/");
    let (dir, file) = path.rsplit_once('/')?;
    let season = LibraryScanService::season_folder_number(dir.rsplit('/').next()?);
    static EP: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"(?i)^(.*?)(?:s(\d{1,2})e(\d{1,3})|(\d{1,2})x(\d{1,3}))$").unwrap()
    });
    let stem = file.rsplit_once('.')?.0;
    if let Some(c) = EP.captures(stem) {
        let title = LibraryScanService::normalize_show_title(&c[1]);
        if !c[1].trim_matches([' ', '.', '-', '_']).is_empty()
            && (title.is_empty() || title != LibraryScanService::normalize_show_title(name))
        {
            return None;
        }
        let s = c.get(2).or_else(|| c.get(4))?.as_str().parse().ok()?;
        if season.is_some_and(|n| n != s) {
            return None;
        }
        return Some((s, c.get(3).or_else(|| c.get(5))?.as_str().parse().ok()?));
    }
    if stem.len() <= 3 && stem.bytes().all(|b| b.is_ascii_digit()) {
        return Some((season?, stem.parse().ok()?));
    }
    None
}

pub(crate) async fn unmatch(db: &Database, actor: AuthUser, file: MediaFile) -> anyhow::Result<()> {
    db.transaction_with_auth(
        TransactionMode::StateMachine,
        Some(&authority(&actor)),
        move |tx| {
            Box::pin(async move {
                let l = authorize(tx, &actor, file.library_id.as_ref().ok_or_else(denied)?).await?;
                let head = latest(tx, &l, &format!("file/{}", file.id)).await?;
                let expected =
                    State::file(&file).token(&l, &format!("file/{}", file.id), head.as_ref());
                commit(
                    tx,
                    &l,
                    &actor.user_id,
                    vec![Change::Link(EpisodeDecisionInput {
                        file_id: file.id,
                        expected,
                        episode_id: None,
                        extra_episode_ids: None,
                        lock: None,
                        reason: "Unmatch episode".into(),
                    })],
                )
                .await?;
                Ok(())
            })
        },
    )
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn decisions_respect_share_and_season_boundaries() {
        assert_eq!(
            folder(r"\\host\tv", r"\\host\tv\Example\Season 01\02.mkv").as_deref(),
            Some("//host/tv/Example")
        );
        for path in [
            "/tv2/A/file",
            "/tv/../A/file",
            "/tv/file",
            "/tv/Season 01/file",
            "/tv/A//file",
        ] {
            assert_eq!(folder("/tv", path), None)
        }
        assert_ne!(folder("/tv", "/tv/A/file"), folder("/tv", "/tv/AB/file"));
        assert_eq!(
            coordinates("/tv/A/Season 01/02.mkv", "Example"),
            Some((1, 2))
        );
        assert_eq!(coordinates("/tv/A/S01E02.mkv", "Example"), Some((1, 2)));
        for path in [
            "/tv/A/Other.S01E02.mkv",
            "/tv/A/S01E02E03.mkv",
            "/tv/A/Season 02/S01E02.mkv",
        ] {
            assert_eq!(coordinates(path, "Example"), None)
        }
    }
}
