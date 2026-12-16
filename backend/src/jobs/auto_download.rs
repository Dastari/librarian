//! Auto-download candidate discovery and grab (the "hunt").
//!
//! For each of the four media types, finds items that should be hunted for,
//! builds one or more `SourceQuery` variants, searches all configured sources,
//! filters candidates against the item's resolved `QualityProfile`, ranks the
//! survivors with `services::quality::profile::filter_and_rank`, and grabs the
//! best release via `TorrentService::add_magnet_for_actor_with_outcome`, stamping the
//! wanted-target linkage columns on the created `Torrent` row.
//!
//! What is hunted is decided by `auto_download_mode` on the parent
//! Show/Album/Audiobook (movies use `monitored` + `wanted`):
//!
//! - `NONE`  — never hunt.
//! - `WANTED`— hunt only children already flagged `wanted`.
//! - `ALL`   — every child that is missing, not `ignored` and already
//!   aired/released is treated as wanted; the job flips `wanted = true` on
//!   those rows so the UI status matches reality (a future episode becomes
//!   wanted by itself once its air date passes).
//! - `FUTURE`— (shows) episodes airing on or after the show's `monitorFrom` cutoff, plus any
//!   episode flagged `wanted`; albums and audiobooks treat it as `WANTED`. Which episodes a mode
//!   selects is decided in one place, `monitoring::show_selects_episode` (design.md Q175).
//!
//! A preview pass (`HuntScope::preview`) runs the same discovery but writes nothing, so Settings
//! can show exactly what turning automatic downloads on would hunt (`monitoring`, Q177).
//!
//! Episodes are not searched the moment they air: they wait out a grace period for releases to
//! appear, are retried on a quick schedule for a few days, and then on the ordinary backoff (see
//! `auto_schedule`). Every candidate also carries an [`Expectation`], so a release for the next
//! episode, another season or another year's remake is never taken for the wanted item.
//!
//! Hunts never overlap (one process-wide lock covers every search-and-grab, including RSS grabs),
//! and no more than `auto_download.max_concurrent_grabs` automatic grabs are downloading at once.
//! Every search, grab and skip leaves a trail in Activity (`auto_trail`).
//!
//! Three behaviours keep the hunt from hammering indexers or re-grabbing junk:
//!
//! - **Season packs**: when a season is mostly missing and the profile allows
//!   packs, the pack is searched first ("Show S02" and "Show Season 2"); only
//!   if no pack is grabbed does the job fall back to per-episode searches.
//! - **Search backoff**: a target is not re-searched more often than the configured backoff
//!   (six hours by default). The timestamps live in the
//!   `auto_download.search_state` app setting so a restart does not reset
//!   them. Manual searches (`searchMissing`) ignore the backoff.
//! - **Release blocklist**: releases recorded in `ReleaseBlocklist` (added by
//!   the retry sweep for failed/stalled grabs) are never grabbed again.
//!
//! See `docs/tier1-features-plan.md` §1/§2 for the original design and
//! `docs/design.md`'s Media Pipeline Decision Guide (Q1, Q23, Q25, Q37, Q39,
//! Q50, Q52).

use crate::services::release_match;
use std::collections::HashSet;
use std::sync::Arc;

use anyhow::{Context, Result};
use chrono::{DateTime, Duration, Utc};
use graphql_orm::graphql::filters::{BoolFilter, IntFilter, StringFilter};
use tracing::{info, warn};

use crate::db::Database;
use crate::graphql::entities::{
    Album, AlbumWhereInput, AppSetting, AppSettingWhereInput, Artist, ArtistWhereInput, Audiobook,
    AudiobookWhereInput, AutoDownloadMode, Chapter, ChapterWhereInput, CreateAppSettingInput,
    Episode, EpisodeWhereInput, Movie, MovieWhereInput, QualityProfile, ReleaseBlocklist,
    ReleaseBlocklistWhereInput, Show, ShowWhereInput, Torrent, TorrentGrabDetails,
    TorrentWhereInput, Track, TrackWhereInput, UpdateAppSettingInput, UpdateChapterInput,
    UpdateEpisodeInput, UpdateTrackInput, stamp_torrent_grab_details,
};
use crate::services::ServicesManager;
use crate::services::quality::profile;
use crate::services::quality::scoring;
use crate::services::quality::title_match::WantedTitle;
use crate::services::sources::{QueryType, SourceQuery, SourceRelease};
use crate::services::torrent::TorrentAddMetadata;
use crate::services::torrent::inspect;
use crate::services::torrent::judge::{self, ContentsVerdict, WantedItems};
use crate::services::torrent::partial::WantedFiles;

use super::auto_recovery::{PersistedSearchBudget, RetryStateMap, is_permanent_grab_error};
use super::auto_schedule::{
    Expectation, SearchState, Timing, backoff_at, backoff_elapsed, classify_episode,
    classify_release, grab_budget, home_release_instant, movie_timing, next_search_at,
    release_instant,
};
use super::auto_settings::AutoDownloadSettings;
use super::auto_trail::{GrabRecord, Trail, Trigger};
use super::monitoring::{marks_selected_wanted, show_selects_episode};
use tokio_util::sync::CancellationToken;

/// App setting holding the per-target "last searched at" map (JSON object of
/// `target key -> RFC3339 timestamp`).
const SEARCH_STATE_SETTING: &str = "auto_download.search_state";

/// One search-and-grab at a time, process-wide: scheduled sweeps, the air-time pass, manual
/// searches, retries and RSS grabs all take this before deciding what to grab, so two of them can
/// never both pick a release for the same episode.
static HUNT_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Hold the lock that keeps automatic grabs from overlapping.
pub async fn hunt_lock() -> tokio::sync::MutexGuard<'static, ()> {
    HUNT_LOCK.lock().await
}

/// Search-state entries older than this are dropped when the map is written
/// back, so the setting cannot grow without bound.
const SEARCH_STATE_RETENTION_DAYS: i64 = 30;

/// A season is hunted as a pack when at least this many of its episodes are
/// missing...
const SEASON_PACK_MIN_MISSING: usize = 3;

/// ...or when at least this share of its aired episodes are missing.
const SEASON_PACK_MISSING_RATIO: f64 = 0.5;

/// Wanted-target linkage to stamp on a torrent grabbed for a [`WantedCandidate`].
#[derive(Debug, Clone, Default)]
pub struct CandidateLinkage {
    pub episode_id: Option<String>,
    pub movie_id: Option<String>,
    pub track_id: Option<String>,
    pub chapter_id: Option<String>,
    pub show_id: Option<String>,
    pub album_id: Option<String>,
    pub audiobook_id: Option<String>,
    /// Set (with `show_id`) for season-pack grabs.
    pub season: Option<i32>,
}

/// A single hunt target resolved to one or more search queries.
#[derive(Debug, Clone)]
pub struct WantedCandidate {
    /// Human-facing label for logs.
    pub label: String,
    pub library_id: String,
    /// Query variants to try. Results from every variant are merged and
    /// de-duplicated before ranking (a season pack is searched both as
    /// "Show S02" and "Show Season 2" because indexers title them either way).
    pub queries: Vec<SourceQuery>,
    /// What an acceptable release must be named after, word for word (`title_match`).
    pub match_title: WantedTitle,
    pub linkage: CandidateLinkage,
    /// Per-entity quality profile override (Show/Movie/Album/Audiobook), if
    /// set. Falls back to `Library.qualityProfileId` (then the seeded
    /// default) via `quality::profile::resolve_profile`.
    pub quality_profile_override_id: Option<String>,
    /// Stable key for the search-backoff map.
    pub search_key: String,
    /// How many episodes a grab is expected to satisfy. `1` for everything
    /// except season packs; used to interpret the profile's size limits per
    /// episode.
    pub episode_count: i32,
    /// Where the target stands relative to its release: decides which backoff applies.
    pub timing: Timing,
    /// When it aired or was released for home viewing, when known: how long it has been out
    /// decides how often a fresh target is searched again (`auto_schedule::backoff_at`).
    pub released_at: Option<DateTime<Utc>>,
    /// What a release must be to count as this target (right episode, season, year).
    pub expectation: Expectation,
    /// The show or movie title an RSS item has to be named after. `None` for music and
    /// audiobooks, which a feed cannot be matched to (releases are albums and whole books, not
    /// the per-track targets that are hunted).
    pub feed_name: Option<String>,
    /// Tried, in order, only if this candidate grabs nothing. Used for the
    /// "season pack first, per-episode second" flow. One level deep — a
    /// fallback never has fallbacks of its own.
    pub fallbacks: Vec<WantedCandidate>,
}

/// What a hunt pass should cover. `run_once` uses a library-wide scope; the
/// `searchMissing` mutation and the retry sweep use targeted scopes.
#[derive(Debug, Clone, Default)]
pub struct HuntScope {
    pub library_id: Option<String>,
    pub show_id: Option<String>,
    /// Optional single episode to re-hunt (used by targeted retries so one failed episode does
    /// not re-search unrelated episodes of the same show).
    pub episode_id: Option<String>,
    pub season: Option<i32>,
    pub movie_id: Option<String>,
    pub album_id: Option<String>,
    /// Every album of one artist (an artist's coverage plan, Q110).
    pub artist_id: Option<String>,
    pub audiobook_id: Option<String>,
    /// Manual searches ignore the per-target backoff.
    pub ignore_backoff: bool,
    /// Discovery for recommendations (`recommend`): every missing, un-ignored item counts, whether
    /// or not it is flagged wanted or its show is on auto-download, and nothing is marked wanted.
    /// Nothing is ever grabbed from such a pass.
    pub include_unwanted: bool,
    /// A read-only preview of what the hunt would select (`monitoring::preview_scope`): the same
    /// eligibility rules, but no `wanted` flag is written. Nothing is grabbed from such a pass.
    pub preview: bool,
}

impl HuntScope {
    /// The scheduled whole-library (or single-library) pass.
    pub fn library(library_id: Option<String>) -> Self {
        Self {
            library_id,
            ..Default::default()
        }
    }

    /// Whether the scope names at least one concrete item.
    pub fn has_target(&self) -> bool {
        self.show_id.is_some()
            || self.episode_id.is_some()
            || self.movie_id.is_some()
            || self.album_id.is_some()
            || self.artist_id.is_some()
            || self.audiobook_id.is_some()
            || self.library_id.is_some()
    }

    /// Whether discovery may write `wanted = true` on rows its mode implies are wanted. Never for
    /// recommendations or previews.
    fn writes_wanted(&self) -> bool {
        !self.include_unwanted && !self.preview
    }

    fn wants_shows(&self) -> bool {
        let named = self.show_id.is_some() || self.episode_id.is_some();
        named || !self.names_other_kind(named)
    }

    fn wants_movies(&self) -> bool {
        self.movie_id.is_some() || !self.names_other_kind(self.movie_id.is_some())
    }

    fn wants_albums(&self) -> bool {
        let named = self.album_id.is_some() || self.artist_id.is_some();
        named || !self.names_other_kind(named)
    }

    fn wants_audiobooks(&self) -> bool {
        self.audiobook_id.is_some() || !self.names_other_kind(self.audiobook_id.is_some())
    }

    /// True when the scope names a specific item of some *other* kind, in
    /// which case this kind must be skipped entirely.
    fn names_other_kind(&self, this_kind_named: bool) -> bool {
        let any_named = self.show_id.is_some()
            || self.episode_id.is_some()
            || self.movie_id.is_some()
            || self.album_id.is_some()
            || self.artist_id.is_some()
            || self.audiobook_id.is_some();
        any_named && !this_kind_named
    }
}

/// Outcome of a single hunt pass, returned to the caller (background loop,
/// `triggerAutoDownload`, or `searchMissing`) for logging/reporting.
#[derive(Debug, Clone, Default)]
pub struct AutoDownloadRunSummary {
    pub candidates_considered: usize,
    pub searched: usize,
    pub grabbed: usize,
    /// Left alone because they were searched within their backoff.
    pub backoff_skipped: usize,
    /// Left for later because the limit on automatic downloads was reached.
    pub capped: usize,
    /// Left for the next tick because the hourly search budget was used up (air-time pass).
    pub budget_skipped: usize,
    pub errors: Vec<String>,
    /// Searched, and no source returned a release (`describe_no_grab`: "no release found").
    pub unavailable: usize,
    /// Searched, releases were found, and none was acceptable: below the quality profile, for
    /// something else, blocklisted, or a pack without the missing files.
    pub filtered: usize,
    /// Not searchable: no enabled source can take this kind of search.
    pub no_source: usize,
    /// A release was chosen but not sent: the download folder's disk is too full for it.
    pub storage_refused: usize,
    /// The chosen release was already in the download client.
    pub already_queued: usize,
    /// Grabs that were attempted and failed (also listed in `errors`).
    pub failed: usize,
    /// The first few reasons nothing was taken, one line each, for people (no secrets).
    pub reasons: Vec<String>,
    /// Set when the pass did not search at all because the download client cannot accept a
    /// download (its folder is unusable or not reachable). Nothing was searched or grabbed.
    pub blocked: Option<String>,
}

