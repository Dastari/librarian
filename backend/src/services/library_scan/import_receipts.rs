//! Import receipts are checked after admission under the same lock as placement (design Q32a).
use super::*;
use crate::graphql::entities::{
    PendingFileMatch, PendingFileMatchWhereInput, TorrentFile, TorrentFileWhereInput,
};
use crate::jobs::auto_recovery::RetryStateMap;

fn eq(value: &str) -> StringFilter {
    StringFilter {
        eq: Some(value.to_owned()),
        ..Default::default()
    }
}

impl LibraryScanService {
    async fn linked_episode_file(
        &self,
        owner: &str,
        episode_id: &str,
        size: i64,
    ) -> Result<Option<MediaFile>> {
        let db = self.database().await?;
        let pool = db.pool().pool();
        let Some(episode) = Episode::get(pool, &episode_id.to_owned()).await? else {
            return Ok(None);
        };
        let Some(file_id) = episode.media_file_id else {
            return Ok(None);
        };
        let Some(file) = MediaFile::get(pool, &file_id).await? else {
            return Ok(None);
        };
        let Some(library_id) = &file.library_id else {
            return Ok(None);
        };
        if file.episode_id.as_deref() != Some(episode_id)
            || file.size != size
            || size <= 0
            || self.get_library(library_id).await?.user_id != owner
        {
            return Ok(None);
        }
        if !library_storage()
            .stat(file.path.as_str())
            .await
            .is_ok_and(|m| m.is_file() && m.size == size as u64)
        {
            return Ok(None);
        }
        Ok(Some(file))
    }

    pub(super) async fn completed_episode_copy(
        &self,
        owner: &str,
        hash: &str,
        source: &SourceFileImport,
        target: &LinkedImportTarget,
    ) -> Result<Option<String>> {
        let db = self.database().await?;
        let rows = PendingFileMatch::query(db.pool().pool())
            .filter(PendingFileMatchWhereInput {
                user_id: Some(eq(owner)),
                source_type: Some(eq("torrent")),
                source_id: Some(eq(hash)),
                source_path: Some(eq(&source.source_path)),
                episode_id: Some(eq(&target.target_id)),
                ..Default::default()
            })
            .limit(2)
            .fetch_all()
            .await?;
        let [row] = rows.as_slice() else {
            return Ok(None);
        };
        if row.copied_at.is_none()
            || row.source_file_index != source.file_index
            || row.file_size != source.file_size
        {
            return Ok(None);
        }
        Ok(self
            .linked_episode_file(owner, &target.target_id, row.file_size)
            .await?
            .filter(|f| f.library_id.as_ref() == Some(&target.library_id))
            .map(|f| f.id))
    }

    // Operator-selected legacy repairs only. Never scan arbitrary shares on normal startup.
    pub(super) async fn verify_episode_imports(&self, hashes: &str) {
        for hash in hashes
            .split(',')
            .map(str::trim)
            .filter(|s| s.len() == 40 && s.bytes().all(|b| b.is_ascii_hexdigit()))
        {
            if let Err(error) = self.verify_episode_import(hash).await {
                warn!(info_hash=hash,%error,"Episode import verification could not reconcile torrent");
            }
        }
    }

