//! System health: one administrator screen that says what is wrong with the server and where to
//! fix it (design.md "System health").
//!
//! The report brings together signals that already exist elsewhere, read without side effects:
//!
//! - **NAS**: each saved file server's last test or use (`NetworkServer.status`) and each share's
//!   last free-space reading (`StorageVolume`).
//! - **Capacity**: the stored free-space readings (Q146), never a fresh measurement.
//! - **Downloads and sources**: the acquisition readiness report (Q171).
//! - **Scheduler**: the `auto_download.enabled` setting, the service's health and the time of its
//!   last sweep (`auto_download.status`).
//! - **Imports**: the newest completed and failed imports (`Torrent.postProcessStatus`).
//! - **Scans**: running, queued and recently finished `LibraryScanRun`s, with stalls.
//! - **Probes and transcodes**: the library scan and transcode services' own health.
//! - **Backup and restore verification**: the newest snapshot, and the last restore drill recorded
//!   by `librarian backup check --record-for`, trusted only when its seal matches this server's
//!   credential key (`services::restore_verification`).
//!
//! Every check has an explicit state. `Unknown` means nothing has been recorded yet; `Stale`
//! means the last reading is too old to trust; `Unavailable` means the signal could not be read
//! now (a service is not running, a read timed out). Free text that reaches the report is
//! redacted: URLs lose their secrets and any `user:password@` part is removed.
//!
//! Cost is bounded: each area is read with a deadline, every query is limited, and a report is
//! cached for [`CACHE_TTL`]; a forced refresh is honoured at most once per
//! [`MIN_REFRESH_INTERVAL`]. Concurrent requests share one gathering.

use std::collections::HashMap;
use std::future::Future;
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_graphql::{Enum, SimpleObject};
use chrono::{DateTime, Utc};
use graphql_orm::graphql::filters::{DateFilter, StringFilter};
use graphql_orm::graphql::orm::OrderDirection;

use crate::db::Database;
use crate::graphql::entities::{
    AppSetting, AppSettingWhereInput, Library, LibraryScanRun, LibraryScanRunOrderByInput,
    LibraryScanRunWhereInput, NetworkServer, RssFeed, RssFeedWhereInput, Source, StorageVolume,
    Torrent, TorrentWhereInput,
};
use crate::jobs::auto_settings::{AutoDownloadSettings, SETTING_STATUS};
use crate::services::ServicesManager;
use crate::services::acquisition_readiness::{
    self, AcquisitionReadiness, ReadinessArea, ReadinessLevel, SourceFacts,
};
use crate::services::manager::{HealthStatus, ServiceHealth};
use crate::services::restore_verification::{self, RecordStatus};
use crate::services::storage_capacity::human_bytes;

// ===========================================================================
// Settings links
// ===========================================================================

pub const FIX_SHARES: &str = "/settings/network-shares";
pub const FIX_DOWNLOADS: &str = "/settings/downloads";
pub const FIX_SOURCES: &str = "/settings/sources";
pub const FIX_LIBRARIES: &str = "/settings/libraries";
pub const FIX_BACKUP: &str = "/settings/backup";
pub const FIX_LOGS: &str = "/settings/logs";
pub const FIX_ACTIVITY: &str = "/downloads";

/// The settings page of one library: the scoped link for a scan or probe problem.
pub fn library_settings_path(library_id: &str) -> String {
    let id: String = library_id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .collect();
    format!("/libraries/{id}/settings")
}

// ===========================================================================
// Thresholds
// ===========================================================================

/// How long a report is reused before it is gathered again.
pub const CACHE_TTL: Duration = Duration::from_secs(30);
/// A forced refresh sooner than this after the last gathering returns the cached report.
pub const MIN_REFRESH_INTERVAL: Duration = Duration::from_secs(10);
/// Each area must answer within this, or it is reported unavailable.
pub const AREA_TIMEOUT: Duration = Duration::from_secs(8);

/// A file server not tested or used for this long is reported stale.
pub const NAS_STALE_AFTER: chrono::Duration = chrono::Duration::hours(24);
/// Free space is read every 12 minutes; a reading older than this is stale.
pub const CAPACITY_STALE_AFTER: chrono::Duration = chrono::Duration::minutes(40);
/// Slack on top of two scheduler intervals before its last sweep is called stale.
pub const SCHEDULER_SLACK: chrono::Duration = chrono::Duration::minutes(15);
/// A running scan with no progress for this long is stalled.
pub const SCAN_STALL_AFTER: chrono::Duration = chrono::Duration::minutes(15);
/// A queued scan that has not started for this long is stalled.
pub const SCAN_QUEUE_STALL_AFTER: chrono::Duration = chrono::Duration::minutes(60);
/// Imports are looked for in these windows, newest first.
pub const IMPORT_WINDOWS_DAYS: [i64; 3] = [1, 7, 30];
/// A backup older than this is stale.
pub const BACKUP_STALE_AFTER: chrono::Duration = chrono::Duration::days(7);
/// A restore check older than this is stale.
pub const RESTORE_STALE_AFTER: chrono::Duration = chrono::Duration::days(90);
/// The setting where a restore drill records its sealed result (`services::restore_verification`).
pub const SETTING_RESTORE_VERIFICATION: &str = restore_verification::SETTING_KEY;

/// Rows read per query; reports never page further.
const QUERY_LIMIT: i64 = 200;
/// Per-item checks in one area beyond this are folded into one line.
const MAX_ITEM_CHECKS: usize = 12;
/// Free text in a check is cut to this many characters.
const MAX_TEXT: usize = 240;

// ===========================================================================
// Public shapes
// ===========================================================================

/// How one check stands. Ordered from best to worst for [`SystemHealthReport::overall`].
#[derive(Enum, Copy, Clone, Debug, PartialEq, Eq, Hash)]
#[graphql(name = "SystemHealthState")]
pub enum HealthState {
    Healthy,
    /// Nothing has been recorded yet, so there is nothing to judge.
    Unknown,
    /// The last reading is too old to trust.
    Stale,
    /// Works, but something needs attention.
    Warning,
    /// The signal could not be read now.
    Unavailable,
    /// Broken: something does not work until it is fixed.
    Failed,
}

impl HealthState {
    pub fn severity(self) -> u8 {
        match self {
            Self::Healthy => 0,
            Self::Unknown => 1,
            Self::Stale => 2,
            Self::Warning => 3,
            Self::Unavailable => 4,
            Self::Failed => 5,
        }
    }

    pub fn worst(states: impl IntoIterator<Item = Self>) -> Self {
        states
            .into_iter()
            .max_by_key(|state| state.severity())
            .unwrap_or(Self::Unknown)
    }
}

/// What part of the server a check is about.
#[derive(Enum, Copy, Clone, Debug, PartialEq, Eq, Hash)]
#[graphql(name = "SystemHealthArea")]
pub enum HealthArea {
    Nas,
    Capacity,
    Downloads,
    Sources,
    Scheduler,
    Imports,
    Scans,
    Probes,
    Transcodes,
    Backup,
    RestoreVerification,
}

