//! Acquisition readiness: whether a request for a title can really be downloaded, and what a
//! search for it truly did (design.md Q171).
//!
//! - **Readiness** ([`gather`]) checks, for one kind of media and optionally one title: the
//!   scheduler (`auto_download.enabled`), the sources that can search that kind (with credentials
//!   that are missing or unreadable, named by key only, never by value), the download client, the
//!   download folder (local or on a saved share), the session folder, the download disk's free
//!   space and the quality profile that applies. Each check says what is wrong and where to fix
//!   it. Reading readiness changes nothing: local folders are inspected with `faccessat` as the
//!   account Librarian runs as, a share folder is only looked up, and the client's own probe of
//!   the download folder is reported as it stands.
//! - **Outcomes** ([`classify_outcome`]) turn a search's summary into one state: queued,
//!   scheduled, waiting for release, filtered, unavailable, blocked, failed or nothing missing,
//!   and whether the scheduler will search again. A search that found nothing never reads as a
//!   promise when automatic downloads are off or no source can search.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_graphql::{Enum, SimpleObject};
use graphql_orm::graphql::filters::{BoolFilter, StringFilter};

use crate::db::Database;
use crate::graphql::entities::{
    Album, AlbumWhereInput, Audiobook, AudiobookWhereInput, Library, LibraryWhereInput, Movie,
    MovieWhereInput, RssFeed, RssFeedWhereInput, Show, ShowWhereInput, Source, StorageVolume,
    StorageVolumeWhereInput,
};
use crate::jobs::auto_download::AutoDownloadRunSummary;
use crate::jobs::auto_settings::AutoDownloadSettings;
use crate::services::ServicesManager;
use crate::services::library_storage::{StorageErrorKind, StorageLocation, is_smb_uri};
use crate::services::sources::Source as _;
use crate::services::sources::manager::SourcesManager;
use crate::services::sources::{QueryType, SourceQuery};
use crate::services::storage_capacity::{Level, human_bytes};
use crate::services::torrent::service::ClientFolders;

/// Where each kind of problem is fixed in the app.
pub const FIX_DOWNLOADS: &str = "/settings/downloads";
pub const FIX_SOURCES: &str = "/settings/sources";
pub const FIX_SHARES: &str = "/settings/network-shares";
pub const FIX_QUALITY: &str = "/settings/quality";

// ===========================================================================
// Public shapes
// ===========================================================================

/// The kind of media a request is for, which decides the sources that can search for it.
#[derive(Enum, Copy, Clone, Debug, PartialEq, Eq)]
#[graphql(name = "AcquisitionKind")]
pub enum AcquisitionKind {
    Tv,
    Movie,
    Music,
    Audiobook,
}

impl AcquisitionKind {
    /// From a `Library.libraryType`.
    pub fn from_library_type(library_type: &str) -> Option<Self> {
        match library_type.trim().to_ascii_lowercase().as_str() {
            "tv" | "show" | "shows" => Some(Self::Tv),
            "movie" | "movies" => Some(Self::Movie),
            "music" | "album" | "albums" => Some(Self::Music),
            "audiobook" | "audiobooks" => Some(Self::Audiobook),
            _ => None,
        }
    }

    fn query_type(self) -> QueryType {
        match self {
            Self::Tv => QueryType::TvSearch,
            Self::Movie => QueryType::MovieSearch,
            Self::Music => QueryType::MusicSearch,
            Self::Audiobook => QueryType::BookSearch,
        }
    }

    /// As a person says it: "search for TV".
    pub fn noun(self) -> &'static str {
        match self {
            Self::Tv => "TV",
            Self::Movie => "movies",
            Self::Music => "music",
            Self::Audiobook => "audiobooks",
        }
    }
}

/// What part of acquisition a check is about.
#[derive(Enum, Copy, Clone, Debug, PartialEq, Eq)]
#[graphql(name = "AcquisitionReadinessArea")]
pub enum ReadinessArea {
    Scheduler,
    Sources,
    /// News servers that download what Usenet indexers find (Q172).
    NewsServer,
    Client,
    DownloadFolder,
    SessionFolder,
    Space,
    QualityProfile,
}

/// How a check stands. `Blocked` means a request cannot be downloaded until it is fixed.
#[derive(Enum, Copy, Clone, Debug, PartialEq, Eq)]
#[graphql(name = "AcquisitionReadinessLevel")]
pub enum ReadinessLevel {
    Ready,
    Warning,
    Blocked,
}

/// One finding, with where to fix it. Never carries a credential value.
#[derive(SimpleObject, Clone, Debug, PartialEq, Eq)]
#[graphql(name = "AcquisitionReadinessCheck", rename_fields = "camelCase")]
pub struct ReadinessCheck {
    pub area: ReadinessArea,
    pub level: ReadinessLevel,
    pub title: String,
    pub detail: Option<String>,
    /// An app path that fixes it (`/settings/sources`), when there is one.
    pub fix_path: Option<String>,
    pub fix_label: Option<String>,
}

impl ReadinessCheck {
    fn new(area: ReadinessArea, level: ReadinessLevel, title: impl Into<String>) -> Self {
        Self {
            area,
            level,
            title: title.into(),
            detail: None,
            fix_path: None,
            fix_label: None,
        }
    }

    fn with_detail(mut self, detail: impl Into<String>) -> Self {
        self.detail = Some(detail.into());
        self
    }

    fn with_fix(mut self, path: &str, label: &str) -> Self {
        self.fix_path = Some(path.to_string());
        self.fix_label = Some(label.to_string());
        self
    }

    pub fn is_blocking(&self) -> bool {
        self.level == ReadinessLevel::Blocked
    }
}

