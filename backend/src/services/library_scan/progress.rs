//! What a running scan is doing and what each stage cost (issue #70).
//!
//! A scan of a large library on a network share can sit in one stage for a long time. The run
//! row says which stage, how far through it (`stage_processed` of `stage_total`), when anything
//! last happened (`last_activity_at`) and, as the run goes, the wall time and storage reads of
//! every stage so far (`stage_timings`). Writes are throttled so a fast local walk does not turn
//! into one database write per file, and a failed progress write never fails the scan.
//!
//! The same module recovers runs a stopped server left behind: their row says RUNNING or QUEUED
//! forever otherwise, and any watch changes they carried would be lost. Such a library gets one
//! whole-library catch-up scan, which finds every change a lost run would have.

use super::*;
use crate::services::graphql::entities::LibraryScanRunWhereInput;
use serde::Serialize;
use std::collections::BTreeMap;

/// The least time between two progress writes of one run.
pub(super) const PROGRESS_FLUSH_INTERVAL: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub(super) struct StageCost {
    pub ms: u64,
    /// Items the stage handled (files walked, records checked, candidates hashed).
    #[serde(skip_serializing_if = "is_zero")]
    pub items: u64,
    /// Storage operations the stage made: folder listings, stats and file opens.
    #[serde(skip_serializing_if = "is_zero")]
    pub reads: u64,
}

fn is_zero(value: &u64) -> bool {
    *value == 0
}

/// One run's stage, its position in it, and what earlier stages cost.
#[derive(Debug)]
pub(super) struct ScanProgress {
    stage: String,
    stage_started: Instant,
    processed: u64,
    total: Option<u64>,
    reads: u64,
    last_flush: Option<Instant>,
    costs: BTreeMap<String, StageCost>,
}

impl ScanProgress {
    pub(super) fn new(stage: &str) -> Self {
        Self {
            stage: stage.to_string(),
            stage_started: Instant::now(),
            processed: 0,
            total: None,
            reads: 0,
            last_flush: None,
            costs: BTreeMap::new(),
        }
    }

    #[cfg(test)]
    fn processed(&self) -> u64 {
        self.processed
    }

    /// Close the current stage's cost and start `stage`. The returned input always carries the
    /// new stage, a reset position and the costs so far, so it is written straight away.
    pub(super) fn enter(&mut self, stage: &str, total: Option<usize>) -> UpdateLibraryScanRunInput {
        self.close_stage();
        self.stage = stage.to_string();
        self.stage_started = Instant::now();
        self.processed = 0;
        self.reads = 0;
        self.total = total.map(|total| total as u64);
        self.flush_input(Instant::now())
    }

    /// `items` more of the current stage are done. Returns what to write when the last write is
    /// old enough; `None` keeps the database quiet.
    pub(super) fn advance(&mut self, items: usize) -> Option<UpdateLibraryScanRunInput> {
        self.processed = self.processed.saturating_add(items as u64);
        self.due(Instant::now())
    }

    /// Storage reads made by the current stage.
    pub(super) fn add_reads(&mut self, reads: usize) {
        self.reads = self.reads.saturating_add(reads as u64);
    }

    /// Something happened without finishing an item (a delete, a slow listing answered).
    pub(super) fn touch(&mut self) -> Option<UpdateLibraryScanRunInput> {
        self.due(Instant::now())
    }

    fn due(&mut self, now: Instant) -> Option<UpdateLibraryScanRunInput> {
        let due = self
            .last_flush
            .is_none_or(|last| now.saturating_duration_since(last) >= PROGRESS_FLUSH_INTERVAL);
        due.then(|| self.flush_input(now))
    }

    fn flush_input(&mut self, now: Instant) -> UpdateLibraryScanRunInput {
        self.last_flush = Some(now);
        UpdateLibraryScanRunInput {
            current_stage: Some(self.stage.clone()),
            stage_processed: Some(Some(clamp_i32(self.processed))),
            stage_total: Some(self.total.map(clamp_i32)),
            last_activity_at: Some(Some(Utc::now().to_rfc3339())),
            stage_timings: Some(Some(self.timings_json())),
            ..Default::default()
        }
    }