impl HealthArea {
    pub const ALL: [Self; 11] = [
        Self::Nas,
        Self::Capacity,
        Self::Downloads,
        Self::Sources,
        Self::Scheduler,
        Self::Imports,
        Self::Scans,
        Self::Probes,
        Self::Transcodes,
        Self::Backup,
        Self::RestoreVerification,
    ];

    fn noun(self) -> &'static str {
        match self {
            Self::Nas => "Network shares",
            Self::Capacity => "Free space",
            Self::Downloads => "Downloads",
            Self::Sources => "Sources",
            Self::Scheduler => "Automatic downloads",
            Self::Imports => "Imports",
            Self::Scans => "Library scans",
            Self::Probes => "Media analysis",
            Self::Transcodes => "Transcoding",
            Self::Backup => "Backup",
            Self::RestoreVerification => "Restore verification",
        }
    }
}

/// One finding. Never carries a credential, and free text in it is redacted.
#[derive(SimpleObject, Clone, Debug, PartialEq, Eq)]
#[graphql(name = "SystemHealthCheck", rename_fields = "camelCase")]
pub struct HealthCheck {
    pub area: HealthArea,
    pub state: HealthState,
    pub title: String,
    pub detail: Option<String>,
    /// When the signal this check is based on was recorded (RFC 3339), when known.
    pub observed_at: Option<String>,
    /// An app path that fixes it (`/settings/backup`, `/libraries/{id}/settings`).
    pub fix_path: Option<String>,
    pub fix_label: Option<String>,
}

impl HealthCheck {
    pub fn new(area: HealthArea, state: HealthState, title: impl Into<String>) -> Self {
        Self {
            area,
            state,
            title: redact(&title.into()),
            detail: None,
            observed_at: None,
            fix_path: None,
            fix_label: None,
        }
    }

    pub fn with_detail(mut self, detail: impl Into<String>) -> Self {
        let text = redact(&detail.into());
        self.detail = (!text.is_empty()).then_some(text);
        self
    }

    pub fn observed(mut self, at: Option<DateTime<Utc>>) -> Self {
        self.observed_at = at.map(|at| at.to_rfc3339());
        self
    }

    pub fn fix(mut self, path: impl Into<String>, label: &str) -> Self {
        self.fix_path = Some(path.into());
        self.fix_label = Some(label.to_string());
        self
    }
}

/// The whole report.
#[derive(SimpleObject, Clone, Debug)]
#[graphql(name = "SystemHealthReport", rename_fields = "camelCase")]
pub struct SystemHealthReport {
    /// The worst state of any check.
    pub overall: HealthState,
    /// When the signals were read (RFC 3339).
    pub generated_at: String,
    /// The report was reused, not gathered for this request.
    pub from_cache: bool,
    /// Seconds until a forced refresh gathers again; until then it returns this report.
    pub refresh_after_seconds: i32,
    pub checks: Vec<HealthCheck>,
}

impl SystemHealthReport {
    pub fn from_checks(checks: Vec<HealthCheck>, generated_at: DateTime<Utc>) -> Self {
        Self {
            overall: HealthState::worst(checks.iter().map(|check| check.state)),
            generated_at: generated_at.to_rfc3339(),
            from_cache: false,
            refresh_after_seconds: MIN_REFRESH_INTERVAL.as_secs() as i32,
            checks,
        }
    }
}

// ===========================================================================
// Redaction and wording
// ===========================================================================

/// Remove `user:password@` from any `scheme://` address (SMB included, which URL redaction leaves
/// alone).
fn strip_userinfo(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(index) = rest.find("://") {
        let (head, tail) = rest.split_at(index + 3);
        out.push_str(head);
        let authority_end = tail
            .find(|c: char| c == '/' || c.is_whitespace() || c == '"' || c == '\'')
            .unwrap_or(tail.len());
        let authority = &tail[..authority_end];
        match authority.rfind('@') {
            Some(at) => out.push_str(&authority[at + 1..]),
            None => out.push_str(authority),
        }
        rest = &tail[authority_end..];
    }
    out.push_str(rest);
    out
}

/// Free text as it may be shown: URL secrets and sign-ins removed, whitespace folded, length
/// bounded.
pub fn redact(text: &str) -> String {
    let text = crate::services::redact::redact_text(&strip_userinfo(text));
    let mut folded = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if folded.chars().count() > MAX_TEXT {
        folded = folded.chars().take(MAX_TEXT - 1).collect::<String>() + "…";
    }
    folded
}

/// "3 minutes", "5 hours", "2 days".
pub fn human_age(age: chrono::Duration) -> String {
    let minutes = age.num_minutes().max(0);
    let (n, unit) = if minutes < 1 {
        return "less than a minute".to_string();
    } else if minutes < 60 {
        (minutes, "minute")
    } else if minutes < 48 * 60 {
        (minutes / 60, "hour")
    } else {
        (minutes / (24 * 60), "day")
    };
    if n == 1 {
        format!("1 {unit}")
    } else {
        format!("{n} {unit}s")
    }
}

pub fn parse_time(value: Option<&str>) -> Option<DateTime<Utc>> {
    let value = value?.trim();
    DateTime::parse_from_rfc3339(value)
        .map(|time| time.with_timezone(&Utc))
        .ok()
        .or_else(|| {
            chrono::NaiveDateTime::parse_from_str(value, "%Y-%m-%d %H:%M:%S")
                .ok()
                .map(|naive| naive.and_utc())
        })
}

/// Many items of one area in at most [`MAX_ITEM_CHECKS`] checks: the worst first, then one line
/// for the rest.
fn bounded(mut checks: Vec<HealthCheck>, area: HealthArea) -> Vec<HealthCheck> {
    if checks.len() <= MAX_ITEM_CHECKS {
        return checks;
    }
    checks.sort_by_key(|check| std::cmp::Reverse(check.state.severity()));
    let rest = checks.split_off(MAX_ITEM_CHECKS - 1);
    let state = HealthState::worst(rest.iter().map(|check| check.state));
    checks.push(HealthCheck::new(
        area,
        state,
        format!("{} more in {}", rest.len(), area.noun().to_lowercase()),
    ));
    checks
}

// ===========================================================================
// Signals from running services
// ===========================================================================

/// What a registered service says about itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ServiceSignal {
    /// The service is not part of this server (or was not started).
    NotRegistered,
    Healthy(Option<String>),
    Degraded(String),
    Unhealthy(String),
}

impl ServiceSignal {
    pub fn from_health(health: &ServiceHealth) -> Self {
        let message = health.message.clone().unwrap_or_default();
        match health.status {
            HealthStatus::Healthy => Self::Healthy(health.message.clone()),
            HealthStatus::Degraded => Self::Degraded(message),
            HealthStatus::Unhealthy => Self::Unhealthy(message),
        }
    }

    async fn read(manager: &ServicesManager, name: &str) -> Self {
        if manager.get(name).await.is_none() {
            return Self::NotRegistered;
        }
        match manager.health_one(name).await {
            Ok(health) => Self::from_health(&health),
            Err(error) => Self::Unhealthy(error.to_string()),
        }
    }
}

// ===========================================================================
// NAS
// ===========================================================================

/// A saved file server, without its password.
#[derive(Debug, Clone, Default)]
pub struct NasFacts {
    pub name: String,
    pub host: String,
    /// `ok` or `failing`, from the last test or use; `None` before the first.
    pub status: Option<String>,
    pub last_error: Option<String>,
    pub last_checked_at: Option<DateTime<Utc>>,
}

