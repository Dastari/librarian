//! Librarian Backend - Rust-powered media library service
//!
//! This library crate holds the whole backend; `src/main.rs` is a thin
//! wrapper around [`run`]. Exposing a lib target lets `backend/tests/*`
//! boot the real service stack instead of re-implementing it.
//! All operations are exposed via GraphQL at /graphql.
//! The HTTP server and GraphQL start regardless of TUI; run with TUI for a dashboard or headless for API-only.

#![recursion_limit = "512"]

#[cfg(all(feature = "schema-export-only", any(test, doctest)))]
compile_error!(
    "schema-export-only cannot qualify runtime tests; disable it for all backend test runs"
);

pub mod api;
pub mod app;
pub mod app_mode;
pub mod cli;
pub mod config;
pub mod db;
pub mod jobs;
pub mod platform;
pub mod repair;
pub mod services;

#[cfg(feature = "embed-frontend")]
pub mod static_assets;

pub use crate::services::graphql;
pub mod tui;

use std::sync::Arc;
use std::time::Duration;

use crate::cli::{
    BackupCheckCommand, BackupRestoreCommand, CliOptions, CredentialCommand, MaintenanceCommand,
    SchemaCommand,
};
use crate::config::Config;
use crate::db::Database;
use crate::jobs::AutoDownloadServiceConfig;
use crate::services::logging::{DbLayerState, OptionalDbLayer};
use crate::services::{
    AuthConfig, BackupServiceConfig, DatabaseService, DatabaseServiceConfig, GraphqlServiceConfig,
    HttpServerConfig, LoggingServiceConfig, ObjectStorageServiceConfig, ServicesManager,
    cast::service::CastServiceConfig, library_scan::LibraryScanServiceConfig,
    sources::service::SourcesServiceConfig, torrent::TorrentServiceConfig,
    transcode::TranscodeServiceConfig,
};
use crate::tui::{TuiApp, TuiConfig, create_tui_layer, should_use_tui};
use anyhow::Context;
use std::path::PathBuf;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

pub use app::{AppState, api_router, build_app};

pub async fn get_db_pool(services: &ServicesManager) -> Option<Database> {
    services.get_database().await.map(|svc| svc.pool().clone())
}

/// Build the Tokio runtime and run the backend to completion.
#[cfg(not(feature = "schema-export-only"))]
pub fn run() -> anyhow::Result<()> {
    // The upgrade preflight runs a new binary with only this flag; it must touch nothing.
    if std::env::args()
        .skip(1)
        .any(|arg| arg == "--version" || arg == "-V")
    {
        println!(
            "librarian {}",
            crate::services::updates::version::running_version()
        );
        return Ok(());
    }
    // Offline release-signing and manifest-verification commands never load server secrets or DB.
    if std::env::args().nth(1).as_deref() == Some("update") {
        let cli = CliOptions::from_args()?;
        if let Some(command) = cli.update_command {
            return crate::services::updates::cli::run_update_command(command);
        }
    }
    // A start after a self-upgrade counts itself, or rolls back a binary that never got ready
    // (design.md Q152). Before anything else, so a new binary that can't even read its
    // configuration is still rolled back.
    crate::services::updates::on_process_start();
    let worker_threads = runtime_thread_count(
        "LIBRARIAN_TOKIO_WORKER_THREADS",
        default_tokio_worker_threads(),
        1,
        64,
    );
    let max_blocking_threads =
        runtime_thread_count("LIBRARIAN_TOKIO_MAX_BLOCKING_THREADS", 32, 1, 128);

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(worker_threads)
        .max_blocking_threads(max_blocking_threads)
        .thread_name("librarian-runtime")
        .enable_all()
        // Linking a file nests update hooks several levels deep (file, track, the file it replaces),
        // and an unoptimized build's frames for those are huge. Only pages in use take memory.
        .thread_stack_size(32 * 1024 * 1024)
        .build()
        .context("failed to build Tokio runtime")?;
    let outcome = runtime.block_on(async_main());
    // Bound blocking-thread teardown so a wedged spawn_blocking task (e.g. hung mount/DNS/mDNS)
    // cannot hang process exit past systemd's TimeoutStopSec=90s.
    const RUNTIME_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);
    let teardown_started = std::time::Instant::now();
    runtime.shutdown_timeout(RUNTIME_SHUTDOWN_TIMEOUT);
    let teardown_elapsed = teardown_started.elapsed();
    if teardown_elapsed >= Duration::from_secs(1) {
        eprintln!(
            "Tokio runtime shutdown took {}ms (bound: {}s)",
            teardown_elapsed.as_millis(),
            RUNTIME_SHUTDOWN_TIMEOUT.as_secs()
        );
    }
    outcome
}

