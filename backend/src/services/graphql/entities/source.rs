//! Source Entity and Custom Operations
//!
//! The Source entity represents a configured content acquisition source
//! (torrent indexer, usenet indexer, RSS feed). Credentials are stored
//! as an encrypted JSON blob and are never exposed through GraphQL.
//!
//! Standard CRUD (CreateSource, UpdateSource, DeleteSource) is auto-generated
//! by the #[graphql_entity] macro. The database service installs an ORM write
//! transform that encrypts credentials before generated CreateSource/UpdateSource
//! writes persist them.

use std::sync::Arc;

use crate::graphql::entities::*;
use async_graphql::{Context, InputObject, Object, Result};
use graphql_orm::{GraphQLEntity, GraphQLOperations, GraphQLRelations};
use serde::{Deserialize, Serialize};

use super::super::auth::AuthExt;
use crate::db::Database;
use crate::services::ServicesManager;
use crate::services::quality;
use crate::services::sources::definitions::{
    SettingType, get_available_definitions, get_definition_info,
};

// =============================================================================
// Source Entity (auto-generated CRUD via #[graphql_entity])
// =============================================================================

#[derive(
    GraphQLEntity, GraphQLRelations, GraphQLOperations, Clone, Debug, Serialize, Deserialize,
)]
#[graphql(rename_fields = "camelCase")]
#[serde(rename_all = "PascalCase")]
#[graphql_entity(
    table = "sources",
    plural = "Sources",
    default_sort = "priority",
    read_policy = "admin.read",
    write_policy = "admin.write"
)]
pub struct Source {
    #[graphql(name = "id")]
    #[primary_key]
    #[filterable(type = "string")]
    pub id: String,

    #[graphql(name = "name")]
    #[filterable(type = "string")]
    #[sortable]
    pub name: String,

    #[graphql(name = "sourceType")]
    #[filterable(type = "string")]
    #[sortable]
    pub source_type: String,

    #[graphql(name = "definitionId")]
    #[filterable(type = "string")]
    pub definition_id: String,

    #[graphql(name = "enabled")]
    #[filterable(type = "boolean")]
    pub enabled: bool,

    #[graphql(name = "priority")]
    #[filterable(type = "number")]
    #[sortable]
    pub priority: i32,

    #[graphql(name = "mediaTypes")]
    #[filterable(type = "string")]
    pub media_types: String,

    #[graphql(name = "siteUrl")]
    pub site_url: Option<String>,

    #[graphql(name = "supportsSearch")]
    #[filterable(type = "boolean")]
    pub supports_search: bool,

    #[graphql(name = "supportsTvSearch")]
    #[filterable(type = "boolean")]
    pub supports_tv_search: bool,

    #[graphql(name = "supportsMovieSearch")]
    #[filterable(type = "boolean")]
    pub supports_movie_search: bool,

    #[graphql(name = "supportsMusicSearch")]
    #[filterable(type = "boolean")]
    pub supports_music_search: bool,

    #[graphql(name = "supportsBookSearch")]
    #[filterable(type = "boolean")]
    pub supports_book_search: bool,

    // Credentials stored as encrypted "nonce:ciphertext" (base64).
    // #[graphql(skip)] hides from query output, #[input_only] keeps in Create/Update inputs.
    #[graphql(skip)]
    #[input_only]
    pub credentials: String,

    #[graphql(name = "settings")]
    pub settings: Option<String>,

    #[graphql(name = "lastError")]
    pub last_error: Option<String>,

    #[graphql(name = "errorCount")]
    #[filterable(type = "number")]
    pub error_count: i32,

    #[graphql(name = "lastSuccessAt")]
    #[filterable(type = "date")]
    pub last_success_at: Option<String>,

    #[graphql(name = "lastErrorAt")]
    #[filterable(type = "date")]
    pub last_error_at: Option<String>,

    /// `ok`, `failing` or `auth_expired`: the outcome of the last health check or real use.
    #[graphql(name = "healthStatus")]
    #[filterable(type = "string")]
    pub health_status: Option<String>,

    /// Why it is failing: `auth`, `unreachable`, `rate_limited` or `other`.
    #[graphql(name = "healthKind")]
    #[filterable(type = "string")]
    pub health_kind: Option<String>,

    /// When the source was last tested or used, whichever is later.
    #[graphql(name = "lastCheckedAt")]
    #[filterable(type = "date")]
    pub last_checked_at: Option<String>,

    /// When the hourly check will test it next (pushed out while it keeps failing).
    #[graphql(name = "nextCheckAt")]
    #[filterable(type = "date")]
    pub next_check_at: Option<String>,

    /// When Librarian last tried to sign this source in with a username and password. Never more
    /// than one attempt an hour, so a wrong password cannot lock the account.
    #[graphql(name = "loginAttemptedAt")]
    #[filterable(type = "date")]
    pub login_attempted_at: Option<String>,

    #[graphql(name = "createdAt")]
    #[filterable(type = "date")]
    #[sortable]
    pub created_at: String,

    #[graphql(name = "updatedAt")]
    #[filterable(type = "date")]
    #[sortable]
    pub updated_at: String,
}

/// Entity-level custom operations (empty - we use extra_query/mutation types)
#[derive(Default)]
pub struct SourceCustomOperations;

// =============================================================================
// GraphQL types for source operations.
// =============================================================================

/// Information about an available source definition (e.g., IPTorrents)
#[derive(Clone, Debug, async_graphql::SimpleObject)]
#[graphql(name = "SourceDefinitionInfo")]
pub struct SourceDefinitionInfoGql {
    #[graphql(name = "id")]
    pub id: String,
    #[graphql(name = "name")]
    pub name: String,
    #[graphql(name = "description")]
    pub description: String,
    #[graphql(name = "sourceType")]
    pub source_type: String,
    #[graphql(name = "trackerType")]
    pub tracker_type: String,
    #[graphql(name = "language")]
    pub language: String,
    #[graphql(name = "siteLink")]
    pub site_link: String,
    #[graphql(name = "requiredCredentials")]
    pub required_credentials: Vec<String>,
}

