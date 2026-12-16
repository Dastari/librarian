//! System health from synthetic facts: healthy, failed, unavailable, stale, unknown and recovered
//! states for every area, redaction, scoped links and the bounded refresh.

use std::time::{Duration, Instant};

use chrono::{DateTime, TimeZone, Utc};

use super::*;
use crate::services::acquisition_readiness::{AcquisitionReadiness, ReadinessCheck};

fn now() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, 16, 12, 0, 0).unwrap()
}

fn ago(minutes: i64) -> Option<DateTime<Utc>> {
    Some(now() - chrono::Duration::minutes(minutes))
}

fn states(checks: &[HealthCheck]) -> Vec<HealthState> {
    checks.iter().map(|check| check.state).collect()
}

fn server(status: Option<&str>, checked: Option<DateTime<Utc>>) -> NasFacts {
    NasFacts {
        name: "NAS".into(),
        host: "10.0.0.5".into(),
        status: status.map(str::to_string),
        last_error: None,
        last_checked_at: checked,
    }
}

fn volume(kind: &str, status: &str, level: &str, checked: Option<DateTime<Utc>>) -> VolumeFacts {
    VolumeFacts {
        label: format!("{kind} disk"),
        kind: kind.into(),
        status: status.into(),
        level: level.into(),
        available_bytes: Some(50 * 1024 * 1024 * 1024),
        total_bytes: Some(500 * 1024 * 1024 * 1024),
        detail: None,
        holds_downloads: true,
        holds_app_data: false,
        checked_at: checked,
    }
}

// ---------------------------------------------------------------------------
// NAS
// ---------------------------------------------------------------------------

#[test]
fn nas_reports_each_state_and_recovers() {
    assert_eq!(
        states(&nas_checks(&[], &[], now())),
        vec![HealthState::Healthy],
        "no shares at all is healthy, not unknown"
    );
    let healthy = nas_checks(&[server(Some("ok"), ago(5))], &[], now());
    assert_eq!(states(&healthy), vec![HealthState::Healthy]);
    assert_eq!(healthy[0].fix_path.as_deref(), Some(FIX_SHARES));

    let mut failing = server(Some("failing"), ago(5));
    failing.last_error = Some("could not reach smb://admin:hunter2@10.0.0.5/media".into());
    let failed = nas_checks(&[failing], &[], now());
    assert_eq!(states(&failed), vec![HealthState::Failed]);
    let detail = failed[0].detail.as_deref().unwrap();
    assert!(
        !detail.contains("hunter2") && !detail.contains("admin:"),
        "{detail}"
    );
    assert!(detail.contains("smb://10.0.0.5/media"), "{detail}");

    assert_eq!(
        states(&nas_checks(&[server(Some("ok"), ago(60 * 30))], &[], now())),
        vec![HealthState::Stale]
    );
    assert_eq!(
        states(&nas_checks(&[server(None, None)], &[], now())),
        vec![HealthState::Unknown]
    );
    // A share that could not be read, and the same share once it answers again.
    let down = volume("smb", "unavailable", "normal", ago(3));
    assert_eq!(
        states(&nas_checks(&[], &[down], now())),
        vec![HealthState::Unavailable]
    );
    let back = volume("smb", "ok", "normal", ago(3));
    assert_eq!(
        states(&nas_checks(&[], &[back], now())),
        vec![HealthState::Healthy]
    );
    // Local disks are not network shares.
    assert_eq!(
        nas_checks(&[], &[volume("local", "ok", "normal", ago(3))], now())[0].title,
        "No network shares are used"
    );
}

#[test]
fn many_servers_are_folded_into_a_bounded_list_worst_first() {
    let mut servers: Vec<NasFacts> = (0..30).map(|_| server(Some("ok"), ago(1))).collect();
    servers.push(server(Some("failing"), ago(1)));
    let checks = nas_checks(&servers, &[], now());
    assert_eq!(checks.len(), 12);
    assert_eq!(checks[0].state, HealthState::Failed);
    assert_eq!(checks[11].title, "20 more in network shares");
}