/// How many reasons a summary keeps.
const MAX_SUMMARY_REASONS: usize = 3;

impl AutoDownloadRunSummary {
    fn note_reason(&mut self, label: &str, why: &str) {
        if self.reasons.len() < MAX_SUMMARY_REASONS {
            self.reasons.push(format!("{label}: {why}"));
        }
    }
}

fn string_eq(value: &str) -> StringFilter {
    StringFilter {
        eq: Some(value.to_string()),
        ..Default::default()
    }
}

fn bool_eq(value: bool) -> BoolFilter {
    BoolFilter {
        eq: Some(value),
        ..Default::default()
    }
}

fn is_null() -> StringFilter {
    StringFilter {
        is_null: Some(true),
        ..Default::default()
    }
}

// ===========================================================================
// Auto-download mode normalisation
// ===========================================================================

/// Normalise the (`auto_download`, `auto_download_mode`) pair on read.
///
/// `auto_download_mode` is authoritative: `NONE` means "never hunt" and
/// implies `autoDownload = false`; any other mode means "hunt" and implies
/// `autoDownload = true`. The boolean stays as the master switch the UI
/// toggles, but a stale boolean never overrides the mode.
pub fn normalize_auto_download(
    _auto_download: bool,
    mode: AutoDownloadMode,
) -> (bool, AutoDownloadMode) {
    (mode != AutoDownloadMode::None, mode)
}

// ===========================================================================
// Release blocklist
// ===========================================================================

/// Active `ReleaseBlocklist` entries, indexed for O(1) candidate filtering.
#[derive(Debug, Clone, Default)]
pub struct Blocklist {
    info_hashes: HashSet<String>,
    guids: HashSet<String>,
}

impl Blocklist {
    /// Load every entry that has not expired.
    pub async fn load(db: &Database) -> Result<Self> {
        Self::load_at(db, Utc::now()).await
    }

    /// Load every entry that has not expired as of `now`.
    pub async fn load_at(db: &Database, now: DateTime<Utc>) -> Result<Self> {
        let rows = ReleaseBlocklist::query(db.pool())
            .filter(ReleaseBlocklistWhereInput::default())
            .fetch_all()
            .await
            .context("failed to query the release blocklist")?;

        let mut blocklist = Self::default();
        for row in rows {
            let expired = row
                .expires_at
                .as_deref()
                .and_then(|value| DateTime::parse_from_rfc3339(value).ok())
                .is_some_and(|expires| expires.with_timezone(&Utc) <= now);
            if expired {
                continue;
            }
            if let Some(hash) = row.info_hash {
                blocklist.info_hashes.insert(hash.to_ascii_lowercase());
            }
            if let Some(guid) = row.guid {
                blocklist.guids.insert(guid.to_ascii_lowercase());
            }
        }
        Ok(blocklist)
    }

    #[cfg(test)]
    pub(crate) fn block_info_hash(&mut self, info_hash: &str) {
        self.info_hashes.insert(info_hash.to_ascii_lowercase());
    }

    pub(crate) fn block_release(&mut self, info_hash: Option<&str>, guid: Option<&str>) {
        if let Some(hash) = info_hash {
            self.info_hashes.insert(hash.to_ascii_lowercase());
        }
        if let Some(guid) = guid {
            self.guids.insert(guid.to_ascii_lowercase());
        }
    }

    pub fn blocks_info_hash(&self, info_hash: &str) -> bool {
        self.info_hashes.contains(&info_hash.to_ascii_lowercase())
    }

    pub fn blocks_guid(&self, guid: &str) -> bool {
        self.guids.contains(&guid.to_ascii_lowercase())
    }

    pub fn blocks(&self, release: &SourceRelease) -> bool {
        release
            .info_hash
            .as_deref()
            .is_some_and(|hash| self.blocks_info_hash(hash))
            || self.guids.contains(&release.guid.to_ascii_lowercase())
    }

    pub fn is_empty(&self) -> bool {
        self.info_hashes.is_empty() && self.guids.is_empty()
    }
}

// ===========================================================================
// Search backoff state
// ===========================================================================

async fn find_map_setting(db: &Database, key: &str) -> Result<Option<AppSetting>> {
    Ok(AppSetting::query(db.pool())
        .filter(AppSettingWhereInput {
            key: Some(string_eq(key)),
            ..Default::default()
        })
        .fetch_all()
        .await
        .with_context(|| format!("failed to query the {key} setting"))?
        .into_iter()
        .next())
}

/// A `key -> RFC3339 time` map kept in an app setting (search backoff, opened notifications).
pub(crate) async fn load_time_map(db: &Database, key: &str) -> SearchState {
    match find_map_setting(db, key).await {
        Ok(Some(setting)) => serde_json::from_str(&setting.value).unwrap_or_else(|error| {
            warn!(
                setting = key,
                error = %error,
                "Auto-download: {key} is not valid JSON; starting from an empty map"
            );
            SearchState::new()
        }),
        Ok(None) => SearchState::new(),
        Err(error) => {
            warn!(
                setting = key,
                error = %error,
                "Auto-download: could not read {key}; starting from an empty map"
            );
            SearchState::new()
        }
    }
}

/// Save a time map, dropping entries older than the retention period.
pub(crate) async fn save_time_map(
    db: &Database,
    key: &str,
    description: &str,
    state: &SearchState,
) -> Result<()> {
    save_time_map_at(db, key, description, state, Utc::now()).await
}

/// [`save_time_map`] pruned relative to `now`.
pub(crate) async fn save_time_map_at(
    db: &Database,
    key: &str,
    description: &str,
    state: &SearchState,
    now: DateTime<Utc>,
) -> Result<()> {
    let cutoff = now - chrono::Duration::days(SEARCH_STATE_RETENTION_DAYS);
    let pruned: SearchState = state
        .iter()
        .filter(|(_, timestamp)| {
            DateTime::parse_from_rfc3339(timestamp)
                .map(|parsed| parsed.with_timezone(&Utc) >= cutoff)
                .unwrap_or(false)
        })
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    let value = serde_json::to_string(&pruned)?;

    match find_map_setting(db, key).await? {
        Some(existing) => {
            AppSetting::update_by_id(
                db,
                &existing.id,
                UpdateAppSettingInput {
                    value: Some(value),
                    ..Default::default()
                },
            )
            .await
            .with_context(|| format!("failed to update {key}"))?;
        }
        None => {
            AppSetting::insert(
                db,
                CreateAppSettingInput {
                    key: key.to_string(),
                    value,
                    description: Some(description.to_string()),
                    category: "auto_download".to_string(),
                },
            )
            .await
            .with_context(|| format!("failed to create {key}"))?;
        }
    }
    Ok(())
}

pub(crate) async fn load_search_state(db: &Database) -> SearchState {
    load_time_map(db, SEARCH_STATE_SETTING).await
}

pub(crate) async fn save_search_state_at(
    db: &Database,
    state: &SearchState,
    now: DateTime<Utc>,
) -> Result<()> {
    save_time_map_at(
        db,
        SEARCH_STATE_SETTING,
        "Auto-download hunt: last search time per wanted target",
        state,
        now,
    )
    .await
}

/// Clear a target's stored search backoff after a download fails so a subsequent retry is not
/// delayed behind the previous attempt's backoff window.
pub(crate) async fn clear_search_backoff_at(
    db: &Database,
    key: &str,
    now: DateTime<Utc>,
) -> Result<()> {
    let mut state = load_search_state(db).await;
    if state.remove(key).is_some() {
        save_search_state_at(db, &state, now).await?;
    }
    Ok(())
}

// ===========================================================================
// Shared discovery helpers
// ===========================================================================

/// Whether a torrent already exists for this wanted-target filter that isn't
/// in a terminal `failed` state and isn't blocklisted — used to avoid
/// re-grabbing an item on every tick while a previous grab is still in flight
/// or already satisfied it. A blocklisted torrent counts as resolved so the
/// retry sweep's re-hunt is not blocked by the very grab it just blocked.
async fn has_unresolved_torrent(
    db: &Database,
    filter: TorrentWhereInput,
    blocklist: &Blocklist,
) -> Result<bool> {
    // The same target grabbed over Usenet (Q172) is in flight just the same.
    let usenet = crate::graphql::entities::UsenetDownloadWhereInput {
        episode_id: filter.episode_id.clone(),
        movie_id: filter.movie_id.clone(),
        track_id: filter.track_id.clone(),
        show_id: filter.show_id.clone(),
        season: filter.season.clone(),
        audiobook_id: filter.audiobook_id.clone(),
        ..Default::default()
    };
    let rows: Vec<Torrent> = Torrent::query(db.pool()).filter(filter).fetch_all().await?;
    if rows.iter().any(|torrent| {
        torrent.post_process_status.as_deref() != Some("failed")
            && !blocklist.blocks_info_hash(&torrent.info_hash)
    }) {
        return Ok(true);
    }
    let downloads = crate::graphql::entities::UsenetDownload::query(db.pool())
        .filter(usenet)
        .fetch_all()
        .await?;
    Ok(downloads
        .iter()
        .any(|download| usenet_unresolved(download, blocklist)))
}

/// Whether a Usenet download still stands for its target: it has not failed, was not cancelled,
/// and its release is not blocklisted.
fn usenet_unresolved(
    download: &crate::graphql::entities::UsenetDownload,
    blocklist: &Blocklist,
) -> bool {
    download.state != crate::services::usenet::worker::STATE_FAILED
        && download.state != crate::services::usenet::worker::STATE_CANCELLED
        && download.post_process_status.as_deref() != Some("failed")
        && !download
            .source_guid
            .as_deref()
            .is_some_and(|guid| blocklist.blocks_guid(guid))
}

/// Guard before grabbing: returns true if an unresolved Torrent or UsenetDownload already exists
/// for `linkage` (preventing duplicate active jobs across protocols and restarts).
async fn has_active_job_for_linkage(
    db: &Database,
    linkage: &CandidateLinkage,
    blocklist: &Blocklist,
) -> Result<bool> {
    if let Some(episode_id) = &linkage.episode_id
        && has_unresolved_torrent(
            db,
            TorrentWhereInput {
                episode_id: Some(string_eq(episode_id)),
                ..Default::default()
            },
            blocklist,
        )
        .await?
    {
        return Ok(true);
    }
    if let (Some(show_id), Some(season)) = (&linkage.show_id, linkage.season)
        && has_unresolved_torrent(
            db,
            TorrentWhereInput {
                show_id: Some(string_eq(show_id)),
                season: Some(IntFilter {
                    eq: Some(season),
                    ..Default::default()
                }),
                ..Default::default()
            },
            blocklist,
        )
        .await?
    {
        return Ok(true);
    }
    if let Some(movie_id) = &linkage.movie_id {
        return has_unresolved_torrent(
            db,
            TorrentWhereInput {
                movie_id: Some(string_eq(movie_id)),
                ..Default::default()
            },
            blocklist,
        )
        .await;
    }
    if let Some(track_id) = &linkage.track_id {
        return has_unresolved_torrent(
            db,
            TorrentWhereInput {
                track_id: Some(string_eq(track_id)),
                ..Default::default()
            },
            blocklist,
        )
        .await;
    }
    if let Some(audiobook_id) = &linkage.audiobook_id {
        return has_unresolved_torrent(
            db,
            TorrentWhereInput {
                audiobook_id: Some(string_eq(audiobook_id)),
                ..Default::default()
            },
            blocklist,
        )
        .await;
    }
    Ok(false)
}

/// Timing of an item with a single release date (movies, albums, audiobooks): searchable from
/// that day on, always on the ordinary backoff. Movies carry only TMDB's primary release date, not
/// a digital one, so they get no grace period and no quick-retry window.
fn dated_timing(date: Option<&str>, now: DateTime<Utc>) -> Timing {
    classify_release(
        release_instant(date, None),
        now,
        Duration::zero(),
        Duration::zero(),
    )
}

fn not_yet(timing: Timing) -> bool {
    matches!(timing, Timing::NotYet { .. })
}

fn is_ignored(ignored: Option<bool>) -> bool {
    ignored.unwrap_or(false)
}

/// First four-digit year in a date-ish string (`2019-04-01` -> `2019`).
fn year_from_date(value: Option<&str>) -> Option<i32> {
    let value = value?;
    value.get(0..4)?.parse::<i32>().ok()
}

// ===========================================================================
// Candidate discovery: TV
// ===========================================================================

