//! Library Entity
//!
//! This module contains the Library entity with macro-generated relations.
//! Relations use DataLoader batching to avoid N+1 queries.

use crate::graphql::entities::*;
use async_graphql::SimpleObject;
use graphql_orm::{GraphQLEntity, GraphQLOperations, GraphQLRelations};
use serde::{Deserialize, Serialize};

use super::album::Album;
use super::artist::Artist;
use super::audiobook::Audiobook;
use super::collection::Collection;
use super::media_file::MediaFile;
use super::movie::Movie;
use super::show::Show;

/// Library entity representing a media library.
///
/// Relations (Shows, Movies, Artists, etc.) are automatically generated
/// by the GraphQLRelations macro and use DataLoader for N+1 prevention.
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
#[graphql_entity(table = "libraries", plural = "Libraries", default_sort = "name")]
pub struct Library {
    #[graphql(name = "id")]
    #[primary_key]
    #[filterable(type = "string")]
    #[sortable]
    pub id: String,

    #[graphql(name = "userId")]
    #[filterable(type = "string")]
    #[graphql_orm(write_policy = "owner.id")]
    pub user_id: String,

    #[graphql(name = "name")]
    #[filterable(type = "string")]
    #[sortable]
    pub name: String,

    #[graphql(name = "path")]
    #[filterable(type = "string")]
    #[graphql_orm(write_policy = "admin.write")]
    pub path: String,

    #[graphql(name = "libraryType")]
    #[filterable(type = "string")]
    #[sortable]
    pub library_type: String,

    #[graphql(name = "icon")]
    pub icon: Option<String>,

    #[graphql(name = "color")]
    pub color: Option<String>,

    #[graphql(name = "autoScan")]
    #[filterable(type = "boolean")]
    pub auto_scan: bool,

    #[graphql(name = "autoOrganize")]
    #[filterable(type = "boolean")]
    pub auto_organize: bool,

    /// After each scan, settle byte-identical duplicates by moving the copy no title plays to the
    /// library's recoverable trash. Pairs both played by titles are left for a person.
    ///
    /// Generic writes may keep it or turn it off; newly turning it on takes an administrator's
    /// verification through `enableLibraryAutoResolveDuplicates` (design.md Q168).
    #[graphql(name = "autoResolveDuplicates")]
    #[graphql_orm(write_policy = "library.auto_resolve")]
    pub auto_resolve_duplicates: Option<bool>,

    #[graphql(name = "namingPattern")]
    #[filterable(type = "string")]
    pub naming_pattern: String,

    #[graphql(name = "scanIntervalMinutes")]
    #[filterable(type = "number")]
    pub scan_interval_minutes: i32,

    #[graphql(name = "watchForChanges")]
    #[filterable(type = "boolean")]
    pub watch_for_changes: bool,

    /// What the folder watch is doing (`docs/design.md` Q117): `starting`, `watching`,
    /// `unavailable` (the share cannot be reached; it is retried), `failed` (the folder cannot be
    /// watched; `watchDetail` says why), or empty while the library is not watched. Written by the
    /// watch itself.
    #[graphql(name = "watchStatus")]
    #[graphql_orm(write_policy = "admin.write")]
    pub watch_status: Option<String>,

    /// Why the watch is in that state, in words a person can act on.
    #[graphql(name = "watchDetail")]
    #[graphql_orm(write_policy = "admin.write")]
    pub watch_detail: Option<String>,

    /// When the watch entered its current state.
    #[graphql(name = "watchStatusSince")]
    #[graphql_orm(write_policy = "admin.write")]
    pub watch_status_since: Option<String>,

    #[graphql(name = "scanning")]
    #[filterable(type = "boolean")]
    pub scanning: bool,

    #[graphql(name = "lastScannedAt")]
    #[filterable(type = "date")]
    #[sortable]
    pub last_scanned_at: Option<String>,

    /// Primary quality profile for this library (docs/tier1-features-plan.md
    /// §2). Resolution precedence: per-entity override (Show/Movie/Album/
    /// Audiobook) > this field > seeded default profile.
    #[graphql(name = "qualityProfileId")]
    #[filterable(type = "string")]
    pub quality_profile_id: Option<String>,

