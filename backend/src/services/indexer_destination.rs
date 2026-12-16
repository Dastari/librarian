//! Outbound destination policy for configured indexer sources.
//!
//! An indexer is a remote party: its results name the download links, and any of its responses
//! may redirect elsewhere. Every request an indexer source makes is therefore checked at every
//! hop, not only the first:
//!
//! - only `http`/`https`, with no credentials written into the address;
//! - a destination that is, or resolves to, a loopback, private, link-local or otherwise
//!   non-public address is refused, unless it is the source's own configured site (a self-hosted
//!   Jackett, Prowlarr or Torznab service on the LAN) or lies inside the operator's
//!   `LIBRARIAN_INDEXER_TRUSTED_NETWORKS`;
//! - addresses are checked by the resolver that makes the connection, so a name cannot pass the
//!   check and then connect somewhere else (DNS rebinding);
//! - a redirect from `https` to `http` is refused;
//! - credentials (a session cookie) are sent only to the origin they belong to, never across a
//!   redirect to another origin;
//! - errors and log lines never carry a link: they can hold a passkey or an API key;
//! - proxies from the environment (`HTTP_PROXY`, `ALL_PROXY`, ...) are not used: a proxy resolves
//!   names itself, out of reach of the checking resolver.
//!
//! The same policy covers RSS feeds (the feed's own address is its "site") and release links
//! handed to the torrent client: those are fetched here, never by the torrent client itself, so
//! a link cannot reach a local service through it (see [`fetch_release_file`]).

use std::fmt;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::{Arc, OnceLock};

use anyhow::{Result, anyhow};
use ipnet::IpNet;
use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use reqwest::header::{HeaderMap, LOCATION};
use reqwest::{Client, ClientBuilder, Response, Url, redirect};
use url::Host;

use crate::services::http_client::{OutboundHttpProfile, outbound_client_builder};

/// Redirects followed for one request (matches the indexer profile's previous limit).
pub const MAX_REDIRECTS: usize = 3;

static TRUSTED_NETWORKS: OnceLock<Vec<IpNet>> = OnceLock::new();

/// Record the operator's trusted networks (`LIBRARIAN_INDEXER_TRUSTED_NETWORKS`). Called once at
/// startup; sources built before it (or in tests) trust only their own configured site.
pub fn set_trusted_networks(networks: Vec<IpNet>) {
    let _ = TRUSTED_NETWORKS.set(networks);
}

fn configured_trusted_networks() -> Vec<IpNet> {
    TRUSTED_NETWORKS.get().cloned().unwrap_or_default()
}

/// Why a destination was refused. The messages name no address: an indexer link can carry a
/// passkey, and even its host can say which private tracker an account belongs to.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DestinationDenied {
    InvalidAddress,
    UnsupportedScheme,
    EmbeddedCredentials,
    InsecureRedirect,
    NonPublicAddress,
    TooManyRedirects,
    RedirectedToMagnet,
}

impl fmt::Display for DestinationDenied {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::InvalidAddress => "the indexer link is not a valid web address",
            Self::UnsupportedScheme => "the indexer link is not an http or https address",
            Self::EmbeddedCredentials => {
                "the indexer link has a user name or password written into it"
            }
            Self::InsecureRedirect => "the indexer redirected from https to plain http",
            Self::NonPublicAddress => {
                "the indexer link points at a local or private network address that is not this \
                 source's configured site (add it to LIBRARIAN_INDEXER_TRUSTED_NETWORKS if it is \
                 a trusted self-hosted service)"
            }
            Self::TooManyRedirects => "the indexer redirected too many times",
            Self::RedirectedToMagnet => "the indexer answered with a magnet link, not a file",
        })
    }
}

impl std::error::Error for DestinationDenied {}

/// Scheme, host and port: what credentials are scoped to.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Origin {
    scheme: String,
    host: String,
    port: Option<u16>,
}

impl Origin {
    pub fn of(url: &Url) -> Option<Self> {
        Some(Self {
            scheme: url.scheme().to_ascii_lowercase(),
            host: url.host_str()?.to_ascii_lowercase(),
            port: url.port_or_known_default(),
        })
    }

    pub fn parse(address: &str) -> Option<Self> {
        Url::parse(address.trim()).ok().as_ref().and_then(Self::of)
    }
}

/// Headers that identify the account (a session cookie, say), and the one origin they may go to.
#[derive(Clone, Debug)]
pub struct ScopedCredentials {
    origin: Origin,
    headers: HeaderMap,
}

impl ScopedCredentials {
    pub fn for_site(site_link: &str, headers: HeaderMap) -> Option<Self> {
        Some(Self {
            origin: Origin::parse(site_link)?,
            headers,
        })
    }

