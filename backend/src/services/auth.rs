//! Authentication service backed by `agql-auth` and GraphQL ORM entities.

#[cfg(test)]
#[path = "auth_alignment_tests.rs"]
mod alignment_tests;

#[path = "auth_account.rs"]
mod account;
#[cfg(test)]
#[path = "auth_account_tests.rs"]
mod account_tests;
#[cfg(test)]
#[path = "auth_hardening_tests.rs"]
mod hardening_tests;
#[path = "auth_setup.rs"]
mod setup;
#[path = "auth_step_up.rs"]
mod step_up;

pub use account::{SignIn, SignInChallenge, TwoFactorEnrollment};
pub use setup::{AdminRecovery, SETUP_MARKER_KEY, SetupState, recover_administrator};
pub use step_up::{ProtectedActionChallenge, ProtectedActionProof};

use std::sync::Arc;

use agql_auth::{
    AuthConfig as AgqlAuthConfig, AuthPayload as AgqlAuthPayload, AuthService as AgqlAuthService,
    AuthUser, ClientMetadata, CurrentRefreshGrant, RefreshGrantAuthority,
    RefreshTokenRevocationReason, RefreshTokenStore, SessionContext, StoredRefreshToken,
    StoredUser, UserStore,
};
use anyhow::{Result, anyhow};
use async_graphql::SimpleObject;
use async_trait::async_trait;
use graphql_orm::graphql::filters::{BoolFilter, DateFilter, IntFilter, StringFilter};
use graphql_orm::graphql::orm::{MutationContext, TransactionMode};
use serde::{Deserialize, Serialize};
use time::format_description::well_known::Rfc3339;
use time::{Duration, OffsetDateTime};
use tokio::sync::RwLock;
use tracing::info;
use uuid::Uuid;

use crate::db::Database;
use crate::graphql::entities::{
    AppSetting, CreateRefreshTokenInput, CreateUserInput, InviteToken, InviteTokenWhereInput,
    RefreshToken, RefreshTokenWhereInput, UpdateInviteTokenInput, UpdateRefreshTokenInput,
    UpdateUserInput, User,
};
use crate::services::graphql::auth::Role;
use crate::services::manager::{Service, ServiceHealth};

#[derive(Debug, Clone)]
pub struct AuthConfig {
    pub jwt_secret: String,
    pub access_token_ttl_seconds: i64,
    pub refresh_token_ttl_seconds: i64,
}

/// Minimum acceptable length (in bytes) for a JWT signing secret.
const MIN_JWT_SECRET_LEN: usize = 32;

impl AuthConfig {
    /// Load the auth config from the environment. Fails startup (rather than
    /// falling back to an insecure default) if no secret is configured or the
    /// configured secret is too short to be a meaningful signing key.
    pub fn from_env() -> Result<Self> {
        const HELP: &str = "Set LIBRARIAN_JWT_SECRET to a random value of at least 32 bytes \
            (e.g. run `openssl rand -base64 48` and copy the output) before starting the server. \
            JWT_SECRET is also accepted as a fallback env var name.";

        let jwt_secret = std::env::var("LIBRARIAN_JWT_SECRET")
            .or_else(|_| std::env::var("JWT_SECRET"))
            .ok()
            .filter(|value| !value.trim().is_empty());

        let jwt_secret = match jwt_secret {
            Some(secret) if secret.len() >= MIN_JWT_SECRET_LEN => secret,
            Some(_) => {
                return Err(anyhow!(
                    "LIBRARIAN_JWT_SECRET (or JWT_SECRET) is set but is shorter than {MIN_JWT_SECRET_LEN} \
                     bytes, which is not safe as a JWT signing key. {HELP}"
                ));
            }
            None => {
                return Err(anyhow!(
                    "LIBRARIAN_JWT_SECRET is not set. Refusing to start with an insecure default \
                     signing key. {HELP}"
                ));
            }
        };

        Ok(Self {
            jwt_secret,
            access_token_ttl_seconds: 15 * 60,
            refresh_token_ttl_seconds: 30 * 24 * 60 * 60,
        })
    }

    /// Fixed, non-secret config for tests that don't exercise env-var loading.
    /// Never used outside `#[cfg(test)]` builds.
    #[cfg(test)]
    pub fn for_tests() -> Self {
        Self {
            jwt_secret: "test-only-jwt-signing-secret-do-not-use-in-prod".to_string(),
            access_token_ttl_seconds: 15 * 60,
            refresh_token_ttl_seconds: 30 * 24 * 60 * 60,
        }
    }

    fn to_agql(&self) -> AgqlAuthConfig {
        AgqlAuthConfig::new(self.jwt_secret.clone())
            .with_issuer("librarian")
            .with_audience("librarian-clients")
            .with_access_token_ttl(Duration::seconds(self.access_token_ttl_seconds))
            .with_refresh_token_ttl(Duration::seconds(self.refresh_token_ttl_seconds))
    }
}

#[derive(Debug, Clone)]
pub struct AuthTokens {
    pub access_token: String,
    pub refresh_token: String,
    pub expires_in: i64,
    pub token_type: String,
}

#[derive(Debug, Clone, SimpleObject)]
pub struct AuthenticatedUser {
    pub id: String,
    pub email: Option<String>,
    pub username: String,
    pub role: String,
    pub display_name: Option<String>,
}

