//! Persisted acquisition recovery state, clock-aware search budget, and controllable clock
//! (design.md Q160; issues #59 and #60).
//!
//! All state here is persisted through the generated `AppSetting` entity (zero domain SQL, no
//! schema migrations) so failure reasons, bounded retry counts, handled-failure markers, and the
//! hourly search budget all survive restarts cleanly.

use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::sync::Arc;

use anyhow::{Context, Result};
use chrono::{DateTime, Duration, Utc};
use graphql_orm::graphql::filters::StringFilter;
use serde::{Deserialize, Serialize};
use tracing::warn;

use crate::db::Database;
use crate::graphql::entities::{
    AppSetting, AppSettingWhereInput, CreateAppSettingInput, UpdateAppSettingInput,
};

/// App setting persisting per-target failure reasons and bounded retry attempts.
pub const RETRY_STATE_SETTING: &str = "auto_download.retry_state";
/// App setting persisting already-processed failed download keys so restarts never duplicate
/// blocklist/re-hunt triggers for the same dead torrent or Usenet download.
pub const HANDLED_FAILURES_SETTING: &str = "auto_download.handled_failures";
/// App setting persisting recent automatic search timestamps (last 60 minutes) for the hourly
/// search budget.
pub const SEARCH_BUDGET_SETTING: &str = "auto_download.search_budget";

/// Entries older than this are pruned on write so settings never grow unboundedly.
const RETENTION_DAYS: i64 = 30;
/// Maximum stored timestamps in the persisted hourly search budget (matches the settings cap).
const MAX_BUDGET_ENTRIES: usize = 600;
/// Maximum automatic re-process attempts for an unresolved torrent import before stopping.
pub const MAX_IMPORT_RETRIES: u32 = 5;

/// A UTC clock. Production uses [`Clock::system`]; tests inject a controllable clock so air times,
/// grace periods, time zones, backoffs, and search-budget replenishment can be exercised without
/// wall-clock sleeps.
#[derive(Clone)]
pub struct Clock {
    now_fn: Option<Arc<dyn Fn() -> DateTime<Utc> + Send + Sync>>,
}

impl Clock {
    pub fn system() -> Self {
        Self { now_fn: None }
    }

    pub fn from_fn<F>(f: F) -> Self
    where
        F: Fn() -> DateTime<Utc> + Send + Sync + 'static,
    {
        Self {
            now_fn: Some(Arc::new(f)),
        }
    }

    pub fn now(&self) -> DateTime<Utc> {
        match &self.now_fn {
            Some(f) => f(),
            None => Utc::now(),
        }
    }
}

impl Default for Clock {
    fn default() -> Self {
        Self::system()
    }
}

impl fmt::Debug for Clock {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.now_fn {
            Some(_) => f.write_str("Clock::Custom"),
            None => f.write_str("Clock::System"),
        }
    }
}

/// Persisted failure & retry tracking for one wanted target (`episode:<id>`, `movie:<id>`, etc.)
/// or one import retry key (`import:<info_hash>`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct TargetRetryState {
    pub attempts: u32,
    pub last_reason: String,
    pub last_failed_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_release: Option<String>,
    pub exhausted: bool,
}

/// Map of `target_key -> TargetRetryState`, persisted in `app_settings` (`auto_download.retry_state`).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct RetryStateMap {
    entries: BTreeMap<String, TargetRetryState>,
}

impl RetryStateMap {
    pub fn get(&self, key: &str) -> Option<&TargetRetryState> {
        self.entries.get(key)
    }

    pub fn is_exhausted(&self, key: &str, max_retries: u32) -> bool {
        self.entries
            .get(key)
            .is_some_and(|entry| entry.attempts >= max_retries.max(1))
    }

    pub fn remaining_attempts(&self, key: &str, max_retries: u32) -> u32 {
        let cap = max_retries.max(1);
        let used = self.entries.get(key).map_or(0, |entry| entry.attempts);
        cap.saturating_sub(used)
    }

    /// Record one failure attempt for `key` and return the updated persisted state.
    pub fn record_failure(
        &mut self,
        key: &str,
        release: Option<&str>,
        reason: &str,
        max_retries: u32,
        now: DateTime<Utc>,
    ) -> &TargetRetryState {
        let cap = max_retries.max(1);
        let entry = self
            .entries
            .entry(key.to_string())
            .or_insert_with(|| TargetRetryState {
                attempts: 0,
                last_reason: String::new(),
                last_failed_at: now.to_rfc3339(),
                last_release: None,
                exhausted: false,
            });
        entry.attempts = entry.attempts.saturating_add(1);
        entry.last_reason = crate::services::redact::redact_text(reason);
        entry.last_failed_at = now.to_rfc3339();
        if let Some(release) = release {
            entry.last_release = Some(release.to_string());
        }
        entry.exhausted = entry.attempts >= cap;
        entry
    }