/// Schema tooling must never start the stubbed application runtime.
#[cfg(feature = "schema-export-only")]
pub fn run() -> anyhow::Result<()> {
    anyhow::bail!(
        "schema-export-only cannot run Librarian; rebuild without this feature for runtime use"
    )
}

fn default_tokio_worker_threads() -> usize {
    std::thread::available_parallelism()
        .map(usize::from)
        .unwrap_or(4)
        .clamp(2, 8)
}

fn runtime_thread_count(env_key: &str, default: usize, min: usize, max: usize) -> usize {
    std::env::var(env_key)
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .filter(|value| *value > 0)
        .unwrap_or(default)
        .clamp(min, max)
}

async fn async_main() -> anyhow::Result<()> {
    raise_fd_limit();
    dotenvy::dotenv().ok();
    let cli = CliOptions::from_args()?;
    let config = Config::from_env()?;
    let config = Arc::new(config);

    let use_tui = should_use_tui();

    let env_filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| "librarian=info,tower_http=info,librqbit=info".into());

    let db_layer_state: DbLayerState = Arc::new(std::sync::Mutex::new(None));
    let optional_db_layer = OptionalDbLayer::new(Arc::clone(&db_layer_state));

    let log_rx = if use_tui {
        let (tui_layer, rx) = create_tui_layer(tracing::Level::INFO);
        tracing_subscriber::registry()
            .with(env_filter)
            .with(tui_layer)
            .with(optional_db_layer)
            .init();
        Some(rx)
    } else {
        tracing_subscriber::registry()
            .with(env_filter)
            .with(tracing_subscriber::fmt::layer().json())
            .with(optional_db_layer)
            .init();
        None
    };

    install_rustls_crypto_provider();
    tracing::info!("Starting Librarian Backend");
    if !crate::config::dev_mode() && !config.secure_cookies && config.trusted_proxies.is_empty() {
        tracing::warn!(
            "Production auth cookies are not configured as Secure. Set \
             LIBRARIAN_SECURE_COOKIES=true for HTTPS deployments, or configure \
             LIBRARIAN_TRUSTED_PROXIES with the exact reverse-proxy IP/CIDR."
        );
    }
    if !config.trusted_proxies.is_empty() {
        tracing::info!(
            trusted_proxy_count = config.trusted_proxies.len(),
            "Forwarded scheme headers will only be accepted from configured trusted proxies"
        );
    }
    crate::services::indexer_destination::set_trusted_networks(
        config.indexer_trusted_networks.clone(),
    );
    if !config.indexer_trusted_networks.is_empty() {
        tracing::info!(
            trusted_network_count = config.indexer_trusted_networks.len(),
            "Indexer sources may also reach the configured trusted local networks"
        );
    }
    if let Some(command) = cli.backup_restore {
        return run_backup_restore(config.as_ref(), command).await;
    }
    if let Some(command) = cli.backup_check {
        return run_backup_check(config.as_ref(), command).await;
    }
    if let Some(command) = cli.schema_command {
        return run_schema_command(config.as_ref(), command).await;
    }
    if let Some(command) = cli.maintenance {
        return run_maintenance_command(config.as_ref(), command).await;
    }
    if let Some(command) = cli.credential_command {
        return run_credential_command(config.as_ref(), command).await;
    }
    let run_mode = cli.run_mode_override.unwrap_or(config.run_mode);
    crate::platform::windows::ensure_mode_supported(run_mode)?;
    tracing::info!(?run_mode, "Application run mode selected");

    let logging_config = LoggingServiceConfig {
        db_layer_state: Some(db_layer_state),
        ..LoggingServiceConfig::default()
    };
    if config.advertised_media_url.is_none() {
        // Never log the chosen address: it is a private network detail (Q157).
        tracing::info!(
            "LIBRARIAN_ADVERTISED_MEDIA_URL is unset; each Cast receiver is sent the address of the interface that routes to it"
        );
    }
    let auth_config = AuthConfig::from_env()?;

    let services = ServicesManager::builder()
        .add_service(DatabaseServiceConfig {
            database_url: config.database_url.clone(),
            connect_timeout: Duration::from_secs(30),
        })
        .add_service(ObjectStorageServiceConfig {
            backend: config.storage_backend.clone(),
            local_path: PathBuf::from(&config.storage_path),
        })
        .add_service(logging_config)
        .add_service(auth_config.clone())
        .add_service(GraphqlServiceConfig {
            server_port: config.port,
        })
        .add_service(TorrentServiceConfig {
            download_dir: PathBuf::from(&config.downloads_path),
            session_dir: PathBuf::from(&config.session_path),
            enable_dht: config.torrent_enable_dht,
            listen_port: config.torrent_listen_port,
            max_concurrent: config.torrent_max_concurrent,
            upload_limit: 0,
            download_limit: 0,
            // Seeding policy is settings-driven; these are only the
            // pre-`app_settings` defaults (see `bootstrap_defaults.rs`).
            ..TorrentServiceConfig::default()
        })
        .add_service(CastServiceConfig {
            media_origin: crate::services::cast::media_origin::MediaOriginConfig {
                advertised_media_url: config.advertised_media_url.clone(),
                listen_host: config.host.clone(),
                port: config.port,
            },
            auto_discovery: config.cast_auto_discovery,
            discovery_interval_secs: config.cast_discovery_interval_secs,
            discovery_timeout_ms: config.cast_discovery_timeout_ms,
            discovery_retention_days: config.cast_discovery_retention_days,
            use_persisted_settings: true,
            grant_secret: auth_config.jwt_secret.as_bytes().to_vec(),
        })
        .add_service(SourcesServiceConfig::from_env()?)
        .add_service(LibraryScanServiceConfig::default())
        .add_service(AutoDownloadServiceConfig::default())
        .add_service(crate::jobs::schedule_sync::ScheduleSyncConfig::from_env()?)
        .add_service(crate::jobs::credit_fill::CreditFillConfig::default())
        .add_service(crate::services::lan_advertise::LanAdvertiseConfig::new(
            config.port,
            config.host.clone(),
        ))
        .add_service(crate::services::play_history::service::PlayHistoryConfig)
        .add_service(TranscodeServiceConfig {
            cache_path: PathBuf::from(&config.cache_path),
            ffmpeg_path: config
                .ffmpeg_path
                .clone()
                .unwrap_or_else(|| "ffmpeg".to_string()),
            hw: transcode_hw_config(&config),
            limits: crate::services::transcode::TranscodeLimits::from_env(),
            ..TranscodeServiceConfig::default()
        })
        .add_service(BackupServiceConfig {
            repository_path: PathBuf::from(&config.backup_path),
        })
        .add_service(HttpServerConfig {
            config: config.clone(),
        })
        .add_api_routes("artwork", |_| crate::api::artwork::router())
        .add_api_routes("health", |_| crate::api::health::router())
        .add_api_routes("media", |_| crate::api::media::router())
        .start()
        .await?;

    let startup_tasks = if let Some(db_service) = services.get_database().await {
        let db = db_service.pool().clone();
        // A library on a network share connects itself, with its saved sign-in, on first use.
        crate::services::library_storage::library_storage().install_share_provider(Arc::new(
            crate::services::graphql::filesystem_network::NetworkShareProvider::new(
                db.clone(),
                services.clone(),
            ),
        ));
        // Tools read files on a share through a URL on this server (see `services::tool_url`).
        let bind = config
            .host
            .as_deref()
            .map(str::trim)
            .and_then(|host| host.parse::<std::net::IpAddr>().ok())
            .unwrap_or(std::net::IpAddr::from([0, 0, 0, 0]));
        crate::services::tool_url::tool_urls().configure(bind, config.port);
        crate::services::library_storage::library_storage()
            .install_tool_url_issuer(Arc::new(crate::services::tool_url::GlobalToolUrls));
        // Share sign-ins saved before servers were an entity become saved servers, once.
        if let Some(graphql) = services.get_graphql().await
            && let Some(schema) = graphql.schema().await
        {
            match crate::services::network_servers::carry_over_saved_sign_ins(&db, &schema).await {
                Ok(0) => {}
                Ok(count) => tracing::info!(
                    servers = count,
                    "Saved share sign-ins carried over to saved servers"
                ),
                Err(error) => tracing::warn!(
                    error = %error,
                    "Could not carry saved share sign-ins over to saved servers; they keep working as they are"
                ),
            }
        }
        // Storyboards and black-bar detection, one file at a time (design.md Q124).
        crate::services::video_preview::install(
            services.clone(),
            crate::services::video_preview::VideoPreviewConfig {
                cache_path: PathBuf::from(&config.cache_path),
                ffmpeg_path: config
                    .ffmpeg_path
                    .clone()
                    .unwrap_or_else(|| "ffmpeg".to_string()),
            },
        );
        let mut startup_tasks: Vec<(&'static str, tokio::task::JoinHandle<()>)> = Vec::new();
        // A move of the download folder that a stopped server left half done is finished.
        if let Some(torrent) = services.get_torrent().await {
            let shutdown = services.shutdown_token();
            startup_tasks.push((
                "resume_downloads_move",
                tokio::spawn(async move {
                    tokio::select! {
                        _ = shutdown.cancelled() => {}
                        _ = torrent.resume_downloads_move() => {}
                    }
                }),
            ));
        }
        // A move that a stopped server left half done is finished before anything scans.
        if let Some(scan) = services.get_library_scan().await {
            let shutdown = services.shutdown_token();
            startup_tasks.push((
                "resume_library_moves",
                tokio::spawn(async move {
                    tokio::select! {
                        _ = shutdown.cancelled() => {}
                        _ = scan.resume_library_moves() => {}
                    }
                }),
            ));
        }
        let services_for_reconnect = services.clone();
        let reconnect_shutdown = services.shutdown_token();
        startup_tasks.push((
            "reconnect_saved_network_paths",
            tokio::spawn(async move {
                tracing::info!("Starting background reconnect for saved network paths");
                tokio::select! {
                    _ = reconnect_shutdown.cancelled() => {
                        tracing::info!("Cancelled background reconnect for saved network paths during shutdown");
                    }
                    _ = crate::services::graphql::filesystem_network::reconnect_saved_network_paths(
                        &db,
                        &services_for_reconnect,
                    ) => {
                        tracing::info!("Finished background reconnect for saved network paths");
                    }
                }
            }),
        ));
        startup_tasks
    } else {
        Vec::new()
    };

    // The HTTP server is listening: this start counts as "started ok" for a self-upgrade.
    if let Some(db_service) = services.get_database().await {
        crate::services::updates::mark_ready(db_service.pool()).await;
    }
    crate::services::updates::start(services.clone(), use_tui);

    if use_tui {
        let torrent_service = services
            .get_torrent()
            .await
            .context("torrent service unavailable for TUI")?;
        let graphql_schema = services
            .get_graphql()
            .await
            .context("graphql service unavailable for TUI")?
            .schema()
            .await
            .context("graphql schema unavailable for TUI")?;
        let db_pool = services
            .get_database()
            .await
            .context("database service unavailable for TUI")?
            .pool()
            .pool()
            .clone();
        let tui_log_rx = log_rx.context("TUI log channel was not initialized")?;
        let tui = TuiApp::new(
            tui_log_rx,
            graphql_schema,
            torrent_service,
            db_pool,
            config.port,
            TuiConfig::default(),
        )?;
        tui.run().await?;
    } else {
        wait_for_shutdown_signal().await?;
    }

    services.signal_shutdown();
    crate::services::updates::stop();
    if let Some(previews) = crate::services::video_preview::video_previews() {
        previews.stop_and_wait(Duration::from_secs(3)).await;
    }
    for (task_name, handle) in startup_tasks {
        let abort_handle = handle.abort_handle();
        if tokio::time::timeout(Duration::from_secs(2), handle)
            .await
            .is_err()
        {
            abort_handle.abort();
            tracing::warn!(
                task = task_name,
                "Background startup task '{}' did not stop before shutdown timeout; aborted",
                task_name
            );
        }
    }
    let stopped = services.stop_all().await;
    // A self-upgrade asked for this shutdown: start the new binary in this process's place.
    crate::services::updates::restart_if_requested();
    stopped?;
    Ok(())
}

