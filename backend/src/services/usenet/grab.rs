//! Queueing a release found on a Usenet indexer (design.md Q172).
//!
//! The hunt hands a chosen release here when its source is a Usenet indexer. The NZB is fetched
//! through that source's own client (the same request path, site check and response limit a
//! `.torrent` from that indexer gets), parsed and refused if unsafe, and only then saved as a
//! `UsenetDownload` row carrying the wanted-target linkage and where the release came from. The
//! worker does the rest.

use std::sync::Arc;

use anyhow::{Context, Result, anyhow, bail};
use sha2::{Digest, Sha256};

use super::nzb;
use super::worker::{self, STATE_COMPLETED, STATE_FAILED, is_active};
use crate::db::Database;
use crate::graphql::entities::{CreateUsenetDownloadInput, Library, UsenetDownload};
use crate::jobs::auto_download::CandidateLinkage;
use crate::services::ServicesManager;
use crate::services::sources::{SourceRelease, SourceType};

/// A release this server queued.
#[derive(Debug, Clone)]
pub struct QueuedNzb {
    pub id: String,
    pub name: String,
}

/// Whether a release came from a Usenet indexer (and so is an NZB, not a torrent).
pub fn is_usenet_release(
    sources: &crate::services::sources::manager::SourcesManager,
    release: &SourceRelease,
) -> bool {
    release
        .source_id
        .as_deref()
        .and_then(|id| sources.get_source(id))
        .is_some_and(|source| source.source_type() == SourceType::UsenetIndexer)
}

/// [`is_usenet_release`] through the running services.
pub async fn release_is_usenet(manager: &ServicesManager, release: &SourceRelease) -> bool {
    if release.source_id.is_none() {
        return false;
    }
    let Some(service) = manager.get_sources().await else {
        return false;
    };
    let Some(sources) = service.get_manager().await else {
        return false;
    };
    is_usenet_release(&sources, release)
}

/// A folder name from a release title: letters, digits, `.`, `-` and `_` only.
pub fn folder_name(title: &str, hash: &str) -> String {
    let mut name: String = title
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .collect();
    name = name.trim_matches(|c| c == '.' || c == '_').to_string();
    name.truncate(120);
    if name.is_empty() {
        name = "release".to_string();
    }
    format!("{name}-{}", &hash[..12.min(hash.len())])
}

/// True when `link` is an http(s) URL on the source's own site origin, with no embedded
/// credentials and no `https` → `http` downgrade (compatible with #91's outbound destination
/// policy). A source sends its API key only to its own site.
pub fn nzb_link_matches_site(link: &str, site_link: &str) -> bool {
    let (Ok(link), Ok(site)) = (
        url::Url::parse(link.trim()),
        url::Url::parse(site_link.trim()),
    ) else {
        return false;
    };
    if !matches!(link.scheme(), "http" | "https") || !matches!(site.scheme(), "http" | "https") {
        return false;
    }
    if !link.username().is_empty() || link.password().is_some() {
        return false;
    }
    if site.scheme() == "https" && link.scheme() == "http" {
        return false;
    }
    let same_host = link
        .host_str()
        .zip(site.host_str())
        .is_some_and(|(a, b)| a.eq_ignore_ascii_case(b));
    if !same_host {
        return false;
    }
    if link.scheme() == site.scheme() {
        link.port_or_known_default() == site.port_or_known_default()
    } else {
        // http -> https upgrade on the same host is only allowed on the standard HTTPS port.
        link.port().is_none() || link.port() == Some(443)
    }
}

/// The guid kept for blocklisting: only when it carries nothing the redaction would hide.
pub fn storable_guid(guid: &str) -> Option<String> {
    let guid = guid.trim();
    (!guid.is_empty() && crate::services::redact::redact_url(guid, false) == guid)
        .then(|| guid.to_string())
}