/// Everything a request depends on, for one kind of media and optionally one title.
#[derive(SimpleObject, Clone, Debug)]
#[graphql(name = "AcquisitionReadiness", rename_fields = "camelCase")]
pub struct AcquisitionReadiness {
    /// Nothing is blocked: a release that is found can be downloaded.
    pub ready: bool,
    /// Automatic downloads are on, so what is not found now is searched again.
    pub scheduler_enabled: bool,
    /// Sources that can search for this kind now.
    pub usable_sources: i32,
    /// Enabled RSS feeds, which the scheduler reads whether or not a source can search.
    pub watched_feeds: i32,
    /// The quality profile that applies, when a library or title was named.
    pub quality_profile: Option<String>,
    /// A folder Librarian can write to, offered when the download folder is unusable.
    pub suggested_download_dir: Option<String>,
    pub checks: Vec<ReadinessCheck>,
}

impl AcquisitionReadiness {
    pub fn blockers(&self) -> Vec<ReadinessCheck> {
        self.checks
            .iter()
            .filter(|check| check.is_blocking())
            .cloned()
            .collect()
    }
}

// ===========================================================================
// Folders
// ===========================================================================

/// What a download or session folder looks like to the account Librarian runs as.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FolderState {
    /// Exists and can be written.
    Writable,
    /// Does not exist yet; the nearest existing parent can be written, so it will be made.
    WillBeCreated { parent: PathBuf },
    /// Does not exist and cannot be made: no parent exists or the nearest one is not writable.
    Missing { nearest: Option<PathBuf> },
    /// The path names a file.
    NotAFolder,
    /// On a read-only file system.
    ReadOnly,
    /// Exists, but this account may not write to it.
    NotWritable { reason: String },
    /// A share folder that answered.
    ShareReachable,
    /// The share did not answer: offline, not a broken setting.
    ShareOffline { reason: String },
    /// The share answered but the folder is not there (or the share is not): a bad path.
    ShareMissing { reason: String },
    /// The share answered and refused access.
    ShareDenied { reason: String },
    /// Not a path Librarian can use (an unparsable share address).
    Invalid { reason: String },
}

impl FolderState {
    pub fn usable(&self) -> bool {
        matches!(
            self,
            Self::Writable | Self::WillBeCreated { .. } | Self::ShareReachable
        )
    }
}

/// Whether the account Librarian runs as may write into `path` (an existing folder). Uses the
/// effective ids, so it answers for the service, not for whoever started it.
#[cfg(unix)]
fn write_access(path: &Path) -> std::io::Result<()> {
    use std::os::unix::ffi::OsStrExt;
    let c_path = std::ffi::CString::new(path.as_os_str().as_bytes())
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidInput, error))?;
    // SAFETY: `c_path` is a valid NUL-terminated string that outlives the call.
    let result = unsafe {
        libc::faccessat(
            libc::AT_FDCWD,
            c_path.as_ptr(),
            libc::W_OK | libc::X_OK,
            libc::AT_EACCESS,
        )
    };
    if result == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

#[cfg(not(unix))]
fn write_access(path: &Path) -> std::io::Result<()> {
    let metadata = std::fs::metadata(path)?;
    if metadata.permissions().readonly() {
        Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied))
    } else {
        Ok(())
    }
}

fn access_state(error: std::io::Error) -> FolderState {
    #[cfg(unix)]
    if error.raw_os_error() == Some(libc::EROFS) {
        return FolderState::ReadOnly;
    }
    FolderState::NotWritable {
        reason: error.to_string(),
    }
}

/// Inspect a local folder without writing anything.
pub fn inspect_local_folder(path: &Path) -> FolderState {
    match std::fs::metadata(path) {
        Ok(metadata) if !metadata.is_dir() => FolderState::NotAFolder,
        Ok(_) => match write_access(path) {
            Ok(()) => FolderState::Writable,
            Err(error) => access_state(error),
        },
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            // The nearest parent that exists decides whether the client can make it.
            let mut nearest = path.parent();
            while let Some(parent) = nearest {
                let candidate = if parent.as_os_str().is_empty() {
                    Path::new(".")
                } else {
                    parent
                };
                match std::fs::metadata(candidate) {
                    Ok(metadata) if metadata.is_dir() => {
                        return match write_access(candidate) {
                            Ok(()) => FolderState::WillBeCreated {
                                parent: candidate.to_path_buf(),
                            },
                            Err(_) => FolderState::Missing {
                                nearest: Some(candidate.to_path_buf()),
                            },
                        };
                    }
                    Ok(_) => return FolderState::NotAFolder,
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                        nearest = parent.parent();
                    }
                    Err(error) => return access_state(error),
                }
            }
            FolderState::Missing { nearest: None }
        }
        Err(error) => access_state(error),
    }
}

/// Inspect a download or session folder, local or on a saved share, without writing anything.
pub async fn inspect_folder(path: &str) -> FolderState {
    if !is_smb_uri(path) {
        return inspect_local_folder(Path::new(path));
    }
    if let Err(error) = StorageLocation::parse(path) {
        return FolderState::Invalid {
            reason: error.to_string(),
        };
    }
    match crate::services::library_storage::library_storage()
        .stat(path)
        .await
    {
        Ok(_) => FolderState::ShareReachable,
        Err(error) => share_error_state(error.kind(), error.to_string()),
    }
}

/// An offline share is not a bad path: the first waits, the second needs fixing.
pub fn share_error_state(kind: StorageErrorKind, reason: String) -> FolderState {
    match kind {
        StorageErrorKind::NotFound => FolderState::ShareMissing { reason },
        StorageErrorKind::PermissionDenied => FolderState::ShareDenied { reason },
        StorageErrorKind::Unavailable => FolderState::ShareOffline { reason },
        _ if looks_unreachable(&reason) => FolderState::ShareOffline { reason },
        _ => FolderState::ShareMissing { reason },
    }
}

