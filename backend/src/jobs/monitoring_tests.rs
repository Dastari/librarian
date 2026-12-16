//! Monitoring choices and the scope of automatic downloads (design.md Q157–Q159), with a fixed
//! clock: scan defaults, enrolment modes, future cutoffs, the read-only preview and its confirmed
//! token. Disposable SQLite databases only (one file-backed, in a temporary directory, to restart
//! from); nothing here searches a source or grabs a torrent.

use std::collections::BTreeSet;

use chrono::{DateTime, Duration, Utc};
use graphql_orm::DbPool;
use graphql_orm::graphql::filters::StringFilter;

use super::auto_download::{Blocklist, HuntScope, WantedCandidate, discover_candidates};
use super::auto_settings::AutoDownloadSettings;
use super::monitoring::*;
use crate::db::Database;
use crate::graphql::entities::{
    AppSetting, AppSettingWhereInput, AutoDownloadMode, CreateEpisodeInput, CreateLibraryInput,
    CreateMovieInput, CreateShowInput, CreateUserInput, Episode, EpisodeWhereInput, Library, Movie,
    Show, User,
};

async fn open(url: &str) -> Database {
    let mut db = Database::new(DbPool::connect(url).await.unwrap());
    crate::services::database::bootstrap_schema(&db)
        .await
        .unwrap();
    db.set_entity_policy(crate::services::graphql::policy::AppEntityPolicy);
    db.set_field_policy(crate::services::graphql::policy::AppFieldPolicy);
    db.set_row_policy(crate::services::graphql::row_policy::OwnershipRowPolicy);
    db
}

async fn database() -> Database {
    open("sqlite::memory:").await
}

fn now() -> DateTime<Utc> {
    DateTime::parse_from_rfc3339("2026-11-08T12:00:00Z")
        .unwrap()
        .with_timezone(&Utc)
}

async fn library(db: &Database) -> Library {
    let user = User::insert(
        db,
        CreateUserInput {
            username: uuid::Uuid::new_v4().to_string(),
            email: None,
            password_hash: "fixture".to_string(),
            role: "member".to_string(),
            display_name: None,
            avatar_url: None,
            is_active: true,
            last_login_at: None,
            phone: None,
            genre_interests: None,
            must_change_password: false,
            two_factor_enabled_at: None,
            recovery_codes_remaining: 0,
            password_changed_at: None,
            totp_secret: None,
            totp_pending_secret: None,
            recovery_codes: None,
        },
    )
    .await
    .unwrap();
    Library::insert(
        db,
        CreateLibraryInput {
            user_id: user.id.clone(),
            name: "Fixture TV".to_string(),
            path: format!("/fixture/{}", uuid::Uuid::new_v4()),
            library_type: "tv".to_string(),
            icon: None,
            color: None,
            auto_scan: false,
            auto_organize: false,
            auto_resolve_duplicates: None,
            naming_pattern: "fixture".to_string(),
            scan_interval_minutes: 0,
            watch_for_changes: false,
            watch_status: None,
            watch_detail: None,
            watch_status_since: None,
            scanning: false,
            last_scanned_at: None,
            quality_profile_id: None,
            storage_volume_id: None,
        },
    )
    .await
    .unwrap()
}

async fn show(db: &Database, library: &Library, name: &str, mode: AutoDownloadMode) -> Show {
    Show::insert(
        db,
        CreateShowInput {
            locked_fields: None,
            library_id: library.id.clone(),
            user_id: library.user_id.clone(),
            name: name.to_string(),
            sort_name: None,
            year: None,
            tvmaze_id: None,
            tmdb_id: None,
            tvdb_id: None,
            imdb_id: None,
            overview: None,
            network: None,
            runtime: None,
            genres: Vec::new(),
            poster_url: None,
            backdrop_url: None,
            content_rating: None,
            status: None,
            auto_download: mode != AutoDownloadMode::None,
            auto_download_mode: mode,
            monitor_from: None,
            quality_profile_id: None,
            path: None,
        },
    )
    .await
    .unwrap()
}

