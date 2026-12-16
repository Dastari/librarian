//! Shared limits on transcoding: how many `ffmpeg` runs may encode at once, how many requests
//! may queue for one, and how large the HLS cache may grow (design.md Q159).
//!
//! - [`SlotPool`]: one slot per running `ffmpeg`. A session owns at most one slot, which moves
//!   with it through seeks, hardware retries and the packaged fallback, so none of those ever
//!   queues behind itself. Waiting requests are admitted first come, first served (tokio's
//!   semaphore is FIFO); a request whose client goes away leaves the queue when its future is
//!   dropped.
//! - [`TranscodeLimits`]: the configured bounds, read from the environment.
//! - [`TranscodeBusy`]: the error a request gets when no slot or no cache space is available.
//!   The HLS routes turn it into `503` with `Retry-After`.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::Duration;

use serde::Serialize;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio_util::sync::CancellationToken;
use tracing::warn;

const GIB: f64 = 1024.0 * 1024.0 * 1024.0;

/// Bounds on concurrent transcodes and on the HLS cache.
#[derive(Debug, Clone)]
pub struct TranscodeLimits {
    /// `ffmpeg` runs that may encode at once, across every session (`TRANSCODE_MAX_CONCURRENT`).
    pub max_concurrent: usize,
    /// Requests that may wait for a slot at once; more are refused straight away
    /// (`TRANSCODE_MAX_QUEUE`).
    pub max_queue: usize,
    /// How long one request waits in the queue before it is refused.
    pub queue_wait: Duration,
    /// Largest the HLS cache may grow, in bytes (`TRANSCODE_CACHE_MAX_GB`).
    pub cache_max_bytes: u64,
    /// Free space the cache's volume must keep, in bytes (`TRANSCODE_CACHE_MIN_FREE_GB`).
    pub min_free_bytes: u64,
    /// A session asked for within this long is never evicted whole.
    pub protect_window: Duration,
    /// An on-demand encoder nobody has asked anything of for this long is stopped. Its
    /// segments stay; the next request starts a new run.
    pub encoder_idle_stop: Duration,
    /// When every slot is taken, an on-demand encoder whose session has been quiet this long
    /// is stopped to admit a waiting request.
    pub preempt_after: Duration,
    /// How often runs are checked and the cache measured.
    pub sweep_interval: Duration,
}

impl Default for TranscodeLimits {
    fn default() -> Self {
        Self {
            max_concurrent: 3,
            max_queue: 8,
            queue_wait: Duration::from_secs(15),
            cache_max_bytes: 20 * 1024 * 1024 * 1024,
            min_free_bytes: 2 * 1024 * 1024 * 1024,
            protect_window: Duration::from_secs(120),
            encoder_idle_stop: Duration::from_secs(90),
            preempt_after: Duration::from_secs(20),
            sweep_interval: Duration::from_secs(10),
        }
    }
}

impl TranscodeLimits {
    /// The defaults, with `TRANSCODE_MAX_CONCURRENT`, `TRANSCODE_MAX_QUEUE`,
    /// `TRANSCODE_CACHE_MAX_GB` and `TRANSCODE_CACHE_MIN_FREE_GB` applied. A value that cannot
    /// be read is logged and the default kept.
    pub fn from_env() -> Self {
        Self::from_lookup(|name| std::env::var(name).ok())
    }

