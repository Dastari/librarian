//! Space promised to work that is about to write (`docs/design.md` Q157, issue #69).
//!
//! The capacity job (`jobs::storage_capacity`) says how full a volume *is*. That alone lets two
//! jobs that each fit on their own overcommit a volume together: an extraction and a copy into a
//! library can both see 30 GB free and each write 20 GB. Every job that will write a known
//! amount therefore reserves it here first, against the volume it writes to, and keeps the
//! reservation until it finishes (the [`Reservation`] guard releases it when dropped, so a job
//! that fails or panics never leaks it).
//!
//! - **One ledger per process**, keyed by the same volume key the capacity job uses
//!   (`local:<device>` or the share's root), so libraries, the download folder and extraction
//!   staging that share a disk share one budget.
//! - **Admission is atomic.** The check and the reservation happen under one lock, so overlapping
//!   jobs can never both take the last of the room.
//! - **The reserve stays.** Work is admitted only while the volume keeps its reserve (the critical
//!   floor of Settings › General › Storage, or a smaller fixed margin for temporary staging) after
//!   everything already promised.
//! - **Unknown capacity** (a share that does not report its size): one job at a time per volume,
//!   so an unmeasured share is never written by several large jobs at once.
//! - **Lost volumes** (a mount or share that cannot be read): nothing is admitted and nothing is
//!   removed; the work waits and is tried again once the volume answers.
//!
//! A refusal is a [`SpaceShortfall`]: words a person can act on, and whether the work should wait
//! (it fits once other work finishes, or the volume comes back) or needs space freed.

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use crate::services::library_storage::{
    IntoStoragePath, StorageErrorKind, VolumeCapacity, library_storage,
};
use crate::services::storage_capacity::{Level, Thresholds, human_bytes};

/// How long reading a volume may take before it counts as lost.
const READ_TIMEOUT: Duration = Duration::from_secs(20);

/// What kind of work holds a reservation; shown in reasons and on the status page.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum WorkKind {
    Download,
    Extraction,
    Import,
}

impl WorkKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Download => "download",
            Self::Extraction => "extraction",
            Self::Import => "import",
        }
    }
}

/// What is known about a volume's room when work asks for some.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VolumeRoom {
    Known(VolumeCapacity),
    /// The storage cannot report its size (some file servers).
    Unknown,
    /// The volume cannot be read at all: a lost mount or a share that is down.
    Lost,
}

/// Why work cannot start now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpaceShortfall {
    pub reason: String,
    /// `true` when the work should simply wait: it fits once other work finishes or the volume
    /// comes back. `false` when space has to be freed first.
    pub transient: bool,
}

impl std::fmt::Display for SpaceShortfall {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.reason)
    }
}

impl std::error::Error for SpaceShortfall {}

/// What other work has already promised on a volume.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Promised {
    pub bytes: u64,
    pub jobs: usize,
}

/// Whether `need` bytes of `kind` work may start on a volume, keeping `floor` bytes free after
/// everything `promised`. Pure: the ledger calls it under its lock.
pub fn admit(
    room: VolumeRoom,
    promised: Promised,
    need: u64,
    floor: u64,
    kind: WorkKind,
    label: &str,
) -> Result<(), SpaceShortfall> {
    match room {
        VolumeRoom::Lost => Err(SpaceShortfall {
            reason: format!(
                "The {} of {label} is waiting: its storage cannot be read right now (a disconnected share or an unmounted disk). Nothing was removed; it starts again when the storage is back.",
                kind.as_str()
            ),
            transient: true,
        }),
        VolumeRoom::Unknown if promised.jobs > 0 => Err(SpaceShortfall {
            reason: format!(
                "The {} of {label} is waiting: this share does not report its free space, so only one job writes to it at a time. It starts when the current one finishes.",
                kind.as_str()
            ),
            transient: true,
        }),
        VolumeRoom::Unknown => Ok(()),
        VolumeRoom::Known(capacity) => {
            let usable = capacity.available_bytes.saturating_sub(floor);
            let headroom = usable.saturating_sub(promised.bytes);
            if need <= headroom {
                return Ok(());
            }
            if need <= usable {
                return Err(SpaceShortfall {
                    reason: format!(
                        "The {} of {label} is waiting for disk space: it needs {}, and {} of the {} free is already promised to {} other job(s) while {} stays in reserve. It starts when they finish.",
                        kind.as_str(),
                        human_bytes(need),
                        human_bytes(promised.bytes),
                        human_bytes(capacity.available_bytes),
                        promised.jobs,
                        human_bytes(floor)
                    ),
                    transient: true,
                });
            }
            Err(SpaceShortfall {
                reason: format!(
                    "Not enough disk space for the {} of {label}: it needs {}, the volume has {} free and keeps {} in reserve. Free some space or raise the volume's size, then retry.",
                    kind.as_str(),
                    human_bytes(need),
                    human_bytes(capacity.available_bytes),
                    human_bytes(floor)
                ),
                transient: false,
            })
        }
    }
}