/// A show as a library scan now creates it: off, every episode unwanted.
async fn scanned_show(db: &Database, library: &Library, name: &str, episodes: i32) -> Show {
    let show = show(
        db,
        library,
        name,
        crate::services::library_scan::SCAN_DISCOVERED_MODE,
    )
    .await;
    for number in 1..=episodes {
        episode(
            db,
            &show,
            1,
            number,
            Some(now() - Duration::days(400 - number as i64)),
            crate::services::metadata::providers::new_episode_wanted_default(),
        )
        .await;
    }
    show
}

/// An episode with no file, aired (or airing) at `stamp`, or undated.
async fn episode(
    db: &Database,
    show: &Show,
    season: i32,
    number: i32,
    stamp: Option<DateTime<Utc>>,
    wanted: bool,
) -> Episode {
    episode_with(db, show, season, number, stamp, wanted, false).await
}

async fn episode_with(
    db: &Database,
    show: &Show,
    season: i32,
    number: i32,
    stamp: Option<DateTime<Utc>>,
    wanted: bool,
    ignored: bool,
) -> Episode {
    Episode::insert(
        db,
        CreateEpisodeInput {
            locked_fields: None,
            show_id: show.id.clone(),
            season,
            episode: number,
            absolute_number: None,
            title: None,
            overview: None,
            air_date: stamp.map(|stamp| stamp.format("%Y-%m-%d").to_string()),
            air_stamp: stamp.map(|stamp| stamp.to_rfc3339()),
            runtime: None,
            still_url: None,
            tvmaze_id: None,
            tmdb_id: None,
            tvdb_id: None,
            wanted,
            ignored: Some(ignored),
            media_file_id: None,
        },
    )
    .await
    .unwrap()
}

async fn movie(db: &Database, library: &Library, title: &str, monitored: bool) -> Movie {
    Movie::insert(
        db,
        CreateMovieInput {
            locked_fields: None,
            library_id: library.id.clone(),
            user_id: library.user_id.clone(),
            title: title.to_string(),
            sort_title: None,
            original_title: None,
            year: Some(2020),
            tmdb_id: None,
            imdb_id: None,
            overview: None,
            tagline: None,
            runtime: None,
            genres: Vec::new(),
            director: None,
            cast_names: Vec::new(),
            production_countries: Vec::new(),
            spoken_languages: Vec::new(),
            tmdb_rating: None,
            tmdb_vote_count: None,
            poster_url: None,
            backdrop_url: None,
            collection_id: None,
            collection_name: None,
            collection_poster_url: None,
            release_date: Some("2020-01-01".to_string()),
            certification: None,
            digital_release_date: None,
            physical_release_date: None,
            monitored,
            tmdb_status: None,
            wanted: monitored,
            ignored: None,
            download_status: None,
            has_file: false,
            media_file_id: None,
            quality_profile_id: None,
        },
    )
    .await
    .unwrap()
}

async fn discover_at(db: &Database, at: DateTime<Utc>) -> Vec<WantedCandidate> {
    discover_candidates(
        db,
        &HuntScope::default(),
        &Blocklist::default(),
        &AutoDownloadSettings::default(),
        at,
    )
    .await
    .unwrap()
}

/// Every episode id the hunt would search for (season packs counted by their episodes).
fn hunted_episodes(candidates: &[WantedCandidate]) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for candidate in candidates {
        if let Some(id) = &candidate.linkage.episode_id {
            out.insert(id.clone());
        }
        for fallback in &candidate.fallbacks {
            if let Some(id) = &fallback.linkage.episode_id {
                out.insert(id.clone());
            }
        }
    }
    out
}

fn hunted_shows(candidates: &[WantedCandidate]) -> BTreeSet<String> {
    candidates
        .iter()
        .filter_map(|candidate| candidate.linkage.show_id.clone())
        .collect()
}

async fn episodes_of(db: &Database, show: &Show) -> Vec<Episode> {
    Episode::query(db.pool())
        .filter(EpisodeWhereInput {
            show_id: Some(StringFilter {
                eq: Some(show.id.clone()),
                ..Default::default()
            }),
            ..Default::default()
        })
        .fetch_all()
        .await
        .unwrap()
}

async fn setting(db: &Database, key: &str) -> Option<String> {
    AppSetting::query(db.pool())
        .filter(AppSettingWhereInput {
            key: Some(StringFilter {
                eq: Some(key.to_string()),
                ..Default::default()
            }),
            ..Default::default()
        })
        .fetch_all()
        .await
        .unwrap()
        .into_iter()
        .next()
        .map(|setting| setting.value)
}