fn looks_unreachable(message: &str) -> bool {
    let message = message.to_ascii_lowercase();
    [
        "could not reach",
        "not connected",
        "does not resolve",
        "unavailable",
        "timed out",
        "connection",
    ]
    .iter()
    .any(|needle| message.contains(needle))
}

#[cfg(unix)]
fn service_identity() -> String {
    // SAFETY: geteuid has no preconditions and cannot fail.
    let uid = unsafe { libc::geteuid() };
    match std::env::var("USER") {
        Ok(name) if !name.is_empty() => format!("{name} (uid {uid})"),
        _ => format!("uid {uid}"),
    }
}

#[cfg(not(unix))]
fn service_identity() -> String {
    std::env::var("USERNAME").unwrap_or_else(|_| "the service account".to_string())
}

/// The download folder's check. `client_problem` is what the running client found when it last
/// probed the folder (it probes again before the next download, so a repaired folder is used).
pub fn download_folder_check(
    path: &str,
    state: &FolderState,
    client_problem: Option<&str>,
    suggestion: Option<&str>,
) -> ReadinessCheck {
    use ReadinessArea::DownloadFolder as Area;
    use ReadinessLevel::{Blocked, Ready};
    let suggest = |text: String| match suggestion {
        Some(folder) => format!("{text} Choose a folder Librarian can write to, such as {folder}."),
        None => format!("{text} Choose a folder Librarian can write to."),
    };
    let check = match state {
        FolderState::Writable | FolderState::ShareReachable => match client_problem {
            Some(_) => ReadinessCheck::new(Area, Ready, "Download folder is usable again").with_detail(
                format!(
                    "{path} could not be used when the client started; it is checked again before the next download."
                ),
            ),
            None => ReadinessCheck::new(Area, Ready, "Download folder is writable").with_detail(path),
        },
        FolderState::WillBeCreated { .. } => {
            ReadinessCheck::new(Area, Ready, "Download folder will be created")
                .with_detail(format!("{path} does not exist yet; it is made for the first download."))
        }
        FolderState::Missing { nearest } => ReadinessCheck::new(
            Area,
            Blocked,
            "Download folder does not exist and cannot be created",
        )
        .with_detail(suggest(match nearest {
            Some(parent) => format!(
                "{path} is missing and {} cannot write to {}.",
                service_identity(),
                parent.display()
            ),
            None => format!("{path} is missing and none of its parent folders exist."),
        }))
        .with_fix(FIX_DOWNLOADS, "Choose a download folder"),
        FolderState::NotAFolder => {
            ReadinessCheck::new(Area, Blocked, "Download folder is a file, not a folder")
                .with_detail(suggest(format!("{path} is a file.")))
                .with_fix(FIX_DOWNLOADS, "Choose a download folder")
        }
        FolderState::ReadOnly => {
            ReadinessCheck::new(Area, Blocked, "Download folder is on a read-only disk")
                .with_detail(suggest(format!("{path} cannot be written to.")))
                .with_fix(FIX_DOWNLOADS, "Choose a download folder")
        }
        FolderState::NotWritable { reason } => ReadinessCheck::new(
            Area,
            Blocked,
            "Librarian cannot write to the download folder",
        )
        .with_detail(suggest(format!(
            "{path}: {reason}. Librarian runs as {}; give it write access.",
            service_identity()
        )))
        .with_fix(FIX_DOWNLOADS, "Choose a download folder"),
        FolderState::ShareOffline { reason } => ReadinessCheck::new(
            Area,
            Blocked,
            "Download share is offline",
        )
        .with_detail(format!(
            "{path} cannot be reached now ({reason}). The setting is kept; downloads wait and resume when the share is back."
        ))
        .with_fix(FIX_SHARES, "Check network shares"),
        FolderState::ShareMissing { reason } => ReadinessCheck::new(
            Area,
            Blocked,
            "Download folder is not on the share",
        )
        .with_detail(suggest(format!("The share answered, but {path} was not found ({reason}).")))
        .with_fix(FIX_DOWNLOADS, "Choose a download folder"),
        FolderState::ShareDenied { reason } => ReadinessCheck::new(
            Area,
            Blocked,
            "The share refused access to the download folder",
        )
        .with_detail(format!("{path}: {reason}. Check the saved sign-in's permissions on the share."))
        .with_fix(FIX_SHARES, "Check network shares"),
        FolderState::Invalid { reason } => {
            ReadinessCheck::new(Area, Blocked, "Download folder is not a valid location")
                .with_detail(suggest(format!("{path}: {reason}.")))
                .with_fix(FIX_DOWNLOADS, "Choose a download folder")
        }
    };
    // The client's own probe found a problem the inspection cannot see (a probe write failed).
    match (state.usable(), client_problem) {
        (true, Some(problem))
            if !matches!(state, FolderState::Writable | FolderState::ShareReachable) =>
        {
            ReadinessCheck::new(Area, Blocked, "Download folder could not be used")
                .with_detail(problem.to_string())
                .with_fix(FIX_DOWNLOADS, "Choose a download folder")
        }
        _ => check,
    }
}

