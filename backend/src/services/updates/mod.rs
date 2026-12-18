//! Server updates: checking GitHub for signed releases, verifying them against an out-of-band
//! pinned trust store, notifying admins only for verified updates, and handing off explicit
//! admin+2FA-approved upgrades and rollbacks to the least-privilege managed systemd installer
//! (issues #116 and #117).
//!
//! Security invariants:
//! - **Fail closed without keys.** If the out-of-band trust store
//!   (`LIBRARIAN_UPDATE_TRUST_KEYS_FILE`, default `/opt/librarian/trust/update-signing-keys.json`)
//!   is missing, unreadable, malformed, or has no active unrevoked keys, no release is advertised,
//!   notified, staged, or installed.
//! - **Verify before advertising.** Every candidate release must carry a valid Ed25519 signature
//!   over `librarian-release-manifest.json` matching the configured repository, channel, platform,
//!   freshness window, and monotonic anti-rollback watermark before it is stored or announced.
//! - **No writable application executables & no self-replacement.** `librarian` never overwrites
//!   its own binary. Managed upgrades write verified bytes to a fixed handoff directory; the
//!   separate root-owned `librarian-updater.service` independently reverifies everything, runs an
//!   offline backup, switches releases, health-checks `/healthz`, and rolls back automatically on
//!   failure.
//! - **No unattended install.** Background checks only check and notify. Upgrades and rollbacks
//!   require explicit administrator approval and recent session-bound 2FA proof for the exact
//!   verified version and manifest digest.

pub mod cli;
pub mod github;
pub mod install;
pub mod managed;
pub mod manifest;
pub mod notify;
pub mod version;

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use chrono::{DateTime, Utc};
use graphql_orm::graphql::filters::StringFilter;
use semver::Version;
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;
use tracing::{error, info, warn};

use self::github::{Catalogue, FetchOutcome, ReleaseInfo, VerifiedReleaseMetadata};
use self::managed::{
    MANAGED_SCHEMA_VERSION, ManagedConfig, ManagedMode, ManagedRequest, ManagedStatus,
    current_installed_version, executable_is_writable, new_request_id, previous_installed_version,
    read_status, write_cancel_marker, write_rollback_handoff, write_upgrade_handoff,
};
use self::manifest::{
    MANIFEST_SIZE_CAP, RollbackState, SIGNATURE_SIZE_CAP, TrustStore, VerifyParams,
    advance_watermark, load_trust_store, trust_keys_path, verify_archive_file,
    verify_manifest_bytes,
};
use self::version::{Blocked, BuildFacts, Channel, running_version};
use crate::db::Database;
use crate::graphql::entities::{
    AppSetting, AppSettingWhereInput, CreateAppSettingInput, UpdateAppSettingInput,
};
use crate::services::manager::ServicesManager;

pub const SETTING_CATEGORY: &str = "updates";
pub const SETTING_CHANNEL: &str = "updates.channel";
pub const SETTING_AUTO_CHECK: &str = "updates.auto_check";
/// Written by the checker: verified release catalogue and anti-rollback state.
pub const SETTING_STATE: &str = "updates.state";
/// Written by managed upgrades/rollbacks: what happened, newest first.
pub const SETTING_HISTORY: &str = "updates.history";

const CHECK_INTERVAL: Duration = Duration::from_secs(6 * 60 * 60);
const FIRST_CHECK_DELAY: Duration = Duration::from_secs(120);
/// "Check now" pressed again within this reuses the last answer.
const MANUAL_CHECK_GAP: chrono::Duration = chrono::Duration::seconds(20);
const HISTORY_LIMIT: usize = 20;
const RECORDED_REQUEST_LIMIT: usize = 40;

// ===========================================================================
// Persisted state
// ===========================================================================

/// The checker's record (`updates.state`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct CheckRecord {
    pub repository: Option<String>,
    pub last_checked_at: Option<String>,
    pub last_error: Option<String>,
    pub etag: Option<String>,
    /// GitHub asked to wait until then.
    pub wait_until: Option<String>,
    /// Only cryptographically verified server releases are stored here.
    pub catalogue: Catalogue,
    /// Persisted anti-rollback watermarks per channel.
    pub rollback_state: RollbackState,
    /// Versions already announced to the admins.
    pub notified: Vec<String>,
    /// Managed helper request IDs already recorded into `updates.history`.
    pub recorded_requests: VecDeque<String>,
}

/// One upgrade or rollback attempt (`updates.history`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpgradeRecord {
    pub from: String,
    pub to: String,
    pub at: String,
    pub by: String,
    /// `upgraded`, `rolled_back`, `failed`, `cancelled`, or `interrupted`.
    pub outcome: String,
    #[serde(default)]
    pub detail: Option<String>,
    #[serde(default)]
    pub backup_snapshot_id: Option<String>,
    #[serde(default)]
    pub request_id: Option<String>,
    #[serde(default = "default_operation")]
    pub operation: String,
}

fn default_operation() -> String {
    "upgrade".to_string()
}

async fn find_setting(db: &Database, key: &str) -> Option<AppSetting> {
    AppSetting::query(db.pool())
        .filter(AppSettingWhereInput {
            key: Some(StringFilter {
                eq: Some(key.to_string()),
                ..Default::default()
            }),
            ..Default::default()
        })
        .fetch_all()
        .await
        .ok()
        .and_then(|rows| rows.into_iter().next())
}

async fn put_setting(db: &Database, key: &str, value: String, description: &str) -> Result<()> {
    match find_setting(db, key).await {
        Some(row) => {
            AppSetting::update_by_id(
                db,
                &row.id,
                UpdateAppSettingInput {
                    value: Some(value),
                    ..Default::default()
                },
            )
            .await?;
        }
        None => {
            AppSetting::insert(
                db,
                CreateAppSettingInput {
                    key: key.to_string(),
                    value,
                    description: Some(description.to_string()),
                    category: SETTING_CATEGORY.to_string(),
                },
            )
            .await?;
        }
    }
    Ok(())
}

async fn load_json<T: serde::de::DeserializeOwned + Default>(db: &Database, key: &str) -> T {
    find_setting(db, key)
        .await
        .and_then(|row| serde_json::from_str(&row.value).ok())
        .unwrap_or_default()
}

pub async fn load_record(db: &Database) -> CheckRecord {
    load_json(db, SETTING_STATE).await
}

async fn save_record(db: &Database, record: &CheckRecord) {
    if let Err(error) = put_setting(
        db,
        SETTING_STATE,
        serde_json::to_string(record).unwrap_or_default(),
        "Server updates: verified releases and anti-rollback state",
    )
    .await
    {
        warn!(error = %error, "Updates: could not save what the release check found");
    }
}

pub async fn load_history(db: &Database) -> Vec<UpgradeRecord> {
    load_json(db, SETTING_HISTORY).await
}

pub async fn record_history(db: &Database, entry: UpgradeRecord) {
    let mut history = load_history(db).await;
    history.insert(0, entry);
    history.truncate(HISTORY_LIMIT);
    if let Err(error) = put_setting(
        db,
        SETTING_HISTORY,
        serde_json::to_string(&history).unwrap_or_default(),
        "Server updates: upgrades and rollbacks from Settings › Updates",
    )
    .await
    {
        warn!(error = %error, "Updates: could not record an upgrade in the history");
    }
}

/// The channel the admin chose, or the default for the running version. The flag says whether it
/// is the default.
pub async fn channel(db: &Database, running: &Version) -> (Channel, bool) {
    let chosen = crate::services::torrent::get_setting_string(db, SETTING_CHANNEL)
        .await
        .ok()
        .flatten()
        .and_then(|value| Channel::parse(&value));
    match chosen {
        Some(channel) => (channel, false),
        None => (Channel::default_for(running), true),
    }
}

pub async fn auto_check(db: &Database) -> bool {
    crate::services::torrent::get_setting::<serde_json::Value>(db, SETTING_AUTO_CHECK)
        .await
        .ok()
        .flatten()
        .map(|value| match value {
            serde_json::Value::Bool(on) => on,
            serde_json::Value::String(text) => !matches!(text.trim(), "false" | "0" | "off"),
            _ => true,
        })
        .unwrap_or(true)
}

fn parse_time(value: Option<&str>) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(value?)
        .ok()
        .map(|time| time.with_timezone(&Utc))
}

// ===========================================================================
// Progress tracking
// ===========================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stage {
    Downloading,
    Verifying,
    Staging,
    HandedOff,
    BackingUp,
    Installing,
    Restarting,
    RollingBack,
    Completed,
    RolledBack,
    Cancelled,
    Interrupted,
    Failed,
}