/// Flip `wanted = true` on rows that `ALL` mode implies are wanted, so the
/// stored status matches what the hunt is actually doing.
async fn mark_episode_wanted(db: &Database, episode: &Episode, show_name: &str) {
    if let Err(error) = Episode::update_by_id(
        db,
        &episode.id,
        UpdateEpisodeInput {
            wanted: Some(true),
            ..Default::default()
        },
    )
    .await
    {
        warn!(
            show = %show_name,
            episode = %format!("S{:02}E{:02}", episode.season, episode.episode),
            error = %error,
            "Auto-download: failed to mark episode wanted for its show's mode"
        );
    } else {
        info!(
            show = %show_name,
            episode = %format!("S{:02}E{:02}", episode.season, episode.episode),
            "Auto-download: marked missing aired episode wanted (mode ALL or FUTURE)"
        );
    }
}

fn episode_candidate(
    show: &Show,
    episode: &Episode,
    profile_override: Option<String>,
    timing: Timing,
    released_at: Option<DateTime<Utc>>,
) -> WantedCandidate {
    let term = format!(
        "{} S{:02}E{:02}",
        show.name, episode.season, episode.episode
    );
    WantedCandidate {
        label: format!("episode '{term}'"),
        library_id: show.library_id.clone(),
        match_title: WantedTitle::work(show.name.clone()),
        queries: vec![SourceQuery {
            query_type: QueryType::TvSearch,
            search_term: Some(term),
            season: Some(episode.season),
            episode: Some(episode.episode.to_string()),
            tvmaze_id: show.tvmaze_id,
            tmdb_id: show.tmdb_id,
            tvdb_id: show.tvdb_id,
            imdb_id: show.imdb_id.clone(),
            year: show.year,
            cache: true,
            ..Default::default()
        }],
        linkage: CandidateLinkage {
            episode_id: Some(episode.id.clone()),
            show_id: Some(show.id.clone()),
            ..Default::default()
        },
        quality_profile_override_id: profile_override,
        search_key: format!("episode:{}", episode.id),
        episode_count: 1,
        timing,
        released_at,
        expectation: Expectation::Episode {
            season: episode.season,
            episode: episode.episode,
        },
        feed_name: Some(show.name.clone()),
        fallbacks: Vec::new(),
    }
}

fn season_pack_candidate(
    show: &Show,
    season: i32,
    episode_count: i32,
    profile_override: Option<String>,
    fallbacks: Vec<WantedCandidate>,
) -> WantedCandidate {
    let padded = format!("{} S{:02}", show.name, season);
    let worded = format!("{} Season {}", show.name, season);
    let base = SourceQuery {
        query_type: QueryType::TvSearch,
        season: Some(season),
        episode: None,
        tvmaze_id: show.tvmaze_id,
        tmdb_id: show.tmdb_id,
        tvdb_id: show.tvdb_id,
        imdb_id: show.imdb_id.clone(),
        year: show.year,
        cache: true,
        ..Default::default()
    };
    WantedCandidate {
        label: format!("season pack '{padded}'"),
        library_id: show.library_id.clone(),
        match_title: WantedTitle::work(show.name.clone()),
        queries: vec![
            SourceQuery {
                search_term: Some(padded),
                ..base.clone()
            },
            SourceQuery {
                search_term: Some(worded),
                ..base
            },
        ],
        linkage: CandidateLinkage {
            show_id: Some(show.id.clone()),
            season: Some(season),
            ..Default::default()
        },
        quality_profile_override_id: profile_override,
        search_key: format!("show:{}:s{}", show.id, season),
        episode_count: episode_count.max(1),
        timing: Timing::Back,
        released_at: None,
        expectation: Expectation::SeasonPack { season },
        feed_name: Some(show.name.clone()),
        fallbacks,
    }
}

/// Whether a season should be hunted as a pack: at least
/// [`SEASON_PACK_MIN_MISSING`] missing episodes, or at least
/// [`SEASON_PACK_MISSING_RATIO`] of the season's aired episodes missing.
pub fn should_hunt_season_pack(missing: usize, aired: usize, allow_packs: bool) -> bool {
    if !allow_packs || missing == 0 {
        return false;
    }
    missing >= SEASON_PACK_MIN_MISSING
        || (aired > 0 && (missing as f64) >= (aired as f64) * SEASON_PACK_MISSING_RATIO)
}

