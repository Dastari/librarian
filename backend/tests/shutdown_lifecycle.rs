//! Regression tests for Dastari/librarian #128:
//! graceful shutdown under active library background jobs and long-lived connections,
//! bounded shutdown diagnostics, SQLite database integrity, and clean subsequent startup.
//!
//! Uses synthetic temp directories, temp SQLite files, and loopback ports only.

mod common;

use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Result;
use async_trait::async_trait;
use common::{GqlClient, TEST_JWT_SECRET, free_port, init_tracing};
use futures::{SinkExt, StreamExt};
use librarian::app_mode::RunMode;
use librarian::config::Config;
use librarian::services::{
    AuthConfig, DatabaseServiceConfig, GraphqlServiceConfig, HttpServerConfig,
    LibraryScanServiceConfig, LoggingServiceConfig, ObjectStorageServiceConfig, Service,
    ServiceStopOutcome, ServicesManager, ShutdownPolicy, backup_recovery::check_restored_file,
    sources::encryption::CredentialEncryption, sources::service::SourcesServiceConfig,
};
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;

struct BootedStack {
    services: Arc<ServicesManager>,
    port: u16,
    base_url: String,
    origin: String,
    db_path: PathBuf,
}

async fn boot_real_stack(root: &Path, credential_key: &str) -> BootedStack {
    for sub in [
        "data",
        "media",
        "downloads",
        "session",
        "storage",
        "backups",
        "cache",
    ] {
        std::fs::create_dir_all(root.join(sub)).expect("create synthetic workspace dir");
    }

    let port = free_port();
    let bind_ip = Ipv4Addr::LOCALHOST;
    let base_url = format!("http://{bind_ip}:{port}");
    let origin = base_url.clone();
    let db_path = root.join("data/librarian.db");
    let database_url = format!("sqlite://{}", db_path.display());

    let config = Arc::new(Config {
        host: Some(bind_ip.to_string()),
        port,
        database_url: database_url.clone(),
        jwt_secret: String::new(),
        tvdb_api_key: None,
        tmdb_api_key: None,
        media_path: root.join("media").to_string_lossy().into_owned(),
        downloads_path: root.join("downloads").to_string_lossy().into_owned(),
        cache_path: root.join("cache").to_string_lossy().into_owned(),
        ffmpeg_path: None,
        transcode_hw_accel: None,
        transcode_hw_device: None,
        session_path: root.join("session").to_string_lossy().into_owned(),
        storage_backend: "local".to_string(),
        storage_path: root.join("storage").to_string_lossy().into_owned(),
        backup_path: root.join("backups").to_string_lossy().into_owned(),
        torrent_enable_dht: false,
        torrent_listen_port: 0,
        torrent_max_concurrent: 2,
        cast_auto_discovery: false,
        cast_discovery_interval_secs: 3600,
        cast_discovery_timeout_ms: 100,
        cast_discovery_retention_days: 30,
        advertised_media_url: None,
        run_mode: RunMode::Server,
        tray_autostart: false,
        cors_origins: vec![origin.clone()],
        secure_cookies: false,
        trusted_proxies: Vec::new(),
        indexer_trusted_networks: Vec::new(),
    });

    let services = ServicesManager::builder()
        .add_service(DatabaseServiceConfig {
            database_url,
            connect_timeout: Duration::from_secs(10),
        })
        .add_service(ObjectStorageServiceConfig {
            backend: "local".to_string(),
            local_path: root.join("storage"),
        })
        .add_service(LoggingServiceConfig::default())
        .add_service(AuthConfig {
            jwt_secret: TEST_JWT_SECRET.to_string(),
            access_token_ttl_seconds: 15 * 60,
            refresh_token_ttl_seconds: 30 * 24 * 60 * 60,
        })
        .add_service(GraphqlServiceConfig { server_port: port })
        .add_service(SourcesServiceConfig::with_key(credential_key.to_string()))
        .add_service(LibraryScanServiceConfig::default())
        .add_service(HttpServerConfig { config })
        .add_api_routes("artwork", |_| librarian::api::artwork::router())
        .add_api_routes("health", |_| librarian::api::health::router())
        .add_api_routes("media", |_| librarian::api::media::router())
        .start()
        .await
        .expect("boot real service stack");

    BootedStack {
        services,
        port,
        base_url,
        origin,
        db_path,
    }
}

