//! Monitoring choices and the scope of automatic downloads (design.md Q175–Q177).
//!
//! Three things live here, and nowhere else:
//!
//! - **Which episodes a show's monitoring choice selects** ([`show_selects_episode`]). The hunt
//!   (`auto_download`) and the preview below both use it, so what Settings shows is what the
//!   scheduler does.
//! - **Enrolling a show** ([`plan_show_enrolment`] / [`apply_show_enrolment`]): off, explicitly
//!   wanted seasons and episodes, future episodes from a cutoff fixed at enrolment, or everything
//!   missing. Importing or refreshing metadata never enrols anything; only this does.
//! - **The scope preview** ([`preview_scope`]) and its confirmation ([`confirm_scope`]): what the
//!   scheduler would hunt right now, by library and title, with what is left out and why, and a
//!   token over that exact scope. Previewing writes nothing and grabs nothing. Confirming re-runs
//!   the preview and refuses if the scope changed since it was reviewed.
//! - **The activation guard** ([`refuse_unreviewed_activation`]): `auto_download.enabled` only goes
//!   from off to on through [`confirm_scope`]. Every other write of the setting (the generic
//!   `createAppSetting`/`updateAppSetting`/`updateAppSettings`, a key rename, internal code) that
//!   would leave it on when it was off is refused inside its transaction by the app's mutation hook.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use anyhow::{Context, Result, bail};
use chrono::{DateTime, NaiveDate, Utc};
use graphql_orm::graphql::filters::StringFilter;
use sha2::{Digest, Sha256};

use crate::db::Database;
use crate::graphql::entities::{
    Album, AppSetting, AppSettingWhereInput, Audiobook, AutoDownloadMode, CreateAppSettingInput,
    Episode, EpisodeWhereInput, Library, Movie, Show, Source, Torrent, TorrentWhereInput,
    UpdateAlbumInput, UpdateAppSettingInput, UpdateAudiobookInput, UpdateEpisodeInput,
    UpdateMovieInput, UpdateShowInput,
};
use crate::services::quality::profile;

use super::auto_download::{Blocklist, HuntScope, WantedCandidate, discover_candidates};
use super::auto_schedule::{
    Expectation, Timing, classify_episode, home_release_instant, movie_timing,
};
use super::auto_settings::{AutoDownloadSettings, SETTING_ENABLED};

const BYTES_PER_MB: i64 = 1024 * 1024;

tokio::task_local! {
    /// Set only while [`confirm_scope`] turns automatic downloads on for a scope it just rechecked.
    static CONFIRMED_ACTIVATION: ();
}

/// A quality profile's `(minSizeMb, maxSizeMb)`, keyed by `(title override, library)`.
type ProfileSizes = HashMap<(Option<String>, String), (Option<i32>, Option<i32>)>;

// ===========================================================================
// Which episodes a show's choice selects
// ===========================================================================

/// Whether an episode airs on or after `cutoff`. An exact air time is compared exactly; a bare
/// `YYYY-MM-DD` date counts when it is the cutoff's day or later (it carries no time, and an
/// episode airing later on the day someone enrolled is one they meant). An episode with no air date
/// at all is not counted: it is either back-catalogue or not scheduled yet, and is picked up once
/// the provider gives it a date.
pub fn airs_on_or_after(
    air_date: Option<&str>,
    air_stamp: Option<&str>,
    cutoff: DateTime<Utc>,
) -> bool {
    if let Some(stamp) = air_stamp
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .and_then(|value| DateTime::parse_from_rfc3339(value).ok())
    {
        return stamp.with_timezone(&Utc) >= cutoff;
    }
    air_date
        .map(str::trim)
        .and_then(|value| NaiveDate::parse_from_str(value, "%Y-%m-%d").ok())
        .is_some_and(|date| date >= cutoff.date_naive())
}

fn parse_cutoff(monitor_from: Option<&str>) -> Option<DateTime<Utc>> {
    monitor_from
        .map(str::trim)
        .and_then(|value| DateTime::parse_from_rfc3339(value).ok())
        .map(|value| value.with_timezone(&Utc))
}

