//! News server checks (design.md Q172).
//!
//! `testUsenetServer` checks one news server on its own: connect (TLS when set), sign in, and
//! make one request. It is separate from `testSource`, which checks an indexer, so a broken
//! indexer and a broken news server are never confused. The outcome is recorded on the row
//! (`lastError`, `errorCount`, `lastSuccessAt`) for readiness to report; the password is never
//! returned or logged.

use std::sync::Arc;
use std::time::{Duration, Instant};

use async_graphql::{Context, Object, Result, SimpleObject};

use crate::db::Database;
use crate::graphql::entities::{
    UpdateUsenetDownloadInput, UpdateUsenetServerInput, UsenetDownload, UsenetServer,
};
use crate::services::ServicesManager;
use crate::services::graphql::auth::AuthExt;
use crate::services::usenet::{nntp, worker};

#[derive(SimpleObject, Clone, Debug)]
#[graphql(name = "UsenetServerTestResult", rename_fields = "camelCase")]
pub struct UsenetServerTestResult {
    pub success: bool,
    pub error: Option<String>,
    pub elapsed_ms: i64,
}

#[derive(SimpleObject, Clone, Debug)]
#[graphql(name = "CancelUsenetDownloadResult", rename_fields = "camelCase")]
pub struct CancelUsenetDownloadResult {
    pub success: bool,
    pub error: Option<String>,
    pub blocklisted: bool,
}

#[derive(Default)]
pub struct UsenetMutations;

#[graphql_orm::graphql_orm_root_fields]
#[Object]
impl UsenetMutations {
    /// Cancel an active or queued Usenet download, stopping its worker without importing, cleaning
    /// its staging folder, and optionally blocklisting the release so it is not picked again.
    #[graphql(name = "cancelUsenetDownload")]
    async fn cancel_usenet_download(
        &self,
        ctx: &Context<'_>,
        #[graphql(name = "id")] id: String,
        #[graphql(name = "blocklist")] blocklist: Option<bool>,
    ) -> Result<CancelUsenetDownloadResult> {
        let auth = ctx.require_member()?;
        let db = ctx.data::<Database>()?;
        let Some(row) = UsenetDownload::get(db.pool(), &id).await? else {
            return Ok(CancelUsenetDownloadResult {
                success: false,
                error: Some("Usenet download not found".to_string()),
                blocklisted: false,
            });
        };
        if !auth.is_admin() && row.user_id != auth.user_id {
            return Ok(CancelUsenetDownloadResult {
                success: false,
                error: Some("Usenet download not found".to_string()),
                blocklisted: false,
            });
        }
        if row.state == worker::STATE_COMPLETED {
            return Ok(CancelUsenetDownloadResult {
                success: false,
                error: Some("Completed Usenet download cannot be cancelled".to_string()),
                blocklisted: false,
            });
        }
        // Signal any running worker pass first so in-flight fetches stop immediately.
        worker::cancel_active_job(&row.id);
        UsenetDownload::update_by_id(
            db,
            &row.id,
            UpdateUsenetDownloadInput {
                state: Some(worker::STATE_CANCELLED.to_string()),
                download_speed: Some(Some(0)),
                eta_seconds: Some(None),
                error_message: Some(Some("Cancelled by user".to_string())),
                ..Default::default()
            },
        )
        .await?;

        let blocklist_requested = blocklist.unwrap_or(false);
        let mut blocklisted = false;
        if blocklist_requested && row.source_guid.is_some() {
            worker::blocklist_failed_release(db, &row, "cancelled by user").await;
            blocklisted = true;
        }

        // Wait for any active worker step on this row to unwind before removing its job folder.
        let lock = worker::job_lock(&row.id);
        let _guard = lock.lock().await;
        if let Ok(dir) = worker::job_dir(row.download_path.as_deref()) {
            let _ = tokio::fs::remove_dir_all(&dir).await;
        }

        tracing::info!(
            download_id = %row.id,
            name = %row.nzb_name,
            blocklisted,
            "Usenet download '{}' cancelled by user",
            row.nzb_name
        );

        Ok(CancelUsenetDownloadResult {
            success: true,
            error: None,
            blocklisted,
        })
    }

    /// Connect to one news server, sign in and make one request. Administrators only.
    #[graphql(name = "testUsenetServer")]
    async fn test_usenet_server(
        &self,
        ctx: &Context<'_>,
        #[graphql(name = "id")] id: String,
    ) -> Result<UsenetServerTestResult> {
        ctx.require_admin()?;
        let db = ctx.data::<Database>()?;
        let manager = ctx.data::<Arc<ServicesManager>>()?;
        let Some(row) = UsenetServer::get(db.pool(), &id).await? else {
            return Ok(UsenetServerTestResult {
                success: false,
                error: Some("News server not found".to_string()),
                elapsed_ms: 0,
            });
        };
        let started = Instant::now();
        let reveal = worker::reveal_from(manager).await;
        let outcome = match worker::server_config(
            &row,
            &reveal,
            Duration::from_secs(15),
            Duration::from_secs(30),
        ) {
            Ok(config) => nntp::test_server(&config)
                .await
                .map_err(|error| error.to_string()),
            Err(why) => Err(why),
        };
        let now = chrono::Utc::now().to_rfc3339();
        let update = match &outcome {
            Ok(()) => UpdateUsenetServerInput {
                last_error: Some(None),
                error_count: Some(0),
                last_success_at: Some(Some(now)),
                ..Default::default()
            },
            Err(error) => UpdateUsenetServerInput {
                last_error: Some(Some(error.clone())),
                error_count: Some(row.error_count.saturating_add(1)),
                ..Default::default()
            },
        };
        if let Err(error) = UsenetServer::update_by_id(db, &row.id, update).await {
            tracing::warn!(server = %row.name, error = %error, "Could not record a news server check");
        }
        Ok(UsenetServerTestResult {
            success: outcome.is_ok(),
            error: outcome.err(),
            elapsed_ms: i64::try_from(started.elapsed().as_millis()).unwrap_or(i64::MAX),
        })
    }
}