/// A measured disk or share (Q146).
#[derive(Debug, Clone, Default)]
pub struct VolumeFacts {
    pub label: String,
    /// `local` or `smb`.
    pub kind: String,
    /// `ok` or `unavailable`.
    pub status: String,
    /// `normal`, `warning` or `critical`.
    pub level: String,
    pub available_bytes: Option<u64>,
    pub total_bytes: Option<u64>,
    pub detail: Option<String>,
    pub holds_downloads: bool,
    pub holds_app_data: bool,
    pub checked_at: Option<DateTime<Utc>>,
}

pub fn nas_checks(
    servers: &[NasFacts],
    volumes: &[VolumeFacts],
    now: DateTime<Utc>,
) -> Vec<HealthCheck> {
    let shares: Vec<&VolumeFacts> = volumes.iter().filter(|v| v.kind == "smb").collect();
    if servers.is_empty() && shares.is_empty() {
        return vec![
            HealthCheck::new(
                HealthArea::Nas,
                HealthState::Healthy,
                "No network shares are used",
            )
            .with_detail("Libraries and downloads are on this server's own disks."),
        ];
    }
    let mut checks = Vec::new();
    for server in servers {
        let name = if server.name.trim().is_empty() {
            server.host.as_str()
        } else {
            server.name.as_str()
        };
        let check = match server.status.as_deref() {
            Some("failing") => HealthCheck::new(
                HealthArea::Nas,
                HealthState::Failed,
                format!("{name} could not be reached"),
            )
            .with_detail(
                server
                    .last_error
                    .clone()
                    .unwrap_or_else(|| "The last connection failed.".to_string()),
            ),
            Some("ok") => match server.last_checked_at {
                Some(at) if now - at > NAS_STALE_AFTER => HealthCheck::new(
                    HealthArea::Nas,
                    HealthState::Stale,
                    format!("{name} has not been checked for {}", human_age(now - at)),
                )
                .with_detail("It answered last time. Test it to confirm it is still reachable."),
                _ => HealthCheck::new(
                    HealthArea::Nas,
                    HealthState::Healthy,
                    format!("{name} is reachable"),
                ),
            },
            _ => HealthCheck::new(
                HealthArea::Nas,
                HealthState::Unknown,
                format!("{name} has not been checked yet"),
            )
            .with_detail("Test the connection to find out whether it answers."),
        };
        let fix_label = if check.state == HealthState::Healthy {
            "Open network shares"
        } else {
            "Test the connection"
        };
        checks.push(
            check
                .observed(server.last_checked_at)
                .fix(FIX_SHARES, fix_label),
        );
    }
    for share in shares {
        let stale = share
            .checked_at
            .is_none_or(|at| now - at > CAPACITY_STALE_AFTER);
        let check = if share.status == "unavailable" {
            HealthCheck::new(
                HealthArea::Nas,
                HealthState::Unavailable,
                format!("{} could not be read", share.label),
            )
            .with_detail(
                share
                    .detail
                    .clone()
                    .unwrap_or_else(|| "The share did not answer at the last reading.".into()),
            )
        } else if stale {
            HealthCheck::new(
                HealthArea::Nas,
                HealthState::Stale,
                format!("{} has not been read recently", share.label),
            )
            .with_detail(match share.checked_at {
                Some(at) => format!("Last read {} ago.", human_age(now - at)),
                None => "It has not been read since it was added.".to_string(),
            })
        } else {
            HealthCheck::new(
                HealthArea::Nas,
                HealthState::Healthy,
                format!("{} is readable", share.label),
            )
        };
        checks.push(
            check
                .observed(share.checked_at)
                .fix(FIX_SHARES, "Open network shares"),
        );
    }
    bounded(checks, HealthArea::Nas)
}

// ===========================================================================
// Capacity
// ===========================================================================

fn volume_fix(volume: &VolumeFacts) -> (&'static str, &'static str) {
    if volume.holds_downloads {
        (FIX_DOWNLOADS, "Open download settings")
    } else if volume.holds_app_data {
        (FIX_BACKUP, "Open backup settings")
    } else {
        (FIX_LIBRARIES, "Open libraries")
    }
}

pub fn capacity_checks(volumes: &[VolumeFacts], now: DateTime<Utc>) -> Vec<HealthCheck> {
    if volumes.is_empty() {
        return vec![
            HealthCheck::new(
                HealthArea::Capacity,
                HealthState::Unknown,
                "Free space has not been measured yet",
            )
            .with_detail(
                "Disks and shares are measured every few minutes once the server is running.",
            ),
        ];
    }
    let checks = volumes
        .iter()
        .map(|volume| {
            let free = volume.available_bytes.map(human_bytes);
            let of_total = match (free.as_deref(), volume.total_bytes) {
                (Some(free), Some(total)) => format!("{free} free of {}.", human_bytes(total)),
                (Some(free), None) => format!("{free} free."),
                _ => String::new(),
            };
            let stale = volume
                .checked_at
                .is_none_or(|at| now - at > CAPACITY_STALE_AFTER);
            let check = if volume.status == "unavailable" {
                HealthCheck::new(
                    HealthArea::Capacity,
                    HealthState::Unavailable,
                    format!("Free space on {} could not be read", volume.label),
                )
                .with_detail(if of_total.is_empty() {
                    "No reading has succeeded yet.".to_string()
                } else {
                    format!("Last good reading: {of_total}")
                })
            } else if volume.level == "critical" {
                HealthCheck::new(
                    HealthArea::Capacity,
                    HealthState::Failed,
                    format!("{} is critically low", volume.label),
                )
                .with_detail(format!(
                    "{of_total} Downloads and imports that would not fit are refused."
                ))
            } else if stale {
                HealthCheck::new(
                    HealthArea::Capacity,
                    HealthState::Stale,
                    format!("Free space on {} is out of date", volume.label),
                )
                .with_detail(match volume.checked_at {
                    Some(at) => format!("{of_total} Measured {} ago.", human_age(now - at)),
                    None => "It has not been measured.".to_string(),
                })
            } else if volume.level == "warning" {
                HealthCheck::new(
                    HealthArea::Capacity,
                    HealthState::Warning,
                    format!("{} is low on space", volume.label),
                )
                .with_detail(of_total)
            } else {
                HealthCheck::new(
                    HealthArea::Capacity,
                    HealthState::Healthy,
                    format!("{} has enough space", volume.label),
                )
                .with_detail(of_total)
            };
            let (path, label) = volume_fix(volume);
            check.observed(volume.checked_at).fix(path, label)
        })
        .collect();
    bounded(checks, HealthArea::Capacity)
}

// ===========================================================================
// Downloads and sources (from acquisition readiness, Q171)
// ===========================================================================

fn readiness_state(level: ReadinessLevel) -> HealthState {
    match level {
        ReadinessLevel::Ready => HealthState::Healthy,
        ReadinessLevel::Warning => HealthState::Warning,
        ReadinessLevel::Blocked => HealthState::Failed,
    }
}

