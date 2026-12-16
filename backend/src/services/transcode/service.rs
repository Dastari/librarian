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
//! 3. **Resources** — every `limits.sweep_interval`, frees the slots of runs that ended,
//!    stops on-demand encoders nobody is asking anything of, and keeps the cache inside its
//!    bounds ([`CacheKeeper`], Q159).
//!
//! Every `ffmpeg` run holds one of `limits.max_concurrent` shared slots ([`SlotPool`]).
//!
//! `stop()` kills every live `ffmpeg` child via
//! [`SessionRegistry::kill_all`] so graceful shutdown never leaves an
//! orphaned transcode process running after the server exits.

use std::collections::HashMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Weak};
use std::task::{Context as TaskContext, Poll};
use std::time::Duration;

use anyhow::{Context, Result};
use async_trait::async_trait;
use bytes::Bytes;
use futures::Stream;
use tokio::process::{Child, ChildStdout};
use tokio_util::io::ReaderStream;
use tokio_util::sync::{CancellationToken, WaitForCancellationFutureOwned};
use tracing::{info, warn};
use uuid::Uuid;

/// Standard `Retry-After` seconds when slots are busy (matching [`TranscodeBusy`]).
pub const PROGRESSIVE_RETRY_AFTER_SECS: u64 = 5;

/// Returned when a transcode request is aborted because the service is stopping.
#[derive(Debug, thiserror::Error)]
#[error("transcode service is unavailable or stopping")]
pub struct TranscodeUnavailable;

/// Why a progressive DLNA stream could not start.
#[derive(Debug, thiserror::Error)]
pub enum ProgressiveStreamError {
    #[error("{0}")]
    Busy(#[from] TranscodeBusy),
    #[error("transcode service or ffmpeg is unavailable")]
    Unavailable,
    #[error("failed to start progressive stream: {0}")]
    SpawnFailed(#[from] anyhow::Error),
}

struct ProgressiveEntry {
    id: u64,
    media_file_id: String,
    child: std::sync::Mutex<Option<Child>>,
    slot: std::sync::Mutex<Option<Slot>>,
    counted: AtomicBool,
    active_count: Arc<AtomicUsize>,
}

impl ProgressiveEntry {
    fn decrement_once(&self) {
        if self.counted.swap(false, Ordering::AcqRel) {
            self.active_count.fetch_sub(1, Ordering::AcqRel);
        }
    }

    fn release_sync(&self) {
        let child = self.child.lock().ok().and_then(|mut guard| guard.take());
        if let Some(mut child) = child {
            let _ = child.start_kill();
            let _ = child.try_wait();
            drop(child);
        }
        self.decrement_once();
        let slot = self.slot.lock().ok().and_then(|mut guard| guard.take());
        drop(slot);
    }

    async fn kill_and_wait(&self) {
        let child = self.child.lock().ok().and_then(|mut guard| guard.take());
        if let Some(mut child) = child {
            let _ = child.start_kill();
            if let Err(err) = tokio::time::timeout(Duration::from_secs(2), child.wait()).await {
                warn!(
                    media_file_id = %self.media_file_id,
                    error = %err,
                    "Transcode: timed out waiting for progressive DLNA ffmpeg child to exit"
                );
            }
        }
        self.decrement_once();
        let slot = self.slot.lock().ok().and_then(|mut guard| guard.take());
        drop(slot);
    }
}

struct ProgressiveRegistryState {
    closed: bool,
    entries: HashMap<u64, Arc<ProgressiveEntry>>,
}

struct ProgressiveRegistry {
    next_id: AtomicU64,
    active_count: Arc<AtomicUsize>,
    state: std::sync::Mutex<ProgressiveRegistryState>,
}

impl ProgressiveRegistry {
    fn new() -> Self {
        Self {
            next_id: AtomicU64::new(1),
            active_count: Arc::new(AtomicUsize::new(0)),
            state: std::sync::Mutex::new(ProgressiveRegistryState {
                closed: false,
                entries: HashMap::new(),
            }),
        }
    }

    fn open(&self) {
        if let Ok(mut state) = self.state.lock() {
            state.closed = false;
        }
    }

    fn active_count(&self) -> usize {
        self.active_count.load(Ordering::Acquire)
    }

    fn register(
        &self,
        media_file_id: String,
        child: Child,
        slot: Slot,
    ) -> std::result::Result<Arc<ProgressiveEntry>, Box<(Child, Slot)>> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if state.closed {
            return Err(Box::new((child, slot)));
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        self.active_count.fetch_add(1, Ordering::AcqRel);
        let entry = Arc::new(ProgressiveEntry {
            id,
            media_file_id,
            child: std::sync::Mutex::new(Some(child)),
            slot: std::sync::Mutex::new(Some(slot)),
            counted: AtomicBool::new(true),
            active_count: Arc::clone(&self.active_count),
        });
        state.entries.insert(id, Arc::clone(&entry));
        Ok(entry)
    }

    fn release_entry(&self, entry: &ProgressiveEntry) {
        if let Ok(mut state) = self.state.lock() {
            state.entries.remove(&entry.id);
        }
        entry.release_sync();
    }

    async fn close_and_kill_all(&self) {
        let entries: Vec<Arc<ProgressiveEntry>> = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            state.closed = true;
            state.entries.drain().map(|(_, entry)| entry).collect()
        };
        for entry in entries {
            entry.kill_and_wait().await;
        }
    }
}

/// Live progressive `ffmpeg` stream that shares the [`SlotPool`] budget with HLS
/// and kills/reaps its child process and releases its slot as soon as the HTTP
/// response finishes, the client disconnects, or `TranscodeService::stop()` runs.
pub struct ProgressiveStream {
    reader: ReaderStream<ChildStdout>,
    shutdown: Pin<Box<WaitForCancellationFutureOwned>>,
    entry: Arc<ProgressiveEntry>,
    registry: Arc<ProgressiveRegistry>,
    finished: bool,
}

impl Stream for ProgressiveStream {
    type Item = std::io::Result<Bytes>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<Option<Self::Item>> {
        if self.finished {
            return Poll::Ready(None);
        }
        if self.shutdown.as_mut().poll(cx).is_ready() {
            self.finished = true;
            self.registry.release_entry(&self.entry);
            return Poll::Ready(None);
        }
        match Pin::new(&mut self.reader).poll_next(cx) {
            Poll::Ready(None) => {
                self.finished = true;
                self.registry.release_entry(&self.entry);
                Poll::Ready(None)
            }
            other => other,
        }
    }
}

impl Drop for ProgressiveStream {
    fn drop(&mut self) {
        self.finished = true;
        self.registry.release_entry(&self.entry);
    }
}

use crate::services::manager::{HealthStatus, Service, ServiceHealth, ServicesManager};
use crate::services::transcode::cache::CacheKeeper;
use crate::services::transcode::ffmpeg;
use crate::services::transcode::hwaccel::{
    self, HwAccel, HwCapability, HwConfig, HwPreference, VideoEncoder,
};
use crate::services::transcode::limits::{
    Slot, SlotPool, SlotWaitError, TranscodeBusy, TranscodeLimits, TranscodeResources,
};
use crate::services::transcode::session::{
    RunState, SegmentPlan, SessionKey, SessionRegistry, TranscodeKind, TranscodeSession,
    segment_path,
};

/// Hardware runs that may fail in a row, across sessions, before hardware is set aside and
/// every new run uses software until the service restarts.
pub const HW_GLOBAL_FAILURE_LIMIT: u32 = 3;

/// How long a new hardware run is watched for a start failure before it is trusted. The
/// request is waiting for this segment anyway, so watching adds no delay of its own.
const HW_START_WINDOW: Duration = Duration::from_secs(5);

/// How often a starting run is checked.
const START_POLL: Duration = Duration::from_millis(100);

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
    /// Optional hardware encoding (`TRANSCODE_HW_ACCEL`, `TRANSCODE_HW_DEVICE`).
    pub hw: HwConfig,
    /// Concurrency, queue and cache bounds (`TRANSCODE_MAX_CONCURRENT`, `TRANSCODE_MAX_QUEUE`,
    /// `TRANSCODE_CACHE_MAX_GB`, `TRANSCODE_CACHE_MIN_FREE_GB`).
    pub limits: TranscodeLimits,
}

