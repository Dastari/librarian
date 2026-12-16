//! The Usenet download worker (design.md Q172).
//!
//! A `UsenetDownload` row moves through
//! `queued → downloading → verifying → (repairing) → importing → completed`, or ends `failed`
//! with a reason a person can act on. Every step is resumable:
//!
//! - files are written into the row's own job folder (`downloadPath`); a file whose articles
//!   were all fetched is listed in `.librarian-usenet.json` there and is not fetched again after
//!   a restart;
//! - a row in any unfinished state is picked up again when the worker starts;
//! - processing one row is serialised by a per-row lock, and a row that is already `completed`
//!   or `failed` is left alone, so two completions of the same download import once;
//! - the import itself is the shared torrent/Usenet import, which never overwrites a library
//!   file and records `PendingFileMatch` provenance with `sourceType = "usenet"`.
//!
//! A missing article is looked for on every enabled news server in priority order. Damage that
//! PAR2 can repair is repaired; damage it cannot, or damage with no PAR2 at all, fails the row.
//! A news server that refuses the sign-in fails the row at once (retrying would only lock the
//! account); a server that cannot be reached is retried with a growing delay.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow};
use async_trait::async_trait;
use futures::StreamExt;
use graphql_orm::graphql::filters::{BoolFilter, StringFilter};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncSeekExt, AsyncWriteExt};
use tokio::sync::Mutex;
use tracing::{debug, info, warn};

use super::nntp::{NewsServerConfig, NntpConnection, NntpError};
use super::nzb::{self, Nzb, NzbFile, NzbSegment};
use super::{par2, yenc};
use crate::db::Database;
use crate::graphql::entities::{
    UpdateUsenetDownloadInput, UsenetDownload, UsenetDownloadWhereInput, UsenetServer,
    UsenetServerWhereInput,
};
use crate::services::library_scan::{SourceFileImport, SourceProcessSummary};

pub const STATE_QUEUED: &str = "queued";
pub const STATE_DOWNLOADING: &str = "downloading";
pub const STATE_VERIFYING: &str = "verifying";
pub const STATE_REPAIRING: &str = "repairing";
pub const STATE_IMPORTING: &str = "importing";
pub const STATE_COMPLETED: &str = "completed";
pub const STATE_FAILED: &str = "failed";
pub const STATE_CANCELLED: &str = "cancelled";

/// States a row is still being worked on in (picked up again after a restart).
pub const ACTIVE_STATES: &[&str] = &[
    STATE_QUEUED,
    STATE_DOWNLOADING,
    STATE_VERIFYING,
    STATE_REPAIRING,
    STATE_IMPORTING,
];

/// Attempts after a transient failure (unreachable server) before the row fails.
pub const MAX_ATTEMPTS: i32 = 5;
/// File in a job folder recording which files are complete.
pub const RESUME_FILE: &str = ".librarian-usenet.json";

/// The job folder a download may write to: `<download dir>/usenet/<folder>`, as the server's own
/// grab makes it (`grab::queue_release`). Anything else (a relative path, `..`, a folder not
/// directly inside a `usenet` folder) is refused, so a row can never point the worker, or the
/// clean-up after import, at another folder.
pub(crate) fn job_dir(path: Option<&str>) -> Result<PathBuf, String> {
    let path = path.ok_or_else(|| "the download has no folder".to_string())?;
    let dir = PathBuf::from(path);
    let normal = dir.is_absolute()
        && dir.components().all(|part| {
            matches!(
                part,
                std::path::Component::RootDir
                    | std::path::Component::Prefix(_)
                    | std::path::Component::Normal(_)
            )
        });
    let folder_ok = dir
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| {
            nzb::safe_file_name(name).is_ok_and(|safe| safe == name) && !name.starts_with('.')
        });
    let parent_ok = dir
        .parent()
        .and_then(|parent| parent.file_name())
        .is_some_and(|name| name == "usenet");
    if normal && folder_ok && parent_ok {
        Ok(dir)
    } else {
        Err("the download's folder is not a Usenet job folder".to_string())
    }
}
/// Most connections one job opens at once, whatever the servers allow.
const MAX_JOB_CONNECTIONS: usize = 8;

/// Whether a row is still being worked on.
pub fn is_active(state: &str) -> bool {
    ACTIVE_STATES.contains(&state)
}

/// Hands a finished job's files to the library import.
#[async_trait]
pub trait UsenetImporter: Send + Sync {
    async fn import(&self, download_id: &str, files: Vec<SourceFileImport>)
    -> SourceProcessSummary;
}

/// Reveals a stored news server password (a credential envelope). Values never leave the worker.
pub type RevealPassword = Arc<dyn Fn(&str) -> Result<String> + Send + Sync>;

static WAKE: OnceLock<tokio::sync::Notify> = OnceLock::new();

fn wake_signal() -> &'static tokio::sync::Notify {
    WAKE.get_or_init(tokio::sync::Notify::new)
}

/// Ask the worker loop to look for work now (a grab was just queued).
pub fn wake() {
    wake_signal().notify_one();
}

pub(crate) fn job_lock(id: &str) -> Arc<Mutex<()>> {
    static LOCKS: OnceLock<std::sync::Mutex<HashMap<String, Arc<Mutex<()>>>>> = OnceLock::new();
    LOCKS
        .get_or_init(Default::default)
        .lock()
        .expect("usenet job locks")
        .entry(id.to_string())
        .or_default()
        .clone()
}

