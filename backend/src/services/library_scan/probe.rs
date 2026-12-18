//! FFprobe scheduling, timeouts and recovery (issue #71).
//!
//! Every ffprobe the server starts takes a slot from one process-wide pool, so analysis, imports
//! and identification together never run more probes than the machine was given workers for.
//! A job records how long it waited in the queue, how long for a slot and how long the probe
//! itself ran, so a saturated queue is not mistaken for a slow file.
//!
//! A failed probe is not always a bad file. When ffprobe times out or reports an I/O error, the
//! storage is asked directly (open and read the first bytes, with its own deadline):
//!
//! * the storage is slow or unreachable: the failure is transient and the job is retried later,
//!   with backoff, up to [`MAX_ANALYSIS_ATTEMPTS`]. The file shows an informational
//!   `ANALYSIS_RETRY_SCHEDULED` issue with the attempt and the next retry time while it waits,
//!   and it is not counted as failed;
//! * the file is gone, or its record changed (moved, replaced) while the probe ran: the outcome is
//!   stale. It is dropped, and a replaced file is analysed again as it is now;
//! * the storage answers promptly: the file is the problem, and the failure is recorded as before.
//!
//! A job is also checked when a worker picks it up: a record that is gone is dropped, and one
//! whose path moved is probed at its new path. One file is never queued twice: the queued set
//! holds it from enqueue, through any retry wait, until its final outcome.

use super::*;
use crate::services::library_storage::{StorageError, StorageResult};
use std::sync::OnceLock;
use tokio::sync::Semaphore;

/// Attempts at one file's analysis before a transient failure is recorded as a failure.
pub(super) const MAX_ANALYSIS_ATTEMPTS: u32 = 3;
/// The first retry's delay; each later one is four times longer, up to [`MAX_RETRY_DELAY`].
pub(super) const FIRST_RETRY_DELAY: Duration = Duration::from_secs(30);
pub(super) const MAX_RETRY_DELAY: Duration = Duration::from_secs(10 * 60);
/// How long the storage has to open a file and return its first bytes before it counts as slow.
pub(super) const STORAGE_CHECK_TIMEOUT: Duration = Duration::from_secs(15);
const STORAGE_CHECK_BYTES: usize = 64 * 1024;
/// ffprobe's own deadline for one read of a loopback (share) URL, in microseconds: a stalled
/// share then fails the read with an I/O error rather than using the whole probe deadline.
const TOOL_URL_RW_TIMEOUT_MICROS: u64 = 30_000_000;
const DEFAULT_PROBE_SLOTS: usize = 2;

static PROBE_SLOTS: OnceLock<Arc<Semaphore>> = OnceLock::new();

/// Size the process-wide probe pool. The first call wins; later services in the same process
/// (tests) share it.
pub(super) fn configure_probe_slots(slots: usize) {
    let _ = PROBE_SLOTS.set(Arc::new(Semaphore::new(slots.max(1))));
}

pub(super) fn probe_slots() -> Arc<Semaphore> {
    PROBE_SLOTS
        .get_or_init(|| Arc::new(Semaphore::new(DEFAULT_PROBE_SLOTS)))
        .clone()
}

/// Where a job's time went.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct ProbeTiming {
    /// From enqueue until a worker picked the job up.
    pub queue_wait: Duration,
    /// From pick-up until a probe slot was free.
    pub slot_wait: Duration,
    /// The ffprobe process itself.
    pub probe: Duration,
}

impl ProbeTiming {
    pub(super) fn to_json(self) -> serde_json::Value {
        serde_json::json!({
            "queueWaitMs": self.queue_wait.as_millis() as u64,
            "slotWaitMs": self.slot_wait.as_millis() as u64,
            "probeMs": self.probe.as_millis() as u64,
        })
    }
}

/// Run one ffprobe on `input` under `deadline`, holding a slot of `slots` while it runs. The
/// process is killed and reaped when the deadline passes or the future is dropped.
pub(super) async fn run_ffprobe(
    program: &std::ffi::OsStr,
    input: &str,
    deadline: Duration,
    slots: &Semaphore,
) -> (Result<ProbeAnalysis>, ProbeTiming) {
    let mut timing = ProbeTiming::default();
    let waited = Instant::now();
    let Ok(_slot) = slots.acquire().await else {
        return (Err(MediaAnalysisError::Process.into()), timing);
    };
    timing.slot_wait = waited.elapsed();
    let started = Instant::now();
    let result = run_ffprobe_unbounded(program, input, deadline).await;
    timing.probe = started.elapsed();
    (result, timing)
}