    fn applies_to(&self, url: &Url) -> bool {
        Origin::of(url).as_ref() == Some(&self.origin)
    }
}

/// The destinations one indexer source may reach.
#[derive(Clone, Debug)]
pub struct DestinationPolicy {
    /// The configured site's host. The operator chose it, so it may be on the LAN.
    site_host: Option<String>,
    trusted_networks: Vec<IpNet>,
}

impl DestinationPolicy {
    /// The policy for a source configured with `site_link`, plus the operator's trusted networks.
    pub fn for_site(site_link: &str) -> Arc<Self> {
        Arc::new(Self::with_trusted_networks(
            site_link,
            configured_trusted_networks(),
        ))
    }

    pub fn with_trusted_networks(site_link: &str, trusted_networks: Vec<IpNet>) -> Self {
        let site_host = Url::parse(site_link.trim())
            .ok()
            .filter(|url| matches!(url.scheme(), "http" | "https"))
            .and_then(|url| url.host_str().map(normalize_host));
        Self {
            site_host,
            trusted_networks,
        }
    }

    fn is_site_host(&self, host: &str) -> bool {
        self.site_host
            .as_deref()
            .is_some_and(|site| site == normalize_host(host))
    }

    /// Whether a connection to `ip`, reached through the name `host`, is permitted.
    pub fn address_permitted(&self, host: &str, ip: IpAddr) -> bool {
        self.is_site_host(host)
            || is_public_address(ip)
            || self
                .trusted_networks
                .iter()
                .any(|network| network.contains(&ip))
    }

    /// Check one hop's address. Names are checked again, address by address, when they resolve.
    pub fn check_url(&self, url: &Url) -> Result<(), DestinationDenied> {
        if !matches!(url.scheme(), "http" | "https") {
            return Err(DestinationDenied::UnsupportedScheme);
        }
        if !url.username().is_empty() || url.password().is_some() {
            return Err(DestinationDenied::EmbeddedCredentials);
        }
        let host = url.host_str().ok_or(DestinationDenied::InvalidAddress)?;
        let literal = match url.host() {
            Some(Host::Ipv4(ip)) => Some(IpAddr::V4(ip)),
            Some(Host::Ipv6(ip)) => Some(IpAddr::V6(ip)),
            Some(Host::Domain(domain)) => {
                let domain = normalize_host(domain);
                if !self.is_site_host(&domain)
                    && (domain == "localhost" || domain.ends_with(".localhost"))
                {
                    return Err(DestinationDenied::NonPublicAddress);
                }
                None
            }
            None => return Err(DestinationDenied::InvalidAddress),
        };
        match literal {
            Some(ip) if !self.address_permitted(host, ip) => {
                Err(DestinationDenied::NonPublicAddress)
            }
            _ => Ok(()),
        }
    }

    /// Check a redirect from `from` to `to`.
    pub fn check_redirect(&self, from: &Url, to: &Url) -> Result<(), DestinationDenied> {
        if to.scheme() == "magnet" {
            return Err(DestinationDenied::RedirectedToMagnet);
        }
        if from.scheme() == "https" && to.scheme() == "http" {
            return Err(DestinationDenied::InsecureRedirect);
        }
        self.check_url(to)
    }
}

fn normalize_host(host: &str) -> String {
    host.trim_start_matches('[')
        .trim_end_matches(']')
        .trim_end_matches('.')
        .to_ascii_lowercase()
}

/// Whether `ip` is an ordinary public internet address.
pub fn is_public_address(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => is_public_v4(ip),
        IpAddr::V6(ip) => is_public_v6(ip),
    }
}

fn is_public_v4(ip: Ipv4Addr) -> bool {
    let [a, b, c, _] = ip.octets();
    !(ip.is_unspecified()
        || ip.is_loopback()
        || ip.is_private()
        || ip.is_link_local()
        || ip.is_broadcast()
        || ip.is_documentation()
        || ip.is_multicast()
        || a == 0
        // Shared address space (carrier-grade NAT), 100.64.0.0/10.
        || (a == 100 && (b & 0xc0) == 64)
        // IETF protocol assignments, 192.0.0.0/24.
        || (a == 192 && b == 0 && c == 0)
        // Benchmarking, 198.18.0.0/15.
        || (a == 198 && (b & 0xfe) == 18)
        // Reserved, 240.0.0.0/4.
        || a >= 240)
}

