//! Scan reliability on a real database (issues #70 and #71): progress and stage costs of a large
//! synthetic library, repeated scans, recovery of interrupted runs and stale analysis jobs.

use super::*;
use crate::graphql::entities::{
    CreateLibraryInput, CreateUserInput, Library, LibraryScanRun, MediaFile, MediaFileWhereInput,
    User,
};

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
    async fn new() -> anyhow::Result<Self> {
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
                analyze_workers: 2,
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
                username: "reliability-owner".to_string(),
                email: Some("reliability-owner@example.test".to_string()),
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
                name: "reliability test".to_string(),
                path: root.to_string_lossy().to_string(),
                library_type: "movies".to_string(),
                icon: None,
                color: None,
                auto_scan: false,
                auto_organize: false,
                auto_resolve_duplicates: None,
                naming_pattern: "{title} ({year})/{title} ({year}).{ext}".to_string(),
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
        for _ in 0..2400 {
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
        Ok(MediaFile::query(self.database.pool().pool())
            .filter(MediaFileWhereInput {
                library_id: Some(StringFilter {
                    eq: Some(self.library.id.clone()),
                    ..Default::default()
                }),
                ..Default::default()
            })
            .fetch_all()
            .await?)
    }

    async fn stop(self) -> anyhow::Result<()> {
        self.services.stop_all().await?;
        Ok(())
    }
}

fn timings(run: &LibraryScanRun) -> serde_json::Value {
    serde_json::from_str(
        run.stage_timings
            .as_deref()
            .expect("stage timings recorded"),
    )
    .expect("stage timings are JSON")
}

#[test]
fn a_large_library_reports_stage_costs_and_reconciles_with_one_read_per_folder()
-> anyhow::Result<()> {
    on_big_stack("reliability-large-library", large_library_case)
}

/// 24 folders of 5 files. Between scans 2 files go from each of 12 folders and 4 folders go
/// entirely: reconciliation lists each folder once rather than statting every record.
async fn large_library_case() -> anyhow::Result<()> {
    let h = Harness::new().await?;
    for folder in 0..24 {
        for file in 0..5 {
            // Distinct contents of distinct sizes: no duplicate review work in this case.
            let body = vec![b'x'; 16 + folder * 5 + file];
            h.write(&format!("Film {folder:02}/part {file}.mkv"), &body);
        }
    }
    let first = h.scan().await?;
    assert_eq!(first.discovered_count, 120);
    assert_eq!(h.media_files().await?.len(), 120);
    assert!(first.last_activity_at.is_some());
    let costs = timings(&first);
    for stage in [
        "DISCOVERY",
        "PROVIDER_MATCH",
        "RECONCILIATION",
        "ANALYSIS_SETTLE",
    ] {
        assert!(
            costs[stage]["ms"].is_u64(),
            "{stage} has a measured cost: {costs}"
        );
    }
    assert_eq!(costs["DISCOVERY"]["items"], 120);
    assert!(
        costs["RECONCILIATION"].get("reads").is_none(),
        "nothing unfound, nothing asked: {costs}"
    );

    let mut removed = 0;
    for folder in 0..12 {
        for file in 0..2 {
            std::fs::remove_file(h.root.join(format!("Film {folder:02}/part {file}.mkv")))?;
            removed += 1;
        }
    }
    for folder in 20..24 {
        std::fs::remove_dir_all(h.root.join(format!("Film {folder:02}")))?;
        removed += 5;
    }

    let second = h.scan().await?;
    assert_eq!(h.media_files().await?.len(), 120 - removed);
    assert_eq!(second.discovered_count, (120 - removed) as i32);
    let costs = timings(&second);
    assert_eq!(costs["RECONCILIATION"]["items"], removed);
    assert_eq!(
        costs["RECONCILIATION"]["reads"], 16,
        "one listing for each of the 16 folders with unfound records: {costs}"
    );
    assert_eq!(second.current_stage, "COMPLETE");

    // A repeated scan of an unchanged library finds nothing to reconcile.
    let third = h.scan().await?;
    assert_eq!(h.media_files().await?.len(), 120 - removed);
    assert!(timings(&third)["RECONCILIATION"].get("items").is_none());
    h.stop().await
}

#[test]
fn a_run_left_running_by_a_stopped_server_is_closed_and_its_library_caught_up() -> anyhow::Result<()>
{
    on_big_stack("reliability-interrupted-run", interrupted_run_case)
}