/// Definition of a configurable setting for a source
#[derive(Clone, Debug, async_graphql::SimpleObject)]
#[graphql(name = "SourceSettingDefinition")]
pub struct SourceSettingDefinitionGql {
    #[graphql(name = "key")]
    pub key: String,
    #[graphql(name = "label")]
    pub label: String,
    #[graphql(name = "settingType")]
    pub setting_type: String,
    #[graphql(name = "defaultValue")]
    pub default_value: Option<String>,
    #[graphql(name = "options")]
    pub options: Option<Vec<SourceSettingOptionGql>>,
}

/// Option for a select-type setting
#[derive(Clone, Debug, async_graphql::SimpleObject)]
#[graphql(name = "SourceSettingOption")]
pub struct SourceSettingOptionGql {
    #[graphql(name = "value")]
    pub value: String,
    #[graphql(name = "label")]
    pub label: String,
}

/// A single release from a source search
#[derive(Clone, Debug, async_graphql::SimpleObject)]
#[graphql(name = "SourceReleaseInfo")]
pub struct SourceReleaseInfoGql {
    /// Source-scoped hash/GUID identity for deduplicating continued pages.
    #[graphql(name = "stableId")]
    pub stable_id: String,
    /// For book searches: `audio`, `ebook` or `unknown`.
    #[graphql(name = "format")]
    pub format: Option<String>,
    #[graphql(name = "formatReason")]
    pub format_reason: Option<String>,
    /// For book searches: how many books the release's name says it holds, like `5 books`.
    #[graphql(name = "packHint")]
    pub pack_hint: Option<String>,
    /// For a search for one book: how well the name fits it, from 0 to 1.
    #[graphql(name = "relevance")]
    pub relevance: Option<f64>,
    /// For a search for one book: the other book of the series this release names.
    #[graphql(name = "otherBookNumber")]
    pub other_book_number: Option<i32>,
    #[graphql(name = "title")]
    pub title: String,
    #[graphql(name = "guid")]
    pub guid: String,
    #[graphql(name = "link")]
    pub link: Option<String>,
    #[graphql(name = "magnetUri")]
    pub magnet_uri: Option<String>,
    #[graphql(name = "infoHash")]
    pub info_hash: Option<String>,
    #[graphql(name = "details")]
    pub details: Option<String>,
    #[graphql(name = "publishDate")]
    pub publish_date: String,
    #[graphql(name = "categories")]
    pub categories: Vec<i32>,
    #[graphql(name = "size")]
    pub size: Option<i64>,
    #[graphql(name = "sizeFormatted")]
    pub size_formatted: Option<String>,
    #[graphql(name = "seeders")]
    pub seeders: Option<i32>,
    #[graphql(name = "leechers")]
    pub leechers: Option<i32>,
    #[graphql(name = "peers")]
    pub peers: Option<i32>,
    #[graphql(name = "grabs")]
    pub grabs: Option<i32>,
    #[graphql(name = "isFreeleech")]
    pub is_freeleech: bool,
    /// Private-tracker minimum share ratio declared for this release.
    #[graphql(name = "minimumRatio")]
    pub minimum_ratio: Option<f64>,
    /// Private-tracker minimum seed time in **seconds**, as Torznab reports
    /// it. Pass it straight back to `addTorrent`, which converts to minutes.
    #[graphql(name = "minimumSeedTime")]
    pub minimum_seed_time: Option<i64>,
    #[graphql(name = "imdbId")]
    pub imdb_id: Option<String>,
    #[graphql(name = "poster")]
    pub poster: Option<String>,
    #[graphql(name = "description")]
    pub description: Option<String>,
    #[graphql(name = "sourceId")]
    pub source_id: Option<String>,
    #[graphql(name = "sourceName")]
    pub source_name: Option<String>,
    /// True for a release read from an RSS feed's catalogue rather than searched on an indexer.
    #[graphql(name = "fromFeed")]
    pub from_feed: bool,
    /// For a feed release: the catalogue item to pass to `addTorrent.feedItemId`. A feed release
    /// has no link a client may see, since the link carries the tracker passkey.
    #[graphql(name = "feedItemId")]
    pub feed_item_id: Option<String>,
    /// Quality tags parsed out of the release title.
    #[graphql(name = "parsed")]
    pub parsed: ParsedReleaseGql,
    /// `"optimal"`, `"suboptimal"` or `"rejected"` when the search resolved a
    /// quality profile (via `qualityProfileId` or a target id); null otherwise.
    #[graphql(name = "profileMatch")]
    pub profile_match: Option<String>,
    /// Why the release is not `optimal` for the resolved profile. Empty when
    /// no profile was resolved or the release is optimal.
    #[graphql(name = "rejectReasons")]
    pub reject_reasons: Vec<String>,
}

/// Quality tags parsed out of a release title (see
/// `services::quality::scoring::ParsedRelease`).
#[derive(Clone, Debug, Default, async_graphql::SimpleObject)]
#[graphql(name = "ParsedRelease")]
pub struct ParsedReleaseGql {
    #[graphql(name = "resolution")]
    pub resolution: Option<String>,
    #[graphql(name = "codec")]
    pub codec: Option<String>,
    #[graphql(name = "hdrType")]
    pub hdr_type: Option<String>,
    #[graphql(name = "sourceType")]
    pub source_type: Option<String>,
    #[graphql(name = "audio")]
    pub audio: Option<String>,
    #[graphql(name = "releaseGroup")]
    pub release_group: Option<String>,
    /// ISO 639-1 codes declared by the title; empty means untagged.
    #[graphql(name = "languages")]
    pub languages: Vec<String>,
    #[graphql(name = "isSeasonPack")]
    pub is_season_pack: bool,
    #[graphql(name = "isProper")]
    pub is_proper: bool,
    #[graphql(name = "isRepack")]
    pub is_repack: bool,
    #[graphql(name = "season")]
    pub season: Option<i32>,
    #[graphql(name = "episodes")]
    pub episodes: Vec<i32>,
    #[graphql(name = "year")]
    pub year: Option<i32>,
}

