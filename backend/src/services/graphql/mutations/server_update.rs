//! Settings › Updates: the server's version, signing trust state, newest verified release on its
//! channel, "Check now", admin+2FA-approved managed upgrade, rollback, and cancellation
//! (issues #116 and #117). Admin only, except the TV app's newest version, which any signed-in
//! client may read.

use std::sync::Arc;

use async_graphql::{Context, Object, Result, SimpleObject};

use super::protected_actions::require_verification;
use crate::services::graphql::auth::{AuthExt, RoleGuard};
use crate::services::protected_actions::ProtectedAction;
use crate::services::updates::{
    self, Progress, Status, UpgradeRecord, github::ReleaseInfo, upgrade_step_up_target,
};

#[derive(Default)]
pub struct ServerUpdateQueries;

#[derive(Default)]
pub struct ServerUpdateMutations;

#[derive(Clone, Debug, SimpleObject)]
#[graphql(name = "ServerRelease", rename_fields = "camelCase")]
pub struct ServerReleaseGql {
    pub version: String,
    pub tag: String,
    pub name: Option<String>,
    pub published_at: Option<String>,
    /// The release page on GitHub.
    pub url: String,
    /// Markdown as written on GitHub. Show it as text; never as HTML.
    pub notes: Option<String>,
    pub prerelease: bool,
    /// This platform's archive, when the release has one.
    pub asset_name: Option<String>,
    pub asset_size: Option<i64>,
    /// True only when a signed manifest and signature are present and verified.
    pub has_checksums: bool,
    pub verified: bool,
    pub manifest_sha256: Option<String>,
    pub signing_key_id: Option<String>,
    pub manifest_expires_at: Option<String>,
    pub artifact_sha256: Option<String>,
}

impl ServerReleaseGql {
    fn from_release(release: ReleaseInfo, os: &str, arch: &str) -> Self {
        let asset = updates::github::platform_asset(&release, os, arch).cloned();
        let verified_meta = release.verified.clone();
        Self {
            has_checksums: verified_meta.is_some(),
            verified: verified_meta.is_some(),
            manifest_sha256: verified_meta.as_ref().map(|v| v.manifest_sha256.clone()),
            signing_key_id: verified_meta.as_ref().map(|v| v.signing_key_id.clone()),
            manifest_expires_at: verified_meta
                .as_ref()
                .map(|v| v.manifest_expires_at.clone()),
            artifact_sha256: verified_meta.as_ref().map(|v| v.artifact_sha256.clone()),
            version: release.version,
            tag: release.tag,
            name: release.name,
            published_at: release.published_at,
            url: release.url,
            notes: release.notes,
            prerelease: release.prerelease,
            asset_name: asset.as_ref().map(|asset| asset.name.clone()),
            asset_size: asset.map(|asset| asset.size as i64),
        }
    }
}

#[derive(Clone, Debug, SimpleObject)]
#[graphql(name = "ServerUpgradeProgress", rename_fields = "camelCase")]
pub struct ServerUpgradeProgressGql {
    pub request_id: Option<String>,
    /// `upgrade` or `rollback`.
    pub operation: String,
    pub target_version: String,
    /// `downloading`, `verifying`, `staging`, `queued`, `backing_up`, `installing`, `restarting`,
    /// `rolling_back`, `completed`, `rolled_back`, `cancelled`, `interrupted`, or `failed`.
    pub stage: String,
    pub message: String,
    pub recovery_hint: Option<String>,
    pub can_cancel: bool,
    pub started_at: String,
    pub updated_at: String,
    pub failed: bool,
}

impl From<Progress> for ServerUpgradeProgressGql {
    fn from(value: Progress) -> Self {
        Self {
            request_id: value.request_id,
            operation: value.operation,
            target_version: value.target,
            stage: value.stage.as_str().to_string(),
            message: value.message,
            recovery_hint: value.recovery_hint,
            can_cancel: value.can_cancel,
            started_at: value.started_at.to_rfc3339(),
            updated_at: value.updated_at.to_rfc3339(),
            failed: value.stage.is_failed(),
        }
    }
}

