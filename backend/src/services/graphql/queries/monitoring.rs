//! `automaticDownloadScope`: what the scheduler would hunt if automatic downloads were on now
//! (`jobs::monitoring::preview_scope`, design.md Q177). Read-only: it writes no `wanted` flag,
//! searches no source and grabs nothing. Admin-only, because it spans every library.

use async_graphql::{Context, Enum, InputObject, Object, SimpleObject};

use crate::db::Database;
use crate::jobs::monitoring::{self, ScopeLibrary, ScopePreview, ScopeTitle, TitleKind, TitleRef};
use crate::services::graphql::auth::AuthExt;
use crate::services::graphql::entities::AutoDownloadMode;

/// The kind of a monitored title.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Enum)]
#[graphql(name = "MonitoredTitleKind")]
pub enum MonitoredTitleKindGql {
    #[graphql(name = "SHOW")]
    Show,
    #[graphql(name = "MOVIE")]
    Movie,
    #[graphql(name = "ALBUM")]
    Album,
    #[graphql(name = "AUDIOBOOK")]
    Audiobook,
}

impl From<MonitoredTitleKindGql> for TitleKind {
    fn from(kind: MonitoredTitleKindGql) -> Self {
        match kind {
            MonitoredTitleKindGql::Show => Self::Show,
            MonitoredTitleKindGql::Movie => Self::Movie,
            MonitoredTitleKindGql::Album => Self::Album,
            MonitoredTitleKindGql::Audiobook => Self::Audiobook,
        }
    }
}

impl From<TitleKind> for MonitoredTitleKindGql {
    fn from(kind: TitleKind) -> Self {
        match kind {
            TitleKind::Show => Self::Show,
            TitleKind::Movie => Self::Movie,
            TitleKind::Album => Self::Album,
            TitleKind::Audiobook => Self::Audiobook,
        }
    }
}

/// One title, by kind and id.
#[derive(Debug, Clone, InputObject)]
#[graphql(name = "MonitoredTitleInput")]
#[graphql(rename_fields = "camelCase")]
pub struct MonitoredTitleInput {
    pub kind: MonitoredTitleKindGql,
    pub id: String,
}

impl From<&MonitoredTitleInput> for TitleRef {
    fn from(input: &MonitoredTitleInput) -> Self {
        Self {
            kind: input.kind.into(),
            id: input.id.clone(),
        }
    }
}

pub(crate) fn title_refs(inputs: &[MonitoredTitleInput]) -> Vec<TitleRef> {
    inputs.iter().map(TitleRef::from).collect()
}

/// One monitored title in the scope.
#[derive(Debug, Clone, SimpleObject)]
#[graphql(name = "AutomaticDownloadScopeTitle")]
#[graphql(rename_fields = "camelCase")]
pub struct AutomaticDownloadScopeTitle {
    pub kind: MonitoredTitleKindGql,
    pub id: String,
    pub name: String,
    pub library_id: String,
    /// The title's monitoring choice; movies that are monitored and wanted say `WANTED`.
    pub mode: AutoDownloadMode,
    /// When a `FUTURE` show was enrolled: episodes airing from then on are hunted.
    pub monitor_from: Option<String>,
    /// Items the next pass would search for.
    pub targets: i32,
    /// Seasons of those episodes (shows only).
    pub seasons: Vec<i32>,
    /// Selected but ignored, so never searched.
    pub ignored: i32,
    /// Selected but not out yet: searched once they air or are released.
    pub upcoming: i32,
    /// Selected and out, but a download is already in flight.
    pub in_flight: i32,
    /// Most the targets could take, from the quality profile's maximum size (null: no maximum).
    pub max_bytes: Option<i64>,
    /// Least, from the profile's minimum size (null: no minimum).
    pub min_bytes: Option<i64>,
    /// Left out at the reviewer's request; turned off when the scope is confirmed.
    pub excluded: bool,
}

