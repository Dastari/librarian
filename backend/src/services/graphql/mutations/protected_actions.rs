//! Recent two-factor proof for high-impact media actions (design.md Q168, issue #65):
//! `beginProtectedAction` → `confirmProtectedAction` → the action with `verification`, or
//! `cancelProtectedAction`. The rules are in [`crate::services::protected_actions`].
//!
//! Every root here needs an administrator's signed-in session. Targets are checked when the
//! challenge starts (so the count typed back is real) and again by each protected mutation when
//! it is applied ([`require_verification`]).

use std::sync::Arc;

use async_graphql::{Context, InputObject, Object, Result, SimpleObject};
use graphql_orm::graphql::filters::StringFilter;

use super::authorized_media_file;
use crate::db::Database;
use crate::graphql::auth::AuthExt;
use crate::graphql::entities::{
    Library, LibraryScanIssue, LibraryScanIssueWhereInput, UpdateLibraryInput,
};
use crate::services::auth::AuthService;
use crate::services::graphql::error::{
    CONFLICT_CODE, internal_message, public_error, service_unavailable,
};
use crate::services::graphql::session_authority::SessionAuthority;
use crate::services::protected_actions::{self as protected, ProtectedAction, SessionBinding};

/// The code for a missing, expired or refused verification on a protected mutation.
pub(crate) const VERIFICATION_REQUIRED_CODE: &str = "VERIFICATION_REQUIRED";
/// Scan issue code of the duplicates the trash actions settle.
pub(crate) const DUPLICATE_ISSUE_CODE: &str = "BYTE_IDENTICAL_DUPLICATE";

const PUBLIC_MESSAGES: &[&str] = &[
    protected::EXPIRED_MESSAGE,
    protected::REQUIRED_MESSAGE,
    protected::TWO_FACTOR_REQUIRED_MESSAGE,
    protected::COUNT_MISMATCH_MESSAGE,
    protected::TOO_MANY_MESSAGE,
    protected::NO_TARGETS_MESSAGE,
    protected::CHANGED_MESSAGE,
    protected::BUSY_MESSAGE,
    crate::services::login_rate_limit::RATE_LIMITED_MESSAGE,
    "That code didn't work",
    "This needs an administrator",
    "Account not found",
    "The credential key is not loaded, so two-factor sign-in is unavailable",
    "The two-factor secret could not be read",
    NOTHING_TO_SETTLE,
    TARGET_GONE,
    ALREADY_SETTLING,
];

const NOTHING_TO_SETTLE: &str = "There are no open duplicates to settle in this library.";
const TARGET_GONE: &str = "Some of the chosen items no longer exist or are already settled.";
const LIBRARY_GONE: &str = "Library not found";
const ALREADY_SETTLING: &str = "This library already settles its duplicates after each scan.";
/// Why a generic library write that would newly turn on duplicate settling is refused.
pub(crate) const AUTO_RESOLVE_NEEDS_VERIFICATION: &str = "Turning on duplicate settling needs an administrator's verification. Use enableLibraryAutoResolveDuplicates.";

fn public_message(operation: &'static str, error: &anyhow::Error) -> String {
    let detail = error.to_string();
    if crate::services::login_rate_limit::is_rate_limit_message(&detail) {
        return crate::services::login_rate_limit::RATE_LIMITED_MESSAGE.to_string();
    }
    match PUBLIC_MESSAGES.iter().find(|message| **message == detail) {
        Some(message) => (*message).to_string(),
        None => internal_message(operation, error),
    }
}

fn auth<'a>(ctx: &'a Context<'_>) -> Result<&'a Arc<AuthService>> {
    ctx.data::<Arc<AuthService>>()
        .map_err(|_| service_unavailable("Authentication"))
}

/// The signed-in session behind this request. Internal callers without one can't verify.
fn session<'a>(ctx: &'a Context<'_>) -> Result<(&'a SessionAuthority, SessionBinding)> {
    let authority = ctx.data_opt::<SessionAuthority>().ok_or_else(|| {
        public_error(
            VERIFICATION_REQUIRED_CODE,
            "Sign in again to verify this action.",
        )
    })?;
    let binding = SessionBinding {
        user_id: authority.0.user_id.clone(),
        session_id: authority.0.session_id.to_string(),
    };
    Ok((authority, binding))
}

/// Spend `verification` on `target` for `action`, after the caller has checked its role and
/// the target. Fails closed with `VERIFICATION_REQUIRED`; nothing has happened yet.
pub(crate) async fn require_verification(
    ctx: &Context<'_>,
    action: ProtectedAction,
    target: &str,
    affected_now: Option<u32>,
    verification: Option<&str>,
) -> Result<()> {
    let refuse = |message: &str| public_error(VERIFICATION_REQUIRED_CODE, message.to_string());
    let Some(proof) = verification
        .map(str::trim)
        .filter(|token| !token.is_empty())
    else {
        return Err(refuse(protected::REQUIRED_MESSAGE));
    };
    let (authority, _) = session(ctx)?;
    auth(ctx)?
        .use_protected_action(&authority.0, proof, action, target, affected_now)
        .await
        .map_err(|error| refuse(&public_message("protectedAction.use", &error)))
}

