//! Torrent service implementation.
//!
//! Implements [Service](crate::services::manager::Service) and depends on the database service.
//! Provides the librqbit session, progress monitor, and DB sync loops with graceful shutdown.

use std::collections::VecDeque;
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use async_trait::async_trait;
use chrono::Utc;
use librqbit::api::TorrentIdOrHash;
use librqbit::dht::DhtPersistenceConfig;
use librqbit::limits::LimitsConfig;
use librqbit::{
    AddTorrent, AddTorrentOptions, AddTorrentResponse, DhtSessionConfig, ListenerOptions, Session,
    SessionOptions,
};
use parking_lot::{Mutex, RwLock};
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;
use tracing::{error, info, warn};
use uuid::Uuid;

use crate::db::Database;
use crate::graphql::entities::Torrent;
use crate::services::graphql::AuthUser;
use crate::services::graphql::LibrarianSchema;
use crate::services::indexer_destination::{ReleaseFile, fetch_release_file};
use crate::services::library_scan::IdentifyTrigger;
use crate::services::library_scan::{LibraryScanService, SourceFileImport, SourceProcessSummary};
use crate::services::manager::{Service, ServiceHealth};
use crate::services::torrent::client::{
    TorrentEvent, TorrentFile, TorrentInfo, TorrentServiceConfig, TorrentState, UpnpResult,
    add_torrent_opts, get_info_hash_hex, perform_upnp, progress_ratio, torrent_state_from_stats,
};
use crate::services::torrent::database;
use crate::services::torrent::seeding::{SeedingAction, SeedingFacts, decide_seeding_action};

/// Upper bound on a single `add_torrent` call.
///
/// A magnet has no metadata of its own: librqbit blocks in `resolve_magnet`
/// until a peer sends the info dictionary, with no timeout of its own. Without
/// this bound the `addTorrent` mutation hangs forever on a dead magnet, and —
/// worse — a single unresolvable magnet restored at startup blocked
/// `TorrentService::start`, which `ServicesManager::start_all` awaits in
/// sequence, so the whole backend never finished booting.
const ADD_TORRENT_TIMEOUT: Duration = Duration::from_secs(120);

/// How often the queue/seeding maintenance loop runs.
const MAINTENANCE_INTERVAL: Duration = Duration::from_secs(15);

// -----------------------------------------------------------------------------
// Runtime (session + background tasks with cancellation)
// -----------------------------------------------------------------------------

struct TorrentRuntime {
    session: Arc<Session>,
    config: TorrentServiceConfig,
    db: Database,
    schema: LibrarianSchema,
    event_tx: broadcast::Sender<TorrentEvent>,
    completed: Arc<RwLock<std::collections::HashSet<String>>>,
    /// Info hashes currently undergoing completed-file post-processing. Shared
    /// with the completion handler and the reconciliation sweep so neither runs
    /// twice for the same torrent, and so [`TorrentService::ensure_files_deletable`]
    /// can refuse to delete files out from under an in-flight import.
    processing: Arc<Mutex<std::collections::HashSet<String>>>,
    /// FIFO of torrents that were started paused because
    /// `torrent.max_concurrent` was already reached. The maintenance loop
    /// unpauses them as download slots free up; without this they stayed
    /// paused forever.
    download_queue: Arc<Mutex<VecDeque<String>>>,
    /// Set when the configured download directory is unusable. Adds are
    /// refused (rather than silently written somewhere else) and `health`
    /// reports degraded until it is fixed. An add re-checks the folder first, so a folder that
    /// was repaired (mounted, permissions fixed) is used again without a restart.
    download_dir_error: RwLock<Option<String>>,
    /// Set when the configured session folder was unusable at start and the client fell back to a
    /// temporary one: torrents still download, but resume state does not survive a reboot.
    session_dir_problem: Option<String>,
    cancel_token: CancellationToken,
    progress_handle: tokio::task::JoinHandle<()>,
    db_sync_handle: tokio::task::JoinHandle<()>,
    completion_handle: tokio::task::JoinHandle<()>,
    reconcile_handle: tokio::task::JoinHandle<()>,
    maintenance_handle: tokio::task::JoinHandle<()>,
    upnp_handle: tokio::task::JoinHandle<()>,
    share_watch_handle: tokio::task::JoinHandle<()>,
}

impl TorrentRuntime {
    /// The download folder's problem, if it still has one. A folder that was unusable at start is
    /// probed again (create, write and remove a probe file), so one that has been repaired since
    /// is accepted without restarting the client.
    async fn recheck_download_dir(&self) -> Option<String> {
        self.download_dir_error.read().as_ref()?;
        match ensure_writable_dir(&self.config.download_dir).await {
            Ok(()) => {
                info!(
                    service = "torrent",
                    path = %self.config.download_dir.display(),
                    "The torrent download folder '{}' is usable again",
                    self.config.download_dir.display()
                );
                *self.download_dir_error.write() = None;
                None
            }
            Err(_) => self.download_dir_error.read().clone(),
        }
    }

    async fn shutdown(self) {
        const WORKER_STOP_TIMEOUT: Duration = Duration::from_secs(4);
        self.cancel_token.cancel();
        let workers = [
            ("progress", self.progress_handle),
            ("db_sync", self.db_sync_handle),
            ("completion", self.completion_handle),
            ("reconcile", self.reconcile_handle),
            ("maintenance", self.maintenance_handle),
            ("upnp", self.upnp_handle),
            ("share_watch", self.share_watch_handle),
        ];
        let join_futs = workers.into_iter().map(|(worker_name, handle)| async move {
            let abort_handle = handle.abort_handle();
            if tokio::time::timeout(WORKER_STOP_TIMEOUT, handle)
                .await
                .is_err()
            {
                abort_handle.abort();
                warn!(
                    service = "torrent",
                    worker = worker_name,
                    timeout_secs = WORKER_STOP_TIMEOUT.as_secs(),
                    "Torrent worker '{}' did not exit within {}s; aborted",
                    worker_name,
                    WORKER_STOP_TIMEOUT.as_secs()
                );
            }
        });
        futures::future::join_all(join_futs).await;
        // session dropped here
    }
}

// -----------------------------------------------------------------------------
// TorrentService (Service impl + optional runtime)
// -----------------------------------------------------------------------------

/// Native torrent client service: depends on database, manages librqbit session and background loops.
pub struct TorrentService {
    manager: Arc<crate::services::manager::ServicesManager>,
    config: TorrentServiceConfig,
    inner: tokio::sync::RwLock<Option<Arc<TorrentRuntime>>>,
    add_lock: tokio::sync::Mutex<()>,
}

/// The running client's folders and what is wrong with them (`TorrentService::client_readiness`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientFolders {
    /// Where new downloads go (a local path or an `smb://` folder).
    pub download_dir: String,
    /// Why new downloads cannot be accepted, when the folder was unusable at start and is still.
    pub download_dir_problem: Option<String>,
    /// The folder the client keeps its resume state in (the fallback when it had to use one).
    pub session_dir: String,
    /// Set when the configured session folder could not be used and a temporary one was.
    pub session_dir_problem: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct TorrentAddMetadata {
    pub library_id: Option<String>,
    pub source_url: Option<String>,
    pub source_indexer_id: Option<String>,
    pub source_feed_id: Option<String>,
    /// Wanted-target linkage stamped on the created `Torrent` row so the
    /// "downloading" status can be computed before completion. Set by
    /// `jobs::auto_download` at grab time; empty for manual/RSS adds.
    /// See `docs/tier1-features-plan.md` §1 and `Torrent`'s wanted-linkage columns.
    pub episode_id: Option<String>,
    pub movie_id: Option<String>,
    pub track_id: Option<String>,
    pub chapter_id: Option<String>,
    pub show_id: Option<String>,
    pub album_id: Option<String>,
    pub audiobook_id: Option<String>,
    /// For a pack: the files that fill what is missing. Set when "Download only the missing files
    /// from packs" is on; the torrent then downloads just those (see `torrent::partial`).
    pub wanted_files: Option<crate::services::torrent::partial::WantedFiles>,
    /// Where a web link came from (its source's configured site, or its RSS feed's address): the
    /// one host the link may reach on the LAN, besides `LIBRARIAN_INDEXER_TRUSTED_NETWORKS`. Not
    /// stored. `None` (a pasted link) allows public addresses and the trusted networks only.
    pub link_site: Option<String>,
}

/// Whether librqbit takes `uri` as a magnet (it fetches anything else over HTTP itself).
fn is_magnet_uri(uri: &str) -> bool {
    let uri = uri.trim();
    uri.get(..7)
        .is_some_and(|scheme| scheme.eq_ignore_ascii_case("magnet:"))
        || (uri.len() == 40 && uri.bytes().all(|byte| byte.is_ascii_hexdigit()))
}

/// `created` means a new owned persisted record. Reusing a registered runtime identity
/// never authorizes a caller to rewrite its linkage or tracker/grab provenance.
#[derive(Debug)]
pub struct TorrentAddOutcome {
    pub info: TorrentInfo,
    pub created: bool,
}

async fn current_add_actor(db: &Database, actor: &AuthUser) -> Result<AuthUser> {
    if actor.user_id == "system" && actor.is_admin() {
        return Ok(actor.clone());
    }
    crate::services::graphql::entities::torrent::current_torrent_user(db, actor)
        .await
        .map_err(|error| anyhow::anyhow!(error.message))
}

fn wanted_linkage(metadata: &TorrentAddMetadata) -> database::WantedLinkage<'_> {
    database::WantedLinkage {
        episode_id: metadata.episode_id.as_deref(),
        movie_id: metadata.movie_id.as_deref(),
        track_id: metadata.track_id.as_deref(),
        chapter_id: metadata.chapter_id.as_deref(),
        show_id: metadata.show_id.as_deref(),
        album_id: metadata.album_id.as_deref(),
        audiobook_id: metadata.audiobook_id.as_deref(),
    }
}

/// Select only the wanted files of a paused torrent. A selection that cannot be made, or that would
/// leave nothing out, leaves the whole torrent selected: never fewer files than were asked for.
async fn apply_wanted_files(
    session: &Arc<Session>,
    handle: &Arc<librqbit::ManagedTorrent>,
    wanted: &crate::services::torrent::partial::WantedFiles,
    info_hash: &str,
    name: &str,
) {
    let Some(info) = handle.metadata.load_full() else {
        return;
    };
    let names: Vec<String> = info
        .file_infos
        .iter()
        .map(|file| file.relative_filename.to_string_lossy().to_string())
        .collect();
    let Some(chosen) = crate::services::torrent::partial::select_wanted_files(&names, wanted)
    else {
        info!(
            info_hash,
            name,
            files = names.len(),
            "Downloading all {} files of '{name}': the missing ones could not be told apart or are all of them",
            names.len()
        );
        return;
    };
    let selection: std::collections::HashSet<usize> = chosen.iter().copied().collect();
    match session.update_only_files(handle, &selection).await {
        Ok(()) => info!(
            info_hash,
            name,
            selected = chosen.len(),
            files = names.len(),
            "Downloading only {} of {} files of '{name}': the ones that fill what is missing",
            chosen.len(),
            names.len()
        ),
        Err(error) => warn!(
            info_hash,
            name,
            error = %error,
            "Could not select only the missing files of '{name}'; downloading all {} files",
            names.len()
        ),
    }
}

/// Why a just-added torrent can't be what it was grabbed for, from its file list.
fn wrong_payload_reason(
    handle: &librqbit::ManagedTorrent,
    metadata: &TorrentAddMetadata,
) -> Option<String> {
    let wants_audio = metadata.audiobook_id.is_some()
        || metadata.album_id.is_some()
        || metadata.track_id.is_some()
        || metadata.chapter_id.is_some();
    let wants_video =
        metadata.movie_id.is_some() || metadata.show_id.is_some() || metadata.episode_id.is_some();
    let info = handle.metadata.load_full()?;
    let names: Vec<String> = info
        .file_infos
        .iter()
        .map(|file| file.relative_filename.to_string_lossy().to_string())
        .collect();
    crate::services::release_match::payload_mismatch(wants_audio, wants_video, &names)
}

fn authorize_existing_add(
    actor: &AuthUser,
    existing: Option<&Torrent>,
    scope: &database::TorrentCreateScope,
    metadata: &TorrentAddMetadata,
) -> Result<()> {
    if !actor.has_role(crate::services::graphql::auth::Role::Member) {
        anyhow::bail!("Torrent access denied");
    }
    let row = existing
        .context("Runtime torrent has no persisted owner; explicit recovery is required")?;
    if !actor.is_admin() && row.user_id != actor.user_id {
        anyhow::bail!("Torrent not found or access denied");
    }
    let has_binding = metadata.library_id.is_some()
        || metadata.movie_id.is_some()
        || metadata.episode_id.is_some()
        || metadata.track_id.is_some()
        || metadata.chapter_id.is_some()
        || metadata.show_id.is_some()
        || metadata.album_id.is_some()
        || metadata.audiobook_id.is_some()
        || metadata.source_feed_id.is_some();
    if has_binding && (row.user_id != scope.owner_id || row.library_id != scope.library_id) {
        anyhow::bail!("Existing torrent belongs to a different owner or library");
    }
    for (requested, stored) in [
        (&metadata.movie_id, &row.movie_id),
        (&metadata.episode_id, &row.episode_id),
        (&metadata.track_id, &row.track_id),
        (&metadata.chapter_id, &row.chapter_id),
        (&metadata.show_id, &row.show_id),
        (&metadata.album_id, &row.album_id),
        (&metadata.audiobook_id, &row.audiobook_id),
        (&metadata.source_feed_id, &row.source_feed_id),
    ] {
        if requested.is_some() && requested != stored {
            anyhow::bail!("Existing torrent linkage cannot be replaced by an add request");
        }
    }
    Ok(())
}