/// The session folder's check: resume state that does not survive a restart is a warning, not a
/// blocker, since downloads still work.
pub fn session_folder_check(
    configured: &str,
    state: &FolderState,
    client_problem: Option<&str>,
) -> ReadinessCheck {
    use ReadinessArea::SessionFolder as Area;
    if let Some(problem) = client_problem {
        return ReadinessCheck::new(
            Area,
            ReadinessLevel::Warning,
            "Download progress is not kept",
        )
        .with_detail(problem.to_string())
        .with_fix(FIX_DOWNLOADS, "Fix the session folder");
    }
    if is_smb_uri(configured) {
        return ReadinessCheck::new(
            Area,
            ReadinessLevel::Warning,
            "Session folder must be on this server",
        )
        .with_detail(format!(
            "{configured} is on a share; the client keeps its resume state in a local folder only."
        ))
        .with_fix(FIX_DOWNLOADS, "Fix the session folder");
    }
    if state.usable() {
        return ReadinessCheck::new(Area, ReadinessLevel::Ready, "Download progress is kept")
            .with_detail(configured.to_string());
    }
    ReadinessCheck::new(
        Area,
        ReadinessLevel::Warning,
        "Session folder cannot be written",
    )
    .with_detail(format!(
        "{configured} is not writable by {}. After the next restart the client would keep its resume state in a temporary folder.",
        service_identity()
    ))
    .with_fix(FIX_DOWNLOADS, "Fix the session folder")
}

/// Folders Librarian could use instead, best first: the install's default (`DOWNLOADS_PATH`,
/// `./data/downloads`), then `downloads` beside the database.
pub fn default_download_candidates() -> Vec<PathBuf> {
    let mut out = Vec::new();
    let configured_default = std::env::var("DOWNLOADS_PATH")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| "./data/downloads".to_string());
    out.push(PathBuf::from(configured_default));
    if let Ok(database) = std::env::var("DATABASE_PATH")
        && let Some(parent) = Path::new(database.trim_start_matches("sqlite://")).parent()
        && !parent.as_os_str().is_empty()
    {
        out.push(parent.join("downloads"));
    }
    out
}

/// The first candidate that is not `current` and that Librarian can use, as an absolute path.
pub fn suggest_download_dir(current: &str, candidates: &[PathBuf]) -> Option<String> {
    candidates
        .iter()
        .map(|candidate| std::path::absolute(candidate).unwrap_or_else(|_| candidate.clone()))
        .filter(|candidate| candidate.to_string_lossy() != current)
        .find(|candidate| inspect_local_folder(candidate).usable())
        .map(|candidate| candidate.to_string_lossy().into_owned())
}

/// The download disk's free space, from the stored reading (Q146).
pub fn space_check(level: Option<Level>, available: Option<u64>, label: &str) -> ReadinessCheck {
    use ReadinessArea::Space as Area;
    let available_text = available.map(human_bytes);
    match level {
        None => ReadinessCheck::new(Area, ReadinessLevel::Ready, "Free space not measured yet")
            .with_detail("It is read every few minutes."),
        Some(Level::Critical) => ReadinessCheck::new(
            Area,
            ReadinessLevel::Warning,
            "Download disk is critically low",
        )
        .with_detail(format!(
            "{} free on {label}. Releases that would not fit are not downloaded.",
            available_text.unwrap_or_else(|| "Little".to_string())
        ))
        .with_fix(FIX_DOWNLOADS, "See free space"),
        Some(Level::Warning) => ReadinessCheck::new(
            Area,
            ReadinessLevel::Warning,
            "Download disk is low on space",
        )
        .with_detail(format!(
            "{} free on {label}.",
            available_text.unwrap_or_else(|| "Little".to_string())
        ))
        .with_fix(FIX_DOWNLOADS, "See free space"),
        Some(Level::Normal) => {
            let check = ReadinessCheck::new(Area, ReadinessLevel::Ready, "Enough free space");
            match available_text {
                Some(text) => check.with_detail(format!("{text} free on {label}.")),
                None => check,
            }
        }
    }
}

// ===========================================================================
// Scheduler, client, sources, profile
// ===========================================================================

pub fn scheduler_check(settings: &AutoDownloadSettings) -> ReadinessCheck {
    if settings.enabled {
        ReadinessCheck::new(
            ReadinessArea::Scheduler,
            ReadinessLevel::Ready,
            "Automatic downloads are on",
        )
        .with_detail(format!(
            "Everything wanted is searched every {} minutes, and new episodes soon after they air.",
            settings.interval_minutes
        ))
    } else {
        ReadinessCheck::new(
            ReadinessArea::Scheduler,
            ReadinessLevel::Warning,
            "Automatic downloads are off",
        )
        .with_detail("A search runs only when you start one; nothing is searched again on its own.")
        .with_fix(FIX_DOWNLOADS, "Turn on automatic downloads")
    }
}

pub fn client_check(running: bool) -> ReadinessCheck {
    if running {
        ReadinessCheck::new(
            ReadinessArea::Client,
            ReadinessLevel::Ready,
            "Download client is running",
        )
    } else {
        ReadinessCheck::new(
            ReadinessArea::Client,
            ReadinessLevel::Blocked,
            "Download client is not running",
        )
        .with_detail("Releases cannot be sent anywhere until it starts. Check the server's log.")
        .with_fix(FIX_DOWNLOADS, "Open download settings")
    }
}

/// What is known about one source, without its credential values.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SourceFacts {
    pub name: String,
    pub enabled: bool,
    /// Loaded by the running sources manager.
    pub loaded: bool,
    /// Can search for the requested kind.
    pub handles_kind: bool,
    /// Names of required credentials that are empty.
    pub missing_credentials: Vec<String>,
    /// The saved credentials could not be decrypted.
    pub unreadable_credentials: bool,
    /// `Source.healthStatus` (`ok`, `failing`, `auth_expired`).
    pub health: Option<String>,
    /// A Usenet indexer: what it finds is downloaded by a news server, not the torrent client.
    pub usenet: bool,
    /// Why the source can search but nothing it finds can be downloaded (a Usenet indexer with
    /// no usable news server).
    pub cannot_download: Option<String>,
}