/// The reserve kept free on a volume of `total` bytes: its critical floor.
pub fn reserve_floor(thresholds: &Thresholds, total: u64) -> u64 {
    thresholds.floor(Level::Critical, total)
}

#[derive(Debug, Clone)]
struct Entry {
    kind: WorkKind,
    label: String,
    bytes: u64,
}

/// One reservation as listed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReservationInfo {
    pub volume: String,
    pub kind: WorkKind,
    pub label: String,
    pub bytes: u64,
}

/// The process-wide record of promised space.
#[derive(Default)]
pub struct SpaceLedger {
    volumes: Mutex<HashMap<String, BTreeMap<u64, Entry>>>,
    next_id: AtomicU64,
    thresholds: Mutex<Option<Thresholds>>,
}

static LEDGER: LazyLock<Arc<SpaceLedger>> = LazyLock::new(|| Arc::new(SpaceLedger::default()));

impl SpaceLedger {
    pub fn global() -> Arc<Self> {
        LEDGER.clone()
    }

    /// The thresholds the reserve is taken from; the capacity job keeps them current.
    pub fn set_thresholds(&self, thresholds: Thresholds) {
        *self.thresholds.lock().unwrap_or_else(|e| e.into_inner()) = Some(thresholds);
    }

    pub fn thresholds(&self) -> Thresholds {
        self.thresholds
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .unwrap_or_default()
    }

    /// What is promised on `volume` now.
    pub fn promised(&self, volume: &str) -> Promised {
        let volumes = self.volumes.lock().unwrap_or_else(|e| e.into_inner());
        volumes
            .get(volume)
            .map(|entries| Promised {
                bytes: entries.values().map(|entry| entry.bytes).sum(),
                jobs: entries.len(),
            })
            .unwrap_or_default()
    }

    /// Every reservation, for diagnostics.
    pub fn list(&self) -> Vec<ReservationInfo> {
        let volumes = self.volumes.lock().unwrap_or_else(|e| e.into_inner());
        let mut out: Vec<ReservationInfo> = volumes
            .iter()
            .flat_map(|(volume, entries)| {
                entries.values().map(move |entry| ReservationInfo {
                    volume: volume.clone(),
                    kind: entry.kind,
                    label: entry.label.clone(),
                    bytes: entry.bytes,
                })
            })
            .collect();
        out.sort_by(|a, b| a.volume.cmp(&b.volume).then(a.label.cmp(&b.label)));
        out
    }

    /// Check and reserve in one step. `floor` is what stays free; see [`admit`].
    pub fn try_reserve(
        self: &Arc<Self>,
        volume: &str,
        room: VolumeRoom,
        floor: u64,
        need: u64,
        kind: WorkKind,
        label: &str,
    ) -> Result<Reservation, SpaceShortfall> {
        let mut volumes = self.volumes.lock().unwrap_or_else(|e| e.into_inner());
        let entries = volumes.entry(volume.to_string()).or_default();
        let promised = Promised {
            bytes: entries.values().map(|entry| entry.bytes).sum(),
            jobs: entries.len(),
        };
        if let Err(shortfall) = admit(room, promised, need, floor, kind, label) {
            if entries.is_empty() {
                volumes.remove(volume);
            }
            return Err(shortfall);
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        entries.insert(
            id,
            Entry {
                kind,
                label: label.to_string(),
                bytes: need,
            },
        );
        Ok(Reservation {
            ledger: Some(self.clone()),
            volume: volume.to_string(),
            id,
            bytes: need,
        })
    }

    fn release(&self, volume: &str, id: u64) {
        let mut volumes = self.volumes.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entries) = volumes.get_mut(volume) {
            entries.remove(&id);
            if entries.is_empty() {
                volumes.remove(volume);
            }
        }
    }

    fn shrink(&self, volume: &str, id: u64, bytes: u64) {
        let mut volumes = self.volumes.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = volumes.get_mut(volume).and_then(|e| e.get_mut(&id)) {
            entry.bytes = entry.bytes.min(bytes);
        }
    }
}