impl Stage {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Downloading => "downloading",
            Self::Verifying => "verifying",
            Self::Staging => "staging",
            Self::HandedOff => "queued",
            Self::BackingUp => "backing_up",
            Self::Installing => "installing",
            Self::Restarting => "restarting",
            Self::RollingBack => "rolling_back",
            Self::Completed => "completed",
            Self::RolledBack => "rolled_back",
            Self::Cancelled => "cancelled",
            Self::Interrupted => "interrupted",
            Self::Failed => "failed",
        }
    }

    pub fn parse(raw: &str) -> Self {
        match raw {
            "downloading" => Self::Downloading,
            "verifying" => Self::Verifying,
            "staging" => Self::Staging,
            "queued" | "handed_off" => Self::HandedOff,
            "backing_up" => Self::BackingUp,
            "installing" => Self::Installing,
            "restarting" => Self::Restarting,
            "rolling_back" => Self::RollingBack,
            "completed" => Self::Completed,
            "rolled_back" => Self::RolledBack,
            "cancelled" => Self::Cancelled,
            "interrupted" => Self::Interrupted,
            _ => Self::Failed,
        }
    }

    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::Completed | Self::RolledBack | Self::Cancelled | Self::Interrupted | Self::Failed
        )
    }

    pub fn is_failed(self) -> bool {
        matches!(self, Self::Failed | Self::Interrupted)
    }

    pub fn can_cancel_local(self) -> bool {
        matches!(
            self,
            Self::Downloading | Self::Verifying | Self::Staging | Self::HandedOff
        )
    }
}

#[derive(Debug, Clone)]
pub struct Progress {
    pub request_id: Option<String>,
    pub operation: String,
    pub target: String,
    pub stage: Stage,
    pub message: String,
    pub recovery_hint: Option<String>,
    pub can_cancel: bool,
    pub started_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

struct ActiveOperation {
    progress: Progress,
    cancel_token: Option<CancellationToken>,
}

// ===========================================================================
// Trust evaluation
// ===========================================================================

#[derive(Debug, Clone)]
pub struct TrustSummary {
    pub configured: bool,
    pub key_ids: Vec<String>,
    pub error: Option<String>,
}

fn inspect_trust(path: &std::path::Path, now: DateTime<Utc>) -> (Option<TrustStore>, TrustSummary) {
    match load_trust_store(path) {
        Ok(store) => match store.active_keys(now) {
            Ok(active) => {
                let key_ids = active.iter().map(|k| k.key_id.clone()).collect();
                (
                    Some(store),
                    TrustSummary {
                        configured: true,
                        key_ids,
                        error: None,
                    },
                )
            }
            Err(error) => (
                None,
                TrustSummary {
                    configured: false,
                    key_ids: Vec::new(),
                    error: Some(format!("{error:#}")),
                },
            ),
        },
        Err(error) => (
            None,
            TrustSummary {
                configured: false,
                key_ids: Vec::new(),
                error: Some(format!("{error:#}")),
            },
        ),
    }
}

// ===========================================================================
// Status & Updater
// ===========================================================================

/// What Settings › Updates shows.
#[derive(Debug, Clone)]
pub struct Status {
    pub current_version: String,
    pub build_kind: &'static str,
    pub platform: String,
    pub repository: String,
    pub channel: Channel,
    pub channel_is_default: bool,
    pub auto_check: bool,
    pub trust: TrustSummary,
    pub managed_mode: ManagedMode,
    pub last_checked_at: Option<String>,
    pub last_error: Option<String>,
    pub next_check_at: Option<String>,
    pub latest: Option<ReleaseInfo>,
    pub update_available: bool,
    /// Why the latest release can't be installed right now.
    pub not_installable: Option<String>,
    pub blocked: Option<Blocked>,
    pub progress: Option<Progress>,
    pub previous_version: Option<String>,
    pub can_rollback: bool,
    pub can_cancel: bool,
    pub recovery_hint: Option<String>,
    pub history: Vec<UpgradeRecord>,
    pub tv_app: Option<ReleaseInfo>,
}

impl Status {
    pub fn can_self_upgrade(&self) -> bool {
        self.trust.configured
            && self.update_available
            && self
                .latest
                .as_ref()
                .is_some_and(|release| release.verified.is_some())
            && self.blocked.is_none()
            && self.not_installable.is_none()
            && self
                .progress
                .as_ref()
                .is_none_or(|progress| progress.stage.is_terminal())
    }
}

/// Bind an exact verified release version and manifest SHA-256 into a single step-up target ID.
pub fn upgrade_step_up_target(version: &str, manifest_sha256: &str) -> String {
    format!(
        "{}@{}",
        version.trim().trim_start_matches('v'),
        manifest_sha256.trim().to_ascii_lowercase()
    )
}

pub fn parse_upgrade_step_up_target(target: &str) -> Option<(&str, &str)> {
    let (version, sha) = target.trim().split_once('@')?;
    if version.is_empty() || sha.len() != 64 || !sha.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    Some((version, sha))
}

pub struct Updater {
    manager: Arc<ServicesManager>,
    facts: BuildFacts,
    repository: String,
    trust_keys_file: PathBuf,
    managed: ManagedConfig,
    check_lock: tokio::sync::Mutex<()>,
    active: Mutex<Option<ActiveOperation>>,
    next_check_at: Mutex<Option<DateTime<Utc>>>,
    cancel: CancellationToken,
}

static UPDATER: OnceLock<Arc<Updater>> = OnceLock::new();

pub fn updater() -> Option<Arc<Updater>> {
    UPDATER.get().cloned()
}

/// Cancel the background release-check loop so shutdown exits cleanly.
pub fn stop() {
    if let Some(updater) = UPDATER.get() {
        updater.cancel.cancel();
    }
}

/// Create the updater and start the background release check (check & notify only; never
/// installs unattended). Call once, after services start.
pub fn start(manager: Arc<ServicesManager>, tui: bool) {
    let cancel = manager.shutdown_token();
    let updater = Arc::new(Updater {
        manager,
        facts: BuildFacts::current(tui),
        repository: github::repository(),
        trust_keys_file: trust_keys_path(),
        managed: ManagedConfig::from_env(),
        check_lock: tokio::sync::Mutex::new(()),
        active: Mutex::new(None),
        next_check_at: Mutex::new(None),
        cancel: cancel.clone(),
    });
    if UPDATER.set(updater.clone()).is_err() {
        return;
    }
    let (_, trust) = inspect_trust(&updater.trust_keys_file, Utc::now());
    info!(
        version = %running_version(),
        build = updater.facts.kind().as_str(),
        repository = %updater.repository,
        managed_mode = updater.managed.mode.as_str(),
        trust_configured = trust.configured,
        "Updates: running Librarian {} ({} build, {} installer, trust_configured={}); checking {} for signed releases",
        running_version(),
        updater.facts.kind().as_str(),
        updater.managed.mode.as_str(),
        trust.configured,
        updater.repository
    );
    tokio::spawn(async move {
        let mut wait = FIRST_CHECK_DELAY;
        loop {
            updater
                .set_next_check(Utc::now() + chrono::Duration::from_std(wait).unwrap_or_default());
            tokio::select! {
                _ = cancel.cancelled() => break,
                _ = tokio::time::sleep(wait) => {}
            }
            wait = CHECK_INTERVAL;
            let Some(db) = updater.db().await else {
                continue;
            };
            if !auto_check(&db).await {
                continue;
            }
            let outcome = tokio::select! {
                _ = cancel.cancelled() => break,
                outcome = updater.check(false) => outcome,
            };
            if let Err(error) = outcome {
                warn!(error = %error, "Updates: the signed release check failed: {error:#}");
            }
        }
    });
}

impl Updater {
    #[cfg(test)]
    pub(crate) fn new_for_tests(
        manager: Arc<ServicesManager>,
        facts: BuildFacts,
        repository: String,
        trust_keys_file: PathBuf,
        managed: ManagedConfig,
    ) -> Arc<Self> {
        Arc::new(Self {
            manager,
            facts,
            repository,
            trust_keys_file,
            managed,
            check_lock: tokio::sync::Mutex::new(()),
            active: Mutex::new(None),
            next_check_at: Mutex::new(None),
            cancel: CancellationToken::new(),
        })
    }

    async fn db(&self) -> Option<Database> {
        Some(self.manager.get_database().await?.pool().clone())
    }

    fn set_next_check(&self, at: DateTime<Utc>) {
        *self.next_check_at.lock().unwrap_or_else(|e| e.into_inner()) = Some(at);
    }

    pub fn facts(&self) -> &BuildFacts {
        &self.facts
    }