impl From<&crate::services::quality::scoring::ParsedRelease> for ParsedReleaseGql {
    fn from(parsed: &crate::services::quality::scoring::ParsedRelease) -> Self {
        Self {
            resolution: parsed.resolution.clone(),
            codec: parsed.codec.clone(),
            hdr_type: parsed.hdr_type.clone(),
            source_type: parsed.source_type.clone(),
            audio: parsed.audio.clone(),
            release_group: parsed.release_group.clone(),
            languages: parsed.languages.clone(),
            is_season_pack: parsed.is_season_pack,
            is_proper: parsed.is_proper,
            is_repack: parsed.is_repack,
            season: parsed.season,
            episodes: parsed.episodes.clone(),
            year: parsed.year,
        }
    }
}

/// Results from a single source
#[derive(Clone, Debug, async_graphql::SimpleObject)]
#[graphql(name = "SourceSearchResultItem")]
pub struct SourceSearchResultItemGql {
    #[graphql(name = "pageInfo")]
    pub page_info: crate::services::sources::SourceSearchPageInfo,
    #[graphql(name = "sourceId")]
    pub source_id: String,
    #[graphql(name = "sourceName")]
    pub source_name: String,
    #[graphql(name = "releases")]
    pub releases: Vec<SourceReleaseInfoGql>,
    #[graphql(name = "elapsedMs")]
    pub elapsed_ms: i64,
    #[graphql(name = "fromCache")]
    pub from_cache: bool,
    /// True when this entry is an RSS feed's catalogue, not an indexer.
    #[graphql(name = "fromFeed")]
    pub from_feed: bool,
    #[graphql(name = "error")]
    pub error: Option<String>,
}

/// Aggregated search results from all sources
#[derive(Clone, Debug, async_graphql::SimpleObject)]
#[graphql(name = "SourceSearchResultSet")]
pub struct SourceSearchResultSetGql {
    #[graphql(name = "sources")]
    pub sources: Vec<SourceSearchResultItemGql>,
    /// Number of releases returned in this response, not an external total.
    #[graphql(name = "totalReleases")]
    pub total_releases: i32,
    #[graphql(name = "totalElapsedMs")]
    pub total_elapsed_ms: i64,
    /// Number of per-source result entries, including failed/unavailable sources.
    #[graphql(name = "sourcesSearched")]
    pub sources_searched: i32,
    /// What was actually searched for, which differs from the request after cleaning or widening.
    #[graphql(name = "searchedTerm")]
    pub searched_term: String,
    /// True when the requested term found nothing and a wider one was used instead.
    #[graphql(name = "widened")]
    pub widened: bool,
}

/// Generic success/error result for source mutations
#[derive(Clone, Debug, async_graphql::SimpleObject)]
#[graphql(name = "SourceMutationResult")]
pub struct SourceMutationResultGql {
    #[graphql(name = "success")]
    pub success: bool,
    #[graphql(name = "error")]
    pub error: Option<String>,
}

/// Result of testing a source connection
#[derive(Clone, Debug, async_graphql::SimpleObject)]
#[graphql(name = "SourceTestConnectionResult")]
pub struct SourceTestConnectionResultGql {
    #[graphql(name = "success")]
    pub success: bool,
    #[graphql(name = "error")]
    pub error: Option<String>,
    #[graphql(name = "releasesFound")]
    pub releases_found: Option<i32>,
    #[graphql(name = "elapsedMs")]
    pub elapsed_ms: Option<i64>,
}

// =============================================================================
// Input types for source operations.
// =============================================================================

/// Input for searching sources.
///
/// The id/metadata fields are passed straight through to the Torznab query so
/// indexers that support id-based search return exact matches instead of
/// fuzzy text hits. The `*Id` target fields (and `qualityProfileId`) are only
/// used to resolve a `QualityProfile` for the returned releases' `parsed`,
/// `profileMatch` and `rejectReasons` fields; they never filter the search.
#[derive(InputObject, Clone, Debug, Serialize)]
#[graphql(name = "SearchSourcesInput")]
pub struct SearchSourcesInput {
    /// Nonempty continuations advance only these source IDs. Repeat the same
    /// search/target/profile inputs; optional sourceIds must name the same set.
    #[graphql(name = "continuations")]
    pub continuations: Option<Vec<SourceSearchContinuationInput>>,
    #[graphql(name = "query")]
    pub query: String,
    #[graphql(name = "sourceIds")]
    pub source_ids: Option<Vec<String>>,
    #[graphql(name = "categories")]
    pub categories: Option<Vec<i32>>,
    #[graphql(name = "season")]
    pub season: Option<i32>,
    #[graphql(name = "episode")]
    pub episode: Option<String>,
    #[graphql(name = "imdbId")]
    pub imdb_id: Option<String>,
    #[graphql(name = "tvdbId")]
    pub tvdb_id: Option<i32>,
    #[graphql(name = "tmdbId")]
    pub tmdb_id: Option<i32>,
    #[graphql(name = "tvmazeId")]
    pub tvmaze_id: Option<i32>,
    #[graphql(name = "year")]
    pub year: Option<i32>,
    #[graphql(name = "artist")]
    pub artist: Option<String>,
    #[graphql(name = "album")]
    pub album: Option<String>,
    #[graphql(name = "author")]
    pub author: Option<String>,
    #[graphql(name = "title")]
    pub title: Option<String>,
    /// Evaluate results against this quality profile. Takes precedence over
    /// the profile resolved from a target below.
    #[graphql(name = "qualityProfileId")]
    pub quality_profile_id: Option<String>,
    #[graphql(name = "showId")]
    pub show_id: Option<String>,
    #[graphql(name = "movieId")]
    pub movie_id: Option<String>,
    #[graphql(name = "albumId")]
    pub album_id: Option<String>,
    #[graphql(name = "audiobookId")]
    pub audiobook_id: Option<String>,
    /// Provider item budget, 1..100 (default 50; YTS caps movie pages at 50).
    /// A movie can return multiple torrent variants; all are preserved.
    #[graphql(name = "limit")]
    pub limit: Option<i32>,
    /// If nothing is found, try wider terms built from the target's title and author. For a default
    /// search: a term someone typed is searched as they typed it.
    #[graphql(name = "autoWiden")]
    pub auto_widen: Option<bool>,
}