    pub fn from_lookup(lookup: impl Fn(&str) -> Option<String>) -> Self {
        let mut limits = Self::default();
        let read = |name: &str| lookup(name).map(|value| value.trim().to_owned());
        if let Some(value) = read("TRANSCODE_MAX_CONCURRENT") {
            match value.parse::<usize>() {
                Ok(count) if count >= 1 => limits.max_concurrent = count,
                _ => {
                    warn!(value = %value, "Transcode: TRANSCODE_MAX_CONCURRENT must be a whole number of at least 1; using {}", limits.max_concurrent)
                }
            }
        }
        if let Some(value) = read("TRANSCODE_MAX_QUEUE") {
            match value.parse::<usize>() {
                Ok(count) => limits.max_queue = count,
                _ => {
                    warn!(value = %value, "Transcode: TRANSCODE_MAX_QUEUE must be a whole number; using {}", limits.max_queue)
                }
            }
        }
        if let Some(value) = read("TRANSCODE_CACHE_MAX_GB") {
            match parse_gib(&value) {
                Some(bytes) if bytes > 0 => limits.cache_max_bytes = bytes,
                _ => {
                    warn!(value = %value, "Transcode: TRANSCODE_CACHE_MAX_GB must be a positive number of GiB; using the default")
                }
            }
        }
        if let Some(value) = read("TRANSCODE_CACHE_MIN_FREE_GB") {
            match parse_gib(&value) {
                Some(bytes) => limits.min_free_bytes = bytes,
                None => {
                    warn!(value = %value, "Transcode: TRANSCODE_CACHE_MIN_FREE_GB must be a number of GiB; using the default")
                }
            }
        }
        limits
    }
}

fn parse_gib(value: &str) -> Option<u64> {
    let gib = value.parse::<f64>().ok()?;
    (gib.is_finite() && gib >= 0.0).then_some((gib * GIB) as u64)
}

/// Why a transcode request could not be admitted. Retrying later can succeed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TranscodeBusy {
    #[error("all {slots} transcode slots are busy and {queued} request(s) are already waiting")]
    QueueFull { slots: usize, queued: usize },
    #[error("all {slots} transcode slots stayed busy for {waited_secs} s")]
    Timeout { slots: usize, waited_secs: u64 },
    #[error("the transcode cache is full: {0}")]
    CacheFull(String),
}

impl TranscodeBusy {
    /// Seconds a client should wait before asking again.
    pub fn retry_after_secs(&self) -> u64 {
        match self {
            Self::QueueFull { .. } | Self::Timeout { .. } => 5,
            Self::CacheFull(_) => 15,
        }
    }
}

/// Why waiting for a shared transcode slot ended without granting one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SlotWaitError {
    /// All slots (or the queue) are busy, or the bounded wait expired.
    Busy(TranscodeBusy),
    /// The transcode service is stopping, so the wait was aborted.
    Cancelled,
}

/// The right to run one `ffmpeg`. Dropping it frees the slot.
pub struct Slot(#[allow(dead_code)] OwnedSemaphorePermit);

impl std::fmt::Debug for Slot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Slot")
    }
}

/// Counted slots for running encoders, with a bounded first-come queue.
pub struct SlotPool {
    semaphore: Arc<Semaphore>,
    total: usize,
    max_queue: usize,
    queued: AtomicUsize,
    granted: AtomicU64,
    refused: AtomicU64,
}

/// Leaves the queue count when the waiting request ends, however it ends.
struct Queued<'a>(&'a AtomicUsize);

impl Drop for Queued<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

impl SlotPool {
    pub fn new(total: usize, max_queue: usize) -> Self {
        let total = total.max(1);
        Self {
            semaphore: Arc::new(Semaphore::new(total)),
            total,
            max_queue,
            queued: AtomicUsize::new(0),
            granted: AtomicU64::new(0),
            refused: AtomicU64::new(0),
        }
    }

    pub fn total(&self) -> usize {
        self.total
    }

    pub fn in_use(&self) -> usize {
        self.total - self.semaphore.available_permits()
    }

    pub fn queued(&self) -> usize {
        self.queued.load(Ordering::SeqCst)
    }

    pub fn granted(&self) -> u64 {
        self.granted.load(Ordering::Relaxed)
    }

    pub fn refused(&self) -> u64 {
        self.refused.load(Ordering::Relaxed)
    }

    /// A slot if one is free right now. Never jumps a queue: with requests waiting, this fails.
    pub fn try_acquire(&self) -> Option<Slot> {
        if self.queued() > 0 {
            return None;
        }
        let permit = self.semaphore.clone().try_acquire_owned().ok()?;
        self.granted.fetch_add(1, Ordering::Relaxed);
        Some(Slot(permit))
    }