    fn effective_progress(&self) -> Option<Progress> {
        let local = self
            .active
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map(|op| op.progress.clone());
        let helper = if self.managed.mode == ManagedMode::Systemd {
            read_status(&self.managed)
        } else {
            None
        };
        match (local, helper) {
            (Some(local), Some(helper)) => {
                // Once handed off to the helper, prefer the helper's status for that request ID.
                if local.request_id.as_deref() == Some(helper.request_id.as_str()) {
                    Some(progress_from_managed(&helper))
                } else if !local.stage.is_terminal() {
                    Some(local)
                } else if helper.in_progress {
                    Some(progress_from_managed(&helper))
                } else {
                    Some(local)
                }
            }
            (Some(local), None) => Some(local),
            (None, Some(helper)) => {
                // Show in-progress helper operations or recent failures/interruptions with recovery hints.
                if helper.in_progress
                    || matches!(
                        helper.stage.as_str(),
                        "failed" | "interrupted" | "rolled_back"
                    )
                {
                    Some(progress_from_managed(&helper))
                } else {
                    None
                }
            }
            (None, None) => None,
        }
    }

    fn is_busy(&self) -> bool {
        if self
            .active
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .is_some_and(|op| !op.progress.stage.is_terminal())
        {
            return true;
        }
        if self.managed.mode == ManagedMode::Systemd {
            if self.managed.request_path().exists() {
                return true;
            }
            if read_status(&self.managed).is_some_and(|st| st.in_progress) {
                return true;
            }
        }
        false
    }

    fn set_progress(
        &self,
        request_id: Option<String>,
        operation: &str,
        target: &str,
        stage: Stage,
        message: impl Into<String>,
        recovery_hint: Option<String>,
    ) {
        let message = message.into();
        info!(
            target_version = %target,
            operation = %operation,
            stage = stage.as_str(),
            "Updates: {operation} {target}: {message}"
        );
        let mut slot = self.active.lock().unwrap_or_else(|e| e.into_inner());
        let started_at = slot
            .as_ref()
            .filter(|op| op.progress.target == target && !op.progress.stage.is_terminal())
            .map(|op| op.progress.started_at)
            .unwrap_or_else(Utc::now);
        let cancel_token = if stage.is_terminal() {
            None
        } else {
            slot.as_ref().and_then(|op| op.cancel_token.clone())
        };
        *slot = Some(ActiveOperation {
            progress: Progress {
                request_id,
                operation: operation.to_string(),
                target: target.to_string(),
                stage,
                message,
                recovery_hint,
                can_cancel: stage.can_cancel_local(),
                started_at,
                updated_at: Utc::now(),
            },
            cancel_token,
        });
    }

    /// Claim the single-flight update/rollback lock atomically.
    fn claim(
        &self,
        request_id: String,
        operation: &str,
        target: &str,
        initial_stage: Stage,
        initial_message: &str,
    ) -> Option<CancellationToken> {
        let mut slot = self.active.lock().unwrap_or_else(|e| e.into_inner());
        if slot
            .as_ref()
            .is_some_and(|op| !op.progress.stage.is_terminal())
        {
            return None;
        }
        if self.managed.mode == ManagedMode::Systemd
            && (self.managed.request_path().exists()
                || read_status(&self.managed).is_some_and(|st| st.in_progress))
        {
            return None;
        }
        let token = CancellationToken::new();
        let now = Utc::now();
        *slot = Some(ActiveOperation {
            progress: Progress {
                request_id: Some(request_id),
                operation: operation.to_string(),
                target: target.to_string(),
                stage: initial_stage,
                message: initial_message.to_string(),
                recovery_hint: None,
                can_cancel: initial_stage.can_cancel_local(),
                started_at: now,
                updated_at: now,
            },
            cancel_token: Some(token.clone()),
        });
        Some(token)
    }

    /// Reconcile a finished managed helper status file into `updates.history` once per request ID.
    pub async fn reconcile_managed_status(&self, db: &Database) {
        if self.managed.mode != ManagedMode::Systemd {
            return;
        }
        let Some(helper) = read_status(&self.managed) else {
            return;
        };
        if !helper.is_terminal() {
            return;
        }
        reconcile_terminal_managed_status(db, &helper).await;
    }

    /// Ask GitHub for releases, verify signed manifests against the out-of-band pinned trust
    /// store, persist verified releases + anti-rollback watermarks, and notify admins ONLY for
    /// cryptographically verified releases.
    pub async fn check(&self, manual: bool) -> Result<()> {
        let _guard = self.check_lock.lock().await;
        let db = self.db().await.context("database service not available")?;
        let now = Utc::now();
        let mut record = load_record(&db).await;
        if record.repository.as_deref() != Some(self.repository.as_str()) {
            record = CheckRecord {
                repository: Some(self.repository.clone()),
                notified: record.notified,
                recorded_requests: record.recorded_requests,
                ..Default::default()
            };
        }

        // Fail closed without valid pinned verification keys before talking to GitHub or advertising.
        let (trust_opt, trust_summary) = inspect_trust(&self.trust_keys_file, now);
        let Some(trust) = trust_opt else {
            let message = trust_summary.error.unwrap_or_else(|| {
                "Update verification trust keys are not provisioned; refusing to check or advertise releases.".to_string()
            });
            record.last_checked_at = Some(now.to_rfc3339());
            record.last_error = Some(message.clone());
            record.catalogue.newest_stable = None;
            record.catalogue.newest_any = None;
            save_record(&db, &record).await;
            bail!(message);
        };

        if let Some(until) = parse_time(record.wait_until.as_deref()).filter(|until| *until > now) {
            if manual {
                bail!(
                    "GitHub asked Librarian to wait before asking again; try after {}",
                    until.format("%H:%M UTC")
                );
            }
            return Ok(());
        }
        if manual
            && parse_time(record.last_checked_at.as_deref())
                .is_some_and(|at| now - at < MANUAL_CHECK_GAP)
            && record.last_error.is_none()
        {
            return Ok(());
        }
        let etag = (record.catalogue != Catalogue::default())
            .then(|| record.etag.clone())
            .flatten();
        let outcome = github::fetch_releases(&self.repository, etag.as_deref()).await;
        record.last_checked_at = Some(now.to_rfc3339());
        let running = running_version();
        let (active_channel, _) = channel(&db, &running).await;

        let result = match outcome {
            Ok(FetchOutcome::NotModified { wait_until }) => {
                // Re-validate cached verified releases for expiry against current clock.
                if let Some(ref rel) = record.catalogue.newest_stable
                    && is_cached_manifest_expired(rel, now)
                {
                    record.catalogue.newest_stable = None;
                }
                if let Some(ref rel) = record.catalogue.newest_any
                    && is_cached_manifest_expired(rel, now)
                {
                    record.catalogue.newest_any = None;
                }
                record.last_error = None;
                record.wait_until = wait_until.map(|at| at.to_rfc3339());
                Ok(())
            }
            Ok(FetchOutcome::Fresh {
                releases,
                etag,
                wait_until,
            }) => {
                let raw_catalogue = github::catalogue(&releases, &self.repository);
                let mut verified_catalogue = Catalogue {
                    newest_stable: None,
                    newest_any: None,
                    newest_tv: raw_catalogue.newest_tv,
                };
                let mut active_error: Option<String> = None;

                if let Some(candidate) = raw_catalogue.newest_stable {
                    match self
                        .verify_candidate_from_github(
                            &trust,
                            &candidate,
                            Channel::Stable,
                            &running,
                            now,
                            &mut record.rollback_state,
                        )
                        .await
                    {
                        Ok(verified_release) => {
                            verified_catalogue.newest_stable = Some(verified_release);
                        }
                        Err(error) => {
                            let detail = format!(
                                "Rejected unverified stable release {}: {error:#}",
                                candidate.tag
                            );
                            warn!(tag = %candidate.tag, error = %detail, "Updates: {detail}");
                            if active_channel == Channel::Stable {
                                active_error = Some(detail);
                            }
                        }
                    }
                }

                if let Some(candidate) = raw_catalogue.newest_any {
                    // Reuse verified stable if both channels point to the same tag.
                    if verified_catalogue
                        .newest_stable
                        .as_ref()
                        .is_some_and(|stable| stable.tag == candidate.tag)
                    {
                        verified_catalogue.newest_any = verified_catalogue.newest_stable.clone();
                    } else {
                        match self
                            .verify_candidate_from_github(
                                &trust,
                                &candidate,
                                Channel::Dev,
                                &running,
                                now,
                                &mut record.rollback_state,
                            )
                            .await
                        {
                            Ok(verified_release) => {
                                verified_catalogue.newest_any = Some(verified_release);
                            }
                            Err(error) => {
                                let detail = format!(
                                    "Rejected unverified dev release {}: {error:#}",
                                    candidate.tag
                                );
                                warn!(tag = %candidate.tag, error = %detail, "Updates: {detail}");
                                if active_channel == Channel::Dev {
                                    active_error = Some(detail);
                                }
                            }
                        }
                    }
                }

                record.catalogue = verified_catalogue;
                record.etag = etag;
                record.wait_until = wait_until.map(|at| at.to_rfc3339());
                if let Some(err) = active_error {
                    record.last_error = Some(err.clone());
                    Err(anyhow!(err))
                } else {
                    record.last_error = None;
                    Ok(())
                }
            }
            Ok(FetchOutcome::RateLimited { until }) => {
                record.wait_until = Some(until.to_rfc3339());
                let message = format!(
                    "GitHub's rate limit was reached; Librarian asks again after {}",
                    until.format("%H:%M UTC")
                );
                record.last_error = Some(message.clone());
                Err(anyhow!(message))
            }
            Err(error) => {
                record.last_error = Some(format!("{error:#}"));
                Err(error)
            }
        };

        self.announce(&db, &mut record).await;
        save_record(&db, &record).await;
        result
    }

