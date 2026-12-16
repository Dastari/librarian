//! Real typed user/session records and generated mutations; receiver status is
//! an explicit fake only at the transport boundary. No network receiver needed.
use super::*;
use crate::db::Database;
use crate::graphql::entities::*;
use crate::services::auth::{AuthConfig, RegisterInput};
use crate::services::cast::{CastService, CastServiceConfig};
use crate::services::graphql::GraphqlServiceConfig;
use crate::services::{DatabaseServiceConfig, ServicesManager};
use async_graphql::{EmptySubscription, MergedObject, Schema};
use graphql_orm::graphql::auth::AuthSubject;
use serde_json::{Value, json};
use std::sync::atomic::{AtomicUsize, Ordering};

struct TestQuery;
#[Object]
impl TestQuery {
    async fn ping(&self) -> bool {
        true
    }
}
#[derive(Default, MergedObject)]
struct TestMutations(
    LibraryMutations,
    MediaFileMutations,
    CastDeviceMutations,
    CastSessionMutations,
    CastMutations,
    SubtitleMutations,
    CastSettingMutations,
);
type TestSchema = Schema<TestQuery, TestMutations, EmptySubscription>;

struct Fixture {
    _temp: tempfile::TempDir,
    services: Arc<ServicesManager>,
    db: Database,
    schema: TestSchema,
    authority: SessionAuthority,
    refresh_token: String,
    claims: CastGrantClaims,
    library_id: String,
}
impl Fixture {
    async fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let services = ServicesManager::builder()
            .add_service(DatabaseServiceConfig {
                database_url: format!("sqlite://{}", temp.path().join("cast.db").display()),
                connect_timeout: std::time::Duration::from_secs(5),
            })
            .add_service(AuthConfig::for_tests())
            .add_service(GraphqlServiceConfig { server_port: 0 })
            .add_service(CastServiceConfig {
                auto_discovery: false,
                ..Default::default()
            })
            .start()
            .await
            .unwrap();
        let auth = services.get_auth().await.unwrap();
        let login = auth
            .register(RegisterInput {
                email: "cast-owner@example.test".into(),
                name: "Cast Owner".into(),
                password: "cast-fixture-password-only".into(),
                invite_token: None,
            })
            .await
            .unwrap();
        let authority = SessionAuthority(
            auth.authenticate_access_token(&login.tokens.access_token)
                .await
                .unwrap(),
        );
        let db = services.get_database().await.unwrap().pool().clone();
        let schema = Schema::build(TestQuery, TestMutations::default(), EmptySubscription)
            .extension(graphql_orm::graphql::input_validation::GeneratedInputValidation)
            .data(db.clone())
            .data(services.clone())
            .finish();
        // Fixture creation goes through generated mutations with explicit trusted
        // setup authority. Actual grant admission uses the real registered user
        // and persisted issuing RefreshToken; no missing-authority bypass exists.
        let library_id = create(&schema, "Library", json!({
            "userId": authority.0.user_id, "name":"Cast films", "path":"/cast-fixture",
            "libraryType":"movies", "autoScan":false,"autoOrganize":false,
            "namingPattern":"", "scanIntervalMinutes":60,"watchForChanges":false,"scanning":false
        })).await;
        let file_id = create(
            &schema,
            "MediaFile",
            json!({
                "libraryId":library_id,"path":"/cast-fixture/movie.mp4","size":1000,
                "duration":10800,"container":"mp4","videoCodec":"h264","audioCodec":"aac",
                "isHdr":false,"addedAt":chrono::Utc::now().to_rfc3339()
            }),
        )
        .await;
        let device_id = create(
            &schema,
            "CastDevice",
            json!({
                "name":"Test receiver", "address":"192.168.1.50","port":8009,
                "deviceType":"CHROMECAST", "isFavorite":false,"isManual":true,
                "enabled":true,"playbackSupported":true
            }),
        )
        .await;
        let expires_at =
            CastGrantClaims::expiry_for_duration(chrono::Utc::now().timestamp(), Some(10800));
        let session_id = create(&schema, "CastSession", json!({
            "userId":authority.0.user_id, "mediaFileId":file_id,"deviceId":device_id,
            "streamUrl":format!("/api/media/{file_id}/stream"),"receiverAddress":"192.168.1.50",
            "grantExpiresAt":chrono::DateTime::from_timestamp(expires_at, 0).unwrap().to_rfc3339(),
            "receiverTransportId":"transport-1","receiverSessionId":"receiver-session-1","mediaSessionId":7,
            "playerState":"PLAYING","currentPosition":0.0,"duration":10800.0,
            "volume":0.5,"isMuted":false,"startedAt":chrono::Utc::now().to_rfc3339()
        })).await;
        let claims = CastGrantClaims::new(
            session_id,
            file_id,
            authority.0.user_id.clone(),
            "192.168.1.50".into(),
            expires_at,
            authority.0.session_id.to_string(),
            authority.0.roles.clone(),
            device_id,
            8009,
        );
        assert!(
            validate_cast_grant_authority(&services, &claims)
                .await
                .is_ok()
        );
        services.get_cast().await.unwrap().manage_session(
            claims.clone(),
            "transport-1".into(),
            "receiver-session-1".into(),
            7,
        );
        Self {
            _temp: temp,
            services,
            db,
            schema,
            authority,
            refresh_token: login.tokens.refresh_token,
            claims,
            library_id,
        }
    }
    async fn command(&self, field: &str, args: &str) -> async_graphql::Response {
        self.schema
            .execute(
                Request::new(format!(
                    "mutation {{ {field}(sessionId:\"{}\"{args}) {{ success error }} }}",
                    self.claims.session_id,
                ))
                .data(AuthUser::from(self.authority.0.clone()))
                .data(self.authority.clone())
                .data(self.authority.subject()),
            )
            .await
    }

    async fn record_controls(&self) -> (Arc<CastService>, Arc<AtomicUsize>) {
        let cast = self.services.get_cast().await.unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let recorded = Arc::clone(&calls);
        cast.set_test_control_transport(Arc::new(move |address, port, _action| {
            assert_eq!(address, "192.168.1.50");
            assert_eq!(port, 8009);
            recorded.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }));
        (cast, calls)
    }

    async fn assert_all_controls_denied(&self) {
        for (field, args) in [
            ("castPlay", ""),
            ("castPause", ""),
            ("castSeek", ",position:3600"),
            ("castSetVolume", ",volume:0.75"),
            ("castSetMuted", ",muted:true"),
            ("castStop", ""),
        ] {
            let response = self.command(field, args).await;
            assert!(
                !response.errors.is_empty(),
                "{field} was admitted: {response:?}"
            );
        }
    }
    async fn checkpoint(&self, state: &str, position: f64, finished: bool) -> anyhow::Result<bool> {
        checkpoint_cast_status(
            &self.services,
            &self.claims,
            fake_status(state, position, finished),
            "transport-1",
            7,
        )
        .await
    }
    async fn progress(&self) -> Vec<PlaybackProgress> {
        PlaybackProgress::query(self.db.pool())
            .filter(PlaybackProgressWhereInput {
                media_file_id: Some(cast_eq(&self.claims.media_file_id)),
                ..Default::default()
            })
            .fetch_all()
            .await
            .unwrap()
    }
}
async fn create(schema: &TestSchema, entity: &str, input: Value) -> String {
    let field = format!("create{entity}");
    let node = format!("{}{}", entity[..1].to_ascii_lowercase(), &entity[1..]);
    let response = schema.execute(Request::new(format!(
        "mutation($input:Create{entity}Input!) {{ {field}(input:$input) {{ success error {node} {{ id }} }} }}"
    )).variables(Variables::from_json(json!({"input":input})))
        .data(AuthSubject::from_parts("system",vec!["admin".into()],vec![],None))
        .data(AuthUser::system_admin())).await;
    assert!(response.errors.is_empty(), "{response:?}");
    let data = response.data.into_json().unwrap();
    assert_eq!(data[&field]["success"], true, "{data}");
    data[&field][&node]["id"].as_str().unwrap().into()
}
fn fake_status(
    state: &str,
    position: f64,
    finished: bool,
) -> crate::services::cast::CastRemoteStatus {
    crate::services::cast::CastRemoteStatus {
        player_state: state.into(),
        finished,
        current_position: position,
        duration: Some(10800.0),
        volume: 0.5,
        is_muted: false,
    }
}

#[tokio::test]
async fn cast_mint_requires_the_actual_authenticated_session_authority() {
    let f = Fixture::new().await;
    let response = f.schema.execute(Request::new(format!(
        "mutation {{ castMedia(input:{{deviceId:\"{}\",mediaFileId:\"{}\"}}) {{ success error }} }}",
        f.claims.receiver_device_id, f.claims.media_file_id
    )).data(AuthUser::from(f.authority.0.clone()))).await;
    assert!(!response.errors.is_empty());
    assert!(
        response.errors[0].message.contains("SessionAuthority"),
        "{response:?}"
    );
    f.services.stop_all().await.unwrap();
}

#[tokio::test]
async fn cast_explains_an_unreachable_receiver_before_creating_a_session() {
    let f = Fixture::new().await;
    let cast = f.services.get_cast().await.unwrap();
    let routed = Arc::new(AtomicUsize::new(0));
    let seen = Arc::clone(&routed);
    // No interface reaches the receiver; the real routing table is never read.
    cast.set_test_route(Arc::new(move |receiver| {
        assert_eq!(
            receiver,
            "192.168.1.50".parse::<std::net::IpAddr>().unwrap()
        );
        seen.fetch_add(1, Ordering::SeqCst);
        Err(std::io::Error::new(
            std::io::ErrorKind::NetworkUnreachable,
            "synthetic: no route",
        ))
    }));
    let sessions_before = CastSession::query(f.db.pool())
        .fetch_all()
        .await
        .unwrap()
        .len();
    let response = f
        .schema
        .execute(
            Request::new(format!(
                "mutation {{ castMedia(input:{{deviceId:\"{}\",mediaFileId:\"{}\"}}) {{ success error }} }}",
                f.claims.receiver_device_id, f.claims.media_file_id
            ))
            .data(AuthUser::from(f.authority.0.clone()))
            .data(f.authority.clone())
            .data(f.authority.subject()),
        )
        .await;
    assert!(response.errors.is_empty(), "{response:?}");
    let data = response.data.into_json().unwrap();
    assert_eq!(data["castMedia"]["success"], false, "{data}");
    let error = data["castMedia"]["error"].as_str().unwrap();
    assert!(error.contains("no network route"), "{error}");
    assert!(error.contains("LIBRARIAN_ADVERTISED_MEDIA_URL"), "{error}");
    assert!(!error.contains("192.168"), "{error}");
    assert_eq!(routed.load(Ordering::SeqCst), 1);
    assert_eq!(
        CastSession::query(f.db.pool())
            .fetch_all()
            .await
            .unwrap()
            .len(),
        sessions_before,
        "no session or grant is created for an unreachable receiver"
    );
    f.services.stop_all().await.unwrap();
}

#[tokio::test]
async fn rotation_preserves_cast_but_logout_revokes_the_real_session_family() {
    let f = Fixture::new().await;
    let auth = f.services.get_auth().await.unwrap();
    auth.refresh_token(&f.refresh_token).await.unwrap();
    assert!(
        validate_cast_grant_authority(&f.services, &f.claims)
            .await
            .is_ok()
    );
    f.checkpoint("PLAYING", 1800.0, false).await.unwrap();
    auth.logout(&f.refresh_token).await.unwrap();
    assert!(
        validate_cast_grant_authority(&f.services, &f.claims)
            .await
            .is_err()
    );
    assert!(f.checkpoint("PLAYING", 1900.0, false).await.is_err());
    assert_eq!(f.progress().await[0].current_position, 1800.0);
    retire_cast_monitor_with_binding(&f.services, &f.claims, None).await;
    assert_eq!(
        CastSession::get(f.db.pool(), &f.claims.session_id)
            .await
            .unwrap()
            .unwrap()
            .player_state,
        "DISCONNECTED"
    );
    f.services.stop_all().await.unwrap();
}