    /// Wait in line for a slot for at most `wait`. While waiting, `on_wait` is called about
    /// every 250 ms so the caller can free a slot (by stopping a quiet encoder); the place in
    /// line is kept across those calls.
    pub async fn acquire<F, Fut>(&self, wait: Duration, on_wait: F) -> Result<Slot, TranscodeBusy>
    where
        F: FnMut() -> Fut,
        Fut: std::future::Future<Output = ()>,
    {
        let never = CancellationToken::new();
        match self.acquire_or_cancel(wait, &never, on_wait).await {
            Ok(slot) => Ok(slot),
            Err(SlotWaitError::Busy(busy)) => Err(busy),
            Err(SlotWaitError::Cancelled) => unreachable!("uncancelled token cannot cancel"),
        }
    }

    /// Like [`Self::acquire`], but aborts immediately when `cancel` is triggered (e.g., on
    /// service shutdown) without leaking a queue entry or counting a capacity refusal.
    pub async fn acquire_or_cancel<F, Fut>(
        &self,
        wait: Duration,
        cancel: &CancellationToken,
        mut on_wait: F,
    ) -> Result<Slot, SlotWaitError>
    where
        F: FnMut() -> Fut,
        Fut: std::future::Future<Output = ()>,
    {
        if cancel.is_cancelled() {
            return Err(SlotWaitError::Cancelled);
        }
        if let Some(slot) = self.try_acquire() {
            if cancel.is_cancelled() {
                drop(slot);
                return Err(SlotWaitError::Cancelled);
            }
            return Ok(slot);
        }
        let queued = self.queued.fetch_add(1, Ordering::SeqCst);
        let _queued = Queued(&self.queued);
        if queued >= self.max_queue {
            self.refused.fetch_add(1, Ordering::Relaxed);
            return Err(SlotWaitError::Busy(TranscodeBusy::QueueFull {
                slots: self.total,
                queued,
            }));
        }
        let deadline = tokio::time::Instant::now() + wait;
        let acquire = self.semaphore.clone().acquire_owned();
        tokio::pin!(acquire);
        loop {
            tokio::select! {
                biased;
                _ = cancel.cancelled() => {
                    return Err(SlotWaitError::Cancelled);
                }
                permit = &mut acquire => {
                    let permit = permit.expect("transcode slot semaphore is never closed");
                    if cancel.is_cancelled() {
                        drop(permit);
                        return Err(SlotWaitError::Cancelled);
                    }
                    self.granted.fetch_add(1, Ordering::Relaxed);
                    return Ok(Slot(permit));
                }
                _ = tokio::time::sleep_until(deadline) => {
                    self.refused.fetch_add(1, Ordering::Relaxed);
                    return Err(SlotWaitError::Busy(TranscodeBusy::Timeout {
                        slots: self.total,
                        waited_secs: wait.as_secs(),
                    }));
                }
                _ = tokio::time::sleep(Duration::from_millis(250)) => on_wait().await,
            }
        }
    }
}

/// Slots, queue and cache as they are now (`/healthz`, service health, tests).
#[derive(Debug, Clone, Default, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct TranscodeResources {
    pub slots_total: usize,
    pub slots_in_use: usize,
    pub queued: usize,
    pub max_queue: usize,
    pub sessions: usize,
    /// Active progressive DLNA streams sharing the same slot pool.
    pub progressive_streams: usize,
    pub cache_bytes: u64,
    pub cache_max_bytes: u64,
    /// Free space on the cache's volume at the last measurement, if it could be read.
    pub free_bytes: Option<u64>,
    pub min_free_bytes: u64,
    /// The cache could not be brought under its bounds: new runs are refused until it is.
    pub cache_full: bool,
    pub refused: u64,
    pub preempted: u64,
    pub idle_encoders_stopped: u64,
    pub sessions_evicted: u64,
    pub segments_pruned: u64,
}