/// Whether a show's monitoring choice selects an episode, before timing, files, `ignored` and
/// downloads in flight are considered (the hunt applies those).
///
/// - `NONE` selects nothing.
/// - `WANTED` selects the episodes flagged `wanted`.
/// - `FUTURE` selects episodes airing on or after `monitor_from`, plus any flagged `wanted`. With
///   no cutoff stored (set some other way than enrolment) only the flagged ones.
/// - `ALL` selects everything.
pub fn show_selects_episode(
    mode: AutoDownloadMode,
    monitor_from: Option<&str>,
    episode: &Episode,
) -> bool {
    match mode {
        AutoDownloadMode::None => false,
        AutoDownloadMode::All => true,
        AutoDownloadMode::Wanted => episode.wanted,
        AutoDownloadMode::Future => {
            episode.wanted
                || parse_cutoff(monitor_from).is_some_and(|cutoff| {
                    airs_on_or_after(
                        episode.air_date.as_deref(),
                        episode.air_stamp.as_deref(),
                        cutoff,
                    )
                })
        }
    }
}

/// Modes whose selected, aired episodes the hunt flags `wanted`, so status reflects what it does.
pub fn marks_selected_wanted(mode: AutoDownloadMode) -> bool {
    matches!(mode, AutoDownloadMode::All | AutoDownloadMode::Future)
}

fn is_ignored(ignored: Option<bool>) -> bool {
    ignored.unwrap_or(false)
}

// ===========================================================================
// Enrolling a show
// ===========================================================================

/// Seasons and episodes someone picked. For `WANTED` it is the whole choice; for `FUTURE` it adds
/// to the future episodes; `NONE` and `ALL` take none.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EpisodeSelection {
    pub seasons: Vec<i32>,
    pub episode_ids: Vec<String>,
}

impl EpisodeSelection {
    pub fn is_empty(&self) -> bool {
        self.seasons.is_empty() && self.episode_ids.is_empty()
    }

    fn contains(&self, episode: &Episode) -> bool {
        self.seasons.contains(&episode.season) || self.episode_ids.contains(&episode.id)
    }
}

/// What enrolling a show writes, worked out before anything is written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnrolmentPlan {
    pub mode: AutoDownloadMode,
    /// The stored cutoff after enrolment (only `FUTURE` keeps one).
    pub monitor_from: Option<String>,
    /// `(episode id, wanted)` for every episode whose flag changes.
    pub wanted_changes: Vec<(String, bool)>,
}

/// Work out an enrolment.
///
/// Only episodes without a file and not ignored are touched: a file already in the library is never
/// re-wanted, and an ignored episode keeps being ignored. `FUTURE` fixes its cutoff now, unless the
/// show is already on `FUTURE`, whose original cutoff is kept so no episode in between is lost.
pub fn plan_show_enrolment(
    show: &Show,
    mode: AutoDownloadMode,
    selection: &EpisodeSelection,
    episodes: &[Episode],
    now: DateTime<Utc>,
) -> Result<EnrolmentPlan> {
    let editable =
        |episode: &&Episode| episode.media_file_id.is_none() && !is_ignored(episode.ignored);
    let change = |episode: &Episode, wanted: bool| {
        (episode.wanted != wanted).then(|| (episode.id.clone(), wanted))
    };
    match mode {
        AutoDownloadMode::None => {
            // Turning monitoring off leaves the wanted flags alone: they record intent, and `NONE`
            // never hunts whatever they say.
            Ok(EnrolmentPlan {
                mode,
                monitor_from: None,
                wanted_changes: Vec::new(),
            })
        }
        AutoDownloadMode::All => {
            if !selection.is_empty() {
                bail!("Everything missing covers every episode; it takes no selection");
            }
            Ok(EnrolmentPlan {
                mode,
                monitor_from: None,
                wanted_changes: Vec::new(),
            })
        }
        AutoDownloadMode::Wanted => {
            if selection.is_empty() {
                bail!("Choose at least one season or episode to download");
            }
            let known: BTreeSet<&str> = episodes.iter().map(|e| e.id.as_str()).collect();
            if let Some(unknown) = selection
                .episode_ids
                .iter()
                .find(|id| !known.contains(id.as_str()))
            {
                bail!("Episode {unknown} is not part of this show");
            }
            Ok(EnrolmentPlan {
                mode,
                monitor_from: None,
                wanted_changes: episodes
                    .iter()
                    .filter(editable)
                    .filter_map(|episode| change(episode, selection.contains(episode)))
                    .collect(),
            })
        }
        AutoDownloadMode::Future => {
            let cutoff = match (
                show.auto_download_mode,
                parse_cutoff(show.monitor_from.as_deref()),
            ) {
                (AutoDownloadMode::Future, Some(existing)) => existing,
                _ => now,
            };
            // Future only: an earlier episode is wanted only if it was picked now. Later ones are
            // selected by the cutoff and flagged by the hunt once they air.
            let wanted_changes = episodes
                .iter()
                .filter(editable)
                .filter(|episode| {
                    !airs_on_or_after(
                        episode.air_date.as_deref(),
                        episode.air_stamp.as_deref(),
                        cutoff,
                    )
                })
                .filter_map(|episode| change(episode, selection.contains(episode)))
                .collect();
            Ok(EnrolmentPlan {
                mode,
                monitor_from: Some(cutoff.to_rfc3339()),
                wanted_changes,
            })
        }
    }
}