// ---------------------------------------------------------------------------
// Capacity
// ---------------------------------------------------------------------------

#[test]
fn capacity_reports_levels_unreadable_stale_and_unknown() {
    assert_eq!(
        states(&capacity_checks(&[], now())),
        vec![HealthState::Unknown]
    );
    let cases = [
        (
            volume("local", "ok", "normal", ago(5)),
            HealthState::Healthy,
        ),
        (
            volume("local", "ok", "warning", ago(5)),
            HealthState::Warning,
        ),
        (
            volume("local", "ok", "critical", ago(5)),
            HealthState::Failed,
        ),
        (
            volume("local", "unavailable", "normal", ago(5)),
            HealthState::Unavailable,
        ),
        (
            volume("local", "ok", "normal", ago(120)),
            HealthState::Stale,
        ),
        (volume("local", "ok", "normal", None), HealthState::Stale),
    ];
    for (facts, expected) in cases {
        let checks = capacity_checks(std::slice::from_ref(&facts), now());
        assert_eq!(checks[0].state, expected, "{facts:?}");
        assert_eq!(checks[0].fix_path.as_deref(), Some(FIX_DOWNLOADS));
    }
    // A critical disk stays critical even if its reading is old.
    let old_critical = volume("local", "ok", "critical", ago(600));
    assert_eq!(
        capacity_checks(&[old_critical], now())[0].state,
        HealthState::Failed
    );
    let mut library = volume("local", "ok", "normal", ago(5));
    library.holds_downloads = false;
    assert_eq!(
        capacity_checks(&[library], now())[0].fix_path.as_deref(),
        Some(FIX_LIBRARIES)
    );
}

// ---------------------------------------------------------------------------
// Downloads and sources
// ---------------------------------------------------------------------------

fn readiness(checks: Vec<ReadinessCheck>) -> AcquisitionReadiness {
    AcquisitionReadiness {
        ready: true,
        scheduler_enabled: true,
        usable_sources: 1,
        watched_feeds: 0,
        quality_profile: None,
        suggested_download_dir: None,
        checks,
    }
}

#[test]
fn readiness_maps_to_downloads_and_sources_and_skips_duplicated_areas() {
    let report = readiness(vec![
        acquisition_readiness::scheduler_check(&AutoDownloadSettings::default()),
        acquisition_readiness::client_check(false),
        acquisition_readiness::space_check(None, None, ""),
        acquisition_readiness::source_checks(None, &[], 0).1[0].clone(),
    ]);
    let checks = readiness_checks(Ok(&report));
    assert_eq!(
        checks.len(),
        2,
        "scheduler and space have their own areas: {checks:?}"
    );
    assert_eq!(checks[0].area, HealthArea::Downloads);
    assert_eq!(checks[0].state, HealthState::Failed);
    assert_eq!(checks[0].fix_path.as_deref(), Some(FIX_DOWNLOADS));
    assert_eq!(checks[1].area, HealthArea::Sources);
    assert_eq!(checks[1].state, HealthState::Failed);
    assert_eq!(checks[1].fix_path.as_deref(), Some(FIX_SOURCES));

    let recovered = readiness(vec![acquisition_readiness::client_check(true)]);
    assert_eq!(
        states(&readiness_checks(Ok(&recovered))),
        vec![HealthState::Healthy]
    );

    let unavailable = readiness_checks(Err("database is locked".into()));
    assert_eq!(
        states(&unavailable),
        vec![HealthState::Unavailable, HealthState::Unavailable]
    );
}

// ---------------------------------------------------------------------------
// Scheduler
// ---------------------------------------------------------------------------

fn scheduler(
    enabled: bool,
    service: ServiceSignal,
    sweep: Option<DateTime<Utc>>,
) -> SchedulerFacts {
    SchedulerFacts {
        enabled,
        interval_minutes: 60,
        service,
        last_sweep_at: sweep,
        last_errors: Vec::new(),
    }
}