/// The readiness report's client, folder and source checks as health checks. The scheduler,
/// free space and quality profile have their own areas here.
pub fn readiness_checks(report: Result<&AcquisitionReadiness, String>) -> Vec<HealthCheck> {
    let report = match report {
        Ok(report) => report,
        Err(reason) => {
            return [HealthArea::Downloads, HealthArea::Sources]
                .into_iter()
                .map(|area| {
                    HealthCheck::new(
                        area,
                        HealthState::Unavailable,
                        format!("{} could not be checked", area.noun()),
                    )
                    .with_detail(reason.clone())
                    .fix(
                        if area == HealthArea::Sources {
                            FIX_SOURCES
                        } else {
                            FIX_DOWNLOADS
                        },
                        "Open settings",
                    )
                })
                .collect();
        }
    };
    report
        .checks
        .iter()
        .filter_map(|check| {
            let area = match check.area {
                ReadinessArea::Client
                | ReadinessArea::NewsServer
                | ReadinessArea::DownloadFolder
                | ReadinessArea::SessionFolder => HealthArea::Downloads,
                ReadinessArea::Sources => HealthArea::Sources,
                ReadinessArea::Scheduler | ReadinessArea::Space | ReadinessArea::QualityProfile => {
                    return None;
                }
            };
            let mut out = HealthCheck::new(area, readiness_state(check.level), check.title.clone());
            if let Some(detail) = &check.detail {
                out = out.with_detail(detail.clone());
            }
            if let (Some(path), Some(label)) = (&check.fix_path, &check.fix_label) {
                out = out.fix(path.clone(), label);
            }
            Some(out)
        })
        .collect()
}

// ===========================================================================
// Scheduler
// ===========================================================================

#[derive(Debug, Clone)]
pub struct SchedulerFacts {
    pub enabled: bool,
    pub interval_minutes: u64,
    pub service: ServiceSignal,
    /// When the last full sweep finished (`auto_download.status.sweep.at`).
    pub last_sweep_at: Option<DateTime<Utc>>,
    /// Errors the last sweep reported, at most three.
    pub last_errors: Vec<String>,
}

/// The sweep time and errors from the stored status JSON.
pub fn parse_scheduler_status(value: Option<&str>) -> (Option<DateTime<Utc>>, Vec<String>) {
    let Some(status) = value.and_then(|text| serde_json::from_str::<serde_json::Value>(text).ok())
    else {
        return (None, Vec::new());
    };
    let sweep = &status["sweep"];
    let at = parse_time(sweep["at"].as_str());
    let errors = sweep["errors"]
        .as_array()
        .map(|errors| {
            errors
                .iter()
                .filter_map(|error| error.as_str().map(str::to_string))
                .take(3)
                .collect()
        })
        .unwrap_or_default();
    (at, errors)
}

pub fn scheduler_check(facts: &SchedulerFacts, now: DateTime<Utc>) -> HealthCheck {
    let area = HealthArea::Scheduler;
    let check = match (&facts.service, facts.enabled) {
        (ServiceSignal::NotRegistered, _) => HealthCheck::new(
            area,
            HealthState::Unavailable,
            "The download scheduler is not running on this server",
        )
        .with_detail("Nothing is searched or watched automatically. Check the server's log."),
        (ServiceSignal::Unhealthy(message) | ServiceSignal::Degraded(message), _) => {
            HealthCheck::new(
                area,
                HealthState::Failed,
                "The download scheduler has stopped",
            )
            .with_detail(message.clone())
        }
        (ServiceSignal::Healthy(_), false) => {
            HealthCheck::new(area, HealthState::Warning, "Automatic downloads are off")
                .with_detail("Wanted titles are searched only when you start a search.")
        }
        (ServiceSignal::Healthy(_), true) => {
            let due = chrono::Duration::minutes(
                i64::try_from(facts.interval_minutes.max(1)).unwrap_or(i64::MAX / 120) * 2,
            ) + SCHEDULER_SLACK;
            match facts.last_sweep_at {
                None => HealthCheck::new(
                    area,
                    HealthState::Unknown,
                    "Automatic downloads have not run yet",
                )
                .with_detail(format!(
                    "The first pass runs within {} minutes of the server starting.",
                    facts.interval_minutes
                )),
                Some(at) if now - at > due => HealthCheck::new(
                    area,
                    HealthState::Stale,
                    format!("No automatic search for {}", human_age(now - at)),
                )
                .with_detail(format!(
                    "Searches should run every {} minutes.",
                    facts.interval_minutes
                )),
                Some(at) if !facts.last_errors.is_empty() => HealthCheck::new(
                    area,
                    HealthState::Warning,
                    format!(
                        "The last automatic search {} ago had errors",
                        human_age(now - at)
                    ),
                )
                .with_detail(facts.last_errors.join("; ")),
                Some(at) => HealthCheck::new(
                    area,
                    HealthState::Healthy,
                    format!("Last automatic search {} ago", human_age(now - at)),
                )
                .with_detail(format!("Runs every {} minutes.", facts.interval_minutes)),
            }
        }
    };
    let label = if facts.enabled {
        "Open download settings"
    } else {
        "Turn on automatic downloads"
    };
    check
        .observed(facts.last_sweep_at)
        .fix(FIX_DOWNLOADS, label)
}

// ===========================================================================
// Imports
// ===========================================================================

#[derive(Debug, Clone, Default)]
pub struct ImportFacts {
    pub last_success_at: Option<DateTime<Utc>>,
    pub last_failure_at: Option<DateTime<Utc>>,
    pub last_failure_error: Option<String>,
    /// Failed imports in the window that was read.
    pub recent_failures: usize,
    /// How far back was read, in days.
    pub window_days: i64,
}

pub fn import_check(facts: &ImportFacts, now: DateTime<Utc>) -> HealthCheck {
    let area = HealthArea::Imports;
    let failures = match facts.recent_failures {
        0 => String::new(),
        1 => " 1 import failed recently.".to_string(),
        n => format!(" {n} imports failed recently."),
    };
    // The newest failure, when nothing succeeded after it.
    let failed_last = facts
        .last_failure_at
        .filter(|failed| facts.last_success_at.is_none_or(|ok| *failed > ok));
    let check = match (facts.last_success_at, failed_last) {
        (_, Some(failed)) => HealthCheck::new(
            area,
            HealthState::Warning,
            format!("The last import failed {} ago", human_age(now - failed)),
        )
        .with_detail(format!(
            "{}{failures}",
            facts
                .last_failure_error
                .as_deref()
                .unwrap_or("It could not be moved into a library.")
        ))
        .observed(Some(failed)),
        (Some(ok), _) => HealthCheck::new(
            area,
            HealthState::Healthy,
            format!("Last successful import {} ago", human_age(now - ok)),
        )
        .with_detail(failures.trim().to_string())
        .observed(Some(ok)),
        (None, None) => HealthCheck::new(
            area,
            HealthState::Unknown,
            format!("No import in the last {} days", facts.window_days),
        )
        .with_detail("Nothing has finished downloading and been moved into a library."),
    };
    check.fix(FIX_ACTIVITY, "Open downloads")
}

// ===========================================================================
// Scans
// ===========================================================================

