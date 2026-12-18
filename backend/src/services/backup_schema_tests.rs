//! Runtime regressions for pinned ORM descriptor identity versus physical migration identity.
//! Parent owns all compilation and execution; these use disposable generated schemas only.
use super::*;
use crate::db::DbPool;
use crate::graphql::entities::{AppSetting, CreateAppSettingInput};
use crate::services::database::bootstrap_schema;
use graphql_orm::graphql::orm::{ApplyOptions, ColumnBackupPolicy, stable_schema_hash};

async fn database() -> Database {
    let mut db = Database::new(DbPool::connect("sqlite::memory:").await.unwrap());
    // Backup fixtures need declared policies without application lifecycle hooks.
    db.set_entity_policy(crate::services::graphql::policy::AppEntityPolicy);
    db.set_field_policy(crate::services::graphql::policy::AppFieldPolicy);
    db.set_row_policy(crate::services::graphql::row_policy::OwnershipRowPolicy);
    bootstrap_schema(&db).await.unwrap();
    db
}

fn source(db: Database, root: &Path) -> BackupService {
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

async fn setting(db: &Database) -> AppSetting {
    AppSetting::insert(
        db,
        CreateAppSettingInput {
            key: "schema-identity-regression".into(),
            value: "fixture value".into(),
            description: Some("preserve source description".into()),
            category: "test".into(),
        },
    )
    .await
    .unwrap()
}

#[test]
fn normalizes_only_known_sqlite_spellings_and_rejects_unknown_backends() {
    assert_eq!(canonical_backend("Sqlite").unwrap(), "sqlite");
    assert_eq!(canonical_backend("sqlite").unwrap(), "sqlite");
    for backend in ["", "postgres", "Postgres", "sqlite ", "sqlite://", "SQLITE"] {
        assert!(
            canonical_backend(backend).is_err(),
            "accepted backend {backend:?}"
        );
    }
}

#[test]
fn schema_identity_requires_an_explicit_version_and_two_complete_fingerprints() {
    let identity = SchemaIdentity::new("0123456789abcdef", "fedcba9876543210");
    let encoded = identity.encode();
    assert_eq!(SchemaIdentity::parse(&encoded).unwrap(), identity);
    for invalid in [
        "0123456789abcdef", // Legacy descriptor-only backups have no physical attestation.
        "librarian-schema-v2:0123456789abcdef:fedcba9876543210",
        "librarian-schema-v1:0123456789abcdef",
        "librarian-schema-v1::fedcba9876543210",
        "librarian-schema-v1:0123456789abcdeg:fedcba9876543210",
        "librarian-schema-v1:0123456789ABCDEF:fedcba9876543210",
        "librarian-schema-v1:0123456789abcdef:fedcba987654321",
        "librarian-schema-v1:0123456789abcdef:fedcba9876543210:trailing",
    ] {
        assert!(
            SchemaIdentity::parse(invalid).is_err(),
            "accepted identity {invalid:?}"
        );
    }
}

#[tokio::test]
async fn real_full_backup_matches_migration_source_hash_and_restores_all_setting_values() {
    let root = tempfile::tempdir().unwrap();
    let db = database().await;
    let row = setting(&db).await;
    let service = source(db.clone(), root.path());
    let snapshot = service.create_full_backup().await.unwrap().unwrap();
    service
        .verify_snapshot(&snapshot.snapshot_id)
        .await
        .unwrap();
    let manifest = load_manifest(
        &service.repository,
        Uuid::parse_str(&snapshot.snapshot_id).unwrap(),
    )
    .await
    .unwrap();
    let descriptors = db.schema_snapshot("test", &entity_metadata());
    assert_eq!(
        descriptors.backend, "Sqlite",
        "pinned ORM backend spelling changed"
    );
    assert_eq!(manifest.database_backend, "sqlite");
    let physical = DefaultBackend::introspect_schema(db.pool()).await.unwrap();
    let identity = SchemaIdentity::parse(&manifest.graphql_orm_schema_hash).unwrap();
    assert_eq!(identity.physical_schema_hash, physical.stable_hash());
    assert_eq!(identity.descriptor_schema_hash, descriptors.schema_hash);
    assert_ne!(
        identity.physical_schema_hash,
        identity.descriptor_schema_hash
    );

    // A real planner uses the live physical fingerprint, irrespective of the
    // candidate metadata. Prove that the snapshot authorizes this source, not
    // its unrelated descriptor hash or a different physical source.
    let mut renamed = physical.clone();
    renamed
        .tables
        .iter_mut()
        .find(|table| table.table_name == "app_settings")
        .unwrap()
        .columns
        .iter_mut()
        .find(|column| column.name == "description")
        .unwrap()
        .name = "candidate_description".into();
    let plan = db
        .schema()
        .plan_migration("candidate", "fixture rename", &physical, &renamed)
        .unwrap();
    assert!(!plan.steps.is_empty());
    let proof = verify_schema_migration_backup(
        root.path().join("backups"),
        &snapshot.snapshot_id,
        plan.source_schema_hash.as_deref().unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(proof.snapshot_id(), snapshot.snapshot_id);
    assert!(
        verify_schema_migration_backup(
            root.path().join("backups"),
            &snapshot.snapshot_id,
            &descriptors.schema_hash
        )
        .await
        .is_err()
    );
    assert!(
        verify_schema_migration_backup(
            root.path().join("backups"),
            &snapshot.snapshot_id,
            &renamed.stable_hash()
        )
        .await
        .is_err()
    );
    verify_full_backup(root.path().join("backups"), &snapshot.snapshot_id)
        .await
        .unwrap();

    let target_db = database().await;
    let target = BackupService::new_for_offline_restore(
        target_db.clone(),
        ObjectStorageServiceConfig {
            backend: "local".into(),
            local_path: root.path().join("restored"),
        },
        BackupServiceConfig {
            repository_path: root.path().join("backups"),
        },
    )
    .unwrap();
    target
        .restore_full_backup(&snapshot.snapshot_id)
        .await
        .unwrap();
    let restored = AppSetting::get(target_db.pool(), &row.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        serde_json::to_value(restored).unwrap(),
        serde_json::to_value(row).unwrap()
    );
}

#[tokio::test]
async fn restore_independently_rejects_physical_and_logical_descriptor_changes_before_writes() {
    let root = tempfile::tempdir().unwrap();
    let source_db = database().await;
    setting(&source_db).await;
    let source = source(source_db, root.path());
    let snapshot = source.create_full_backup().await.unwrap().unwrap();
    let original = load_manifest(
        &source.repository,
        Uuid::parse_str(&snapshot.snapshot_id).unwrap(),
    )
    .await
    .unwrap();
    let db = database().await;
    let adapter = LibrarianBackupDatabaseAdapter::new(db.clone(), "test".into());
    let target = adapter.schema_snapshot().await.unwrap();
    let target_identity = SchemaIdentity::parse(&target.schema_hash).unwrap();
    let mut descriptors = db.list_backup_entities(&entity_metadata());
    let setting = descriptors
        .iter_mut()
        .find(|entity| entity.table_name == "app_settings")
        .unwrap();
    setting
        .columns
        .iter_mut()
        .find(|column| column.column_name == "description")
        .unwrap()
        .backup_policy = ColumnBackupPolicy::Redact;
    let altered_descriptors = stable_schema_hash(&descriptors);
    assert_ne!(altered_descriptors, target_identity.descriptor_schema_hash);
    let mut altered_physical = DefaultBackend::introspect_schema(db.pool()).await.unwrap();
    altered_physical
        .tables
        .iter_mut()
        .find(|table| table.table_name == "app_settings")
        .unwrap()
        .columns
        .iter_mut()
        .find(|column| column.name == "description")
        .unwrap()
        .name = "different_source_column".into();
    let altered_physical = altered_physical.stable_hash();
    assert_ne!(altered_physical, target_identity.physical_schema_hash);

    for (case, incompatible) in [
        SchemaIdentity::new(&altered_physical, target_identity.descriptor_schema_hash).encode(),
        SchemaIdentity::new(target_identity.physical_schema_hash, &altered_descriptors).encode(),
        target_identity.descriptor_schema_hash.to_string(),
    ]
    .into_iter()
    .enumerate()
    {
        let mut empty_source: Vec<graphql_orm_backup::BackupTableExport> = Vec::new();
        let error = adapter
            .restore_full(
                GraphqlOrmBackupSchema {
                    schema_hash: incompatible.clone(),
                    ..target.clone()
                },
                &mut empty_source,
                RestoreContext::empty_database(),
            )
            .await
            .unwrap_err();
        assert!(
            matches!(error, BackupError::RestoreSchemaMismatch { .. }),
            "{error}"
        );
        assert!(adapter.restore_target_is_empty().await.unwrap());

        // Also exercise the pinned orchestrator's dry-run gate: it never calls
        // adapter.restore_full, so the complete identity must survive there too.
        let mut altered = original.clone();
        altered.graphql_orm_schema_hash = incompatible;
        let authenticator = source
            .repository
            .manifest_authenticator()
            .expect("test backup repository must carry manifest authentication");
        graphql_orm_backup::authenticate_manifest(authenticator, &mut altered).unwrap();
        source
            .repository
            .put_blob(
                &snapshot.manifest_key,
                Bytes::from(serde_json::to_vec(&altered).unwrap()),
            )
            .await
            .unwrap();
        let object_root = root.path().join(format!("rejected-{case}"));
        let recovery = BackupService::new_for_offline_restore(
            db.clone(),
            ObjectStorageServiceConfig {
                backend: "local".into(),
                local_path: object_root.clone(),
            },
            BackupServiceConfig {
                repository_path: root.path().join("backups"),
            },
        )
        .unwrap();
        let error = recovery
            .restore_full_backup(&snapshot.snapshot_id)
            .await
            .unwrap_err();
        assert!(
            format!("{error:#}").contains("restore schema is incompatible"),
            "{error:#}"
        );
        assert!(adapter.restore_target_is_empty().await.unwrap());
        assert!(
            !object_root.exists(),
            "incompatible recovery claimed or wrote its object target"
        );
    }
}

#[tokio::test]
async fn backup_refuses_unrepresented_live_columns_instead_of_attesting_to_omitted_data() {
    let root = tempfile::tempdir().unwrap();
    let db = database().await;
    setting(&db).await;
    let current = DefaultBackend::introspect_schema(db.pool()).await.unwrap();
    let mut drifted = current.clone();
    let table = drifted
        .tables
        .iter_mut()
        .find(|table| table.table_name == "app_settings")
        .unwrap();
    let mut column = table
        .columns
        .iter()
        .find(|column| column.name == "description")
        .unwrap()
        .clone();
    column.name = "unrepresented_source_data".into();
    table.columns.push(column);
    let plan = db
        .schema()
        .plan_migration(
            "fixture-extra-column",
            "fixture schema drift",
            &current,
            &drifted,
        )
        .unwrap();
    db.schema()
        .apply_migration(
            &plan,
            ApplyOptions {
                additive_only: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    // The descriptor digest has no knowledge of the added live column.
    let descriptors = db.schema_snapshot("test", &entity_metadata());
    assert_ne!(
        current.stable_hash(),
        DefaultBackend::introspect_schema(db.pool())
            .await
            .unwrap()
            .stable_hash()
    );
    let service = source(db.clone(), root.path());
    let error = service.create_full_backup().await.unwrap_err();
    assert!(
        format!("{error:#}").contains("does not match generated entity metadata"),
        "{error:#}"
    );
    assert!(service.list_snapshots().await.unwrap().is_empty());
    assert_eq!(
        descriptors.schema_hash,
        db.schema_snapshot("test", &entity_metadata()).schema_hash
    );
}

#[tokio::test]
async fn schema_identity_and_backend_remain_bound_to_manifest_checksum() {
    let root = tempfile::tempdir().unwrap();
    let service = source(database().await, root.path());
    let snapshot = service.create_full_backup().await.unwrap().unwrap();
    let original = load_manifest(
        &service.repository,
        Uuid::parse_str(&snapshot.snapshot_id).unwrap(),
    )
    .await
    .unwrap();
    let identity = SchemaIdentity::parse(&original.graphql_orm_schema_hash).unwrap();
    for mutate_backend in [false, true] {
        let mut tampered = original.clone();
        if mutate_backend {
            // Even a recognized backend alias may not bypass the original checksum.
            tampered.database_backend = "Sqlite".into();
        } else {
            tampered.graphql_orm_schema_hash =
                SchemaIdentity::new("0000000000000000", identity.descriptor_schema_hash).encode();
        }
        service
            .repository
            .put_blob(
                &snapshot.manifest_key,
                Bytes::from(serde_json::to_vec(&tampered).unwrap()),
            )
            .await
            .unwrap();
        assert!(
            verify_full_backup(root.path().join("backups"), &snapshot.snapshot_id)
                .await
                .is_err()
        );
        assert!(
            verify_schema_migration_backup(
                root.path().join("backups"),
                &snapshot.snapshot_id,
                identity.physical_schema_hash
            )
            .await
            .is_err()
        );
    }
}

#[tokio::test]
async fn legacy_descriptor_only_snapshot_cannot_authorize_a_physical_schema_migration() {
    let root = tempfile::tempdir().unwrap();
    let db = database().await;
    let service = source(db.clone(), root.path());
    let snapshot = service.create_full_backup().await.unwrap().unwrap();
    let mut legacy = load_manifest(
        &service.repository,
        Uuid::parse_str(&snapshot.snapshot_id).unwrap(),
    )
    .await
    .unwrap();
    legacy.database_backend = "Sqlite".into();
    legacy.graphql_orm_schema_hash = db.schema_snapshot("test", &entity_metadata()).schema_hash;
    // Model a genuine, authenticated old-format snapshot, not corrupt data.
    let authenticator = service
        .repository
        .manifest_authenticator()
        .expect("test backup repository must carry manifest authentication");
    graphql_orm_backup::authenticate_manifest(authenticator, &mut legacy).unwrap();
    service
        .repository
        .put_blob(
            &snapshot.manifest_key,
            Bytes::from(serde_json::to_vec(&legacy).unwrap()),
        )
        .await
        .unwrap();
    verify_full_backup(root.path().join("backups"), &snapshot.snapshot_id)
        .await
        .unwrap();
    let error = verify_schema_migration_backup(
        root.path().join("backups"),
        &snapshot.snapshot_id,
        &DefaultBackend::introspect_schema(db.pool())
            .await
            .unwrap()
            .stable_hash(),
    )
    .await
    .expect_err("descriptor-only snapshot must not acquire a physical schema proof");
    assert!(
        error
            .to_string()
            .contains("no supported physical/descriptor schema identity"),
        "{error:#}"
    );
}

// ---------------------------------------------------------------------------
// Issue #127: Restore of additively migrated pre-0.92 SQLite databases
// ---------------------------------------------------------------------------

use crate::graphql::entities::{
    ArtworkCache, AutoDownloadMode, CreateArtworkCacheInput, CreateLibraryScanRunInput,
    CreatePasswordResetTokenInput, CreateRefreshTokenInput, CreateShowInput, CreateSourceInput,
    CreateStorageObjectInput, CreateUsenetDownloadInput, CreateUserInput, Library, LibraryScanRun,
    PasswordResetToken, RefreshToken, Show, Source, StorageObject, UsenetDownload, User,
};
use crate::services::backup_recovery::recovery_report;
use crate::services::database::plan_reviewed_schema;
use crate::services::sources::encryption::CredentialEncryption;
use graphql_orm::graphql::orm::{CheckConstraintModel, ForeignKeyModel};
use graphql_orm_storage::{StorageNamespace, StoragePutRequest, sha256_hex};

const SYNTHETIC_ADMIN_PASSWORD_HASH: &str =
    "$argon2id$v=19$m=19456,t=2,p=1$c3ludGhldGljc2FsdA$c3ludGhldGljLWhhc2gtZm9yLXRlc3Rz";

/// The five tables that received additive columns between pre-0.6.0 (`graphql-orm` 0.89)
/// and v0.6.0 (`graphql-orm` 0.336), causing `ALTER TABLE ... ADD COLUMN` to place those
/// columns at the end of each table rather than in struct declaration order.
const FIVE_ADDITIVE_TABLES: [(&str, &[&str]); 5] = [
    (
        "library_scan_runs",
        &[
            "stage_processed",
            "stage_total",
            "last_activity_at",
            "stage_timings",
        ],
    ),
    ("password_reset_tokens", &["invalidated_at"]),
    ("refresh_tokens", &["session_expires_at"]),
    ("shows", &["monitor_from"]),
    (
        "usenet_downloads",
        &[
            "show_id",
            "season",
            "track_id",
            "chapter_id",
            "source_url",
            "source_guid",
        ],
    ),
];

async fn unbootstrapped_database() -> Database {
    let mut db = Database::new(DbPool::connect("sqlite::memory:").await.unwrap());
    db.set_entity_policy(crate::services::graphql::policy::AppEntityPolicy);
    db.set_field_policy(crate::services::graphql::policy::AppFieldPolicy);
    db.set_row_policy(crate::services::graphql::row_policy::OwnershipRowPolicy);
    db
}

/// Builds a disposable SQLite database that starts from the pre-0.92 schema
/// (`DEFAULT (unixepoch())` on `TEXT` timestamp columns, missing the 5 tables'
/// additive columns and the 2 `users` indexes, plus optionally omitting
/// `omitted_tables` so `bootstrap_schema` creates them fresh with `strftime`),
/// then upgrades it through Librarian's real `bootstrap_schema`.
async fn additively_migrated_pre_092_database(omitted_tables: &[&str]) -> Database {
    let db = unbootstrapped_database().await;
    let entities = entity_metadata();
    let target = SchemaModel::from_entities(&entities);
    let mut pre_092 = pre_092_physical_schema(&target, &target);
    pre_092
        .tables
        .retain(|table| !omitted_tables.contains(&table.table_name.as_str()));
    for (table_name, additive_columns) in FIVE_ADDITIVE_TABLES {
        let table = pre_092
            .tables
            .iter_mut()
            .find(|table| table.table_name == table_name)
            .unwrap();
        table
            .columns
            .retain(|column| !additive_columns.contains(&column.name.as_str()));
        table.indexes.retain(|index| {
            !index
                .columns
                .iter()
                .any(|column| additive_columns.contains(column))
        });
        table.foreign_keys.retain(|fk| {
            !fk.source_columns()
                .any(|column| additive_columns.contains(&column))
        });
    }
    let users = pre_092
        .tables
        .iter_mut()
        .find(|table| table.table_name == "users")
        .unwrap();
    users
        .indexes
        .retain(|index| index.name != "idx_users_username" && index.name != "idx_users_email");

    let empty = SchemaModel {
        extensions: Vec::new(),
        tables: Vec::new(),
    };
    let create_pre_092 = db
        .schema()
        .plan_migration(
            "pre-0.92-baseline",
            "synthetic pre-0.92 baseline",
            &empty,
            &pre_092,
        )
        .unwrap();
    db.schema()
        .apply_migration(
            &create_pre_092,
            ApplyOptions {
                additive_only: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();

    // Now run Librarian's real startup additive migration path.
    bootstrap_schema(&db).await.unwrap();
    assert!(
        plan_reviewed_schema(&db).await.unwrap().is_none(),
        "migrated database should have no pending reviewed schema steps"
    );
    db
}

struct MigratedFixture {
    key: CredentialEncryption,
    admin: User,
    library: Library,
    show: Show,
    scan_run: LibraryScanRun,
    usenet_download: UsenetDownload,
    refresh_token: RefreshToken,
    reset_token: PasswordResetToken,
    source_row: Source,
    app_setting: AppSetting,
    poster_object: StorageObject,
    poster_bytes: Vec<u8>,
    empty_object: StorageObject,
    artwork: ArtworkCache,
}

async fn seed_migrated_fixture(service: &BackupService) -> MigratedFixture {
    let db = &service.db;
    let key = CredentialEncryption::from_base64_key(&CredentialEncryption::generate_key()).unwrap();
    let admin = User::insert(
        db,
        CreateUserInput {
            username: "migrated-admin".into(),
            email: Some("migrated-admin@example.test".into()),
            password_hash: SYNTHETIC_ADMIN_PASSWORD_HASH.into(),
            role: "admin".into(),
            display_name: Some("Migrated Admin".into()),
            avatar_url: None,
            is_active: true,
            last_login_at: None,
            phone: None,
            genre_interests: None,
            must_change_password: false,
            two_factor_enabled_at: None,
            recovery_codes_remaining: 0,
            password_changed_at: None,
            totp_secret: Some(key.encrypt_envelope("SYNTHETICMIGRATEDTOTP1234").unwrap()),
            totp_pending_secret: None,
            recovery_codes: None,
        },
    )
    .await
    .unwrap();
    let library = crate::services::database::summary_tests::library(db, &admin).await;
    let show = Show::insert(
        db,
        CreateShowInput {
            library_id: library.id.clone(),
            user_id: admin.id.clone(),
            name: "Synthetic Migrated Show".into(),
            sort_name: Some("Synthetic Migrated Show".into()),
            year: Some(2026),
            tvmaze_id: None,
            tmdb_id: None,
            tvdb_id: None,
            imdb_id: None,
            overview: Some("Populates the additive monitor_from column".into()),
            network: None,
            runtime: Some(45),
            genres: vec!["Drama".into()],
            locked_fields: None,
            poster_url: None,
            backdrop_url: None,
            content_rating: None,
            status: Some("Running".into()),
            auto_download: true,
            auto_download_mode: AutoDownloadMode::Future,
            monitor_from: Some("2026-12-01".into()),
            quality_profile_id: None,
            path: None,
        },
    )
    .await
    .unwrap();
    let scan_run = LibraryScanRun::insert(
        db,
        CreateLibraryScanRunInput {
            user_id: admin.id.clone(),
            library_id: library.id.clone(),
            status: "COMPLETED".into(),
            current_stage: "DONE".into(),
            started_at: Some("2026-12-17T00:00:00Z".into()),
            finished_at: Some("2026-12-17T00:01:00Z".into()),
            discovered_count: 10,
            existing_count: 8,
            matched_count: 2,
            unmatched_count: 0,
            provider_blocked_count: 0,
            analysis_queued_count: 2,
            analysis_succeeded_count: 2,
            analysis_failed_count: 0,
            organization_succeeded_count: 0,
            organization_failed_count: 0,
            missing_count: 0,
            reconciled_count: 10,
            summary: Some("synthetic scan".into()),
            error_code: None,
            stage_processed: Some(10),
            stage_total: Some(10),
            last_activity_at: Some("2026-12-17T00:00:59Z".into()),
            stage_timings: Some("{\"DISCOVERY\":{\"ms\":42}}".into()),
        },
    )
    .await
    .unwrap();
    let usenet_download = UsenetDownload::insert(
        db,
        CreateUsenetDownloadInput {
            user_id: admin.id.clone(),
            nzb_name: "Synthetic.Show.S01.1080p".into(),
            nzb_hash: Some("deadbeef".into()),
            nzb_url: None,
            nzb_data: None,
            state: "QUEUED".into(),
            progress: None,
            size_bytes: Some(1024),
            downloaded_bytes: Some(0),
            download_speed: None,
            eta_seconds: None,
            error_message: None,
            retry_count: 0,
            download_path: None,
            library_id: Some(library.id.clone()),
            episode_id: None,
            movie_id: None,
            album_id: None,
            audiobook_id: None,
            indexer_id: None,
            show_id: Some(show.id.clone()),
            season: Some(1),
            track_id: None,
            chapter_id: None,
            source_url: Some("https://indexer.example.test/details/1".into()),
            source_guid: Some("synthetic-guid-1".into()),
            post_process_status: None,
            completed_at: None,
        },
    )
    .await
    .unwrap();
    let refresh_token = RefreshToken::insert(
        db,
        CreateRefreshTokenInput {
            id: Uuid::new_v4().to_string(),
            user_id: admin.id.clone(),
            token_hash: "synthetic-refresh-token-hash".into(),
            session_id: "synthetic-session-1".into(),
            session_family_id: "synthetic-family-1".into(),
            scopes: vec!["member".into()],
            session: "{}".into(),
            grant_source: Some("password".into()),
            roles: Some("[\"admin\"]".into()),
            authorization_roles: None,
            ip_address: None,
            user_agent: None,
            expires_at: "2027-01-01T00:00:00Z".into(),
            session_expires_at: Some("2027-02-01T00:00:00Z".into()),
            last_used_at: None,
            revoked_at: None,
            replaced_by_token_id: None,
            revocation_reason: None,
        },
    )
    .await
    .unwrap();
    let reset_token = PasswordResetToken::insert(
        db,
        CreatePasswordResetTokenInput {
            id: Uuid::new_v4().to_string(),
            user_id: admin.id.clone(),
            created_by_user_id: Some(admin.id.clone()),
            expires_at: "2027-01-01T00:00:00Z".into(),
            consumed_at: None,
            invalidated_at: Some("2026-12-17T00:05:00Z".into()),
        },
    )
    .await
    .unwrap();
    let source_row = Source::insert(
        db,
        CreateSourceInput {
            name: "Synthetic Indexer".into(),
            source_type: "torznab".into(),
            definition_id: "generic-torznab".into(),
            enabled: true,
            priority: 10,
            media_types: "tv,movie".into(),
            site_url: Some("https://indexer.example.test".into()),
            supports_search: true,
            supports_tv_search: true,
            supports_movie_search: true,
            supports_music_search: false,
            supports_book_search: false,
            credentials: key
                .encrypt_envelope("{\"api_key\":\"synthetic-api-key\"}")
                .unwrap(),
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
        },
    )
    .await
    .unwrap();
    let app_setting = setting(db).await;

    let poster_bytes = BASE64
        .decode("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+/lXcAAAAASUVORK5CYII=")
        .unwrap();
    let stored_poster = service
        .storage
        .storage()
        .put_object(StoragePutRequest {
            namespace: StorageNamespace::Thumbnails,
            file_name: Some("migrated-poster.png".into()),
            mime_type: Some("image/png".into()),
            bytes: poster_bytes.clone(),
        })
        .await
        .unwrap();
    let poster_object = StorageObject::insert(
        db,
        CreateStorageObjectInput {
            object_id: stored_poster.object_id.to_string(),
            namespace: stored_poster.namespace.as_str().into(),
            backend: stored_poster.backend.as_str().into(),
            storage_key: stored_poster.storage_key,
            original_file_name: stored_poster.original_file_name,
            mime_type: stored_poster.mime_type,
            size_bytes: i64::try_from(stored_poster.size_bytes).unwrap(),
            sha256_hex: stored_poster.sha256_hex,
        },
    )
    .await
    .unwrap();
    let stored_empty = service
        .storage
        .storage()
        .put_object(StoragePutRequest {
            namespace: StorageNamespace::Originals,
            file_name: Some("empty.bin".into()),
            mime_type: Some("application/octet-stream".into()),
            bytes: Vec::new(),
        })
        .await
        .unwrap();
    let empty_object = StorageObject::insert(
        db,
        CreateStorageObjectInput {
            object_id: stored_empty.object_id.to_string(),
            namespace: stored_empty.namespace.as_str().into(),
            backend: stored_empty.backend.as_str().into(),
            storage_key: stored_empty.storage_key,
            original_file_name: stored_empty.original_file_name,
            mime_type: stored_empty.mime_type,
            size_bytes: i64::try_from(stored_empty.size_bytes).unwrap(),
            sha256_hex: stored_empty.sha256_hex,
        },
    )
    .await
    .unwrap();
    let artwork = ArtworkCache::insert(
        db,
        CreateArtworkCacheInput {
            entity_type: "show".into(),
            entity_id: show.id.clone(),
            artwork_type: "poster".into(),
            storage_object_id: poster_object.id.clone(),
            source_url: None,
            width: Some(1),
            height: Some(1),
        },
    )
    .await
    .unwrap();

    MigratedFixture {
        key,
        admin,
        library,
        show,
        scan_run,
        usenet_download,
        refresh_token,
        reset_token,
        source_row,
        app_setting,
        poster_object,
        poster_bytes,
        empty_object,
        artwork,
    }
}

async fn assert_migrated_fixture_restored(
    target: &BackupService,
    restored_root: &Path,
    fixture: &MigratedFixture,
) {
    let pool = target.db.pool();

    let restored_show = Show::get(pool, &fixture.show.id).await.unwrap().unwrap();
    assert_eq!(restored_show.monitor_from.as_deref(), Some("2026-12-01"));
    assert_eq!(restored_show.name, fixture.show.name);

    let restored_scan = LibraryScanRun::get(pool, &fixture.scan_run.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(restored_scan.stage_processed, Some(10));
    assert_eq!(restored_scan.stage_total, Some(10));
    assert_eq!(
        restored_scan.last_activity_at.as_deref(),
        Some("2026-12-17T00:00:59Z")
    );
    assert_eq!(
        restored_scan.stage_timings.as_deref(),
        Some("{\"DISCOVERY\":{\"ms\":42}}")
    );

    let restored_usenet = UsenetDownload::get(pool, &fixture.usenet_download.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        restored_usenet.show_id.as_deref(),
        Some(fixture.show.id.as_str())
    );
    assert_eq!(restored_usenet.season, Some(1));
    assert_eq!(
        restored_usenet.source_url.as_deref(),
        Some("https://indexer.example.test/details/1")
    );
    assert_eq!(
        restored_usenet.source_guid.as_deref(),
        Some("synthetic-guid-1")
    );

    let restored_refresh = RefreshToken::get(pool, &fixture.refresh_token.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        restored_refresh.session_expires_at.as_deref(),
        Some("2027-02-01T00:00:00Z")
    );

    let restored_reset = PasswordResetToken::get(pool, &fixture.reset_token.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        restored_reset.invalidated_at.as_deref(),
        Some("2026-12-17T00:05:00Z")
    );

    let restored_setting = AppSetting::get(pool, &fixture.app_setting.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(restored_setting.value, fixture.app_setting.value);
    assert_eq!(
        restored_setting.description,
        fixture.app_setting.description
    );

    let restored_library = Library::get(pool, &fixture.library.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(restored_library.user_id, fixture.admin.id);

    // Managed objects and artwork cache bytes match through both ObjectStorageService and disk.
    for (row, expected) in [
        (&fixture.poster_object, fixture.poster_bytes.as_slice()),
        (&fixture.empty_object, &[][..]),
    ] {
        let restored = StorageObject::get(pool, &row.id).await.unwrap().unwrap();
        assert_eq!(restored.object_id, row.object_id);
        assert_eq!(restored.storage_key, row.storage_key);
        assert_eq!(restored.sha256_hex, sha256_hex(expected));
        let stored = target.storage.stored_object_from_entity(&restored).unwrap();
        let actual = target.storage.storage().get_object(&stored).await.unwrap();
        assert_eq!(actual.bytes, expected);
        assert_eq!(
            tokio::fs::read(restored_root.join(&row.storage_key))
                .await
                .unwrap(),
            expected
        );
    }
    let restored_artwork = ArtworkCache::get(pool, &fixture.artwork.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(restored_artwork.storage_object_id, fixture.poster_object.id);

    // Encrypted credentials (both source credentials and TOTP secret) recover with the key.
    let restored_source = Source::get(pool, &fixture.source_row.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        fixture
            .key
            .decrypt_envelope(&restored_source.credentials)
            .unwrap(),
        "{\"api_key\":\"synthetic-api-key\"}"
    );
    let restored_admin = User::get(pool, &fixture.admin.id).await.unwrap().unwrap();
    assert_eq!(
        fixture
            .key
            .decrypt_envelope(restored_admin.totp_secret.as_deref().unwrap())
            .unwrap(),
        "SYNTHETICMIGRATEDTOTP1234"
    );

    let ready = recovery_report(&target.db, Some(&fixture.key))
        .await
        .unwrap();
    assert_eq!(ready.users, 1);
    assert_eq!(ready.sign_in_admins, 1);
    assert_eq!(ready.libraries, 1);
    assert_eq!(ready.secrets["source credentials"].readable, 1);
    assert_eq!(ready.secrets["two-factor secrets"].readable, 1);
    assert!(ready.problems().is_empty(), "{}", ready.render());

    let no_key = recovery_report(&target.db, None).await.unwrap();
    assert_eq!(no_key.secrets["source credentials"].needs_key, 1);
    assert_eq!(no_key.secrets["two-factor secrets"].needs_key, 1);
    assert!(!no_key.problems().is_empty());

    let wrong_key =
        CredentialEncryption::from_base64_key(&CredentialEncryption::generate_key()).unwrap();
    let wrong = recovery_report(&target.db, Some(&wrong_key)).await.unwrap();
    assert_eq!(wrong.secrets["source credentials"].other_key, 1);
    assert_eq!(wrong.secrets["two-factor secrets"].other_key, 1);
    assert!(!wrong.problems().is_empty());
}

#[tokio::test]
async fn additively_migrated_pre_092_database_restores_to_fresh_staging_with_objects_and_credentials()
 {
    let root = tempfile::tempdir().unwrap();
    let migrated_db = additively_migrated_pre_092_database(&[]).await;
    let fresh_db = database().await;

    // Reproduce the exact issue #127 schema signature: identical table & column-name sets,
    // five tables with different physical column order, identical descriptor hash, and
    // differing raw physical hashes caused by retained pre-0.92 `unixepoch()` TEXT defaults.
    let migrated_physical = DefaultBackend::introspect_schema(migrated_db.pool())
        .await
        .unwrap();
    let fresh_physical = DefaultBackend::introspect_schema(fresh_db.pool())
        .await
        .unwrap();
    let migrated_tables: BTreeSet<&str> = migrated_physical
        .tables
        .iter()
        .map(|table| table.table_name.as_str())
        .collect();
    let fresh_tables: BTreeSet<&str> = fresh_physical
        .tables
        .iter()
        .map(|table| table.table_name.as_str())
        .collect();
    assert_eq!(migrated_tables, fresh_tables);

    let mut reordered_tables = Vec::new();
    for fresh_table in &fresh_physical.tables {
        let migrated_table = migrated_physical
            .tables
            .iter()
            .find(|table| table.table_name == fresh_table.table_name)
            .unwrap();
        let fresh_cols: Vec<&str> = fresh_table
            .columns
            .iter()
            .map(|c| c.name.as_str())
            .collect();
        let migrated_cols: Vec<&str> = migrated_table
            .columns
            .iter()
            .map(|c| c.name.as_str())
            .collect();
        assert_eq!(
            fresh_cols.iter().copied().collect::<BTreeSet<_>>(),
            migrated_cols.iter().copied().collect::<BTreeSet<_>>(),
            "column name set differed on {}",
            fresh_table.table_name
        );
        if fresh_cols != migrated_cols {
            reordered_tables.push(fresh_table.table_name.as_str());
        }
    }
    let expected_reordered: Vec<&str> =
        FIVE_ADDITIVE_TABLES.iter().map(|(name, _)| *name).collect();
    assert_eq!(reordered_tables, expected_reordered);

    // Column order alone does not change `SchemaModel::stable_hash()`; the pre-0.92
    // `unixepoch()` default retention is what makes the raw physical hashes diverge.
    let mut order_only = fresh_physical.clone();
    for (table_name, _) in FIVE_ADDITIVE_TABLES {
        order_only
            .tables
            .iter_mut()
            .find(|table| table.table_name == table_name)
            .unwrap()
            .columns
            .reverse();
    }
    assert_eq!(order_only.stable_hash(), fresh_physical.stable_hash());
    assert_ne!(
        migrated_physical.stable_hash(),
        fresh_physical.stable_hash()
    );
    assert_eq!(
        migrated_db
            .schema_snapshot("test", &entity_metadata())
            .schema_hash,
        fresh_db
            .schema_snapshot("test", &entity_metadata())
            .schema_hash
    );

    let source_service = source(migrated_db.clone(), root.path());
    let fixture = seed_migrated_fixture(&source_service).await;
    let snapshot = source_service.create_full_backup().await.unwrap().unwrap();
    source_service
        .verify_snapshot(&snapshot.snapshot_id)
        .await
        .unwrap();

    // Manifest stores canonical physical hash for restore and exact raw physical hash in
    // authenticated metadata for reviewed schema migration verification.
    let manifest = load_manifest(
        &source_service.repository,
        Uuid::parse_str(&snapshot.snapshot_id).unwrap(),
    )
    .await
    .unwrap();
    let identity = SchemaIdentity::parse(&manifest.graphql_orm_schema_hash).unwrap();
    assert_eq!(identity.physical_schema_hash, fresh_physical.stable_hash());
    assert_eq!(
        manifest
            .metadata
            .get(SOURCE_PHYSICAL_SCHEMA_HASH_METADATA_KEY)
            .map(String::as_str),
        Some(migrated_physical.stable_hash().as_str())
    );

    // `verify_schema_migration_backup` authorizes ONLY the exact live migrated physical hash.
    let proof = verify_schema_migration_backup(
        root.path().join("backups"),
        &snapshot.snapshot_id,
        &migrated_physical.stable_hash(),
    )
    .await
    .unwrap();
    assert_eq!(proof.snapshot_id(), snapshot.snapshot_id);
    assert!(
        verify_schema_migration_backup(
            root.path().join("backups"),
            &snapshot.snapshot_id,
            &fresh_physical.stable_hash(),
        )
        .await
        .is_err()
    );
    assert!(
        verify_schema_migration_backup(
            root.path().join("backups"),
            &snapshot.snapshot_id,
            identity.descriptor_schema_hash,
        )
        .await
        .is_err()
    );

    // Restore cleanly into a fresh empty staging database and empty object root.
    let restored_root = root.path().join("restored-fresh");
    let target = BackupService::new_for_offline_restore(
        fresh_db,
        ObjectStorageServiceConfig {
            backend: "local".into(),
            local_path: restored_root.clone(),
        },
        BackupServiceConfig {
            repository_path: root.path().join("backups"),
        },
    )
    .unwrap();
    target
        .restore_full_backup(&snapshot.snapshot_id)
        .await
        .unwrap();
    assert_migrated_fixture_restored(&target, &restored_root, &fixture).await;
}

#[tokio::test]
async fn pre_fix_v1_snapshot_from_migrated_database_restores_to_fresh_staging_without_metadata_override()
 {
    let root = tempfile::tempdir().unwrap();
    let migrated_db = additively_migrated_pre_092_database(&[]).await;
    let migrated_physical = DefaultBackend::introspect_schema(migrated_db.pool())
        .await
        .unwrap();
    let source_service = source(migrated_db.clone(), root.path());
    let fixture = seed_migrated_fixture(&source_service).await;
    let snapshot = source_service.create_full_backup().await.unwrap().unwrap();

    // Rewrite and re-authenticate the manifest to match an already-sealed pre-fix v0.6.0
    // snapshot: raw pre-0.92 physical hash in `graphql_orm_schema_hash`, no metadata override.
    let mut legacy_v1 = load_manifest(
        &source_service.repository,
        Uuid::parse_str(&snapshot.snapshot_id).unwrap(),
    )
    .await
    .unwrap();
    let descriptor_hash = migrated_db
        .schema_snapshot("test", &entity_metadata())
        .schema_hash;
    legacy_v1.graphql_orm_schema_hash =
        SchemaIdentity::new(&migrated_physical.stable_hash(), &descriptor_hash).encode();
    legacy_v1.metadata.clear();
    let authenticator = source_service
        .repository
        .manifest_authenticator()
        .expect("test backup repository must carry manifest authentication");
    graphql_orm_backup::authenticate_manifest(authenticator, &mut legacy_v1).unwrap();
    source_service
        .repository
        .put_blob(
            &snapshot.manifest_key,
            Bytes::from(serde_json::to_vec(&legacy_v1).unwrap()),
        )
        .await
        .unwrap();

    // Still authorizes migration verification against the exact migrated physical hash.
    verify_schema_migration_backup(
        root.path().join("backups"),
        &snapshot.snapshot_id,
        &migrated_physical.stable_hash(),
    )
    .await
    .unwrap();

    // And restores cleanly into fresh staging with all rows, objects, and encrypted credentials.
    let fresh_db = database().await;
    let restored_root = root.path().join("restored-legacy-v1");
    let target = BackupService::new_for_offline_restore(
        fresh_db,
        ObjectStorageServiceConfig {
            backend: "local".into(),
            local_path: restored_root.clone(),
        },
        BackupServiceConfig {
            repository_path: root.path().join("backups"),
        },
    )
    .unwrap();
    target
        .restore_full_backup(&snapshot.snapshot_id)
        .await
        .unwrap();
    assert_migrated_fixture_restored(&target, &restored_root, &fixture).await;
}

#[tokio::test]
async fn mixed_pre_092_and_post_092_migrated_database_restores_to_fresh_staging() {
    let root = tempfile::tempdir().unwrap();
    // Omit two tables from the pre-0.92 baseline so `bootstrap_schema` creates them fresh
    // with `strftime(...)` while all other tables keep pre-0.92 `unixepoch()` defaults.
    let mixed_db =
        additively_migrated_pre_092_database(&["naming_patterns", "storage_volumes"]).await;
    let fresh_db = database().await;
    let mixed_physical = DefaultBackend::introspect_schema(mixed_db.pool())
        .await
        .unwrap();
    let fresh_physical = DefaultBackend::introspect_schema(fresh_db.pool())
        .await
        .unwrap();
    let target_model = SchemaModel::from_entities(&entity_metadata());
    let all_pre_092_hash = pre_092_physical_schema(&fresh_physical, &target_model).stable_hash();
    assert_ne!(mixed_physical.stable_hash(), fresh_physical.stable_hash());
    assert_ne!(mixed_physical.stable_hash(), all_pre_092_hash);

    let source_service = source(mixed_db.clone(), root.path());
    let fixture = seed_migrated_fixture(&source_service).await;
    let snapshot = source_service.create_full_backup().await.unwrap().unwrap();
    source_service
        .verify_snapshot(&snapshot.snapshot_id)
        .await
        .unwrap();

    verify_schema_migration_backup(
        root.path().join("backups"),
        &snapshot.snapshot_id,
        &mixed_physical.stable_hash(),
    )
    .await
    .unwrap();
    assert!(
        verify_schema_migration_backup(
            root.path().join("backups"),
            &snapshot.snapshot_id,
            &all_pre_092_hash,
        )
        .await
        .is_err()
    );

    let restored_root = root.path().join("restored-mixed");
    let target = BackupService::new_for_offline_restore(
        fresh_db,
        ObjectStorageServiceConfig {
            backend: "local".into(),
            local_path: restored_root.clone(),
        },
        BackupServiceConfig {
            repository_path: root.path().join("backups"),
        },
    )
    .unwrap();
    target
        .restore_full_backup(&snapshot.snapshot_id)
        .await
        .unwrap();
    assert_migrated_fixture_restored(&target, &restored_root, &fixture).await;
}

#[tokio::test]
async fn restore_strictly_rejects_incompatible_types_constraints_indexes_defaults_and_tampering() {
    let root = tempfile::tempdir().unwrap();
    let migrated_db = additively_migrated_pre_092_database(&[]).await;
    let source_service = source(migrated_db.clone(), root.path());
    setting(&migrated_db).await;
    let snapshot = source_service.create_full_backup().await.unwrap().unwrap();
    let original = load_manifest(
        &source_service.repository,
        Uuid::parse_str(&snapshot.snapshot_id).unwrap(),
    )
    .await
    .unwrap();
    let authenticator = source_service
        .repository
        .manifest_authenticator()
        .expect("test backup repository must carry manifest authentication")
        .clone();

    let fresh_db = database().await;
    let fresh_physical = DefaultBackend::introspect_schema(fresh_db.pool())
        .await
        .unwrap();
    let target_model = SchemaModel::from_entities(&entity_metadata());
    let descriptor_hash = fresh_db
        .schema_snapshot("test", &entity_metadata())
        .schema_hash;

    // 1. Incompatible column type (`TEXT` -> `INTEGER`).
    let mut wrong_type = fresh_physical.clone();
    wrong_type
        .tables
        .iter_mut()
        .find(|t| t.table_name == "app_settings")
        .unwrap()
        .columns
        .iter_mut()
        .find(|c| c.name == "value")
        .unwrap()
        .sql_type = "INTEGER".into();

    // 2. Incompatible nullability constraint.
    let mut wrong_nullability = fresh_physical.clone();
    wrong_nullability
        .tables
        .iter_mut()
        .find(|t| t.table_name == "app_settings")
        .unwrap()
        .columns
        .iter_mut()
        .find(|c| c.name == "description")
        .unwrap()
        .nullable = false;

    // 3. Incompatible CHECK constraint.
    let mut wrong_check = fresh_physical.clone();
    wrong_check
        .tables
        .iter_mut()
        .find(|t| t.table_name == "app_settings")
        .unwrap()
        .check_constraints
        .push(CheckConstraintModel {
            name: "ck_value_non_empty".into(),
            expression: "length(value) > 0".into(),
        });

    // 4. Incompatible UNIQUE constraint.
    let mut wrong_unique = fresh_physical.clone();
    wrong_unique
        .tables
        .iter_mut()
        .find(|t| t.table_name == "app_settings")
        .unwrap()
        .columns
        .iter_mut()
        .find(|c| c.name == "description")
        .unwrap()
        .is_unique = true;

    // 5. Incompatible FOREIGN KEY constraint.
    let mut wrong_fk = fresh_physical.clone();
    wrong_fk
        .tables
        .iter_mut()
        .find(|t| t.table_name == "app_settings")
        .unwrap()
        .foreign_keys
        .push(ForeignKeyModel::single(
            "id",
            "users",
            "id",
            false,
            graphql_orm::graphql::orm::DeletePolicy::Cascade,
        ));

    // 6. Incompatible index (dropped declared index).
    let mut missing_index = fresh_physical.clone();
    let users_table = missing_index
        .tables
        .iter_mut()
        .find(|t| t.table_name == "users")
        .unwrap();
    assert!(!users_table.indexes.is_empty());
    users_table.indexes.pop();

    // 7. Incompatible non-timestamp default (`0` -> `1`).
    let mut wrong_default = fresh_physical.clone();
    wrong_default
        .tables
        .iter_mut()
        .find(|t| t.table_name == "users")
        .unwrap()
        .columns
        .iter_mut()
        .find(|c| c.name == "recovery_codes_remaining")
        .unwrap()
        .default = Some("1".into());

    // 8. `unixepoch()` on a non-timestamp TEXT column whose target default is not `strftime(...)`.
    let mut unixepoch_on_non_timestamp = fresh_physical.clone();
    unixepoch_on_non_timestamp
        .tables
        .iter_mut()
        .find(|t| t.table_name == "app_settings")
        .unwrap()
        .columns
        .iter_mut()
        .find(|c| c.name == "description")
        .unwrap()
        .default = Some("unixepoch()".into());
    assert_ne!(
        canonical_restore_physical_schema(&unixepoch_on_non_timestamp, &target_model).stable_hash(),
        fresh_physical.stable_hash(),
        "normalization must never touch non-timestamp TEXT columns"
    );

    // 9. Pre-0.92 schema with a missing index (must NOT match the legacy pre-0.92 path).
    let mut pre_092_missing_index = pre_092_physical_schema(&fresh_physical, &target_model);
    pre_092_missing_index
        .tables
        .iter_mut()
        .find(|t| t.table_name == "users")
        .unwrap()
        .indexes
        .pop();

    let incompatible_models = [
        ("wrong_type", wrong_type),
        ("wrong_nullability", wrong_nullability),
        ("wrong_check", wrong_check),
        ("wrong_unique", wrong_unique),
        ("wrong_fk", wrong_fk),
        ("missing_index", missing_index),
        ("wrong_default", wrong_default),
        ("unixepoch_non_timestamp", unixepoch_on_non_timestamp),
        ("pre_092_missing_index", pre_092_missing_index),
    ];

    for (label, model) in incompatible_models {
        let mut altered = original.clone();
        altered.metadata.clear();
        altered.graphql_orm_schema_hash =
            SchemaIdentity::new(&model.stable_hash(), &descriptor_hash).encode();
        graphql_orm_backup::authenticate_manifest(&authenticator, &mut altered).unwrap();
        source_service
            .repository
            .put_blob(
                &snapshot.manifest_key,
                Bytes::from(serde_json::to_vec(&altered).unwrap()),
            )
            .await
            .unwrap();

        let object_root = root.path().join(format!("rejected-{label}"));
        let recovery = BackupService::new_for_offline_restore(
            fresh_db.clone(),
            ObjectStorageServiceConfig {
                backend: "local".into(),
                local_path: object_root.clone(),
            },
            BackupServiceConfig {
                repository_path: root.path().join("backups"),
            },
        )
        .unwrap();
        let error = recovery
            .restore_full_backup(&snapshot.snapshot_id)
            .await
            .expect_err(&format!("case {label} must be rejected"));
        assert!(
            format!("{error:#}").contains("restore schema is incompatible"),
            "case {label} returned unexpected error: {error:#}"
        );
        let adapter = LibrarianBackupDatabaseAdapter::new(fresh_db.clone(), "test".into());
        assert!(adapter.restore_target_is_empty().await.unwrap());
        assert!(!object_root.exists(), "case {label} created object root");
    }

    // 10. Authenticated manifest with malformed `source_physical_schema_hash` metadata is
    // rejected before any writes and cannot authorize a reviewed migration.
    let mut bad_metadata = original.clone();
    bad_metadata.metadata.insert(
        SOURCE_PHYSICAL_SCHEMA_HASH_METADATA_KEY.to_string(),
        "not-a-16-hex-hash".to_string(),
    );
    graphql_orm_backup::authenticate_manifest(&authenticator, &mut bad_metadata).unwrap();
    source_service
        .repository
        .put_blob(
            &snapshot.manifest_key,
            Bytes::from(serde_json::to_vec(&bad_metadata).unwrap()),
        )
        .await
        .unwrap();
    let bad_meta_root = root.path().join("rejected-bad-metadata");
    let recovery = BackupService::new_for_offline_restore(
        fresh_db.clone(),
        ObjectStorageServiceConfig {
            backend: "local".into(),
            local_path: bad_meta_root.clone(),
        },
        BackupServiceConfig {
            repository_path: root.path().join("backups"),
        },
    )
    .unwrap();
    let error = recovery
        .restore_full_backup(&snapshot.snapshot_id)
        .await
        .unwrap_err();
    assert!(
        format!("{error:#}").contains("restore metadata rejected"),
        "{error:#}"
    );
    assert!(!bad_meta_root.exists());
    assert!(
        verify_schema_migration_backup(
            root.path().join("backups"),
            &snapshot.snapshot_id,
            &fresh_physical.stable_hash(),
        )
        .await
        .is_err()
    );

    // 11. Tampering with `source_physical_schema_hash` metadata without re-authenticating
    // fails manifest verification and restore before any writes.
    let mut tampered = original.clone();
    tampered.metadata.insert(
        SOURCE_PHYSICAL_SCHEMA_HASH_METADATA_KEY.to_string(),
        "0000000000000000".to_string(),
    );
    source_service
        .repository
        .put_blob(
            &snapshot.manifest_key,
            Bytes::from(serde_json::to_vec(&tampered).unwrap()),
        )
        .await
        .unwrap();
    let tampered_root = root.path().join("rejected-tampered");
    let recovery = BackupService::new_for_offline_restore(
        fresh_db.clone(),
        ObjectStorageServiceConfig {
            backend: "local".into(),
            local_path: tampered_root.clone(),
        },
        BackupServiceConfig {
            repository_path: root.path().join("backups"),
        },
    )
    .unwrap();
    assert!(
        recovery
            .restore_full_backup(&snapshot.snapshot_id)
            .await
            .is_err()
    );
    assert!(!tampered_root.exists());
    assert!(
        verify_full_backup(root.path().join("backups"), &snapshot.snapshot_id)
            .await
            .is_err()
    );
}
