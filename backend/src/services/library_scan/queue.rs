//! One waiting job per library. A watch event may arrive after a running walk
//! passed its path, so retain a single follow-up, without blocking other roots.
use super::*;
use std::collections::VecDeque;

#[derive(Default)]
pub(super) struct ScanQueue {
    pending: VecDeque<ScanJob>,
    active: HashMap<String, (String, bool)>,
}

impl ScanQueue {
    fn coalesce(&mut self, id: &str, scope: &ScanScope) -> Option<String> {
        if scope.is_full()
            && let Some((run, true)) = self.active.get(id)
        {
            return Some(run.clone());
        }
        let job = self.pending.iter_mut().find(|job| job.library_id == id)?;
        match (&mut job.scope, scope) {
            (_, ScanScope::Full) => job.scope = ScanScope::Full,
            (ScanScope::Changes(paths), ScanScope::Changes(more)) => {
                paths.extend(more.iter().cloned());
                *paths = watch::covering_paths(std::mem::take(paths));
            }
            _ => {}
        }
        Some(job.scan_run_id.clone())
    }

    /// A running scan is about to be recorded as over, with tidying up still to do. Whoever asks
    /// from now on wants another one, which waits for this one to be released.
    pub(super) fn finishing(&mut self, library_id: &str) {
        if let Some((_, joinable)) = self.active.get_mut(library_id) {
            *joinable = false;
        }
    }

    /// Forget every running scan, for a worker that starts with none.
    pub(super) fn release_all(&mut self) {
        self.active.clear();
    }

    fn claim(&mut self) -> Option<ScanJob> {
        let index = self
            .pending
            .iter()
            .position(|job| !self.active.contains_key(&job.library_id))?;
        let job = self.pending.remove(index)?;
        self.active.insert(
            job.library_id.clone(),
            (job.scan_run_id.clone(), job.scope.is_full()),
        );
        Some(job)
    }
}

impl LibraryScanService {
    pub async fn queue_scan(&self, library_id: &str) -> Result<QueueScanResult> {
        self.queue_scan_with(library_id, ScanScope::Full).await
    }

    pub(super) async fn queue_scan_with(
        &self,
        library_id: &str,
        scope: ScanScope,
    ) -> Result<QueueScanResult> {
        // Serialize admission through durable creation. A duplicate never creates
        // a scan row, even when the scheduler and a manual scan arrive together.
        let _admission = self.scan_admission.lock().await;
        if let Some(id) = self.scan_queue.lock().await.coalesce(library_id, &scope) {
            return Ok(QueueScanResult {
                queued: false,
                scan_run_id: Some(id),
            });
        }
        let library = self.get_library(library_id).await?;
        if let Err(error) = self.compact_scan_history(library_id).await {
            warn!(library_id, error = %error, "Failed to compact old library scan history");
        }
        let run = self.create_scan_run(&library, &scope).await?;
        let mut queue = self.scan_queue.lock().await;
        queue.pending.push_back(ScanJob {
            library_id: library_id.to_owned(),
            scan_run_id: run.id.clone(),
            scope,
        });
        info!(library_id, scan_run_id = %run.id, scan_queue_depth = queue.pending.len(), "Queued library scan");
        self.scan_ready.notify_one();
        Ok(QueueScanResult {
            queued: true,
            scan_run_id: Some(run.id),
        })
    }

    pub(super) async fn next_scan(&self, cancel: &CancellationToken) -> Option<ScanJob> {
        loop {
            let ready = self.scan_ready.notified();
            if cancel.is_cancelled() {
                return None;
            }
            if let Some(job) = self.scan_queue.lock().await.claim() {
                // Wake another worker even when several notifications coalesced.
                self.scan_ready.notify_one();
                return Some(job);
            }
            tokio::select! {
                _ = cancel.cancelled() => return None,
                _ = ready => {}
            }
        }
    }

    pub(super) async fn release_scan(&self, library_id: &str) {
        self.scan_queue.lock().await.active.remove(library_id);
        self.scan_ready.notify_one();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn a_request_after_a_scan_is_over_waits_for_a_new_one() {
        let mut q = ScanQueue::default();
        let job = |run: &str| ScanJob {
            library_id: "tv".into(),
            scan_run_id: run.into(),
            scope: ScanScope::Full,
        };
        q.pending.push_back(job("first"));
        q.claim().unwrap();
        assert_eq!(
            q.coalesce("tv", &ScanScope::Full).as_deref(),
            Some("first"),
            "a scan still under way answers a second request"
        );
        q.finishing("tv");
        assert_eq!(q.coalesce("tv", &ScanScope::Full), None);
        q.pending.push_back(job("second"));
        assert!(q.claim().is_none(), "never two scans of one library");
        q.active.remove("tv");
        assert_eq!(q.claim().unwrap().scan_run_id, "second");
    }

    #[test]
    fn a_full_request_upgrades_pending_changes_during_a_partial_walk() {
        let mut q = ScanQueue::default();
        for id in ["first", "second"] {
            q.pending.push_back(ScanJob {
                library_id: "tv".into(),
                scan_run_id: id.into(),
                scope: ScanScope::Changes(vec!["/a".into()]),
            });
        }
        q.claim().unwrap();
        assert_eq!(
            q.coalesce("tv", &ScanScope::Full).as_deref(),
            Some("second")
        );
        q.active.remove("tv");
        assert!(q.claim().unwrap().scope.is_full());
    }

    #[test]
    fn independent_libraries_can_run_together_and_watch_changes_survive() {
        let mut q = ScanQueue::default();
        let job = |id: &str, scope| ScanJob {
            library_id: id.into(),
            scan_run_id: id.into(),
            scope,
        };
        q.pending.push_back(job("tv", ScanScope::Full));
        assert!(q.coalesce("tv", &ScanScope::Full).is_some());
        assert_eq!(q.claim().unwrap().library_id, "tv");
        assert!(q.coalesce("tv", &ScanScope::Full).is_some());
        let changes = ScanScope::Changes(vec!["/a/one".into()]);
        assert!(q.coalesce("tv", &changes).is_none());
        q.pending.push_back(job("tv", changes));
        q.coalesce("tv", &ScanScope::Changes(vec!["/a".into(), "/b".into()]));
        q.pending.push_back(job("movies", ScanScope::Full));
        assert_eq!(q.claim().unwrap().library_id, "movies");
        assert!(q.claim().is_none());
        q.active.remove("tv");
        assert_eq!(
            q.claim().unwrap().scope,
            ScanScope::Changes(vec!["/a".into(), "/b".into()])
        );
    }
}