    async fn verify_candidate_from_github(
        &self,
        trust: &TrustStore,
        candidate: &ReleaseInfo,
        expected_channel: Channel,
        running: &Version,
        now: DateTime<Utc>,
        rollback_state: &mut RollbackState,
    ) -> Result<ReleaseInfo> {
        let (archive, manifest_asset, sig_asset) =
            github::installable(candidate, self.facts.os, self.facts.arch)
                .map_err(anyhow::Error::msg)?;
        let raw_manifest =
            github::download_small(&manifest_asset.url, &self.repository, MANIFEST_SIZE_CAP)
                .await
                .context("Could not download release manifest")?;
        let raw_signature =
            github::download_small(&sig_asset.url, &self.repository, SIGNATURE_SIZE_CAP)
                .await
                .context("Could not download release manifest signature")?;

        verify_and_attach_candidate(
            trust,
            candidate,
            archive,
            &raw_manifest,
            &raw_signature,
            &self.repository,
            &self.facts.platform(),
            expected_channel,
            running,
            now,
            rollback_state,
        )
    }

    async fn announce(&self, db: &Database, record: &mut CheckRecord) {
        let running = running_version();
        let (channel, _) = channel(db, &running).await;
        // Only advertise releases that passed cryptographic verification.
        let latest = record
            .catalogue
            .newest(channel)
            .filter(|release| release.verified.is_some())
            .cloned();
        notify::resolve_outdated(
            db,
            &running,
            latest.as_ref().and_then(ReleaseInfo::semver).as_ref(),
        )
        .await;
        let Some(due) = notify::version_to_announce(latest.as_ref(), &running, &record.notified)
        else {
            return;
        };
        let blocked = self.why_not(due);
        if notify::announce(db, due, &running, blocked.as_deref()).await {
            notify::remember(&mut record.notified, &due.version);
        }
    }

    /// Why this install can't execute a managed upgrade to `release`, or `None`.
    fn why_not(&self, release: &ReleaseInfo) -> Option<String> {
        if let Some(blocked) = version::self_upgrade_block(&self.facts, self.managed.mode) {
            return Some(format!("{} {}", blocked.reason, blocked.instead));
        }
        if let Some(reason) = self.managed_safety_problem() {
            return Some(reason);
        }
        if release.verified.is_none() {
            return Some(
                "This release has not passed pinned-key signature verification.".to_string(),
            );
        }
        if is_cached_manifest_expired(release, Utc::now()) {
            return Some(
                "The signed release metadata has expired; press Check now to refresh.".to_string(),
            );
        }
        github::installable(release, self.facts.os, self.facts.arch).err()
    }

    fn managed_safety_problem(&self) -> Option<String> {
        if self.managed.mode != ManagedMode::Systemd {
            return None;
        }
        #[cfg(test)]
        if self.managed.allow_writable_exe_in_tests {
            return managed::ensure_handoff_ready(&self.managed)
                .err()
                .map(|e| format!("{e:#}"));
        }
        if let Some(exe) = self.facts.exe_path.as_ref()
            && executable_is_writable(exe)
        {
            return Some(format!(
                "Application executable {} is writable by the service user. Managed updates require a root-owned read-only install under /opt/librarian (see docs/signed-updates.md).",
                exe.display()
            ));
        }
        managed::ensure_handoff_ready(&self.managed)
            .err()
            .map(|e| format!("{e:#}"))
    }

    pub async fn status(&self) -> Result<Status> {
        let db = self.db().await.context("database service not available")?;
        self.reconcile_managed_status(&db).await;
        let now = Utc::now();
        let running = running_version();
        let record = load_record(&db).await;
        let (channel, channel_is_default) = channel(&db, &running).await;
        let (_, trust) = inspect_trust(&self.trust_keys_file, now);

        // Fail closed: never expose a cached release as verified/available if trust is broken or
        // the signed manifest has expired.
        let latest = if trust.configured {
            record
                .catalogue
                .newest(channel)
                .filter(|release| {
                    release.verified.is_some() && !is_cached_manifest_expired(release, now)
                })
                .cloned()
        } else {
            None
        };

        let update_available = latest
            .as_ref()
            .and_then(ReleaseInfo::semver)
            .is_some_and(|version| version > running);
        let blocked = version::self_upgrade_block(&self.facts, self.managed.mode);
        let managed_problem = if blocked.is_none() {
            self.managed_safety_problem()
        } else {
            None
        };
        let not_installable = if !trust.configured {
            trust.error.clone()
        } else if let Some(problem) = managed_problem.clone() {
            Some(problem)
        } else {
            match (&latest, update_available, &blocked) {
                (Some(release), true, None) => {
                    github::installable(release, self.facts.os, self.facts.arch).err()
                }
                _ => None,
            }
        };

        let progress = self.effective_progress();
        let busy = progress.as_ref().is_some_and(|p| !p.stage.is_terminal()) || self.is_busy();
        let previous_version = if self.managed.mode == ManagedMode::Systemd {
            previous_installed_version(&self.managed.release_prefix).or_else(|| {
                read_status(&self.managed)
                    .and_then(|st| st.previous_release)
                    .filter(|v| v != &running.to_string())
            })
        } else {
            None
        };
        let can_rollback = self.managed.mode == ManagedMode::Systemd
            && blocked.is_none()
            && managed_problem.is_none()
            && previous_version.is_some()
            && !busy;
        let can_cancel = progress.as_ref().is_some_and(|p| p.can_cancel);
        let recovery_hint = progress.as_ref().and_then(|p| p.recovery_hint.clone());

        let next_check_at = if auto_check(&db).await {
            let scheduled = *self.next_check_at.lock().unwrap_or_else(|e| e.into_inner());
            let wait = parse_time(record.wait_until.as_deref());
            scheduled
                .map(|at| wait.map_or(at, |wait| at.max(wait)))
                .map(|at| at.to_rfc3339())
        } else {
            None
        };
        let current_version = if self.managed.mode == ManagedMode::Systemd {
            current_installed_version(&self.managed.release_prefix)
                .filter(|v| v == &running.to_string())
                .unwrap_or_else(|| running.to_string())
        } else {
            running.to_string()
        };

        Ok(Status {
            current_version,
            build_kind: self.facts.kind().as_str(),
            platform: self.facts.platform(),
            repository: self.repository.clone(),
            channel,
            channel_is_default,
            auto_check: auto_check(&db).await,
            trust,
            managed_mode: self.managed.mode,
            last_checked_at: record.last_checked_at.clone(),
            last_error: record.last_error.clone(),
            next_check_at,
            latest,
            update_available,
            not_installable,
            blocked,
            progress,
            previous_version,
            can_rollback,
            can_cancel,
            recovery_hint,
            history: load_history(&db).await,
            tv_app: record.catalogue.newest_tv.clone(),
        })
    }

    /// Validate that an upgrade step-up challenge may begin for `(version, manifest_sha256)`.
    pub async fn validate_upgrade_target(
        &self,
        version: &str,
        manifest_sha256: &str,
    ) -> Result<(ReleaseInfo, Channel)> {
        let status = self.status().await?;
        if !status.trust.configured {
            bail!(
                "{}",
                status.trust.error.unwrap_or_else(|| {
                    "Update verification trust keys are not provisioned.".to_string()
                })
            );
        }
        if let Some(blocked) = &status.blocked {
            bail!("{} {}", blocked.reason, blocked.instead);
        }
        if let Some(reason) = &status.not_installable {
            bail!("{reason}");
        }
        if self.is_busy() {
            bail!("An update or rollback is already in progress");
        }
        let release = status
            .latest
            .clone()
            .context("No verified release is available; check for updates first")?;
        let verified = release
            .verified
            .as_ref()
            .context("The release has not passed signed manifest verification")?;
        let normalized_version = version.trim().trim_start_matches('v');
        if release.version != normalized_version {
            bail!(
                "{normalized_version} is not the newest verified release on the {} channel ({} is); check again",
                status.channel.as_str(),
                release.version
            );
        }
        if !verified
            .manifest_sha256
            .eq_ignore_ascii_case(manifest_sha256.trim())
        {
            bail!(
                "The release manifest digest for {} has changed; refresh Settings › Updates and verify again",
                release.version
            );
        }
        if !status.update_available {
            bail!("This server already runs {}", status.current_version);
        }
        Ok((release, status.channel))
    }

