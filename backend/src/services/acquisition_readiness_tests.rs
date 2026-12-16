//! Readiness and outcome rules (design.md Q157). Every folder is a temporary directory: nothing
//! here reads or writes a real download or session folder.

use super::*;

fn running_as_root() -> bool {
    #[cfg(unix)]
    {
        // SAFETY: geteuid has no preconditions and cannot fail.
        unsafe { libc::geteuid() == 0 }
    }
    #[cfg(not(unix))]
    {
        false
    }
}

#[cfg(unix)]
fn chmod(path: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).expect("chmod");
}

// ---------------------------------------------------------------------------
// Folders
// ---------------------------------------------------------------------------

#[test]
fn an_existing_writable_folder_is_ready_and_nothing_is_written_to_it() {
    let dir = tempfile::tempdir().expect("tempdir");
    assert_eq!(inspect_local_folder(dir.path()), FolderState::Writable);
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    let check = download_folder_check(
        &dir.path().to_string_lossy(),
        &FolderState::Writable,
        None,
        None,
    );
    assert_eq!(check.level, ReadinessLevel::Ready);
}

#[test]
fn a_fresh_install_folder_that_can_be_made_is_ready_and_is_not_made_by_the_check() {
    let dir = tempfile::tempdir().expect("tempdir");
    let fresh = dir.path().join("data/downloads");
    let state = inspect_local_folder(&fresh);
    assert_eq!(
        state,
        FolderState::WillBeCreated {
            parent: dir.path().to_path_buf()
        }
    );
    assert!(!fresh.exists(), "inspecting must not create the folder");
    let check = download_folder_check(&fresh.to_string_lossy(), &state, None, None);
    assert_eq!(check.level, ReadinessLevel::Ready);
    assert_eq!(check.title, "Download folder will be created");
}

#[test]
fn a_path_that_is_a_file_is_blocked() {
    let dir = tempfile::tempdir().expect("tempdir");
    let file = dir.path().join("downloads");
    std::fs::write(&file, b"x").unwrap();
    let state = inspect_local_folder(&file);
    assert_eq!(state, FolderState::NotAFolder);
    let check = download_folder_check(&file.to_string_lossy(), &state, None, None);
    assert!(check.is_blocking());
    assert_eq!(check.fix_path.as_deref(), Some(FIX_DOWNLOADS));
}

#[cfg(unix)]
#[test]
fn a_missing_folder_under_an_unwritable_parent_is_blocked_with_a_writable_suggestion() {
    if running_as_root() {
        return;
    }
    let dir = tempfile::tempdir().expect("tempdir");
    let locked = dir.path().join("locked");
    std::fs::create_dir(&locked).unwrap();
    chmod(&locked, 0o500);
    let missing = locked.join("downloads");
    let state = inspect_local_folder(&missing);
    let writable_default = dir.path().join("data/downloads");
    let suggestion = suggest_download_dir(
        &missing.to_string_lossy(),
        &[missing.clone(), writable_default.clone()],
    );
    chmod(&locked, 0o700);

    assert_eq!(
        state,
        FolderState::Missing {
            nearest: Some(locked.clone())
        }
    );
    assert_eq!(
        suggestion.as_deref(),
        Some(writable_default.to_string_lossy().as_ref()),
        "the suggestion skips the broken folder and offers one that can be made"
    );
    let check = download_folder_check(
        &missing.to_string_lossy(),
        &state,
        None,
        suggestion.as_deref(),
    );
    assert!(check.is_blocking());
    let detail = check.detail.unwrap();
    assert!(
        detail.contains(&*writable_default.to_string_lossy()),
        "{detail}"
    );
}

#[cfg(unix)]
#[test]
fn a_read_only_folder_is_blocked_and_reads_as_ready_once_recovered() {
    if running_as_root() {
        return;
    }
    let dir = tempfile::tempdir().expect("tempdir");
    let downloads = dir.path().join("downloads");
    std::fs::create_dir(&downloads).unwrap();
    std::fs::write(downloads.join("existing.mkv"), b"kept").unwrap();
    chmod(&downloads, 0o500);
    let broken = inspect_local_folder(&downloads);
    chmod(&downloads, 0o700);
    let recovered = inspect_local_folder(&downloads);

    assert!(
        matches!(broken, FolderState::NotWritable { .. }),
        "{broken:?}"
    );
    let path = downloads.to_string_lossy();
    let check = download_folder_check(&path, &broken, Some("unusable at start"), None);
    assert!(check.is_blocking());
    assert_eq!(check.title, "Librarian cannot write to the download folder");

    // Repaired while the client still remembers the start-up failure: ready, and it says so.
    assert_eq!(recovered, FolderState::Writable);
    let check = download_folder_check(&path, &recovered, Some("unusable at start"), None);
    assert_eq!(check.level, ReadinessLevel::Ready);
    assert_eq!(check.title, "Download folder is usable again");

    // Existing files were never touched.
    assert_eq!(
        std::fs::read(downloads.join("existing.mkv")).unwrap(),
        b"kept"
    );
    assert_eq!(std::fs::read_dir(&downloads).unwrap().count(), 1);
}