#[derive(Debug, Clone)]
pub struct RegisterInput {
    pub email: String,
    pub name: String,
    pub password: String,
    /// Optional invite token value. Required for every registration except first setup
    /// (see [`AuthService::needs_setup`]), which creates the initial administrator once.
    pub invite_token: Option<String>,
}

/// Error message returned (as the `error` field of the register mutation's payload, not
/// a raw GraphQL error) when registration is attempted without a valid invite token.
pub const INVITE_TOKEN_REQUIRED_MESSAGE: &str = "Registration requires a valid invite token";

/// Minimal, DB-independent snapshot of an [`InviteToken`] row, used so the redemption
/// gate below can be unit tested without a `Database`.
#[derive(Debug, Clone)]
pub struct InviteTokenState {
    pub is_active: bool,
    pub expires_at: Option<OffsetDateTime>,
    pub use_count: i32,
    pub max_uses: Option<i32>,
}

/// Pure gate deciding whether a registration attempt may proceed.
///
/// - During first setup (`needs_setup`: no setup marker and no accounts at all), registration
///   is allowed without `token` and creates the first administrator.
/// - Otherwise a token must be supplied (`Some`) and must be `is_active`, not expired as
///   of `now` (an unset `expires_at` never expires), and under its use limit (an unset or
///   non-positive `max_uses` means unlimited uses).
pub fn validate_invite_token(
    needs_setup: bool,
    token: Option<&InviteTokenState>,
    now: OffsetDateTime,
) -> Result<(), String> {
    if needs_setup {
        return Ok(());
    }
    let Some(state) = token else {
        return Err(INVITE_TOKEN_REQUIRED_MESSAGE.to_string());
    };
    if !state.is_active {
        return Err(INVITE_TOKEN_REQUIRED_MESSAGE.to_string());
    }
    if let Some(expires_at) = state.expires_at
        && expires_at <= now
    {
        return Err(INVITE_TOKEN_REQUIRED_MESSAGE.to_string());
    }
    if let Some(max_uses) = state.max_uses
        && max_uses > 0
        && state.use_count >= max_uses
    {
        return Err(INVITE_TOKEN_REQUIRED_MESSAGE.to_string());
    }
    Ok(())
}

#[derive(Debug, Clone)]
pub struct LoginResult {
    pub user: AuthenticatedUser,
    pub tokens: AuthTokens,
}

#[derive(Clone)]
struct LibrarianAuthStore {
    db: Database,
}

impl LibrarianAuthStore {
    fn new(db: Database) -> Self {
        Self { db }
    }

    /// Every account, for tests. Production lookups are scoped (`users_by_principal`).
    #[cfg(test)]
    async fn users(&self) -> agql_auth::AuthResult<Vec<User>> {
        let mut rows = Vec::new();
        loop {
            let page = User::query(self.db.pool())
                .limit(100)
                .offset(rows.len() as i64)
                .fetch_all()
                .await
                .map_err(|err| agql_auth::AuthError::Store(err.to_string()))?;
            if page.is_empty() {
                return Ok(rows);
            }
            rows.extend(page);
        }
    }

    /// Every refresh token, for tests. Production lookups use the indexed hash filter.
    #[cfg(test)]
    async fn refresh_tokens(&self) -> agql_auth::AuthResult<Vec<RefreshToken>> {
        let mut rows = Vec::new();
        loop {
            let page = RefreshToken::query(self.db.pool())
                .limit(100)
                .offset(rows.len() as i64)
                .fetch_all()
                .await
                .map_err(|err| agql_auth::AuthError::Store(err.to_string()))?;
            if page.is_empty() {
                return Ok(rows);
            }
            rows.extend(page);
        }
    }
}

fn parse_time(value: &str) -> agql_auth::AuthResult<OffsetDateTime> {
    // Generated ORM timestamps are Unix seconds; older/auth-written fields are
    // RFC3339. Refresh rotation must be able to read both from the same record.
    if let Ok(seconds) = value.parse::<i64>() {
        return OffsetDateTime::from_unix_timestamp(seconds)
            .map_err(|err| agql_auth::AuthError::Store(err.to_string()));
    }
    OffsetDateTime::parse(value, &Rfc3339)
        .map_err(|err| agql_auth::AuthError::Store(err.to_string()))
}

fn format_time(value: OffsetDateTime) -> String {
    value.format(&Rfc3339).unwrap_or_else(|_| value.to_string())
}

/// RFC 3339 text, as stored and shown.
pub fn format_rfc3339(value: OffsetDateTime) -> String {
    format_time(value)
}

fn to_stored_user(user: User) -> Option<StoredUser> {
    if user.password_hash.trim().is_empty() || !user.password_hash.starts_with("$argon2") {
        return None;
    }
    let principal = user.email.clone().unwrap_or_else(|| user.username.clone());
    Some(
        StoredUser::new(user.id, principal, user.password_hash)
            .with_roles([user.role])
            .with_disabled(!user.is_active),
    )
}

