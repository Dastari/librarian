//! Manual "search now" entrypoints for the auto-download hunt
//! (`jobs::auto_download`/`jobs::download_monitor`):
//!
//! - `triggerAutoDownload(libraryId)` runs a whole-library pass.
//! - `searchMissing(input)` runs the hunt for one show/season/movie/album/
//!   audiobook right now, ignoring both the enabled gate and the per-target
//!   search backoff.
//!
//! This always runs one auto-download pass immediately, regardless of whether
//! the background timer loop is enabled. It is the safe way for an admin to
//! exercise candidate discovery + grab on a server where the automatic loop
//! is left at its default-disabled setting (see
//! `docs/tier1-features-plan.md` §1 and `jobs::download_monitor`'s module docs
//! for the safety rationale).

use async_graphql::{Context, InputObject, Object, SimpleObject};

use crate::db::Database;
use crate::jobs::auto_download::{AutoDownloadRunSummary, HuntScope, count_upcoming};
use crate::jobs::auto_settings::AutoDownloadSettings;
use crate::services::ServicesManager;
use crate::services::acquisition_readiness::{
    AcquisitionOutcome, ReadinessArea, ReadinessCheck, ReadinessScope, classify_outcome, gather,
};
use crate::services::graphql::auth::AuthExt;

#[derive(Debug, Clone, SimpleObject)]
#[graphql(name = "TriggerAutoDownloadResult")]
#[graphql(rename_fields = "camelCase")]
pub struct TriggerAutoDownloadResult {
    pub success: bool,
    pub candidates_considered: i32,
    pub searched: i32,
    pub grabbed: i32,
    pub errors: Vec<String>,
    pub error: Option<String>,
}

/// Scope for `searchMissing`. At least one field must be set; a `season`
/// without a `showId` is ignored.
#[derive(Debug, Clone, InputObject)]
#[graphql(name = "SearchMissingInput")]
#[graphql(rename_fields = "camelCase")]
pub struct SearchMissingInput {
    pub library_id: Option<String>,
    pub show_id: Option<String>,
    pub season: Option<i32>,
    pub movie_id: Option<String>,
    pub album_id: Option<String>,
    pub audiobook_id: Option<String>,
}

#[derive(Debug, Clone, SimpleObject)]
#[graphql(name = "SearchMissingPayload")]
#[graphql(rename_fields = "camelCase")]
pub struct SearchMissingPayload {
    /// The search ran. False when it was blocked (`outcome` BLOCKED) or every grab failed.
    pub success: bool,
    pub error: Option<String>,
    /// Releases grabbed (queued with the download client) by this search.
    pub queued: i32,
    /// Targets actually searched for.
    pub searched: i32,
    /// What the search truly did (design.md Q171).
    pub outcome: AcquisitionOutcome,
    /// The scheduler will search what is left again. False while automatic downloads are off,
    /// when nothing is left, and when something must be fixed first.
    pub retry_scheduled: bool,
    /// Why, in one line for people: the first blocker or the first reason nothing was taken.
    pub detail: Option<String>,
    /// What must be fixed before anything can download, with where to fix it.
    pub blockers: Vec<ReadinessCheck>,
    /// Wanted items in scope that are not out yet.
    pub upcoming: i32,
}

impl SearchMissingPayload {
    fn invalid(error: String) -> Self {
        Self {
            success: false,
            error: Some(error),
            queued: 0,
            searched: 0,
            outcome: AcquisitionOutcome::Failed,
            retry_scheduled: false,
            detail: None,
            blockers: Vec::new(),
            upcoming: 0,
        }
    }

    /// Nothing was searched: something has to be fixed first.
    pub fn blocked(blockers: Vec<ReadinessCheck>) -> Self {
        let detail = blockers.first().map(|check| match &check.detail {
            Some(detail) => format!("{}. {detail}", check.title),
            None => check.title.clone(),
        });
        Self {
            success: false,
            error: detail.clone(),
            queued: 0,
            searched: 0,
            outcome: AcquisitionOutcome::Blocked,
            retry_scheduled: false,
            detail,
            blockers,
            upcoming: 0,
        }
    }

    /// From a search that ran.
    pub fn from_summary(
        summary: &AutoDownloadRunSummary,
        upcoming: usize,
        scheduler_enabled: bool,
        feeds_watched: bool,
    ) -> Self {
        let (outcome, retry_scheduled) =
            classify_outcome(false, summary, upcoming, scheduler_enabled, feeds_watched);
        let detail = summary
            .blocked
            .clone()
            .or_else(|| summary.reasons.first().cloned())
            .or_else(|| summary.errors.first().cloned());
        let failed = matches!(
            outcome,
            AcquisitionOutcome::Failed | AcquisitionOutcome::Blocked
        );
        Self {
            success: !failed,
            error: if failed { detail.clone() } else { None },
            queued: summary.grabbed as i32,
            searched: summary.searched as i32,
            outcome,
            retry_scheduled,
            detail,
            blockers: Vec::new(),
            upcoming: i32::try_from(upcoming).unwrap_or(i32::MAX),
        }
    }
}

