//! `systemHealth`: what is wrong with the server and where to fix it (design.md "System health").
//! Admin-only and read-only; the report is cached and refreshes are rate limited.

use std::sync::Arc;

use async_graphql::{Context, Object};

use crate::db::Database;
use crate::graphql::auth::AuthExt;
use crate::services::ServicesManager;
use crate::services::system_health::{self, SystemHealthReport};

#[derive(Default)]
pub struct SystemHealthQueries;

#[graphql_orm::graphql_orm_root_fields]
#[Object]
impl SystemHealthQueries {
    /// NAS, free space, downloads, sources, scheduler, imports, scans, probes, transcodes, backup
    /// and restore verification. `refresh` gathers again unless the last report is only seconds
    /// old (`refreshAfterSeconds`). Credentials and URL secrets never appear in it.
    #[graphql(name = "systemHealth")]
    async fn system_health(
        &self,
        ctx: &Context<'_>,
        refresh: Option<bool>,
    ) -> async_graphql::Result<SystemHealthReport> {
        ctx.require_admin()?;
        let manager = ctx.data_unchecked::<Arc<ServicesManager>>();
        let db = ctx.data_unchecked::<Database>();
        Ok(system_health::report(manager, db, refresh.unwrap_or(false)).await)
    }
}
