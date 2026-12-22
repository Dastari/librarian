//! Internal append-only journal. Identifiers are historical snapshots, not live
//! foreign keys. No public CRUD roots or subscriptions expose these rows.
use crate::graphql::entities::*;
use async_graphql::SimpleObject;
use graphql_orm::{GraphQLEntity, GraphQLOperations, GraphQLRelations};
use serde::{Deserialize, Serialize};

#[derive(
    GraphQLEntity, GraphQLOperations, GraphQLRelations, Clone, Debug, Serialize, Deserialize,
)]
#[graphql(rename_fields = "camelCase")]
#[serde(rename_all = "PascalCase")]
#[graphql_entity(
    table = "match_decisions",
    plural = "MatchDecisions",
    default_sort = "recorded_at",
    read_policy = "admin.read",
    write_policy = "admin.write",
    unique_index = "library_id,owner_id,subject,revision",
    index = "library_id,batch_id"
)]
pub struct MatchDecision {
    #[primary_key]
    #[filterable(type = "string")]
    pub id: String,
    #[filterable(type = "string")]
    pub library_id: String,
    #[filterable(type = "string")]
    pub owner_id: String,
    #[filterable(type = "string")]
    pub subject: String,
    #[filterable(type = "string")]
    pub batch_id: String,
    pub actor_id: String,
    #[sortable]
    pub revision: i32,
    #[sortable]
    pub recorded_at: String,
    pub reason: String,
    pub prior: String,
    pub result: String,
}
