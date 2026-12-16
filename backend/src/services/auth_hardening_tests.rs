//! Account hardening regressions (issues #61, #62, #63): one-time first setup and operator
//! recovery, the invite and reset link lifecycle, and bounded sign-in lookups.
//!
//! Every fixture is an isolated temporary SQLite database with made-up accounts; nothing here
//! touches the network, a real account or real credentials.
use std::sync::Arc;

use graphql_orm::graphql::orm::ReadQueryObserver;
use parking_lot::Mutex;

use super::*;
use crate::graphql::entities::{
    AppSetting, CreateInviteTokenInput, CreateUserInput, PasswordResetToken,
    UpdateInviteTokenInput, UpdateUserInput, User,
};
use crate::services::account_security;
use crate::services::sources::encryption::CredentialEncryption;
use crate::services::sources::service::SourcesServiceConfig;
use crate::services::{DatabaseServiceConfig, ServicesManager};

const PASSWORD: &str = "fixture-only-password";

struct Fixture {
    temp: tempfile::TempDir,
    _services: Arc<ServicesManager>,
    db: Database,
    auth: Arc<AuthService>,
}

async fn start_services(temp: &tempfile::TempDir) -> Arc<ServicesManager> {
    ServicesManager::builder()
        .add_service(DatabaseServiceConfig {
            database_url: format!("sqlite://{}", temp.path().join("hardening.db").display()),
            connect_timeout: std::time::Duration::from_secs(5),
        })
        .add_service(AuthConfig::for_tests())
        .add_service(SourcesServiceConfig::with_key(
            CredentialEncryption::generate_key(),
        ))
        .start()
        .await
        .unwrap()
}

/// A fresh, never-set-up install.
async fn empty_install() -> Fixture {
    let temp = tempfile::tempdir().unwrap();
    let services = start_services(&temp).await;
    let auth = services.get_auth().await.unwrap();
    let db = services.get_database().await.unwrap().pool().clone();
    Fixture {
        temp,
        _services: services,
        db,
        auth,
    }
}

fn registration(email: &str, invite: Option<&str>) -> RegisterInput {
    RegisterInput {
        email: email.into(),
        name: "Fixture".into(),
        password: PASSWORD.into(),
        invite_token: invite.map(str::to_string),
    }
}

async fn admin_of(f: &Fixture) -> LoginResult {
    f.auth
        .register(registration("owner@example.test", None))
        .await
        .unwrap()
}

/// A user row with a placeholder hash, for volume. It can never sign in.
fn filler_user(index: usize) -> CreateUserInput {
    CreateUserInput {
        username: format!("filler{index:05}"),
        email: Some(format!("filler{index:05}@example.test")),
        password_hash: "$argon2id$placeholder-never-verifies".into(),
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
    }
}

async fn marker_rows(db: &Database) -> Vec<AppSetting> {
    AppSetting::query(db.pool())
        .filter(setup::marker_filter())
        .fetch_all()
        .await
        .unwrap()
}

/// Counts reads (statements) and fetched rows on one database handle.
#[derive(Clone, Default)]
struct ReadCounter(Arc<Mutex<(usize, usize)>>);

impl ReadQueryObserver for ReadCounter {
    fn on_read(&self, _sql: &str, fetched_rows: usize) {
        let mut counts = self.0.lock();
        counts.0 += 1;
        counts.1 += fetched_rows;
    }
}

impl ReadCounter {
    fn take(&self) -> (usize, usize) {
        std::mem::take(&mut *self.0.lock())
    }
}

fn observed(db: &Database) -> (Database, ReadCounter) {
    let counter = ReadCounter::default();
    (
        db.clone().with_read_query_observer(counter.clone()),
        counter,
    )
}

// ---------------------------------------------------------------------------------------
// #61: first setup happens once; recovery is an operator action.
// ---------------------------------------------------------------------------------------

#[tokio::test]
async fn first_setup_creates_one_administrator_and_records_it() {
    let f = empty_install().await;
    assert!(f.auth.needs_setup().await.unwrap());
    assert!(marker_rows(&f.db).await.is_empty());

    let admin = admin_of(&f).await;
    assert_eq!(admin.user.role, "admin");
    assert_eq!(marker_rows(&f.db).await.len(), 1);
    assert!(!f.auth.needs_setup().await.unwrap());

    let error = f
        .auth
        .register(registration("second@example.test", None))
        .await
        .unwrap_err();
    assert_eq!(error.to_string(), INVITE_TOKEN_REQUIRED_MESSAGE);
}