/// What `addTorrent` was given: a magnet or URL the client can fetch, or the file itself.
enum TorrentAddRequest<'a> {
    Uri(&'a str),
    /// A `.torrent` file, and the magnet to keep on its `Torrent` row for restoring (a public
    /// torrent added from kept metadata, Q111); `None` keeps no magnet, as for a private torrent.
    File(Vec<u8>, Option<String>),
}

impl TorrentService {
    /// Create the service. It will not connect or start until [Service::start] is called.
    pub fn new(
        manager: Arc<crate::services::manager::ServicesManager>,
        config: TorrentServiceConfig,
    ) -> Self {
        Self {
            manager,
            config,
            inner: tokio::sync::RwLock::new(None),
            add_lock: tokio::sync::Mutex::new(()),
        }
    }

    /// Return the current runtime if the service is started.
    async fn runtime(&self) -> Option<Arc<TorrentRuntime>> {
        self.inner.read().await.clone()
    }

    /// Subscribe to torrent events (for GraphQL subscriptions).
    ///
    /// Awaits the runtime lock instead of `try_read`: the previous version
    /// returned `None` — which the subscription resolvers turn into a silently
    /// empty stream — whenever the lock happened to be held by a concurrent
    /// `start`/`stop`, so a client could connect and receive nothing forever.
    pub async fn subscribe(&self) -> Option<broadcast::Receiver<TorrentEvent>> {
        self.inner
            .read()
            .await
            .as_ref()
            .map(|r| r.event_tx.subscribe())
    }

    /// Add a torrent from a magnet link.
    pub async fn add_magnet(&self, magnet: &str, user_id: Option<Uuid>) -> Result<TorrentInfo> {
        self.add_magnet_with_metadata(magnet, user_id, TorrentAddMetadata::default())
            .await
    }

    pub async fn add_magnet_with_metadata(
        &self,
        magnet: &str,
        user_id: Option<Uuid>,
        metadata: TorrentAddMetadata,
    ) -> Result<TorrentInfo> {
        let user_id = user_id.context("A caller identity or explicit system actor is required")?;
        let caller = AuthUser {
            user_id: user_id.to_string(),
            email: None,
            role: Some("member".to_string()),
        };
        self.add_magnet_for_actor(magnet, &caller, metadata).await
    }

    /// Request-aware add boundary used by GraphQL. Internal jobs pass `system_auth_user()`
    /// with explicit target bindings, rather than manufacturing an administrator from a user ID.
    pub async fn add_magnet_for_actor(
        &self,
        magnet: &str,
        actor: &AuthUser,
        metadata: TorrentAddMetadata,
    ) -> Result<TorrentInfo> {
        Ok(self
            .add_magnet_for_actor_with_outcome(magnet, actor, metadata)
            .await?
            .info)
    }

    /// The outcome lets callers stamp grab details only for genuinely new persisted records.
    pub async fn add_magnet_for_actor_with_outcome(
        &self,
        magnet: &str,
        actor: &AuthUser,
        metadata: TorrentAddMetadata,
    ) -> Result<TorrentAddOutcome> {
        self.add_for_actor(TorrentAddRequest::Uri(magnet), actor, metadata)
            .await
    }

    /// Add a `.torrent` file already fetched, for a source that needs its login to hand one over.
    pub async fn add_torrent_file_for_actor_with_outcome(
        &self,
        torrent_file: Vec<u8>,
        actor: &AuthUser,
        metadata: TorrentAddMetadata,
    ) -> Result<TorrentAddOutcome> {
        self.add_for_actor(TorrentAddRequest::File(torrent_file, None), actor, metadata)
            .await
    }

    /// Add a public torrent from metadata read before (Q99, Q111): its rebuilt `.torrent`, so no
    /// peer is asked for the metadata again, keeping `magnet` on the row for restoring.
    pub async fn add_stored_torrent_for_actor_with_outcome(
        &self,
        torrent_file: Vec<u8>,
        magnet: String,
        actor: &AuthUser,
        metadata: TorrentAddMetadata,
    ) -> Result<TorrentAddOutcome> {
        self.add_for_actor(
            TorrentAddRequest::File(torrent_file, Some(magnet)),
            actor,
            metadata,
        )
        .await
    }

    /// A torrent's `.torrent` bytes without adding it (Q99): a magnet's metadata is asked of peers,
    /// an `http(s)` link is fetched, in librqbit's list-only mode, which answers before any storage,
    /// handle or session entry exists. Nothing is downloaded or kept, and `timeout` bounds it. A
    /// torrent the session already has answers from its handle.
    ///
    /// A web link is fetched under the indexer destination policy, never by librqbit itself;
    /// `link_site` is where it came from (see [`TorrentAddMetadata::link_site`]).
    pub async fn read_metadata_only(
        &self,
        uri: &str,
        timeout: Duration,
        link_site: Option<&str>,
    ) -> Result<bytes::Bytes> {
        let redirected: String;
        let uri = if is_magnet_uri(uri) {
            uri
        } else {
            match tokio::time::timeout(timeout, fetch_release_file(uri, link_site))
                .await
                .context("Timed out fetching the torrent file")??
            {
                ReleaseFile::Torrent(bytes) => return Ok(bytes),
                ReleaseFile::Magnet(magnet) => {
                    redirected = magnet;
                    redirected.as_str()
                }
            }
        };
        let r = self
            .runtime()
            .await
            .context("torrent service not started")?;
        if let Some(hash) = librqbit::Magnet::parse(uri)
            .ok()
            .and_then(|magnet| magnet.as_id20())
            .map(|hash| hash.as_string())
            && let Some(handle) = database::session_handle(&r.session, &hash)
            && let Some(metadata) = handle.metadata.load_full()
        {
            return Ok(metadata.torrent_bytes.clone());
        }
        crate::services::torrent::inspect::list_only(
            &r.session,
            AddTorrent::from_url(uri),
            None,
            timeout,
        )
        .await
    }

    async fn add_for_actor(
        &self,
        add: TorrentAddRequest<'_>,
        actor: &AuthUser,
        metadata: TorrentAddMetadata,
    ) -> Result<TorrentAddOutcome> {
        // librqbit would fetch a web link itself, following redirects anywhere with no destination
        // checks. Fetch it here under the indexer policy and give librqbit the file (or the magnet
        // the link redirected to). The link itself is not kept on the row: it can hold a passkey.
        let redirected: String;
        let add = match add {
            TorrentAddRequest::Uri(uri) if !is_magnet_uri(uri) => {
                match tokio::time::timeout(
                    ADD_TORRENT_TIMEOUT,
                    fetch_release_file(uri, metadata.link_site.as_deref()),
                )
                .await
                .context("Timed out fetching the torrent file")??
                {
                    ReleaseFile::Torrent(bytes) => TorrentAddRequest::File(bytes.to_vec(), None),
                    ReleaseFile::Magnet(magnet) => {
                        redirected = magnet;
                        TorrentAddRequest::Uri(redirected.as_str())
                    }
                }
            }
            other => other,
        };
        let kept_magnet = match &add {
            TorrentAddRequest::File(_, magnet) => magnet.clone(),
            TorrentAddRequest::Uri(_) => None,
        };
        let request_uri = match &add {
            TorrentAddRequest::Uri(uri) => Some(*uri),
            TorrentAddRequest::File(..) => None,
        };
        // What the row keeps for restoring: the address added from, or the magnet a file came with.
        let stored_uri = request_uri.or(kept_magnet.as_deref());
        let _add_guard = self.add_lock.lock().await;
        let r = self
            .runtime()
            .await
            .context("torrent service not started")?;
        let actor = current_add_actor(&r.db, actor).await?;
        let scope = database::resolve_torrent_create_owner(
            &r.schema,
            &actor,
            metadata.library_id.as_deref(),
            wanted_linkage(&metadata),
            metadata.source_feed_id.as_deref(),
        )
        .await?;
        if let Some(problem) = r.recheck_download_dir().await {
            anyhow::bail!("{problem}");
        }
        let download_dir = r.config.download_dir.to_string_lossy().into_owned();
        if crate::services::library_storage::is_smb_uri(&download_dir)
            && let Err(error) = crate::services::library_storage::library_storage()
                .stat(download_dir.as_str())
                .await
        {
            anyhow::bail!(
                "The download folder is on a share that cannot be reached now ({error}). Try again when the share is back."
            );
        }
        let deadline = tokio::time::Instant::now() + ADD_TORRENT_TIMEOUT;
        // A URL can hide an already-owned hash. Resolve its metadata in list-only mode,
        // which the pinned client returns before creating storage or a managed handle.
        let magnet_hash = request_uri
            .and_then(|uri| librqbit::Magnet::parse(uri).ok())
            .and_then(|magnet| magnet.as_id20());
        let (request, hash) = match magnet_hash {
            Some(hash) => (
                AddTorrent::from_url(request_uri.unwrap_or_default()),
                hash.0
                    .iter()
                    .map(|byte| format!("{byte:02x}"))
                    .collect::<String>(),
            ),
            None => {
                let mut options = add_torrent_opts(true);
                options.list_only = true;
                let source = match add {
                    TorrentAddRequest::Uri(uri) => AddTorrent::from_url(uri),
                    TorrentAddRequest::File(bytes, _) => AddTorrent::from_bytes(bytes),
                };
                let resolved =
                    tokio::time::timeout_at(deadline, r.session.add_torrent(source, Some(options)))
                        .await
                        .context("Timed out resolving torrent metadata")??;
                let AddTorrentResponse::ListOnly(resolved) = resolved else {
                    anyhow::bail!("Torrent metadata resolution did not return a read-only result");
                };
                let hash = resolved
                    .info_hash
                    .0
                    .iter()
                    .map(|byte| format!("{byte:02x}"))
                    .collect::<String>();
                (AddTorrent::from_bytes(resolved.torrent_bytes), hash)
            }
        };
        let actor = current_add_actor(&r.db, &actor).await?;
        let existing = database::find_torrent_by_info_hash(&r.db, &hash).await?;
        if let Some(row) = existing.as_ref() {
            authorize_existing_add(&actor, Some(row), &scope, &metadata)?;
        }
        if let Some(handle) = database::session_handle(&r.session, &hash) {
            authorize_existing_add(&actor, existing.as_ref(), &scope, &metadata)?;
            return Ok(TorrentAddOutcome {
                info: get_torrent_info_impl(&r.session, handle.id()).await?,
                created: false,
            });
        }
        // New handles stay paused until their persisted owner has been established.
        let added = tokio::time::timeout_at(
            deadline,
            r.session.add_torrent(request, Some(add_torrent_opts(true))),
        )
        .await
        .context("Timed out adding torrent")??;
        match added {
            AddTorrentResponse::AlreadyManaged(id, handle) => {
                let actor = current_add_actor(&r.db, &actor).await?;
                let row =
                    database::find_torrent_by_info_hash(&r.db, &get_info_hash_hex(&handle)).await?;
                authorize_existing_add(&actor, row.as_ref(), &scope, &metadata)?;
                Ok(TorrentAddOutcome {
                    info: get_torrent_info_impl(&r.session, id).await?,
                    created: false,
                })
            }
            AddTorrentResponse::Added(id, handle) => {
                let info_hash = get_info_hash_hex(&handle);
                super::share_storage::register_folder(&info_hash, handle.output_folder());
                let name = handle.name().unwrap_or_else(|| "Unknown".to_string());
                // Still paused, so nothing has downloaded. A release with no usable files for what
                // it was grabbed for stops here, not after a download and a failed import.
                if let Some(reason) = wrong_payload_reason(&handle, &metadata) {
                    if let Err(cleanup) = r.session.delete(TorrentIdOrHash::Id(id), false).await {
                        error!(info_hash, error = %cleanup, "Failed to remove a refused torrent");
                    }
                    warn!(
                        info_hash,
                        name, reason, "Refused a release with no usable files"
                    );
                    anyhow::bail!(reason);
                }
                // Still paused: choose which files to download before any byte is fetched.
                if let Some(wanted) = metadata.wanted_files.as_ref() {
                    apply_wanted_files(&r.session, &handle, wanted, &info_hash, &name).await;
                }
                let result: Result<bool> = async {
                    let actor = current_add_actor(&r.db, &actor).await?;
                    let current_scope = database::resolve_torrent_create_owner(
                        &r.schema,
                        &actor,
                        metadata.library_id.as_deref(),
                        wanted_linkage(&metadata),
                        metadata.source_feed_id.as_deref(),
                    )
                    .await?;
                    if current_scope != scope {
                        anyhow::bail!("Torrent target ownership changed while resolving metadata");
                    }
                    if let Some(row) =
                        database::find_torrent_by_info_hash(&r.db, &info_hash).await?
                    {
                        authorize_existing_add(&actor, Some(&row), &scope, &metadata)?;
                        return Ok(false);
                    }
                    let stats = handle.stats();
                    database::create_torrent(
                        &r.schema,
                        &actor,
                        &info_hash,
                        stored_uri,
                        metadata.library_id.as_deref(),
                        metadata.source_url.as_deref(),
                        metadata.source_indexer_id.as_deref(),
                        metadata.source_feed_id.as_deref(),
                        &name,
                        &handle.output_folder().to_string_lossy(),
                        "paused",
                        0.0,
                        stats.total_bytes as i64,
                        0,
                        0,
                        wanted_linkage(&metadata),
                    )
                    .await?;
                    let row = database::find_torrent_by_info_hash(&r.db, &info_hash).await?;
                    authorize_existing_add(&actor, row.as_ref(), &scope, &metadata)?;
                    Ok(true)
                }
                .await;
                let created = match result {
                    Ok(created) => created,
                    Err(error) => {
                        if let Err(cleanup) = r.session.delete(TorrentIdOrHash::Id(id), false).await
                        {
                            error!(info_hash, error = %cleanup, "Failed to remove unadmitted torrent handle; payload bytes retained");
                        }
                        return Err(error)
                            .context("Torrent admission failed; no payload bytes were deleted");
                    }
                };
                if should_start_paused(
                    r.config.max_concurrent,
                    count_active_downloads(r.session.as_ref()),
                ) {
                    r.download_queue.lock().push_back(info_hash.clone());
                } else {
                    r.session
                        .unpause(&handle)
                        .await
                        .context("Owned torrent remains registered; resume failed")?;
                    let stats = handle.stats();
                    let state = torrent_state_from_stats(
                        &stats.state,
                        progress_ratio(stats.progress_bytes, stats.total_bytes),
                    )
                    .to_string();
                    database::update_state(
                        &r.db,
                        &r.schema,
                        &database::system_auth_user(),
                        &info_hash,
                        &state,
                    )
                    .await?;
                }
                let _ = r.event_tx.send(TorrentEvent::Added {
                    id,
                    name,
                    info_hash,
                });
                Ok(TorrentAddOutcome {
                    info: get_torrent_info_impl(&r.session, id).await?,
                    created,
                })
            }
            AddTorrentResponse::ListOnly(_) => anyhow::bail!("Torrent was added in list-only mode"),
        }
    }