/// Offline administrative boundary: no service manager, HTTP listener, workers
/// or startup seeding is installed against these exclusively-created targets.
/// Hardware encoding settings for the transcode service. A preference that can't be read is
/// reported and treated as software rather than stopping the server.
fn transcode_hw_config(config: &Config) -> crate::services::transcode::hwaccel::HwConfig {
    use crate::services::transcode::hwaccel::{HwConfig, HwPreference};
    let mut hw = HwConfig::default();
    if let Some(value) = config.transcode_hw_accel.as_deref() {
        match HwPreference::parse(value) {
            Ok(preference) => hw.preference = preference,
            Err(error) => tracing::warn!(
                value = %value,
                "Transcode: {error}; transcoding in software"
            ),
        }
    }
    if let Some(device) = config
        .transcode_hw_device
        .as_deref()
        .map(str::trim)
        .filter(|device| !device.is_empty())
    {
        hw.render_device = PathBuf::from(device);
    }
    hw
}

async fn run_backup_restore(config: &Config, command: BackupRestoreCommand) -> anyhow::Result<()> {
    let database_path = PathBuf::from(&command.database_path);
    let object_root = PathBuf::from(&command.object_root);
    anyhow::ensure!(
        !database_path.as_os_str().is_empty() && !object_root.as_os_str().is_empty(),
        "Recovery paths must not be empty"
    );
    uuid::Uuid::parse_str(&command.snapshot_id).context("Invalid backup snapshot ID")?;
    // A recovery command never adopts an existing target, even an apparently
    // empty one that another process might own. Failure leaves staging in place.
    let _claim = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&database_path)
        .context("Recovery requires a new database file; existing targets are refused")?;
    std::fs::create_dir(&object_root)
        .context("Recovery requires a new object directory; existing targets are refused")?;
    let options = sqlx::sqlite::SqliteConnectOptions::new()
        .filename(&database_path)
        .foreign_keys(true)
        .create_if_missing(false);
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(options)
        .await?;
    let db = Database::new(pool);
    crate::services::database::bootstrap_schema(&db).await?;
    let backup = crate::services::backup::BackupService::new_for_offline_restore(
        db,
        ObjectStorageServiceConfig {
            backend: "local".into(),
            local_path: object_root.clone(),
        },
        BackupServiceConfig {
            repository_path: PathBuf::from(&config.backup_path),
        },
    )?;
    backup
        .restore_full_backup(&command.snapshot_id)
        .await
        .context("Recovery did not complete; discard these staging targets before retrying")?;
    println!(
        "Verified snapshot {} restored to database {} and managed objects {}. Targets remain offline; publish both together only after verification.",
        command.snapshot_id,
        database_path.display(),
        object_root.display()
    );
    let report = restored_report(&database_path).await?;
    println!("{}", report.render());
    if !report.problems().is_empty() {
        println!(
            "Fix the above, then run `librarian backup check --database {}` again before publishing.",
            database_path.display()
        );
    }
    println!(
        "To record this drill for the instance's health screen, run `librarian backup check --database {} --record-for <INSTANCE_DATABASE>`.",
        database_path.display()
    );
    Ok(())
}

