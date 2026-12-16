//! `TranscodeService`: HLS/ffmpeg transcode session lifecycle.
//!
//! Depends only on `database` (per `docs/tier1-features-plan.md` §4); the
//! session bookkeeping itself is pure in-memory state. Background loops
//! (torrent-service cancellation-token pattern, see
//! `services/torrent/service.rs`'s `reconciliation_sweep_loop` as the
//! template):
//! 1. **Reaper** — kills `ffmpeg` and deletes segment directories for
//!    sessions idle longer than `idle_timeout_minutes`. Required for
//!    correctness, not polish: without it, HLS segment output under
//!    `cache_path` grows unbounded (same class of bug as the app_log
//!    retention issue).
//! 2. **Startup cleanup** — since sessions are ephemeral/in-memory, every
//!    directory under `{cache_path}/hls` at process start is by definition
//!    orphaned (no `Child` process from a previous run can still be alive),
//!    so `start()` wipes and recreates that directory tree.
//!
//! `stop()` kills every live `ffmpeg` child via
//! [`SessionRegistry::kill_all`] so graceful shutdown never leaves an
//! orphaned transcode process running after the server exits.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Weak};
use std::task::{Context as TaskContext, Poll};
use std::time::Duration;

use anyhow::{Context, Result};
use async_trait::async_trait;
use bytes::Bytes;
use futures::Stream;
use tokio::process::{Child, ChildStdout};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio_util::io::ReaderStream;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};
use uuid::Uuid;

/// Default concurrent transcode slots, matching #97 (`TRANSCODE_MAX_CONCURRENT`).
const DEFAULT_MAX_CONCURRENT_TRANSCODES: usize = 3;
/// Default queue depth waiting for a transcode slot, matching #97 (`TRANSCODE_MAX_QUEUE`).
const DEFAULT_MAX_QUEUED_TRANSCODES: usize = 8;
/// Bounded wait for a progressive transcode slot before returning 503.
const PROGRESSIVE_SLOT_WAIT: Duration = Duration::from_secs(15);
/// Standard `Retry-After` seconds when slots are busy (matching #97).
pub const PROGRESSIVE_RETRY_AFTER_SECS: u64 = 5;