impl Default for TranscodeServiceConfig {
    fn default() -> Self {
        Self {
            cache_path: PathBuf::from("./data/cache"),
            ffmpeg_path: "ffmpeg".to_string(),
            idle_timeout_minutes: 30,
            reaper_interval_minutes: 5,
            hw: HwConfig::default(),
            limits: TranscodeLimits::default(),
        }
    }
}

struct TranscodeRuntime {
    cancel_token: CancellationToken,
    reaper_handle: tokio::task::JoinHandle<()>,
    detect_handle: tokio::task::JoinHandle<()>,
    resources_handle: tokio::task::JoinHandle<()>,
}

/// The hardware encoder in use and how it has been doing.
struct HwRuntime {
    capability: HwCapability,
    selected: Option<HwAccel>,
}

/// HLS/ffmpeg transcode service: owns the in-memory session registry and
/// progressive DLNA stream tracker behind one shared [`SlotPool`], spawns
/// remux/transcode `ffmpeg` children on demand, and runs the idle-session
/// reaper and resource sweep loops.
pub struct TranscodeService {
    config: TranscodeServiceConfig,
    sessions: Arc<SessionRegistry>,
    progressive: Arc<ProgressiveRegistry>,
    slots: Arc<SlotPool>,
    cache: Arc<CacheKeeper>,
    preempted: Arc<AtomicU64>,
    idle_stopped: Arc<AtomicU64>,
    starts: tokio::sync::Mutex<HashMap<SessionKey, Weak<tokio::sync::Mutex<()>>>>,
    subtitle_slots: tokio::sync::Semaphore,
    shutdown: tokio::sync::RwLock<CancellationToken>,
    ffmpeg_available: tokio::sync::RwLock<bool>,
    hw: Arc<tokio::sync::RwLock<HwRuntime>>,
    inner: tokio::sync::RwLock<Option<TranscodeRuntime>>,
}