    /// Manually (re)run completed-file post-processing for a torrent.
    ///
    /// Shares [`process_completed_torrent_core`] with the completion-event handler
    /// and the reconciliation sweep, so all three entrypoints behave identically.
    pub async fn process_completed_torrent(
        &self,
        auth_user: &AuthUser,
        info_hash: &str,
        library_override: Option<String>,
    ) -> Result<SourceProcessSummary> {
        let r = self
            .runtime()
            .await
            .ok_or_else(|| anyhow::anyhow!("torrent service not started"))?;
        let scan_service = self
            .manager
            .get_library_scan()
            .await
            .ok_or_else(|| anyhow::anyhow!("library scan service not started"))?;

        match process_completed_torrent_core(
            &r.session,
            &r.db,
            &scan_service,
            auth_user,
            info_hash,
            library_override,
        )
        .await?
        {
            Some(summary) => Ok(summary),
            // Fixes a prior bug where a torrent missing from the active session
            // silently produced an empty "unmatched" summary with no indication
            // of *why* nothing was processed.
            None => {
                let message = format!("Torrent not found in active session: {info_hash}");
                Ok(SourceProcessSummary {
                    success: false,
                    files_processed: 0,
                    files_failed: 0,
                    messages: vec![message.clone()],
                    error: Some(message),
                })
            }
        }
    }

    /// Every file of a download with how far it has got, finished or not.
    pub async fn release_files(&self, info_hash: &str) -> Result<Vec<SourceFileImport>> {
        use crate::graphql::entities::{
            Torrent, TorrentFile, TorrentFileWhereInput, TorrentWhereInput,
        };
        use graphql_orm::graphql::filters::StringFilter;
        let r = self
            .runtime()
            .await
            .ok_or_else(|| anyhow::anyhow!("torrent service not started"))?;
        if let Ok(Some(rows)) =
            database::completed_torrent_file_rows(&r.session, &r.db, info_hash).await
        {
            return Ok(rows
                .into_iter()
                .map(|row| SourceFileImport {
                    source_path: row.file_path,
                    relative_path: row.relative_path,
                    file_size: row.file_size,
                    downloaded_bytes: row.downloaded_bytes,
                    file_index: Some(row.file_index),
                })
                .collect());
        }
        // Not loaded in the client: what was last stored is still worth showing.
        let torrent = Torrent::query(r.db.pool())
            .filter(TorrentWhereInput {
                info_hash: Some(StringFilter {
                    eq: Some(info_hash.to_string()),
                    ..Default::default()
                }),
                ..Default::default()
            })
            .limit(1)
            .fetch_all()
            .await?
            .into_iter()
            .next()
            .ok_or_else(|| anyhow::anyhow!("Torrent not found or access denied"))?;
        let rows = TorrentFile::query(r.db.pool())
            .filter(TorrentFileWhereInput {
                torrent_id: Some(StringFilter {
                    eq: Some(torrent.id),
                    ..Default::default()
                }),
                ..Default::default()
            })
            .fetch_all()
            .await?;
        Ok(rows
            .into_iter()
            .map(|row| SourceFileImport {
                source_path: row.file_path,
                relative_path: row.relative_path,
                file_size: row.file_size,
                downloaded_bytes: row.downloaded_bytes,
                file_index: Some(row.file_index),
            })
            .collect())
    }

    /// One completed file of a loaded download, ready to import or match by hand.
    pub async fn completed_file(
        &self,
        info_hash: &str,
        file_index: i32,
    ) -> Result<SourceFileImport> {
        let r = self
            .runtime()
            .await
            .ok_or_else(|| anyhow::anyhow!("torrent service not started"))?;
        let rows = database::completed_torrent_file_rows(&r.session, &r.db, info_hash)
            .await?
            .ok_or_else(|| anyhow::anyhow!("Load this download in the client first"))?;
        let row = rows
            .into_iter()
            .find(|row| row.file_index == file_index)
            .ok_or_else(|| anyhow::anyhow!("That file is not in this download"))?;
        anyhow::ensure!(
            row.file_size > 0 && row.downloaded_bytes >= row.file_size,
            "That file hasn't finished downloading"
        );
        Ok(SourceFileImport {
            source_path: row.file_path,
            relative_path: row.relative_path,
            file_size: row.file_size,
            downloaded_bytes: row.downloaded_bytes,
            file_index: Some(row.file_index),
        })
    }

    /// List all torrents.
    pub async fn list_torrents(&self) -> Result<Vec<TorrentInfo>> {
        let r = self
            .runtime()
            .await
            .ok_or_else(|| anyhow::anyhow!("torrent service not started"))?;
        let ids: Vec<usize> = r
            .session
            .with_torrents(|iter| iter.map(|(id, _)| id).collect());
        let mut out = Vec::new();
        for id in ids {
            if let Ok(info) = get_torrent_info_impl(&r.session, id).await {
                out.push(info);
            }
        }
        Ok(out)
    }

    /// Get a single torrent by numeric id.
    pub async fn get_torrent_info(&self, id: usize) -> Result<TorrentInfo> {
        let r = self
            .runtime()
            .await
            .ok_or_else(|| anyhow::anyhow!("torrent service not started"))?;
        get_torrent_info_impl(&r.session, id).await
    }

    /// Pause a torrent.
    pub async fn pause(&self, id: usize) -> Result<()> {
        let r = self
            .runtime()
            .await
            .ok_or_else(|| anyhow::anyhow!("torrent service not started"))?;
        let handle = r
            .session
            .get(TorrentIdOrHash::Id(id))
            .context("Torrent not found")?;
        let info_hash = get_info_hash_hex(&handle);
        r.session
            .pause(&handle)
            .await
            .context("Failed to pause torrent")?;
        // An explicit pause takes the torrent out of the start queue, otherwise
        // the maintenance loop would immediately unpause it again.
        r.download_queue.lock().retain(|hash| hash != &info_hash);
        Ok(())
    }

    /// Resume a paused torrent.
    pub async fn resume(&self, id: usize) -> Result<()> {
        let r = self
            .runtime()
            .await
            .ok_or_else(|| anyhow::anyhow!("torrent service not started"))?;
        let handle = r
            .session
            .get(TorrentIdOrHash::Id(id))
            .context("Torrent not found")?;
        let info_hash = get_info_hash_hex(&handle);
        r.session
            .unpause(&handle)
            .await
            .context("Failed to resume torrent")?;
        r.download_queue.lock().retain(|hash| hash != &info_hash);
        Ok(())
    }

    /// Refuse a delete that would remove the payload out from under an import.
    ///
    /// Called by the `Torrent` before-delete hook, which can still abort the
    /// transaction. Deleting the payload while post-processing is mid-import
    /// would race the hardlink/copy into the library and leave a half-imported
    /// release. Removing the torrent without its files is always safe.
    pub async fn ensure_files_deletable(&self, info_hash: &str) -> Result<()> {
        let Some(r) = self.runtime().await else {
            return Ok(());
        };
        if r.processing.lock().contains(info_hash) {
            anyhow::bail!(
                "Cannot delete files for torrent {info_hash}: completed-file post-processing is still running. Retry once the import has finished, or remove without deleting files."
            );
        }
        Ok(())
    }

    /// Test seam: pretend completed-file post-processing is (or is no longer)
    /// running for a hash, so integration tests can exercise the delete guard
    /// without racing a real import.
    #[doc(hidden)]
    pub async fn set_post_processing_for_test(&self, info_hash: &str, active: bool) {
        if let Some(r) = self.runtime().await {
            let mut processing = r.processing.lock();
            if active {
                processing.insert(info_hash.to_string());
            } else {
                processing.remove(info_hash);
            }
        }
    }

    /// Stop a torrent in the session and clear the service's runtime state for
    /// it, optionally deleting the downloaded payload. **No database writes**:
    /// the persisted row is removed through the generated `deleteTorrent`
    /// mutation, whose after-delete hook calls this once the transaction has
    /// committed. A hash the session does not hold is not an error (the row may
    /// never have been started, or the removal already ran).
    pub async fn remove_runtime(&self, info_hash: &str, delete_files: bool) -> Result<()> {
        let Some(r) = self.runtime().await else {
            return Ok(());
        };
        let id = r.session.with_torrents(|iter| {
            for (id, handle) in iter {
                if get_info_hash_hex(handle) == info_hash {
                    return Some(id);
                }
            }
            None
        });
        // The before-delete hook already refused this combination, but an import
        // can start between that check and this post-commit step. The row is
        // gone by now, so keep the payload rather than race the import.
        let delete_files = if delete_files && r.processing.lock().contains(info_hash) {
            warn!(
                info_hash = %info_hash,
                "Completed-file post-processing started before the torrent was removed; keeping its files"
            );
            false
        } else {
            delete_files
        };
        if let Some(id) = id {
            r.session
                .delete(TorrentIdOrHash::Id(id), delete_files)
                .await
                .context("Failed to remove torrent from the session")?;
        }
        r.download_queue.lock().retain(|hash| hash != info_hash);
        r.completed.write().remove(info_hash);
        if let Some(id) = id {
            let _ = r.event_tx.send(TorrentEvent::Removed {
                id,
                info_hash: info_hash.to_string(),
            });
        }
        Ok(())
    }

    /// What the running client knows about its own folders, for the readiness report. `None` when
    /// the client has not started. Reads only: nothing is probed or written.
    pub async fn client_readiness(&self) -> Option<ClientFolders> {
        let runtime = self.runtime().await?;
        Some(ClientFolders {
            download_dir: runtime.config.download_dir.to_string_lossy().into_owned(),
            download_dir_problem: runtime.download_dir_error.read().clone(),
            session_dir: runtime.config.session_dir.to_string_lossy().into_owned(),
            session_dir_problem: runtime.session_dir_problem.clone(),
        })
    }

    /// Probe the download folder again if it was unusable, clearing the problem once it works.
    /// Returns the problem that remains. Used before accepting a request, so a repaired folder is
    /// used without a restart.
    pub async fn recheck_download_dir(&self) -> Option<String> {
        self.runtime().await?.recheck_download_dir().await
    }

    /// The download folder the client was started with.
    pub async fn download_dir(&self) -> Option<PathBuf> {
        Some(self.runtime().await?.config.download_dir.clone())
    }

    /// Compare the torrents in the download folder with their copy at `new_path` (Q105).
    pub async fn downloads_move_plan(
        &self,
        new_path: &str,
    ) -> Result<super::move_downloads::DownloadsMovePlan> {
        let r = self
            .runtime()
            .await
            .context("torrent service not started")?;
        let old = r.config.download_dir.to_string_lossy().into_owned();
        super::move_downloads::plan(&r.db, &old, new_path).await
    }