fn job_cancel_tokens()
-> &'static std::sync::Mutex<HashMap<String, tokio_util::sync::CancellationToken>> {
    static TOKENS: OnceLock<
        std::sync::Mutex<HashMap<String, tokio_util::sync::CancellationToken>>,
    > = OnceLock::new();
    TOKENS.get_or_init(Default::default)
}

fn register_job_cancel(id: &str) -> tokio_util::sync::CancellationToken {
    let token = tokio_util::sync::CancellationToken::new();
    job_cancel_tokens()
        .lock()
        .expect("usenet cancel tokens")
        .insert(id.to_string(), token.clone());
    token
}

fn clear_job_cancel(id: &str) {
    job_cancel_tokens()
        .lock()
        .expect("usenet cancel tokens")
        .remove(id);
}

/// Signal an active Usenet job to stop without importing or retrying.
pub fn cancel_active_job(id: &str) {
    if let Some(token) = job_cancel_tokens()
        .lock()
        .expect("usenet cancel tokens")
        .get(id)
        .cloned()
    {
        token.cancel();
    }
}

/// How one pass over a row ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProcessOutcome {
    /// Nothing to do: the row is finished (or gone).
    Skipped,
    Completed,
    Cancelled,
    Failed(String),
    /// A transient problem; the row stays active and is tried again later.
    Retry(String),
}

#[derive(Debug)]
enum JobError {
    /// Retrying cannot help: fail the row with this reason.
    Permanent(String),
    /// Might work later (a server that cannot be reached).
    Transient(String),
    /// Stopped at the user's request; never import, blocklist, or retry.
    Cancelled,
}

impl JobError {
    fn permanent(message: impl Into<String>) -> Self {
        Self::Permanent(message.into())
    }
}

impl From<anyhow::Error> for JobError {
    fn from(error: anyhow::Error) -> Self {
        Self::Permanent(format!("{error:#}"))
    }
}

/// What a job folder says is already done.
#[derive(Debug, Default, Serialize, Deserialize)]
struct ResumeState {
    /// Files whose every article was fetched (intact or recorded as damaged).
    complete: BTreeSet<String>,
    /// Per file, segment numbers that were missing everywhere or failed their CRC.
    damaged: BTreeMap<String, BTreeSet<u32>>,
}

impl ResumeState {
    fn load(dir: &Path) -> Self {
        std::fs::read(dir.join(RESUME_FILE))
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default()
    }

    fn save(&self, dir: &Path) -> Result<()> {
        let path = dir.join(RESUME_FILE);
        let temporary = dir.join(format!("{RESUME_FILE}.tmp"));
        std::fs::write(&temporary, serde_json::to_vec(self)?)?;
        std::fs::rename(temporary, path)?;
        Ok(())
    }

    fn damaged_articles(&self) -> usize {
        self.damaged.values().map(BTreeSet::len).sum()
    }
}

/// The worker. Built per pass from the running services, or directly in tests.
pub struct UsenetWorker {
    pub db: Database,
    pub reveal: RevealPassword,
    pub importer: Arc<dyn UsenetImporter>,
    pub connect_timeout: Duration,
    pub read_timeout: Duration,
}

fn string_eq(value: &str) -> StringFilter {
    StringFilter {
        eq: Some(value.to_string()),
        ..Default::default()
    }
}

fn now() -> String {
    chrono::Utc::now().to_rfc3339()
}

impl UsenetWorker {
    /// Enabled news servers in priority order, with their passwords revealed. A server that
    /// needs a password it does not have (or cannot read) is an error naming it.
    pub async fn news_servers(&self) -> Result<Vec<NewsServerConfig>, JobErrorView> {
        load_news_servers(
            &self.db,
            &self.reveal,
            self.connect_timeout,
            self.read_timeout,
        )
        .await
        .map_err(JobErrorView)
    }

    /// Rows are written through the entity layer: `UsenetDownload` has no generated GraphQL
    /// write roots (only the server's grab and this worker write it; design.md Q172).
    async fn update(&self, id: &str, input: UpdateUsenetDownloadInput) -> Result<()> {
        UsenetDownload::update_by_id(&self.db, &id.to_string(), input)
            .await
            .map(|_| ())
            .map_err(Into::into)
    }

    async fn set_state(&self, id: &str, state: &str) -> Result<()> {
        self.update(
            id,
            UpdateUsenetDownloadInput {
                state: Some(state.to_string()),
                ..Default::default()
            },
        )
        .await
    }

    /// Rows still to be worked on, oldest first.
    pub async fn pending(&self) -> Result<Vec<UsenetDownload>> {
        let rows = UsenetDownload::query(self.db.pool())
            .filter(UsenetDownloadWhereInput::default())
            .fetch_all()
            .await?;
        let mut rows: Vec<UsenetDownload> = rows
            .into_iter()
            .filter(|row| is_active(&row.state))
            .collect();
        rows.sort_by(|a, b| a.created_at.cmp(&b.created_at));
        Ok(rows)
    }