/// The recovery report for a restored staging database, checked against the credential key this
/// machine is configured with (issue #67). Opened read-only: the check never changes it.
async fn restored_report(
    database_path: &std::path::Path,
) -> anyhow::Result<crate::services::backup_recovery::RecoveryReport> {
    // A malformed key is reported as an error; a missing one is part of the report.
    let config = crate::services::SourcesServiceConfig::from_env()?;
    crate::services::backup_recovery::check_restored_file(database_path, config.credential_key())
        .await
}

/// `librarian backup check --database <FILE> [--record-for <INSTANCE_DATABASE>]`: exits non-zero
/// while the restore is not ready. With `--record-for`, the outcome (ready or not, or a check
/// that could not finish) is sealed with the instance's credential key and stored in that
/// instance's `backup.restore_verification` setting for Settings › Health. The restored copy is
/// only ever read.
async fn run_backup_check(config: &Config, command: BackupCheckCommand) -> anyhow::Result<()> {
    use crate::services::backup_recovery;
    let path = PathBuf::from(&command.database_path);
    anyhow::ensure!(path.is_file(), "No restored database at {}", path.display());
    let sources = crate::services::SourcesServiceConfig::from_env()?;
    // Everything that would stop the record being written is settled before the check runs.
    let target = match &command.record_for {
        Some(record_for) => {
            let configured = config
                .database_url
                .parse::<sqlx::sqlite::SqliteConnectOptions>()
                .context("This environment's DATABASE_PATH is not a SQLite file")?
                .get_filename()
                .to_path_buf();
            let instance = backup_recovery::resolve_record_target(
                &path,
                std::path::Path::new(record_for),
                &configured,
            )?;
            let key = sources.credential_key().context(
                "Recording needs the instance's credential key (LIBRARIAN_SOURCE_CREDENTIAL_KEY_FILE): the health screen trusts only records sealed with it",
            )?;
            Some((instance, key))
        }
        None => None,
    };
    let checked = backup_recovery::check_restored_file(&path, sources.credential_key()).await;
    // The time the check finished, from this machine's clock.
    let finished = chrono::Utc::now();
    let verification = match &checked {
        Ok(report) => {
            println!("{}", report.render());
            report.verification(finished)
        }
        Err(error) => {
            eprintln!("The check could not finish: {error:#}");
            backup_recovery::unreadable_verification(finished)
        }
    };
    if let Some((instance, key)) = target {
        backup_recovery::record_verification(&instance, &verification, key).await?;
        println!(
            "Recorded this {} restore check for the instance at {} (Settings › Health).",
            if verification.ok {
                "successful"
            } else {
                "failed"
            },
            instance.display()
        );
    }
    let report = checked?;
    let problems = report.problems();
    anyhow::ensure!(
        problems.is_empty(),
        "The restored installation is not ready ({} problem(s) above)",
        problems.len()
    );
    Ok(())
}