    /// Clear retry tracking after a successful grab/import or an explicit manual retry.
    pub fn clear(&mut self, key: &str) -> bool {
        self.entries.remove(key).is_some()
    }

    pub fn prune(&mut self, now: DateTime<Utc>) {
        let cutoff = now - Duration::days(RETENTION_DAYS);
        self.entries.retain(|_, entry| {
            DateTime::parse_from_rfc3339(&entry.last_failed_at)
                .map(|parsed| parsed.with_timezone(&Utc) >= cutoff)
                .unwrap_or(false)
        });
    }

    pub async fn load(db: &Database) -> Self {
        match find_setting(db, RETRY_STATE_SETTING).await {
            Ok(Some(setting)) => serde_json::from_str(&setting.value).unwrap_or_else(|error| {
                warn!(
                    setting = RETRY_STATE_SETTING,
                    error = %error,
                    "Auto-download: retry_state is not valid JSON; starting from an empty map"
                );
                Self::default()
            }),
            Ok(None) => Self::default(),
            Err(error) => {
                warn!(
                    setting = RETRY_STATE_SETTING,
                    error = %error,
                    "Auto-download: could not read retry_state; starting from an empty map"
                );
                Self::default()
            }
        }
    }

    pub async fn save_at(&self, db: &Database, now: DateTime<Utc>) -> Result<()> {
        let mut pruned = self.clone();
        pruned.prune(now);
        let value = serde_json::to_string(&pruned)?;
        upsert_setting(
            db,
            RETRY_STATE_SETTING,
            &value,
            "Auto-download: persisted failure reasons and bounded retry attempts per target",
        )
        .await
    }
}

/// Set of failed download keys (`torrent:<info_hash>`, `usenet:<id>`) that the retry sweep has
/// already processed (blocklisted + recorded attempt + re-hunted if eligible). Persisted across
/// restarts so a failed download can never trigger duplicate retries.
#[derive(Debug, Clone, Default)]
pub struct HandledFailures {
    entries: HashMap<String, String>,
}

impl HandledFailures {
    pub fn contains(&self, key: &str) -> bool {
        self.entries.contains_key(key)
    }

    pub fn mark(&mut self, key: impl Into<String>, now: DateTime<Utc>) {
        self.entries.insert(key.into(), now.to_rfc3339());
    }

    pub async fn load(db: &Database) -> Self {
        let entries = super::auto_download::load_time_map(db, HANDLED_FAILURES_SETTING).await;
        Self { entries }
    }

    pub async fn save_at(&self, db: &Database, now: DateTime<Utc>) -> Result<()> {
        super::auto_download::save_time_map_at(
            db,
            HANDLED_FAILURES_SETTING,
            "Auto-download: failed downloads already processed by the retry sweep",
            &self.entries,
            now,
        )
        .await
    }
}

/// Clock-aware hourly search budget persisted in `app_settings` (`auto_download.search_budget`),
/// so automatic sweeps, air-time passes, and retries share one bounded budget that survives
/// restarts and honours a controllable clock.
#[derive(Debug, Clone, Default)]
pub struct PersistedSearchBudget {
    spent: Vec<DateTime<Utc>>,
    dirty: bool,
}

impl PersistedSearchBudget {
    pub async fn load_at(db: &Database, now: DateTime<Utc>) -> Self {
        let raw = match find_setting(db, SEARCH_BUDGET_SETTING).await {
            Ok(Some(setting)) => {
                serde_json::from_str::<Vec<String>>(&setting.value).unwrap_or_default()
            }
            Ok(None) => Vec::new(),
            Err(error) => {
                warn!(
                    setting = SEARCH_BUDGET_SETTING,
                    error = %error,
                    "Auto-download: could not read search_budget; starting fresh"
                );
                Vec::new()
            }
        };
        let mut spent: Vec<DateTime<Utc>> = raw
            .into_iter()
            .filter_map(|text| DateTime::parse_from_rfc3339(&text).ok())
            .map(|at| at.with_timezone(&Utc))
            .collect();
        let mut budget = Self {
            spent: Vec::new(),
            dirty: false,
        };
        budget.spent.append(&mut spent);
        budget.prune(now);
        budget
    }

