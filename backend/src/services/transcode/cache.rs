//! Keeps the HLS cache (`{cache_path}/hls`) inside its bounds (design.md Q159).
//!
//! Each pass takes a snapshot of the sessions, then measures their directories and the
//! volume's free space with no lock held. If the cache is over `cache_max_bytes`, or the volume
//! has less than `min_free_bytes` free, space is reclaimed in this order:
//!
//! 1. directories under `hls/` that no session owns (left by a failed start), once a minute old;
//! 2. whole sessions nobody has asked for within `protect_window`, least recently used first
//!    (their encoder is stopped and their directory removed, exactly as the idle reaper does);
//! 3. segments of on-demand sessions more than [`KEEP_BEHIND`] segments behind the one last
//!    asked for. They can be encoded again if someone seeks back; packaged (remux,
//!    audio-only) sessions are never pruned, since their playlist lists every segment.
//!
//! If that is still not enough, the cache is marked full and new runs are refused with
//! [`TranscodeBusy::CacheFull`] until a later pass finds room. Sessions already playing are
//! never evicted to make room for a new one.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

use chrono::Utc;
use tracing::{info, warn};

use super::limits::{TranscodeBusy, TranscodeLimits};
use super::session::{SessionRegistry, SessionSnapshot, segment_number};

/// Segments kept behind the one last asked for, so a short skip back is still instant.
pub const KEEP_BEHIND: u32 = 5;

/// A directory under `hls/` that no session owns is removed once it is this old, so a session
/// being set up right now is never mistaken for one.
const ORPHAN_AGE: Duration = Duration::from_secs(60);

#[derive(Debug, Default)]
struct DirUsage {
    bytes: u64,
    /// `(segment number, bytes)` of each segment file.
    segments: Vec<(u32, u64)>,
}

/// What one pass found and did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CachePass {
    pub bytes_before: u64,
    pub bytes_after: u64,
    pub free_bytes: Option<u64>,
    pub orphans_removed: usize,
    pub sessions_evicted: usize,
    pub segments_pruned: usize,
    pub full: bool,
}

pub struct CacheKeeper {
    hls_root: PathBuf,
    limits: TranscodeLimits,
    sessions: Arc<SessionRegistry>,
    pass: tokio::sync::Mutex<()>,
    full: AtomicBool,
    full_reason: std::sync::Mutex<String>,
    bytes: AtomicU64,
    /// `u64::MAX` when the free space could not be read.
    free: AtomicU64,
    evicted: AtomicU64,
    pruned: AtomicU64,
}

impl CacheKeeper {
    pub fn new(hls_root: PathBuf, limits: TranscodeLimits, sessions: Arc<SessionRegistry>) -> Self {
        Self {
            hls_root,
            limits,
            sessions,
            pass: tokio::sync::Mutex::new(()),
            full: AtomicBool::new(false),
            full_reason: std::sync::Mutex::new(String::new()),
            bytes: AtomicU64::new(0),
            free: AtomicU64::new(u64::MAX),
            evicted: AtomicU64::new(0),
            pruned: AtomicU64::new(0),
        }
    }

    pub fn bytes(&self) -> u64 {
        self.bytes.load(Ordering::Relaxed)
    }

    pub fn free_bytes(&self) -> Option<u64> {
        Some(self.free.load(Ordering::Relaxed)).filter(|free| *free != u64::MAX)
    }

    pub fn is_full(&self) -> bool {
        self.full.load(Ordering::SeqCst)
    }

    pub fn sessions_evicted(&self) -> u64 {
        self.evicted.load(Ordering::Relaxed)
    }

    pub fn segments_pruned(&self) -> u64 {
        self.pruned.load(Ordering::Relaxed)
    }