/// Offline maintenance against the configured database. Stop the server first: these
/// commands assume nothing else is writing.
async fn run_maintenance_command(
    config: &Config,
    command: MaintenanceCommand,
) -> anyhow::Result<()> {
    let database = DatabaseService::from_config(
        DatabaseServiceConfig {
            database_url: config.database_url.clone(),
            connect_timeout: Duration::from_secs(30),
        },
        None,
    )
    .await
    .context("Failed to connect for offline maintenance")?;
    // Bring the schema current the way ordinary startup does: additive plans apply, anything
    // else is left for `schema apply`. A backup still runs then, since it is what that
    // reviewed apply needs; a repair does not, because it writes through the new schema.
    use crate::services::database::{SchemaChangeClass, plan_schema, schema_plan_class};
    match plan_schema(database.pool()).await? {
        Some(plan) if schema_plan_class(&plan) == SchemaChangeClass::Additive => {
            crate::services::database::bootstrap_schema(database.pool()).await?;
            println!("Applied pending additive schema changes.");
        }
        Some(_)
            if matches!(
                command,
                MaintenanceCommand::RepairDuplicateTorrents { .. }
                    | MaintenanceCommand::RecoverAdmin { .. }
            ) =>
        {
            anyhow::bail!(
                "A non-additive schema plan is pending; review it with `librarian schema plan` \
                 and apply it before repairing"
            );
        }
        _ => {}
    }
    match command {
        MaintenanceCommand::BackupCreate => {
            let storage = std::sync::Arc::new(crate::services::ObjectStorageService::new(
                ObjectStorageServiceConfig {
                    backend: config.storage_backend.clone(),
                    local_path: PathBuf::from(&config.storage_path),
                },
            )?);
            let backup = crate::services::backup::BackupService::new(
                database.pool().clone(),
                storage,
                BackupServiceConfig {
                    repository_path: PathBuf::from(&config.backup_path),
                },
            );
            let summary = backup
                .create_full_backup()
                .await?
                .context("The backup repository returned no snapshot")?;
            backup.verify_snapshot(&summary.snapshot_id).await?;
            println!(
                "Verified full backup {} in {}.",
                summary.snapshot_id, config.backup_path
            );
        }
        MaintenanceCommand::RecoverAdmin { account } => {
            // The reset link is signed with the server's own key, so it works once the
            // server is started again.
            let auth_config = crate::services::auth::AuthConfig::from_env()?;
            let recovery = crate::services::auth::recover_administrator(
                database.pool(),
                &auth_config,
                &account,
            )
            .await?;
            println!(
                "'{}' is now an active administrator; two-factor sign-in is off and every \
                 session was signed out.",
                recovery.username
            );
            println!(
                "Start the server, then open this one-time link on it before {} to choose a new password:",
                crate::services::auth::format_rfc3339(recovery.expires_at)
            );
            println!("  {}", recovery.reset_path);
            println!("Do not share or store this link; it is not written to any log.");
        }
        MaintenanceCommand::RepairDuplicateTorrents { apply } => {
            let report = crate::repair::repair_duplicate_torrents(database.pool(), apply).await?;
            println!(
                "{} duplicated info hashes; {} rows {}; {} files preserved on the kept rows.",
                report.duplicate_hashes,
                report.removed_rows,
                if apply {
                    "merged and removed"
                } else {
                    "would be merged (dry run; pass --apply)"
                },
                report.preserved_files
            );
            for hash in report.skipped_hashes {
                println!("Skipped {hash}: rows belong to different users.");
            }
        }
    }
    Ok(())
}