/// What an enrolment selected, for the person who made it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EnrolmentOutcome {
    /// Selected episodes that have aired: the next pass can search for them.
    pub aired: usize,
    /// Selected episodes that have not aired yet (or are inside their grace period).
    pub upcoming: usize,
}

/// Write an enrolment: episode flags first, then the show's mode, so a pass that runs in between
/// never sees the new mode with the old selection.
pub async fn apply_show_enrolment(
    db: &Database,
    show: &Show,
    plan: &EnrolmentPlan,
    settings: &AutoDownloadSettings,
    now: DateTime<Utc>,
) -> Result<(Show, EnrolmentOutcome)> {
    for (episode_id, wanted) in &plan.wanted_changes {
        Episode::update_by_id(
            db,
            episode_id,
            UpdateEpisodeInput {
                wanted: Some(*wanted),
                ..Default::default()
            },
        )
        .await
        .with_context(|| format!("failed to update episode {episode_id}"))?;
    }
    let updated = Show::update_by_id(
        db,
        &show.id,
        UpdateShowInput {
            auto_download: Some(plan.mode != AutoDownloadMode::None),
            auto_download_mode: Some(plan.mode),
            monitor_from: Some(plan.monitor_from.clone()),
            ..Default::default()
        },
    )
    .await
    .context("failed to update the show's monitoring")?
    .ok_or_else(|| anyhow::anyhow!("Show not found"))?;

    let episodes = show_episodes(db, &show.id).await?;
    let mut outcome = EnrolmentOutcome::default();
    for episode in episodes.iter().filter(|episode| {
        episode.media_file_id.is_none()
            && !is_ignored(episode.ignored)
            && show_selects_episode(plan.mode, plan.monitor_from.as_deref(), episode)
    }) {
        match classify_episode(
            episode.air_date.as_deref(),
            episode.air_stamp.as_deref(),
            now,
            settings,
        ) {
            Timing::NotYet { .. } => outcome.upcoming += 1,
            _ => outcome.aired += 1,
        }
    }
    Ok((updated, outcome))
}

async fn show_episodes(db: &Database, show_id: &str) -> Result<Vec<Episode>> {
    Ok(Episode::query(db.pool())
        .filter(EpisodeWhereInput {
            show_id: Some(string_eq(show_id)),
            ..Default::default()
        })
        .fetch_all()
        .await?)
}

/// Load a show's episodes and enrol it.
pub async fn enrol_show(
    db: &Database,
    show: &Show,
    mode: AutoDownloadMode,
    selection: &EpisodeSelection,
    now: DateTime<Utc>,
) -> Result<(Show, EnrolmentOutcome)> {
    let episodes = show_episodes(db, &show.id).await?;
    let plan = plan_show_enrolment(show, mode, selection, &episodes, now)?;
    let settings = AutoDownloadSettings::load(db).await;
    apply_show_enrolment(db, show, &plan, &settings, now).await
}

// ===========================================================================
// The scope preview
// ===========================================================================

/// The kind of title a preview row is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum TitleKind {
    Show,
    Movie,
    Album,
    Audiobook,
}

impl TitleKind {
    pub fn tag(self) -> &'static str {
        match self {
            Self::Show => "show",
            Self::Movie => "movie",
            Self::Album => "album",
            Self::Audiobook => "audiobook",
        }
    }
}