#[test]
fn scheduler_states() {
    let healthy = ServiceSignal::Healthy(None);
    let cases = [
        (
            scheduler(true, healthy.clone(), ago(30)),
            HealthState::Healthy,
        ),
        (
            scheduler(false, healthy.clone(), ago(30)),
            HealthState::Warning,
        ),
        (scheduler(true, healthy.clone(), None), HealthState::Unknown),
        // Two intervals and the slack have passed with no sweep.
        (
            scheduler(true, healthy.clone(), ago(2 * 60 + 16)),
            HealthState::Stale,
        ),
        (
            scheduler(
                true,
                ServiceSignal::Degraded("worker exited".into()),
                ago(5),
            ),
            HealthState::Failed,
        ),
        (
            scheduler(true, ServiceSignal::NotRegistered, None),
            HealthState::Unavailable,
        ),
    ];
    for (facts, expected) in cases {
        let check = scheduler_check(&facts, now());
        assert_eq!(check.state, expected, "{facts:?}");
        assert_eq!(check.fix_path.as_deref(), Some(FIX_DOWNLOADS));
    }
    let mut erring = scheduler(true, healthy, ago(10));
    erring.last_errors =
        vec!["https://tracker.example/rss?passkey=abcdef0123456789abcdef timed out".into()];
    let check = scheduler_check(&erring, now());
    assert_eq!(check.state, HealthState::Warning);
    assert!(!check.detail.unwrap().contains("abcdef0123456789abcdef"));
}

#[test]
fn scheduler_status_json_is_read_and_bad_json_is_unknown() {
    let (at, errors) = parse_scheduler_status(Some(
        r#"{"sweep":{"at":"2026-12-16T11:30:00+00:00","errors":["a","b","c","d"]},"rss":{"at":"x"}}"#,
    ));
    assert_eq!(at, ago(30));
    assert_eq!(errors, vec!["a", "b", "c"]);
    assert_eq!(parse_scheduler_status(Some("not json")), (None, vec![]));
    assert_eq!(parse_scheduler_status(None), (None, vec![]));
}

// ---------------------------------------------------------------------------
// Imports
// ---------------------------------------------------------------------------

#[test]
fn imports_report_success_failure_recovery_and_none() {
    let none = ImportFacts {
        window_days: 30,
        ..Default::default()
    };
    assert_eq!(import_check(&none, now()).state, HealthState::Unknown);

    let failed = ImportFacts {
        last_failure_at: ago(10),
        last_failure_error: Some("no space left on device".into()),
        recent_failures: 2,
        window_days: 1,
        ..Default::default()
    };
    let check = import_check(&failed, now());
    assert_eq!(check.state, HealthState::Warning);
    assert!(
        check
            .detail
            .as_deref()
            .unwrap()
            .contains("2 imports failed")
    );

    // A success after the failure: recovered, with the earlier failure still mentioned.
    let recovered = ImportFacts {
        last_success_at: ago(2),
        ..failed
    };
    let check = import_check(&recovered, now());
    assert_eq!(check.state, HealthState::Healthy);
    assert_eq!(check.title, "Last successful import 2 minutes ago");
    assert_eq!(check.fix_path.as_deref(), Some(FIX_ACTIVITY));
}

// ---------------------------------------------------------------------------
// Scans and probes
// ---------------------------------------------------------------------------

fn run(status: &str, activity: Option<DateTime<Utc>>) -> ScanRunFacts {
    ScanRunFacts {
        library_id: "lib-1".into(),
        library_name: "Movies".into(),
        status: status.into(),
        stage: "PROVIDER_MATCH".into(),
        created_at: activity,
        last_activity_at: activity,
        ..Default::default()
    }
}

