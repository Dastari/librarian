//! Recent two-factor proof for high-impact media actions on [`AuthService`] (design.md Q168).
//! The token store and its rules are in [`crate::services::protected_actions`]; this adds the
//! account checks, the code check and the audit trail. The GraphQL layer checks targets.

use anyhow::{Result, anyhow};
use tracing::{info, warn};

use super::account::WRONG_CODE_MESSAGE;
use super::{AuthService, Role};
use crate::services::account_security as security;
use crate::services::login_rate_limit::RATE_LIMITED_MESSAGE;
use crate::services::protected_actions::{self as protected, ProtectedAction, SessionBinding};

/// A challenge waiting for a code.
#[derive(Clone)]
pub struct ProtectedActionChallenge {
    pub token: String,
    pub action: ProtectedAction,
    pub target_count: usize,
    pub affected: u32,
    pub expires_in_seconds: i64,
}

impl std::fmt::Debug for ProtectedActionChallenge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProtectedActionChallenge")
            .field("token", &"[redacted]")
            .field("action", &self.action)
            .field("affected", &self.affected)
            .finish()
    }
}

/// A proof, passed as `verification` to the protected mutation.
#[derive(Clone)]
pub struct ProtectedActionProof {
    pub token: String,
    pub affected: u32,
    pub expires_in_seconds: i64,
}

impl std::fmt::Debug for ProtectedActionProof {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProtectedActionProof")
            .field("token", &"[redacted]")
            .field("affected", &self.affected)
            .finish()
    }
}

/// The ids named in an audit line: enough to find them, never unbounded.
fn audit_targets(targets: &[String]) -> String {
    const SHOWN: usize = 10;
    let mut text = targets
        .iter()
        .take(SHOWN)
        .cloned()
        .collect::<Vec<_>>()
        .join(",");
    if targets.len() > SHOWN {
        text.push_str(&format!(",… ({} more)", targets.len() - SHOWN));
    }
    text
}

impl AuthService {
    /// An active administrator with two-factor sign-in on, or the reason not.
    async fn step_up_account(&self, user_id: &str) -> Result<crate::graphql::entities::User> {
        let user = self.current_user(user_id).await?;
        if Role::parse(&user.role) != Some(Role::Admin) {
            return Err(anyhow!("This needs an administrator"));
        }
        if user.totp_secret.is_none() {
            return Err(anyhow!(protected::TWO_FACTOR_REQUIRED_MESSAGE));
        }
        Ok(user)
    }

    /// Start verifying `action` on `targets`, which the caller has checked exist and may be
    /// acted on. `affected` is what the person must type back: the number of targets, or for a
    /// library-wide action the number of items in it.
    pub async fn begin_protected_action(
        &self,
        binding: &SessionBinding,
        action: ProtectedAction,
        targets: &[String],
        affected: u32,
    ) -> Result<ProtectedActionChallenge> {
        let targets = protected::normalize_targets(action, targets).map_err(|m| anyhow!(m))?;
        let user = self.step_up_account(&binding.user_id).await?;
        if self
            .login_limiter
            .is_blocked(&format!("account:{}", user.id))
        {
            return Err(anyhow!(RATE_LIMITED_MESSAGE));
        }
        let listed: Vec<String> = targets.iter().cloned().collect();
        let target_count = targets.len();
        let token = self
            .protected
            .begin(binding, action, targets, affected)
            .map_err(|m| anyhow!(m))?;
        info!(
            user = %user.username,
            session_id = %binding.session_id,
            action = action.as_str(),
            targets = %audit_targets(&listed),
            affected,
            "'{}' asked to verify {} for {} item(s): {}",
            user.username,
            action.as_str(),
            affected,
            audit_targets(&listed)
        );
        Ok(ProtectedActionChallenge {
            token,
            action,
            target_count,
            affected,
            expires_in_seconds: protected::CHALLENGE_TTL.as_secs() as i64,
        })
    }

