//! Recent two-factor proof for high-impact media actions (design.md Q168, issue #65), through
//! the real schema roots, real sessions and real ORM rows in a temporary SQLite database. No
//! network, real media or real accounts: the library paths are fixtures and nothing is deleted
//! (the fixture has no scan service, so an accepted action stops right after the guard).
use std::sync::Arc;

use async_graphql::{EmptySubscription, MergedObject, Request, Response, Schema};
use hmac::{Hmac, KeyInit, Mac};
use serde_json::{Value, json};
use time::OffsetDateTime;

use super::{LibraryScanMutations, ProtectedActionMutations};
use crate::db::Database;
use crate::graphql::entities::{
    CreateLibraryInput, CreateLibraryScanIssueInput, CreateLibraryScanRunInput,
    CreateMediaFileInput, CreateUserInput, Library, LibraryMutations, LibraryQueries,
    LibraryScanIssue, LibraryScanRun, MediaFile, UpdateLibraryInput, User,
};
use crate::services::auth::{AuthConfig, AuthService, RegisterInput, SignIn};
use crate::services::graphql::auth::AuthUser;
use crate::services::graphql::policy::{AppEntityPolicy, AppFieldPolicy};
use crate::services::graphql::row_policy::OwnershipRowPolicy;
use crate::services::graphql::session_authority::SessionAuthority;
use crate::services::sources::encryption::CredentialEncryption;
use crate::services::sources::service::SourcesServiceConfig;
use crate::services::{DatabaseServiceConfig, ServicesManager};

const PASSWORD: &str = "test-only-password";
const BEGIN: &str = "mutation($input:BeginProtectedActionInput!){beginProtectedAction(input:$input){success error challengeToken action targetCount affectedCount recoverable expiresIn}}";
const CONFIRM: &str = "mutation($input:ConfirmProtectedActionInput!){confirmProtectedAction(input:$input){success error verification affectedCount expiresIn}}";
const CANCEL: &str =
    "mutation($token:String!){cancelProtectedAction(input:{token:$token}){success cancelled}}";
const DELETE: &str = "mutation($id:String!,$v:String){deleteMediaFileFromDisk(mediaFileId:$id,verification:$v){success reason}}";
const TRASH: &str = "mutation($id:String!,$v:String){trashDuplicateScanIssue(issueId:$id,verification:$v){success message}}";
const SETTLE: &str = "mutation($id:String!,$v:String){settleDuplicateScanIssues(libraryId:$id,verification:$v){success message}}";
const ENABLE: &str = "mutation($id:String!,$v:String){enableLibraryAutoResolveDuplicates(libraryId:$id,verification:$v){id autoResolveDuplicates}}";
const UPDATE_LIBRARY: &str = "mutation($id:String!,$input:UpdateLibraryInput!){updateLibrary(id:$id,input:$input){success error library{id name autoResolveDuplicates}}}";
const UPDATE_LIBRARIES: &str = "mutation($id:String!,$input:UpdateLibraryInput!){updateLibraries(where:{id:{eq:$id}},input:$input){success error affectedCount}}";
const CREATE_LIBRARY: &str = "mutation($input:CreateLibraryInput!){createLibrary(input:$input){success error library{id autoResolveDuplicates}}}";

#[derive(Default, MergedObject)]
struct Queries(LibraryQueries);
#[derive(Default, MergedObject)]
struct Mutations(
    ProtectedActionMutations,
    LibraryScanMutations,
    LibraryMutations,
);

/// A signed-in session, as the HTTP handler puts it on a request.
#[derive(Clone)]
struct Session(agql_auth::AuthUser);

