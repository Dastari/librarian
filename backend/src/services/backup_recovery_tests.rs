//! Restore drill (issue #67): a populated installation with synthetic secrets is backed up,
//! restored into new offline staging targets the way `librarian backup restore` does, and the
//! restored copy is checked for accounts, libraries, settings and decryption with the right key,
//! no key and the wrong key. Every key and secret here is generated for the test.

use std::path::Path;
use std::sync::Arc;

use super::*;
use crate::db::DbPool;
use crate::graphql::entities::{CreateAppSettingInput, CreateUserInput, UpdateUserInput};
use crate::services::backup::{BackupService, BackupServiceConfig};
use crate::services::database::bootstrap_schema;
use crate::services::{ObjectStorageService, ObjectStorageServiceConfig};

const SYNTHETIC_PASSWORD_HASH: &str =
    "$argon2id$v=19$m=19456,t=2,p=1$c3ludGhldGljc2FsdA$c3ludGhldGljLWhhc2gtZm9yLXRlc3Rz";

async fn database() -> Database {
    let mut db = Database::new(DbPool::connect("sqlite::memory:").await.unwrap());
    db.set_entity_policy(crate::services::graphql::policy::AppEntityPolicy);
    db.set_field_policy(crate::services::graphql::policy::AppFieldPolicy);
    db.set_row_policy(crate::services::graphql::row_policy::OwnershipRowPolicy);
    bootstrap_schema(&db).await.unwrap();
    db
}

fn backup_service(db: Database, root: &Path) -> BackupService {
    BackupService::new(
        db,
        Arc::new(
            ObjectStorageService::new(ObjectStorageServiceConfig {
                backend: "local".into(),
                local_path: root.join("objects"),
            })
            .unwrap(),
        ),
        BackupServiceConfig {
            repository_path: root.join("backups"),
        },
    )
}

fn synthetic_key() -> CredentialEncryption {
    CredentialEncryption::from_base64_key(&CredentialEncryption::generate_key()).unwrap()
}

async fn admin(db: &Database, totp: Option<String>) -> User {
    User::insert(
        db,
        CreateUserInput {
            username: "drill-admin".to_string(),
            email: None,
            password_hash: SYNTHETIC_PASSWORD_HASH.to_string(),
            role: "admin".to_string(),
            display_name: Some("Drill administrator".to_string()),
            avatar_url: None,
            is_active: true,
            last_login_at: None,
            phone: None,
            genre_interests: None,
            must_change_password: false,
            two_factor_enabled_at: None,
            recovery_codes_remaining: 0,
            password_changed_at: None,
            totp_secret: totp,
            totp_pending_secret: None,
            recovery_codes: None,
        },
    )
    .await
    .unwrap()
}