impl TranscodeService {
    pub fn new(_manager: Arc<ServicesManager>, config: TranscodeServiceConfig) -> Self {
        let sessions = Arc::new(SessionRegistry::new());
        Self {
            slots: Arc::new(SlotPool::new(
                config.limits.max_concurrent,
                config.limits.max_queue,
            )),
            cache: Arc::new(CacheKeeper::new(
                config.cache_path.join("hls"),
                config.limits.clone(),
                sessions.clone(),
            )),
            preempted: Arc::new(AtomicU64::new(0)),
            idle_stopped: Arc::new(AtomicU64::new(0)),
            sessions,
            progressive: Arc::new(ProgressiveRegistry::new()),
            starts: tokio::sync::Mutex::new(HashMap::new()),
            subtitle_slots: tokio::sync::Semaphore::new(2),
            shutdown: tokio::sync::RwLock::new(CancellationToken::new()),
            ffmpeg_available: tokio::sync::RwLock::new(true),
            hw: Arc::new(tokio::sync::RwLock::new(HwRuntime {
                capability: HwCapability::pending(&config.hw),
                selected: None,
            })),
            inner: tokio::sync::RwLock::new(None),
            config,
        }
    }

    /// The host's hardware encoders and the one in use (`/healthz`, service health).
    pub async fn hw_capability(&self) -> HwCapability {
        self.hw.read().await.capability.clone()
    }

    /// Slots, queue and cache as they are now (`/healthz`, service health, tests).
    pub async fn resources(&self) -> TranscodeResources {
        TranscodeResources {
            slots_total: self.slots.total(),
            slots_in_use: self.slots.in_use(),
            queued: self.slots.queued(),
            max_queue: self.config.limits.max_queue,
            sessions: self.sessions.len().await,
            progressive_streams: self.active_progressive_count(),
            cache_bytes: self.cache.bytes(),
            cache_max_bytes: self.config.limits.cache_max_bytes,
            free_bytes: self.cache.free_bytes(),
            min_free_bytes: self.config.limits.min_free_bytes,
            cache_full: self.cache.is_full(),
            refused: self.slots.refused(),
            preempted: self.preempted.load(Ordering::Relaxed),
            idle_encoders_stopped: self.idle_stopped.load(Ordering::Relaxed),
            sessions_evicted: self.cache.sessions_evicted(),
            segments_pruned: self.cache.segments_pruned(),
        }
    }

    /// Run one resource pass now: free the slots of ended runs, stop idle on-demand encoders
    /// and bring the cache inside its bounds. The service does this every
    /// `limits.sweep_interval`; tests call it directly.
    pub async fn sweep_resources(&self) -> crate::services::transcode::cache::CachePass {
        let stopped = self
            .sessions
            .sweep_runs(self.config.limits.encoder_idle_stop)
            .await;
        self.idle_stopped
            .fetch_add(stopped as u64, Ordering::Relaxed);
        self.cache.enforce().await
    }

    /// Number of running `ffmpeg` encoders across HLS sessions and progressive DLNA streams
    /// (diagnostics and tests).
    pub async fn running_encoders(&self) -> usize {
        self.sessions.running().await + self.active_progressive_count()
    }

    /// Acquire one slot from the shared [`SlotPool`] across HLS and progressive DLNA.
    /// When `check_cache` is true (HLS sessions writing segments under `{cache_path}/hls`),
    /// checks cache capacity first. Progressive DLNA pipes directly to HTTP and does not write
    /// to the HLS cache, while still sharing the same concurrency/queue budget and waking
    /// ended/quiet HLS encoders when slots are full.
    async fn acquire_shared_slot(
        &self,
        check_cache: bool,
    ) -> std::result::Result<Slot, SlotWaitError> {
        let shutdown = self.shutdown.read().await.clone();
        if shutdown.is_cancelled() {
            return Err(SlotWaitError::Cancelled);
        }
        if check_cache {
            self.cache.admit().await.map_err(SlotWaitError::Busy)?;
        }
        if !slots_free(&self.slots) {
            self.sessions.release_ended_runs().await;
        }
        let sessions = self.sessions.clone();
        let preempted = self.preempted.clone();
        let quiet = self.config.limits.preempt_after;
        let slots = self.slots.clone();
        let slot = self
            .slots
            .acquire_or_cancel(self.config.limits.queue_wait, &shutdown, || {
                let sessions = sessions.clone();
                let preempted = preempted.clone();
                let slots = slots.clone();
                async move {
                    sessions.release_ended_runs().await;
                    if slots_free(&slots) {
                        return;
                    }
                    if sessions.preempt_quiet_encoder(quiet).await {
                        preempted.fetch_add(1, Ordering::Relaxed);
                    }
                }
            })
            .await
            .inspect_err(|err| {
                if let SlotWaitError::Busy(busy) = err {
                    warn!(
                        slots = self.slots.total(),
                        queued = self.slots.queued(),
                        active_progressive = self.active_progressive_count(),
                        "Transcode: request refused: {busy}"
                    );
                }
            })?;
        if shutdown.is_cancelled() {
            drop(slot);
            return Err(SlotWaitError::Cancelled);
        }
        Ok(slot)
    }

    /// A slot for a new HLS `ffmpeg` run: refused if the cache has no room, otherwise queued
    /// first come, first served for up to `limits.queue_wait`. While it waits, the encoder of
    /// a session that has been quiet for `limits.preempt_after` may be stopped to make room.
    async fn acquire_slot(&self) -> Result<Slot> {
        match self.acquire_shared_slot(true).await {
            Ok(slot) => Ok(slot),
            Err(SlotWaitError::Busy(busy)) => Err(busy.into()),
            Err(SlotWaitError::Cancelled) => Err(TranscodeUnavailable.into()),
        }
    }

