//! Where matched files end up: one folder per artist, files a scan skipped as unchanged still
//! organized, and the folders organizing empties removed. See `docs/design.md` (Q27, Q63-Q65).

use super::*;
use crate::graphql::entities::{
    Album, Artist, CreateAlbumInput, CreateArtistInput, CreateEpisodeInput, CreateLibraryInput,
    CreateMediaFileInput, CreateMovieInput, CreateShowInput, CreateTrackInput, CreateUserInput,
    Episode, Library, LibraryScanRun, MediaFile, MediaFileWhereInput, Movie, Show, Track, User,
};
use crate::services::library_storage::{
    EntryMeta, PlaceOutcome, Storage, StorageCapabilities, StorageError, StorageKind,
    StorageLocation, StorageResult, ToolInput, WalkStream,
};
use graphql_orm::graphql::filters::StringFilter;

const MUSIC_PATTERN: &str = "{artist}/{album} ({year})/{track:02} - {title}.{ext}";
const MOVIE_PATTERN: &str = "{title} ({year})/{title} ({year}).{ext}";

// ---- Pure rules ----------------------------------------------------------------------------

fn track_facts(artist: Option<&str>) -> TargetFacts {
    TargetFacts::Track {
        title: "Welcome to the Jungle".to_string(),
        album_name: "Appetite for Destruction".to_string(),
        album_year: Some(1987),
        track_number: 1,
        disc_number: Some(1),
        discs: 1,
        artist_name: artist.map(str::to_string),
    }
}

#[test]
fn an_artist_has_one_folder_whichever_apostrophe_a_source_spells_it_with() {
    let plain = track_facts(Some("Guns N' Roses"))
        .relative_path(MUSIC_PATTERN, "01.mp3", "mp3")
        .unwrap();
    let curly = track_facts(Some("Guns N\u{2019} Roses"))
        .relative_path(MUSIC_PATTERN, "01.mp3", "mp3")
        .unwrap();
    let opening = track_facts(Some("Guns N\u{2018} Roses"))
        .relative_path(MUSIC_PATTERN, "01.mp3", "mp3")
        .unwrap();
    assert_eq!(
        plain,
        PathBuf::from(
            "Guns N' Roses/Appetite for Destruction (1987)/01 - Welcome to the Jungle.mp3"
        )
    );
    assert_eq!(plain, curly);
    assert_eq!(plain, opening);
    // The same sanitising covers every name, so the title and album agree too.
    assert_eq!(
        sanitize_for_filename("Don\u{2019}t Cry: Live?"),
        "Don't Cry_ Live_"
    );
}

#[test]
fn a_placeholder_artist_is_never_a_folder() {
    for artist in [
        None,
        Some(""),
        Some("  "),
        Some("Unknown Artist"),
        Some("unknown artist"),
    ] {
        let error = track_facts(artist)
            .relative_path(MUSIC_PATTERN, "01.mp3", "mp3")
            .expect_err("no folder for an unknown artist");
        assert_eq!(error.to_string(), ARTIST_UNKNOWN_REASON, "{artist:?}");
    }
    // A real name that merely contains the words is fine.
    assert!(
        track_facts(Some("Unknown Artist Collective"))
            .relative_path(MUSIC_PATTERN, "01.mp3", "mp3")
            .is_ok()
    );
}

#[test]
fn only_the_albums_artist_record_names_the_folder() {
    // `TargetFacts::Track` carries no per-track artist at all: a guest credit on one track can
    // not put that track in a folder of its own.
    let facts = track_facts(Some("Guns N' Roses"));
    let TargetFacts::Track { artist_name, .. } = &facts else {
        unreachable!()
    };
    assert_eq!(artist_name.as_deref(), Some("Guns N' Roses"));
}

// ---- Show folders (Q145) -------------------------------------------------------------------

fn episode_path(pattern: &str, show: &str, year: Option<i32>) -> String {
    TargetFacts::Episode {
        show_name: show.to_string(),
        show_year: year,
        season: 1,
        episode: 1,
        title: Some("The End".to_string()),
    }
    .relative_path(pattern, "release.mkv", "mkv")
    .unwrap()
    .to_string_lossy()
    .into_owned()
}

#[test]
fn a_show_folder_carries_the_year_and_a_show_without_one_is_just_its_name() {
    assert_eq!(
        episode_path(TV_DEFAULT_NAMING_PATTERN, "Fallout", Some(2024)),
        "Fallout (2024)/Season 01/Fallout - S01E01 - The End.mkv"
    );
    assert_eq!(
        episode_path(TV_DEFAULT_NAMING_PATTERN, "Fallout", None),
        "Fallout/Season 01/Fallout - S01E01 - The End.mkv",
        "no empty brackets and no stray space"
    );
    // A year that is not a year counts as none.
    assert_eq!(
        episode_path(TV_DEFAULT_NAMING_PATTERN, "Fallout", Some(0)),
        "Fallout/Season 01/Fallout - S01E01 - The End.mkv"
    );
    // `{show}` stays the plain name, so the previous default still names the folder without it.
    assert_eq!(
        episode_path(TV_PREVIOUS_DEFAULT_NAMING_PATTERN, "Fallout", Some(2024)),
        "Fallout/Season 01/Fallout - S01E01 - The End.mkv"
    );
    // A name that already ends in the year is not given it twice.
    assert_eq!(
        episode_path(TV_DEFAULT_NAMING_PATTERN, "Doctor Who (2005)", Some(2005)),
        "Doctor Who (2005)/Season 01/Doctor Who (2005) - S01E01 - The End.mkv"
    );
    // Names are sanitised exactly as before.
    assert_eq!(
        episode_path(
            TV_DEFAULT_NAMING_PATTERN,
            "Marvel's Agents: S.H.I.E.L.D.",
            Some(2013)
        ),
        "Marvel's Agents_ S.H.I.E.L.D (2013)/Season 01/Marvel's Agents_ S.H.I.E.L.D - S01E01 - The End.mkv"
    );
}

#[test]
fn a_missing_year_takes_its_brackets_and_one_separator_with_it() {
    for (pattern, with_year, without_year) in [
        ("{show} ({year})", "Show (1999)", "Show"),
        ("{show} [{year}]", "Show [1999]", "Show"),
        ("({year}) {show}", "(1999) Show", "Show"),
        ("{show} {year}", "Show 1999", "Show"),
        ("{year} - {show}", "1999 - Show", "Show"),
        (
            "{show}.{year}.S{season:02}E{episode:02}.{ext}",
            "Show.1999.S01E01.mkv",
            "Show.S01E01.mkv",
        ),
        (
            "{show} - {year} - S{season:02}E{episode:02}.{ext}",
            "Show - 1999 - S01E01.mkv",
            "Show - S01E01.mkv",
        ),
        (
            "{show} ({year}) - S{season:02}E{episode:02}.{ext}",
            "Show (1999) - S01E01.mkv",
            "Show - S01E01.mkv",
        ),
        // A folder named by the year alone is left out, not made with an empty name.
        ("{year}/{show}.{ext}", "1999/Show.mkv", "Show.mkv"),
    ] {
        let render = |year| {
            apply_tv_naming_pattern(pattern, "Show", year, 1, 1, None, "mkv")
                .to_string_lossy()
                .into_owned()
        };
        assert_eq!(render(Some(1999)), with_year, "{pattern}");
        assert_eq!(render(None), without_year, "{pattern}");
    }
}

#[test]
fn movie_and_music_patterns_with_a_year_are_unchanged() {
    assert_eq!(
        apply_movie_naming_pattern(MOVIE_PATTERN, "Arrival", Some(2016), "a.mkv", "mkv"),
        PathBuf::from("Arrival (2016)/Arrival (2016).mkv")
    );
    assert_eq!(
        track_facts(Some("Guns N' Roses"))
            .relative_path(MUSIC_PATTERN, "01.flac", "flac")
            .unwrap(),
        PathBuf::from(
            "Guns N' Roses/Appetite for Destruction (1987)/01 - Welcome to the Jungle.flac"
        )
    );
}

#[tokio::test]
async fn cleanup_removes_empty_show_and_season_trees_but_keeps_any_folder_with_a_file()
-> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    // Made ahead of any file by the old folder step.
    std::fs::create_dir_all(root.join("Babylon 5 (1993)/Season 01"))?;
    std::fs::create_dir_all(root.join("Babylon 5 (1993)/Season 02"))?;
    // Emptied by the move into the folder with the year.
    std::fs::create_dir_all(root.join("Fallout/Season 01"))?;
    std::fs::create_dir_all(root.join("Fallout (2024)/Season 01"))?;
    std::fs::write(
        root.join("Fallout (2024)/Season 01/Fallout - S01E01 - The End.mkv"),
        b"video",
    )?;
    // Artwork and an .nfo keep their folders; an empty season beside them still goes.
    std::fs::create_dir_all(root.join("Andor (2022)/Season 02"))?;
    std::fs::write(root.join("Andor (2022)/folder.jpg"), b"art")?;
    std::fs::create_dir_all(root.join("Severance/Season 01"))?;
    std::fs::write(root.join("Severance/Season 01/tvshow.nfo"), b"nfo")?;
    std::fs::create_dir_all(root.join(LIBRARY_TRASH_DIR).join("Old Show/Season 01"))?;

    LibraryScanService::cleanup_empty_unprotected_folders(root, &HashSet::from([root.into()]))
        .await?;

    assert!(!root.join("Babylon 5 (1993)").exists());
    assert!(!root.join("Fallout").exists());
    assert!(
        root.join("Fallout (2024)/Season 01/Fallout - S01E01 - The End.mkv")
            .exists()
    );
    assert!(root.join("Andor (2022)/folder.jpg").exists());
    assert!(!root.join("Andor (2022)/Season 02").exists());
    assert!(root.join("Severance/Season 01/tvshow.nfo").exists());
    assert!(
        root.join(LIBRARY_TRASH_DIR)
            .join("Old Show/Season 01")
            .exists(),
        "the trash is never tidied"
    );
    assert!(root.exists());
    Ok(())
}

