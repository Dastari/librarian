//! Content digests for duplicate review, without re-reading whole files every scan (issue #70).
//!
//! Two files of the same size are only byte-identical if their contents agree, which used to
//! mean reading both in full on every scan: on a share, gigabytes over the network for each
//! same-size pair, again and again. Now a cheap sample (the size, the first and the last MiB)
//! rules out most pairs, only files whose samples agree are read in full, and both answers are
//! remembered for a file whose path, size and modification time have not changed.

use super::*;
use std::collections::VecDeque;
use std::io::SeekFrom;
use tokio::io::{AsyncReadExt as _, AsyncSeekExt};

/// Bytes read from each end of a file for its sample.
pub(super) const SAMPLE_BYTES: u64 = 1024 * 1024;

/// Digests remembered. Past this the oldest are forgotten; a forgotten digest is only work.
const DIGEST_CACHE_CAPACITY: usize = 50_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum DigestKind {
    Sample,
    Full,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) struct DigestKey {
    path: String,
    size: i64,
    modified_at: Option<String>,
    kind: DigestKind,
}

impl DigestKey {
    pub(super) fn new(path: &str, size: i64, modified_at: Option<&str>, kind: DigestKind) -> Self {
        Self {
            path: path.to_string(),
            size,
            modified_at: modified_at.map(str::to_string),
            kind,
        }
    }
}

/// Digests of files as they were when read. A changed size or modification time is a new key.
#[derive(Default)]
pub(super) struct DigestCache {
    inner: std::sync::Mutex<(HashMap<DigestKey, String>, VecDeque<DigestKey>)>,
}

impl DigestCache {
    pub(super) fn get(&self, key: &DigestKey) -> Option<String> {
        self.inner.lock().ok()?.0.get(key).cloned()
    }

    pub(super) fn put(&self, key: DigestKey, digest: String) {
        let Ok(mut guard) = self.inner.lock() else {
            return;
        };
        let (map, order) = &mut *guard;
        if map.insert(key.clone(), digest).is_none() {
            order.push_back(key);
        }
        while map.len() > DIGEST_CACHE_CAPACITY {
            let Some(oldest) = order.pop_front() else {
                break;
            };
            map.remove(&oldest);
        }
    }

    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        self.inner.lock().map(|guard| guard.0.len()).unwrap_or(0)
    }
}

/// The process-wide cache: a file's digest does not depend on which scan asked.
pub(super) fn digest_cache() -> &'static DigestCache {
    static CACHE: std::sync::OnceLock<DigestCache> = std::sync::OnceLock::new();
    CACHE.get_or_init(DigestCache::default)
}

/// Whether a sample would read the whole file anyway, so the full digest is the cheaper answer.
pub(super) fn sample_covers_file(size: i64) -> bool {
    size <= (SAMPLE_BYTES * 2) as i64
}

/// SHA-256 over the size, the first and the last [`SAMPLE_BYTES`].
pub(super) async fn sample_digest<R>(reader: &mut R, size: u64) -> std::io::Result<String>
where
    R: tokio::io::AsyncRead + tokio::io::AsyncSeek + Unpin + ?Sized,
{
    let mut digest = Sha256::new();
    digest.update(size.to_le_bytes());
    let mut head = vec![0_u8; SAMPLE_BYTES.min(size) as usize];
    reader.read_exact(&mut head).await?;
    digest.update(&head);
    if size > SAMPLE_BYTES {
        let tail_len = SAMPLE_BYTES.min(size - SAMPLE_BYTES);
        reader.seek(SeekFrom::Start(size - tail_len)).await?;
        let mut tail = vec![0_u8; tail_len as usize];
        reader.read_exact(&mut tail).await?;
        digest.update(&tail);
    }
    Ok(hex::encode(digest.finalize()))
}

/// SHA-256 of the whole file, stopping when `cancel` is cancelled.
pub(super) async fn full_digest<R>(reader: &mut R, cancel: &CancellationToken) -> Result<String>
where
    R: tokio::io::AsyncRead + Unpin + ?Sized,
{
    let mut digest = Sha256::new();
    let mut buffer = vec![0_u8; 1024 * 1024];
    loop {
        if cancel.is_cancelled() {
            anyhow::bail!("SCAN_CANCELLED");
        }
        let read = reader
            .read(&mut buffer)
            .await
            .with_context(|| "Unable to read duplicate candidate")?;
        if read == 0 {
            break;
        }
        digest.update(&buffer[..read]);
    }
    Ok(hex::encode(digest.finalize()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[tokio::test]
    async fn samples_tell_same_size_files_apart_by_their_ends() {
        let size = (SAMPLE_BYTES * 3) as usize;
        let a = vec![7_u8; size];
        let mut b = a.clone();
        *b.last_mut().unwrap() = 8;
        let mut c = a.clone();
        c[size / 2] = 9; // differs only in the middle: the sample cannot see it

        let sample = |bytes: Vec<u8>| async move {
            sample_digest(&mut Cursor::new(bytes), size as u64)
                .await
                .unwrap()
        };
        let (sa, sb, sc) = (
            sample(a.clone()).await,
            sample(b).await,
            sample(c.clone()).await,
        );
        assert_ne!(sa, sb, "a different last byte is seen");
        assert_eq!(sa, sc, "a middle difference needs the full digest");

        let cancel = CancellationToken::new();
        let fa = full_digest(&mut Cursor::new(a), &cancel).await.unwrap();
        let fc = full_digest(&mut Cursor::new(c), &cancel).await.unwrap();
        assert_ne!(fa, fc);
    }

    #[tokio::test]
    async fn a_small_file_sample_reads_it_once_without_seeking_past_the_end() {
        let bytes = b"tiny".to_vec();
        assert!(sample_covers_file(bytes.len() as i64));
        let digest = sample_digest(&mut Cursor::new(bytes.clone()), 4)
            .await
            .unwrap();
        assert_eq!(digest.len(), 64);
    }

    #[tokio::test]
    async fn a_full_digest_stops_when_cancelled() {
        let cancel = CancellationToken::new();
        cancel.cancel();
        let error = full_digest(&mut Cursor::new(vec![0_u8; 10]), &cancel)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("SCAN_CANCELLED"));
    }

    #[test]
    fn the_cache_forgets_a_file_whose_size_or_time_changed_and_stays_bounded() {
        let cache = DigestCache::default();
        let key = DigestKey::new("/m/a.mkv", 10, Some("2026-01-01"), DigestKind::Full);
        cache.put(key.clone(), "abc".to_string());
        assert_eq!(cache.get(&key).as_deref(), Some("abc"));
        let touched = DigestKey::new("/m/a.mkv", 10, Some("2026-02-01"), DigestKind::Full);
        assert_eq!(cache.get(&touched), None);
        let sample = DigestKey::new("/m/a.mkv", 10, Some("2026-01-01"), DigestKind::Sample);
        assert_eq!(cache.get(&sample), None, "a sample is not a full digest");

        for i in 0..(DIGEST_CACHE_CAPACITY + 10) {
            cache.put(
                DigestKey::new(&format!("/m/{i}"), 1, None, DigestKind::Sample),
                i.to_string(),
            );
        }
        assert_eq!(cache.len(), DIGEST_CACHE_CAPACITY);
        assert_eq!(cache.get(&key), None, "the oldest went first");
    }
}