/// A populated installation: an administrator with two-factor sign-in, a member, two libraries,
/// a setting and an encrypted source credential, all under `key`.
async fn populated(db: &Database, key: &CredentialEncryption) -> (User, Vec<Library>) {
    let admin = admin(
        db,
        Some(key.encrypt_envelope("SYNTHETICTOTPSECRET234567").unwrap()),
    )
    .await;
    let member = crate::services::database::summary_tests::user(db).await;
    let libraries = vec![
        crate::services::database::summary_tests::library(db, &admin).await,
        crate::services::database::summary_tests::library(db, &member).await,
    ];
    AppSetting::insert(
        db,
        CreateAppSettingInput {
            key: "drill.setting".into(),
            value: "\"restored\"".into(),
            description: None,
            category: "drill".into(),
        },
    )
    .await
    .unwrap();
    // A second encrypted value of another kind: the pending two-factor secret.
    User::update_by_id(
        db,
        &member.id,
        UpdateUserInput {
            totp_pending_secret: Some(Some(
                key.encrypt_envelope("SYNTHETICPENDINGSECRET2345").unwrap(),
            )),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    (admin, libraries)
}

/// Back up `source`, then restore into a new staging database and object folder.
async fn restore_into_staging(source: Database, root: &Path) -> Database {
    let service = backup_service(source, root);
    let snapshot = service.create_full_backup().await.unwrap().unwrap();
    service
        .verify_snapshot(&snapshot.snapshot_id)
        .await
        .unwrap();
    let staged = database().await;
    let recovery = BackupService::new_for_offline_restore(
        staged.clone(),
        ObjectStorageServiceConfig {
            backend: "local".into(),
            local_path: root.join("staged-objects"),
        },
        BackupServiceConfig {
            repository_path: root.join("backups"),
        },
    )
    .unwrap();
    recovery
        .restore_full_backup(&snapshot.snapshot_id)
        .await
        .unwrap();
    staged
}

#[tokio::test]
async fn a_populated_installation_restores_with_access_catalogue_settings_and_secrets() {
    let root = tempfile::tempdir().unwrap();
    let key = synthetic_key();
    let source = database().await;
    let (admin, libraries) = populated(&source, &key).await;
    let staged = restore_into_staging(source, root.path()).await;

    // Accounts and sign-in survive.
    let restored_admin = User::get(staged.pool(), &admin.id).await.unwrap().unwrap();
    assert_eq!(restored_admin.password_hash, SYNTHETIC_PASSWORD_HASH);
    assert_eq!(restored_admin.role, "admin");
    // Libraries keep their owners and paths.
    for library in &libraries {
        let restored = Library::get(staged.pool(), &library.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(restored.user_id, library.user_id);
        assert_eq!(restored.path, library.path);
    }
    // The two-factor secret decrypts to what was stored, with the same key.
    let secret = restored_admin.totp_secret.as_deref().unwrap();
    assert_eq!(
        key.decrypt_envelope(secret).unwrap(),
        "SYNTHETICTOTPSECRET234567"
    );

    let report = recovery_report(&staged, Some(&key)).await.unwrap();
    assert_eq!(report.users, 2);
    assert_eq!(report.sign_in_admins, 1);
    assert_eq!(report.libraries, 2);
    assert!(report.settings >= 1);
    let totp = report.secrets["two-factor secrets"];
    assert_eq!(totp.readable, 2);
    assert_eq!(totp.encrypted(), 2);
    assert!(report.problems().is_empty(), "{}", report.render());
    assert!(report.render().contains("Ready"));
}

#[tokio::test]
async fn a_restore_without_the_key_or_with_another_key_is_not_ready_and_says_why() {
    let root = tempfile::tempdir().unwrap();
    let key = synthetic_key();
    let source = database().await;
    populated(&source, &key).await;
    let staged = restore_into_staging(source, root.path()).await;

    let missing = recovery_report(&staged, None).await.unwrap();
    assert_eq!(missing.secrets["two-factor secrets"].needs_key, 2);
    let problems = missing.problems();
    assert_eq!(problems.len(), 1, "{problems:?}");
    assert!(problems[0].contains("no credential key is configured"));

    let wrong = synthetic_key();
    let mismatched = recovery_report(&staged, Some(&wrong)).await.unwrap();
    assert_eq!(mismatched.secrets["two-factor secrets"].other_key, 2);
    assert!(mismatched.problems()[0].contains("different credential key"));

    // Nothing secret reaches the summary: no plaintext, no envelope, no key or key id.
    for report in [&missing, &mismatched] {
        let text = report.render();
        assert!(text.contains("NOT READY"));
        assert!(!text.contains("SYNTHETIC"), "{text}");
        assert!(!text.contains("v2:"), "{text}");
        assert!(!text.contains(key.key_id()), "{text}");
        assert!(!text.contains(wrong.key_id()), "{text}");
    }
}

#[tokio::test]
async fn damaged_ciphertext_and_legacy_values_are_classified() {
    let db = database().await;
    let key = synthetic_key();
    let good = key.encrypt_envelope("SYNTHETICGOODSECRET2345").unwrap();
    // Same key id, but the ciphertext was altered: authentication fails.
    let mut parts: Vec<String> = good.split(':').map(str::to_string).collect();
    parts[3] = CredentialEncryption::from_base64_key(&CredentialEncryption::generate_key())
        .unwrap()
        .encrypt("other")
        .unwrap()
        .0;
    let damaged = parts.join(":");
    admin(&db, Some(damaged)).await;
    let report = recovery_report(&db, Some(&key)).await.unwrap();
    assert_eq!(report.secrets["two-factor secrets"].unreadable, 1);
    assert!(report.problems()[0].contains("could not be decrypted"));

    let keys = Keys {
        active: None,
        legacy: Some(key.clone()),
    };
    let (ciphertext, nonce) = key.encrypt("legacy secret").unwrap();
    assert_eq!(
        keys.classify(&format!("{nonce}:{ciphertext}")),
        Some(SecretOutcome::Readable)
    );
    assert_eq!(
        keys.classify_pair(&ciphertext, &nonce),
        Some(SecretOutcome::Readable)
    );
    assert_eq!(
        keys.classify("https://feed.example/rss"),
        Some(SecretOutcome::Plaintext)
    );
    assert_eq!(keys.classify(""), None);
}

#[tokio::test]
async fn a_restore_with_no_administrator_is_not_ready() {
    let db = database().await;
    crate::services::database::summary_tests::user(&db).await;
    let report = recovery_report(&db, None).await.unwrap();
    assert_eq!(report.sign_in_admins, 0);
    assert!(report.problems()[0].contains("No active administrator"));
}

// ---------------------------------------------------------------------------
// Recording a drill for the instance (`backup check --record-for`, #74)
// ---------------------------------------------------------------------------

use crate::services::restore_verification::{self as verification, RecordStatus};

/// A SQLite file with the schema, as an installation or a staging target has.
async fn file_database(path: &Path) -> Database {
    let options = sqlx::sqlite::SqliteConnectOptions::new()
        .filename(path)
        .create_if_missing(true);
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(options)
        .await
        .unwrap();
    let db = Database::new(pool);
    bootstrap_schema(&db).await.unwrap();
    db
}

/// Back up `source` and restore into a new staging file, then close it the way `backup restore`
/// leaves it.
async fn restore_into_file(source: Database, root: &Path, staged_path: &Path) {
    let service = backup_service(source, root);
    let snapshot = service.create_full_backup().await.unwrap().unwrap();
    let staged = file_database(staged_path).await;
    BackupService::new_for_offline_restore(
        staged.clone(),
        ObjectStorageServiceConfig {
            backend: "local".into(),
            local_path: root.join("staged-objects"),
        },
        BackupServiceConfig {
            repository_path: root.join("backups"),
        },
    )
    .unwrap()
    .restore_full_backup(&snapshot.snapshot_id)
    .await
    .unwrap();
    staged.pool().close().await;
}

/// Every file in `dir` with its SHA-256, to prove a check wrote nothing there.
fn fingerprint(dir: &Path) -> BTreeMap<String, String> {
    use sha2::Digest;
    let mut files = BTreeMap::new();
    for entry in walkdir(dir) {
        let bytes = std::fs::read(&entry).unwrap();
        files.insert(
            entry.strip_prefix(dir).unwrap().display().to_string(),
            hex::encode(sha2::Sha256::digest(&bytes)),
        );
    }
    files
}

fn walkdir(dir: &Path) -> Vec<std::path::PathBuf> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            found.extend(walkdir(&path));
        } else {
            found.push(path);
        }
    }
    found
}