async fn connect_ws_subscription(
    port: u16,
    access_token: &str,
) -> tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>> {
    let mut request = format!("ws://127.0.0.1:{port}/graphql/ws")
        .into_client_request()
        .expect("build ws request");
    request.headers_mut().insert(
        "Sec-WebSocket-Protocol",
        HeaderValue::from_static("graphql-transport-ws"),
    );
    let (mut stream, _) = tokio_tungstenite::connect_async(request)
        .await
        .expect("connect graphql websocket");

    stream
        .send(tokio_tungstenite::tungstenite::Message::Text(
            json!({
                "type": "connection_init",
                "payload": { "Authorization": format!("Bearer {access_token}") }
            })
            .to_string()
            .into(),
        ))
        .await
        .expect("send connection_init");

    let ack = tokio::time::timeout(Duration::from_secs(5), stream.next())
        .await
        .expect("connection_ack timeout")
        .expect("ws open")
        .expect("ws frame");
    let ack_json: Value = serde_json::from_str(ack.to_text().expect("ack text")).expect("ack json");
    assert_eq!(
        ack_json["type"], "connection_ack",
        "unexpected ack: {ack_json}"
    );

    stream
        .send(tokio_tungstenite::tungstenite::Message::Text(
            json!({
                "id": "session-sub-1",
                "type": "subscribe",
                "payload": { "query": "subscription { sessionChanged { kind } }" }
            })
            .to_string()
            .into(),
        ))
        .await
        .expect("send subscribe");

    let ready = tokio::time::timeout(Duration::from_secs(5), stream.next())
        .await
        .expect("subscription ready timeout")
        .expect("ws open")
        .expect("ws frame");
    let ready_json: Value =
        serde_json::from_str(ready.to_text().expect("ready text")).expect("ready json");
    assert_eq!(
        ready_json["type"], "next",
        "expected initial ready event: {ready_json}"
    );
    assert_eq!(
        ready_json["payload"]["data"]["sessionChanged"]["kind"],
        "ready"
    );

    stream
}

async fn create_synthetic_library(client: &mut GqlClient, name: &str, path: &Path) -> String {
    let user_id = client
        .user_id
        .clone()
        .expect("client must register/login before creating a library");
    let data = client
        .query(
            r#"
            mutation CreateLibrary($input: CreateLibraryInput!) {
              createLibrary(input: $input) {
                success
                error
                library { id name path }
              }
            }
            "#,
            json!({
                "input": {
                    "userId": user_id,
                    "name": name,
                    "path": path.to_string_lossy(),
                    "libraryType": "movies",
                    "autoScan": false,
                    "autoOrganize": false,
                    "namingPattern": "",
                    "scanIntervalMinutes": 60,
                    "watchForChanges": false,
                    "scanning": false
                }
            }),
        )
        .await;
    assert_eq!(
        data["createLibrary"]["success"], true,
        "createLibrary failed: {data}"
    );
    data["createLibrary"]["library"]["id"]
        .as_str()
        .expect("library id")
        .to_string()
}

