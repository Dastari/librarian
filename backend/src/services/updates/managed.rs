//! Managed systemd updater handoff boundary (issue #117).
//!
//! `librarian.service` runs unprivileged (`User=librarian`, `ProtectSystem=strict`, read-only
//! `/opt/librarian`). It NEVER replaces its own executable, NEVER runs shell commands, and NEVER
//! supplies URLs or arbitrary file paths to the privileged helper.
//!
//! Instead, after an administrator approves an exact verified release (or rollback) with recent
//! two-factor proof:
//! 1. `librarian` writes verified bytes into fixed filenames inside its own state handoff folder:
//!    - `<handoff_dir>/handoff/manifest.json`
//!    - `<handoff_dir>/handoff/manifest.json.sig`
//!    - `<handoff_dir>/handoff/archive.tar.gz`
//!    - `<handoff_dir>/handoff/request.json` (atomically renamed last)
//! 2. `librarian-updater.path` triggers `librarian-updater.service` (separate root-owned oneshot
//!    unit with `IPAddressDeny=any`, `IPAddressAllow=localhost`, `/etc/librarian` read-only).
//! 3. `librarian-updater` independently copies those files with `O_NOFOLLOW`, reverifies the
//!    signed manifest and archive against root-owned trust keys and its own anti-rollback state,
//!    runs an offline backup via `librarian-backup.service`, switches releases via
//!    `librarian-release`, restarts `librarian.service`, health-checks `/healthz`, rolls back
//!    automatically if unhealthy, and writes `<handoff_dir>/status.json` for `Settings › Updates`.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::install::dir_writable;
use super::version::parse_tag;

pub const MANAGED_SCHEMA_VERSION: u32 = 1;
pub const DEFAULT_HANDOFF_DIR: &str = "/var/lib/librarian/updates";
pub const DEFAULT_RELEASE_PREFIX: &str = "/opt/librarian";

/// Configured managed updater mode (`systemd` or `unmanaged`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ManagedMode {
    Systemd,
    Unmanaged,
}

impl ManagedMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Systemd => "systemd",
            Self::Unmanaged => "unmanaged",
        }
    }

    pub fn from_env() -> Self {
        match std::env::var("LIBRARIAN_MANAGED_UPDATER")
            .ok()
            .as_deref()
            .map(str::trim)
        {
            Some(v) if v.eq_ignore_ascii_case("systemd") => Self::Systemd,
            _ => Self::Unmanaged,
        }
    }
}

/// Configuration for the managed updater handoff boundary.
#[derive(Debug, Clone)]
pub struct ManagedConfig {
    pub mode: ManagedMode,
    pub handoff_dir: PathBuf,
    pub release_prefix: PathBuf,
    /// Test-only: skip the OS writability check on synthetic test binaries when explicitly set.
    #[cfg(test)]
    pub allow_writable_exe_in_tests: bool,
}

impl ManagedConfig {
    pub fn from_env() -> Self {
        let handoff_dir = std::env::var("LIBRARIAN_UPDATE_HANDOFF_DIR")
            .ok()
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(DEFAULT_HANDOFF_DIR));
        let release_prefix = std::env::var("LIBRARIAN_PREFIX")
            .ok()
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(DEFAULT_RELEASE_PREFIX));
        Self {
            mode: ManagedMode::from_env(),
            handoff_dir,
            release_prefix,
            #[cfg(test)]
            allow_writable_exe_in_tests: false,
        }
    }

    pub fn handoff_pending_dir(&self) -> PathBuf {
        self.handoff_dir.join("handoff")
    }

    pub fn request_path(&self) -> PathBuf {
        self.handoff_pending_dir().join("request.json")
    }

    pub fn manifest_path(&self) -> PathBuf {
        self.handoff_pending_dir().join("manifest.json")
    }

    pub fn signature_path(&self) -> PathBuf {
        self.handoff_pending_dir().join("manifest.json.sig")
    }

    pub fn archive_path(&self) -> PathBuf {
        self.handoff_pending_dir().join("archive.tar.gz")
    }

    pub fn status_path(&self) -> PathBuf {
        self.handoff_dir.join("status.json")
    }

    pub fn staging_dir(&self) -> PathBuf {
        self.handoff_dir.join("staging")
    }

    pub fn cancel_marker_path(&self, request_id: &str) -> PathBuf {
        self.handoff_pending_dir()
            .join(format!("cancel.{request_id}"))
    }
}

/// Fixed-schema handoff request written by `librarian` and read by `librarian-updater`.
/// Intentionally carries NO shell commands, NO URLs, and NO file paths.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ManagedRequest {
    pub schema_version: u32,
    pub request_id: String,
    /// `"upgrade"` or `"rollback"`.
    pub operation: String,
    pub target_version: String,
    pub requested_by: String,
    pub requested_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub channel: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub manifest_sha256: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub artifact_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub artifact_sha256: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub artifact_size: Option<u64>,
}