#[derive(Clone, Debug, SimpleObject)]
#[graphql(name = "ServerUpgradeRecord", rename_fields = "camelCase")]
pub struct ServerUpgradeRecordGql {
    pub from_version: String,
    pub to_version: String,
    pub at: String,
    pub by: String,
    /// `upgraded`, `rolled_back`, `failed`, `cancelled`, or `interrupted`.
    pub outcome: String,
    pub detail: Option<String>,
    pub backup_snapshot_id: Option<String>,
    pub request_id: Option<String>,
    pub operation: String,
}

impl From<UpgradeRecord> for ServerUpgradeRecordGql {
    fn from(value: UpgradeRecord) -> Self {
        Self {
            from_version: value.from,
            to_version: value.to,
            at: value.at,
            by: value.by,
            outcome: value.outcome,
            detail: value.detail,
            backup_snapshot_id: value.backup_snapshot_id,
            request_id: value.request_id,
            operation: value.operation,
        }
    }
}

#[derive(Clone, Debug, SimpleObject)]
#[graphql(name = "TvAppRelease", rename_fields = "camelCase")]
pub struct TvAppReleaseGql {
    pub version: String,
    pub tag: String,
    pub published_at: Option<String>,
    pub url: String,
    /// The APK's download link, when the release has one.
    pub apk_url: Option<String>,
}

impl From<ReleaseInfo> for TvAppReleaseGql {
    fn from(value: ReleaseInfo) -> Self {
        let apk_url = value
            .assets
            .iter()
            .find(|asset| asset.name.ends_with(".apk"))
            .map(|asset| asset.url.clone());
        Self {
            version: value.version,
            tag: value.tag,
            published_at: value.published_at,
            url: value.url,
            apk_url,
        }
    }
}

#[derive(Clone, Debug, SimpleObject)]
#[graphql(name = "ServerUpdateStatus", rename_fields = "camelCase")]
pub struct ServerUpdateStatusGql {
    pub current_version: String,
    /// `release`, `debug`, `docker`, `dev` or `source`.
    pub build_kind: String,
    /// `linux-x86_64`, `windows-x86_64`, …
    pub platform: String,
    /// The GitHub repository releases come from.
    pub repository: String,
    /// `stable` or `dev`.
    pub channel: String,
    /// The channel was not chosen: it follows the running version.
    pub channel_is_default: bool,
    pub auto_check: bool,
    /// True when valid, active pinned verification keys are provisioned outside the download channel.
    pub trust_configured: bool,
    pub trust_error: Option<String>,
    pub trust_key_ids: Vec<String>,
    /// `systemd` or `unmanaged`.
    pub managed_mode: String,
    pub last_checked_at: Option<String>,
    pub last_error: Option<String>,
    pub next_check_at: Option<String>,
    /// The newest verified release on the channel.
    pub latest: Option<ServerReleaseGql>,
    pub update_available: bool,
    pub can_self_upgrade: bool,
    /// Why this install can't run an in-app update right now.
    pub self_upgrade_blocked_reason: Option<String>,
    /// What to do instead.
    pub self_upgrade_instructions: Option<String>,
    pub previous_version: Option<String>,
    pub can_rollback: bool,
    pub can_cancel: bool,
    pub recovery_hint: Option<String>,
    pub progress: Option<ServerUpgradeProgressGql>,
    pub history: Vec<ServerUpgradeRecordGql>,
    pub tv_app: Option<TvAppReleaseGql>,
}