async fn run_schema_command(config: &Config, command: SchemaCommand) -> anyhow::Result<()> {
    let database = DatabaseService::from_config(
        DatabaseServiceConfig {
            database_url: config.database_url.clone(),
            connect_timeout: Duration::from_secs(30),
        },
        None,
    )
    .await
    .context("Failed to connect for schema administration")?;

    match command {
        SchemaCommand::Plan => {
            if let Some(plan) =
                crate::services::database::plan_reviewed_schema(database.pool()).await?
            {
                println!("{}", crate::services::database::format_schema_plan(&plan));
                println!(
                    "\nNo changes were applied. Create and verify a full backup before using \
                     `librarian schema apply` for a non-additive plan."
                );
            } else {
                println!("Database schema is current; no migration plan is pending.");
            }
        }
        SchemaCommand::Apply {
            plan_hash,
            backup_snapshot_id,
        } => {
            let plan = crate::services::database::plan_reviewed_schema(database.pool())
                .await?
                .context("Database schema is current; no migration plan is pending")?;
            let source_schema_hash = plan
                .source_schema_hash
                .as_deref()
                .context("Schema plan does not contain a source schema hash")?;
            let verified_backup = crate::services::backup::verify_schema_migration_backup(
                PathBuf::from(&config.backup_path),
                &backup_snapshot_id,
                source_schema_hash,
            )
            .await?;
            let report = crate::services::database::apply_reviewed_schema_plan(
                database.pool(),
                &plan_hash,
                &verified_backup,
            )
            .await?
            .context("Database schema became current before the reviewed plan was applied")?;
            println!(
                "Applied schema migration {} using verified backup {} ({} statements).",
                report.version,
                verified_backup.snapshot_id(),
                report.statements_applied
            );
        }
    }

    database.pool().pool().close().await;
    Ok(())
}