#[derive(Debug, Clone, Default)]
pub struct ScanRunFacts {
    pub library_id: String,
    pub library_name: String,
    /// `QUEUED`, `RUNNING`, `COMPLETED`, `FAILED`, `CANCELLED`.
    pub status: String,
    pub stage: String,
    pub created_at: Option<DateTime<Utc>>,
    /// The newest sign of progress: a stage-progress timestamp when the server records one,
    /// otherwise the run's `updatedAt`.
    pub last_activity_at: Option<DateTime<Utc>>,
    /// Items done and total in the current stage, when the server records them.
    pub stage_progress: Option<(i64, i64)>,
    pub error_code: Option<String>,
    pub summary: Option<String>,
    pub analysis_failed: i32,
}

fn stage_words(stage: &str) -> String {
    let lower = stage.replace('_', " ").to_lowercase();
    if lower.is_empty() {
        "starting".to_string()
    } else {
        lower
    }
}

/// `runs`: active runs plus the newest finished run of each library.
pub fn scan_checks(runs: &[ScanRunFacts], now: DateTime<Utc>) -> Vec<HealthCheck> {
    let area = HealthArea::Scans;
    if runs.is_empty() {
        return vec![
            HealthCheck::new(
                area,
                HealthState::Unknown,
                "No library has been scanned yet",
            )
            .fix(FIX_LIBRARIES, "Open libraries"),
        ];
    }
    let mut checks = Vec::new();
    for run in runs {
        let fix = library_settings_path(&run.library_id);
        let name = &run.library_name;
        let check = match run.status.as_str() {
            "RUNNING" => {
                let progress = run
                    .stage_progress
                    .filter(|(_, total)| *total > 0)
                    .map(|(done, total)| format!(" ({done} of {total})"))
                    .unwrap_or_default();
                let stage = stage_words(&run.stage);
                match run.last_activity_at {
                    Some(at) if now - at > SCAN_STALL_AFTER => HealthCheck::new(
                        area,
                        HealthState::Warning,
                        format!("Scan of {name} looks stalled"),
                    )
                    .with_detail(format!(
                        "No progress for {} while {stage}{progress}. A slow share or a stuck file can cause this.",
                        human_age(now - at)
                    )),
                    Some(_) => HealthCheck::new(
                        area,
                        HealthState::Healthy,
                        format!("Scanning {name}"),
                    )
                    .with_detail(format!("Now {stage}{progress}.")),
                    None => HealthCheck::new(
                        area,
                        HealthState::Unknown,
                        format!("Scanning {name}"),
                    )
                    .with_detail("Its progress is not recorded."),
                }
                .observed(run.last_activity_at)
            }
            "QUEUED" => match run.created_at {
                Some(at) if now - at > SCAN_QUEUE_STALL_AFTER => HealthCheck::new(
                    area,
                    HealthState::Warning,
                    format!("Scan of {name} has waited {} to start", human_age(now - at)),
                )
                .with_detail("Another scan may be stuck ahead of it."),
                _ => HealthCheck::new(
                    area,
                    HealthState::Healthy,
                    format!("Scan of {name} is queued"),
                ),
            }
            .observed(run.created_at),
            "FAILED" => HealthCheck::new(
                area,
                HealthState::Warning,
                format!("The last scan of {name} failed"),
            )
            .with_detail(
                run.summary
                    .clone()
                    .or_else(|| run.error_code.clone())
                    .unwrap_or_default(),
            )
            .observed(run.last_activity_at),
            "CANCELLED" => HealthCheck::new(
                area,
                HealthState::Healthy,
                format!("The last scan of {name} was cancelled"),
            )
            .with_detail(run.error_code.clone().unwrap_or_default())
            .observed(run.last_activity_at),
            _ => HealthCheck::new(
                area,
                HealthState::Healthy,
                format!(
                    "{name} was scanned {}",
                    match run.last_activity_at {
                        Some(at) => format!("{} ago", human_age(now - at)),
                        None => "before".to_string(),
                    }
                ),
            )
            .observed(run.last_activity_at),
        };
        checks.push(check.fix(fix, "Open library settings"));
    }
    bounded(checks, area)
}

// ===========================================================================
// Probes and transcodes
// ===========================================================================

/// `recent_failures`: per library (id, name, failed analyses in its newest runs).
pub fn probe_checks(
    service: &ServiceSignal,
    recent_failures: &[(String, String, i32)],
) -> Vec<HealthCheck> {
    let area = HealthArea::Probes;
    let mut checks = vec![match service {
        ServiceSignal::NotRegistered => HealthCheck::new(
            area,
            HealthState::Unavailable,
            "Media analysis is not running on this server",
        )
        .with_detail("New files are not probed for their streams and length.")
        .fix(FIX_LOGS, "Open logs"),
        ServiceSignal::Degraded(message) | ServiceSignal::Unhealthy(message)
            if message.contains("ffprobe") =>
        {
            HealthCheck::new(area, HealthState::Failed, "ffprobe is not available")
                .with_detail(format!(
                    "{message}. Install ffmpeg (which includes ffprobe) on the server, then restart it."
                ))
                .fix(FIX_LOGS, "Open logs")
        }
        ServiceSignal::Degraded(message) | ServiceSignal::Unhealthy(message) => {
            HealthCheck::new(area, HealthState::Failed, "Media analysis has stopped")
                .with_detail(message.clone())
                .fix(FIX_LOGS, "Open logs")
        }
        ServiceSignal::Healthy(_) => {
            HealthCheck::new(area, HealthState::Healthy, "Media analysis is available")
                .with_detail("ffprobe is installed and the analysis workers are running.")
        }
    }];
    let mut failing: Vec<&(String, String, i32)> =
        recent_failures.iter().filter(|(_, _, n)| *n > 0).collect();
    failing.sort_by_key(|(_, _, n)| std::cmp::Reverse(*n));
    for (library_id, name, count) in failing.into_iter().take(MAX_ITEM_CHECKS - 1) {
        checks.push(
            HealthCheck::new(
                area,
                HealthState::Warning,
                format!(
                    "{count} file{} in {name} could not be analysed",
                    if *count == 1 { "" } else { "s" }
                ),
            )
            .with_detail("See the scan's issues for each file and why.")
            .fix(library_settings_path(library_id), "Open library settings"),
        );
    }
    checks
}

pub fn transcode_check(service: &ServiceSignal) -> HealthCheck {
    let area = HealthArea::Transcodes;
    match service {
        ServiceSignal::NotRegistered => HealthCheck::new(
            area,
            HealthState::Unavailable,
            "Transcoding is not running on this server",
        )
        .with_detail("Files a player cannot play directly will not start.")
        .fix(FIX_LOGS, "Open logs"),
        ServiceSignal::Degraded(message) | ServiceSignal::Unhealthy(message)
            if message.contains("ffmpeg is unavailable") =>
        {
            HealthCheck::new(area, HealthState::Failed, "ffmpeg is not available")
                .with_detail(format!(
                    "{message}. Install ffmpeg on the server, then restart it."
                ))
                .fix(FIX_LOGS, "Open logs")
        }
        ServiceSignal::Unhealthy(message) => {
            HealthCheck::new(area, HealthState::Failed, "Transcoding has stopped")
                .with_detail(message.clone())
                .fix(FIX_LOGS, "Open logs")
        }
        // Busy slots, a full cache or a stopped worker: playback may wait or be refused.
        ServiceSignal::Degraded(message) => {
            HealthCheck::new(area, HealthState::Warning, "Transcoding is limited")
                .with_detail(message.clone())
                .fix(FIX_LOGS, "Open logs")
        }
        ServiceSignal::Healthy(message) => {
            let check = HealthCheck::new(area, HealthState::Healthy, "Transcoding is available");
            match message {
                Some(message) => check.with_detail(message.clone()),
                None => check.with_detail("ffmpeg is installed and the transcoder is running."),
            }
        }
    }
}