impl SourceFacts {
    pub fn usable(&self) -> bool {
        self.enabled
            && self.loaded
            && self.handles_kind
            && self.missing_credentials.is_empty()
            && !self.unreadable_credentials
            && self.health.as_deref() != Some("auth_expired")
            && self.cannot_download.is_none()
    }
}

/// What is known about one news server, without its password.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NewsServerFacts {
    pub name: String,
    pub enabled: bool,
    /// Host and port are set.
    pub addressed: bool,
    /// A user name is saved but no password.
    pub missing_password: bool,
    /// The saved password cannot be decrypted with the current key.
    pub unreadable_password: bool,
    /// The last connection test or download failed with this (no secrets).
    pub last_error: Option<String>,
}

impl NewsServerFacts {
    pub fn usable(&self) -> bool {
        self.enabled && self.addressed && !self.missing_password && !self.unreadable_password
    }
}

/// Facts of saved news servers. `reveal` checks that a stored password can be read; its value
/// never leaves this function.
pub fn news_server_facts(
    rows: &[crate::graphql::entities::UsenetServer],
    reveal: Option<&crate::services::sources::encryption::CredentialEncryption>,
) -> Vec<NewsServerFacts> {
    inspect_news_servers(rows, |stored| match reveal {
        Some(encryption) => encryption.reveal(stored).is_err(),
        None => {
            crate::services::sources::encryption::CredentialEncryption::looks_like_envelope(stored)
        }
    })
}

pub(super) fn inspect_news_servers(
    rows: &[crate::graphql::entities::UsenetServer],
    unreadable: impl Fn(&str) -> bool,
) -> Vec<NewsServerFacts> {
    rows.iter()
        .map(|row| {
            let stored = row
                .encrypted_password
                .as_deref()
                .filter(|value| !value.is_empty());
            let has_user = row
                .username
                .as_deref()
                .is_some_and(|user| !user.trim().is_empty());
            let unreadable = stored.is_some_and(&unreadable);
            NewsServerFacts {
                name: row.name.clone(),
                enabled: row.enabled,
                addressed: !row.host.trim().is_empty() && (1..=65535).contains(&row.port),
                missing_password: has_user && stored.is_none(),
                unreadable_password: unreadable,
                last_error: row.last_error.clone().filter(|error| !error.is_empty()),
            }
        })
        .collect()
}

/// The news-server checks, independent of the indexers' (Q172). Only reported when a Usenet
/// indexer that can search this kind is enabled. When no news server is usable, those indexers
/// are marked as unable to download, and the check is blocking only if no other source can
/// search.
pub fn news_server_checks(
    sources: &mut [SourceFacts],
    servers: &[NewsServerFacts],
) -> Vec<ReadinessCheck> {
    let usenet_indexers = sources
        .iter()
        .filter(|fact| fact.usenet && fact.enabled && fact.handles_kind)
        .count();
    if usenet_indexers == 0 {
        return Vec::new();
    }
    let mut checks = Vec::new();
    let usable: Vec<&NewsServerFacts> = servers.iter().filter(|server| server.usable()).collect();
    if usable.is_empty() {
        let why = if servers.iter().any(|server| server.enabled) {
            "no enabled news server has a working sign-in"
        } else {
            "no news server is set up"
        };
        for fact in sources.iter_mut().filter(|fact| fact.usenet) {
            fact.cannot_download = Some(why.to_string());
        }
        let others = sources.iter().any(SourceFacts::usable);
        checks.push(
            ReadinessCheck::new(
                ReadinessArea::NewsServer,
                if others {
                    ReadinessLevel::Warning
                } else {
                    ReadinessLevel::Blocked
                },
                "Usenet releases cannot be downloaded",
            )
            .with_detail(format!(
                "{usenet_indexers} Usenet indexer(s) can search, but {why}."
            ))
            .with_fix(FIX_DOWNLOADS, "Set up a news server"),
        );
    } else {
        let names: Vec<&str> = usable.iter().map(|server| server.name.as_str()).collect();
        checks.push(
            ReadinessCheck::new(
                ReadinessArea::NewsServer,
                ReadinessLevel::Ready,
                format!(
                    "{} news server(s) can download Usenet releases",
                    usable.len()
                ),
            )
            .with_detail(names.join(", ")),
        );
    }
    for server in servers.iter().filter(|server| server.enabled) {
        let warning = if server.unreadable_password {
            Some(format!("{} cannot read its saved password", server.name))
        } else if server.missing_password {
            Some(format!("{} has a user name but no password", server.name))
        } else if !server.addressed {
            Some(format!("{} has no host or port", server.name))
        } else {
            server
                .last_error
                .as_ref()
                .map(|error| format!("{} failed its last check: {error}", server.name))
        };
        if let Some(title) = warning {
            checks.push(
                ReadinessCheck::new(ReadinessArea::NewsServer, ReadinessLevel::Warning, title)
                    .with_fix(FIX_DOWNLOADS, "Open download settings"),
            );
        }
    }
    checks
}

