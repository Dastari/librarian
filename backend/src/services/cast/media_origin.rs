//! The address a Cast receiver fetches media from (design.md Q157).
//!
//! A server on more than one network (a NAS on a LAN and a VLAN, a host with
//! Docker bridges, a laptop on Wi-Fi and Ethernet) has no single "local IP".
//! The receiver must be sent an address it can reach, so the origin is chosen
//! for each receiver:
//!
//! 1. `LIBRARIAN_ADVERTISED_MEDIA_URL`, when set, always wins (a reverse proxy
//!    or a DNS name the receiver resolves is the operator's call).
//! 2. A server listening on one specific address (`HOST`) can only be reached
//!    there, so that address is used.
//! 3. Otherwise the operating system's route to the receiver picks the local
//!    interface address (a connected UDP socket; nothing is sent).
//!
//! Addresses that cannot work are refused with an explanation instead of being
//! handed to the receiver, which would only fail with a blank screen. Nothing
//! here logs an address: callers log the [`MediaOriginSource`] and family.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket};

/// How the receiver's media origin was chosen.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MediaOriginSource {
    /// `LIBRARIAN_ADVERTISED_MEDIA_URL`.
    Override,
    /// The single address the server listens on (`HOST`).
    ListenAddress,
    /// The local address of the route to the receiver.
    Route,
}

impl MediaOriginSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Override => "override",
            Self::ListenAddress => "listen-address",
            Self::Route => "route",
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MediaOrigin {
    /// `scheme://host[:port]` with any configured path prefix, no trailing slash.
    pub base_url: String,
    pub source: MediaOriginSource,
}

/// Why no usable origin exists for a receiver. The message is shown to the
/// person casting and names the setting that fixes it, never an address.
#[derive(Clone, Debug, Eq, PartialEq, thiserror::Error)]
pub enum MediaOriginError {
    #[error(
        "LIBRARIAN_ADVERTISED_MEDIA_URL is not a usable http(s) address for a receiver; set it to an address on the receiver's network"
    )]
    InvalidOverride,
    #[error(
        "LIBRARIAN_ADVERTISED_MEDIA_URL points at this machine only (loopback or unspecified); receivers cannot reach it"
    )]
    OverrideLoopback,
    #[error(
        "LIBRARIAN_ADVERTISED_MEDIA_URL uses an IPv6 link-local address, which a receiver cannot use without this server's interface zone; use a routable address or a name"
    )]
    OverrideLinkLocal,
    #[error(
        "The server listens only on loopback (HOST); receivers cannot reach it. Listen on a LAN address or set LIBRARIAN_ADVERTISED_MEDIA_URL"
    )]
    ListenLoopback,
    #[error(
        "The server listens on an {listen} address (HOST) but the receiver uses {receiver}; set HOST or LIBRARIAN_ADVERTISED_MEDIA_URL to an address on the receiver's network"
    )]
    FamilyMismatch {
        listen: &'static str,
        receiver: &'static str,
    },
    #[error(
        "This server has no network route to the receiver; check that both are on the same network or set LIBRARIAN_ADVERTISED_MEDIA_URL"
    )]
    NoRoute,
    #[error(
        "The only path to the receiver is an IPv6 link-local address, which a receiver cannot use in a media URL; give the receiver an IPv4 or routable IPv6 address, or set LIBRARIAN_ADVERTISED_MEDIA_URL"
    )]
    LinkLocalOnly,
}

/// What the server was configured with; fixed for the life of the process.
#[derive(Clone, Debug, Default)]
pub struct MediaOriginConfig {
    pub advertised_media_url: Option<String>,
    pub listen_host: Option<String>,
    pub port: u16,
}

/// Choose the origin for one receiver. `route` returns the local address the
/// operating system would use to reach the receiver; [`route_local_address`]
/// in production, a fake in tests.
pub fn select_media_origin(
    config: &MediaOriginConfig,
    receiver: IpAddr,
    route: impl FnOnce(IpAddr) -> std::io::Result<IpAddr>,
) -> Result<MediaOrigin, MediaOriginError> {
    if let Some(url) = config
        .advertised_media_url
        .as_deref()
        .map(str::trim)
        .filter(|url| !url.is_empty())
    {
        return override_origin(url);
    }

    let receiver = receiver.to_canonical();
    let listen = config
        .listen_host
        .as_deref()
        .map(str::trim)
        .filter(|host| !host.is_empty())
        // HttpServerService falls back to 0.0.0.0 for an unparsable HOST.
        .and_then(|host| host.parse::<IpAddr>().ok())
        .unwrap_or(IpAddr::V4(Ipv4Addr::UNSPECIFIED));

    if !listen.is_unspecified() {
        let listen = listen.to_canonical();
        if listen.is_loopback() {
            return Err(MediaOriginError::ListenLoopback);
        }
        if family(listen) != family(receiver) {
            return Err(MediaOriginError::FamilyMismatch {
                listen: family(listen),
                receiver: family(receiver),
            });
        }
        if is_ipv6_link_local(listen) {
            return Err(MediaOriginError::LinkLocalOnly);
        }
        return Ok(MediaOrigin {
            base_url: http_origin(listen, config.port),
            source: MediaOriginSource::ListenAddress,
        });
    }

    // `0.0.0.0` accepts IPv4 only; `::` is dual-stack on the platforms we ship.
    if listen.is_ipv4() && receiver.is_ipv6() {
        return Err(MediaOriginError::FamilyMismatch {
            listen: family(listen),
            receiver: family(receiver),
        });
    }

    let local = route(receiver)
        .map_err(|_| MediaOriginError::NoRoute)?
        .to_canonical();
    if local.is_loopback() || local.is_unspecified() || local.is_multicast() {
        return Err(MediaOriginError::NoRoute);
    }
    if is_ipv6_link_local(local) {
        return Err(MediaOriginError::LinkLocalOnly);
    }
    Ok(MediaOrigin {
        base_url: http_origin(local, config.port),
        source: MediaOriginSource::Route,
    })
}