    /// Whether a row that failed transiently has waited long enough to try again.
    pub fn due(row: &UsenetDownload, now: chrono::DateTime<chrono::Utc>) -> bool {
        if row.retry_count <= 0 {
            return true;
        }
        let wait = chrono::Duration::seconds(60 * i64::from(row.retry_count.min(30)));
        // `updated_at` may be RFC 3339, SQLite's `YYYY-MM-DD HH:MM:SS` or epoch seconds.
        let value = row.updated_at.as_str();
        let at = chrono::DateTime::parse_from_rfc3339(value)
            .map(|at| at.with_timezone(&chrono::Utc))
            .ok()
            .or_else(|| {
                ["%Y-%m-%d %H:%M:%S%.f", "%Y-%m-%dT%H:%M:%S%.f"]
                    .iter()
                    .find_map(|format| chrono::NaiveDateTime::parse_from_str(value, format).ok())
                    .map(|naive| naive.and_utc())
            })
            .or_else(|| {
                value
                    .parse::<i64>()
                    .ok()
                    .and_then(|seconds| chrono::DateTime::from_timestamp(seconds, 0))
            });
        at.is_none_or(|at| now - at >= wait)
    }

    /// Run one row as far as it can go.
    pub async fn process(&self, id: &str) -> Result<ProcessOutcome> {
        let lock = job_lock(id);
        let _one_at_a_time = lock.lock().await;
        let Some(row) = UsenetDownload::get(self.db.pool(), &id.to_string()).await? else {
            return Ok(ProcessOutcome::Skipped);
        };
        if !is_active(&row.state) {
            return Ok(ProcessOutcome::Skipped);
        }
        let job_cancel = register_job_cancel(&row.id);
        let outcome = self.run(&row, &job_cancel).await;
        clear_job_cancel(&row.id);
        match outcome {
            Ok(()) => Ok(ProcessOutcome::Completed),
            Err(JobError::Cancelled) => {
                info!(download_id = %row.id, name = %row.nzb_name,
                    "Usenet download cancelled: '{}'", row.nzb_name);
                if let Ok(dir) = job_dir(row.download_path.as_deref()) {
                    let _ = tokio::fs::remove_dir_all(&dir).await;
                }
                Ok(ProcessOutcome::Cancelled)
            }
            Err(JobError::Permanent(reason)) => {
                if self.is_cancelled(&row.id, &job_cancel).await {
                    if let Ok(dir) = job_dir(row.download_path.as_deref()) {
                        let _ = tokio::fs::remove_dir_all(&dir).await;
                    }
                    return Ok(ProcessOutcome::Cancelled);
                }
                warn!(download_id = %row.id, name = %row.nzb_name, reason = %reason,
                    "Usenet download failed: '{}': {reason}", row.nzb_name);
                self.fail(&row, &reason).await?;
                Ok(ProcessOutcome::Failed(reason))
            }
            Err(JobError::Transient(reason)) => {
                if self.is_cancelled(&row.id, &job_cancel).await {
                    if let Ok(dir) = job_dir(row.download_path.as_deref()) {
                        let _ = tokio::fs::remove_dir_all(&dir).await;
                    }
                    return Ok(ProcessOutcome::Cancelled);
                }
                let attempts = row.retry_count + 1;
                if attempts >= MAX_ATTEMPTS {
                    let reason = format!("{reason} (gave up after {attempts} attempts)");
                    self.fail(&row, &reason).await?;
                    return Ok(ProcessOutcome::Failed(reason));
                }
                warn!(download_id = %row.id, attempts, reason = %reason,
                    "Usenet download will be retried: '{}': {reason}", row.nzb_name);
                self.update(
                    &row.id,
                    UpdateUsenetDownloadInput {
                        state: Some(STATE_QUEUED.to_string()),
                        retry_count: Some(attempts),
                        error_message: Some(Some(reason.clone())),
                        ..Default::default()
                    },
                )
                .await?;
                Ok(ProcessOutcome::Retry(reason))
            }
        }
    }

    async fn is_cancelled(&self, id: &str, token: &tokio_util::sync::CancellationToken) -> bool {
        if token.is_cancelled() {
            return true;
        }
        matches!(
            UsenetDownload::get(self.db.pool(), &id.to_string()).await,
            Ok(Some(current)) if current.state == STATE_CANCELLED
        )
    }

    async fn fail(&self, row: &UsenetDownload, reason: &str) -> Result<()> {
        self.update(
            &row.id,
            UpdateUsenetDownloadInput {
                state: Some(STATE_FAILED.to_string()),
                error_message: Some(Some(reason.to_string())),
                download_speed: Some(Some(0)),
                eta_seconds: Some(None),
                ..Default::default()
            },
        )
        .await?;
        blocklist_failed_release(&self.db, row, reason).await;
        Ok(())
    }