#[derive(Default)]
pub struct AutoDownloadMutations;

#[graphql_orm::graphql_orm_root_fields]
#[Object]
impl AutoDownloadMutations {
    /// Run one auto-download pass (candidate discovery + search + grab) right
    /// now, optionally scoped to a single library. Admin-only.
    #[graphql(name = "triggerAutoDownload")]
    async fn trigger_auto_download(
        &self,
        ctx: &Context<'_>,
        #[graphql(name = "libraryId")] library_id: Option<String>,
    ) -> async_graphql::Result<TriggerAutoDownloadResult> {
        ctx.require_admin()?;
        let manager = ctx.data_unchecked::<std::sync::Arc<ServicesManager>>();
        let service = manager
            .get_auto_download()
            .await
            .ok_or_else(|| async_graphql::Error::new("Auto-download service not available"))?;

        match service.trigger_now(library_id).await {
            Ok(summary) => Ok(TriggerAutoDownloadResult {
                success: true,
                candidates_considered: summary.candidates_considered as i32,
                searched: summary.searched as i32,
                grabbed: summary.grabbed as i32,
                errors: summary.errors,
                error: None,
            }),
            Err(e) => Ok(TriggerAutoDownloadResult {
                success: false,
                candidates_considered: 0,
                searched: 0,
                grabbed: 0,
                errors: vec![],
                error: Some(e.to_string()),
            }),
        }
    }

    /// Hunt for the missing children of one target right now. Unlike
    /// `triggerAutoDownload` this ignores the per-target search backoff, so an
    /// admin pressing "search" always gets a real search. Admin-only.
    #[graphql(name = "searchMissing")]
    async fn search_missing(
        &self,
        ctx: &Context<'_>,
        #[graphql(name = "input")] input: SearchMissingInput,
    ) -> async_graphql::Result<SearchMissingPayload> {
        ctx.require_admin()?;

        let readiness_scope = ReadinessScope {
            kind: None,
            library_id: input.library_id.clone(),
            show_id: input.show_id.clone(),
            movie_id: input.movie_id.clone(),
            album_id: input.album_id.clone(),
            audiobook_id: input.audiobook_id.clone(),
        };
        let scope = HuntScope {
            library_id: input.library_id,
            show_id: input.show_id,
            season: input.season,
            movie_id: input.movie_id,
            album_id: input.album_id,
            audiobook_id: input.audiobook_id,
            ignore_backoff: true,
            ..Default::default()
        };
        if !scope.has_target() {
            return Ok(SearchMissingPayload::invalid(
                "At least one of libraryId, showId, movieId, albumId or audiobookId is required"
                    .to_string(),
            ));
        }

        let manager = ctx.data_unchecked::<std::sync::Arc<ServicesManager>>();
        let db = ctx.data_unchecked::<Database>();
        let service = manager
            .get_auto_download()
            .await
            .ok_or_else(|| async_graphql::Error::new("Auto-download service not available"))?;

        // Accept the request only if a release that is found could be downloaded: a repaired
        // download folder is probed again first, then everything it depends on is checked.
        if let Some(torrent) = manager.get_torrent().await {
            let _ = torrent.recheck_download_dir().await;
        }
        let readiness = gather(manager, db, &readiness_scope)
            .await
            .map_err(|error| async_graphql::Error::new(error.to_string()))?;
        let blockers: Vec<ReadinessCheck> = readiness
            .blockers()
            .into_iter()
            .filter(|check| check.area != ReadinessArea::Scheduler)
            .collect();
        if !blockers.is_empty() {
            return Ok(SearchMissingPayload::blocked(blockers));
        }

        match service.search_missing(scope.clone()).await {
            Ok(summary) => {
                let settings = AutoDownloadSettings::load(db).await;
                let upcoming = count_upcoming(db, &scope, &settings, service.clock().now())
                    .await
                    .unwrap_or(0);
                Ok(SearchMissingPayload::from_summary(
                    &summary,
                    upcoming,
                    readiness.scheduler_enabled,
                    readiness.watched_feeds > 0,
                ))
            }
            Err(e) => Ok(SearchMissingPayload::invalid(e.to_string())),
        }
    }
}