fn show_ref(show: &Show) -> TitleRef {
    TitleRef {
        kind: TitleKind::Show,
        id: show.id.clone(),
    }
}

// ---------------------------------------------------------------------------
// Pure rules
// ---------------------------------------------------------------------------

#[test]
fn a_cutoff_counts_exact_air_times_exactly_and_bare_dates_from_its_day() {
    let cutoff = now();
    let before = (cutoff - Duration::minutes(1)).to_rfc3339();
    let at = cutoff.to_rfc3339();
    assert!(!airs_on_or_after(Some("2026-11-08"), Some(&before), cutoff));
    assert!(airs_on_or_after(Some("2026-11-08"), Some(&at), cutoff));
    // A bare date on the day of enrolment is one the person meant; the day before is not.
    assert!(airs_on_or_after(Some("2026-11-08"), None, cutoff));
    assert!(!airs_on_or_after(Some("2026-11-07"), None, cutoff));
    // Undated: not scheduled yet, or back-catalogue. Never counted until it has a date.
    assert!(!airs_on_or_after(None, None, cutoff));
    assert!(!airs_on_or_after(Some(""), Some(" "), cutoff));
}

#[test]
fn importing_or_scanning_never_enrols_anything() {
    assert_eq!(
        crate::services::library_scan::SCAN_DISCOVERED_MODE,
        AutoDownloadMode::None
    );
    const { assert!(!crate::services::library_scan::SCAN_DISCOVERED_MOVIE_MONITORED) };
    assert!(!crate::services::metadata::providers::new_episode_wanted_default());
}

#[tokio::test]
async fn each_mode_selects_its_episodes() {
    let db = database().await;
    let library = library(&db).await;
    let show = show(&db, &library, "Modes", AutoDownloadMode::None).await;
    let cutoff = now().to_rfc3339();
    let past_wanted = episode(&db, &show, 1, 1, Some(now() - Duration::days(30)), true).await;
    let past = episode(&db, &show, 1, 2, Some(now() - Duration::days(30)), false).await;
    let future = episode(&db, &show, 2, 1, Some(now() + Duration::days(3)), false).await;
    let undated = episode(&db, &show, 2, 2, None, false).await;
    let names = [
        (&past_wanted, "past wanted"),
        (&past, "past"),
        (&future, "future"),
        (&undated, "undated"),
    ];
    let selects = |mode, cutoff: Option<&str>| {
        names
            .iter()
            .filter(|(episode, _)| show_selects_episode(mode, cutoff, episode))
            .map(|(_, name)| *name)
            .collect::<Vec<_>>()
    };
    assert!(selects(AutoDownloadMode::None, Some(&cutoff)).is_empty());
    assert_eq!(selects(AutoDownloadMode::Wanted, None), vec!["past wanted"]);
    assert_eq!(
        selects(AutoDownloadMode::All, None),
        vec!["past wanted", "past", "future", "undated"]
    );
    assert_eq!(
        selects(AutoDownloadMode::Future, Some(&cutoff)),
        vec!["past wanted", "future"]
    );
    // FUTURE set some other way than enrolment, with no cutoff: only what is flagged.
    assert_eq!(selects(AutoDownloadMode::Future, None), vec!["past wanted"]);
}