    /// Validate that a rollback step-up challenge may begin for `target_version`.
    pub async fn validate_rollback_target(&self, target_version: &str) -> Result<String> {
        let status = self.status().await?;
        if self.managed.mode != ManagedMode::Systemd {
            bail!("Managed rollback is only available on managed systemd installations");
        }
        if let Some(blocked) = &status.blocked {
            bail!("{} {}", blocked.reason, blocked.instead);
        }
        if let Some(problem) = self.managed_safety_problem() {
            bail!("{problem}");
        }
        if self.is_busy() {
            bail!("An update or rollback is already in progress");
        }
        let previous = status
            .previous_version
            .context("No previous release is installed to roll back to")?;
        let requested = target_version.trim().trim_start_matches('v');
        if previous != requested {
            bail!(
                "Rollback target '{requested}' does not match the installed previous release '{previous}'"
            );
        }
        Ok(previous)
    }

    /// Start an admin+2FA-approved managed upgrade to the exact verified release.
    pub async fn start_upgrade(
        self: &Arc<Self>,
        version: &str,
        manifest_sha256: &str,
        by: &str,
    ) -> Result<()> {
        let (release, active_channel) = self
            .validate_upgrade_target(version, manifest_sha256)
            .await?;
        let request_id = new_request_id();
        let Some(cancel_token) = self.claim(
            request_id.clone(),
            "upgrade",
            &release.version,
            Stage::Downloading,
            "Starting verified release download",
        ) else {
            bail!("An update or rollback is already in progress");
        };

        let updater = self.clone();
        let by = by.to_string();
        let expected_sha = manifest_sha256.trim().to_ascii_lowercase();
        tokio::spawn(async move {
            let target = release.version.clone();
            if let Err(error) = updater
                .run_managed_upgrade(
                    &request_id,
                    &release,
                    active_channel,
                    &expected_sha,
                    &by,
                    &cancel_token,
                )
                .await
            {
                let cancelled = cancel_token.is_cancelled();
                let detail = format!("{error:#}");
                let (stage, outcome) = if cancelled {
                    (Stage::Cancelled, "cancelled")
                } else {
                    error!(
                        target_version = %target,
                        request_id = %request_id,
                        error = %detail,
                        "Updates: staging upgrade to {target} failed: {detail}"
                    );
                    (Stage::Failed, "failed")
                };
                managed::cleanup_staging(&updater.managed);
                updater.set_progress(
                    Some(request_id.clone()),
                    "upgrade",
                    &target,
                    stage,
                    if cancelled {
                        "Upgrade cancelled before switching releases. Nothing was changed."
                            .to_string()
                    } else {
                        detail.clone()
                    },
                    if cancelled {
                        None
                    } else {
                        Some("No release was switched. Review the error above and check trust keys or connectivity before retrying.".to_string())
                    },
                );
                if let Some(db) = updater.db().await {
                    record_history(
                        &db,
                        UpgradeRecord {
                            from: running_version().to_string(),
                            to: target,
                            at: Utc::now().to_rfc3339(),
                            by,
                            outcome: outcome.to_string(),
                            detail: Some(detail),
                            backup_snapshot_id: None,
                            request_id: Some(request_id),
                            operation: "upgrade".to_string(),
                        },
                    )
                    .await;
                }
            }
        });
        Ok(())
    }

    async fn run_managed_upgrade(
        &self,
        request_id: &str,
        release: &ReleaseInfo,
        active_channel: Channel,
        expected_manifest_sha256: &str,
        by: &str,
        cancel: &CancellationToken,
    ) -> Result<()> {
        let target = release.version.as_str();
        let now = Utc::now();
        let trust = load_trust_store(&self.trust_keys_file)?;
        let (archive_asset, manifest_asset, sig_asset) =
            github::installable(release, self.facts.os, self.facts.arch)
                .map_err(anyhow::Error::msg)?;

        self.set_progress(
            Some(request_id.to_string()),
            "upgrade",
            target,
            Stage::Verifying,
            "Downloading and verifying signed release metadata",
            None,
        );
        if cancel.is_cancelled() {
            bail!("Upgrade cancelled");
        }
        let raw_manifest =
            github::download_small(&manifest_asset.url, &self.repository, MANIFEST_SIZE_CAP)
                .await
                .context("Could not download release manifest")?;
        let raw_signature =
            github::download_small(&sig_asset.url, &self.repository, SIGNATURE_SIZE_CAP)
                .await
                .context("Could not download release manifest signature")?;

        let db = self.db().await.context("database service not available")?;
        let record = load_record(&db).await;
        let running = running_version();
        let params = VerifyParams {
            repository: &self.repository,
            platform: &self.facts.platform(),
            expected_channel: Some(active_channel),
            expected_tag: Some(&release.tag),
            expected_version: Some(target),
            expected_manifest_sha256: Some(expected_manifest_sha256),
            running_version: Some(&running),
            require_newer_than_running: true,
            now,
        };
        let verified = verify_manifest_bytes(
            &trust,
            &raw_manifest,
            &raw_signature,
            &params,
            Some(&record.rollback_state),
        )?;
        if verified.artifact.name != archive_asset.name
            || verified.artifact.size != archive_asset.size
        {
            bail!(
                "GitHub asset metadata for {} does not match the signed manifest",
                archive_asset.name
            );
        }

        self.set_progress(
            Some(request_id.to_string()),
            "upgrade",
            target,
            Stage::Downloading,
            format!(
                "Downloading {} ({} MB)",
                verified.artifact.name,
                verified.artifact.size.div_ceil(1024 * 1024)
            ),
            None,
        );
        let staging_dir = self.managed.staging_dir();
        let _ = tokio::fs::remove_dir_all(&staging_dir).await;
        tokio::fs::create_dir_all(&staging_dir)
            .await
            .with_context(|| format!("Could not create {}", staging_dir.display()))?;
        let staged_archive = staging_dir.join("archive.tar.gz");
        let downloaded_sha = github::download_to_file_cancellable(
            &archive_asset.url,
            &self.repository,
            verified.artifact.size,
            github::ARCHIVE_SIZE_CAP,
            &staged_archive,
            Some(cancel),
        )
        .await
        .with_context(|| format!("Could not download {}", verified.artifact.name))?;

        if cancel.is_cancelled() {
            bail!("Upgrade cancelled");
        }
        self.set_progress(
            Some(request_id.to_string()),
            "upgrade",
            target,
            Stage::Verifying,
            "Verifying exact archive bytes against the signed release manifest",
            None,
        );
        if !downloaded_sha.eq_ignore_ascii_case(&verified.artifact.sha256) {
            bail!(
                "Downloaded archive SHA-256 ({downloaded_sha}) does not match signed digest ({})",
                verified.artifact.sha256
            );
        }
        let staged_clone = staged_archive.clone();
        let artifact_clone = verified.artifact.clone();
        tokio::task::spawn_blocking(move || verify_archive_file(&staged_clone, &artifact_clone))
            .await
            .context("archive verification panicked")??;

        if cancel.is_cancelled() {
            bail!("Upgrade cancelled");
        }
        self.set_progress(
            Some(request_id.to_string()),
            "upgrade",
            target,
            Stage::Staging,
            "Handing verified release off to the managed systemd updater",
            None,
        );
        let request = ManagedRequest {
            schema_version: MANAGED_SCHEMA_VERSION,
            request_id: request_id.to_string(),
            operation: "upgrade".to_string(),
            target_version: verified.manifest.version.clone(),
            requested_by: by.to_string(),
            requested_at: Utc::now().to_rfc3339(),
            channel: Some(verified.channel.as_str().to_string()),
            manifest_sha256: Some(verified.manifest_sha256.clone()),
            artifact_name: Some(verified.artifact.name.clone()),
            artifact_sha256: Some(verified.artifact.sha256.clone()),
            artifact_size: Some(verified.artifact.size),
        };
        let managed_cfg = self.managed.clone();
        let manifest_bytes = verified.raw_manifest.clone();
        let sig_bytes = verified.raw_signature.clone();
        tokio::task::spawn_blocking(move || {
            write_upgrade_handoff(
                &managed_cfg,
                &request,
                &manifest_bytes,
                &sig_bytes,
                &staged_archive,
            )
        })
        .await
        .context("handoff write panicked")??;
        managed::cleanup_staging(&self.managed);

        self.set_progress(
            Some(request_id.to_string()),
            "upgrade",
            target,
            Stage::HandedOff,
            format!(
                "Queued for managed systemd updater: independently verifying, backing up, switching to {target}, and health-checking."
            ),
            None,
        );
        Ok(())
    }

