//! `acquisitionReadiness`: whether a request for a kind of media, a library or one title can
//! really be downloaded, and what to fix if not (design.md Q171). Admin-only, read-only.

use async_graphql::{Context, InputObject, Object};

use crate::db::Database;
use crate::graphql::auth::AuthExt;
use crate::services::ServicesManager;
use crate::services::acquisition_readiness::{
    AcquisitionKind, AcquisitionReadiness, ReadinessScope, gather,
};

/// What to check. Everything is optional: with nothing set the report covers every source.
#[derive(Debug, Clone, Default, InputObject)]
#[graphql(name = "AcquisitionReadinessInput", rename_fields = "camelCase")]
pub struct AcquisitionReadinessInput {
    pub kind: Option<AcquisitionKind>,
    pub library_id: Option<String>,
    pub show_id: Option<String>,
    pub movie_id: Option<String>,
    pub album_id: Option<String>,
    pub audiobook_id: Option<String>,
}

impl From<AcquisitionReadinessInput> for ReadinessScope {
    fn from(input: AcquisitionReadinessInput) -> Self {
        Self {
            kind: input.kind,
            library_id: input.library_id,
            show_id: input.show_id,
            movie_id: input.movie_id,
            album_id: input.album_id,
            audiobook_id: input.audiobook_id,
        }
    }
}

#[derive(Default)]
pub struct AcquisitionReadinessQueries;

#[graphql_orm::graphql_orm_root_fields]
#[Object]
impl AcquisitionReadinessQueries {
    /// The scheduler, sources, download client, folders, free space and quality profile a request
    /// depends on. Credentials are named, never shown.
    #[graphql(name = "acquisitionReadiness")]
    async fn acquisition_readiness(
        &self,
        ctx: &Context<'_>,
        input: Option<AcquisitionReadinessInput>,
    ) -> async_graphql::Result<AcquisitionReadiness> {
        ctx.require_admin()?;
        let manager = ctx.data_unchecked::<std::sync::Arc<ServicesManager>>();
        let db = ctx.data_unchecked::<Database>();
        gather(manager, db, &input.unwrap_or_default().into())
            .await
            .map_err(|error| async_graphql::Error::new(error.to_string()))
    }
}