impl ServerUpdateStatusGql {
    fn from_status(status: Status, os: &str, arch: &str) -> Self {
        let can_self_upgrade = status.can_self_upgrade();
        let (reason, instead) = match (&status.blocked, &status.not_installable) {
            (Some(blocked), _) => (Some(blocked.reason.clone()), Some(blocked.instead.clone())),
            (None, Some(reason)) => (Some(reason.clone()), None),
            (None, None) => (None, None),
        };
        Self {
            current_version: status.current_version,
            build_kind: status.build_kind.to_string(),
            platform: status.platform,
            repository: status.repository,
            channel: status.channel.as_str().to_string(),
            channel_is_default: status.channel_is_default,
            auto_check: status.auto_check,
            trust_configured: status.trust.configured,
            trust_error: status.trust.error,
            trust_key_ids: status.trust.key_ids,
            managed_mode: status.managed_mode.as_str().to_string(),
            last_checked_at: status.last_checked_at,
            last_error: status.last_error,
            next_check_at: status.next_check_at,
            latest: status
                .latest
                .map(|release| ServerReleaseGql::from_release(release, os, arch)),
            update_available: status.update_available,
            can_self_upgrade,
            self_upgrade_blocked_reason: reason,
            self_upgrade_instructions: instead,
            previous_version: status.previous_version,
            can_rollback: status.can_rollback,
            can_cancel: status.can_cancel,
            recovery_hint: status.recovery_hint,
            progress: status.progress.map(Into::into),
            history: status.history.into_iter().map(Into::into).collect(),
            tv_app: status.tv_app.map(Into::into),
        }
    }
}

#[derive(Clone, Debug, SimpleObject)]
#[graphql(name = "CheckForServerUpdateResult", rename_fields = "camelCase")]
pub struct CheckForServerUpdateResultGql {
    pub success: bool,
    pub error: Option<String>,
    pub status: Option<ServerUpdateStatusGql>,
}

#[derive(Clone, Debug, SimpleObject)]
#[graphql(name = "UpgradeServerResult", rename_fields = "camelCase")]
pub struct UpgradeServerResultGql {
    pub success: bool,
    pub error: Option<String>,
}

fn updater(ctx: &Context<'_>) -> Result<Arc<updates::Updater>> {
    ctx.data_opt::<Arc<updates::Updater>>()
        .cloned()
        .or_else(updates::updater)
        .ok_or_else(|| async_graphql::Error::new("The update service has not started"))
}

async fn status_gql(ctx: &Context<'_>) -> Result<ServerUpdateStatusGql> {
    let updater = updater(ctx)?;
    let status = updater.status().await?;
    Ok(ServerUpdateStatusGql::from_status(
        status,
        updater.facts().os,
        updater.facts().arch,
    ))
}

#[graphql_orm::graphql_orm_root_fields]
#[Object(name = "ServerUpdateQuery")]
impl ServerUpdateQueries {
    #[graphql(name = "serverUpdateStatus", guard = "RoleGuard::new(\"Admin\")")]
    async fn server_update_status(&self, ctx: &Context<'_>) -> Result<ServerUpdateStatusGql> {
        status_gql(ctx).await
    }

    /// The newest Android TV app release the last check found, for the TV shell to offer.
    #[graphql(name = "tvAppRelease", guard = "RoleGuard::new(\"Member\")")]
    async fn tv_app_release(&self, ctx: &Context<'_>) -> Result<Option<TvAppReleaseGql>> {
        let db = ctx.data::<crate::db::Database>()?;
        Ok(updates::load_record(db)
            .await
            .catalogue
            .newest_tv
            .map(Into::into))
    }
}

#[graphql_orm::graphql_orm_root_fields]
#[Object(name = "ServerUpdateMutation")]
impl ServerUpdateMutations {
    /// Ask GitHub now and verify signed release metadata against pinned trust keys.
    #[graphql(name = "checkForServerUpdate", guard = "RoleGuard::new(\"Admin\")")]
    async fn check_for_server_update(
        &self,
        ctx: &Context<'_>,
    ) -> Result<CheckForServerUpdateResultGql> {
        let error = updater(ctx)?
            .check(true)
            .await
            .err()
            .map(|error| format!("{error:#}"));
        Ok(CheckForServerUpdateResultGql {
            success: error.is_none(),
            error,
            status: Some(status_gql(ctx).await?),
        })
    }