/// Why a progressive DLNA stream could not start.
#[derive(Debug, thiserror::Error)]
pub enum ProgressiveStreamError {
    #[error("transcode slots are busy; retry after {retry_after_secs}s")]
    Busy { retry_after_secs: u64 },
    #[error("transcode service or ffmpeg is unavailable")]
    Unavailable,
    #[error("failed to start progressive stream: {0}")]
    SpawnFailed(#[from] anyhow::Error),
}

/// Live progressive `ffmpeg` stream that owns its transcode slot permit and
/// kills/reaps its child process as soon as the HTTP response finishes, the
/// client disconnects, or `TranscodeService::stop()` cancels it.
pub struct ProgressiveStream {
    reader: ReaderStream<ChildStdout>,
    child: Child,
    shutdown: CancellationToken,
    _permit: OwnedSemaphorePermit,
}

impl Stream for ProgressiveStream {
    type Item = std::io::Result<Bytes>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<Option<Self::Item>> {
        if self.shutdown.is_cancelled() {
            let _ = self.child.start_kill();
            return Poll::Ready(None);
        }
        Pin::new(&mut self.reader).poll_next(cx)
    }
}

impl Drop for ProgressiveStream {
    fn drop(&mut self) {
        let _ = self.child.start_kill();
    }
}

struct QueueGuard(Arc<AtomicUsize>);

impl Drop for QueueGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

fn read_bounded_env(name: &str, default: usize, min: usize) -> usize {
    std::env::var(name)
        .ok()
        .and_then(|value| value.trim().parse::<usize>().ok())
        .filter(|value| *value >= min)
        .unwrap_or(default)
}

use crate::services::manager::{Service, ServiceHealth, ServicesManager};
use crate::services::transcode::ffmpeg;
use crate::services::transcode::session::{
    SegmentPlan, SessionKey, SessionRegistry, TranscodeKind, TranscodeSession, segment_path,
};

/// Config for [`TranscodeService`]. `ffmpeg_path` mirrors `Config::cache_path`'s
/// shape: read once at startup (see `config/mod.rs`'s `FFMPEG_PATH` env var),
/// defaulting to the bare `"ffmpeg"` on `$PATH` when unset, so a
/// Windows-bundled-binary distribution can point at a shipped `ffmpeg.exe`
/// without a code change.
#[derive(Debug, Clone)]
pub struct TranscodeServiceConfig {
    pub cache_path: PathBuf,
    pub ffmpeg_path: String,
    pub idle_timeout_minutes: i64,
    pub reaper_interval_minutes: u64,
}

impl Default for TranscodeServiceConfig {
    fn default() -> Self {
        Self {
            cache_path: PathBuf::from("./data/cache"),
            ffmpeg_path: "ffmpeg".to_string(),
            idle_timeout_minutes: 30,
            reaper_interval_minutes: 5,
        }
    }
}

struct TranscodeRuntime {
    cancel_token: CancellationToken,
    reaper_handle: tokio::task::JoinHandle<()>,
}

/// HLS/ffmpeg transcode service: owns the in-memory session registry, spawns
/// remux/transcode `ffmpeg` children on demand (called from
/// `api/media.rs`'s HLS routes), and runs the idle-session reaper loop.
pub struct TranscodeService {
    config: TranscodeServiceConfig,
    sessions: Arc<SessionRegistry>,
    starts: tokio::sync::Mutex<HashMap<SessionKey, Weak<tokio::sync::Mutex<()>>>>,
    subtitle_slots: tokio::sync::Semaphore,
    progressive_slots: Arc<Semaphore>,
    progressive_max_concurrent: usize,
    progressive_max_queue: usize,
    progressive_queued: Arc<AtomicUsize>,
    progressive_shutdown: tokio::sync::RwLock<CancellationToken>,
    ffmpeg_available: tokio::sync::RwLock<bool>,
    inner: tokio::sync::RwLock<Option<TranscodeRuntime>>,
}

impl TranscodeService {
    pub fn new(_manager: Arc<ServicesManager>, config: TranscodeServiceConfig) -> Self {
        let max_concurrent = read_bounded_env(
            "TRANSCODE_MAX_CONCURRENT",
            DEFAULT_MAX_CONCURRENT_TRANSCODES,
            1,
        );
        let max_queue = read_bounded_env("TRANSCODE_MAX_QUEUE", DEFAULT_MAX_QUEUED_TRANSCODES, 0);
        Self {
            config,
            sessions: Arc::new(SessionRegistry::new()),
            starts: tokio::sync::Mutex::new(HashMap::new()),
            subtitle_slots: tokio::sync::Semaphore::new(2),
            progressive_slots: Arc::new(Semaphore::new(max_concurrent)),
            progressive_max_concurrent: max_concurrent,
            progressive_max_queue: max_queue,
            progressive_queued: Arc::new(AtomicUsize::new(0)),
            progressive_shutdown: tokio::sync::RwLock::new(CancellationToken::new()),
            ffmpeg_available: tokio::sync::RwLock::new(true),
            inner: tokio::sync::RwLock::new(None),
        }
    }

    /// Directory HLS output lives under: `{cache_path}/hls`.
    fn hls_root(&self) -> PathBuf {
        self.config.cache_path.join("hls")
    }

    /// Return the output directory for an existing session (bumping its
    /// `last_accessed`), or start a new `ffmpeg` remux/transcode session and
    /// return its (freshly created) output directory. Called from the
    /// `/hls/playlist.m3u8` route.
    pub async fn get_or_start_session(
        &self,
        media_file_id: &str,
        input_path: &Path,
        kind: TranscodeKind,
    ) -> Result<PathBuf> {
        self.get_or_start_session_with_audio(media_file_id, input_path, kind, None)
            .await
    }