/// How many open duplicates a library has: what settling it affects.
pub(crate) async fn open_duplicate_count(db: &Database, library_id: &str) -> Result<u32> {
    let open = LibraryScanIssue::query(db.pool())
        .filter(LibraryScanIssueWhereInput {
            library_id: Some(StringFilter {
                eq: Some(library_id.to_string()),
                ..Default::default()
            }),
            issue_code: Some(StringFilter {
                eq: Some(DUPLICATE_ISSUE_CODE.to_string()),
                ..Default::default()
            }),
            ..Default::default()
        })
        .fetch_all()
        .await
        .map_err(|error| async_graphql::Error::new(error.to_string()))?
        .into_iter()
        .filter(|issue| issue.resolved_at.is_none())
        .count();
    Ok(u32::try_from(open).unwrap_or(u32::MAX))
}

/// Whether a scan issue is an open duplicate, the only kind the trash action takes.
pub(crate) async fn open_duplicate_issue(db: &Database, issue_id: &str) -> Result<bool> {
    Ok(LibraryScanIssue::get(db.pool(), &issue_id.to_string())
        .await
        .map_err(|error| async_graphql::Error::new(error.to_string()))?
        .is_some_and(|issue| {
            issue.issue_code == DUPLICATE_ISSUE_CODE && issue.resolved_at.is_none()
        }))
}

/// Check every target and count what the action affects.
async fn check_targets(
    ctx: &Context<'_>,
    action: ProtectedAction,
    targets: &[String],
) -> Result<std::result::Result<u32, String>> {
    let targets = match protected::normalize_targets(action, targets) {
        Ok(targets) => targets,
        Err(message) => return Ok(Err(message.to_string())),
    };
    let db = ctx.data::<Database>()?;
    match action {
        ProtectedAction::DeleteMediaFileFromDisk => {
            for id in &targets {
                if authorized_media_file(ctx, id).await.is_err() {
                    return Ok(Err(TARGET_GONE.to_string()));
                }
            }
            Ok(Ok(targets.len() as u32))
        }
        ProtectedAction::TrashDuplicate => {
            for id in &targets {
                if !open_duplicate_issue(db, id).await? {
                    return Ok(Err(TARGET_GONE.to_string()));
                }
            }
            Ok(Ok(targets.len() as u32))
        }
        ProtectedAction::SettleDuplicates => {
            let library_id = targets.iter().next().cloned().unwrap_or_default();
            if Library::get(db.pool(), &library_id)
                .await
                .map_err(|error| async_graphql::Error::new(error.to_string()))?
                .is_none()
            {
                return Ok(Err(TARGET_GONE.to_string()));
            }
            match open_duplicate_count(db, &library_id).await? {
                0 => Ok(Err(NOTHING_TO_SETTLE.to_string())),
                count => Ok(Ok(count)),
            }
        }
        ProtectedAction::EnableAutoResolveDuplicates => {
            let library_id = targets.iter().next().cloned().unwrap_or_default();
            let Some(library) = Library::get(db.pool(), &library_id)
                .await
                .map_err(|error| async_graphql::Error::new(error.to_string()))?
            else {
                return Ok(Err(TARGET_GONE.to_string()));
            };
            if library.auto_resolve_duplicates == Some(true) {
                return Ok(Err(ALREADY_SETTLING.to_string()));
            }
            // Zero is a valid review: nothing is open now, later scans settle what they find.
            Ok(Ok(open_duplicate_count(db, &library_id).await?))
        }
        ProtectedAction::UpgradeServer => {
            let target = targets.iter().next().cloned().unwrap_or_default();
            let Some((version, manifest_sha256)) =
                crate::services::updates::parse_upgrade_step_up_target(&target)
            else {
                return Ok(Err(
                    "Upgrade verification must name an exact verified release version and manifest digest."
                        .to_string(),
                ));
            };
            let Some(updater) = ctx
                .data_opt::<Arc<crate::services::updates::Updater>>()
                .cloned()
                .or_else(crate::services::updates::updater)
            else {
                return Ok(Err("The update service has not started.".to_string()));
            };
            match updater
                .validate_upgrade_target(version, manifest_sha256)
                .await
            {
                Ok(_) => Ok(Ok(1)),
                Err(error) => Ok(Err(format!("{error:#}"))),
            }
        }
        ProtectedAction::RollbackServer => {
            let target = targets.iter().next().cloned().unwrap_or_default();
            let Some(updater) = ctx
                .data_opt::<Arc<crate::services::updates::Updater>>()
                .cloned()
                .or_else(crate::services::updates::updater)
            else {
                return Ok(Err("The update service has not started.".to_string()));
            };
            match updater.validate_rollback_target(&target).await {
                Ok(_) => Ok(Ok(1)),
                Err(error) => Ok(Err(format!("{error:#}"))),
            }
        }
    }
}