/// The local address the operating system routes `receiver` through. A UDP
/// `connect` only selects a route; no packet is sent.
pub fn route_local_address(receiver: IpAddr) -> std::io::Result<IpAddr> {
    let bind: SocketAddr = match receiver {
        IpAddr::V4(_) => (Ipv4Addr::UNSPECIFIED, 0).into(),
        IpAddr::V6(_) => (Ipv6Addr::UNSPECIFIED, 0).into(),
    };
    let socket = UdpSocket::bind(bind)?;
    // Any non-zero port: the Cast control port is as good as another.
    socket.connect((receiver, 8009))?;
    Ok(socket.local_addr()?.ip())
}

fn override_origin(url: &str) -> Result<MediaOrigin, MediaOriginError> {
    let parsed = url::Url::parse(url).map_err(|_| MediaOriginError::InvalidOverride)?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(MediaOriginError::InvalidOverride);
    }
    match parsed.host().ok_or(MediaOriginError::InvalidOverride)? {
        url::Host::Ipv4(address) if address.is_loopback() || address.is_unspecified() => {
            return Err(MediaOriginError::OverrideLoopback);
        }
        url::Host::Ipv6(address) => {
            let address = IpAddr::V6(address).to_canonical();
            if address.is_loopback() || address.is_unspecified() {
                return Err(MediaOriginError::OverrideLoopback);
            }
            if is_ipv6_link_local(address) {
                return Err(MediaOriginError::OverrideLinkLocal);
            }
        }
        url::Host::Domain(name) if name.eq_ignore_ascii_case("localhost") => {
            return Err(MediaOriginError::OverrideLoopback);
        }
        _ => {}
    }
    Ok(MediaOrigin {
        base_url: url.trim_end_matches('/').to_string(),
        source: MediaOriginSource::Override,
    })
}

fn http_origin(address: IpAddr, port: u16) -> String {
    match address {
        IpAddr::V4(address) => format!("http://{address}:{port}"),
        IpAddr::V6(address) => format!("http://[{address}]:{port}"),
    }
}

fn is_ipv6_link_local(address: IpAddr) -> bool {
    matches!(address, IpAddr::V6(address) if address.is_unicast_link_local())
}