#[tokio::test]
async fn enrolment_never_touches_available_or_ignored_episodes() {
    let db = database().await;
    let library = library(&db).await;
    let show = show(&db, &library, "Choices", AutoDownloadMode::None).await;
    let aired = Some(now() - Duration::days(9));
    // Held in memory only: the plan is pure, so an available episode needs no media file row.
    let mut available = episode(&db, &show, 1, 1, aired, false).await;
    available.media_file_id = Some("file".to_string());
    let ignored = episode_with(&db, &show, 1, 2, aired, false, true).await;
    let missing = episode(&db, &show, 1, 3, aired, false).await;
    let other = episode(&db, &show, 2, 1, aired, true).await;
    let (missing_id, other_id) = (missing.id.clone(), other.id.clone());
    let episodes = vec![available, ignored, missing, other];

    let plan = plan_show_enrolment(
        &show,
        AutoDownloadMode::Wanted,
        &EpisodeSelection {
            seasons: vec![1],
            episode_ids: Vec::new(),
        },
        &episodes,
        now(),
    )
    .unwrap();
    assert_eq!(
        plan.wanted_changes,
        vec![
            (missing_id, true),
            // Season 2 was not chosen: an explicit choice replaces the old one.
            (other_id, false),
        ]
    );

    // An empty explicit choice is refused rather than silently enrolling nothing or everything.
    assert!(
        plan_show_enrolment(
            &show,
            AutoDownloadMode::Wanted,
            &EpisodeSelection::default(),
            &episodes,
            now()
        )
        .is_err()
    );
    // An episode of some other show is refused.
    assert!(
        plan_show_enrolment(
            &show,
            AutoDownloadMode::Wanted,
            &EpisodeSelection {
                seasons: Vec::new(),
                episode_ids: vec!["elsewhere".to_string()],
            },
            &episodes,
            now()
        )
        .is_err()
    );
    // Turning off keeps the recorded intent.
    let off = plan_show_enrolment(
        &show,
        AutoDownloadMode::None,
        &EpisodeSelection::default(),
        &episodes,
        now(),
    )
    .unwrap();
    assert!(off.wanted_changes.is_empty());
}

#[tokio::test]
async fn re_enrolling_future_keeps_the_first_cutoff() {
    let db = database().await;
    let library = library(&db).await;
    let mut show = show(&db, &library, "Again", AutoDownloadMode::None).await;
    let first = now() - Duration::days(20);
    show.auto_download_mode = AutoDownloadMode::Future;
    show.monitor_from = Some(first.to_rfc3339());
    let plan = plan_show_enrolment(
        &show,
        AutoDownloadMode::Future,
        &EpisodeSelection::default(),
        &[],
        now(),
    )
    .unwrap();
    assert_eq!(plan.monitor_from, Some(first.to_rfc3339()));

    show.auto_download_mode = AutoDownloadMode::All;
    let plan = plan_show_enrolment(
        &show,
        AutoDownloadMode::Future,
        &EpisodeSelection::default(),
        &[],
        now(),
    )
    .unwrap();
    assert_eq!(plan.monitor_from, Some(now().to_rfc3339()));
}

// ---------------------------------------------------------------------------
// #52: a populated library, one show added, and a restart
// ---------------------------------------------------------------------------

#[tokio::test]
async fn adding_one_show_to_a_populated_library_schedules_only_its_chosen_scope_across_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let url = format!(
        "sqlite://{}?mode=rwc",
        dir.path().join("librarian.db").display()
    );
    let (chosen_ids, other_ids) = {
        let db = open(&url).await;
        let library = library(&db).await;
        // An imported library: many shows found on disk, each missing episodes.
        for index in 0..12 {
            scanned_show(&db, &library, &format!("On Disk {index}"), 6).await;
        }
        // A movie found on disk is not monitored either.
        movie(
            &db,
            &library,
            "Found Movie",
            crate::services::library_scan::SCAN_DISCOVERED_MOVIE_MONITORED,
        )
        .await;

        // The one show someone adds and asks for season 2 of.
        let added = show(&db, &library, "Added Show", AutoDownloadMode::None).await;
        let mut chosen = BTreeSet::new();
        let mut other = BTreeSet::new();
        for number in 1..=4 {
            let s1 = episode(
                &db,
                &added,
                1,
                number,
                Some(now() - Duration::days(90)),
                false,
            )
            .await;
            other.insert(s1.id);
            let s2 = episode(
                &db,
                &added,
                2,
                number,
                Some(now() - Duration::days(30)),
                false,
            )
            .await;
            chosen.insert(s2.id);
        }
        assert!(
            discover_at(&db, now()).await.is_empty(),
            "nothing is enrolled yet"
        );

        let (_, outcome) = enrol_show(
            &db,
            &added,
            AutoDownloadMode::Wanted,
            &EpisodeSelection {
                seasons: vec![2],
                episode_ids: Vec::new(),
            },
            now(),
        )
        .await
        .unwrap();
        assert_eq!(
            outcome,
            EnrolmentOutcome {
                aired: 4,
                upcoming: 0
            }
        );

        let candidates = discover_at(&db, now()).await;
        assert_eq!(
            hunted_shows(&candidates),
            BTreeSet::from([added.id.clone()])
        );
        assert_eq!(hunted_episodes(&candidates), chosen);
        (chosen, other)
    };

    // Restart: a new connection to the same file, the schema bootstrapped again.
    let db = open(&url).await;
    let candidates = discover_at(&db, now() + Duration::hours(1)).await;
    let hunted = hunted_episodes(&candidates);
    assert_eq!(hunted, chosen_ids);
    assert!(hunted.is_disjoint(&other_ids));
    let preview = preview_scope(&db, &[], now()).await.unwrap();
    assert_eq!(preview.targets, 4);
    assert_eq!(
        preview.unmonitored_titles, 13,
        "twelve shows and a movie stay off"
    );
}