#[test]
fn scans_report_progress_stalls_failures_and_recovery() {
    assert_eq!(states(&scan_checks(&[], now())), vec![HealthState::Unknown]);

    let mut running = run("RUNNING", ago(1));
    running.stage_progress = Some((40, 120));
    let check = &scan_checks(&[running], now())[0];
    assert_eq!(check.state, HealthState::Healthy);
    assert_eq!(
        check.detail.as_deref(),
        Some("Now provider match (40 of 120).")
    );
    assert_eq!(check.fix_path.as_deref(), Some("/libraries/lib-1/settings"));

    let stalled = &scan_checks(&[run("RUNNING", ago(45))], now())[0];
    assert_eq!(stalled.state, HealthState::Warning);
    assert!(stalled.title.contains("stalled"));

    assert_eq!(
        scan_checks(&[run("QUEUED", ago(90))], now())[0].state,
        HealthState::Warning
    );
    assert_eq!(
        scan_checks(&[run("QUEUED", ago(2))], now())[0].state,
        HealthState::Healthy
    );
    assert_eq!(
        scan_checks(&[run("RUNNING", None)], now())[0].state,
        HealthState::Unknown
    );
    let mut failed = run("FAILED", ago(5));
    failed.error_code = Some("SCAN_ROOT_UNAVAILABLE".into());
    assert_eq!(scan_checks(&[failed], now())[0].state, HealthState::Warning);
    // The next scan completes: recovered.
    let done = &scan_checks(&[run("COMPLETED", ago(3))], now())[0];
    assert_eq!(done.state, HealthState::Healthy);
    assert_eq!(done.title, "Movies was scanned 3 minutes ago");
}

#[test]
fn scoped_library_links_cannot_carry_other_paths() {
    assert_eq!(
        library_settings_path("../../settings?x=1"),
        "/libraries/settingsx1/settings"
    );
}

#[test]
fn probes_report_missing_ffprobe_failures_and_recovery() {
    let ok = probe_checks(&ServiceSignal::Healthy(None), &[]);
    assert_eq!(states(&ok), vec![HealthState::Healthy]);
    let missing = probe_checks(
        &ServiceSignal::Degraded("ffprobe is unavailable; media analysis jobs will fail".into()),
        &[],
    );
    assert_eq!(missing[0].state, HealthState::Failed);
    assert_eq!(missing[0].title, "ffprobe is not available");
    assert_eq!(
        states(&probe_checks(&ServiceSignal::NotRegistered, &[])),
        vec![HealthState::Unavailable]
    );
    let failures = probe_checks(
        &ServiceSignal::Healthy(None),
        &[
            ("lib-2".into(), "Shows".into(), 1),
            ("lib-1".into(), "Movies".into(), 7),
            ("lib-3".into(), "Music".into(), 0),
        ],
    );
    assert_eq!(
        states(&failures),
        vec![
            HealthState::Healthy,
            HealthState::Warning,
            HealthState::Warning
        ]
    );
    assert_eq!(failures[1].title, "7 files in Movies could not be analysed");
    assert_eq!(
        failures[1].fix_path.as_deref(),
        Some("/libraries/lib-1/settings")
    );
}

#[test]
fn transcodes_pass_through_resource_summaries() {
    assert_eq!(
        transcode_check(&ServiceSignal::Healthy(None)).state,
        HealthState::Healthy
    );
    let missing = transcode_check(&ServiceSignal::Degraded(
        "ffmpeg is unavailable; HLS transcode/remux requests will fail".into(),
    ));
    assert_eq!(missing.state, HealthState::Failed);
    // A resource summary such as a full cache (the transcode service's own message) is a warning.
    let busy = transcode_check(&ServiceSignal::Degraded(
        "transcodes 3/3 slots, 2 queued; cache full".into(),
    ));
    assert_eq!(busy.state, HealthState::Warning);
    assert_eq!(
        busy.detail.as_deref(),
        Some("transcodes 3/3 slots, 2 queued; cache full")
    );
    assert_eq!(
        transcode_check(&ServiceSignal::NotRegistered).state,
        HealthState::Unavailable
    );
    assert_eq!(
        transcode_check(&ServiceSignal::Unhealthy("panicked".into())).state,
        HealthState::Failed
    );
}

