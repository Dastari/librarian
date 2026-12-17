//! End-to-end GraphQL authorization, recent 2FA step-up, exact version/manifest binding,
//! concurrent request refusal, and cancellation tests for Settings › Updates (#116, #117).

use std::sync::Arc;
use std::time::Duration;

use async_graphql::{EmptySubscription, MergedObject, Request, Response, Schema};
use chrono::Utc;
use hmac::{Hmac, KeyInit, Mac};
use serde_json::{Value, json};
use time::OffsetDateTime;

use super::{ServerUpdateMutations, ServerUpdateQueries};
use crate::db::Database;
use crate::graphql::entities::{AppSetting, CreateAppSettingInput, CreateUserInput, User};
use crate::services::auth::{AuthConfig, AuthService, RegisterInput, SignIn};
use crate::services::graphql::auth::AuthUser;
use crate::services::graphql::mutations::ProtectedActionMutations;
use crate::services::graphql::policy::{AppEntityPolicy, AppFieldPolicy};
use crate::services::graphql::row_policy::OwnershipRowPolicy;
use crate::services::graphql::session_authority::SessionAuthority;
use crate::services::sources::encryption::CredentialEncryption;
use crate::services::sources::service::SourcesServiceConfig;
use crate::services::updates::github::{
    AssetInfo, Catalogue, DEFAULT_REPOSITORY, ReleaseInfo, VerifiedReleaseMetadata,
};
use crate::services::updates::managed::{ManagedConfig, ManagedMode};
use crate::services::updates::manifest::{
    MANIFEST_ASSET, MANIFEST_SIG_ASSET, SCHEMA_VERSION, TrustStore, generate_signing_keypair,
};
use crate::services::updates::version::BuildFacts;
use crate::services::updates::{
    CheckRecord, SETTING_CATEGORY, SETTING_STATE, Updater, upgrade_step_up_target,
};
use crate::services::{DatabaseServiceConfig, ServicesManager};

const PASSWORD: &str = "test-only-password";
const BEGIN: &str = "mutation($input:BeginProtectedActionInput!){beginProtectedAction(input:$input){success error challengeToken action targetCount affectedCount recoverable expiresIn}}";
const CONFIRM: &str = "mutation($input:ConfirmProtectedActionInput!){confirmProtectedAction(input:$input){success error verification affectedCount expiresIn}}";
const UPGRADE: &str = "mutation($v:String!,$sha:String!,$ver:String){upgradeServer(version:$v,manifestSha256:$sha,verification:$ver){success error}}";
const ROLLBACK: &str = "mutation($v:String!,$ver:String){rollbackServer(targetVersion:$v,verification:$ver){success error}}";
const CANCEL: &str = "mutation{cancelServerUpgrade{success error}}";
const STATUS: &str = "query{serverUpdateStatus{currentVersion trustConfigured trustKeyIds managedMode updateAvailable canSelfUpgrade canRollback previousVersion canCancel latest{version verified manifestSha256 signingKeyId}}}";

#[derive(Default, MergedObject)]
struct Queries(ServerUpdateQueries);

#[derive(Default, MergedObject)]
struct Mutations(ProtectedActionMutations, ServerUpdateMutations);

#[derive(Clone)]
struct Session(agql_auth::AuthUser);

struct Fixture {
    _temp: tempfile::TempDir,
    _services: Arc<ServicesManager>,
    auth: Arc<AuthService>,
    _updater: Arc<Updater>,
    schema: Schema<Queries, Mutations, EmptySubscription>,
    admin: User,
    admin_session: Session,
    other_session: Session,
    member_session: Session,
    manifest_sha256: String,
    handoff_dir: std::path::PathBuf,
}

async fn session(auth: &AuthService, access_token: &str) -> Session {
    Session(auth.authenticate_access_token(access_token).await.unwrap())
}

async fn sign_in(auth: &AuthService, principal: &str) -> Session {
    match auth.sign_in(principal, PASSWORD).await.unwrap() {
        SignIn::Session(result) => session(auth, &result.tokens.access_token).await,
        SignIn::Challenge(_) => panic!("fixture accounts sign in with a password alone"),
    }
}