// ---------------------------------------------------------------------------
// #53: future episodes from a cutoff fixed at enrolment
// ---------------------------------------------------------------------------

#[tokio::test]
async fn future_only_takes_an_unaired_premiere_already_listed_and_a_later_synced_episode() {
    let db = database().await;
    let library = library(&db).await;
    let show = show(&db, &library, "Premiere Show", AutoDownloadMode::None).await;
    // Season 1 is back-catalogue, flagged wanted by the old import.
    let old = episode(&db, &show, 1, 1, Some(now() - Duration::days(200)), true).await;
    episode(&db, &show, 1, 2, Some(now() - Duration::days(193)), true).await;
    // A two-episode premiere already in the catalogue, airing together tomorrow evening.
    let premiere_at = now() + Duration::hours(30);
    let first = episode(&db, &show, 2, 1, Some(premiere_at), false).await;
    let second = episode(&db, &show, 2, 2, Some(premiere_at), false).await;
    // Ignored ahead of time.
    episode_with(&db, &show, 2, 9, Some(premiere_at), false, true).await;

    let (enrolled, outcome) = enrol_show(
        &db,
        &show,
        AutoDownloadMode::Future,
        &EpisodeSelection::default(),
        now(),
    )
    .await
    .unwrap();
    assert_eq!(enrolled.auto_download_mode, AutoDownloadMode::Future);
    assert_eq!(enrolled.monitor_from, Some(now().to_rfc3339()));
    assert_eq!(
        outcome,
        EnrolmentOutcome {
            aired: 0,
            upcoming: 2
        }
    );
    // Future only: the back-catalogue is no longer wanted.
    assert!(
        episodes_of(&db, &show)
            .await
            .iter()
            .filter(|episode| episode.season == 1)
            .all(|episode| !episode.wanted)
    );
    assert!(
        discover_at(&db, now()).await.is_empty(),
        "nothing has aired yet"
    );

    // A metadata sync adds episode 3 a week later, unwanted as every synced episode is.
    let third = episode(
        &db,
        &show,
        2,
        3,
        Some(premiere_at + Duration::days(7)),
        crate::services::metadata::providers::new_episode_wanted_default(),
    )
    .await;

    // After the premiere (and its grace period) both of its episodes are hunted.
    let after_premiere = premiere_at + Duration::hours(2);
    let hunted = hunted_episodes(&discover_at(&db, after_premiere).await);
    assert_eq!(
        hunted,
        BTreeSet::from([first.id.clone(), second.id.clone()])
    );
    // The hunt flags them wanted so status matches.
    let stored = episodes_of(&db, &show).await;
    assert!(stored.iter().find(|e| e.id == first.id).unwrap().wanted);
    assert!(!stored.iter().find(|e| e.id == old.id).unwrap().wanted);

    // Once episode 3 airs it joins them; the ignored episode and season 1 never do.
    let later = premiere_at + Duration::days(7) + Duration::hours(2);
    let hunted = hunted_episodes(&discover_at(&db, later).await);
    assert_eq!(
        hunted,
        BTreeSet::from([first.id.clone(), second.id.clone(), third.id.clone()])
    );
}