/// Opaque, expiring source page handle. Contains no provider URL or secret.
#[derive(InputObject, Clone, Debug, Serialize)]
#[graphql(name = "SourceSearchContinuationInput")]
pub struct SourceSearchContinuationInput {
    #[graphql(name = "sourceId")]
    pub source_id: String,
    #[graphql(name = "cursor")]
    pub cursor: String,
}

/// Bind cursors to every request fact and the effective grading rules.
/// Source selection is independent so continuing A never restarts B. Volatile
/// timestamps on the synthetic fallback profile are not grading facts.
fn source_search_binding(
    input: &SearchSourcesInput,
    profile: Option<&QualityProfile>,
) -> Result<String> {
    use sha2::{Digest, Sha256};
    let mut request = serde_json::to_value(input)
        .map_err(|_| async_graphql::Error::new("Invalid search request"))?;
    if let Some(fields) = request.as_object_mut() {
        fields.remove("continuations");
        fields.remove("source_ids");
        fields.remove("auto_widen");
    }
    let mut profile = serde_json::to_value(profile)
        .map_err(|_| async_graphql::Error::new("Invalid search profile"))?;
    if let Some(fields) = profile.as_object_mut() {
        fields.remove("CreatedAt");
        fields.remove("UpdatedAt");
    }
    Ok(hex::encode(Sha256::digest(
        serde_json::to_vec(&(request, profile))
            .map_err(|_| async_graphql::Error::new("Invalid search binding"))?,
    )))
}

/// Input for updating source priorities
#[derive(InputObject, Clone, Debug)]
#[graphql(name = "UpdateSourcePrioritiesInput")]
pub struct UpdateSourcePrioritiesInput {
    /// Source IDs in the desired priority order (first = highest priority)
    #[graphql(name = "sourceIds")]
    pub source_ids: Vec<String>,
}

// =============================================================================
// Custom Query Operations
// =============================================================================

/// Custom query operations for sources
#[derive(Default)]
pub struct SourceCustomQueries;

#[graphql_orm::graphql_orm_root_fields]
#[Object]
impl SourceCustomQueries {
    /// Get available source definitions (e.g., IPTorrents, Newznab, etc.)
    #[graphql(name = "availableSourceDefinitions")]
    async fn available_source_definitions(
        &self,
        ctx: &Context<'_>,
    ) -> Result<Vec<SourceDefinitionInfoGql>> {
        ctx.require_admin()?;

        let definitions = get_available_definitions()
            .iter()
            .map(|info| SourceDefinitionInfoGql {
                id: info.id.to_string(),
                name: info.name.to_string(),
                description: info.description.to_string(),
                source_type: info.source_type.to_string(),
                tracker_type: info.tracker_type.to_string(),
                language: info.language.to_string(),
                site_link: info.site_link.to_string(),
                required_credentials: info
                    .required_credentials
                    .iter()
                    .map(|s| s.to_string())
                    .collect(),
            })
            .collect();

        Ok(definitions)
    }

    /// Get setting definitions for a source definition
    #[graphql(name = "sourceSettingDefinitions")]
    async fn source_setting_definitions(
        &self,
        ctx: &Context<'_>,
        #[graphql(name = "definitionId")] definition_id: String,
    ) -> Result<Vec<SourceSettingDefinitionGql>> {
        ctx.require_admin()?;

        let info = get_definition_info(&definition_id).ok_or_else(|| {
            async_graphql::Error::new(format!("Unknown source definition: {}", definition_id))
        })?;

        let settings = info
            .optional_settings
            .iter()
            .map(|s| SourceSettingDefinitionGql {
                key: s.key.to_string(),
                label: s.label.to_string(),
                setting_type: match s.setting_type {
                    SettingType::Text => "Text".to_string(),
                    SettingType::Checkbox => "Checkbox".to_string(),
                    SettingType::Select => "Select".to_string(),
                },
                default_value: s.default_value.map(|v| v.to_string()),
                options: s.options.map(|opts| {
                    opts.iter()
                        .map(|(value, label)| SourceSettingOptionGql {
                            value: value.to_string(),
                            label: label.to_string(),
                        })
                        .collect()
                }),
            })
            .collect();

        Ok(settings)
    }