    async fn run(
        &self,
        row: &UsenetDownload,
        cancel: &tokio_util::sync::CancellationToken,
    ) -> Result<(), JobError> {
        if self.is_cancelled(&row.id, cancel).await {
            return Err(JobError::Cancelled);
        }
        let data = row
            .nzb_data
            .as_deref()
            .ok_or_else(|| JobError::permanent("the download has no NZB saved"))?;
        let nzb = nzb::parse(data.as_bytes())
            .map_err(|error| JobError::permanent(format!("the NZB was refused: {error}")))?;
        let dir = job_dir(row.download_path.as_deref()).map_err(JobError::Permanent)?;
        tokio::fs::create_dir_all(&dir).await.map_err(|error| {
            JobError::Transient(format!("the download folder cannot be made: {error}"))
        })?;

        if row.state != STATE_IMPORTING {
            let servers = self
                .news_servers()
                .await
                .map_err(|JobErrorView(error)| JobError::Permanent(error))?;
            if self.is_cancelled(&row.id, cancel).await {
                return Err(JobError::Cancelled);
            }
            self.set_state(&row.id, STATE_DOWNLOADING).await?;
            let (index, data_files, volumes) = plan_files(&nzb);
            let mut resume = ResumeState::load(&dir);
            let mut progress = Progress::new(self, row, &nzb);
            let mut first: Vec<&NzbFile> = index.into_iter().collect();
            first.extend(data_files);
            fetch_files(&first, &dir, &servers, &mut resume, &mut progress, cancel).await?;

            if self.is_cancelled(&row.id, cancel).await {
                return Err(JobError::Cancelled);
            }
            self.set_state(&row.id, STATE_VERIFYING).await?;
            self.verify_and_repair(
                row,
                &dir,
                &volumes,
                &servers,
                &mut resume,
                &mut progress,
                cancel,
            )
            .await?;
            if self.is_cancelled(&row.id, cancel).await {
                return Err(JobError::Cancelled);
            }
            self.update(
                &row.id,
                UpdateUsenetDownloadInput {
                    state: Some(STATE_IMPORTING.to_string()),
                    progress: Some(Some("100".to_string())),
                    download_speed: Some(Some(0)),
                    eta_seconds: Some(Some(0)),
                    completed_at: Some(Some(now())),
                    error_message: Some(None),
                    ..Default::default()
                },
            )
            .await?;
        }

        if self.is_cancelled(&row.id, cancel).await {
            return Err(JobError::Cancelled);
        }
        let files = finished_files(&dir)?;
        if files.is_empty() {
            return Err(JobError::permanent(
                "the download finished with no files to import",
            ));
        }
        info!(download_id = %row.id, files = files.len(),
            "Usenet download '{}' verified; importing {} file(s)", row.nzb_name, files.len());
        let summary = self.importer.import(&row.id, files).await;
        let extraction_failed = summary.files_processed == 0
            && summary
                .messages
                .iter()
                .any(|message| message.starts_with("Extraction failed"));
        if extraction_failed {
            let reason = summary
                .messages
                .iter()
                .find(|message| message.starts_with("Extraction failed"))
                .cloned()
                .unwrap_or_else(|| "the archive could not be unpacked".to_string());
            return Err(JobError::Permanent(reason));
        }
        let refreshed = UsenetDownload::get(self.db.pool(), &row.id)
            .await
            .map_err(|error| JobError::Transient(error.to_string()))?;
        let status = refreshed
            .as_ref()
            .and_then(|row| row.post_process_status.clone());
        if status.as_deref() == Some("failed") {
            return Err(JobError::Permanent(
                summary
                    .error
                    .unwrap_or_else(|| "the import failed".to_string()),
            ));
        }
        if !summary.success && status.is_none() {
            return Err(JobError::Transient(summary.error.unwrap_or_else(|| {
                "the library import service is unavailable".to_string()
            })));
        }
        self.set_state(&row.id, STATE_COMPLETED).await?;
        if status.as_deref() == Some("completed") {
            // Everything is in the library (copied, never moved): the job folder is spent.
            if let Err(error) = tokio::fs::remove_dir_all(&dir).await {
                debug!(download_id = %row.id, error = %error, "Could not remove a finished Usenet job folder");
            }
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    async fn verify_and_repair(
        &self,
        row: &UsenetDownload,
        dir: &Path,
        volumes: &[&NzbFile],
        servers: &[NewsServerConfig],
        resume: &mut ResumeState,
        progress: &mut Progress<'_>,
        cancel: &tokio_util::sync::CancellationToken,
    ) -> Result<(), JobError> {
        let par2_paths = |dir: &Path| -> Vec<PathBuf> {
            let mut paths: Vec<PathBuf> = std::fs::read_dir(dir)
                .map(|entries| {
                    entries
                        .flatten()
                        .map(|entry| entry.path())
                        .filter(|path| {
                            path.extension()
                                .is_some_and(|ext| ext.eq_ignore_ascii_case("par2"))
                        })
                        .collect()
                })
                .unwrap_or_default();
            paths.sort();
            paths
        };
        let paths = par2_paths(dir);
        if paths.is_empty() {
            let damaged = resume.damaged_articles();
            if damaged > 0 {
                return Err(JobError::Permanent(format!(
                    "{damaged} article(s) are missing or damaged and the release has no PAR2 files to repair them"
                )));
            }
            return Ok(());
        }
        let dir_owned = dir.to_path_buf();
        let check = move |paths: Vec<PathBuf>, dir: PathBuf| async move {
            tokio::task::spawn_blocking(move || -> Result<(par2::Par2Set, par2::Verification)> {
                let set = par2::read_set(&paths)?;
                if !set.is_usable() {
                    anyhow::bail!("the PAR2 files do not describe the release");
                }
                par2::restore_names(&set, &dir)?;
                let verdict = par2::verify(&set, &dir)?;
                Ok((set, verdict))
            })
            .await
            .map_err(|error| anyhow!("verification stopped: {error}"))?
        };
        let (_, verdict) = check(paths, dir_owned.clone())
            .await
            .map_err(|error| JobError::Permanent(format!("verification failed: {error:#}")))?;
        if verdict == par2::Verification::Intact {
            return Ok(());
        }
        // Damage: fetch the recovery volumes (left until now) and repair.
        if self.is_cancelled(&row.id, cancel).await {
            return Err(JobError::Cancelled);
        }
        self.set_state(&row.id, STATE_REPAIRING).await?;
        if !volumes.is_empty() {
            fetch_files(volumes, dir, servers, resume, progress, cancel).await?;
        }
        let (set, verdict) = check(par2_paths(dir), dir_owned.clone())
            .await
            .map_err(|error| JobError::Permanent(format!("verification failed: {error:#}")))?;
        match verdict {
            par2::Verification::Intact => Ok(()),
            par2::Verification::Unrepairable {
                damaged_slices,
                available,
            } => Err(JobError::Permanent(format!(
                "the release is too damaged to repair: {damaged_slices} damaged slice(s), {available} recovery block(s)"
            ))),
            par2::Verification::Repairable { damaged_slices, .. } => {
                info!(download_id = %row.id, damaged_slices,
                    "Repairing Usenet download '{}' ({damaged_slices} slice(s))", row.nzb_name);
                let dir = dir_owned.clone();
                let repaired = tokio::task::spawn_blocking(move || par2::repair(&set, &dir))
                    .await
                    .map_err(|error| JobError::Permanent(format!("repair stopped: {error}")))?
                    .map_err(|error| JobError::Permanent(format!("repair failed: {error:#}")))?;
                info!(download_id = %row.id, repaired, "Repaired {repaired} slice(s)");
                Ok(())
            }
        }
    }
}

/// An error message from loading news servers, for people.
#[derive(Debug)]
pub struct JobErrorView(pub String);

/// Enabled news servers in priority order, passwords revealed.
pub async fn load_news_servers(
    db: &Database,
    reveal: &RevealPassword,
    connect_timeout: Duration,
    read_timeout: Duration,
) -> Result<Vec<NewsServerConfig>, String> {
    let rows = UsenetServer::query(db.pool())
        .filter(UsenetServerWhereInput {
            enabled: Some(BoolFilter {
                eq: Some(true),
                ..Default::default()
            }),
            ..Default::default()
        })
        .fetch_all()
        .await
        .map_err(|error| format!("the news servers could not be read: {error}"))?;
    if rows.is_empty() {
        return Err("no news server is set up: add one in Settings › Downloads".to_string());
    }
    let mut rows = rows;
    rows.sort_by_key(|row| row.priority);
    let mut usable = Vec::new();
    let mut problems = Vec::new();
    for row in rows {
        match server_config(&row, reveal, connect_timeout, read_timeout) {
            Ok(config) => usable.push(config),
            Err(why) => {
                warn!(
                    server = %row.name,
                    reason = %why,
                    "Skipping misconfigured enabled news server '{}': {}",
                    row.name,
                    why
                );
                problems.push(why);
            }
        }
    }
    if usable.is_empty() {
        return Err(problems.join("; "));
    }
    Ok(usable)
}

/// One row as a connection config. Errors name the server and what is missing, never a value.
pub fn server_config(
    row: &UsenetServer,
    reveal: &RevealPassword,
    connect_timeout: Duration,
    read_timeout: Duration,
) -> Result<NewsServerConfig, String> {
    let username = row.username.clone().filter(|user| !user.trim().is_empty());
    let password = match row.encrypted_password.as_deref().filter(|p| !p.is_empty()) {
        Some(stored) => Some(reveal(stored).map_err(|_| {
            format!(
                "the news server {} cannot read its saved password: enter it again",
                row.name
            )
        })?),
        None => None,
    };
    if username.is_some() && password.is_none() {
        return Err(format!(
            "the news server {} has no saved password",
            row.name
        ));
    }
    let port = u16::try_from(row.port)
        .ok()
        .filter(|port| *port > 0)
        .ok_or_else(|| format!("the news server {} has an invalid port", row.name))?;
    if row.host.trim().is_empty() {
        return Err(format!("the news server {} has no host", row.name));
    }
    Ok(NewsServerConfig {
        id: row.id.clone(),
        name: row.name.clone(),
        host: row.host.trim().to_string(),
        port,
        use_tls: row.use_ssl,
        username,
        password,
        connections: usize::try_from(row.connections).unwrap_or(1).clamp(1, 50),
        priority: row.priority,
        connect_timeout,
        read_timeout,
    })
}

/// The PAR2 index (the smallest `.par2`), the files to download first, and the PAR2 recovery
/// volumes, fetched only when there is damage to repair.
fn plan_files(nzb: &Nzb) -> (Option<&NzbFile>, Vec<&NzbFile>, Vec<&NzbFile>) {
    let mut par2: Vec<&NzbFile> = nzb.files.iter().filter(|file| file.is_par2()).collect();
    par2.sort_by_key(|file| file.declared_bytes());
    let index = par2.first().copied();
    let volumes = par2.into_iter().skip(1).collect();
    let data = nzb.files.iter().filter(|file| !file.is_par2()).collect();
    (index, data, volumes)
}

/// Files of a finished job to import, in a stable order (the order is the file index the
/// import records). PAR2 files, the resume file and staging folders are left out.
pub fn finished_files(dir: &Path) -> Result<Vec<SourceFileImport>> {
    let mut names: Vec<(String, u64)> = std::fs::read_dir(dir)
        .with_context(|| format!("the download folder {} cannot be read", dir.display()))?
        .flatten()
        .filter_map(|entry| {
            let metadata = entry.metadata().ok()?;
            if !metadata.is_file() {
                return None;
            }
            let name = entry.file_name().to_string_lossy().to_string();
            if name.starts_with('.') || name.to_ascii_lowercase().ends_with(".par2") {
                return None;
            }
            Some((name, metadata.len()))
        })
        .collect();
    names.sort();
    Ok(names
        .into_iter()
        .enumerate()
        .map(|(index, (name, size))| SourceFileImport {
            source_path: dir.join(&name).to_string_lossy().to_string(),
            relative_path: name,
            file_size: i64::try_from(size).unwrap_or(i64::MAX),
            downloaded_bytes: i64::try_from(size).unwrap_or(i64::MAX),
            file_index: Some(i32::try_from(index).unwrap_or(i32::MAX)),
        })
        .collect())
}

/// Progress written to the row at most once a second.
struct Progress<'a> {
    worker: &'a UsenetWorker,
    id: String,
    total: u64,
    done: u64,
    started: Instant,
    last_write: Instant,
}

impl<'a> Progress<'a> {
    fn new(worker: &'a UsenetWorker, row: &UsenetDownload, nzb: &Nzb) -> Self {
        Self {
            worker,
            id: row.id.clone(),
            total: nzb.declared_bytes().max(1),
            done: 0,
            started: Instant::now(),
            last_write: Instant::now() - Duration::from_secs(10),
        }
    }

