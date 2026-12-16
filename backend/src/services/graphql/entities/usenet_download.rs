use crate::graphql::entities::*;
use async_graphql::SimpleObject;
use graphql_orm::{GraphQLEntity, GraphQLOperations, GraphQLRelations};
use serde::{Deserialize, Serialize};

#[derive(
    GraphQLEntity,
    GraphQLRelations,
    GraphQLOperations,
    async_graphql::SimpleObject,
    Clone,
    Debug,
    Serialize,
    Deserialize,
)]
#[graphql(complex)]
#[graphql(rename_fields = "camelCase")]
#[serde(rename_all = "PascalCase")]
#[graphql_entity(
    table = "usenet_downloads",
    plural = "UsenetDownloads",
    default_sort = "created_at"
)]
pub struct UsenetDownload {
    #[graphql(name = "id")]
    #[primary_key]
    #[filterable(type = "string")]
    pub id: String,

    #[graphql(name = "userId")]
    #[filterable(type = "string")]
    #[graphql_orm(write_policy = "owner.id")]
    pub user_id: String,

    #[graphql(name = "nzbName")]
    #[filterable(type = "string")]
    #[sortable]
    pub nzb_name: String,

    #[graphql(name = "nzbHash")]
    #[filterable(type = "string")]
    pub nzb_hash: Option<String>,

    /// The NZB, its address and the job folder are written only by the server's own grab: the
    /// worker downloads, writes and later removes that folder (design.md Q158).
    #[graphql(name = "nzbUrl")]
    #[graphql_orm(write_policy = "admin.write")]
    pub nzb_url: Option<String>,

    #[graphql(name = "nzbData")]
    #[graphql_orm(write_policy = "admin.write")]
    pub nzb_data: Option<String>,

    #[graphql(name = "state")]
    #[filterable(type = "string")]
    #[sortable]
    pub state: String,

    #[graphql(name = "progress")]
    pub progress: Option<String>,

    #[graphql(name = "sizeBytes")]
    #[filterable(type = "number")]
    #[sortable]
    pub size_bytes: Option<i64>,

    #[graphql(name = "downloadedBytes")]
    #[filterable(type = "number")]
    pub downloaded_bytes: Option<i64>,

    #[graphql(name = "downloadSpeed")]
    #[filterable(type = "number")]
    pub download_speed: Option<i32>,

    #[graphql(name = "etaSeconds")]
    #[filterable(type = "number")]
    pub eta_seconds: Option<i32>,

    #[graphql(name = "errorMessage")]
    pub error_message: Option<String>,

    #[graphql(name = "retryCount")]
    #[filterable(type = "number")]
    pub retry_count: i32,

    #[graphql(name = "downloadPath")]
    #[graphql_orm(write_policy = "admin.write")]
    pub download_path: Option<String>,

    #[graphql(name = "libraryId")]
    #[filterable(type = "string")]
    #[graphql_orm(write_policy = "owned.link")]
    pub library_id: Option<String>,

    #[graphql(name = "episodeId")]
    #[filterable(type = "string")]
    #[graphql_orm(write_policy = "owned.link")]
    pub episode_id: Option<String>,

    #[graphql(name = "movieId")]
    #[filterable(type = "string")]
    #[graphql_orm(write_policy = "owned.link")]
    pub movie_id: Option<String>,

    #[graphql(name = "albumId")]
    #[filterable(type = "string")]
    #[graphql_orm(write_policy = "owned.link")]
    pub album_id: Option<String>,

    #[graphql(name = "audiobookId")]
    #[filterable(type = "string")]
    #[graphql_orm(write_policy = "owned.link")]
    pub audiobook_id: Option<String>,

    #[graphql(name = "indexerId")]
    #[filterable(type = "string")]
    pub indexer_id: Option<String>,

    /// Parent show of a season-pack grab, set with `season` (design.md Q52, Q158).
    #[graphql(name = "showId")]
    #[filterable(type = "string")]
    #[graphql_orm(write_policy = "owned.link")]
    pub show_id: Option<String>,

    #[graphql(name = "season")]
    #[filterable(type = "number")]
    pub season: Option<i32>,

    /// Wanted track or chapter a grab was for. Set only by the server's own grab.
    #[graphql(name = "trackId")]
    #[filterable(type = "string")]
    #[graphql_orm(write_policy = "admin.write")]
    pub track_id: Option<String>,

    #[graphql(name = "chapterId")]
    #[filterable(type = "string")]
    #[graphql_orm(write_policy = "admin.write")]
    pub chapter_id: Option<String>,

    /// Where the release came from: the indexer's details page or guid, with any credential in
    /// it redacted. Provenance only; never fetched.
    #[graphql(name = "sourceUrl")]
    pub source_url: Option<String>,

    /// The indexer's guid for the release, kept only when it carries no credential, so a
    /// release that failed can be blocklisted.
    #[graphql(name = "sourceGuid")]
    #[filterable(type = "string")]
    pub source_guid: Option<String>,

    #[graphql(name = "postProcessStatus")]
    #[filterable(type = "string")]
    pub post_process_status: Option<String>,

    #[graphql(name = "createdAt")]
    #[filterable(type = "date")]
    #[sortable]
    pub created_at: String,

    #[graphql(name = "updatedAt")]
    #[filterable(type = "date")]
    #[sortable]
    pub updated_at: String,

    #[graphql(name = "completedAt")]
    #[filterable(type = "date")]
    pub completed_at: Option<String>,

    #[graphql(skip)]
    #[serde(skip)]
    #[skip_db]
    #[relation(
        target = "Library",
        from = "library_id",
        to = "id",
        on_delete = "set_null",
        emit_fk = false
    )]
    pub library: Option<Box<Library>>,

    #[graphql(skip)]
    #[serde(skip)]
    #[skip_db]
    #[relation(
        target = "Episode",
        from = "episode_id",
        to = "id",
        on_delete = "set_null",
        emit_fk = false
    )]
    pub episode: Option<Box<Episode>>,

    #[graphql(skip)]
    #[serde(skip)]
    #[skip_db]
    #[relation(
        target = "Movie",
        from = "movie_id",
        to = "id",
        on_delete = "set_null",
        emit_fk = false
    )]
    pub movie: Option<Box<Movie>>,

    #[graphql(skip)]
    #[serde(skip)]
    #[skip_db]
    #[relation(
        target = "Album",
        from = "album_id",
        to = "id",
        on_delete = "set_null",
        emit_fk = false
    )]
    pub album: Option<Box<Album>>,

    #[graphql(skip)]
    #[serde(skip)]
    #[skip_db]
    #[relation(
        target = "Audiobook",
        from = "audiobook_id",
        to = "id",
        on_delete = "set_null",
        emit_fk = false
    )]
    pub audiobook: Option<Box<Audiobook>>,
}

#[derive(Default)]
pub struct UsenetDownloadCustomOperations;
