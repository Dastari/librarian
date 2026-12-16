//! Monitoring actions (`jobs::monitoring`, design.md Q175–Q177):
//!
//! - `setShowMonitoring` enrols a show: off, chosen seasons and episodes, future episodes from now,
//!   or everything missing. The only way a show's episodes become wanted in bulk.
//! - `confirmAutomaticDownloadScope` confirms a reviewed `automaticDownloadScope`: it re-checks the
//!   scope, turns off the titles the reviewer left out and, if asked, turns automatic downloads on.

use async_graphql::{Context, InputObject, Object, SimpleObject};

use crate::db::Database;
use crate::jobs::monitoring::{self, ConfirmOutcome, EpisodeSelection};
use crate::services::graphql::auth::AuthExt;
use crate::services::graphql::entities::{AutoDownloadMode, Show};
use crate::services::graphql::queries::monitoring::{
    AutomaticDownloadScope, MonitoredTitleInput, title_refs,
};

/// How to monitor one show.
#[derive(Debug, Clone, InputObject)]
#[graphql(name = "SetShowMonitoringInput")]
#[graphql(rename_fields = "camelCase")]
pub struct SetShowMonitoringInput {
    pub show_id: String,
    /// `NONE` off; `WANTED` only the seasons and episodes chosen; `FUTURE` episodes airing from now
    /// on (plus any chosen); `ALL` everything missing.
    pub mode: AutoDownloadMode,
    /// Whole seasons to download (`WANTED`, or extra for `FUTURE`).
    #[graphql(default)]
    pub seasons: Vec<i32>,
    /// Single episodes to download (`WANTED`, or extra for `FUTURE`).
    #[graphql(default)]
    pub episode_ids: Vec<String>,
}

#[derive(Debug, Clone, SimpleObject)]
#[graphql(name = "SetShowMonitoringPayload")]
#[graphql(rename_fields = "camelCase")]
pub struct SetShowMonitoringPayload {
    pub success: bool,
    pub error: Option<String>,
    pub show: Option<Show>,
    /// Chosen episodes that are out: the next search can look for them.
    pub aired: i32,
    /// Chosen episodes that are not out yet: searched once they air.
    pub upcoming: i32,
}

impl SetShowMonitoringPayload {
    fn failed(error: impl Into<String>) -> Self {
        Self {
            success: false,
            error: Some(error.into()),
            show: None,
            aired: 0,
            upcoming: 0,
        }
    }
}

#[derive(Debug, Clone, InputObject)]
#[graphql(name = "ConfirmAutomaticDownloadScopeInput")]
#[graphql(rename_fields = "camelCase")]
pub struct ConfirmAutomaticDownloadScopeInput {
    /// The `token` of the scope that was reviewed.
    pub token: String,
    /// Titles the reviewer left out; they are turned off.
    #[graphql(default)]
    pub exclude_titles: Vec<MonitoredTitleInput>,
    /// Also turn automatic downloads on.
    #[graphql(default)]
    pub enable: bool,
}

#[derive(Debug, Clone, SimpleObject)]
#[graphql(name = "ConfirmAutomaticDownloadScopePayload")]
#[graphql(rename_fields = "camelCase")]
pub struct ConfirmAutomaticDownloadScopePayload {
    pub success: bool,
    pub error: Option<String>,
    /// True when the scope is no longer the one reviewed. Nothing was changed; review `scope`.
    pub changed: bool,
    /// Titles turned off.
    pub turned_off: i32,
    /// The scope as it is now.
    pub scope: Option<AutomaticDownloadScope>,
}

#[derive(Default)]
pub struct MonitoringMutations;

#[graphql_orm::graphql_orm_root_fields]
#[Object]
impl MonitoringMutations {
    /// Choose what of a show is downloaded automatically. The show's owner or an admin.
    #[graphql(name = "setShowMonitoring")]
    async fn set_show_monitoring(
        &self,
        ctx: &Context<'_>,
        #[graphql(name = "input")] input: SetShowMonitoringInput,
    ) -> async_graphql::Result<SetShowMonitoringPayload> {
        let user = ctx.require_member()?;
        let db = ctx.data::<Database>()?;
        let Some(show) = Show::get(db.pool(), &input.show_id).await? else {
            return Ok(SetShowMonitoringPayload::failed("Show not found"));
        };
        if !user.is_admin() && show.user_id != user.user_id {
            // Same answer as a missing show, so ids of other people's shows are not confirmed.
            return Ok(SetShowMonitoringPayload::failed("Show not found"));
        }
        let selection = EpisodeSelection {
            seasons: input.seasons,
            episode_ids: input.episode_ids,
        };
        match monitoring::enrol_show(db, &show, input.mode, &selection, chrono::Utc::now()).await {
            Ok((show, outcome)) => Ok(SetShowMonitoringPayload {
                success: true,
                error: None,
                show: Some(show),
                aired: outcome.aired as i32,
                upcoming: outcome.upcoming as i32,
            }),
            Err(error) => Ok(SetShowMonitoringPayload::failed(error.to_string())),
        }
    }

    /// Confirm a reviewed automatic-download scope. Admin-only.
    #[graphql(name = "confirmAutomaticDownloadScope")]
    async fn confirm_automatic_download_scope(
        &self,
        ctx: &Context<'_>,
        #[graphql(name = "input")] input: ConfirmAutomaticDownloadScopeInput,
    ) -> async_graphql::Result<ConfirmAutomaticDownloadScopePayload> {
        ctx.require_admin()?;
        let db = ctx.data::<Database>()?;
        let excluded = title_refs(&input.exclude_titles);
        match monitoring::confirm_scope(
            db,
            &excluded,
            &input.token,
            input.enable,
            chrono::Utc::now(),
        )
        .await
        {
            Ok(ConfirmOutcome::Applied {
                turned_off,
                preview,
            }) => Ok(ConfirmAutomaticDownloadScopePayload {
                success: true,
                error: None,
                changed: false,
                turned_off: turned_off as i32,
                scope: Some(preview.into()),
            }),
            Ok(ConfirmOutcome::Changed { preview }) => Ok(ConfirmAutomaticDownloadScopePayload {
                success: false,
                error: Some(
                    "What would be downloaded has changed since you reviewed it. Review it again."
                        .to_string(),
                ),
                changed: true,
                turned_off: 0,
                scope: Some(preview.into()),
            }),
            Err(error) => Ok(ConfirmAutomaticDownloadScopePayload {
                success: false,
                error: Some(error.to_string()),
                changed: false,
                turned_off: 0,
                scope: None,
            }),
        }
    }
}