#[test]
fn an_offline_share_is_not_reported_as_a_bad_path() {
    let offline = share_error_state(StorageErrorKind::Unavailable, "timed out".into());
    let offline_text = share_error_state(
        StorageErrorKind::Other,
        "could not reach nas.local:445".into(),
    );
    let missing = share_error_state(StorageErrorKind::NotFound, "no such folder".into());
    let denied = share_error_state(StorageErrorKind::PermissionDenied, "access denied".into());
    assert!(matches!(offline, FolderState::ShareOffline { .. }));
    assert!(matches!(offline_text, FolderState::ShareOffline { .. }));
    assert!(matches!(missing, FolderState::ShareMissing { .. }));
    assert!(matches!(denied, FolderState::ShareDenied { .. }));

    let path = "smb://nas/media/downloads";
    let offline_check = download_folder_check(path, &offline, None, Some("/srv/downloads"));
    let missing_check = download_folder_check(path, &missing, None, Some("/srv/downloads"));
    assert_eq!(offline_check.title, "Download share is offline");
    assert_eq!(offline_check.fix_path.as_deref(), Some(FIX_SHARES));
    assert!(
        offline_check
            .detail
            .as_deref()
            .unwrap()
            .contains("The setting is kept"),
        "an outage must not push the person to change a correct path"
    );
    assert_eq!(missing_check.title, "Download folder is not on the share");
    assert_eq!(missing_check.fix_path.as_deref(), Some(FIX_DOWNLOADS));
}

#[test]
fn session_folder_fallback_and_share_paths_are_warnings_not_blockers() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().to_string_lossy().into_owned();
    let ok = session_folder_check(&path, &FolderState::Writable, None);
    assert_eq!(ok.level, ReadinessLevel::Ready);

    let fallback = session_folder_check(
        &path,
        &FolderState::Writable,
        Some("The session folder '/x' is not usable"),
    );
    assert_eq!(fallback.level, ReadinessLevel::Warning);
    assert_eq!(fallback.title, "Download progress is not kept");

    let share = session_folder_check("smb://nas/session", &FolderState::ShareReachable, None);
    assert_eq!(share.level, ReadinessLevel::Warning);

    let unwritable = session_folder_check(
        "/root/session",
        &FolderState::NotWritable {
            reason: "Permission denied".into(),
        },
        None,
    );
    assert_eq!(unwritable.level, ReadinessLevel::Warning);
}

#[test]
fn free_space_warns_but_never_blocks() {
    assert_eq!(
        space_check(Some(Level::Normal), Some(10 << 30), "disk").level,
        ReadinessLevel::Ready
    );
    let low = space_check(Some(Level::Critical), Some(1 << 20), "disk");
    assert_eq!(low.level, ReadinessLevel::Warning);
    assert_eq!(low.title, "Download disk is critically low");
    assert_eq!(space_check(None, None, "").level, ReadinessLevel::Ready);
}

// ---------------------------------------------------------------------------
// Scheduler, sources
// ---------------------------------------------------------------------------

#[test]
fn a_disabled_scheduler_is_a_warning_with_a_link_to_turn_it_on() {
    let off = scheduler_check(&AutoDownloadSettings::default());
    assert_eq!(off.level, ReadinessLevel::Warning);
    assert_eq!(off.fix_path.as_deref(), Some(FIX_DOWNLOADS));
    let on = scheduler_check(&AutoDownloadSettings {
        enabled: true,
        ..Default::default()
    });
    assert_eq!(on.level, ReadinessLevel::Ready);
}

fn tv_source(name: &str) -> SourceFacts {
    SourceFacts {
        name: name.into(),
        enabled: true,
        loaded: true,
        handles_kind: true,
        ..Default::default()
    }
}