    /// May a new `ffmpeg` run start? Checks the volume's free space on the spot, and if the
    /// cache is (or was) over its bounds runs a pass first.
    pub async fn admit(&self) -> Result<(), TranscodeBusy> {
        let low_on_space = free_space(&self.hls_root)
            .await
            .is_some_and(|free| free < self.limits.min_free_bytes);
        if !low_on_space && !self.is_full() {
            return Ok(());
        }
        let pass = self.enforce().await;
        if pass.full {
            let reason = self
                .full_reason
                .lock()
                .map(|reason| reason.clone())
                .unwrap_or_default();
            return Err(TranscodeBusy::CacheFull(reason));
        }
        Ok(())
    }

    /// Measure the cache and reclaim space until it is inside its bounds, if it can be.
    pub async fn enforce(&self) -> CachePass {
        let _pass = self.pass.lock().await;
        let snapshot = self.sessions.snapshot().await;
        let owned: HashSet<PathBuf> = snapshot.iter().map(|s| s.output_dir.clone()).collect();
        let root = self.hls_root.clone();
        let (usage, orphans) = tokio::task::spawn_blocking(move || measure(&root, &owned))
            .await
            .unwrap_or_default();
        let mut result = CachePass::default();
        let mut total: u64 = usage.iter().map(|(_, usage)| usage.bytes).sum::<u64>()
            + orphans.iter().map(|(_, bytes)| bytes).sum::<u64>();
        result.bytes_before = total;

        // Left by a failed start; nothing will ever serve them.
        for (dir, bytes) in orphans {
            if self.sessions.owns_dir(&dir).await {
                continue;
            }
            if tokio::fs::remove_dir_all(&dir).await.is_ok() {
                total = total.saturating_sub(bytes);
                result.orphans_removed += 1;
            }
        }

        let free = free_space(&self.hls_root).await;
        let mut need = self.overage(total, free);
        if need > 0 {
            let protect_cutoff = Utc::now()
                - chrono::Duration::from_std(self.limits.protect_window).unwrap_or_default();
            let mut unused: Vec<&SessionSnapshot> = snapshot
                .iter()
                .filter(|session| session.last_accessed <= protect_cutoff)
                .collect();
            unused.sort_by_key(|session| session.last_accessed);
            for session in unused {
                if need == 0 {
                    break;
                }
                if self
                    .sessions
                    .evict_if_unused(
                        &session.key,
                        session.last_accessed,
                        self.limits.protect_window,
                    )
                    .await
                {
                    let freed = usage_of(&usage, &session.output_dir).map_or(0, |u| u.bytes);
                    info!(
                        media_file_id = %session.key.media_file_id,
                        kind = session.key.kind.as_str(),
                        freed_bytes = freed,
                        "Transcode: evicted an unused HLS session to keep the cache in bounds"
                    );
                    total = total.saturating_sub(freed);
                    need = need.saturating_sub(freed);
                    result.sessions_evicted += 1;
                }
            }
        }
        if need > 0 {
            // Largest first: the fewest sessions lose their skip-back.
            let mut on_demand: Vec<(&SessionSnapshot, &DirUsage)> = snapshot
                .iter()
                .filter(|session| session.on_demand)
                .filter_map(|session| Some((session, usage_of(&usage, &session.output_dir)?)))
                .collect();
            on_demand.sort_by_key(|(_, usage)| std::cmp::Reverse(usage.bytes));
            for (session, dir_usage) in on_demand {
                if need == 0 {
                    break;
                }
                let Some(keep_from) = session
                    .last_segment
                    .map(|segment| segment.saturating_sub(KEEP_BEHIND))
                else {
                    continue;
                };
                let mut pruned_below = None;
                for (segment, bytes) in &dir_usage.segments {
                    if need == 0 {
                        break;
                    }
                    if *segment >= keep_from {
                        continue;
                    }
                    let path = super::session::segment_path(&session.output_dir, *segment);
                    if tokio::fs::remove_file(&path).await.is_ok() {
                        total = total.saturating_sub(*bytes);
                        need = need.saturating_sub(*bytes);
                        result.segments_pruned += 1;
                        pruned_below = Some(segment + 1);
                    }
                }
                if let Some(below) = pruned_below {
                    self.sessions.note_pruned(&session.key, below).await;
                }
            }
        }

        let free_after = free_space(&self.hls_root).await;
        result.bytes_after = total;
        result.free_bytes = free_after;
        result.full = self.overage(total, free_after) > 0;
        self.bytes.store(total, Ordering::Relaxed);
        self.free
            .store(free_after.unwrap_or(u64::MAX), Ordering::Relaxed);
        self.evicted
            .fetch_add(result.sessions_evicted as u64, Ordering::Relaxed);
        self.pruned
            .fetch_add(result.segments_pruned as u64, Ordering::Relaxed);
        let was_full = self.full.swap(result.full, Ordering::SeqCst);
        if result.full {
            let reason = format!(
                "{} MiB cached of {} MiB allowed, {} free on its volume of {} MiB required",
                total / (1024 * 1024),
                self.limits.cache_max_bytes / (1024 * 1024),
                free_after.map_or_else(
                    || "unknown".to_owned(),
                    |free| format!("{} MiB", free / (1024 * 1024))
                ),
                self.limits.min_free_bytes / (1024 * 1024),
            );
            if !was_full {
                warn!(
                    cache_bytes = total,
                    free_bytes = ?free_after,
                    "Transcode: HLS cache is full and nothing more can be reclaimed ({reason}); new transcodes are refused until there is room"
                );
            }
            if let Ok(mut stored) = self.full_reason.lock() {
                *stored = reason;
            }
        } else if was_full {
            info!(cache_bytes = total, "Transcode: HLS cache has room again");
        }
        result
    }