    pub fn prune(&mut self, now: DateTime<Utc>) {
        let cutoff = now - Duration::hours(1);
        self.spent.retain(|at| *at > cutoff && *at <= now);
        if self.spent.len() > MAX_BUDGET_ENTRIES {
            let drop_count = self.spent.len() - MAX_BUDGET_ENTRIES;
            self.spent.drain(0..drop_count);
        }
    }

    pub fn remaining(&mut self, per_hour: u32, now: DateTime<Utc>) -> u32 {
        self.prune(now);
        per_hour.saturating_sub(self.spent.len() as u32)
    }

    /// Consume `requests` from the hourly budget if they fit; returns `false` when the budget is
    /// exhausted (without consuming anything).
    pub fn try_take(&mut self, requests: u32, per_hour: u32, now: DateTime<Utc>) -> bool {
        if requests == 0 {
            return true;
        }
        if self.remaining(per_hour, now) < requests {
            return false;
        }
        for _ in 0..requests {
            self.spent.push(now);
        }
        self.dirty = true;
        true
    }

    pub async fn save_if_dirty(&self, db: &Database, now: DateTime<Utc>) -> Result<()> {
        if !self.dirty {
            return Ok(());
        }
        let mut pruned = self.clone();
        pruned.prune(now);
        let serialized: Vec<String> = pruned.spent.iter().map(DateTime::to_rfc3339).collect();
        let value = serde_json::to_string(&serialized)?;
        upsert_setting(
            db,
            SEARCH_BUDGET_SETTING,
            &value,
            "Auto-download: timestamps of automatic indexer searches in the last hour",
        )
        .await
    }
}

/// Stable target key matching [`super::auto_download::WantedCandidate::search_key`].
pub fn target_key_for_linkage(
    episode_id: Option<&str>,
    movie_id: Option<&str>,
    show_id: Option<&str>,
    season: Option<i32>,
    track_id: Option<&str>,
    audiobook_id: Option<&str>,
) -> Option<String> {
    if let Some(id) = episode_id {
        return Some(format!("episode:{id}"));
    }
    if let Some(id) = movie_id {
        return Some(format!("movie:{id}"));
    }
    if let Some(id) = track_id {
        return Some(format!("track:{id}"));
    }
    if let Some(id) = audiobook_id {
        return Some(format!("audiobook:{id}"));
    }
    if let (Some(id), Some(season)) = (show_id, season) {
        return Some(format!("show:{id}:s{season}"));
    }
    show_id.map(|id| format!("show:{id}"))
}

/// Whether a grab error points to a broken/unusable release (as opposed to a transient network,
/// client, or disk-space condition) and should therefore be blocklisted before trying alternatives.
pub fn is_permanent_grab_error(error: &str) -> bool {
    let lower = error.to_ascii_lowercase();
    lower.contains("nzb that was refused")
        || lower.contains("this nzb already failed")
        || lower.contains("not on its own site")
        || lower.contains("has no nzb link")
        || lower.contains("neither a magnet uri nor a download link")
        || lower.contains("invalid torrent")
        || lower.contains("error decoding torrent")
        || lower.contains("decoding torrent")
        || lower.contains("bencode")
        || lower.contains("deserializ")
        || lower.contains("torrentmeta")
        || lower.contains("unexpected eof")
        || lower.contains("corrupt")
        || lower.contains("404")
        || lower.contains("410")
        || lower.contains("not found")
        || lower.contains("status 400")
        || lower.contains("status 404")
        || lower.contains("status 410")
        || lower.contains("failed to parse")
        || lower.contains("missing info")
}

async fn find_setting(db: &Database, key: &str) -> Result<Option<AppSetting>> {
    Ok(AppSetting::query(db.pool())
        .filter(AppSettingWhereInput {
            key: Some(StringFilter {
                eq: Some(key.to_string()),
                ..Default::default()
            }),
            ..Default::default()
        })
        .fetch_all()
        .await
        .with_context(|| format!("failed to query the {key} setting"))?
        .into_iter()
        .next())
}