    /// Move the download folder to `new_path` (Q105): with `move_torrents`, every torrent under the
    /// old folder is pointed at its copy under the new one and the records are rewritten;
    /// without, only new downloads go there. The client restarts afterwards so the new folder
    /// is its default. The old files are never deleted.
    pub async fn move_downloads(
        &self,
        new_path: &str,
        move_torrents: bool,
        allow_missing: bool,
    ) -> Result<super::move_downloads::Rewritten> {
        use super::move_downloads as moving;
        let r = self
            .runtime()
            .await
            .context("torrent service not started")?;
        let old_root = moving::normalize_root(&r.config.download_dir.to_string_lossy())?;
        let new_root = moving::normalize_root(new_path)?;
        if move_torrents {
            let plan = moving::plan(&r.db, &old_root, &new_root).await?;
            if let Some(blocked) = plan.blocked {
                anyhow::bail!("{blocked}");
            }
            if !plan.can_apply() && !allow_missing {
                anyhow::bail!(
                    "{} of {} files are not at the new folder yet (or not at the same size). Finish copying, or choose Move anyway",
                    plan.missing + plan.changed,
                    plan.file_count
                );
            }
        } else if let Err(error) = crate::services::library_storage::library_storage()
            .stat(new_root.as_str())
            .await
        {
            anyhow::bail!("The new folder cannot be read: {error}");
        }
        let marker = moving::MoveMarker {
            old_root: old_root.clone(),
            new_root: new_root.clone(),
            move_torrents,
            started_at: Utc::now().to_rfc3339(),
        };
        moving::write_marker(&r.db, &marker).await?;
        let rewritten = self.finish_downloads_move(&marker).await?;
        // The session's default folder is fixed when it is made: start it again on the new one.
        drop(r);
        self.stop().await?;
        self.start().await?;
        Ok(rewritten)
    }

    /// Carry out (or finish) a marked move. Each step skips what is already done.
    async fn finish_downloads_move(
        &self,
        marker: &super::move_downloads::MoveMarker,
    ) -> Result<super::move_downloads::Rewritten> {
        use super::move_downloads as moving;
        let r = self
            .runtime()
            .await
            .context("torrent service not started")?;
        let mut rewritten = moving::Rewritten::default();
        if marker.move_torrents {
            let handles: Vec<Arc<librqbit::ManagedTorrent>> = r
                .session
                .with_torrents(|torrents| torrents.map(|(_, handle)| handle.clone()).collect());
            for handle in handles {
                let Some(folder) = moving::moved_folder(
                    &marker.old_root,
                    &marker.new_root,
                    handle.output_folder(),
                ) else {
                    continue;
                };
                let info_hash = get_info_hash_hex(&handle);
                if handle.metadata.load_full().is_none() {
                    warn!(info_hash = %info_hash, "A torrent without its metadata yet stays where it is; it is moved once it has it");
                    continue;
                }
                let paused = handle.is_paused();
                super::share_watch::readd_from_metadata(&r.session, &handle, &folder, paused)
                    .await
                    .with_context(|| {
                        format!("Could not move {info_hash} to {}", folder.display())
                    })?;
                info!(
                    info_hash = %info_hash,
                    folder = %folder.display(),
                    "Torrent now reads from the new download folder"
                );
            }
            rewritten =
                moving::rewrite_records(&r.db, &r.schema, &marker.old_root, &marker.new_root)
                    .await?;
        }
        database::put_setting_value(
            &r.db,
            "torrent.download_dir",
            &serde_json::to_string(&marker.new_root)?,
            "torrent",
            "Where torrents download to",
        )
        .await?;
        moving::clear_marker(&r.db).await?;
        info!(
            old = %marker.old_root,
            new = %marker.new_root,
            torrents = rewritten.torrents,
            files = rewritten.files,
            "Download folder moved"
        );
        Ok(rewritten)
    }

    /// Finish a move of the download folder that a stopped server left half done. Called once
    /// after startup.
    pub async fn resume_downloads_move(&self) {
        let Some(r) = self.runtime().await else {
            return;
        };
        let Some(marker) = super::move_downloads::read_marker(&r.db).await else {
            return;
        };
        drop(r);
        info!(old = %marker.old_root, new = %marker.new_root, "Finishing a move of the download folder");
        match self.finish_downloads_move(&marker).await {
            Ok(_) => {
                // Started on the old default: start again on the new one.
                if let Err(error) = self.stop().await {
                    warn!(error = %error, "Could not restart the torrent client after the move");
                    return;
                }
                if let Err(error) = self.start().await {
                    warn!(error = %error, "Could not restart the torrent client after the move");
                }
            }
            Err(error) => {
                warn!(error = %error, "Could not finish the move of the download folder; it is tried again at the next start")
            }
        }
    }

    /// Pause a torrent by info hash (hex string).
    pub async fn pause_by_info_hash(&self, info_hash: &str) -> Result<()> {
        let r = self
            .runtime()
            .await
            .ok_or_else(|| anyhow::anyhow!("torrent service not started"))?;
        let id = r
            .session
            .with_torrents(|iter| {
                for (id, handle) in iter {
                    if get_info_hash_hex(handle) == info_hash {
                        return Some(id);
                    }
                }
                None
            })
            .context("Torrent not found")?;
        self.pause(id).await
    }

    /// Resume a torrent by info hash (hex string).
    pub async fn resume_by_info_hash(&self, info_hash: &str) -> Result<()> {
        let r = self
            .runtime()
            .await
            .ok_or_else(|| anyhow::anyhow!("torrent service not started"))?;
        let id = r
            .session
            .with_torrents(|iter| {
                for (id, handle) in iter {
                    if get_info_hash_hex(handle) == info_hash {
                        return Some(id);
                    }
                }
                None
            })
            .context("Torrent not found")?;
        self.resume(id).await
    }
}

#[async_trait]
impl Service for TorrentService {
    fn name(&self) -> &str {
        "torrent"
    }

    fn dependencies(&self) -> Vec<String> {
        vec![
            "database".to_string(),
            "graphql".to_string(),
            "library_scan".to_string(),
        ]
    }

