//! Which catalogued files are gone, asked of the storage as few times as possible (issue #70).
//!
//! A record the walk did not find is only removed when the storage says its file is not there.
//! Asking once per record is one network round trip each on a share, and after a reorganize or a
//! deleted season there can be thousands. Records are grouped by folder: a folder with several
//! unfound records is listed once, a lone one is statted, a folder that is itself gone answers
//! for all of its records, and a few folders are asked at a time. The first "unreachable" answer
//! stops all further asking: every record not yet checked is kept, as it always was when a share
//! is down.

use super::*;
use crate::services::library_storage::StorageResult;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};

/// Folders asked about at once, per library. Each library's reconciliation has its own bound,
/// so a slow share for one library never holds back another's.
pub(super) const PRESENCE_CONCURRENCY: usize = 4;

/// A folder holding at least this many unfound records is listed instead of statted per record.
pub(super) const LIST_DIR_THRESHOLD: usize = 2;

/// Where presence answers come from: the library's storage, or a test double.
#[async_trait]
pub(super) trait PresenceSource: Send + Sync {
    /// `Ok(false)` only when the storage says the path is not there.
    async fn exists(&self, path: &str) -> StorageResult<bool>;
    /// The names in a folder.
    async fn list_names(&self, dir: &str) -> StorageResult<Vec<String>>;
}

/// Presence as the library storage answers it.
pub(super) struct LibraryPresence;

#[async_trait]
impl PresenceSource for LibraryPresence {
    async fn exists(&self, path: &str) -> StorageResult<bool> {
        library_storage().exists(path).await
    }

    async fn list_names(&self, dir: &str) -> StorageResult<Vec<String>> {
        Ok(library_storage()
            .list_dir(dir)
            .await?
            .into_iter()
            .map(|entry| entry.name)
            .collect())
    }
}

/// The answer for one folder's unfound records.
#[derive(Debug, Default)]
pub(super) struct PresenceOutcome {
    pub missing: Vec<ExistingMediaFileRow>,
    pub kept_unchecked: usize,
    /// Records this outcome settled, missing or not.
    pub checked: usize,
    pub reads: usize,
}

fn split_parent(path: &str) -> Option<(&str, &str)> {
    let (parent, name) = path.rsplit_once('/')?;
    (!parent.is_empty() && !name.is_empty()).then_some((parent, name))
}

/// Group unfound records by folder, in a stable order.
pub(super) fn group_by_folder(
    rows: Vec<ExistingMediaFileRow>,
) -> Vec<(Option<String>, Vec<ExistingMediaFileRow>)> {
    let mut groups: BTreeMap<Option<String>, Vec<ExistingMediaFileRow>> = BTreeMap::new();
    let mut loose = Vec::new();
    for row in rows {
        match split_parent(&row.path) {
            Some((parent, _)) => groups
                .entry(Some(parent.to_string()))
                .or_default()
                .push(row),
            None => loose.push(row),
        }
    }
    let mut out: Vec<_> = groups.into_iter().collect();
    // A path with no folder part is asked about on its own.
    out.extend(loose.into_iter().map(|row| (None, vec![row])));
    out
}

async fn check_one(
    source: &dyn PresenceSource,
    row: ExistingMediaFileRow,
    out: &mut PresenceOutcome,
    unreachable: &AtomicBool,
) {
    if unreachable.load(Ordering::Relaxed) {
        out.kept_unchecked += 1;
        out.checked += 1;
        return;
    }
    out.reads += 1;
    out.checked += 1;
    match source.exists(&row.path).await {
        Ok(false) => out.missing.push(row),
        Ok(true) => {}
        Err(error) => {
            if error.is_unavailable() {
                unreachable.store(true, Ordering::Relaxed);
            }
            out.kept_unchecked += 1;
        }
    }
}