    /// Search across all enabled sources
    #[graphql(name = "searchSources")]
    async fn search_sources(
        &self,
        ctx: &Context<'_>,
        #[graphql(name = "input")] input: SearchSourcesInput,
    ) -> Result<SourceSearchResultSetGql> {
        let user = ctx.require_member()?;
        let manager = ctx.data::<Arc<ServicesManager>>()?;
        let db = ctx.data::<Database>()?;

        // Optional: the profile to grade every returned release against.
        let quality_profile = resolve_search_profile(ctx, db, &input).await?;

        let sources_svc = manager
            .get_sources()
            .await
            .ok_or_else(|| async_graphql::Error::new("Sources service not available"))?;

        let sources_manager = sources_svc
            .get_manager()
            .await
            .ok_or_else(|| async_graphql::Error::new("Sources manager not initialized"))?;

        use crate::services::sources::{QueryType, SourceQuery};

        let mut query = SourceQuery {
            query_type: if input.season.is_some()
                || input.episode.is_some()
                || input.tvdb_id.is_some()
                || input.tvmaze_id.is_some()
            {
                QueryType::TvSearch
            } else if input.artist.is_some() || input.album.is_some() {
                QueryType::MusicSearch
            } else if input.author.is_some() {
                QueryType::BookSearch
            } else if input.imdb_id.is_some() || input.tmdb_id.is_some() {
                QueryType::MovieSearch
            } else {
                QueryType::Search
            },
            search_term: Some(input.query.clone()),
            categories: input.categories.clone().unwrap_or_default(),
            season: input.season,
            episode: input.episode.clone(),
            imdb_id: input.imdb_id.clone(),
            tvdb_id: input.tvdb_id,
            tmdb_id: input.tmdb_id,
            tvmaze_id: input.tvmaze_id,
            year: input.year,
            artist: input.artist.clone(),
            album: input.album.clone(),
            author: input.author.clone(),
            title: input.title.clone(),
            limit: input.limit,
            cache: true,
            ..Default::default()
        };

        let start = std::time::Instant::now();

        use crate::services::release_match;
        // The target is authorized above. A book's length tells an ebook from an audiobook, and its
        // title and author give the wider terms to try if the first finds nothing.
        let target_book = match input.audiobook_id.as_deref() {
            Some(id) => crate::graphql::entities::Audiobook::get(db.pool(), &id.to_string())
                .await
                .map_err(|error| async_graphql::Error::new(error.to_string()))?,
            None => None,
        };
        let book_search = target_book.is_some() || input.author.is_some();
        let book_seconds = target_book
            .as_ref()
            .and_then(|book| book.total_duration_secs)
            .map(f64::from);

        let principal = serde_json::to_string(&(&user.user_id, &user.role))
            .map_err(|_| async_graphql::Error::new("Invalid search principal"))?;
        let continuations: Vec<_> = input
            .continuations
            .as_deref()
            .unwrap_or_default()
            .iter()
            .map(|continuation| (continuation.source_id.clone(), continuation.cursor.clone()))
            .collect();
        let ladder = match target_book.as_ref() {
            Some(book) if input.auto_widen == Some(true) && continuations.is_empty() => {
                release_match::book_search_ladder(
                    &input.query,
                    book.author_name.as_deref().or(input.author.as_deref()),
                    &book.title,
                    book.series_name.as_deref(),
                )
            }
            _ => vec![release_match::clean_search_term(&input.query)],
        };
        let requested_term = ladder.first().cloned().unwrap_or_default();
        let mut searched_term = requested_term.clone();
        let mut results = Vec::new();
        let mut binding_input = input.clone();
        for term in &ladder {
            searched_term = term.clone();
            binding_input.query = term.clone();
            query.search_term = Some(term.clone());
            let binding = source_search_binding(&binding_input, quality_profile.as_ref())?;
            results = sources_manager
                .search_paged(
                    &principal,
                    &binding,
                    input.source_ids.as_deref(),
                    &query,
                    &continuations,
                )
                .await
                .map_err(|error| async_graphql::Error::new(error.to_string()))?;
            // Some sites index `Man's` and `Mans` separately, so a first page tries both.
            if continuations.is_empty()
                && let Some(plain) = release_match::without_apostrophes(term)
            {
                let mut variant = query.clone();
                variant.search_term = Some(plain.clone());
                binding_input.query = plain;
                let binding = source_search_binding(&binding_input, quality_profile.as_ref())?;
                let extra = sources_manager
                    .search_paged(
                        &principal,
                        &binding,
                        input.source_ids.as_deref(),
                        &variant,
                        &[],
                    )
                    .await
                    .map_err(|error| async_graphql::Error::new(error.to_string()))?;
                merge_variant_results(&mut results, extra);
            }
            if results.iter().any(|page| !page.result.releases.is_empty()) {
                break;
            }
        }

        // Feeds are sources too: the catalogue answers from what they have already listed, with
        // no request to the tracker. Only the first page; a catalogue has no further pages.
        let mut feed_ids: std::collections::HashSet<String> = std::collections::HashSet::new();
        if continuations.is_empty() {
            match feed_search_pages(db, user, &input).await {
                Ok((pages, ids)) => {
                    results.extend(pages);
                    feed_ids.extend(ids);
                }
                Err(error) => tracing::warn!(
                    error = %crate::services::redact::redact_text(&error.message),
                    "Release search: the feed catalogue could not be searched"
                ),
            }
        }

        let mut total_releases = 0;
        let gql_results: Vec<SourceSearchResultItemGql> = results
            .into_iter()
            .map(|page| {
                let r = page.result;
                let releases: Vec<SourceReleaseInfoGql> = r
                    .releases
                    .iter()
                    .map(|rel| {
                        total_releases += 1;
                        let parsed = quality::scoring::parse_release(&rel.title);
                        let (profile_match, reject_reasons) = match quality_profile.as_ref() {
                            Some(profile) => {
                                // Size limits are per episode; for a season
                                // pack the episode count is unknown here, so
                                // the size check is skipped rather than
                                // wrongly rejecting a large (correct) pack.
                                let facts = quality::profile::ReleaseFacts {
                                    size_bytes: if parsed.is_season_pack {
                                        None
                                    } else {
                                        rel.size
                                    },
                                    seeders: rel.seeders,
                                    publish_date: Some(rel.publish_date),
                                    episode_count: 1,
                                    now: chrono::Utc::now(),
                                };
                                let (class, reasons) =
                                    quality::profile::match_release(&parsed, profile, &facts);
                                (Some(class.as_str().to_string()), reasons)
                            }
                            None => (None, Vec::new()),
                        };
                        // A quality profile says nothing about whether this is even audio.
                        let (format, format_reason) = if book_search {
                            release_match::classify_book_release(
                                &rel.title,
                                &rel.categories,
                                rel.size,
                                book_seconds,
                            )
                        } else {
                            (release_match::ReleaseFormat::Unknown, None)
                        };
                        let (profile_match, reject_reasons) =
                            if format == release_match::ReleaseFormat::Ebook {
                                let mut reasons = reject_reasons;
                                reasons.insert(
                                    0,
                                    format!(
                                        "Looks like an ebook: {}",
                                        format_reason.clone().unwrap_or_default()
                                    ),
                                );
                                (Some("rejected".to_string()), reasons)
                            } else {
                                (profile_match, reject_reasons)
                            };
                        let pack_hint = book_search
                            .then(|| release_match::book_pack_hint(&rel.title))
                            .flatten();
                        let (relevance, other_book_number) = match target_book.as_ref() {
                            Some(book) => {
                                let facts = release_match::BookFacts {
                                    title: book.title.clone(),
                                    author: book.author_name.clone(),
                                    ..Default::default()
                                };
                                let (score, other) = release_match::release_relevance(
                                    &rel.title,
                                    &facts,
                                    book.series_position.as_deref(),
                                );
                                (Some(score), other)
                            }
                            None => (None, None),
                        };
                        let from_feed = feed_ids.contains(&r.source_id);
                        SourceReleaseInfoGql {
                            from_feed,
                            feed_item_id: rel
                                .guid
                                .strip_prefix(FEED_ITEM_GUID_PREFIX)
                                .filter(|_| from_feed)
                                .map(str::to_string),
                            stable_id: rel.stable_id(&r.source_id),
                            title: rel.title.clone(),
                            guid: rel.guid.clone(),
                            link: rel.link.clone(),
                            magnet_uri: rel.magnet_uri.clone(),
                            info_hash: rel.info_hash.clone(),
                            details: rel.details.clone(),
                            publish_date: rel.publish_date.to_rfc3339(),
                            categories: rel.categories.clone(),
                            size: rel.size,
                            size_formatted: rel.size.map(format_bytes),
                            seeders: rel.seeders,
                            leechers: rel.leechers(),
                            peers: rel.peers,
                            grabs: rel.grabs,
                            is_freeleech: rel.is_freeleech(),
                            minimum_ratio: rel.minimum_ratio,
                            minimum_seed_time: rel.minimum_seed_time,
                            imdb_id: rel.imdb.map(|id| format!("tt{:07}", id)),
                            poster: rel.poster.clone(),
                            description: rel.description.clone(),
                            source_id: rel.source_id.clone(),
                            source_name: rel.source_name.clone(),
                            parsed: ParsedReleaseGql::from(&parsed),
                            profile_match,
                            reject_reasons,
                            format: book_search.then(|| format.as_str().to_string()),
                            format_reason,
                            pack_hint,
                            relevance,
                            other_book_number,
                        }
                    })
                    .collect();

                let entry_from_feed = feed_ids.contains(&r.source_id);
                SourceSearchResultItemGql {
                    page_info: page.page_info,
                    source_id: r.source_id,
                    source_name: r.source_name,
                    releases,
                    elapsed_ms: r.elapsed_ms as i64,
                    from_cache: r.from_cache,
                    from_feed: entry_from_feed,
                    error: r.error,
                }
            })
            .collect();

        let sources_searched = gql_results.len() as i32;

        Ok(SourceSearchResultSetGql {
            sources: gql_results,
            total_releases,
            total_elapsed_ms: start.elapsed().as_millis() as i64,
            sources_searched,
            widened: searched_term != requested_term,
            searched_term,
        })
    }
}