// ---------------------------------------------------------------------------
// Backup and restore verification
// ---------------------------------------------------------------------------

#[test]
fn backup_age_and_availability() {
    let fresh = backup_check(
        &BackupFacts::Listed(vec![ago(60).unwrap(), ago(3000).unwrap()]),
        now(),
    );
    assert_eq!(fresh.state, HealthState::Healthy);
    assert_eq!(fresh.title, "Last backup 1 hour ago");
    assert!(
        fresh
            .detail
            .as_deref()
            .unwrap()
            .starts_with("2 backups kept.")
    );
    // Backups existing is never reported as a verified restore.
    assert!(
        fresh
            .detail
            .as_deref()
            .unwrap()
            .contains("does not prove it restores")
    );
    assert_eq!(fresh.area, HealthArea::Backup);
    assert_eq!(fresh.fix_path.as_deref(), Some(FIX_BACKUP));
    assert_eq!(
        backup_check(
            &BackupFacts::Listed(vec![ago(60 * 24 * 10).unwrap()]),
            now()
        )
        .state,
        HealthState::Stale
    );
    assert_eq!(
        backup_check(&BackupFacts::Listed(vec![]), now()).state,
        HealthState::Warning
    );
    assert_eq!(
        backup_check(&BackupFacts::Unavailable("not configured".into()), now()).state,
        HealthState::Unavailable
    );
    assert_eq!(
        backup_check(&BackupFacts::Failed("manifest unreadable".into()), now()).state,
        HealthState::Failed
    );
}

/// The shared fixtures (`restore_verification_fixtures.json`), which the drill's writer (#100) is
/// tested against too, give the state each stored value must show.
#[test]
fn restore_verification_follows_the_shared_fixtures() {
    use crate::services::restore_verification::tests::{fixtures, read_case};
    let fixtures = fixtures();
    assert_eq!(fixtures.now, now());
    for case in &fixtures.cases {
        let name = case["name"].as_str().unwrap();
        let check = restore_check(&read_case(&fixtures, case), fixtures.now);
        let expected = match case["health"].as_str().unwrap() {
            "HEALTHY" => HealthState::Healthy,
            "UNKNOWN" => HealthState::Unknown,
            "STALE" => HealthState::Stale,
            "WARNING" => HealthState::Warning,
            "UNAVAILABLE" => HealthState::Unavailable,
            "FAILED" => HealthState::Failed,
            other => panic!("unknown state {other}"),
        };
        assert_eq!(check.state, expected, "{name}: {check:?}");
        assert_eq!(check.fix_path.as_deref(), Some(FIX_BACKUP), "{name}");
        if case["status"] == "trusted" {
            if expected == HealthState::Stale {
                assert_eq!(
                    check.detail.as_deref(),
                    Some("Verify a recent backup again."),
                    "{name}: a stale drill asks for a fresh verification"
                );
            } else {
                assert_eq!(
                    check.detail.as_deref(),
                    case["detail"].as_str(),
                    "{name}: the drill's own summary is shown"
                );
            }
            let observed_at: DateTime<Utc> = check
                .observed_at
                .as_deref()
                .expect("trusted restore check should carry observed_at")
                .parse()
                .unwrap();
            let expected_at: DateTime<Utc> = case["at"].as_str().unwrap().parse().unwrap();
            assert_eq!(
                observed_at, expected_at,
                "{name}: observed_at matches the sealed timestamp"
            );
        } else {
            assert_eq!(
                check.observed_at, None,
                "{name}: an untrusted time is never shown"
            );
        }
    }
}