#[tokio::test]
async fn account_disable_prevents_both_receiver_access_and_checkpoint_writes() {
    let f = Fixture::new().await;
    User::update_by_id(
        &f.db,
        &f.claims.user_id,
        UpdateUserInput {
            is_active: Some(false),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert!(
        validate_cast_grant_authority(&f.services, &f.claims)
            .await
            .is_err()
    );
    assert!(f.checkpoint("PLAYING", 100.0, false).await.is_err());
    assert!(f.progress().await.is_empty());
    f.services.stop_all().await.unwrap();
}

#[tokio::test]
async fn owner_role_and_persisted_issuing_claims_are_rechecked() {
    let f = Fixture::new().await;
    let mut invalid = f.claims.clone();
    invalid.issuer_roles = vec!["unknown".into()];
    assert!(
        validate_cast_grant_authority(&f.services, &invalid)
            .await
            .is_err()
    );
    invalid.issuer_session_id = uuid::Uuid::new_v4().to_string();
    invalid.issuer_roles = f.claims.issuer_roles.clone();
    assert!(
        validate_cast_grant_authority(&f.services, &invalid)
            .await
            .is_err()
    );
    let token = RefreshToken::query(f.db.pool())
        .filter(RefreshTokenWhereInput {
            session_id: Some(cast_eq(&f.claims.issuer_session_id)),
            ..Default::default()
        })
        .fetch_all()
        .await
        .unwrap()
        .remove(0);
    RefreshToken::update_by_id(
        &f.db,
        &token.id,
        UpdateRefreshTokenInput {
            roles: Some(Some("[]".into())),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert!(
        validate_cast_grant_authority(&f.services, &f.claims)
            .await
            .is_err()
    );
    f.services.stop_all().await.unwrap();
}

#[tokio::test]
async fn library_reassignment_cannot_write_foreign_progress_even_after_a_status_poll() {
    let f = Fixture::new().await;
    f.checkpoint("PLAYING", 125.0, false).await.unwrap();
    let other = User::insert(
        &f.db,
        CreateUserInput {
            username: "other-cast-owner".into(),
            email: None,
            password_hash: "fixture-no-login".into(),
            role: "member".into(),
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
    // Status has already been fetched; ownership changes before checkpoint commit.
    let pending_status = fake_status("PLAYING", 150.0, false);
    Library::update_by_id(
        &f.db,
        &f.library_id,
        UpdateLibraryInput {
            user_id: Some(other.id.clone()),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert!(
        validate_cast_grant_authority(&f.services, &f.claims)
            .await
            .is_err()
    );
    assert!(
        checkpoint_cast_status(&f.services, &f.claims, pending_status, "transport-1", 7)
            .await
            .is_err()
    );
    let rows = f.progress().await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].user_id, f.claims.user_id);
    assert_eq!(rows[0].current_position, 125.0);
    assert_ne!(rows[0].user_id, other.id);
    f.services.stop_all().await.unwrap();
}

#[tokio::test]
async fn receiver_and_session_rebinding_fail_closed() {
    let f = Fixture::new().await;
    let mut claims = f.claims.clone();
    claims.receiver_port = 8010;
    assert!(
        validate_cast_grant_authority(&f.services, &claims)
            .await
            .is_err()
    );
    claims = f.claims.clone();
    claims.receiver_device_id = uuid::Uuid::new_v4().to_string();
    assert!(
        validate_cast_grant_authority(&f.services, &claims)
            .await
            .is_err()
    );
    CastDevice::update_by_id(
        &f.db,
        &f.claims.receiver_device_id,
        crate::graphql::entities::UpdateCastDeviceInput {
            enabled: Some(Some(false)),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert!(
        validate_cast_grant_authority(&f.services, &f.claims)
            .await
            .is_err()
    );
    assert!(f.checkpoint("PLAYING", 100.0, false).await.is_err());
    assert!(f.progress().await.is_empty());
    f.services.stop_all().await.unwrap();
}

#[tokio::test]
async fn remote_checkpoints_update_the_canonical_owner_file_row_and_cancellation_preserves_resume()
{
    let f = Fixture::new().await;
    assert!(!f.checkpoint("PLAYING", 2400.0, false).await.unwrap());
    assert!(!f.checkpoint("PAUSED", 2600.0, false).await.unwrap());
    let rows = f.progress().await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].user_id, f.claims.user_id);
    assert_eq!(rows[0].current_position, 2600.0);
    assert!(!rows[0].is_watched);
    // CANCELLED/INTERRUPTED/ERROR are IDLE without FINISHED. Zero currentTime
    // must not erase the last good position or mark the title watched.
    assert!(f.checkpoint("IDLE", 0.0, false).await.unwrap());
    let progress = f.progress().await.remove(0);
    assert_eq!(progress.current_position, 2600.0);
    assert!(!progress.is_watched);
    assert!(progress.watched_at.is_none());
    assert!(
        validate_cast_grant_authority(&f.services, &f.claims)
            .await
            .is_err()
    );
    f.services.stop_all().await.unwrap();
}

#[tokio::test]
async fn explicit_receiver_finished_marks_canonical_completion_and_ends_access() {
    let f = Fixture::new().await;
    f.checkpoint("PLAYING", 10790.0, false).await.unwrap();
    assert!(f.checkpoint("IDLE", 0.0, true).await.unwrap());
    let progress = f.progress().await.remove(0);
    assert!(progress.is_watched);
    assert!(progress.watched_at.is_some());
    assert_eq!(progress.current_position, 10800.0);
    assert_eq!(progress.progress_percent, 100.0);
    assert!(
        validate_cast_grant_authority(&f.services, &f.claims)
            .await
            .is_err()
    );
    f.services.stop_all().await.unwrap();
}

#[tokio::test]
async fn stale_receiver_status_and_non_finite_values_cannot_corrupt_progress() {
    let f = Fixture::new().await;
    assert!(f.checkpoint("PLAYING", f64::NAN, false).await.is_err());
    assert!(
        checkpoint_cast_status(
            &f.services,
            &f.claims,
            fake_status("PLAYING", 10.0, false),
            "old-transport",
            7
        )
        .await
        .is_err()
    );
    assert!(f.progress().await.is_empty());
    f.services.stop_all().await.unwrap();
}

#[tokio::test]
async fn current_account_demotion_and_refresh_expiry_revoke_cast() {
    let f = Fixture::new().await;
    User::update_by_id(
        &f.db,
        &f.claims.user_id,
        UpdateUserInput {
            role: Some("member".into()),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert!(
        validate_cast_grant_authority(&f.services, &f.claims)
            .await
            .is_err()
    );
    assert!(f.checkpoint("PLAYING", 100.0, false).await.is_err());
    assert!(f.progress().await.is_empty());
    f.services.stop_all().await.unwrap();

    let f = Fixture::new().await;
    let token = RefreshToken::query(f.db.pool())
        .filter(RefreshTokenWhereInput {
            session_id: Some(cast_eq(&f.claims.issuer_session_id)),
            ..Default::default()
        })
        .fetch_all()
        .await
        .unwrap()
        .remove(0);
    RefreshToken::update_by_id(
        &f.db,
        &token.id,
        UpdateRefreshTokenInput {
            expires_at: Some((chrono::Utc::now() - chrono::Duration::seconds(1)).to_rfc3339()),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert!(
        validate_cast_grant_authority(&f.services, &f.claims)
            .await
            .is_err()
    );
    f.services.stop_all().await.unwrap();
}

#[tokio::test]
async fn controls_deny_disabled_receivers_before_transport() {
    let f = Fixture::new().await;
    let (_, calls) = f.record_controls().await;
    CastDevice::update_by_id(
        &f.db,
        &f.claims.receiver_device_id,
        crate::graphql::entities::UpdateCastDeviceInput {
            enabled: Some(Some(false)),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    f.assert_all_controls_denied().await;
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    assert!(f.progress().await.is_empty());
    f.services.stop_all().await.unwrap();
}

#[tokio::test]
async fn controls_deny_ended_sessions_with_retained_receiver_ids_before_transport() {
    let f = Fixture::new().await;
    let (_, calls) = f.record_controls().await;
    CastSession::update_by_id(
        &f.db,
        &f.claims.session_id,
        UpdateCastSessionInput {
            ended_at: Some(Some(chrono::Utc::now().to_rfc3339())),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    f.assert_all_controls_denied().await;
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    f.services.stop_all().await.unwrap();
}

#[tokio::test]
async fn controls_deny_changed_receiver_address_or_port_before_transport() {
    let f = Fixture::new().await;
    let (_, calls) = f.record_controls().await;
    CastDevice::update_by_id(
        &f.db,
        &f.claims.receiver_device_id,
        crate::graphql::entities::UpdateCastDeviceInput {
            address: Some("192.168.1.51".into()),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    f.assert_all_controls_denied().await;
    CastDevice::update_by_id(
        &f.db,
        &f.claims.receiver_device_id,
        crate::graphql::entities::UpdateCastDeviceInput {
            address: Some(f.claims.receiver_address.clone()),
            port: Some(8010),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    f.assert_all_controls_denied().await;
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    f.services.stop_all().await.unwrap();
}

#[tokio::test]
async fn controls_deny_expired_grants_and_rebound_receiver_sessions_before_transport() {
    let f = Fixture::new().await;
    let (_, calls) = f.record_controls().await;
    CastSession::update_by_id(
        &f.db,
        &f.claims.session_id,
        UpdateCastSessionInput {
            grant_expires_at: Some(Some(
                (chrono::Utc::now() - chrono::Duration::seconds(1)).to_rfc3339(),
            )),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    f.assert_all_controls_denied().await;
    CastSession::update_by_id(
        &f.db,
        &f.claims.session_id,
        UpdateCastSessionInput {
            grant_expires_at: Some(Some(
                chrono::DateTime::from_timestamp(f.claims.expires_at, 0)
                    .unwrap()
                    .to_rfc3339(),
            )),
            receiver_session_id: Some(Some("replacement-receiver-session".into())),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    f.assert_all_controls_denied().await;
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    f.services.stop_all().await.unwrap();
}

#[tokio::test]
async fn controls_revalidate_the_actual_caller_session_before_transport() {
    let f = Fixture::new().await;
    let (_, calls) = f.record_controls().await;
    f.services
        .get_auth()
        .await
        .unwrap()
        .logout(&f.refresh_token)
        .await
        .unwrap();
    f.assert_all_controls_denied().await;
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    f.services.stop_all().await.unwrap();
}

#[tokio::test]
async fn historical_controls_and_monitor_cleanup_cannot_touch_replacement_playback() {
    let f = Fixture::new().await;
    let (cast, calls) = f.record_controls().await;
    let replacement_id = create(&f.schema, "CastSession", json!({
        "userId":f.claims.user_id, "mediaFileId":f.claims.media_file_id,
        "deviceId":f.claims.receiver_device_id,
        "streamUrl":format!("/api/media/{}/stream", f.claims.media_file_id),
        "receiverAddress":f.claims.receiver_address,
        "grantExpiresAt":chrono::DateTime::from_timestamp(f.claims.expires_at, 0).unwrap().to_rfc3339(),
        "receiverTransportId":"transport-2","receiverSessionId":"receiver-session-2","mediaSessionId":8,
        "playerState":"PLAYING","currentPosition":40.0,"duration":10800.0,
        "volume":0.5,"isMuted":false,"startedAt":chrono::Utc::now().to_rfc3339()
    })).await;
    // Exercise the same receiver handoff used by castMedia. Leave the old row
    // active deliberately: its historical IDs cannot authorize any hardware.
    let operation = cast
        .lock_session_operations(&f.claims.receiver_address, f.claims.receiver_port)
        .await
        .unwrap();
    let released = cast.release_receiver(
        &f.claims.receiver_device_id,
        &f.claims.receiver_address,
        f.claims.receiver_port,
    );
    assert_eq!(released, vec![f.claims.clone()]);
    let mut replacement = f.claims.clone();
    replacement.session_id = replacement_id.clone();
    cast.manage_session(
        replacement,
        "transport-2".into(),
        "receiver-session-2".into(),
        8,
    );
    drop(operation);
    f.assert_all_controls_denied().await;
    tokio::time::timeout(
        std::time::Duration::from_secs(2),
        monitor_cast_session(
            Arc::clone(&f.services),
            Arc::clone(&cast),
            f.claims.session_id.clone(),
            f.claims.receiver_address.clone(),
            f.claims.receiver_port,
            "transport-1".into(),
            7,
            f.claims.clone(),
        ),
    )
    .await
    .expect("historical monitor must retire before touching transport");
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    let active = CastSession::get(f.db.pool(), &replacement_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(active.player_state, "PLAYING");
    assert!(active.ended_at.is_none());
    let result = control_cast_session(
        &f.services,
        &AuthUser::from(f.authority.0.clone()),
        &f.authority,
        &replacement_id,
        SessionCommand::SetVolume(0.75),
    )
    .await
    .unwrap();
    assert!(result.success);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    f.services.stop_all().await.unwrap();
}

#[tokio::test]
async fn confirmed_seek_then_stop_persists_progress_without_waiting_for_monitor() {
    let f = Fixture::new().await;
    let (_, calls) = f.record_controls().await;
    f.checkpoint("PLAYING", 100.0, false).await.unwrap();
    let seek = f.command("castSeek", ",position:3600").await;
    assert!(seek.errors.is_empty(), "{seek:?}");
    assert_eq!(f.progress().await[0].current_position, 3600.0);
    let stop = f.command("castStop", "").await;
    assert!(stop.errors.is_empty(), "{stop:?}");
    let progress = f.progress().await.remove(0);
    assert_eq!(progress.current_position, 3600.0);
    assert!(!progress.is_watched);
    let session = CastSession::get(f.db.pool(), &f.claims.session_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(session.current_position, 3600.0);
    assert_eq!(session.last_position, Some(3600.0));
    assert!(session.ended_at.is_some());
    assert!(f.checkpoint("PLAYING", 101.0, false).await.is_err());
    assert_eq!(f.progress().await[0].current_position, 3600.0);
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    f.services.stop_all().await.unwrap();
}

#[tokio::test]
async fn older_poll_cannot_overwrite_a_confirmed_seek_even_before_stop() {
    let f = Fixture::new().await;
    let (_, calls) = f.record_controls().await;
    f.checkpoint("PLAYING", 100.0, false).await.unwrap();
    let observed = validate_cast_grant_authority(&f.services, &f.claims)
        .await
        .unwrap();
    let older_status = fake_status("PLAYING", 101.0, false);
    let seek = f.command("castSeek", ",position:3600").await;
    assert!(seek.errors.is_empty(), "{seek:?}");
    assert!(
        checkpoint_cast_status_for_caller(
            &f.services,
            &f.claims,
            older_status,
            "transport-1",
            7,
            None,
            Some(&observed)
        )
        .await
        .is_err()
    );
    assert_eq!(f.progress().await[0].current_position, 3600.0);
    let session = CastSession::get(f.db.pool(), &f.claims.session_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(session.current_position, 3600.0);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    f.services.stop_all().await.unwrap();
}

#[tokio::test]
async fn control_admission_waits_for_the_monitor_or_launch_operation_to_finish() {
    let f = Fixture::new().await;
    let (cast, calls) = f.record_controls().await;
    let operation = cast
        .lock_session_operations(&f.claims.receiver_address, f.claims.receiver_port)
        .await
        .unwrap();
    let mut seek = Box::pin(f.command("castSeek", ",position:3600"));
    assert!(futures::poll!(seek.as_mut()).is_pending());
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    // A monitor checkpoint must finish before the pending command is admitted.
    f.checkpoint("PLAYING", 100.0, false).await.unwrap();
    drop(operation);
    let result = seek.await;
    assert!(result.errors.is_empty(), "{result:?}");
    assert_eq!(f.progress().await[0].current_position, 3600.0);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    f.services.stop_all().await.unwrap();
}

#[tokio::test]
async fn rejected_transport_seek_leaves_both_session_and_canonical_checkpoint_unchanged() {
    let f = Fixture::new().await;
    f.checkpoint("PLAYING", 100.0, false).await.unwrap();
    f.services
        .get_cast()
        .await
        .unwrap()
        .set_test_control_transport(Arc::new(|_, _, _| {
            anyhow::bail!("fake receiver rejected command")
        }));
    assert!(
        !f.command("castSeek", ",position:3600")
            .await
            .errors
            .is_empty()
    );
    assert_eq!(f.progress().await[0].current_position, 100.0);
    let session = CastSession::get(f.db.pool(), &f.claims.session_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(session.current_position, 100.0);
    f.services.stop_all().await.unwrap();
}

// ---------------------------------------------------------------------------
// Generated CRUD is the only write surface for Cast rows. These run through the
// real generated schema (`GraphqlService::schema`), not a hand-assembled root.
// ---------------------------------------------------------------------------

mod generated_writes {
    use super::*;
    use crate::services::cast::DiscoveredCastDevice;
    use crate::services::manager::Service;
    use std::sync::Mutex;

    struct Real {
        _temp: tempfile::TempDir,
        services: Arc<ServicesManager>,
        schema: crate::services::graphql::schema::LibrarianSchema,
    }

    impl Real {
        async fn new() -> Self {
            let temp = tempfile::tempdir().unwrap();
            let services = ServicesManager::builder()
                .add_service(DatabaseServiceConfig {
                    database_url: format!("sqlite://{}", temp.path().join("cast.db").display()),
                    connect_timeout: std::time::Duration::from_secs(5),
                })
                .add_service(AuthConfig::for_tests())
                .add_service(GraphqlServiceConfig { server_port: 0 })
                .add_service(CastServiceConfig {
                    auto_discovery: false,
                    ..Default::default()
                })
                .start()
                .await
                .unwrap();
            let schema = services
                .get_graphql()
                .await
                .unwrap()
                .schema()
                .await
                .unwrap();
            Self {
                _temp: temp,
                services,
                schema,
            }
        }

        async fn run(&self, query: &str, variables: Value) -> async_graphql::Response {
            self.schema
                .execute(
                    Request::new(query)
                        .variables(Variables::from_json(variables))
                        .data(AuthSubject::from_parts(
                            "system",
                            vec!["admin".into()],
                            vec![],
                            None,
                        ))
                        .data(AuthUser::system_admin()),
                )
                .await
        }

        /// The mutation's payload, or the error that refused it.
        async fn mutate(
            &self,
            field: &str,
            selection: &str,
            variables: Value,
        ) -> Result<Value, String> {
            let (decl, args) = match field {
                f if f.starts_with("create") => (
                    format!("$input: {}Input!", capitalize(f)),
                    "input: $input".to_string(),
                ),
                f => (
                    format!("$id: String!, $input: {}Input!", capitalize(f)),
                    "id: $id, input: $input".to_string(),
                ),
            };
            let response = self
                .run(
                    &format!(
                        "mutation({decl}) {{ {field}({args}) {{ success error {selection} }} }}"
                    ),
                    variables,
                )
                .await;
            if let Some(error) = response.errors.first() {
                return Err(error.message.clone());
            }
            let data = response.data.into_json().unwrap();
            let payload = data[field].clone();
            if payload["success"] == true {
                Ok(payload)
            } else {
                Err(payload["error"].as_str().unwrap_or("no error").to_string())
            }
        }

        async fn devices(&self) -> Vec<Value> {
            let response = self
                .run(
                    "{ castDevices { edges { node { id name address port deviceType isFavorite lastSeenAt manufacturer receiverId nameIsCustom discoveryDetails } } } }",
                    json!({}),
                )
                .await;
            assert!(response.errors.is_empty(), "{response:?}");
            response.data.into_json().unwrap()["castDevices"]["edges"]
                .as_array()
                .unwrap()
                .iter()
                .map(|edge| edge["node"].clone())
                .collect()
        }

        async fn setting(&self) -> Value {
            let response = self
                .run(
                    "{ castSettings { edges { node { id autoDiscoveryEnabled discoveryIntervalSeconds defaultVolume transcodeIncompatible preferredQuality } } } }",
                    json!({}),
                )
                .await;
            assert!(response.errors.is_empty(), "{response:?}");
            response.data.into_json().unwrap()["castSettings"]["edges"][0]["node"].clone()
        }
    }

    fn capitalize(field: &str) -> String {
        format!("{}{}", field[..1].to_ascii_uppercase(), &field[1..])
    }

    fn device(address: &str) -> Value {
        json!({
            "name": "Den", "address": address, "port": 8009, "deviceType": "CHROMECAST",
            "isFavorite": false, "isManual": true, "enabled": true, "playbackSupported": true
        })
    }

    const DEVICE: &str = "castDevice { id name address port deviceType }";
    const SETTING: &str =
        "castSetting { id discoveryIntervalSeconds defaultVolume preferredQuality }";

    fn with(mut base: Value, key: &str, value: Value) -> Value {
        base[key] = value;
        base
    }

    #[tokio::test]
    async fn create_refuses_bad_targets_ports_and_types_and_defaults_the_name() {
        let r = Real::new().await;
        for (what, input) in [
            ("public address", device("8.8.8.8")),
            ("loopback", device("127.0.0.1")),
            ("hostname", device("receiver.local")),
            ("port zero", with(device("192.168.1.60"), "port", json!(0))),
            (
                "port too large",
                with(device("192.168.1.60"), "port", json!(70000)),
            ),
            (
                "device type",
                with(device("192.168.1.60"), "deviceType", json!("TOASTER")),
            ),
        ] {
            let outcome = r
                .mutate("createCastDevice", DEVICE, json!({ "input": input }))
                .await;
            assert!(outcome.is_err(), "{what} was accepted: {outcome:?}");
        }
        assert!(r.devices().await.is_empty(), "a refused create left a row");

        let created = r
            .mutate(
                "createCastDevice",
                DEVICE,
                json!({ "input": with(with(device(" 192.168.1.60 "), "name", json!("  ")), "deviceType", json!("chromecast_audio")) }),
            )
            .await
            .unwrap();
        let created = &created["castDevice"];
        assert_eq!(created["name"], "Cast Device (192.168.1.60)");
        assert_eq!(created["address"], "192.168.1.60");
        assert_eq!(created["deviceType"], "CHROMECAST_AUDIO");
        r.services.stop_all().await.unwrap();
    }

    #[tokio::test]
    async fn update_refuses_bad_targets_and_types_but_allows_unrelated_edits() {
        let r = Real::new().await;
        let id = r
            .mutate(
                "createCastDevice",
                DEVICE,
                json!({ "input": device("192.168.1.60") }),
            )
            .await
            .unwrap()["castDevice"]["id"]
            .as_str()
            .unwrap()
            .to_string();
        for (what, input) in [
            ("public address", json!({ "address": "8.8.8.8" })),
            ("port zero", json!({ "port": 0 })),
            ("device type", json!({ "deviceType": "TOASTER" })),
            ("blank name", json!({ "name": " " })),
        ] {
            let outcome = r
                .mutate(
                    "updateCastDevice",
                    DEVICE,
                    json!({ "id": id, "input": input }),
                )
                .await;
            assert!(outcome.is_err(), "{what} was accepted: {outcome:?}");
        }
        let unchanged = &r.devices().await[0];
        assert_eq!(unchanged["address"], "192.168.1.60");
        assert_eq!(unchanged["deviceType"], "CHROMECAST");
        assert_eq!(unchanged["name"], "Den");

        r.mutate(
            "updateCastDevice",
            DEVICE,
            json!({ "id": id, "input": { "isFavorite": true, "address": "10.0.0.7" } }),
        )
        .await
        .unwrap();
        let updated = &r.devices().await[0];
        assert_eq!(updated["address"], "10.0.0.7");
        assert_eq!(updated["isFavorite"], true);
        r.services.stop_all().await.unwrap();
    }

    #[tokio::test]
    async fn settings_refuse_bad_interval_volume_and_quality_on_create_and_update() {
        let r = Real::new().await;
        let seeded = r.setting().await;
        let id = seeded["id"].as_str().unwrap().to_string();
        for (what, input) in [
            (
                "interval below range",
                json!({ "discoveryIntervalSeconds": 4 }),
            ),
            (
                "interval above range",
                json!({ "discoveryIntervalSeconds": 86401 }),
            ),
            ("volume above range", json!({ "defaultVolume": 1.5 })),
            ("negative volume", json!({ "defaultVolume": -0.1 })),
            ("quality", json!({ "preferredQuality": "4k" })),
            ("blank quality", json!({ "preferredQuality": "" })),
        ] {
            let outcome = r
                .mutate(
                    "updateCastSetting",
                    SETTING,
                    json!({ "id": id, "input": input.clone() }),
                )
                .await;
            assert!(outcome.is_err(), "update accepted {what}: {outcome:?}");
            let mut create = json!({
                "autoDiscoveryEnabled": false, "discoveryIntervalSeconds": 60,
                "defaultVolume": 0.5, "transcodeIncompatible": false
            });
            for (key, value) in input.as_object().unwrap() {
                create[key] = value.clone();
            }
            let outcome = r
                .mutate("createCastSetting", SETTING, json!({ "input": create }))
                .await;
            assert!(outcome.is_err(), "create accepted {what}: {outcome:?}");
        }
        assert_eq!(r.setting().await, seeded, "a refused write changed the row");

        let saved = r
            .mutate(
                "updateCastSetting",
                SETTING,
                json!({ "id": id, "input": { "preferredQuality": " 720P ", "defaultVolume": 0.0 } }),
            )
            .await
            .unwrap();
        assert_eq!(saved["castSetting"]["preferredQuality"], "720p");
        assert_eq!(saved["castSetting"]["defaultVolume"], 0.0);
        r.services.stop_all().await.unwrap();
    }

    #[tokio::test]
    async fn saving_settings_applies_them_to_the_running_service_only_when_discovery_changes() {
        let r = Real::new().await;
        let cast = r.services.get_cast().await.unwrap();
        let id = r.setting().await["id"].as_str().unwrap().to_string();
        let applied = cast.runtime_settings_applied();

        r.mutate(
            "updateCastSetting",
            SETTING,
            json!({ "id": id, "input": { "autoDiscoveryEnabled": false, "discoveryIntervalSeconds": 120 } }),
        )
        .await
        .unwrap();
        assert_eq!(cast.runtime_settings_applied(), applied + 1);
        assert_eq!(cast.discovery_settings().await, (false, 120));
        assert!(!cast.discovery_loop_running().await);

        // Unrelated fields must not restart discovery, which scans on its first tick.
        r.mutate(
            "updateCastSetting",
            SETTING,
            json!({ "id": id, "input": { "defaultVolume": 0.4, "preferredQuality": "480p" } }),
        )
        .await
        .unwrap();
        assert_eq!(cast.runtime_settings_applied(), applied + 1);

        // A refused write must not reach the runtime.
        assert!(
            r.mutate(
                "updateCastSetting",
                SETTING,
                json!({ "id": id, "input": { "discoveryIntervalSeconds": 1 } }),
            )
            .await
            .is_err()
        );
        assert_eq!(cast.runtime_settings_applied(), applied + 1);
        assert_eq!(cast.discovery_settings().await, (false, 120));
        r.services.stop_all().await.unwrap();
    }

    #[tokio::test]
    async fn a_restarted_service_reads_the_saved_settings_instead_of_its_defaults() {
        let r = Real::new().await;
        let id = r.setting().await["id"].as_str().unwrap().to_string();
        r.mutate(
            "updateCastSetting",
            SETTING,
            json!({ "id": id, "input": { "autoDiscoveryEnabled": false, "discoveryIntervalSeconds": 777 } }),
        )
        .await
        .unwrap();

        let restarted = |use_persisted_settings| {
            CastService::new(
                Arc::downgrade(&r.services),
                CastServiceConfig {
                    auto_discovery: false,
                    discovery_interval_secs: 45,
                    use_persisted_settings,
                    ..Default::default()
                },
            )
        };
        let reads_saved = restarted(true);
        reads_saved.start().await.unwrap();
        assert_eq!(reads_saved.discovery_settings().await, (false, 777));
        let ignores_saved = restarted(false);
        ignores_saved.start().await.unwrap();
        assert_eq!(ignores_saved.discovery_settings().await, (false, 45));
        r.services.stop_all().await.unwrap();
    }

    #[tokio::test]
    async fn internal_discovery_upserts_still_work_and_skip_targets_outside_the_lan() {
        let r = Real::new().await;
        let found = |address: &str, name: &str, device_type| DiscoveredCastDevice {
            name: name.into(),
            address: address.into(),
            port: 8009,
            model: None,
            device_type,
            last_seen_at: chrono::Utc::now().to_rfc3339(),
            manufacturer: None,
            receiver_id: None,
            details: None,
        };
        let actor = AuthUser::system_admin();
        // No model recognised: persisted as UNKNOWN, which the rules must allow.
        persist_discovered_device(
            &r.services,
            &actor,
            &found("192.168.1.70", "Hall", CastDeviceType::Unknown),
        )
        .await
        .unwrap();
        persist_discovered_device(
            &r.services,
            &actor,
            &found(
                "192.168.1.70",
                "Hall speaker",
                CastDeviceType::ChromecastAudio,
            ),
        )
        .await
        .unwrap();
        persist_discovered_device(
            &r.services,
            &actor,
            &found("8.8.8.8", "Elsewhere", CastDeviceType::Chromecast),
        )
        .await
        .unwrap();
        let devices = r.devices().await;
        assert_eq!(devices.len(), 1, "{devices:?}");
        assert_eq!(devices[0]["name"], "Hall speaker");
        assert_eq!(devices[0]["deviceType"], "CHROMECAST_AUDIO");
        assert_eq!(devices[0]["isFavorite"], false);
        r.services.stop_all().await.unwrap();
    }

    #[tokio::test]
    async fn discovery_keeps_a_chosen_name_and_follows_a_receiver_to_its_new_address() {
        let r = Real::new().await;
        let actor = AuthUser::system_admin();
        let samsung = |address: &str| DiscoveredCastDevice {
            name: "Samsung 8 Series (55)".into(),
            address: address.into(),
            port: 9197,
            model: Some("UA55KS8000".into()),
            device_type: CastDeviceType::DlnaRenderer,
            last_seen_at: chrono::Utc::now().to_rfc3339(),
            manufacturer: Some("Samsung Electronics".into()),
            receiver_id: Some("uuid:a32ea4b3".into()),
            details: Some(
                r#"{"protocol":"dlna","reportedName":"[TV] Samsung 8 Series (55)"}"#.into(),
            ),
        };
        persist_discovered_device(&r.services, &actor, &samsung("10.0.1.223"))
            .await
            .unwrap();
        let devices = r.devices().await;
        assert_eq!(devices.len(), 1, "{devices:?}");
        assert_eq!(devices[0]["name"], "Samsung 8 Series (55)");
        assert_eq!(devices[0]["manufacturer"], "Samsung Electronics");
        assert_eq!(devices[0]["receiverId"], "uuid:a32ea4b3");
        assert_eq!(devices[0]["nameIsCustom"], false);
        assert!(
            devices[0]["discoveryDetails"]
                .as_str()
                .unwrap()
                .contains("reportedName")
        );

        // An administrator renames it; the next discovery keeps that name.
        let id = devices[0]["id"].as_str().unwrap().to_string();
        let response = r
            .run(
                "mutation($id: String!) { updateCastDevice(id: $id, input: { name: \"Lounge TV\", nameIsCustom: true }) { success error } }",
                json!({ "id": id }),
            )
            .await;
        assert!(response.errors.is_empty(), "{response:?}");
        // Its address changes: the receiver id finds the same row.
        persist_discovered_device(&r.services, &actor, &samsung("10.0.1.224"))
            .await
            .unwrap();
        let devices = r.devices().await;
        assert_eq!(devices.len(), 1, "{devices:?}");
        assert_eq!(devices[0]["id"], id.as_str());
        assert_eq!(devices[0]["name"], "Lounge TV");
        assert_eq!(devices[0]["address"], "10.0.1.224");
        r.services.stop_all().await.unwrap();
    }

    #[tokio::test]
    async fn deleting_a_device_stops_its_receiver_and_ends_its_session_once() {
        let f = Fixture::new().await;
        let cast = f.services.get_cast().await.unwrap();
        let actions = Arc::new(Mutex::new(Vec::<String>::new()));
        let recorded = Arc::clone(&actions);
        cast.set_test_control_transport(Arc::new(move |address, port, action| {
            recorded
                .lock()
                .unwrap()
                .push(format!("{action}@{address}:{port}"));
            Ok(())
        }));
        assert!(cast.managed_session(&f.claims.session_id).is_some());

        let response = f
            .schema
            .execute(
                Request::new(format!(
                    "mutation {{ deleteCastDevice(id: \"{}\") {{ success error }} }}",
                    f.claims.receiver_device_id
                ))
                .data(AuthSubject::from_parts(
                    "system",
                    vec!["admin".into()],
                    vec![],
                    None,
                ))
                .data(AuthUser::system_admin()),
            )
            .await;
        assert!(response.errors.is_empty(), "{response:?}");
        assert_eq!(
            *actions.lock().unwrap(),
            vec!["stop@192.168.1.50:8009".to_string()],
            "the receiver must be stopped exactly once"
        );
        assert!(cast.managed_session(&f.claims.session_id).is_none());
        let session = CastSession::get(f.db.pool(), &f.claims.session_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(session.player_state, "IDLE");
        assert!(session.ended_at.is_some());
        assert!(session.device_id.is_none());
        f.services.stop_all().await.unwrap();
    }

    #[tokio::test]
    async fn a_failing_receiver_does_not_fail_the_delete() {
        let f = Fixture::new().await;
        f.services
            .get_cast()
            .await
            .unwrap()
            .set_test_control_transport(Arc::new(|_, _, _| anyhow::bail!("receiver unreachable")));
        let response = f
            .schema
            .execute(
                Request::new(format!(
                    "mutation {{ deleteCastDevice(id: \"{}\") {{ success error }} }}",
                    f.claims.receiver_device_id
                ))
                .data(AuthSubject::from_parts(
                    "system",
                    vec!["admin".into()],
                    vec![],
                    None,
                ))
                .data(AuthUser::system_admin()),
            )
            .await;
        assert!(response.errors.is_empty(), "{response:?}");
        assert!(
            CastDevice::get(f.db.pool(), &f.claims.receiver_device_id)
                .await
                .unwrap()
                .is_none()
        );
        f.services.stop_all().await.unwrap();
    }

    #[tokio::test]
    async fn replacing_a_session_ends_the_old_one_with_the_single_idle_outcome() {
        let f = Fixture::new().await;
        let cast = f.services.get_cast().await.unwrap();
        f.checkpoint("PLAYING", 12.0, false).await.unwrap();

        // The monitor of the session being replaced must be stopped, not left to
        // race the replacement to the row.
        let stopped = Arc::new(std::sync::atomic::AtomicBool::new(false));
        struct OnDrop(Arc<std::sync::atomic::AtomicBool>);
        impl Drop for OnDrop {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }
        let guard = OnDrop(Arc::clone(&stopped));
        cast.install_session_monitor(f.claims.session_id.clone(), async move {
            let _guard = guard;
            std::future::pending::<()>().await;
        })
        .await;
        let operation = cast
            .lock_session_operations(&f.claims.receiver_address, f.claims.receiver_port)
            .await
            .unwrap();
        let released = cast
            .retire_receiver_sessions(
                &f.claims.receiver_device_id,
                &f.claims.receiver_address,
                f.claims.receiver_port,
            )
            .await;
        drop(operation);
        assert_eq!(released, 1);
        assert!(cast.managed_session(&f.claims.session_id).is_none());
        for _ in 0..50 {
            if stopped.load(Ordering::SeqCst) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(
            stopped.load(Ordering::SeqCst),
            "the old monitor kept running"
        );

        let replacement = create(
            &f.schema,
            "CastSession",
            json!({
                "userId":f.claims.user_id, "mediaFileId":f.claims.media_file_id,
                "deviceId":f.claims.receiver_device_id, "streamUrl":"/api/media/x/stream",
                "playerState":"STARTING","currentPosition":0.0,"volume":0.5,"isMuted":false,
                "startedAt":chrono::Utc::now().to_rfc3339()
            }),
        )
        .await;
        let old = CastSession::get(f.db.pool(), &f.claims.session_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(old.player_state, "IDLE");
        assert!(old.ended_at.is_some());
        assert_eq!(old.last_position, Some(12.0));
        assert!(
            old.last_error.is_none(),
            "replacement is not a failure: {:?}",
            old.last_error
        );
        let new = CastSession::get(f.db.pool(), &replacement)
            .await
            .unwrap()
            .unwrap();
        assert!(new.ended_at.is_none());
        f.services.stop_all().await.unwrap();
    }
}

// ---- Cast sessions (#84, #85): one pooled connection per receiver, synced
// status, actionable failures, LOAD metadata/tracks and quality limits. The
// receiver is the synthetic one in `services::cast::connection::fake`.

use crate::services::cast::connection::fake::{FakeConnector, FakeReceiver};
use crate::services::cast::{CastFailure, CastRemoteStatus};

fn receiver_status(state: &str, position: f64) -> CastRemoteStatus {
    CastRemoteStatus {
        player_state: state.into(),
        finished: false,
        current_position: position,
        duration: None,
        volume: 0.5,
        is_muted: false,
    }
}

impl Fixture {
    async fn fake_receiver(&self) -> (Arc<CastService>, Arc<FakeReceiver>) {
        let cast = self.services.get_cast().await.unwrap();
        let receiver = Arc::new(FakeReceiver::default());
        cast.set_test_connector(Arc::new(FakeConnector(Arc::clone(&receiver))));
        // The receiver fetches media from a synthetic LAN address.
        cast.set_test_route(Arc::new(|_| Ok("192.168.1.10".parse().unwrap())));
        (cast, receiver)
    }

    async fn session_row(&self, id: &str) -> CastSession {
        CastSession::get(self.db.pool(), &id.to_string())
            .await
            .unwrap()
            .unwrap()
    }

    async fn execute(&self, query: String) -> async_graphql::Response {
        self.schema
            .execute(
                Request::new(query)
                    .data(AuthUser::from(self.authority.0.clone()))
                    .data(self.authority.clone())
                    .data(self.authority.subject()),
            )
            .await
    }

    async fn cast(&self, file_id: &str, extra: &str) -> Value {
        let response = self
            .execute(format!(
                "mutation {{ castMedia(input:{{deviceId:\"{}\",mediaFileId:\"{file_id}\"{extra}}}) {{ success error session {{ id duration subtitleIds activeSubtitleId playbackDecision }} }} }}",
                self.claims.receiver_device_id
            ))
            .await;
        assert!(response.errors.is_empty(), "{response:?}");
        response.data.into_json().unwrap()["castMedia"].clone()
    }

    async fn subtitle(&self, file_id: &str, source_type: &str, codec: &str, index: i32) -> String {
        create(
            &self.schema,
            "Subtitle",
            json!({
                "mediaFileId": file_id, "sourceType": source_type, "codec": codec,
                "streamIndex": index, "language": "en", "title": format!("{codec} track"),
                "isDefault": false, "isForced": false, "isHearingImpaired": false
            }),
        )
        .await
    }
}

fn grant_of(url: &str) -> String {
    let query = url.split_once('?').unwrap().1;
    url::form_urlencoded::parse(query.as_bytes())
        .find(|(name, _)| name == "castGrant")
        .map(|(_, value)| value.into_owned())
        .unwrap()
}

#[tokio::test]
async fn controls_reuse_one_receiver_connection_and_sync_the_receiver_status() {
    let f = Fixture::new().await;
    let (cast, receiver) = f.fake_receiver().await;
    let session_id = f.claims.session_id.clone();

    *receiver.status.lock() = receiver_status("PAUSED", 42.0);
    let response = f.command("castPause", "").await;
    assert!(response.errors.is_empty(), "{response:?}");
    let row = f.session_row(&session_id).await;
    assert_eq!(
        (row.player_state.as_str(), row.current_position),
        ("PAUSED", 42.0)
    );

    // The receiver's own report wins over what the command implied.
    *receiver.status.lock() = receiver_status("BUFFERING", 43.0);
    assert!(f.command("castPlay", "").await.errors.is_empty());
    assert_eq!(f.session_row(&session_id).await.player_state, "BUFFERING");

    *receiver.status.lock() = receiver_status("PLAYING", 100.0);
    assert!(
        f.command("castSeek", ",position:100")
            .await
            .errors
            .is_empty()
    );
    assert_eq!(f.session_row(&session_id).await.current_position, 100.0);
    assert!(
        f.command("castSetVolume", ",volume:0.75")
            .await
            .errors
            .is_empty()
    );
    assert!(
        f.command("castSetMuted", ",muted:true")
            .await
            .errors
            .is_empty()
    );
    let row = f.session_row(&session_id).await;
    assert_eq!((row.volume, row.is_muted), (0.75, true));
    assert!(f.command("castStop", "").await.errors.is_empty());
    let row = f.session_row(&session_id).await;
    assert_eq!(row.player_state, "ENDED");

    assert_eq!(
        receiver.calls(),
        [
            "pause@1",
            "status@1",
            "play@1",
            "status@1",
            "seek:100@1",
            "status@1",
            "volume:0.75@1",
            "muted:true@1",
            "stop@1",
        ]
    );
    // Nine requests, one connection.
    assert_eq!(receiver.connects.load(Ordering::SeqCst), 1);
    assert_eq!(cast.connection_pool().connections_opened(), 1);
    f.services.stop_all().await.unwrap();
    assert_eq!(
        cast.connection_pool().open_connections(),
        0,
        "stop releases connections"
    );
}

#[tokio::test]
async fn a_lost_receiver_connection_reconnects_and_an_ended_receiver_session_is_reported() {
    let f = Fixture::new().await;
    let (cast, receiver) = f.fake_receiver().await;
    let session_id = f.claims.session_id.clone();
    assert!(f.command("castPlay", "").await.errors.is_empty());

    // The socket dropped between commands: reconnect once, transparently.
    receiver.fail_with(CastFailure::ConnectionLost);
    let response = f.command("castPause", "").await;
    assert!(response.errors.is_empty(), "{response:?}");
    assert_eq!(cast.connection_pool().connections_opened(), 2);
    assert_eq!(receiver.calls().last().unwrap(), "status@2");

    // The receiver dropped the media session (another app took over).
    receiver.fail_with(CastFailure::SessionEnded);
    let response = f.command("castPlay", "").await;
    let message = &response.errors[0].message;
    assert!(
        message.starts_with(CastFailure::SessionEnded.message()) && message.contains("reference"),
        "{message}"
    );
    let row = f.session_row(&session_id).await;
    assert_eq!(row.player_state, "DISCONNECTED");
    assert!(row.ended_at.is_some());
    assert_eq!(
        row.last_error.as_deref(),
        Some(CastFailure::SessionEnded.message())
    );
    assert!(cast.managed_session(&session_id).is_none());
    f.services.stop_all().await.unwrap();
}

#[tokio::test]
async fn an_unreachable_receiver_gets_an_actionable_error_and_backoff() {
    let f = Fixture::new().await;
    let (_cast, receiver) = f.fake_receiver().await;
    receiver
        .refuse_connect
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let first = f.command("castPause", "").await;
    let message = &first.errors[0].message;
    assert!(
        message.starts_with(CastFailure::Unreachable.message()),
        "{message}"
    );
    assert!(!message.contains("192.168"), "{message}");
    let second = f.command("castPause", "").await;
    assert!(
        second.errors[0]
            .message
            .starts_with(CastFailure::RetryLater.message()),
        "{second:?}"
    );
    // A connection failure is not the end of the session; the monitor decides.
    let row = f.session_row(&f.claims.session_id).await;
    assert_eq!(row.player_state, "PLAYING");
    assert!(row.ended_at.is_none());
    f.services.stop_all().await.unwrap();
}

#[tokio::test]
async fn cast_media_sends_title_duration_and_text_tracks_and_switches_subtitles() {
    let f = Fixture::new().await;
    let (cast, receiver) = f.fake_receiver().await;
    let file_id = f.claims.media_file_id.clone();
    let text = f.subtitle(&file_id, "embedded", "subrip", 2).await;
    let picture = f
        .subtitle(&file_id, "embedded", "hdmv_pgs_subtitle", 3)
        .await;
    let sidecar = f.subtitle(&file_id, "external", "ass", 9).await;

    let result = f.cast(&file_id, &format!(",subtitleId:\"{text}\"")).await;
    assert_eq!(result["success"], true, "{result}");
    let session = &result["session"];
    let new_session = session["id"].as_str().unwrap().to_string();
    assert_eq!(session["duration"], 10800.0);
    assert_eq!(session["subtitleIds"], json!([text, sidecar]));
    assert_eq!(session["activeSubtitleId"], text.as_str());
    assert_eq!(session["playbackDecision"], "DIRECT");

    let load = receiver.loads.lock()[0].clone();
    assert!(
        load.stream_url.starts_with(&format!(
            "http://192.168.1.10:3001/api/media/{file_id}/stream?castGrant="
        )),
        "{}",
        load.stream_url
    );
    assert_eq!(load.content_type, "video/mp4");
    assert_eq!(load.duration, Some(10800.0));
    assert_eq!(
        load.metadata,
        Some(crate::services::cast::CastMetadata::Generic {
            title: "movie".into(),
            subtitle: None,
            images: Vec::new(),
        })
    );
    // Text subtitles only, each behind the same grant; the picture one is left out.
    assert_eq!(load.text_tracks.len(), 2);
    assert!(
        load.text_tracks
            .iter()
            .all(|track| !track.url.contains(&picture))
    );
    assert!(
        load.text_tracks[0]
            .url
            .contains(&format!("/subtitles/{text}.vtt?castGrant="))
    );
    assert_eq!(load.text_tracks[0].language.as_deref(), Some("en"));
    assert_eq!(load.active_text_track, Some(1));
    let claims = cast
        .verify_grant(
            &grant_of(&load.text_tracks[1].url),
            chrono::Utc::now().timestamp(),
        )
        .unwrap();
    assert_eq!(claims.session_id, new_session);
    assert_eq!(
        claims.output_limit, None,
        "direct play has nothing to limit"
    );

    let switch = |subtitle: String| {
        let new_session = new_session.clone();
        let f = &f;
        async move {
            f.execute(format!(
                "mutation {{ castSetSubtitle(sessionId:\"{new_session}\", subtitleId:{subtitle}) {{ success session {{ activeSubtitleId }} }} }}"
            ))
            .await
        }
    };
    let off = switch("null".into()).await;
    assert!(off.errors.is_empty(), "{off:?}");
    assert_eq!(
        off.data.into_json().unwrap()["castSetSubtitle"]["session"]["activeSubtitleId"],
        Value::Null
    );
    let on = switch(format!("\"{sidecar}\"")).await;
    assert!(on.errors.is_empty(), "{on:?}");
    let refused = switch(format!("\"{picture}\"")).await;
    assert!(
        refused.errors[0].message.contains("not offered"),
        "{refused:?}"
    );
    let calls = receiver.calls();
    assert!(calls.contains(&"text:None@1".to_string()), "{calls:?}");
    assert!(calls.contains(&"text:Some(2)@1".to_string()), "{calls:?}");
    assert_eq!(cast.connection_pool().connections_opened(), 1);

    // A picture subtitle cannot be chosen at launch either.
    let refused = f
        .cast(&file_id, &format!(",subtitleId:\"{picture}\""))
        .await;
    assert_eq!(refused["success"], false);
    assert!(refused["error"].as_str().unwrap().contains("text subtitle"));
    f.services.stop_all().await.unwrap();
}

#[tokio::test]
async fn a_failed_launch_is_explained_without_addresses_or_grants() {
    let f = Fixture::new().await;
    let (_cast, receiver) = f.fake_receiver().await;
    receiver.fail_with(CastFailure::LoadFailed);
    let result = f.cast(&f.claims.media_file_id, "").await;
    assert_eq!(result["success"], false, "{result}");
    let error = result["error"].as_str().unwrap();
    assert!(
        error.starts_with(CastFailure::LoadFailed.message()),
        "{error}"
    );
    assert!(error.contains("reference"), "{error}");
    for secret in ["192.168", "castGrant", "/api/media"] {
        assert!(!error.contains(secret), "{secret} in {error}");
    }
    let failed = CastSession::query(f.db.pool())
        .fetch_all()
        .await
        .unwrap()
        .into_iter()
        .find(|session| session.player_state == "FAILED")
        .unwrap();
    assert_eq!(failed.last_error.as_deref(), Some(error));
    f.services.stop_all().await.unwrap();
}

#[tokio::test]
async fn converted_playback_is_limited_by_the_signed_grant_and_unknown_lengths_are_left_open() {
    let f = Fixture::new().await;
    let (cast, receiver) = f.fake_receiver().await;
    create(
        &f.schema,
        "CastSetting",
        json!({
            "autoDiscoveryEnabled": false, "discoveryIntervalSeconds": 60, "defaultVolume": 0.5,
            "transcodeIncompatible": true, "preferredQuality": "720p"
        }),
    )
    .await;
    // A 4K HEVC file whose length was never analysed.
    let file_id = create(
        &f.schema,
        "MediaFile",
        json!({
            "libraryId": f.library_id, "path": "/cast-fixture/uhd.mkv", "size": 1000,
            "container": "matroska,webm", "videoCodec": "hevc", "audioCodec": "aac",
            "height": 2160, "bitrate": 60_000_000, "isHdr": false,
            "addedAt": chrono::Utc::now().to_rfc3339()
        }),
    )
    .await;
    let result = f.cast(&file_id, "").await;
    assert_eq!(result["success"], true, "{result}");
    assert_eq!(result["session"]["playbackDecision"], "TRANSCODE");
    assert_eq!(result["session"]["duration"], Value::Null);

    let load = receiver.loads.lock()[0].clone();
    assert!(
        load.stream_url.contains("/hls/playlist.m3u8?castGrant="),
        "{}",
        load.stream_url
    );
    assert!(
        load.stream_url.ends_with("&castMode=transcode"),
        "{}",
        load.stream_url
    );
    assert_eq!(load.content_type, "application/vnd.apple.mpegurl");
    assert_eq!(load.duration, None, "an unknown length is not invented");
    let claims = cast
        .verify_grant(&grant_of(&load.stream_url), chrono::Utc::now().timestamp())
        .unwrap();
    assert_eq!(
        claims.output_limit,
        Some(crate::services::transcode::ffmpeg::OutputLimit {
            max_height: 720,
            max_video_kbps: 6_000,
        })
    );
    f.services.stop_all().await.unwrap();
}

#[tokio::test]
async fn cast_media_sends_movie_episode_track_and_audiobook_metadata_with_scoped_artwork() {
    let f = Fixture::new().await;
    let (cast, receiver) = f.fake_receiver().await;
    let now = chrono::Utc::now().to_rfc3339();

    // 1. Movie with cached poster -> scoped /api/media/{id}/cast/artwork URL with valid grant.
    let movie_file = create(
        &f.schema,
        "MediaFile",
        json!({
            "libraryId": f.library_id, "path": "/cast-fixture/arrival.mp4", "size": 1000,
            "duration": 6960, "container": "mp4", "videoCodec": "h264", "audioCodec": "aac",
            "isHdr": false, "addedAt": now
        }),
    )
    .await;
    let movie = Movie::insert(
        &f.db,
        CreateMovieInput {
            library_id: f.library_id.clone(),
            user_id: f.claims.user_id.clone(),
            title: "Synthetic Arrival".into(),
            sort_title: None,
            original_title: None,
            year: Some(2016),
            tmdb_id: None,
            imdb_id: None,
            overview: None,
            tagline: None,
            runtime: None,
            genres: Vec::new(),
            locked_fields: None,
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
            monitored: false,
            tmdb_status: None,
            wanted: false,
            ignored: None,
            download_status: None,
            has_file: true,
            media_file_id: Some(movie_file.clone()),
            quality_profile_id: None,
        },
    )
    .await
    .unwrap();
    Movie::update_by_id(
        &f.db,
        &movie.id,
        UpdateMovieInput {
            poster_url: Some(Some(format!("/api/artwork/movie/{}/poster", movie.id))),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    MediaFile::update_by_id(
        &f.db,
        &movie_file,
        UpdateMediaFileInput {
            movie_id: Some(Some(movie.id.clone())),
            ..Default::default()
        },
    )
    .await
    .unwrap();

    let result = f.cast(&movie_file, "").await;
    assert_eq!(result["success"], true, "{result}");
    let movie_session = result["session"]["id"].as_str().unwrap().to_string();
    let movie_load = receiver.loads.lock().last().unwrap().clone();
    match movie_load.metadata {
        Some(crate::services::cast::CastMetadata::Movie {
            title,
            release_date,
            images,
            ..
        }) => {
            assert_eq!(title, "Synthetic Arrival");
            assert_eq!(release_date.as_deref(), Some("2016"));
            assert_eq!(images.len(), 1);
            assert!(
                images[0].starts_with(&format!(
                    "http://192.168.1.10:3001/api/media/{movie_file}/cast/artwork?castGrant="
                )),
                "{}",
                images[0]
            );
            let claims = cast
                .verify_grant(&grant_of(&images[0]), chrono::Utc::now().timestamp())
                .unwrap();
            assert_eq!(claims.session_id, movie_session);
            assert_eq!(claims.media_file_id, movie_file);
        }
        other => panic!("expected Movie metadata, got {other:?}"),
    }

    // 2. Episode + Show with remote HTTPS poster -> passed through as is.
    let ep_file = create(
        &f.schema,
        "MediaFile",
        json!({
            "libraryId": f.library_id, "path": "/cast-fixture/s01e02.mp4", "size": 1000,
            "duration": 2700, "container": "mp4", "videoCodec": "h264", "audioCodec": "aac",
            "isHdr": false, "addedAt": now
        }),
    )
    .await;
    let show = Show::insert(
        &f.db,
        CreateShowInput {
            monitor_from: None,
            library_id: f.library_id.clone(),
            user_id: f.claims.user_id.clone(),
            name: "Synthetic Show".into(),
            sort_name: None,
            year: Some(2025),
            tvmaze_id: None,
            tmdb_id: None,
            tvdb_id: None,
            imdb_id: None,
            overview: None,
            network: None,
            runtime: None,
            genres: Vec::new(),
            locked_fields: None,
            poster_url: Some("https://image.example.test/show.jpg".into()),
            backdrop_url: None,
            content_rating: None,
            status: None,
            auto_download: false,
            auto_download_mode: AutoDownloadMode::None,
            quality_profile_id: None,
            path: None,
        },
    )
    .await
    .unwrap();
    let episode = Episode::insert(
        &f.db,
        CreateEpisodeInput {
            show_id: show.id.clone(),
            season: 1,
            episode: 2,
            absolute_number: None,
            title: Some("Second Contact".into()),
            overview: None,
            air_date: None,
            air_stamp: None,
            runtime: None,
            locked_fields: None,
            still_url: None,
            tvmaze_id: None,
            tmdb_id: None,
            tvdb_id: None,
            wanted: false,
            ignored: None,
            media_file_id: Some(ep_file.clone()),
        },
    )
    .await
    .unwrap();
    MediaFile::update_by_id(
        &f.db,
        &ep_file,
        UpdateMediaFileInput {
            episode_id: Some(Some(episode.id.clone())),
            ..Default::default()
        },
    )
    .await
    .unwrap();

    let result = f.cast(&ep_file, "").await;
    assert_eq!(result["success"], true, "{result}");
    let ep_load = receiver.loads.lock().last().unwrap().clone();
    assert_eq!(
        ep_load.metadata,
        Some(crate::services::cast::CastMetadata::Episode {
            series_title: Some("Synthetic Show".into()),
            episode_title: Some("Second Contact".into()),
            season: Some(1),
            episode: Some(2),
            images: vec!["https://image.example.test/show.jpg".into()],
        })
    );

    // 3. Music track + album with cached cover.
    let track_file = create(
        &f.schema,
        "MediaFile",
        json!({
            "libraryId": f.library_id, "path": "/cast-fixture/song.flac", "size": 1000,
            "duration": 215, "container": "flac", "audioCodec": "flac",
            "isHdr": false, "addedAt": now
        }),
    )
    .await;
    let artist = Artist::insert(
        &f.db,
        CreateArtistInput {
            library_id: f.library_id.clone(),
            user_id: f.claims.user_id.clone(),
            name: "Synthetic Band".into(),
            sort_name: None,
            musicbrainz_id: None,
            bio: None,
            disambiguation: None,
            locked_fields: None,
            image_url: None,
            album_count: None,
            track_count: None,
            total_duration_secs: None,
        },
    )
    .await
    .unwrap();
    let album = Album::insert(
        &f.db,
        CreateAlbumInput {
            artist_id: artist.id.clone(),
            library_id: f.library_id.clone(),
            user_id: f.claims.user_id.clone(),
            name: "Synthetic LP".into(),
            sort_name: None,
            year: Some(2023),
            musicbrainz_id: None,
            album_type: None,
            genres: Vec::new(),
            label: None,
            country: None,
            release_date: None,
            locked_fields: None,
            cover_url: None,
            track_count: None,
            disc_count: None,
            total_duration_secs: None,
            auto_download: false,
            auto_download_mode: AutoDownloadMode::None,
            quality_profile_id: None,
            has_files: true,
            size_bytes: None,
            path: None,
        },
    )
    .await
    .unwrap();
    Album::update_by_id(
        &f.db,
        &album.id,
        UpdateAlbumInput {
            cover_url: Some(Some(format!("/api/artwork/album/{}/cover", album.id))),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let track = Track::insert(
        &f.db,
        CreateTrackInput {
            album_id: album.id.clone(),
            library_id: f.library_id.clone(),
            title: "Opening Track".into(),
            track_number: 1,
            disc_number: Some(1),
            musicbrainz_id: None,
            isrc: None,
            duration_secs: Some(215),
            explicit: false,
            artist_name: Some("Synthetic Band".into()),
            artist_id: Some(artist.id.clone()),
            wanted: false,
            ignored: None,
            media_file_id: Some(track_file.clone()),
        },
    )
    .await
    .unwrap();
    MediaFile::update_by_id(
        &f.db,
        &track_file,
        UpdateMediaFileInput {
            track_id: Some(Some(track.id.clone())),
            ..Default::default()
        },
    )
    .await
    .unwrap();

    let result = f.cast(&track_file, "").await;
    assert_eq!(result["success"], true, "{result}");
    let track_load = receiver.loads.lock().last().unwrap().clone();
    match track_load.metadata {
        Some(crate::services::cast::CastMetadata::Track {
            title,
            artist,
            album,
            images,
        }) => {
            assert_eq!(title, "Opening Track");
            assert_eq!(artist.as_deref(), Some("Synthetic Band"));
            assert_eq!(album.as_deref(), Some("Synthetic LP"));
            assert_eq!(images.len(), 1);
            assert!(
                images[0].contains(&format!("/api/media/{track_file}/cast/artwork?castGrant="))
            );
        }
        other => panic!("expected Track metadata, got {other:?}"),
    }

    // 4. Audiobook chapter with cached cover.
    let book_file = create(
        &f.schema,
        "MediaFile",
        json!({
            "libraryId": f.library_id, "path": "/cast-fixture/book.m4b", "size": 1000,
            "duration": 3600, "container": "mov,mp4,m4a", "audioCodec": "aac",
            "isHdr": false, "addedAt": now
        }),
    )
    .await;
    let book = Audiobook::insert(
        &f.db,
        CreateAudiobookInput {
            library_id: f.library_id.clone(),
            user_id: f.claims.user_id.clone(),
            title: "Synthetic Novel".into(),
            sort_title: None,
            author_name: Some("Synthetic Author".into()),
            narrator_name: None,
            narrators: Vec::new(),
            locked_fields: None,
            description: None,
            publisher: None,
            published_date: None,
            language: None,
            isbn: None,
            asin: None,
            audible_id: None,
            goodreads_id: None,
            total_duration_secs: Some(3600),
            chapter_count: Some(1),
            series_name: None,
            series_position: None,
            chapter_source: None,
            file_shape: None,
            chapter_check_state: None,
            chapter_check: None,
            provider_chapters: None,
            cover_url: None,
            auto_download: false,
            auto_download_mode: AutoDownloadMode::None,
            quality_profile_id: None,
            has_files: true,
            size_bytes: None,
            path: None,
        },
    )
    .await
    .unwrap();
    Audiobook::update_by_id(
        &f.db,
        &book.id,
        UpdateAudiobookInput {
            cover_url: Some(Some(format!("/api/artwork/audiobook/{}/cover", book.id))),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let chapter = Chapter::insert(
        &f.db,
        CreateChapterInput {
            audiobook_id: book.id.clone(),
            chapter_number: 1,
            title: Some("Chapter One".into()),
            start_time_secs: 0.0,
            end_time_secs: Some(3600.0),
            duration_secs: Some(3600),
            file_offset_secs: None,
            wanted: false,
            ignored: None,
            media_file_id: Some(book_file.clone()),
        },
    )
    .await
    .unwrap();
    MediaFile::update_by_id(
        &f.db,
        &book_file,
        UpdateMediaFileInput {
            chapter_id: Some(Some(chapter.id.clone())),
            ..Default::default()
        },
    )
    .await
    .unwrap();

    let result = f.cast(&book_file, "").await;
    assert_eq!(result["success"], true, "{result}");
    let book_load = receiver.loads.lock().last().unwrap().clone();
    match book_load.metadata {
        Some(crate::services::cast::CastMetadata::Generic {
            title,
            subtitle,
            images,
        }) => {
            assert_eq!(title, "Synthetic Novel");
            assert_eq!(subtitle.as_deref(), Some("Chapter One"));
            assert_eq!(images.len(), 1);
            assert!(images[0].contains(&format!("/api/media/{book_file}/cast/artwork?castGrant=")));
        }
        other => panic!("expected Generic audiobook metadata, got {other:?}"),
    }
    assert_eq!(cast.connection_pool().connections_opened(), 1);
    f.services.stop_all().await.unwrap();
}

#[tokio::test]
async fn receiver_duration_fallback_populates_session_when_source_duration_is_unknown() {
    let f = Fixture::new().await;
    let (_cast, receiver) = f.fake_receiver().await;
    *receiver.reported_duration.lock() = Some(3600.0);
    let file_id = create(
        &f.schema,
        "MediaFile",
        json!({
            "libraryId": f.library_id, "path": "/cast-fixture/unknown-len.mp4", "size": 1000,
            "container": "mp4", "videoCodec": "h264", "audioCodec": "aac",
            "isHdr": false, "addedAt": chrono::Utc::now().to_rfc3339()
        }),
    )
    .await;

    let result = f.cast(&file_id, "").await;
    assert_eq!(result["success"], true, "{result}");
    assert_eq!(result["session"]["duration"], 3600.0);
    let load = receiver.loads.lock()[0].clone();
    assert_eq!(
        load.duration, None,
        "LOAD does not invent an unknown length"
    );
    let session_id = result["session"]["id"].as_str().unwrap();
    assert_eq!(f.session_row(session_id).await.duration, Some(3600.0));
    f.services.stop_all().await.unwrap();
}

#[tokio::test]
async fn monitor_retires_session_immediately_when_receiver_reports_session_ended() {
    let f = Fixture::new().await;
    let (cast, receiver) = f.fake_receiver().await;
    receiver.fail_with(CastFailure::SessionEnded);

    tokio::time::timeout(
        std::time::Duration::from_secs(2),
        monitor_cast_session(
            Arc::clone(&f.services),
            Arc::clone(&cast),
            f.claims.session_id.clone(),
            f.claims.receiver_address.clone(),
            f.claims.receiver_port,
            "transport-1".into(),
            7,
            f.claims.clone(),
        ),
    )
    .await
    .expect("monitor should retire immediately on SessionEnded");

    let row = f.session_row(&f.claims.session_id).await;
    assert_eq!(row.player_state, "DISCONNECTED");
    assert!(row.ended_at.is_some());
    assert_eq!(
        row.last_error.as_deref(),
        Some(CastFailure::SessionEnded.message())
    );
    assert!(cast.managed_session(&f.claims.session_id).is_none());
    assert!(
        receiver
            .calls()
            .iter()
            .all(|call| !call.starts_with("stop@")),
        "must not send STOP after receiver already dropped the session: {:?}",
        receiver.calls()
    );
    f.services.stop_all().await.unwrap();
}

#[tokio::test]
async fn full_synthetic_cast_session_reuses_one_connection_and_recovers_after_loss() {
    let f = Fixture::new().await;
    let (cast, receiver) = f.fake_receiver().await;
    let file_id = f.claims.media_file_id.clone();
    let sub_id = f.subtitle(&file_id, "embedded", "subrip", 2).await;

    let launched = f.cast(&file_id, &format!(",subtitleId:\"{sub_id}\"")).await;
    assert_eq!(launched["success"], true, "{launched}");
    let session_id = launched["session"]["id"].as_str().unwrap().to_string();

    let run_cmd = |field: &str, args: &str| {
        let session_id = session_id.clone();
        let f = &f;
        let query =
            format!("mutation {{ {field}(sessionId:\"{session_id}\"{args}) {{ success error }} }}");
        async move { f.execute(query).await }
    };
    *receiver.status.lock() = receiver_status("PLAYING", 10.0);
    assert!(run_cmd("castPlay", "").await.errors.is_empty());
    *receiver.status.lock() = receiver_status("PAUSED", 12.0);
    assert!(run_cmd("castPause", "").await.errors.is_empty());
    *receiver.status.lock() = receiver_status("PLAYING", 250.0);
    assert!(run_cmd("castSeek", ",position:250").await.errors.is_empty());
    assert!(
        run_cmd("castSetSubtitle", ",subtitleId:null")
            .await
            .errors
            .is_empty()
    );
    assert!(run_cmd("castStop", "").await.errors.is_empty());

    assert_eq!(cast.connection_pool().connections_opened(), 1);
    assert_eq!(receiver.connects.load(Ordering::SeqCst), 1);

    // Receiver socket drops before the next launch; pool transparently reconnects once.
    receiver.fail_with(CastFailure::ConnectionLost);
    let relaunched = f.cast(&file_id, "").await;
    assert_eq!(relaunched["success"], true, "{relaunched}");
    assert_eq!(cast.connection_pool().connections_opened(), 2);
    f.services.stop_all().await.unwrap();
}

#[derive(Default)]
struct MockDlnaState {
    transport_state: String,
    position_seconds: f64,
    duration_seconds: f64,
    volume: u32,
    muted: bool,
    current_uri: Option<String>,
    current_metadata: Option<String>,
    reject_seek_with_710: bool,
    actions: Vec<String>,
}

async fn start_mock_dlna_renderer(
    logical_ip: &str,
    logical_port: u16,
    with_rendering_control: bool,
    sink_protocols: &str,
    reject_seek_with_710: bool,
) -> (
    std::net::SocketAddr,
    Arc<parking_lot::Mutex<MockDlnaState>>,
    tokio::task::JoinHandle<()>,
) {
    use axum::Router;
    use axum::body::Bytes;
    use axum::http::{HeaderMap, StatusCode};
    use axum::response::IntoResponse;
    use axum::routing::{get, post};
    use tokio::net::TcpListener;

    let state = Arc::new(parking_lot::Mutex::new(MockDlnaState {
        transport_state: "STOPPED".into(),
        position_seconds: 0.0,
        duration_seconds: 600.0,
        volume: 50,
        muted: false,
        current_uri: None,
        current_metadata: None,
        reject_seek_with_710,
        actions: Vec::new(),
    }));

    let rc_xml = if with_rendering_control {
        r#"<service>
            <serviceType>urn:schemas-upnp-org:service:RenderingControl:1</serviceType>
            <controlURL>control/RenderingControl</controlURL>
        </service>"#
    } else {
        ""
    };
    let description_xml = format!(
        r#"<?xml version="1.0"?>
<root xmlns="urn:schemas-upnp-org:device-1-0">
  <URLBase>http://{logical_ip}:{logical_port}/upnp/</URLBase>
  <device>
    <deviceType>urn:schemas-upnp-org:device:MediaRenderer:1</deviceType>
    <friendlyName>[TV] Mock DLNA Living Room</friendlyName>
    <manufacturer>MockCorp</manufacturer>
    <modelName>MockTV-4K</modelName>
    <UDN>uuid:mock-dlna-{logical_port}</UDN>
    <serviceList>
      <service>
        <serviceType>urn:schemas-upnp-org:service:AVTransport:1</serviceType>
        <controlURL>control/AVTransport</controlURL>
      </service>
      {rc_xml}
      <service>
        <serviceType>urn:schemas-upnp-org:service:ConnectionManager:1</serviceType>
        <controlURL>control/ConnectionManager</controlURL>
      </service>
    </serviceList>
  </device>
</root>"#
    );
    let sink = sink_protocols.to_string();
    let avt_state = Arc::clone(&state);
    let rc_state = Arc::clone(&state);
    let cm_state = Arc::clone(&state);

    let extract_tag = |xml: &str, tag: &str| -> Option<String> {
        let open = format!("<{tag}>");
        let close = format!("</{tag}>");
        let start = xml.find(&open)? + open.len();
        let end = xml[start..].find(&close)? + start;
        Some(xml[start..end].to_string())
    };

    let app = Router::new()
        .route(
            "/dmr/device.xml",
            get(move || {
                let xml = description_xml.clone();
                async move { (StatusCode::OK, xml) }
            }),
        )
        .route(
            "/upnp/control/ConnectionManager",
            post(move |headers: HeaderMap| {
                let state = Arc::clone(&cm_state);
                let sink = sink.clone();
                async move {
                    let action = headers
                        .get("soapaction")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("")
                        .to_string();
                    state.lock().actions.push(action);
                    (
                        StatusCode::OK,
                        format!(
                            r#"<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/"><s:Body><u:GetProtocolInfoResponse xmlns:u="urn:schemas-upnp-org:service:ConnectionManager:1"><Source></Source><Sink>{sink}</Sink></u:GetProtocolInfoResponse></s:Body></s:Envelope>"#
                        ),
                    )
                }
            }),
        )
        .route(
            "/upnp/control/AVTransport",
            post(move |headers: HeaderMap, body: Bytes| {
                let state = Arc::clone(&avt_state);
                async move {
                    let action = headers
                        .get("soapaction")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("")
                        .to_string();
                    let body_text = String::from_utf8_lossy(&body).to_string();
                    let mut guard = state.lock();
                    guard.actions.push(action.clone());
                    if action.contains("#SetAVTransportURI") {
                        guard.current_uri = extract_tag(&body_text, "CurrentURI")
                            .map(|v| v.replace("&amp;", "&"));
                        guard.current_metadata = extract_tag(&body_text, "CurrentURIMetaData");
                        guard.position_seconds = 0.0;
                        (StatusCode::OK, r#"<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/"><s:Body><u:SetAVTransportURIResponse xmlns:u="urn:schemas-upnp-org:service:AVTransport:1"/></s:Body></s:Envelope>"#.to_string()).into_response()
                    } else if action.contains("#Play") {
                        guard.transport_state = "PLAYING".into();
                        (StatusCode::OK, r#"<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/"><s:Body><u:PlayResponse xmlns:u="urn:schemas-upnp-org:service:AVTransport:1"/></s:Body></s:Envelope>"#.to_string()).into_response()
                    } else if action.contains("#Pause") {
                        guard.transport_state = "PAUSED_PLAYBACK".into();
                        (StatusCode::OK, r#"<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/"><s:Body><u:PauseResponse xmlns:u="urn:schemas-upnp-org:service:AVTransport:1"/></s:Body></s:Envelope>"#.to_string()).into_response()
                    } else if action.contains("#Stop") {
                        guard.transport_state = "STOPPED".into();
                        (StatusCode::OK, r#"<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/"><s:Body><u:StopResponse xmlns:u="urn:schemas-upnp-org:service:AVTransport:1"/></s:Body></s:Envelope>"#.to_string()).into_response()
                    } else if action.contains("#Seek") {
                        if guard.reject_seek_with_710 {
                            return (StatusCode::INTERNAL_SERVER_ERROR, r#"<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/"><s:Body><s:Fault><faultcode>s:Client</faultcode><faultstring>UPnPError</faultstring><detail><UPnPError xmlns="urn:schemas-upnp-org:control-1-0"><errorCode>710</errorCode><errorDescription>Seek mode not supported</errorDescription></UPnPError></detail></s:Fault></s:Body></s:Envelope>"#.to_string()).into_response();
                        }
                        if let Some(target) = extract_tag(&body_text, "Target")
                            && let Some(secs) = crate::services::cast::dlna::parse_upnp_time(&target)
                        {
                            guard.position_seconds = secs;
                        }
                        (StatusCode::OK, r#"<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/"><s:Body><u:SeekResponse xmlns:u="urn:schemas-upnp-org:service:AVTransport:1"/></s:Body></s:Envelope>"#.to_string()).into_response()
                    } else if action.contains("#GetTransportInfo") {
                        let st = guard.transport_state.clone();
                        (StatusCode::OK, format!(r#"<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/"><s:Body><u:GetTransportInfoResponse xmlns:u="urn:schemas-upnp-org:service:AVTransport:1"><CurrentTransportState>{st}</CurrentTransportState><CurrentTransportStatus>OK</CurrentTransportStatus></u:GetTransportInfoResponse></s:Body></s:Envelope>"#)).into_response()
                    } else if action.contains("#GetPositionInfo") {
                        let rel = crate::services::cast::dlna::format_seek_target(guard.position_seconds).unwrap();
                        let dur = crate::services::cast::dlna::format_seek_target(guard.duration_seconds).unwrap();
                        let uri = crate::services::cast::dlna::xml_escape(guard.current_uri.as_deref().unwrap_or(""));
                        (StatusCode::OK, format!(r#"<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/"><s:Body><u:GetPositionInfoResponse xmlns:u="urn:schemas-upnp-org:service:AVTransport:1"><TrackDuration>{dur}</TrackDuration><RelTime>{rel}</RelTime><TrackURI>{uri}</TrackURI></u:GetPositionInfoResponse></s:Body></s:Envelope>"#)).into_response()
                    } else {
                        (StatusCode::INTERNAL_SERVER_ERROR, "unknown").into_response()
                    }
                }
            }),
        )
        .route(
            "/upnp/control/RenderingControl",
            post(move |headers: HeaderMap, body: Bytes| {
                let state = Arc::clone(&rc_state);
                async move {
                    let action = headers
                        .get("soapaction")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("")
                        .to_string();
                    let body_text = String::from_utf8_lossy(&body).to_string();
                    let mut guard = state.lock();
                    guard.actions.push(action.clone());
                    if action.contains("#SetVolume") {
                        if let Some(v) = extract_tag(&body_text, "DesiredVolume").and_then(|s| s.parse::<u32>().ok()) {
                            guard.volume = v;
                        }
                        (StatusCode::OK, r#"<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/"><s:Body><u:SetVolumeResponse xmlns:u="urn:schemas-upnp-org:service:RenderingControl:1"/></s:Body></s:Envelope>"#.to_string()).into_response()
                    } else if action.contains("#GetVolume") {
                        let v = guard.volume;
                        (StatusCode::OK, format!(r#"<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/"><s:Body><u:GetVolumeResponse xmlns:u="urn:schemas-upnp-org:service:RenderingControl:1"><CurrentVolume>{v}</CurrentVolume></u:GetVolumeResponse></s:Body></s:Envelope>"#)).into_response()
                    } else if action.contains("#SetMute") {
                        if let Some(m) = extract_tag(&body_text, "DesiredMute") {
                            guard.muted = m == "1" || m.eq_ignore_ascii_case("true");
                        }
                        (StatusCode::OK, r#"<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/"><s:Body><u:SetMuteResponse xmlns:u="urn:schemas-upnp-org:service:RenderingControl:1"/></s:Body></s:Envelope>"#.to_string()).into_response()
                    } else if action.contains("#GetMute") {
                        let m = if guard.muted { "1" } else { "0" };
                        (StatusCode::OK, format!(r#"<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/"><s:Body><u:GetMuteResponse xmlns:u="urn:schemas-upnp-org:service:RenderingControl:1"><CurrentMute>{m}</CurrentMute></u:GetMuteResponse></s:Body></s:Envelope>"#)).into_response()
                    } else {
                        (StatusCode::INTERNAL_SERVER_ERROR, "unknown").into_response()
                    }
                }
            }),
        );

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let actual = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (actual, state, handle)
}

#[tokio::test]
async fn simulated_dlna_lifecycle_discovery_playback_seek_controls_and_teardown() {
    let f = Fixture::new().await;
    let cast = f.services.get_cast().await.unwrap();
    cast.set_test_route(Arc::new(|_| Ok("192.168.1.2".parse().unwrap())));

    let (mock_addr, mock_state, server) = start_mock_dlna_renderer(
        "192.168.1.60",
        9197,
        true,
        "http-get:*:video/mp4:*,http-get:*:video/mp2t:*,http-get:*:audio/mpeg:*",
        false,
    )
    .await;
    cast.dlna_client()
        .remap_test_endpoint("192.168.1.60:9197".parse().unwrap(), mock_addr);

    // 1. Discovery -> description fetch -> endpoint resolution -> GetProtocolInfo -> persist
    let discovered = cast
        .describe_dlna_for_test(
            "192.168.1.60".parse().unwrap(),
            9197,
            "http://192.168.1.60:9197/dmr/device.xml",
            Some("MockOS/1.0 UPnP/1.0"),
            Some("uuid:mock-dlna-9197::urn:schemas-upnp-org:device:MediaRenderer:1"),
        )
        .await;
    assert_eq!(discovered.name, "Mock DLNA Living Room");
    assert!(discovered.supports_playback());
    assert!(discovered.probe_error().is_none());

    persist_discovered_device(&f.services, &AuthUser::system_admin(), &discovered)
        .await
        .unwrap();
    let persisted =
        query_device_by_address_port(&f.services, &AuthUser::system_admin(), "192.168.1.60", 9197)
            .await
            .unwrap()
            .expect("DLNA device should persist");
    assert_eq!(persisted.playback_supported, Some(true));

    // 2. Launch playback via castMedia
    let file_id = f.claims.media_file_id.clone();
    let launched = f
        .execute(format!(
            "mutation {{ castMedia(input:{{ deviceId:\"{}\", mediaFileId:\"{file_id}\", startPosition:15 }}) {{ success error session {{ id playerState playbackDecision }} }} }}",
            persisted.id
        ))
        .await;
    assert!(launched.errors.is_empty(), "{launched:?}");
    let launched_json = launched.data.into_json().unwrap()["castMedia"].clone();
    assert_eq!(launched_json["success"], true, "{launched_json}");
    assert_eq!(launched_json["session"]["playbackDecision"], "DIRECT");
    let session_id = launched_json["session"]["id"].as_str().unwrap().to_string();

    {
        let st = mock_state.lock();
        let uri = st.current_uri.as_deref().unwrap();
        assert!(
            uri.contains(&format!("/api/media/{file_id}/stream?castGrant=")),
            "{uri}"
        );
        let meta = st.current_metadata.as_deref().unwrap();
        assert!(meta.contains("DIDL-Lite"), "{meta}");
        assert_eq!(st.transport_state, "PLAYING");
        assert_eq!(st.position_seconds, 15.0);
    }

    // 3. Pause, Play, Seek, SetVolume, SetMuted, Stop
    let run_cmd = |field: &str, args: &str| {
        let session_id = session_id.clone();
        let f = &f;
        let query =
            format!("mutation {{ {field}(sessionId:\"{session_id}\"{args}) {{ success error }} }}");
        async move { f.execute(query).await }
    };
    assert!(run_cmd("castPause", "").await.errors.is_empty());
    assert_eq!(mock_state.lock().transport_state, "PAUSED_PLAYBACK");
    assert!(run_cmd("castPlay", "").await.errors.is_empty());
    assert_eq!(mock_state.lock().transport_state, "PLAYING");
    assert!(run_cmd("castSeek", ",position:125").await.errors.is_empty());
    assert_eq!(mock_state.lock().position_seconds, 125.0);
    assert!(
        run_cmd("castSetVolume", ",volume:0.65")
            .await
            .errors
            .is_empty()
    );
    assert_eq!(mock_state.lock().volume, 65);
    assert!(
        run_cmd("castSetMuted", ",muted:true")
            .await
            .errors
            .is_empty()
    );
    assert!(mock_state.lock().muted);

    let stopped = run_cmd("castStop", "").await;
    assert!(stopped.errors.is_empty(), "{stopped:?}");
    assert_eq!(mock_state.lock().transport_state, "STOPPED");

    // 4. Verify teardown ended the session and revoked managed state
    let row = f.session_row(&session_id).await;
    assert_eq!(row.player_state, "ENDED");
    assert!(row.ended_at.is_some());
    assert!(cast.managed_session(&session_id).is_none());

    server.abort();
    f.services.stop_all().await.unwrap();
}

#[tokio::test]
async fn dlna_progressive_remux_and_seek_fallback_when_renderer_rejects_seek_and_lacks_rendering_control()
 {
    let f = Fixture::new().await;
    let cast = f.services.get_cast().await.unwrap();
    cast.set_test_route(Arc::new(|_| Ok("192.168.1.2".parse().unwrap())));

    let (mock_addr, mock_state, server) = start_mock_dlna_renderer(
        "192.168.1.61",
        9198,
        false,                                            // missing RenderingControl
        "http-get:*:video/mp4:*,http-get:*:video/mp2t:*", // no Matroska -> triggers progressive REMUX
        true, // rejects AVTransport::Seek with UPnP 710 -> triggers startSeconds reload
    )
    .await;
    cast.dlna_client()
        .remap_test_endpoint("192.168.1.61:9198".parse().unwrap(), mock_addr);

    let discovered = cast
        .describe_dlna_for_test(
            "192.168.1.61".parse().unwrap(),
            9198,
            "http://192.168.1.61:9198/dmr/device.xml",
            None,
            None,
        )
        .await;
    assert!(discovered.supports_playback());
    persist_discovered_device(&f.services, &AuthUser::system_admin(), &discovered)
        .await
        .unwrap();
    let persisted =
        query_device_by_address_port(&f.services, &AuthUser::system_admin(), "192.168.1.61", 9198)
            .await
            .unwrap()
            .unwrap();

    // MKV file with H.264/AAC -> progressive DLNA REMUX
    let mkv_id = create(
        &f.schema,
        "MediaFile",
        json!({
            "libraryId": f.library_id, "path": "/cast-fixture/show.mkv", "size": 2000,
            "duration": 600, "container": "matroska,webm", "videoCodec": "h264", "audioCodec": "aac",
            "isHdr": false, "addedAt": chrono::Utc::now().to_rfc3339()
        }),
    )
    .await;

    let launched = f
        .execute(format!(
            "mutation {{ castMedia(input:{{ deviceId:\"{}\", mediaFileId:\"{mkv_id}\" }}) {{ success error session {{ id playbackDecision }} }} }}",
            persisted.id
        ))
        .await;
    let launched_json = launched.data.into_json().unwrap()["castMedia"].clone();
    assert_eq!(launched_json["success"], true, "{launched_json}");
    assert_eq!(launched_json["session"]["playbackDecision"], "REMUX");
    let session_id = launched_json["session"]["id"].as_str().unwrap().to_string();
    assert!(
        mock_state
            .lock()
            .current_uri
            .as_deref()
            .unwrap()
            .contains(&format!("/api/media/{mkv_id}/dlna/stream?castGrant="))
    );

    // Seeking on progressive stream falls back to reloading with startSeconds=90 when renderer returns 710.
    let sought = f
        .execute(format!(
            "mutation {{ castSeek(sessionId:\"{session_id}\", position:90) {{ success error session {{ currentTime }} }} }}"
        ))
        .await;
    assert!(sought.errors.is_empty(), "{sought:?}");
    let uri_after_seek = mock_state.lock().current_uri.clone().unwrap();
    assert!(
        uri_after_seek.contains("startSeconds=90"),
        "{uri_after_seek}"
    );
    assert_eq!(f.session_row(&session_id).await.current_position, 90.0);

    // Volume fails cleanly because RenderingControl is missing, without dropping playback.
    let vol_err = f
        .execute(format!(
            "mutation {{ castSetVolume(sessionId:\"{session_id}\", volume:0.5) {{ success error }} }}"
        ))
        .await;
    assert!(
        !vol_err.errors.is_empty(),
        "missing RenderingControl must return actionable error"
    );
    assert!(cast.managed_session(&session_id).is_some());

    // Stop succeeds cleanly.
    let stopped = f
        .execute(format!(
            "mutation {{ castStop(sessionId:\"{session_id}\") {{ success error }} }}"
        ))
        .await;
    assert!(stopped.errors.is_empty(), "{stopped:?}");

    server.abort();
    f.services.stop_all().await.unwrap();
}