/// Add a second spelling's releases to each source's first page. The first spelling's page state is
/// kept, since continuing a search follows that term.
fn merge_variant_results(
    results: &mut Vec<crate::services::sources::PagedSourceSearchResult>,
    extra: Vec<crate::services::sources::PagedSourceSearchResult>,
) {
    for page in extra {
        let Some(existing) = results
            .iter_mut()
            .find(|existing| existing.result.source_id == page.result.source_id)
        else {
            results.push(page);
            continue;
        };
        let source_id = existing.result.source_id.clone();
        let seen: std::collections::HashSet<String> = existing
            .result
            .releases
            .iter()
            .map(|release| release.stable_id(&source_id))
            .collect();
        for release in page.result.releases {
            if !seen.contains(&release.stable_id(&source_id)) {
                existing.result.releases.push(release);
            }
        }
        if existing.result.error.is_some() && page.result.error.is_none() {
            existing.result.error = None;
        }
    }
}

/// Apply the installed caller policy before trusted profile resolution.
async fn authorize_search_row(
    ctx: &Context<'_>,
    db: &Database,
    entity: &'static str,
    policy_key: Option<&'static str>,
    row: &(dyn std::any::Any + Send + Sync),
) -> Result<()> {
    db.ensure_entity_access(
        Some(ctx),
        entity,
        policy_key,
        graphql_orm::graphql::orm::EntityAccessKind::Read,
        graphql_orm::graphql::orm::EntityAccessSurface::GraphqlQuery,
    )
    .await?;
    let policy = db
        .row_policy()
        .ok_or_else(|| async_graphql::Error::new("Search target access policy unavailable"))?;
    if !policy
        .can_read_row(
            Some(ctx),
            db,
            entity,
            policy_key,
            graphql_orm::graphql::orm::EntityAccessSurface::GraphqlQuery,
            row,
        )
        .await?
    {
        return Err(async_graphql::Error::new(
            "Search target not found or access denied",
        ));
    }
    Ok(())
}