#[test]
fn sources_count_only_when_enabled_loaded_able_and_signed_in() {
    let (usable, checks) = source_checks(Some(AcquisitionKind::Tv), &[], 0);
    assert_eq!(usable, 0);
    assert!(checks[0].is_blocking());
    assert_eq!(checks[0].title, "No source can search for TV");
    assert_eq!(checks[0].fix_path.as_deref(), Some(FIX_SOURCES));

    let facts = vec![
        tv_source("Good"),
        SourceFacts {
            missing_credentials: vec!["ApiKey".into()],
            ..tv_source("No key")
        },
        SourceFacts {
            unreadable_credentials: true,
            loaded: false,
            ..tv_source("Old key")
        },
        SourceFacts {
            health: Some("auth_expired".into()),
            ..tv_source("Expired")
        },
        SourceFacts {
            handles_kind: false,
            ..tv_source("Movies only")
        },
        SourceFacts {
            enabled: false,
            ..tv_source("Off")
        },
    ];
    let (usable, checks) = source_checks(Some(AcquisitionKind::Tv), &facts, 0);
    assert_eq!(usable, 1);
    assert_eq!(checks[0].level, ReadinessLevel::Ready);
    assert_eq!(checks[0].detail.as_deref(), Some("Good"));
    let titles: Vec<&str> = checks[1..]
        .iter()
        .map(|check| check.title.as_str())
        .collect();
    assert_eq!(
        titles,
        [
            "No key is missing credentials",
            "Old key cannot read its saved sign-in",
            "Expired could not sign in"
        ]
    );
    assert_eq!(checks[1].detail.as_deref(), Some("Needs: ApiKey."));
}

#[test]
fn enabled_sources_that_cannot_search_this_kind_block() {
    let facts = vec![SourceFacts {
        handles_kind: false,
        ..tv_source("Movies only")
    }];
    let (usable, checks) = source_checks(Some(AcquisitionKind::Tv), &facts, 0);
    assert_eq!(usable, 0);
    assert!(checks[0].is_blocking());
    assert!(
        checks[0]
            .detail
            .as_deref()
            .unwrap()
            .contains("1 source(s) are enabled")
    );
}

fn source_row(definition_id: &str, credentials: &str) -> Source {
    Source {
        id: "s1".into(),
        name: "Indexer".into(),
        source_type: "torrent_indexer".into(),
        definition_id: definition_id.into(),
        enabled: true,
        priority: 1,
        media_types: "tv".into(),
        site_url: None,
        supports_search: true,
        supports_tv_search: true,
        supports_movie_search: false,
        supports_music_search: false,
        supports_book_search: false,
        credentials: credentials.into(),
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
        created_at: String::new(),
        updated_at: String::new(),
    }
}

#[test]
fn credential_gaps_name_keys_and_never_values() {
    let key = crate::services::sources::encryption::CredentialEncryption::generate_key();
    let manager = SourcesManager::new(&key).expect("manager");
    let secret = "s3cret-api-key-value";
    let sealed = manager
        .encryption()
        .encrypt_envelope(&format!("{{\"ApiKey\":\"{secret}\"}}"))
        .expect("encrypt");

    let present = source_row("torznab", &sealed);
    let empty = source_row("torznab", "");
    let blank = source_row(
        "torznab",
        &manager
            .encryption()
            .encrypt_envelope("{\"ApiKey\":\"  \"}")
            .unwrap(),
    );
    let no_login = source_row("1337x", "");
    let cookie_login = source_row(
        "iptorrents",
        &manager
            .encryption()
            .encrypt_envelope("{\"AuthMethod\":\"cookie\",\"Cookie\":\"\"}")
            .unwrap(),
    );
    let unreadable = source_row("torznab", "v2:not-a-real-envelope");

    assert_eq!(credential_gaps(Some(&manager), &present), Some(vec![]));
    assert_eq!(
        credential_gaps(Some(&manager), &empty),
        Some(vec!["ApiKey".to_string()])
    );
    assert_eq!(
        credential_gaps(Some(&manager), &blank),
        Some(vec!["ApiKey".to_string()])
    );
    assert_eq!(credential_gaps(Some(&manager), &no_login), Some(vec![]));
    assert_eq!(
        credential_gaps(Some(&manager), &cookie_login),
        Some(vec!["Cookie".to_string()])
    );
    assert_eq!(credential_gaps(Some(&manager), &unreadable), None);

    // The report built from these never carries a value.
    let facts = source_facts(
        &[present, empty, unreadable],
        Some(&manager),
        Some(AcquisitionKind::Tv),
    );
    let (_, checks) = source_checks(Some(AcquisitionKind::Tv), &facts, 0);
    let text = format!("{checks:?}");
    assert!(!text.contains(secret), "{text}");
    assert!(text.contains("ApiKey"));
}