async fn run_ffprobe_unbounded(
    program: &std::ffi::OsStr,
    input: &str,
    deadline: Duration,
) -> Result<ProbeAnalysis> {
    let mut command = Command::new(program);
    command.arg("-v").arg("error");
    if is_tool_url(input) {
        command
            .arg("-protocol_whitelist")
            .arg(TOOL_PROTOCOL_WHITELIST)
            .arg("-rw_timeout")
            .arg(TOOL_URL_RW_TIMEOUT_MICROS.to_string());
    }
    let mut child = command
        .arg("-show_streams")
        .arg("-show_chapters")
        .arg("-show_format")
        .arg("-print_format")
        .arg("json")
        .arg(input)
        .kill_on_drop(true)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| {
            if error.kind() == std::io::ErrorKind::NotFound {
                MediaAnalysisError::ExecutableUnavailable
            } else {
                MediaAnalysisError::Process
            }
        })?;
    let stdout = child.stdout.take().ok_or(MediaAnalysisError::Process)?;
    let stderr = child.stderr.take().ok_or(MediaAnalysisError::Process)?;
    let completed = tokio::time::timeout(deadline, async {
        let (stdout, stderr, status) = tokio::join!(
            read_limited(stdout, FFPROBE_STDOUT_LIMIT),
            read_limited(stderr, FFPROBE_STDERR_LIMIT),
            child.wait()
        );
        Ok::<_, MediaAnalysisError>((
            stdout.map_err(|_| MediaAnalysisError::Process)?,
            stderr.map_err(|_| MediaAnalysisError::Process)?,
            status.map_err(|_| MediaAnalysisError::Process)?,
        ))
    })
    .await;
    let (stdout, stderr, status) = match completed {
        Ok(result) => result?,
        Err(_) => {
            let _ = child.kill().await;
            let _ = child.wait().await;
            return Err(MediaAnalysisError::Timeout(deadline.as_secs()).into());
        }
    };
    if stdout.len() > FFPROBE_STDOUT_LIMIT as usize || stderr.len() > FFPROBE_STDERR_LIMIT as usize
    {
        return Err(MediaAnalysisError::OutputTooLarge.into());
    }
    if !status.success() {
        let stderr = String::from_utf8_lossy(&stderr)
            .chars()
            .take(4_000)
            .collect();
        return Err(MediaAnalysisError::ProbeFailed {
            exit_code: status.code(),
            stderr,
        }
        .into());
    }
    parse_ffprobe_output(&stdout)
}

/// ffprobe of a library file, with its timing. A share that cannot hand ffprobe the file is a
/// storage failure, not a bad file.
pub(super) async fn ffprobe_analyze_timed(path: &str) -> (Result<ProbeAnalysis>, ProbeTiming) {
    let input = match tool_argument(path).await {
        Ok(input) => input,
        Err(error) if error.is_not_found() => {
            return (
                Err(MediaAnalysisError::SourceMissing.into()),
                ProbeTiming::default(),
            );
        }
        Err(error) if error.is_unavailable() => {
            return (
                Err(MediaAnalysisError::StorageUnavailable(error.to_string()).into()),
                ProbeTiming::default(),
            );
        }
        Err(error) => {
            return (
                Err(anyhow::Error::new(error)
                    .context(format!("Cannot give ffprobe access to '{path}'"))),
                ProbeTiming::default(),
            );
        }
    };
    run_ffprobe(
        std::ffi::OsStr::new("ffprobe"),
        &input,
        FFPROBE_TIMEOUT,
        &probe_slots(),
    )
    .await
}

/// What the storage said when asked about a file whose probe failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum StorageHealth {
    /// Opened and read promptly, or refused with a definite answer (permissions).
    Responsive,
    /// No answer within [`STORAGE_CHECK_TIMEOUT`].
    Slow,
    /// The storage says it cannot be reached.
    Unavailable,
    /// The storage says the file is not there.
    Missing,
}

/// Classify a storage check's outcome; `None` is a check that ran out of time.
pub(super) fn storage_health_of(answer: Option<StorageResult<()>>) -> StorageHealth {
    match answer {
        None => StorageHealth::Slow,
        Some(Ok(())) => StorageHealth::Responsive,
        Some(Err(error)) if error.is_not_found() => StorageHealth::Missing,
        Some(Err(error)) if error.is_unavailable() => StorageHealth::Unavailable,
        Some(Err(_)) => StorageHealth::Responsive,
    }
}

/// Open the file and read its first bytes within `deadline`.
pub(super) async fn storage_health(path: &str, deadline: Duration) -> StorageHealth {
    let check = async {
        let mut opened = library_storage().open_read(path).await?;
        let mut buffer = vec![0_u8; STORAGE_CHECK_BYTES];
        // Any answer counts, even an empty file: the point is that the storage replied.
        let _read: usize = opened.reader.read(&mut buffer).await?;
        Ok::<_, StorageError>(())
    };
    storage_health_of(tokio::time::timeout(deadline, check).await.ok())
}