    /// Start/reuse an independent variant. `audio_stream` is an absolute
    /// ffprobe stream index already authorized against the file by the caller.
    pub async fn get_or_start_session_with_audio(
        &self,
        media_file_id: &str,
        input_path: &Path,
        kind: TranscodeKind,
        audio_stream: Option<i32>,
    ) -> Result<PathBuf> {
        self.get_or_start_session_limited(media_file_id, input_path, kind, audio_stream, None)
            .await
    }

    /// [`Self::get_or_start_session_with_audio`] for a variant whose transcoded
    /// video stays within `limit` (a Cast quality limit). Remuxes ignore it.
    pub async fn get_or_start_session_limited(
        &self,
        media_file_id: &str,
        input_path: &Path,
        kind: TranscodeKind,
        audio_stream: Option<i32>,
        limit: Option<&ffmpeg::OutputLimit>,
    ) -> Result<PathBuf> {
        anyhow::ensure!(
            audio_stream.is_none_or(|index| index >= 0),
            "negative audio stream index"
        );
        let limit = limit.filter(|_| kind == TranscodeKind::Transcode);
        let key = SessionKey::new(media_file_id, kind, audio_stream)
            .with_limit(limit.map(ffmpeg::OutputLimit::key));
        let start_lock = self.start_lock(&key).await;
        let _start = start_lock.lock().await;
        if let Some(dir) = self.sessions.touch_variant(&key).await {
            return Ok(dir);
        }

        let session_id = Uuid::new_v4().to_string();
        let output_dir = self.hls_root().join(&session_id);
        tokio::fs::create_dir_all(&output_dir)
            .await
            .with_context(|| format!("failed to create HLS output dir {}", output_dir.display()))?;

        let child = match ffmpeg::spawn_hls_with_audio(
            &self.config.ffmpeg_path,
            input_path,
            &output_dir,
            &session_id,
            kind,
            audio_stream,
            limit,
        ) {
            Ok(child) => child,
            Err(error) => {
                let _ = tokio::fs::remove_dir_all(&output_dir).await;
                return Err(error).with_context(|| {
                    format!("failed to spawn ffmpeg for media file {media_file_id}")
                });
            }
        };

        info!(
            media_file_id = %media_file_id,
            session_id = %session_id,
            kind = ?kind,
            audio_stream = ?audio_stream,
            output_dir = %output_dir.display(),
            "Transcode: started HLS session"
        );

        let mut session = TranscodeSession::new(
            media_file_id.to_string(),
            session_id,
            output_dir.clone(),
            kind,
            child,
        );
        session.audio_stream = audio_stream;
        session.limit = limit.map(ffmpeg::OutputLimit::key);
        self.sessions.insert(session).await;
        Ok(output_dir)
    }

    async fn start_lock(&self, key: &SessionKey) -> Arc<tokio::sync::Mutex<()>> {
        let mut starts = self.starts.lock().await;
        starts.retain(|_, lock| lock.strong_count() > 0);
        if let Some(lock) = starts.get(key).and_then(Weak::upgrade) {
            lock
        } else {
            let lock = Arc::new(tokio::sync::Mutex::new(()));
            starts.insert(key.clone(), Arc::downgrade(&lock));
            lock
        }
    }

    /// Make sure an on-demand session exists. The caller holds this variant's start lock.
    async fn ensure_on_demand_session(&self, key: &SessionKey) -> Result<()> {
        if self.sessions.touch_variant(key).await.is_some() {
            return Ok(());
        }
        let session_id = Uuid::new_v4().to_string();
        let output_dir = self.hls_root().join(&session_id);
        tokio::fs::create_dir_all(&output_dir)
            .await
            .with_context(|| format!("failed to create HLS output dir {}", output_dir.display()))?;
        info!(
            media_file_id = %key.media_file_id,
            session_id = %session_id,
            audio_stream = ?key.audio_stream,
            "Transcode: opened on-demand HLS session"
        );
        let mut session = TranscodeSession::on_demand(
            key.media_file_id.clone(),
            session_id,
            output_dir,
            key.kind,
            key.audio_stream,
        );
        session.burn = key.burn.clone();
        self.sessions.insert(session).await;
        Ok(())
    }