impl From<ScopeTitle> for AutomaticDownloadScopeTitle {
    fn from(title: ScopeTitle) -> Self {
        Self {
            kind: title.title.kind.into(),
            id: title.title.id,
            name: title.name,
            library_id: title.library_id,
            mode: title.mode,
            monitor_from: title.monitor_from,
            targets: title.targets as i32,
            seasons: title.seasons,
            ignored: title.ignored as i32,
            upcoming: title.upcoming as i32,
            in_flight: title.in_flight as i32,
            max_bytes: title.max_bytes,
            min_bytes: title.min_bytes,
            excluded: title.excluded,
        }
    }
}

/// One library's share of the scope (excluded titles left out).
#[derive(Debug, Clone, SimpleObject)]
#[graphql(name = "AutomaticDownloadScopeLibrary")]
#[graphql(rename_fields = "camelCase")]
pub struct AutomaticDownloadScopeLibrary {
    pub id: String,
    pub name: String,
    pub titles: i32,
    pub targets: i32,
    pub max_bytes: Option<i64>,
    /// Targets whose quality profile states no maximum size.
    pub unsized_targets: i32,
}

impl From<ScopeLibrary> for AutomaticDownloadScopeLibrary {
    fn from(library: ScopeLibrary) -> Self {
        Self {
            id: library.id,
            name: library.name,
            titles: library.titles as i32,
            targets: library.targets as i32,
            max_bytes: library.max_bytes,
            unsized_targets: library.unsized_targets as i32,
        }
    }
}

/// What the scheduler would hunt if automatic downloads were on now.
#[derive(Debug, Clone, SimpleObject)]
#[graphql(name = "AutomaticDownloadScope")]
#[graphql(rename_fields = "camelCase")]
pub struct AutomaticDownloadScope {
    /// Whether automatic downloads are on already.
    pub enabled: bool,
    pub libraries: Vec<AutomaticDownloadScopeLibrary>,
    pub titles: Vec<AutomaticDownloadScopeTitle>,
    pub targets: i32,
    pub max_bytes: Option<i64>,
    pub unsized_targets: i32,
    pub upcoming: i32,
    pub ignored: i32,
    pub in_flight: i32,
    /// Titles with missing items that are not monitored, and their items: never searched.
    pub unmonitored_titles: i32,
    pub unmonitored_items: i32,
    pub sources_enabled: i32,
    pub sources_disabled: i32,
    /// Identifies this exact scope; `confirmAutomaticDownloadScope` must present it back.
    pub token: String,
}

impl From<ScopePreview> for AutomaticDownloadScope {
    fn from(preview: ScopePreview) -> Self {
        Self {
            enabled: preview.enabled,
            libraries: preview.libraries.into_iter().map(Into::into).collect(),
            titles: preview.titles.into_iter().map(Into::into).collect(),
            targets: preview.targets as i32,
            max_bytes: preview.max_bytes,
            unsized_targets: preview.unsized_targets as i32,
            upcoming: preview.upcoming as i32,
            ignored: preview.ignored as i32,
            in_flight: preview.in_flight as i32,
            unmonitored_titles: preview.unmonitored_titles as i32,
            unmonitored_items: preview.unmonitored_items as i32,
            sources_enabled: preview.sources_enabled as i32,
            sources_disabled: preview.sources_disabled as i32,
            token: preview.token,
        }
    }
}

#[derive(Default)]
pub struct MonitoringQueries;

#[graphql_orm::graphql_orm_root_fields]
#[Object]
impl MonitoringQueries {
    /// What automatic downloads would search for right now, with `excludeTitles` left out. Uses the
    /// scheduler's own eligibility rules and changes nothing. Admin-only.
    #[graphql(name = "automaticDownloadScope")]
    async fn automatic_download_scope(
        &self,
        ctx: &Context<'_>,
        #[graphql(name = "excludeTitles")] exclude_titles: Option<Vec<MonitoredTitleInput>>,
    ) -> async_graphql::Result<AutomaticDownloadScope> {
        ctx.require_admin()?;
        let db = ctx.data::<Database>()?;
        let preview = monitoring::preview_scope(
            db,
            &title_refs(exclude_titles.as_deref().unwrap_or_default()),
            chrono::Utc::now(),
        )
        .await
        .map_err(|error| async_graphql::Error::new(error.to_string()))?;
        Ok(preview.into())
    }
}