/// Progress and outcome written atomically by `librarian-updater` to `<handoff_dir>/status.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ManagedStatus {
    pub schema_version: u32,
    pub request_id: String,
    /// `"upgrade"` or `"rollback"`.
    pub operation: String,
    #[serde(default)]
    pub from_version: Option<String>,
    pub target_version: String,
    #[serde(default)]
    pub requested_by: Option<String>,
    /// `queued`, `verifying`, `backing_up`, `installing`, `restarting`, `rolling_back`,
    /// `completed`, `rolled_back`, `failed`, `cancelled`, `interrupted`.
    pub stage: String,
    pub message: String,
    #[serde(default)]
    pub recovery_hint: Option<String>,
    #[serde(default)]
    pub backup_snapshot_id: Option<String>,
    pub started_at: String,
    pub updated_at: String,
    #[serde(default)]
    pub finished_at: Option<String>,
    #[serde(default)]
    pub current_release: Option<String>,
    #[serde(default)]
    pub previous_release: Option<String>,
    #[serde(default)]
    pub in_progress: bool,
    #[serde(default)]
    pub failed: bool,
}

impl ManagedStatus {
    pub fn is_terminal(&self) -> bool {
        !self.in_progress
            || matches!(
                self.stage.as_str(),
                "completed" | "rolled_back" | "failed" | "cancelled" | "interrupted"
            )
    }

    pub fn can_cancel_in_helper(&self) -> bool {
        self.in_progress && matches!(self.stage.as_str(), "queued" | "verifying")
    }
}

pub fn new_request_id() -> String {
    format!("req-{}", Uuid::new_v4().simple())
}

/// Confirm the running executable and its parent directory are NOT writable by this process
/// (enforcing "no writable application executables" on managed installs).
pub fn executable_is_writable(exe: &Path) -> bool {
    if let Some(parent) = exe.parent()
        && dir_writable(parent)
    {
        return true;
    }
    fs::OpenOptions::new().write(true).open(exe).is_ok()
}

/// Read `<prefix>/previous` symlink (read-only) to find an installed rollback target distinct
/// from `<prefix>/current`.
pub fn previous_installed_version(prefix: &Path) -> Option<String> {
    let previous_link = prefix.join("previous");
    let target = fs::read_link(&previous_link).ok()?;
    let version = target.file_name()?.to_str()?.trim().to_string();
    parse_tag(&version)?;
    if let Ok(current_target) = fs::read_link(prefix.join("current"))
        && current_target.file_name().and_then(|n| n.to_str()) == Some(version.as_str())
    {
        return None;
    }
    let binary = prefix.join("releases").join(&version).join("librarian");
    binary.is_file().then_some(version)
}

/// Read `<prefix>/current` symlink target version (read-only).
pub fn current_installed_version(prefix: &Path) -> Option<String> {
    let target = fs::read_link(prefix.join("current")).ok()?;
    let version = target.file_name()?.to_str()?.trim().to_string();
    parse_tag(&version)?;
    Some(version)
}

/// Verify the handoff directory exists (or can be created) and is not a symlink.
pub fn ensure_handoff_ready(config: &ManagedConfig) -> Result<()> {
    if let Ok(meta) = fs::symlink_metadata(&config.handoff_dir)
        && meta.file_type().is_symlink()
    {
        bail!(
            "Managed updater handoff path {} must not be a symlink",
            config.handoff_dir.display()
        );
    }
    fs::create_dir_all(config.handoff_pending_dir()).with_context(|| {
        format!(
            "Managed updater handoff directory {} is not writable",
            config.handoff_pending_dir().display()
        )
    })?;
    if !dir_writable(&config.handoff_pending_dir()) {
        bail!(
            "Managed updater handoff directory {} is not writable by this service",
            config.handoff_pending_dir().display()
        );
    }
    Ok(())
}