    /// Prepare `segment` of an on-demand transcode: serve it if it's on disk, wait if the encoder
    /// is nearly there, or move the encoder to it. Returns where it will appear, or `None` if the
    /// file ended before it. The caller has authorized the file and the audio stream.
    #[allow(clippy::too_many_arguments)]
    pub async fn on_demand_segment(
        &self,
        media_file_id: &str,
        input_path: &Path,
        kind: TranscodeKind,
        audio_stream: Option<i32>,
        segment: u32,
        audio_only: bool,
        burn: Option<&ffmpeg::BurnIn>,
        limit: Option<&ffmpeg::OutputLimit>,
    ) -> Result<Option<PathBuf>> {
        anyhow::ensure!(
            audio_stream.is_none_or(|index| index >= 0),
            "negative audio stream index"
        );
        let key = SessionKey::new(media_file_id, kind, audio_stream)
            .with_burn(burn.map(ffmpeg::BurnIn::key))
            .with_limit(limit.map(ffmpeg::OutputLimit::key));
        let start_lock = self.start_lock(&key).await;
        let _start = start_lock.lock().await;
        self.ensure_on_demand_session(&key).await?;
        let plan = self
            .sessions
            .plan_segment(&key, segment)
            .await
            .context("HLS session disappeared while it was in use")?;
        let dir = match plan {
            SegmentPlan::PastEnd => return Ok(None),
            SegmentPlan::Ready(dir) | SegmentPlan::Wait(dir) => dir,
            SegmentPlan::Restart(dir) => {
                info!(media_file_id = %media_file_id, segment, "Transcode: encoding from segment");
                let child = ffmpeg::spawn_on_demand_transcode(
                    &self.config.ffmpeg_path,
                    input_path,
                    &dir,
                    media_file_id,
                    segment,
                    audio_stream,
                    audio_only,
                    burn,
                    limit,
                )?;
                self.sessions.set_encoder(&key, child).await;
                dir
            }
        };
        Ok(Some(segment_path(&dir, segment)))
    }

    /// Bump `last_accessed` for an existing session and return its output
    /// directory, or `None` if no session is active for this file. Called
    /// from the `/hls/{segment}` route — segment requests never start a new
    /// session on their own (the playlist route must be hit first).
    pub async fn touch_session(&self, media_file_id: &str) -> Option<PathBuf> {
        self.sessions.touch(media_file_id).await
    }

    /// Segments must resolve to precisely the playlist's kind/audio variant.
    pub async fn touch_session_with_audio(
        &self,
        media_file_id: &str,
        kind: TranscodeKind,
        audio_stream: Option<i32>,
    ) -> Option<PathBuf> {
        self.touch_session_limited(media_file_id, kind, audio_stream, None)
            .await
    }

    /// [`Self::touch_session_with_audio`] for a limited variant.
    pub async fn touch_session_limited(
        &self,
        media_file_id: &str,
        kind: TranscodeKind,
        audio_stream: Option<i32>,
        limit: Option<&ffmpeg::OutputLimit>,
    ) -> Option<PathBuf> {
        let limit = limit.filter(|_| kind == TranscodeKind::Transcode);
        self.sessions
            .touch_variant(
                &SessionKey::new(media_file_id, kind, audio_stream)
                    .with_limit(limit.map(ffmpeg::OutputLimit::key)),
            )
            .await
    }