async fn interrupted_run_case() -> anyhow::Result<()> {
    let h = Harness::new().await?;
    let insert = |status: &str| CreateLibraryScanRunInput {
        user_id: h.library.user_id.clone(),
        library_id: h.library.id.clone(),
        status: status.to_string(),
        current_stage: "RECONCILIATION".to_string(),
        started_at: Some(Utc::now().to_rfc3339()),
        finished_at: None,
        discovered_count: 10,
        existing_count: 10,
        matched_count: 0,
        unmatched_count: 0,
        provider_blocked_count: 0,
        analysis_queued_count: 0,
        analysis_succeeded_count: 0,
        analysis_failed_count: 0,
        organization_succeeded_count: 0,
        organization_failed_count: 0,
        missing_count: 0,
        reconciled_count: 0,
        summary: Some("Changes queued".to_string()),
        error_code: None,
        stage_processed: Some(3),
        stage_total: Some(10),
        last_activity_at: Some(Utc::now().to_rfc3339()),
        stage_timings: None,
    };
    let running = LibraryScanRun::insert(h.database.pool(), insert("RUNNING")).await?;

    let libraries = h.scanner.recover_interrupted_scan_runs().await?;

    assert_eq!(libraries, vec![h.library.id.clone()]);
    let closed = LibraryScanRun::get(h.database.pool().pool(), &running.id)
        .await?
        .context("run vanished")?;
    assert_eq!(closed.status, "CANCELLED");
    assert_eq!(closed.error_code.as_deref(), Some("SCAN_INTERRUPTED"));
    assert!(closed.finished_at.is_some());

    // The catch-up scan is an ordinary whole-library scan and completes.
    h.scanner.queue_catch_up_scans(libraries).await;
    let mut caught_up = None;
    for _ in 0..400 {
        let runs = LibraryScanRun::query(h.database.pool().pool())
            .fetch_all()
            .await?;
        if let Some(run) = runs
            .into_iter()
            .find(|run| run.id != running.id && run.status.starts_with("COMPLETED"))
        {
            caught_up = Some(run);
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(caught_up.is_some(), "the catch-up scan ran");

    // Once caught up, a restart has nothing to recover.
    assert!(h.scanner.recover_interrupted_scan_runs().await?.is_empty());
    h.stop().await
}

#[test]
fn a_stale_analysis_job_is_dropped_without_a_failure() -> anyhow::Result<()> {
    on_big_stack("reliability-stale-analysis", stale_analysis_case)
}

async fn stale_analysis_case() -> anyhow::Result<()> {
    let h = Harness::new().await?;
    let gone = Uuid::new_v4().to_string();
    h.scanner.queued_analysis.lock().await.insert(gone.clone());
    let job = AnalyzeJob {
        media_file_id: gone.clone(),
        path: h.root.join("gone.mkv").to_string_lossy().to_string(),
        scan_run_id: None,
        retry_issue_id: None,
        attempt: 1,
        enqueued_at: Instant::now(),
    };
    h.scanner
        .process_analyze_job(job, 0, &CancellationToken::new())
        .await;
    assert!(
        !h.scanner.queued_analysis.lock().await.contains(&gone),
        "a job for a record that is gone is released, not kept queued"
    );
    assert!(!h.scanner.analysis_retries.is_waiting(&gone));
    h.stop().await
}

#[test]
fn an_unreadable_file_fails_analysis_once_with_its_timing() -> anyhow::Result<()> {
    on_big_stack("reliability-invalid-file", invalid_file_case)
}

/// A file ffprobe cannot read, on storage that answers promptly, is the file's problem: one
/// attempt, one failure, no retry scheduled. Skipped where ffprobe is not installed.
async fn invalid_file_case() -> anyhow::Result<()> {
    let h = Harness::new().await?;
    if !*h.scanner.ffprobe_available.read().await {
        return h.stop().await;
    }
    h.write(
        "Broken (2001)/Broken (2001).mkv",
        b"definitely not a matroska file",
    );
    let run = h.scan().await?;
    assert_eq!(run.analysis_failed_count, 1);
    let issues = LibraryScanIssue::query(h.database.pool().pool())
        .filter(LibraryScanIssueWhereInput {
            scan_run_id: Some(StringFilter {
                eq: Some(run.id.clone()),
                ..Default::default()
            }),
            stage: Some(StringFilter {
                eq: Some("ANALYSIS".to_string()),
                ..Default::default()
            }),
            ..Default::default()
        })
        .fetch_all()
        .await?;
    assert_eq!(issues.len(), 1, "{issues:?}");
    assert_eq!(issues[0].issue_code, "MEDIA_UNSUPPORTED_OR_CORRUPT");
    let details: serde_json::Value =
        serde_json::from_str(issues[0].details_json.as_deref().unwrap_or("{}"))?;
    assert_eq!(details["attemptCount"], 1);
    assert!(details["timing"]["queueWaitMs"].is_u64());
    assert!(details["timing"]["probeMs"].is_u64());
    h.stop().await
}