/// Resolve the quality profile `searchSources` should grade releases against:
/// an explicit `qualityProfileId` wins after target authorization, otherwise
/// use the effective profile of one authorized target. Invalid, inaccessible,
/// or conflicting IDs fail before the trusted source search begins.
async fn resolve_search_profile(
    ctx: &Context<'_>,
    db: &Database,
    input: &SearchSourcesInput,
) -> Result<Option<QualityProfile>> {
    ctx.require_member()?;
    let target_count = [
        &input.show_id,
        &input.movie_id,
        &input.album_id,
        &input.audiobook_id,
    ]
    .into_iter()
    .filter(|id| id.is_some())
    .count();
    if target_count > 1 {
        return Err(async_graphql::Error::new(
            "Specify at most one search target",
        ));
    }

    // Authorize the target even when an explicit profile overrides its profile.
    // An override must never become a way to bypass target ownership checks.
    macro_rules! target {
        ($ty:ty, $name:literal, $id:expr) => {{
            let row = <$ty>::get(db.pool(), $id)
                .await
                .map_err(|e| async_graphql::Error::new(e.to_string()))?
                .ok_or_else(|| {
                    async_graphql::Error::new("Search target not found or access denied")
                })?;
            authorize_search_row(
                ctx,
                db,
                $name,
                <$ty as graphql_orm::graphql::orm::Entity>::metadata().read_policy,
                &row,
            )
            .await?;
            Some((row.quality_profile_id, row.library_id))
        }};
    }
    let resolved = if let Some(id) = &input.show_id {
        target!(Show, "Show", id)
    } else if let Some(id) = &input.movie_id {
        target!(Movie, "Movie", id)
    } else if let Some(id) = &input.album_id {
        target!(Album, "Album", id)
    } else if let Some(id) = &input.audiobook_id {
        target!(Audiobook, "Audiobook", id)
    } else {
        None
    };

    if let Some(id) = &input.quality_profile_id {
        let profile = QualityProfile::get(db.pool(), id)
            .await
            .map_err(|e| async_graphql::Error::new(e.to_string()))?
            .ok_or_else(|| {
                async_graphql::Error::new("Quality profile not found or access denied")
            })?;
        authorize_search_row(
            ctx,
            db,
            "QualityProfile",
            <QualityProfile as graphql_orm::graphql::orm::Entity>::metadata().read_policy,
            &profile,
        )
        .await?;
        return Ok(Some(profile));
    }
    let Some((override_id, library_id)) = resolved else {
        return Ok(None);
    };
    let profile = quality::profile::resolve_profile(db, override_id.as_deref(), &library_id)
        .await
        .map_err(|e| async_graphql::Error::new(e.to_string()))?;
    authorize_search_row(
        ctx,
        db,
        "QualityProfile",
        <QualityProfile as graphql_orm::graphql::orm::Entity>::metadata().read_policy,
        &profile,
    )
    .await?;
    Ok(Some(profile))
}

// =============================================================================
// Custom Mutation Operations
// =============================================================================

/// Custom mutation operations for sources.
/// Standard CRUD (CreateSource, UpdateSource, DeleteSource) is handled by the macro.
/// Credentials are encrypted by the database write transform in CreateSource/UpdateSource.
/// These mutations handle source-specific operations like testing and priority reordering.
#[derive(Default)]
pub struct SourceCustomMutations;

#[graphql_orm::graphql_orm_root_fields]
#[Object]
impl SourceCustomMutations {
    /// Test a source connection
    #[graphql(name = "testSource")]
    async fn test_source(
        &self,
        ctx: &Context<'_>,
        #[graphql(name = "id")] id: String,
    ) -> Result<SourceTestConnectionResultGql> {
        ctx.require_admin()?;
        let db = ctx.data::<Database>()?;
        let manager = ctx.data::<Arc<ServicesManager>>()?;

        let Some(source) = Source::get(db.pool(), &id).await? else {
            return Ok(SourceTestConnectionResultGql {
                success: false,
                error: Some("Source not found".to_string()),
                releases_found: None,
                elapsed_ms: None,
            });
        };

        let sources_svc = manager
            .get_sources()
            .await
            .ok_or_else(|| async_graphql::Error::new("Sources service not available"))?;

        let sources_manager = sources_svc
            .get_manager()
            .await
            .ok_or_else(|| async_graphql::Error::new("Sources manager not initialized"))?;

        let start = std::time::Instant::now();

        let test_result = match sources_manager.test_source(&id).await {
            Err(error) if error.to_string().contains("Source not loaded") && source.enabled => {
                tracing::info!(
                    source_id = %id,
                    source_name = %source.name,
                    "Source was not loaded before test; reloading sources from database"
                );
                sources_svc.reload().await.map_err(|reload_error| {
                    async_graphql::Error::new(format!(
                        "Failed to reload sources before test: {}",
                        reload_error
                    ))
                })?;
                sources_manager.test_source(&id).await
            }
            result => result,
        };

        match test_result {
            Ok(true) => {
                // Test search to verify full functionality
                use crate::services::sources::SourceQuery;
                let query = SourceQuery::search("");

                match sources_manager
                    .search_sources(std::slice::from_ref(&id), &query)
                    .await
                    .first()
                {
                    Some(result) => {
                        let releases_found = result.releases.len() as i32;

                        crate::jobs::source_health::record_source_check(
                            db,
                            &source,
                            &crate::jobs::source_health::CheckResult::Ok,
                            chrono::Utc::now(),
                        )
                        .await;

                        Ok(SourceTestConnectionResultGql {
                            success: true,
                            error: None,
                            releases_found: Some(releases_found),
                            elapsed_ms: Some(start.elapsed().as_millis() as i64),
                        })
                    }
                    None => Ok(SourceTestConnectionResultGql {
                        success: true,
                        error: None,
                        releases_found: Some(0),
                        elapsed_ms: Some(start.elapsed().as_millis() as i64),
                    }),
                }
            }
            Ok(false) => {
                let error = "Connection test failed - check your credentials".to_string();

                crate::jobs::source_health::record_source_check(
                    db,
                    &source,
                    &crate::jobs::source_health::CheckResult::failed(
                        crate::services::sources::health::FailureKind::Auth,
                        &error,
                    ),
                    chrono::Utc::now(),
                )
                .await;

                Ok(SourceTestConnectionResultGql {
                    success: false,
                    error: Some(error),
                    releases_found: None,
                    elapsed_ms: Some(start.elapsed().as_millis() as i64),
                })
            }
            Err(e) => {
                let result = crate::jobs::source_health::CheckResult::from_error(&e);
                crate::jobs::source_health::record_source_check(
                    db,
                    &source,
                    &result,
                    chrono::Utc::now(),
                )
                .await;
                // The message is the redacted one: errors can quote an address with its key.
                let error = match &result {
                    crate::jobs::source_health::CheckResult::Failed { message, .. } => {
                        message.clone()
                    }
                    crate::jobs::source_health::CheckResult::Ok => e.to_string(),
                };

                Ok(SourceTestConnectionResultGql {
                    success: false,
                    error: Some(format!("Connection error: {}", error)),
                    releases_found: None,
                    elapsed_ms: Some(start.elapsed().as_millis() as i64),
                })
            }
        }
    }