#[tokio::test]
async fn an_explicit_choice_survives_metadata_refreshes_and_new_episodes() {
    let db = database().await;
    let library = library(&db).await;
    let show = show(&db, &library, "Chosen Show", AutoDownloadMode::None).await;
    let picked = episode(&db, &show, 1, 1, Some(now() - Duration::days(10)), false).await;
    episode(&db, &show, 1, 2, Some(now() - Duration::days(3)), false).await;
    enrol_show(
        &db,
        &show,
        AutoDownloadMode::Wanted,
        &EpisodeSelection {
            seasons: Vec::new(),
            episode_ids: vec![picked.id.clone()],
        },
        now(),
    )
    .await
    .unwrap();
    // A refresh lists a new episode: created unwanted, so the explicit choice is unchanged.
    episode(
        &db,
        &show,
        1,
        3,
        Some(now() - Duration::days(1)),
        crate::services::metadata::providers::new_episode_wanted_default(),
    )
    .await;
    assert_eq!(
        hunted_episodes(&discover_at(&db, now()).await),
        BTreeSet::from([picked.id.clone()])
    );
}

// ---------------------------------------------------------------------------
// #54: the preview, its token and its confirmation
// ---------------------------------------------------------------------------

#[tokio::test]
async fn previewing_a_large_backlog_writes_nothing_and_reports_its_scope() {
    let db = database().await;
    let library = library(&db).await;
    let backlog = show(&db, &library, "Long Runner", AutoDownloadMode::All).await;
    for season in 1..=10 {
        for number in 1..=24 {
            episode(
                &db,
                &backlog,
                season,
                number,
                Some(now() - Duration::days(4000 - (season * 30 + number) as i64)),
                false,
            )
            .await;
        }
    }
    episode_with(
        &db,
        &backlog,
        11,
        1,
        Some(now() - Duration::days(2)),
        false,
        true,
    )
    .await;
    episode(&db, &backlog, 11, 2, Some(now() + Duration::days(5)), false).await;
    movie(&db, &library, "Wanted Movie", true).await;
    scanned_show(&db, &library, "Off Show", 3).await;

    let preview = preview_scope(&db, &[], now()).await.unwrap();
    assert!(!preview.enabled);
    assert_eq!(preview.targets, 241, "240 episodes and one movie");
    assert_eq!(preview.ignored, 1);
    assert_eq!(preview.upcoming, 1);
    assert_eq!(preview.unmonitored_titles, 1);
    assert_eq!(preview.unmonitored_items, 3);
    assert_eq!(preview.libraries.len(), 1);
    assert_eq!(preview.libraries[0].targets, 241);
    let long_runner = preview
        .titles
        .iter()
        .find(|title| title.title == show_ref(&backlog))
        .unwrap();
    assert_eq!(long_runner.targets, 240);
    assert_eq!(long_runner.seasons, (1..=10).collect::<Vec<_>>());

    // Read-only: ALL mode's wanted flags are not written, no search state or setting appears.
    assert!(episodes_of(&db, &backlog).await.iter().all(|e| !e.wanted));
    assert_eq!(setting(&db, "auto_download.search_state").await, None);
    assert_eq!(setting(&db, "auto_download.enabled").await, None);

    // The same scope gives the same token.
    let again = preview_scope(&db, &[], now()).await.unwrap();
    assert_eq!(again.token, preview.token);
}

#[tokio::test]
async fn confirmation_refuses_a_scope_that_changed_since_review() {
    let db = database().await;
    let library = library(&db).await;
    let show = show(&db, &library, "Picked Show", AutoDownloadMode::Wanted).await;
    episode(&db, &show, 1, 1, Some(now() - Duration::days(5)), true).await;
    let later_pick = episode(&db, &show, 1, 2, Some(now() - Duration::days(4)), false).await;

    let reviewed = preview_scope(&db, &[], now()).await.unwrap();
    assert_eq!(reviewed.targets, 1);

    // Someone picks another episode after the review.
    Episode::update_by_id(
        &db,
        &later_pick.id,
        crate::graphql::entities::UpdateEpisodeInput {
            wanted: Some(true),
            ..Default::default()
        },
    )
    .await
    .unwrap();

    match confirm_scope(&db, &[], &reviewed.token, true, now())
        .await
        .unwrap()
    {
        ConfirmOutcome::Changed { preview } => assert_eq!(preview.targets, 2),
        other => panic!("expected the change to be caught, got {other:?}"),
    }
    assert_eq!(setting(&db, "auto_download.enabled").await, None);

    let fresh = preview_scope(&db, &[], now()).await.unwrap();
    match confirm_scope(&db, &[], &fresh.token, true, now())
        .await
        .unwrap()
    {
        ConfirmOutcome::Applied {
            turned_off,
            preview,
        } => {
            assert_eq!(turned_off, 0);
            assert!(preview.enabled);
        }
        other => panic!("expected the reviewed scope to apply, got {other:?}"),
    }
    assert_eq!(
        setting(&db, "auto_download.enabled").await.as_deref(),
        Some("true")
    );
    assert!(AutoDownloadSettings::load(&db).await.enabled);
}