    /// Check a code (authenticator or recovery) and the affected count typed back, and swap the
    /// challenge for a proof. Wrong codes count against the challenge and the account.
    pub async fn confirm_protected_action(
        &self,
        binding: &SessionBinding,
        token: &str,
        code: &str,
        confirmed_affected: i64,
    ) -> Result<ProtectedActionProof> {
        let view = self
            .protected
            .challenge(token, binding)
            .ok_or_else(|| anyhow!(protected::EXPIRED_MESSAGE))?;
        if confirmed_affected != i64::from(view.affected) {
            return Err(anyhow!(protected::COUNT_MISMATCH_MESSAGE));
        }
        let limiter_key = format!("account:{}", binding.user_id);
        if self.login_limiter.is_blocked(&limiter_key) {
            return Err(anyhow!(RATE_LIMITED_MESSAGE));
        }
        let user = match self.step_up_account(&binding.user_id).await {
            Ok(user) => user,
            Err(error) => {
                self.protected.cancel(token, binding);
                return Err(error);
            }
        };
        let secret = user.totp_secret.clone().unwrap_or_default();
        let (accepted, method) = if security::looks_like_totp(code) {
            (
                self.totp_matches(&user.id, &secret, code).await?,
                "authenticator",
            )
        } else {
            (
                self.spend_recovery_code(&user.id, code).await?,
                "recovery code",
            )
        };
        if !accepted {
            self.login_limiter.record_failure(&limiter_key);
            let still_open = self.protected.record_failure(token);
            warn!(
                user = %user.username,
                session_id = %binding.session_id,
                action = view.action.as_str(),
                still_open,
                "'{}' gave a wrong code verifying {} ({})",
                user.username,
                view.action.as_str(),
                if still_open { "may retry" } else { "challenge dropped" }
            );
            return Err(anyhow!(WRONG_CODE_MESSAGE));
        }
        self.login_limiter.clear(&limiter_key);
        let (proof, view) = self
            .protected
            .promote(token, binding)
            .ok_or_else(|| anyhow!(protected::EXPIRED_MESSAGE))?;
        info!(
            user = %user.username,
            session_id = %binding.session_id,
            action = view.action.as_str(),
            affected = view.affected,
            method,
            "'{}' verified {} for {} item(s) with an {}",
            user.username,
            view.action.as_str(),
            view.affected,
            method
        );
        Ok(ProtectedActionProof {
            token: proof,
            affected: view.affected,
            expires_in_seconds: protected::PROOF_TTL.as_secs() as i64,
        })
    }

    /// Let every open challenge and proof run out, as if their time had passed.
    #[cfg(test)]
    pub(crate) fn expire_protected_actions(&self) {
        self.protected.expire_all();
    }

    /// An Argon2 hash for a fixture account's password.
    #[cfg(test)]
    pub(crate) async fn hash_password_for_tests(&self, password: &str) -> String {
        self.inner().await.unwrap().hash_password(password).unwrap()
    }

    /// Cancel a challenge or proof this session holds. Unknown tokens are not an error.
    pub fn cancel_protected_action(&self, binding: &SessionBinding, token: &str) -> bool {
        match self.protected.cancel(token, binding) {
            Some(action) => {
                info!(
                    user_id = %binding.user_id,
                    session_id = %binding.session_id,
                    action = action.as_str(),
                    "Account {} cancelled verifying {}",
                    binding.user_id,
                    action.as_str()
                );
                true
            }
            None => false,
        }
    }

    /// Spend a proof on one target, right before the action is applied. The session must still
    /// be signed in, active and an administrator's; the caller has checked the target again.
    pub(crate) async fn use_protected_action(
        &self,
        authority: &agql_auth::AuthUser,
        proof: &str,
        action: ProtectedAction,
        target: &str,
        affected_now: Option<u32>,
    ) -> Result<()> {
        let binding = SessionBinding {
            user_id: authority.user_id.clone(),
            session_id: authority.session_id.to_string(),
        };
        if let Err(error) = self.validate_session_authority(authority).await {
            self.protected.forget_session(&binding);
            warn!(
                user_id = %binding.user_id,
                session_id = %binding.session_id,
                action = action.as_str(),
                target,
                reason = %error,
                "Refused {} on {} for account {}: the session is no longer valid",
                action.as_str(),
                target,
                binding.user_id
            );
            return Err(anyhow!(protected::EXPIRED_MESSAGE));
        }
        match self
            .protected
            .consume(proof, &binding, action, target, affected_now)
        {
            Ok(()) => {
                info!(
                    user_id = %binding.user_id,
                    session_id = %binding.session_id,
                    action = action.as_str(),
                    target,
                    "Account {} applying verified {} to {}",
                    binding.user_id,
                    action.as_str(),
                    target
                );
                Ok(())
            }
            Err(refusal) => {
                warn!(
                    user_id = %binding.user_id,
                    session_id = %binding.session_id,
                    action = action.as_str(),
                    target,
                    refusal = ?refusal,
                    "Refused {} on {} for account {}: {:?} verification",
                    action.as_str(),
                    target,
                    binding.user_id,
                    refusal
                );
                Err(anyhow!(refusal.message()))
            }
        }
    }
}