/// Fetch the NZB through its source, check it, and queue it. `Ok(None)` when the same NZB is
/// already queued, downloading or done.
#[allow(clippy::too_many_arguments)]
pub async fn queue_release(
    manager: &Arc<ServicesManager>,
    db: &Database,
    download_dir: &str,
    library_id: &str,
    linkage: &CandidateLinkage,
    release: &SourceRelease,
    reveal: &worker::RevealPassword,
) -> Result<Option<QueuedNzb>> {
    let source_id = release
        .source_id
        .as_deref()
        .context("the release does not say which indexer it came from")?;
    let link = release
        .link
        .as_deref()
        .filter(|link| !link.trim().is_empty())
        .context("the release has no NZB link")?;

    // A news server must be able to take it before anything is fetched or queued.
    worker::load_news_servers(
        db,
        reveal,
        std::time::Duration::from_secs(15),
        std::time::Duration::from_secs(60),
    )
    .await
    .map_err(|why| anyhow!("{why}"))?;

    let sources = manager
        .get_sources()
        .await
        .context("the sources service is not running")?
        .get_manager()
        .await
        .context("the sources are not loaded")?;
    let source = sources
        .get_source(source_id)
        .context("the indexer for this release is no longer configured")?;
    if source.source_type() != SourceType::UsenetIndexer {
        bail!("{} is not a Usenet indexer", source.name());
    }
    // The indexer's API key goes only to the indexer's own site, with no embedded credentials,
    // port jump, or HTTPS downgrade.
    if !nzb_link_matches_site(link, source.site_link()) {
        bail!(
            "{} gave an NZB link that is not on its own site; it was not fetched",
            source.name()
        );
    }
    let bytes = source.download(link).await.map_err(|error| {
        anyhow!(
            "{} could not supply this NZB: {}",
            source.name(),
            crate::services::redact::redact_text(&error.to_string())
        )
    })?;
    let parsed = nzb::parse(&bytes).map_err(|error| {
        anyhow!(
            "{} returned an NZB that was refused: {error}",
            source.name()
        )
    })?;

    let hash = hex::encode(Sha256::digest(&bytes));
    for row in worker::find_by_hash(db, &hash).await? {
        if is_active(&row.state) || row.state == STATE_COMPLETED {
            return Ok(None);
        }
        if row.state == STATE_FAILED {
            bail!(
                "this NZB already failed: {}",
                row.error_message.as_deref().unwrap_or("no reason recorded")
            );
        }
    }

    let library = Library::get(db.pool(), &library_id.to_string())
        .await?
        .context("the library for this request is gone")?;
    let folder = std::path::Path::new(download_dir)
        .join("usenet")
        .join(folder_name(&release.title, &hash));
    let declared = i64::try_from(parsed.declared_bytes()).unwrap_or(i64::MAX);
    // The row is written through the entity layer: `UsenetDownload` has no generated GraphQL
    // write roots, so only this grab (and the worker) can set its NZB and job folder.
    let row = UsenetDownload::insert(
        db,
        CreateUsenetDownloadInput {
            user_id: library.user_id.clone(),
            nzb_name: release.title.clone(),
            nzb_hash: Some(hash.clone()),
            nzb_url: Some(crate::services::redact::redact_url(link, true)),
            nzb_data: Some(String::from_utf8_lossy(&bytes).into_owned()),
            state: worker::STATE_QUEUED.to_string(),
            progress: Some("0".to_string()),
            size_bytes: Some(release.size.unwrap_or(declared)),
            downloaded_bytes: Some(0),
            download_speed: None,
            eta_seconds: None,
            error_message: None,
            retry_count: 0,
            download_path: Some(folder.to_string_lossy().into_owned()),
            library_id: Some(library.id.clone()),
            episode_id: linkage.episode_id.clone(),
            movie_id: linkage.movie_id.clone(),
            album_id: linkage.album_id.clone(),
            audiobook_id: linkage.audiobook_id.clone(),
            indexer_id: Some(source_id.to_string()),
            show_id: linkage.show_id.clone(),
            season: linkage.season,
            track_id: linkage.track_id.clone(),
            chapter_id: linkage.chapter_id.clone(),
            source_url: release
                .details
                .clone()
                .or_else(|| Some(release.guid.clone()))
                .map(|url| crate::services::redact::redact_url(&url, false)),
            source_guid: storable_guid(&release.guid),
            post_process_status: None,
            completed_at: None,
        },
    )
    .await
    .context("the Usenet download could not be saved")?;
    let id = row.id;
    worker::wake();
    Ok(Some(QueuedNzb {
        id,
        name: release.title.clone(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folder_names_keep_to_safe_characters() {
        assert_eq!(
            folder_name("../Show S01E01 [1080p]/x", "0123456789abcdef"),
            "Show_S01E01__1080p__x-0123456789ab"
        );
        assert_eq!(folder_name("////", "abc"), "release-abc");
    }

    #[test]
    fn guids_with_credentials_are_not_kept() {
        assert_eq!(
            storable_guid("https://indexer.example/details/abc").as_deref(),
            Some("https://indexer.example/details/abc")
        );
        assert_eq!(
            storable_guid("https://indexer.example/getnzb/abc?apikey=secret"),
            None
        );
    }

    #[test]
    fn nzb_links_must_stay_on_the_sources_site_without_downgrade_or_embedded_creds() {
        let https_site = "https://api.nzbgeek.info/";
        assert!(nzb_link_matches_site(
            "https://api.nzbgeek.info/api?t=get&id=123&apikey=k",
            https_site
        ));
        assert!(nzb_link_matches_site(
            "https://API.NZBGEEK.INFO:443/api?t=get&id=123",
            https_site
        ));
        // Different host, port jump, embedded credentials, https->http downgrade, non-http.
        assert!(!nzb_link_matches_site(
            "https://evil.example/api?t=get&id=123",
            https_site
        ));
        assert!(!nzb_link_matches_site(
            "https://api.nzbgeek.info:8443/api?t=get&id=123",
            https_site
        ));
        assert!(!nzb_link_matches_site(
            "https://user:pass@api.nzbgeek.info/api?t=get&id=123",
            https_site
        ));
        assert!(!nzb_link_matches_site(
            "http://api.nzbgeek.info/api?t=get&id=123",
            https_site
        ));
        assert!(!nzb_link_matches_site("file:///etc/passwd", https_site));
        assert!(!nzb_link_matches_site(
            "magnet:?xt=urn:btih:abc",
            https_site
        ));

        let local_site = "http://127.0.0.1:8080/";
        assert!(nzb_link_matches_site(
            "http://127.0.0.1:8080/api?t=get&id=1",
            local_site
        ));
        assert!(
            !nzb_link_matches_site("http://127.0.0.1:9090/internal", local_site),
            "a loopback indexer must not redirect NZB fetches to another local port"
        );
    }
}
