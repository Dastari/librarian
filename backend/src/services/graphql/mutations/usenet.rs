//! News server checks (design.md Q158).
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
use crate::graphql::entities::{UpdateUsenetServerInput, UsenetServer};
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

#[derive(Default)]
pub struct UsenetMutations;

#[Object]
impl UsenetMutations {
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