/// Space promised to one job; released when dropped.
#[must_use = "space is released as soon as the reservation is dropped"]
pub struct Reservation {
    ledger: Option<Arc<SpaceLedger>>,
    volume: String,
    id: u64,
    bytes: u64,
}

impl std::fmt::Debug for Reservation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Reservation")
            .field("volume", &self.volume)
            .field("bytes", &self.bytes)
            .finish()
    }
}

impl Reservation {
    /// A reservation that holds nothing: for work that writes no new bytes (a hard link).
    pub fn none() -> Self {
        Self {
            ledger: None,
            volume: String::new(),
            id: 0,
            bytes: 0,
        }
    }

    pub fn volume(&self) -> &str {
        &self.volume
    }

    pub fn bytes(&self) -> u64 {
        self.bytes
    }

    /// Lower what is still promised, as the job writes and the volume's own free space starts to
    /// show it (`remaining` is what is still to be written).
    pub fn remaining(&mut self, remaining: u64) {
        if let Some(ledger) = &self.ledger {
            ledger.shrink(&self.volume, self.id, remaining);
            self.bytes = self.bytes.min(remaining);
        }
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        if let Some(ledger) = self.ledger.take() {
            ledger.release(&self.volume, self.id);
        }
    }
}

/// The volume key and room of `path`, read through the storage layer with a timeout. A path on
/// a volume that cannot be read is `Lost`, one whose storage cannot report its size `Unknown`.
pub async fn volume_room(path: impl IntoStoragePath) -> (String, VolumeRoom) {
    let path = path.into_storage_path();
    let storage = library_storage();
    let key = match tokio::time::timeout(READ_TIMEOUT, storage.volume_key(&path)).await {
        Ok(Ok(key)) => key,
        Ok(Err(error)) if error.kind() == StorageErrorKind::Unsupported => {
            return (format!("path:{path}"), VolumeRoom::Unknown);
        }
        _ => return (format!("path:{path}"), VolumeRoom::Lost),
    };
    let room = match tokio::time::timeout(READ_TIMEOUT, storage.capacity(&path)).await {
        Ok(Ok(capacity)) => VolumeRoom::Known(capacity),
        Ok(Err(error)) if error.kind() == StorageErrorKind::Unsupported => VolumeRoom::Unknown,
        _ => VolumeRoom::Lost,
    };
    (key, room)
}

/// Reserve `need` bytes for `kind` work writing under `path`, keeping the volume's critical floor
/// (from the current storage settings) free.
pub async fn reserve_for(
    path: impl IntoStoragePath,
    need: u64,
    kind: WorkKind,
    label: &str,
) -> Result<Reservation, SpaceShortfall> {
    let ledger = SpaceLedger::global();
    let (volume, room) = volume_room(path).await;
    let floor = match room {
        VolumeRoom::Known(capacity) => reserve_floor(&ledger.thresholds(), capacity.total_bytes),
        _ => 0,
    };
    ledger.try_reserve(&volume, room, floor, need, kind, label)
}

#[cfg(test)]
mod tests {
    use super::*;

    const GB: u64 = 1_000_000_000;

    fn known(available: u64, total: u64) -> VolumeRoom {
        VolumeRoom::Known(VolumeCapacity::new(total, available, available))
    }

    fn ledger() -> Arc<SpaceLedger> {
        Arc::new(SpaceLedger::default())
    }

    #[test]
    fn work_that_fits_after_the_reserve_is_admitted() {
        let l = ledger();
        let r = l
            .try_reserve(
                "v",
                known(100 * GB, 1000 * GB),
                50 * GB,
                40 * GB,
                WorkKind::Import,
                "a",
            )
            .unwrap();
        assert_eq!(r.bytes(), 40 * GB);
        assert_eq!(
            l.promised("v"),
            Promised {
                bytes: 40 * GB,
                jobs: 1
            }
        );
    }

    #[test]
    fn overlapping_jobs_cannot_both_take_the_last_of_the_room() {
        let l = ledger();
        let room = known(80 * GB, 1000 * GB);
        let first = l
            .try_reserve("v", room, 20 * GB, 40 * GB, WorkKind::Extraction, "first")
            .unwrap();
        // 80 free - 20 reserve - 40 promised = 20 left; 30 does not fit now but would alone.
        let waiting = l
            .try_reserve("v", room, 20 * GB, 30 * GB, WorkKind::Import, "second")
            .unwrap_err();
        assert!(waiting.transient, "{waiting}");
        assert!(
            waiting.reason.contains("waiting for disk space"),
            "{waiting}"
        );
        assert!(waiting.reason.contains("1 other job"), "{waiting}");
        // Once the first finishes, the second fits.
        drop(first);
        assert_eq!(l.promised("v"), Promised::default());
        let _second = l
            .try_reserve("v", room, 20 * GB, 30 * GB, WorkKind::Import, "second")
            .unwrap();
    }