#[test]
fn missing_stale_failed_and_untrusted_records_read_differently() {
    use crate::services::restore_verification::{RestoreVerification, UntrustedReason};
    let missing = restore_check(&RecordStatus::Missing, now());
    let failed = restore_check(
        &RecordStatus::Trusted(RestoreVerification {
            at: now() - chrono::Duration::days(1),
            ok: false,
            detail: String::new(),
        }),
        now(),
    );
    let stale = restore_check(
        &RecordStatus::Trusted(RestoreVerification {
            at: now() - chrono::Duration::days(91),
            ok: true,
            detail: "ready".into(),
        }),
        now(),
    );
    let fresh = restore_check(
        &RecordStatus::Trusted(RestoreVerification {
            at: now() - chrono::Duration::days(89),
            ok: true,
            detail: "ready".into(),
        }),
        now(),
    );
    let claim = restore_check(&RecordStatus::Untrusted(UntrustedReason::NotARecord), now());
    assert_eq!(
        [
            missing.state,
            failed.state,
            stale.state,
            fresh.state,
            claim.state
        ],
        [
            HealthState::Unknown,
            HealthState::Failed,
            HealthState::Stale,
            HealthState::Healthy,
            HealthState::Warning
        ]
    );
    assert_eq!(missing.title, "No restore has been verified");
    assert_eq!(failed.title, "The last restore check failed 24 hours ago");
    assert_eq!(
        failed.detail.as_deref(),
        Some("The restored copy was not usable.")
    );
    assert!(stale.title.starts_with("A restore was last verified"));
    assert_eq!(claim.title, "The recorded restore check cannot be trusted");
    assert!(claim.detail.unwrap().contains("--record-for"));
}

/// A generic setting claiming a verified restore, as any administrator could write through
/// `createAppSetting`, is never healthy: with or without a date, a detail or a made-up seal.
#[test]
fn generic_setting_claims_of_a_healthy_restore_are_rejected() {
    let key = crate::services::restore_verification::tests::fixtures().key;
    for claim in [
        r#"{"ok":true}"#,
        r#"{"at":"2026-12-15T12:00:00Z","ok":true}"#,
        r#"{"at":"2026-12-15T12:00:00Z","ok":true,"detail":"Restore verified"}"#,
        r#"{"format":"librarian.restore-verification/1","at":"2026-12-15T12:00:00Z","ok":true,"detail":"x","seal":"deadbeef"}"#,
        r#"{"format":"librarian.restore-verification/1","at":"2026-12-15T12:00:00Z","ok":true,"detail":"x"}"#,
        "true",
        "\"verified\"",
    ] {
        let status = restore_verification::read(Some(claim), Some(&key), now());
        assert!(
            matches!(status, RecordStatus::Untrusted(_)),
            "{claim}: {status:?}"
        );
        assert_eq!(
            restore_check(&status, now()).state,
            HealthState::Warning,
            "{claim}"
        );
    }
}

// ---------------------------------------------------------------------------
// Report, redaction, refresh
// ---------------------------------------------------------------------------

#[test]
fn overall_is_the_worst_state() {
    assert_eq!(HealthState::worst([]), HealthState::Unknown);
    let report = SystemHealthReport::from_checks(
        vec![
            HealthCheck::new(HealthArea::Nas, HealthState::Healthy, "a"),
            HealthCheck::new(HealthArea::Backup, HealthState::Stale, "b"),
            HealthCheck::new(HealthArea::Scans, HealthState::Unavailable, "c"),
        ],
        now(),
    );
    assert_eq!(report.overall, HealthState::Unavailable);
    assert!(!report.from_cache);
}

#[test]
fn redaction_removes_sign_ins_and_url_secrets_and_bounds_length() {
    let text = "failed: smb://user:p%40ss@nas.local/share and https://x.example/dl?passkey=0123456789abcdef0123456789 \n\n done";
    let shown = redact(text);
    assert!(
        !shown.contains("p%40ss") && !shown.contains("user:"),
        "{shown}"
    );
    assert!(!shown.contains("0123456789abcdef0123456789"), "{shown}");
    assert!(shown.contains("smb://nas.local/share"), "{shown}");
    assert!(!shown.contains('\n'));
    let long = redact(&"x".repeat(1000));
    assert_eq!(long.chars().count(), 240);
    // Checks redact titles and details on the way in.
    let check = HealthCheck::new(HealthArea::Nas, HealthState::Failed, "smb://a:b@h/x down")
        .with_detail("ftp://c:d@h/");
    assert_eq!(check.title, "smb://h/x down");
    assert_eq!(check.detail.as_deref(), Some("ftp://h/"));
}