    async fn add(&mut self, bytes: u64) {
        self.done += bytes;
        if self.last_write.elapsed() < Duration::from_secs(1) {
            return;
        }
        self.last_write = Instant::now();
        let elapsed = self.started.elapsed().as_secs_f64().max(0.001);
        let speed = (self.done as f64 / elapsed) as i64;
        let remaining = self.total.saturating_sub(self.done);
        let eta = if speed > 0 {
            Some(i64::try_from(remaining).unwrap_or(i64::MAX) / speed)
        } else {
            None
        };
        let percent = (self.done as f64 / self.total as f64 * 100.0).min(99.9);
        let _ = self
            .worker
            .update(
                &self.id,
                UpdateUsenetDownloadInput {
                    progress: Some(Some(format!("{percent:.1}"))),
                    downloaded_bytes: Some(Some(i64::try_from(self.done).unwrap_or(i64::MAX))),
                    download_speed: Some(Some(i32::try_from(speed).unwrap_or(i32::MAX))),
                    eta_seconds: Some(eta.map(|eta| i32::try_from(eta).unwrap_or(i32::MAX))),
                    ..Default::default()
                },
            )
            .await;
    }
}

/// Connections, per server, shared by one job's fetches.
struct Pool {
    servers: Vec<NewsServerConfig>,
    idle: Mutex<Vec<Vec<NntpConnection>>>,
    permits: Vec<tokio::sync::Semaphore>,
}

enum Fetched {
    Body(Vec<u8>),
    /// Not on any server.
    Missing,
}

impl Pool {
    fn new(servers: &[NewsServerConfig]) -> Self {
        Self {
            servers: servers.to_vec(),
            idle: Mutex::new(servers.iter().map(|_| Vec::new()).collect()),
            permits: servers
                .iter()
                .map(|server| tokio::sync::Semaphore::new(server.connections))
                .collect(),
        }
    }

