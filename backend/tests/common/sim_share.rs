//! A simulated SMB share for tests that have no real one.
//!
//! [`SimShare`] answers for every path under `smb://<host>/<share>` and keeps the files in a
//! local temporary folder. It reports what a share can and cannot do (no hard links, no file
//! identity, no change notifications), so the app takes its share code paths: an import into a
//! library on it is a copy that leaves the download alone, never a hard link, and placement is
//! no-clobber through the share's own `put_from_local`. External tools are handed the backing
//! file's local path rather than a loopback URL, which is the one way it is kinder than a real
//! share (see `smb_share.rs` for the real-share tool URL path).

use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use librarian::services::library_storage::{
    DirEntry, EntryMeta, LocalStorage, OpenedRead, PlaceMode, PlaceOutcome, Storage,
    StorageCapabilities, StorageError, StorageErrorKind, StorageKind, StoragePath, StorageResult,
    ToolInput, VolumeCapacity, WalkEntry, WalkOptions, WalkStream, library_storage,
};
use tokio::io::AsyncRead;
use tokio_util::sync::CancellationToken;

pub struct SimShare {
    /// `smb://host/share`, lower case, without a trailing slash.
    root_uri: String,
    backing: PathBuf,
    local: LocalStorage,
}

impl SimShare {
    /// Register a share named `smb://<host>/media`, backed by `backing`, with the process-wide
    /// storage registry. Returns the share's root address.
    pub fn register(host: &str, backing: &Path) -> String {
        std::fs::create_dir_all(backing).expect("simulated share folder");
        let root_uri = format!("smb://{}/media", host.to_ascii_lowercase());
        let share = Arc::new(Self {
            root_uri: root_uri.clone(),
            backing: backing.to_path_buf(),
            local: LocalStorage,
        });
        library_storage().register_remote(&StoragePath::new(root_uri.clone()), share);
        root_uri
    }

    fn to_local(&self, path: &StoragePath) -> StorageResult<StoragePath> {
        let raw = path.as_str();
        let prefix_len = self.root_uri.len();
        if raw.len() < prefix_len || !raw[..prefix_len].eq_ignore_ascii_case(&self.root_uri) {
            return Err(StorageError::new(
                StorageErrorKind::Other,
                format!("'{raw}' is not on the simulated share {}", self.root_uri),
            ));
        }
        let rest = raw[prefix_len..].trim_start_matches('/');
        if rest.split('/').any(|part| part == "..") {
            return Err(StorageError::new(
                StorageErrorKind::Other,
                format!("'{raw}' climbs out of the share"),
            ));
        }
        let local = if rest.is_empty() {
            self.backing.clone()
        } else {
            self.backing.join(rest)
        };
        Ok(StoragePath::new(local.to_string_lossy().into_owned()))
    }

    fn to_share(&self, local: &StoragePath) -> StoragePath {
        let backing = self.backing.to_string_lossy();
        let rest = local
            .as_str()
            .strip_prefix(backing.as_ref())
            .unwrap_or(local.as_str())
            .trim_start_matches('/');
        if rest.is_empty() {
            StoragePath::new(self.root_uri.clone())
        } else {
            StoragePath::new(format!("{}/{rest}", self.root_uri))
        }
    }

    /// A share gives no inode, so two paths are never shown to be one file.
    fn without_identity(mut meta: EntryMeta) -> EntryMeta {
        meta.identity = None;
        meta
    }
}

#[async_trait]
impl Storage for SimShare {
    fn kind(&self) -> StorageKind {
        StorageKind::Smb
    }

    fn capabilities(&self) -> StorageCapabilities {
        StorageCapabilities {
            atomic_rename: true,
            atomic_no_clobber: true,
            real_directories: true,
            hard_links: false,
            symlinks: false,
            change_notifications: false,
            file_identity: false,
            tools_need_url: false,
        }
    }