/// ffprobe's own words for a read that failed under it rather than a file it could not parse.
pub(super) fn is_transient_probe_stderr(stderr: &str) -> bool {
    let stderr = stderr.to_ascii_lowercase();
    [
        "input/output error",
        "connection refused",
        "connection reset",
        "connection timed out",
        "operation timed out",
        "stale file handle",
        "host is down",
        "network is unreachable",
        "no route to host",
        "resource temporarily unavailable",
        "server returned 5",
        "http error 5",
    ]
    .iter()
    .any(|needle| stderr.contains(needle))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum FailureKind {
    /// The storage, not the file: retry later. Carries the issue code a final failure uses.
    Transient(&'static str),
    /// The job no longer describes the file. `requeue` when the file is still there as
    /// something new (replaced in place) and should be analysed as it is now.
    Stale { requeue: bool },
    /// The file itself: record the failure.
    Permanent,
}

/// Whether a failure is worth asking the storage about.
pub(super) fn needs_storage_check(error: &anyhow::Error) -> bool {
    matches!(
        error.downcast_ref::<MediaAnalysisError>(),
        Some(MediaAnalysisError::Timeout(_) | MediaAnalysisError::ProbeFailed { .. })
    )
}

pub(super) fn failure_kind(error: &anyhow::Error, storage: Option<StorageHealth>) -> FailureKind {
    use MediaAnalysisError as E;
    let storage_down = matches!(
        storage,
        Some(StorageHealth::Slow | StorageHealth::Unavailable)
    );
    if storage == Some(StorageHealth::Missing) {
        return FailureKind::Stale { requeue: false };
    }
    match error.downcast_ref::<MediaAnalysisError>() {
        Some(E::TargetChanged) => FailureKind::Stale { requeue: true },
        Some(E::SourceMissing) => FailureKind::Stale { requeue: false },
        Some(E::StorageUnavailable(_)) => FailureKind::Transient("STORAGE_UNAVAILABLE"),
        Some(E::Timeout(_)) if storage_down => FailureKind::Transient("STORAGE_SLOW"),
        Some(E::ProbeFailed { .. }) if storage_down => FailureKind::Transient("STORAGE_SLOW"),
        Some(E::ProbeFailed { stderr, .. }) if is_transient_probe_stderr(stderr) => {
            FailureKind::Transient("STORAGE_IO_ERROR")
        }
        // Spawning failed for a reason other than a missing executable (process limits).
        Some(E::Process) => FailureKind::Transient("ANALYSIS_PROCESS_ERROR"),
        _ => FailureKind::Permanent,
    }
}

/// What a worker does with a job's outcome.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Decision {
    Persist,
    /// Try again as attempt `attempt` after `delay`.
    Retry {
        attempt: u32,
        delay: Duration,
    },
    /// Analyse again straight away as attempt `attempt`: the file was replaced under the probe.
    Requeue {
        attempt: u32,
    },
    /// Nothing to do: the file is gone, or kept changing.
    Drop,
    /// Record the failure.
    Fail,
}

pub(super) fn retry_delay(attempt: u32) -> Duration {
    let factor = 4_u32.saturating_pow(attempt.saturating_sub(1));
    FIRST_RETRY_DELAY
        .checked_mul(factor)
        .unwrap_or(MAX_RETRY_DELAY)
        .min(MAX_RETRY_DELAY)
}

/// `failure` is `None` for a probe that succeeded; `attempt` counts from 1.
pub(super) fn decide(failure: Option<FailureKind>, attempt: u32) -> Decision {
    let more = attempt < MAX_ANALYSIS_ATTEMPTS;
    match failure {
        None => Decision::Persist,
        Some(FailureKind::Stale { requeue: true }) if more => Decision::Requeue {
            attempt: attempt + 1,
        },
        Some(FailureKind::Stale { .. }) => Decision::Drop,
        Some(FailureKind::Transient(_)) if more => Decision::Retry {
            attempt: attempt + 1,
            delay: retry_delay(attempt),
        },
        Some(FailureKind::Transient(_) | FailureKind::Permanent) => Decision::Fail,
    }
}

/// Issue text for a failure that stayed transient through every attempt.
fn transient_issue_text(code: &'static str) -> (&'static str, &'static str, &'static str) {
    match code {
        "STORAGE_SLOW" => (
            "STORAGE_SLOW",
            "The storage holding this file was too slow to answer during analysis.",
            "Check the file server and network, then retry analysis; the file itself may be fine.",
        ),
        "STORAGE_UNAVAILABLE" => (
            "STORAGE_UNAVAILABLE",
            "The storage holding this file could not be reached during analysis.",
            "Check that the share is reachable and its sign-in still works, then retry analysis.",
        ),
        "STORAGE_IO_ERROR" => (
            "STORAGE_IO_ERROR",
            "Reading this file failed with a storage I/O error during analysis.",
            "Check the file server's health, then retry analysis.",
        ),
        _ => (
            "ANALYSIS_PROCESS_ERROR",
            "ffprobe could not be started for this file.",
            "Check the server's process limits, then retry analysis.",
        ),
    }
}

/// Files waiting out a retry delay, with when their next attempt starts.
#[derive(Default)]
pub(super) struct RetryBook {
    waiting: std::sync::Mutex<HashMap<String, (u32, DateTime<Utc>)>>,
}

impl RetryBook {
    fn wait(&self, media_file_id: &str, attempt: u32, at: DateTime<Utc>) {
        if let Ok(mut waiting) = self.waiting.lock() {
            waiting.insert(media_file_id.to_string(), (attempt, at));
        }
    }

    fn done(&self, media_file_id: &str) {
        if let Ok(mut waiting) = self.waiting.lock() {
            waiting.remove(media_file_id);
        }
    }

    /// Whether the file is waiting for a retry rather than queued or being probed.
    pub(super) fn is_waiting(&self, media_file_id: &str) -> bool {
        self.waiting
            .lock()
            .map(|waiting| waiting.contains_key(media_file_id))
            .unwrap_or(false)
    }
}

const RETRY_SCHEDULED: &str = "ANALYSIS_RETRY_SCHEDULED";

impl LibraryScanService {
    /// Handle one analysis job from the queue to its final outcome.
    pub(super) async fn process_analyze_job(
        self: &Arc<Self>,
        job: AnalyzeJob,
        worker_idx: usize,
        cancel: &CancellationToken,
    ) {
        if cancel.is_cancelled() {
            self.release_analysis(&job.media_file_id).await;
            return;
        }
        if !*self.ffprobe_available.read().await {
            warn!(
                worker = worker_idx,
                media_file_id = %job.media_file_id,
                media_file_path = %job.path,
                "Analyze worker skipped job because ffprobe is unavailable: worker={}, media_file_id={}, path={}",
                worker_idx,
                job.media_file_id,
                job.path
            );
            if let Some(scan_run_id) = job.scan_run_id.as_deref() {
                let _ = self.record_analysis_outcome(scan_run_id, false).await;
                let _ = self
                    .record_analysis_issue(
                        scan_run_id,
                        &job.media_file_id,
                        "FFPROBE_UNAVAILABLE",
                        "ffprobe is unavailable on the server.",
                        "Install or configure ffprobe, then retry analysis.",
                        None,
                    )
                    .await;
            }
            if let Some(issue_id) = job.retry_issue_id.as_deref() {
                let error = anyhow::Error::new(MediaAnalysisError::ExecutableUnavailable);
                let _ = self
                    .record_analysis_retry_outcome(issue_id, Some(&error))
                    .await;
            }
            self.release_analysis(&job.media_file_id).await;
            return;
        }

        let mut timing = ProbeTiming {
            queue_wait: job.enqueued_at.elapsed(),
            ..Default::default()
        };

        // A job describes the record as it was when queued. A record that has gone needs no
        // analysis; one that moved is probed where it is now.
        match self.analysis_record_path(&job.media_file_id).await {
            Ok(None) => {
                info!(
                    worker = worker_idx,
                    media_file_id = %job.media_file_id,
                    "Dropped a stale analysis job: its file record no longer exists"
                );
                self.finish_stale_analysis(&job, "The file's record no longer exists.")
                    .await;
                return;
            }
            Ok(Some(path)) if path != job.path => {
                info!(
                    worker = worker_idx,
                    media_file_id = %job.media_file_id,
                    old_path = %job.path,
                    new_path = %path,
                    "Analysis job's file moved before probing; probing it at its new path"
                );
                self.send_analysis_job(AnalyzeJob {
                    path,
                    enqueued_at: Instant::now(),
                    ..job
                })
                .await;
                return;
            }
            Ok(Some(_)) => {}
            Err(error) => debug!(
                media_file_id = %job.media_file_id,
                error = %error,
                "Could not recheck an analysis job's record before probing"
            ),
        }

        info!(
            worker = worker_idx,
            media_file_id = %job.media_file_id,
            path = %job.path,
            attempt = job.attempt,
            queue_wait_ms = timing.queue_wait.as_millis() as u64,
            "Analyze worker received queued job: worker={}, media_file_id={}, path={}",
            worker_idx,
            job.media_file_id,
            job.path
        );

        let result = tokio::select! {
            // Shutdown: the probe's process is killed with the dropped future, and the file is
            // neither failed nor kept queued. The next scan queues it again.
            _ = cancel.cancelled() => {
                self.release_analysis(&job.media_file_id).await;
                return;
            }
            result = self.analyze_media_file_inner(&job.media_file_id, &job.path, &mut timing) => result,
        };
        let storage = match &result {
            Err(error) if needs_storage_check(error) => {
                tokio::select! {
                    _ = cancel.cancelled() => {
                        self.release_analysis(&job.media_file_id).await;
                        return;
                    }
                    health = storage_health(&job.path, STORAGE_CHECK_TIMEOUT) => Some(health),
                }
            }
            _ => None,
        };
        let failure = result
            .as_ref()
            .err()
            .map(|error| failure_kind(error, storage));
        let decision = decide(failure, job.attempt);
        info!(
            worker = worker_idx,
            media_file_id = %job.media_file_id,
            media_file_path = %job.path,
            attempt = job.attempt,
            decision = ?decision,
            storage = ?storage,
            queue_wait_ms = timing.queue_wait.as_millis() as u64,
            slot_wait_ms = timing.slot_wait.as_millis() as u64,
            probe_ms = timing.probe.as_millis() as u64,
            error = ?result.as_ref().err().map(|error| format!("{error:#}")),
            "Analysis job finished: worker={}, media_file_id={}, decision={:?}",
            worker_idx,
            job.media_file_id,
            decision
        );

        match decision {
            Decision::Persist => {
                // design.md Q124: black bars and the storyboard follow analysis, on their own queue.
                if let Some(previews) = crate::services::video_preview::video_previews() {
                    previews.queue_after_analysis(&job.media_file_id).await;
                }
                if let Some(scan_run_id) = job.scan_run_id.as_deref()
                    && let Err(error) = self.record_analysis_outcome(scan_run_id, true).await
                {
                    warn!(scan_run_id, media_file_id = %job.media_file_id, error = %error, "Failed to persist scan analysis outcome");
                }
                if let Some(issue_id) = job.retry_issue_id.as_deref()
                    && let Err(error) = self.record_analysis_retry_outcome(issue_id, None).await
                {
                    warn!(scan_issue_id = issue_id, error = %error, "Failed to persist analysis retry outcome");
                }
                self.resolve_retry_scheduled(
                    &job.media_file_id,
                    &format!("Analysis succeeded on attempt {}.", job.attempt),
                )
                .await;
                self.release_analysis(&job.media_file_id).await;
            }
            Decision::Retry { attempt, delay } => {
                let code = match failure {
                    Some(FailureKind::Transient(code)) => code,
                    _ => "STORAGE_SLOW",
                };
                self.schedule_analysis_retry(job, attempt, delay, code, timing, cancel)
                    .await;
            }
            Decision::Requeue { attempt } => {
                self.send_analysis_job(AnalyzeJob {
                    attempt,
                    enqueued_at: Instant::now(),
                    ..job
                })
                .await;
            }
            Decision::Drop => {
                self.finish_stale_analysis(
                    &job,
                    "The file was removed or kept changing while it was analysed.",
                )
                .await;
            }
            Decision::Fail => {
                let Err(error) = &result else { return };
                let (code, message, remediation) = match failure {
                    Some(FailureKind::Transient(code)) => transient_issue_text(code),
                    _ => classify_analysis_error(error),
                };
                if let Some(scan_run_id) = job.scan_run_id.as_deref() {
                    if let Err(error) = self.record_analysis_outcome(scan_run_id, false).await {
                        warn!(scan_run_id, media_file_id = %job.media_file_id, error = %error, "Failed to persist scan analysis outcome");
                    }
                    let mut details = serde_json::json!({
                        "diagnostic": Self::bounded_issue_text(&error.to_string(), 4_000),
                        "attemptCount": job.attempt,
                        "maxAttempts": MAX_ANALYSIS_ATTEMPTS,
                        "storage": storage.map(|s| format!("{s:?}")),
                    });
                    details["timing"] = timing.to_json();
                    let _ = self
                        .record_analysis_issue(
                            scan_run_id,
                            &job.media_file_id,
                            code,
                            message,
                            remediation,
                            Some(details.to_string()),
                        )
                        .await;
                }
                if let Some(issue_id) = job.retry_issue_id.as_deref()
                    && let Err(error) = self
                        .record_analysis_retry_outcome(issue_id, Some(error))
                        .await
                {
                    warn!(scan_issue_id = issue_id, error = %error, "Failed to persist analysis retry outcome");
                }
                self.resolve_retry_scheduled(
                    &job.media_file_id,
                    &format!(
                        "Analysis failed after {} attempts: {}.",
                        job.attempt,
                        code.to_lowercase().replace('_', " ")
                    ),
                )
                .await;
                self.release_analysis(&job.media_file_id).await;
            }
        }
    }

    /// The record's current path, or `None` when the record is gone.
    async fn analysis_record_path(&self, media_file_id: &str) -> Result<Option<String>> {
        let database = self.database().await?;
        Ok(
            MediaFile::get(database.pool().pool(), &media_file_id.to_string())
                .await?
                .map(|file| file.path),
        )
    }

    // Scan settlement observes this removal. Persist counts and issues before releasing the file.
    async fn release_analysis(&self, media_file_id: &str) {
        self.analysis_retries.done(media_file_id);
        self.queued_analysis.lock().await.remove(media_file_id);
    }

    async fn finish_stale_analysis(&self, job: &AnalyzeJob, why: &str) {
        self.resolve_retry_scheduled(&job.media_file_id, why).await;
        self.release_analysis(&job.media_file_id).await;
    }

    /// Put a job back on the queue, keeping the file in the queued set. A closed queue (shutdown)
    /// releases it.
    async fn send_analysis_job(&self, job: AnalyzeJob) {
        let media_file_id = job.media_file_id.clone();
        if self.analyze_tx.send(job).await.is_err() {
            self.release_analysis(&media_file_id).await;
        }
    }

    async fn schedule_analysis_retry(
        self: &Arc<Self>,
        job: AnalyzeJob,
        attempt: u32,
        delay: Duration,
        code: &'static str,
        timing: ProbeTiming,
        cancel: &CancellationToken,
    ) {
        let next_at = Utc::now() + chrono::Duration::from_std(delay).unwrap_or_default();
        if let Some(scan_run_id) = job.scan_run_id.as_deref() {
            let mut details = serde_json::json!({
                "reason": code,
                "attemptCount": job.attempt,
                "nextAttempt": attempt,
                "maxAttempts": MAX_ANALYSIS_ATTEMPTS,
                "nextRetryAt": next_at.to_rfc3339(),
            });
            details["timing"] = timing.to_json();
            if let Err(error) = self
                .record_retry_scheduled(scan_run_id, &job.media_file_id, details)
                .await
            {
                debug!(media_file_id = %job.media_file_id, error = %error, "Could not record a scheduled analysis retry");
            }
        }
        self.analysis_retries
            .wait(&job.media_file_id, attempt, next_at);
        let this = self.clone();
        let cancel = cancel.clone();
        tokio::spawn(async move {
            tokio::select! {
                _ = cancel.cancelled() => this.release_analysis(&job.media_file_id).await,
                _ = tokio::time::sleep(delay) => {
                    this.analysis_retries.done(&job.media_file_id);
                    this.send_analysis_job(AnalyzeJob {
                        attempt,
                        enqueued_at: Instant::now(),
                        ..job
                    })
                    .await;
                }
            }
        });
    }

    async fn record_retry_scheduled(
        &self,
        scan_run_id: &str,
        media_file_id: &str,
        details: serde_json::Value,
    ) -> Result<()> {
        let database = self.database().await?;
        let Some(run) =
            LibraryScanRun::get(database.pool().pool(), &scan_run_id.to_string()).await?
        else {
            return Ok(());
        };
        let library = self.get_library(&run.library_id).await?;
        self.record_scan_issue_with_details(
            scan_run_id,
            &library,
            Some(media_file_id),
            "ANALYSIS",
            RETRY_SCHEDULED,
            "INFO",
            "Analysis is waiting to retry: the storage was slow or unreachable.",
            Some("Nothing to do unless it keeps happening; the retry starts automatically."),
            Some(details.to_string()),
        )
        .await
    }

    /// Close the file's open "retry scheduled" issue with what became of it.
    async fn resolve_retry_scheduled(&self, media_file_id: &str, resolution: &str) {
        let Ok(database) = self.database().await else {
            return;
        };
        let issues = LibraryScanIssue::query(database.pool().pool())
            .filter(LibraryScanIssueWhereInput {
                media_file_id: Some(StringFilter {
                    eq: Some(media_file_id.to_string()),
                    ..Default::default()
                }),
                issue_code: Some(StringFilter {
                    eq: Some(RETRY_SCHEDULED.to_string()),
                    ..Default::default()
                }),
                ..Default::default()
            })
            .fetch_all()
            .await
            .unwrap_or_default();
        for issue in issues
            .into_iter()
            .filter(|issue| issue.resolved_at.is_none())
        {
            let _ = self
                .update_scan_issue(
                    &issue.id,
                    UpdateLibraryScanIssueInput {
                        resolved_at: Some(Some(Utc::now().to_rfc3339())),
                        resolution: Some(Some(resolution.to_string())),
                        ..Default::default()
                    },
                )
                .await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    #[cfg(unix)]
    const EMPTY_PROBE: &str = r#"{"streams":[],"format":{"format_name":"matroska"}}"#;

    /// A stand-in for ffprobe: a shell script that ignores its arguments.
    #[cfg(unix)]
    fn fake_ffprobe(dir: &Path, name: &str, body: &str) -> PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    fn analysis_error(error: MediaAnalysisError) -> anyhow::Error {
        anyhow::Error::new(error).context("while analysing")
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_hung_probe_is_killed_at_its_deadline_and_reaped() {
        let temp = tempfile::tempdir().unwrap();
        let pid_file = temp.path().join("pid");
        let program = fake_ffprobe(
            temp.path(),
            "hung",
            &format!("echo $$ > {}\nexec sleep 30", pid_file.display()),
        );
        let slots = Semaphore::new(1);
        let started = Instant::now();
        let (result, timing) = run_ffprobe(
            program.as_os_str(),
            "/media/slow.mkv",
            Duration::from_millis(300),
            &slots,
        )
        .await;
        assert!(started.elapsed() < Duration::from_secs(5));
        let error = result.unwrap_err();
        assert!(matches!(
            error.downcast_ref::<MediaAnalysisError>(),
            Some(MediaAnalysisError::Timeout(_))
        ));
        assert!(timing.probe >= Duration::from_millis(250));
        let pid = std::fs::read_to_string(&pid_file).unwrap();
        assert!(
            !Path::new(&format!("/proc/{}", pid.trim())).exists(),
            "the timed-out process was killed and reaped"
        );
        assert_eq!(slots.available_permits(), 1, "the slot was given back");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_saturated_pool_queues_probes_and_reports_the_wait_apart_from_the_probe() {
        let temp = tempfile::tempdir().unwrap();
        let program = fake_ffprobe(
            temp.path(),
            "slow-ok",
            &format!("sleep 0.2\necho '{EMPTY_PROBE}'"),
        );
        let slots = Arc::new(Semaphore::new(2));
        let started = Instant::now();
        let runs = (0..6).map(|_| {
            let slots = slots.clone();
            let program = program.clone();
            async move {
                run_ffprobe(
                    program.as_os_str(),
                    "/m/x.mkv",
                    Duration::from_secs(10),
                    &slots,
                )
                .await
            }
        });
        let results = futures::future::join_all(runs).await;
        let elapsed = started.elapsed();
        assert!(results.iter().all(|(result, _)| result.is_ok()));
        assert!(
            elapsed >= Duration::from_millis(550),
            "six probes through two slots take three rounds: {elapsed:?}"
        );
        let mut waits: Vec<Duration> = results.iter().map(|(_, timing)| timing.slot_wait).collect();
        waits.sort();
        assert!(
            waits[..2]
                .iter()
                .all(|wait| *wait < Duration::from_millis(100))
        );
        assert!(
            waits[4..]
                .iter()
                .all(|wait| *wait >= Duration::from_millis(300))
        );
        for (_, timing) in &results {
            assert!(timing.probe >= Duration::from_millis(150));
            assert!(timing.probe < Duration::from_secs(5));
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn an_invalid_file_and_a_storage_error_are_told_apart() {
        let temp = tempfile::tempdir().unwrap();
        let invalid = fake_ffprobe(
            temp.path(),
            "invalid",
            "echo '/m/x.mkv: Invalid data found when processing input' >&2\nexit 1",
        );
        let io = fake_ffprobe(
            temp.path(),
            "io",
            "echo '/m/x.mkv: Input/output error' >&2\nexit 1",
        );
        let slots = Semaphore::new(1);
        let (invalid, _) = run_ffprobe(
            invalid.as_os_str(),
            "/m/x.mkv",
            Duration::from_secs(5),
            &slots,
        )
        .await;
        let invalid = invalid.unwrap_err();
        assert_eq!(
            failure_kind(&invalid, Some(StorageHealth::Responsive)),
            FailureKind::Permanent
        );
        assert_eq!(
            classify_analysis_error(&invalid).0,
            "MEDIA_UNSUPPORTED_OR_CORRUPT"
        );
        let (io, _) = run_ffprobe(io.as_os_str(), "/m/x.mkv", Duration::from_secs(5), &slots).await;
        assert_eq!(
            failure_kind(&io.unwrap_err(), Some(StorageHealth::Responsive)),
            FailureKind::Transient("STORAGE_IO_ERROR")
        );
    }

    #[test]
    fn a_timeout_is_the_storage_only_when_the_storage_is_slow() {
        let timeout = analysis_error(MediaAnalysisError::Timeout(60));
        assert!(needs_storage_check(&timeout));
        assert_eq!(
            failure_kind(&timeout, Some(StorageHealth::Slow)),
            FailureKind::Transient("STORAGE_SLOW")
        );
        assert_eq!(
            failure_kind(&timeout, Some(StorageHealth::Unavailable)),
            FailureKind::Transient("STORAGE_SLOW")
        );
        assert_eq!(
            failure_kind(&timeout, Some(StorageHealth::Responsive)),
            FailureKind::Permanent,
            "a prompt storage and a hung probe: the file is the problem"
        );
        assert_eq!(
            failure_kind(&timeout, Some(StorageHealth::Missing)),
            FailureKind::Stale { requeue: false }
        );
        assert_eq!(
            failure_kind(&analysis_error(MediaAnalysisError::TargetChanged), None),
            FailureKind::Stale { requeue: true }
        );
        assert_eq!(
            failure_kind(
                &analysis_error(MediaAnalysisError::StorageUnavailable("down".into())),
                None
            ),
            FailureKind::Transient("STORAGE_UNAVAILABLE")
        );
        assert!(!needs_storage_check(&analysis_error(
            MediaAnalysisError::OutputTooLarge
        )));
    }

    #[test]
    fn storage_checks_classify_by_answer() {
        assert_eq!(storage_health_of(None), StorageHealth::Slow);
        assert_eq!(storage_health_of(Some(Ok(()))), StorageHealth::Responsive);
        assert_eq!(
            storage_health_of(Some(Err(StorageError::new(
                StorageErrorKind::NotFound,
                "gone"
            )))),
            StorageHealth::Missing
        );
        assert_eq!(
            storage_health_of(Some(Err(StorageError::new(
                StorageErrorKind::Unavailable,
                "down"
            )))),
            StorageHealth::Unavailable
        );
        assert_eq!(
            storage_health_of(Some(Err(StorageError::new(
                StorageErrorKind::PermissionDenied,
                "no"
            )))),
            StorageHealth::Responsive
        );
    }

    #[tokio::test]
    async fn a_local_file_answers_the_storage_check_and_a_missing_one_is_missing() {
        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join("ok.mkv");
        std::fs::write(&file, b"bytes").unwrap();
        assert_eq!(
            storage_health(&file.to_string_lossy(), Duration::from_secs(5)).await,
            StorageHealth::Responsive
        );
        assert_eq!(
            storage_health(
                &temp.path().join("gone.mkv").to_string_lossy(),
                Duration::from_secs(5)
            )
            .await,
            StorageHealth::Missing
        );
    }

    /// A share that is slow on the first attempt and healthy on the second: the first outcome
    /// is a retry, not a failure, and the second is persisted.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_slow_share_is_retried_and_succeeds() {
        let temp = tempfile::tempdir().unwrap();
        // The timed-out process may be killed before its shell executes a single command.
        // Drive recovery from the test instead of depending on a marker from that process.
        let program = fake_ffprobe(temp.path(), "slow-share", "exec sleep 30");
        let slots = Semaphore::new(1);
        let deadline = Duration::from_millis(300);

        let (first, _) = run_ffprobe(program.as_os_str(), "/m/x.mkv", deadline, &slots).await;
        let first = first.unwrap_err();
        // The share did not answer the storage check within its deadline either.
        let slow = storage_health_of(
            tokio::time::timeout(Duration::from_millis(10), std::future::pending())
                .await
                .ok(),
        );
        let decision = decide(Some(failure_kind(&first, Some(slow))), 1);
        assert_eq!(
            decision,
            Decision::Retry {
                attempt: 2,
                delay: FIRST_RETRY_DELAY
            }
        );

        let recovered = fake_ffprobe(
            temp.path(),
            "recovered-share",
            &format!("echo '{EMPTY_PROBE}'"),
        );
        let (second, _) = run_ffprobe(
            recovered.as_os_str(),
            "/m/x.mkv",
            Duration::from_secs(5),
            &slots,
        )
        .await;
        second.expect("the recovered share should respond");
        assert_eq!(decide(None, 2), Decision::Persist);
    }

    #[test]
    fn retries_back_off_and_end() {
        assert_eq!(retry_delay(1), FIRST_RETRY_DELAY);
        assert_eq!(retry_delay(2), FIRST_RETRY_DELAY * 4);
        assert_eq!(retry_delay(9), MAX_RETRY_DELAY);
        let transient = Some(FailureKind::Transient("STORAGE_SLOW"));
        assert!(matches!(
            decide(transient, 1),
            Decision::Retry { attempt: 2, .. }
        ));
        assert!(matches!(
            decide(transient, 2),
            Decision::Retry { attempt: 3, .. }
        ));
        assert_eq!(decide(transient, MAX_ANALYSIS_ATTEMPTS), Decision::Fail);
        assert_eq!(decide(Some(FailureKind::Permanent), 1), Decision::Fail);
        assert_eq!(
            decide(Some(FailureKind::Stale { requeue: true }), 1),
            Decision::Requeue { attempt: 2 }
        );
        assert_eq!(
            decide(
                Some(FailureKind::Stale { requeue: true }),
                MAX_ANALYSIS_ATTEMPTS
            ),
            Decision::Drop,
            "a file that keeps changing is left for the next scan"
        );
        assert_eq!(
            decide(Some(FailureKind::Stale { requeue: false }), 1),
            Decision::Drop
        );
    }

    #[test]
    fn the_retry_book_tracks_waiting_files() {
        let book = RetryBook::default();
        assert!(!book.is_waiting("a"));
        book.wait("a", 2, Utc::now());
        assert!(book.is_waiting("a"));
        book.done("a");
        assert!(!book.is_waiting("a"));
    }
}