#[tokio::test]
async fn titles_left_out_of_the_review_are_turned_off_on_confirmation() {
    let db = database().await;
    let library = library(&db).await;
    let keep = show(&db, &library, "Keep", AutoDownloadMode::All).await;
    episode(&db, &keep, 1, 1, Some(now() - Duration::days(5)), false).await;
    let legacy = show(&db, &library, "Legacy Scan", AutoDownloadMode::Wanted).await;
    for number in 1..=5 {
        episode(
            &db,
            &legacy,
            1,
            number,
            Some(now() - Duration::days(50)),
            true,
        )
        .await;
    }

    let everything = preview_scope(&db, &[], now()).await.unwrap();
    assert_eq!(everything.targets, 6);
    let without_legacy = preview_scope(&db, &[show_ref(&legacy)], now())
        .await
        .unwrap();
    assert_eq!(without_legacy.targets, 1);
    assert_ne!(without_legacy.token, everything.token);
    assert!(
        without_legacy
            .titles
            .iter()
            .any(|title| title.title == show_ref(&legacy) && title.excluded)
    );

    // Confirming the full scope's token with an exclusion is a different scope: refused.
    assert!(matches!(
        confirm_scope(&db, &[show_ref(&legacy)], &everything.token, false, now())
            .await
            .unwrap(),
        ConfirmOutcome::Changed { .. }
    ));
    // Review without enabling: the legacy show is turned off, its wanted flags kept as intent.
    match confirm_scope(
        &db,
        &[show_ref(&legacy)],
        &without_legacy.token,
        false,
        now(),
    )
    .await
    .unwrap()
    {
        ConfirmOutcome::Applied {
            turned_off,
            preview,
        } => {
            assert_eq!(turned_off, 1);
            assert!(!preview.enabled);
            assert_eq!(preview.targets, 1);
        }
        other => panic!("expected the review to apply, got {other:?}"),
    }
    let legacy_now = Show::get(db.pool(), &legacy.id).await.unwrap().unwrap();
    assert_eq!(legacy_now.auto_download_mode, AutoDownloadMode::None);
    assert!(episodes_of(&db, &legacy).await.iter().all(|e| e.wanted));
    assert_eq!(
        hunted_shows(&discover_at(&db, now()).await),
        BTreeSet::from([keep.id.clone()])
    );
    assert_eq!(setting(&db, "auto_download.enabled").await, None);
}

#[tokio::test]
async fn the_preview_reports_sources_that_are_turned_off() {
    let db = database().await;
    let library = library(&db).await;
    let show = show(&db, &library, "Show", AutoDownloadMode::All).await;
    episode(&db, &show, 1, 1, Some(now() - Duration::days(5)), false).await;
    source(&db, "Off indexer", false).await;

    let preview = preview_scope(&db, &[], now()).await.unwrap();
    assert_eq!(preview.sources_enabled, 0);
    assert_eq!(preview.sources_disabled, 1);
    // The scope itself is still shown: what would be searched once a source is turned on.
    assert_eq!(preview.targets, 1);

    source(&db, "On indexer", true).await;
    let turned_on = preview_scope(&db, &[], now()).await.unwrap();
    assert_eq!(turned_on.sources_enabled, 1);
    assert_eq!(turned_on.sources_disabled, 1);
    assert_eq!(turned_on.targets, 1);

    // A review that said nothing could be searched is not a review of what the new source would
    // search: the old token is refused and nothing turns on.
    assert_ne!(turned_on.token, preview.token);
    match confirm_scope(&db, &[], &preview.token, true, now())
        .await
        .unwrap()
    {
        ConfirmOutcome::Changed { preview } => assert_eq!(preview.sources_enabled, 1),
        other => panic!("expected the source change to be caught, got {other:?}"),
    }
    assert_eq!(setting(&db, "auto_download.enabled").await, None);
    assert!(!AutoDownloadSettings::load(&db).await.enabled);
}