#[test]
fn human_ages() {
    assert_eq!(
        human_age(chrono::Duration::seconds(5)),
        "less than a minute"
    );
    assert_eq!(human_age(chrono::Duration::minutes(1)), "1 minute");
    assert_eq!(human_age(chrono::Duration::minutes(90)), "1 hour");
    assert_eq!(human_age(chrono::Duration::hours(5)), "5 hours");
    assert_eq!(human_age(chrono::Duration::days(3)), "3 days");
}

#[test]
fn refresh_is_bounded_by_the_cache() {
    let start = Instant::now();
    let mut cache = ReportCache::default();
    assert!(cache.reusable(start, false).is_none(), "nothing cached yet");
    let report = SystemHealthReport::from_checks(
        vec![HealthCheck::new(
            HealthArea::Nas,
            HealthState::Failed,
            "down",
        )],
        now(),
    );
    cache.store(start, report);

    // A forced refresh within the minimum interval returns the cached report.
    let early = cache
        .reusable(start + Duration::from_secs(3), true)
        .unwrap();
    assert!(early.from_cache);
    assert_eq!(early.refresh_after_seconds, 7);
    let last_fraction = cache
        .reusable(start + Duration::from_millis(9_999), true)
        .unwrap();
    assert_eq!(last_fraction.refresh_after_seconds, 1);
    // Unforced reads reuse it for the whole time to live.
    assert!(
        cache
            .reusable(start + Duration::from_secs(25), false)
            .is_some()
    );
    // Forced after the minimum interval, or anything after the time to live, gathers again.
    assert!(
        cache
            .reusable(start + Duration::from_secs(12), true)
            .is_none()
    );
    assert!(
        cache
            .reusable(start + Duration::from_secs(31), false)
            .is_none()
    );

    // The new report replaces the old: a recovered NAS is shown once gathered.
    let recovered = SystemHealthReport::from_checks(
        vec![HealthCheck::new(
            HealthArea::Nas,
            HealthState::Healthy,
            "up",
        )],
        now(),
    );
    let later = start + Duration::from_secs(31);
    cache.store(later, recovered);
    assert_eq!(
        cache.reusable(later, false).unwrap().overall,
        HealthState::Healthy
    );
}

#[test]
fn sources_are_judged_without_decrypting_credentials() {
    let mut row = crate::graphql::entities::Source {
        id: String::new(),
        name: String::new(),
        source_type: "torrent_indexer".into(),
        definition_id: "torznab".into(),
        enabled: false,
        priority: 1,
        media_types: "tv".into(),
        site_url: None,
        supports_search: false,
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
        created_at: String::new(),
        updated_at: String::new(),
    };
    row.id = "src-1".into();
    row.name = "Indexer".into();
    row.enabled = true;
    row.supports_search = true;
    // Ciphertext under an unknown key: reading it would fail. It must not be touched.
    row.credentials = "v2:other-key:not-really-ciphertext".into();
    let loaded = source_facts_without_credentials(std::slice::from_ref(&row), &|id| id == "src-1");
    assert!(loaded[0].usable(), "{loaded:?}");
    let not_loaded = source_facts_without_credentials(std::slice::from_ref(&row), &|_| false);
    assert!(!not_loaded[0].usable());
    let (usable, checks) = acquisition_readiness::source_checks(None, &not_loaded, 0);
    assert_eq!(usable, 0);
    assert_eq!(checks[0].level, ReadinessLevel::Blocked);
}