struct Fixture {
    _temp: tempfile::TempDir,
    _services: Arc<ServicesManager>,
    db: Database,
    auth: Arc<AuthService>,
    schema: Schema<Queries, Mutations, EmptySubscription>,
    admin: User,
    admin_session: Session,
    /// The same administrator signed in on a second device.
    other_session: Session,
    member_session: Session,
    library: Library,
    run: LibraryScanRun,
    file: MediaFile,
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

async fn fixture() -> Fixture {
    let temp = tempfile::tempdir().unwrap();
    let services = ServicesManager::builder()
        .add_service(DatabaseServiceConfig {
            database_url: format!("sqlite://{}", temp.path().join("protected.db").display()),
            connect_timeout: std::time::Duration::from_secs(5),
        })
        .add_service(AuthConfig::for_tests())
        .add_service(SourcesServiceConfig::with_key(
            CredentialEncryption::generate_key(),
        ))
        .start()
        .await
        .unwrap();
    let auth = services.get_auth().await.unwrap();
    let mut db = services.get_database().await.unwrap().pool().clone();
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
            username: "sam".into(),
            email: Some("sam@example.test".into()),
            password_hash: hash,
            role: "member".into(),
            display_name: Some("Sam".into()),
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
    let member_session = sign_in(&auth, "sam@example.test").await;

    let library = Library::insert(
        &db,
        CreateLibraryInput {
            user_id: admin.id.clone(),
            name: "Fixture films".into(),
            path: "/fixture/films".into(),
            library_type: "movies".into(),
            icon: None,
            color: None,
            auto_scan: false,
            auto_organize: false,
            auto_resolve_duplicates: None,
            naming_pattern: String::new(),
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
    .await
    .unwrap();
    let run = LibraryScanRun::insert(
        &db,
        CreateLibraryScanRunInput {
            user_id: admin.id.clone(),
            library_id: library.id.clone(),
            status: "completed".into(),
            current_stage: "done".into(),
            stage_processed: None,
            stage_total: None,
            last_activity_at: None,
            stage_timings: None,
            started_at: None,
            finished_at: None,
            discovered_count: 0,
            existing_count: 0,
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
            summary: None,
            error_code: None,
        },
    )
    .await
    .unwrap();
    let file = media_file(&db, &library, "/fixture/films/Film (2020).mkv").await;

    let schema = Schema::build(Queries::default(), Mutations::default(), EmptySubscription)
        .extension(graphql_orm::graphql::input_validation::GeneratedInputValidation)
        .data(db.clone())
        .data(auth.clone())
        .data(services.clone())
        .finish();
    Fixture {
        _temp: temp,
        _services: services,
        db,
        auth,
        schema,
        admin,
        admin_session,
        other_session,
        member_session,
        library,
        run,
        file,
    }
}

async fn media_file(db: &Database, library: &Library, path: &str) -> MediaFile {
    MediaFile::insert(
        db,
        CreateMediaFileInput {
            library_id: Some(library.id.clone()),
            episode_id: None,
            movie_id: None,
            track_id: None,
            chapter_id: None,
            path: path.into(),
            relative_path: None,
            original_name: None,
            size: 4,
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
            added_at: "2026-12-01T00:00:00Z".into(),
            analyzed_at: None,
            file_modified_at: None,
            match_type: None,
            matched_by_user_id: None,
            match_confirmed_at: None,
            quality_status: None,
            picture_crop: None,
            storyboard: None,
            previews_checked_at: None,
        },
    )
    .await
    .unwrap()
}

async fn duplicate(f: &Fixture) -> LibraryScanIssue {
    LibraryScanIssue::insert(
        &f.db,
        CreateLibraryScanIssueInput {
            user_id: f.admin.id.clone(),
            scan_run_id: f.run.id.clone(),
            library_id: f.library.id.clone(),
            media_file_id: Some(f.file.id.clone()),
            stage: "DUPLICATES".into(),
            issue_code: "BYTE_IDENTICAL_DUPLICATE".into(),
            severity: "warning".into(),
            message: "Identical copy".into(),
            remediation: None,
            details_json: None,
            occurrence_count: 1,
            read_at: None,
            resolved_at: None,
            resolution: None,
        },
    )
    .await
    .unwrap()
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

fn data(response: &Response) -> Value {
    assert!(response.errors.is_empty(), "{response:?}");
    response.data.clone().into_json().unwrap()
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

/// The guard let the request through: the fixture's missing scan service is what stops it.
fn passed_the_guard(response: &Response) -> bool {
    response
        .errors
        .iter()
        .any(|error| error.message.contains("Library scan service not available"))
}

/// RFC 6238 with the defaults agql-auth uses (SHA-1, six digits, 30 seconds).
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

/// Turn on the administrator's two-factor sign-in: its secret and recovery codes.
async fn enrol(f: &Fixture) -> (String, Vec<String>) {
    let enrollment = f
        .auth
        .begin_two_factor(&f.admin.id, PASSWORD)
        .await
        .unwrap();
    let codes = f
        .auth
        .confirm_two_factor(&f.admin.id, &totp(&enrollment.secret, 0))
        .await
        .unwrap();
    (enrollment.secret, codes)
}

async fn begin(f: &Fixture, session: &Session, action: &str, targets: &[&str]) -> Value {
    data(
        &run(
            f,
            session,
            BEGIN,
            json!({ "input": { "action": action, "targetIds": targets } }),
        )
        .await,
    )["beginProtectedAction"]
        .clone()
}

async fn confirm(
    f: &Fixture,
    session: &Session,
    challenge: &Value,
    code: &str,
    count: i64,
) -> Value {
    data(
        &run(
            f,
            session,
            CONFIRM,
            json!({ "input": {
                "challengeToken": challenge["challengeToken"],
                "code": code,
                "confirmAffectedCount": count,
            } }),
        )
        .await,
    )["confirmProtectedAction"]
        .clone()
}

/// Begin and confirm with a recovery code; returns the verification.
async fn verify(f: &Fixture, action: &str, targets: &[&str], code: &str) -> String {
    let challenge = begin(f, &f.admin_session, action, targets).await;
    assert_eq!(challenge["success"], true, "{challenge}");
    let count = challenge["affectedCount"].as_i64().unwrap();
    let proof = confirm(f, &f.admin_session, &challenge, code, count).await;
    assert_eq!(proof["success"], true, "{proof}");
    proof["verification"].as_str().unwrap().to_string()
}

#[tokio::test]
async fn a_direct_api_call_without_verification_is_refused_before_anything_happens() {
    let f = fixture().await;
    enrol(&f).await;
    for (document, id) in [
        (DELETE, f.file.id.clone()),
        (TRASH, duplicate(&f).await.id),
        (SETTLE, f.library.id.clone()),
    ] {
        for verification in [Value::Null, json!(""), json!("made-up-token")] {
            let response = run(
                &f,
                &f.admin_session,
                document,
                json!({ "id": id, "v": verification }),
            )
            .await;
            assert_eq!(
                error_code(&response).as_deref(),
                Some("VERIFICATION_REQUIRED"),
                "{response:?}"
            );
        }
    }
    // Nothing was touched.
    assert!(
        MediaFile::get(f.db.pool(), &f.file.id)
            .await
            .unwrap()
            .is_some()
    );
}

#[tokio::test]
async fn an_authenticator_code_verifies_one_action_on_named_targets_once() {
    let f = fixture().await;
    let (secret, _) = enrol(&f).await;
    let challenge = begin(
        &f,
        &f.admin_session,
        "DELETE_MEDIA_FILE_FROM_DISK",
        &[&f.file.id],
    )
    .await;
    assert_eq!(challenge["success"], true, "{challenge}");
    assert_eq!(challenge["affectedCount"], 1);
    assert_eq!(challenge["recoverable"], false);
    // The enrolment used this step's code; the next step's is accepted once.
    let code = totp(&secret, 1);
    let proof = confirm(&f, &f.admin_session, &challenge, &code, 1).await;
    assert_eq!(proof["success"], true, "{proof}");
    let verification = proof["verification"].as_str().unwrap();
    assert_ne!(Some(verification), challenge["challengeToken"].as_str());

    // The same code can't verify again (TOTP replay), nor the spent challenge.
    let again = begin(
        &f,
        &f.admin_session,
        "DELETE_MEDIA_FILE_FROM_DISK",
        &[&f.file.id],
    )
    .await;
    let replayed = confirm(&f, &f.admin_session, &again, &code, 1).await;
    assert_eq!(replayed["success"], false, "{replayed}");
    let respent = confirm(&f, &f.admin_session, &challenge, &totp(&secret, -1), 1).await;
    assert_eq!(respent["success"], false, "{respent}");

    // Another target or another action is not covered; the proof survives that.
    let other = media_file(&f.db, &f.library, "/fixture/films/Other.mkv").await;
    let response = run(
        &f,
        &f.admin_session,
        DELETE,
        json!({ "id": other.id, "v": verification }),
    )
    .await;
    assert_eq!(
        error_code(&response).as_deref(),
        Some("VERIFICATION_REQUIRED")
    );

    let response = run(
        &f,
        &f.admin_session,
        DELETE,
        json!({ "id": f.file.id, "v": verification }),
    )
    .await;
    assert!(passed_the_guard(&response), "{response:?}");
    // Replay of the spent proof.
    let response = run(
        &f,
        &f.admin_session,
        DELETE,
        json!({ "id": f.file.id, "v": verification }),
    )
    .await;
    assert_eq!(
        error_code(&response).as_deref(),
        Some("VERIFICATION_REQUIRED")
    );
}

#[tokio::test]
async fn a_recovery_code_verifies_once() {
    let f = fixture().await;
    let (_, codes) = enrol(&f).await;
    verify(&f, "DELETE_MEDIA_FILE_FROM_DISK", &[&f.file.id], &codes[0]).await;
    let challenge = begin(
        &f,
        &f.admin_session,
        "DELETE_MEDIA_FILE_FROM_DISK",
        &[&f.file.id],
    )
    .await;
    let reused = confirm(&f, &f.admin_session, &challenge, &codes[0], 1).await;
    assert_eq!(reused["success"], false, "{reused}");
    assert_eq!(reused["error"], "That code didn't work");
    let user = User::get(f.db.pool(), &f.admin.id).await.unwrap().unwrap();
    assert_eq!(user.recovery_codes_remaining, codes.len() as i32 - 1);
}

#[tokio::test]
async fn the_proof_belongs_to_the_session_that_verified() {
    let f = fixture().await;
    let (_, codes) = enrol(&f).await;
    let verification = verify(&f, "DELETE_MEDIA_FILE_FROM_DISK", &[&f.file.id], &codes[0]).await;
    // The same administrator on another device: refused, and the leaked proof is void.
    let response = run(
        &f,
        &f.other_session,
        DELETE,
        json!({ "id": f.file.id, "v": verification }),
    )
    .await;
    assert_eq!(
        error_code(&response).as_deref(),
        Some("VERIFICATION_REQUIRED")
    );
    let response = run(
        &f,
        &f.admin_session,
        DELETE,
        json!({ "id": f.file.id, "v": verification }),
    )
    .await;
    assert_eq!(
        error_code(&response).as_deref(),
        Some("VERIFICATION_REQUIRED")
    );

    // A challenge can't be finished from another session either.
    let challenge = begin(
        &f,
        &f.admin_session,
        "DELETE_MEDIA_FILE_FROM_DISK",
        &[&f.file.id],
    )
    .await;
    let stolen = confirm(&f, &f.other_session, &challenge, &codes[1], 1).await;
    assert_eq!(stolen["success"], false, "{stolen}");
}

#[tokio::test]
async fn an_ended_session_or_expired_proof_is_refused() {
    let f = fixture().await;
    let (_, codes) = enrol(&f).await;
    let verification = verify(&f, "DELETE_MEDIA_FILE_FROM_DISK", &[&f.file.id], &codes[0]).await;
    f.auth.expire_protected_actions();
    let response = run(
        &f,
        &f.admin_session,
        DELETE,
        json!({ "id": f.file.id, "v": verification }),
    )
    .await;
    assert_eq!(
        error_code(&response).as_deref(),
        Some("VERIFICATION_REQUIRED")
    );

    // An expired challenge can't be confirmed.
    let challenge = begin(
        &f,
        &f.admin_session,
        "DELETE_MEDIA_FILE_FROM_DISK",
        &[&f.file.id],
    )
    .await;
    f.auth.expire_protected_actions();
    let late = confirm(&f, &f.admin_session, &challenge, &codes[1], 1).await;
    assert_eq!(late["success"], false, "{late}");

    // Changing the password ends every session: a proof from before is refused.
    let verification = verify(&f, "DELETE_MEDIA_FILE_FROM_DISK", &[&f.file.id], &codes[2]).await;
    f.auth
        .change_password(&f.admin.id, PASSWORD, "another-test-only-password")
        .await
        .unwrap();
    let response = run(
        &f,
        &f.admin_session,
        DELETE,
        json!({ "id": f.file.id, "v": verification }),
    )
    .await;
    assert_eq!(
        error_code(&response).as_deref(),
        Some("VERIFICATION_REQUIRED")
    );
}

#[tokio::test]
async fn cancelling_ends_a_challenge_or_a_proof() {
    let f = fixture().await;
    let (_, codes) = enrol(&f).await;
    let challenge = begin(
        &f,
        &f.admin_session,
        "DELETE_MEDIA_FILE_FROM_DISK",
        &[&f.file.id],
    )
    .await;
    // Only the session that holds it can cancel it.
    let foreign = data(
        &run(
            &f,
            &f.other_session,
            CANCEL,
            json!({ "token": challenge["challengeToken"] }),
        )
        .await,
    );
    assert_eq!(foreign["cancelProtectedAction"]["cancelled"], false);
    let cancelled = data(
        &run(
            &f,
            &f.admin_session,
            CANCEL,
            json!({ "token": challenge["challengeToken"] }),
        )
        .await,
    );
    assert_eq!(cancelled["cancelProtectedAction"]["cancelled"], true);
    let late = confirm(&f, &f.admin_session, &challenge, &codes[0], 1).await;
    assert_eq!(late["success"], false, "{late}");

    let verification = verify(&f, "DELETE_MEDIA_FILE_FROM_DISK", &[&f.file.id], &codes[1]).await;
    data(
        &run(
            &f,
            &f.admin_session,
            CANCEL,
            json!({ "token": verification }),
        )
        .await,
    );
    let response = run(
        &f,
        &f.admin_session,
        DELETE,
        json!({ "id": f.file.id, "v": verification }),
    )
    .await;
    assert_eq!(
        error_code(&response).as_deref(),
        Some("VERIFICATION_REQUIRED")
    );
}

#[tokio::test]
async fn wrong_codes_and_counts_are_refused_and_limited() {
    let f = fixture().await;
    let (_, codes) = enrol(&f).await;
    let second = media_file(&f.db, &f.library, "/fixture/films/Second.mkv").await;
    let challenge = begin(
        &f,
        &f.admin_session,
        "DELETE_MEDIA_FILE_FROM_DISK",
        &[&f.file.id, &second.id],
    )
    .await;
    assert_eq!(challenge["affectedCount"], 2);
    // The explicit bulk confirmation: the count must be typed back exactly.
    let miscounted = confirm(&f, &f.admin_session, &challenge, &codes[0], 1).await;
    assert_eq!(
        miscounted["error"],
        crate::services::protected_actions::COUNT_MISMATCH_MESSAGE
    );
    // A miscount neither spends the code nor the challenge.
    for _ in 0..crate::services::protected_actions::MAX_ATTEMPTS {
        let wrong = confirm(&f, &f.admin_session, &challenge, "zzzzz-zzzzz", 2).await;
        assert_eq!(wrong["success"], false, "{wrong}");
    }
    // Dropped after the limit, even with a right code now.
    let late = confirm(&f, &f.admin_session, &challenge, &codes[0], 2).await;
    assert_eq!(late["success"], false, "{late}");
    let user = User::get(f.db.pool(), &f.admin.id).await.unwrap().unwrap();
    assert_eq!(user.recovery_codes_remaining, codes.len() as i32);
}

#[tokio::test]
async fn only_administrators_with_two_factor_sign_in_can_verify() {
    let f = fixture().await;
    let response = run(
        &f,
        &f.member_session,
        BEGIN,
        json!({ "input": { "action": "DELETE_MEDIA_FILE_FROM_DISK", "targetIds": [f.file.id] } }),
    )
    .await;
    assert_eq!(error_code(&response).as_deref(), Some("FORBIDDEN"));

    let challenge = begin(
        &f,
        &f.admin_session,
        "DELETE_MEDIA_FILE_FROM_DISK",
        &[&f.file.id],
    )
    .await;
    assert_eq!(challenge["success"], false);
    assert_eq!(
        challenge["error"],
        crate::services::protected_actions::TWO_FACTOR_REQUIRED_MESSAGE
    );

    // Without a signed-in session (an internal caller), nothing can be verified.
    let response = f
        .schema
        .execute(
            Request::new(BEGIN)
                .variables(async_graphql::Variables::from_json(json!({ "input": {
                    "action": "DELETE_MEDIA_FILE_FROM_DISK", "targetIds": [f.file.id]
                } })))
                .data(AuthUser::system_admin()),
        )
        .await;
    assert_eq!(
        error_code(&response).as_deref(),
        Some("VERIFICATION_REQUIRED")
    );
}

#[tokio::test]
async fn targets_are_checked_and_bounded_when_verifying() {
    let f = fixture().await;
    enrol(&f).await;
    let missing = begin(
        &f,
        &f.admin_session,
        "DELETE_MEDIA_FILE_FROM_DISK",
        &["no-such-file"],
    )
    .await;
    assert_eq!(missing["success"], false, "{missing}");
    let ids: Vec<String> = (0..=crate::services::protected_actions::MAX_TARGETS)
        .map(|n| format!("file-{n}"))
        .collect();
    let refs: Vec<&str> = ids.iter().map(String::as_str).collect();
    let too_many = begin(&f, &f.admin_session, "DELETE_MEDIA_FILE_FROM_DISK", &refs).await;
    assert_eq!(
        too_many["error"],
        crate::services::protected_actions::TOO_MANY_MESSAGE
    );
    let none = begin(&f, &f.admin_session, "SETTLE_DUPLICATES", &[&f.library.id]).await;
    assert_eq!(none["success"], false, "{none}");
    // A file that is not a duplicate issue can't be trashed through this action.
    let wrong_kind = begin(&f, &f.admin_session, "TRASH_DUPLICATE", &[&f.file.id]).await;
    assert_eq!(wrong_kind["success"], false, "{wrong_kind}");
}

#[tokio::test]
async fn trashing_duplicates_spends_one_target_per_issue() {
    let f = fixture().await;
    let (_, codes) = enrol(&f).await;
    let first = duplicate(&f).await;
    let second = duplicate(&f).await;
    let third = duplicate(&f).await;
    let challenge = begin(
        &f,
        &f.admin_session,
        "TRASH_DUPLICATE",
        &[&first.id, &second.id],
    )
    .await;
    assert_eq!(challenge["recoverable"], true);
    let proof = confirm(&f, &f.admin_session, &challenge, &codes[0], 2).await;
    let verification = proof["verification"].as_str().unwrap();
    for issue in [&first, &second] {
        let response = run(
            &f,
            &f.admin_session,
            TRASH,
            json!({ "id": issue.id, "v": verification }),
        )
        .await;
        assert!(passed_the_guard(&response), "{response:?}");
    }
    // Not named, so not covered — and the proof is used up anyway.
    let response = run(
        &f,
        &f.admin_session,
        TRASH,
        json!({ "id": third.id, "v": verification }),
    )
    .await;
    assert_eq!(
        error_code(&response).as_deref(),
        Some("VERIFICATION_REQUIRED")
    );
}

#[tokio::test]
async fn settling_refuses_more_duplicates_than_were_confirmed() {
    let f = fixture().await;
    let (_, codes) = enrol(&f).await;
    duplicate(&f).await;
    let verification = verify(&f, "SETTLE_DUPLICATES", &[&f.library.id], &codes[0]).await;
    // A scan found another duplicate meanwhile.
    duplicate(&f).await;
    let response = run(
        &f,
        &f.admin_session,
        SETTLE,
        json!({ "id": f.library.id, "v": verification }),
    )
    .await;
    assert_eq!(
        error_code(&response).as_deref(),
        Some("VERIFICATION_REQUIRED")
    );
    assert!(
        response.errors[0]
            .message
            .contains("More items are affected"),
        "{response:?}"
    );

    let verification = verify(&f, "SETTLE_DUPLICATES", &[&f.library.id], &codes[1]).await;
    let response = run(
        &f,
        &f.admin_session,
        SETTLE,
        json!({ "id": f.library.id, "v": verification }),
    )
    .await;
    assert!(passed_the_guard(&response), "{response:?}");
}

#[tokio::test]
async fn target_permissions_are_checked_again_when_applied() {
    let f = fixture().await;
    let (_, codes) = enrol(&f).await;
    let issue = duplicate(&f).await;
    let verification = verify(&f, "TRASH_DUPLICATE", &[&issue.id], &codes[0]).await;
    // Settled by someone else meanwhile: refused before the proof is looked at.
    LibraryScanIssue::update_by_id(
        &f.db,
        &issue.id,
        crate::graphql::entities::UpdateLibraryScanIssueInput {
            resolved_at: Some(Some("2026-12-16T00:00:00Z".into())),
            resolution: Some(Some("Kept both copies".into())),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let response = run(
        &f,
        &f.admin_session,
        TRASH,
        json!({ "id": issue.id, "v": verification }),
    )
    .await;
    assert!(
        response.errors[0].message.contains("already settled"),
        "{response:?}"
    );

    // A file gone since verifying is refused by the target check, not deleted.
    let verification = verify(&f, "DELETE_MEDIA_FILE_FROM_DISK", &[&f.file.id], &codes[1]).await;
    MediaFile::delete_by_id(&f.db, &f.file.id).await.unwrap();
    let response = run(
        &f,
        &f.admin_session,
        DELETE,
        json!({ "id": f.file.id, "v": verification }),
    )
    .await;
    assert!(
        response.errors[0].message.contains("access denied"),
        "{response:?}"
    );
}

// --- Unattended duplicate settling (`Library.autoResolveDuplicates`) --------------------------

async fn settling_on(f: &Fixture, library_id: &str) -> Option<bool> {
    Library::get(f.db.pool(), &library_id.to_string())
        .await
        .unwrap()
        .unwrap()
        .auto_resolve_duplicates
}

/// A generic write was refused: a top-level error or an unsuccessful payload.
fn refused(response: &Response, field: &str) -> bool {
    !response.errors.is_empty()
        || response.data.clone().into_json().unwrap()[field]["success"] == json!(false)
}

#[tokio::test]
async fn generic_library_writes_cannot_newly_turn_on_duplicate_settling() {
    let f = fixture().await;
    enrol(&f).await;
    let id = f.library.id.clone();
    let member_library = Library::insert(
        &f.db,
        CreateLibraryInput {
            user_id: f.member_session.0.user_id.clone(),
            name: "Member films".into(),
            path: "/fixture/member-films".into(),
            library_type: "movies".into(),
            icon: None,
            color: None,
            auto_scan: false,
            auto_organize: false,
            auto_resolve_duplicates: None,
            naming_pattern: String::new(),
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
    .await
    .unwrap();
    for (session, owned_id) in [
        (&f.admin_session, &f.library.id),
        (&f.member_session, &member_library.id),
    ] {
        for input in [
            json!({ "autoResolveDuplicates": true }),
            json!({ "autoResolveDuplicates": true, "name": "Renamed" }),
        ] {
            let one = run(
                &f,
                session,
                UPDATE_LIBRARY,
                json!({ "id": owned_id, "input": input }),
            )
            .await;
            assert!(refused(&one, "updateLibrary"), "{one:?}");
            let many = run(
                &f,
                session,
                UPDATE_LIBRARIES,
                json!({ "id": owned_id, "input": input }),
            )
            .await;
            assert!(refused(&many, "updateLibraries"), "{many:?}");
        }
    }
    // A member targeting another user's library cannot update it via single or bulk writes
    // (row-visibility filtering yields 0 visible rows on bulk updates without leaking existence).
    let cross_one = run(
        &f,
        &f.member_session,
        UPDATE_LIBRARY,
        json!({ "id": id, "input": { "autoResolveDuplicates": true } }),
    )
    .await;
    assert!(refused(&cross_one, "updateLibrary"), "{cross_one:?}");
    let cross_many = run(
        &f,
        &f.member_session,
        UPDATE_LIBRARIES,
        json!({ "id": id, "input": { "autoResolveDuplicates": true } }),
    )
    .await;
    assert!(
        refused(&cross_many, "updateLibraries")
            || data(&cross_many)["updateLibraries"]["affectedCount"] == json!(0),
        "{cross_many:?}"
    );
    // Refused, not dropped: a create that asks for it fails and leaves nothing behind.
    let created = run(
        &f,
        &f.admin_session,
        CREATE_LIBRARY,
        json!({ "input": {
            "userId": f.admin.id, "name": "Auto", "path": "/fixture/auto", "libraryType": "movies",
            "autoScan": false, "autoOrganize": false, "autoResolveDuplicates": true,
            "namingPattern": "", "scanIntervalMinutes": 60, "watchForChanges": false,
            "scanning": false,
        } }),
    )
    .await;
    assert!(refused(&created, "createLibrary"), "{created:?}");
    let all = Library::query(f.db.pool()).fetch_all().await.unwrap();
    assert!(
        all.iter()
            .all(|library| library.auto_resolve_duplicates != Some(true))
    );
    assert_eq!(settling_on(&f, &id).await, None);
    assert_eq!(
        Library::get(f.db.pool(), &id).await.unwrap().unwrap().name,
        "Fixture films",
        "the refused write changed nothing else either"
    );

    // Unrelated edits and turning it off still work through the generic update.
    let renamed = run(
        &f,
        &f.admin_session,
        UPDATE_LIBRARY,
        json!({ "id": id, "input": { "name": "Films", "autoResolveDuplicates": false } }),
    )
    .await;
    assert_eq!(
        data(&renamed)["updateLibrary"]["success"],
        true,
        "{renamed:?}"
    );
    assert_eq!(settling_on(&f, &id).await, Some(false));
}

#[tokio::test]
async fn turning_on_duplicate_settling_takes_a_verification_for_that_library() {
    let f = fixture().await;
    let (_, codes) = enrol(&f).await;
    let id = f.library.id.clone();
    duplicate(&f).await;

    // Without, or with a blank or made-up verification: refused before anything changes.
    for verification in [Value::Null, json!(""), json!("made-up-token")] {
        let response = run(
            &f,
            &f.admin_session,
            ENABLE,
            json!({ "id": id, "v": verification }),
        )
        .await;
        assert_eq!(
            error_code(&response).as_deref(),
            Some("VERIFICATION_REQUIRED"),
            "{response:?}"
        );
    }
    // A member can neither start nor apply it.
    let response = run(
        &f,
        &f.member_session,
        ENABLE,
        json!({ "id": id, "v": Value::Null }),
    )
    .await;
    assert!(!response.errors.is_empty());
    let response = run(
        &f,
        &f.member_session,
        BEGIN,
        json!({ "input": { "action": "ENABLE_AUTO_RESOLVE_DUPLICATES", "targetIds": [id] } }),
    )
    .await;
    assert!(!response.errors.is_empty());
    // Another action's verification doesn't cover it.
    let settle = verify(&f, "SETTLE_DUPLICATES", &[&id], &codes[0]).await;
    let response = run(
        &f,
        &f.admin_session,
        ENABLE,
        json!({ "id": id, "v": settle }),
    )
    .await;
    assert_eq!(
        error_code(&response).as_deref(),
        Some("VERIFICATION_REQUIRED")
    );
    assert_eq!(settling_on(&f, &id).await, None);

    // The explicit review: the open duplicates the next scan would settle, typed back.
    let challenge = begin(
        &f,
        &f.admin_session,
        "ENABLE_AUTO_RESOLVE_DUPLICATES",
        &[&id],
    )
    .await;
    assert_eq!(challenge["success"], true, "{challenge}");
    assert_eq!(challenge["affectedCount"], 1);
    assert_eq!(challenge["recoverable"], true);
    let wrong = confirm(&f, &f.admin_session, &challenge, &codes[1], 0).await;
    assert_eq!(wrong["success"], false, "{wrong}");
    let proof = confirm(&f, &f.admin_session, &challenge, &codes[1], 1).await;
    assert_eq!(proof["success"], true, "{proof}");
    let verification = proof["verification"].as_str().unwrap().to_string();

    // Bound to the session that verified it.
    let response = run(
        &f,
        &f.other_session,
        ENABLE,
        json!({ "id": id, "v": verification }),
    )
    .await;
    assert_eq!(
        error_code(&response).as_deref(),
        Some("VERIFICATION_REQUIRED")
    );
    // Another session's use voided it; verify again on this one.
    let response = run(
        &f,
        &f.admin_session,
        ENABLE,
        json!({ "id": id, "v": verification }),
    )
    .await;
    assert_eq!(
        error_code(&response).as_deref(),
        Some("VERIFICATION_REQUIRED")
    );
    let verification = verify(&f, "ENABLE_AUTO_RESOLVE_DUPLICATES", &[&id], &codes[2]).await;
    let enabled = run(
        &f,
        &f.admin_session,
        ENABLE,
        json!({ "id": id, "v": verification }),
    )
    .await;
    assert_eq!(
        data(&enabled)["enableLibraryAutoResolveDuplicates"]["autoResolveDuplicates"],
        true
    );
    assert_eq!(settling_on(&f, &id).await, Some(true));
    // Already on: nothing more to verify, and nothing to begin.
    let again = run(
        &f,
        &f.admin_session,
        ENABLE,
        json!({ "id": id, "v": Value::Null }),
    )
    .await;
    assert!(again.errors.is_empty(), "{again:?}");
    let challenge = begin(
        &f,
        &f.admin_session,
        "ENABLE_AUTO_RESOLVE_DUPLICATES",
        &[&id],
    )
    .await;
    assert_eq!(challenge["success"], false, "{challenge}");

    // While on, generic edits that keep it on still save; turning it off needs no proof.
    let kept = run(
        &f,
        &f.admin_session,
        UPDATE_LIBRARY,
        json!({ "id": id, "input": { "name": "Films", "autoResolveDuplicates": true } }),
    )
    .await;
    assert_eq!(data(&kept)["updateLibrary"]["success"], true, "{kept:?}");
    assert_eq!(settling_on(&f, &id).await, Some(true));
    let off = run(
        &f,
        &f.admin_session,
        UPDATE_LIBRARY,
        json!({ "id": id, "input": { "autoResolveDuplicates": false } }),
    )
    .await;
    assert_eq!(data(&off)["updateLibrary"]["success"], true, "{off:?}");
    assert_eq!(settling_on(&f, &id).await, Some(false));
    // Off again: turning it back on through a generic write is refused again.
    let back = run(
        &f,
        &f.admin_session,
        UPDATE_LIBRARY,
        json!({ "id": id, "input": { "autoResolveDuplicates": true } }),
    )
    .await;
    assert!(refused(&back, "updateLibrary"), "{back:?}");
    assert_eq!(settling_on(&f, &id).await, Some(false));
}

/// Trusted service writes (scheduled scans, bootstrap, the verified mutation) use the
/// repository, which the GraphQL field policy doesn't gate: an opted-in library stays opted in.
#[tokio::test]
async fn trusted_repository_writes_keep_the_scheduled_setting() {
    let f = fixture().await;
    Library::update_by_id(
        &f.db,
        &f.library.id,
        UpdateLibraryInput {
            auto_resolve_duplicates: Some(Some(true)),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(settling_on(&f, &f.library.id).await, Some(true));
}

#[tokio::test]
async fn bulk_library_update_refuses_mixed_enable_and_retains_existing_and_disable() {
    let f = fixture().await;
    let opted_in = Library::insert(
        &f.db,
        CreateLibraryInput {
            user_id: f.admin.id.clone(),
            name: "Already opted in".into(),
            path: "/fixture/opted".into(),
            library_type: "movies".into(),
            icon: None,
            color: None,
            auto_scan: false,
            auto_organize: false,
            auto_resolve_duplicates: Some(true),
            naming_pattern: String::new(),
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
    .await
    .unwrap();

    const UPDATE_LIBRARIES_IN: &str = "mutation($ids:[String!]!,$input:UpdateLibraryInput!){updateLibraries(where:{id:{inList:$ids}},input:$input){success error affectedCount}}";

    // One opted-in and one off: bulk enabling fails closed and changes neither row.
    let mixed = run(
        &f,
        &f.admin_session,
        UPDATE_LIBRARIES_IN,
        json!({
            "ids": [opted_in.id, f.library.id],
            "input": { "name": "Bulk renamed", "autoResolveDuplicates": true }
        }),
    )
    .await;
    assert!(mixed.errors.is_empty(), "{mixed:?}");
    let mixed_result = &data(&mixed)["updateLibraries"];
    assert_eq!(mixed_result["success"], false, "{mixed:?}");
    assert_eq!(mixed_result["affectedCount"], 0, "{mixed:?}");
    assert!(
        mixed_result["error"]
            .as_str()
            .is_some_and(|msg| !msg.is_empty()),
        "expected refusal error, got {mixed:?}"
    );
    assert_eq!(settling_on(&f, &f.library.id).await, None);
    assert_eq!(settling_on(&f, &opted_in.id).await, Some(true));
    assert_eq!(
        Library::get(f.db.pool(), &opted_in.id)
            .await
            .unwrap()
            .unwrap()
            .name,
        "Already opted in"
    );

    // Keeping already-opted-in rows on still works through bulk update.
    let kept = run(
        &f,
        &f.admin_session,
        UPDATE_LIBRARIES_IN,
        json!({
            "ids": [opted_in.id],
            "input": { "name": "Kept opted in", "autoResolveDuplicates": true }
        }),
    )
    .await;
    assert_eq!(data(&kept)["updateLibraries"]["success"], true, "{kept:?}");
    assert_eq!(settling_on(&f, &opted_in.id).await, Some(true));

    // Turning off through bulk update needs no verification.
    let disabled = run(
        &f,
        &f.admin_session,
        UPDATE_LIBRARIES_IN,
        json!({
            "ids": [opted_in.id],
            "input": { "autoResolveDuplicates": false }
        }),
    )
    .await;
    assert_eq!(
        data(&disabled)["updateLibraries"]["success"],
        true,
        "{disabled:?}"
    );
    assert_eq!(settling_on(&f, &opted_in.id).await, Some(false));
}

#[tokio::test]
async fn enable_auto_resolve_checks_target_library_zero_count_growth_expiry_and_session() {
    let f = fixture().await;
    let (_, codes) = enrol(&f).await;
    let second = Library::insert(
        &f.db,
        CreateLibraryInput {
            user_id: f.admin.id.clone(),
            name: "Second library".into(),
            path: "/fixture/second".into(),
            library_type: "movies".into(),
            icon: None,
            color: None,
            auto_scan: false,
            auto_organize: false,
            auto_resolve_duplicates: None,
            naming_pattern: String::new(),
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
    .await
    .unwrap();

    // Zero open duplicates is a valid review; a proof for library A cannot enable library B.
    let challenge = begin(
        &f,
        &f.admin_session,
        "ENABLE_AUTO_RESOLVE_DUPLICATES",
        &[&f.library.id],
    )
    .await;
    assert_eq!(challenge["success"], true, "{challenge}");
    assert_eq!(challenge["affectedCount"], 0);
    let proof = confirm(&f, &f.admin_session, &challenge, &codes[0], 0).await;
    assert_eq!(proof["success"], true, "{proof}");
    let verification = proof["verification"].as_str().unwrap().to_string();

    let wrong_target = run(
        &f,
        &f.admin_session,
        ENABLE,
        json!({ "id": second.id, "v": verification }),
    )
    .await;
    assert_eq!(
        error_code(&wrong_target).as_deref(),
        Some("VERIFICATION_REQUIRED"),
        "{wrong_target:?}"
    );
    assert_eq!(settling_on(&f, &second.id).await, None);

    // If open duplicates appear after the count (0) was confirmed, apply refuses.
    duplicate(&f).await;
    let grew = run(
        &f,
        &f.admin_session,
        ENABLE,
        json!({ "id": f.library.id, "v": verification }),
    )
    .await;
    assert_eq!(
        error_code(&grew).as_deref(),
        Some("VERIFICATION_REQUIRED"),
        "{grew:?}"
    );
    assert_eq!(settling_on(&f, &f.library.id).await, None);

    // Expired proof is refused.
    let expired_token = verify(
        &f,
        "ENABLE_AUTO_RESOLVE_DUPLICATES",
        &[&f.library.id],
        &codes[1],
    )
    .await;
    f.auth.expire_protected_actions();
    let expired = run(
        &f,
        &f.admin_session,
        ENABLE,
        json!({ "id": f.library.id, "v": expired_token }),
    )
    .await;
    assert_eq!(
        error_code(&expired).as_deref(),
        Some("VERIFICATION_REQUIRED"),
        "{expired:?}"
    );
    assert_eq!(settling_on(&f, &f.library.id).await, None);

    // Zero-duplicate library can be enabled with a fresh proof on an active session.
    let challenge = begin(
        &f,
        &f.other_session,
        "ENABLE_AUTO_RESOLVE_DUPLICATES",
        &[&second.id],
    )
    .await;
    assert_eq!(challenge["success"], true, "{challenge}");
    assert_eq!(challenge["affectedCount"], 0);
    let proof = confirm(&f, &f.other_session, &challenge, &codes[2], 0).await;
    let verification = proof["verification"].as_str().unwrap().to_string();
    let enabled = run(
        &f,
        &f.other_session,
        ENABLE,
        json!({ "id": second.id, "v": verification }),
    )
    .await;
    assert_eq!(
        data(&enabled)["enableLibraryAutoResolveDuplicates"]["autoResolveDuplicates"],
        true
    );
    assert_eq!(settling_on(&f, &second.id).await, Some(true));

    // Internal request without a signed-in SessionAuthority is refused.
    let valid_token = verify(
        &f,
        "ENABLE_AUTO_RESOLVE_DUPLICATES",
        &[&f.library.id],
        &codes[3],
    )
    .await;
    let no_session = f
        .schema
        .execute(
            Request::new(ENABLE)
                .variables(async_graphql::Variables::from_json(
                    json!({ "id": f.library.id, "v": valid_token }),
                ))
                .data(AuthUser::system_admin()),
        )
        .await;
    assert_eq!(
        error_code(&no_session).as_deref(),
        Some("VERIFICATION_REQUIRED"),
        "{no_session:?}"
    );
    assert_eq!(settling_on(&f, &f.library.id).await, None);

    // Changing the password ends every session and invalidates its proof.
    f.auth
        .change_password(&f.admin.id, PASSWORD, "another-test-only-password")
        .await
        .unwrap();
    let signed_out = run(
        &f,
        &f.admin_session,
        ENABLE,
        json!({ "id": f.library.id, "v": valid_token }),
    )
    .await;
    assert_eq!(
        error_code(&signed_out).as_deref(),
        Some("VERIFICATION_REQUIRED"),
        "{signed_out:?}"
    );
    assert_eq!(settling_on(&f, &f.library.id).await, None);
}

#[tokio::test]
async fn full_schema_exposes_auto_resolve_guard_and_keeps_explorer_read_only() {
    let pool = crate::db::DbPool::connect("sqlite::memory:").await.unwrap();
    let schema = crate::graphql::build_schema(
        crate::services::DatabaseService::new(crate::db::Database::new(pool))
            .pool()
            .clone(),
        (),
        Arc::new(ServicesManager::new()),
    );
    let sdl = schema.sdl();

    assert!(sdl.contains("enableLibraryAutoResolveDuplicates("));
    assert!(sdl.contains("ENABLE_AUTO_RESOLVE_DUPLICATES"));

    // Explorer stays read-only: no generic filesystem file delete, rename, move or copy mutations.
    let mutation_start = sdl.find("type Mutation {").expect("Mutation type in SDL");
    let mutation_body =
        &sdl[mutation_start..mutation_start + sdl[mutation_start..].find('}').unwrap()];
    for forbidden in [
        "deleteFile(",
        "deleteDirectory(",
        "removeFile(",
        "removeDirectory(",
        "renameFile(",
        "moveFile(",
        "copyFile(",
    ] {
        assert!(
            !mutation_body.contains(forbidden),
            "Explorer must remain read-only; unexpected mutation {forbidden}"
        );
    }
}