/// Read the latest managed helper status from `<handoff_dir>/status.json`, if present and valid.
pub fn read_status(config: &ManagedConfig) -> Option<ManagedStatus> {
    let path = config.status_path();
    let meta = fs::symlink_metadata(&path).ok()?;
    if !meta.file_type().is_file() {
        return None;
    }
    let bytes = fs::read(&path).ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn write_atomic_regular(path: &Path, bytes: &[u8]) -> Result<()> {
    if let Ok(meta) = fs::symlink_metadata(path)
        && meta.file_type().is_symlink()
    {
        bail!("refusing to write through symlink {}", path.display());
    }
    let tmp = path.with_extension("tmp");
    if let Ok(meta) = fs::symlink_metadata(&tmp)
        && meta.file_type().is_symlink()
    {
        bail!("refusing to write through symlink {}", tmp.display());
    }
    {
        let mut file = fs::File::create(&tmp)
            .with_context(|| format!("Could not create {}", tmp.display()))?;
        file.write_all(bytes)?;
        file.sync_all()?;
    }
    fs::rename(&tmp, path).with_context(|| format!("Could not write {}", path.display()))?;
    Ok(())
}

/// Stage verified manifest, signature, and archive into the fixed handoff folder and atomically
/// write `request.json` last so `librarian-updater.path` sees a complete handoff.
pub fn write_upgrade_handoff(
    config: &ManagedConfig,
    request: &ManagedRequest,
    raw_manifest: &[u8],
    raw_signature: &[u8],
    staged_archive: &Path,
) -> Result<()> {
    ensure_handoff_ready(config)?;
    if config.request_path().exists() {
        bail!("Another managed update request is already queued");
    }
    let pending_dir = config.handoff_pending_dir();
    if let Ok(meta) = fs::symlink_metadata(&pending_dir)
        && meta.file_type().is_symlink()
    {
        bail!("Managed updater handoff folder must not be a symlink");
    }

    write_atomic_regular(&config.manifest_path(), raw_manifest)?;
    write_atomic_regular(&config.signature_path(), raw_signature)?;
    let archive_dest = config.archive_path();
    if let Ok(meta) = fs::symlink_metadata(&archive_dest)
        && meta.file_type().is_symlink()
    {
        bail!("Refusing to overwrite symlink {}", archive_dest.display());
    }
    let _ = fs::remove_file(&archive_dest);
    if fs::rename(staged_archive, &archive_dest).is_err() {
        fs::copy(staged_archive, &archive_dest).with_context(|| {
            format!(
                "Could not copy verified archive into {}",
                archive_dest.display()
            )
        })?;
        let _ = fs::remove_file(staged_archive);
    }

    let request_bytes = serde_json::to_vec_pretty(request)?;
    write_atomic_regular(&config.request_path(), &request_bytes)?;
    Ok(())
}

/// Write an explicit rollback handoff request (no archive payload needed).
pub fn write_rollback_handoff(config: &ManagedConfig, request: &ManagedRequest) -> Result<()> {
    ensure_handoff_ready(config)?;
    if config.request_path().exists() {
        bail!("Another managed update request is already queued");
    }
    // Remove any stale payload files from an earlier upgrade handoff.
    let _ = fs::remove_file(config.manifest_path());
    let _ = fs::remove_file(config.signature_path());
    let _ = fs::remove_file(config.archive_path());
    let request_bytes = serde_json::to_vec_pretty(request)?;
    write_atomic_regular(&config.request_path(), &request_bytes)?;
    Ok(())
}

/// Request best-effort cancellation of a queued/verifying handoff before the helper switches releases.
pub fn write_cancel_marker(
    config: &ManagedConfig,
    request_id: &str,
    now: DateTime<Utc>,
) -> Result<()> {
    ensure_handoff_ready(config)?;
    let marker = config.cancel_marker_path(request_id);
    write_atomic_regular(&marker, format!("{}\n", now.to_rfc3339()).as_bytes())
}

/// Remove any pending unconsumed handoff files after a pre-handoff cancellation.
pub fn cleanup_staging(config: &ManagedConfig) {
    let _ = fs::remove_dir_all(config.staging_dir());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn previous_release_is_detected_read_only() {
        let dir = tempfile::tempdir().unwrap();
        let prefix = dir.path();
        fs::create_dir_all(prefix.join("releases/0.6.0")).unwrap();
        fs::create_dir_all(prefix.join("releases/0.7.0")).unwrap();
        fs::write(prefix.join("releases/0.6.0/librarian"), b"v6").unwrap();
        fs::write(prefix.join("releases/0.7.0/librarian"), b"v7").unwrap();
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink("releases/0.7.0", prefix.join("current")).unwrap();
            std::os::unix::fs::symlink("releases/0.6.0", prefix.join("previous")).unwrap();
            assert_eq!(current_installed_version(prefix).as_deref(), Some("0.7.0"));
            assert_eq!(previous_installed_version(prefix).as_deref(), Some("0.6.0"));
        }
    }

    #[test]
    fn handoff_writes_fixed_files_and_rejects_concurrent_request() {
        let dir = tempfile::tempdir().unwrap();
        let config = ManagedConfig {
            mode: ManagedMode::Systemd,
            handoff_dir: dir.path().join("updates"),
            release_prefix: dir.path().join("opt"),
            allow_writable_exe_in_tests: true,
        };
        let staged = dir.path().join("archive.tar.gz");
        fs::write(&staged, b"archive-bytes").unwrap();
        let req = ManagedRequest {
            schema_version: MANAGED_SCHEMA_VERSION,
            request_id: new_request_id(),
            operation: "upgrade".into(),
            target_version: "0.7.0".into(),
            requested_by: "admin".into(),
            requested_at: Utc::now().to_rfc3339(),
            channel: Some("stable".into()),
            manifest_sha256: Some("a".repeat(64)),
            artifact_name: Some("librarian-0.7.0-linux-x86_64.tar.gz".into()),
            artifact_sha256: Some("b".repeat(64)),
            artifact_size: Some(13),
        };
        write_upgrade_handoff(&config, &req, b"{}", b"{}", &staged).unwrap();
        assert!(config.request_path().is_file());
        assert!(config.manifest_path().is_file());
        assert!(config.signature_path().is_file());
        assert!(config.archive_path().is_file());

        // Second concurrent request is rejected while request.json is still present.
        let staged2 = dir.path().join("archive2.tar.gz");
        fs::write(&staged2, b"archive-bytes").unwrap();
        assert!(write_upgrade_handoff(&config, &req, b"{}", b"{}", &staged2).is_err());
    }
}