    /// Bytes that have to go for the cache to be inside its bounds.
    fn overage(&self, total: u64, free: Option<u64>) -> u64 {
        let over_size = total.saturating_sub(self.limits.cache_max_bytes);
        let short_of_free = free.map_or(0, |free| self.limits.min_free_bytes.saturating_sub(free));
        over_size.max(short_of_free)
    }
}

fn usage_of<'a>(usage: &'a [(PathBuf, DirUsage)], dir: &Path) -> Option<&'a DirUsage> {
    usage
        .iter()
        .find(|(path, _)| path == dir)
        .map(|(_, usage)| usage)
}

/// Sizes of the session directories, and the directories under `root` nobody owns that are
/// old enough to remove. Blocking: run on the blocking pool.
#[allow(clippy::type_complexity)]
fn measure(
    root: &Path,
    owned: &HashSet<PathBuf>,
) -> (Vec<(PathBuf, DirUsage)>, Vec<(PathBuf, u64)>) {
    let mut sessions = Vec::new();
    let mut orphans = Vec::new();
    let Ok(entries) = std::fs::read_dir(root) else {
        return (sessions, orphans);
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(metadata) = entry.metadata() else {
            continue;
        };
        if !metadata.is_dir() {
            continue;
        }
        let usage = dir_usage(&path);
        if owned.contains(&path) {
            sessions.push((path, usage));
        } else {
            let age = metadata
                .modified()
                .ok()
                .and_then(|modified| SystemTime::now().duration_since(modified).ok())
                .unwrap_or_default();
            if age >= ORPHAN_AGE {
                orphans.push((path, usage.bytes));
            }
        }
    }
    (sessions, orphans)
}

fn dir_usage(dir: &Path) -> DirUsage {
    let mut usage = DirUsage::default();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return usage;
    };
    for entry in entries.flatten() {
        let Ok(metadata) = entry.metadata() else {
            continue;
        };
        if !metadata.is_file() {
            continue;
        }
        usage.bytes += metadata.len();
        if let Some(segment) = entry.file_name().to_str().and_then(segment_number) {
            usage.segments.push((segment, metadata.len()));
        }
    }
    usage.segments.sort_unstable();
    usage
}

/// Free space for an unprivileged writer on the volume holding `dir`.
async fn free_space(dir: &Path) -> Option<u64> {
    let dir = dir.to_path_buf();
    tokio::task::spawn_blocking(move || {
        crate::services::library_storage::local_capacity(&dir)
            .ok()
            .map(|capacity| capacity.available_bytes)
    })
    .await
    .ok()
    .flatten()
}