/// One title, by kind and id.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TitleRef {
    pub kind: TitleKind,
    pub id: String,
}

impl TitleRef {
    fn key(&self) -> String {
        format!("{}:{}", self.kind.tag(), self.id)
    }
}

/// One title the scheduler would hunt, with what it would look for and what it leaves out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScopeTitle {
    pub title: TitleRef,
    pub name: String,
    pub library_id: String,
    /// `NONE`/`WANTED`/`FUTURE`/`ALL` for shows, albums and audiobooks; movies say `WANTED`.
    pub mode: AutoDownloadMode,
    pub monitor_from: Option<String>,
    /// Items the next pass would search for (episodes, tracks, a book, a movie).
    pub targets: usize,
    /// Seasons those episodes are in (shows only).
    pub seasons: Vec<i32>,
    /// Selected but ignored.
    pub ignored: usize,
    /// Selected but not aired or released yet: searched once they are.
    pub upcoming: usize,
    /// Selected and aired, but a download for them is already in flight.
    pub in_flight: usize,
    /// Upper bound from the quality profile's maximum size, when it has one.
    pub max_bytes: Option<i64>,
    /// Lower bound from the quality profile's minimum size, when it has one.
    pub min_bytes: Option<i64>,
    /// Left out of the confirmed scope at the reviewer's request (turned off on confirmation).
    pub excluded: bool,
}

/// One library's share of the scope.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScopeLibrary {
    pub id: String,
    pub name: String,
    pub titles: usize,
    pub targets: usize,
    pub max_bytes: Option<i64>,
    /// Targets whose profile states no maximum size.
    pub unsized_targets: usize,
}

/// Everything the scheduler would hunt if automatic downloads were on now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScopePreview {
    /// Whether automatic downloads are on already.
    pub enabled: bool,
    pub libraries: Vec<ScopeLibrary>,
    /// Monitored titles, those with targets first.
    pub titles: Vec<ScopeTitle>,
    /// Totals over titles that are not excluded.
    pub targets: usize,
    pub max_bytes: Option<i64>,
    pub unsized_targets: usize,
    pub upcoming: usize,
    pub ignored: usize,
    pub in_flight: usize,
    /// Titles with missing items that are not monitored, and how many items: never searched.
    pub unmonitored_titles: usize,
    pub unmonitored_items: usize,
    pub sources_enabled: usize,
    pub sources_disabled: usize,
    /// Identifies this exact scope; confirmation must present it back.
    pub token: String,
}

/// The ids of what a candidate (and its season-pack fallbacks) would search for.
fn candidate_items(candidate: &WantedCandidate) -> Vec<String> {
    let linkage = &candidate.linkage;
    if let Some(id) = linkage
        .episode_id
        .as_ref()
        .or(linkage.track_id.as_ref())
        .or(linkage.movie_id.as_ref())
    {
        return vec![id.clone()];
    }
    if linkage.season.is_some() {
        if candidate.fallbacks.is_empty() {
            return vec![candidate.search_key.clone()];
        }
        return candidate
            .fallbacks
            .iter()
            .flat_map(candidate_items)
            .collect();
    }
    vec![candidate.search_key.clone()]
}

fn candidate_season(candidate: &WantedCandidate) -> Option<i32> {
    match candidate.expectation {
        Expectation::Episode { season, .. } | Expectation::SeasonPack { season } => Some(season),
        _ => candidate.linkage.season,
    }
}

fn candidate_title(candidate: &WantedCandidate) -> Option<TitleRef> {
    let linkage = &candidate.linkage;
    let (kind, id) = if let Some(id) = &linkage.show_id {
        (TitleKind::Show, id)
    } else if let Some(id) = &linkage.movie_id {
        (TitleKind::Movie, id)
    } else if let Some(id) = &linkage.album_id {
        (TitleKind::Album, id)
    } else {
        (TitleKind::Audiobook, linkage.audiobook_id.as_ref()?)
    };
    Some(TitleRef {
        kind,
        id: id.clone(),
    })
}