    async fn start(&self) -> Result<()> {
        info!(
            service = "torrent",
            "Torrent service starting: loading settings, initializing session, and restoring torrents"
        );
        let previous = self.inner.write().await.take();
        if let Some(arc_r) = previous {
            warn!(
                service = "torrent",
                "Torrent service start requested while already running; shutting down previous runtime first"
            );
            arc_r.cancel_token.cancel();
            if let Ok(runtime) = Arc::try_unwrap(arc_r) {
                runtime.shutdown().await;
            } else {
                warn!(
                    service = "torrent",
                    "Previous torrent runtime still had active references; waiting for cancellation by drop"
                );
            }
        }

        let db_svc = self
            .manager
            .get_database()
            .await
            .ok_or_else(|| anyhow::anyhow!("database service not started"))?;
        let db = db_svc.pool().clone();
        let graphql = self
            .manager
            .get_graphql()
            .await
            .ok_or_else(|| anyhow::anyhow!("graphql service not started"))?;
        let schema = graphql
            .schema()
            .await
            .ok_or_else(|| anyhow::anyhow!("graphql schema not ready"))?;

        let mut config = self.config.clone();

        // Load settings from app_settings (paths as raw strings, others as JSON)
        if let Ok(Some(dir)) = database::get_setting_string(&db, "torrent.download_dir").await {
            config.download_dir = PathBuf::from(dir);
        }
        if let Ok(Some(dir)) = database::get_setting_string(&db, "torrent.session_dir").await {
            config.session_dir = PathBuf::from(dir);
        }
        if let Ok(Some(v)) = database::get_setting::<bool>(&db, "torrent.enable_dht").await {
            config.enable_dht = v;
        }
        if let Ok(Some(v)) = database::get_setting::<u16>(&db, "torrent.listen_port").await {
            config.listen_port = v;
        }
        if let Ok(Some(v)) = database::get_setting::<usize>(&db, "torrent.max_concurrent").await {
            config.max_concurrent = v;
        }
        if let Ok(Some(v)) = database::get_setting::<u32>(&db, "torrent.upload_limit").await {
            config.upload_limit = v;
        }
        if let Ok(Some(v)) = database::get_setting::<u32>(&db, "torrent.download_limit").await {
            config.download_limit = v;
        }
        if let Ok(Some(v)) = database::get_setting::<f64>(&db, "torrent.seed_ratio_limit").await {
            config.seed_ratio_limit = v;
        }
        if let Ok(Some(v)) = database::get_setting::<i64>(&db, "torrent.seed_time_minutes").await {
            config.seed_time_minutes = v;
        }
        if let Ok(Some(v)) = database::get_setting::<bool>(&db, "torrent.remove_after_import").await
        {
            config.remove_after_import = v;
        }

        info!(
            path = %config.download_dir.display(),
            "Using configured torrent download directory: {}",
            config.download_dir.display()
        );

        // Deleting a payload is destructive, so it only happens once an
        // explicit seeding rule has been satisfied. With both rules at 0 the
        // torrent seeds forever and nothing is ever removed — say so rather
        // than leaving the setting silently inert.
        if config.remove_after_import && config.seeding_rules().seeds_indefinitely() {
            warn!(
                service = "torrent",
                "torrent.remove_after_import is enabled but both torrent.seed_ratio_limit and torrent.seed_time_minutes are 0, so seeding never finishes and no torrent will ever be removed. Set one of them to enable cleanup."
            );
        }

        // A misconfigured download directory used to fall back to the system
        // temp dir with only a WARN, so payloads landed somewhere the operator
        // never chose and imports "just didn't happen". Now it is a loud,
        // persisted failure: the service starts (so the rest of the app boots
        // and the setting can be fixed from the UI) but refuses to add
        // torrents until the directory works.
        let effective_download_dir = config.download_dir.clone();
        let download_on_share =
            crate::services::library_storage::is_smb_uri(&config.download_dir.to_string_lossy());
        let download_dir_error = match ensure_writable_dir(&config.download_dir).await {
            Ok(()) => None,
            // A share that is down now is not a broken setting: its torrents wait for it (the
            // share watcher), and adds are refused only while it stays down.
            Err(e) if download_on_share && is_unavailable_text(&e.to_string()) => {
                warn!(
                    service = "torrent",
                    path = %config.download_dir.display(),
                    error = %e,
                    "The download share cannot be reached now; torrents on it wait for it"
                );
                None
            }
            Err(e) => {
                let message = format!(
                    "Torrent download directory '{}' is not usable: {}. Set `torrent.download_dir` to a writable path; torrents cannot be added until this is fixed.",
                    config.download_dir.display(),
                    e
                );
                error!(
                    service = "torrent",
                    path = %config.download_dir.display(),
                    error = %e,
                    "{}",
                    message
                );
                let auth_user = database::system_auth_user();
                if let Err(notify_error) = database::create_service_notification(
                    &db,
                    &schema,
                    &auth_user,
                    "Torrent download directory unusable",
                    &message,
                )
                .await
                {
                    warn!(error = %notify_error, "Failed to record torrent directory notification");
                }
                Some(message)
            }
        };

        // The session directory only holds resume state, so falling back keeps
        // the service usable — but at ERROR level, because losing it silently
        // means torrents stop being restored across restarts.
        let mut session_dir_problem = None;
        let effective_session_dir = match ensure_writable_dir(&config.session_dir).await {
            Ok(()) => config.session_dir.clone(),
            Err(e) => {
                session_dir_problem = Some(format!(
                    "The session folder '{}' is not usable ({e}), so a temporary folder is used and download progress will not survive a restart.",
                    config.session_dir.display()
                ));
                let temp = std::env::temp_dir().join("librarian-session");
                error!(
                    service = "torrent",
                    configured = %config.session_dir.display(),
                    fallback = %temp.display(),
                    error = %e,
                    "Torrent session directory '{}' is not usable ({}); falling back to '{}'. Resume state will not survive a reboot until `torrent.session_dir` is fixed.",
                    config.session_dir.display(),
                    e,
                    temp.display()
                );
                let _ = tokio::fs::create_dir_all(&temp).await;
                config.session_dir = temp.clone();
                temp
            }
        };

        let dht = if config.enable_dht {
            Some(DhtSessionConfig {
                persistence: Some(DhtPersistenceConfig {
                    config_filename: Some(effective_session_dir.join("dht.json")),
                    ..Default::default()
                }),
                ..Default::default()
            })
        } else {
            None
        };

        // The session restores its torrents before the server finishes starting, so torrents on a
        // share need their sign-in now, not when the rest of the server installs it.
        let storage = crate::services::library_storage::library_storage();
        if !storage.has_share_provider() {
            storage.install_share_provider(Arc::new(
                crate::services::graphql::filesystem_network::NetworkShareProvider::new(
                    db.clone(),
                    self.manager.clone(),
                ),
            ));
        }
        // Torrents on a share are read and written through it (`share_storage`); the factory
        // needs to know where each torrent lives before the session restores them.
        super::share_storage::set_default_folder(&effective_download_dir);
        super::share_storage::load_persisted_folders(&effective_session_dir);
        let session_opts = SessionOptions {
            default_storage_factory: Some(librqbit::storage::StorageFactoryExt::boxed(
                super::share_storage::LibrarianStorageFactory,
            )),
            dht,
            persistence: Some(librqbit::SessionPersistenceConfig::Json {
                folder: Some(effective_session_dir.clone()),
            }),
            // Keep each torrent's checked pieces (`<session dir>/<hash>.bitv`) so a restart spot
            // checks a sample of pieces instead of reading every file again, which matters once
            // downloads live on a share. librqbit falls back to a full check if a sample fails.
            fastresume: true,
            ratelimits: LimitsConfig {
                upload_bps: NonZeroU32::new(config.upload_limit),
                download_bps: NonZeroU32::new(config.download_limit),
            },
            listen: if config.listen_port > 0 {
                Some(ListenerOptions {
                    listen_addr: ([0, 0, 0, 0], config.listen_port).into(),
                    ipv4_only: true,
                    ..Default::default()
                })
            } else {
                None
            },
            ..Default::default()
        };

        let session = Session::new_with_opts(effective_download_dir.clone(), session_opts)
            .await
            .context("Failed to create torrent session")?;

        let (event_tx, _) = broadcast::channel(1024);
        let upnp_result = Arc::new(RwLock::new(None));

        config.download_dir = effective_download_dir;
        config.session_dir = effective_session_dir;

        let auth_user = database::system_auth_user();

        // Initial session -> DB sync can be expensive when many torrent files exist.
        // Run it in the background so service startup (and TUI boot) is not blocked.
        {
            let user = &auth_user;
            let session_sync = session.clone();
            let db_sync = db.clone();
            let schema_sync = schema.clone();
            let user_sync = user.clone();
            tokio::spawn(async move {
                tracing::info!("Starting background initial torrent session-to-DB sync");
                if let Err(e) = database::sync_session_to_database(
                    &session_sync,
                    &db_sync,
                    &schema_sync,
                    &user_sync,
                )
                .await
                {
                    warn!(
                        error = %e,
                        "Failed to sync existing session torrents to database during startup: error={}",
                        e
                    );
                } else {
                    tracing::info!("Finished background initial torrent session-to-DB sync");
                }
            });
        }
        let active_downloads = count_active_downloads(session.as_ref());
        let download_queue: Arc<Mutex<VecDeque<String>>> = Arc::new(Mutex::new(VecDeque::new()));
        match database::restore_from_database(
            &session,
            &db,
            &schema,
            Some(&auth_user),
            config.max_concurrent,
            active_downloads,
            ADD_TORRENT_TIMEOUT,
        )
        .await
        {
            // Torrents restored above the concurrency limit start paused; they
            // go on the queue so the maintenance loop can start them as slots
            // free up, instead of staying paused until someone notices.
            Ok(queued) => {
                if !queued.is_empty() {
                    info!(
                        count = queued.len(),
                        max_concurrent = config.max_concurrent,
                        "Restored torrents queued behind the concurrent download limit: count={}, max_concurrent={}",
                        queued.len(),
                        config.max_concurrent
                    );
                    download_queue.lock().extend(queued);
                }
            }
            Err(e) => {
                warn!(
                    error = %e,
                    "Failed to restore torrents from database during startup: error={}",
                    e
                );
            }
        }

        // Seed already-processed torrents so startup doesn't emit Completed events for them.
        //
        // The database is the authority: any row that already reached 100% *and* has a
        // post-process status has been through the pipeline. The session can't say. A restored
        // torrent reads as 0% while it's hash-checked, then 100%, and a small one may already
        // read 100% here whether or not it was ever processed. So it isn't consulted, and a
        // torrent that finished without being processed gets its Completed event now.
        let mut completed_hashes: std::collections::HashSet<String> =
            std::collections::HashSet::new();
        match crate::graphql::entities::Torrent::query(db.pool())
            .fetch_all()
            .await
        {
            Ok(rows) => completed_hashes.extend(
                rows.into_iter()
                    .filter(|row| row.post_process_status.is_some())
                    .map(|row| row.info_hash),
            ),
            Err(e) => warn!(
                error = %e,
                "Failed to load already-processed torrents at startup; completed-file post-processing may run again for them: error={}",
                e
            ),
        }
        let completed = Arc::new(RwLock::new(completed_hashes));

        let cancel_token = CancellationToken::new();
        let token_clone = cancel_token.clone();

        let session_p = session.clone();
        let event_tx_p = event_tx.clone();
        let completed_p = completed.clone();
        let progress_handle = tokio::spawn(async move {
            progress_loop(session_p, event_tx_p, completed_p, token_clone).await;
        });

        let token_db = cancel_token.clone();
        let session_db = session.clone();
        let db_clone = db.clone();
        let completed_db = completed.clone();
        let schema_db = schema.clone();
        let db_sync_handle = tokio::spawn(async move {
            db_sync_loop(session_db, db_clone, completed_db, schema_db, token_db).await;
        });

        // Tracks info_hashes currently undergoing completed-file post-processing so the
        // completion-event handler and the reconciliation sweep never process the same
        // torrent concurrently (each removes its own entry when the task finishes).
        let processing: Arc<Mutex<std::collections::HashSet<String>>> =
            Arc::new(Mutex::new(std::collections::HashSet::new()));

        // Completion handler: process torrent files when a torrent finishes
        let token_compl = cancel_token.clone();
        let session_compl = session.clone();
        let db_compl = db.clone();
        let event_rx_compl = event_tx.subscribe();
        let processing_compl = processing.clone();
        let scan_compl = self
            .manager
            .get_library_scan()
            .await
            .ok_or_else(|| anyhow::anyhow!("library scan service not started"))?;
        let completion_handle = tokio::spawn(async move {
            completion_handler_loop(
                session_compl,
                db_compl,
                scan_compl,
                event_rx_compl,
                processing_compl,
                token_compl,
            )
            .await;
        });

        // Reconciliation sweep: safety net for a `Completed` event that was dropped
        // (e.g. broadcast receiver lag) — periodically finds torrents that finished
        // downloading but never got a post-process status and re-enqueues them
        // through the same processing entrypoint as the event handler.
        let token_recon = cancel_token.clone();
        let session_recon = session.clone();
        let db_recon = db.clone();
        let schema_recon = schema.clone();
        let processing_recon = processing.clone();
        let scan_recon = self
            .manager
            .get_library_scan()
            .await
            .ok_or_else(|| anyhow::anyhow!("library scan service not started"))?;
        let reconcile_handle = tokio::spawn(async move {
            reconciliation_sweep_loop(
                session_recon,
                db_recon,
                schema_recon,
                scan_recon,
                processing_recon,
                token_recon,
            )
            .await;
        });

        // UPnP: map the listen port at startup and keep renewing the lease so
        // NAT'd deployments don't silently lose inbound connectivity after ~1h.
        let token_upnp = cancel_token.clone();
        let upnp_loop_result = upnp_result.clone();
        let upnp_port = config.listen_port;
        let upnp_handle = tokio::spawn(async move {
            upnp_renewal_loop(upnp_loop_result, upnp_port, token_upnp).await;
        });

        // Maintenance: start queued torrents as concurrency slots free up, and
        // apply the seeding policy (stop seeding / remove + delete payload) to
        // torrents that have finished.
        let token_maint = cancel_token.clone();
        let session_maint = session.clone();
        let db_maint = db.clone();
        let schema_maint = schema.clone();
        let config_maint = config.clone();
        let queue_maint = download_queue.clone();
        let processing_maint = processing.clone();
        let maintenance_handle = tokio::spawn(async move {
            maintenance_loop(
                session_maint,
                db_maint,
                schema_maint,
                config_maint,
                queue_maint,
                processing_maint,
                token_maint,
            )
            .await;
        });

        // Torrents on a share pause while it is down and resume when it is back.
        let share_watch_handle = tokio::spawn(super::share_watch::watch_loop(
            session.clone(),
            db.clone(),
            cancel_token.clone(),
        ));

        let started_download_dir = config.download_dir.clone();
        let started_session_dir = config.session_dir.clone();
        let started_listen_port = config.listen_port;
        let started_enable_dht = config.enable_dht;
        let started_seed_ratio_limit = config.seed_ratio_limit;
        let started_seed_time_minutes = config.seed_time_minutes;
        let started_remove_after_import = config.remove_after_import;

        let runtime = Arc::new(TorrentRuntime {
            session,
            config,
            db,
            schema,
            event_tx,
            completed,
            processing,
            download_queue,
            download_dir_error: RwLock::new(download_dir_error),
            session_dir_problem,
            cancel_token,
            progress_handle,
            db_sync_handle,
            completion_handle,
            reconcile_handle,
            maintenance_handle,
            upnp_handle,
            share_watch_handle,
        });

        *self.inner.write().await = Some(runtime);
        info!(
            service = "torrent",
            download_dir = %started_download_dir.display(),
            session_dir = %started_session_dir.display(),
            listen_port = started_listen_port,
            enable_dht = started_enable_dht,
            seed_ratio_limit = started_seed_ratio_limit,
            seed_time_minutes = started_seed_time_minutes,
            remove_after_import = started_remove_after_import,
            "Torrent service started: download_dir={}, session_dir={}, listen_port={}, enable_dht={}, seed_ratio_limit={}, seed_time_minutes={}, remove_after_import={}",
            started_download_dir.display(),
            started_session_dir.display(),
            started_listen_port,
            started_enable_dht,
            started_seed_ratio_limit,
            started_seed_time_minutes,
            started_remove_after_import
        );
        Ok(())
    }

    async fn stop(&self) -> Result<()> {
        const SESSION_STOP_TIMEOUT: Duration = Duration::from_secs(8);
        let started = std::time::Instant::now();
        info!(
            service = "torrent",
            "Torrent service stopping: canceling background loops and shutting down runtime"
        );
        let previous = self.inner.write().await.take();
        if let Some(arc_r) = previous {
            arc_r.cancel_token.cancel();
            // Stopped here even while something still holds the runtime, so a start that follows
            // (after moving the download folder) can listen on the same port.
            if tokio::time::timeout(SESSION_STOP_TIMEOUT, arc_r.session.stop())
                .await
                .is_err()
            {
                warn!(
                    service = "torrent",
                    timeout_secs = SESSION_STOP_TIMEOUT.as_secs(),
                    "Torrent librqbit session stop timed out after {}s; continuing worker shutdown",
                    SESSION_STOP_TIMEOUT.as_secs()
                );
            }
            match Arc::try_unwrap(arc_r) {
                Ok(runtime) => runtime.shutdown().await,
                Err(arc_r) => {
                    warn!(
                        service = "torrent",
                        strong_refs = Arc::strong_count(&arc_r),
                        "Torrent runtime still referenced during stop; cancellation signaled to workers"
                    );
                }
            }
        }
        info!(
            service = "torrent",
            elapsed_ms = started.elapsed().as_millis() as u64,
            "Torrent service stopped in {}ms: runtime and background loops shut down",
            started.elapsed().as_millis()
        );
        Ok(())
    }

    async fn health(&self) -> Result<ServiceHealth> {
        let runtime = self.inner.read().await;
        let Some(runtime) = runtime.as_ref() else {
            return Ok(ServiceHealth::degraded("torrent service not started"));
        };
        if runtime.progress_handle.is_finished()
            || runtime.db_sync_handle.is_finished()
            || runtime.completion_handle.is_finished()
            || runtime.reconcile_handle.is_finished()
            || runtime.maintenance_handle.is_finished()
            || runtime.upnp_handle.is_finished()
        {
            return Ok(ServiceHealth::degraded(
                "one or more torrent background workers exited unexpectedly",
            ));
        }
        if let Some(problem) = runtime.download_dir_error.read().clone() {
            return Ok(ServiceHealth::degraded(problem));
        }
        Ok(ServiceHealth::healthy())
    }
}

// -----------------------------------------------------------------------------
// Background loops (with cancellation)
// -----------------------------------------------------------------------------

async fn progress_loop(
    session: Arc<Session>,
    event_tx: broadcast::Sender<TorrentEvent>,
    completed: Arc<RwLock<std::collections::HashSet<String>>>,
    cancel: CancellationToken,
) {
    let mut interval = tokio::time::interval(Duration::from_secs(1));
    loop {
        tokio::select! {
            _ = cancel.cancelled() => break,
            _ = interval.tick() => {
                let ids: Vec<usize> =
                    session.with_torrents(|iter| iter.map(|(id, _)| id).collect());
                for id in ids {
                    if let Some(handle) = session.get(TorrentIdOrHash::Id(id)) {
                        let stats = handle.stats();
                        let info_hash = get_info_hash_hex(&handle);
                        let name = handle.name().unwrap_or_else(|| "Unknown".to_string());
                        let progress = progress_ratio(stats.progress_bytes, stats.total_bytes);

                        if progress >= 1.0 && !completed.read().contains(&info_hash) {
                            completed.write().insert(info_hash.clone());
                            let _ = event_tx.send(TorrentEvent::Completed {
                                id,
                                info_hash: info_hash.clone(),
                                name: name.clone(),
                            });
                        }

                        let (download_speed, upload_speed, peers) = stats
                            .live
                            .as_ref()
                            .map(|live| {
                                let dl = (live.download_speed.mbps * 125000.0) as u64;
                                let ul = (live.upload_speed.mbps * 125000.0) as u64;
                                (dl, ul, live.snapshot.peer_stats.live)
                            })
                            .unwrap_or((0, 0, 0));

                        let state = torrent_state_from_stats(&stats.state, progress);

                        let _ = event_tx.send(TorrentEvent::Progress {
                            id,
                            info_hash,
                            progress,
                            download_speed,
                            upload_speed,
                            peers: usize::try_from(peers).unwrap_or_default(),
                            state,
                        });
                    }
                }
            }
        }
    }
}

