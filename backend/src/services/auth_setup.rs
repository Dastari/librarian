//! First setup, sign-in name lookups and operator recovery (issues #61 and #63).
//!
//! **First setup happens once.** Creating the first administrator records a durable marker
//! (`AppSetting` [`SETUP_MARKER_KEY`]) in the same serialised transaction that inserts the
//! account. Setup is open only while there is neither a marker nor any account at all:
//!
//! | marker | accounts | active admin | result |
//! |--------|----------|--------------|--------|
//! | no     | none     | –            | setup open (fresh install) |
//! | no     | some     | any          | closed; the marker is backfilled at startup (upgrade) |
//! | yes    | any      | yes          | closed |
//! | yes    | any      | none         | closed; an operator must run `librarian accounts recover-admin` |
//!
//! Disabling, demoting or deleting every administrator therefore never re-opens public setup.
//! Recovery is an offline operator action ([`recover_administrator`]): it needs shell access to
//! the server and the configured signing secret, makes the named account an active
//! administrator, turns its two-factor sign-in off and prints a one-time reset link path.
//!
//! **Sign-in names are looked up, not scanned.** [`LibrarianAuthStore::users_by_principal`]
//! asks for exact matches on the indexed `username`/`email` columns first and only then for a
//! bounded case-insensitive match, so a sign-in reads a handful of rows however many accounts
//! exist. Name comparison stays ASCII case-insensitive, as before.

use anyhow::{Result, anyhow};
use graphql_orm::DefaultBackend;
use graphql_orm::graphql::filters::StringFilter;
use graphql_orm::graphql::orm::{
    DatabaseFilter, Entity, EntityQuery, FromSqlRow, MutationContext, PageInput,
};
use time::{Duration, OffsetDateTime};
use tracing::{info, warn};

use super::{AuthConfig, InnerAuth, LibrarianAuthStore, format_time};
use crate::db::Database;
use crate::graphql::entities::{
    AppSetting, AppSettingWhereInput, CreateAppSettingInput, PasswordResetToken,
    PasswordResetTokenWhereInput, UpdateUserInput, User, UserWhereInput,
};
use crate::services::account_security::{RESET_LINK_TTL_HOURS, ResetLinkStore};

/// The `AppSetting` key recording that first setup finished. Its value is when.
pub const SETUP_MARKER_KEY: &str = "auth.setup_completed_at";
const SETUP_MARKER_CATEGORY: &str = "system";
const SETUP_MARKER_DESCRIPTION: &str = "When the first administrator was created. While this is set, \
     registration always needs an invite; recover access with `librarian accounts recover-admin`.";

/// The most rows one sign-in name lookup reads.
pub(super) const PRINCIPAL_MATCH_LIMIT: i64 = 8;
/// Longer sign-in names are never looked up.
pub(super) const MAX_PRINCIPAL_CHARS: usize = 320;

/// Where first setup stands, read from the database.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SetupState {
    pub marker: bool,
    pub any_account: bool,
}

impl SetupState {
    /// Public first-run registration is allowed only on an empty, never-set-up install.
    pub fn needs_setup(self) -> bool {
        !self.marker && !self.any_account
    }
}

fn string_eq(value: &str) -> StringFilter {
    StringFilter {
        eq: Some(value.to_string()),
        ..Default::default()
    }
}

fn string_in(values: Vec<String>) -> StringFilter {
    StringFilter {
        in_list: Some(values),
        ..Default::default()
    }
}

fn spellings(value: &str) -> Vec<String> {
    let lower = value.to_ascii_lowercase();
    if lower == value {
        vec![lower]
    } else {
        vec![value.to_string(), lower]
    }
}

/// A case-insensitive whole-value match: prefix and suffix both equal to `value`. The ORM
/// escapes LIKE wildcards; results are rechecked exactly in Rust.
fn folded(value: &str) -> StringFilter {
    StringFilter {
        starts_with: Some(value.to_string()),
        ends_with: Some(value.to_string()),
        ..Default::default()
    }
}

pub(super) fn marker_filter() -> AppSettingWhereInput {
    AppSettingWhereInput {
        key: Some(string_eq(SETUP_MARKER_KEY)),
        ..Default::default()
    }
}

pub(super) fn marker_input() -> CreateAppSettingInput {
    CreateAppSettingInput {
        key: SETUP_MARKER_KEY.to_string(),
        value: serde_json::Value::String(format_time(OffsetDateTime::now_utc())).to_string(),
        description: Some(SETUP_MARKER_DESCRIPTION.to_string()),
        category: SETUP_MARKER_CATEGORY.to_string(),
    }
}