// ===========================================================================
// Backup and restore verification
// ===========================================================================

#[derive(Debug, Clone)]
pub enum BackupFacts {
    /// No backup service on this server.
    Unavailable(String),
    /// The snapshot list could not be read.
    Failed(String),
    /// Snapshot creation times.
    Listed(Vec<DateTime<Utc>>),
}

pub fn backup_check(facts: &BackupFacts, now: DateTime<Utc>) -> HealthCheck {
    let area = HealthArea::Backup;
    let check = match facts {
        BackupFacts::Unavailable(reason) => HealthCheck::new(
            area,
            HealthState::Unavailable,
            "Backups are not available on this server",
        )
        .with_detail(reason.clone()),
        BackupFacts::Failed(reason) => {
            HealthCheck::new(area, HealthState::Failed, "Backups could not be listed")
                .with_detail(reason.clone())
        }
        BackupFacts::Listed(times) => match times.iter().max() {
            None => HealthCheck::new(area, HealthState::Warning, "No backup has been made")
                .with_detail(
                    "Without a backup, accounts, libraries and settings cannot be restored.",
                ),
            Some(newest) => {
                let count = match times.len() {
                    1 => "1 backup kept".to_string(),
                    n => format!("{n} backups kept"),
                };
                let state = if now - *newest > BACKUP_STALE_AFTER {
                    HealthState::Stale
                } else {
                    HealthState::Healthy
                };
                HealthCheck::new(
                    area,
                    state,
                    format!("Last backup {} ago", human_age(now - *newest)),
                )
                .with_detail(if state == HealthState::Stale {
                    format!("{count}. Make a new backup; the newest is more than a week old.")
                } else {
                    format!("{count}. A backup existing does not prove it restores; see Restore verification.")
                })
                .observed(Some(*newest))
            }
        },
    };
    check.fix(FIX_BACKUP, "Open backup settings")
}

/// The last restore drill, judged from [`SETTING_RESTORE_VERIFICATION`] with this server's
/// credential key (`services::restore_verification`). Only a record sealed by
/// `librarian backup check --record-for` with this server's key counts; a value written through
/// the generic settings API never does, whatever it claims.
pub fn restore_check(status: &RecordStatus, now: DateTime<Utc>) -> HealthCheck {
    let area = HealthArea::RestoreVerification;
    let check = match status {
        RecordStatus::Missing => HealthCheck::new(
            area,
            HealthState::Unknown,
            "No restore has been verified",
        )
        .with_detail(
            "This server has no record of a restore drill: a backup restored into a staging copy and checked with `librarian backup check --record-for`. Verifying a snapshot's files does not count. Until a drill is recorded, backups are not known to restore.",
        ),
        RecordStatus::Untrusted(reason) => HealthCheck::new(
            area,
            HealthState::Warning,
            "The recorded restore check cannot be trusted",
        )
        .with_detail(format!(
            "{} Run a restore drill with `librarian backup check --record-for`.",
            reason.explain()
        )),
        RecordStatus::CannotConfirm => HealthCheck::new(
            area,
            HealthState::Unavailable,
            "The recorded restore check cannot be confirmed",
        )
        .with_detail(
            "A restore check is recorded, but this server has no credential key configured (LIBRARIAN_SOURCE_CREDENTIAL_KEY_FILE) to confirm its seal with.",
        ),
        RecordStatus::Trusted(record) if !record.ok => HealthCheck::new(
            area,
            HealthState::Failed,
            format!(
                "The last restore check failed {} ago",
                human_age(now - record.at)
            ),
        )
        .with_detail(if record.detail.is_empty() {
            "The restored copy was not usable.".to_string()
        } else {
            record.detail.clone()
        })
        .observed(Some(record.at)),
        RecordStatus::Trusted(record) if now - record.at > RESTORE_STALE_AFTER => {
            HealthCheck::new(
                area,
                HealthState::Stale,
                format!(
                    "A restore was last verified {} ago",
                    human_age(now - record.at)
                ),
            )
            .with_detail("Verify a recent backup again.")
            .observed(Some(record.at))
        }
        RecordStatus::Trusted(record) => HealthCheck::new(
            area,
            HealthState::Healthy,
            format!("A restore was verified {} ago", human_age(now - record.at)),
        )
        .with_detail(record.detail.clone())
        .observed(Some(record.at)),
    };
    check.fix(FIX_BACKUP, "Open backup settings")
}

// ===========================================================================
// Bounded refresh
// ===========================================================================

/// The last report and when it was gathered.
#[derive(Default)]
pub struct ReportCache {
    entry: Option<(Instant, SystemHealthReport)>,
}

impl ReportCache {
    /// The cached report when it may be reused: always within [`MIN_REFRESH_INTERVAL`], and
    /// within [`CACHE_TTL`] unless `force`.
    pub fn reusable(&self, now: Instant, force: bool) -> Option<SystemHealthReport> {
        let (at, report) = self.entry.as_ref()?;
        let age = now.saturating_duration_since(*at);
        if age < MIN_REFRESH_INTERVAL || (!force && age < CACHE_TTL) {
            let mut report = report.clone();
            report.from_cache = true;
            // Round the remaining delay up so a client following it can actually refresh.
            report.refresh_after_seconds = MIN_REFRESH_INTERVAL
                .saturating_sub(age)
                .as_secs_f64()
                .ceil() as i32;
            return Some(report);
        }
        None
    }

    pub fn store(&mut self, now: Instant, report: SystemHealthReport) {
        self.entry = Some((now, report));
    }
}

static CACHE: std::sync::LazyLock<tokio::sync::Mutex<ReportCache>> =
    std::sync::LazyLock::new(|| tokio::sync::Mutex::new(ReportCache::default()));

/// The report, reused when recent. The lock is held while gathering, so concurrent requests wait
/// for one gathering instead of each starting their own.
pub async fn report(
    manager: &Arc<ServicesManager>,
    db: &Database,
    force: bool,
) -> SystemHealthReport {
    let mut cache = CACHE.lock().await;
    if let Some(report) = cache.reusable(Instant::now(), force) {
        return report;
    }
    let report = gather(manager, db, Utc::now()).await;
    cache.store(Instant::now(), report.clone());
    report
}

// ===========================================================================
// Gathering
// ===========================================================================