impl TranscodeResources {
    pub fn summary(&self) -> String {
        let mb = |bytes: u64| bytes / (1024 * 1024);
        let progressive = if self.progressive_streams > 0 {
            format!(" ({} progressive)", self.progressive_streams)
        } else {
            String::new()
        };
        format!(
            "transcode slots {}/{} in use{}, {} waiting; cache {} of {} MiB{}",
            self.slots_in_use,
            self.slots_total,
            progressive,
            self.queued,
            mb(self.cache_bytes),
            mb(self.cache_max_bytes),
            if self.cache_full {
                " (full: new transcodes refused)"
            } else {
                ""
            }
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn limits_come_from_the_environment_and_bad_values_keep_defaults() {
        let limits = TranscodeLimits::from_lookup(|name| {
            match name {
                "TRANSCODE_MAX_CONCURRENT" => Some("5"),
                "TRANSCODE_MAX_QUEUE" => Some("0"),
                "TRANSCODE_CACHE_MAX_GB" => Some("1.5"),
                "TRANSCODE_CACHE_MIN_FREE_GB" => Some(" 0 "),
                _ => None,
            }
            .map(str::to_owned)
        });
        assert_eq!(limits.max_concurrent, 5);
        assert_eq!(limits.max_queue, 0);
        assert_eq!(limits.cache_max_bytes, 1610612736);
        assert_eq!(limits.min_free_bytes, 0);

        let bad = TranscodeLimits::from_lookup(|name| {
            match name {
                "TRANSCODE_MAX_CONCURRENT" => Some("0"),
                "TRANSCODE_MAX_QUEUE" => Some("-1"),
                "TRANSCODE_CACHE_MAX_GB" => Some("0"),
                "TRANSCODE_CACHE_MIN_FREE_GB" => Some("lots"),
                _ => None,
            }
            .map(str::to_owned)
        });
        let defaults = TranscodeLimits::default();
        assert_eq!(bad.max_concurrent, defaults.max_concurrent);
        assert_eq!(bad.max_queue, defaults.max_queue);
        assert_eq!(bad.cache_max_bytes, defaults.cache_max_bytes);
        assert_eq!(bad.min_free_bytes, defaults.min_free_bytes);
    }

    #[tokio::test]
    async fn slots_are_bounded_queued_in_order_and_freed_on_drop() {
        let pool = Arc::new(SlotPool::new(1, 1));
        let first = pool.try_acquire().unwrap();
        assert_eq!(pool.in_use(), 1);
        assert!(pool.try_acquire().is_none());

        // One may wait; a second waiter is refused at once.
        let waiter = {
            let pool = pool.clone();
            tokio::spawn(async move { pool.acquire(Duration::from_secs(5), || async {}).await })
        };
        while pool.queued() == 0 {
            tokio::task::yield_now().await;
        }
        assert!(matches!(
            pool.acquire(Duration::from_secs(5), || async {}).await,
            Err(TranscodeBusy::QueueFull {
                slots: 1,
                queued: 1
            })
        ));
        // A free slot goes to the one in line, not to a newcomer.
        drop(first);
        let second = waiter.await.unwrap().unwrap();
        assert_eq!(pool.queued(), 0);
        assert_eq!(pool.in_use(), 1);
        drop(second);
        assert_eq!(pool.in_use(), 0);
    }

    #[tokio::test]
    async fn a_waiter_that_gives_up_or_times_out_leaves_the_queue() {
        let pool = Arc::new(SlotPool::new(1, 4));
        let held = pool.try_acquire().unwrap();
        // Cancelled: the client went away.
        let cancelled = {
            let pool = pool.clone();
            tokio::spawn(async move { pool.acquire(Duration::from_secs(60), || async {}).await })
        };
        while pool.queued() == 0 {
            tokio::task::yield_now().await;
        }
        cancelled.abort();
        let _ = cancelled.await;
        assert_eq!(pool.queued(), 0);
        // Timed out, having asked for a slot to be freed while it waited.
        let asked = AtomicUsize::new(0);
        let result = pool
            .acquire(Duration::from_millis(600), || {
                asked.fetch_add(1, Ordering::SeqCst);
                async {}
            })
            .await;
        assert!(matches!(result, Err(TranscodeBusy::Timeout { .. })));
        assert!(asked.load(Ordering::SeqCst) >= 1);
        assert_eq!(pool.queued(), 0);
        drop(held);
        assert_eq!(pool.in_use(), 0);
        assert!(pool.try_acquire().is_some());
    }
}