/// The sources' checks: whether any can search for this kind, and each enabled source that
/// cannot because of its sign-in.
///
/// `watched_feeds` is how many RSS feeds are enabled: with no source that can search, those feeds
/// are still read by the scheduler, so a request is not blocked, only limited to what they list.
pub fn source_checks(
    kind: Option<AcquisitionKind>,
    facts: &[SourceFacts],
    watched_feeds: usize,
) -> (usize, Vec<ReadinessCheck>) {
    let noun = kind.map_or("releases", AcquisitionKind::noun);
    let usable: Vec<&SourceFacts> = facts.iter().filter(|fact| fact.usable()).collect();
    let mut checks = Vec::new();
    if usable.is_empty() && watched_feeds > 0 {
        checks.push(
            ReadinessCheck::new(
                ReadinessArea::Sources,
                ReadinessLevel::Warning,
                format!("No source can search for {noun}"),
            )
            .with_detail(format!(
                "Only your {watched_feeds} RSS feed(s) are watched: a search finds nothing, and a release is taken only when a feed lists it while automatic downloads are on."
            ))
            .with_fix(FIX_SOURCES, "Set up a source"),
        );
    } else if usable.is_empty() {
        let enabled = facts.iter().filter(|fact| fact.enabled).count();
        let detail = if enabled == 0 {
            "No source is enabled.".to_string()
        } else {
            format!(
                "{enabled} source(s) are enabled, but none can search for {noun} with working credentials."
            )
        };
        checks.push(
            ReadinessCheck::new(
                ReadinessArea::Sources,
                ReadinessLevel::Blocked,
                format!("No source can search for {noun}"),
            )
            .with_detail(detail)
            .with_fix(FIX_SOURCES, "Set up a source"),
        );
    } else {
        let names: Vec<&str> = usable.iter().map(|fact| fact.name.as_str()).collect();
        checks.push(
            ReadinessCheck::new(
                ReadinessArea::Sources,
                ReadinessLevel::Ready,
                format!("{} source(s) can search for {noun}", usable.len()),
            )
            .with_detail(names.join(", ")),
        );
    }
    for fact in facts
        .iter()
        .filter(|fact| fact.enabled && fact.handles_kind)
    {
        let warning = if fact.unreadable_credentials {
            Some((
                format!("{} cannot read its saved sign-in", fact.name),
                "Enter its credentials again.".to_string(),
            ))
        } else if !fact.missing_credentials.is_empty() {
            Some((
                format!("{} is missing credentials", fact.name),
                format!("Needs: {}.", fact.missing_credentials.join(", ")),
            ))
        } else if let Some(why) = &fact.cannot_download {
            Some((
                format!("{} cannot download what it finds", fact.name),
                format!("It is a Usenet indexer and {why}."),
            ))
        } else if fact.health.as_deref() == Some("auth_expired") {
            Some((
                format!("{} could not sign in", fact.name),
                "Its sign-in was refused at the last check.".to_string(),
            ))
        } else if fact.health.as_deref() == Some("failing") {
            Some((
                format!("{} is failing", fact.name),
                "Its last checks failed; it is still tried.".to_string(),
            ))
        } else {
            None
        };
        if let Some((title, detail)) = warning {
            checks.push(
                ReadinessCheck::new(ReadinessArea::Sources, ReadinessLevel::Warning, title)
                    .with_detail(detail)
                    .with_fix(FIX_SOURCES, "Open sources"),
            );
        }
    }
    (usable.len(), checks)
}

/// Required credential names a source's definition asks for, given how it signs in.
fn required_credentials(
    definition_id: &str,
    present: &std::collections::HashMap<String, String>,
) -> Vec<&'static str> {
    if definition_id == "iptorrents"
        && present
            .get("AuthMethod")
            .is_some_and(|method| method == "cookie")
    {
        return vec!["Cookie"];
    }
    crate::services::sources::definitions::get_definition_info(definition_id)
        .map(|info| info.required_credentials.to_vec())
        .unwrap_or_default()
}

/// Which required credentials are empty, or `None` when the saved ones cannot be read. Values
/// never leave this function.
fn credential_gaps(manager: Option<&SourcesManager>, row: &Source) -> Option<Vec<String>> {
    let plaintext = if row.credentials.is_empty() {
        "{}".to_string()
    } else if row.credentials.starts_with("v2:") {
        manager?
            .encryption()
            .decrypt_envelope(&row.credentials)
            .ok()?
    } else if row.credentials.contains(':') && !row.credentials.trim_start().starts_with('{') {
        manager?
            .encryption()
            .decrypt_legacy_envelope(&row.credentials)
            .ok()?
    } else {
        row.credentials.clone()
    };
    let present: std::collections::HashMap<String, String> =
        serde_json::from_str(&plaintext).unwrap_or_default();
    Some(
        required_credentials(&row.definition_id, &present)
            .into_iter()
            .filter(|key| {
                present
                    .get(*key)
                    .is_none_or(|value| value.trim().is_empty())
            })
            .map(str::to_string)
            .collect(),
    )
}

fn row_handles_kind(row: &Source, kind: Option<AcquisitionKind>) -> bool {
    match kind {
        None => row.supports_search,
        Some(AcquisitionKind::Tv) => row.supports_tv_search || row.supports_search,
        Some(AcquisitionKind::Movie) => row.supports_movie_search || row.supports_search,
        Some(AcquisitionKind::Music) => row.supports_music_search || row.supports_search,
        Some(AcquisitionKind::Audiobook) => row.supports_book_search || row.supports_search,
    }
}

pub fn source_facts(
    rows: &[Source],
    manager: Option<&SourcesManager>,
    kind: Option<AcquisitionKind>,
) -> Vec<SourceFacts> {
    rows.iter()
        .map(|row| {
            let loaded = manager.and_then(|manager| manager.get_source(&row.id));
            let handles_kind = match (&loaded, kind) {
                (Some(source), Some(kind)) => source.can_handle_query(&SourceQuery {
                    query_type: kind.query_type(),
                    ..Default::default()
                }),
                _ => row_handles_kind(row, kind),
            };
            let gaps = credential_gaps(manager, row);
            SourceFacts {
                name: row.name.clone(),
                enabled: row.enabled,
                loaded: loaded.is_some(),
                handles_kind,
                // A source the manager loaded while these could not be read here (an old key) is
                // taken at its word.
                unreadable_credentials: gaps.is_none() && loaded.is_none(),
                missing_credentials: gaps.unwrap_or_default(),
                health: row.health_status.clone(),
                usenet: loaded.as_ref().map_or_else(
                    || row.definition_id == "newznab",
                    |source| {
                        source.source_type() == crate::services::sources::SourceType::UsenetIndexer
                    },
                ),
                cannot_download: None,
            }
        })
        .collect()
}