#[tokio::test]
async fn simultaneous_first_registrations_make_exactly_one_administrator() {
    let f = empty_install().await;
    let attempts = (0..4).map(|index| {
        let auth = f.auth.clone();
        tokio::spawn(async move {
            auth.register(registration(&format!("racer{index}@example.test"), None))
                .await
        })
    });
    let results = futures::future::join_all(attempts).await;
    let winners: Vec<_> = results
        .into_iter()
        .map(|joined| joined.unwrap())
        .filter_map(Result::ok)
        .collect();
    assert_eq!(winners.len(), 1, "only one racer may complete setup");
    assert_eq!(winners[0].user.role, "admin");
    let users = User::query(f.db.pool()).fetch_all().await.unwrap();
    assert_eq!(users.len(), 1);
    assert_eq!(marker_rows(&f.db).await.len(), 1);
}

#[tokio::test]
async fn losing_every_administrator_never_reopens_setup() {
    let f = empty_install().await;
    let admin = admin_of(&f).await;

    // Disabled.
    User::update_by_id(
        &f.db,
        &admin.user.id,
        UpdateUserInput {
            is_active: Some(false),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert!(!f.auth.needs_setup().await.unwrap());
    assert!(
        f.auth
            .register(registration("intruder@example.test", None))
            .await
            .is_err()
    );

    // Deleted outright: the marker still holds setup closed.
    User::delete_by_id(&f.db, &admin.user.id).await.unwrap();
    assert!(
        User::query(f.db.pool())
            .fetch_all()
            .await
            .unwrap()
            .is_empty()
    );
    assert!(!f.auth.needs_setup().await.unwrap());
    assert!(
        f.auth
            .register(registration("intruder@example.test", None))
            .await
            .is_err()
    );
}

#[tokio::test]
async fn an_upgraded_install_with_accounts_is_closed_and_backfilled_on_restart() {
    let f = empty_install().await;
    admin_of(&f).await;
    // Simulate an install from before the marker existed.
    for row in marker_rows(&f.db).await {
        AppSetting::delete_by_id(&f.db, &row.id).await.unwrap();
    }
    assert!(
        !f.auth.needs_setup().await.unwrap(),
        "existing accounts keep setup closed even without the marker"
    );
    assert!(
        f.auth
            .register(registration("intruder@example.test", None))
            .await
            .is_err()
    );

    // A restart on the same database records it.
    let restarted = start_services(&f.temp).await;
    let db = restarted.get_database().await.unwrap().pool().clone();
    assert_eq!(marker_rows(&db).await.len(), 1);
    assert!(
        !restarted
            .get_auth()
            .await
            .unwrap()
            .needs_setup()
            .await
            .unwrap()
    );

    // And restarting again does not duplicate it.
    drop(restarted);
    let again = start_services(&f.temp).await;
    let db = again.get_database().await.unwrap().pool().clone();
    assert_eq!(marker_rows(&db).await.len(), 1);
}

#[tokio::test]
async fn operator_recovery_restores_an_administrator_with_a_one_time_link() {
    let f = empty_install().await;
    let admin = admin_of(&f).await;
    // The administrator is locked out: disabled, with two-factor sign-in they can't use.
    User::update_by_id(
        &f.db,
        &admin.user.id,
        UpdateUserInput {
            is_active: Some(false),
            role: Some("member".into()),
            totp_secret: Some(Some("encrypted-placeholder".into())),
            recovery_codes_remaining: Some(3),
            ..Default::default()
        },
    )
    .await
    .unwrap();

    assert!(
        recover_administrator(&f.db, &AuthConfig::for_tests(), "nobody@example.test")
            .await
            .is_err()
    );
    let recovery = recover_administrator(&f.db, &AuthConfig::for_tests(), "OWNER@example.test")
        .await
        .unwrap();
    assert!(
        !format!("{recovery:?}").contains(&recovery.reset_path),
        "the link is redacted from Debug output"
    );
    let user = User::get(f.db.pool(), &admin.user.id)
        .await
        .unwrap()
        .unwrap();
    assert!(user.is_active);
    assert_eq!(user.role, "admin");
    assert!(user.totp_secret.is_none());
    assert_eq!(user.recovery_codes_remaining, 0);
    assert!(!f.auth.needs_setup().await.unwrap());

    let token = recovery
        .reset_path
        .strip_prefix("/reset-password?token=")
        .unwrap();
    f.auth
        .reset_password_with_link(token, "recovered-password-1")
        .await
        .unwrap();
    assert!(
        f.auth
            .reset_password_with_link(token, "recovered-password-2")
            .await
            .is_err(),
        "the recovery link works once"
    );
    let signed_in = f
        .auth
        .login("owner@example.test", "recovered-password-1")
        .await
        .unwrap();
    assert_eq!(signed_in.user.role, "admin");
}

#[tokio::test]
async fn operator_recovery_refuses_an_ambiguous_name() {
    let f = empty_install().await;
    admin_of(&f).await;
    // A username equal to someone else's email.
    let mut clash = filler_user(1);
    clash.username = "owner@example.test".into();
    clash.email = Some("other@example.test".into());
    User::insert(&f.db, clash).await.unwrap();
    assert!(
        recover_administrator(&f.db, &AuthConfig::for_tests(), "owner@example.test")
            .await
            .is_err()
    );
}

// ---------------------------------------------------------------------------------------
// #62: invite and reset link lifecycle.
// ---------------------------------------------------------------------------------------

#[tokio::test]
async fn invites_default_to_one_use_and_a_bounded_life_and_store_only_a_hash() {
    let f = empty_install().await;
    let admin = admin_of(&f).await;
    let created = f
        .auth
        .admin_create_invite(&admin.user.id, "member", None, None)
        .await
        .unwrap();
    let (selector, secret) = account_security::split_invite_token(&created.token).unwrap();
    assert_eq!(selector, created.invite_id);
    let stored = InviteToken::get(f.db.pool(), &created.invite_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.max_uses, Some(1));
    let expires = parse_time(stored.expires_at.as_deref().unwrap()).unwrap();
    let now = OffsetDateTime::now_utc();
    assert!(expires > now + Duration::days(6) && expires <= now + Duration::days(7));
    assert!(!stored.token.contains(secret));
    assert!(!format!("{stored:?}").contains(secret));
    assert!(!format!("{created:?}").contains(secret));

    // The right id with the wrong secret, and the secret alone, are both refused.
    let forged = account_security::compose_invite_token(&created.invite_id, "not-the-secret");
    for wrong in [forged.as_str(), secret, created.invite_id.as_str()] {
        assert!(
            f.auth
                .register(registration("guess@example.test", Some(wrong)))
                .await
                .is_err()
        );
    }
    f.auth
        .register(registration("guest@example.test", Some(&created.token)))
        .await
        .unwrap();
    assert!(
        f.auth
            .register(registration("guest2@example.test", Some(&created.token)))
            .await
            .is_err(),
        "a one-use invite works once"
    );
}

#[tokio::test]
async fn simultaneous_redemptions_of_a_one_use_invite_admit_one_account() {
    let f = empty_install().await;
    let admin = admin_of(&f).await;
    let created = f
        .auth
        .admin_create_invite(&admin.user.id, "member", Some(1), Some(1))
        .await
        .unwrap();
    let attempts = (0..4).map(|index| {
        let auth = f.auth.clone();
        let token = created.token.clone();
        tokio::spawn(async move {
            auth.register(registration(
                &format!("invitee{index}@example.test"),
                Some(&token),
            ))
            .await
        })
    });
    let admitted = futures::future::join_all(attempts)
        .await
        .into_iter()
        .map(|joined| joined.unwrap())
        .filter(Result::is_ok)
        .count();
    assert_eq!(admitted, 1);
    let invite = InviteToken::get(f.db.pool(), &created.invite_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(invite.use_count, 1);
    assert!(!invite.is_active);
    assert_eq!(User::query(f.db.pool()).fetch_all().await.unwrap().len(), 2);
}

#[tokio::test]
async fn revoked_expired_and_deleted_invites_are_refused() {
    let f = empty_install().await;
    let admin = admin_of(&f).await;
    let make = || {
        f.auth
            .admin_create_invite(&admin.user.id, "member", Some(5), Some(7))
    };

    let revoked = make().await.unwrap();
    InviteToken::update_by_id(
        &f.db,
        &revoked.invite_id,
        UpdateInviteTokenInput {
            is_active: Some(false),
            ..Default::default()
        },
    )
    .await
    .unwrap();

    let expired = make().await.unwrap();
    InviteToken::update_by_id(
        &f.db,
        &expired.invite_id,
        UpdateInviteTokenInput {
            expires_at: Some(Some(format_time(
                OffsetDateTime::now_utc() - Duration::minutes(1),
            ))),
            ..Default::default()
        },
    )
    .await
    .unwrap();

    let deleted = make().await.unwrap();
    InviteToken::delete_by_id(&f.db, &deleted.invite_id)
        .await
        .unwrap();

    for (index, token) in [&revoked.token, &expired.token, &deleted.token]
        .into_iter()
        .enumerate()
    {
        let error = f
            .auth
            .register(registration(
                &format!("late{index}@example.test"),
                Some(token),
            ))
            .await
            .unwrap_err();
        assert_eq!(error.to_string(), INVITE_TOKEN_REQUIRED_MESSAGE);
    }
}

#[tokio::test]
async fn an_older_invite_without_a_selector_still_redeems_once() {
    let f = empty_install().await;
    let admin = admin_of(&f).await;
    let raw = account_security::generate_invite_token();
    InviteToken::insert(
        &f.db,
        CreateInviteTokenInput {
            token: account_security::hash_invite_token(&raw),
            created_by: admin.user.id.clone(),
            library_ids: Vec::new(),
            role: "member".into(),
            access_level: "full".into(),
            expires_at: None,
            max_uses: Some(1),
            use_count: 0,
            apply_restrictions: false,
            restrictions_template: None,
            is_active: true,
        },
    )
    .await
    .unwrap();
    f.auth
        .register(registration("legacy@example.test", Some(&raw)))
        .await
        .unwrap();
    assert!(
        f.auth
            .register(registration("legacy2@example.test", Some(&raw)))
            .await
            .is_err()
    );
}

#[tokio::test]
async fn members_cannot_issue_invites_or_reset_links() {
    let f = empty_install().await;
    let admin = admin_of(&f).await;
    let invite = f
        .auth
        .admin_create_invite(&admin.user.id, "member", None, None)
        .await
        .unwrap();
    let member = f
        .auth
        .register(registration("member@example.test", Some(&invite.token)))
        .await
        .unwrap();
    assert_eq!(member.user.role, "member");
    assert!(
        f.auth
            .admin_create_invite(&member.user.id, "admin", None, None)
            .await
            .is_err()
    );
    assert!(
        f.auth
            .admin_create_reset_link(&member.user.id, &admin.user.id)
            .await
            .is_err()
    );
}

#[tokio::test]
async fn a_reset_link_is_spent_by_exactly_one_of_simultaneous_uses() {
    let f = empty_install().await;
    let admin = admin_of(&f).await;
    let (token, _) = f
        .auth
        .admin_create_reset_link(&admin.user.id, &admin.user.id)
        .await
        .unwrap();

    // A rejected password does not burn the link.
    assert!(
        f.auth
            .reset_password_with_link(&token, "short")
            .await
            .is_err()
    );

    let attempts = (0..4).map(|index| {
        let auth = f.auth.clone();
        let token = token.clone();
        tokio::spawn(async move {
            auth.reset_password_with_link(&token, &format!("raced-password-{index}"))
                .await
        })
    });
    let succeeded = futures::future::join_all(attempts)
        .await
        .into_iter()
        .map(|joined| joined.unwrap())
        .filter(Result::is_ok)
        .count();
    assert_eq!(succeeded, 1);
    assert!(
        PasswordResetToken::query(f.db.pool())
            .fetch_all()
            .await
            .unwrap()
            .is_empty(),
        "a used reset removes the account's link rows"
    );
    assert!(f.auth.login("owner@example.test", PASSWORD).await.is_err());
}

#[tokio::test]
async fn invalid_reset_links_are_refused_without_echoing_them() {
    let f = empty_install().await;
    admin_of(&f).await;
    for bogus in ["", "not-a-token", "a.b.c", &"x".repeat(4096)] {
        let error = f
            .auth
            .reset_password_with_link(bogus, "whatever-password-1")
            .await
            .unwrap_err()
            .to_string();
        if !bogus.is_empty() {
            assert!(
                !error.contains(bogus),
                "errors never echo the submitted token"
            );
        }
    }
}

// ---------------------------------------------------------------------------------------
// #63: bounded lookups.
// ---------------------------------------------------------------------------------------

const VOLUME: usize = 600;

#[tokio::test]
async fn sign_in_name_lookups_read_a_bounded_number_of_rows() {
    let f = empty_install().await;
    admin_of(&f).await;
    for index in 0..VOLUME {
        User::insert(&f.db, filler_user(index)).await.unwrap();
    }
    let mut mixed = filler_user(VOLUME + 1);
    mixed.username = "MixedCase".into();
    mixed.email = Some("Mixed.Case@Example.test".into());
    User::insert(&f.db, mixed).await.unwrap();

    let (db, counter) = observed(&f.db);
    let store = LibrarianAuthStore::new(db);

    // Exact spelling: one indexed read.
    let found = store.users_by_principal("filler00321").await.unwrap();
    assert_eq!(found.len(), 1);
    let (reads, rows) = counter.take();
    assert_eq!(reads, 1);
    assert!(rows <= 1, "{rows} rows read");

    // Typed in another case than stored: exact read misses, then one bounded folded read.
    let found = store
        .users_by_principal("  mixed.case@EXAMPLE.TEST ")
        .await
        .unwrap();
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].username, "MixedCase");
    let (reads, rows) = counter.take();
    assert!(reads <= 2);
    assert!(rows <= 1, "{rows} rows read");

    // Unknown and wildcard names: at most two reads, no rows.
    for unknown in ["nobody@example.test", "%", "filler_____", "%@example.test"] {
        assert!(store.users_by_principal(unknown).await.unwrap().is_empty());
        let (reads, rows) = counter.take();
        assert!(reads <= 2);
        assert_eq!(rows, 0, "{unknown} read {rows} rows");
    }

    // Oversized input is never queried.
    assert!(
        store
            .users_by_principal(&"a".repeat(10_000))
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(counter.take().0, 0);

    // The setup check reads at most one row per table.
    store.setup_state().await.unwrap();
    let (reads, rows) = counter.take();
    assert_eq!(reads, 2);
    assert!(rows <= 2);
}

#[tokio::test]
async fn refresh_and_invite_lookups_stay_bounded_under_volume_and_sessions_still_work() {
    let f = empty_install().await;
    let admin = admin_of(&f).await;
    // Many stored sessions of other accounts, written as the credential store writes them.
    let filler = User::insert(&f.db, filler_user(0)).await.unwrap();
    let now = OffsetDateTime::now_utc();
    for index in 0..VOLUME {
        RefreshToken::insert(
            &f.db,
            CreateRefreshTokenInput {
                id: Uuid::new_v4().to_string(),
                user_id: filler.id.clone(),
                token_hash: format!("{index:064x}"),
                session_id: Uuid::new_v4().to_string(),
                session_family_id: Uuid::new_v4().to_string(),
                scopes: Vec::new(),
                session: "{}".into(),
                grant_source: None,
                roles: None,
                authorization_roles: None,
                ip_address: None,
                user_agent: None,
                expires_at: format_time(now + Duration::days(1)),
                session_expires_at: None,
                last_used_at: None,
                revoked_at: None,
                replaced_by_token_id: None,
                revocation_reason: None,
            },
        )
        .await
        .unwrap();
    }
    let mut invite = None;
    for _ in 0..50 {
        invite = Some(
            f.auth
                .admin_create_invite(&admin.user.id, "member", Some(1), Some(7))
                .await
                .unwrap(),
        );
    }
    let invite = invite.unwrap();

    let (db, counter) = observed(&f.db);
    let store = LibrarianAuthStore::new(db.clone());
    let wanted = format!("{:064x}", VOLUME / 2);
    let found = store.find_refresh_token_by_hash(&wanted).await.unwrap();
    assert_eq!(found.unwrap().token_hash, wanted);
    let (reads, rows) = counter.take();
    assert_eq!(reads, 1);
    assert_eq!(rows, 1);
    assert!(
        store
            .find_refresh_token_by_hash("missing")
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(counter.take(), (1, 0));

    let matched = f.auth.find_invite(&db, &invite.token).await.unwrap();
    assert_eq!(matched.unwrap().id, invite.invite_id);
    let (reads, rows) = counter.take();
    assert!(reads <= 1, "{reads} reads");
    assert!(rows <= 1, "{rows} rows");

    // Sign in, refresh, sign out and recover still work with all of that stored.
    let session = f.auth.login("owner@example.test", PASSWORD).await.unwrap();
    let refreshed = f
        .auth
        .refresh_token(&session.tokens.refresh_token)
        .await
        .unwrap();
    f.auth
        .validate_access_token(&refreshed.access_token)
        .await
        .unwrap();
    f.auth.logout(&refreshed.refresh_token).await.unwrap();
    assert!(
        f.auth
            .refresh_token(&refreshed.refresh_token)
            .await
            .is_err()
    );
    let (link, _) = f
        .auth
        .admin_create_reset_link(&admin.user.id, &admin.user.id)
        .await
        .unwrap();
    f.auth
        .reset_password_with_link(&link, "after-volume-password")
        .await
        .unwrap();
    f.auth
        .login("OWNER@example.test", "after-volume-password")
        .await
        .unwrap();
}

#[tokio::test]
async fn graphql_cannot_filter_on_the_refresh_token_hash() {
    use async_graphql::{EmptyMutation, EmptySubscription, Request, Schema};
    use graphql_orm::graphql::auth::AuthSubject;

    use crate::graphql::entities::RefreshTokenQueries;
    use crate::services::database::DatabaseService;
    use crate::services::graphql::entities::torrent::authorization_tests::{account, fixture};

    let db = DatabaseService::new(fixture().await).pool().clone();
    let admin = account(&db, "admin").await;
    let schema = Schema::build(RefreshTokenQueries, EmptyMutation, EmptySubscription)
        .extension(graphql_orm::graphql::input_validation::GeneratedInputValidation)
        .data(db.clone())
        .finish();
    let run = |document: &'static str| {
        let request = Request::new(document)
            .data(admin.clone())
            .data(admin.user_id.clone())
            .data(AuthSubject::from_parts(
                admin.user_id.clone(),
                vec![admin.role.clone().unwrap()],
                vec![],
                None,
            ));
        schema.execute(request)
    };
    // The administrator can list sessions...
    let listed = run("{ refreshTokens { edges { node { id } } } }").await;
    assert!(listed.errors.is_empty(), "{:?}", listed.errors);
    // ...but cannot use the private hash as a lookup oracle: the field does not exist in the
    // GraphQL filter, so validation rejects the document before any resolver runs.
    let filtered =
        run(r#"{ refreshTokens(where: { tokenHash: { eq: "00" } }) { edges { node { id } } } }"#)
            .await;
    assert!(
        filtered
            .errors
            .iter()
            .any(|error| error.message.contains("tokenHash")),
        "filtering on tokenHash through GraphQL must be refused: {:?}",
        filtered.errors
    );
    let nested = run(
        r#"{ refreshTokens(where: { or: [{ not: { tokenHash: { eq: "00" } } }] }) { edges { node { id } } } }"#,
    )
    .await;
    assert!(!nested.errors.is_empty(), "nested tokenHash filter refused");
    let ordered =
        run(r#"{ refreshTokens(orderBy: [{ tokenHash: ASC }]) { edges { node { id } } } }"#).await;
    assert!(
        !ordered.errors.is_empty(),
        "tokenHash is not an order field"
    );
    let output = run("{ refreshTokens { edges { node { id tokenHash } } } }").await;
    assert!(
        !output.errors.is_empty(),
        "tokenHash is not an output field"
    );
}

/// The merged public schema never mentions the refresh-token hash: not as an output, a filter
/// (including the nested and/or/not inputs, which reuse the same type) or an order field.
#[tokio::test]
async fn public_schema_has_no_refresh_token_hash_surface() {
    let pool = crate::db::DbPool::connect("sqlite::memory:").await.unwrap();
    let schema = crate::graphql::build_schema(
        crate::services::DatabaseService::new(crate::db::Database::new(pool))
            .pool()
            .clone(),
        (),
        Arc::new(ServicesManager::new()),
    );
    let sdl = schema.sdl();
    for type_name in [
        "type RefreshToken ",
        "input RefreshTokenWhereInput ",
        "input RefreshTokenOrderByInput ",
    ] {
        let start = sdl
            .find(type_name)
            .unwrap_or_else(|| panic!("{type_name} missing from SDL"));
        let body = &sdl[start..start + sdl[start..].find('}').unwrap()];
        assert!(!body.contains("tokenHash"), "{type_name} exposes tokenHash");
        if type_name.starts_with("input RefreshTokenWhereInput") {
            // The trusted filter is gone, the public ones remain.
            assert!(body.contains("userId: StringFilter"), "{body}");
            assert!(body.contains("sessionId: StringFilter"), "{body}");
        }
    }
    // The generated Rust filter still carries the trusted field for the credential store.
    let trusted = RefreshTokenWhereInput {
        token_hash: Some(StringFilter {
            eq: Some("00".into()),
            ..Default::default()
        }),
        ..Default::default()
    };
    assert!(trusted.token_hash.is_some());
}