async fn db_sync_loop(
    session: Arc<Session>,
    db: Database,
    completed: Arc<RwLock<std::collections::HashSet<String>>>,
    schema: LibrarianSchema,
    cancel: CancellationToken,
) {
    let mut interval = tokio::time::interval(Duration::from_secs(10));
    let auth_user = database::system_auth_user();
    loop {
        tokio::select! {
            _ = cancel.cancelled() => break,
            _ = interval.tick() => {
                let outcome = tokio::select! {
                    _ = cancel.cancelled() => break,
                    outcome = database::sync_session_to_database(&session, &db, &schema, &auth_user) => outcome,
                };
                if let Err(error) = outcome {
                    tracing::trace!(error = %error, "db_sync iteration failed");
                }
            }
        }
    }
    let _ = completed;
}

/// Listens for `TorrentEvent::Completed` and processes the finished torrent's
/// files (creates media file records and queues ffprobe analysis).
/// This runs once per torrent completion rather than polling every 10 seconds.
///
/// Completion events are *dispatched* here but processed on a separate spawned
/// task (see [`process_completed_torrent_core`]) so this loop keeps draining the
/// broadcast channel instead of blocking on (potentially slow) file
/// matching/copy/analysis work. Previously, processing ran synchronously inline,
/// so a big import could make this receiver lag behind the shared
/// Progress-event channel; a `Completed` event skipped by `RecvError::Lagged`
/// was then lost forever. The `processing` set still dedupes concurrent runs
/// for the same torrent (e.g. a duplicate event, or a race with the
/// reconciliation sweep below).
async fn completion_handler_loop(
    session: Arc<Session>,
    db: Database,
    scan_service: Arc<LibraryScanService>,
    mut event_rx: broadcast::Receiver<TorrentEvent>,
    processing: Arc<Mutex<std::collections::HashSet<String>>>,
    cancel: CancellationToken,
) {
    let auth_user = database::system_auth_user();
    // How many files of each torrent have finished, to notice when another one does.
    let mut finished_files: std::collections::HashMap<String, usize> =
        std::collections::HashMap::new();

    loop {
        tokio::select! {
            _ = cancel.cancelled() => break,
            result = event_rx.recv() => {
                let event = match result {
                    Ok(e) => e,
                    Err(broadcast::error::RecvError::Lagged(n)) => {
                        warn!(
                            skipped = n,
                            "Completion handler lagged behind event stream; skipped {} events",
                            n
                        );
                        continue;
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                };

                let (info_hash, name) = match event {
                    TorrentEvent::Completed { info_hash, name, .. } => (info_hash, name),
                    TorrentEvent::Progress { info_hash, .. } => {
                        if let Some(finished) = finished_file_count(&session, &info_hash) {
                            match finished_files.insert(info_hash.clone(), finished) {
                                None => scan_service
                                    .request_identification(&info_hash, IdentifyTrigger::Observed),
                                Some(before) if finished > before => scan_service
                                    .request_identification(&info_hash, IdentifyTrigger::FileFinished),
                                Some(_) => {}
                            }
                        }
                        continue;
                    }
                    TorrentEvent::Removed { info_hash, .. } => {
                        finished_files.remove(&info_hash);
                        let scan = scan_service.clone();
                        tokio::spawn(async move { scan.forget_identification(&info_hash).await });
                        continue;
                    }
                    _ => continue,
                };

                if !processing.lock().insert(info_hash.clone()) {
                    info!(
                        info_hash = %info_hash,
                        torrent_name = %name,
                        "Completed-torrent processing already in flight; skipping duplicate trigger: info_hash={}",
                        info_hash
                    );
                    continue;
                }

                info!(
                    info_hash = %info_hash,
                    torrent_name = %name,
                    "Torrent completed, processing files for analysis: info_hash={}, name='{}'",
                    info_hash,
                    name
                );

                let session_task = session.clone();
                let db_task = db.clone();
                let scan_task = scan_service.clone();
                let user_task = auth_user.clone();
                let processing_task = processing.clone();
                let info_hash_task = info_hash.clone();
                let name_task = name.clone();
                tokio::spawn(async move {
                    let outcome = process_completed_torrent_core(
                        &session_task,
                        &db_task,
                        &scan_task,
                        &user_task,
                        &info_hash_task,
                        None,
                    )
                    .await;
                    log_completed_torrent_outcome(&info_hash_task, &name_task, &outcome);
                    processing_task.lock().remove(&info_hash_task);
                });
            }
        }
    }
}

/// How many of a torrent's files have finished. `None` until its file list is known.
fn finished_file_count(session: &Arc<Session>, info_hash: &str) -> Option<usize> {
    let hash = database::hex_to_info_hash(info_hash).ok()?;
    let handle = session.get(TorrentIdOrHash::Hash(hash))?;
    let metadata = handle.metadata.load_full()?;
    let stats = handle.stats();
    Some(
        metadata
            .file_infos
            .iter()
            .zip(&stats.file_progress)
            .filter(|(file, progress)| file.len > 0 && **progress >= file.len)
            .count(),
    )
}

/// Core processing for a single completed torrent: reads file rows from the
/// active session and imports them via the library scan service.
///
/// Shared by the completion-event handler, the manual
/// [`TorrentService::process_completed_torrent`] API, and the reconciliation
/// sweep so all three entrypoints share one implementation. Returns `Ok(None)`
/// when the torrent has no active session handle (nothing to process, caller
/// should not touch post-process status so a later retry stays possible), and
/// `Ok(Some(summary))` once `process_torrent_source_files` has actually run.
async fn process_completed_torrent_core(
    session: &Arc<Session>,
    db: &Database,
    scan_service: &Arc<LibraryScanService>,
    auth_user: &AuthUser,
    info_hash: &str,
    library_override: Option<String>,
) -> Result<Option<SourceProcessSummary>> {
    let Some(rows) = database::completed_torrent_file_rows(session, db, info_hash).await? else {
        return Ok(None);
    };

    let files = rows
        .into_iter()
        .filter(|row| !row.is_excluded)
        .map(|row| SourceFileImport {
            source_path: row.file_path,
            relative_path: row.relative_path,
            file_size: row.file_size,
            downloaded_bytes: row.downloaded_bytes,
            file_index: Some(row.file_index),
        })
        .collect::<Vec<_>>();

    let summary = scan_service
        .process_torrent_source_files(auth_user, info_hash, library_override, files)
        .await;
    // What it was grabbed for has had its turn. Now work out everything else in it.
    scan_service.request_identification(info_hash, IdentifyTrigger::Finished);
    Ok(Some(summary))
}

fn log_completed_torrent_outcome(
    info_hash: &str,
    name: &str,
    outcome: &Result<Option<SourceProcessSummary>>,
) {
    match outcome {
        Ok(Some(summary)) if summary.success => info!(
            info_hash = %info_hash,
            torrent_name = %name,
            processed = summary.files_processed,
            "Completed torrent post-processing finished: info_hash={}, name='{}', processed={}",
            info_hash,
            name,
            summary.files_processed
        ),
        Ok(Some(summary)) => warn!(
            info_hash = %info_hash,
            torrent_name = %name,
            processed = summary.files_processed,
            failed = summary.files_failed,
            error = ?summary.error,
            "Completed torrent post-processing did not fully succeed: info_hash={}, name='{}', processed={}, failed={}, error={:?}",
            info_hash,
            name,
            summary.files_processed,
            summary.files_failed,
            summary.error
        ),
        Ok(None) => warn!(
            info_hash = %info_hash,
            torrent_name = %name,
            "Skipping completed-file processing: torrent was not found in active session"
        ),
        Err(e) => warn!(
            error = %e,
            info_hash = %info_hash,
            torrent_name = %name,
            "Failed to read completed torrent file list: info_hash={}, name='{}', error={}",
            info_hash,
            name,
            e
        ),
    }
}

/// Periodic safety net for [`completion_handler_loop`]: finds torrents that
/// finished downloading but whose completed-file post-processing never ran
/// (or never reached a terminal status) — e.g. because their `Completed` event
/// was dropped by a lagging broadcast receiver — and re-enqueues them through
/// [`process_completed_torrent_core`], the same entrypoint the event handler
/// uses. Runs every 5 minutes for the lifetime of the service.
async fn reconciliation_sweep_loop(
    session: Arc<Session>,
    db: Database,
    schema: LibrarianSchema,
    scan_service: Arc<LibraryScanService>,
    processing: Arc<Mutex<std::collections::HashSet<String>>>,
    cancel: CancellationToken,
) {
    let mut interval = tokio::time::interval(Duration::from_secs(5 * 60));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            _ = cancel.cancelled() => break,
            _ = interval.tick() => {
                let outcome = tokio::select! {
                    _ = cancel.cancelled() => break,
                    outcome = run_reconciliation_sweep(&session, &db, &schema, &scan_service, &processing) => outcome,
                };
                if let Err(e) = outcome {
                    warn!(
                        error = %e,
                        "Torrent completion reconciliation sweep failed: error={}",
                        e
                    );
                }
            }
        }
    }
}

async fn run_reconciliation_sweep(
    session: &Arc<Session>,
    db: &Database,
    schema: &LibrarianSchema,
    scan_service: &Arc<LibraryScanService>,
    processing: &Arc<Mutex<std::collections::HashSet<String>>>,
) -> Result<()> {
    let user = database::system_auth_user();

    reconcile_orphaned_torrents(session, db, schema, &user).await;

    let candidates = database::find_unprocessed_completed_torrents(db).await?;
    if candidates.is_empty() {
        return Ok(());
    }

    info!(
        count = candidates.len(),
        "Reconciliation sweep found completed torrents missing post-processing: count={}",
        candidates.len()
    );

    for torrent in candidates {
        if !processing.lock().insert(torrent.info_hash.clone()) {
            // Already being handled by the event path or a previous sweep tick.
            continue;
        }

        let session_task = session.clone();
        let db_task = db.clone();
        let scan_task = scan_service.clone();
        let user_task = user.clone();
        let processing_task = processing.clone();
        let info_hash_task = torrent.info_hash.clone();
        let name_task = torrent.name.clone();
        tokio::spawn(async move {
            let outcome = process_completed_torrent_core(
                &session_task,
                &db_task,
                &scan_task,
                &user_task,
                &info_hash_task,
                None,
            )
            .await;
            log_completed_torrent_outcome(&info_hash_task, &name_task, &outcome);
            processing_task.lock().remove(&info_hash_task);
        });
    }

    Ok(())
}

// -----------------------------------------------------------------------------
// Download queue + seeding policy
// -----------------------------------------------------------------------------

/// Runs the two policies that need periodic evaluation:
///
/// 1. **Download queue** — torrents started paused because
///    `torrent.max_concurrent` was reached get unpaused as slots free up.
///    Without this they stayed paused indefinitely: nothing ever reconsidered
///    them after the download that filled the last slot finished.
/// 2. **Seeding policy** — completed torrents are stopped (and optionally
///    removed with their payload) once `torrent.seed_ratio_limit` /
///    `torrent.seed_time_minutes` are satisfied. See
///    [`crate::services::torrent::seeding`] for the pure decision logic.
#[allow(clippy::too_many_arguments)]
async fn maintenance_loop(
    session: Arc<Session>,
    db: Database,
    schema: LibrarianSchema,
    config: TorrentServiceConfig,
    download_queue: Arc<Mutex<VecDeque<String>>>,
    processing: Arc<Mutex<std::collections::HashSet<String>>>,
    cancel: CancellationToken,
) {
    let mut interval = tokio::time::interval(MAINTENANCE_INTERVAL);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            _ = cancel.cancelled() => break,
            _ = interval.tick() => {
                let sweep = async {
                    start_queued_downloads(&session, &config, &download_queue).await;
                    if let Err(e) = enforce_seeding_policy(
                        &session,
                        &db,
                        &schema,
                        &config,
                        &processing,
                    )
                    .await
                    {
                        warn!(
                            error = %e,
                            "Torrent seeding policy sweep failed: error={}",
                            e
                        );
                    }
                };
                tokio::select! {
                    _ = cancel.cancelled() => break,
                    _ = sweep => {}
                }
            }
        }
    }
}

/// Unpause queued torrents, oldest first, while download slots are available.
async fn start_queued_downloads(
    session: &Arc<Session>,
    config: &TorrentServiceConfig,
    download_queue: &Arc<Mutex<VecDeque<String>>>,
) {
    if download_queue.lock().is_empty() {
        return;
    }
    let mut slots = free_download_slots(config.max_concurrent, count_active_downloads(session));

    while slots > 0 {
        let Some(info_hash) = download_queue.lock().pop_front() else {
            break;
        };
        let Some(handle) = database::session_handle(session, &info_hash) else {
            // Removed from the session since it was queued; drop it silently.
            continue;
        };
        let stats = handle.stats();
        if progress_ratio(stats.progress_bytes, stats.total_bytes) >= 1.0 {
            // Finished while queued (e.g. files were already on disk).
            continue;
        }
        match session.unpause(&handle).await {
            Ok(()) => {
                slots -= 1;
                info!(
                    info_hash = %info_hash,
                    torrent_name = %handle.name().unwrap_or_else(|| "Unknown".to_string()),
                    max_concurrent = config.max_concurrent,
                    "Started queued torrent now that a download slot is free: info_hash={}, name='{}', max_concurrent={}",
                    info_hash,
                    handle.name().unwrap_or_else(|| "Unknown".to_string()),
                    config.max_concurrent
                );
            }
            Err(e) => {
                warn!(
                    info_hash = %info_hash,
                    error = %e,
                    "Failed to start queued torrent, leaving it queued: info_hash={}, error={}",
                    info_hash,
                    e
                );
                download_queue.lock().push_back(info_hash);
                break;
            }
        }
    }
}