async fn stored_records(instance: &Path) -> Vec<String> {
    let db = file_database(instance).await;
    let rows = AppSetting::query(db.pool())
        .fetch_all()
        .await
        .unwrap()
        .into_iter()
        .filter(|row| row.key == verification::SETTING_KEY)
        .map(|row| row.value)
        .collect();
    db.pool().close().await;
    rows
}

#[tokio::test]
async fn a_drill_records_a_sealed_success_for_the_instance_and_writes_nothing_else() {
    let root = tempfile::tempdir().unwrap();
    let key_b64 = CredentialEncryption::generate_key();
    let key = CredentialEncryption::from_base64_key(&key_b64).unwrap();
    let source = database().await;
    populated(&source, &key).await;
    let staging = root.path().join("drill");
    std::fs::create_dir(&staging).unwrap();
    let staged_path = staging.join("librarian.db");
    restore_into_file(source, root.path(), &staged_path).await;
    let instance_path = root.path().join("librarian.db");
    file_database(&instance_path).await.pool().close().await;

    let staging_before = fingerprint(&staging);
    let backups_before = fingerprint(&root.path().join("backups"));
    let target = resolve_record_target(&staged_path, &instance_path, &instance_path).unwrap();
    let report = check_restored_file(&staged_path, Some(&key_b64))
        .await
        .unwrap();
    assert!(report.problems().is_empty(), "{}", report.render());
    let before = Utc::now() - chrono::Duration::seconds(1);
    let outcome = report.verification(Utc::now());
    let value = record_verification(&target, &outcome, &key_b64)
        .await
        .unwrap();

    // The restored copy and the backup repository are byte-for-byte unchanged.
    assert_eq!(fingerprint(&staging), staging_before);
    assert_eq!(fingerprint(&root.path().join("backups")), backups_before);
    // The instance holds exactly one record, which the health screen's reader trusts.
    assert_eq!(stored_records(&instance_path).await, vec![value.clone()]);
    let RecordStatus::Trusted(record) =
        verification::read(Some(&value), Some(&key_b64), Utc::now())
    else {
        panic!("not trusted: {value}");
    };
    assert!(record.ok);
    assert!(
        record.at >= before && record.at <= Utc::now(),
        "{}",
        record.at
    );
    assert!(
        record
            .detail
            .starts_with("Restored copy ready: 2 account(s), 1 administrator(s)")
    );
    // Counts only: no secret, envelope, key or key id.
    for secret in ["SYNTHETIC", "v2:", key_b64.as_str(), key.key_id()] {
        assert!(!value.contains(secret), "{secret} in {value}");
    }
}