async fn discover_episode_candidates(
    db: &Database,
    scope: &HuntScope,
    blocklist: &Blocklist,
    settings: &AutoDownloadSettings,
    now: DateTime<Utc>,
) -> Result<Vec<WantedCandidate>> {
    let mut filter = ShowWhereInput::default();
    if let Some(library_id) = &scope.library_id {
        filter.library_id = Some(string_eq(library_id));
    }
    if let Some(show_id) = &scope.show_id {
        filter.id = Some(string_eq(show_id));
    }
    let shows = Show::query(db.pool()).filter(filter).fetch_all().await?;

    let mut out = Vec::new();

    for show in shows {
        let (enabled, mode) = normalize_auto_download(show.auto_download, show.auto_download_mode);
        if !enabled && !scope.include_unwanted {
            tracing::debug!(
                show = %show.name,
                mode = %mode,
                "Auto-download: skipping show, auto-download mode is NONE"
            );
            continue;
        }

        let episodes = Episode::query(db.pool())
            .filter(EpisodeWhereInput {
                show_id: Some(string_eq(&show.id)),
                ..Default::default()
            })
            .fetch_all()
            .await?;

        let timing_of = |episode: &Episode| {
            classify_episode(
                episode.air_date.as_deref(),
                episode.air_stamp.as_deref(),
                now,
                settings,
            )
        };

        // Missing = no file, not ignored, aired and past its grace period for releases to appear.
        let missing: Vec<Episode> = episodes
            .iter()
            .filter(|episode| {
                episode.media_file_id.is_none()
                    && !is_ignored(episode.ignored)
                    && !not_yet(timing_of(episode))
            })
            .cloned()
            .collect();

        // ALL and FUTURE: every missing, aired episode the mode selects counts as wanted, and the
        // row is updated so status reflects that. A preview writes nothing.
        if marks_selected_wanted(mode) && scope.writes_wanted() {
            for episode in missing.iter().filter(|episode| {
                !episode.wanted && show_selects_episode(mode, show.monitor_from.as_deref(), episode)
            }) {
                mark_episode_wanted(db, episode, &show.name).await;
            }
        }

        let mut targets: Vec<Episode> = if scope.include_unwanted {
            missing.clone()
        } else {
            missing
                .iter()
                .filter(|episode| show_selects_episode(mode, show.monitor_from.as_deref(), episode))
                .cloned()
                .collect()
        };
        if let Some(season) = scope.season {
            targets.retain(|episode| episode.season == season);
        }
        if let Some(episode_id) = &scope.episode_id {
            targets.retain(|episode| episode.id == *episode_id);
        }
        if targets.is_empty() {
            continue;
        }

        let quality_profile = profile::resolve_profile(
            db,
            show.quality_profile_id.as_deref(),
            &show.library_id,
        )
        .await
        .unwrap_or_else(|error| {
            warn!(
                show = %show.name,
                error = %error,
                "Auto-download: failed to resolve quality profile; falling back to 'Any Quality'"
            );
            profile::builtin_any_profile()
        });

        let mut seasons: Vec<i32> = targets.iter().map(|episode| episode.season).collect();
        seasons.sort_unstable();
        seasons.dedup();

        for season in seasons {
            // A pack for this season is already downloading: leave the whole
            // season alone until it resolves.
            if has_unresolved_torrent(
                db,
                TorrentWhereInput {
                    show_id: Some(string_eq(&show.id)),
                    season: Some(IntFilter {
                        eq: Some(season),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                blocklist,
            )
            .await?
            {
                tracing::debug!(
                    show = %show.name,
                    season,
                    "Auto-download: a season pack is already in flight; skipping the season"
                );
                continue;
            }

            let season_targets: Vec<&Episode> = targets
                .iter()
                .filter(|episode| episode.season == season)
                .collect();
            let aired_in_season = episodes
                .iter()
                .filter(|episode| episode.season == season && !not_yet(timing_of(episode)))
                .count();

            let mut per_episode = Vec::new();
            for episode in &season_targets {
                if has_unresolved_torrent(
                    db,
                    TorrentWhereInput {
                        episode_id: Some(string_eq(&episode.id)),
                        ..Default::default()
                    },
                    blocklist,
                )
                .await?
                {
                    continue;
                }
                per_episode.push(episode_candidate(
                    &show,
                    episode,
                    show.quality_profile_id.clone(),
                    timing_of(episode),
                    release_instant(episode.air_date.as_deref(), episode.air_stamp.as_deref()),
                ));
            }

            if scope.episode_id.is_none()
                && should_hunt_season_pack(
                    season_targets.len(),
                    aired_in_season,
                    quality_profile.allow_season_packs,
                )
            {
                out.push(season_pack_candidate(
                    &show,
                    season,
                    aired_in_season.max(season_targets.len()) as i32,
                    show.quality_profile_id.clone(),
                    per_episode,
                ));
            } else {
                out.extend(per_episode);
            }
        }
    }

    Ok(out)
}

// ===========================================================================
// Candidate discovery: music
// ===========================================================================

async fn resolve_artist_name(db: &Database, album: &Album) -> Result<String> {
    let artists = Artist::query(db.pool())
        .filter(ArtistWhereInput {
            id: Some(string_eq(&album.artist_id)),
            ..Default::default()
        })
        .fetch_all()
        .await?;
    Ok(artists
        .into_iter()
        .next()
        .map(|artist| artist.name)
        .unwrap_or_else(|| album.name.clone()))
}

async fn discover_track_candidates(
    db: &Database,
    scope: &HuntScope,
    blocklist: &Blocklist,
    now: DateTime<Utc>,
) -> Result<Vec<WantedCandidate>> {
    let mut filter = AlbumWhereInput::default();
    if let Some(library_id) = &scope.library_id {
        filter.library_id = Some(string_eq(library_id));
    }
    if let Some(album_id) = &scope.album_id {
        filter.id = Some(string_eq(album_id));
    }
    if let Some(artist_id) = &scope.artist_id {
        filter.artist_id = Some(string_eq(artist_id));
    }
    let albums = Album::query(db.pool()).filter(filter).fetch_all().await?;

    let mut out = Vec::new();

    for album in albums {
        let (enabled, mode) =
            normalize_auto_download(album.auto_download, album.auto_download_mode);
        if !enabled && !scope.include_unwanted {
            continue;
        }
        let timing = dated_timing(album.release_date.as_deref(), now);
        if not_yet(timing) {
            continue;
        }

        let tracks = Track::query(db.pool())
            .filter(TrackWhereInput {
                album_id: Some(string_eq(&album.id)),
                media_file_id: Some(is_null()),
                ..Default::default()
            })
            .fetch_all()
            .await?;

        let missing: Vec<Track> = tracks
            .into_iter()
            .filter(|track| !is_ignored(track.ignored))
            .collect();

        if mode == AutoDownloadMode::All && scope.writes_wanted() {
            for track in missing.iter().filter(|track| !track.wanted) {
                if let Err(error) = Track::update_by_id(
                    db,
                    &track.id,
                    UpdateTrackInput {
                        wanted: Some(true),
                        ..Default::default()
                    },
                )
                .await
                {
                    warn!(
                        album = %album.name,
                        track = %track.title,
                        error = %error,
                        "Auto-download: failed to mark track wanted for ALL mode"
                    );
                }
            }
        }

        let targets: Vec<Track> = match mode {
            _ if scope.include_unwanted => missing,
            AutoDownloadMode::All => missing,
            _ => missing.into_iter().filter(|track| track.wanted).collect(),
        };
        if targets.is_empty() {
            continue;
        }

        let fallback_artist = resolve_artist_name(db, &album).await?;
        let album_year = album
            .year
            .or_else(|| year_from_date(album.release_date.as_deref()));

        for track in targets {
            if has_unresolved_torrent(
                db,
                TorrentWhereInput {
                    track_id: Some(string_eq(&track.id)),
                    ..Default::default()
                },
                blocklist,
            )
            .await?
            {
                continue;
            }

            let artist = track
                .artist_name
                .clone()
                .unwrap_or_else(|| fallback_artist.clone());
            // Per-track query only — never a whole-album search.
            let term = format!("{} {} {}", artist, album.name, track.title);
            out.push(WantedCandidate {
                label: format!("track '{term}'"),
                library_id: track.library_id.clone(),
                match_title: WantedTitle::Music {
                    artist: artist.clone(),
                    album: Some(album.name.clone()),
                    track: Some(track.title.clone()),
                },
                queries: vec![SourceQuery {
                    query_type: QueryType::MusicSearch,
                    search_term: Some(term),
                    artist: Some(artist),
                    album: Some(album.name.clone()),
                    year: album_year,
                    cache: true,
                    ..Default::default()
                }],
                linkage: CandidateLinkage {
                    track_id: Some(track.id.clone()),
                    album_id: Some(album.id.clone()),
                    ..Default::default()
                },
                quality_profile_override_id: album.quality_profile_id.clone(),
                search_key: format!("track:{}", track.id),
                episode_count: 1,
                timing,
                released_at: None,
                expectation: Expectation::Unchecked,
                feed_name: None,
                fallbacks: Vec::new(),
            });
        }
    }
    Ok(out)
}

// ===========================================================================
// Candidate discovery: audiobooks
// ===========================================================================

/// Audiobooks are searched (and grabbed) at the whole-book level, not
/// per-chapter: unlike TV/music, audiobook releases are essentially never
/// published as one-file-per-chapter torrents, so a per-chapter `SourceQuery`
/// would almost never match anything real. See `docs/design.md` Q52.
async fn discover_audiobook_candidates(
    db: &Database,
    scope: &HuntScope,
    blocklist: &Blocklist,
    now: DateTime<Utc>,
) -> Result<Vec<WantedCandidate>> {
    let mut filter = AudiobookWhereInput::default();
    if let Some(library_id) = &scope.library_id {
        filter.library_id = Some(string_eq(library_id));
    }
    if let Some(audiobook_id) = &scope.audiobook_id {
        filter.id = Some(string_eq(audiobook_id));
    }
    let audiobooks = Audiobook::query(db.pool())
        .filter(filter)
        .fetch_all()
        .await?;

    let mut out = Vec::new();

    for audiobook in audiobooks {
        let (enabled, mode) =
            normalize_auto_download(audiobook.auto_download, audiobook.auto_download_mode);
        if !enabled && !scope.include_unwanted {
            continue;
        }
        let timing = dated_timing(audiobook.published_date.as_deref(), now);
        if not_yet(timing) {
            continue;
        }

        let chapters = Chapter::query(db.pool())
            .filter(ChapterWhereInput {
                audiobook_id: Some(string_eq(&audiobook.id)),
                media_file_id: Some(is_null()),
                ..Default::default()
            })
            .fetch_all()
            .await?;

        let missing: Vec<Chapter> = chapters
            .into_iter()
            .filter(|chapter| !is_ignored(chapter.ignored))
            .collect();

        if mode == AutoDownloadMode::All && scope.writes_wanted() {
            for chapter in missing.iter().filter(|chapter| !chapter.wanted) {
                if let Err(error) = Chapter::update_by_id(
                    db,
                    &chapter.id,
                    UpdateChapterInput {
                        wanted: Some(true),
                        ..Default::default()
                    },
                )
                .await
                {
                    warn!(
                        audiobook = %audiobook.title,
                        chapter = chapter.chapter_number,
                        error = %error,
                        "Auto-download: failed to mark chapter wanted for ALL mode"
                    );
                }
            }
        }

        let has_target = match mode {
            _ if scope.include_unwanted => !missing.is_empty(),
            AutoDownloadMode::All => !missing.is_empty(),
            _ => missing.iter().any(|chapter| chapter.wanted),
        };
        if !has_target {
            continue;
        }

        if has_unresolved_torrent(
            db,
            TorrentWhereInput {
                audiobook_id: Some(string_eq(&audiobook.id)),
                ..Default::default()
            },
            blocklist,
        )
        .await?
        {
            continue;
        }

        let short = release_match::short_title(&audiobook.title);
        let term = match &audiobook.author_name {
            Some(author) => format!("{author} {short}"),
            None => short.clone(),
        };
        // Every spelling at each width: results are merged, so a wider term only adds choices, and
        // the ranking below still has to find a title close to what's wanted.
        let queries = release_match::book_search_ladder(
            &term,
            audiobook.author_name.as_deref(),
            &audiobook.title,
            audiobook.series_name.as_deref(),
        )
        .into_iter()
        .flat_map(|term| {
            let plain = release_match::without_apostrophes(&term);
            std::iter::once(term).chain(plain)
        })
        .map(|term| SourceQuery {
            query_type: QueryType::BookSearch,
            search_term: Some(term),
            title: Some(audiobook.title.clone()),
            author: audiobook.author_name.clone(),
            year: year_from_date(audiobook.published_date.as_deref()),
            cache: true,
            ..Default::default()
        })
        .collect();
        out.push(WantedCandidate {
            label: format!("audiobook '{term}'"),
            library_id: audiobook.library_id.clone(),
            match_title: WantedTitle::Book {
                title: audiobook.title.clone(),
                author: audiobook.author_name.clone(),
            },
            queries,
            linkage: CandidateLinkage {
                audiobook_id: Some(audiobook.id.clone()),
                ..Default::default()
            },
            quality_profile_override_id: audiobook.quality_profile_id.clone(),
            search_key: format!("audiobook:{}", audiobook.id),
            episode_count: 1,
            timing,
            released_at: None,
            expectation: Expectation::Unchecked,
            feed_name: None,
            fallbacks: Vec::new(),
        });
    }
    Ok(out)
}

// ===========================================================================
// Candidate discovery: movies
// ===========================================================================

async fn discover_movie_candidates(
    db: &Database,
    scope: &HuntScope,
    blocklist: &Blocklist,
    settings: &AutoDownloadSettings,
    now: DateTime<Utc>,
) -> Result<Vec<WantedCandidate>> {
    let mut filter = MovieWhereInput {
        monitored: (!scope.include_unwanted).then(|| bool_eq(true)),
        wanted: (!scope.include_unwanted).then(|| bool_eq(true)),
        ..Default::default()
    };
    if let Some(library_id) = &scope.library_id {
        filter.library_id = Some(string_eq(library_id));
    }
    if let Some(movie_id) = &scope.movie_id {
        filter.id = Some(string_eq(movie_id));
        // A targeted manual search must work even for a movie whose `wanted`
        // flag was cleared; `monitored` is still respected.
        filter.wanted = None;
    }
    let movies = Movie::query(db.pool()).filter(filter).fetch_all().await?;

    let mut out = Vec::new();

    for movie in movies {
        if is_ignored(movie.ignored) || movie.media_file_id.is_some() {
            continue;
        }
        let home_release = home_release_instant(
            movie.digital_release_date.as_deref(),
            movie.physical_release_date.as_deref(),
        );
        let timing = movie_timing(movie.release_date.as_deref(), home_release, now, settings);
        if not_yet(timing) {
            continue;
        }
        if has_unresolved_torrent(
            db,
            TorrentWhereInput {
                movie_id: Some(string_eq(&movie.id)),
                ..Default::default()
            },
            blocklist,
        )
        .await?
        {
            continue;
        }

        let term = match movie.year {
            Some(year) => format!("{} {}", movie.title, year),
            None => movie.title.clone(),
        };
        out.push(WantedCandidate {
            label: format!("movie '{term}'"),
            library_id: movie.library_id.clone(),
            match_title: WantedTitle::work_with_aliases(
                movie.title.clone(),
                std::slice::from_ref(&movie.original_title),
            ),
            queries: vec![SourceQuery {
                query_type: QueryType::MovieSearch,
                search_term: Some(term),
                imdb_id: movie.imdb_id.clone(),
                tmdb_id: movie.tmdb_id,
                year: movie
                    .year
                    .or_else(|| year_from_date(movie.release_date.as_deref())),
                cache: true,
                ..Default::default()
            }],
            linkage: CandidateLinkage {
                movie_id: Some(movie.id.clone()),
                ..Default::default()
            },
            quality_profile_override_id: movie.quality_profile_id.clone(),
            search_key: format!("movie:{}", movie.id),
            episode_count: 1,
            timing,
            released_at: home_release,
            expectation: Expectation::Movie {
                year: movie
                    .year
                    .or_else(|| year_from_date(movie.release_date.as_deref())),
            },
            feed_name: Some(movie.title.clone()),
            fallbacks: Vec::new(),
        });
    }
    Ok(out)
}

/// How many items the scope wants that are not out yet: episodes before their air time and grace
/// period, movies before their release. Discovery leaves these out; the scheduler searches them
/// once they are out, so a request that finds nothing to search now is waiting, not done. Shows
/// and movies only (albums and audiobooks are searched once their date has passed, with no
/// waiting state to report).
pub async fn count_upcoming(
    db: &Database,
    scope: &HuntScope,
    settings: &AutoDownloadSettings,
    now: DateTime<Utc>,
) -> Result<usize> {
    let mut upcoming = 0;
    if scope.wants_shows() {
        let mut filter = ShowWhereInput::default();
        if let Some(library_id) = &scope.library_id {
            filter.library_id = Some(string_eq(library_id));
        }
        if let Some(show_id) = &scope.show_id {
            filter.id = Some(string_eq(show_id));
        }
        for show in Show::query(db.pool()).filter(filter).fetch_all().await? {
            let (enabled, mode) =
                normalize_auto_download(show.auto_download, show.auto_download_mode);
            if !enabled {
                continue;
            }
            let episodes = Episode::query(db.pool())
                .filter(EpisodeWhereInput {
                    show_id: Some(string_eq(&show.id)),
                    ..Default::default()
                })
                .fetch_all()
                .await?;
            upcoming += episodes
                .iter()
                .filter(|episode| {
                    episode.media_file_id.is_none()
                        && !is_ignored(episode.ignored)
                        && (mode == AutoDownloadMode::All || episode.wanted)
                        && scope.season.is_none_or(|season| episode.season == season)
                        && scope
                            .episode_id
                            .as_deref()
                            .is_none_or(|id| episode.id == id)
                        && not_yet(classify_episode(
                            episode.air_date.as_deref(),
                            episode.air_stamp.as_deref(),
                            now,
                            settings,
                        ))
                })
                .count();
        }
    }
    if scope.wants_movies() {
        let mut filter = MovieWhereInput {
            monitored: Some(bool_eq(true)),
            wanted: Some(bool_eq(true)),
            ..Default::default()
        };
        if let Some(library_id) = &scope.library_id {
            filter.library_id = Some(string_eq(library_id));
        }
        if let Some(movie_id) = &scope.movie_id {
            filter.id = Some(string_eq(movie_id));
            filter.wanted = None;
        }
        for movie in Movie::query(db.pool()).filter(filter).fetch_all().await? {
            if is_ignored(movie.ignored) || movie.media_file_id.is_some() {
                continue;
            }
            let home_release = home_release_instant(
                movie.digital_release_date.as_deref(),
                movie.physical_release_date.as_deref(),
            );
            if not_yet(movie_timing(
                movie.release_date.as_deref(),
                home_release,
                now,
                settings,
            )) {
                upcoming += 1;
            }
        }
    }
    Ok(upcoming)
}

/// Everything the scope names that is wanted right now, with each target's timing and identity.
/// `now` and the settings are parameters so a pass is reproducible.
pub async fn discover_candidates(
    db: &Database,
    scope: &HuntScope,
    blocklist: &Blocklist,
    settings: &AutoDownloadSettings,
    now: DateTime<Utc>,
) -> Result<Vec<WantedCandidate>> {
    let mut out = Vec::new();
    if scope.wants_shows() {
        out.extend(discover_episode_candidates(db, scope, blocklist, settings, now).await?);
    }
    if scope.wants_albums() {
        out.extend(discover_track_candidates(db, scope, blocklist, now).await?);
    }
    if scope.wants_audiobooks() {
        out.extend(discover_audiobook_candidates(db, scope, blocklist, now).await?);
    }
    if scope.wants_movies() {
        out.extend(discover_movie_candidates(db, scope, blocklist, settings, now).await?);
    }
    Ok(out)
}

// ===========================================================================
// Grabbing
// ===========================================================================

/// What a grab needs: the database, the torrent client, and the services manager (to fetch a
/// `.torrent` file through a source's login).
#[derive(Clone)]
pub struct GrabEnv {
    pub db: Database,
    pub torrent: Arc<crate::services::torrent::TorrentService>,
    pub manager: Arc<ServicesManager>,
}

/// A release that was added to the download client as a new record.
#[derive(Debug, Clone)]
pub struct GrabbedRelease {
    pub info_hash: String,
    pub torrent_name: String,
    pub torrent_id: Option<String>,
}

/// Add `release` to the download client for `candidate`, stamping the wanted-target linkage and the
/// tracker's seeding floors. `Ok(None)` means the client already had that torrent.
///
/// A release with no magnet is fetched through its source first, as the manual add does: some
/// trackers only hand a `.torrent` file to a logged-in client and the torrent client has no login.
pub async fn grab_release(
    env: &GrabEnv,
    candidate: &WantedCandidate,
    release: &SourceRelease,
    feed_id: Option<&str>,
) -> Result<Option<GrabbedRelease>> {
    grab_release_with(env, candidate, release, feed_id, None).await
}

/// [`grab_release`] for a pack that should download only the files filling what is missing.
pub async fn grab_release_with(
    env: &GrabEnv,
    candidate: &WantedCandidate,
    release: &SourceRelease,
    feed_id: Option<&str>,
    wanted_files: Option<crate::services::torrent::partial::WantedFiles>,
) -> Result<Option<GrabbedRelease>> {
    let uri = release
        .magnet_uri
        .clone()
        .or_else(|| release.link.clone())
        .context("the release has neither a magnet URI nor a download link")?;
    if let Some(reason) = super::storage_capacity::download_refusal(&env.db, release.size).await {
        anyhow::bail!(reason);
    }
    // Protocol dispatch (Q172): a release from a Usenet indexer is an NZB for the news servers,
    // never something to hand the torrent client.
    if crate::services::usenet::grab::release_is_usenet(&env.manager, release).await {
        return grab_usenet(env, candidate, release).await;
    }

    let metadata = TorrentAddMetadata {
        library_id: Some(candidate.library_id.clone()),
        // A feed's guid is sometimes its download link, which carries the account's passkey.
        source_url: release
            .details
            .clone()
            .or_else(|| Some(release.guid.clone()))
            .map(|url| crate::services::redact::redact_url(&url, false)),
        source_indexer_id: release.source_id.clone(),
        source_feed_id: feed_id.map(ToString::to_string),
        episode_id: candidate.linkage.episode_id.clone(),
        movie_id: candidate.linkage.movie_id.clone(),
        track_id: candidate.linkage.track_id.clone(),
        chapter_id: candidate.linkage.chapter_id.clone(),
        show_id: candidate.linkage.show_id.clone(),
        album_id: candidate.linkage.album_id.clone(),
        audiobook_id: candidate.linkage.audiobook_id.clone(),
        wanted_files,
        link_site: None,
    };

    let actor = crate::services::torrent::system_auth_user();
    // A public torrent read before it was grabbed (Q99) is added from what was kept: no peer is
    // asked for its metadata again and no `.torrent` is fetched again (Q111). Its row still keeps a
    // magnet for restoring.
    let outcome = if let Some(stored) = inspect::stored_torrent(&env.db, release).await {
        tracing::debug!(
            candidate = %candidate.label,
            info_hash = %stored.info_hash,
            "Auto-download: adding '{}' from its kept metadata, without resolving it again",
            release.title
        );
        env.torrent
            .add_stored_torrent_for_actor_with_outcome(
                stored.torrent_file,
                stored.magnet,
                &actor,
                metadata,
            )
            .await
    } else {
        let file = match (release.magnet_uri.as_deref(), release.source_id.as_deref()) {
            (None, Some(source_id)) => {
                crate::services::graphql::entities::fetch_torrent_from_source(
                    &env.manager,
                    source_id,
                    &uri,
                )
                .await
                .map_err(redacted_error)?
            }
            _ => None,
        };
        match file {
            Some(bytes) => {
                env.torrent
                    .add_torrent_file_for_actor_with_outcome(bytes, &actor, metadata)
                    .await
            }
            None => {
                let mut metadata = metadata;
                if release.magnet_uri.is_none() {
                    metadata.link_site = crate::services::graphql::entities::release_link_site(
                        &env.manager,
                        &env.db,
                        release.source_id.as_deref(),
                        feed_id,
                    )
                    .await;
                }
                env.torrent
                    .add_magnet_for_actor_with_outcome(&uri, &actor, metadata)
                    .await
            }
        }
    }
    .map_err(redacted_error)?;
    if !outcome.created {
        tracing::debug!(
            candidate = %candidate.label,
            info_hash = %outcome.info.info_hash,
            "Auto-download: the download client already has this torrent; grab details unchanged"
        );
        return Ok(None);
    }
    let info = outcome.info;
    // Whatever was recommended for this target is settled now.
    super::recommend::forget_for_linkage(&env.db, &candidate.linkage).await;

    // Season (for packs) and the tracker's seeding floors are not carried by
    // `TorrentAddMetadata`; stamp them on the row the torrent service just created.
    let details = TorrentGrabDetails::from_release_limits(
        candidate.linkage.season,
        release.minimum_ratio,
        release.minimum_seed_time,
    );
    if let Err(error) = stamp_torrent_grab_details(&env.db, &info.info_hash, details).await {
        warn!(
            candidate = %candidate.label,
            info_hash = %info.info_hash,
            error = %error,
            "Auto-download: grabbed a release but could not stamp its grab details"
        );
    }
    let torrent_id = Torrent::query(env.db.pool())
        .filter(TorrentWhereInput {
            info_hash: Some(string_eq(&info.info_hash)),
            ..Default::default()
        })
        .fetch_all()
        .await
        .ok()
        .and_then(|rows| rows.into_iter().next())
        .map(|row| row.id);
    Ok(Some(GrabbedRelease {
        info_hash: info.info_hash,
        torrent_name: info.name,
        torrent_id,
    }))
}

/// Queue an NZB release for the Usenet worker, with the same linkage a torrent grab stamps.
/// `Ok(None)` means the same NZB is already queued or done.
async fn grab_usenet(
    env: &GrabEnv,
    candidate: &WantedCandidate,
    release: &SourceRelease,
) -> Result<Option<GrabbedRelease>> {
    let folders = env
        .torrent
        .client_readiness()
        .await
        .context("the download folder is not available")?;
    let reveal = crate::services::usenet::worker::reveal_from(&env.manager).await;
    let queued = crate::services::usenet::grab::queue_release(
        &env.manager,
        &env.db,
        &folders.download_dir,
        &candidate.library_id,
        &candidate.linkage,
        release,
        &reveal,
    )
    .await
    .map_err(redacted_error)?;
    let Some(queued) = queued else {
        tracing::debug!(
            candidate = %candidate.label,
            "Auto-download: this NZB is already queued or done; grab details unchanged"
        );
        return Ok(None);
    };
    super::recommend::forget_for_linkage(&env.db, &candidate.linkage).await;
    Ok(Some(GrabbedRelease {
        info_hash: format!("usenet:{}", queued.id),
        torrent_name: queued.name,
        torrent_id: None,
    }))
}

/// An error with any address in its text redacted: a failed grab of a feed item quotes the link,
/// which holds the account's passkey, and the message reaches logs and notifications.
fn redacted_error(error: impl std::fmt::Display) -> anyhow::Error {
    anyhow::anyhow!(crate::services::redact::redact_text(&format!("{error:#}")))
}

/// Whether a torrent still counts against the cap on automatic grabs: it is linked to a wanted
/// target, has not finished and has not failed.
pub fn counts_as_in_flight(torrent: &Torrent) -> bool {
    super::download_monitor::has_wanted_linkage(torrent)
        && torrent.completed_at.is_none()
        && torrent.post_process_status.as_deref() != Some("failed")
}

/// How many automatic grabs are downloading right now.
pub async fn count_in_flight(db: &Database) -> Result<usize> {
    let rows = Torrent::query(db.pool())
        .filter(TorrentWhereInput {
            completed_at: Some(graphql_orm::graphql::filters::DateFilter {
                is_null: Some(true),
                ..Default::default()
            }),
            ..Default::default()
        })
        .fetch_all()
        .await
        .context("failed to count automatic downloads in progress")?;
    let usenet = crate::graphql::entities::UsenetDownload::query(db.pool())
        .filter(crate::graphql::entities::UsenetDownloadWhereInput::default())
        .fetch_all()
        .await
        .context("failed to count Usenet downloads in progress")?;
    let usenet_in_flight = usenet
        .iter()
        .filter(|download| {
            crate::services::usenet::worker::is_active(&download.state)
                && (download.episode_id.is_some()
                    || download.movie_id.is_some()
                    || download.show_id.is_some()
                    || download.album_id.is_some()
                    || download.track_id.is_some()
                    || download.audiobook_id.is_some())
        })
        .count();
    Ok(rows
        .iter()
        .filter(|torrent| counts_as_in_flight(torrent))
        .count()
        + usenet_in_flight)
}

// ===========================================================================
// Search + decide
// ===========================================================================

struct HuntContext {
    env: GrabEnv,
    sources: Arc<crate::services::sources::manager::SourcesManager>,
    blocklist: Blocklist,
    trail: Trail,
    trigger: Trigger,
    /// Automatic grabs that may still start in this pass.
    budget: usize,
    /// `.torrent` downloads an inspection may make per hour (`hourly_search_budget`).
    fetches_per_hour: u32,
    /// Select only the files an inspected pack holds for what is missing.
    only_missing_files: bool,
    /// Whether at least one enabled news server can download NZB releases.
    usenet_ready: bool,
    /// Maximum automatic failure retries per target before stopping.
    max_retries_per_target: u32,
    /// Effective UTC clock for this pass.
    now: DateTime<Utc>,
    /// Persisted per-target failure reasons and bounded retry attempts.
    retry_state: RetryStateMap,
    retry_dirty: bool,
    /// Persisted clock-aware hourly search budget.
    search_budget: PersistedSearchBudget,
    /// Optional cancellation signal (e.g. shutdown or cancelled pass).
    cancel: Option<CancellationToken>,
    /// Search keys not searched after all (the hourly budget was used up): their backoff is not
    /// spent, so they are tried again on the next tick.
    unsearched: Vec<String>,
}

impl HuntContext {
    fn is_cancelled(&self) -> bool {
        self.cancel
            .as_ref()
            .is_some_and(CancellationToken::is_cancelled)
    }
}

/// What searching the sources for one candidate turned up.
#[derive(Default, Clone)]
pub struct Collected {
    pub releases: Vec<SourceRelease>,
    /// Distinct releases returned, blocklisted ones included.
    pub seen: usize,
    pub blocklisted: usize,
    /// How many sources could take the search.
    pub sources: usize,
    pub errors: Vec<String>,
}

/// Run every query variant for a candidate and merge the results,
/// de-duplicating on info hash (falling back to guid) and dropping
/// blocklisted releases.
///
/// Hunt passes already enforce per-target search backoff and the hourly search budget, so they
/// bypass `SourcesManager`'s short wall-clock cache — ensuring retries after a failed release and
/// due scheduled passes always see newly posted alternatives.
async fn collect_releases(ctx: &HuntContext, candidate: &WantedCandidate) -> Collected {
    collect_releases_with_usenet(
        &ctx.sources,
        &ctx.blocklist,
        candidate,
        ctx.usenet_ready,
        true,
    )
    .await
}

/// [`collect_releases`] without a hunt around it: the recommender searches the same way.
pub async fn collect_releases_from(
    sources: &crate::services::sources::manager::SourcesManager,
    blocklist: &Blocklist,
    candidate: &WantedCandidate,
) -> Collected {
    collect_releases_with_usenet(sources, blocklist, candidate, true, false).await
}

async fn collect_releases_with_usenet(
    sources: &crate::services::sources::manager::SourcesManager,
    blocklist: &Blocklist,
    candidate: &WantedCandidate,
    usenet_ready: bool,
    bypass_cache: bool,
) -> Collected {
    let mut seen: HashSet<String> = HashSet::new();
    let mut collected = Collected::default();
    for query in &candidate.queries {
        let mut query = query.clone();
        if bypass_cache {
            query.cache = false;
        }
        let results = sources.search_all(&query).await;
        let mut usable_sources = 0usize;
        for result in results {
            if !usenet_ready
                && sources.get_source(&result.source_id).is_some_and(|source| {
                    source.source_type() == crate::services::sources::SourceType::UsenetIndexer
                })
            {
                continue;
            }
            usable_sources += 1;
            if let Some(error) = &result.error {
                let error = format!("{}: {error}", result.source_name);
                if !collected.errors.contains(&error) {
                    collected.errors.push(error);
                }
            }
            for release in result.releases {
                // Only a person can sort out a pack, an ebook is never what was wanted, and neither
                // is another book of the series.
                if candidate.linkage.audiobook_id.is_some()
                    && (release_match::book_pack_hint(&release.title).is_some()
                        || query.title.as_deref().is_some_and(|title| {
                            release_match::release_relevance(
                                &release.title,
                                &release_match::BookFacts {
                                    title: title.to_string(),
                                    author: query.author.clone(),
                                    ..Default::default()
                                },
                                None,
                            )
                            .1
                            .is_some()
                        })
                        || release_match::classify_book_release(
                            &release.title,
                            &release.categories,
                            release.size,
                            None,
                        )
                        .0 == release_match::ReleaseFormat::Ebook)
                {
                    continue;
                }
                let key = release
                    .info_hash
                    .clone()
                    .unwrap_or_else(|| release.guid.clone())
                    .to_ascii_lowercase();
                if !seen.insert(key) {
                    continue;
                }
                collected.seen += 1;
                if blocklist.blocks(&release) {
                    collected.blocklisted += 1;
                    tracing::debug!(
                        candidate = %candidate.label,
                        release = %release.title,
                        "Auto-download: skipping blocklisted release"
                    );
                    continue;
                }
                collected.releases.push(release);
            }
        }
        collected.sources = collected.sources.max(usable_sources);
    }
    collected
}

/// Releases that are what the candidate asked for, plus how many were not and one example why.
/// A search can return the neighbours of what was asked for (the next episode, last year's remake).
pub fn verify_releases(
    candidate: &WantedCandidate,
    releases: Vec<SourceRelease>,
    strict: bool,
) -> (Vec<SourceRelease>, usize, Option<String>) {
    let mut kept = Vec::new();
    let mut wrong = 0;
    let mut example = None;
    for release in releases {
        let parsed = scoring::parse_release(&release.title);
        let mismatch = candidate
            .expectation
            .mismatch(&parsed, strict)
            .or_else(|| candidate.expectation.title_mismatch(&release.title, strict));
        match mismatch {
            None => kept.push(release),
            Some(reason) => {
                wrong += 1;
                example.get_or_insert_with(|| format!("'{}' is {reason}", release.title));
            }
        }
    }
    (kept, wrong, example)
}

/// Everything known about why a search took nothing.
#[derive(Debug, Default, Clone)]
pub struct NoGrabFacts {
    pub sources: usize,
    pub errors: Vec<String>,
    pub seen: usize,
    pub blocklisted: usize,
    pub wrong_target: usize,
    pub wrong_example: Option<String>,
    pub too_different: usize,
    /// One release turned down for naming another title, and why.
    pub too_different_example: Option<String>,
    pub below_profile: usize,
    pub profile: String,
    pub profile_reasons: Vec<String>,
}

/// One line saying why nothing was grabbed: no release, below the profile, blocklisted, or the
/// wrong episode/season/year.
pub fn describe_no_grab(facts: &NoGrabFacts) -> String {
    if facts.sources == 0 {
        let mut text = "no source can take this search; add or enable one in Settings".to_string();
        if !facts.errors.is_empty() {
            text = format!("{text} ({})", facts.errors.join("; "));
        }
        return text;
    }
    if facts.seen == 0 {
        return if facts.errors.is_empty() {
            format!("no release found on {} source(s)", facts.sources)
        } else {
            format!(
                "no release found; {} source error(s): {}",
                facts.errors.len(),
                facts.errors.join("; ")
            )
        };
    }
    let mut parts = Vec::new();
    if facts.blocklisted > 0 {
        parts.push(format!("{} blocklisted", facts.blocklisted));
    }
    if facts.wrong_target > 0 {
        parts.push(format!(
            "{} for something else{}",
            facts.wrong_target,
            facts
                .wrong_example
                .as_deref()
                .map(|example| format!(" (e.g. {example})"))
                .unwrap_or_default()
        ));
    }
    if facts.too_different > 0 {
        parts.push(format!(
            "{} named after a different title{}",
            facts.too_different,
            facts
                .too_different_example
                .as_deref()
                .map(|example| format!(" (e.g. {example})"))
                .unwrap_or_default()
        ));
    }
    if facts.below_profile > 0 {
        parts.push(format!(
            "{} below the '{}' profile{}",
            facts.below_profile,
            facts.profile,
            if facts.profile_reasons.is_empty() {
                String::new()
            } else {
                format!(" ({})", facts.profile_reasons.join("; "))
            }
        ));
    }
    format!(
        "{} release(s) found, none usable: {}",
        facts.seen,
        parts.join(", ")
    )
}

/// Why the releases the profile turned down were turned down.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProfileRejections {
    /// Named after a different title.
    pub too_different: usize,
    /// One of those, as `'title' names 'x', not 'y' (...)`.
    pub too_different_example: Option<String>,
    /// Below the quality profile.
    pub below: usize,
    /// The most common reasons for the latter.
    pub reasons: Vec<String>,
}

/// Why each release the profile turned down was turned down: how many named a different title
/// (with one example), how many were below the profile, and the most common reasons for the latter.
pub fn explain_profile_rejections(
    match_title: &WantedTitle,
    releases: &[SourceRelease],
    quality_profile: &QualityProfile,
    episode_count: i32,
) -> ProfileRejections {
    let mut too_different = 0;
    let mut too_different_example = None;
    let mut below = 0;
    let mut tally: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    for release in releases {
        if let Some(reason) = match_title.mismatch(&release.title) {
            too_different += 1;
            too_different_example.get_or_insert_with(|| format!("'{}' {reason}", release.title));
            continue;
        }
        let parsed = scoring::parse_release(&release.title);
        let facts = profile::ReleaseFacts::from_release(release, episode_count);
        let (verdict, reasons) = profile::match_release(&parsed, quality_profile, &facts);
        if verdict == profile::ProfileMatch::Rejected {
            below += 1;
            for reason in reasons {
                *tally.entry(reason).or_default() += 1;
            }
        }
    }
    let mut ranked: Vec<(String, usize)> = tally.into_iter().collect();
    ranked.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    let reasons = ranked
        .into_iter()
        .take(2)
        .map(|(reason, _)| reason)
        .collect();
    ProfileRejections {
        too_different,
        too_different_example,
        below,
        reasons,
    }
}

async fn resolve_candidate_profile(
    ctx: &HuntContext,
    candidate: &WantedCandidate,
) -> QualityProfile {
    match profile::resolve_profile(
        &ctx.env.db,
        candidate.quality_profile_override_id.as_deref(),
        &candidate.library_id,
    )
    .await
    {
        Ok(resolved) => resolved,
        Err(error) => {
            warn!(
                candidate = %candidate.label,
                error = %error,
                "Auto-download: failed to resolve quality profile; falling back to 'Any Quality'"
            );
            profile::builtin_any_profile()
        }
    }
}

/// Whether a search with no result opens a "Waiting for …" notification. Everything does except the
/// long tail, back-catalogue episodes and individual tracks (a manual search always does): a first
/// sweep of a show with two hundred missing old episodes must not open two hundred notifications.
fn opens_notification(candidate: &WantedCandidate, trigger: &Trigger, now: DateTime<Utc>) -> bool {
    super::auto_trail::opens_waiting(
        trigger,
        candidate.linkage.track_id.is_some(),
        candidate.timing,
        matches!(
            candidate.expectation,
            Expectation::Episode { .. } | Expectation::SeasonPack { .. }
        ),
        candidate.released_at,
        now,
    )
}

/// The release a candidate would be taken as, from what was collected: verified to be the right
/// episode, season or year, then filtered and ranked by the quality profile. `strict` refuses a title
/// that does not say which episode or year it is (feeds and season-wide results); a search narrowed to
/// one episode may keep one that does not. On `Err`, everything known about why nothing was taken.
///
/// The hunt grabs what this returns and the recommender only shows it, so a recommendation is what
/// automatic downloading would take.
pub fn pick_for_candidate(
    candidate: &WantedCandidate,
    collected: &Collected,
    quality_profile: &QualityProfile,
    strict: bool,
) -> Result<scoring::ScoredRelease, Box<NoGrabFacts>> {
    rank_for_candidate(candidate, collected, quality_profile, strict).map(|ranked| {
        ranked
            .into_iter()
            .next()
            .expect("a successful ranking is never empty")
    })
}

/// Every release the profile accepts for a candidate, best first. [`pick_for_candidate`] is its
/// first. The recommender looks further down the list (the smallest release at the best quality).
pub fn rank_for_candidate(
    candidate: &WantedCandidate,
    collected: &Collected,
    quality_profile: &QualityProfile,
    strict: bool,
) -> Result<Vec<scoring::ScoredRelease>, Box<NoGrabFacts>> {
    let (verified, wrong_target, wrong_example) =
        verify_releases(candidate, collected.releases.clone(), strict);
    let ranked = profile::filter_and_rank(
        &candidate.match_title,
        verified.clone(),
        quality_profile,
        candidate.episode_count,
    );
    if !ranked.is_empty() {
        return Ok(ranked);
    }
    let rejections = explain_profile_rejections(
        &candidate.match_title,
        &verified,
        quality_profile,
        candidate.episode_count,
    );
    Err(Box::new(NoGrabFacts {
        sources: collected.sources,
        errors: collected.errors.clone(),
        seen: collected.seen,
        blocklisted: collected.blocklisted,
        wrong_target,
        wrong_example,
        too_different: rejections.too_different,
        too_different_example: rejections.too_different_example,
        below_profile: rejections.below,
        profile: quality_profile.name.clone(),
        profile_reasons: rejections.reasons,
    }))
}

/// Most releases of one target looked into before a grab.
pub const INSPECT_PER_TARGET: usize = 3;

/// What a candidate's files must hold, when the hunt looks into its releases: a season pack's
/// missing episodes. Other targets are grabbed by name (a single episode, a movie, a track, a
/// book): looking into each would cost a request or a magnet resolution per grab.
pub fn contents_wanted(candidate: &WantedCandidate) -> Option<WantedItems> {
    let Expectation::SeasonPack { season } = candidate.expectation else {
        return None;
    };
    let episodes: Vec<(i32, i32)> = candidate
        .fallbacks
        .iter()
        .filter_map(|fallback| match fallback.expectation {
            Expectation::Episode { season, episode } => Some((season, episode)),
            _ => None,
        })
        .collect();
    (!episodes.is_empty()).then(|| WantedItems::Episodes {
        show: candidate.match_title.clone(),
        episodes,
        default_season: Some(season),
    })
}

/// Maximum distinct releases attempted for one target inside a single hunt pass.
const MAX_GRAB_ATTEMPTS_PER_PASS: usize = 3;

/// Order eligible releases to attempt for `candidate`.
///
/// For season packs, inspects up to [`INSPECT_PER_TARGET`] releases and ranks verified packs
/// before unread packs (e.g. NZBs or uninspectable packs); returns `Err` when every inspected
/// pack was turned down by its files. For single-item targets, returns every ranked release so an
/// unavailable or corrupt top release can fall through to eligible alternatives.
async fn choose_candidates_by_contents(
    ctx: &HuntContext,
    candidate: &WantedCandidate,
    ranked: Vec<scoring::ScoredRelease>,
) -> Result<Vec<(scoring::ScoredRelease, Option<WantedFiles>)>, String> {
    let Some(items) = contents_wanted(candidate) else {
        let out: Vec<_> = ranked.into_iter().map(|scored| (scored, None)).collect();
        if out.is_empty() {
            return Err("nothing usable".to_string());
        }
        return Ok(out);
    };
    let mut checked: Vec<(scoring::ScoredRelease, ContentsVerdict)> = Vec::new();
    let mut unread: Vec<scoring::ScoredRelease> = Vec::new();
    let mut turned_down: Vec<String> = Vec::new();
    for scored in ranked.into_iter().take(INSPECT_PER_TARGET) {
        if ctx.is_cancelled() {
            break;
        }
        // An NZB has no torrent metadata to read: it is taken on its title, like an unread pack.
        if crate::services::usenet::grab::is_usenet_release(&ctx.sources, &scored.release) {
            unread.push(scored);
            continue;
        }
        match inspect::inspect_release(
            &ctx.env.manager,
            &ctx.env.db,
            &scored.release,
            ctx.fetches_per_hour,
        )
        .await
        {
            inspect::Inspection::Known(contents) => {
                let verdict = judge::judge(&contents, &items);
                if let Some(why) = &verdict.reject {
                    info!(
                        candidate = %candidate.label,
                        release = %scored.release.title,
                        "Auto-download: turned down '{}' for {}: {why}",
                        scored.release.title,
                        candidate.label
                    );
                    turned_down.push(format!("'{}' {why}", scored.release.title));
                    continue;
                }
                checked.push((scored, verdict));
            }
            inspect::Inspection::Unavailable(why) => {
                tracing::debug!(
                    candidate = %candidate.label,
                    release = %scored.release.title,
                    "Auto-download: could not look into '{}': {why}",
                    scored.release.title
                );
                unread.push(scored);
            }
        }
    }
    // More of what is missing wins; between equals, bundled subtitles are the tiebreak (Q114).
    checked.sort_by(|(_, a), (_, b)| {
        b.covers
            .len()
            .cmp(&a.covers.len())
            .then_with(|| (!b.subtitle_languages.is_empty()).cmp(&!a.subtitle_languages.is_empty()))
    });
    let mut choices: Vec<(scoring::ScoredRelease, Option<WantedFiles>)> = Vec::new();
    for (scored, verdict) in checked {
        if let Some(note) = &verdict.note {
            info!(
                candidate = %candidate.label,
                release = %scored.release.title,
                "Auto-download: '{}' {note}",
                scored.release.title
            );
        }
        let files = (ctx.only_missing_files && !verdict.files.is_empty())
            .then(|| WantedFiles::exactly(verdict.files));
        choices.push((scored, files));
    }
    for scored in unread {
        choices.push((scored, None));
    }
    if !choices.is_empty() {
        return Ok(choices);
    }
    Err(format!(
        "{} release(s) turned down by their files: {}",
        turned_down.len(),
        turned_down.join("; ")
    ))
}

/// Record a permanently broken release on `ReleaseBlocklist` (idempotently) and in memory so
/// neither this pass nor a pass after restart tries it again.
async fn blocklist_broken_grab(
    ctx: &mut HuntContext,
    candidate: &WantedCandidate,
    release: &SourceRelease,
    reason: &str,
) {
    let info_hash = release
        .info_hash
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToString::to_string);
    let guid = crate::services::usenet::grab::storable_guid(&release.guid);
    if info_hash.is_none() && guid.is_none() {
        return;
    }
    if ctx.blocklist.blocks(release) {
        return;
    }
    ctx.blocklist
        .block_release(info_hash.as_deref(), guid.as_deref());
    let result = ReleaseBlocklist::insert(
        &ctx.env.db,
        crate::graphql::entities::CreateReleaseBlocklistInput {
            info_hash,
            guid,
            title: release.title.clone(),
            source_id: release.source_id.clone(),
            reason: format!(
                "grab_failed: {}",
                crate::services::redact::redact_text(reason)
            ),
            show_id: candidate.linkage.show_id.clone(),
            movie_id: candidate.linkage.movie_id.clone(),
            album_id: candidate.linkage.album_id.clone(),
            audiobook_id: candidate.linkage.audiobook_id.clone(),
            expires_at: None,
        },
    )
    .await;
    if let Err(error) = result {
        warn!(
            candidate = %candidate.label,
            release = %release.title,
            error = %error,
            "Auto-download: could not persist blocklist row for failed grab"
        );
    }
}

/// The releases to choose from for a candidate.
///
/// The air-time pass (Q113) tries the owner's feed catalogue first and asks the indexers only when
/// it holds nothing acceptable. Every automatic pass (`Sweep`, `AirTime`, `Retry`) respects the
/// persisted clock-aware hourly search budget (`None` when exhausted); a manual search requested
/// by a person is exempt.
async fn collect_for_trigger(
    ctx: &mut HuntContext,
    candidate: &WantedCandidate,
    quality_profile: &QualityProfile,
) -> Option<Collected> {
    let requests = candidate.queries.len().max(1) as u32;
    if ctx.trigger == Trigger::Manual {
        return Some(collect_releases(ctx, candidate).await);
    }
    if ctx.trigger == Trigger::AirTime {
        let mut collected =
            super::recommend::catalogue_for_candidate(&ctx.env.db, candidate, &ctx.blocklist).await;
        // Feeds list everything: a title must say which episode or year it is.
        if !collected.releases.is_empty()
            && rank_for_candidate(candidate, &collected, quality_profile, true).is_ok()
        {
            tracing::debug!(
                candidate = %candidate.label,
                "Auto-download: the feed catalogue already lists a release for {}; no search needed",
                candidate.label
            );
            return Some(collected);
        }
        if !ctx
            .search_budget
            .try_take(requests, ctx.fetches_per_hour, ctx.now)
        {
            return None;
        }
        super::recommend::merge_collected(&mut collected, collect_releases(ctx, candidate).await);
        return Some(collected);
    }
    if !ctx
        .search_budget
        .try_take(requests, ctx.fetches_per_hour, ctx.now)
    {
        return None;
    }
    Some(collect_releases(ctx, candidate).await)
}

/// Search for and grab the best release for one candidate, retrying eligible ranked alternatives
/// if the top release fails to grab. Returns `Ok(true)` when a release was grabbed.
async fn try_candidate(
    ctx: &mut HuntContext,
    candidate: &WantedCandidate,
    summary: &mut AutoDownloadRunSummary,
    next_search: Option<DateTime<Utc>>,
) -> Result<bool> {
    if ctx.is_cancelled() {
        ctx.unsearched.push(candidate.search_key.clone());
        return Ok(false);
    }
    let quality_profile = resolve_candidate_profile(ctx, candidate).await;
    let Some(collected) = collect_for_trigger(ctx, candidate, &quality_profile).await else {
        // Out of the hourly budget: not searched, so it is searched again once the budget frees up.
        ctx.unsearched.push(candidate.search_key.clone());
        summary.budget_skipped += 1;
        tracing::debug!(
            candidate = %candidate.label,
            trigger = ctx.trigger.tag(),
            "Auto-download: not searching {} now, the hourly search budget is used up",
            candidate.label
        );
        return Ok(false);
    };
    summary.searched += 1;

    // A search narrowed by season and episode may return a title that does not say which episode
    // it is; one that names another episode is never accepted.
    let ranked = match rank_for_candidate(candidate, &collected, &quality_profile, false) {
        Ok(ranked) => ranked,
        Err(facts) => {
            let why = describe_no_grab(&facts);
            if facts.sources == 0 {
                summary.no_source += 1;
            } else if facts.seen == 0 {
                summary.unavailable += 1;
            } else {
                summary.filtered += 1;
            }
            summary.note_reason(&candidate.label, &why);
            info!(
                candidate = %candidate.label,
                trigger = ctx.trigger.tag(),
                profile = %quality_profile.name,
                "Auto-download: searched for {}, nothing taken: {why}",
                candidate.label
            );
            ctx.trail
                .waiting_at(
                    &candidate.library_id,
                    &candidate.label,
                    &why,
                    next_search,
                    &ctx.trigger,
                    opens_notification(candidate, &ctx.trigger, ctx.now),
                    ctx.now,
                )
                .await;
            return Ok(false);
        }
    };

    // A pack is looked into before it is grabbed: its files must be the show's and hold what is
    // missing (Q100).
    let choices = match choose_candidates_by_contents(ctx, candidate, ranked).await {
        Ok(choices) => choices,
        Err(why) => {
            summary.filtered += 1;
            summary.note_reason(&candidate.label, &why);
            info!(
                candidate = %candidate.label,
                trigger = ctx.trigger.tag(),
                "Auto-download: searched for {}, nothing taken: {why}",
                candidate.label
            );
            ctx.trail
                .waiting_at(
                    &candidate.library_id,
                    &candidate.label,
                    &why,
                    next_search,
                    &ctx.trigger,
                    opens_notification(candidate, &ctx.trigger, ctx.now),
                    ctx.now,
                )
                .await;
            return Ok(false);
        }
    };

    // Guard against duplicate active grabs across protocols (torrent + Usenet) before queueing.
    if has_active_job_for_linkage(&ctx.env.db, &candidate.linkage, &ctx.blocklist).await? {
        summary.already_queued += 1;
        tracing::debug!(
            candidate = %candidate.label,
            "Auto-download: skipping grab for {}, an active download already exists",
            candidate.label
        );
        return Ok(false);
    }

    let is_automatic = ctx.trigger != Trigger::Manual;
    let max_attempts = if is_automatic {
        let remaining = ctx
            .retry_state
            .remaining_attempts(&candidate.search_key, ctx.max_retries_per_target)
            as usize;
        remaining.clamp(1, MAX_GRAB_ATTEMPTS_PER_PASS)
    } else {
        MAX_GRAB_ATTEMPTS_PER_PASS
    };

    let mut grab_attempts = 0usize;
    let mut had_storage_refusal = false;
    let mut had_missing_link = false;

    for (best, wanted_files) in choices {
        if ctx.is_cancelled() {
            break;
        }
        let release = best.release;
        if ctx.blocklist.blocks(&release) {
            continue;
        }
        if release.magnet_uri.is_none() && release.link.is_none() {
            had_missing_link = true;
            warn!(
                candidate = %candidate.label,
                release = %release.title,
                "Auto-download: candidate release had neither a magnet URI nor a download link; trying next alternative"
            );
            summary.note_reason(
                &candidate.label,
                &format!("'{}' has no magnet or download link", release.title),
            );
            continue;
        }

        // The download folder's disk is critically low and this would not fit (Q146): try a
        // smaller alternative without counting it as a failed release.
        if let Some(reason) =
            super::storage_capacity::download_refusal(&ctx.env.db, release.size).await
        {
            had_storage_refusal = true;
            summary.note_reason(&candidate.label, &reason);
            info!(
                candidate = %candidate.label,
                release = %release.title,
                "Auto-download: not grabbing '{}' for {}: {reason}",
                release.title,
                candidate.label
            );
            continue;
        }

        if grab_attempts >= max_attempts {
            break;
        }
        grab_attempts += 1;

        match grab_release_with(&ctx.env, candidate, &release, None, wanted_files).await {
            Ok(Some(grabbed)) => {
                if ctx.retry_state.clear(&candidate.search_key) {
                    ctx.retry_dirty = true;
                }
                summary.grabbed += 1;
                ctx.budget = ctx.budget.saturating_sub(1);
                info!(
                    candidate = %candidate.label,
                    trigger = ctx.trigger.tag(),
                    torrent = %grabbed.torrent_name,
                    release = %release.title,
                    source = release.source_name.as_deref().unwrap_or("unknown"),
                    seeders = release.seeders.unwrap_or(0),
                    profile = %quality_profile.name,
                    "Auto-download: grabbed release '{}' for {}",
                    release.title,
                    candidate.label
                );
                ctx.trail
                    .grabbed(&GrabRecord {
                        library_id: &candidate.library_id,
                        label: &candidate.label,
                        release: &release.title,
                        source: release.source_name.as_deref(),
                        profile: &quality_profile.name,
                        trigger: &ctx.trigger,
                        torrent_id: grabbed.torrent_id.as_deref(),
                    })
                    .await;
                return Ok(true);
            }
            Ok(None) => {
                summary.already_queued += 1;
                ctx.trail
                    .waiting_at(
                        &candidate.library_id,
                        &candidate.label,
                        &format!("'{}' is already in the download client", release.title),
                        next_search,
                        &ctx.trigger,
                        true,
                        ctx.now,
                    )
                    .await;
                return Ok(false);
            }
            Err(error) => {
                let error_text = error.to_string();
                warn!(
                    error = %error_text,
                    candidate = %candidate.label,
                    release = %release.title,
                    attempt = grab_attempts,
                    "Auto-download: grab of '{}' for {} failed",
                    release.title,
                    candidate.label
                );
                summary.failed += 1;
                summary
                    .errors
                    .push(format!("{}: {}", candidate.label, error_text));
                if is_permanent_grab_error(&error_text) {
                    blocklist_broken_grab(ctx, candidate, &release, &error_text).await;
                }
                let updated = ctx
                    .retry_state
                    .record_failure(
                        &candidate.search_key,
                        Some(&release.title),
                        &error_text,
                        ctx.max_retries_per_target,
                        ctx.now,
                    )
                    .clone();
                ctx.retry_dirty = true;
                if is_automatic && updated.exhausted {
                    ctx.trail
                        .retries_exhausted(
                            &candidate.library_id,
                            &candidate.label,
                            updated.attempts,
                            ctx.max_retries_per_target,
                            &updated.last_reason,
                        )
                        .await;
                    break;
                }
                ctx.trail
                    .grab_failed(
                        &candidate.library_id,
                        &candidate.label,
                        &release.title,
                        &error_text,
                    )
                    .await;
            }
        }
    }

    if grab_attempts == 0 {
        if had_storage_refusal {
            summary.storage_refused += 1;
            let why = summary
                .reasons
                .last()
                .cloned()
                .unwrap_or_else(|| "insufficient download disk space".to_string());
            ctx.trail
                .waiting_at(
                    &candidate.library_id,
                    &candidate.label,
                    &why,
                    next_search,
                    &ctx.trigger,
                    true,
                    ctx.now,
                )
                .await;
        } else if had_missing_link {
            summary.filtered += 1;
            ctx.trail
                .waiting_at(
                    &candidate.library_id,
                    &candidate.label,
                    "no candidate release had a magnet or download link",
                    next_search,
                    &ctx.trigger,
                    true,
                    ctx.now,
                )
                .await;
        }
    }
    Ok(false)
}

/// The candidates the air-time pass looks at: targets still on the quick-retry schedule. A season
/// pack is left to the full sweep, but its per-episode fallbacks that are fresh are searched.
pub fn fresh_targets(candidates: Vec<WantedCandidate>) -> Vec<WantedCandidate> {
    let mut out = Vec::new();
    for candidate in candidates {
        if candidate.timing == Timing::Fresh {
            out.push(candidate);
        } else {
            out.extend(
                candidate
                    .fallbacks
                    .into_iter()
                    .filter(|fallback| fallback.timing == Timing::Fresh),
            );
        }
    }
    out
}

/// Run one hunt pass over `scope`, on behalf of a manual search.
pub async fn run_scoped(
    manager: &Arc<ServicesManager>,
    scope: &HuntScope,
) -> Result<AutoDownloadRunSummary> {
    run_pass(manager, scope, Trigger::Manual, false).await
}

/// Run one hunt pass.
///
/// `fresh_only` is the air-time pass: it looks only at episodes inside their quick-retry window.
/// Whoever calls this decides whether automatic downloading is on; the pass itself does not.
pub async fn run_pass(
    manager: &Arc<ServicesManager>,
    scope: &HuntScope,
    trigger: Trigger,
    fresh_only: bool,
) -> Result<AutoDownloadRunSummary> {
    run_pass_at(manager, scope, trigger, fresh_only, Utc::now(), None).await
}

/// [`run_pass`] at a caller-supplied UTC timestamp `now` and optional cancellation token.
pub async fn run_pass_at(
    manager: &Arc<ServicesManager>,
    scope: &HuntScope,
    trigger: Trigger,
    fresh_only: bool,
    now: DateTime<Utc>,
    cancel: Option<&CancellationToken>,
) -> Result<AutoDownloadRunSummary> {
    if cancel.is_some_and(CancellationToken::is_cancelled) {
        return Ok(AutoDownloadRunSummary::default());
    }
    let db_service = manager
        .get_database()
        .await
        .context("database service not available")?;
    let db = db_service.pool().clone();

    let sources_service = manager
        .get_sources()
        .await
        .context("sources service not available")?;
    let sources_manager = sources_service
        .get_manager()
        .await
        .context("sources manager not initialized")?;

    let torrent_service = manager
        .get_torrent()
        .await
        .context("torrent service not available")?;

    // One search-and-grab at a time, so two passes cannot both pick a release for one episode.
    let _hunting = hunt_lock().await;
    if cancel.is_some_and(CancellationToken::is_cancelled) {
        return Ok(AutoDownloadRunSummary::default());
    }

    let settings = AutoDownloadSettings::load(&db).await;
    let blocklist = Blocklist::load_at(&db, now).await.unwrap_or_else(|error| {
        warn!(error = %error, "Auto-download: failed to load the release blocklist; continuing without it");
        Blocklist::default()
    });

    let mut candidates = discover_candidates(&db, scope, &blocklist, &settings, now).await?;
    if fresh_only {
        candidates = fresh_targets(candidates);
    }
    let mut summary = AutoDownloadRunSummary {
        candidates_considered: candidates.len(),
        ..Default::default()
    };
    if candidates.is_empty() {
        return Ok(summary);
    }

    // Searching is pointless while the client cannot take a download: nothing is searched, so no
    // backoff is spent and no grab is recorded as failed (Q171).
    if let Some(problem) = torrent_service.recheck_download_dir().await {
        warn!(
            trigger = trigger.tag(),
            count = summary.candidates_considered,
            "Auto-download: not searching, the download client cannot accept downloads: {problem}"
        );
        summary.blocked = Some(problem);
        return Ok(summary);
    }

    // A person pressing Search on one title is not held to the cap; everything automatic is.
    let exempt_from_cap = scope.ignore_backoff && trigger == Trigger::Manual;
    let in_flight = count_in_flight(&db).await.unwrap_or(0);
    let budget = if exempt_from_cap {
        usize::MAX
    } else {
        grab_budget(in_flight, settings.max_concurrent_grabs)
    };

    let mut state = load_search_state(&db).await;
    let previous = state.clone();
    let now_iso = now.to_rfc3339();
    let retry_state = RetryStateMap::load(&db).await;
    let search_budget = PersistedSearchBudget::load_at(&db, now).await;

    info!(
        count = summary.candidates_considered,
        trigger = trigger.tag(),
        in_flight,
        cap = settings.max_concurrent_grabs,
        blocklist_active = !blocklist.is_empty(),
        scope_library = scope.library_id.as_deref().unwrap_or("all"),
        "Auto-download: found wanted candidates to search"
    );

    let reveal = crate::services::usenet::worker::reveal_from(manager).await;
    let usenet_ready = crate::services::usenet::worker::load_news_servers(
        &db,
        &reveal,
        std::time::Duration::from_secs(15),
        std::time::Duration::from_secs(60),
    )
    .await
    .is_ok();

    let is_manual = trigger == Trigger::Manual;
    let mut ctx = HuntContext {
        env: GrabEnv {
            db: db.clone(),
            torrent: torrent_service,
            manager: manager.clone(),
        },
        sources: sources_manager,
        blocklist,
        trail: Trail::new(&db),
        trigger,
        budget,
        fetches_per_hour: settings.hourly_search_budget,
        only_missing_files: settings.only_missing_files,
        usenet_ready,
        max_retries_per_target: settings.max_retries_per_target,
        now,
        retry_state,
        retry_dirty: false,
        search_budget,
        cancel: cancel.cloned(),
        unsearched: Vec::new(),
    };

    let mut libraries: HashSet<String> = HashSet::new();
    let mut capped: std::collections::HashMap<String, usize> = std::collections::HashMap::new();

    for candidate in candidates {
        if ctx.is_cancelled() {
            break;
        }
        libraries.insert(candidate.library_id.clone());

        if is_manual {
            if ctx.retry_state.clear(&candidate.search_key) {
                ctx.retry_dirty = true;
            }
        } else if ctx
            .retry_state
            .is_exhausted(&candidate.search_key, settings.max_retries_per_target)
        {
            if let Some(entry) = ctx.retry_state.get(&candidate.search_key) {
                summary.note_reason(
                    &candidate.label,
                    &format!(
                        "automatic retries exhausted ({}/{}): {}",
                        entry.attempts, settings.max_retries_per_target, entry.last_reason
                    ),
                );
            }
            tracing::debug!(
                candidate = %candidate.label,
                "Auto-download: skipping {}, automatic retries are exhausted",
                candidate.label
            );
            continue;
        }

        if ctx.budget == 0 {
            // Not searched, so no backoff is spent: it goes first once a slot is free.
            summary.capped += 1;
            *capped.entry(candidate.library_id.clone()).or_default() += 1;
            tracing::debug!(
                candidate = %candidate.label,
                "Auto-download: not searching {}, the limit on automatic downloads is reached",
                candidate.label
            );
            continue;
        }

        let mut grabbed = false;
        if due(&state, &candidate, scope, &settings, now) {
            let backoff = candidate_backoff(&candidate, now, &settings);
            state.insert(candidate.search_key.clone(), now_iso.clone());
            grabbed = try_candidate(
                &mut ctx,
                &candidate,
                &mut summary,
                next_search_at(&state, &candidate.search_key, backoff),
            )
            .await?;
        } else {
            summary.backoff_skipped += 1;
            tracing::debug!(
                candidate = %candidate.label,
                "Auto-download: not searching {} yet, it was searched recently (next after {:?})",
                candidate.label,
                next_search_at(
                    &state,
                    &candidate.search_key,
                    candidate_backoff(&candidate, now, &settings)
                )
            );
        }
        if grabbed {
            continue;
        }

        // Season-pack fallback: one level only, and each fallback carries its own backoff key so a
        // failed pack search does not burn the per-episode budget, and a pack still inside its
        // backoff does not hold the per-episode searches back.
        for fallback in &candidate.fallbacks {
            if ctx.is_cancelled() {
                break;
            }
            if is_manual {
                if ctx.retry_state.clear(&fallback.search_key) {
                    ctx.retry_dirty = true;
                }
            } else if ctx
                .retry_state
                .is_exhausted(&fallback.search_key, settings.max_retries_per_target)
            {
                continue;
            }
            if ctx.budget == 0 {
                summary.capped += 1;
                *capped.entry(fallback.library_id.clone()).or_default() += 1;
                continue;
            }
            if !due(&state, fallback, scope, &settings, now) {
                summary.backoff_skipped += 1;
                continue;
            }
            let backoff = candidate_backoff(fallback, now, &settings);
            state.insert(fallback.search_key.clone(), now_iso.clone());
            let _ = try_candidate(
                &mut ctx,
                fallback,
                &mut summary,
                next_search_at(&state, &fallback.search_key, backoff),
            )
            .await?;
        }
    }

    if summary.capped > 0 {
        warn!(
            capped = summary.capped,
            in_flight,
            cap = settings.max_concurrent_grabs,
            "Auto-download: the limit on automatic downloads was reached; {} wanted item(s) wait for a free slot",
            summary.capped
        );
        for (library_id, waiting) in &capped {
            ctx.trail
                .cap_reached(
                    library_id,
                    in_flight,
                    settings.max_concurrent_grabs,
                    *waiting,
                )
                .await;
        }
    } else {
        for library_id in &libraries {
            ctx.trail.cap_cleared(library_id).await;
        }
    }

    // Not searched after all (out of budget or cancelled): restore "due" so the next tick tries again.
    for key in &ctx.unsearched {
        match previous.get(key) {
            Some(at) => state.insert(key.clone(), at.clone()),
            None => state.remove(key),
        };
    }
    if let Err(error) = save_search_state_at(&db, &state, now).await {
        warn!(error = %error, "Auto-download: failed to persist search backoff state");
    }
    if ctx.retry_dirty
        && let Err(error) = ctx.retry_state.save_at(&db, now).await
    {
        warn!(error = %error, "Auto-download: failed to persist retry state");
    }
    if let Err(error) = ctx.search_budget.save_if_dirty(&db, now).await {
        warn!(error = %error, "Auto-download: failed to persist search budget");
    }

    Ok(summary)
}

/// How long a candidate waits after a search: growing with the time since it came out while it is
/// fresh (Q113), the ordinary backoff after.
fn candidate_backoff(
    candidate: &WantedCandidate,
    now: DateTime<Utc>,
    settings: &AutoDownloadSettings,
) -> Duration {
    backoff_at(candidate.timing, candidate.released_at, now, settings)
}

/// Whether a candidate may be searched in this pass.
fn due(
    state: &SearchState,
    candidate: &WantedCandidate,
    scope: &HuntScope,
    settings: &AutoDownloadSettings,
    now: DateTime<Utc>,
) -> bool {
    scope.ignore_backoff
        || backoff_elapsed(
            state,
            &candidate.search_key,
            now,
            candidate_backoff(candidate, now, settings),
        )
}

/// Run one full pass over the library (or one library) for a person who asked for it. Respects the
/// backoff and the cap like the scheduled sweep, but runs whether or not automatic downloading is on.
pub async fn run_once(
    manager: &Arc<ServicesManager>,
    library_id: Option<&str>,
) -> Result<AutoDownloadRunSummary> {
    run_pass(
        manager,
        &HuntScope::library(library_id.map(ToString::to_string)),
        Trigger::Manual,
        false,
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_auto_download_treats_mode_as_authoritative() {
        assert_eq!(
            normalize_auto_download(true, AutoDownloadMode::None),
            (false, AutoDownloadMode::None)
        );
        assert_eq!(
            normalize_auto_download(false, AutoDownloadMode::Wanted),
            (true, AutoDownloadMode::Wanted)
        );
        assert_eq!(
            normalize_auto_download(false, AutoDownloadMode::All),
            (true, AutoDownloadMode::All)
        );
    }

    #[test]
    fn season_pack_threshold_uses_count_or_ratio() {
        // Three missing episodes is always enough.
        assert!(should_hunt_season_pack(3, 20, true));
        // Half of an aired season is enough even below three.
        assert!(should_hunt_season_pack(1, 2, true));
        // One missing episode out of ten is not.
        assert!(!should_hunt_season_pack(1, 10, true));
        // Never when the profile forbids packs.
        assert!(!should_hunt_season_pack(10, 10, false));
        // Never with nothing missing.
        assert!(!should_hunt_season_pack(0, 10, true));
    }

    #[test]
    fn blocklist_matches_info_hash_and_guid_case_insensitively() {
        let mut blocklist = Blocklist::default();
        blocklist.info_hashes.insert("abc123".to_string());
        blocklist.guids.insert("https://x/1".to_string());

        let mut release = SourceRelease::new(
            "Show.S01E01".to_string(),
            "HTTPS://X/1".to_string(),
            Utc::now(),
        );
        assert!(blocklist.blocks(&release));

        release.guid = "https://x/2".to_string();
        assert!(!blocklist.blocks(&release));

        release.info_hash = Some("ABC123".to_string());
        assert!(blocklist.blocks(&release));
    }

    #[test]
    fn hunt_scope_targets_only_the_named_kind() {
        let show_scope = HuntScope {
            show_id: Some("show-1".to_string()),
            ..Default::default()
        };
        assert!(show_scope.wants_shows());
        assert!(!show_scope.wants_movies());
        assert!(!show_scope.wants_albums());
        assert!(!show_scope.wants_audiobooks());

        let library_scope = HuntScope::library(Some("lib-1".to_string()));
        assert!(library_scope.wants_shows());
        assert!(library_scope.wants_movies());
        assert!(library_scope.wants_albums());
        assert!(library_scope.wants_audiobooks());
    }

    #[test]
    fn year_from_date_reads_the_leading_year() {
        assert_eq!(year_from_date(Some("2019-04-01")), Some(2019));
        assert_eq!(year_from_date(Some("2019")), Some(2019));
        assert_eq!(year_from_date(Some("nope")), None);
        assert_eq!(year_from_date(None), None);
    }
}

#[cfg(test)]
#[path = "auto_download_tests.rs"]
mod discovery_tests;