#[derive(Debug, Clone, InputObject)]
#[graphql(name = "BeginProtectedActionInput")]
pub struct BeginProtectedActionInput {
    #[graphql(name = "action")]
    pub action: ProtectedAction,
    /// Media file ids, duplicate scan issue ids, or the one library id for `SETTLE_DUPLICATES`
    /// or `ENABLE_AUTO_RESOLVE_DUPLICATES`. At most 100.
    #[graphql(name = "targetIds")]
    pub target_ids: Vec<String>,
}

#[derive(Clone, SimpleObject)]
#[graphql(name = "ProtectedActionChallengeResult")]
pub struct ProtectedActionChallengeResult {
    #[graphql(name = "success")]
    pub success: bool,
    #[graphql(name = "error")]
    pub error: Option<String>,
    /// Pass to `confirmProtectedAction` or `cancelProtectedAction`; it is not a verification.
    #[graphql(name = "challengeToken")]
    pub challenge_token: Option<String>,
    #[graphql(name = "action")]
    pub action: Option<ProtectedAction>,
    #[graphql(name = "targetCount")]
    pub target_count: i32,
    /// How many items the action affects; type it back to confirm.
    #[graphql(name = "affectedCount")]
    pub affected_count: i32,
    /// Whether what it does can be restored from the library's trash.
    #[graphql(name = "recoverable")]
    pub recoverable: bool,
    #[graphql(name = "expiresIn")]
    pub expires_in: i64,
}

impl ProtectedActionChallengeResult {
    fn failed(error: String) -> Self {
        Self {
            success: false,
            error: Some(error),
            challenge_token: None,
            action: None,
            target_count: 0,
            affected_count: 0,
            recoverable: false,
            expires_in: 0,
        }
    }
}

#[derive(Clone, InputObject)]
#[graphql(name = "ConfirmProtectedActionInput")]
pub struct ConfirmProtectedActionInput {
    #[graphql(name = "challengeToken")]
    pub challenge_token: String,
    /// A code from the authenticator app, or one recovery code.
    #[graphql(name = "code")]
    pub code: String,
    /// The `affectedCount` the challenge reported, typed back by the person.
    #[graphql(name = "confirmAffectedCount")]
    pub confirm_affected_count: i64,
}

#[derive(Clone, SimpleObject)]
#[graphql(name = "ProtectedActionProofResult")]
pub struct ProtectedActionProofResult {
    #[graphql(name = "success")]
    pub success: bool,
    #[graphql(name = "error")]
    pub error: Option<String>,
    /// Pass as `verification` to the protected mutation, once per target, from this session.
    #[graphql(name = "verification")]
    pub verification: Option<String>,
    #[graphql(name = "affectedCount")]
    pub affected_count: i32,
    #[graphql(name = "expiresIn")]
    pub expires_in: i64,
}

#[derive(Clone, InputObject)]
#[graphql(name = "CancelProtectedActionInput")]
pub struct CancelProtectedActionInput {
    /// A challenge token or a verification.
    #[graphql(name = "token")]
    pub token: String,
}

#[derive(Clone, SimpleObject)]
#[graphql(name = "CancelProtectedActionResult")]
pub struct CancelProtectedActionResult {
    #[graphql(name = "success")]
    pub success: bool,
    /// Whether something was still open to cancel.
    #[graphql(name = "cancelled")]
    pub cancelled: bool,
}

#[derive(Default)]
pub struct ProtectedActionMutations;

#[graphql_orm::graphql_orm_root_fields]
#[Object]
impl ProtectedActionMutations {
    /// Start verifying a high-impact media action: deleting files from disk, moving duplicates to
    /// the trash, or turning on unattended duplicate settling. Needs an administrator with
    /// two-factor sign-in on.
    #[graphql(name = "beginProtectedAction")]
    async fn begin_protected_action(
        &self,
        ctx: &Context<'_>,
        #[graphql(name = "input")] input: BeginProtectedActionInput,
    ) -> Result<ProtectedActionChallengeResult> {
        ctx.require_admin()?;
        let (_, binding) = session(ctx)?;
        let affected = match check_targets(ctx, input.action, &input.target_ids).await? {
            Ok(affected) => affected,
            Err(message) => {
                return Ok(ProtectedActionChallengeResult::failed(message.to_string()));
            }
        };
        Ok(
            match auth(ctx)?
                .begin_protected_action(&binding, input.action, &input.target_ids, affected)
                .await
            {
                Ok(challenge) => ProtectedActionChallengeResult {
                    success: true,
                    error: None,
                    challenge_token: Some(challenge.token),
                    action: Some(challenge.action),
                    target_count: challenge.target_count as i32,
                    affected_count: i32::try_from(challenge.affected).unwrap_or(i32::MAX),
                    recoverable: challenge.action.recoverable(),
                    expires_in: challenge.expires_in_seconds,
                },
                Err(error) => ProtectedActionChallengeResult::failed(public_message(
                    "protectedAction.begin",
                    &error,
                )),
            },
        )
    }