    /// Start an admin+2FA-approved managed rollback to the installed `previous` release.
    pub async fn start_rollback(self: &Arc<Self>, target_version: &str, by: &str) -> Result<()> {
        let previous = self.validate_rollback_target(target_version).await?;
        let request_id = new_request_id();
        let Some(_cancel_token) = self.claim(
            request_id.clone(),
            "rollback",
            &previous,
            Stage::HandedOff,
            "Queued rollback for the managed systemd updater",
        ) else {
            bail!("An update or rollback is already in progress");
        };
        let request = ManagedRequest {
            schema_version: MANAGED_SCHEMA_VERSION,
            request_id: request_id.clone(),
            operation: "rollback".to_string(),
            target_version: previous.clone(),
            requested_by: by.to_string(),
            requested_at: Utc::now().to_rfc3339(),
            channel: None,
            manifest_sha256: None,
            artifact_name: None,
            artifact_sha256: None,
            artifact_size: None,
        };
        if let Err(error) = write_rollback_handoff(&self.managed, &request) {
            self.set_progress(
                Some(request_id),
                "rollback",
                &previous,
                Stage::Failed,
                format!("{error:#}"),
                Some("No release was switched.".to_string()),
            );
            return Err(error);
        }
        self.set_progress(
            Some(request_id),
            "rollback",
            &previous,
            Stage::HandedOff,
            format!("Queued rollback to {previous} for the managed systemd updater."),
            None,
        );
        Ok(())
    }

    /// Cancel an in-progress update before the managed helper begins switching releases.
    pub async fn cancel_upgrade(&self) -> Result<()> {
        let (request_id, stage, token) = {
            let slot = self.active.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(op) = slot.as_ref()
                && !op.progress.stage.is_terminal()
            {
                (
                    op.progress.request_id.clone(),
                    op.progress.stage,
                    op.cancel_token.clone(),
                )
            } else if self.managed.mode == ManagedMode::Systemd
                && let Some(helper) = read_status(&self.managed)
                && helper.in_progress
            {
                (
                    Some(helper.request_id.clone()),
                    Stage::parse(&helper.stage),
                    None,
                )
            } else {
                bail!("No update or rollback is currently in progress");
            }
        };

        if matches!(
            stage,
            Stage::Downloading | Stage::Verifying | Stage::Staging
        ) {
            if let Some(token) = token {
                token.cancel();
            }
            managed::cleanup_staging(&self.managed);
            return Ok(());
        }

        if stage == Stage::HandedOff {
            let Some(req_id) = request_id else {
                bail!("Cannot cancel: missing managed request identifier");
            };
            if self.managed.mode == ManagedMode::Systemd {
                if let Some(helper) = read_status(&self.managed)
                    && helper.request_id == req_id
                    && !helper.can_cancel_in_helper()
                {
                    bail!(
                        "The managed updater has already reached '{}' and cannot be cancelled safely",
                        helper.stage
                    );
                }
                write_cancel_marker(&self.managed, &req_id, Utc::now())?;
                return Ok(());
            }
        }

        bail!(
            "The managed updater is already in '{}' and cannot be cancelled safely",
            stage.as_str()
        )
    }
}

fn progress_from_managed(status: &ManagedStatus) -> Progress {
    let stage = Stage::parse(&status.stage);
    Progress {
        request_id: Some(status.request_id.clone()),
        operation: status.operation.clone(),
        target: status.target_version.clone(),
        stage,
        message: status.message.clone(),
        recovery_hint: status.recovery_hint.clone(),
        can_cancel: status.can_cancel_in_helper(),
        started_at: parse_time(Some(&status.started_at)).unwrap_or_else(Utc::now),
        updated_at: parse_time(Some(&status.updated_at)).unwrap_or_else(Utc::now),
    }
}

fn is_cached_manifest_expired(release: &ReleaseInfo, now: DateTime<Utc>) -> bool {
    let Some(verified) = &release.verified else {
        return true;
    };
    parse_time(Some(&verified.manifest_expires_at)).is_none_or(|exp| now >= exp)
}

#[allow(clippy::too_many_arguments)]
pub fn verify_and_attach_candidate(
    trust: &TrustStore,
    candidate: &ReleaseInfo,
    archive: &github::AssetInfo,
    raw_manifest: &[u8],
    raw_signature: &[u8],
    repository: &str,
    platform: &str,
    expected_channel: Channel,
    running: &Version,
    now: DateTime<Utc>,
    rollback_state: &mut RollbackState,
) -> Result<ReleaseInfo> {
    let params = VerifyParams {
        repository,
        platform,
        expected_channel: Some(expected_channel),
        expected_tag: Some(&candidate.tag),
        expected_version: Some(&candidate.version),
        expected_manifest_sha256: None,
        running_version: Some(running),
        require_newer_than_running: false,
        now,
    };
    let verified = verify_manifest_bytes(
        trust,
        raw_manifest,
        raw_signature,
        &params,
        Some(rollback_state),
    )?;
    if verified.artifact.name != archive.name || verified.artifact.size != archive.size {
        bail!(
            "GitHub release asset '{}' ({} bytes) does not match signed manifest artifact '{}' ({} bytes)",
            archive.name,
            archive.size,
            verified.artifact.name,
            verified.artifact.size
        );
    }
    advance_watermark(rollback_state, &verified, expected_channel)?;
    let mut accepted = candidate.clone();
    accepted.verified = Some(VerifiedReleaseMetadata {
        manifest_sha256: verified.manifest_sha256,
        signing_key_id: verified.signing_key_id,
        manifest_sequence: verified.manifest.sequence,
        manifest_issued_at: verified.manifest.issued_at,
        manifest_expires_at: verified.manifest.expires_at,
        signed_channel: verified.manifest.channel,
        artifact_name: verified.artifact.name,
        artifact_size: verified.artifact.size,
        artifact_sha256: verified.artifact.sha256,
    });
    Ok(accepted)
}

// ===========================================================================
// Lifecycle hooks (kept compatible with lib.rs)
// ===========================================================================

static RESTART_NOTIFY: OnceLock<tokio::sync::Notify> = OnceLock::new();
static READY: AtomicBool = AtomicBool::new(false);

fn restart_notify() -> &'static tokio::sync::Notify {
    RESTART_NOTIFY.get_or_init(tokio::sync::Notify::new)
}

/// Resolves only if an in-process restart were ever requested (managed systemd restarts externally).
pub async fn restart_requested() {
    restart_notify().notified().await;
}

/// Kept for lifecycle compatibility; managed installs never exec/replace themselves in process.
pub fn restart_if_requested() {}

/// Server invocations only: offline commands and `--version` must not count as a server start.
pub fn is_server_invocation(args: &[String]) -> bool {
    !args.iter().any(|arg| {
        matches!(
            arg.as_str(),
            "backup" | "schema" | "credentials" | "repair" | "update" | "--version" | "-V"
        )
    })
}

/// Process start hook. Managed systemd installs never mutate binaries on process start.
pub fn on_process_start() {}

/// The server is listening: reconcile any completed or rolled-back managed update status into
/// `updates.history` and notify admins.
pub async fn mark_ready(db: &Database) {
    READY.store(true, Ordering::Release);
    let managed = ManagedConfig::from_env();
    if managed.mode != ManagedMode::Systemd {
        return;
    }
    if let Some(updater) = updater() {
        updater.reconcile_managed_status(db).await;
    } else if let Some(helper) = read_status(&managed)
        && helper.is_terminal()
    {
        // `mark_ready` is called right before `updates::start`: reconcile directly with `db`.
        reconcile_terminal_managed_status(db, &helper).await;
    }
}