    async fn verify_episode_import(&self, hash: &str) -> Result<()> {
        let lock = self
            .torrent_import_locks
            .lock()
            .await
            .entry(hash.to_owned())
            .or_default()
            .clone();
        let _guard = lock.lock().await;
        let db = self.database().await?;
        let actor = AuthUser::system_admin();
        let import = Self::authorize_torrent_import(db.pool(), &actor, hash, None).await?;
        let pool = db.pool().pool();
        let rows = PendingFileMatch::query(pool)
            .filter(PendingFileMatchWhereInput {
                user_id: Some(eq(&import.owner_id)),
                source_type: Some(eq("torrent")),
                source_id: Some(eq(hash)),
                ..Default::default()
            })
            .limit(2)
            .fetch_all()
            .await?;
        let [row] = rows.as_slice() else {
            anyhow::bail!("Expected one import receipt, found {}", rows.len())
        };
        let episode = row.episode_id.as_deref().context("Missing episode link")?;
        anyhow::ensure!(
            import
                .link
                .episode_id
                .as_deref()
                .is_none_or(|id| id == episode),
            "Different grab target"
        );
        anyhow::ensure!(
            row.copied_at.is_some()
                || row.copy_error.as_deref()
                    == Some("Target path already exists; skipped to avoid overwrite"),
            "Unrelated import failure"
        );
        let files = TorrentFile::query(pool)
            .filter(TorrentFileWhereInput {
                torrent_id: Some(eq(&import.id)),
                ..Default::default()
            })
            .fetch_all()
            .await?;
        let mut videos = files
            .iter()
            .filter(|f| !f.is_excluded && Self::is_video_import_path(&f.file_path));
        let source = videos.next().context("No torrent video")?;
        anyhow::ensure!(
            videos.next().is_none()
                && source.file_path == row.source_path
                && Some(source.file_index) == row.source_file_index
                && source.file_size == row.file_size,
            "Torrent file identity mismatch"
        );
        let file = self
            .linked_episode_file(&import.owner_id, episode, row.file_size)
            .await?
            .context("Linked episode copy unavailable or size mismatch")?;
        anyhow::ensure!(
            file.analyzed_at.is_some()
                && import
                    .link
                    .library_id
                    .as_ref()
                    .is_none_or(|id| Some(id) == file.library_id.as_ref()),
            "Unexpected library or incomplete analysis"
        );
        let number = Episode::get(pool, &episode.to_owned())
            .await?
            .context("Missing episode")?;
        info!(
            season = number.season,
            episode = number.episode,
            bytes = row.file_size,
            "Verifying episode import SHA-256"
        );
        let (local, placed) = tokio::try_join!(
            Self::fresh_full_digest(&source.file_path),
            Self::fresh_full_digest(&file.path)
        )?;
        anyhow::ensure!(local == placed, "Episode contents differ");
        let current = self
            .verify_current_copy(&import.owner_id, episode, &file)
            .await?;
        anyhow::ensure!(current, "Episode changed during verification");
        if row.copied_at.is_none() {
            self.execute_mutation(
                &actor,
                r#"mutation RepairEpisodeReceipt($id: String!, $input: UpdatePendingFileMatchInput!) {
                    updatePendingFileMatch(id: $id, input: $input) { success error }
                }"#,
                serde_json::json!({
                    "id": row.id,
                    "input": {
                        "copiedAt": Utc::now().to_rfc3339(),
                        "copyError": null,
                        "unmatchedReason": null,
                        "verificationReason": null,
                        "verificationStatus": "matched"
                    }
                }),
            ).await?;
        }
        self.update_torrent_post_process_status(&import, "completed", None, 1, 0)
            .await?;
        let mut retries = RetryStateMap::load(db.pool()).await;
        if retries.clear(&format!("import:{hash}")) {
            retries.save_at(db.pool(), Utc::now()).await?;
        }
        let after = PendingFileMatch::get(pool, &row.id)
            .await?
            .context("Receipt missing")?;
        let torrent = crate::graphql::entities::Torrent::get(pool, &import.id)
            .await?
            .context("Torrent missing")?;
        anyhow::ensure!(
            after.copied_at.is_some()
                && after.copy_error.is_none()
                && torrent.post_process_status.as_deref() == Some("completed")
                && torrent.post_process_error.is_none(),
            "Import verification readback failed"
        );
        let status = crate::graphql::entities::common::calculate_content_status(
            db.pool(),
            crate::graphql::entities::common::ContentType::Episode,
            episode,
            &import.owner_id,
            Some(&file.id),
            number.wanted,
            None,
        )
        .await?;
        info!(
            season = number.season,
            episode = number.episode,
            ?status,
            "Episode import SHA-256 matched and receipt verified"
        );
        Ok(())
    }

    async fn verify_current_copy(
        &self,
        owner: &str,
        episode: &str,
        file: &MediaFile,
    ) -> Result<bool> {
        Ok(self
            .linked_episode_file(owner, episode, file.size)
            .await?
            .is_some_and(|f| f.id == file.id && f.path == file.path))
    }
}