    /// Update source priorities (reorder)
    #[graphql(name = "updateSourcePriorities")]
    async fn update_source_priorities(
        &self,
        ctx: &Context<'_>,
        #[graphql(name = "input")] input: UpdateSourcePrioritiesInput,
    ) -> Result<SourceMutationResultGql> {
        ctx.require_admin()?;
        let db = ctx.data::<Database>()?;

        for (index, source_id) in input.source_ids.iter().enumerate() {
            let priority = (index + 1) as i32;
            Source::update_by_id(
                db,
                source_id,
                UpdateSourceInput {
                    name: None,
                    source_type: None,
                    definition_id: None,
                    enabled: None,
                    priority: Some(priority),
                    media_types: None,
                    site_url: None,
                    supports_search: None,
                    supports_tv_search: None,
                    supports_movie_search: None,
                    supports_music_search: None,
                    supports_book_search: None,
                    credentials: None,
                    settings: None,
                    last_error: None,
                    error_count: None,
                    last_success_at: None,
                    last_error_at: None,
                    ..Default::default()
                },
            )
            .await?;
        }

        Ok(SourceMutationResultGql {
            success: true,
            error: None,
        })
    }
}

// =============================================================================
// Helper Functions
// =============================================================================

fn format_bytes(bytes: i64) -> String {
    const KB: i64 = 1024;
    const MB: i64 = KB * 1024;
    const GB: i64 = MB * 1024;
    const TB: i64 = GB * 1024;

    if bytes >= TB {
        format!("{:.2} TB", bytes as f64 / TB as f64)
    } else if bytes >= GB {
        format!("{:.2} GB", bytes as f64 / GB as f64)
    } else if bytes >= MB {
        format!("{:.2} MB", bytes as f64 / MB as f64)
    } else if bytes >= KB {
        format!("{:.2} KB", bytes as f64 / KB as f64)
    } else {
        format!("{} B", bytes)
    }
}

#[cfg(test)]
mod continuation_binding_tests {
    use super::*;

    fn input() -> SearchSourcesInput {
        SearchSourcesInput {
            continuations: None,
            query: "fixture".into(),
            source_ids: Some(vec!["a".into(), "b".into()]),
            categories: None,
            season: None,
            episode: None,
            imdb_id: None,
            tvdb_id: None,
            tmdb_id: None,
            tvmaze_id: None,
            year: None,
            artist: None,
            album: None,
            author: None,
            title: None,
            quality_profile_id: None,
            show_id: None,
            movie_id: None,
            album_id: None,
            audiobook_id: None,
            limit: Some(50),
            auto_widen: None,
        }
    }
    #[test]
    fn query_target_and_effective_profile_bind_cursor_but_source_subset_and_token_do_not() {
        let original = input();
        let mut profile = quality::profile::builtin_any_profile();
        let binding = source_search_binding(&original, Some(&profile)).unwrap();
        let mut continued = original.clone();
        continued.source_ids = Some(vec!["a".into()]);
        continued.continuations = Some(vec![SourceSearchContinuationInput {
            source_id: "a".into(),
            cursor: "opaque".into(),
        }]);
        assert_eq!(
            binding,
            source_search_binding(&continued, Some(&profile)).unwrap()
        );
        profile.created_at = "another request's fallback timestamp".into();
        profile.updated_at = profile.created_at.clone();
        assert_eq!(
            binding,
            source_search_binding(&continued, Some(&profile)).unwrap()
        );
        continued.movie_id = Some("foreign-or-different-target".into());
        assert_ne!(
            binding,
            source_search_binding(&continued, Some(&profile)).unwrap()
        );
        continued = original.clone();
        continued.query = "different".into();
        assert_ne!(
            binding,
            source_search_binding(&continued, Some(&profile)).unwrap()
        );
        profile.min_seeders += 1;
        assert_ne!(
            binding,
            source_search_binding(&original, Some(&profile)).unwrap()
        );
    }
}