async fn upsert_setting(db: &Database, key: &str, value: &str, description: &str) -> Result<()> {
    match find_setting(db, key).await? {
        Some(existing) => {
            AppSetting::update_by_id(
                db,
                &existing.id,
                UpdateAppSettingInput {
                    value: Some(value.to_string()),
                    ..Default::default()
                },
            )
            .await
            .with_context(|| format!("failed to update {key}"))?;
        }
        None => {
            AppSetting::insert(
                db,
                CreateAppSettingInput {
                    key: key.to_string(),
                    value: value.to_string(),
                    description: Some(description.to_string()),
                    category: "auto_download".to_string(),
                },
            )
            .await
            .with_context(|| format!("failed to create {key}"))?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use graphql_orm::DbPool;

    async fn database() -> Database {
        let mut db = Database::new(DbPool::connect("sqlite::memory:").await.unwrap());
        crate::services::database::bootstrap_schema(&db)
            .await
            .unwrap();
        db.set_entity_policy(crate::services::graphql::policy::AppEntityPolicy);
        db.set_field_policy(crate::services::graphql::policy::AppFieldPolicy);
        db.set_row_policy(crate::services::graphql::row_policy::OwnershipRowPolicy);
        db
    }

    fn at(text: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(text)
            .unwrap()
            .with_timezone(&Utc)
    }

    #[tokio::test]
    async fn retry_state_persists_failure_reasons_and_bounds_retries_across_reload() {
        let db = database().await;
        let t0 = at("2026-11-08T12:00:00Z");

        let mut map = RetryStateMap::load(&db).await;
        assert!(!map.is_exhausted("episode:ep1", 2));
        let first = map.record_failure(
            "episode:ep1",
            Some("Show.S01E01.Bad1"),
            "archive corrupt: bad CRC",
            2,
            t0,
        );
        assert_eq!(first.attempts, 1);
        assert!(!first.exhausted);
        map.save_at(&db, t0).await.unwrap();

        // Simulate restart: reload from database.
        let mut reloaded = RetryStateMap::load(&db).await;
        let entry = reloaded.get("episode:ep1").expect("persisted failure");
        assert_eq!(entry.attempts, 1);
        assert_eq!(entry.last_reason, "archive corrupt: bad CRC");
        assert_eq!(entry.last_release.as_deref(), Some("Show.S01E01.Bad1"));
        assert!(!reloaded.is_exhausted("episode:ep1", 2));

        let second = reloaded.record_failure(
            "episode:ep1",
            Some("Show.S01E01.Bad2"),
            "missing articles without PAR2",
            2,
            t0 + Duration::minutes(10),
        );
        assert_eq!(second.attempts, 2);
        assert!(second.exhausted);
        reloaded
            .save_at(&db, t0 + Duration::minutes(10))
            .await
            .unwrap();

        // Simulate second restart: bounded exhaustion persists.
        let after_restart = RetryStateMap::load(&db).await;
        assert!(after_restart.is_exhausted("episode:ep1", 2));
        assert_eq!(after_restart.remaining_attempts("episode:ep1", 2), 0);
        assert_eq!(
            after_restart.get("episode:ep1").unwrap().last_reason,
            "missing articles without PAR2"
        );
    }

    #[tokio::test]
    async fn search_budget_persists_across_reload_and_replenishes_as_clock_advances() {
        let db = database().await;
        let t0 = at("2026-11-08T12:00:00Z");

        let mut budget = PersistedSearchBudget::load_at(&db, t0).await;
        assert!(budget.try_take(2, 2, t0));
        assert!(!budget.try_take(1, 2, t0));
        budget.save_if_dirty(&db, t0).await.unwrap();

        // Restart 30 minutes later: still exhausted.
        let mut reloaded = PersistedSearchBudget::load_at(&db, t0 + Duration::minutes(30)).await;
        assert_eq!(reloaded.remaining(2, t0 + Duration::minutes(30)), 0);
        assert!(!reloaded.try_take(1, 2, t0 + Duration::minutes(30)));

        // Advance clock past 1 hour: replenished.
        let later = t0 + Duration::minutes(61);
        assert_eq!(reloaded.remaining(2, later), 2);
        assert!(reloaded.try_take(1, 2, later));
    }

    #[test]
    fn permanent_grab_error_classification_separates_broken_releases_from_transient_faults() {
        assert!(is_permanent_grab_error(
            "Indexer returned an NZB that was refused: invalid XML"
        ));
        assert!(is_permanent_grab_error(
            "this NZB already failed: unrepairable"
        ));
        assert!(is_permanent_grab_error("HTTP status 404 Not Found"));
        assert!(is_permanent_grab_error("error decoding torrent: eof"));
        assert!(is_permanent_grab_error("failed to parse bencode payload"));
        assert!(!is_permanent_grab_error("connection timed out"));
        assert!(!is_permanent_grab_error(
            "Not enough free space on download disk"
        ));
    }
}