/// An area's checks, or one `Unavailable` check when it errs or does not answer in time.
async fn within<F>(areas: &[HealthArea], future: F) -> Vec<HealthCheck>
where
    F: Future<Output = anyhow::Result<Vec<HealthCheck>>>,
{
    let failure = match tokio::time::timeout(AREA_TIMEOUT, future).await {
        Ok(Ok(checks)) => return checks,
        Ok(Err(error)) => format!("It could not be read: {error}"),
        Err(_) => format!(
            "It did not answer within {} seconds.",
            AREA_TIMEOUT.as_secs()
        ),
    };
    tracing::warn!(areas = ?areas, reason = %redact(&failure), "System health area unavailable");
    areas
        .iter()
        .map(|area| {
            HealthCheck::new(
                *area,
                HealthState::Unavailable,
                format!("{} could not be checked", area.noun()),
            )
            .with_detail(failure.clone())
        })
        .collect()
}

fn string_in(values: &[&str]) -> StringFilter {
    StringFilter {
        in_list: Some(values.iter().map(|v| v.to_string()).collect()),
        ..Default::default()
    }
}

async fn read_setting(db: &Database, key: &str) -> anyhow::Result<Option<String>> {
    Ok(AppSetting::query(db.pool())
        .filter(AppSettingWhereInput {
            key: Some(StringFilter {
                eq: Some(key.to_string()),
                ..Default::default()
            }),
            ..Default::default()
        })
        .limit(1)
        .fetch_all()
        .await?
        .into_iter()
        .next()
        .map(|row| row.value))
}

async fn read_volumes(db: &Database) -> anyhow::Result<Vec<VolumeFacts>> {
    Ok(StorageVolume::query(db.pool())
        .with_max_limit(QUERY_LIMIT)
        .limit(QUERY_LIMIT)
        .fetch_all()
        .await?
        .into_iter()
        .map(|row| VolumeFacts {
            label: row.label,
            kind: row.kind,
            status: row.status,
            level: row.level,
            available_bytes: row.available_bytes.map(|b| b.max(0) as u64),
            total_bytes: row.total_bytes.map(|b| b.max(0) as u64),
            detail: row.detail,
            holds_downloads: row.holds_downloads,
            holds_app_data: row.holds_app_data,
            checked_at: parse_time(row.checked_at.as_deref()),
        })
        .collect())
}

async fn read_servers(db: &Database) -> anyhow::Result<Vec<NasFacts>> {
    Ok(NetworkServer::query(db.pool())
        .with_max_limit(QUERY_LIMIT)
        .limit(QUERY_LIMIT)
        .fetch_all()
        .await?
        .into_iter()
        .map(|row| NasFacts {
            name: row.name,
            host: row.host,
            status: row.status,
            last_error: row.last_error,
            last_checked_at: parse_time(row.last_checked_at.as_deref()),
        })
        .collect())
}

async fn read_imports(db: &Database, now: DateTime<Utc>) -> anyhow::Result<ImportFacts> {
    let mut facts = ImportFacts::default();
    // Newest windows first: a busy server answers from the last day without reading further.
    for days in IMPORT_WINDOWS_DAYS {
        facts.window_days = days;
        let rows = Torrent::query(db.pool())
            .filter(TorrentWhereInput {
                post_process_status: Some(string_in(&["completed", "failed", "partial"])),
                processed_at: Some(DateFilter {
                    gte: Some((now - chrono::Duration::days(days)).to_rfc3339()),
                    ..Default::default()
                }),
                ..Default::default()
            })
            .with_max_limit(QUERY_LIMIT)
            .limit(QUERY_LIMIT)
            .fetch_all()
            .await?;
        facts.recent_failures = 0;
        for row in &rows {
            let Some(at) = parse_time(row.processed_at.as_deref()) else {
                continue;
            };
            if row.post_process_status.as_deref() == Some("completed") {
                if facts.last_success_at.is_none_or(|ok| at > ok) {
                    facts.last_success_at = Some(at);
                }
            } else {
                facts.recent_failures += 1;
                if facts.last_failure_at.is_none_or(|failed| at > failed) {
                    facts.last_failure_at = Some(at);
                    facts.last_failure_error = row.post_process_error.clone();
                }
            }
        }
        if facts.last_success_at.is_some() {
            break;
        }
    }
    Ok(facts)
}

async fn read_scans(
    db: &Database,
) -> anyhow::Result<(Vec<ScanRunFacts>, Vec<(String, String, i32)>)> {
    let names: HashMap<String, String> = Library::query(db.pool())
        .with_max_limit(QUERY_LIMIT)
        .limit(QUERY_LIMIT)
        .fetch_all()
        .await?
        .into_iter()
        .map(|library| (library.id, library.name))
        .collect();
    let to_facts = |row: LibraryScanRun| ScanRunFacts {
        library_name: names
            .get(&row.library_id)
            .cloned()
            .unwrap_or_else(|| "a removed library".to_string()),
        library_id: row.library_id,
        status: row.status,
        stage: row.current_stage,
        created_at: parse_time(Some(&row.created_at)),
        last_activity_at: parse_time(Some(&row.updated_at)),
        stage_progress: None,
        error_code: row.error_code,
        summary: row.summary,
        analysis_failed: row.analysis_failed_count,
    };
    let active = LibraryScanRun::query(db.pool())
        .filter(LibraryScanRunWhereInput {
            status: Some(string_in(&["RUNNING", "QUEUED"])),
            ..Default::default()
        })
        .with_max_limit(QUERY_LIMIT)
        .limit(QUERY_LIMIT)
        .fetch_all()
        .await?;
    let recent = LibraryScanRun::query(db.pool())
        .order_by(LibraryScanRunOrderByInput {
            created_at: Some(OrderDirection::Desc),
            ..Default::default()
        })
        .with_max_limit(QUERY_LIMIT)
        .limit(QUERY_LIMIT)
        .fetch_all()
        .await?;
    let mut runs: Vec<ScanRunFacts> = Vec::new();
    let mut seen_libraries = std::collections::HashSet::new();
    for row in active {
        seen_libraries.insert(row.library_id.clone());
        runs.push(to_facts(row));
    }
    let mut failures: Vec<(String, String, i32)> = Vec::new();
    let mut failure_seen = std::collections::HashSet::new();
    for row in recent {
        if row.status != "RUNNING"
            && row.status != "QUEUED"
            && failure_seen.insert(row.library_id.clone())
        {
            failures.push((
                row.library_id.clone(),
                names.get(&row.library_id).cloned().unwrap_or_default(),
                row.analysis_failed_count,
            ));
        }
        if seen_libraries.insert(row.library_id.clone()) {
            runs.push(to_facts(row));
        }
    }
    Ok((runs, failures))
}

/// What a source can be judged by without its credentials: enabled, loaded by the running sources
/// manager (which decrypted them once, at load) and its recorded health. Saved credentials are
/// never decrypted here, so a refresh costs no cryptography; a source whose credentials could not
/// be read at load is simply not loaded, and reported as unusable.
pub fn source_facts_without_credentials(
    rows: &[Source],
    loaded: &dyn Fn(&str) -> bool,
) -> Vec<SourceFacts> {
    rows.iter()
        .map(|row| SourceFacts {
            name: row.name.clone(),
            enabled: row.enabled,
            loaded: loaded(&row.id),
            handles_kind: row.supports_search,
            usenet: row.definition_id == "newznab",
            cannot_download: None,
            missing_credentials: Vec::new(),
            unreadable_credentials: false,
            health: row.health_status.clone(),
        })
        .collect()
}