/// A token over the exact scope: every item that would be searched, every title left out and every
/// source that is turned on (a review that said "no source is on" is not one of what a newly
/// turned-on source would search).
pub fn scope_token(
    items: &BTreeSet<String>,
    excluded: &BTreeSet<TitleRef>,
    enabled_sources: &BTreeSet<String>,
) -> String {
    let mut hasher = Sha256::new();
    for item in items {
        hasher.update(b"item:");
        hasher.update(item.as_bytes());
        hasher.update(b"\n");
    }
    for title in excluded {
        hasher.update(b"exclude:");
        hasher.update(title.key().as_bytes());
        hasher.update(b"\n");
    }
    for source in enabled_sources {
        hasher.update(b"source:");
        hasher.update(source.as_bytes());
        hasher.update(b"\n");
    }
    hex::encode(hasher.finalize())
}

fn string_eq(value: &str) -> StringFilter {
    StringFilter {
        eq: Some(value.to_string()),
        ..Default::default()
    }
}

async fn in_flight_ids(db: &Database) -> Result<(BTreeSet<String>, BTreeSet<(String, i32)>)> {
    let torrents: Vec<Torrent> = Torrent::query(db.pool())
        .filter(TorrentWhereInput::default())
        .fetch_all()
        .await?;
    let mut items = BTreeSet::new();
    let mut packs = BTreeSet::new();
    for torrent in torrents
        .iter()
        .filter(|torrent| torrent.post_process_status.as_deref() != Some("failed"))
    {
        for id in [&torrent.episode_id, &torrent.movie_id]
            .into_iter()
            .flatten()
        {
            items.insert(id.clone());
        }
        if let (Some(show), Some(season)) = (&torrent.show_id, torrent.season) {
            packs.insert((show.clone(), season));
        }
    }
    Ok((items, packs))
}

struct TitleRow {
    name: String,
    library_id: String,
    mode: AutoDownloadMode,
    monitor_from: Option<String>,
    profile_override: Option<String>,
    targets: BTreeSet<String>,
    seasons: BTreeSet<i32>,
    ignored: usize,
    upcoming: usize,
    in_flight: usize,
}

impl TitleRow {
    fn new(name: String, library_id: String, mode: AutoDownloadMode) -> Self {
        Self {
            name,
            library_id,
            mode,
            monitor_from: None,
            profile_override: None,
            targets: BTreeSet::new(),
            seasons: BTreeSet::new(),
            ignored: 0,
            upcoming: 0,
            in_flight: 0,
        }
    }
}