/// Exact (indexed) match on username or email, as typed and lower-cased.
fn exact_principal_filter(principal: &str) -> UserWhereInput {
    UserWhereInput {
        or: Some(vec![
            UserWhereInput {
                username: Some(string_in(spellings(principal))),
                ..Default::default()
            },
            UserWhereInput {
                email: Some(string_in(spellings(principal))),
                ..Default::default()
            },
        ]),
        ..Default::default()
    }
}

fn folded_principal_filter(principal: &str) -> UserWhereInput {
    UserWhereInput {
        or: Some(vec![
            UserWhereInput {
                username: Some(folded(principal)),
                ..Default::default()
            },
            UserWhereInput {
                email: Some(folded(principal)),
                ..Default::default()
            },
        ]),
        ..Default::default()
    }
}

pub(super) fn exact_email_filter(email: &str) -> UserWhereInput {
    UserWhereInput {
        email: Some(string_in(spellings(email))),
        ..Default::default()
    }
}

pub(super) fn folded_email_filter(email: &str) -> UserWhereInput {
    UserWhereInput {
        email: Some(folded(email)),
        ..Default::default()
    }
}

pub(super) fn matches_principal(user: &User, principal: &str) -> bool {
    user.username.eq_ignore_ascii_case(principal)
        || user
            .email
            .as_deref()
            .is_some_and(|email| email.eq_ignore_ascii_case(principal))
}

pub(super) fn email_taken(users: &[User], email: &str) -> bool {
    users.iter().any(|user| {
        user.email
            .as_deref()
            .is_some_and(|existing| existing.eq_ignore_ascii_case(email))
    })
}

fn usable_principal(principal: &str) -> Option<&str> {
    let principal = principal.trim();
    (!principal.is_empty() && principal.chars().count() <= MAX_PRINCIPAL_CHARS).then_some(principal)
}

fn store_error(error: impl std::fmt::Display) -> agql_auth::AuthError {
    agql_auth::AuthError::Store(error.to_string())
}

/// One filtered read of at most `limit` rows through the entity layer, against the
/// `Database` itself so read observers (diagnostics, the load tests) see it.
pub(super) async fn read_bounded<T, F>(
    db: &Database,
    filter: F,
    limit: i64,
) -> graphql_orm::Result<Vec<T>>
where
    T: Entity + FromSqlRow<DefaultBackend> + Clone + Send + Sync + 'static,
    F: DatabaseFilter + Clone + Send + Sync + 'static,
{
    EntityQuery::<T>::new()
        .filter_with_entity_matching(&filter)
        .paginate(&PageInput {
            limit: Some(limit),
            offset: None,
        })
        .fetch_all(db)
        .await
}

impl LibrarianAuthStore {
    /// Accounts whose username or email is `principal` (ASCII case ignored), in username order.
    /// Reads at most two bounded queries; never the whole table.
    pub(super) async fn users_by_principal(
        &self,
        principal: &str,
    ) -> agql_auth::AuthResult<Vec<User>> {
        let Some(principal) = usable_principal(principal) else {
            return Ok(Vec::new());
        };
        let mut found: Vec<User> = read_bounded::<User, _>(
            &self.db,
            exact_principal_filter(principal),
            PRINCIPAL_MATCH_LIMIT,
        )
        .await
        .map_err(store_error)?
        .into_iter()
        .filter(|user| matches_principal(user, principal))
        .collect();
        if found.is_empty() {
            // Rows stored in mixed case ("Alice@Example.test") that the exact lookup can't see.
            found = read_bounded::<User, _>(
                &self.db,
                folded_principal_filter(principal),
                PRINCIPAL_MATCH_LIMIT,
            )
            .await
            .map_err(store_error)?
            .into_iter()
            .filter(|user| matches_principal(user, principal))
            .collect();
        }
        found.sort_by(|left, right| left.username.cmp(&right.username));
        Ok(found)
    }

    pub(super) async fn setup_state(&self) -> agql_auth::AuthResult<SetupState> {
        let marker = !read_bounded::<AppSetting, _>(&self.db, marker_filter(), 1)
            .await
            .map_err(store_error)?
            .is_empty();
        let any_account = !read_bounded::<User, _>(&self.db, UserWhereInput::default(), 1)
            .await
            .map_err(store_error)?
            .is_empty();
        Ok(SetupState {
            marker,
            any_account,
        })
    }
}