#[tokio::test]
async fn cleanup_removes_nothing_when_the_storage_cannot_be_reached() -> anyhow::Result<()> {
    // No provider knows this share, so it is unavailable, not empty: nothing to remove, no error.
    LibraryScanService::cleanup_empty_unprotected_folders(
        Path::new("smb://unconnected.invalid/media/TV Shows"),
        &HashSet::new(),
    )
    .await?;
    // A library folder that is not there is left alone too.
    let temp = tempfile::tempdir()?;
    let gone = temp.path().join("not-mounted");
    LibraryScanService::cleanup_empty_unprotected_folders(&gone, &HashSet::new()).await?;
    assert!(!gone.exists());
    Ok(())
}

// ---- Empty folders -------------------------------------------------------------------------

#[tokio::test]
async fn cleanup_removes_whole_empty_trees_and_never_the_root() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    std::fs::create_dir_all(root.join("Old Artist/Old Album/Disc 1"))?;
    std::fs::create_dir_all(root.join("Old Artist/Another Album"))?;
    std::fs::create_dir_all(root.join("Kept Artist/Kept Album"))?;
    std::fs::write(root.join("Kept Artist/Kept Album/01.mp3"), b"audio")?;

    LibraryScanService::cleanup_empty_unprotected_folders(root, &HashSet::new()).await?;

    assert!(
        !root.join("Old Artist").exists(),
        "the whole empty tree goes"
    );
    assert!(root.join("Kept Artist/Kept Album/01.mp3").exists());
    assert!(root.exists(), "never the library root");
    Ok(())
}

#[tokio::test]
async fn cleanup_keeps_a_folder_with_any_file_hidden_ones_included() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    std::fs::create_dir_all(root.join("Artist/Album"))?;
    std::fs::write(root.join("Artist/Album/.DS_Store"), b"finder")?;
    std::fs::create_dir_all(root.join("Other/Nested"))?;
    std::fs::write(root.join("Other/cover.jpg"), b"art")?;

    LibraryScanService::cleanup_empty_unprotected_folders(root, &HashSet::new()).await?;

    assert!(root.join("Artist/Album/.DS_Store").exists());
    assert!(root.join("Other/cover.jpg").exists());
    assert!(
        !root.join("Other/Nested").exists(),
        "its empty child still goes"
    );
    Ok(())
}

#[tokio::test]
async fn cleanup_never_touches_the_trash_or_other_hidden_folders() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    // Trash with a file, and a nested empty folder inside it.
    std::fs::create_dir_all(root.join(LIBRARY_TRASH_DIR).join("emptied"))?;
    std::fs::write(
        root.join(LIBRARY_TRASH_DIR).join("1234-Track.mp3"),
        b"recoverable",
    )?;
    // An empty hidden folder, as a sync tool leaves, and a folder holding only one.
    std::fs::create_dir_all(root.join(".stfolder"))?;
    std::fs::create_dir_all(root.join("Synced/.stfolder"))?;
    // An empty trash is still left alone.
    let empty_library = tempfile::tempdir()?;
    std::fs::create_dir_all(empty_library.path().join(LIBRARY_TRASH_DIR))?;

    LibraryScanService::cleanup_empty_unprotected_folders(root, &HashSet::new()).await?;
    LibraryScanService::cleanup_empty_unprotected_folders(empty_library.path(), &HashSet::new())
        .await?;

    assert!(root.join(LIBRARY_TRASH_DIR).join("1234-Track.mp3").exists());
    assert!(root.join(LIBRARY_TRASH_DIR).join("emptied").exists());
    assert!(root.join(".stfolder").exists());
    assert!(root.join("Synced/.stfolder").exists());
    assert!(empty_library.path().join(LIBRARY_TRASH_DIR).exists());
    Ok(())
}

#[test]
fn removing_upward_stops_at_a_folder_in_use_the_root_and_expected_folders() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    std::fs::create_dir_all(root.join("Artist/Album/Disc 1"))?;
    std::fs::create_dir_all(root.join("Artist/Other Album"))?;
    std::fs::write(root.join("Artist/Other Album/01.mp3"), b"audio")?;

    // The empty chain goes as far as the first folder with something in it.
    let removed = remove_empty_folders_upward(
        root,
        &root.join("Artist/Album/Disc 1"),
        &HashSet::from([root.to_path_buf()]),
    );
    assert_eq!(
        removed,
        vec![root.join("Artist/Album/Disc 1"), root.join("Artist/Album")]
    );
    assert!(root.join("Artist/Other Album/01.mp3").exists());

    // Everything empty goes, but not the root.
    std::fs::remove_file(root.join("Artist/Other Album/01.mp3"))?;
    let removed = remove_empty_folders_upward(
        root,
        &root.join("Artist/Other Album"),
        &HashSet::from([root.to_path_buf()]),
    );
    assert_eq!(removed.len(), 2);
    assert!(root.exists());
    assert!(!root.join("Artist").exists());

    // A folder a library item expects stays, and so does everything above it.
    std::fs::create_dir_all(root.join("Show/Season 01"))?;
    let removed = remove_empty_folders_upward(
        root,
        &root.join("Show/Season 01"),
        &HashSet::from([root.join("Show/Season 01")]),
    );
    assert!(removed.is_empty());
    assert!(root.join("Show/Season 01").exists());
    Ok(())
}

// ---- Scans and organize, on a real database ----------------------------------------------

/// The entity futures are deeper than a debug test thread's default stack; production runs
/// them on 8 MiB (see `main.rs`), so these tests do too.
fn on_big_stack<F>(name: &str, test: fn() -> F) -> anyhow::Result<()>
where
    F: std::future::Future<Output = anyhow::Result<()>> + 'static,
{
    std::thread::Builder::new()
        .name(name.to_string())
        .stack_size(8 * 1024 * 1024)
        .spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?;
            runtime.block_on(test())
        })?
        .join()
        .map_err(|_| anyhow::anyhow!("{name} panicked"))?
}

struct Harness {
    _temp: tempfile::TempDir,
    services: Arc<crate::services::ServicesManager>,
    database: Arc<crate::services::DatabaseService>,
    scanner: Arc<LibraryScanService>,
    library: Library,
    root: PathBuf,
}