#[test]
fn graceful_shutdown_closes_active_websocket_and_preserves_database_restart() {
    common::run_app_test(|| async {
        init_tracing();
        let temp = tempfile::tempdir().expect("tempdir");
        let credential_key = CredentialEncryption::generate_key();
        let stack = boot_real_stack(temp.path(), &credential_key).await;

        let mut client = GqlClient::new(&stack.base_url, &stack.origin);
        client
            .register_admin("Shutdown Admin", "shutdown-admin@example.invalid")
            .await;
        let access_token = client
            .cookies
            .get(common::ACCESS_COOKIE)
            .expect("access cookie after registration")
            .clone();

        let library_dir = temp.path().join("media/movies-ws");
        std::fs::create_dir_all(&library_dir).expect("create synthetic movie dir");
        std::fs::write(
            library_dir.join("Synthetic Film (2024).mkv"),
            b"synthetic-mkv",
        )
        .expect("write synthetic media file");
        let library_id =
            create_synthetic_library(&mut client, "Synthetic Movies", &library_dir).await;

        // Hold open a real GraphQL WebSocket subscription (browser keep-alive connection).
        let mut ws = connect_ws_subscription(stack.port, &access_token).await;
        assert!(
            stack.services.active_long_lived_connections() >= 1,
            "active WebSocket should be tracked before shutdown"
        );

        let started = Instant::now();
        let report = stack
            .services
            .stop_all_with_policy(ShutdownPolicy::default())
            .await
            .expect("stop_all_with_policy succeeds");
        let elapsed = started.elapsed();

        assert!(
            elapsed < Duration::from_secs(5),
            "shutdown with active WebSocket took {elapsed:?} (should close promptly without hitting the 10s HTTP timeout or 90s systemd limit)"
        );
        assert!(
            report.all_stopped_cleanly(),
            "expected clean stop without timeouts or failures: {report:?}"
        );
        assert_eq!(
            report.services.first().map(|s| s.name.as_str()),
            Some("http"),
            "http should stop first so no new requests arrive while background services drain"
        );
        assert_eq!(
            report.services.last().map(|s| s.name.as_str()),
            Some("database"),
            "database should stop last after all dependent services finish"
        );
        assert_eq!(
            stack.services.active_long_lived_connections(),
            0,
            "all tracked long-lived connections should be released on shutdown"
        );

        // Confirm the client sees the WebSocket close promptly rather than hanging.
        let closed = tokio::time::timeout(Duration::from_secs(2), async {
            while let Some(frame) = ws.next().await {
                match frame {
                    Ok(tokio_tungstenite::tungstenite::Message::Close(_)) | Err(_) => break,
                    Ok(_) => continue,
                }
            }
        })
        .await;
        assert!(
            closed.is_ok(),
            "WebSocket client should observe close promptly on shutdown"
        );

        // Verify SQLite database integrity after graceful shutdown.
        let recovery = check_restored_file(&stack.db_path, None)
            .await
            .expect("SQLite database should be readable after shutdown");
        assert!(
            recovery.problems().is_empty(),
            "unexpected database recovery problems after graceful shutdown: {:?}",
            recovery.problems()
        );

        // Subsequent startup against the same SQLite database file must succeed cleanly.
        let restarted = boot_real_stack(temp.path(), &credential_key).await;
        let health = reqwest::get(format!("{}/api/healthz", restarted.base_url))
            .await
            .expect("healthz request on restarted stack");
        assert!(
            health.status().is_success(),
            "restarted /api/healthz failed"
        );
        let ready = reqwest::get(format!("{}/api/readyz", restarted.base_url))
            .await
            .expect("readyz request on restarted stack");
        assert!(ready.status().is_success(), "restarted /api/readyz failed");

        let mut restarted_client = GqlClient::new(&restarted.base_url, &restarted.origin);
        let login = restarted_client
            .login("shutdown-admin@example.invalid", common::DEFAULT_PASSWORD)
            .await;
        assert_eq!(
            login.data()["login"]["success"],
            true,
            "admin login after restart failed: {}",
            login.body
        );
        let libraries = restarted_client
            .query(
                r#"query { libraries { edges { node { id name scanning } } } }"#,
                json!({}),
            )
            .await;
        let edges = libraries["libraries"]["edges"]
            .as_array()
            .expect("libraries edges");
        assert!(
            edges.iter().any(|edge| edge["node"]["id"] == library_id),
            "library persisted before shutdown should still exist after restart: {libraries}"
        );

        let second_report = restarted
            .services
            .stop_all_with_policy(ShutdownPolicy::default())
            .await
            .expect("second shutdown succeeds");
        assert!(second_report.all_stopped_cleanly());
    });
}