    /// Convert a previously authorized, canonical subtitle source to WebVTT.
    /// Bound queueing as well as process time and output allocation.
    pub async fn subtitle_webvtt(
        &self,
        input: &Path,
        stream_index: Option<i32>,
        input_format: Option<&str>,
    ) -> std::result::Result<Vec<u8>, ffmpeg::SubtitleError> {
        let _slot = tokio::time::timeout(Duration::from_secs(2), self.subtitle_slots.acquire())
            .await
            .map_err(|_| ffmpeg::SubtitleError::Busy)?
            .map_err(|_| ffmpeg::SubtitleError::Busy)?;
        ffmpeg::subtitle_webvtt(&self.config.ffmpeg_path, input, stream_index, input_format).await
    }

    /// Number of live HLS sessions (for health/debug reporting).
    pub async fn active_session_count(&self) -> usize {
        self.sessions.len().await
    }

    /// Whether the configured `ffmpeg` binary passed the startup check.
    pub async fn is_ffmpeg_available(&self) -> bool {
        *self.ffmpeg_available.read().await
    }

    /// Number of active progressive DLNA streams holding transcode slots.
    pub fn active_progressive_count(&self) -> usize {
        self.progressive_max_concurrent
            .saturating_sub(self.progressive_slots.available_permits())
    }

    /// Start a bounded progressive DLNA remux/transcode stream coordinated
    /// with transcode concurrency limits (`TRANSCODE_MAX_CONCURRENT`,
    /// `TRANSCODE_MAX_QUEUE`). Dropping the stream immediately kills `ffmpeg`
    /// and releases its slot.
    #[allow(clippy::too_many_arguments)]
    pub async fn start_progressive_stream(
        &self,
        media_file_id: &str,
        input_path: &Path,
        kind: TranscodeKind,
        audio_only: bool,
        start_seconds: Option<f64>,
        limit: Option<&ffmpeg::OutputLimit>,
    ) -> std::result::Result<ProgressiveStream, ProgressiveStreamError> {
        if !*self.ffmpeg_available.read().await {
            return Err(ProgressiveStreamError::Unavailable);
        }
        let permit = match Arc::clone(&self.progressive_slots).try_acquire_owned() {
            Ok(permit) => permit,
            Err(_) => {
                if self.progressive_max_queue == 0 {
                    return Err(ProgressiveStreamError::Busy {
                        retry_after_secs: PROGRESSIVE_RETRY_AFTER_SECS,
                    });
                }
                let prior = self.progressive_queued.fetch_add(1, Ordering::AcqRel);
                let _queue_guard = QueueGuard(Arc::clone(&self.progressive_queued));
                if prior >= self.progressive_max_queue {
                    return Err(ProgressiveStreamError::Busy {
                        retry_after_secs: PROGRESSIVE_RETRY_AFTER_SECS,
                    });
                }
                match tokio::time::timeout(
                    PROGRESSIVE_SLOT_WAIT,
                    Arc::clone(&self.progressive_slots).acquire_owned(),
                )
                .await
                {
                    Ok(Ok(permit)) => permit,
                    Ok(Err(_)) => return Err(ProgressiveStreamError::Unavailable),
                    Err(_) => {
                        return Err(ProgressiveStreamError::Busy {
                            retry_after_secs: PROGRESSIVE_RETRY_AFTER_SECS,
                        });
                    }
                }
            }
        };

        let shutdown = self.progressive_shutdown.read().await.clone();
        if shutdown.is_cancelled() {
            return Err(ProgressiveStreamError::Unavailable);
        }
        let limit = limit.filter(|_| kind == TranscodeKind::Transcode);
        let (child, stdout) = ffmpeg::spawn_dlna_progressive(
            &self.config.ffmpeg_path,
            input_path,
            kind,
            audio_only,
            start_seconds,
            limit,
        )?;
        info!(
            media_file_id = %media_file_id,
            kind = ?kind,
            audio_only,
            start_seconds = ?start_seconds,
            active_progressive = self.active_progressive_count(),
            "Transcode: started progressive DLNA stream"
        );
        Ok(ProgressiveStream {
            reader: ReaderStream::with_capacity(stdout, 64 * 1024),
            child,
            shutdown,
            _permit: permit,
        })
    }