// ===========================================================================
// Gathering
// ===========================================================================

/// What a readiness report is for: a kind, and optionally a library or one title in it.
#[derive(Debug, Clone, Default)]
pub struct ReadinessScope {
    pub kind: Option<AcquisitionKind>,
    pub library_id: Option<String>,
    pub show_id: Option<String>,
    pub movie_id: Option<String>,
    pub album_id: Option<String>,
    pub audiobook_id: Option<String>,
}

fn string_eq(value: &str) -> StringFilter {
    StringFilter {
        eq: Some(value.to_string()),
        ..Default::default()
    }
}

/// The library, kind and profile override of the title the scope names.
async fn resolve_title(
    db: &Database,
    scope: &ReadinessScope,
) -> anyhow::Result<(Option<String>, Option<AcquisitionKind>, Option<String>)> {
    if let Some(id) = &scope.show_id {
        let row = Show::query(db.pool())
            .filter(ShowWhereInput {
                id: Some(string_eq(id)),
                ..Default::default()
            })
            .fetch_all()
            .await?
            .into_iter()
            .next();
        return Ok(row.map_or((None, Some(AcquisitionKind::Tv), None), |row| {
            (
                Some(row.library_id),
                Some(AcquisitionKind::Tv),
                row.quality_profile_id,
            )
        }));
    }
    if let Some(id) = &scope.movie_id {
        let row = Movie::query(db.pool())
            .filter(MovieWhereInput {
                id: Some(string_eq(id)),
                ..Default::default()
            })
            .fetch_all()
            .await?
            .into_iter()
            .next();
        return Ok(
            row.map_or((None, Some(AcquisitionKind::Movie), None), |row| {
                (
                    Some(row.library_id),
                    Some(AcquisitionKind::Movie),
                    row.quality_profile_id,
                )
            }),
        );
    }
    if let Some(id) = &scope.album_id {
        let row = Album::query(db.pool())
            .filter(AlbumWhereInput {
                id: Some(string_eq(id)),
                ..Default::default()
            })
            .fetch_all()
            .await?
            .into_iter()
            .next();
        return Ok(
            row.map_or((None, Some(AcquisitionKind::Music), None), |row| {
                (
                    Some(row.library_id),
                    Some(AcquisitionKind::Music),
                    row.quality_profile_id,
                )
            }),
        );
    }
    if let Some(id) = &scope.audiobook_id {
        let row = Audiobook::query(db.pool())
            .filter(AudiobookWhereInput {
                id: Some(string_eq(id)),
                ..Default::default()
            })
            .fetch_all()
            .await?
            .into_iter()
            .next();
        return Ok(
            row.map_or((None, Some(AcquisitionKind::Audiobook), None), |row| {
                (
                    Some(row.library_id),
                    Some(AcquisitionKind::Audiobook),
                    row.quality_profile_id,
                )
            }),
        );
    }
    Ok((scope.library_id.clone(), scope.kind, None))
}

async fn library_kind(db: &Database, library_id: &str) -> Option<AcquisitionKind> {
    Library::query(db.pool())
        .filter(LibraryWhereInput {
            id: Some(string_eq(library_id)),
            ..Default::default()
        })
        .fetch_all()
        .await
        .ok()?
        .into_iter()
        .next()
        .and_then(|library| AcquisitionKind::from_library_type(&library.library_type))
}

async fn download_space(db: &Database) -> ReadinessCheck {
    let volume = StorageVolume::query(db.pool())
        .filter(StorageVolumeWhereInput {
            holds_downloads: Some(BoolFilter {
                eq: Some(true),
                ..Default::default()
            }),
            ..Default::default()
        })
        .fetch_all()
        .await
        .ok()
        .and_then(|rows| rows.into_iter().find(|row| row.status == "ok"));
    match volume {
        Some(volume) => space_check(
            Some(Level::parse(&volume.level)),
            volume.available_bytes.map(|bytes| bytes.max(0) as u64),
            &volume.label,
        ),
        None => space_check(None, None, ""),
    }
}