impl Harness {
    async fn new(
        library_type: &str,
        naming_pattern: &str,
        auto_organize: bool,
    ) -> anyhow::Result<Self> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().join("library");
        std::fs::create_dir_all(&root)?;
        let services = crate::services::ServicesManager::builder()
            .add_service(crate::services::DatabaseServiceConfig {
                database_url: format!("sqlite://{}", temp.path().join("librarian.db").display()),
                connect_timeout: Duration::from_secs(5),
            })
            .add_service(crate::services::AuthConfig::for_tests())
            .add_service(crate::services::GraphqlServiceConfig { server_port: 0 })
            .add_service(LibraryScanServiceConfig {
                autoscan_poll_interval: Duration::from_secs(3600),
                analyze_workers: 1,
            })
            .start()
            .await?;
        let database = services
            .get_database()
            .await
            .context("database service missing")?;
        let user = User::insert(
            database.pool(),
            CreateUserInput {
                username: "organize-owner".to_string(),
                email: Some("organize-owner@example.test".to_string()),
                password_hash: "test-only".to_string(),
                role: "Member".to_string(),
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
        .await?;
        let library = Library::insert(
            database.pool(),
            CreateLibraryInput {
                user_id: user.id,
                name: format!("{library_type} organize test"),
                path: root.to_string_lossy().to_string(),
                library_type: library_type.to_string(),
                icon: None,
                color: None,
                auto_scan: false,
                auto_organize,
                auto_resolve_duplicates: None,
                naming_pattern: naming_pattern.to_string(),
                scan_interval_minutes: 60,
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
        .await?;
        let scanner = services
            .get_library_scan()
            .await
            .context("library scan service missing")?;
        Ok(Self {
            _temp: temp,
            services,
            database,
            scanner,
            library,
            root,
        })
    }

    fn write(&self, relative: &str, bytes: &[u8]) -> PathBuf {
        let path = self.root.join(relative);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, bytes).unwrap();
        path
    }

    async fn scan(&self) -> anyhow::Result<LibraryScanRun> {
        let run_id = self
            .scanner
            .queue_scan(&self.library.id)
            .await?
            .scan_run_id
            .context("scan did not return a run id")?;
        for _ in 0..1200 {
            if let Some(run) = LibraryScanRun::get(self.database.pool().pool(), &run_id).await?
                && matches!(
                    run.status.as_str(),
                    "COMPLETED" | "COMPLETED_WITH_ISSUES" | "FAILED" | "CANCELLED"
                )
            {
                return Ok(run);
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        anyhow::bail!("scan did not finish in time")
    }

    async fn media_files(&self) -> anyhow::Result<Vec<MediaFile>> {
        let mut files = Vec::new();
        loop {
            let rows = MediaFile::query(self.database.pool().pool())
                .filter(MediaFileWhereInput {
                    library_id: Some(StringFilter {
                        eq: Some(self.library.id.clone()),
                        ..Default::default()
                    }),
                    ..Default::default()
                })
                .offset(files.len() as i64)
                .limit(100)
                .fetch_all()
                .await?;
            let last = rows.len() < 100;
            files.extend(rows);
            if last {
                return Ok(files);
            }
        }
    }

    async fn media_file_at(&self, path: &Path) -> anyhow::Result<MediaFile> {
        self.media_files()
            .await?
            .into_iter()
            .find(|file| Path::new(&file.path) == path)
            .with_context(|| format!("no media file at {}", path.display()))
    }

    async fn movie(&self, title: &str, year: i32) -> anyhow::Result<Movie> {
        Ok(Movie::insert(
            self.database.pool(),
            CreateMovieInput {
                locked_fields: None,
                library_id: self.library.id.clone(),
                user_id: self.library.user_id.clone(),
                title: title.to_string(),
                sort_title: None,
                original_title: None,
                year: Some(year),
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
                release_date: None,
                certification: None,
                digital_release_date: None,
                physical_release_date: None,
                monitored: true,
                tmdb_status: None,
                wanted: false,
                ignored: None,
                download_status: None,
                has_file: false,
                media_file_id: None,
                quality_profile_id: None,
            },
        )
        .await?)
    }

    async fn artist(&self, name: &str) -> anyhow::Result<Artist> {
        Ok(Artist::insert(
            self.database.pool(),
            CreateArtistInput {
                locked_fields: None,
                library_id: self.library.id.clone(),
                user_id: self.library.user_id.clone(),
                name: name.to_string(),
                sort_name: None,
                musicbrainz_id: None,
                bio: None,
                disambiguation: None,
                image_url: None,
                album_count: None,
                track_count: None,
                total_duration_secs: None,
            },
        )
        .await?)
    }

    async fn album(&self, artist: &Artist, name: &str, year: i32) -> anyhow::Result<Album> {
        Ok(Album::insert(
            self.database.pool(),
            CreateAlbumInput {
                locked_fields: None,
                artist_id: artist.id.clone(),
                library_id: self.library.id.clone(),
                user_id: self.library.user_id.clone(),
                name: name.to_string(),
                sort_name: None,
                year: Some(year),
                musicbrainz_id: None,
                album_type: None,
                genres: Vec::new(),
                label: None,
                country: None,
                release_date: None,
                cover_url: None,
                track_count: None,
                disc_count: None,
                total_duration_secs: None,
                auto_download: false,
                auto_download_mode: AutoDownloadMode::None,
                quality_profile_id: None,
                has_files: false,
                size_bytes: None,
                path: None,
            },
        )
        .await?)
    }

    /// A track whose own artist credit is whatever the source said, which has no say in where
    /// its file goes.
    async fn track(
        &self,
        album: &Album,
        number: i32,
        title: &str,
        credited_as: Option<&str>,
    ) -> anyhow::Result<Track> {
        Ok(Track::insert(
            self.database.pool(),
            CreateTrackInput {
                album_id: album.id.clone(),
                library_id: self.library.id.clone(),
                title: title.to_string(),
                track_number: number,
                disc_number: Some(1),
                musicbrainz_id: None,
                isrc: None,
                duration_secs: None,
                explicit: false,
                artist_name: credited_as.map(str::to_string),
                artist_id: None,
                wanted: false,
                ignored: None,
                media_file_id: None,
            },
        )
        .await?)
    }

    async fn show(&self, name: &str, year: Option<i32>) -> anyhow::Result<Show> {
        Ok(Show::insert(
            self.database.pool(),
            CreateShowInput {
                locked_fields: None,
                library_id: self.library.id.clone(),
                user_id: self.library.user_id.clone(),
                name: name.to_string(),
                sort_name: None,
                year,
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
                auto_download: false,
                auto_download_mode: AutoDownloadMode::None,
                monitor_from: None,
                quality_profile_id: None,
                path: None,
            },
        )
        .await?)
    }

    async fn episode(
        &self,
        show: &Show,
        season: i32,
        number: i32,
        title: &str,
    ) -> anyhow::Result<Episode> {
        Ok(Episode::insert(
            self.database.pool(),
            CreateEpisodeInput {
                locked_fields: None,
                show_id: show.id.clone(),
                season,
                episode: number,
                absolute_number: None,
                title: Some(title.to_string()),
                overview: None,
                air_date: None,
                air_stamp: None,
                runtime: None,
                still_url: None,
                tvmaze_id: None,
                tmdb_id: None,
                tvdb_id: None,
                wanted: false,
                ignored: None,
                media_file_id: None,
            },
        )
        .await?)
    }

    /// `known_file` for an episode.
    async fn known_episode_file(&self, path: &Path, episode_id: &str) -> anyhow::Result<MediaFile> {
        self.known_linked_file(path, None, Some(episode_id), None)
            .await
    }

    /// A file already known to the library and unchanged since the last scan: its size and
    /// modification time are what the scan will see, so the scan skips it.
    async fn known_file(
        &self,
        path: &Path,
        movie_id: Option<&str>,
        track_id: Option<&str>,
    ) -> anyhow::Result<MediaFile> {
        self.known_linked_file(path, movie_id, None, track_id).await
    }

    async fn known_linked_file(
        &self,
        path: &Path,
        movie_id: Option<&str>,
        episode_id: Option<&str>,
        track_id: Option<&str>,
    ) -> anyhow::Result<MediaFile> {
        self.known_linked_file_as(
            path,
            path.to_string_lossy().to_string(),
            movie_id,
            episode_id,
            track_id,
        )
        .await
    }

    /// Like [`known_linked_file`](Self::known_linked_file), recorded under `stored` (an
    /// `smb://` path for a simulated share) while its size and time come from `path`.
    async fn known_linked_file_as(
        &self,
        path: &Path,
        stored: String,
        movie_id: Option<&str>,
        episode_id: Option<&str>,
        track_id: Option<&str>,
    ) -> anyhow::Result<MediaFile> {
        let metadata = std::fs::metadata(path)?;
        let modified_at =
            DateTime::<Utc>::from(metadata.modified()?).to_rfc3339_opts(SecondsFormat::Nanos, true);
        Ok(MediaFile::insert(
            self.database.pool(),
            CreateMediaFileInput {
                library_id: Some(self.library.id.clone()),
                episode_id: episode_id.map(str::to_string),
                movie_id: movie_id.map(str::to_string),
                track_id: track_id.map(str::to_string),
                chapter_id: None,
                path: stored,
                relative_path: path
                    .strip_prefix(&self.root)
                    .ok()
                    .map(|relative| relative.to_string_lossy().to_string()),
                original_name: path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .map(str::to_string),
                size: i64::try_from(metadata.len())?,
                container: None,
                video_codec: None,
                audio_codec: None,
                width: None,
                height: None,
                duration: None,
                bitrate: None,
                resolution: None,
                is_hdr: false,
                hdr_type: None,
                closed_captions: None,
                audio_channels: None,
                metadata: None,
                content_type: None,
                added_at: "2026-11-01T00:00:00Z".to_string(),
                analyzed_at: Some("2026-11-01T00:00:00Z".to_string()),
                file_modified_at: Some(modified_at),
                match_type: Some("auto".to_string()),
                matched_by_user_id: None,
                match_confirmed_at: None,
                quality_status: Some("optimal".to_string()),
                picture_crop: None,
                storyboard: None,
                previews_checked_at: None,
            },
        )
        .await?)
    }

    async fn stop(self) -> anyhow::Result<()> {
        self.services.stop_all().await?;
        Ok(())
    }
}

#[test]
fn a_scan_organizes_an_unchanged_matched_movie_that_is_loose_in_the_library_root()
-> anyhow::Result<()> {
    on_big_stack("organize-loose-movie", loose_movie_case)
}

async fn loose_movie_case() -> anyhow::Result<()> {
    let h = Harness::new("movies", MOVIE_PATTERN, true).await?;
    let patriot = h.movie("Patriot Games", 1992).await?;
    let clear = h.movie("Clear and Present Danger", 1994).await?;
    let loose = h.write("Patriot Games (1992).mp4", b"patriot games");
    let foldered = h.write(
        "Clear and Present Danger (1994)/Clear and Present Danger (1994).mp4",
        b"clear and present danger",
    );
    let patriot_file = h.known_file(&loose, Some(&patriot.id), None).await?;
    h.known_file(&foldered, Some(&clear.id), None).await?;

    let run = h.scan().await?;

    let moved = h.root.join("Patriot Games (1992)/Patriot Games (1992).mp4");
    assert!(moved.exists(), "the loose file is in its own folder");
    assert!(!loose.exists());
    assert!(foldered.exists(), "a file already in place stays");
    let row = MediaFile::get(h.database.pool().pool(), &patriot_file.id)
        .await?
        .context("media file vanished")?;
    assert_eq!(Path::new(&row.path), moved);
    assert_eq!(
        row.relative_path.as_deref(),
        Some("Patriot Games (1992)/Patriot Games (1992).mp4")
    );
    assert_eq!(row.movie_id.as_deref(), Some(patriot.id.as_str()));
    assert_eq!(h.media_files().await?.len(), 2, "nothing new was recorded");
    // Both files were skipped as unchanged: nothing was matched again.
    assert_eq!(run.matched_count, 2);
    assert_eq!(run.discovered_count, 2);

    // A later scan has nothing left to do and leaves it where it is.
    h.scan().await?;
    assert!(moved.exists());
    assert_eq!(
        h.media_file_at(&moved).await?.id,
        patriot_file.id,
        "still the same record"
    );
    h.stop().await
}

#[test]
fn a_scan_with_organize_off_leaves_an_unchanged_loose_movie_alone() -> anyhow::Result<()> {
    on_big_stack("organize-off-loose-movie", organize_off_case)
}

async fn organize_off_case() -> anyhow::Result<()> {
    let h = Harness::new("movies", MOVIE_PATTERN, false).await?;
    let patriot = h.movie("Patriot Games", 1992).await?;
    let loose = h.write("Patriot Games (1992).mp4", b"patriot games");
    h.known_file(&loose, Some(&patriot.id), None).await?;
    h.write("Stale/Tree/.keep-me", b"x");

    h.scan().await?;

    assert!(
        loose.exists(),
        "without auto-organize files are never moved"
    );
    assert!(h.root.join("Stale/Tree/.keep-me").exists());
    h.stop().await
}

#[test]
fn a_scan_gathers_one_artist_into_one_folder_and_removes_what_it_empties() -> anyhow::Result<()> {
    on_big_stack("organize-one-artist", one_artist_case)
}

async fn one_artist_case() -> anyhow::Result<()> {
    let h = Harness::new("music", MUSIC_PATTERN, true).await?;
    // One Artist record, as the live library has, under the curly spelling a source credited.
    let artist = h.artist("Guns N\u{2019} Roses").await?;
    let appetite = h.album(&artist, "Appetite for Destruction", 1987).await?;
    let illusion = h.album(&artist, "Use Your Illusion II", 1991).await?;
    // Tracks credited differently, or to nobody: the per-track credit decides nothing.
    let jungle = h.track(&appetite, 1, "Welcome to the Jungle", None).await?;
    let easy = h
        .track(&appetite, 2, "It's So Easy", Some("Guns N\u{2019} Roses"))
        .await?;
    let nightrain = h
        .track(&appetite, 3, "Nightrain", Some("Guns N' Roses"))
        .await?;
    let civil = h.track(&illusion, 1, "Civil War", None).await?;

    let unknown_1 = h.write(
        "Unknown Artist/Appetite for Destruction (1987)/01 - Welcome to the Jungle.mp3",
        b"jungle",
    );
    let curly = h.write(
        "Guns N\u{2019} Roses/Appetite for Destruction (1987)/02 - It's So Easy.mp3",
        b"easy",
    );
    let right = h.write(
        "Guns N' Roses/Appetite for Destruction (1987)/03 - Nightrain.mp3",
        b"nightrain",
    );
    let unknown_2 = h.write(
        "Unknown Artist/Use Your Illusion II (1991)/01 - Civil War.mp3",
        b"civil war",
    );
    for (path, track) in [
        (&unknown_1, &jungle),
        (&curly, &easy),
        (&right, &nightrain),
        (&unknown_2, &civil),
    ] {
        h.known_file(path, None, Some(&track.id)).await?;
    }
    // Folders left over from an earlier layout, a folder in use, and the trash.
    std::fs::create_dir_all(h.root.join("Old Artist/Old Album/Disc 1"))?;
    h.write("Cover Art/.hidden", b"x");
    h.write(
        &format!("{LIBRARY_TRASH_DIR}/0000-Duplicate.mp3"),
        b"trashed",
    );
    std::fs::create_dir_all(h.root.join(LIBRARY_TRASH_DIR).join("empty"))?;

    h.scan().await?;

    let folder = h.root.join("Guns N' Roses");
    let expected = [
        (
            &jungle,
            folder.join("Appetite for Destruction (1987)/01 - Welcome to the Jungle.mp3"),
        ),
        (
            &easy,
            folder.join("Appetite for Destruction (1987)/02 - It's So Easy.mp3"),
        ),
        (
            &nightrain,
            folder.join("Appetite for Destruction (1987)/03 - Nightrain.mp3"),
        ),
        (
            &civil,
            folder.join("Use Your Illusion II (1991)/01 - Civil War.mp3"),
        ),
    ];
    for (track, path) in &expected {
        assert!(
            path.exists(),
            "{} is in the one artist folder",
            path.display()
        );
        let file = h.media_file_at(path).await?;
        assert_eq!(file.track_id.as_deref(), Some(track.id.as_str()));
    }
    assert!(
        !h.root.join("Unknown Artist").exists(),
        "no placeholder folder"
    );
    assert!(
        !h.root.join("Guns N\u{2019} Roses").exists(),
        "no second spelling of the artist"
    );
    let artist_folders: Vec<String> = std::fs::read_dir(&h.root)?
        .filter_map(Result::ok)
        .map(|entry| entry.file_name().to_string_lossy().to_string())
        .filter(|name| name.starts_with("Guns"))
        .collect();
    assert_eq!(artist_folders, vec!["Guns N' Roses".to_string()]);
    assert_eq!(h.media_files().await?.len(), 4, "no record was duplicated");

    // Empty trees go, but not a folder with a file, and not the trash.
    assert!(!h.root.join("Old Artist").exists());
    assert!(h.root.join("Cover Art/.hidden").exists());
    assert!(
        h.root
            .join(LIBRARY_TRASH_DIR)
            .join("0000-Duplicate.mp3")
            .exists()
    );
    assert!(h.root.join(LIBRARY_TRASH_DIR).join("empty").exists());
    assert!(h.root.exists());
    // The trash is not part of the library: nothing in it was recorded.
    assert!(
        h.media_files()
            .await?
            .iter()
            .all(|file| !file.path.contains(LIBRARY_TRASH_DIR))
    );
    h.stop().await
}

#[test]
fn organizing_never_overwrites_a_file_already_at_the_target() -> anyhow::Result<()> {
    on_big_stack("organize-no-clobber", no_clobber_case)
}

async fn no_clobber_case() -> anyhow::Result<()> {
    let h = Harness::new("music", MUSIC_PATTERN, true).await?;
    let artist = h.artist("Guns N' Roses").await?;
    let album = h.album(&artist, "Appetite for Destruction", 1987).await?;
    let track = h.track(&album, 1, "Welcome to the Jungle", None).await?;
    let stray = h.write(
        "Unknown Artist/Appetite for Destruction (1987)/01 - Welcome to the Jungle.mp3",
        b"the stray copy",
    );
    let occupant = h.write(
        "Guns N' Roses/Appetite for Destruction (1987)/01 - Welcome to the Jungle.mp3",
        b"a different file already here",
    );
    h.known_file(&stray, None, Some(&track.id)).await?;
    // The occupant belongs to a track nothing can plan a path for, so it stays where it is and
    // nothing frees the stray's target.
    let unnamed = h.artist("Unknown Artist").await?;
    let other_album = h.album(&unnamed, "Mystery Tape", 1999).await?;
    let other_track = h.track(&other_album, 1, "Side A", None).await?;
    h.known_file(&occupant, None, Some(&other_track.id)).await?;

    h.scan().await?;

    assert_eq!(std::fs::read(&occupant)?, b"a different file already here");
    assert_eq!(
        std::fs::read(&stray)?,
        b"the stray copy",
        "the stray stays put"
    );
    assert!(
        h.root.join("Unknown Artist").exists(),
        "a folder that still has a file stays"
    );
    h.stop().await
}

#[test]
fn a_track_whose_artist_is_unknown_is_left_where_it_is() -> anyhow::Result<()> {
    on_big_stack("organize-unknown-artist", unknown_artist_case)
}

async fn unknown_artist_case() -> anyhow::Result<()> {
    let h = Harness::new("music", MUSIC_PATTERN, true).await?;
    let artist = h.artist("Unknown Artist").await?;
    let album = h.album(&artist, "Mystery Tape", 1999).await?;
    let track = h.track(&album, 1, "Side A", Some("Somebody")).await?;
    let file = h.write("Mystery Tape (1999)/01 - Side A.mp3", b"side a");
    h.known_file(&file, None, Some(&track.id)).await?;

    h.scan().await?;

    assert!(file.exists(), "nothing is filed under a placeholder artist");
    assert!(!h.root.join("Unknown Artist").exists());
    h.stop().await
}

#[test]
fn organizing_one_file_removes_the_folders_it_empties() -> anyhow::Result<()> {
    on_big_stack("organize-prunes", prune_after_organize_case)
}

async fn prune_after_organize_case() -> anyhow::Result<()> {
    let h = Harness::new("movies", MOVIE_PATTERN, true).await?;
    let patriot = h.movie("Patriot Games", 1992).await?;
    let clear = h.movie("Clear and Present Danger", 1994).await?;
    let alone = h.write(
        "Downloads/Tom Clancy/Patriot/Patriot.Games.1992.mp4",
        b"one",
    );
    let shared = h.write("Pile/Nested/Clear.and.Present.Danger.1994.mp4", b"two");
    h.write("Pile/readme.txt", b"stays");
    let alone_file = h.known_file(&alone, Some(&patriot.id), None).await?;
    let shared_file = h.known_file(&shared, Some(&clear.id), None).await?;

    let result = h.scanner.organize_media_file(&alone_file.id).await?;
    assert!(result.success, "{:?}", result.reason);
    assert!(
        h.root
            .join("Patriot Games (1992)/Patriot Games (1992).mp4")
            .exists()
    );
    assert!(
        !h.root.join("Downloads").exists(),
        "the whole emptied tree is gone"
    );

    let result = h.scanner.organize_media_file(&shared_file.id).await?;
    assert!(result.success, "{:?}", result.reason);
    assert!(!h.root.join("Pile/Nested").exists());
    assert!(
        h.root.join("Pile/readme.txt").exists(),
        "a folder with a file in it stays"
    );
    assert!(h.root.exists());
    h.stop().await
}

#[test]
fn a_scan_moves_episodes_into_the_show_folder_with_the_year_and_removes_empty_folders()
-> anyhow::Result<()> {
    on_big_stack("organize-show-year", show_year_case)
}

async fn show_year_case() -> anyhow::Result<()> {
    let h = Harness::new("tv", TV_DEFAULT_NAMING_PATTERN, true).await?;
    let fallout = h.show("Fallout", Some(2024)).await?;
    let the_end = h.episode(&fallout, 1, 1, "The End").await?;
    let the_target = h.episode(&fallout, 1, 2, "The Target").await?;
    // A show with every episode wanted and no files, and one without a year.
    let babylon = h.show("Babylon 5", Some(1993)).await?;
    h.episode(&babylon, 1, 1, "Midnight on the Firing Line")
        .await?;
    let severance = h.show("Severance", None).await?;
    let good_news = h.episode(&severance, 1, 1, "Good News About Hell").await?;

    // Where the previous default put them, and what the old folder step made.
    let old_end = h.write("Fallout/Season 01/Fallout - S01E01 - The End.mkv", b"one");
    let old_target = h.write(
        "Fallout/Season 01/Fallout - S01E02 - The Target.mkv",
        b"two",
    );
    let in_place = h.write(
        "Severance/Season 01/Severance - S01E01 - Good News About Hell.mkv",
        b"three",
    );
    std::fs::create_dir_all(h.root.join("Fallout (2024)/Season 01"))?;
    std::fs::create_dir_all(h.root.join("Babylon 5 (1993)/Season 01"))?;
    std::fs::create_dir_all(h.root.join(LIBRARY_TRASH_DIR))?;
    let end_file = h.known_episode_file(&old_end, &the_end.id).await?;
    let target_file = h.known_episode_file(&old_target, &the_target.id).await?;
    let severance_file = h.known_episode_file(&in_place, &good_news.id).await?;

    h.scan().await?;

    let season = h.root.join("Fallout (2024)/Season 01");
    for (file, name, episode) in [
        (&end_file, "Fallout - S01E01 - The End.mkv", &the_end),
        (
            &target_file,
            "Fallout - S01E02 - The Target.mkv",
            &the_target,
        ),
    ] {
        let moved = season.join(name);
        assert!(moved.exists(), "{} was moved", moved.display());
        let row = MediaFile::get(h.database.pool().pool(), &file.id)
            .await?
            .context("media file vanished")?;
        assert_eq!(Path::new(&row.path), moved);
        assert_eq!(
            row.relative_path.as_deref(),
            Some(format!("Fallout (2024)/Season 01/{name}").as_str())
        );
        assert_eq!(row.episode_id.as_deref(), Some(episode.id.as_str()));
    }
    assert!(!old_end.exists() && !old_target.exists());
    assert!(
        !h.root.join("Fallout").exists(),
        "the folder the move emptied is gone"
    );
    assert!(
        !h.root.join("Babylon 5 (1993)").exists(),
        "a show with no files has no folder"
    );
    assert!(in_place.exists(), "a show without a year keeps its folder");
    assert_eq!(
        MediaFile::get(h.database.pool().pool(), &severance_file.id)
            .await?
            .context("media file vanished")?
            .path,
        in_place.to_string_lossy()
    );
    assert!(!h.root.join("Severance ()").exists());
    assert!(h.root.join(LIBRARY_TRASH_DIR).exists());
    assert_eq!(h.media_files().await?.len(), 3, "nothing new was recorded");

    // Later scans make no folders for shows without files.
    h.scan().await?;
    assert!(!h.root.join("Babylon 5 (1993)").exists());
    assert!(!h.root.join("Babylon 5").exists());
    assert!(season.join("Fallout - S01E01 - The End.mkv").exists());
    h.stop().await
}

// ---- Episode identification (#72) --------------------------------------------------------

#[test]
fn a_tv_scan_links_specials_season_folders_and_similar_series_and_counts_what_it_linked()
-> anyhow::Result<()> {
    on_big_stack("scan-episode-identification", episode_identification_case)
}

async fn episode_identification_case() -> anyhow::Result<()> {
    let h = Harness::new("tv", TV_DEFAULT_NAMING_PATTERN, false).await?;
    let fallout = h.show("Fallout", Some(2024)).await?;
    let the_end = h.episode(&fallout, 1, 1, "The End").await?;
    let the_target = h.episode(&fallout, 1, 2, "The Target").await?;
    let the_head = h.episode(&fallout, 1, 3, "The Head").await?;
    let the_ghouls = h.episode(&fallout, 1, 4, "The Ghouls").await?;
    let vault_tec = h.episode(&fallout, 0, 1, "Vault-Tec Presents").await?;
    let making_of = h.episode(&fallout, 0, 2, "Making Of").await?;
    // Every episode number of the special series also exists in "Fallout", whose name is inside
    // the special series' own name.
    let special = h.show("Fallout Special", None).await?;
    let other = h.episode(&special, 1, 3, "Other").await?;
    let mr_robot = h.show("Mr. Robot", None).await?;
    let hello = h.episode(&mr_robot, 1, 1, "eps1.0_hellofriend.mov").await?;

    let expected = [
        (
            "Fallout (2024)/Season 01/Fallout - S01E01 - The End.mkv",
            &the_end,
        ),
        // Numbered only inside its season folder.
        ("Fallout (2024)/Season 01/02 - The Target.mkv", &the_target),
        // Two episodes in one file link to the first.
        (
            "Fallout (2024)/Season 01/Fallout.S01E04E05.mkv",
            &the_ghouls,
        ),
        (
            "Fallout (2024)/Specials/01 - Vault-Tec Presents.mkv",
            &vault_tec,
        ),
        ("Fallout (2024)/Season 00/Fallout - S00E02.mkv", &making_of),
        ("Fallout Special/Fallout Special - S01E03.mkv", &other),
        ("Fallout.S01E03.mkv", &the_head),
        // The stored title has a dot that is not an extension.
        ("Mr Robot/Season 1/Mr.Robot.S01E01.mkv", &hello),
    ];
    for (path, _) in expected {
        h.write(path, path.as_bytes());
    }

    let run = h.scan().await?;
    assert!(
        matches!(run.status.as_str(), "COMPLETED" | "COMPLETED_WITH_ISSUES"),
        "{run:?}"
    );
    let files = h.media_files().await?;
    assert_eq!(files.len(), expected.len());
    for (path, episode) in expected {
        let file = h.media_file_at(&h.root.join(path)).await?;
        assert_eq!(
            file.episode_id.as_deref(),
            Some(episode.id.as_str()),
            "{path} links to {}",
            episode.title.as_deref().unwrap_or_default()
        );
    }
    // The run's counters describe the persisted links, not attempts.
    let linked = files.iter().filter(|f| f.episode_id.is_some()).count();
    assert_eq!(run.discovered_count as usize, expected.len());
    assert_eq!(run.matched_count as usize, linked);
    assert_eq!(run.unmatched_count, 0);

    // A second scan finds everything unchanged: no new records and no changed links.
    h.scan().await?;
    let mut after = h.media_files().await?;
    let mut before = files;
    after.sort_by(|a, b| a.id.cmp(&b.id));
    before.sort_by(|a, b| a.id.cmp(&b.id));
    assert_eq!(
        after
            .iter()
            .map(|f| (&f.id, &f.episode_id))
            .collect::<Vec<_>>(),
        before
            .iter()
            .map(|f| (&f.id, &f.episode_id))
            .collect::<Vec<_>>()
    );
    h.stop().await
}

#[test]
fn a_provider_import_only_matches_its_own_episodes() -> anyhow::Result<()> {
    on_big_stack("scan-provider-episodes", provider_import_case)
}

async fn provider_import_case() -> anyhow::Result<()> {
    let h = Harness::new("tv", TV_DEFAULT_NAMING_PATTERN, false).await?;
    let show = h.show("Fallout", Some(2024)).await?;
    let episode = h.episode(&show, 1, 2, "The Target").await?;
    let other = h.show("Fallout Special", None).await?;
    h.episode(&other, 1, 3, "Other").await?;
    let path = h.write("Fallout.S01E02.mkv", b"two");
    let file = h.known_file(&path, None, None).await?;
    let library = h.scanner.get_library(&h.library.id).await?;
    let user = h.scanner.system_auth_user(Some(&library.user_id)).await?;
    // The show this group's first file imported: no provider is contacted again.
    let mut synced = Some(show.clone());
    let result = h
        .scanner
        .try_provider_create_and_match_episode(
            &library,
            &user,
            &file.id,
            &file.path,
            &file.path,
            &mut synced,
        )
        .await?
        .context("expected a local episode match")?;
    assert_eq!(result.matched_id, Some(episode.id));
    assert_eq!(
        MediaFile::get(h.database.pool().pool(), &file.id)
            .await?
            .context("media file vanished")?
            .episode_id,
        result.matched_id
    );
    // S01E03 exists only in the similarly named show, which the import did not create.
    assert!(
        h.scanner
            .find_episode_match(
                &library.id,
                &show.id,
                tv_selection::Target {
                    season: 1,
                    episode: 3,
                    provider_id: None
                }
            )
            .await?
            .is_none()
    );
    h.stop().await
}

#[test]
fn matching_does_not_wait_for_a_full_analysis_queue() -> anyhow::Result<()> {
    on_big_stack("scan-backpressure", scan_backpressure_case)
}

async fn scan_backpressure_case() -> anyhow::Result<()> {
    let h = Harness::new("movies", MOVIE_PATTERN, false).await?;
    let film = h.movie("Example", 2024).await?;
    let path = h.write("Example (2024).mkv", b"video");
    let permits = h
        .scanner
        .analyze_tx
        .reserve_many(LibraryScanService::ANALYSIS_QUEUE_CAPACITY)
        .await?;
    let queued = h.scanner.queue_scan(&h.library.id).await?;
    let id = queued.scan_run_id.context("no scan run")?;
    let settling = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let run = LibraryScanRun::get(h.database.pool().pool(), &id)
                .await?
                .context("scan run vanished")?;
            if run.current_stage == "ANALYSIS_SETTLE" || run.finished_at.is_some() {
                return anyhow::Ok(run);
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await??;
    assert_eq!(settling.current_stage, "ANALYSIS_SETTLE");
    assert!(settling.finished_at.is_none());
    assert_eq!(settling.analysis_queued_count, 0);
    assert_eq!(h.media_file_at(&path).await?.movie_id, Some(film.id));
    drop(permits);
    h.stop().await
}

// Held, corrected and retried episode matches (#72, Q170) use this harness.
#[path = "match_review_tests.rs"]
mod match_review;

// ---- Organisation preview (#73, Q169) ------------------------------------------------------

/// Everything under `root`: relative path, size and modification time.
fn tree(root: &Path) -> Vec<(String, u64, std::time::SystemTime)> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir).unwrap() {
            let entry = entry.unwrap();
            let meta = entry.metadata().unwrap();
            let relative = entry
                .path()
                .strip_prefix(root)
                .unwrap()
                .to_string_lossy()
                .into_owned();
            out.push((relative, meta.len(), meta.modified().unwrap()));
            if meta.is_dir() {
                stack.push(entry.path());
            }
        }
    }
    out.sort();
    out
}

/// What a preview must leave alone: the library and its settings, its files and items, scan
/// history, and every application setting.
async fn catalogue(h: &Harness) -> anyhow::Result<serde_json::Value> {
    use crate::graphql::entities::AppSetting;
    let pool = h.database.pool().pool();
    let mut files = h.media_files().await?;
    files.sort_by(|a, b| a.id.cmp(&b.id));
    let mut movies = Movie::query(pool).fetch_all().await?;
    movies.sort_by(|a, b| a.id.cmp(&b.id));
    let mut settings = AppSetting::query(pool).fetch_all().await?;
    settings.sort_by(|a, b| a.id.cmp(&b.id));
    Ok(serde_json::json!({
        "library": Library::get(pool, &h.library.id).await?,
        "files": files,
        "movies": movies,
        "settings": settings,
        "runs": LibraryScanRun::query(pool).fetch_all().await?.len(),
    }))
}

fn rows_by_source(report: &serde_json::Value) -> HashMap<String, serde_json::Value> {
    report["rows"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| (row["source"].as_str().unwrap().to_string(), row.clone()))
        .collect()
}

#[test]
fn organization_preview_matches_placement_without_changing_files_or_catalogue() -> anyhow::Result<()>
{
    on_big_stack("organization-preview", preview_case)
}

async fn preview_case() -> anyhow::Result<()> {
    let h = Harness::new("movies", MOVIE_PATTERN, false).await?;
    let patriot = h.movie("Patriot Games", 1992).await?;
    let arrival = h.movie("Arrival", 2016).await?;
    // The same title twice, as a duplicate import leaves it.
    let arrival_again = h.movie("Arrival", 2016).await?;
    let heat = h.movie("Heat", 1995).await?;
    let sicario = h.movie("Sicario", 2015).await?;
    let gone = h.movie("Gone", 2001).await?;
    let collateral = h.movie("Collateral", 2004).await?;
    let ronin = h.movie("Ronin", 1998).await?;

    // A move with its subtitle.
    let loose = h.write("Patriot Games (1992).mp4", b"video");
    let sub = h.write("Patriot Games (1992).en.srt", b"subtitle");
    let patriot_file = h.known_file(&loose, Some(&patriot.id), None).await?;
    // Two titles that would land on the same name.
    let first = h.write("Arrival.2016.1080p.mkv", b"one");
    let second = h.write("Arrival 2016 720p.mkv", b"two");
    h.known_file(&first, Some(&arrival.id), None).await?;
    h.known_file(&second, Some(&arrival_again.id), None).await?;
    // Already in place.
    let in_place = h.write("Heat (1995)/Heat (1995).mkv", b"heat");
    h.known_file(&in_place, Some(&heat.id), None).await?;
    // The destination is taken by a file the catalogue does not know.
    let taken = h.write("sicario.mkv", b"sicario");
    h.known_file(&taken, Some(&sicario.id), None).await?;
    h.write("Sicario (2015)/Sicario (2015).mkv", b"unindexed copy");
    // Unindexed, with only a filename estimate.
    let unknown = h.write("Unknown (2000).mkv", b"unindexed");
    // Recorded, then removed from storage outside Librarian.
    let missing = h.write("Gone (2001).mkv", b"gone");
    h.known_file(&missing, Some(&gone.id), None).await?;
    std::fs::remove_file(&missing)?;
    // Recorded under a path outside the library.
    let elsewhere = h._temp.path().join("elsewhere/Collateral (2004).mkv");
    std::fs::create_dir_all(elsewhere.parent().unwrap())?;
    std::fs::write(&elsewhere, b"stale")?;
    h.known_file(&elsewhere, Some(&collateral.id), None).await?;
    // Changed since it was recorded.
    let changed = h.write("Ronin.1998.mkv", b"short");
    h.known_file(&changed, Some(&ronin.id), None).await?;
    std::fs::write(&changed, b"a longer replacement")?;
    // The library's own trash is never library media.
    h.write(&format!("{LIBRARY_TRASH_DIR}/Old (1999).mkv"), b"trash");

    let files_before = tree(&h.root);
    let catalogue_before = catalogue(&h).await?;
    let db = h._temp.path().join("librarian.db");
    let report =
        serde_json::to_value(preview::report(&db, std::slice::from_ref(&h.library.name)).await?)?;
    assert_eq!(tree(&h.root), files_before, "storage is unchanged");
    assert_eq!(
        catalogue(&h).await?,
        catalogue_before,
        "catalogue is unchanged"
    );

    let report = &report[0];
    assert_eq!(report["pattern"], MOVIE_PATTERN);
    let rows = rows_by_source(report);
    let status = |source: &str| rows[source]["status"].as_str().unwrap().to_string();
    assert_eq!(status("Patriot Games (1992).mp4"), "Move");
    assert_eq!(
        rows["Patriot Games (1992).mp4"]["subtitles"][0],
        serde_json::json!([
            "Patriot Games (1992).en.srt",
            "Patriot Games (1992)/Patriot Games (1992).en.srt"
        ])
    );
    assert_eq!(status("Arrival.2016.1080p.mkv"), "Conflict");
    assert_eq!(status("Arrival 2016 720p.mkv"), "Conflict");
    assert_eq!(status("Heat (1995)/Heat (1995).mkv"), "Unchanged");
    assert_eq!(status("sicario.mkv"), "Conflict");
    assert_eq!(status("Sicario (2015)/Sicario (2015).mkv"), "Unindexed");
    assert_eq!(status("Unknown (2000).mkv"), "Unindexed");
    assert!(rows["Unknown (2000).mkv"]["target"].is_null());
    assert_eq!(
        rows["Unknown (2000).mkv"]["estimate"],
        "Unknown (2000)/Unknown (2000).mkv"
    );
    assert_eq!(status("Gone (2001).mkv"), "Missing");
    assert_eq!(status(&elsewhere.to_string_lossy()), "Stale");
    assert_eq!(status("Ronin.1998.mkv"), "Changed");
    assert!(!rows.keys().any(|source| source.contains(LIBRARY_TRASH_DIR)));
    assert_eq!(rows.len(), 10);

    // No destination folder was made, and placement puts the file and its subtitle exactly where
    // the preview said.
    let dest = h
        .root
        .join(rows["Patriot Games (1992).mp4"]["target"].as_str().unwrap());
    assert!(!dest.parent().unwrap().exists());
    assert!(loose.exists() && sub.exists() && unknown.exists());
    let placed = h.scanner.organize_media_file(&patriot_file.id).await?;
    assert!(placed.success, "{:?}", placed.reason);
    assert!(dest.exists());
    assert!(
        h.root
            .join("Patriot Games (1992)/Patriot Games (1992).en.srt")
            .exists()
    );
    h.stop().await
}

#[test]
fn the_preview_database_handle_refuses_writes() -> anyhow::Result<()> {
    on_big_stack("organization-preview-read-only", read_only_case)
}

async fn read_only_case() -> anyhow::Result<()> {
    use crate::graphql::entities::{AppSetting, CreateAppSettingInput};
    let h = Harness::new("movies", MOVIE_PATTERN, false).await?;
    let db = preview::open_read_only(&h._temp.path().join("librarian.db")).await?;
    let attempt = AppSetting::insert(
        &db,
        CreateAppSettingInput {
            key: "preview.must.not.write".into(),
            value: "true".into(),
            description: None,
            category: "test".into(),
        },
    )
    .await;
    assert!(attempt.is_err(), "a read-only handle wrote a setting");
    h.stop().await
}

/// An SMB share simulated over a local folder: every path is an `smb://` URI, and any attempt to
/// change something is counted and refused.
struct SimulatedShare {
    local: PathBuf,
    root: StoragePath,
    offline: bool,
    writes: std::sync::atomic::AtomicUsize,
}

impl SimulatedShare {
    fn local_path(&self, path: &StoragePath) -> StorageResult<StoragePath> {
        let relative = path.relative_to(&self.root).ok_or_else(|| {
            StorageError::new(
                StorageErrorKind::NotFound,
                format!("{path} is not on the share"),
            )
        })?;
        if relative.is_empty() {
            return Ok(self.local.clone().into_storage_path());
        }
        Ok(self.local.join(relative).into_storage_path())
    }

    fn refuse(&self, what: &str) -> StorageError {
        self.writes
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        StorageError::unsupported(what)
    }
}

#[async_trait::async_trait]
impl crate::services::library_storage::Storage for SimulatedShare {
    fn kind(&self) -> StorageKind {
        StorageKind::Smb
    }

    fn capabilities(&self) -> StorageCapabilities {
        StorageCapabilities {
            atomic_rename: true,
            atomic_no_clobber: true,
            real_directories: true,
            hard_links: false,
            symlinks: false,
            change_notifications: false,
            file_identity: false,
            tools_need_url: true,
        }
    }

    async fn stat(&self, path: &StoragePath) -> StorageResult<EntryMeta> {
        crate::services::library_storage::LocalStorage
            .stat(&self.local_path(path)?)
            .await
    }

    async fn lstat(&self, path: &StoragePath) -> StorageResult<EntryMeta> {
        crate::services::library_storage::LocalStorage
            .lstat(&self.local_path(path)?)
            .await
    }

    async fn list_dir(
        &self,
        dir: &StoragePath,
    ) -> StorageResult<Vec<crate::services::library_storage::DirEntry>> {
        crate::services::library_storage::LocalStorage
            .list_dir(&self.local_path(dir)?)
            .await
    }

    fn walk(
        &self,
        root: &StoragePath,
        options: WalkOptions,
        cancel: CancellationToken,
    ) -> WalkStream {
        let (tx, entries) = mpsc::channel(16);
        if self.offline {
            let task = tokio::spawn(async move {
                let _ = tx
                    .send(Err(StorageError::new(
                        StorageErrorKind::Unavailable,
                        "the share is offline",
                    )))
                    .await;
            });
            return WalkStream { entries, task };
        }
        let local_root = self.local_path(root).expect("walk root on the share");
        let share_root = root.clone();
        let mut inner =
            crate::services::library_storage::LocalStorage.walk(&local_root, options, cancel);
        let task = tokio::spawn(async move {
            while let Some(entry) = inner.entries.recv().await {
                let entry = entry.map(|mut entry| {
                    let relative = entry.path.relative_to(&local_root).unwrap_or_default();
                    entry.path = share_root.join_relative(&relative);
                    entry
                });
                if tx.send(entry).await.is_err() {
                    break;
                }
            }
            let _ = inner.task.await;
        });
        WalkStream { entries, task }
    }

    async fn open_read(
        &self,
        path: &StoragePath,
    ) -> StorageResult<crate::services::library_storage::OpenedRead> {
        crate::services::library_storage::LocalStorage
            .open_read(&self.local_path(path)?)
            .await
    }

    async fn put_from_local(
        &self,
        _src: &Path,
        _dst: &StoragePath,
        _mode: PlaceMode,
    ) -> StorageResult<PlaceOutcome> {
        Err(self.refuse("put_from_local"))
    }

    async fn put_from_reader(
        &self,
        _reader: Box<dyn tokio::io::AsyncRead + Send + Unpin>,
        _dst: &StoragePath,
        _mode: PlaceMode,
    ) -> StorageResult<PlaceOutcome> {
        Err(self.refuse("put_from_reader"))
    }

    async fn rename(
        &self,
        _from: &StoragePath,
        _to: &StoragePath,
        _mode: PlaceMode,
    ) -> StorageResult<PlaceOutcome> {
        Err(self.refuse("rename"))
    }

    async fn remove_file(&self, _path: &StoragePath) -> StorageResult<()> {
        Err(self.refuse("remove_file"))
    }

    async fn create_dir_all(&self, _dir: &StoragePath) -> StorageResult<()> {
        Err(self.refuse("create_dir_all"))
    }

    async fn remove_dir(&self, _dir: &StoragePath) -> StorageResult<()> {
        Err(self.refuse("remove_dir"))
    }

    async fn tool_input(&self, _path: &StoragePath) -> StorageResult<ToolInput> {
        Err(StorageError::unsupported("tool input"))
    }
}

#[test]
fn organization_preview_plans_an_smb_library_without_writing_to_the_share() -> anyhow::Result<()> {
    on_big_stack("organization-preview-smb", preview_smb_case)
}

async fn preview_smb_case() -> anyhow::Result<()> {
    let h = Harness::new("tv", TV_DEFAULT_NAMING_PATTERN, false).await?;
    let fallout = h.show("Fallout", Some(2024)).await?;
    let the_end = h.episode(&fallout, 1, 1, "The End").await?;
    let the_target = h.episode(&fallout, 1, 2, "The Target").await?;
    let vault_tec = h.episode(&fallout, 0, 1, "Vault-Tec Presents").await?;
    let mut library = Library::get(h.database.pool().pool(), &h.library.id)
        .await?
        .context("library vanished")?;
    // The preview reads the library row it is given; the share is simulated, not configured.
    library.path = "smb://nas.invalid/media/TV Shows".into();
    let root = StorageLocation::parse(&library.path)?.root_path();
    let on_share = |relative: &str| root.join_relative(relative).into_string();

    let end = h.write("Fallout/Season 1/Fallout.S01E01.mkv", b"one");
    h.write("Fallout/Season 1/Fallout.S01E01.en.srt", b"subtitle");
    let target = h.write(
        "Fallout (2024)/Season 01/Fallout - S01E02 - The Target.mkv",
        b"two",
    );
    let special = h.write("Fallout/Specials/01.mkv", b"special");
    // Differs from the special's destination only by case.
    h.write(
        "fallout (2024)/season 00/FALLOUT - S00E01 - VAULT-TEC PRESENTS.mkv",
        b"x",
    );
    h.write("Fallout/Season 1/Fallout.S01E03.mkv", b"unindexed");
    for (path, episode) in [
        (&end, &the_end),
        (&target, &the_target),
        (&special, &vault_tec),
    ] {
        let relative = path.strip_prefix(&h.root)?.to_string_lossy().into_owned();
        h.known_linked_file_as(path, on_share(&relative), None, Some(&episode.id), None)
            .await?;
    }

    let share = SimulatedShare {
        local: h.root.clone(),
        root: root.clone(),
        offline: false,
        writes: Default::default(),
    };
    let files_before = tree(&h.root);
    let db = preview::open_read_only(&h._temp.path().join("librarian.db")).await?;
    let report = serde_json::to_value(preview::preview(&db, &library, &share).await?)?;
    assert_eq!(share.writes.load(std::sync::atomic::Ordering::SeqCst), 0);
    assert_eq!(tree(&h.root), files_before);

    let rows = rows_by_source(&report);
    let end_row = &rows["Fallout/Season 1/Fallout.S01E01.mkv"];
    assert_eq!(end_row["status"], "Move");
    assert_eq!(
        end_row["target"],
        "Fallout (2024)/Season 01/Fallout - S01E01 - The End.mkv"
    );
    assert_eq!(
        end_row["subtitles"][0][1],
        "Fallout (2024)/Season 01/Fallout - S01E01 - The End.en.srt"
    );
    assert_eq!(
        rows["Fallout (2024)/Season 01/Fallout - S01E02 - The Target.mkv"]["status"],
        "Unchanged"
    );
    let special_row = &rows["Fallout/Specials/01.mkv"];
    assert_eq!(special_row["status"], "Conflict");
    assert!(
        special_row["notes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|note| note.as_str().unwrap().contains("differs only by case")),
        "{special_row}"
    );
    let unindexed = &rows["Fallout/Season 1/Fallout.S01E03.mkv"];
    assert_eq!(unindexed["status"], "Unindexed");
    assert_eq!(
        unindexed["estimate"],
        "Fallout/Season 01/Fallout - S01E03 - [episode title].mkv"
    );

    // A share that drops mid-listing fails the report instead of under-reporting.
    let offline = SimulatedShare {
        offline: true,
        ..share
    };
    assert!(preview::preview(&db, &library, &offline).await.is_err());
    assert_eq!(offline.writes.load(std::sync::atomic::Ordering::SeqCst), 0);
    h.stop().await
}

#[test]
fn decisions_review_rescan_and_stale_undo() -> anyhow::Result<()> {
    on_big_stack("decisions", decisions_case)
}
async fn decisions_case() -> anyhow::Result<()> {
    use serde_json::json;
    let h = Harness::new("tv", TV_DEFAULT_NAMING_PATTERN, false).await?;
    let series = h.show("Fixture Example", None).await?;
    let first = h.episode(&series, 1, 1, "First").await?;
    let second = h.episode(&series, 1, 2, "Second").await?;
    let path = h.write("Alternate/Season 01/01.mkv", b"synthetic");
    let file = h.known_file(&path, None, None).await?;
    let schema = crate::graphql::build_schema(h.database.pool().clone(), (), h.services.clone());
    let request = |doc: &str, vars: serde_json::Value, user: String| {
        let actor = AuthUser {
            user_id: user.clone(),
            role: Some("member".into()),
            email: None,
        };
        schema.execute(
            Request::new(doc)
                .variables(Variables::from_json(vars))
                .data(actor)
                .data(AuthSubject::from_parts(
                    user,
                    vec!["member".into()],
                    vec![],
                    None,
                )),
        )
    };
    let query = "query($id:String!){matchReview(libraryId:$id){files{expected} rules{folder expected} history{batchId}}}";
    let owner = h.library.user_id.clone();
    let vars = json!({"id":h.library.id});
    assert!(
        !request(query, vars.clone(), Uuid::new_v4().to_string())
            .await
            .errors
            .is_empty()
    );
    let response = request(query, vars.clone(), owner.clone()).await;
    assert!(response.errors.is_empty(), "{:?}", response.errors);
    let data = response.data.into_json()?;
    let review = &data["matchReview"];
    let mutation = "mutation($id:String!,$links:[EpisodeDecisionInput!]!,$rules:[SeriesRuleInput!]!){editMatches(libraryId:$id,links:$links,rules:$rules)}";
    let args = json!({"id":h.library.id,"links":[{"fileId":file.id,"expected":review["files"][0]["expected"],"episodeId":first.id,"reason":"Fixture choice"}],"rules":[{"folder":review["rules"][0]["folder"],"expected":review["rules"][0]["expected"],"showId":series.id}]});
    // Failure on the second operation must roll back both the first link
    // and its journal entry, so the original preview still works.
    let mut invalid = args.clone();
    invalid["rules"][0]["showId"] = json!(Uuid::new_v4().to_string());
    assert!(
        !request(mutation, invalid, owner.clone())
            .await
            .errors
            .is_empty()
    );
    assert!(h.media_file_at(&path).await?.episode_id.is_none());
    let result = request(mutation, args.clone(), owner.clone()).await;
    assert!(result.errors.is_empty(), "{:?}", result.errors);
    let batch = result.data.into_json()?["editMatches"].clone();
    assert!(
        !request(mutation, args, owner.clone())
            .await
            .errors
            .is_empty()
    );
    let next = h.write("Alternate/Season 01/02.mkv", b"synthetic two");
    h.scan().await?;
    h.scan().await?;
    assert_eq!(h.media_file_at(&next).await?.episode_id, Some(second.id));
    assert_eq!(
        h.media_file_at(&path).await?.match_type.as_deref(),
        Some("manual")
    );
    let result = request(
        "mutation($id:String!){unmatchMediaFile(mediaFileId:$id){success}}",
        json!({"id":file.id}),
        owner.clone(),
    )
    .await;
    assert!(result.errors.is_empty(), "{:?}", result.errors);
    let snapshot = request(query, vars.clone(), owner.clone())
        .await
        .data
        .into_json()?;
    let latest = snapshot["matchReview"]["history"][0]["batchId"].clone();
    let undo = request(
        "mutation($id:String!,$batch:String!){undoMatches(libraryId:$id,batchId:$batch)}",
        json!({"id":h.library.id,"batch":batch}),
        owner.clone(),
    )
    .await;
    assert!(!undo.errors.is_empty());
    assert!(h.media_file_at(&path).await?.episode_id.is_none());
    let restore = request(
        "mutation($id:String!,$batch:String!){undoMatches(libraryId:$id,batchId:$batch)}",
        json!({"id":h.library.id,"batch":latest}),
        owner,
    )
    .await;
    assert!(restore.errors.is_empty(), "{:?}", restore.errors);
    let restored = h.media_file_at(&path).await?;
    assert_eq!(restored.episode_id, Some(first.id));
    assert_eq!(restored.match_type.as_deref(), Some("manual"));
    assert!(path.exists());
    h.stop().await
}

#[test]
fn decisions_multi_episode_rescan_correct_undo_unlink() -> anyhow::Result<()> {
    on_big_stack("multi-episode", multi_episode_case)
}
async fn multi_episode_case() -> anyhow::Result<()> {
    use serde_json::json;
    let h = Harness::new("tv", TV_DEFAULT_NAMING_PATTERN, false).await?;
    let series = h.show("Fixture Example", None).await?;
    let first = h.episode(&series, 1, 1, "First").await?;
    let second = h.episode(&series, 1, 2, "Second").await?;
    let path = h.write("Alternate/Season 01/S01E01-E02.mkv", b"synthetic");
    let file = h.known_file(&path, None, None).await?;
    let schema = crate::graphql::build_schema(h.database.pool().clone(), (), h.services.clone());
    let request = |doc: &str, vars: serde_json::Value, user: String| {
        let actor = AuthUser {
            user_id: user.clone(),
            role: Some("member".into()),
            email: None,
        };
        schema.execute(
            Request::new(doc)
                .variables(Variables::from_json(vars))
                .data(actor)
                .data(AuthSubject::from_parts(
                    user,
                    vec!["member".into()],
                    vec![],
                    None,
                )),
        )
    };
    let query = "query($id:String!){matchReview(libraryId:$id){files{expected} rules{folder expected} history{batchId}}}";
    let owner = h.library.user_id.clone();
    let vars = json!({"id":h.library.id});
    assert!(
        !request(query, vars.clone(), Uuid::new_v4().to_string())
            .await
            .errors
            .is_empty()
    );
    let response = request(query, vars.clone(), owner.clone()).await;
    assert!(response.errors.is_empty(), "{:?}", response.errors);
    let data = response.data.into_json()?;
    let review = &data["matchReview"];
    let mutation = "mutation($id:String!,$links:[EpisodeDecisionInput!]!,$rules:[SeriesRuleInput!]!){editMatches(libraryId:$id,links:$links,rules:$rules)}";

    let mut args = json!({"id":h.library.id,"links":[{"fileId":file.id,"expected":review["files"][0]["expected"],"episodeId":first.id,"extraEpisodeIds":[second.id],"reason":"Double episode"}],"rules":[]});
    let mut invalid = args.clone();
    invalid["links"][0]["extraEpisodeIds"] = json!([first.id]);
    assert!(
        !request(mutation, invalid, owner.clone())
            .await
            .errors
            .is_empty()
    );
    assert!(h.media_file_at(&path).await?.episode_id.is_none());
    let result = request(mutation, args.clone(), owner.clone()).await;
    assert!(result.errors.is_empty(), "{:?}", result.errors);
    h.scan().await?;
    assert_eq!(
        h.media_file_at(&path).await?.episode_id.as_ref(),
        Some(&first.id)
    );
    let pool = h.database.pool().pool();
    assert_eq!(
        Episode::get(pool, &second.id)
            .await?
            .unwrap()
            .media_file_id
            .as_ref(),
        Some(&file.id)
    );
    let refreshed = request(query, vars, owner.clone()).await.data.into_json()?;
    args["links"][0]["expected"] = refreshed["matchReview"]["files"][0]["expected"].clone();
    args["links"][0]["episodeId"] = json!(second.id);
    args["links"][0]["extraEpisodeIds"] = json!([]);
    let corrected = request(mutation, args, owner.clone()).await;
    assert!(corrected.errors.is_empty(), "{:?}", corrected.errors);
    assert!(
        Episode::get(pool, &first.id)
            .await?
            .unwrap()
            .media_file_id
            .is_none()
    );
    assert_eq!(
        h.media_file_at(&path).await?.episode_id.as_ref(),
        Some(&second.id)
    );
    let restored = request(
        "mutation($id:String!,$batch:String!){undoMatches(libraryId:$id,batchId:$batch)}",
        json!({"id":h.library.id,"batch":corrected.data.into_json()?["editMatches"]}),
        owner.clone(),
    )
    .await;
    assert!(restored.errors.is_empty(), "{:?}", restored.errors);
    assert_eq!(
        h.media_file_at(&path).await?.episode_id.as_ref(),
        Some(&first.id)
    );
    assert_eq!(
        Episode::get(pool, &second.id)
            .await?
            .unwrap()
            .media_file_id
            .as_ref(),
        Some(&file.id)
    );
    let cleared = request(
        "mutation($id:String!){unmatchMediaFile(mediaFileId:$id){success}}",
        json!({"id":file.id}),
        owner,
    )
    .await;
    assert!(cleared.errors.is_empty(), "{:?}", cleared.errors);
    for id in [&first.id, &second.id] {
        assert!(
            Episode::get(pool, id)
                .await?
                .unwrap()
                .media_file_id
                .is_none()
        );
    }
    h.stop().await
}