fn is_public_v6(ip: Ipv6Addr) -> bool {
    if let Some(v4) = ip.to_ipv4_mapped() {
        return is_public_v4(v4);
    }
    let segments = ip.segments();
    let embedded_v4 = |high: u16, low: u16| {
        Ipv4Addr::new((high >> 8) as u8, high as u8, (low >> 8) as u8, low as u8)
    };
    // NAT64 (64:ff9b::/96) and 6to4 (2002::/16) reach the IPv4 address inside them.
    if segments[..6] == [0x64, 0xff9b, 0, 0, 0, 0] {
        return is_public_v4(embedded_v4(segments[6], segments[7]));
    }
    if segments[0] == 0x2002 {
        return is_public_v4(embedded_v4(segments[1], segments[2]));
    }
    !(ip.is_unspecified()
        || ip.is_loopback()
        || ip.is_multicast()
        // IPv4-compatible (deprecated) ::a.b.c.d.
        || segments[..6] == [0, 0, 0, 0, 0, 0]
        // Unique local, fc00::/7.
        || (segments[0] & 0xfe00) == 0xfc00
        // Link-local fe80::/10 and the deprecated site-local fec0::/10.
        || (segments[0] & 0xffc0) == 0xfe80
        || (segments[0] & 0xffc0) == 0xfec0
        // Documentation, 2001:db8::/32, and Teredo, 2001::/32.
        || (segments[0] == 0x2001 && (segments[1] == 0x0db8 || segments[1] == 0)))
}

/// Resolves names and drops every address the policy does not permit, so the connection itself
/// can only go to a permitted address.
struct PolicyResolver {
    policy: Arc<DestinationPolicy>,
}

impl Resolve for PolicyResolver {
    fn resolve(&self, name: Name) -> Resolving {
        let policy = self.policy.clone();
        let host = normalize_host(name.as_str());
        Box::pin(async move {
            let resolved: Vec<SocketAddr> =
                tokio::net::lookup_host((host.as_str(), 0)).await?.collect();
            let permitted: Vec<SocketAddr> = resolved
                .into_iter()
                .filter(|address| policy.address_permitted(&host, address.ip()))
                .collect();
            if permitted.is_empty() {
                tracing::warn!(
                    reason = "non-public address",
                    "Indexer request refused: a name resolved only to local or private addresses \
                     outside the source's configured site and trusted networks"
                );
                return Err(Box::new(DestinationDenied::NonPublicAddress)
                    as Box<dyn std::error::Error + Send + Sync>);
            }
            Ok(Box::new(permitted.into_iter()) as Addrs)
        })
    }
}

/// A client for an indexer source's API and page requests: its resolver enforces the policy, and
/// redirects are checked hop by hop. It sends no `Referer`, which would repeat a link's query
/// (an API key, a passkey) to wherever a redirect leads.
pub fn indexer_client_builder(policy: Arc<DestinationPolicy>) -> ClientBuilder {
    let redirect_policy = policy.clone();
    outbound_client_builder(OutboundHttpProfile::Indexer)
        .referer(false)
        // An environment proxy would resolve names itself, past the policy resolver.
        .no_proxy()
        .dns_resolver(Arc::new(PolicyResolver { policy }))
        .redirect(redirect::Policy::custom(move |attempt| {
            if attempt.previous().len() > MAX_REDIRECTS {
                return attempt.error(DestinationDenied::TooManyRedirects);
            }
            let verdict = match attempt.previous().last() {
                Some(from) => redirect_policy.check_redirect(from, attempt.url()),
                None => redirect_policy.check_url(attempt.url()),
            };
            match verdict {
                Ok(()) => attempt.follow(),
                Err(denied) => attempt.error(denied),
            }
        }))
}