    /// The disk or share this library's folder is on, with its free space (`docs/design.md`
    /// Q146). Set by the capacity job; libraries on one share point at the same volume.
    #[graphql(name = "storageVolumeId")]
    #[filterable(type = "string")]
    #[graphql_orm(write_policy = "admin.write")]
    pub storage_volume_id: Option<String>,

    #[graphql(name = "createdAt")]
    #[filterable(type = "date")]
    #[sortable]
    pub created_at: String,

    #[graphql(name = "updatedAt")]
    #[filterable(type = "date")]
    #[sortable]
    pub updated_at: String,

    // ========================================================================
    // Relations - These generate ComplexObject resolvers via GraphQLRelations
    // ========================================================================
    //
    // Each relation:
    // - Exposes a GraphQL field with Where/OrderBy/Page args
    // - Uses DataLoader for batching when no args provided (N+1 free)
    // - Falls back to direct SQL query when args provided (full filter support)
    /// Shows in this library
    #[graphql(skip)]
    #[serde(skip)]
    #[skip_db]
    #[relation(target = "Show", to = "library_id", multiple)]
    pub shows: Vec<Show>,

    /// Movies in this library
    #[graphql(skip)]
    #[serde(skip)]
    #[skip_db]
    #[relation(target = "Movie", to = "library_id", multiple)]
    pub movies: Vec<Movie>,

    /// Collections in this library
    #[graphql(skip)]
    #[serde(skip)]
    #[skip_db]
    #[relation(target = "Collection", to = "library_id", multiple)]
    pub collections: Vec<Collection>,

    /// Albums in this library
    #[graphql(skip)]
    #[serde(skip)]
    #[skip_db]
    #[relation(target = "Album", to = "library_id", multiple)]
    pub albums: Vec<Album>,

    /// Audiobooks in this library
    #[graphql(skip)]
    #[serde(skip)]
    #[skip_db]
    #[relation(target = "Audiobook", to = "library_id", multiple)]
    pub audiobooks: Vec<Audiobook>,

    /// Media files in this library
    #[graphql(skip)]
    #[serde(skip)]
    #[skip_db]
    #[relation(target = "MediaFile", to = "library_id", multiple)]
    pub media_files: Vec<MediaFile>,

    // Query relations do not add physical FKs or change existing delete behavior.
    #[graphql(skip)]
    #[serde(skip)]
    #[skip_db]
    #[relation(
        target = "Artist",
        from = "id",
        to = "library_id",
        multiple,
        emit_fk = false
    )]
    pub artists: Vec<Artist>,

    #[graphql(skip)]
    #[serde(skip)]
    #[skip_db]
    #[relation(
        target = "LibraryScanRun",
        from = "id",
        to = "library_id",
        multiple,
        emit_fk = false
    )]
    pub scan_runs: Vec<LibraryScanRun>,

    #[graphql(skip)]
    #[serde(skip)]
    #[skip_db]
    #[relation(
        target = "LibraryScanIssue",
        from = "id",
        to = "library_id",
        multiple,
        emit_fk = false
    )]
    pub scan_issues: Vec<LibraryScanIssue>,

    #[graphql(skip)]
    #[serde(skip)]
    #[skip_db]
    #[relation(
        target = "RssFeed",
        from = "id",
        to = "library_id",
        multiple,
        emit_fk = false
    )]
    pub rss_feeds: Vec<RssFeed>,

    #[graphql(skip)]
    #[serde(skip)]
    #[skip_db]
    #[relation(
        target = "QualityProfile",
        from = "quality_profile_id",
        to = "id",
        on_delete = "set_null",
        emit_fk = false
    )]
    pub quality_profile: Option<Box<QualityProfile>>,

    #[graphql(skip)]
    #[serde(skip)]
    #[skip_db]
    #[relation(
        target = "StorageVolume",
        from = "storage_volume_id",
        to = "id",
        on_delete = "set_null",
        emit_fk = false
    )]
    pub storage_volume: Option<Box<StorageVolume>>,
}

#[derive(Default)]
pub struct LibraryCustomOperations;

// Custom operations (ScanLibrary, ConsolidateLibrary, etc.) can be added here
// as an #[Object] impl on LibraryCustomOperations when needed.