    fn concurrency(&self) -> usize {
        self.servers
            .first()
            .map(|server| server.connections)
            .unwrap_or(1)
            .clamp(1, MAX_JOB_CONNECTIONS)
    }

    async fn fetch(&self, message_id: &str) -> Result<Fetched, JobError> {
        let mut unreachable: Option<String> = None;
        for (index, server) in self.servers.iter().enumerate() {
            let _permit = self.permits[index]
                .acquire()
                .await
                .map_err(|_| JobError::Transient("the worker is stopping".into()))?;
            // One retry with a fresh connection: a server may have closed an idle one.
            for attempt in 0..2 {
                let idle = self.idle.lock().await[index].pop();
                let mut connection = match idle {
                    Some(connection) => connection,
                    None => match NntpConnection::connect(server).await {
                        Ok(connection) => connection,
                        Err(NntpError::Auth(why)) => {
                            return Err(JobError::Permanent(format!(
                                "the news server {} refused the sign-in: {why}",
                                server.name
                            )));
                        }
                        Err(error) => {
                            unreachable = Some(format!("{}: {error}", server.name));
                            break;
                        }
                    },
                };
                match connection.body(message_id).await {
                    Ok(body) => {
                        self.idle.lock().await[index].push(connection);
                        return Ok(Fetched::Body(body));
                    }
                    Err(NntpError::NoSuchArticle) => {
                        self.idle.lock().await[index].push(connection);
                        break;
                    }
                    Err(NntpError::Auth(why)) => {
                        return Err(JobError::Permanent(format!(
                            "the news server {} refused the sign-in: {why}",
                            server.name
                        )));
                    }
                    Err(error) => {
                        if attempt == 1 {
                            unreachable = Some(format!("{}: {error}", server.name));
                        }
                    }
                }
            }
        }
        match unreachable {
            Some(why) => Err(JobError::Transient(why)),
            None => Ok(Fetched::Missing),
        }
    }