#[test]
fn graceful_shutdown_cancels_active_library_scan_and_recovers_cleanly_on_restart() {
    common::run_app_test(|| async {
        init_tracing();
        let temp = tempfile::tempdir().expect("tempdir");
        let credential_key = CredentialEncryption::generate_key();
        let stack = boot_real_stack(temp.path(), &credential_key).await;

        let mut client = GqlClient::new(&stack.base_url, &stack.origin);
        client
            .register_admin("Scan Admin", "scan-admin@example.invalid")
            .await;

        let library_dir = temp.path().join("media/movies-scan");
        std::fs::create_dir_all(&library_dir).expect("create synthetic library dir");
        for idx in 1..=24 {
            let path = library_dir.join(format!("Synthetic Movie {idx:02} (2024).mkv"));
            std::fs::write(&path, format!("synthetic-video-payload-{idx}"))
                .expect("write dummy file");
        }
        let library_id =
            create_synthetic_library(&mut client, "Active Scan Library", &library_dir).await;

        let scanner = stack
            .services
            .get_library_scan()
            .await
            .expect("library scan service available");
        let queued = scanner
            .queue_scan(&library_id)
            .await
            .expect("queue synthetic library scan");
        assert!(queued.queued, "library scan should have been queued");

        // Let the scan worker pick up the job and begin walking/analyzing before initiating shutdown.
        tokio::time::sleep(Duration::from_millis(50)).await;

        let started = Instant::now();
        let report = stack
            .services
            .stop_all_with_policy(ShutdownPolicy::default())
            .await
            .expect("stop_all_with_policy succeeds during active scan");
        let elapsed = started.elapsed();

        assert!(
            elapsed < Duration::from_secs(8),
            "shutdown during active library scan took {elapsed:?} (must not hang in 120s analysis settlement or hit 90s systemd timeout)"
        );
        assert!(
            report.all_stopped_cleanly(),
            "expected clean stop during active scan: {report:?}"
        );

        let recovery = check_restored_file(&stack.db_path, None)
            .await
            .expect("SQLite database should remain intact after cancelling active scan");
        assert!(
            recovery.problems().is_empty(),
            "unexpected database problems after active scan shutdown: {:?}",
            recovery.problems()
        );

        // Boot again against the same database and confirm the library is healthy and settles
        // cleanly (not stuck permanently in scanning=true).
        let restarted = boot_real_stack(temp.path(), &credential_key).await;
        let mut restarted_client = GqlClient::new(&restarted.base_url, &restarted.origin);
        let login = restarted_client
            .login("scan-admin@example.invalid", common::DEFAULT_PASSWORD)
            .await;
        assert_eq!(login.data()["login"]["success"], true);

        let library_state = restarted_client
            .wait_until(
                Duration::from_secs(10),
                "library scanning flag to settle after restart",
                r#"query LibraryState($id: String!) {
                library(id: $id) { id name scanning }
                libraryScanRuns(where: { libraryId: { eq: $id } }) {
                    edges { node { id status errorCode } }
                }
            }"#,
                json!({ "id": library_id }),
                |data| data["library"]["scanning"] == false,
            )
            .await;
        assert_eq!(
            library_state["library"]["scanning"], false,
            "library must settle to scanning=false after graceful shutdown and restart: {library_state}"
        );

        let second_report = restarted
            .services
            .stop_all_with_policy(ShutdownPolicy::default())
            .await
            .expect("restarted stack shutdown succeeds");
        assert!(second_report.all_stopped_cleanly());
    });
}

struct StalledBackgroundService;

#[async_trait]
impl Service for StalledBackgroundService {
    fn name(&self) -> &str {
        "stalled_background_job"
    }

    fn dependencies(&self) -> Vec<String> {
        vec!["database".to_string()]
    }

    async fn start(&self) -> Result<()> {
        Ok(())
    }

    async fn stop(&self) -> Result<()> {
        std::future::pending::<()>().await;
        Ok(())
    }
}

#[test]
fn bounded_shutdown_reports_stalled_service_and_still_closes_database() {
    common::run_app_test(|| async {
        init_tracing();
        let temp = tempfile::tempdir().expect("tempdir");
        let db_path = temp.path().join("data/stalled.db");
        std::fs::create_dir_all(db_path.parent().unwrap()).expect("create data dir");
        let database_url = format!("sqlite://{}", db_path.display());

        let services = ServicesManager::builder()
            .add_service(DatabaseServiceConfig {
                database_url: database_url.clone(),
                connect_timeout: Duration::from_secs(10),
            })
            .add_service(Arc::new(StalledBackgroundService) as Arc<dyn Service>)
            .start()
            .await
            .expect("start services with stalled worker");

        let policy = ShutdownPolicy {
            total_budget: Duration::from_secs(2),
            per_service_timeout: Duration::from_millis(200),
            database_timeout: Duration::from_secs(1),
            supervisor_timeout: Duration::from_millis(200),
            slow_service_warn_after: Duration::from_millis(50),
        };

        let started = Instant::now();
        let report = services
            .stop_all_with_policy(policy)
            .await
            .expect("bounded shutdown completes");
        let elapsed = started.elapsed();

        assert!(
            elapsed < Duration::from_secs(1),
            "bounded shutdown with stalled service should finish within budget, took {elapsed:?}"
        );
        assert_eq!(
            report.timed_out_services(),
            vec!["stalled_background_job"],
            "diagnostics should identify the exact stalled service: {report:?}"
        );
        let db_entry = report
            .services
            .iter()
            .find(|entry| entry.name == "database")
            .expect("database entry present in shutdown report");
        assert_eq!(
            db_entry.outcome,
            ServiceStopOutcome::Stopped,
            "database must still close cleanly even after an earlier service timed out"
        );

        // Subsequent startup against the same database file must succeed.
        let restarted = ServicesManager::builder()
            .add_service(DatabaseServiceConfig {
                database_url,
                connect_timeout: Duration::from_secs(10),
            })
            .start()
            .await
            .expect("reopen database after bounded shutdown");
        let second_report = restarted
            .stop_all_with_policy(ShutdownPolicy::default())
            .await
            .expect("second stop succeeds");
        assert!(second_report.all_stopped_cleanly());
    });
}