async fn run_credential_command(config: &Config, command: CredentialCommand) -> anyhow::Result<()> {
    let database = DatabaseService::from_config(
        DatabaseServiceConfig {
            database_url: config.database_url.clone(),
            connect_timeout: Duration::from_secs(30),
        },
        None,
    )
    .await
    .context("Failed to connect for source credential administration")?;
    let source_config = SourcesServiceConfig::from_env()?;

    let (new_key_file, backup_snapshot_id) = match &command {
        CredentialCommand::Plan { new_key_file } => (new_key_file, None),
        CredentialCommand::Rotate {
            new_key_file,
            backup_snapshot_id,
        } => (new_key_file, Some(backup_snapshot_id)),
    };
    let new_key =
        crate::services::sources::service::read_key_file(PathBuf::from(new_key_file).as_path())?;
    let plan = crate::services::sources::service::plan_source_credential_rotation(
        database.pool(),
        source_config.credential_key(),
        &new_key,
    )
    .await?;

    println!(
        "Source credential rotation plan: {} credential rows ({} current envelopes, {} legacy \
         envelopes, {} plaintext rows).",
        plan.credential_rows, plan.current_envelopes, plan.legacy_envelopes, plan.plaintext_rows
    );

    if let Some(snapshot_id) = backup_snapshot_id {
        let verified_backup = crate::services::backup::verify_full_backup(
            PathBuf::from(&config.backup_path),
            snapshot_id,
        )
        .await?;
        let report = crate::services::sources::service::rotate_source_credentials(
            database.pool(),
            source_config.credential_key(),
            &new_key,
            &verified_backup,
        )
        .await?;
        println!(
            "Rotated {} source credential rows using verified backup {}. Legacy database key \
             removed: {}. Update the active external key configuration before normal startup.",
            report.rows_rotated,
            verified_backup.snapshot_id(),
            report.legacy_database_key_removed
        );
    } else {
        println!(
            "No changes were applied. Create and verify a full backup, then run `librarian \
             credentials rotate` with the same new key file."
        );
    }

    database.pool().pool().close().await;
    Ok(())
}