fn to_stored_refresh_token(token: RefreshToken) -> agql_auth::AuthResult<StoredRefreshToken> {
    let grant_source = token
        .grant_source
        .as_deref()
        .map(serde_json::from_str)
        .transpose()
        .map_err(|err| agql_auth::AuthError::Store(err.to_string()))?
        .unwrap_or_default();
    let roles: Vec<String> = token
        .roles
        .as_deref()
        .map(serde_json::from_str)
        .transpose()
        .map_err(|err| agql_auth::AuthError::Store(err.to_string()))?
        .unwrap_or_default();
    let authorization_roles: Vec<String> = token
        .authorization_roles
        .as_deref()
        .map(serde_json::from_str)
        .transpose()
        .map_err(|err| agql_auth::AuthError::Store(err.to_string()))?
        .unwrap_or_default();
    let session: SessionContext = serde_json::from_str(&token.session).unwrap_or_default();
    let session_expires_at = token
        .session_expires_at
        .as_deref()
        .map(parse_time)
        .transpose()?;
    let last_used_at = token.last_used_at.as_deref().map(parse_time).transpose()?;
    let revoked_at = token.revoked_at.as_deref().map(parse_time).transpose()?;
    let replaced_by_token_id = token
        .replaced_by_token_id
        .as_deref()
        .map(Uuid::parse_str)
        .transpose()
        .map_err(|err| agql_auth::AuthError::Store(err.to_string()))?;

    Ok(StoredRefreshToken::new(
        Uuid::parse_str(&token.id).map_err(|err| agql_auth::AuthError::Store(err.to_string()))?,
        token.user_id,
        Uuid::parse_str(&token.session_id)
            .map_err(|err| agql_auth::AuthError::Store(err.to_string()))?,
        Uuid::parse_str(&token.session_family_id)
            .map_err(|err| agql_auth::AuthError::Store(err.to_string()))?,
        token.token_hash,
        parse_time(&token.created_at)?,
        parse_time(&token.expires_at)?,
    )
    .with_grant_source(grant_source)
    .with_roles(roles)
    .with_authorization_roles(authorization_roles)
    .with_scopes(token.scopes)
    .with_session(session)
    .with_session_expires_at(session_expires_at)
    .with_last_used_at(last_used_at)
    .with_revoked_at(revoked_at)
    .with_replaced_by_token_id(replaced_by_token_id)
    .with_user_agent(token.user_agent)
    .with_ip_address(token.ip_address))
}

#[async_trait]
impl UserStore for LibrarianAuthStore {
    async fn find_user_by_principal(
        &self,
        principal: &str,
    ) -> agql_auth::AuthResult<Option<StoredUser>> {
        Ok(self
            .users_by_principal(principal)
            .await?
            .into_iter()
            .find_map(to_stored_user))
    }

    async fn find_user_by_id(&self, user_id: &str) -> agql_auth::AuthResult<Option<StoredUser>> {
        Ok(User::get(self.db.pool(), &user_id.to_string())
            .await
            .map_err(|err| agql_auth::AuthError::Store(err.to_string()))?
            .and_then(to_stored_user))
    }
}

/// Sessions issued after a second step (two-factor code, new password) are host grants. Their
/// refresh keeps the account's current role; `validate_session_authority` still rechecks every
/// request.
#[async_trait]
impl RefreshGrantAuthority for LibrarianAuthStore {
    async fn current_grant(
        &self,
        _previous: &StoredRefreshToken,
        user: &StoredUser,
    ) -> agql_auth::AuthResult<CurrentRefreshGrant> {
        Ok(CurrentRefreshGrant {
            roles: user.roles.clone(),
            scopes: user.scopes.clone(),
        })
    }
}

// Private credential-store boundary: generated transaction writes preserve hooks
// and commit-scoped events without exposing token material through public CRUD.
fn refresh_token_input(
    token: StoredRefreshToken,
) -> agql_auth::AuthResult<CreateRefreshTokenInput> {
    Ok(CreateRefreshTokenInput {
        id: token.id.to_string(),
        user_id: token.user_id.clone(),
        token_hash: token.token_hash.clone(),
        session_id: token.session_id.to_string(),
        session_family_id: token.session_family_id.to_string(),
        scopes: token.scopes.clone(),
        session: serde_json::to_string(&token.session).unwrap_or_default(),
        grant_source: Some(
            serde_json::to_string(&token.grant_source)
                .map_err(|err| agql_auth::AuthError::Store(err.to_string()))?,
        ),
        roles: Some(
            serde_json::to_string(&token.roles)
                .map_err(|err| agql_auth::AuthError::Store(err.to_string()))?,
        ),
        authorization_roles: Some(
            serde_json::to_string(&token.authorization_roles)
                .map_err(|err| agql_auth::AuthError::Store(err.to_string()))?,
        ),
        ip_address: token.ip_address.clone(),
        user_agent: token.user_agent.clone(),
        expires_at: format_time(token.expires_at),
        session_expires_at: token.session_expires_at.map(format_time),
        last_used_at: token.last_used_at.map(format_time),
        revoked_at: token.revoked_at.map(format_time),
        replaced_by_token_id: token.replaced_by_token_id.map(|id| id.to_string()),
        revocation_reason: None,
    })
}

#[async_trait]
impl RefreshTokenStore for LibrarianAuthStore {
    async fn insert_refresh_token(&self, token: StoredRefreshToken) -> agql_auth::AuthResult<()> {
        RefreshToken::insert(&self.db, refresh_token_input(token)?)
            .await
            .map(|_| ())
            .map_err(|err| agql_auth::AuthError::Store(err.to_string()))
    }