    async fn close(self) {
        for connections in self.idle.into_inner() {
            for connection in connections {
                connection.quit().await;
            }
        }
    }
}

/// Fetch every file not already complete, recording damage in `resume`.
async fn fetch_files(
    files: &[&NzbFile],
    dir: &Path,
    servers: &[NewsServerConfig],
    resume: &mut ResumeState,
    progress: &mut Progress<'_>,
    cancel: &tokio_util::sync::CancellationToken,
) -> Result<(), JobError> {
    let pool = Pool::new(servers);
    let result = async {
        for file in files {
            if cancel.is_cancelled() {
                return Err(JobError::Cancelled);
            }
            if resume.complete.contains(&file.name) && dir.join(&file.name).is_file() {
                progress.add(file.declared_bytes()).await;
                continue;
            }
            let damaged = fetch_file(&pool, file, dir, progress, cancel).await?;
            if damaged.is_empty() {
                resume.damaged.remove(&file.name);
            } else {
                resume.damaged.insert(file.name.clone(), damaged);
            }
            resume.complete.insert(file.name.clone());
            resume.save(dir).map_err(|error| {
                JobError::Transient(format!("progress could not be saved: {error}"))
            })?;
        }
        Ok(())
    }
    .await;
    pool.close().await;
    result
}

/// Fetch one file's articles (a few at once) and write each decoded part where it belongs.
/// Returns the numbers of the segments that were missing or damaged.
async fn fetch_file(
    pool: &Pool,
    file: &NzbFile,
    dir: &Path,
    progress: &mut Progress<'_>,
    cancel: &tokio_util::sync::CancellationToken,
) -> Result<BTreeSet<u32>, JobError> {
    if cancel.is_cancelled() {
        return Err(JobError::Cancelled);
    }
    let path = dir.join(&file.name);
    let partial = dir.join(format!(".{}.part", file.name));
    let mut output = tokio::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(&partial)
        .await
        .map_err(|error| JobError::Transient(format!("cannot write {}: {error}", file.name)))?;
    let mut damaged = BTreeSet::new();
    let mut size: Option<u64> = None;
    // Owned segments: a borrowed one makes the future's lifetime higher-ranked, which a
    // spawned task cannot prove `Send` for.
    let mut results = futures::stream::iter(file.segments.iter().cloned())
        .map(|segment: NzbSegment| async move {
            let fetched = pool.fetch(&segment.message_id).await;
            (segment, fetched)
        })
        .buffer_unordered(pool.concurrency());
    loop {
        let next = tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                drop(results);
                drop(output);
                let _ = tokio::fs::remove_file(&partial).await;
                return Err(JobError::Cancelled);
            }
            item = results.next() => item,
        };
        let Some((segment, result)) = next else {
            break;
        };
        progress.add(segment.bytes).await;
        let body = match result? {
            Fetched::Body(body) => body,
            Fetched::Missing => {
                damaged.insert(segment.number);
                continue;
            }
        };
        let decoded = match tokio::task::spawn_blocking(move || yenc::decode_article(&body))
            .await
            .map_err(|error| JobError::Transient(format!("decoding stopped: {error}")))?
        {
            Ok(decoded) => decoded,
            Err(_) => {
                damaged.insert(segment.number);
                continue;
            }
        };
        let file_size = *size.get_or_insert(decoded.file_size);
        if decoded.file_size != file_size || decoded.offset + decoded.data.len() as u64 > file_size
        {
            damaged.insert(segment.number);
            continue;
        }
        if !decoded.intact {
            damaged.insert(segment.number);
        }
        // Damaged bytes are still written: PAR2 finds the bad slices by checksum, and the
        // good bytes around them count toward verification.
        let written = match output.seek(std::io::SeekFrom::Start(decoded.offset)).await {
            Ok(_) => output.write_all(&decoded.data).await,
            Err(error) => Err(error),
        };
        written
            .map_err(|error| JobError::Transient(format!("cannot write {}: {error}", file.name)))?;
    }
    drop(results);
    if let Some(size) = size {
        output
            .set_len(size)
            .await
            .map_err(|error| JobError::Transient(format!("cannot write {}: {error}", file.name)))?;
    }
    output
        .sync_all()
        .await
        .map_err(|error| JobError::Transient(format!("cannot write {}: {error}", file.name)))?;
    drop(output);
    if size.is_some() {
        tokio::fs::rename(&partial, &path)
            .await
            .map_err(|error| JobError::Transient(format!("cannot write {}: {error}", file.name)))?;
    } else {
        // Not one article arrived: there is no file at all.
        let _ = tokio::fs::remove_file(&partial).await;
    }
    Ok(damaged)
}