#[tokio::test]
async fn a_drill_that_is_not_ready_or_unreadable_is_recorded_as_failed_in_place() {
    let root = tempfile::tempdir().unwrap();
    let key_b64 = CredentialEncryption::generate_key();
    let source = database().await;
    // Made under another key: the restored values do not decrypt with the instance's key.
    populated(&source, &synthetic_key()).await;
    let staged_path = root.path().join("staged.db");
    restore_into_file(source, root.path(), &staged_path).await;
    let instance_path = root.path().join("librarian.db");
    file_database(&instance_path).await.pool().close().await;

    let report = check_restored_file(&staged_path, Some(&key_b64))
        .await
        .unwrap();
    assert!(!report.problems().is_empty());
    let first = record_verification(&instance_path, &report.verification(Utc::now()), &key_b64)
        .await
        .unwrap();
    let RecordStatus::Trusted(record) =
        verification::read(Some(&first), Some(&key_b64), Utc::now())
    else {
        panic!("not trusted: {first}");
    };
    assert!(!record.ok);
    assert!(
        record.detail.contains("different credential key"),
        "{}",
        record.detail
    );

    // A file that is not a database: the check cannot finish, and that is recorded as a failure
    // too, replacing the previous record. The file is left as it was.
    let garbage = root.path().join("garbage.db");
    std::fs::write(
        &garbage,
        b"this is not a sqlite database, only synthetic bytes",
    )
    .unwrap();
    let garbage_before = std::fs::read(&garbage).unwrap();
    assert!(check_restored_file(&garbage, Some(&key_b64)).await.is_err());
    assert_eq!(std::fs::read(&garbage).unwrap(), garbage_before);
    let second = record_verification(
        &instance_path,
        &unreadable_verification(Utc::now()),
        &key_b64,
    )
    .await
    .unwrap();
    assert_eq!(stored_records(&instance_path).await, vec![second.clone()]);
    let RecordStatus::Trusted(record) =
        verification::read(Some(&second), Some(&key_b64), Utc::now())
    else {
        panic!("not trusted: {second}");
    };
    assert!(!record.ok);
    assert!(record.detail.contains("could not be read"));
}

#[tokio::test]
async fn a_record_goes_only_into_the_existing_configured_instance() {
    let root = tempfile::tempdir().unwrap();
    let staged = root.path().join("staged.db");
    let instance = root.path().join("librarian.db");
    let other = root.path().join("other.db");
    for path in [&staged, &instance, &other] {
        file_database(path).await.pool().close().await;
    }
    let missing = root.path().join("missing.db");

    assert_eq!(
        resolve_record_target(&staged, &instance, &instance).unwrap(),
        instance.canonicalize().unwrap()
    );
    // Not the database this environment's service uses.
    let error = resolve_record_target(&staged, &other, &instance).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("this environment's service uses"),
        "{error}"
    );
    // Never the restored copy itself, even when it is the configured one.
    let error = resolve_record_target(&staged, &staged, &staged).unwrap_err();
    assert!(error.to_string().contains("same file"), "{error}");
    // Never a file that does not exist, and recording never creates one.
    assert!(resolve_record_target(&staged, &missing, &missing).is_err());
    let key_b64 = CredentialEncryption::generate_key();
    assert!(
        record_verification(&missing, &unreadable_verification(Utc::now()), &key_b64)
            .await
            .is_err()
    );
    assert!(!missing.exists());
}

/// The writer seals what the shared fixtures say the reader trusts.
#[test]
fn recorded_outcomes_match_the_shared_fixtures() {
    let fixtures = crate::services::restore_verification::tests::fixtures();
    let case = fixtures
        .cases
        .iter()
        .find(|case| case["name"] == "verified_recently")
        .unwrap();
    let report = RecoveryReport {
        users: 2,
        sign_in_admins: 1,
        libraries: 3,
        settings: 41,
        secrets: BTreeMap::from([(
            "source credentials",
            SecretCounts {
                readable: 6,
                ..Default::default()
            },
        )]),
        key_configured: true,
    };
    let at = case["at"].as_str().unwrap().parse().unwrap();
    let value: serde_json::Value =
        serde_json::from_str(&verification::seal(&report.verification(at), &fixtures.key).unwrap())
            .unwrap();
    let expected: serde_json::Value =
        serde_json::from_str(case["value"].as_str().unwrap()).unwrap();
    assert_eq!(value, expected);
}