    fn close_stage(&mut self) {
        let cost = self.costs.entry(self.stage.clone()).or_default();
        cost.ms = cost
            .ms
            .saturating_add(self.stage_started.elapsed().as_millis() as u64);
        cost.items = cost.items.saturating_add(self.processed);
        cost.reads = cost.reads.saturating_add(self.reads);
        self.reads = 0;
        self.processed = 0;
        self.stage_started = Instant::now();
    }

    /// The costs of finished stages and of the current one so far.
    pub(super) fn costs(&self) -> BTreeMap<String, StageCost> {
        let mut costs = self.costs.clone();
        let current = costs.entry(self.stage.clone()).or_default();
        current.ms = current
            .ms
            .saturating_add(self.stage_started.elapsed().as_millis() as u64);
        current.items = current.items.saturating_add(self.processed);
        current.reads = current.reads.saturating_add(self.reads);
        costs
    }

    /// [`costs`](Self::costs) as stored on the run.
    pub(super) fn timings_json(&self) -> String {
        serde_json::to_string(&self.costs()).unwrap_or_else(|_| "{}".to_string())
    }
}

fn clamp_i32(value: u64) -> i32 {
    i32::try_from(value).unwrap_or(i32::MAX)
}

/// Statuses a run only has while a server is working on it.
const LIVE_RUN_STATUSES: [&str; 2] = ["RUNNING", "QUEUED"];

impl LibraryScanService {
    /// Write a progress update. Progress is advisory: a failed write is logged and the scan goes on.
    pub(super) async fn persist_scan_progress(
        &self,
        scan_run_id: &str,
        input: UpdateLibraryScanRunInput,
    ) {
        if let Err(error) = self.update_scan_run(scan_run_id, input).await {
            debug!(scan_run_id, error = %error, "Could not record scan progress");
        }
    }

    /// Write `input` when present: the throttled result of [`ScanProgress::advance`].
    pub(super) async fn maybe_persist_scan_progress(
        &self,
        scan_run_id: &str,
        input: Option<UpdateLibraryScanRunInput>,
    ) {
        if let Some(input) = input {
            self.persist_scan_progress(scan_run_id, input).await;
        }
    }

    /// Close the runs a stopped server left RUNNING or QUEUED, and return the libraries that need
    /// a catch-up scan: those, and libraries whose latest scan was cancelled by a shutdown. A run
    /// carrying watched changes kept them only in memory, so one whole-library scan stands in for
    /// all of them. Called once at startup, before any scan can be queued.
    pub(super) async fn recover_interrupted_scan_runs(&self) -> Result<Vec<String>> {
        let database = self.database().await?;
        let pool = database.pool().pool();
        let live = LibraryScanRun::query(pool)
            .filter(LibraryScanRunWhereInput {
                status: Some(StringFilter {
                    in_list: Some(LIVE_RUN_STATUSES.iter().map(|s| s.to_string()).collect()),
                    ..Default::default()
                }),
                ..Default::default()
            })
            .fetch_all()
            .await
            .context("Failed to read interrupted scan runs")?;
        let mut libraries: Vec<String> = Vec::new();
        let now = Utc::now().to_rfc3339();
        for run in live {
            let input = UpdateLibraryScanRunInput {
                status: Some("CANCELLED".to_string()),
                finished_at: Some(Some(now.clone())),
                last_activity_at: Some(Some(now.clone())),
                error_code: Some(Some("SCAN_INTERRUPTED".to_string())),
                summary: Some(Some(format!(
                    "The server stopped during {}; a catch-up scan was queued.",
                    run.current_stage.to_lowercase().replace('_', " ")
                ))),
                ..Default::default()
            };
            match self.update_scan_run(&run.id, input).await {
                Ok(_) => {
                    info!(
                        library_id = %run.library_id,
                        scan_run_id = %run.id,
                        status = %run.status,
                        stage = %run.current_stage,
                        "Closed a scan run interrupted by a server stop"
                    );
                    if !libraries.contains(&run.library_id) {
                        libraries.push(run.library_id);
                    }
                }
                Err(error) => warn!(
                    scan_run_id = %run.id,
                    error = %error,
                    "Could not close an interrupted scan run"
                ),
            }
        }
        // A graceful shutdown cancels the running scan and closes its row; the changes it
        // carried are gone all the same, so its library catches up too.
        let cancelled = LibraryScanRun::query(pool)
            .filter(LibraryScanRunWhereInput {
                error_code: Some(StringFilter {
                    eq: Some("SCAN_CANCELLED".to_string()),
                    ..Default::default()
                }),
                ..Default::default()
            })
            .fetch_all()
            .await
            .context("Failed to read cancelled scan runs")?;
        for run in cancelled {
            if libraries.contains(&run.library_id) {
                continue;
            }
            let latest = LibraryScanRun::query(pool)
                .filter(LibraryScanRunWhereInput {
                    library_id: Some(StringFilter {
                        eq: Some(run.library_id.clone()),
                        ..Default::default()
                    }),
                    ..Default::default()
                })
                .fetch_all()
                .await
                .context("Failed to read a library's scan runs")?
                .into_iter()
                .max_by(|a, b| a.created_at.cmp(&b.created_at));
            if latest.is_some_and(|latest| latest.id == run.id) {
                libraries.push(run.library_id);
            }
        }
        Ok(libraries)
    }