async fn check_folder(
    source: &dyn PresenceSource,
    folder: Option<String>,
    rows: Vec<ExistingMediaFileRow>,
    unreachable: &AtomicBool,
) -> PresenceOutcome {
    let mut out = PresenceOutcome::default();
    if unreachable.load(Ordering::Relaxed) {
        out.kept_unchecked = rows.len();
        out.checked = rows.len();
        return out;
    }
    let Some(folder) = folder.filter(|_| rows.len() >= LIST_DIR_THRESHOLD) else {
        for row in rows {
            check_one(source, row, &mut out, unreachable).await;
        }
        return out;
    };
    out.reads += 1;
    match source.list_names(&folder).await {
        Ok(names) => {
            let names: HashSet<String> = names.into_iter().collect();
            out.checked = rows.len();
            out.missing = rows
                .into_iter()
                .filter(|row| {
                    split_parent(&row.path).is_some_and(|(_, name)| !names.contains(name))
                })
                .collect();
        }
        // The folder itself is gone, and with it every file in it.
        Err(error) if error.is_not_found() => {
            out.checked = rows.len();
            out.missing = rows;
        }
        Err(error) if error.is_unavailable() => {
            unreachable.store(true, Ordering::Relaxed);
            out.checked = rows.len();
            out.kept_unchecked = rows.len();
        }
        // A folder that cannot be listed (permissions, a backend without listings) may still
        // answer for its files one by one.
        Err(_) => {
            for row in rows {
                check_one(source, row, &mut out, unreachable).await;
            }
        }
    }
    out
}

/// Ask about every unfound record, `concurrency` folders at a time, yielding one outcome per
/// folder as it is answered so the caller can report progress and stop when cancelled.
pub(super) fn presence_checks<'a>(
    source: &'a dyn PresenceSource,
    rows: Vec<ExistingMediaFileRow>,
    concurrency: usize,
) -> impl futures::Stream<Item = PresenceOutcome> + 'a {
    let unreachable = Arc::new(AtomicBool::new(false));
    stream::iter(group_by_folder(rows))
        .map(move |(folder, rows)| {
            let unreachable = unreachable.clone();
            async move { check_folder(source, folder, rows, &unreachable).await }
        })
        .buffer_unordered(concurrency.max(1))
}