/// What the scheduler would hunt right now, with `excluded` titles left out. Runs the hunt's own
/// discovery in preview mode, so nothing is written, searched or grabbed.
pub async fn preview_scope(
    db: &Database,
    excluded: &[TitleRef],
    now: DateTime<Utc>,
) -> Result<ScopePreview> {
    let settings = AutoDownloadSettings::load(db).await;
    let blocklist = Blocklist::load(db).await.unwrap_or_default();
    let scope = HuntScope {
        preview: true,
        ..Default::default()
    };
    let candidates = discover_candidates(db, &scope, &blocklist, &settings, now).await?;
    let excluded: BTreeSet<TitleRef> = excluded.iter().cloned().collect();

    let mut rows: BTreeMap<TitleRef, TitleRow> = BTreeMap::new();
    let mut unmonitored_titles = 0;
    let mut unmonitored_items = 0;
    let (in_flight_items, in_flight_packs) = in_flight_ids(db).await?;

    // Shows: every monitored show gets a row, with what its choice selects but the hunt leaves out.
    for show in Show::query(db.pool()).fetch_all().await? {
        let episodes = show_episodes(db, &show.id).await?;
        let mode = show.auto_download_mode;
        if mode == AutoDownloadMode::None {
            let missing = episodes
                .iter()
                .filter(|episode| {
                    episode.media_file_id.is_none()
                        && !is_ignored(episode.ignored)
                        && !matches!(
                            classify_episode(
                                episode.air_date.as_deref(),
                                episode.air_stamp.as_deref(),
                                now,
                                &settings,
                            ),
                            Timing::NotYet { .. }
                        )
                })
                .count();
            if missing > 0 {
                unmonitored_titles += 1;
                unmonitored_items += missing;
            }
            continue;
        }
        let mut row = TitleRow::new(show.name.clone(), show.library_id.clone(), mode);
        row.monitor_from = show.monitor_from.clone();
        row.profile_override = show.quality_profile_id.clone();
        for episode in episodes.iter().filter(|episode| {
            episode.media_file_id.is_none()
                && show_selects_episode(mode, show.monitor_from.as_deref(), episode)
        }) {
            if is_ignored(episode.ignored) {
                row.ignored += 1;
            } else if matches!(
                classify_episode(
                    episode.air_date.as_deref(),
                    episode.air_stamp.as_deref(),
                    now,
                    &settings,
                ),
                Timing::NotYet { .. }
            ) {
                row.upcoming += 1;
            } else if in_flight_items.contains(&episode.id)
                || in_flight_packs.contains(&(show.id.clone(), episode.season))
            {
                row.in_flight += 1;
            }
        }
        rows.insert(
            TitleRef {
                kind: TitleKind::Show,
                id: show.id.clone(),
            },
            row,
        );
    }

    // Movies: monitored and wanted is the choice.
    for movie in Movie::query(db.pool()).fetch_all().await? {
        if movie.media_file_id.is_some() {
            continue;
        }
        let timing = movie_timing(
            movie.release_date.as_deref(),
            home_release_instant(
                movie.digital_release_date.as_deref(),
                movie.physical_release_date.as_deref(),
            ),
            now,
            &settings,
        );
        if !(movie.monitored && movie.wanted) {
            if !is_ignored(movie.ignored) && !matches!(timing, Timing::NotYet { .. }) {
                unmonitored_titles += 1;
                unmonitored_items += 1;
            }
            continue;
        }
        let mut row = TitleRow::new(
            movie.title.clone(),
            movie.library_id.clone(),
            AutoDownloadMode::Wanted,
        );
        row.profile_override = movie.quality_profile_id.clone();
        if is_ignored(movie.ignored) {
            row.ignored = 1;
        } else if matches!(timing, Timing::NotYet { .. }) {
            row.upcoming = 1;
        } else if in_flight_items.contains(&movie.id) {
            row.in_flight = 1;
        }
        rows.insert(
            TitleRef {
                kind: TitleKind::Movie,
                id: movie.id.clone(),
            },
            row,
        );
    }

    // Albums and audiobooks: a row for each monitored one.
    for album in Album::query(db.pool()).fetch_all().await? {
        if album.auto_download_mode == AutoDownloadMode::None {
            continue;
        }
        let mut row = TitleRow::new(
            album.name.clone(),
            album.library_id.clone(),
            album.auto_download_mode,
        );
        row.profile_override = album.quality_profile_id.clone();
        rows.insert(
            TitleRef {
                kind: TitleKind::Album,
                id: album.id.clone(),
            },
            row,
        );
    }
    for book in Audiobook::query(db.pool()).fetch_all().await? {
        if book.auto_download_mode == AutoDownloadMode::None {
            continue;
        }
        let mut row = TitleRow::new(
            book.title.clone(),
            book.library_id.clone(),
            book.auto_download_mode,
        );
        row.profile_override = book.quality_profile_id.clone();
        rows.insert(
            TitleRef {
                kind: TitleKind::Audiobook,
                id: book.id.clone(),
            },
            row,
        );
    }

    // What the hunt would actually search for.
    for candidate in &candidates {
        let Some(title) = candidate_title(candidate) else {
            continue;
        };
        let Some(row) = rows.get_mut(&title) else {
            continue;
        };
        if let Some(season) = candidate_season(candidate) {
            row.seasons.insert(season);
        }
        row.targets.extend(candidate_items(candidate));
    }

    // Sizes from each title's quality profile, per item.
    let mut profiles: ProfileSizes = HashMap::new();
    let mut titles = Vec::new();
    let mut items: BTreeSet<String> = BTreeSet::new();
    for (title, row) in rows {
        let count = row.targets.len();
        let key = (row.profile_override.clone(), row.library_id.clone());
        let sizes = match profiles.get(&key) {
            Some(sizes) => *sizes,
            None => {
                let sizes = profile::resolve_profile(db, key.0.as_deref(), &key.1)
                    .await
                    .map(|profile| (profile.min_size_mb, profile.max_size_mb))
                    .unwrap_or((None, None));
                profiles.insert(key, sizes);
                sizes
            }
        };
        let bytes = |mb: Option<i32>| mb.map(|mb| mb as i64 * BYTES_PER_MB * count as i64);
        let is_excluded = excluded.contains(&title);
        if !is_excluded {
            items.extend(
                row.targets
                    .iter()
                    .map(|item| format!("{}:{item}", title.key())),
            );
        }
        titles.push(ScopeTitle {
            name: row.name,
            library_id: row.library_id,
            mode: row.mode,
            monitor_from: row.monitor_from,
            targets: count,
            seasons: row.seasons.into_iter().collect(),
            ignored: row.ignored,
            upcoming: row.upcoming,
            in_flight: row.in_flight,
            max_bytes: bytes(sizes.1),
            min_bytes: bytes(sizes.0),
            excluded: is_excluded,
            title,
        });
    }
    titles.sort_by(|a, b| {
        (b.targets > 0)
            .cmp(&(a.targets > 0))
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
            .then_with(|| a.title.cmp(&b.title))
    });

    // Libraries, by name.
    let library_names: HashMap<String, String> = Library::query(db.pool())
        .fetch_all()
        .await?
        .into_iter()
        .map(|library| (library.id, library.name))
        .collect();
    let mut libraries: BTreeMap<String, ScopeLibrary> = BTreeMap::new();
    let mut preview = ScopePreview {
        enabled: settings.enabled,
        libraries: Vec::new(),
        titles: Vec::new(),
        targets: 0,
        max_bytes: None,
        unsized_targets: 0,
        upcoming: 0,
        ignored: 0,
        in_flight: 0,
        unmonitored_titles,
        unmonitored_items,
        sources_enabled: 0,
        sources_disabled: 0,
        token: String::new(),
    };
    for title in titles.iter().filter(|title| !title.excluded) {
        let library = libraries
            .entry(title.library_id.clone())
            .or_insert_with(|| ScopeLibrary {
                id: title.library_id.clone(),
                name: library_names
                    .get(&title.library_id)
                    .cloned()
                    .unwrap_or_else(|| "Library".to_string()),
                titles: 0,
                targets: 0,
                max_bytes: None,
                unsized_targets: 0,
            });
        library.titles += 1;
        library.targets += title.targets;
        preview.targets += title.targets;
        preview.upcoming += title.upcoming;
        preview.ignored += title.ignored;
        preview.in_flight += title.in_flight;
        match title.max_bytes {
            Some(bytes) if title.targets > 0 => {
                library.max_bytes = Some(library.max_bytes.unwrap_or(0) + bytes);
                preview.max_bytes = Some(preview.max_bytes.unwrap_or(0) + bytes);
            }
            Some(_) => {}
            None => {
                library.unsized_targets += title.targets;
                preview.unsized_targets += title.targets;
            }
        }
    }
    let mut libraries: Vec<ScopeLibrary> = libraries.into_values().collect();
    libraries.sort_by_key(|library| library.name.to_lowercase());
    preview.libraries = libraries;
    preview.titles = titles;

    let mut enabled_sources = BTreeSet::new();
    for source in Source::query(db.pool()).fetch_all().await? {
        if source.enabled {
            preview.sources_enabled += 1;
            enabled_sources.insert(source.id);
        } else {
            preview.sources_disabled += 1;
        }
    }
    preview.token = scope_token(&items, &excluded, &enabled_sources);
    Ok(preview)
}