/// Apply [`decide_seeding_action`] to every torrent that has finished
/// downloading. Entity-layer writes only: the `Torrent`/`TorrentFile` rows are
/// deleted through the generated mutations, whose lifecycle hook also stops the
/// torrent and removes its payload.
async fn enforce_seeding_policy(
    session: &Arc<Session>,
    db: &Database,
    schema: &LibrarianSchema,
    config: &TorrentServiceConfig,
    processing: &Arc<Mutex<std::collections::HashSet<String>>>,
) -> Result<()> {
    let rules = config.seeding_rules();
    if rules.seeds_indefinitely() {
        return Ok(());
    }

    let auth_user = database::system_auth_user();

    let now = Utc::now();
    for torrent in database::find_completed_torrents(db).await? {
        let Some(handle) = database::session_handle(session, &torrent.info_hash) else {
            continue;
        };
        // Never touch a torrent whose files are being imported right now.
        if processing.lock().contains(&torrent.info_hash) {
            continue;
        }

        let stats = handle.stats();
        let facts = SeedingFacts {
            // The row's cumulative total plus whatever the live session has
            // uploaded since the last db sync tick. `stats.uploaded_bytes` on
            // its own is per-session and resets on restart, so it would
            // under-report the share ratio after every restart.
            uploaded_bytes: Torrent::accumulate_uploaded_bytes(
                torrent.uploaded_bytes_total,
                torrent.uploaded_bytes,
                stats.uploaded_bytes as i64,
            ),
            total_bytes: stats.total_bytes as i64,
            completed_at: parse_timestamp(torrent.completed_at.as_deref()),
            post_process_status: torrent.post_process_status.clone(),
            // Private-tracker floors recorded at grab time.
            minimum_ratio: torrent.minimum_ratio,
            minimum_seed_time_minutes: torrent.minimum_seed_time_minutes.map(i64::from),
        };
        let is_paused = matches!(stats.state, librqbit::TorrentStatsState::Paused);
        let ratio = crate::services::torrent::seeding::share_ratio(&facts);

        match decide_seeding_action(&rules, &facts, now, is_paused) {
            SeedingAction::Continue => {}
            SeedingAction::StopSeeding => match session.pause(&handle).await {
                Ok(()) => info!(
                    info_hash = %torrent.info_hash,
                    torrent_name = %torrent.name,
                    ratio = ratio,
                    seed_ratio_limit = rules.ratio_limit,
                    seed_time_minutes = rules.time_minutes,
                    "Stopped seeding '{}' ({}): seeding rules satisfied at ratio {:.3} (limit {}, time limit {} min); files kept",
                    torrent.name,
                    torrent.info_hash,
                    ratio,
                    rules.ratio_limit,
                    rules.time_minutes
                ),
                Err(e) => warn!(
                    info_hash = %torrent.info_hash,
                    torrent_name = %torrent.name,
                    error = %e,
                    "Failed to stop seeding '{}' ({}): error={}",
                    torrent.name,
                    torrent.info_hash,
                    e
                ),
            },
            SeedingAction::RemoveAndDeleteFiles => {
                // `delete_files = true`: the library copy is a hardlink into
                // the media tree, so unlinking the download payload leaves the
                // imported file intact. The generated delete's lifecycle hook
                // stops the torrent and removes its payload once committed.
                if let Err(e) = database::delete_torrent_with_files(
                    db,
                    schema,
                    &auth_user,
                    &torrent.info_hash,
                    true,
                )
                .await
                {
                    warn!(
                        info_hash = %torrent.info_hash,
                        torrent_name = %torrent.name,
                        error = %e,
                        "Failed to remove imported torrent '{}' ({}) after seeding: error={}",
                        torrent.name,
                        torrent.info_hash,
                        e
                    );
                    continue;
                }
                info!(
                    info_hash = %torrent.info_hash,
                    torrent_name = %torrent.name,
                    ratio = ratio,
                    "Removed imported torrent '{}' ({}) and deleted its download payload: import completed and seeding rules satisfied at ratio {:.3}",
                    torrent.name,
                    torrent.info_hash,
                    ratio
                );
            }
        }
    }

    Ok(())
}

/// Parse an entity timestamp (`%Y-%m-%dT%H:%M:%S%.3fZ` and other RFC 3339
/// shapes) into a UTC instant.
fn parse_timestamp(value: Option<&str>) -> Option<chrono::DateTime<Utc>> {
    let value = value?;
    chrono::DateTime::parse_from_rfc3339(value)
        .ok()
        .map(|dt| dt.with_timezone(&Utc))
        .or_else(|| {
            chrono::NaiveDateTime::parse_from_str(value, "%Y-%m-%dT%H:%M:%S%.f")
                .ok()
                .map(|naive| naive.and_utc())
        })
}

/// Mark rows the database still thinks are downloading but that the live
/// session has never heard of.
///
/// `restore_from_database` runs at startup, long before this sweep's first
/// tick, so anything still missing here really is orphaned — its resume data
/// was lost or its magnet could not be re-resolved. Without this the UI showed
/// such a torrent stuck at "downloading" with 0 peers indefinitely, which is
/// indistinguishable from "torrent downloading doesn't work".
async fn reconcile_orphaned_torrents(
    session: &Arc<Session>,
    db: &Database,
    schema: &LibrarianSchema,
    auth_user: &AuthUser,
) {
    let active = match database::find_active_torrents(db).await {
        Ok(rows) => rows,
        Err(e) => {
            warn!(
                error = %e,
                "Failed to list in-progress torrents for orphan reconciliation: error={}",
                e
            );
            return;
        }
    };

    for torrent in active {
        if database::session_handle(session, &torrent.info_hash).is_some() {
            continue;
        }
        warn!(
            info_hash = %torrent.info_hash,
            torrent_name = %torrent.name,
            state = %torrent.state,
            progress = torrent.progress,
            "Torrent '{}' ({}) is recorded as '{}' at {:.1}% but is not in the torrent session; marking it as errored so it stops showing as an active download",
            torrent.name,
            torrent.info_hash,
            torrent.state,
            torrent.progress * 100.0
        );
        if let Err(e) =
            database::update_state(db, schema, auth_user, &torrent.info_hash, "error").await
        {
            warn!(
                info_hash = %torrent.info_hash,
                error = %e,
                "Failed to mark orphaned torrent as errored: info_hash={}, error={}",
                torrent.info_hash,
                e
            );
        }
    }
}

/// Keeps the UPnP port mapping alive for the lifetime of the service. Each
/// mapping is leased for 3600s by [`perform_upnp`]; renewing every 40 minutes
/// keeps it from expiring on NAT'd deployments. Only logs on a state change
/// (success after failure, or a fresh failure) so a healthy renewal doesn't
/// spam the log every cycle.
async fn upnp_renewal_loop(
    upnp_result: Arc<RwLock<Option<UpnpResult>>>,
    port: u16,
    cancel: CancellationToken,
) {
    let mut interval = tokio::time::interval(Duration::from_secs(40 * 60));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut last_success: Option<bool> = None;

    loop {
        tokio::select! {
            _ = cancel.cancelled() => break,
            _ = interval.tick() => {
                let result = if port == 0 {
                    UpnpResult {
                        success: false,
                        tcp_forwarded: false,
                        udp_forwarded: false,
                        local_ip: None,
                        external_ip: None,
                        error: Some("Listen port is set to 0 (random)".to_string()),
                    }
                } else {
                    let upnp_res = tokio::select! {
                        _ = cancel.cancelled() => break,
                        res = tokio::task::spawn_blocking(move || perform_upnp(port)) => res,
                    };
                    upnp_res.unwrap_or_else(|_| UpnpResult {
                        success: false,
                        tcp_forwarded: false,
                        udp_forwarded: false,
                        local_ip: None,
                        external_ip: None,
                        error: Some("UPnP task panicked".to_string()),
                    })
                };

                if last_success != Some(result.success) {
                    if result.success {
                        info!(
                            port = port,
                            external_ip = ?result.external_ip,
                            "UPnP port mapping renewed successfully (port={})",
                            port
                        );
                    } else {
                        warn!(
                            port = port,
                            error = ?result.error,
                            "UPnP port mapping renewal failed (port={}): {:?}",
                            port,
                            result.error
                        );
                    }
                }
                last_success = Some(result.success);

                *upnp_result.write() = Some(result);
            }
        }
    }
}

// -----------------------------------------------------------------------------
// Helpers used by runtime and public API
// -----------------------------------------------------------------------------

async fn get_torrent_info_impl(session: &Session, id: usize) -> Result<TorrentInfo> {
    let handle = session
        .get(TorrentIdOrHash::Id(id))
        .context("Torrent not found")?;
    let stats = handle.stats();
    let info_hash = get_info_hash_hex(&handle);
    let name = handle.name().unwrap_or_else(|| "Unknown".to_string());
    let progress = progress_ratio(stats.progress_bytes, stats.total_bytes);
    let state = torrent_state_from_stats(&stats.state, progress);
    let (download_speed, upload_speed, peers) = stats
        .live
        .as_ref()
        .map(|live| {
            let dl = (live.download_speed.mbps * 125000.0) as u64;
            let ul = (live.upload_speed.mbps * 125000.0) as u64;
            (dl, ul, live.snapshot.peer_stats.live)
        })
        .unwrap_or((0, 0, 0));

    let files = get_torrent_files_list(&handle);
    let folder = handle.output_folder().to_string_lossy().into_owned();
    let status_detail =
        super::share_watch::waiting_message(&info_hash, &folder).or_else(|| stats.error.clone());
    Ok(TorrentInfo {
        status_detail,
        id,
        info_hash,
        name,
        state,
        progress,
        size: stats.total_bytes,
        downloaded: stats.progress_bytes,
        uploaded: stats.uploaded_bytes,
        download_speed,
        upload_speed,
        peers: usize::try_from(peers).unwrap_or_default(),
        seeds: 0,
        // The session's real output folder for this torrent, not the
        // service-wide download dir: librqbit puts multi-file torrents in a
        // per-torrent sub-folder, so reconstructing the path from the config
        // produced a `save_path` (and file paths) that did not exist on disk
        // whenever the sub-folder name differed from `handle.name()`.
        save_path: handle.output_folder().to_string_lossy().to_string(),
        files,
    })
}

/// Verify a configured directory exists (creating it if needed) and is actually
/// writable. `create_dir_all` alone succeeds on an existing read-only
/// directory, so the probe file is what catches a mounted-but-not-writable
/// download path.
async fn ensure_writable_dir(dir: &Path) -> Result<()> {
    let text = dir.to_string_lossy();
    if crate::services::library_storage::is_smb_uri(&text) {
        return ensure_writable_share_dir(&text)
            .await
            .map_err(|error| anyhow::anyhow!("{error}"));
    }
    tokio::fs::create_dir_all(dir)
        .await
        .with_context(|| format!("could not create directory '{}'", dir.display()))?;
    let probe = dir.join(format!(".librarian-write-test-{}", Uuid::new_v4()));
    tokio::fs::write(&probe, b"")
        .await
        .with_context(|| format!("directory '{}' is not writable", dir.display()))?;
    let _ = tokio::fs::remove_file(&probe).await;
    Ok(())
}