/// Accounts with this email (ASCII case ignored), read inside a transaction.
pub(super) async fn accounts_with_email(
    transaction: &mut MutationContext<'_>,
    email: &str,
) -> Result<Vec<User>> {
    let Some(email) = usable_principal(email) else {
        return Ok(Vec::new());
    };
    let exact = transaction
        .query::<User>()
        .filter(exact_email_filter(email))
        .limit(PRINCIPAL_MATCH_LIMIT)
        .fetch_all()
        .await?;
    if email_taken(&exact, email) {
        return Ok(exact);
    }
    Ok(transaction
        .query::<User>()
        .filter(folded_email_filter(email))
        .limit(PRINCIPAL_MATCH_LIMIT)
        .fetch_all()
        .await?)
}

/// Startup: record setup on installs that finished it before the marker existed, and say
/// when no administrator can sign in. Never opens setup.
pub(super) async fn reconcile_setup_marker(db: &Database) -> Result<SetupState> {
    let store = LibrarianAuthStore::new(db.clone());
    let state = store
        .setup_state()
        .await
        .map_err(|error| anyhow!(error.to_string()))?;
    if state.any_account && !state.marker {
        AppSetting::insert(db, marker_input()).await?;
        info!("Recorded that first setup is complete for this existing installation");
    }
    if state.any_account || state.marker {
        let admins = User::query(db.pool())
            .filter(UserWhereInput {
                role: Some(string_eq("admin")),
                is_active: Some(graphql_orm::graphql::filters::BoolFilter {
                    eq: Some(true),
                    ..Default::default()
                }),
                ..Default::default()
            })
            .limit(1)
            .fetch_all()
            .await?;
        if admins.is_empty() {
            warn!(
                "No active administrator can sign in. Registration stays invite-only; stop the \
                 server and run `librarian accounts recover-admin --account <name-or-email>`"
            );
        }
    }
    Ok(SetupState {
        marker: state.marker || state.any_account,
        any_account: state.any_account,
    })
}

/// What [`recover_administrator`] did. The reset path is secret: show it once, to the
/// operator, and never log it.
pub struct AdminRecovery {
    pub username: String,
    pub reset_path: String,
    pub expires_at: OffsetDateTime,
}

impl std::fmt::Debug for AdminRecovery {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AdminRecovery")
            .field("username", &self.username)
            .field("reset_path", &"[redacted]")
            .field("expires_at", &self.expires_at)
            .finish()
    }
}

/// Operator recovery, run offline from the CLI while the server is stopped: make the named
/// account an active administrator, turn its two-factor sign-in off, revoke its sessions (the
/// User update hook) and issue a one-time reset link. Records setup as complete. Every write
/// goes through the entity layer.
pub async fn recover_administrator(
    db: &Database,
    config: &AuthConfig,
    principal: &str,
) -> Result<AdminRecovery> {
    let store = LibrarianAuthStore::new(db.clone());
    let mut accounts = store
        .users_by_principal(principal)
        .await
        .map_err(|error| anyhow!(error.to_string()))?;
    let user = match accounts.len() {
        0 => return Err(anyhow!("No account has that username or email")),
        1 => accounts.remove(0),
        _ => {
            return Err(anyhow!(
                "More than one account matches; use the exact email address"
            ));
        }
    };
    let user = User::update_by_id(
        db,
        &user.id,
        UpdateUserInput {
            role: Some("admin".to_string()),
            is_active: Some(true),
            totp_secret: Some(None),
            totp_pending_secret: Some(None),
            two_factor_enabled_at: Some(None),
            recovery_codes: Some(None),
            recovery_codes_remaining: Some(0),
            ..Default::default()
        },
    )
    .await?
    .ok_or_else(|| anyhow!("Account not found"))?;
    if !store
        .setup_state()
        .await
        .map_err(|error| anyhow!(error.to_string()))?
        .marker
    {
        AppSetting::insert(db, marker_input()).await?;
    }
    for earlier in PasswordResetToken::query(db.pool())
        .filter(PasswordResetTokenWhereInput {
            user_id: Some(string_eq(&user.id)),
            ..Default::default()
        })
        .fetch_all()
        .await?
    {
        PasswordResetToken::delete_by_id(db, &earlier.id).await?;
    }
    let store = std::sync::Arc::new(store);
    let inner = InnerAuth::new(config.to_agql(), store.clone(), store.clone())
        .map_err(|error| anyhow!(error.to_string()))?;
    let issued = inner
        .issue_password_reset_token_with_store(
            &ResetLinkStore {
                db: db.clone(),
                created_by: None,
            },
            user.id.clone(),
            Duration::hours(RESET_LINK_TTL_HOURS),
        )
        .await
        .map_err(|error| anyhow!(error.to_string()))?;
    warn!(
        user = %user.username,
        "Operator recovery made '{}' an active administrator and issued a reset link",
        user.username
    );
    Ok(AdminRecovery {
        username: user.username,
        reset_path: format!("/reset-password?token={}", issued.token),
        expires_at: issued.expires_at,
    })
}