#[test]
fn rss_feeds_keep_a_request_without_a_searchable_source_from_being_blocked() {
    let (usable, checks) = source_checks(Some(AcquisitionKind::Tv), &[], 2);
    assert_eq!(usable, 0);
    assert_eq!(checks[0].level, ReadinessLevel::Warning);
    let summary = searched(|s| {
        s.searched = 1;
        s.no_source = 1;
    });
    assert_eq!(
        classify_outcome(false, &summary, 0, true, true),
        (AcquisitionOutcome::Scheduled, true),
        "the scheduler takes it from a feed"
    );
    assert_eq!(
        classify_outcome(false, &summary, 0, false, true),
        (AcquisitionOutcome::Blocked, false),
        "feeds are only read for grabs while automatic downloads are on"
    );
}

#[test]
fn library_types_map_to_kinds() {
    assert_eq!(
        AcquisitionKind::from_library_type("tv"),
        Some(AcquisitionKind::Tv)
    );
    assert_eq!(
        AcquisitionKind::from_library_type("Movies"),
        Some(AcquisitionKind::Movie)
    );
    assert_eq!(
        AcquisitionKind::from_library_type("audiobooks"),
        Some(AcquisitionKind::Audiobook)
    );
    assert_eq!(AcquisitionKind::from_library_type("photos"), None);
}

// ---------------------------------------------------------------------------
// Outcomes
// ---------------------------------------------------------------------------

fn searched(adjust: impl FnOnce(&mut AutoDownloadRunSummary)) -> AutoDownloadRunSummary {
    let mut summary = AutoDownloadRunSummary {
        candidates_considered: 1,
        searched: 1,
        ..Default::default()
    };
    adjust(&mut summary);
    summary
}

#[test]
fn a_search_that_found_nothing_is_never_a_promise_while_the_scheduler_is_off() {
    let summary = searched(|s| s.unavailable = 1);
    assert_eq!(
        classify_outcome(false, &summary, 0, false, false),
        (AcquisitionOutcome::Unavailable, false)
    );
    assert_eq!(
        classify_outcome(false, &summary, 0, true, false),
        (AcquisitionOutcome::Unavailable, true)
    );
}

#[test]
fn outcomes_distinguish_every_state() {
    use AcquisitionOutcome::*;
    let cases: Vec<(
        AutoDownloadRunSummary,
        usize,
        bool,
        (AcquisitionOutcome, bool),
    )> = vec![
        (searched(|s| s.grabbed = 1), 0, true, (Queued, false)),
        (
            searched(|s| {
                s.grabbed = 1;
                s.unavailable = 1;
            }),
            0,
            true,
            (Queued, true),
        ),
        (
            searched(|s| s.already_queued = 1),
            0,
            false,
            (Queued, false),
        ),
        (searched(|s| s.filtered = 1), 0, true, (Filtered, true)),
        (searched(|s| s.filtered = 1), 0, false, (Filtered, false)),
        (searched(|s| s.failed = 1), 0, true, (Failed, true)),
        (searched(|s| s.no_source = 1), 0, true, (Blocked, false)),
        (
            searched(|s| s.storage_refused = 1),
            0,
            true,
            (Blocked, true),
        ),
        (
            AutoDownloadRunSummary::default(),
            2,
            true,
            (WaitingForRelease, true),
        ),
        (
            AutoDownloadRunSummary::default(),
            2,
            false,
            (WaitingForRelease, false),
        ),
        (
            AutoDownloadRunSummary::default(),
            0,
            true,
            (NothingMissing, false),
        ),
        (
            AutoDownloadRunSummary {
                candidates_considered: 1,
                capped: 1,
                ..Default::default()
            },
            0,
            true,
            (Scheduled, true),
        ),
        (
            AutoDownloadRunSummary {
                candidates_considered: 1,
                capped: 1,
                ..Default::default()
            },
            0,
            false,
            (Blocked, false),
        ),
        (
            AutoDownloadRunSummary {
                candidates_considered: 1,
                blocked: Some("folder".into()),
                ..Default::default()
            },
            0,
            true,
            (Blocked, false),
        ),
    ];
    for (summary, upcoming, scheduler, expected) in cases {
        assert_eq!(
            classify_outcome(false, &summary, upcoming, scheduler, false),
            expected,
            "{summary:?} upcoming={upcoming} scheduler={scheduler}"
        );
    }
    assert_eq!(
        classify_outcome(true, &searched(|s| s.grabbed = 1), 0, true, false),
        (Blocked, false),
        "a blocked request is never reported as queued"
    );
}