/// Wait for a shutdown signal: Ctrl+C on all platforms, plus SIGTERM on Unix
/// (the signal Docker/systemd/`kill` send by default) so `stop_all()` always runs
/// instead of the process being killed out from under it.
#[cfg(unix)]
async fn wait_for_shutdown_signal() -> anyhow::Result<()> {
    use tokio::signal::unix::{SignalKind, signal};

    let mut sigterm = signal(SignalKind::terminate())?;
    tokio::select! {
        result = tokio::signal::ctrl_c() => result?,
        _ = sigterm.recv() => {
            tracing::info!("Received SIGTERM, shutting down gracefully");
        }
        _ = crate::services::updates::restart_requested() => {
            tracing::info!("A self-upgrade is restarting the server; shutting down gracefully");
        }
    }
    Ok(())
}

#[cfg(not(unix))]
async fn wait_for_shutdown_signal() -> anyhow::Result<()> {
    tokio::select! {
        result = tokio::signal::ctrl_c() => result?,
        _ = crate::services::updates::restart_requested() => {
            tracing::info!("A self-upgrade is restarting the server; shutting down gracefully");
        }
    }
    Ok(())
}

fn install_rustls_crypto_provider() {
    if rustls::crypto::aws_lc_rs::default_provider()
        .install_default()
        .is_err()
    {
        tracing::debug!("Rustls crypto provider already configured");
    }
}

/// Raise the process soft file-descriptor limit to the hard limit (or at least 65536).
///
/// librqbit creates per-peer sockets, each needing ~4 kernel FDs:
///
/// - socket
/// - eventpoll
/// - eventfd
/// - timerfd
///
/// The default soft limit of 1024 on many Linux systems is easily exhausted by
/// a handful of active torrents. Raising it early avoids "unable to open
/// database file" (SQLITE_CANTOPEN) errors that appear once FDs run out.
fn raise_fd_limit() {
    #[cfg(unix)]
    {
        use libc::{RLIMIT_NOFILE, getrlimit, rlimit, setrlimit};

        unsafe {
            let mut rl = rlimit {
                rlim_cur: 0,
                rlim_max: 0,
            };
            if getrlimit(RLIMIT_NOFILE, &mut rl) != 0 {
                eprintln!("warning: getrlimit(RLIMIT_NOFILE) failed");
                return;
            }

            let desired: u64 = 65_536;
            let target = desired.min(rl.rlim_max).max(rl.rlim_cur);

            if target > rl.rlim_cur {
                let prev = rl.rlim_cur;
                rl.rlim_cur = target;
                if setrlimit(RLIMIT_NOFILE, &rl) != 0 {
                    eprintln!(
                        "warning: setrlimit(RLIMIT_NOFILE, {}) failed; current soft limit is {}",
                        target, prev
                    );
                } else {
                    eprintln!("Raised file descriptor soft limit: {} -> {}", prev, target);
                }
            }
        }
    }
}