    async fn stat(&self, path: &StoragePath) -> StorageResult<EntryMeta> {
        Ok(Self::without_identity(
            self.local.stat(&self.to_local(path)?).await?,
        ))
    }

    async fn lstat(&self, path: &StoragePath) -> StorageResult<EntryMeta> {
        Ok(Self::without_identity(
            self.local.lstat(&self.to_local(path)?).await?,
        ))
    }

    async fn list_dir(&self, dir: &StoragePath) -> StorageResult<Vec<DirEntry>> {
        self.local.list_dir(&self.to_local(dir)?).await
    }

    fn walk(
        &self,
        root: &StoragePath,
        options: WalkOptions,
        cancel: CancellationToken,
    ) -> WalkStream {
        let (sender, entries) = tokio::sync::mpsc::channel(256);
        let local_root = match self.to_local(root) {
            Ok(path) => path,
            Err(error) => {
                let task = tokio::spawn(async move {
                    let _ = sender.send(Err(error)).await;
                });
                return WalkStream { entries, task };
            }
        };
        let mut inner = self.local.walk(&local_root, options, cancel);
        let mapper = Self {
            root_uri: self.root_uri.clone(),
            backing: self.backing.clone(),
            local: LocalStorage,
        };
        let task = tokio::spawn(async move {
            while let Some(entry) = inner.entries.recv().await {
                let mapped = entry.map(|entry| WalkEntry {
                    path: mapper.to_share(&entry.path),
                    meta: entry.meta.map(Self::without_identity),
                    ..entry
                });
                if sender.send(mapped).await.is_err() {
                    break;
                }
            }
            let _ = inner.task.await;
        });
        WalkStream { entries, task }
    }

    async fn open_read(&self, path: &StoragePath) -> StorageResult<OpenedRead> {
        let mut opened = self.local.open_read(&self.to_local(path)?).await?;
        opened.meta = Self::without_identity(opened.meta);
        Ok(opened)
    }

    async fn put_from_local(
        &self,
        src: &Path,
        dst: &StoragePath,
        mode: PlaceMode,
    ) -> StorageResult<PlaceOutcome> {
        // A share cannot hard-link a file from this machine: the bytes are sent.
        let file = tokio::fs::File::open(src).await?;
        self.local
            .put_from_reader(Box::new(file), &self.to_local(dst)?, mode)
            .await
    }

    async fn put_from_reader(
        &self,
        reader: Box<dyn AsyncRead + Send + Unpin>,
        dst: &StoragePath,
        mode: PlaceMode,
    ) -> StorageResult<PlaceOutcome> {
        self.local
            .put_from_reader(reader, &self.to_local(dst)?, mode)
            .await
    }

    async fn rename(
        &self,
        from: &StoragePath,
        to: &StoragePath,
        mode: PlaceMode,
    ) -> StorageResult<PlaceOutcome> {
        self.local
            .rename(&self.to_local(from)?, &self.to_local(to)?, mode)
            .await
    }

    async fn remove_file(&self, path: &StoragePath) -> StorageResult<()> {
        self.local.remove_file(&self.to_local(path)?).await
    }

    async fn create_dir_all(&self, dir: &StoragePath) -> StorageResult<()> {
        self.local.create_dir_all(&self.to_local(dir)?).await
    }

    async fn remove_dir(&self, dir: &StoragePath) -> StorageResult<()> {
        self.local.remove_dir(&self.to_local(dir)?).await
    }

    async fn tool_input(&self, path: &StoragePath) -> StorageResult<ToolInput> {
        Ok(ToolInput::Path(PathBuf::from(
            self.to_local(path)?.as_str().to_string(),
        )))
    }

    async fn volume_key(&self, _path: &StoragePath) -> StorageResult<String> {
        Ok(self.root_uri.clone())
    }

    async fn capacity(&self, _path: &StoragePath) -> StorageResult<VolumeCapacity> {
        self.local
            .capacity(&StoragePath::new(
                self.backing.to_string_lossy().into_owned(),
            ))
            .await
    }
}