    /// The encoder new on-demand runs start with.
    pub async fn preferred_encoder(&self) -> VideoEncoder {
        match self.hw.read().await.selected {
            Some(accel) => VideoEncoder::hardware(accel, &self.config.hw.render_device),
            None => VideoEncoder::Software,
        }
    }

    /// A hardware run failed. After [`HW_GLOBAL_FAILURE_LIMIT`] in a row hardware is set
    /// aside until restart, with the reason kept for the status.
    async fn record_hw_failure(&self, accel: HwAccel, media_file_id: &str, why: &str) {
        let mut hw = self.hw.write().await;
        hw.capability.consecutive_failures += 1;
        let failures = hw.capability.consecutive_failures;
        warn!(
            media_file_id = %media_file_id,
            hw_accel = %accel,
            consecutive_failures = failures,
            reason = why,
            "Transcode: {accel} encoder failed for media file {media_file_id} ({why}); {failures} hardware failure(s) in a row"
        );
        if failures >= HW_GLOBAL_FAILURE_LIMIT && hw.selected == Some(accel) {
            hw.selected = None;
            hw.capability.active = "software".to_owned();
            hw.capability.fallback_reason = Some(format!(
                "{accel} set aside after {failures} failed runs in a row (last: {why}); using software until the transcode service restarts"
            ));
            warn!(
                hw_accel = %accel,
                consecutive_failures = failures,
                "Transcode: {accel} encoder set aside after {failures} failures in a row; all new transcodes use software"
            );
        }
    }