    /// Finish verifying: a code and the affected count typed back. Returns the verification.
    #[graphql(name = "confirmProtectedAction")]
    async fn confirm_protected_action(
        &self,
        ctx: &Context<'_>,
        #[graphql(name = "input")] input: ConfirmProtectedActionInput,
    ) -> Result<ProtectedActionProofResult> {
        ctx.require_admin()?;
        let (_, binding) = session(ctx)?;
        Ok(
            match auth(ctx)?
                .confirm_protected_action(
                    &binding,
                    &input.challenge_token,
                    &input.code,
                    input.confirm_affected_count,
                )
                .await
            {
                Ok(proof) => ProtectedActionProofResult {
                    success: true,
                    error: None,
                    verification: Some(proof.token),
                    affected_count: i32::try_from(proof.affected).unwrap_or(i32::MAX),
                    expires_in: proof.expires_in_seconds,
                },
                Err(error) => ProtectedActionProofResult {
                    success: false,
                    error: Some(public_message("protectedAction.confirm", &error)),
                    verification: None,
                    affected_count: 0,
                    expires_in: 0,
                },
            },
        )
    }

    /// Turn on a library's unattended duplicate settling (`autoResolveDuplicates`): after each
    /// scan, identical copies no title plays move to the library's trash. Newly turning it on
    /// takes an administrator and a verification for `ENABLE_AUTO_RESOLVE_DUPLICATES` on this
    /// library; generic library writes can only keep it as it is or turn it off. Already on:
    /// returns the library and spends nothing.
    #[graphql(name = "enableLibraryAutoResolveDuplicates")]
    async fn enable_library_auto_resolve_duplicates(
        &self,
        ctx: &Context<'_>,
        #[graphql(name = "libraryId")] library_id: String,
        #[graphql(
            name = "verification",
            desc = "From `confirmProtectedAction` for `ENABLE_AUTO_RESOLVE_DUPLICATES` on this library."
        )]
        verification: Option<String>,
    ) -> Result<Library> {
        let admin_id = ctx.require_admin()?.user_id.clone();
        let db = ctx.data::<Database>()?;
        let library = Library::get(db.pool(), &library_id)
            .await
            .map_err(|error| async_graphql::Error::new(error.to_string()))?
            .ok_or_else(|| public_error(CONFLICT_CODE, LIBRARY_GONE))?;
        if library.auto_resolve_duplicates == Some(true) {
            return Ok(library);
        }
        // Checked again now: more open duplicates than were confirmed needs a new verification.
        let open = open_duplicate_count(db, &library_id).await?;
        require_verification(
            ctx,
            ProtectedAction::EnableAutoResolveDuplicates,
            &library_id,
            Some(open),
            verification.as_deref(),
        )
        .await?;
        // The proof is spent: write through the trusted repository, past the field policy that
        // refuses this change on generic GraphQL writes.
        let updated = Library::update_by_id(
            db,
            &library_id,
            UpdateLibraryInput {
                auto_resolve_duplicates: Some(Some(true)),
                ..Default::default()
            },
        )
        .await
        .map_err(|error| {
            async_graphql::Error::new(internal_message(
                "library.enableAutoResolveDuplicates",
                &error,
            ))
        })?
        .ok_or_else(|| public_error(CONFLICT_CODE, LIBRARY_GONE))?;
        tracing::info!(
            library_id = %library_id,
            user_id = %admin_id,
            "Turned on duplicate settling for library {} after verification by account {}",
            library_id,
            admin_id
        );
        Ok(updated)
    }

    /// Cancel a challenge or an unused verification of this session.
    #[graphql(name = "cancelProtectedAction")]
    async fn cancel_protected_action(
        &self,
        ctx: &Context<'_>,
        #[graphql(name = "input")] input: CancelProtectedActionInput,
    ) -> Result<CancelProtectedActionResult> {
        ctx.require_admin()?;
        let (_, binding) = session(ctx)?;
        let cancelled = auth(ctx)?.cancel_protected_action(&binding, &input.token);
        Ok(CancelProtectedActionResult {
            success: true,
            cancelled,
        })
    }
}