    async fn find_refresh_token_by_hash(
        &self,
        token_hash: &str,
    ) -> agql_auth::AuthResult<Option<StoredRefreshToken>> {
        // Indexed lookup on the hash. Private: the generated GraphQL filter refuses it, so
        // only this trusted store can match on it.
        setup::read_bounded::<RefreshToken, _>(
            &self.db,
            RefreshTokenWhereInput {
                token_hash: Some(StringFilter {
                    eq: Some(token_hash.to_string()),
                    ..Default::default()
                }),
                ..Default::default()
            },
            2,
        )
        .await
        .map_err(|err| agql_auth::AuthError::Store(err.to_string()))?
        .into_iter()
        .find(|token| token.token_hash == token_hash)
        .map(to_stored_refresh_token)
        .transpose()
    }

    async fn revoke_refresh_token(
        &self,
        token_id: Uuid,
        revoked_at: OffsetDateTime,
        replaced_by_token_id: Option<Uuid>,
        reason: RefreshTokenRevocationReason,
    ) -> agql_auth::AuthResult<()> {
        let mut transaction = MutationContext::begin(&self.db, TransactionMode::StateMachine)
            .await
            .map_err(|err| agql_auth::AuthError::Store(err.to_string()))?;
        transaction
            .update_where::<RefreshToken>(
                RefreshTokenWhereInput {
                    id: Some(StringFilter {
                        eq: Some(token_id.to_string()),
                        ..Default::default()
                    }),
                    revoked_at: Some(DateFilter {
                        is_null: Some(true),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                UpdateRefreshTokenInput {
                    revoked_at: Some(Some(format_time(revoked_at))),
                    replaced_by_token_id: Some(replaced_by_token_id.map(|id| id.to_string())),
                    revocation_reason: Some(Some(format!("{reason:?}"))),
                    ..Default::default()
                },
            )
            .await
            .map_err(|err| agql_auth::AuthError::Store(err.to_string()))?;
        transaction
            .commit_and_emit()
            .await
            .map_err(|err| agql_auth::AuthError::Store(err.to_string()))
    }

    async fn revoke_refresh_tokens_for_user(
        &self,
        user_id: &str,
        revoked_at: OffsetDateTime,
        reason: RefreshTokenRevocationReason,
    ) -> agql_auth::AuthResult<u64> {
        // StateMachine (SQLite BEGIN IMMEDIATE) serializes against concurrent rotations.
        let mut transaction = MutationContext::begin(&self.db, TransactionMode::StateMachine)
            .await
            .map_err(|err| agql_auth::AuthError::Store(err.to_string()))?;
        let revoked = transaction
            .update_where::<RefreshToken>(
                RefreshTokenWhereInput {
                    user_id: Some(StringFilter {
                        eq: Some(user_id.to_string()),
                        ..Default::default()
                    }),
                    revoked_at: Some(DateFilter {
                        is_null: Some(true),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                UpdateRefreshTokenInput {
                    revoked_at: Some(Some(format_time(revoked_at))),
                    revocation_reason: Some(Some(format!("{reason:?}"))),
                    ..Default::default()
                },
            )
            .await
            .map_err(|err| agql_auth::AuthError::Store(err.to_string()))?;
        transaction
            .commit_and_emit()
            .await
            .map_err(|err| agql_auth::AuthError::Store(err.to_string()))?;
        Ok(u64::try_from(revoked).unwrap_or(0))
    }

    async fn revoke_refresh_token_family(
        &self,
        session_family_id: Uuid,
        revoked_at: OffsetDateTime,
        reason: RefreshTokenRevocationReason,
    ) -> agql_auth::AuthResult<()> {
        // Serialize family selection and every revocation against rotation's
        // StateMachine transaction. A snapshot outside this transaction could
        // miss a successor inserted between selection and revocation.
        let mut transaction = MutationContext::begin(&self.db, TransactionMode::StateMachine)
            .await
            .map_err(|err| agql_auth::AuthError::Store(err.to_string()))?;
        let mut tokens = Vec::new();
        loop {
            let batch = transaction
                .query::<RefreshToken>()
                .filter(RefreshTokenWhereInput {
                    session_family_id: Some(StringFilter {
                        eq: Some(session_family_id.to_string()),
                        ..Default::default()
                    }),
                    revoked_at: Some(DateFilter {
                        is_null: Some(true),
                        ..Default::default()
                    }),
                    ..Default::default()
                })
                .limit(100)
                .offset(tokens.len() as i64)
                .fetch_all()
                .await
                .map_err(|err| agql_auth::AuthError::Store(err.to_string()))?;
            if batch.is_empty() {
                break;
            }
            tokens.extend(batch);
        }
        for token in tokens {
            transaction
                .update_by_id::<RefreshToken>(
                    &token.id,
                    UpdateRefreshTokenInput {
                        revoked_at: Some(Some(format_time(revoked_at))),
                        revocation_reason: Some(Some(format!("{reason:?}"))),
                        ..Default::default()
                    },
                )
                .await
                .map_err(|err| agql_auth::AuthError::Store(err.to_string()))?;
        }
        transaction
            .commit_and_emit()
            .await
            .map_err(|err| agql_auth::AuthError::Store(err.to_string()))
    }

    async fn rotate_refresh_token(
        &self,
        current_token_id: Uuid,
        replacement: StoredRefreshToken,
        rotated_at: OffsetDateTime,
        ip_address: Option<String>,
        user_agent: Option<String>,
    ) -> agql_auth::AuthResult<bool> {
        let mut transaction = MutationContext::begin(&self.db, TransactionMode::StateMachine)
            .await
            .map_err(|err| agql_auth::AuthError::Store(err.to_string()))?;
        let replacement_id = replacement.id.to_string();
        let updated = transaction
            .update_where::<RefreshToken>(
                RefreshTokenWhereInput {
                    id: Some(StringFilter {
                        eq: Some(current_token_id.to_string()),
                        ..Default::default()
                    }),
                    revoked_at: Some(DateFilter {
                        is_null: Some(true),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                UpdateRefreshTokenInput {
                    revoked_at: Some(Some(format_time(rotated_at))),
                    replaced_by_token_id: Some(Some(replacement_id)),
                    revocation_reason: Some(Some(format!(
                        "{:?}",
                        RefreshTokenRevocationReason::Rotation
                    ))),
                    last_used_at: Some(Some(format_time(rotated_at))),
                    ip_address: Some(ip_address),
                    user_agent: Some(user_agent),
                    ..Default::default()
                },
            )
            .await
            .map_err(|err| agql_auth::AuthError::Store(err.to_string()))?;
        if updated != 1 {
            transaction
                .rollback()
                .await
                .map_err(|err| agql_auth::AuthError::Store(err.to_string()))?;
            return Ok(false);
        }
        transaction
            .insert::<RefreshToken>(refresh_token_input(replacement)?)
            .await
            .map_err(|err| agql_auth::AuthError::Store(err.to_string()))?;
        transaction
            .commit_and_emit()
            .await
            .map_err(|err| agql_auth::AuthError::Store(err.to_string()))?;
        Ok(true)
    }
}

type InnerAuth = AgqlAuthService<LibrarianAuthStore, LibrarianAuthStore>;

pub struct AuthService {
    manager: Arc<crate::services::ServicesManager>,
    config: AuthConfig,
    db: RwLock<Option<Database>>,
    inner: RwLock<Option<Arc<InnerAuth>>>,
    login_limiter: crate::services::login_rate_limit::LoginRateLimiter,
    pending: crate::services::account_security::PendingSignIns,
    totp_replay: crate::services::account_security::MemoryTotpReplay,
    /// One recovery code is spent at a time, so two requests can't both use the same one.
    recovery_lock: tokio::sync::Mutex<()>,
    /// Challenges and proofs for high-impact media actions (design.md Q168).
    protected: crate::services::protected_actions::ProtectedActions,
}

impl AuthService {
    pub fn new(manager: Arc<crate::services::ServicesManager>, config: AuthConfig) -> Self {
        Self {
            manager,
            config,
            db: RwLock::new(None),
            inner: RwLock::new(None),
            login_limiter: crate::services::login_rate_limit::LoginRateLimiter::default(),
            pending: Default::default(),
            totp_replay: Default::default(),
            recovery_lock: tokio::sync::Mutex::new(()),
            protected: Default::default(),
        }
    }

    async fn inner(&self) -> Result<Arc<InnerAuth>> {
        self.inner
            .read()
            .await
            .clone()
            .ok_or_else(|| anyhow!("auth service not started"))
    }

    async fn db(&self) -> Result<Database> {
        self.db
            .read()
            .await
            .clone()
            .ok_or_else(|| anyhow!("auth service not started"))
    }

    pub fn refresh_token_lifetime_seconds(&self) -> i64 {
        self.config.refresh_token_ttl_seconds
    }

    pub fn access_token_lifetime_seconds(&self) -> i64 {
        self.config.access_token_ttl_seconds
    }

    pub async fn get_jwt_secret(&self) -> Result<String> {
        Ok(self.config.jwt_secret.clone())
    }

    pub async fn authenticate_access_token(&self, token: &str) -> Result<AuthUser> {
        let trimmed = token.trim();
        let inner = self.inner().await?;
        let user = if trimmed.len() >= 7 && trimmed[..7].eq_ignore_ascii_case("bearer ") {
            inner.authenticate_bearer(trimmed)
        } else {
            inner.authenticate_access_token(trimmed)
        }
        .map_err(|err| anyhow!(err.to_string()))?;
        self.validate_session_authority(&user).await?;
        Ok(user)
    }

    /// Current authority for HTTP admission and each subscription response.
    /// A signed access token alone does not preserve a disabled/revoked session.
    pub(crate) async fn validate_session_authority(
        &self,
        authenticated: &agql_auth::AuthUser,
    ) -> Result<()> {
        if authenticated
            .token_claims
            .expires_at
            .is_some_and(|expires| expires <= OffsetDateTime::now_utc())
        {
            return Err(anyhow!("Session expired"));
        }
        let db = self.db().await?;
        let current = User::get(db.pool(), &authenticated.user_id)
            .await?
            .filter(|user| user.is_active)
            .ok_or_else(|| anyhow!("Session is no longer authorized"))?;
        let role =
            Role::parse(&current.role).ok_or_else(|| anyhow!("Session is no longer authorized"))?;
        let claimed_role = if authenticated
            .roles
            .iter()
            .any(|value| Role::parse(value) == Some(Role::Admin))
        {
            Some(Role::Admin)
        } else if authenticated
            .roles
            .iter()
            .any(|value| Role::parse(value) == Some(Role::Member))
        {
            Some(Role::Member)
        } else {
            None
        };
        // A session may deliberately carry a narrower role ceiling than its
        // account, including no application roles. Never elevate those claims
        // to the current account role. Demotion still rejects broader claims;
        // account changes also revoke the persisted session checked below.
        if matches!((claimed_role, role), (Some(Role::Admin), Role::Member))
            || (claimed_role.is_none() && !authenticated.roles.is_empty())
        {
            return Err(anyhow!("Session authority changed"));
        }
        let active = RefreshToken::query(db.pool())
            .filter(RefreshTokenWhereInput {
                user_id: Some(StringFilter {
                    eq: Some(authenticated.user_id.clone()),
                    ..Default::default()
                }),
                session_id: Some(StringFilter {
                    eq: Some(authenticated.session_id.to_string()),
                    ..Default::default()
                }),
                revoked_at: Some(DateFilter {
                    is_null: Some(true),
                    ..Default::default()
                }),
                expires_at: Some(DateFilter {
                    gt: Some(format_time(OffsetDateTime::now_utc())),
                    ..Default::default()
                }),
                ..Default::default()
            })
            .limit(1)
            .fetch_all()
            .await?;
        if active.is_empty() {
            return Err(anyhow!("Session is no longer authorized"));
        }
        Ok(())
    }

    /// Whether public first-run registration is open: only on an install that has neither
    /// recorded setup nor any account (see `auth_setup.rs`).
    pub async fn needs_setup(&self) -> Result<bool> {
        Ok(self.setup_state().await?.needs_setup())
    }

    pub async fn setup_state(&self) -> Result<SetupState> {
        LibrarianAuthStore::new(self.db().await?)
            .setup_state()
            .await
            .map_err(|error| anyhow!(error.to_string()))
    }

    /// Find the invite a submitted token names. New tokens are `<invite id>.<secret>`: one
    /// primary-key read, then a constant-time hash comparison. Older tokens without the id
    /// are compared against active, unexpired invites only.
    async fn find_invite(&self, db: &Database, raw_token: &str) -> Result<Option<InviteToken>> {
        let raw_token = raw_token.trim();
        if raw_token.is_empty() || raw_token.len() > 512 {
            return Ok(None);
        }
        if let Some((invite_id, secret)) =
            crate::services::account_security::split_invite_token(raw_token)
        {
            let by_id = InviteTokenWhereInput {
                id: Some(StringFilter {
                    eq: Some(invite_id.to_string()),
                    ..Default::default()
                }),
                ..Default::default()
            };
            return Ok(setup::read_bounded::<InviteToken, _>(db, by_id, 1)
                .await?
                .into_iter()
                .find(|invite| {
                    crate::services::account_security::selector_invite_matches(
                        &invite.token,
                        secret,
                    )
                }));
        }
        let now = format_time(OffsetDateTime::now_utc());
        let mut offset = 0;
        loop {
            let page = InviteToken::query(db.pool())
                .filter(InviteTokenWhereInput {
                    is_active: Some(BoolFilter {
                        eq: Some(true),
                        ..Default::default()
                    }),
                    or: Some(vec![
                        InviteTokenWhereInput {
                            expires_at: Some(DateFilter {
                                is_null: Some(true),
                                ..Default::default()
                            }),
                            ..Default::default()
                        },
                        InviteTokenWhereInput {
                            expires_at: Some(DateFilter {
                                gt: Some(now.clone()),
                                ..Default::default()
                            }),
                            ..Default::default()
                        },
                    ]),
                    ..Default::default()
                })
                .limit(100)
                .offset(offset)
                .fetch_all()
                .await?;
            if page.is_empty() {
                return Ok(None);
            }
            offset += page.len() as i64;
            if let Some(found) = page.into_iter().find(|candidate| {
                crate::services::account_security::invite_token_matches(&candidate.token, raw_token)
            }) {
                return Ok(Some(found));
            }
        }
    }

    pub async fn register(&self, input: RegisterInput) -> Result<LoginResult> {
        let db = self.db().await?;
        let inner = self.inner().await?;
        let email = input.email.trim().to_string();

        // Read the invite before the serialised transaction; it is re-read and redeemed
        // atomically inside it.
        let matched_token = match input.invite_token.as_deref() {
            Some(raw) if !raw.trim().is_empty() => self.find_invite(&db, raw).await?,
            _ => None,
        };
        // Hash before taking the write lock, so the transaction stays short.
        let password_hash = self.hash_new_password(&input.password).await?;
        let username = email
            .split('@')
            .next()
            .filter(|value| !value.is_empty())
            .unwrap_or("admin")
            .to_string();

        let mut transaction = MutationContext::begin(&db, TransactionMode::StateMachine).await?;
        // Setup is decided inside the serialised transaction: two first registrations racing
        // each other see each other's account, and only one becomes the administrator.
        let marker = !transaction
            .query::<AppSetting>()
            .filter(setup::marker_filter())
            .limit(1)
            .fetch_all()
            .await?
            .is_empty();
        let any_account = !transaction
            .query::<User>()
            .limit(1)
            .fetch_all()
            .await?
            .is_empty();
        let needs_setup = SetupState {
            marker,
            any_account,
        }
        .needs_setup();
        if setup::email_taken(
            &setup::accounts_with_email(&mut transaction, &email).await?,
            &email,
        ) {
            return Err(anyhow!("An account with that email already exists"));
        }
        let matched_token = if needs_setup {
            None
        } else if let Some(candidate) = matched_token {
            transaction.find_by_id::<InviteToken>(&candidate.id).await?
        } else {
            None
        };
        let now = OffsetDateTime::now_utc();
        let token_state = matched_token.as_ref().map(|token| InviteTokenState {
            is_active: token.is_active,
            expires_at: token
                .expires_at
                .as_deref()
                .and_then(|value| parse_time(value).ok()),
            use_count: token.use_count,
            max_uses: token.max_uses,
        });
        validate_invite_token(needs_setup, token_state.as_ref(), now)
            .map_err(|message| anyhow!(message))?;
        let role = if needs_setup {
            Role::Admin
        } else {
            matched_token
                .as_ref()
                .and_then(|token| Role::parse(&token.role))
                .unwrap_or(Role::Member)
        };
        if let Some(token) = &matched_token {
            let new_use_count = token
                .use_count
                .checked_add(1)
                .ok_or_else(|| anyhow!("Invite use count exhausted"))?;
            let exhausted = token
                .max_uses
                .is_some_and(|maximum| maximum > 0 && new_use_count >= maximum);
            // Conditional on the state just validated: a concurrent redemption, revocation or
            // change makes this match nothing and the registration fail.
            let changed = transaction
                .update_where::<InviteToken>(
                    InviteTokenWhereInput {
                        id: Some(StringFilter {
                            eq: Some(token.id.clone()),
                            ..Default::default()
                        }),
                        use_count: Some(IntFilter {
                            eq: Some(token.use_count),
                            ..Default::default()
                        }),
                        is_active: Some(BoolFilter {
                            eq: Some(true),
                            ..Default::default()
                        }),
                        ..Default::default()
                    },
                    UpdateInviteTokenInput {
                        use_count: Some(new_use_count),
                        is_active: exhausted.then_some(false),
                        ..Default::default()
                    },
                )
                .await?;
            if changed != 1 {
                return Err(anyhow!(INVITE_TOKEN_REQUIRED_MESSAGE));
            }
        }
        let user = transaction
            .insert::<User>(CreateUserInput {
                username,
                email: Some(email.clone()),
                password_hash,
                role: role.as_str().to_string(),
                display_name: Some(input.name),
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
            })
            .await?;
        if needs_setup {
            transaction
                .insert::<AppSetting>(setup::marker_input())
                .await?;
        }
        transaction.commit_and_emit().await?;
        if needs_setup {
            info!(user = %user.username, "First setup complete: '{}' is the administrator", user.username);
        } else if let Some(token) = &matched_token {
            info!(user = %user.username, invite_id = %token.id, "'{}' registered with an invite", user.username);
        }

        let payload = inner
            // Use password issuance so the refresh grant is tied to StoredUser
            // authority, including current roles on every subsequent rotation.
            .login(&email, &input.password, ClientMetadata::default())
            .await
            .map_err(|err| anyhow!(err.to_string()))?;
        Ok(to_login_result(user, payload))
    }

    /// Password sign-in for an account without a second step. One with two-factor sign-in or a
    /// temporary password is refused here; [`Self::sign_in`] handles both.
    pub async fn login(&self, principal: &str, password: &str) -> Result<LoginResult> {
        match self.sign_in(principal, password).await? {
            SignIn::Session(result) => Ok(result),
            SignIn::Challenge(_) => Err(anyhow!("This account needs another sign-in step")),
        }
    }

    /// The one-step password sign-in through `agql-auth`.
    async fn password_login(&self, principal: &str, password: &str) -> Result<LoginResult> {
        if self.login_limiter.is_blocked(principal) {
            return Err(anyhow!(
                crate::services::login_rate_limit::RATE_LIMITED_MESSAGE
            ));
        }

        let login_result = self
            .inner()
            .await?
            .login(principal, password, ClientMetadata::default())
            .await;
        let payload = match login_result {
            Ok(payload) => {
                self.login_limiter.clear(principal);
                payload
            }
            Err(err) => {
                let message = err.to_string();
                // Throttle/lockout is already a denial; counting it as another
                // failed password guess extends the lockout.
                if !crate::services::login_rate_limit::is_rate_limit_message(&message) {
                    self.login_limiter.record_failure(principal);
                }
                return Err(anyhow!(message));
            }
        };
        let db = self.db().await?;
        let user = User::get(db.pool(), &payload.user.user_id)
            .await?
            .ok_or_else(|| anyhow!("authenticated user not found"))?;
        let _ = User::update_by_id(
            &db,
            &user.id,
            UpdateUserInput {
                last_login_at: Some(Some(format_time(OffsetDateTime::now_utc()))),
                ..Default::default()
            },
        )
        .await;
        Ok(to_login_result(user, payload))
    }

    pub async fn refresh_token(&self, refresh_token: &str) -> Result<AuthTokens> {
        let payload = self
            .inner()
            .await?
            .refresh(refresh_token, ClientMetadata::default())
            .await
            .map_err(anyhow::Error::new)?;
        Ok(to_tokens(payload))
    }

    pub async fn validate_access_token(&self, token: &str) -> Result<AuthenticatedUser> {
        let auth_user = self.authenticate_access_token(token).await?;
        let db = self.db().await?;
        let user = User::get(db.pool(), &auth_user.user_id)
            .await?
            .ok_or_else(|| anyhow!("authenticated user not found"))?;
        Ok(to_authenticated_user(user))
    }

    pub async fn logout(&self, refresh_token: &str) -> Result<()> {
        self.inner()
            .await?
            .logout(refresh_token)
            .await
            .map_err(|err| anyhow!(err.to_string()))
    }
}

fn to_authenticated_user(user: User) -> AuthenticatedUser {
    AuthenticatedUser {
        id: user.id,
        email: user.email,
        username: user.username,
        role: user.role,
        display_name: user.display_name,
    }
}

fn to_tokens(payload: AgqlAuthPayload) -> AuthTokens {
    let expires_in = (payload.access_token_expires_at - OffsetDateTime::now_utc()).whole_seconds();
    AuthTokens {
        access_token: payload.access_token.clone(),
        refresh_token: payload.refresh_token.clone(),
        expires_in,
        token_type: "Bearer".to_string(),
    }
}

fn to_login_result(user: User, payload: AgqlAuthPayload) -> LoginResult {
    LoginResult {
        user: to_authenticated_user(user),
        tokens: to_tokens(payload),
    }
}

#[async_trait]
impl Service for AuthService {
    fn name(&self) -> &str {
        "auth"
    }

    fn dependencies(&self) -> Vec<String> {
        vec!["database".to_string()]
    }

    async fn start(&self) -> Result<()> {
        let db = self
            .manager
            .get_database()
            .await
            .map(|service| service.pool().clone())
            .ok_or_else(|| anyhow!("database service not available"))?;
        let store = Arc::new(LibrarianAuthStore::new(db.clone()));
        let inner = Arc::new(
            InnerAuth::new(self.config.to_agql(), store.clone(), store.clone())
                .map_err(|err| anyhow!(err.to_string()))?
                .with_refresh_grant_authority(store),
        );
        setup::reconcile_setup_marker(&db).await?;
        *self.db.write().await = Some(db);
        *self.inner.write().await = Some(inner);
        info!(service = "auth", "Auth service started");
        Ok(())
    }

    async fn stop(&self) -> Result<()> {
        *self.inner.write().await = None;
        *self.db.write().await = None;
        Ok(())
    }

    async fn health(&self) -> Result<ServiceHealth> {
        if self.inner.read().await.is_some() {
            Ok(ServiceHealth::healthy())
        } else {
            Ok(ServiceHealth::unhealthy("auth service not started"))
        }
    }
}

#[cfg(test)]
mod invite_token_tests {
    use super::{INVITE_TOKEN_REQUIRED_MESSAGE, InviteTokenState, validate_invite_token};
    use time::Duration;
    use time::OffsetDateTime;

    fn now() -> OffsetDateTime {
        OffsetDateTime::now_utc()
    }

    fn valid_state(now: OffsetDateTime) -> InviteTokenState {
        InviteTokenState {
            is_active: true,
            expires_at: Some(now + Duration::days(1)),
            use_count: 0,
            max_uses: Some(5),
        }
    }

    #[test]
    fn first_user_bypasses_invite_requirement() {
        // needs_setup = true, no token at all - still allowed.
        assert!(validate_invite_token(true, None, now()).is_ok());
    }

    #[test]
    fn missing_token_is_required_once_setup_is_complete() {
        let err = validate_invite_token(false, None, now()).unwrap_err();
        assert_eq!(err, INVITE_TOKEN_REQUIRED_MESSAGE);
    }

    #[test]
    fn valid_token_is_accepted() {
        let now = now();
        let state = valid_state(now);
        assert!(validate_invite_token(false, Some(&state), now).is_ok());
    }

    #[test]
    fn expired_token_is_rejected() {
        let now = now();
        let mut state = valid_state(now);
        state.expires_at = Some(now - Duration::seconds(1));
        let err = validate_invite_token(false, Some(&state), now).unwrap_err();
        assert_eq!(err, INVITE_TOKEN_REQUIRED_MESSAGE);
    }

    #[test]
    fn exhausted_token_is_rejected() {
        let now = now();
        let mut state = valid_state(now);
        state.max_uses = Some(3);
        state.use_count = 3;
        let err = validate_invite_token(false, Some(&state), now).unwrap_err();
        assert_eq!(err, INVITE_TOKEN_REQUIRED_MESSAGE);
    }

    #[test]
    fn inactive_token_is_rejected() {
        let now = now();
        let mut state = valid_state(now);
        state.is_active = false;
        let err = validate_invite_token(false, Some(&state), now).unwrap_err();
        assert_eq!(err, INVITE_TOKEN_REQUIRED_MESSAGE);
    }

    #[test]
    fn unlimited_and_no_expiry_token_is_accepted() {
        let now = now();
        let state = InviteTokenState {
            is_active: true,
            expires_at: None,
            use_count: 1000,
            max_uses: None,
        };
        assert!(validate_invite_token(false, Some(&state), now).is_ok());
    }

    #[test]
    fn zero_max_uses_means_unlimited() {
        let now = now();
        let mut state = valid_state(now);
        state.max_uses = Some(0);
        state.use_count = 50;
        assert!(validate_invite_token(false, Some(&state), now).is_ok());
    }
}