/// A release that failed is not grabbed again: its guid goes on the release blocklist when the
/// row kept one (a guid with a credential in it is never stored, so it cannot be listed).
pub(crate) async fn blocklist_failed_release(db: &Database, row: &UsenetDownload, reason: &str) {
    let Some(guid) = row.source_guid.clone() else {
        return;
    };
    let already = crate::graphql::entities::ReleaseBlocklist::query(db.pool())
        .filter(crate::graphql::entities::ReleaseBlocklistWhereInput {
            guid: Some(string_eq(&guid)),
            ..Default::default()
        })
        .fetch_all()
        .await
        .map(|rows| !rows.is_empty())
        .unwrap_or(false);
    if already {
        return;
    }
    // Same entity write the torrent retry sweep makes for a dead release.
    let result = crate::graphql::entities::ReleaseBlocklist::insert(
        db,
        crate::graphql::entities::CreateReleaseBlocklistInput {
            info_hash: None,
            guid: Some(guid),
            title: row.nzb_name.clone(),
            source_id: row.indexer_id.clone(),
            reason: format!("Usenet download failed: {reason}"),
            show_id: row.show_id.clone(),
            movie_id: row.movie_id.clone(),
            album_id: row.album_id.clone(),
            audiobook_id: row.audiobook_id.clone(),
            expires_at: None,
        },
    )
    .await;
    if let Err(error) = result {
        warn!(download_id = %row.id, error = %error, "Could not blocklist a failed Usenet release");
    }
}

/// Look for an active row of the same NZB (by its hash): a second grab of the same release is
/// not queued twice.
pub async fn find_by_hash(db: &Database, hash: &str) -> Result<Vec<UsenetDownload>> {
    Ok(UsenetDownload::query(db.pool())
        .filter(UsenetDownloadWhereInput {
            nzb_hash: Some(string_eq(hash)),
            ..Default::default()
        })
        .fetch_all()
        .await?)
}

// ---------------------------------------------------------------------------
// Production loop
// ---------------------------------------------------------------------------

/// Hands finished files to the running library service.
pub struct LibraryImporter {
    pub manager: Arc<crate::services::ServicesManager>,
}

#[async_trait]
impl UsenetImporter for LibraryImporter {
    async fn import(
        &self,
        download_id: &str,
        files: Vec<SourceFileImport>,
    ) -> SourceProcessSummary {
        match self.manager.get_library_scan().await {
            Some(library) => {
                library
                    .process_usenet_source_files(
                        &crate::services::graphql::AuthUser::system_admin(),
                        download_id,
                        files,
                    )
                    .await
            }
            None => SourceProcessSummary {
                success: false,
                files_processed: 0,
                files_failed: files.len() as i32,
                messages: vec!["the library service is not running".to_string()],
                error: Some("the library service is not running".to_string()),
            },
        }
    }
}

/// The password reveal of the running sources service.
pub async fn reveal_from(manager: &crate::services::ServicesManager) -> RevealPassword {
    let sources = match manager.get_sources().await {
        Some(service) => service.get_manager().await,
        None => None,
    };
    Arc::new(move |stored: &str| match &sources {
        Some(sources) => sources.encryption().reveal(stored),
        None if crate::services::sources::encryption::CredentialEncryption::looks_like_envelope(
            stored,
        ) =>
        {
            Err(anyhow!("no credential key is loaded"))
        }
        None => Ok(stored.to_string()),
    })
}

/// Build a worker from the running services, if they are up.
pub async fn worker_from(manager: &Arc<crate::services::ServicesManager>) -> Option<UsenetWorker> {
    let db = manager.get_database().await?.pool().clone();
    Some(UsenetWorker {
        db,
        reveal: reveal_from(manager).await,
        importer: Arc::new(LibraryImporter {
            manager: manager.clone(),
        }),
        connect_timeout: Duration::from_secs(15),
        read_timeout: Duration::from_secs(60),
    })
}

/// The background loop: work through active rows oldest first, then wait for a grab (or a
/// minute). Rows left unfinished by a stop or a crash are picked up on the first pass.
pub async fn run_loop(
    manager: Arc<crate::services::ServicesManager>,
    token: tokio_util::sync::CancellationToken,
    startup_delay: Duration,
    poll: Duration,
) {
    run_loop_with_clock(
        manager,
        token,
        startup_delay,
        poll,
        crate::jobs::auto_recovery::Clock::system(),
    )
    .await;
}

/// [`run_loop`] driven by an injected [`crate::jobs::auto_recovery::Clock`].
pub async fn run_loop_with_clock(
    manager: Arc<crate::services::ServicesManager>,
    token: tokio_util::sync::CancellationToken,
    startup_delay: Duration,
    poll: Duration,
    clock: crate::jobs::auto_recovery::Clock,
) {
    // A grab during the start-up delay starts work at once; otherwise unfinished rows are
    // resumed when the delay is over.
    tokio::select! {
        _ = token.cancelled() => return,
        _ = tokio::time::sleep(startup_delay) => {}
        _ = wake_signal().notified() => {}
    }
    loop {
        let pass = async {
            let Some(worker) = worker_from(&manager).await else {
                return;
            };
            let rows = match worker.pending().await {
                Ok(rows) => rows,
                Err(error) => {
                    warn!(error = %error, "Could not read the Usenet queue");
                    return;
                }
            };
            let now = clock.now();
            for row in rows.into_iter().filter(|row| UsenetWorker::due(row, now)) {
                if let Err(error) = worker.process(&row.id).await {
                    warn!(download_id = %row.id, error = %error, "Usenet download could not be processed");
                }
            }
        };
        tokio::select! {
            _ = token.cancelled() => return,
            _ = pass => {}
        }
        tokio::select! {
            _ = token.cancelled() => return,
            _ = wake_signal().notified() => {}
            _ = tokio::time::sleep(poll) => {}
        }
    }
}