/// The address family's name, for messages and logs (never the address).
pub fn family(address: IpAddr) -> &'static str {
    if address.is_ipv4() { "IPv4" } else { "IPv6" }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(advertised: Option<&str>, listen: Option<&str>) -> MediaOriginConfig {
        MediaOriginConfig {
            advertised_media_url: advertised.map(str::to_string),
            listen_host: listen.map(str::to_string),
            port: 3001,
        }
    }

    /// A host on a LAN, a VLAN and a Docker bridge: the route answers by subnet.
    fn multi_homed(receiver: IpAddr) -> std::io::Result<IpAddr> {
        let address = match receiver {
            IpAddr::V4(v4) if v4.octets()[..3] == [192, 168, 1] => "192.168.1.20",
            IpAddr::V4(v4) if v4.octets()[..3] == [10, 0, 30] => "10.0.30.5",
            IpAddr::V6(v6) if v6.segments()[0] == 0xfd12 => "fd12::20",
            IpAddr::V6(v6) if v6.is_unicast_link_local() => "fe80::20",
            _ => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::NetworkUnreachable,
                    "no route",
                ));
            }
        };
        Ok(address.parse().unwrap())
    }

    fn ip(value: &str) -> IpAddr {
        value.parse().unwrap()
    }

    #[test]
    fn each_receiver_gets_the_address_of_the_interface_that_reaches_it() {
        let config = config(None, None);
        let lan = select_media_origin(&config, ip("192.168.1.50"), multi_homed).unwrap();
        assert_eq!(lan.base_url, "http://192.168.1.20:3001");
        assert_eq!(lan.source, MediaOriginSource::Route);
        let vlan = select_media_origin(&config, ip("10.0.30.9"), multi_homed).unwrap();
        assert_eq!(vlan.base_url, "http://10.0.30.5:3001");
    }

    #[test]
    fn ipv6_receivers_need_a_dual_stack_listener_and_a_routable_address() {
        // The default 0.0.0.0 listener cannot serve an IPv6 receiver.
        assert_eq!(
            select_media_origin(&config(None, None), ip("fd12::50"), multi_homed),
            Err(MediaOriginError::FamilyMismatch {
                listen: "IPv4",
                receiver: "IPv6"
            })
        );
        let dual = config(None, Some("::"));
        assert_eq!(
            select_media_origin(&dual, ip("fd12::50"), multi_homed)
                .unwrap()
                .base_url,
            "http://[fd12::20]:3001"
        );
        // IPv4 receivers still work behind `::`, including mapped addresses.
        assert_eq!(
            select_media_origin(&dual, ip("::ffff:192.168.1.50"), multi_homed)
                .unwrap()
                .base_url,
            "http://192.168.1.20:3001"
        );
        // A link-local path has no zone the receiver could use.
        assert_eq!(
            select_media_origin(&dual, ip("fe80::50"), multi_homed),
            Err(MediaOriginError::LinkLocalOnly)
        );
    }

    #[test]
    fn explicit_override_wins_and_unusable_overrides_are_explained() {
        let chosen = select_media_origin(
            &config(Some("https://media.example.test/librarian/"), Some("::")),
            ip("192.168.1.50"),
            |_| panic!("an override never consults the route"),
        )
        .unwrap();
        assert_eq!(chosen.base_url, "https://media.example.test/librarian");
        assert_eq!(chosen.source, MediaOriginSource::Override);

        for (url, expected) in [
            ("http://127.0.0.1:3001", MediaOriginError::OverrideLoopback),
            ("http://[::1]:3001", MediaOriginError::OverrideLoopback),
            ("http://0.0.0.0:3001", MediaOriginError::OverrideLoopback),
            ("http://localhost:3001", MediaOriginError::OverrideLoopback),
            ("http://[fe80::1]:3001", MediaOriginError::OverrideLinkLocal),
            ("ftp://192.168.1.20", MediaOriginError::InvalidOverride),
            ("not a url", MediaOriginError::InvalidOverride),
        ] {
            assert_eq!(
                select_media_origin(&config(Some(url), None), ip("192.168.1.50"), multi_homed),
                Err(expected),
                "{url}"
            );
        }
    }

    #[test]
    fn a_specific_listen_address_is_the_only_one_offered() {
        let chosen =
            select_media_origin(&config(None, Some("10.0.30.5")), ip("192.168.1.50"), |_| {
                panic!("a specific listener never consults the route")
            })
            .unwrap();
        assert_eq!(chosen.base_url, "http://10.0.30.5:3001");
        assert_eq!(chosen.source, MediaOriginSource::ListenAddress);
        assert_eq!(
            select_media_origin(
                &config(None, Some("127.0.0.1")),
                ip("192.168.1.50"),
                multi_homed
            ),
            Err(MediaOriginError::ListenLoopback)
        );
        assert_eq!(
            select_media_origin(
                &config(None, Some("fd12::20")),
                ip("192.168.1.50"),
                multi_homed
            ),
            Err(MediaOriginError::FamilyMismatch {
                listen: "IPv6",
                receiver: "IPv4"
            })
        );
    }

    #[test]
    fn unreachable_receivers_are_refused_without_naming_an_address() {
        let error =
            select_media_origin(&config(None, None), ip("172.16.4.4"), multi_homed).unwrap_err();
        assert_eq!(error, MediaOriginError::NoRoute);
        assert_eq!(
            select_media_origin(&config(None, None), ip("192.168.1.50"), |_| Ok(ip(
                "127.0.0.1"
            ))),
            Err(MediaOriginError::NoRoute)
        );
        // No explanation carries an address, so they are safe to show and log.
        for error in [
            MediaOriginError::NoRoute,
            MediaOriginError::LinkLocalOnly,
            MediaOriginError::ListenLoopback,
            MediaOriginError::FamilyMismatch {
                listen: "IPv4",
                receiver: "IPv6",
            },
        ] {
            let message = error.to_string();
            assert!(
                !message
                    .chars()
                    .any(|c| c.is_ascii_digit() && c != '4' && c != '6'),
                "{message}"
            );
        }
    }

    #[test]
    fn the_real_route_lookup_sends_nothing_and_answers_for_loopback() {
        // Loopback always has a route; this only proves the syscall shape.
        assert!(route_local_address(ip("127.0.0.1")).unwrap().is_loopback());
    }
}