/// The client, folder and source checks of acquisition readiness (Q171), gathered from its public
/// pieces so that, unlike `acquisition_readiness::gather`, no saved credential is decrypted.
async fn read_downloads_and_sources(
    manager: &Arc<ServicesManager>,
    db: &Database,
) -> anyhow::Result<AcquisitionReadiness> {
    let sources_manager = match manager.get_sources().await {
        Some(service) => service.get_manager().await,
        None => None,
    };
    let rows = Source::query(db.pool())
        .with_max_limit(QUERY_LIMIT)
        .limit(QUERY_LIMIT)
        .fetch_all()
        .await?;
    let mut facts = source_facts_without_credentials(&rows, &|id| {
        sources_manager
            .as_deref()
            .is_some_and(|manager| manager.get_source(id).is_some())
    });
    let watched_feeds = RssFeed::query(db.pool())
        .filter(RssFeedWhereInput {
            enabled: Some(graphql_orm::graphql::filters::BoolFilter {
                eq: Some(true),
                ..Default::default()
            }),
            ..Default::default()
        })
        .with_max_limit(QUERY_LIMIT)
        .limit(QUERY_LIMIT)
        .fetch_all()
        .await
        .map(|feeds| feeds.len())
        .unwrap_or(0);
    let mut news_checks = Vec::new();
    if facts
        .iter()
        .any(|source| source.enabled && source.usenet && source.handles_kind)
    {
        let rows = crate::graphql::entities::UsenetServer::query(db.pool())
            .with_max_limit(QUERY_LIMIT)
            .limit(QUERY_LIMIT)
            .fetch_all()
            .await?;
        // Check configuration only. Credential decryption belongs to acquisition readiness.
        let servers = acquisition_readiness::inspect_news_servers(&rows, |_| false);
        news_checks = acquisition_readiness::news_server_checks(&mut facts, &servers);
        for check in &mut news_checks {
            if check.level == ReadinessLevel::Ready {
                check.title = "Usenet server configured (sign-in not checked)".into();
            }
        }
    }
    let (usable_sources, mut checks) =
        acquisition_readiness::source_checks(None, &facts, watched_feeds);

    checks.extend(news_checks);
    let client = match manager.get_torrent().await {
        Some(torrent) => torrent.client_readiness().await,
        None => None,
    };
    checks.push(acquisition_readiness::client_check(client.is_some()));
    if let Some(folders) = &client {
        let state = acquisition_readiness::inspect_folder(&folders.download_dir).await;
        checks.push(acquisition_readiness::download_folder_check(
            &folders.download_dir,
            &state,
            folders.download_dir_problem.as_deref(),
            None,
        ));
        let configured_session =
            crate::services::torrent::database::get_setting_string(db, "torrent.session_dir")
                .await
                .ok()
                .flatten()
                .unwrap_or_else(|| folders.session_dir.clone());
        let session_state = acquisition_readiness::inspect_folder(&configured_session).await;
        checks.push(acquisition_readiness::session_folder_check(
            &configured_session,
            &session_state,
            folders.session_dir_problem.as_deref(),
        ));
    }
    Ok(AcquisitionReadiness {
        ready: !checks.iter().any(|check| check.is_blocking()),
        scheduler_enabled: false,
        usable_sources: i32::try_from(usable_sources).unwrap_or(i32::MAX),
        watched_feeds: i32::try_from(watched_feeds).unwrap_or(i32::MAX),
        quality_profile: None,
        suggested_download_dir: None,
        checks,
    })
}

async fn read_backup(manager: &ServicesManager) -> BackupFacts {
    let Some(backup) = manager.get_backup().await else {
        return BackupFacts::Unavailable(
            "The backup service is not running on this server.".to_string(),
        );
    };
    match backup.list_snapshots().await {
        Ok(snapshots) => BackupFacts::Listed(
            snapshots
                .iter()
                .filter_map(|snapshot| DateTime::<Utc>::from_timestamp(snapshot.created_at, 0))
                .collect(),
        ),
        Err(error) => BackupFacts::Failed(format!("{error:#}")),
    }
}

/// Read every area. Never fails: an area that cannot be read is reported unavailable.
pub async fn gather(
    manager: &Arc<ServicesManager>,
    db: &Database,
    now: DateTime<Utc>,
) -> SystemHealthReport {
    let nas_and_capacity = within(&[HealthArea::Nas, HealthArea::Capacity], async {
        let volumes = read_volumes(db).await?;
        let servers = read_servers(db).await?;
        let mut checks = nas_checks(&servers, &volumes, now);
        checks.extend(capacity_checks(&volumes, now));
        Ok(checks)
    });
    let readiness = within(&[HealthArea::Downloads, HealthArea::Sources], async {
        let report = read_downloads_and_sources(manager, db).await;
        Ok(readiness_checks(report.as_ref().map_err(|e| e.to_string())))
    });
    let scheduler = within(&[HealthArea::Scheduler], async {
        let settings = AutoDownloadSettings::load(db).await;
        let (last_sweep_at, last_errors) =
            parse_scheduler_status(read_setting(db, SETTING_STATUS).await?.as_deref());
        let facts = SchedulerFacts {
            enabled: settings.enabled,
            interval_minutes: settings.interval_minutes,
            service: ServiceSignal::read(manager, "auto_download").await,
            last_sweep_at,
            last_errors,
        };
        Ok(vec![scheduler_check(&facts, now)])
    });
    let imports = within(&[HealthArea::Imports], async {
        Ok(vec![import_check(&read_imports(db, now).await?, now)])
    });
    let scans = within(&[HealthArea::Scans, HealthArea::Probes], async {
        let (runs, failures) = read_scans(db).await?;
        let mut checks = scan_checks(&runs, now);
        checks.extend(probe_checks(
            &ServiceSignal::read(manager, "library_scan").await,
            &failures,
        ));
        Ok(checks)
    });
    let transcodes = within(&[HealthArea::Transcodes], async {
        Ok(vec![transcode_check(
            &ServiceSignal::read(manager, "transcode").await,
        )])
    });
    let backup = within(
        &[HealthArea::Backup, HealthArea::RestoreVerification],
        async {
            let facts = read_backup(manager).await;
            let stored = read_setting(db, SETTING_RESTORE_VERIFICATION).await?;
            let sources = manager.get_sources().await;
            let key = sources
                .as_deref()
                .and_then(|sources| sources.configured_credential_key());
            let restore = restore_verification::read(stored.as_deref(), key, now);
            Ok(vec![
                backup_check(&facts, now),
                restore_check(&restore, now),
            ])
        },
    );
    let (a, b, c, d, e, f, g) = tokio::join!(
        nas_and_capacity,
        readiness,
        scheduler,
        imports,
        scans,
        transcodes,
        backup
    );
    let mut checks: Vec<HealthCheck> = [a, b, c, d, e, f, g].into_iter().flatten().collect();
    // Areas in a fixed order, the worst first within each.
    checks.sort_by_key(|check| {
        (
            HealthArea::ALL.iter().position(|area| *area == check.area),
            std::cmp::Reverse(check.state.severity()),
        )
    });
    SystemHealthReport::from_checks(checks, now)
}

#[cfg(test)]
#[path = "system_health_tests.rs"]
mod tests;