    #[cfg(all(test, unix))]
    pub(crate) fn set_progressive_limits_for_test(
        &mut self,
        max_concurrent: usize,
        max_queue: usize,
    ) {
        self.progressive_max_concurrent = max_concurrent.max(1);
        self.progressive_max_queue = max_queue;
        self.progressive_slots = Arc::new(Semaphore::new(self.progressive_max_concurrent));
    }
}

#[async_trait]
impl Service for TranscodeService {
    fn name(&self) -> &str {
        "transcode"
    }

    fn dependencies(&self) -> Vec<String> {
        vec!["database".to_string()]
    }

    async fn start(&self) -> Result<()> {
        if self.config.idle_timeout_minutes <= 0 {
            anyhow::bail!("Transcode idle timeout must be greater than zero");
        }
        if self.config.reaper_interval_minutes == 0 {
            anyhow::bail!("Transcode reaper interval must be greater than zero");
        }
        let previous = self.inner.write().await.take();
        self.progressive_shutdown.read().await.cancel();
        if let Some(runtime) = previous {
            runtime.cancel_token.cancel();
            let _ = runtime.reaper_handle.await;
        }

        let ffmpeg_ok = ffmpeg::ffmpeg_available(&self.config.ffmpeg_path).await;
        *self.ffmpeg_available.write().await = ffmpeg_ok;
        if !ffmpeg_ok {
            warn!(
                ffmpeg_path = %self.config.ffmpeg_path,
                "ffmpeg is unavailable; HLS transcode/remux requests will fail until it is installed or FFMPEG_PATH is corrected"
            );
        }

        // Ephemeral/in-memory sessions: anything left on disk under
        // {cache_path}/hls from a previous process is by definition orphaned.
        if let Err(e) = cleanup_orphaned_dirs(&self.hls_root()).await {
            warn!(error = %e, "Transcode: failed to clean up orphaned HLS cache directory at startup");
        }

        let cancel_token = CancellationToken::new();
        *self.progressive_shutdown.write().await = cancel_token.clone();
        let token = cancel_token.clone();
        let sessions = self.sessions.clone();
        let idle_timeout_minutes = self.config.idle_timeout_minutes;
        let reaper_interval_minutes = self.config.reaper_interval_minutes;
        let reaper_handle = tokio::spawn(async move {
            reaper_loop(
                sessions,
                idle_timeout_minutes,
                reaper_interval_minutes,
                token,
            )
            .await;
        });

        *self.inner.write().await = Some(TranscodeRuntime {
            cancel_token,
            reaper_handle,
        });

        info!(
            service = "transcode",
            cache_path = %self.config.cache_path.display(),
            "Transcode service started"
        );
        Ok(())
    }

    async fn stop(&self) -> Result<()> {
        let previous = self.inner.write().await.take();
        self.progressive_shutdown.read().await.cancel();
        if let Some(runtime) = previous {
            runtime.cancel_token.cancel();
            let _ = runtime.reaper_handle.await;
        }
        // Kill every live ffmpeg child + delete its segment dir so graceful
        // shutdown never leaves an orphaned transcode process running.
        self.sessions.kill_all().await;
        info!(service = "transcode", "Transcode service stopped");
        Ok(())
    }