fn is_unavailable_text(message: &str) -> bool {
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

/// The same check for a download folder on a share: make it, then write and remove a probe file
/// through the share.
pub async fn ensure_writable_share_dir(
    dir: &str,
) -> crate::services::library_storage::StorageResult<()> {
    use crate::services::library_storage::{PlaceMode, Storage, StorageLocation, library_storage};
    let location = StorageLocation::parse(dir).map_err(|error| {
        crate::services::library_storage::StorageError::new(
            crate::services::library_storage::StorageErrorKind::Other,
            format!("'{dir}' is not a valid share folder: {error}"),
        )
    })?;
    let root = location.root_path();
    let storage = library_storage().for_path(&root).await?;
    storage.create_dir_all(&root).await?;
    let probe = root.join(&format!(".librarian-write-test-{}", Uuid::new_v4()));
    storage
        .put_from_reader(
            Box::new(std::io::Cursor::new(Vec::<u8>::new())),
            &probe,
            PlaceMode::NoClobber,
        )
        .await?;
    let _ = storage.remove_file(&probe).await;
    Ok(())
}

/// Whether a newly added torrent has to start paused because
/// `torrent.max_concurrent` is already reached. `0` disables the limit.
fn should_start_paused(max_concurrent: usize, active_downloads: usize) -> bool {
    max_concurrent > 0 && active_downloads >= max_concurrent
}

/// How many queued torrents may be started right now. `max_concurrent == 0`
/// means unlimited.
fn free_download_slots(max_concurrent: usize, active_downloads: usize) -> usize {
    if max_concurrent == 0 {
        return usize::MAX;
    }
    max_concurrent.saturating_sub(active_downloads)
}

fn count_active_downloads(session: &Session) -> usize {
    use librqbit::TorrentStatsState;

    session.with_torrents(|iter| {
        iter.filter(|(_, handle)| {
            let stats = handle.stats();
            match stats.state {
                TorrentStatsState::Initializing { .. } => true,
                TorrentStatsState::Live => stats.progress_bytes < stats.total_bytes,
                TorrentStatsState::Paused | TorrentStatsState::Error => false,
            }
        })
        .count()
    })
}

/// Live file list for a torrent, with the paths librqbit actually writes to
/// (`handle.output_folder()` joined with each file's relative name).
fn get_torrent_files_list(handle: &Arc<librqbit::ManagedTorrent>) -> Vec<TorrentFile> {
    let mut files = Vec::new();
    if let Some(metadata) = handle.metadata.load_full() {
        let stats = handle.stats();
        let output_folder = handle.output_folder();
        for (idx, file_info) in metadata.file_infos.iter().enumerate() {
            let file_progress = stats.file_progress.get(idx).copied().unwrap_or(0);
            let size = file_info.len;
            let progress = if size > 0 {
                (file_progress as f64 / size as f64).min(1.0)
            } else {
                0.0
            };
            let path = output_folder
                .join(file_info.relative_filename.to_string_lossy().as_ref())
                .to_string_lossy()
                .to_string();
            files.push(TorrentFile {
                index: idx,
                path,
                size,
                progress,
            });
        }
    }
    files
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_magnets_reach_librqbit_as_links() {
        // Anything else librqbit would fetch over HTTP itself, with no destination policy.
        assert!(is_magnet_uri("magnet:?xt=urn:btih:abc"));
        assert!(is_magnet_uri("  MAGNET:?xt=urn:btih:abc"));
        assert!(is_magnet_uri("0123456789abcdef0123456789abcdef01234567"));
        assert!(!is_magnet_uri("http://127.0.0.1:9117/dl/x.torrent"));
        assert!(!is_magnet_uri("https://indexer.example/a.torrent"));
        assert!(!is_magnet_uri("file:///etc/passwd"));
        assert!(!is_magnet_uri(""));
    }

    // -------------------------------------------------------------------------
    // Concurrency limit (pause-on-max-concurrent + queue drain)
    // -------------------------------------------------------------------------

    #[test]
    fn zero_max_concurrent_means_unlimited() {
        assert!(!should_start_paused(0, 0));
        assert!(!should_start_paused(0, 1_000));
        assert_eq!(free_download_slots(0, 1_000), usize::MAX);
    }

    #[test]
    fn new_torrents_start_paused_only_at_the_limit() {
        assert!(!should_start_paused(3, 0));
        assert!(!should_start_paused(3, 2));
        assert!(should_start_paused(3, 3));
        // Over the limit (e.g. the limit was lowered while downloads ran).
        assert!(should_start_paused(3, 5));
    }

    #[test]
    fn free_slots_track_the_limit_and_never_underflow() {
        assert_eq!(free_download_slots(3, 0), 3);
        assert_eq!(free_download_slots(3, 2), 1);
        assert_eq!(free_download_slots(3, 3), 0);
        // More active downloads than the limit allows (e.g. the limit was
        // lowered at runtime): saturating keeps the maintenance loop from
        // wrapping around and unpausing the whole queue.
        assert_eq!(free_download_slots(3, 9), 0);
    }

    #[test]
    fn a_torrent_paused_at_the_limit_becomes_startable_when_a_slot_frees() {
        let max = 2;
        // Two active downloads: the third add is queued.
        assert!(should_start_paused(max, 2));
        assert_eq!(free_download_slots(max, 2), 0);
        // One finishes; the queued torrent now has a slot.
        assert_eq!(free_download_slots(max, 1), 1);
    }

    // -------------------------------------------------------------------------
    // Timestamp parsing for the seeding clock
    // -------------------------------------------------------------------------

    #[test]
    fn parses_the_entity_timestamp_format() {
        // Exactly what `now_iso_string` in database.rs writes to `completedAt`.
        let parsed = parse_timestamp(Some("2026-09-07T01:03:27.657Z")).expect("should parse");
        assert_eq!(
            parsed.to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
            "2026-09-07T01:03:27.657Z"
        );
    }

    #[test]
    fn parses_a_timestamp_without_a_zone_as_utc() {
        let parsed = parse_timestamp(Some("2026-09-07T01:03:27.657")).expect("should parse");
        assert_eq!(
            parsed.to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
            "2026-09-07T01:03:27.657Z"
        );
    }

    #[test]
    fn unparseable_or_missing_timestamps_are_none() {
        assert!(parse_timestamp(None).is_none());
        assert!(parse_timestamp(Some("")).is_none());
        assert!(parse_timestamp(Some("not a date")).is_none());
    }

    // -------------------------------------------------------------------------
    // Seeding rules wired from settings
    // -------------------------------------------------------------------------

    #[test]
    fn config_defaults_map_onto_the_seeding_rules() {
        let rules = TorrentServiceConfig::default().seeding_rules();
        assert_eq!(rules.ratio_limit, 1.0);
        assert_eq!(rules.time_minutes, 0);
        assert!(!rules.remove_after_import);
        assert!(!rules.seeds_indefinitely());
    }

    #[test]
    fn a_zeroed_seeding_config_seeds_indefinitely() {
        let config = TorrentServiceConfig {
            seed_ratio_limit: 0.0,
            seed_time_minutes: 0,
            ..Default::default()
        };
        assert!(config.seeding_rules().seeds_indefinitely());
    }

    // -------------------------------------------------------------------------
    // Directory validation (no more silent /tmp fallback)
    // -------------------------------------------------------------------------

    #[tokio::test]
    async fn a_creatable_writable_directory_is_accepted() {
        let dir = tempfile::tempdir().expect("tempdir");
        let nested = dir.path().join("downloads/nested");
        ensure_writable_dir(&nested)
            .await
            .expect("nested directory should be created and writable");
        assert!(nested.is_dir());
        // The write probe must not leave anything behind.
        assert_eq!(std::fs::read_dir(&nested).unwrap().count(), 0);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn an_unwritable_directory_is_reported_not_silently_replaced() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().expect("tempdir");
        let readonly = dir.path().join("readonly");
        std::fs::create_dir(&readonly).expect("create dir");
        std::fs::set_permissions(&readonly, std::fs::Permissions::from_mode(0o500))
            .expect("chmod 0500");

        let result = ensure_writable_dir(&readonly).await;

        // Restore permissions so the tempdir can be cleaned up.
        let _ = std::fs::set_permissions(&readonly, std::fs::Permissions::from_mode(0o700));

        // Running as root bypasses the permission bits entirely; the assertion
        // only makes sense for an unprivileged user.
        if unsafe { libc::geteuid() } != 0 {
            let error = result.expect_err("a read-only directory must be rejected");
            assert!(
                format!("{error:#}").contains("not writable"),
                "unexpected error: {error:#}"
            );
        }
    }

    #[tokio::test]
    async fn a_path_that_is_a_file_is_rejected() {
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("not-a-directory");
        std::fs::write(&file, b"x").expect("write file");
        let error = ensure_writable_dir(&file)
            .await
            .expect_err("a file must not be accepted as a download directory");
        assert!(
            format!("{error:#}").contains("could not create directory"),
            "unexpected error: {error:#}"
        );
    }
}

#[cfg(test)]
mod admission_tests {
    use super::*;
    use crate::graphql::entities::{CreateUserInput, UpdateUserInput, User};
    use crate::services::graphql::policy::{AppEntityPolicy, AppFieldPolicy};
    use crate::services::graphql::row_policy::OwnershipRowPolicy;

    fn base_torrent() -> Torrent {
        Torrent {
            id: "t1".to_string(),
            user_id: "u1".to_string(),
            info_hash: "hash".to_string(),
            magnet_uri: None,
            name: "Some.Release".to_string(),
            state: "downloading".to_string(),
            progress: 1.0,
            total_bytes: 100,
            downloaded_bytes: 100,
            uploaded_bytes: 0,
            uploaded_bytes_total: 0,
            delete_files_on_remove: false,
            save_path: "/tmp".to_string(),
            download_path: None,
            source_url: None,
            source_feed_id: None,
            source_indexer_id: None,
            library_id: None,
            identification_kind: None,
            identification_status: None,
            identification_summary: None,
            post_process_status: None,
            post_process_error: None,
            processed_at: None,
            episode_id: Some("ep1".to_string()),
            movie_id: None,
            track_id: None,
            chapter_id: None,
            show_id: Some("show1".to_string()),
            album_id: None,
            audiobook_id: None,
            minimum_ratio: None,
            minimum_seed_time_minutes: None,
            season: None,
            excluded_files: vec![],
            added_at: Utc::now().to_rfc3339(),
            created_at: Utc::now().to_rfc3339(),
            updated_at: Utc::now().to_rfc3339(),
            completed_at: None,
            files: vec![],
            library: None,
            movie: None,
            show: None,
            episode: None,
            track: None,
            chapter: None,
            album: None,
            audiobook: None,
            source_feed: None,
            pending_matches: vec![],
        }
    }

    async fn user(db: &Database) -> User {
        User::insert(
            db,
            CreateUserInput {
                username: uuid::Uuid::new_v4().to_string(),
                email: None,
                password_hash: "fixture password_hash".to_string(),
                role: "member".to_string(),
                display_name: None,
                avatar_url: None,
                is_active: true,
                last_login_at: None,
                phone: None,
                genre_interests: None,
                must_change_password: false,
                two_factor_enabled_at: None,
                recovery_codes_remaining: 0,
                password_changed_at: None,
                totp_secret: None,
                totp_pending_secret: None,
                recovery_codes: None,
            },
        )
        .await
        .unwrap()
    }

    fn member(id: &str) -> AuthUser {
        AuthUser {
            user_id: id.to_string(),
            email: None,
            role: Some("member".to_string()),
        }
    }

    #[test]
    fn existing_runtime_identity_requires_persisted_authorized_owner_and_matching_bindings() {
        let row = base_torrent();
        let owner = member(&row.user_id);
        let scope = database::TorrentCreateScope {
            owner_id: row.user_id.clone(),
            library_id: row.library_id.clone(),
        };
        let empty = TorrentAddMetadata::default();
        assert!(authorize_existing_add(&owner, Some(&row), &scope, &empty).is_ok());
        assert!(authorize_existing_add(&member("foreign"), Some(&row), &scope, &empty).is_err());
        assert!(authorize_existing_add(&owner, None, &scope, &empty).is_err());
        let admin = AuthUser::system_admin();
        assert!(authorize_existing_add(&admin, Some(&row), &scope, &empty).is_ok());
        assert!(authorize_existing_add(&admin, None, &scope, &empty).is_err());
        let mut requested = empty.clone();
        requested.episode_id = Some("other-episode".to_string());
        assert!(authorize_existing_add(&owner, Some(&row), &scope, &requested).is_err());
        requested.episode_id = row.episode_id.clone();
        assert!(authorize_existing_add(&owner, Some(&row), &scope, &requested).is_ok());
        let foreign_scope = database::TorrentCreateScope {
            owner_id: "foreign".to_string(),
            library_id: None,
        };
        assert!(authorize_existing_add(&admin, Some(&row), &foreign_scope, &requested).is_err());
        let no_role = AuthUser {
            role: None,
            ..owner
        };
        assert!(authorize_existing_add(&no_role, Some(&row), &scope, &empty).is_err());
        assert_eq!(row.episode_id.as_deref(), Some("ep1"));
        assert_eq!(row.source_url, None);
    }

    #[tokio::test]
    async fn caller_cannot_manufacture_admin_authority_and_system_needs_no_account() {
        let mut db = Database::new(
            graphql_orm::DbPool::connect("sqlite::memory:")
                .await
                .unwrap(),
        );
        // Match application authorization without installing service lifecycle hooks.
        db.set_entity_policy(AppEntityPolicy);
        db.set_field_policy(AppFieldPolicy);
        db.set_row_policy(OwnershipRowPolicy);
        crate::services::database::bootstrap_schema(&db)
            .await
            .unwrap();
        assert_eq!(
            current_add_actor(&db, &AuthUser::system_admin())
                .await
                .unwrap()
                .user_id,
            "system"
        );
        let user = user(&db).await;
        let claimed_admin = AuthUser::system_admin_for(&user.id);
        assert!(
            !current_add_actor(&db, &claimed_admin)
                .await
                .unwrap()
                .is_admin()
        );
        User::update_by_id(
            &db,
            &user.id,
            UpdateUserInput {
                role: Some("admin".to_string()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert!(
            current_add_actor(&db, &claimed_admin)
                .await
                .unwrap()
                .is_admin()
        );
        User::update_by_id(
            &db,
            &user.id,
            UpdateUserInput {
                is_active: Some(false),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert!(current_add_actor(&db, &claimed_admin).await.is_err());
    }
}