#[tokio::test]
async fn a_large_backlog_that_grows_after_review_is_not_turned_on() {
    let db = database().await;
    let library = library(&db).await;
    let backlog = show(&db, &library, "Backlog", AutoDownloadMode::All).await;
    for number in 1..=50 {
        episode(
            &db,
            &backlog,
            1,
            number,
            Some(now() - Duration::days(400)),
            false,
        )
        .await;
    }
    let reviewed = preview_scope(&db, &[], now()).await.unwrap();
    assert_eq!(reviewed.targets, 50);

    // A metadata refresh adds a season to an everything-missing show after the review.
    for number in 1..=10 {
        episode(
            &db,
            &backlog,
            2,
            number,
            Some(now() - Duration::days(30)),
            false,
        )
        .await;
    }
    match confirm_scope(&db, &[], &reviewed.token, true, now())
        .await
        .unwrap()
    {
        ConfirmOutcome::Changed { preview } => assert_eq!(preview.targets, 60),
        other => panic!("expected the larger backlog to be caught, got {other:?}"),
    }
    assert_eq!(setting(&db, "auto_download.enabled").await, None);
}

fn setting_row(key: &str, value: &str) -> AppSetting {
    AppSetting {
        id: "setting".to_string(),
        key: key.to_string(),
        value: value.to_string(),
        description: None,
        category: "auto_download".to_string(),
        created_at: String::new(),
        updated_at: String::new(),
    }
}

#[test]
fn a_stored_value_is_on_when_the_scheduler_would_read_it_as_on() {
    for on in [
        "true", " true ", "\"true\"", "\"on\"", "\"YES\"", "\"1\"", "on",
    ] {
        assert!(setting_value_is_on(on), "{on} turns it on");
    }
    for off in [
        "false",
        "\"off\"",
        "0",
        "1",
        "null",
        "",
        "\"sometimes\"",
        "{}",
    ] {
        assert!(!setting_value_is_on(off), "{off} does not turn it on");
    }
}

#[test]
fn only_a_write_that_turns_automatic_downloads_on_is_refused() {
    let enabled = |value: &str| setting_row("auto_download.enabled", value);
    let off = enabled("false");
    let on = enabled("true");

    // Created on, or switched on: refused.
    assert!(refuse_unreviewed_activation(None, Some(&on)).is_err());
    assert!(refuse_unreviewed_activation(Some(&off), Some(&on)).is_err());
    assert!(refuse_unreviewed_activation(Some(&off), Some(&enabled("\"on\""))).is_err());
    // Another row renamed onto the setting while its value reads as on: refused.
    let other = setting_row("custom.flag", "true");
    assert!(refuse_unreviewed_activation(Some(&other), Some(&on)).is_err());

    // Turning it off, creating it off, leaving it on and other settings: allowed.
    assert!(refuse_unreviewed_activation(Some(&on), Some(&off)).is_ok());
    assert!(refuse_unreviewed_activation(None, Some(&off)).is_ok());
    assert!(refuse_unreviewed_activation(Some(&on), Some(&on)).is_ok());
    assert!(refuse_unreviewed_activation(Some(&on), None).is_ok());
    assert!(
        refuse_unreviewed_activation(Some(&on), Some(&setting_row("custom.flag", "true"))).is_ok()
    );
    let interval = setting_row("auto_download.interval_minutes", "30");
    assert!(refuse_unreviewed_activation(None, Some(&interval)).is_ok());
    assert!(refuse_unreviewed_activation(None, Some(&setting_row("custom.flag", "true"))).is_ok());
}

async fn source(db: &Database, name: &str, enabled: bool) {
    crate::graphql::entities::Source::insert(
        db,
        crate::graphql::entities::CreateSourceInput {
            name: name.to_string(),
            source_type: "torrent_indexer".to_string(),
            definition_id: "fixture".to_string(),
            enabled,
            priority: 50,
            media_types: "tv".to_string(),
            site_url: None,
            supports_search: true,
            supports_tv_search: true,
            supports_movie_search: false,
            supports_music_search: false,
            supports_book_search: false,
            credentials: String::new(),
            settings: None,
            last_error: None,
            error_count: 0,
            last_success_at: None,
            last_error_at: None,
            health_status: None,
            health_kind: None,
            last_checked_at: None,
            next_check_at: None,
            login_attempted_at: None,
        },
    )
    .await
    .unwrap();
}