/// The policy denial behind a failed send, if a denial was the cause.
pub fn destination_denial(error: &reqwest::Error) -> Option<DestinationDenied> {
    let mut source: Option<&(dyn std::error::Error + 'static)> = Some(error);
    while let Some(current) = source {
        if let Some(denied) = current.downcast_ref::<DestinationDenied>() {
            return Some(*denied);
        }
        source = current.source();
    }
    None
}

/// An error from sending an indexer request, without the request's address.
pub fn redacted_send_error(error: reqwest::Error) -> anyhow::Error {
    if let Some(denied) = destination_denial(&error) {
        return anyhow::Error::new(denied);
    }
    if let Some(status) = error.status() {
        return anyhow!("The indexer answered with status {status}");
    }
    let kind = if error.is_timeout() {
        "it timed out"
    } else if error.is_connect() {
        "the connection failed"
    } else if error.is_redirect() {
        "a redirect could not be followed"
    } else if error.is_body() || error.is_decode() {
        "the response could not be read"
    } else {
        "the request failed"
    };
    anyhow!("The indexer could not be reached: {kind}")
}

/// Fetches download links. Redirects are followed here, not by the HTTP client, so each hop is
/// checked and the account's credentials go only to their own origin.
pub struct IndexerDownloader {
    policy: Arc<DestinationPolicy>,
    client: Client,
}

impl IndexerDownloader {
    /// `configure` adds per-source settings (headers, cookie store, timeouts) to the client.
    pub fn new(
        policy: Arc<DestinationPolicy>,
        configure: impl FnOnce(ClientBuilder) -> ClientBuilder,
    ) -> Result<Self> {
        let client = configure(indexer_client_builder(policy.clone()))
            .redirect(redirect::Policy::none())
            .build()?;
        Ok(Self { policy, client })
    }

    pub fn policy(&self) -> &Arc<DestinationPolicy> {
        &self.policy
    }

    /// GET `link`, following up to [`MAX_REDIRECTS`] checked redirects. `credentials` are
    /// attached only on hops to their own origin.
    pub async fn get(
        &self,
        link: &str,
        credentials: Option<&ScopedCredentials>,
    ) -> Result<Response> {
        match self.fetch(link, credentials, false).await? {
            Fetched::Response(response) => Ok(response),
            Fetched::Magnet(_) => Err(DestinationDenied::RedirectedToMagnet.into()),
        }
    }

    /// [`Self::get`], but a redirect to a magnet link ends the walk and hands the magnet back:
    /// indexer proxies (Jackett, Prowlarr) answer a download link that way when a release has no
    /// file. A magnet is not fetched, so it needs no destination check.
    pub async fn get_or_magnet(
        &self,
        link: &str,
        credentials: Option<&ScopedCredentials>,
    ) -> Result<Fetched> {
        self.fetch(link, credentials, true).await
    }

    async fn fetch(
        &self,
        link: &str,
        credentials: Option<&ScopedCredentials>,
        accept_magnet: bool,
    ) -> Result<Fetched> {
        let mut url = Url::parse(link.trim()).map_err(|_| DestinationDenied::InvalidAddress)?;
        if url.scheme() == "magnet" {
            anyhow::bail!("Magnet links are not directly downloadable");
        }
        self.policy.check_url(&url)?;
        let mut hops = 0;
        loop {
            let mut request = self.client.get(url.clone());
            if let Some(credentials) = credentials.filter(|scope| scope.applies_to(&url)) {
                for (name, value) in &credentials.headers {
                    request = request.header(name, value);
                }
            }
            let response = request.send().await.map_err(redacted_send_error)?;
            if !response.status().is_redirection() {
                return Ok(Fetched::Response(response));
            }
            let Some(location) = response
                .headers()
                .get(LOCATION)
                .and_then(|value| value.to_str().ok())
            else {
                return Ok(Fetched::Response(response));
            };
            let next = url
                .join(location)
                .map_err(|_| DestinationDenied::InvalidAddress)?;
            if accept_magnet && next.scheme() == "magnet" {
                return Ok(Fetched::Magnet(next.to_string()));
            }
            if let Err(denied) = self.policy.check_redirect(&url, &next) {
                tracing::warn!(
                    hop = hops + 1,
                    reason = %denied,
                    "Indexer download refused a redirect"
                );
                return Err(denied.into());
            }
            hops += 1;
            if hops > MAX_REDIRECTS {
                return Err(DestinationDenied::TooManyRedirects.into());
            }
            url = next;
        }
    }
}

/// What a download link led to.
pub enum Fetched {
    Response(Response),
    /// The link redirected to this magnet.
    Magnet(String),
}

/// A release link resolved for the torrent client.
#[derive(Debug)]
pub enum ReleaseFile {
    /// The bencoded `.torrent` file.
    Torrent(bytes::Bytes),
    /// The link redirected to a magnet; the torrent client takes it from peers.
    Magnet(String),
}

/// Fetch a release's `.torrent` from an `http(s)` link for the torrent client, under the policy:
/// `site` is where the link came from (the source's configured site or the feed's address), the
/// one host allowed on the LAN besides the trusted networks. No credentials are sent. The torrent
/// client is given the bytes, never the link: it would fetch with no destination checks.
pub async fn fetch_release_file(link: &str, site: Option<&str>) -> Result<ReleaseFile> {
    let policy = DestinationPolicy::for_site(site.unwrap_or_default());
    fetch_release_file_with(policy, link).await
}

pub async fn fetch_release_file_with(
    policy: Arc<DestinationPolicy>,
    link: &str,
) -> Result<ReleaseFile> {
    let downloader = IndexerDownloader::new(policy, |builder| builder)?;
    let response = match downloader.get_or_magnet(link, None).await? {
        Fetched::Magnet(magnet) => return Ok(ReleaseFile::Magnet(magnet)),
        Fetched::Response(response) => response,
    };
    let status = response.status();
    if !status.is_success() {
        anyhow::bail!("The release link answered with status {status}");
    }
    let body = crate::services::http_client::response_bytes_limited(
        response,
        crate::services::http_client::DOWNLOAD_RESPONSE_LIMIT,
    )
    .await
    .map_err(|_| anyhow!("The release link's file could not be read"))?;
    // A bencoded torrent is a dictionary; a login or error page is not.
    if body.first() != Some(&b'd') {
        anyhow::bail!("The release link returned a web page instead of a torrent file");
    }
    Ok(ReleaseFile::Torrent(body))
}

/// Whether `uri` is a web link (as opposed to a magnet) the torrent client would have to fetch.
pub fn is_web_link(uri: &str) -> bool {
    let lower = uri.trim().to_ascii_lowercase();
    lower.starts_with("http://") || lower.starts_with("https://")
}

#[cfg(test)]
mod tests {
    use super::*;

    use axum::Router;
    use axum::http::{HeaderMap as AxumHeaders, StatusCode, header};
    use axum::response::IntoResponse;
    use axum::routing::get;
    use tokio::net::TcpListener;

    fn policy(site: &str) -> DestinationPolicy {
        DestinationPolicy::with_trusted_networks(site, Vec::new())
    }

    fn url(address: &str) -> Url {
        Url::parse(address).unwrap()
    }

    #[test]
    fn public_destinations_are_permitted() {
        let policy = policy("https://indexer.example/");
        assert_eq!(
            policy.check_url(&url("https://cdn.example/a.torrent")),
            Ok(())
        );
        assert_eq!(
            policy.check_url(&url("http://93.184.216.34/a.torrent")),
            Ok(())
        );
        assert_eq!(
            policy.check_url(&url("https://[2606:4700::1111]/a.torrent")),
            Ok(())
        );
    }

    #[test]
    fn local_and_private_destinations_are_denied() {
        let policy = policy("https://indexer.example/");
        for address in [
            "http://127.0.0.1/a",
            "http://10.0.0.5/a",
            "http://172.16.1.1/a",
            "http://192.168.1.10:9117/a",
            "http://169.254.169.254/latest/meta-data",
            "http://100.64.0.1/a",
            "http://0.0.0.0/a",
            "http://[::1]/a",
            "http://[fd00::1]/a",
            "http://[fe80::1]/a",
            "http://[::ffff:127.0.0.1]/a",
            "http://[64:ff9b::a00:1]/a",
            "http://localhost/a",
            "http://admin.localhost/a",
        ] {
            assert_eq!(
                policy.check_url(&url(address)),
                Err(DestinationDenied::NonPublicAddress),
                "{address} must be denied"
            );
        }
    }

    #[test]
    fn other_schemes_and_embedded_credentials_are_denied() {
        let policy = policy("https://indexer.example/");
        assert_eq!(
            policy.check_url(&url("file:///etc/passwd")),
            Err(DestinationDenied::UnsupportedScheme)
        );
        assert_eq!(
            policy.check_url(&url("ftp://indexer.example/a")),
            Err(DestinationDenied::UnsupportedScheme)
        );
        assert_eq!(
            policy.check_url(&url("https://user:pw@cdn.example/a")),
            Err(DestinationDenied::EmbeddedCredentials)
        );
    }

    #[test]
    fn the_configured_self_hosted_site_is_trusted() {
        let lan = policy("http://192.168.1.10:9117/api/v2.0/indexers/all/results/torznab/");
        assert_eq!(lan.check_url(&url("http://192.168.1.10:9117/dl/x")), Ok(()));
        assert!(lan.address_permitted("192.168.1.10", "192.168.1.10".parse().unwrap()));
        // Another LAN address is still refused.
        assert_eq!(
            lan.check_url(&url("http://192.168.1.11/x")),
            Err(DestinationDenied::NonPublicAddress)
        );

        let named = policy("http://jackett:9117/");
        assert!(named.address_permitted("jackett", "172.18.0.4".parse().unwrap()));
        assert!(named.address_permitted("JACKETT.", "172.18.0.4".parse().unwrap()));
        assert!(!named.address_permitted("other", "172.18.0.4".parse().unwrap()));
        assert_eq!(
            named.check_url(&url("http://localhost:9117/")),
            Err(DestinationDenied::NonPublicAddress)
        );
        let local = policy("http://localhost:9696/");
        assert_eq!(local.check_url(&url("http://localhost:9696/x")), Ok(()));
    }

    #[test]
    fn trusted_networks_admit_operator_chosen_addresses() {
        let policy = DestinationPolicy::with_trusted_networks(
            "https://indexer.example/",
            vec!["10.20.0.0/16".parse().unwrap()],
        );
        assert_eq!(policy.check_url(&url("http://10.20.3.4/a")), Ok(()));
        assert_eq!(
            policy.check_url(&url("http://10.21.3.4/a")),
            Err(DestinationDenied::NonPublicAddress)
        );
    }

    #[test]
    fn redirects_cannot_downgrade_or_become_magnets() {
        let policy = policy("https://indexer.example/");
        assert_eq!(
            policy.check_redirect(
                &url("https://indexer.example/a"),
                &url("http://indexer.example/a")
            ),
            Err(DestinationDenied::InsecureRedirect)
        );
        assert_eq!(
            policy.check_redirect(
                &url("https://indexer.example/a"),
                &url("magnet:?xt=urn:btih:abc")
            ),
            Err(DestinationDenied::RedirectedToMagnet)
        );
        assert_eq!(
            policy.check_redirect(
                &url("http://indexer.example/a"),
                &url("https://cdn.example/a")
            ),
            Ok(())
        );
    }

    #[test]
    fn denial_messages_never_repeat_the_link() {
        for denied in [
            DestinationDenied::InvalidAddress,
            DestinationDenied::UnsupportedScheme,
            DestinationDenied::EmbeddedCredentials,
            DestinationDenied::InsecureRedirect,
            DestinationDenied::NonPublicAddress,
            DestinationDenied::TooManyRedirects,
            DestinationDenied::RedirectedToMagnet,
        ] {
            let message = denied.to_string();
            assert!(!message.contains("://"), "{message}");
        }
    }

    // -- Local test doubles ------------------------------------------------------------------

    /// A local "indexer" whose routes redirect around and report the Cookie header they saw.
    async fn serve(router: Router) -> (SocketAddr, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });
        (address, handle)
    }

    fn redirect_to(location: String) -> impl IntoResponse {
        (StatusCode::FOUND, [(header::LOCATION, location)])
    }

    fn cookie_of(headers: &AxumHeaders) -> String {
        headers
            .get(header::COOKIE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or("none")
            .to_string()
    }

    fn credentials(site: &str) -> ScopedCredentials {
        let mut headers = HeaderMap::new();
        headers.insert(reqwest::header::COOKIE, "session=secret".parse().unwrap());
        ScopedCredentials::for_site(site, headers).unwrap()
    }

    #[tokio::test]
    async fn the_configured_site_on_loopback_is_reachable_with_its_credentials() {
        let router = Router::new()
            .route(
                "/file",
                get(|headers: AxumHeaders| async move { cookie_of(&headers) }),
            )
            .route("/hop", get(|| async { redirect_to("/file".to_string()) }));
        let (address, server) = serve(router).await;
        let site = format!("http://{address}/");
        let downloader =
            IndexerDownloader::new(DestinationPolicy::for_site(&site), |builder| builder).unwrap();

        let response = downloader
            .get(&format!("{site}hop"), Some(&credentials(&site)))
            .await
            .expect("same-origin redirect on the configured site is permitted");
        assert_eq!(response.text().await.unwrap(), "session=secret");
        server.abort();
    }

    #[tokio::test]
    async fn a_redirect_to_another_local_service_is_refused() {
        // The "other" service is a second local listener: not the configured site, not trusted.
        let other = Router::new().route("/secret", get(|| async { "internal" }));
        let (other_address, other_server) = serve(other).await;
        let target = format!("http://{other_address}/secret");
        let site = Router::new().route(
            "/dl",
            get(move || {
                let target = target.clone();
                async move { redirect_to(target) }
            }),
        );
        let (site_address, site_server) = serve(site).await;
        // The configured site is named by "localhost"; the redirect goes to the 127.0.0.1 literal,
        // a different host, so it is outside the site's trust.
        let site_link = format!("http://localhost:{}/", site_address.port());
        let downloader =
            IndexerDownloader::new(DestinationPolicy::for_site(&site_link), |builder| builder)
                .unwrap();

        let error = downloader
            .get(&format!("{site_link}dl?passkey=topsecret"), None)
            .await
            .expect_err("redirect to an untrusted local address must be refused");
        assert_eq!(
            error.downcast_ref::<DestinationDenied>(),
            Some(&DestinationDenied::NonPublicAddress)
        );
        let message = format!("{error:#}");
        assert!(!message.contains("topsecret"), "{message}");
        assert!(!message.contains("127.0.0.1"), "{message}");
        site_server.abort();
        other_server.abort();
    }

    #[tokio::test]
    async fn a_trusted_network_admits_the_redirect_without_the_credentials() {
        let other = Router::new().route(
            "/file",
            get(|headers: AxumHeaders| async move { cookie_of(&headers) }),
        );
        let (other_address, other_server) = serve(other).await;
        let target = format!("http://{other_address}/file");
        let site = Router::new().route(
            "/dl",
            get(move || {
                let target = target.clone();
                async move { redirect_to(target) }
            }),
        );
        let (site_address, site_server) = serve(site).await;
        let site_link = format!("http://localhost:{}/", site_address.port());
        let policy = Arc::new(DestinationPolicy::with_trusted_networks(
            &site_link,
            vec!["127.0.0.0/8".parse().unwrap()],
        ));
        let downloader = IndexerDownloader::new(policy, |builder| builder).unwrap();

        let response = downloader
            .get(&format!("{site_link}dl"), Some(&credentials(&site_link)))
            .await
            .expect("a trusted network is reachable");
        assert_eq!(
            response.text().await.unwrap(),
            "none",
            "the session cookie must not follow a redirect to another origin"
        );
        site_server.abort();
        other_server.abort();
    }

    #[tokio::test]
    async fn a_name_that_resolves_to_loopback_is_refused_at_connection() {
        let router = Router::new().route("/file", get(|| async { "internal" }));
        let (address, server) = serve(router).await;
        // The configured site is elsewhere; "localhost" is refused by name, and a name resolving
        // to loopback is refused by the resolver. Exercise the resolver through a search client.
        let policy = DestinationPolicy::for_site("https://indexer.example/");
        let client = indexer_client_builder(policy.clone()).build().unwrap();
        let resolver = PolicyResolver { policy };
        let resolved = resolver.resolve("localhost".parse().unwrap()).await;
        assert!(resolved.is_err(), "loopback-only names resolve to nothing");
        let error = client
            .get(format!(
                "http://localhost:{}/file?apikey=topsecret",
                address.port()
            ))
            .send()
            .await
            .map_err(redacted_send_error)
            .expect_err("loopback must not be reached");
        assert_eq!(
            error.downcast_ref::<DestinationDenied>(),
            Some(&DestinationDenied::NonPublicAddress)
        );
        assert!(!format!("{error:#}").contains("topsecret"));
        server.abort();
    }

    #[tokio::test]
    async fn search_clients_check_every_redirect_hop() {
        let other = Router::new().route("/x", get(|| async { "internal" }));
        let (other_address, other_server) = serve(other).await;
        let target = format!("http://{other_address}/x");
        let site = Router::new()
            .route(
                "/api",
                get(move || {
                    let target = target.clone();
                    async move { redirect_to(target) }
                }),
            )
            .route("/loop", get(|| async { redirect_to("/loop".to_string()) }))
            .route("/ok", get(|| async { redirect_to("/final".to_string()) }))
            .route("/final", get(|| async { "results" }));
        let (site_address, site_server) = serve(site).await;
        let site_link = format!("http://localhost:{}/", site_address.port());
        let client = indexer_client_builder(DestinationPolicy::for_site(&site_link))
            .build()
            .unwrap();

        let ok = client.get(format!("{site_link}ok")).send().await.unwrap();
        assert_eq!(ok.text().await.unwrap(), "results");

        let denied = client
            .get(format!("{site_link}api"))
            .send()
            .await
            .map_err(redacted_send_error)
            .expect_err("redirect to an untrusted local service must be refused");
        assert_eq!(
            denied.downcast_ref::<DestinationDenied>(),
            Some(&DestinationDenied::NonPublicAddress)
        );

        let looping = client
            .get(format!("{site_link}loop"))
            .send()
            .await
            .map_err(redacted_send_error)
            .expect_err("redirect loops end");
        assert_eq!(
            looping.downcast_ref::<DestinationDenied>(),
            Some(&DestinationDenied::TooManyRedirects)
        );
        site_server.abort();
        other_server.abort();
    }

    #[tokio::test]
    async fn downloader_rejects_denied_first_hops_before_connecting() {
        let downloader = IndexerDownloader::new(
            DestinationPolicy::for_site("https://indexer.example/"),
            |builder| builder,
        )
        .unwrap();
        let error = downloader
            .get(
                "http://169.254.169.254/latest/meta-data?token=topsecret",
                None,
            )
            .await
            .expect_err("metadata address must be refused");
        assert_eq!(
            error.downcast_ref::<DestinationDenied>(),
            Some(&DestinationDenied::NonPublicAddress)
        );
        assert!(!format!("{error:#}").contains("topsecret"));
        let magnet = downloader
            .get("magnet:?xt=urn:btih:abc", None)
            .await
            .expect_err("magnets are not fetched");
        assert!(magnet.to_string().contains("Magnet"));
    }

    // -- Release links handed to the torrent client ------------------------------------------

    const TORRENT: &[u8] = b"d8:announce14:http://t.test/4:infod4:name1:aee";

    #[tokio::test]
    async fn release_links_on_the_configured_site_are_fetched_for_the_torrent_client() {
        let router = Router::new()
            .route("/file.torrent", get(|| async { TORRENT }))
            .route(
                "/hop",
                get(|| async { redirect_to("/file.torrent".to_string()) }),
            )
            .route(
                "/magnet",
                get(|| async { redirect_to("magnet:?xt=urn:btih:abc".to_string()) }),
            )
            .route("/login", get(|| async { "<html>sign in</html>" }));
        let (address, server) = serve(router).await;
        let site = format!("http://{address}/");

        match fetch_release_file(&format!("{site}hop?passkey=topsecret"), Some(&site))
            .await
            .unwrap()
        {
            ReleaseFile::Torrent(bytes) => assert_eq!(&bytes[..], TORRENT),
            other => panic!("expected the file, got {other:?}"),
        }
        match fetch_release_file(&format!("{site}magnet"), Some(&site))
            .await
            .unwrap()
        {
            ReleaseFile::Magnet(magnet) => assert!(magnet.starts_with("magnet:?xt=urn:btih:abc")),
            other => panic!("expected the magnet, got {other:?}"),
        }
        let page = fetch_release_file(&format!("{site}login?passkey=topsecret"), Some(&site))
            .await
            .expect_err("a web page is not a torrent");
        assert!(!format!("{page:#}").contains("topsecret"));
        server.abort();
    }

    #[tokio::test]
    async fn release_links_without_a_site_reach_no_local_service() {
        let router = Router::new().route("/file.torrent", get(|| async { TORRENT }));
        let (address, server) = serve(router).await;
        // A pasted link (no source, no feed): loopback is neither public nor trusted.
        for link in [
            format!("http://{address}/file.torrent?passkey=topsecret"),
            format!("http://localhost:{}/file.torrent", address.port()),
        ] {
            let error = fetch_release_file(&link, None)
                .await
                .expect_err("a local service must not be reached");
            assert_eq!(
                error.downcast_ref::<DestinationDenied>(),
                Some(&DestinationDenied::NonPublicAddress),
                "{error:#}"
            );
            let message = format!("{error:#}");
            assert!(!message.contains("topsecret"), "{message}");
            assert!(!message.contains("127.0.0.1"), "{message}");
        }
        // Other schemes are not handed on either.
        let error = fetch_release_file("file:///etc/passwd", None)
            .await
            .expect_err("only http and https are fetched");
        assert_eq!(
            error.downcast_ref::<DestinationDenied>(),
            Some(&DestinationDenied::UnsupportedScheme)
        );
        // The operator's trusted networks admit a LAN host.
        let trusted = Arc::new(DestinationPolicy::with_trusted_networks(
            "",
            vec!["127.0.0.0/8".parse().unwrap()],
        ));
        assert!(matches!(
            fetch_release_file_with(trusted, &format!("http://{address}/file.torrent"))
                .await
                .unwrap(),
            ReleaseFile::Torrent(_)
        ));
        server.abort();
    }

    #[tokio::test]
    async fn a_release_link_redirecting_to_another_local_service_is_refused() {
        let other = Router::new().route("/file.torrent", get(|| async { TORRENT }));
        let (other_address, other_server) = serve(other).await;
        let target = format!("http://{other_address}/file.torrent");
        let site = Router::new().route(
            "/dl",
            get(move || {
                let target = target.clone();
                async move { redirect_to(target) }
            }),
        );
        let (site_address, site_server) = serve(site).await;
        let site_link = format!("http://localhost:{}/", site_address.port());
        let error =
            fetch_release_file(&format!("{site_link}dl?apikey=topsecret"), Some(&site_link))
                .await
                .expect_err("the redirect leaves the configured site for a local address");
        assert_eq!(
            error.downcast_ref::<DestinationDenied>(),
            Some(&DestinationDenied::NonPublicAddress)
        );
        assert!(!format!("{error:#}").contains("topsecret"));
        site_server.abort();
        other_server.abort();
    }
}