    /// Approve and start a managed upgrade to the exact verified `version` and `manifestSha256`.
    /// Requires an active administrator session and recent 2FA verification proof for
    /// `UPGRADE_SERVER` targeting `<version>@<manifestSha256>`.
    #[graphql(name = "upgradeServer", guard = "RoleGuard::new(\"Admin\")")]
    async fn upgrade_server(
        &self,
        ctx: &Context<'_>,
        #[graphql(name = "version")] version: String,
        #[graphql(name = "manifestSha256")] manifest_sha256: String,
        #[graphql(
            name = "verification",
            desc = "From `confirmProtectedAction` for `UPGRADE_SERVER` targeting `<version>@<manifestSha256>`."
        )]
        verification: Option<String>,
    ) -> Result<UpgradeServerResultGql> {
        let user = ctx.require_admin()?;
        let updater = updater(ctx)?;
        let target_id = upgrade_step_up_target(&version, &manifest_sha256);
        require_verification(
            ctx,
            ProtectedAction::UpgradeServer,
            &target_id,
            Some(1),
            verification.as_deref(),
        )
        .await?;
        let db = ctx.data::<crate::db::Database>()?;
        let by = crate::graphql::entities::User::get(db.pool(), &user.user_id)
            .await
            .ok()
            .flatten()
            .map(|row| row.username)
            .unwrap_or_else(|| user.user_id.clone());
        match updater.start_upgrade(&version, &manifest_sha256, &by).await {
            Ok(()) => Ok(UpgradeServerResultGql {
                success: true,
                error: None,
            }),
            Err(error) => Ok(UpgradeServerResultGql {
                success: false,
                error: Some(format!("{error:#}")),
            }),
        }
    }

    /// Approve and start a managed rollback to the exact installed `previous` release.
    /// Requires an active administrator session and recent 2FA verification proof for
    /// `ROLLBACK_SERVER` targeting `<targetVersion>`.
    #[graphql(name = "rollbackServer", guard = "RoleGuard::new(\"Admin\")")]
    async fn rollback_server(
        &self,
        ctx: &Context<'_>,
        #[graphql(name = "targetVersion")] target_version: String,
        #[graphql(
            name = "verification",
            desc = "From `confirmProtectedAction` for `ROLLBACK_SERVER` targeting `<targetVersion>`."
        )]
        verification: Option<String>,
    ) -> Result<UpgradeServerResultGql> {
        let user = ctx.require_admin()?;
        let updater = updater(ctx)?;
        let normalized = target_version.trim().trim_start_matches('v').to_string();
        require_verification(
            ctx,
            ProtectedAction::RollbackServer,
            &normalized,
            Some(1),
            verification.as_deref(),
        )
        .await?;
        let db = ctx.data::<crate::db::Database>()?;
        let by = crate::graphql::entities::User::get(db.pool(), &user.user_id)
            .await
            .ok()
            .flatten()
            .map(|row| row.username)
            .unwrap_or_else(|| user.user_id.clone());
        match updater.start_rollback(&normalized, &by).await {
            Ok(()) => Ok(UpgradeServerResultGql {
                success: true,
                error: None,
            }),
            Err(error) => Ok(UpgradeServerResultGql {
                success: false,
                error: Some(format!("{error:#}")),
            }),
        }
    }

    /// Cancel an in-progress update before the managed helper begins switching releases.
    #[graphql(name = "cancelServerUpgrade", guard = "RoleGuard::new(\"Admin\")")]
    async fn cancel_server_upgrade(&self, ctx: &Context<'_>) -> Result<UpgradeServerResultGql> {
        ctx.require_admin()?;
        match updater(ctx)?.cancel_upgrade().await {
            Ok(()) => Ok(UpgradeServerResultGql {
                success: true,
                error: None,
            }),
            Err(error) => Ok(UpgradeServerResultGql {
                success: false,
                error: Some(format!("{error:#}")),
            }),
        }
    }
}

#[cfg(test)]
#[path = "server_update_tests.rs"]
mod tests;