    async fn health(&self) -> Result<ServiceHealth> {
        let runtime = self.inner.read().await;
        let Some(runtime) = runtime.as_ref() else {
            return Ok(ServiceHealth::degraded("transcode service not started"));
        };
        if runtime.reaper_handle.is_finished() {
            return Ok(ServiceHealth::degraded(
                "transcode reaper worker exited unexpectedly",
            ));
        }
        if !*self.ffmpeg_available.read().await {
            return Ok(ServiceHealth::degraded(
                "ffmpeg is unavailable; HLS transcode/remux requests will fail",
            ));
        }
        Ok(ServiceHealth::healthy())
    }
}

/// Delete and recreate `{cache_path}/hls`. Safe because sessions are
/// in-memory only: at process start there is no live `Child` for anything
/// found on disk, so every subdirectory is leftover from a prior run (a
/// crash, or a container restart) and can't be reclaimed by any other means.
async fn cleanup_orphaned_dirs(hls_root: &Path) -> Result<()> {
    if hls_root.exists() {
        tokio::fs::remove_dir_all(hls_root).await.with_context(|| {
            format!(
                "failed to remove orphaned HLS cache dir {}",
                hls_root.display()
            )
        })?;
    }
    tokio::fs::create_dir_all(hls_root)
        .await
        .with_context(|| format!("failed to create HLS cache dir {}", hls_root.display()))?;
    Ok(())
}

async fn reaper_loop(
    sessions: Arc<SessionRegistry>,
    idle_timeout_minutes: i64,
    reaper_interval_minutes: u64,
    cancel: CancellationToken,
) {
    loop {
        tokio::select! {
            _ = cancel.cancelled() => break,
            _ = tokio::time::sleep(Duration::from_secs(reaper_interval_minutes.max(1) * 60)) => {
                let reaped = sessions.reap_idle(idle_timeout_minutes).await;
                if !reaped.is_empty() {
                    info!(
                        count = reaped.len(),
                        media_file_ids = ?reaped,
                        "Transcode: reaped idle HLS sessions"
                    );
                }
            }
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[tokio::test]
    async fn progressive_stream_enforces_slots_and_releases_on_drop() {
        let temp = tempfile::tempdir().unwrap();
        let fake_ffmpeg = temp.path().join("fake-ffmpeg-slot.sh");
        std::fs::write(
            &fake_ffmpeg,
            "#!/bin/sh\nif [ \"$1\" = \"-version\" ]; then echo 'ok'; exit 0; fi\nsleep 10\n",
        )
        .unwrap();
        let mut perms = std::fs::metadata(&fake_ffmpeg).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&fake_ffmpeg, perms).unwrap();

        let input = temp.path().join("clip.mkv");
        std::fs::write(&input, b"synthetic").unwrap();

        let services = ServicesManager::builder()
            .add_service(crate::services::DatabaseServiceConfig {
                database_url: format!("sqlite://{}", temp.path().join("t.db").display()),
                connect_timeout: Duration::from_secs(5),
            })
            .start()
            .await
            .unwrap();

        let mut transcode = TranscodeService::new(
            Arc::clone(&services),
            TranscodeServiceConfig {
                cache_path: temp.path().join("cache"),
                ffmpeg_path: fake_ffmpeg.display().to_string(),
                ..Default::default()
            },
        );
        transcode.set_progressive_limits_for_test(1, 0);
        transcode.start().await.unwrap();

        let first = transcode
            .start_progressive_stream("f1", &input, TranscodeKind::Remux, false, None, None)
            .await
            .expect("first slot should succeed");
        assert_eq!(transcode.active_progressive_count(), 1);

        let second = transcode
            .start_progressive_stream("f2", &input, TranscodeKind::Remux, false, None, None)
            .await;
        assert!(matches!(
            second,
            Err(ProgressiveStreamError::Busy {
                retry_after_secs: PROGRESSIVE_RETRY_AFTER_SECS
            })
        ));

        drop(first);
        assert_eq!(transcode.active_progressive_count(), 0);

        let third = transcode
            .start_progressive_stream("f3", &input, TranscodeKind::Remux, false, None, None)
            .await
            .expect("slot must be available after drop");
        drop(third);

        transcode.stop().await.unwrap();
        services.stop_all().await.unwrap();
    }
}
