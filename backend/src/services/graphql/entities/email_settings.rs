use crate::graphql::entities::*;
use async_graphql::SimpleObject;
use graphql_orm::{GraphQLEntity, GraphQLOperations, GraphQLRelations};
use serde::{Deserialize, Serialize};

/// How notifications are emailed (Q182), through SMTP2GO. There is one row at most.
#[derive(
    GraphQLEntity, GraphQLRelations, GraphQLOperations, Clone, Debug, Serialize, Deserialize,
)]
#[graphql(rename_fields = "camelCase")]
#[serde(rename_all = "PascalCase")]
#[graphql_entity(
    table = "email_settings",
    plural = "EmailSettingsRows",
    default_sort = "created_at",
    read_policy = "admin.read",
    write_policy = "admin.write"
)]
pub struct EmailSettings {
    #[graphql(name = "id")]
    #[primary_key]
    #[filterable(type = "string")]
    pub id: String,

    #[graphql(name = "enabled")]
    #[boolean_field]
    #[filterable(type = "boolean")]
    pub enabled: bool,

    /// The address mail comes from, verified with SMTP2GO. "Name <address>" also works.
    #[graphql(name = "sender")]
    pub sender: String,

    /// Email when a download is in the library and can be played.
    #[graphql(name = "notifyReady")]
    #[boolean_field]
    pub notify_ready: bool,

    /// Email warnings, errors and anything that waits for a decision.
    #[graphql(name = "notifyAttention")]
    #[boolean_field]
    pub notify_attention: bool,

    // Encrypted by the database write transform, as `Source.credentials` is. It can be written but
    // never read back through GraphQL, and is marked sensitive so nothing exports it.
    #[graphql(skip)]
    #[input_only]
    #[graphql_orm(sensitive)]
    pub api_key: String,

    /// Whether a key is stored, since the key itself can't be read. Set by the write transform.
    #[graphql(name = "hasApiKey")]
    #[boolean_field]
    pub has_api_key: bool,

    #[graphql(name = "lastSentAt")]
    pub last_sent_at: Option<String>,

    /// Why the last email could not be sent; empty once one is.
    #[graphql(name = "lastError")]
    pub last_error: Option<String>,

    /// How far each person's notifications have been emailed, as JSON. The email worker's own.
    #[graphql_orm(private)]
    pub delivery_state: Option<String>,

    #[graphql(name = "createdAt")]
    #[filterable(type = "date")]
    #[sortable]
    pub created_at: String,

    #[graphql(name = "updatedAt")]
    #[filterable(type = "date")]
    #[sortable]
    pub updated_at: String,
}

#[derive(Default)]
pub struct EmailSettingsCustomOperations;