/// Everything a request in `scope` depends on. Reads only.
pub async fn gather(
    manager: &Arc<ServicesManager>,
    db: &Database,
    scope: &ReadinessScope,
) -> anyhow::Result<AcquisitionReadiness> {
    let settings = AutoDownloadSettings::load(db).await;
    let (library_id, title_kind, profile_override) = resolve_title(db, scope).await?;
    let kind = match (title_kind, &library_id) {
        (Some(kind), _) => Some(kind),
        (None, Some(library_id)) => library_kind(db, library_id).await,
        (None, None) => None,
    };

    let mut checks = vec![scheduler_check(&settings)];

    // Sources.
    let sources_manager = match manager.get_sources().await {
        Some(service) => service.get_manager().await,
        None => None,
    };
    let rows = Source::query(db.pool()).fetch_all().await?;
    let mut facts = source_facts(&rows, sources_manager.as_deref(), kind);
    // News servers are checked on their own, before the sources are counted (Q172).
    let servers = crate::graphql::entities::UsenetServer::query(db.pool())
        .fetch_all()
        .await?;
    let server_facts = news_server_facts(
        &servers,
        sources_manager.as_deref().map(SourcesManager::encryption),
    );
    let news_checks = news_server_checks(&mut facts, &server_facts);
    let watched_feeds = RssFeed::query(db.pool())
        .filter(RssFeedWhereInput {
            enabled: Some(BoolFilter {
                eq: Some(true),
                ..Default::default()
            }),
            ..Default::default()
        })
        .fetch_all()
        .await
        .map(|feeds| feeds.len())
        .unwrap_or(0);
    let (usable_sources, source_checks) = source_checks(kind, &facts, watched_feeds);
    checks.extend(source_checks);
    checks.extend(news_checks);

    // Client and its folders.
    let client = match manager.get_torrent().await {
        Some(torrent) => torrent.client_readiness().await,
        None => None,
    };
    checks.push(client_check(client.is_some()));
    let mut suggested_download_dir = None;
    if let Some(ClientFolders {
        download_dir,
        download_dir_problem,
        session_dir,
        session_dir_problem,
    }) = &client
    {
        let state = inspect_folder(download_dir).await;
        if !state.usable() && !matches!(state, FolderState::ShareOffline { .. }) {
            suggested_download_dir =
                suggest_download_dir(download_dir, &default_download_candidates());
        }
        checks.push(download_folder_check(
            download_dir,
            &state,
            download_dir_problem.as_deref(),
            suggested_download_dir.as_deref(),
        ));
        // The configured session folder, not the temporary fallback the client may be using.
        let configured_session =
            crate::services::torrent::database::get_setting_string(db, "torrent.session_dir")
                .await
                .ok()
                .flatten()
                .unwrap_or_else(|| session_dir.clone());
        let session_state = inspect_folder(&configured_session).await;
        checks.push(session_folder_check(
            &configured_session,
            &session_state,
            session_dir_problem.as_deref(),
        ));
        checks.push(download_space(db).await);
    }

    // Quality profile.
    let mut quality_profile = None;
    if let Some(library_id) = &library_id {
        match crate::services::quality::profile::resolve_profile(
            db,
            profile_override.as_deref(),
            library_id,
        )
        .await
        {
            Ok(profile) => {
                checks.push(
                    ReadinessCheck::new(
                        ReadinessArea::QualityProfile,
                        ReadinessLevel::Ready,
                        format!("Quality profile: {}", profile.name),
                    )
                    .with_fix(FIX_QUALITY, "Edit quality profiles"),
                );
                quality_profile = Some(profile.name);
            }
            Err(error) => checks.push(
                ReadinessCheck::new(
                    ReadinessArea::QualityProfile,
                    ReadinessLevel::Warning,
                    "Quality profile could not be read",
                )
                .with_detail(format!(
                    "{error}. Any quality is accepted until it is fixed."
                ))
                .with_fix(FIX_QUALITY, "Edit quality profiles"),
            ),
        }
    }

    let ready = !checks.iter().any(ReadinessCheck::is_blocking);
    Ok(AcquisitionReadiness {
        ready,
        scheduler_enabled: settings.enabled,
        usable_sources: i32::try_from(usable_sources).unwrap_or(i32::MAX),
        watched_feeds: i32::try_from(watched_feeds).unwrap_or(i32::MAX),
        quality_profile,
        suggested_download_dir,
        checks,
    })
}

// ===========================================================================
// Outcomes
// ===========================================================================

/// What a request's search truly did.
#[derive(Enum, Copy, Clone, Debug, PartialEq, Eq)]
#[graphql(name = "AcquisitionOutcome")]
pub enum AcquisitionOutcome {
    /// A release was sent to the download client (or was already there).
    Queued,
    /// Nothing was searched now; the scheduler searches it on its next pass.
    Scheduled,
    /// Wanted, but not out yet (an episode before air time and grace, a movie before release).
    WaitingForRelease,
    /// Releases were found and none was acceptable (quality profile, wrong title, blocklist).
    Filtered,
    /// No source returned a release.
    Unavailable,
    /// Something must be fixed first: no usable source, the client or its folder, disk space.
    Blocked,
    /// A grab was attempted and failed.
    Failed,
    /// Nothing in scope is missing and wanted.
    NothingMissing,
}

/// The state of a search and whether the scheduler will search again.
///
/// `feeds_watched`: RSS feeds are enabled, so with automatic downloads on a title no source can
/// search for is still taken when a feed lists it.
pub fn classify_outcome(
    blocked_before_search: bool,
    summary: &AutoDownloadRunSummary,
    upcoming: usize,
    scheduler_enabled: bool,
    feeds_watched: bool,
) -> (AcquisitionOutcome, bool) {
    use AcquisitionOutcome::*;
    if blocked_before_search || summary.blocked.is_some() {
        return (Blocked, false);
    }
    let left_over = summary.unavailable
        + summary.filtered
        + summary.failed
        + summary.storage_refused
        + summary.capped
        + summary.budget_skipped
        + summary.backoff_skipped
        + upcoming;
    if summary.grabbed > 0 || summary.already_queued > 0 {
        return (Queued, scheduler_enabled && left_over > 0);
    }
    if summary.failed > 0 {
        return (Failed, scheduler_enabled);
    }
    if summary.candidates_considered == 0 {
        return if upcoming > 0 {
            (WaitingForRelease, scheduler_enabled)
        } else {
            (NothingMissing, false)
        };
    }
    if summary.storage_refused > 0 {
        return (Blocked, scheduler_enabled);
    }
    if summary.no_source > 0 && summary.filtered == 0 && summary.unavailable == 0 {
        return if feeds_watched && scheduler_enabled {
            (Scheduled, true)
        } else {
            (Blocked, false)
        };
    }
    if summary.filtered > 0 {
        return (Filtered, scheduler_enabled);
    }
    if summary.unavailable > 0 {
        return (Unavailable, scheduler_enabled);
    }
    if scheduler_enabled {
        (Scheduled, true)
    } else {
        (Blocked, false)
    }
}

#[cfg(test)]
#[path = "acquisition_readiness_tests.rs"]
mod tests;