/// How a confirmation went.
#[derive(Debug, Clone)]
pub enum ConfirmOutcome {
    /// Applied: excluded titles turned off and, if asked, automatic downloads turned on.
    Applied {
        turned_off: usize,
        preview: ScopePreview,
    },
    /// The scope is not the one that was reviewed; nothing was changed.
    Changed { preview: ScopePreview },
}

/// Turn one title's monitoring off. Wanted flags are left as they are (they record intent; an off
/// title is never hunted whatever they say).
pub async fn turn_off(db: &Database, title: &TitleRef) -> Result<bool> {
    let updated = match title.kind {
        TitleKind::Show => Show::update_by_id(
            db,
            &title.id,
            UpdateShowInput {
                auto_download: Some(false),
                auto_download_mode: Some(AutoDownloadMode::None),
                ..Default::default()
            },
        )
        .await?
        .is_some(),
        TitleKind::Movie => Movie::update_by_id(
            db,
            &title.id,
            UpdateMovieInput {
                monitored: Some(false),
                ..Default::default()
            },
        )
        .await?
        .is_some(),
        TitleKind::Album => Album::update_by_id(
            db,
            &title.id,
            UpdateAlbumInput {
                auto_download: Some(false),
                auto_download_mode: Some(AutoDownloadMode::None),
                ..Default::default()
            },
        )
        .await?
        .is_some(),
        TitleKind::Audiobook => Audiobook::update_by_id(
            db,
            &title.id,
            UpdateAudiobookInput {
                auto_download: Some(false),
                auto_download_mode: Some(AutoDownloadMode::None),
                ..Default::default()
            },
        )
        .await?
        .is_some(),
    };
    Ok(updated)
}