impl LibraryScanService {
    /// Remove the records of files that are gone: any record the walk did not find whose file the
    /// storage says is not there. That covers a record the walk can never find again, one in the
    /// library's own trash or one outside the library's folder (left behind by a move), as well
    /// as a file deleted from inside the library. A record whose file cannot be checked stays, so
    /// a share or mount that is down never costs a record. Nothing on disk is touched, and each
    /// removal is the entity delete, so links to tracks and other items cascade as they always do.
    ///
    /// Cancelling stops before the next removal: what was removed was confirmed gone, and a
    /// later scan checks the rest again.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn reconcile_missing_media_files(
        &self,
        auth_user: &AuthUser,
        library: &LibraryRow,
        discovered_paths: &HashSet<String>,
        rows: &[ExistingMediaFileRow],
        scan_run_id: &str,
        progress: &mut ScanProgress,
        cancel: &CancellationToken,
    ) -> Result<MissingRecordSummary> {
        let unfound: Vec<ExistingMediaFileRow> = rows
            .iter()
            .filter(|row| !discovered_paths.contains(&row.path))
            .cloned()
            .collect();
        self.persist_scan_progress(
            scan_run_id,
            progress.enter("RECONCILIATION", Some(unfound.len())),
        )
        .await;
        let checked_at = Instant::now();
        let unfound_count = unfound.len();
        let mut summary = MissingRecordSummary::default();
        let mut missing = Vec::new();
        let mut reads = 0usize;
        {
            let source = LibraryPresence;
            let checks = presence_checks(&source, unfound, PRESENCE_CONCURRENCY);
            futures::pin_mut!(checks);
            loop {
                let outcome = tokio::select! {
                    _ = cancel.cancelled() => anyhow::bail!("SCAN_CANCELLED"),
                    outcome = checks.next() => outcome,
                };
                let Some(outcome) = outcome else { break };
                summary.kept_unchecked += outcome.kept_unchecked;
                reads += outcome.reads;
                progress.add_reads(outcome.reads);
                missing.extend(outcome.missing);
                let input = progress.advance(outcome.checked);
                self.maybe_persist_scan_progress(scan_run_id, input).await;
            }
        }
        debug!(
            library_id = %library.id,
            unfound = unfound_count,
            missing = missing.len(),
            kept_unchecked = summary.kept_unchecked,
            storage_reads = reads,
            elapsed_ms = checked_at.elapsed().as_millis() as u64,
            "Checked unfound records of '{}' against its storage",
            library.name
        );

        let root = PathBuf::from(&library.path).into_storage_path();
        for row in missing {
            if cancel.is_cancelled() {
                anyhow::bail!("SCAN_CANCELLED");
            }
            let place = RecordPlace::of(&row.path, &root);
            let deleted = self
                .execute_mutation(
                    auth_user,
                    r#"mutation DeleteMissingMediaFile($id: String!) {
                        DeleteMediaFile: deleteMediaFile(id: $id) { Success: success Error: error }
                    }"#,
                    serde_json::json!({ "id": row.id }),
                )
                .await
                .ok()
                .and_then(|data| data.get("DeleteMediaFile")?.get("Success")?.as_bool())
                .unwrap_or(false);
            let input = progress.touch();
            self.maybe_persist_scan_progress(scan_run_id, input).await;
            if !deleted {
                summary.delete_failed += 1;
                warn!(
                    library_id = %library.id,
                    media_file_id = %row.id,
                    path = %row.path,
                    "Could not remove the record of '{}' (its file is gone)",
                    row.path
                );
                continue;
            }
            match place {
                RecordPlace::Library => summary.removed_in_library += 1,
                RecordPlace::Trash => summary.removed_in_trash += 1,
                RecordPlace::OutsideRoot => summary.removed_outside_root += 1,
            }
        }

        Ok(summary)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::library_storage::StorageError;
    use std::sync::Mutex as StdMutex;
    use std::sync::atomic::AtomicUsize;

    /// A share in memory: folders and their names, with a delay per call and calls counted.
    struct SlowShare {
        folders: HashMap<String, Vec<String>>,
        delay: Duration,
        down: bool,
        lists: AtomicUsize,
        stats: AtomicUsize,
        in_flight: AtomicUsize,
        most_in_flight: AtomicUsize,
        order: StdMutex<Vec<String>>,
    }

    impl SlowShare {
        fn new(folders: &[(&str, &[&str])], delay: Duration) -> Self {
            Self {
                folders: folders
                    .iter()
                    .map(|(dir, names)| {
                        (
                            dir.to_string(),
                            names.iter().map(|n| n.to_string()).collect(),
                        )
                    })
                    .collect(),
                delay,
                down: false,
                lists: AtomicUsize::new(0),
                stats: AtomicUsize::new(0),
                in_flight: AtomicUsize::new(0),
                most_in_flight: AtomicUsize::new(0),
                order: StdMutex::new(Vec::new()),
            }
        }

        async fn call(&self, what: &str) -> StorageResult<()> {
            let now = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
            self.most_in_flight.fetch_max(now, Ordering::SeqCst);
            tokio::time::sleep(self.delay).await;
            self.in_flight.fetch_sub(1, Ordering::SeqCst);
            self.order.lock().unwrap().push(what.to_string());
            if self.down {
                return Err(StorageError::new(
                    StorageErrorKind::Unavailable,
                    "share is down",
                ));
            }
            Ok(())
        }
    }

    #[async_trait]
    impl PresenceSource for SlowShare {
        async fn exists(&self, path: &str) -> StorageResult<bool> {
            self.stats.fetch_add(1, Ordering::SeqCst);
            self.call(path).await?;
            let Some((dir, name)) = split_parent(path) else {
                return Ok(false);
            };
            Ok(self
                .folders
                .get(dir)
                .is_some_and(|names| names.iter().any(|n| n == name)))
        }

        async fn list_names(&self, dir: &str) -> StorageResult<Vec<String>> {
            self.lists.fetch_add(1, Ordering::SeqCst);
            self.call(dir).await?;
            self.folders
                .get(dir)
                .cloned()
                .ok_or_else(|| StorageError::new(StorageErrorKind::NotFound, "no such folder"))
        }
    }

    fn row(path: &str) -> ExistingMediaFileRow {
        ExistingMediaFileRow {
            id: path.to_string(),
            path: path.to_string(),
        }
    }

    async fn drain(
        source: &dyn PresenceSource,
        rows: Vec<ExistingMediaFileRow>,
        concurrency: usize,
    ) -> (Vec<String>, usize, usize) {
        let checks = presence_checks(source, rows, concurrency);
        futures::pin_mut!(checks);
        let (mut missing, mut kept, mut checked) = (Vec::new(), 0, 0);
        while let Some(outcome) = checks.next().await {
            missing.extend(outcome.missing.into_iter().map(|row| row.path));
            kept += outcome.kept_unchecked;
            checked += outcome.checked;
        }
        missing.sort();
        (missing, kept, checked)
    }

    /// A large synthetic share: 200 season folders of 12 episodes. Half the episodes of every
    /// season are gone and 20 seasons were deleted outright.
    #[tokio::test]
    async fn a_large_share_is_reconciled_with_one_read_per_folder() {
        let mut folders: Vec<(String, Vec<String>)> = Vec::new();
        let mut rows = Vec::new();
        let mut expected_missing = Vec::new();
        for show in 0..200 {
            let dir = format!("smb://nas/media/Show {show}/Season 01");
            let mut present = Vec::new();
            for episode in 0..12 {
                let name = format!("S01E{episode:02}.mkv");
                let path = format!("{dir}/{name}");
                rows.push(row(&path));
                if show < 20 || episode % 2 == 0 {
                    expected_missing.push(path);
                } else {
                    present.push(name);
                }
            }
            if show >= 20 {
                folders.push((dir, present));
            }
        }
        let borrowed: Vec<(&str, Vec<&str>)> = folders
            .iter()
            .map(|(dir, names)| (dir.as_str(), names.iter().map(String::as_str).collect()))
            .collect();
        let borrowed: Vec<(&str, &[&str])> = borrowed
            .iter()
            .map(|(dir, names)| (*dir, names.as_slice()))
            .collect();
        let share = SlowShare::new(&borrowed, Duration::from_millis(2));

        let (missing, kept, checked) = drain(&share, rows, PRESENCE_CONCURRENCY).await;

        expected_missing.sort();
        assert_eq!(missing, expected_missing);
        assert_eq!(kept, 0);
        assert_eq!(checked, 2400);
        assert_eq!(
            share.lists.load(Ordering::SeqCst),
            200,
            "one listing per folder"
        );
        assert_eq!(share.stats.load(Ordering::SeqCst), 0, "no per-file stats");
        assert!(share.most_in_flight.load(Ordering::SeqCst) <= PRESENCE_CONCURRENCY);
    }

    #[tokio::test]
    async fn a_lone_unfound_record_is_statted_and_a_down_share_keeps_everything_after_one_answer() {
        let share = SlowShare::new(
            &[("/lib/a", &["keep.mkv"][..]), ("/lib/b", &[][..])],
            Duration::from_millis(1),
        );
        let (missing, kept, _) = drain(
            &share,
            vec![row("/lib/a/keep.mkv"), row("/lib/b/gone.mkv")],
            1,
        )
        .await;
        assert_eq!(missing, vec!["/lib/b/gone.mkv".to_string()]);
        assert_eq!(kept, 0);
        assert_eq!(share.stats.load(Ordering::SeqCst), 2);
        assert_eq!(share.lists.load(Ordering::SeqCst), 0);

        let mut down = SlowShare::new(&[], Duration::from_millis(1));
        down.down = true;
        let rows: Vec<_> = (0..50)
            .map(|folder| row(&format!("smb://nas/media/F{folder}/x.mkv")))
            .collect();
        let (missing, kept, checked) = drain(&down, rows, 1).await;
        assert!(
            missing.is_empty(),
            "an unreachable share never costs a record"
        );
        assert_eq!(kept, 50);
        assert_eq!(checked, 50);
        assert_eq!(
            down.stats.load(Ordering::SeqCst),
            1,
            "the first unreachable answer stops further asking"
        );
    }

    #[tokio::test]
    async fn repeated_reconciliation_is_stable() {
        let share = SlowShare::new(&[("/lib/a", &["1.mkv", "3.mkv"][..])], Duration::ZERO);
        let rows = vec![
            row("/lib/a/1.mkv"),
            row("/lib/a/2.mkv"),
            row("/lib/a/3.mkv"),
        ];
        let first = drain(&share, rows.clone(), 2).await;
        let second = drain(&share, rows, 2).await;
        assert_eq!(first, second);
        assert_eq!(first.0, vec!["/lib/a/2.mkv".to_string()]);
        assert_eq!(
            share.lists.load(Ordering::SeqCst),
            2,
            "one listing per pass"
        );
    }

    /// Two libraries on independent, slow shares reconcile at the same time: neither waits for
    /// the other to finish before it makes progress.
    #[tokio::test]
    async fn independent_libraries_progress_side_by_side() {
        let folders_a: Vec<(String, Vec<String>)> = (0..8)
            .map(|i| (format!("smb://a/m/F{i}"), vec![]))
            .collect();
        let folders_b: Vec<(String, Vec<String>)> = (0..8)
            .map(|i| (format!("smb://b/m/F{i}"), vec![]))
            .collect();
        let make = |folders: &Vec<(String, Vec<String>)>| {
            let borrowed: Vec<(&str, &[&str])> = folders
                .iter()
                .map(|(dir, _)| (dir.as_str(), &[][..]))
                .collect();
            SlowShare::new(&borrowed, Duration::from_millis(20))
        };
        let a = make(&folders_a);
        let b = make(&folders_b);
        let rows = |folders: &Vec<(String, Vec<String>)>| -> Vec<ExistingMediaFileRow> {
            folders
                .iter()
                .flat_map(|(dir, _)| [row(&format!("{dir}/1.mkv")), row(&format!("{dir}/2.mkv"))])
                .collect()
        };
        let timeline = Arc::new(StdMutex::new(Vec::<char>::new()));
        let run = |source: &'static SlowShare,
                   rows,
                   tag: char,
                   timeline: Arc<StdMutex<Vec<char>>>| async move {
            let checks = presence_checks(source, rows, 2);
            futures::pin_mut!(checks);
            while let Some(_outcome) = checks.next().await {
                timeline.lock().unwrap().push(tag);
            }
        };
        let a: &'static SlowShare = Box::leak(Box::new(a));
        let b: &'static SlowShare = Box::leak(Box::new(b));
        tokio::join!(
            run(a, rows(&folders_a), 'a', timeline.clone()),
            run(b, rows(&folders_b), 'b', timeline.clone())
        );
        let timeline = timeline.lock().unwrap().clone();
        assert_eq!(timeline.len(), 16);
        let first_b = timeline.iter().position(|tag| *tag == 'b').unwrap();
        let last_a = timeline.iter().rposition(|tag| *tag == 'a').unwrap();
        assert!(
            first_b < last_a,
            "library b progressed before library a finished: {timeline:?}"
        );
    }
}