    async fn record_hw_success(&self) {
        let mut hw = self.hw.write().await;
        if hw.capability.consecutive_failures != 0 {
            hw.capability.consecutive_failures = 0;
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
        self.get_or_start_session_limited(media_file_id, input_path, kind, audio_stream, None, None)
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
        burn: Option<&ffmpeg::BurnIn>,
        limit: Option<&ffmpeg::OutputLimit>,
    ) -> Result<PathBuf> {
        anyhow::ensure!(
            audio_stream.is_none_or(|index| index >= 0),
            "negative audio stream index"
        );
        let limit = limit.filter(|_| kind == TranscodeKind::Transcode);
        anyhow::ensure!(
            burn.is_none() || kind == TranscodeKind::Transcode,
            "burn-in requires transcoding"
        );
        let key = SessionKey::new(media_file_id, kind, audio_stream)
            .with_burn(burn.map(ffmpeg::BurnIn::key))
            .with_limit(limit.map(ffmpeg::OutputLimit::key));
        let start_lock = self.start_lock(&key).await;
        let _start = start_lock.lock().await;
        if let Some(dir) = self.sessions.touch_variant(&key).await {
            return Ok(dir);
        }
        let slot = self.acquire_slot().await?;

        let session_id = Uuid::new_v4().to_string();
        let output_dir = self.hls_root().join(&session_id);
        tokio::fs::create_dir_all(&output_dir)
            .await
            .with_context(|| format!("failed to create HLS output dir {}", output_dir.display()))?;

        let spawned = match burn {
            Some(burn) => ffmpeg::spawn_packaged_burn(
                &self.config.ffmpeg_path,
                input_path,
                &output_dir,
                &session_id,
                audio_stream,
                burn,
                limit,
            ),
            None => ffmpeg::spawn_hls_with_audio(
                &self.config.ffmpeg_path,
                input_path,
                &output_dir,
                &session_id,
                kind,
                audio_stream,
                limit,
            ),
        };
        let mut child = match spawned {
            Ok(child) => child,
            Err(error) => {
                let _ = tokio::fs::remove_dir_all(&output_dir).await;
                return Err(error).with_context(|| {
                    format!("failed to spawn ffmpeg for media file {media_file_id}")
                });
            }
        };

        if self.shutdown.read().await.is_cancelled() {
            let _ = child.start_kill();
            let _ = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
            drop(slot);
            let _ = tokio::fs::remove_dir_all(&output_dir).await;
            return Err(TranscodeUnavailable.into());
        }

        info!(
            media_file_id = %media_file_id,
            session_id = %session_id,
            kind = ?kind,
            audio_stream = ?audio_stream,
            burn = ?key.burn,
            output_dir = %output_dir.display(),
            "Transcode: started HLS session"
        );

        let mut session = TranscodeSession::new(
            media_file_id.to_string(),
            session_id,
            output_dir.clone(),
            kind,
            child,
            Some(slot),
        );
        session.audio_stream = audio_stream;
        session.limit = limit.map(ffmpeg::OutputLimit::key);
        session.burn = key.burn.clone();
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
        session.limit = key.limit.clone();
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
    ) -> Result<Option<PathBuf>> {
        self.on_demand_segment_limited(
            media_file_id,
            input_path,
            kind,
            audio_stream,
            segment,
            audio_only,
            burn,
            None,
        )
        .await
    }

    /// [`Self::on_demand_segment`] for a variant whose video stays within `limit` (a Cast quality
    /// ceiling). Preserves `limit` across hardware-to-software start fallbacks.
    #[allow(clippy::too_many_arguments)]
    pub async fn on_demand_segment_limited(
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
        let limit = limit.filter(|_| !audio_only && kind == TranscodeKind::Transcode);
        let key = SessionKey::new(media_file_id, kind, audio_stream)
            .with_burn(burn.map(ffmpeg::BurnIn::key))
            .with_limit(limit.map(ffmpeg::OutputLimit::key));
        let start_lock = self.start_lock(&key).await;
        let _start = start_lock.lock().await;
        self.ensure_on_demand_session(&key).await?;
        let failures_before = self.sessions.hw_failures(&key).await.unwrap_or(0);
        let previous_encoder = self.sessions.current_encoder(&key).await;
        let plan = self
            .sessions
            .plan_segment(&key, segment)
            .await
            .context("HLS session disappeared while it was in use")?;
        if self.sessions.hw_failures(&key).await.unwrap_or(0) > failures_before
            && let Some(accel) = previous_encoder.as_ref().and_then(VideoEncoder::accel)
        {
            self.record_hw_failure(accel, media_file_id, "stopped with an error mid-session")
                .await;
        }
        let dir = match plan {
            SegmentPlan::PastEnd => return Ok(None),
            SegmentPlan::Ready(dir) | SegmentPlan::Wait(dir) => dir,
            SegmentPlan::Restart(dir, slot) => {
                // A run that was still going passes its slot on; otherwise wait for one.
                let slot = match slot {
                    Some(slot) => slot,
                    None => self.acquire_slot().await?,
                };
                let preferred = self.preferred_encoder().await;
                let encoder = if audio_only {
                    VideoEncoder::Software
                } else {
                    self.sessions.encoder_for(&key, &preferred).await
                };
                info!(
                    media_file_id = %media_file_id,
                    segment,
                    video_encoder = encoder.label(),
                    "Transcode: encoding media file {media_file_id} from segment {segment} with the {} encoder",
                    encoder.label()
                );
                let run = ffmpeg::OnDemandEncode {
                    start_segment: segment,
                    audio_stream,
                    audio_only,
                    burn,
                    encoder: &encoder,
                    limit,
                };
                let mut child = ffmpeg::spawn_on_demand_transcode(
                    &self.config.ffmpeg_path,
                    input_path,
                    &dir,
                    media_file_id,
                    &run,
                )?;
                if self.shutdown.read().await.is_cancelled() {
                    let _ = child.start_kill();
                    let _ = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
                    drop(slot);
                    return Err(TranscodeUnavailable.into());
                }
                if !self
                    .sessions
                    .set_encoder(&key, child, encoder.clone(), slot)
                    .await
                {
                    anyhow::bail!("HLS session ended while its encoder was starting");
                }
                if encoder.accel().is_some() {
                    self.confirm_hardware_start(&key, input_path, &dir, &run)
                        .await?;
                }
                dir
            }
        };
        Ok(Some(segment_path(&dir, segment)))
    }

    /// Watch a new hardware run until it writes its first segment, finishes, or has run for
    /// [`HW_START_WINDOW`]. If it fails first, the same segment is started again in software,
    /// so the request that hit the failure still gets its segment.
    async fn confirm_hardware_start(
        &self,
        key: &SessionKey,
        input_path: &Path,
        dir: &Path,
        run: &ffmpeg::OnDemandEncode<'_>,
    ) -> Result<()> {
        let first = segment_path(dir, run.start_segment);
        let started = tokio::time::Instant::now();
        loop {
            if first.exists() {
                self.record_hw_success().await;
                return Ok(());
            }
            match self.sessions.run_state(key).await {
                Some(RunState::Failed) => break,
                Some(RunState::Finished) => {
                    self.record_hw_success().await;
                    return Ok(());
                }
                // Gone (reaped or removed): nothing left to confirm.
                None => return Ok(()),
                Some(RunState::Running | RunState::Idle) => {}
            }
            if started.elapsed() >= HW_START_WINDOW {
                return Ok(());
            }
            tokio::time::sleep(START_POLL).await;
        }
        let Some((accel, session_failures, slot)) = self.sessions.hardware_start_failed(key).await
        else {
            return Ok(());
        };
        self.record_hw_failure(accel, &key.media_file_id, "failed to start")
            .await;
        info!(
            media_file_id = %key.media_file_id,
            segment = run.start_segment,
            hw_accel = %accel,
            session_failures,
            "Transcode: restarting media file {} at segment {} in software after the {accel} encoder failed",
            key.media_file_id,
            run.start_segment
        );
        // The failed run's slot carries over to the retry, so it never queues behind itself.
        let slot = match slot {
            Some(slot) => slot,
            None => self.acquire_slot().await?,
        };
        let software = VideoEncoder::Software;
        let retry = ffmpeg::OnDemandEncode {
            encoder: &software,
            ..*run
        };
        let child = ffmpeg::spawn_on_demand_transcode(
            &self.config.ffmpeg_path,
            input_path,
            dir,
            &key.media_file_id,
            &retry,
        )?;
        self.sessions.set_encoder(key, child, software, slot).await;
        Ok(())
    }

    /// Wait for a packaged variant's playlist. If its run fails before writing one, it is
    /// restarted once as a full software re-encode ([`ffmpeg::packaged_fallback`]); a second
    /// failure is an error. `Ok(None)` is a timeout.
    pub async fn wait_for_packaged_playlist(
        &self,
        media_file_id: &str,
        input_path: &Path,
        kind: TranscodeKind,
        audio_stream: Option<i32>,
        timeout: Duration,
    ) -> Result<Option<PathBuf>> {
        self.wait_for_packaged_playlist_limited(
            media_file_id,
            input_path,
            kind,
            audio_stream,
            None,
            None,
            timeout,
        )
        .await
    }

    /// [`Self::wait_for_packaged_playlist`] for a variant that may carry a Cast `OutputLimit`.
    #[allow(clippy::too_many_arguments)]
    pub async fn wait_for_packaged_playlist_limited(
        &self,
        media_file_id: &str,
        input_path: &Path,
        kind: TranscodeKind,
        audio_stream: Option<i32>,
        burn: Option<&ffmpeg::BurnIn>,
        limit: Option<&ffmpeg::OutputLimit>,
        timeout: Duration,
    ) -> Result<Option<PathBuf>> {
        let key_limit = limit.filter(|_| kind == TranscodeKind::Transcode);
        let key = SessionKey::new(media_file_id, kind, audio_stream)
            .with_burn(burn.map(ffmpeg::BurnIn::key))
            .with_limit(key_limit.map(ffmpeg::OutputLimit::key));
        let started = tokio::time::Instant::now();
        loop {
            let state = self
                .sessions
                .packaged_state(&key)
                .await
                .with_context(|| {
                    format!("HLS {} session for media file {media_file_id} ended before its playlist was written", kind.as_str())
                })?;
            let playlist = ffmpeg::playlist_path(&state.output_dir);
            if tokio::fs::metadata(&playlist)
                .await
                .is_ok_and(|metadata| metadata.len() > 0)
            {
                return Ok(Some(playlist));
            }
            match state.run {
                RunState::Failed if !state.fallback_used => {
                    let Some(fallback) =
                        ffmpeg::packaged_fallback(kind).filter(|_| key.burn.is_none())
                    else {
                        anyhow::bail!(
                            "ffmpeg failed before writing the HLS {} playlist for media file {media_file_id}",
                            kind.as_str()
                        );
                    };
                    self.start_packaged_fallback(
                        &key,
                        input_path,
                        &state.output_dir,
                        fallback,
                        limit,
                    )
                    .await?;
                }
                RunState::Failed => anyhow::bail!(
                    "ffmpeg failed before writing the HLS playlist for media file {media_file_id}, also after falling back to a full re-encode"
                ),
                RunState::Finished => anyhow::bail!(
                    "ffmpeg finished without writing the HLS {} playlist for media file {media_file_id}",
                    kind.as_str()
                ),
                RunState::Running | RunState::Idle => {}
            }
            if started.elapsed() >= timeout {
                return Ok(None);
            }
            tokio::time::sleep(START_POLL).await;
        }
    }

    async fn start_packaged_fallback(
        &self,
        key: &SessionKey,
        input_path: &Path,
        output_dir: &Path,
        fallback: TranscodeKind,
        limit: Option<&ffmpeg::OutputLimit>,
    ) -> Result<()> {
        let start_lock = self.start_lock(key).await;
        let _start = start_lock.lock().await;
        match self.sessions.fallback_used(key).await {
            Some(false) => {}
            // Another request started the fallback while this one waited for the lock.
            Some(true) => return Ok(()),
            None => anyhow::bail!(
                "HLS session for media file {} ended before its fallback",
                key.media_file_id
            ),
        }
        // The failed run's slot, if it still holds one, carries over to the fallback.
        let slot = match self.sessions.take_slot(key).await {
            Some(slot) => slot,
            None => self.acquire_slot().await?,
        };
        // Partial output of the failed run must not be mixed into the fallback's.
        clear_dir(output_dir).await?;
        warn!(
            media_file_id = %key.media_file_id,
            kind = key.kind.as_str(),
            fallback = fallback.as_str(),
            audio_stream = ?key.audio_stream,
            "Transcode: {} of media file {} failed before its playlist; falling back to a full {} re-encode",
            key.kind.as_str(),
            key.media_file_id,
            fallback.as_str()
        );
        let session_id = format!("{}-fallback", key.media_file_id);
        let child = ffmpeg::spawn_hls_with_audio(
            &self.config.ffmpeg_path,
            input_path,
            output_dir,
            &session_id,
            fallback,
            key.audio_stream,
            limit.filter(|_| fallback == TranscodeKind::Transcode),
        )?;
        if !self.sessions.replace_with_fallback(key, child, slot).await {
            anyhow::bail!(
                "HLS session for media file {} already fell back or ended",
                key.media_file_id
            );
        }
        Ok(())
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

    /// The state of a packaged variant's run, after bumping its `last_accessed` like
    /// [`Self::touch_session_with_audio`]: where its output is and whether `ffmpeg` is still
    /// writing it. `None` if no such session is open. The segment route uses it to tell a
    /// segment still to come from one that never will (Q161).
    pub async fn packaged_progress(
        &self,
        media_file_id: &str,
        kind: TranscodeKind,
        audio_stream: Option<i32>,
        burn: Option<&ffmpeg::BurnIn>,
        limit: Option<&ffmpeg::OutputLimit>,
    ) -> Option<(PathBuf, RunState)> {
        let key = SessionKey::new(media_file_id, kind, audio_stream)
            .with_burn(burn.map(ffmpeg::BurnIn::key))
            .with_limit(
                limit
                    .filter(|_| kind == TranscodeKind::Transcode)
                    .map(ffmpeg::OutputLimit::key),
            );
        let dir = self.sessions.touch_variant(&key).await?;
        let state = self.sessions.run_state(&key).await?;
        Some((dir, state))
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

    /// Number of active progressive DLNA streams holding shared transcode slots.
    pub fn active_progressive_count(&self) -> usize {
        self.progressive.active_count()
    }

    /// Start a bounded progressive DLNA remux/transcode stream sharing the
    /// [`SlotPool`] concurrency and queue budget (`TRANSCODE_MAX_CONCURRENT`,
    /// `TRANSCODE_MAX_QUEUE`) with HLS sessions. Dropping the stream, reaching
    /// EOF, or calling `TranscodeService::stop()` immediately kills `ffmpeg`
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
        let shutdown = self.shutdown.read().await.clone();
        if shutdown.is_cancelled() {
            return Err(ProgressiveStreamError::Unavailable);
        }
        let slot = match self.acquire_shared_slot(false).await {
            Ok(slot) => slot,
            Err(SlotWaitError::Busy(busy)) => return Err(ProgressiveStreamError::Busy(busy)),
            Err(SlotWaitError::Cancelled) => return Err(ProgressiveStreamError::Unavailable),
        };
        if shutdown.is_cancelled() {
            drop(slot);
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
        let entry = match self
            .progressive
            .register(media_file_id.to_owned(), child, slot)
        {
            Ok(entry) => entry,
            Err(rejected) => {
                let (mut child, slot) = *rejected;
                let _ = child.start_kill();
                let _ = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
                drop(slot);
                return Err(ProgressiveStreamError::Unavailable);
            }
        };
        info!(
            media_file_id = %media_file_id,
            kind = ?kind,
            audio_only,
            start_seconds = ?start_seconds,
            active_progressive = self.active_progressive_count(),
            slots_in_use = self.slots.in_use(),
            slots_total = self.slots.total(),
            "Transcode: started progressive DLNA stream"
        );
        Ok(ProgressiveStream {
            reader: ReaderStream::with_capacity(stdout, 64 * 1024),
            shutdown: Box::pin(shutdown.cancelled_owned()),
            entry,
            registry: Arc::clone(&self.progressive),
            finished: false,
        })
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
        self.shutdown.read().await.cancel();
        if let Some(runtime) = previous {
            runtime.cancel_token.cancel();
            runtime.detect_handle.abort();
            let _ = runtime.reaper_handle.await;
            let _ = runtime.resources_handle.await;
        }
        self.progressive.close_and_kill_all().await;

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

        // Hardware detection runs beside startup: new runs use software until it settles.
        *self.hw.write().await = HwRuntime {
            capability: HwCapability::pending(&self.config.hw),
            selected: None,
        };
        let detect_handle = tokio::spawn(detect_hardware(
            self.config.ffmpeg_path.clone(),
            self.config.hw.clone(),
            self.hw.clone(),
        ));

        let cancel_token = CancellationToken::new();
        *self.shutdown.write().await = cancel_token.clone();
        self.progressive.open();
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

        let resources_handle = tokio::spawn(resources_loop(
            self.sessions.clone(),
            self.cache.clone(),
            self.idle_stopped.clone(),
            self.config.limits.clone(),
            cancel_token.clone(),
        ));

        *self.inner.write().await = Some(TranscodeRuntime {
            cancel_token,
            reaper_handle,
            detect_handle,
            resources_handle,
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
        self.shutdown.read().await.cancel();
        if let Some(runtime) = previous {
            runtime.cancel_token.cancel();
            runtime.detect_handle.abort();
            let _ = runtime.reaper_handle.await;
            let _ = runtime.resources_handle.await;
        }
        // Kill every live progressive DLNA child and HLS child + delete HLS segment dirs so
        // graceful shutdown never leaves an orphaned ffmpeg process or leaked slot behind.
        self.progressive.close_and_kill_all().await;
        self.sessions.kill_all().await;
        info!(service = "transcode", "Transcode service stopped");
        Ok(())
    }

    async fn health(&self) -> Result<ServiceHealth> {
        let runtime = self.inner.read().await;
        let Some(runtime) = runtime.as_ref() else {
            return Ok(ServiceHealth::degraded("transcode service not started"));
        };
        if runtime.reaper_handle.is_finished() || runtime.resources_handle.is_finished() {
            return Ok(ServiceHealth::degraded(
                "transcode reaper worker exited unexpectedly",
            ));
        }
        if !*self.ffmpeg_available.read().await {
            return Ok(ServiceHealth::degraded(
                "ffmpeg is unavailable; HLS transcode/remux requests will fail",
            ));
        }
        // Software always works, so hardware state is reported, never a degradation. A full
        // cache is: new transcodes are refused until it has room.
        let resources = self.resources().await;
        let message = format!(
            "{}; {}",
            self.hw.read().await.capability.summary(),
            resources.summary()
        );
        if resources.cache_full {
            return Ok(ServiceHealth::degraded(message));
        }
        Ok(ServiceHealth {
            status: HealthStatus::Healthy,
            message: Some(message),
        })
    }
}

/// Probe the host's hardware encoders and select one if the preference allows.
async fn detect_hardware(
    ffmpeg_path: String,
    config: HwConfig,
    hw: Arc<tokio::sync::RwLock<HwRuntime>>,
) {
    let statuses = if config.preference == HwPreference::Software {
        hwaccel::list_without_probing(&ffmpeg_path, &config).await
    } else {
        hwaccel::detect(&ffmpeg_path, &config).await
    };
    let (selected, fallback_reason) = hwaccel::select(config.preference, &statuses);
    let mut runtime = hw.write().await;
    runtime.selected = selected;
    runtime.capability = HwCapability {
        preference: config.preference.label(),
        render_device: config.render_device.display().to_string(),
        detected: true,
        encoders: statuses,
        active: selected.map_or("software", HwAccel::as_str).to_owned(),
        fallback_reason,
        consecutive_failures: 0,
    };
    if runtime.capability.fallback_reason.is_some() {
        warn!(
            ffmpeg_path = %ffmpeg_path,
            "Transcode: hardware encoding was requested but is unavailable; {}",
            runtime.capability.summary()
        );
    } else {
        info!(ffmpeg_path = %ffmpeg_path, "Transcode: {}", runtime.capability.summary());
    }
}

/// Empty a session directory, keeping the directory.
async fn clear_dir(dir: &Path) -> Result<()> {
    if let Err(error) = tokio::fs::remove_dir_all(dir).await
        && error.kind() != std::io::ErrorKind::NotFound
    {
        return Err(error)
            .with_context(|| format!("failed to clear HLS output dir {}", dir.display()));
    }
    tokio::fs::create_dir_all(dir)
        .await
        .with_context(|| format!("failed to recreate HLS output dir {}", dir.display()))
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

async fn resources_loop(
    sessions: Arc<SessionRegistry>,
    cache: Arc<CacheKeeper>,
    idle_stopped: Arc<AtomicU64>,
    limits: TranscodeLimits,
    cancel: CancellationToken,
) {
    loop {
        tokio::select! {
            _ = cancel.cancelled() => break,
            _ = tokio::time::sleep(limits.sweep_interval.max(Duration::from_secs(1))) => {
                let stopped = sessions.sweep_runs(limits.encoder_idle_stop).await;
                if stopped > 0 {
                    idle_stopped.fetch_add(stopped as u64, Ordering::Relaxed);
                    info!(count = stopped, "Transcode: stopped on-demand encoders nobody is watching");
                }
                cache.enforce().await;
            }
        }
    }
}

/// Whether a slot is free now (one just released by an ended run goes to the queue head).
fn slots_free(slots: &SlotPool) -> bool {
    slots.in_use() < slots.total()
}

/// The busy reason behind a transcode error, if that is what it is.
pub fn busy_reason(error: &anyhow::Error) -> Option<&TranscodeBusy> {
    error
        .chain()
        .find_map(|cause| cause.downcast_ref::<TranscodeBusy>())
}

/// Whether the error occurred because the transcode service is stopping/unavailable.
pub fn is_unavailable(error: &anyhow::Error) -> bool {
    error
        .chain()
        .any(|cause| cause.is::<TranscodeUnavailable>())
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
            "#!/bin/sh\ncase \" $* \" in\n  *\" -version \"*|*\" -encoders \"*) echo 'ok'; exit 0;;\nesac\nsleep 10\n",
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

        let transcode = TranscodeService::new(
            Arc::clone(&services),
            TranscodeServiceConfig {
                cache_path: temp.path().join("cache"),
                ffmpeg_path: fake_ffmpeg.display().to_string(),
                limits: TranscodeLimits {
                    max_concurrent: 1,
                    max_queue: 0,
                    ..TranscodeLimits::default()
                },
                ..Default::default()
            },
        );
        transcode.start().await.unwrap();

        let first = transcode
            .start_progressive_stream("f1", &input, TranscodeKind::Remux, false, None, None)
            .await
            .expect("first slot should succeed");
        assert_eq!(transcode.active_progressive_count(), 1);
        let resources = transcode.resources().await;
        assert_eq!(resources.slots_in_use, 1);
        assert_eq!(resources.progressive_streams, 1);

        let second = transcode
            .start_progressive_stream("f2", &input, TranscodeKind::Remux, false, None, None)
            .await;
        assert!(matches!(
            second,
            Err(ProgressiveStreamError::Busy(TranscodeBusy::QueueFull {
                slots: 1,
                queued: 0
            }))
        ));
        assert_eq!(transcode.resources().await.refused, 1);

        drop(first);
        assert_eq!(transcode.active_progressive_count(), 0);
        assert_eq!(transcode.resources().await.slots_in_use, 0);

        let third = transcode
            .start_progressive_stream("f3", &input, TranscodeKind::Remux, false, None, None)
            .await
            .expect("slot must be available after drop");
        drop(third);

        transcode.stop().await.unwrap();
        services.stop_all().await.unwrap();
    }
}