    /// Queue the catch-up scans [`recover_interrupted_scan_runs`] asked for.
    pub(super) async fn queue_catch_up_scans(&self, library_ids: Vec<String>) {
        for library_id in library_ids {
            match self.queue_scan(&library_id).await {
                Ok(result) => info!(
                    library_id = %library_id,
                    queued = result.queued,
                    scan_run_id = ?result.scan_run_id,
                    "Queued a catch-up scan for a library whose last scan was interrupted"
                ),
                Err(error) => warn!(
                    library_id = %library_id,
                    error = %error,
                    "Could not queue a catch-up scan after an interrupted scan"
                ),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entering_a_stage_writes_at_once_and_resets_the_position() {
        let mut progress = ScanProgress::new("QUEUE");
        let input = progress.enter("DISCOVERY", None);
        assert_eq!(input.current_stage.as_deref(), Some("DISCOVERY"));
        assert_eq!(input.stage_processed, Some(Some(0)));
        assert_eq!(input.stage_total, Some(None));
        assert!(matches!(input.last_activity_at, Some(Some(_))));

        // The first advance after the enter is inside the throttle window.
        assert!(progress.advance(5).is_none());
        assert_eq!(progress.processed(), 5);

        let input = progress.enter("RECONCILIATION", Some(40));
        assert_eq!(input.stage_processed, Some(Some(0)));
        assert_eq!(input.stage_total, Some(Some(40)));
        let timings: serde_json::Value =
            serde_json::from_str(input.stage_timings.unwrap().as_deref().unwrap()).unwrap();
        assert_eq!(timings["DISCOVERY"]["items"], 5);
        assert!(timings.get("RECONCILIATION").is_some());
    }

    #[test]
    fn advances_are_throttled_to_one_write_per_interval() {
        let mut progress = ScanProgress::new("DISCOVERY");
        let start = Instant::now();
        assert!(
            progress.due(start).is_some(),
            "the first write is never held"
        );
        for _ in 0..1000 {
            progress.processed += 1;
            assert!(progress.due(start + Duration::from_millis(500)).is_none());
        }
        let flushed = progress
            .due(start + PROGRESS_FLUSH_INTERVAL)
            .expect("written once the interval has passed");
        assert_eq!(flushed.stage_processed, Some(Some(1000)));
    }

    #[test]
    fn stage_costs_accumulate_reads_and_items_per_stage() {
        let mut progress = ScanProgress::new("DISCOVERY");
        progress.add_reads(3);
        progress.advance(10);
        progress.enter("DUPLICATE_REVIEW", Some(4));
        progress.add_reads(4);
        progress.advance(4);
        progress.enter("RECONCILIATION", Some(2));
        progress.add_reads(1);
        let costs = progress.costs();
        assert_eq!(costs["DISCOVERY"].reads, 3);
        assert_eq!(costs["DISCOVERY"].items, 10);
        assert_eq!(costs["DUPLICATE_REVIEW"].reads, 4);
        assert_eq!(costs["DUPLICATE_REVIEW"].items, 4);
        let json: serde_json::Value = serde_json::from_str(&progress.timings_json()).unwrap();
        assert_eq!(json["RECONCILIATION"]["reads"], 1);
        assert!(json["DISCOVERY"].get("ms").is_some());
    }
}