fn totp(secret_base32: &str, offset_steps: i64) -> String {
    const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";
    let (mut bits, mut count, mut secret) = (0u32, 0, Vec::new());
    for byte in secret_base32.bytes() {
        let value = ALPHABET.iter().position(|letter| *letter == byte).unwrap() as u32;
        bits = (bits << 5) | value;
        count += 5;
        if count >= 8 {
            count -= 8;
            secret.push((bits >> count) as u8);
            bits &= (1 << count) - 1;
        }
    }
    let step = (OffsetDateTime::now_utc().unix_timestamp() / 30 + offset_steps) as u64;
    let mut mac = Hmac::<sha1::Sha1>::new_from_slice(&secret).unwrap();
    mac.update(&step.to_be_bytes());
    let digest = mac.finalize().into_bytes();
    let offset = (digest[19] & 0x0f) as usize;
    let binary = ((u32::from(digest[offset]) & 0x7f) << 24)
        | (u32::from(digest[offset + 1]) << 16)
        | (u32::from(digest[offset + 2]) << 8)
        | u32::from(digest[offset + 3]);
    format!("{:06}", binary % 1_000_000)
}

async fn fixture() -> Fixture {
    let temp = tempfile::tempdir().unwrap();
    let services = ServicesManager::builder()
        .add_service(DatabaseServiceConfig {
            database_url: format!("sqlite://{}", temp.path().join("updates-gql.db").display()),
            connect_timeout: Duration::from_secs(5),
        })
        .add_service(AuthConfig::for_tests())
        .add_service(SourcesServiceConfig::with_key(
            CredentialEncryption::generate_key(),
        ))
        .start()
        .await
        .unwrap();
    let auth = services.get_auth().await.unwrap();
    let mut db: Database = services.get_database().await.unwrap().pool().clone();
    db.set_entity_policy(AppEntityPolicy);
    db.set_field_policy(AppFieldPolicy);
    db.set_row_policy(OwnershipRowPolicy);

    let registered = auth
        .register(RegisterInput {
            email: "admin@example.test".into(),
            name: "Admin".into(),
            password: PASSWORD.into(),
            invite_token: None,
        })
        .await
        .unwrap();
    let admin = User::get(db.pool(), &registered.user.id)
        .await
        .unwrap()
        .unwrap();
    let admin_session = session(&auth, &registered.tokens.access_token).await;
    let other_session = sign_in(&auth, "admin@example.test").await;
    let hash = auth.hash_password_for_tests(PASSWORD).await;
    User::insert(
        &db,
        CreateUserInput {
            username: "member".into(),
            email: Some("member@example.test".into()),
            password_hash: hash,
            role: "member".into(),
            display_name: Some("Member".into()),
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
    let member_session = sign_in(&auth, "member@example.test").await;

    let (_, pub_key) = generate_signing_keypair("release-2026-test", None, None).unwrap();
    let trust_file = temp.path().join("trust.json");
    std::fs::write(
        &trust_file,
        serde_json::to_vec(&TrustStore {
            schema_version: SCHEMA_VERSION,
            keys: vec![pub_key],
        })
        .unwrap(),
    )
    .unwrap();

    let opt = temp.path().join("opt");
    std::fs::create_dir_all(opt.join("releases/0.5.0")).unwrap();
    std::fs::create_dir_all(opt.join("releases/0.6.0")).unwrap();
    std::fs::write(opt.join("releases/0.5.0/librarian"), b"v5").unwrap();
    std::fs::write(opt.join("releases/0.6.0/librarian"), b"v6").unwrap();
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink("releases/0.6.0", opt.join("current")).unwrap();
        std::os::unix::fs::symlink("releases/0.5.0", opt.join("previous")).unwrap();
    }

    let manifest_sha256 = "a".repeat(64);
    let now = Utc::now();
    let verified_release = ReleaseInfo {
        tag: "v9.0.0".into(),
        version: "9.0.0".into(),
        name: Some("v9.0.0".into()),
        published_at: Some(now.to_rfc3339()),
        url: format!("https://github.com/{DEFAULT_REPOSITORY}/releases/tag/v9.0.0"),
        notes: Some("Release notes".into()),
        prerelease: false,
        assets: vec![
            AssetInfo {
                name: "librarian-9.0.0-linux-x86_64.tar.gz".into(),
                size: 1024,
                url: format!(
                    "https://github.com/{DEFAULT_REPOSITORY}/releases/download/v9.0.0/librarian-9.0.0-linux-x86_64.tar.gz"
                ),
            },
            AssetInfo {
                name: MANIFEST_ASSET.into(),
                size: 512,
                url: format!(
                    "https://github.com/{DEFAULT_REPOSITORY}/releases/download/v9.0.0/{MANIFEST_ASSET}"
                ),
            },
            AssetInfo {
                name: MANIFEST_SIG_ASSET.into(),
                size: 256,
                url: format!(
                    "https://github.com/{DEFAULT_REPOSITORY}/releases/download/v9.0.0/{MANIFEST_SIG_ASSET}"
                ),
            },
        ],
        verified: Some(VerifiedReleaseMetadata {
            manifest_sha256: manifest_sha256.clone(),
            signing_key_id: "release-2026-test".into(),
            manifest_sequence: 900,
            manifest_issued_at: (now - chrono::Duration::minutes(5)).to_rfc3339(),
            manifest_expires_at: (now + chrono::Duration::days(30)).to_rfc3339(),
            signed_channel: "stable".into(),
            artifact_name: "librarian-9.0.0-linux-x86_64.tar.gz".into(),
            artifact_size: 1024,
            artifact_sha256: "b".repeat(64),
        }),
    };
    let record = CheckRecord {
        repository: Some(DEFAULT_REPOSITORY.into()),
        last_checked_at: Some(now.to_rfc3339()),
        catalogue: Catalogue {
            newest_stable: Some(verified_release.clone()),
            newest_any: Some(verified_release),
            newest_tv: None,
        },
        ..Default::default()
    };
    AppSetting::insert(
        &db,
        CreateAppSettingInput {
            key: SETTING_STATE.into(),
            value: serde_json::to_string(&record).unwrap(),
            description: Some("test fixture".into()),
            category: SETTING_CATEGORY.into(),
        },
    )
    .await
    .unwrap();

    let handoff_dir = temp.path().join("updates");
    let updater = Updater::new_for_tests(
        services.clone(),
        BuildFacts {
            debug_assertions: false,
            dev_env: false,
            in_docker: false,
            embeds_web: true,
            exe_path: Some(opt.join("releases/0.6.0/librarian")),
            os: "linux",
            arch: "x86_64",
            tui: false,
        },
        DEFAULT_REPOSITORY.into(),
        trust_file,
        ManagedConfig {
            mode: ManagedMode::Systemd,
            handoff_dir: handoff_dir.clone(),
            release_prefix: opt,
            allow_writable_exe_in_tests: true,
        },
    );

    let schema = Schema::build(Queries::default(), Mutations::default(), EmptySubscription)
        .data(db)
        .data(auth.clone())
        .data(services.clone())
        .data(updater.clone())
        .finish();

    Fixture {
        _temp: temp,
        _services: services,
        auth,
        _updater: updater,
        schema,
        admin,
        admin_session,
        other_session,
        member_session,
        manifest_sha256,
        handoff_dir,
    }
}

async fn run(f: &Fixture, session: &Session, document: &str, variables: Value) -> Response {
    let authority = SessionAuthority(session.0.clone());
    f.schema
        .execute(
            Request::new(document)
                .variables(async_graphql::Variables::from_json(variables))
                .data(AuthUser::from(session.0.clone()))
                .data(authority.subject())
                .data(authority),
        )
        .await
}

fn error_code(response: &Response) -> Option<String> {
    response.errors.first().and_then(|error| {
        error
            .extensions
            .as_ref()
            .and_then(|ext| ext.get("code"))
            .map(|code| code.to_string().trim_matches('"').to_string())
    })
}

async fn enrol(f: &Fixture) -> Vec<String> {
    let enrollment = f
        .auth
        .begin_two_factor(&f.admin.id, PASSWORD)
        .await
        .unwrap();
    f.auth
        .confirm_two_factor(&f.admin.id, &totp(&enrollment.secret, 0))
        .await
        .unwrap()
}

async fn verify(f: &Fixture, action: &str, target: &str, code: &str) -> String {
    let begin_res = run(
        f,
        &f.admin_session,
        BEGIN,
        json!({ "input": { "action": action, "targetIds": [target] } }),
    )
    .await;
    assert!(begin_res.errors.is_empty(), "{begin_res:?}");
    let begin_data = begin_res.data.into_json().unwrap()["beginProtectedAction"].clone();
    assert_eq!(begin_data["success"], true, "{begin_data}");
    let confirm_res = run(
        f,
        &f.admin_session,
        CONFIRM,
        json!({ "input": {
            "challengeToken": begin_data["challengeToken"],
            "code": code,
            "confirmAffectedCount": 1
        } }),
    )
    .await;
    assert!(confirm_res.errors.is_empty(), "{confirm_res:?}");
    let proof_data = confirm_res.data.into_json().unwrap()["confirmProtectedAction"].clone();
    assert_eq!(proof_data["success"], true, "{proof_data}");
    proof_data["verification"].as_str().unwrap().to_string()
}

#[tokio::test]
async fn update_and_rollback_require_admin_and_exact_session_2fa_proof() {
    let f = fixture().await;
    let codes = enrol(&f).await;

    // Non-admin is forbidden from status, upgrade, rollback, and cancel.
    for (doc, vars) in [
        (STATUS, json!({})),
        (
            UPGRADE,
            json!({ "v": "9.0.0", "sha": f.manifest_sha256, "ver": null }),
        ),
        (ROLLBACK, json!({ "v": "0.5.0", "ver": null })),
        (CANCEL, json!({})),
    ] {
        let resp = run(&f, &f.member_session, doc, vars).await;
        assert!(!resp.errors.is_empty(), "member must be refused: {doc}");
    }

    // Direct admin call without verification proof fails closed.
    let resp = run(
        &f,
        &f.admin_session,
        UPGRADE,
        json!({ "v": "9.0.0", "sha": f.manifest_sha256, "ver": null }),
    )
    .await;
    assert_eq!(error_code(&resp).as_deref(), Some("VERIFICATION_REQUIRED"));

    // Proof bound to 9.0.0@manifest_sha256 cannot be used for a different manifest digest or another session.
    let target = upgrade_step_up_target("9.0.0", &f.manifest_sha256);
    let proof = verify(&f, "UPGRADE_SERVER", &target, &codes[0]).await;

    let wrong_digest = run(
        &f,
        &f.admin_session,
        UPGRADE,
        json!({ "v": "9.0.0", "sha": "c".repeat(64), "ver": proof }),
    )
    .await;
    assert_eq!(
        error_code(&wrong_digest).as_deref(),
        Some("VERIFICATION_REQUIRED")
    );

    // Another session of the same admin voids the proof.
    let other_sess = run(
        &f,
        &f.other_session,
        UPGRADE,
        json!({ "v": "9.0.0", "sha": f.manifest_sha256, "ver": proof }),
    )
    .await;
    assert_eq!(
        error_code(&other_sess).as_deref(),
        Some("VERIFICATION_REQUIRED")
    );
    // Original session can no longer use the voided proof.
    let after_void = run(
        &f,
        &f.admin_session,
        UPGRADE,
        json!({ "v": "9.0.0", "sha": f.manifest_sha256, "ver": proof }),
    )
    .await;
    assert_eq!(
        error_code(&after_void).as_deref(),
        Some("VERIFICATION_REQUIRED")
    );
}

#[cfg(unix)]
#[tokio::test]
async fn verified_rollback_writes_handoff_blocks_concurrent_requests_and_supports_cancel() {
    let f = fixture().await;
    let codes = enrol(&f).await;

    let status_res = run(&f, &f.admin_session, STATUS, json!({})).await;
    assert!(status_res.errors.is_empty(), "{status_res:?}");
    let status_data = status_res.data.into_json().unwrap()["serverUpdateStatus"].clone();
    assert_eq!(status_data["trustConfigured"], true);
    assert_eq!(status_data["managedMode"], "systemd");
    assert_eq!(status_data["canRollback"], true);
    assert_eq!(status_data["previousVersion"], "0.5.0");

    // Wrong rollback version is refused during step-up begin.
    let bad_begin = run(
        &f,
        &f.admin_session,
        BEGIN,
        json!({ "input": { "action": "ROLLBACK_SERVER", "targetIds": ["0.4.0"] } }),
    )
    .await;
    assert_eq!(
        bad_begin.data.into_json().unwrap()["beginProtectedAction"]["success"],
        false
    );

    let proof = verify(&f, "ROLLBACK_SERVER", "0.5.0", &codes[0]).await;
    let rb = run(
        &f,
        &f.admin_session,
        ROLLBACK,
        json!({ "v": "0.5.0", "ver": proof }),
    )
    .await;
    assert!(rb.errors.is_empty(), "{rb:?}");
    assert_eq!(
        rb.data.into_json().unwrap()["rollbackServer"]["success"],
        true
    );
    assert!(f.handoff_dir.join("handoff/request.json").is_file());

    // Replaying the spent proof is refused.
    let replay = run(
        &f,
        &f.admin_session,
        ROLLBACK,
        json!({ "v": "0.5.0", "ver": proof }),
    )
    .await;
    assert_eq!(
        error_code(&replay).as_deref(),
        Some("VERIFICATION_REQUIRED")
    );

    // Concurrent begin while rollback is queued is refused.
    let concurrent = run(
        &f,
        &f.admin_session,
        BEGIN,
        json!({ "input": { "action": "ROLLBACK_SERVER", "targetIds": ["0.5.0"] } }),
    )
    .await;
    assert_eq!(
        concurrent.data.into_json().unwrap()["beginProtectedAction"]["success"],
        false
    );

    // Cancellation before switch writes cancel marker.
    let cancelled = run(&f, &f.admin_session, CANCEL, json!({})).await;
    assert!(cancelled.errors.is_empty(), "{cancelled:?}");
    assert_eq!(
        cancelled.data.into_json().unwrap()["cancelServerUpgrade"]["success"],
        true
    );
}