async fn reconcile_terminal_managed_status(db: &Database, helper: &ManagedStatus) {
    let mut record = load_record(db).await;
    if record
        .recorded_requests
        .iter()
        .any(|id| id == &helper.request_id)
    {
        return;
    }
    let outcome = match helper.stage.as_str() {
        "completed" => "upgraded",
        "rolled_back" => "rolled_back",
        "cancelled" => "cancelled",
        "interrupted" => "interrupted",
        _ => "failed",
    };
    let detail = match (&helper.message, &helper.recovery_hint) {
        (msg, Some(hint)) if !hint.is_empty() => Some(format!("{msg} {hint}")),
        (msg, _) if outcome != "upgraded" => Some(msg.clone()),
        _ => None,
    };
    let from = helper
        .from_version
        .clone()
        .unwrap_or_else(|| running_version().to_string());
    let by = helper
        .requested_by
        .clone()
        .unwrap_or_else(|| "admin".to_string());
    let at = helper
        .finished_at
        .clone()
        .unwrap_or_else(|| helper.updated_at.clone());
    record_history(
        db,
        UpgradeRecord {
            from: from.clone(),
            to: helper.target_version.clone(),
            at,
            by: by.clone(),
            outcome: outcome.to_string(),
            detail: detail.clone(),
            backup_snapshot_id: helper.backup_snapshot_id.clone(),
            request_id: Some(helper.request_id.clone()),
            operation: helper.operation.clone(),
        },
    )
    .await;
    record
        .recorded_requests
        .push_back(helper.request_id.clone());
    while record.recorded_requests.len() > RECORDED_REQUEST_LIMIT {
        record.recorded_requests.pop_front();
    }
    save_record(db, &record).await;
    notify::resolve_outdated(db, &running_version(), None).await;
    match outcome {
        "upgraded" => {
            notify::tell_admins(
                db,
                "SUCCESS",
                &format!("Librarian was upgraded to {}", helper.target_version),
                &format!(
                    "{by} upgraded this server from {from} to {} via the managed systemd installer.",
                    helper.target_version
                ),
            )
            .await;
        }
        "rolled_back" => {
            notify::tell_admins(
                db,
                "WARNING",
                &format!("Librarian {} was rolled back", helper.target_version),
                detail.as_deref().unwrap_or(&helper.message),
            )
            .await;
        }
        "failed" | "interrupted" => {
            notify::tell_admins(
                db,
                "ERROR",
                &format!(
                    "Managed {} for Librarian {} did not complete",
                    helper.operation, helper.target_version
                ),
                detail.as_deref().unwrap_or(&helper.message),
            )
            .await;
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::DatabaseServiceConfig;
    use crate::services::updates::github::AssetInfo;
    use crate::services::updates::manifest::{
        MANIFEST_ASSET, MANIFEST_SIG_ASSET, ReleaseManifest, SCHEMA_VERSION, SignedArtifact,
        generate_signing_keypair, sign_manifest_bytes,
    };

    async fn test_manager(temp: &tempfile::TempDir) -> Arc<ServicesManager> {
        ServicesManager::builder()
            .add_service(DatabaseServiceConfig {
                database_url: format!("sqlite://{}", temp.path().join("updates.db").display()),
                connect_timeout: Duration::from_secs(5),
            })
            .start()
            .await
            .unwrap()
    }

    fn release_facts(exe: PathBuf) -> BuildFacts {
        BuildFacts {
            debug_assertions: false,
            dev_env: false,
            in_docker: false,
            embeds_web: true,
            exe_path: Some(exe),
            os: "linux",
            arch: "x86_64",
            tui: false,
        }
    }

    fn signed_fixture(
        version: &str,
        channel: &str,
        sequence: u64,
        archive_bytes: &[u8],
        priv_key: &manifest::SigningKeyFile,
    ) -> (ReleaseInfo, Vec<u8>, Vec<u8>) {
        let now = Utc::now();
        let tag = format!("v{version}");
        let name = format!("librarian-{version}-linux-x86_64.tar.gz");
        let manifest = ReleaseManifest {
            schema_version: SCHEMA_VERSION,
            repository: github::DEFAULT_REPOSITORY.to_string(),
            tag: tag.clone(),
            version: version.to_string(),
            channel: channel.to_string(),
            sequence,
            issued_at: (now - chrono::Duration::minutes(5)).to_rfc3339(),
            expires_at: (now + chrono::Duration::days(30)).to_rfc3339(),
            artifacts: vec![SignedArtifact {
                platform: "linux-x86_64".to_string(),
                name: name.clone(),
                size: archive_bytes.len() as u64,
                sha256: github::sha256_hex(archive_bytes),
            }],
        };
        let raw_manifest = serde_json::to_vec_pretty(&manifest).unwrap();
        let envelope = sign_manifest_bytes(&raw_manifest, std::slice::from_ref(priv_key)).unwrap();
        let raw_sig = serde_json::to_vec_pretty(&envelope).unwrap();
        let release = ReleaseInfo {
            tag: tag.clone(),
            version: version.to_string(),
            name: Some(tag.clone()),
            published_at: Some(now.to_rfc3339()),
            url: format!(
                "https://github.com/{}/releases/tag/{tag}",
                github::DEFAULT_REPOSITORY
            ),
            notes: Some("Signed release".to_string()),
            prerelease: channel != "stable",
            assets: vec![
                AssetInfo {
                    name: name.clone(),
                    size: archive_bytes.len() as u64,
                    url: format!(
                        "https://github.com/{}/releases/download/{tag}/{name}",
                        github::DEFAULT_REPOSITORY
                    ),
                },
                AssetInfo {
                    name: MANIFEST_ASSET.to_string(),
                    size: raw_manifest.len() as u64,
                    url: format!(
                        "https://github.com/{}/releases/download/{tag}/{MANIFEST_ASSET}",
                        github::DEFAULT_REPOSITORY
                    ),
                },
                AssetInfo {
                    name: MANIFEST_SIG_ASSET.to_string(),
                    size: raw_sig.len() as u64,
                    url: format!(
                        "https://github.com/{}/releases/download/{tag}/{MANIFEST_SIG_ASSET}",
                        github::DEFAULT_REPOSITORY
                    ),
                },
            ],
            verified: None,
        };
        (release, raw_manifest, raw_sig)
    }

    #[test]
    fn offline_commands_and_version_do_not_count_as_starts() {
        let args = |list: &[&str]| list.iter().map(|arg| arg.to_string()).collect::<Vec<_>>();
        assert!(is_server_invocation(&args(&[])));
        assert!(is_server_invocation(&args(&["--server"])));
        assert!(!is_server_invocation(&args(&["--version"])));
        assert!(!is_server_invocation(&args(&["backup", "create"])));
        assert!(!is_server_invocation(&args(&["schema", "plan"])));
        assert!(!is_server_invocation(&args(&["update", "verify-manifest"])));
    }

    #[test]
    fn records_read_back_with_missing_fields() {
        let record: CheckRecord = serde_json::from_str(r#"{"lastCheckedAt":"x"}"#).unwrap();
        assert_eq!(record.last_checked_at.as_deref(), Some("x"));
        assert!(record.notified.is_empty());
        assert_eq!(record.catalogue, Catalogue::default());
    }

    #[tokio::test]
    async fn fails_closed_without_trust_keys_and_hides_cached_releases() {
        let temp = tempfile::tempdir().unwrap();
        let manager = test_manager(&temp).await;
        let exe = temp.path().join("librarian");
        std::fs::write(&exe, b"bin").unwrap();
        let updater = Updater::new_for_tests(
            manager.clone(),
            release_facts(exe),
            github::DEFAULT_REPOSITORY.to_string(),
            temp.path().join("missing-trust-keys.json"),
            ManagedConfig {
                mode: ManagedMode::Systemd,
                handoff_dir: temp.path().join("updates"),
                release_prefix: temp.path().join("opt"),
                allow_writable_exe_in_tests: true,
            },
        );

        let err = updater.check(true).await.unwrap_err();
        assert!(err.to_string().contains("not provisioned"), "{err}");

        let status = updater.status().await.unwrap();
        assert!(!status.trust.configured);
        assert!(status.latest.is_none());
        assert!(!status.can_self_upgrade());
    }

    #[tokio::test]
    async fn refuses_writable_application_executable_in_managed_mode() {
        let temp = tempfile::tempdir().unwrap();
        let manager = test_manager(&temp).await;
        let exe = temp.path().join("librarian");
        std::fs::write(&exe, b"bin").unwrap();

        let (priv_key, pub_key) = generate_signing_keypair("k1", None, None).unwrap();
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

        let updater = Updater::new_for_tests(
            manager.clone(),
            release_facts(exe),
            github::DEFAULT_REPOSITORY.to_string(),
            trust_file,
            ManagedConfig {
                mode: ManagedMode::Systemd,
                handoff_dir: temp.path().join("updates"),
                release_prefix: temp.path().join("opt"),
                allow_writable_exe_in_tests: false,
            },
        );
        let _ = priv_key;
        let status = updater.status().await.unwrap();
        assert!(status.trust.configured);
        assert!(
            status
                .not_installable
                .as_deref()
                .is_some_and(|msg| msg.contains("writable by the service user")),
            "{:?}",
            status.not_installable
        );
        assert!(!status.can_self_upgrade());
        assert!(!status.can_rollback);
    }

    #[tokio::test]
    async fn verifies_candidate_rejects_replay_and_reconciles_managed_outcomes() {
        let temp = tempfile::tempdir().unwrap();
        let manager = test_manager(&temp).await;
        let db = manager.get_database().await.unwrap().pool().clone();
        let (priv_key, pub_key) = generate_signing_keypair("key-1", None, None).unwrap();
        let trust = TrustStore {
            schema_version: SCHEMA_VERSION,
            keys: vec![pub_key],
        };
        let trust_file = temp.path().join("trust.json");
        std::fs::write(&trust_file, serde_json::to_vec(&trust).unwrap()).unwrap();

        let (rel, raw_manifest, raw_sig) =
            signed_fixture("9.0.0", "stable", 900, b"archive-bytes", &priv_key);
        let archive_asset = github::platform_asset(&rel, "linux", "x86_64").unwrap();
        let mut rollback = RollbackState::default();
        let verified = verify_and_attach_candidate(
            &trust,
            &rel,
            archive_asset,
            &raw_manifest,
            &raw_sig,
            github::DEFAULT_REPOSITORY,
            "linux-x86_64",
            Channel::Stable,
            &Version::new(0, 6, 0),
            Utc::now(),
            &mut rollback,
        )
        .unwrap();
        assert!(verified.verified.is_some());

        // Replay of an older release (8.0.0, seq 800) fails after watermark advanced to 9.0.0.
        let (older, older_manifest, older_sig) =
            signed_fixture("8.0.0", "stable", 800, b"older-bytes", &priv_key);
        let older_asset = github::platform_asset(&older, "linux", "x86_64").unwrap();
        assert!(
            verify_and_attach_candidate(
                &trust,
                &older,
                older_asset,
                &older_manifest,
                &older_sig,
                github::DEFAULT_REPOSITORY,
                "linux-x86_64",
                Channel::Stable,
                &Version::new(0, 6, 0),
                Utc::now(),
                &mut rollback,
            )
            .is_err()
        );

        // Reconcile a managed helper rolled_back status once into updates.history.
        let handoff_dir = temp.path().join("updates");
        std::fs::create_dir_all(&handoff_dir).unwrap();
        let helper_status = ManagedStatus {
            schema_version: MANAGED_SCHEMA_VERSION,
            request_id: "req-test-rollback-1".into(),
            operation: "upgrade".into(),
            from_version: Some("0.6.0".into()),
            target_version: "9.0.0".into(),
            requested_by: Some("admin".into()),
            stage: "rolled_back".into(),
            message: "9.0.0 failed /healthz; rolled back to 0.6.0".into(),
            recovery_hint: Some("Inspect journalctl -u librarian".into()),
            backup_snapshot_id: Some("snap-123".into()),
            started_at: Utc::now().to_rfc3339(),
            updated_at: Utc::now().to_rfc3339(),
            finished_at: Some(Utc::now().to_rfc3339()),
            current_release: Some("0.6.0".into()),
            previous_release: Some("9.0.0".into()),
            in_progress: false,
            failed: false,
        };
        std::fs::write(
            handoff_dir.join("status.json"),
            serde_json::to_vec(&helper_status).unwrap(),
        )
        .unwrap();

        let exe = temp.path().join("librarian");
        std::fs::write(&exe, b"bin").unwrap();
        let updater = Updater::new_for_tests(
            manager.clone(),
            release_facts(exe),
            github::DEFAULT_REPOSITORY.to_string(),
            trust_file,
            ManagedConfig {
                mode: ManagedMode::Systemd,
                handoff_dir,
                release_prefix: temp.path().join("opt"),
                allow_writable_exe_in_tests: true,
            },
        );
        updater.reconcile_managed_status(&db).await;
        // Calling twice must not duplicate the history entry.
        updater.reconcile_managed_status(&db).await;
        let history = load_history(&db).await;
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].outcome, "rolled_back");
        assert_eq!(history[0].backup_snapshot_id.as_deref(), Some("snap-123"));
        assert_eq!(
            history[0].request_id.as_deref(),
            Some("req-test-rollback-1")
        );
    }

    #[tokio::test]
    async fn concurrent_rollback_is_refused_and_pre_switch_cancel_writes_marker() {
        let temp = tempfile::tempdir().unwrap();
        let manager = test_manager(&temp).await;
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
        let (_, pub_key) = generate_signing_keypair("key-1", None, None).unwrap();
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
        let exe = temp.path().join("librarian");
        std::fs::write(&exe, b"bin").unwrap();
        let updater = Updater::new_for_tests(
            manager.clone(),
            release_facts(exe),
            github::DEFAULT_REPOSITORY.to_string(),
            trust_file,
            ManagedConfig {
                mode: ManagedMode::Systemd,
                handoff_dir: temp.path().join("updates"),
                release_prefix: opt,
                allow_writable_exe_in_tests: true,
            },
        );

        #[cfg(unix)]
        {
            updater.start_rollback("0.5.0", "admin").await.unwrap();
            // Second concurrent rollback must fail.
            let err = updater.start_rollback("0.5.0", "admin").await.unwrap_err();
            assert!(err.to_string().contains("already in progress"), "{err}");

            // Pre-switch cancel writes cancel.<requestId>.
            updater.cancel_upgrade().await.unwrap();
            let req_id = updater.effective_progress().unwrap().request_id.unwrap();
            assert!(updater.managed.cancel_marker_path(&req_id).is_file());
        }
    }

    #[tokio::test]
    async fn unverified_releases_never_notify_admins_while_verified_releases_do() {
        use crate::graphql::entities::{
            CreateUserInput, Notification, NotificationWhereInput, User,
        };
        let temp = tempfile::tempdir().unwrap();
        let manager = test_manager(&temp).await;
        let db = manager.get_database().await.unwrap().pool().clone();
        User::insert(
            &db,
            CreateUserInput {
                username: "admin".into(),
                email: None,
                password_hash: "hash".into(),
                role: "admin".into(),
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
            },
        )
        .await
        .unwrap();

        let (priv_key, pub_key) = generate_signing_keypair("key-notify", None, None).unwrap();
        let trust = TrustStore {
            schema_version: SCHEMA_VERSION,
            keys: vec![pub_key],
        };
        let trust_file = temp.path().join("trust.json");
        std::fs::write(&trust_file, serde_json::to_vec(&trust).unwrap()).unwrap();
        let exe = temp.path().join("librarian");
        std::fs::write(&exe, b"bin").unwrap();
        let updater = Updater::new_for_tests(
            manager.clone(),
            release_facts(exe),
            github::DEFAULT_REPOSITORY.to_string(),
            trust_file,
            ManagedConfig {
                mode: ManagedMode::Systemd,
                handoff_dir: temp.path().join("updates"),
                release_prefix: temp.path().join("opt"),
                allow_writable_exe_in_tests: true,
            },
        );

        let (unverified, raw_manifest, raw_sig) =
            signed_fixture("9.1.0", "stable", 910, b"archive-bytes", &priv_key);
        let mut record = CheckRecord {
            repository: Some(github::DEFAULT_REPOSITORY.into()),
            catalogue: Catalogue {
                newest_stable: Some(unverified.clone()),
                newest_any: Some(unverified.clone()),
                newest_tv: None,
            },
            ..Default::default()
        };
        // Without `verified` metadata attached, announce MUST NOT notify admins.
        updater.announce(&db, &mut record).await;
        let rows = Notification::query(db.pool())
            .filter(NotificationWhereInput::default())
            .fetch_all()
            .await
            .unwrap();
        assert!(
            rows.is_empty(),
            "unverified release must never notify admins"
        );

        // After full signature verification, announce notifies admins once.
        let archive_asset = github::platform_asset(&unverified, "linux", "x86_64").unwrap();
        let verified = verify_and_attach_candidate(
            &trust,
            &unverified,
            archive_asset,
            &raw_manifest,
            &raw_sig,
            github::DEFAULT_REPOSITORY,
            "linux-x86_64",
            Channel::Stable,
            &Version::new(0, 6, 0),
            Utc::now(),
            &mut record.rollback_state,
        )
        .unwrap();
        record.catalogue.newest_stable = Some(verified.clone());
        record.catalogue.newest_any = Some(verified);
        updater.announce(&db, &mut record).await;
        let rows = Notification::query(db.pool())
            .filter(NotificationWhereInput::default())
            .fetch_all()
            .await
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert!(rows[0].title.contains("9.1.0"));
    }
}