async fn set_enabled(db: &Database, enabled: bool) -> Result<()> {
    let value = if enabled { "true" } else { "false" }.to_string();
    let existing = AppSetting::query(db.pool())
        .filter(AppSettingWhereInput {
            key: Some(string_eq(SETTING_ENABLED)),
            ..Default::default()
        })
        .fetch_all()
        .await?
        .into_iter()
        .next();
    match existing {
        Some(setting) => {
            AppSetting::update_by_id(
                db,
                &setting.id,
                UpdateAppSettingInput {
                    value: Some(value),
                    ..Default::default()
                },
            )
            .await?;
        }
        None => {
            AppSetting::insert(
                db,
                CreateAppSettingInput {
                    key: SETTING_ENABLED.to_string(),
                    value,
                    description: Some("Search and download automatically".to_string()),
                    category: "auto_download".to_string(),
                },
            )
            .await?;
        }
    }
    Ok(())
}

/// Confirm a reviewed scope. The preview is worked out again with the same exclusions; if its token
/// is not the one reviewed, nothing changes and the new scope is returned to review instead.
/// Otherwise every excluded title is turned off and, when `enable` is set, automatic downloads are
/// turned on.
pub async fn confirm_scope(
    db: &Database,
    excluded: &[TitleRef],
    reviewed_token: &str,
    enable: bool,
    now: DateTime<Utc>,
) -> Result<ConfirmOutcome> {
    let current = preview_scope(db, excluded, now).await?;
    if current.token != reviewed_token {
        return Ok(ConfirmOutcome::Changed { preview: current });
    }
    let mut turned_off = 0;
    for title in excluded {
        if turn_off(db, title).await? {
            turned_off += 1;
        }
    }
    if enable {
        CONFIRMED_ACTIVATION
            .scope((), set_enabled(db, true))
            .await?;
    }
    let preview = preview_scope(db, &[], now).await?;
    Ok(ConfirmOutcome::Applied {
        turned_off,
        preview,
    })
}

// ===========================================================================
// The activation guard
// ===========================================================================

/// Whether a stored `auto_download.enabled` value turns automatic downloads on. Read as the
/// scheduler reads it (JSON, then [`flag_value`]); text that is not JSON is read as a bare word, so
/// a value a later reader might accept is never let through.
pub fn setting_value_is_on(value: &str) -> bool {
    let value = serde_json::from_str::<serde_json::Value>(value.trim())
        .unwrap_or_else(|_| serde_json::Value::String(value.to_string()));
    super::auto_settings::flag_value(&value) == Some(true)
}

fn row_is_on(row: Option<&AppSetting>) -> bool {
    row.is_some_and(|row| row.key == SETTING_ENABLED && setting_value_is_on(&row.value))
}

/// Refuse a write of one app setting row that would turn automatic downloads on without a reviewed
/// scope: the row was not an `auto_download.enabled` that was on, and afterwards it is. Covers a
/// create, a value change, a key renamed onto the setting and each row of a bulk update. Turning it
/// off, deleting it, leaving it on and every other setting are untouched. Only [`confirm_scope`],
/// after rechecking the reviewed token, may turn it on.
pub fn refuse_unreviewed_activation(
    before: Option<&AppSetting>,
    after: Option<&AppSetting>,
) -> std::result::Result<(), &'static str> {
    if !row_is_on(after) || row_is_on(before) || CONFIRMED_ACTIVATION.try_with(|_| ()).is_ok() {
        return Ok(());
    }
    Err(
        "Automatic downloads are turned on by reviewing what they would download \
         (Settings › Downloads, confirmAutomaticDownloadScope), not by editing the setting.",
    )
}