    #[test]
    fn work_larger_than_the_volume_can_hold_needs_space_freed() {
        let l = ledger();
        let refused = l
            .try_reserve(
                "v",
                known(30 * GB, 1000 * GB),
                20 * GB,
                15 * GB,
                WorkKind::Download,
                "x",
            )
            .unwrap_err();
        assert!(!refused.transient);
        assert!(
            refused
                .reason
                .starts_with("Not enough disk space for the download of x"),
            "{refused}"
        );
        assert!(refused.reason.contains("15 GB"), "{refused}");
        assert!(refused.reason.contains("30 GB free"), "{refused}");
        assert!(refused.reason.contains("20 GB in reserve"), "{refused}");
        assert_eq!(
            l.promised("v"),
            Promised::default(),
            "a refusal holds nothing"
        );
    }

    #[test]
    fn volumes_have_separate_budgets() {
        let l = ledger();
        let room = known(60 * GB, 1000 * GB);
        let _a = l
            .try_reserve("a", room, 10 * GB, 50 * GB, WorkKind::Import, "a")
            .unwrap();
        let _b = l
            .try_reserve("b", room, 10 * GB, 50 * GB, WorkKind::Import, "b")
            .unwrap();
        assert_eq!(l.list().len(), 2);
    }

    #[test]
    fn an_unmeasured_share_takes_one_job_at_a_time() {
        let l = ledger();
        let first = l
            .try_reserve(
                "smb://nas/media",
                VolumeRoom::Unknown,
                0,
                500 * GB,
                WorkKind::Import,
                "a",
            )
            .unwrap();
        let second = l
            .try_reserve(
                "smb://nas/media",
                VolumeRoom::Unknown,
                0,
                GB,
                WorkKind::Import,
                "b",
            )
            .unwrap_err();
        assert!(second.transient);
        assert!(
            second.reason.contains("does not report its free space"),
            "{second}"
        );
        drop(first);
        let _ = l
            .try_reserve(
                "smb://nas/media",
                VolumeRoom::Unknown,
                0,
                GB,
                WorkKind::Import,
                "b",
            )
            .unwrap();
    }

    #[test]
    fn a_lost_volume_admits_nothing_and_says_nothing_was_removed() {
        let l = ledger();
        let lost = l
            .try_reserve("local:7", VolumeRoom::Lost, 0, 1, WorkKind::Extraction, "x")
            .unwrap_err();
        assert!(lost.transient);
        assert!(lost.reason.contains("Nothing was removed"), "{lost}");
    }

    #[test]
    fn a_reservation_shrinks_as_bytes_land_and_never_grows() {
        let l = ledger();
        let mut r = l
            .try_reserve(
                "v",
                known(100 * GB, 1000 * GB),
                0,
                40 * GB,
                WorkKind::Import,
                "a",
            )
            .unwrap();
        r.remaining(10 * GB);
        assert_eq!(l.promised("v").bytes, 10 * GB);
        r.remaining(30 * GB);
        assert_eq!(l.promised("v").bytes, 10 * GB);
        drop(r);
        assert!(l.list().is_empty());
        let none = Reservation::none();
        assert_eq!(none.bytes(), 0);
    }

    #[test]
    fn the_reserve_is_the_critical_floor() {
        let t = Thresholds::default();
        assert_eq!(reserve_floor(&t, 1000 * GB), 50 * GB);
        assert_eq!(reserve_floor(&t, 100 * GB), 20 * GB);
    }

    #[test]
    fn concurrent_reservations_never_overcommit() {
        let l = ledger();
        let room = known(100 * GB, 10_000 * GB);
        let admitted = std::sync::Mutex::new(Vec::new());
        std::thread::scope(|scope| {
            for i in 0..16 {
                let l = l.clone();
                let admitted = &admitted;
                scope.spawn(move || {
                    if let Ok(r) =
                        l.try_reserve("v", room, 0, 10 * GB, WorkKind::Download, &format!("{i}"))
                    {
                        admitted.lock().unwrap().push(r);
                    }
                });
            }
        });
        assert_eq!(admitted.lock().unwrap().len(), 10);
        assert_eq!(l.promised("v").bytes, 100 * GB);
    }
}
