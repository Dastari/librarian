//! UPnP / DLNA MediaRenderer endpoint resolution, DIDL-Lite metadata, and
//! bounded SOAP control client (#86, #87).
//!
//! All outbound HTTP requests use [`crate::services::http_client::outbound_client_builder`]
//! with [`OutboundHttpProfile::LocalService`] (no redirects, short connect timeout,
//! bounded response bodies) and strict per-renderer IP scoping so a renderer
//! description can never redirect control traffic to another host or loopback.

use std::collections::BTreeMap;
#[cfg(test)]
use std::collections::HashMap;
use std::net::IpAddr;
#[cfg(test)]
use std::net::SocketAddr;
#[cfg(test)]
use std::sync::Arc;
use std::time::Duration;

#[cfg(test)]
use parking_lot::RwLock;
use quick_xml::Reader;
use quick_xml::events::Event;
use reqwest::Client;
use url::{Host, Url};

use super::CastService;
use super::connection::CastMetadata;
use super::describe::{DlnaEndpoints, DlnaServiceEndpoint, UpnpDescription, UpnpService};
use super::error::{CastError, CastFailure};
use super::service::CastRemoteStatus;
use crate::services::http_client::{
    OutboundHttpProfile, outbound_client_builder, response_bytes_limited,
};

/// Bounded SOAP control deadline (well under `CAST_COMMAND_TIMEOUT`).
pub const DLNA_SOAP_TIMEOUT: Duration = Duration::from_secs(6);
/// Shorter deadline for optional discovery-time `GetProtocolInfo` probing.
pub const DLNA_PROBE_TIMEOUT: Duration = Duration::from_secs(2);
/// Hard cap on any SOAP response body read from a renderer.
pub const DLNA_SOAP_RESPONSE_MAX_BYTES: usize = 128 * 1024;
/// Maximum number of `Sink` entries retained from `GetProtocolInfo`.
const MAX_SINK_PROTOCOLS: usize = 128;

/// Standard DLNA streaming flags for original, byte-seekable media (`OP=01;CI=0`).
pub const DLNA_FLAGS_STREAMING_DIRECT: &str = "01700000000000000000000000000000";
/// Standard DLNA streaming flags for converted progressive media (`CI=1`).
pub const DLNA_FLAGS_STREAMING_CONVERTED: &str = "01500000000000000000000000000000";

/// Build the `contentFeatures.dlna.org` / `protocolInfo` fourth field for a stream.
pub fn dlna_content_features(
    content_type: &str,
    is_converted: bool,
    byte_seek: bool,
    time_seek: bool,
) -> String {
    let op = format!("{}{}", u8::from(time_seek), u8::from(byte_seek));
    let ci = u8::from(is_converted);
    let flags = if is_converted {
        DLNA_FLAGS_STREAMING_CONVERTED
    } else {
        DLNA_FLAGS_STREAMING_DIRECT
    };
    let mime = content_type
        .split(';')
        .next()
        .unwrap_or(content_type)
        .trim()
        .to_ascii_lowercase();
    let pn = match mime.as_str() {
        "audio/mpeg" => Some("MP3"),
        _ => None,
    };
    match pn {
        Some(profile) => {
            format!(
                "DLNA.ORG_PN={profile};DLNA.ORG_OP={op};DLNA.ORG_CI={ci};DLNA.ORG_FLAGS={flags}"
            )
        }
        None => format!("DLNA.ORG_OP={op};DLNA.ORG_CI={ci};DLNA.ORG_FLAGS={flags}"),
    }
}

/// Build the 4-field DLNA `protocolInfo` string for DIDL-Lite `<res protocolInfo="...">`.
pub fn dlna_protocol_info(
    content_type: &str,
    is_converted: bool,
    byte_seek: bool,
    time_seek: bool,
) -> String {
    let mime = content_type
        .split(';')
        .next()
        .unwrap_or(content_type)
        .trim();
    let features = dlna_content_features(mime, is_converted, byte_seek, time_seek);
    format!("http-get:*:{mime}:{features}")
}

/// Validate that a URL is `http://` with a literal IP matching `expected_ip`,
/// no credentials, a valid non-zero port, and within allowed LAN ranges.
pub fn validate_scoped_dlna_url(raw: &str, expected_ip: IpAddr) -> Result<Url, String> {
    let mut url = Url::parse(raw.trim()).map_err(|_| "URL is malformed".to_string())?;
    if url.scheme() != "http" {
        return Err("URL must use http".to_string());
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err("URL must not carry credentials".to_string());
    }
    let host_ip = match url.host() {
        Some(Host::Ipv4(ip)) => IpAddr::V4(ip),
        Some(Host::Ipv6(ip)) => IpAddr::V6(ip),
        Some(Host::Domain(_)) | None => {
            return Err("URL must use the discovered renderer's literal IP address".to_string());
        }
    };
    if host_ip.to_canonical() != expected_ip.to_canonical() {
        return Err("URL points to a different host than the discovered renderer".to_string());
    }
    let port = url
        .port_or_known_default()
        .filter(|port| *port > 0)
        .ok_or_else(|| "URL port is invalid".to_string())?;
    CastService::validate_target(&host_ip.to_string(), i32::from(port))
        .map_err(|error| error.to_string())?;
    url.set_fragment(None);
    Ok(url)
}

/// Resolve `URLBase` and relative `AVTransport`, `RenderingControl`, and
/// `ConnectionManager` endpoints from a UPnP device description, strictly
/// scoped to `discovered_ip`.
pub fn resolve_dlna_endpoints(
    discovered_ip: IpAddr,
    description_url: &str,
    description: &UpnpDescription,
) -> DlnaEndpoints {
    let mut endpoints = DlnaEndpoints::default();
    let doc_url = match validate_scoped_dlna_url(description_url, discovered_ip) {
        Ok(url) => url,
        Err(reason) => {
            endpoints.scope_error = Some(format!("Description URL rejected: {reason}"));
            return endpoints;
        }
    };

    let effective_base = if let Some(raw_base) = description
        .url_base
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        let joined = match doc_url.join(raw_base) {
            Ok(url) => url,
            Err(_) => {
                endpoints.scope_error = Some("URLBase is malformed".to_string());
                return endpoints;
            }
        };
        match validate_scoped_dlna_url(joined.as_str(), discovered_ip) {
            Ok(valid) => {
                endpoints.url_base = Some(valid.to_string());
                valid
            }
            Err(reason) => {
                endpoints.scope_error = Some(format!("URLBase rejected: {reason}"));
                return endpoints;
            }
        }
    } else {
        doc_url
    };

    for service in &description.service_entries {
        let Some(kind) = classify_upnp_service(&service.service_type) else {
            continue;
        };
        let slot = match kind {
            UpnpServiceKind::AvTransport => &mut endpoints.av_transport,
            UpnpServiceKind::RenderingControl => &mut endpoints.rendering_control,
            UpnpServiceKind::ConnectionManager => &mut endpoints.connection_manager,
        };
        if slot.is_some() {
            continue;
        }
        match resolve_service_endpoint(&effective_base, discovered_ip, service) {
            Ok(Some(resolved)) => *slot = Some(resolved),
            Ok(None) => {}
            Err(reason) => {
                if endpoints.scope_error.is_none() {
                    endpoints.scope_error =
                        Some(format!("{} endpoint rejected: {reason}", kind.name()));
                }
            }
        }
    }

    endpoints
}

/// Re-validate persisted `DlnaEndpoints` from `CastDevice.discoveryDetails`
/// against `expected_ip` before issuing any SOAP request.
pub fn validate_stored_endpoints(
    endpoints: &DlnaEndpoints,
    expected_ip: IpAddr,
) -> Result<DlnaEndpoints, CastError> {
    if let Some(reason) = endpoints.scope_error.as_deref() {
        return Err(CastError::new(
            CastFailure::Rejected,
            format!("DLNA endpoints rejected by scope policy: {reason}"),
        ));
    }
    let validate_service = |service: &Option<DlnaServiceEndpoint>,
                            name: &str|
     -> Result<Option<DlnaServiceEndpoint>, CastError> {
        let Some(service) = service else {
            return Ok(None);
        };
        if service.service_type.trim().is_empty() {
            return Err(CastError::new(
                CastFailure::Rejected,
                format!("DLNA {name} serviceType is empty"),
            ));
        }
        let control =
            validate_scoped_dlna_url(&service.control_url, expected_ip).map_err(|reason| {
                CastError::new(
                    CastFailure::Rejected,
                    format!("DLNA {name} controlURL out of scope: {reason}"),
                )
            })?;
        let scpd = match service.scpd_url.as_deref() {
            Some(raw) => Some(
                validate_scoped_dlna_url(raw, expected_ip)
                    .map_err(|reason| {
                        CastError::new(
                            CastFailure::Rejected,
                            format!("DLNA {name} SCPDURL out of scope: {reason}"),
                        )
                    })?
                    .to_string(),
            ),
            None => None,
        };
        Ok(Some(DlnaServiceEndpoint {
            service_type: service.service_type.trim().to_string(),
            control_url: control.to_string(),
            scpd_url: scpd,
        }))
    };

    let url_base = match endpoints.url_base.as_deref() {
        Some(raw) => Some(
            validate_scoped_dlna_url(raw, expected_ip)
                .map_err(|reason| {
                    CastError::new(
                        CastFailure::Rejected,
                        format!("DLNA URLBase out of scope: {reason}"),
                    )
                })?
                .to_string(),
        ),
        None => None,
    };

    Ok(DlnaEndpoints {
        url_base,
        av_transport: validate_service(&endpoints.av_transport, "AVTransport")?,
        rendering_control: validate_service(&endpoints.rendering_control, "RenderingControl")?,
        connection_manager: validate_service(&endpoints.connection_manager, "ConnectionManager")?,
        sink_protocols: endpoints.sink_protocols.clone(),
        scope_error: None,
    })
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum UpnpServiceKind {
    AvTransport,
    RenderingControl,
    ConnectionManager,
}

impl UpnpServiceKind {
    fn name(self) -> &'static str {
        match self {
            Self::AvTransport => "AVTransport",
            Self::RenderingControl => "RenderingControl",
            Self::ConnectionManager => "ConnectionManager",
        }
    }
}

fn classify_upnp_service(service_type: &str) -> Option<UpnpServiceKind> {
    let lower = service_type.trim().to_ascii_lowercase();
    let rest = lower.strip_prefix("urn:schemas-upnp-org:service:")?;
    let (name, version) = rest.split_once(':')?;
    if version.is_empty() || !version.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    match name {
        "avtransport" => Some(UpnpServiceKind::AvTransport),
        "renderingcontrol" => Some(UpnpServiceKind::RenderingControl),
        "connectionmanager" => Some(UpnpServiceKind::ConnectionManager),
        _ => None,
    }
}

fn resolve_service_endpoint(
    base: &Url,
    discovered_ip: IpAddr,
    service: &UpnpService,
) -> Result<Option<DlnaServiceEndpoint>, String> {
    let Some(raw_control) = service
        .control_url
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    else {
        return Ok(None);
    };
    let joined_control = base
        .join(raw_control)
        .map_err(|_| "controlURL could not be resolved".to_string())?;
    let control_url = validate_scoped_dlna_url(joined_control.as_str(), discovered_ip)?;

    let scpd_url = match service
        .scpd_url
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        Some(raw_scpd) => {
            let joined = base
                .join(raw_scpd)
                .map_err(|_| "SCPDURL could not be resolved".to_string())?;
            Some(validate_scoped_dlna_url(joined.as_str(), discovered_ip)?.to_string())
        }
        None => None,
    };

    Ok(Some(DlnaServiceEndpoint {
        service_type: service.service_type.trim().to_string(),
        control_url: control_url.to_string(),
        scpd_url,
    }))
}

/// Parse `ConnectionManager::GetProtocolInfo`'s `Sink` comma-separated list.
pub fn parse_sink_protocols(raw: &str) -> Vec<String> {
    let mut out = Vec::new();
    for entry in raw.split(',') {
        let trimmed = entry.trim();
        if trimmed.is_empty() {
            continue;
        }
        if !out.iter().any(|existing| existing == trimmed) {
            out.push(trimmed.to_string());
        }
        if out.len() >= MAX_SINK_PROTOCOLS {
            break;
        }
    }
    out
}

/// Whether `sink_protocols` permits `mime` over `http-get`.
/// Empty `sink_protocols` (renderer lacked ConnectionManager or returned none)
/// returns `true` so conservative DLNA profile rules decide.
pub fn sink_accepts_mime(sink_protocols: &[String], mime: &str) -> bool {
    if sink_protocols.is_empty() {
        return true;
    }
    let wanted = mime
        .split(';')
        .next()
        .unwrap_or(mime)
        .trim()
        .to_ascii_lowercase();
    let wanted_type = wanted.split_once('/').map(|(kind, _)| kind);
    sink_protocols.iter().any(|entry| {
        let mut parts = entry.split(':');
        let protocol = parts.next().unwrap_or_default().trim().to_ascii_lowercase();
        let _network = parts.next();
        let format = parts
            .next()
            .unwrap_or_default()
            .split(';')
            .next()
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase();
        if protocol != "http-get" && protocol != "*" {
            return false;
        }
        if format == "*" || format == "*/*" || format == wanted {
            return true;
        }
        if let (Some(prefix), Some(wanted_type)) = (format.strip_suffix("/*"), wanted_type) {
            return prefix == wanted_type;
        }
        false
    })
}

/// True when the renderer explicitly advertised HTTP `Sink` formats, includes
/// audio, and advertises neither video nor wildcard formats.
pub fn sink_is_audio_only(sink_protocols: &[String]) -> bool {
    if sink_protocols.is_empty() {
        return false;
    }
    let mut has_audio = false;
    let mut has_video_or_any = false;
    for entry in sink_protocols {
        let mut parts = entry.split(':');
        let protocol = parts.next().unwrap_or_default().trim().to_ascii_lowercase();
        let _network = parts.next();
        let format = parts
            .next()
            .unwrap_or_default()
            .split(';')
            .next()
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase();
        if protocol != "http-get" && protocol != "*" {
            continue;
        }
        if format == "*" || format == "*/*" || format.starts_with("video/") {
            has_video_or_any = true;
        } else if format.starts_with("audio/") {
            has_audio = true;
        }
    }
    has_audio && !has_video_or_any
}

/// Metadata and stream description needed to construct DIDL-Lite XML for `SetAVTransportURI`.
#[derive(Clone, Debug)]
pub struct DlnaMediaItem {
    pub item_id: String,
    pub stream_url: String,
    pub content_type: String,
    pub protocol_info: String,
    pub duration_seconds: Option<f64>,
    pub size_bytes: Option<u64>,
    pub resolution: Option<(i32, i32)>,
    pub metadata: Option<CastMetadata>,
    pub fallback_title: String,
}

/// Escape text or attribute values for XML / SOAP / DIDL-Lite.
pub fn xml_escape(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(ch),
        }
    }
    out
}

/// Format seconds as UPnP `H:MM:SS.000` (for DIDL-Lite `<res duration="...">`).
pub fn format_upnp_duration(seconds: f64) -> Option<String> {
    if !seconds.is_finite() || seconds <= 0.0 {
        return None;
    }
    let total_ms = (seconds * 1000.0).round() as u64;
    let ms = total_ms % 1000;
    let total_secs = total_ms / 1000;
    let secs = total_secs % 60;
    let mins = (total_secs / 60) % 60;
    let hours = total_secs / 3600;
    Some(format!("{hours}:{mins:02}:{secs:02}.{ms:03}"))
}

/// Format seconds as UPnP `HH:MM:SS` (for `AVTransport::Seek` `REL_TIME`).
pub fn format_seek_target(seconds: f64) -> Result<String, CastError> {
    if !seconds.is_finite() || seconds < 0.0 {
        return Err(CastError::new(
            CastFailure::Rejected,
            "seek target must be finite and non-negative",
        ));
    }
    let total_secs = seconds.floor() as u64;
    let secs = total_secs % 60;
    let mins = (total_secs / 60) % 60;
    let hours = total_secs / 3600;
    Ok(format!("{hours:02}:{mins:02}:{secs:02}"))
}

/// Parse UPnP duration/position strings (`H:MM:SS`, `HH:MM:SS.fff`, `H:MM:SS/F`).
pub fn parse_upnp_time(raw: &str) -> Option<f64> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.eq_ignore_ascii_case("NOT_IMPLEMENTED")
        || trimmed.eq_ignore_ascii_case("UNKNOWN")
    {
        return None;
    }
    let mut parts = trimmed.split(':');
    let hours: u64 = parts.next()?.trim().parse().ok()?;
    let mins: u64 = parts.next()?.trim().parse().ok()?;
    let sec_part = parts.next()?.trim();
    if parts.next().is_some() || mins >= 60 {
        return None;
    }
    let secs: f64 = if let Some((whole, frac)) = sec_part.split_once('/') {
        let whole: f64 = whole.parse().ok()?;
        let _frames: f64 = frac.parse().ok()?;
        whole
    } else {
        sec_part.parse().ok()?
    };
    if !secs.is_finite() || !(0.0..60.0).contains(&secs) {
        return None;
    }
    let total = (hours as f64) * 3600.0 + (mins as f64) * 60.0 + secs;
    total.is_finite().then_some(total)
}

/// Build spec-compliant DIDL-Lite XML for `AVTransport::SetAVTransportURI`.
pub fn build_didl_lite(item: &DlnaMediaItem) -> String {
    let is_audio = item
        .content_type
        .trim()
        .to_ascii_lowercase()
        .starts_with("audio/");
    let (title, upnp_class, artist, album, release_date, artwork) = match item.metadata.as_ref() {
        Some(CastMetadata::Movie {
            title,
            release_date,
            images,
            ..
        }) => (
            title.as_str(),
            if is_audio {
                "object.item.audioItem"
            } else {
                "object.item.videoItem.movie"
            },
            None,
            None,
            release_date.as_deref(),
            images.first().map(String::as_str),
        ),
        Some(CastMetadata::Episode {
            series_title,
            episode_title,
            images,
            ..
        }) => {
            let chosen = episode_title
                .as_deref()
                .or(series_title.as_deref())
                .unwrap_or(item.fallback_title.as_str());
            (
                chosen,
                if is_audio {
                    "object.item.audioItem"
                } else {
                    "object.item.videoItem"
                },
                series_title.as_deref(),
                None,
                None,
                images.first().map(String::as_str),
            )
        }
        Some(CastMetadata::Track {
            title,
            artist,
            album,
            images,
        }) => (
            title.as_str(),
            "object.item.audioItem.musicTrack",
            artist.as_deref(),
            album.as_deref(),
            None,
            images.first().map(String::as_str),
        ),
        Some(CastMetadata::Generic {
            title,
            subtitle,
            images,
        }) => (
            title.as_str(),
            if is_audio {
                "object.item.audioItem.audioBook"
            } else {
                "object.item.videoItem"
            },
            subtitle.as_deref(),
            None,
            None,
            images.first().map(String::as_str),
        ),
        None => (
            item.fallback_title.as_str(),
            if is_audio {
                "object.item.audioItem"
            } else {
                "object.item.videoItem"
            },
            None,
            None,
            None,
            None,
        ),
    };

    let mut xml = String::with_capacity(512);
    xml.push_str(
        r#"<DIDL-Lite xmlns="urn:schemas-upnp-org:metadata-1-0/DIDL-Lite/" xmlns:dc="http://purl.org/dc/elements/1.1/" xmlns:upnp="urn:schemas-upnp-org:metadata-1-0/upnp/" xmlns:dlna="urn:schemas-dlna-org:metadata-1-0/">"#,
    );
    xml.push_str(&format!(
        r#"<item id="{}" parentID="0" restricted="1">"#,
        xml_escape(&item.item_id)
    ));
    xml.push_str(&format!("<dc:title>{}</dc:title>", xml_escape(title)));
    xml.push_str(&format!("<upnp:class>{upnp_class}</upnp:class>"));
    if let Some(artist) = artist.filter(|value| !value.trim().is_empty()) {
        let escaped = xml_escape(artist);
        xml.push_str(&format!("<dc:creator>{escaped}</dc:creator>"));
        xml.push_str(&format!("<upnp:artist>{escaped}</upnp:artist>"));
    }
    if let Some(album) = album.filter(|value| !value.trim().is_empty()) {
        xml.push_str(&format!("<upnp:album>{}</upnp:album>", xml_escape(album)));
    }
    if let Some(date) = release_date.filter(|value| !value.trim().is_empty()) {
        xml.push_str(&format!("<dc:date>{}</dc:date>", xml_escape(date)));
    }
    if let Some(art) = artwork.filter(|value| !value.trim().is_empty()) {
        xml.push_str(&format!(
            r#"<upnp:albumArtURI dlna:profileID="JPEG_TN">{}</upnp:albumArtURI>"#,
            xml_escape(art)
        ));
    }

    xml.push_str(&format!(
        r#"<res protocolInfo="{}""#,
        xml_escape(&item.protocol_info)
    ));
    if let Some(duration) = item.duration_seconds.and_then(format_upnp_duration) {
        xml.push_str(&format!(r#" duration="{duration}""#));
    }
    if let Some(size) = item.size_bytes.filter(|size| *size > 0) {
        xml.push_str(&format!(r#" size="{size}""#));
    }
    if !is_audio
        && let Some((w, h)) = item.resolution
        && w > 0
        && h > 0
    {
        xml.push_str(&format!(r#" resolution="{w}x{h}""#));
    }
    xml.push('>');
    xml.push_str(&xml_escape(&item.stream_url));
    xml.push_str("</res></item></DIDL-Lite>");
    xml
}

/// Build a SOAP 1.1 envelope for a UPnP action.
pub fn build_soap_envelope(service_type: &str, action: &str, arguments: &[(&str, &str)]) -> String {
    let mut body = String::with_capacity(512);
    body.push_str(
        r#"<?xml version="1.0" encoding="utf-8"?><s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/" s:encodingStyle="http://schemas.xmlsoap.org/soap/encoding/"><s:Body>"#,
    );
    body.push_str(&format!(
        r#"<u:{action} xmlns:u="{}">"#,
        xml_escape(service_type)
    ));
    for (name, value) in arguments {
        body.push_str(&format!("<{name}>{}</{name}>", xml_escape(value)));
    }
    body.push_str(&format!("</u:{action}></s:Body></s:Envelope>"));
    body
}

/// Parsed SOAP fault from a UPnP renderer.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SoapFault {
    pub fault_code: Option<String>,
    pub fault_string: Option<String>,
    pub upnp_error_code: Option<u32>,
    pub upnp_error_description: Option<String>,
}

/// Result of parsing a SOAP response XML document.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SoapParseError {
    Fault(SoapFault),
    Protocol(String),
}

/// Parse a SOAP XML response regardless of namespace prefixes (`s:`, `SOAP-ENV:`,
/// `soap:`, default `xmlns`, etc.), returning either the action response fields
/// or a structured SOAP/UPnP fault.
pub fn parse_soap_response(
    xml: &str,
    action: &str,
) -> Result<BTreeMap<String, String>, SoapParseError> {
    let expected_response = format!("{action}Response");
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(false);

    let mut path: Vec<String> = Vec::new();
    let mut text = String::new();
    let mut fields = BTreeMap::new();
    let mut saw_body = false;
    let mut saw_response = false;
    let mut saw_fault = false;
    let mut fault = SoapFault::default();

    loop {
        match reader.read_event() {
            Ok(Event::Start(element)) => {
                let local = element.name().local_name().as_ref().to_string();
                path.push(local);
                if path.len() == 2
                    && path[0].eq_ignore_ascii_case("Envelope")
                    && path[1].eq_ignore_ascii_case("Body")
                {
                    saw_body = true;
                } else if saw_body && path.len() == 3 {
                    if path[2].eq_ignore_ascii_case("Fault") {
                        saw_fault = true;
                    } else if path[2] == expected_response {
                        saw_response = true;
                    }
                }
                text.clear();
            }
            Ok(Event::Empty(element)) => {
                let local = element.name().local_name().as_ref().to_string();
                if saw_body && path.len() == 2 && local == expected_response {
                    saw_response = true;
                } else if saw_response && path.len() == 3 {
                    fields.entry(local).or_insert_with(String::new);
                }
            }
            Ok(Event::Text(value)) => {
                if let Ok(unescaped) = quick_xml::escape::unescape(&value) {
                    text.push_str(&unescaped);
                }
            }
            Ok(Event::CData(value)) => text.push_str(&value),
            Ok(Event::GeneralRef(reference)) => {
                if let Ok(Some(character)) = reference.resolve_char_ref() {
                    text.push(character);
                } else if let Some(resolved) =
                    quick_xml::escape::resolve_predefined_entity(&reference)
                {
                    text.push_str(resolved);
                }
            }
            Ok(Event::End(_)) => {
                let value = text.trim().to_string();
                if saw_fault {
                    if let Some(last) = path.last().map(String::as_str) {
                        match last {
                            "faultcode" if !value.is_empty() => fault.fault_code = Some(value),
                            "faultstring" if !value.is_empty() => fault.fault_string = Some(value),
                            "errorCode" if !value.is_empty() => {
                                fault.upnp_error_code = value.parse::<u32>().ok();
                            }
                            "errorDescription" if !value.is_empty() => {
                                fault.upnp_error_description = Some(value);
                            }
                            _ => {}
                        }
                    }
                } else if saw_response && path.len() == 4 {
                    if let Some(field) = path.last() {
                        fields.insert(field.clone(), value);
                    }
                }
                path.pop();
                text.clear();
            }
            Ok(Event::Eof) => break,
            Ok(_) => {}
            Err(error) => {
                return Err(SoapParseError::Protocol(format!(
                    "malformed SOAP XML: {error}"
                )));
            }
        }
    }

    if saw_fault {
        return Err(SoapParseError::Fault(fault));
    }
    if !saw_body || !saw_response {
        return Err(SoapParseError::Protocol(format!(
            "SOAP response missing {expected_response}"
        )));
    }
    Ok(fields)
}

/// Parsed response from `AVTransport::GetPositionInfo`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct DlnaPositionInfo {
    pub duration: Option<f64>,
    pub rel_time: Option<f64>,
    pub track_uri: Option<String>,
}

/// Parsed response from `AVTransport::GetTransportInfo`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DlnaTransportInfo {
    pub transport_state: String,
    pub transport_status: String,
}

/// Bounded HTTP/SOAP client for UPnP/DLNA renderers.
#[derive(Clone)]
pub struct DlnaClient {
    http: Client,
    probe_http: Client,
    #[cfg(test)]
    test_endpoint_remap: Arc<RwLock<HashMap<SocketAddr, SocketAddr>>>,
}

impl std::fmt::Debug for DlnaClient {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("DlnaClient").finish()
    }
}

impl DlnaClient {
    pub fn new() -> anyhow::Result<Self> {
        Self::with_timeouts(DLNA_SOAP_TIMEOUT, DLNA_PROBE_TIMEOUT)
    }

    pub fn with_timeouts(soap_timeout: Duration, probe_timeout: Duration) -> anyhow::Result<Self> {
        let http = outbound_client_builder(OutboundHttpProfile::LocalService)
            .timeout(soap_timeout)
            .redirect(reqwest::redirect::Policy::none())
            .build()?;
        let probe_http = outbound_client_builder(OutboundHttpProfile::LocalService)
            .timeout(probe_timeout)
            .redirect(reqwest::redirect::Policy::none())
            .build()?;
        Ok(Self {
            http,
            probe_http,
            #[cfg(test)]
            test_endpoint_remap: Arc::new(RwLock::new(HashMap::new())),
        })
    }

    /// Test-only: route HTTP traffic addressed to synthetic LAN `logical`
    /// (e.g. `192.168.1.50:9197`) to a local mock server `actual` (`127.0.0.1:port`)
    /// while preserving full LAN scope validation on all logical URLs.
    #[cfg(test)]
    pub fn remap_test_endpoint(&self, logical: SocketAddr, actual: SocketAddr) {
        self.test_endpoint_remap.write().insert(logical, actual);
    }

    #[cfg(test)]
    fn resolve_wire_url(&self, logical_url: &str) -> String {
        let Ok(mut parsed) = Url::parse(logical_url) else {
            return logical_url.to_string();
        };
        let ip = match parsed.host() {
            Some(Host::Ipv4(ip)) => IpAddr::V4(ip),
            Some(Host::Ipv6(ip)) => IpAddr::V6(ip),
            _ => return logical_url.to_string(),
        };
        let Some(port) = parsed.port_or_known_default() else {
            return logical_url.to_string();
        };
        let key = SocketAddr::new(ip, port);
        if let Some(actual) = self.test_endpoint_remap.read().get(&key).copied() {
            let _ = parsed.set_ip_host(actual.ip());
            let _ = parsed.set_port(Some(actual.port()));
            return parsed.to_string();
        }
        logical_url.to_string()
    }

    #[cfg(not(test))]
    fn resolve_wire_url(&self, logical_url: &str) -> String {
        logical_url.to_string()
    }

    async fn soap_call(
        &self,
        client: &Client,
        endpoint: &DlnaServiceEndpoint,
        action: &str,
        arguments: &[(&str, &str)],
        is_load_phase: bool,
    ) -> Result<BTreeMap<String, String>, CastError> {
        let envelope = build_soap_envelope(&endpoint.service_type, action, arguments);
        let soap_action = format!("\"{}#{action}\"", endpoint.service_type);
        let wire_url = self.resolve_wire_url(&endpoint.control_url);

        let response = client
            .post(&wire_url)
            .header("Content-Type", "text/xml; charset=\"utf-8\"")
            .header("SOAPACTION", soap_action)
            .body(envelope)
            .send()
            .await
            .map_err(|error| classify_reqwest_error(action, &error))?;

        let status = response.status();
        let bytes = response_bytes_limited(response, DLNA_SOAP_RESPONSE_MAX_BYTES)
            .await
            .map_err(|error| {
                CastError::new(
                    CastFailure::Protocol,
                    format!("DLNA {action} response read failed: {error}"),
                )
            })?;
        let text = String::from_utf8_lossy(&bytes);

        match parse_soap_response(&text, action) {
            Ok(fields) if status.is_success() => Ok(fields),
            Ok(_) => Err(CastError::new(
                CastFailure::Protocol,
                format!("DLNA {action} returned HTTP {}", status.as_u16()),
            )),
            Err(SoapParseError::Fault(fault)) => {
                Err(classify_soap_fault(action, &fault, is_load_phase))
            }
            Err(SoapParseError::Protocol(reason)) => {
                if status.is_redirection() {
                    Err(CastError::new(
                        CastFailure::Rejected,
                        format!("DLNA {action} attempted redirect HTTP {}", status.as_u16()),
                    ))
                } else if !status.is_success() {
                    Err(CastError::new(
                        if is_load_phase {
                            CastFailure::LoadFailed
                        } else {
                            CastFailure::Rejected
                        },
                        format!("DLNA {action} HTTP {}: {reason}", status.as_u16()),
                    ))
                } else {
                    Err(CastError::new(
                        CastFailure::Protocol,
                        format!("DLNA {action} reply invalid: {reason}"),
                    ))
                }
            }
        }
    }

    pub async fn set_av_transport_uri(
        &self,
        endpoint: &DlnaServiceEndpoint,
        uri: &str,
        didl_lite: &str,
    ) -> Result<(), CastError> {
        self.soap_call(
            &self.http,
            endpoint,
            "SetAVTransportURI",
            &[
                ("InstanceID", "0"),
                ("CurrentURI", uri),
                ("CurrentURIMetaData", didl_lite),
            ],
            true,
        )
        .await
        .map(drop)
    }

    pub async fn play(&self, endpoint: &DlnaServiceEndpoint) -> Result<(), CastError> {
        self.soap_call(
            &self.http,
            endpoint,
            "Play",
            &[("InstanceID", "0"), ("Speed", "1")],
            false,
        )
        .await
        .map(drop)
    }

    pub async fn play_for_launch(&self, endpoint: &DlnaServiceEndpoint) -> Result<(), CastError> {
        self.soap_call(
            &self.http,
            endpoint,
            "Play",
            &[("InstanceID", "0"), ("Speed", "1")],
            true,
        )
        .await
        .map(drop)
    }

    pub async fn pause(&self, endpoint: &DlnaServiceEndpoint) -> Result<(), CastError> {
        self.soap_call(&self.http, endpoint, "Pause", &[("InstanceID", "0")], false)
            .await
            .map(drop)
    }

    pub async fn stop(&self, endpoint: &DlnaServiceEndpoint) -> Result<(), CastError> {
        self.soap_call(&self.http, endpoint, "Stop", &[("InstanceID", "0")], false)
            .await
            .map(drop)
    }

    pub async fn seek(
        &self,
        endpoint: &DlnaServiceEndpoint,
        position_seconds: f64,
    ) -> Result<(), CastError> {
        let target = format_seek_target(position_seconds)?;
        self.soap_call(
            &self.http,
            endpoint,
            "Seek",
            &[
                ("InstanceID", "0"),
                ("Unit", "REL_TIME"),
                ("Target", &target),
            ],
            false,
        )
        .await
        .map(drop)
    }

    pub async fn get_position_info(
        &self,
        endpoint: &DlnaServiceEndpoint,
    ) -> Result<DlnaPositionInfo, CastError> {
        let fields = self
            .soap_call(
                &self.http,
                endpoint,
                "GetPositionInfo",
                &[("InstanceID", "0")],
                false,
            )
            .await?;
        Ok(DlnaPositionInfo {
            duration: fields
                .get("TrackDuration")
                .and_then(|value| parse_upnp_time(value)),
            rel_time: fields
                .get("RelTime")
                .and_then(|value| parse_upnp_time(value)),
            track_uri: fields
                .get("TrackURI")
                .map(|value| value.trim().to_string())
                .filter(|value| {
                    !value.is_empty() && !value.eq_ignore_ascii_case("NOT_IMPLEMENTED")
                }),
        })
    }

    pub async fn get_transport_info(
        &self,
        endpoint: &DlnaServiceEndpoint,
    ) -> Result<DlnaTransportInfo, CastError> {
        let fields = self
            .soap_call(
                &self.http,
                endpoint,
                "GetTransportInfo",
                &[("InstanceID", "0")],
                false,
            )
            .await?;
        let transport_state = fields
            .get("CurrentTransportState")
            .map(|value| value.trim().to_ascii_uppercase())
            .filter(|value| !value.is_empty())
            .ok_or_else(|| {
                CastError::new(
                    CastFailure::Protocol,
                    "GetTransportInfo missing CurrentTransportState",
                )
            })?;
        let transport_status = fields
            .get("CurrentTransportStatus")
            .map(|value| value.trim().to_ascii_uppercase())
            .unwrap_or_else(|| "OK".to_string());
        Ok(DlnaTransportInfo {
            transport_state,
            transport_status,
        })
    }

    pub async fn get_volume(&self, endpoint: &DlnaServiceEndpoint) -> Result<f64, CastError> {
        let fields = self
            .soap_call(
                &self.http,
                endpoint,
                "GetVolume",
                &[("InstanceID", "0"), ("Channel", "Master")],
                false,
            )
            .await?;
        let raw = fields
            .get("CurrentVolume")
            .and_then(|value| value.trim().parse::<f64>().ok())
            .ok_or_else(|| {
                CastError::new(CastFailure::Protocol, "GetVolume missing CurrentVolume")
            })?;
        Ok((raw / 100.0).clamp(0.0, 1.0))
    }

    pub async fn set_volume(
        &self,
        endpoint: &DlnaServiceEndpoint,
        volume: f32,
    ) -> Result<(), CastError> {
        let desired = (volume.clamp(0.0, 1.0) * 100.0).round() as u32;
        let desired = desired.min(100).to_string();
        self.soap_call(
            &self.http,
            endpoint,
            "SetVolume",
            &[
                ("InstanceID", "0"),
                ("Channel", "Master"),
                ("DesiredVolume", &desired),
            ],
            false,
        )
        .await
        .map(drop)
    }

    pub async fn get_mute(&self, endpoint: &DlnaServiceEndpoint) -> Result<bool, CastError> {
        let fields = self
            .soap_call(
                &self.http,
                endpoint,
                "GetMute",
                &[("InstanceID", "0"), ("Channel", "Master")],
                false,
            )
            .await?;
        let raw = fields
            .get("CurrentMute")
            .map(String::as_str)
            .ok_or_else(|| CastError::new(CastFailure::Protocol, "GetMute missing CurrentMute"))?;
        match raw.trim().to_ascii_lowercase().as_str() {
            "1" | "true" | "yes" => Ok(true),
            "0" | "false" | "no" => Ok(false),
            _ => Err(CastError::new(
                CastFailure::Protocol,
                "GetMute returned invalid boolean",
            )),
        }
    }

    pub async fn set_mute(
        &self,
        endpoint: &DlnaServiceEndpoint,
        muted: bool,
    ) -> Result<(), CastError> {
        let desired = if muted { "1" } else { "0" };
        self.soap_call(
            &self.http,
            endpoint,
            "SetMute",
            &[
                ("InstanceID", "0"),
                ("Channel", "Master"),
                ("DesiredMute", desired),
            ],
            false,
        )
        .await
        .map(drop)
    }

    pub async fn get_protocol_info(
        &self,
        endpoint: &DlnaServiceEndpoint,
    ) -> Result<Vec<String>, CastError> {
        let fields = self
            .soap_call(&self.probe_http, endpoint, "GetProtocolInfo", &[], false)
            .await?;
        let sink = fields.get("Sink").map(String::as_str).unwrap_or_default();
        Ok(parse_sink_protocols(sink))
    }

    /// Fetch a UPnP device description XML document using the LocalService
    /// outbound HTTP policy (no redirects, bounded timeout and size cap).
    pub async fn fetch_description_xml(
        &self,
        location: &str,
        timeout: Duration,
        max_bytes: usize,
    ) -> anyhow::Result<String> {
        let client = outbound_client_builder(OutboundHttpProfile::LocalService)
            .timeout(timeout)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|e| anyhow::anyhow!("Could not build the HTTP client: {e}"))?;
        let wire_url = self.resolve_wire_url(location);
        let response = client
            .get(&wire_url)
            .send()
            .await
            .map_err(|_| anyhow::anyhow!("The description did not answer"))?
            .error_for_status()
            .map_err(|_| anyhow::anyhow!("The description answered with an error"))?;
        let body = response_bytes_limited(response, max_bytes)
            .await
            .map_err(|err| {
                if err.to_string().contains("HTTP_RESPONSE_TOO_LARGE") {
                    anyhow::anyhow!("The description is larger than 256 KB")
                } else {
                    anyhow::anyhow!("The description stopped part way")
                }
            })?;
        Ok(String::from_utf8_lossy(&body).into_owned())
    }

    /// Poll a DLNA renderer's current playback state, position, duration, and
    /// optional volume/mute, normalizing into Librarian's [`CastRemoteStatus`].
    pub async fn status(
        &self,
        endpoints: &DlnaEndpoints,
        expected_stream_path: Option<&str>,
        start_offset: f64,
        fallback_duration: Option<f64>,
        fallback_volume: f64,
        fallback_muted: bool,
    ) -> Result<CastRemoteStatus, CastError> {
        let av = endpoints.av_transport.as_ref().ok_or_else(|| {
            CastError::new(
                CastFailure::Rejected,
                "DLNA renderer does not advertise AVTransport",
            )
        })?;
        let transport = self.get_transport_info(av).await?;
        let position = self.get_position_info(av).await?;

        // Detect another controller loading a different URI onto the renderer.
        if let (Some(expected_path), Some(track_uri)) =
            (expected_stream_path, position.track_uri.as_deref())
        {
            if let Ok(parsed) = Url::parse(track_uri) {
                if parsed.path() != expected_path {
                    return Err(CastError::new(
                        CastFailure::SessionEnded,
                        "DLNA renderer switched to a different TrackURI",
                    ));
                }
            }
        }

        let player_state = match transport.transport_state.as_str() {
            "PLAYING" => "PLAYING",
            "PAUSED_PLAYBACK" | "PAUSED_RECORDING" => "PAUSED",
            "TRANSITIONING" => "BUFFERING",
            "STOPPED" | "NO_MEDIA_PRESENT" => "IDLE",
            other => {
                return Err(CastError::new(
                    CastFailure::Protocol,
                    format!("unexpected DLNA transport state: {other}"),
                ));
            }
        };

        let duration = position
            .duration
            .filter(|value| value.is_finite() && *value > 0.0)
            .or_else(|| fallback_duration.filter(|value| value.is_finite() && *value > 0.0));
        let raw_rel = position.rel_time.unwrap_or(0.0);
        let current_position = if start_offset > 0.0 && player_state != "IDLE" {
            let shifted = start_offset + raw_rel;
            duration.map_or(shifted, |dur| shifted.min(dur))
        } else if start_offset > 0.0 && raw_rel > 0.0 {
            let shifted = start_offset + raw_rel;
            duration.map_or(shifted, |dur| shifted.min(dur))
        } else {
            raw_rel
        };

        let finished = player_state == "IDLE"
            && transport.transport_status == "OK"
            && duration.is_some_and(|dur| dur > 0.0 && current_position >= (dur - 2.0).max(0.0));

        let (volume, is_muted) = if let Some(rc) = endpoints.rendering_control.as_ref() {
            let volume = self.get_volume(rc).await.unwrap_or(fallback_volume);
            let is_muted = self.get_mute(rc).await.unwrap_or(fallback_muted);
            (volume, is_muted)
        } else {
            (fallback_volume, fallback_muted)
        };

        Ok(CastRemoteStatus {
            player_state: player_state.to_string(),
            finished,
            current_position,
            duration,
            volume,
            is_muted,
        })
    }
}

fn classify_reqwest_error(action: &str, error: &reqwest::Error) -> CastError {
    let failure = if error.is_timeout() {
        CastFailure::Timeout
    } else if error.is_connect() {
        CastFailure::Unreachable
    } else if error.is_redirect() {
        CastFailure::Rejected
    } else {
        CastFailure::ConnectionLost
    };
    CastError::new(failure, format!("DLNA {action} HTTP error: {error}"))
}

fn classify_soap_fault(action: &str, fault: &SoapFault, is_load_phase: bool) -> CastError {
    let failure = match fault.upnp_error_code {
        Some(718) => CastFailure::SessionEnded,
        Some(704 | 714 | 716) => CastFailure::LoadFailed,
        Some(701 | 705 | 710 | 711 | 401 | 402) => CastFailure::Rejected,
        Some(501) if is_load_phase => CastFailure::LoadFailed,
        Some(501) => CastFailure::Rejected,
        _ if is_load_phase => CastFailure::LoadFailed,
        _ => CastFailure::Rejected,
    };
    let detail = format!(
        "DLNA {action} SOAP fault code={:?} upnp={:?} desc={:?}",
        fault.fault_code, fault.upnp_error_code, fault.upnp_error_description
    );
    CastError::new(failure, detail)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::cast::describe::parse_upnp_description;
    use axum::body::Bytes;
    use axum::http::{HeaderMap, StatusCode};
    use axum::routing::post;
    use axum::{Router, response::IntoResponse};
    use tokio::net::TcpListener;

    #[test]
    fn resolves_url_base_and_relative_service_endpoints_within_renderer_scope() {
        let xml = r#"<?xml version="1.0"?>
<d:root xmlns:d="urn:schemas-upnp-org:device-1-0">
  <d:URLBase>http://192.168.1.50:9197/upnp/</d:URLBase>
  <d:device>
    <d:friendlyName>Living Room TV</d:friendlyName>
    <d:serviceList>
      <d:service>
        <d:serviceType>urn:schemas-upnp-org:service:AVTransport:2</d:serviceType>
        <d:controlURL>control/AVTransport</d:controlURL>
        <d:SCPDURL>/scpd/AVTransport.xml</d:SCPDURL>
      </d:service>
      <d:service>
        <d:serviceType>urn:schemas-upnp-org:service:RenderingControl:1</d:serviceType>
        <d:controlURL>/control/RenderingControl</d:controlURL>
      </d:service>
      <d:service>
        <d:serviceType>urn:schemas-upnp-org:service:ConnectionManager:1</d:serviceType>
        <d:controlURL>http://192.168.1.50:9198/cm/control</d:controlURL>
      </d:service>
    </d:serviceList>
  </d:device>
</d:root>"#;
        let desc = parse_upnp_description(xml).unwrap();
        let ip: IpAddr = "192.168.1.50".parse().unwrap();
        let resolved = resolve_dlna_endpoints(ip, "http://192.168.1.50:9197/dmr/device.xml", &desc);
        assert!(resolved.scope_error.is_none(), "{resolved:?}");
        assert!(resolved.supports_playback());
        assert!(resolved.supports_volume());
        assert_eq!(
            resolved.url_base.as_deref(),
            Some("http://192.168.1.50:9197/upnp/")
        );
        let av = resolved.av_transport.as_ref().unwrap();
        assert_eq!(
            av.service_type,
            "urn:schemas-upnp-org:service:AVTransport:2"
        );
        assert_eq!(
            av.control_url,
            "http://192.168.1.50:9197/upnp/control/AVTransport"
        );
        assert_eq!(
            av.scpd_url.as_deref(),
            Some("http://192.168.1.50:9197/scpd/AVTransport.xml")
        );
        assert_eq!(
            resolved.rendering_control.as_ref().unwrap().control_url,
            "http://192.168.1.50:9197/control/RenderingControl"
        );
        assert_eq!(
            resolved.connection_manager.as_ref().unwrap().control_url,
            "http://192.168.1.50:9198/cm/control"
        );
    }

    #[test]
    fn rejects_out_of_scope_url_base_and_control_urls() {
        let ip: IpAddr = "192.168.1.50".parse().unwrap();
        for bad_base in [
            "http://127.0.0.1:9197/",
            "http://192.168.1.99:9197/",
            "http://evil.example:9197/",
            "https://192.168.1.50:9197/",
            "http://user:pass@192.168.1.50:9197/",
        ] {
            let xml = format!(
                r#"<root><URLBase>{bad_base}</URLBase><device><serviceList>
                <service><serviceType>urn:schemas-upnp-org:service:AVTransport:1</serviceType>
                <controlURL>/ctrl</controlURL></service></serviceList></device></root>"#
            );
            let desc = parse_upnp_description(&xml).unwrap();
            let resolved = resolve_dlna_endpoints(ip, "http://192.168.1.50:9197/desc.xml", &desc);
            assert!(!resolved.supports_playback(), "{bad_base} must be rejected");
            assert!(resolved.scope_error.is_some(), "{bad_base}");
            assert!(resolved.av_transport.is_none());
        }

        // Valid base, but AVTransport controlURL tries to escape to loopback or another LAN IP.
        let xml = r#"<root><device><serviceList>
            <service>
              <serviceType>urn:schemas-upnp-org:service:AVTransport:1</serviceType>
              <controlURL>http://127.0.0.1:8080/admin</controlURL>
            </service>
        </serviceList></device></root>"#;
        let desc = parse_upnp_description(xml).unwrap();
        let resolved = resolve_dlna_endpoints(ip, "http://192.168.1.50:9197/desc.xml", &desc);
        assert!(!resolved.supports_playback());
        assert!(
            resolved
                .scope_error
                .as_deref()
                .unwrap()
                .contains("AVTransport")
        );
        assert!(resolved.av_transport.is_none());
    }

    #[test]
    fn missing_rendering_control_still_allows_playback_without_volume() {
        let xml = r#"<root><device><serviceList>
            <service>
              <serviceType>urn:schemas-upnp-org:service:AVTransport:1</serviceType>
              <controlURL>/avt</controlURL>
            </service>
        </serviceList></device></root>"#;
        let desc = parse_upnp_description(xml).unwrap();
        let ip: IpAddr = "10.0.1.40".parse().unwrap();
        let resolved = resolve_dlna_endpoints(ip, "http://10.0.1.40:1400/xml/device.xml", &desc);
        assert!(resolved.supports_playback());
        assert!(!resolved.supports_volume());
        assert_eq!(
            resolved.av_transport.as_ref().unwrap().control_url,
            "http://10.0.1.40:1400/avt"
        );
    }

    #[test]
    fn didl_lite_escapes_xml_and_sets_dlna_protocol_info() {
        let item = DlnaMediaItem {
            item_id: "file&1".into(),
            stream_url: "http://10.0.1.10:3001/api/media/f1/stream?castGrant=v2.a&castMode=direct"
                .into(),
            content_type: "video/mp4".into(),
            protocol_info: dlna_protocol_info("video/mp4", false, true, false),
            duration_seconds: Some(3661.5),
            size_bytes: Some(123_456),
            resolution: Some((1920, 1080)),
            metadata: Some(CastMetadata::Movie {
                title: "Tom & Jerry <HD>".into(),
                subtitle: None,
                release_date: Some("2024".into()),
                images: vec![
                    "http://10.0.1.10:3001/api/media/f1/cast/artwork?castGrant=v2.a".into(),
                ],
            }),
            fallback_title: "fallback".into(),
        };
        let didl = build_didl_lite(&item);
        assert!(didl.contains(r#"id="file&amp;1""#), "{didl}");
        assert!(
            didl.contains("<dc:title>Tom &amp; Jerry &lt;HD&gt;</dc:title>"),
            "{didl}"
        );
        assert!(
            didl.contains("<upnp:class>object.item.videoItem.movie</upnp:class>"),
            "{didl}"
        );
        assert!(didl.contains(r#"duration="1:01:01.500""#), "{didl}");
        assert!(didl.contains(r#"size="123456""#), "{didl}");
        assert!(didl.contains(r#"resolution="1920x1080""#), "{didl}");
        assert!(
            didl.contains(
                "DLNA.ORG_OP=01;DLNA.ORG_CI=0;DLNA.ORG_FLAGS=01700000000000000000000000000000"
            ),
            "{didl}"
        );
        assert!(
            didl.contains("castGrant=v2.a&amp;castMode=direct"),
            "{didl}"
        );
    }

    #[test]
    fn parses_soap_responses_across_namespace_prefixes_and_faults() {
        let soap_env = r#"<?xml version="1.0"?>
<SOAP-ENV:Envelope xmlns:SOAP-ENV="http://schemas.xmlsoap.org/soap/envelope/">
  <SOAP-ENV:Body>
    <m:GetPositionInfoResponse xmlns:m="urn:schemas-upnp-org:service:AVTransport:1">
      <Track>1</Track>
      <TrackDuration>0:10:05</TrackDuration>
      <RelTime>0:01:30.500</RelTime>
      <TrackURI>http://10.0.1.10:3001/api/media/f1/stream?castGrant=abc</TrackURI>
    </m:GetPositionInfoResponse>
  </SOAP-ENV:Body>
</SOAP-ENV:Envelope>"#;
        let fields = parse_soap_response(soap_env, "GetPositionInfo").unwrap();
        assert_eq!(parse_upnp_time(&fields["TrackDuration"]), Some(605.0));
        assert_eq!(parse_upnp_time(&fields["RelTime"]), Some(90.5));

        let fault_xml = r#"<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/">
  <s:Body>
    <s:Fault>
      <faultcode>s:Client</faultcode>
      <faultstring>UPnPError</faultstring>
      <detail>
        <UPnPError xmlns="urn:schemas-upnp-org:control-1-0">
          <errorCode>714</errorCode>
          <errorDescription>Illegal MIME-type</errorDescription>
        </UPnPError>
      </detail>
    </s:Fault>
  </s:Body>
</s:Envelope>"#;
        let err = parse_soap_response(fault_xml, "SetAVTransportURI").unwrap_err();
        assert_eq!(
            err,
            SoapParseError::Fault(SoapFault {
                fault_code: Some("s:Client".into()),
                fault_string: Some("UPnPError".into()),
                upnp_error_code: Some(714),
                upnp_error_description: Some("Illegal MIME-type".into()),
            })
        );
    }

    #[test]
    fn sink_protocol_matching_handles_wildcards_and_audio_only() {
        let audio = parse_sink_protocols("http-get:*:audio/mpeg:*,http-get:*:audio/flac:*");
        assert!(sink_is_audio_only(&audio));
        assert!(sink_accepts_mime(&audio, "audio/mpeg"));
        assert!(!sink_accepts_mime(&audio, "video/mp4"));

        let tv = parse_sink_protocols(
            "http-get:*:video/mp4:*,http-get:*:video/mp2t:*,http-get:*:audio/*:*",
        );
        assert!(!sink_is_audio_only(&tv));
        assert!(sink_accepts_mime(&tv, "video/mp4"));
        assert!(sink_accepts_mime(&tv, "audio/flac"));
        assert!(!sink_accepts_mime(&tv, "video/x-matroska"));
    }

    #[tokio::test]
    async fn soap_client_executes_commands_and_maps_faults_and_timeouts() {
        let recorded = Arc::new(RwLock::new(Vec::<(String, String)>::new()));
        let recorded_handler = Arc::clone(&recorded);
        let app = Router::new()
            .route(
                "/avt",
                post(move |headers: HeaderMap, body: Bytes| {
                    let recorded = Arc::clone(&recorded_handler);
                    async move {
                        let soap_action = headers
                            .get("soapaction")
                            .and_then(|v| v.to_str().ok())
                            .unwrap_or("")
                            .to_string();
                        let body_text = String::from_utf8_lossy(&body).to_string();
                        recorded.write().push((soap_action.clone(), body_text));
                        if soap_action.contains("#SetAVTransportURI") {
                            (
                                StatusCode::OK,
                                r#"<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/"><s:Body><u:SetAVTransportURIResponse xmlns:u="urn:schemas-upnp-org:service:AVTransport:1"/></s:Body></s:Envelope>"#,
                            )
                                .into_response()
                        } else if soap_action.contains("#Play") {
                            (
                                StatusCode::OK,
                                r#"<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/"><s:Body><u:PlayResponse xmlns:u="urn:schemas-upnp-org:service:AVTransport:1"/></s:Body></s:Envelope>"#,
                            )
                                .into_response()
                        } else if soap_action.contains("#Seek") {
                            (
                                StatusCode::INTERNAL_SERVER_ERROR,
                                r#"<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/"><s:Body><s:Fault><faultcode>s:Client</faultcode><faultstring>UPnPError</faultstring><detail><UPnPError xmlns="urn:schemas-upnp-org:control-1-0"><errorCode>710</errorCode><errorDescription>Seek mode not supported</errorDescription></UPnPError></detail></s:Fault></s:Body></s:Envelope>"#,
                            )
                                .into_response()
                        } else {
                            (StatusCode::NOT_FOUND, "missing").into_response()
                        }
                    }
                }),
            )
            .route(
                "/slow",
                post(|| async {
                    tokio::time::sleep(Duration::from_millis(500)).await;
                    (StatusCode::OK, "")
                }),
            );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let actual = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let client =
            DlnaClient::with_timeouts(Duration::from_millis(150), Duration::from_millis(150))
                .unwrap();
        let logical: SocketAddr = "192.168.1.50:9197".parse().unwrap();
        client.remap_test_endpoint(logical, actual);

        let avt = DlnaServiceEndpoint {
            service_type: "urn:schemas-upnp-org:service:AVTransport:1".into(),
            control_url: "http://192.168.1.50:9197/avt".into(),
            scpd_url: None,
        };
        client
            .set_av_transport_uri(&avt, "http://10.0.1.1:3001/media", "<DIDL-Lite/>")
            .await
            .unwrap();
        client.play(&avt).await.unwrap();
        let seek_err = client.seek(&avt, 42.0).await.unwrap_err();
        assert_eq!(seek_err.failure, CastFailure::Rejected);

        let slow = DlnaServiceEndpoint {
            service_type: "urn:schemas-upnp-org:service:AVTransport:1".into(),
            control_url: "http://192.168.1.50:9197/slow".into(),
            scpd_url: None,
        };
        let timeout_err = client.play(&slow).await.unwrap_err();
        assert_eq!(timeout_err.failure, CastFailure::Timeout);

        let actions: Vec<String> = recorded.read().iter().map(|(a, _)| a.clone()).collect();
        assert_eq!(
            actions,
            vec![
                "\"urn:schemas-upnp-org:service:AVTransport:1#SetAVTransportURI\"",
                "\"urn:schemas-upnp-org:service:AVTransport:1#Play\"",
                "\"urn:schemas-upnp-org:service:AVTransport:1#Seek\"",
            ]
        );
        server.abort();
    }

    #[test]
    fn embedded_media_renderer_services_resolve_when_root_has_none() {
        let xml = r#"<root xmlns="urn:schemas-upnp-org:device-1-0">
          <device>
            <deviceType>urn:schemas-upnp-org:device:Basic:1</deviceType>
            <friendlyName>Combo Box</friendlyName>
            <modelName>Combo-1</modelName>
            <deviceList>
              <device>
                <deviceType>urn:schemas-upnp-org:device:MediaRenderer:1</deviceType>
                <friendlyName>Inner Renderer</friendlyName>
                <serviceList>
                  <service>
                    <serviceType>urn:schemas-upnp-org:service:AVTransport:1</serviceType>
                    <controlURL>/inner/avt</controlURL>
                  </service>
                </serviceList>
              </device>
            </deviceList>
          </device>
        </root>"#;
        let desc = parse_upnp_description(xml).unwrap();
        assert_eq!(desc.friendly_name.as_deref(), Some("Combo Box"));
        assert_eq!(desc.model_name.as_deref(), Some("Combo-1"));
        let ip: IpAddr = "192.168.1.77".parse().unwrap();
        let resolved = resolve_dlna_endpoints(ip, "http://192.168.1.77:49152/desc.xml", &desc);
        assert!(resolved.supports_playback());
        assert_eq!(
            resolved.av_transport.as_ref().unwrap().control_url,
            "http://192.168.1.77:49152/inner/avt"
        );
    }

    #[test]
    fn validate_stored_endpoints_blocks_tampered_cross_host_or_loopback_urls() {
        let ip: IpAddr = "192.168.1.50".parse().unwrap();
        let tampered = DlnaEndpoints {
            av_transport: Some(DlnaServiceEndpoint {
                service_type: "urn:schemas-upnp-org:service:AVTransport:1".into(),
                control_url: "http://127.0.0.1:8080/avt".into(),
                scpd_url: None,
            }),
            ..Default::default()
        };
        assert_eq!(
            validate_stored_endpoints(&tampered, ip)
                .unwrap_err()
                .failure,
            CastFailure::Rejected
        );
    }

    #[tokio::test]
    async fn soap_client_handles_status_takeover_redirects_volume_and_size_caps() {
        use axum::http::header::LOCATION;
        let app = Router::new()
            .route(
                "/avt-takeover",
                post(|headers: HeaderMap| async move {
                    let action = headers
                        .get("soapaction")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("");
                    if action.contains("#GetTransportInfo") {
                        (
                            StatusCode::OK,
                            r#"<soap:Envelope xmlns:soap="http://schemas.xmlsoap.org/soap/envelope/"><soap:Body><GetTransportInfoResponse xmlns="urn:schemas-upnp-org:service:AVTransport:1"><CurrentTransportState>PLAYING</CurrentTransportState><CurrentTransportStatus>OK</CurrentTransportStatus></GetTransportInfoResponse></soap:Body></soap:Envelope>"#,
                        )
                            .into_response()
                    } else {
                        (
                            StatusCode::OK,
                            r#"<soap:Envelope xmlns:soap="http://schemas.xmlsoap.org/soap/envelope/"><soap:Body><GetPositionInfoResponse xmlns="urn:schemas-upnp-org:service:AVTransport:1"><TrackDuration>0:05:00</TrackDuration><RelTime>0:01:00</RelTime><TrackURI>http://10.0.1.99:8000/other-app/clip.mp4</TrackURI></GetPositionInfoResponse></soap:Body></soap:Envelope>"#,
                        )
                            .into_response()
                    }
                }),
            )
            .route(
                "/redirect",
                post(|| async { (StatusCode::FOUND, [(LOCATION, "http://127.0.0.1/")]) }),
            )
            .route(
                "/oversized",
                post(|| async { (StatusCode::OK, "x".repeat(DLNA_SOAP_RESPONSE_MAX_BYTES + 1024)) }),
            )
            .route(
                "/rc",
                post(|headers: HeaderMap| async move {
                    let action = headers
                        .get("soapaction")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("");
                    if action.contains("#GetVolume") {
                        (
                            StatusCode::OK,
                            r#"<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/"><s:Body><u:GetVolumeResponse xmlns:u="urn:schemas-upnp-org:service:RenderingControl:1"><CurrentVolume>75</CurrentVolume></u:GetVolumeResponse></s:Body></s:Envelope>"#,
                        )
                            .into_response()
                    } else if action.contains("#GetMute") {
                        (
                            StatusCode::OK,
                            r#"<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/"><s:Body><u:GetMuteResponse xmlns:u="urn:schemas-upnp-org:service:RenderingControl:1"><CurrentMute>1</CurrentMute></u:GetMuteResponse></s:Body></s:Envelope>"#,
                        )
                            .into_response()
                    } else {
                        (
                            StatusCode::OK,
                            r#"<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/"><s:Body><u:SetVolumeResponse xmlns:u="urn:schemas-upnp-org:service:RenderingControl:1"/></s:Body></s:Envelope>"#,
                        )
                            .into_response()
                    }
                }),
            );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let actual = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let client = DlnaClient::new().unwrap();
        client.remap_test_endpoint("192.168.1.50:9197".parse().unwrap(), actual);

        // Takeover detection when TrackURI changes to another path.
        let endpoints = DlnaEndpoints {
            av_transport: Some(DlnaServiceEndpoint {
                service_type: "urn:schemas-upnp-org:service:AVTransport:1".into(),
                control_url: "http://192.168.1.50:9197/avt-takeover".into(),
                scpd_url: None,
            }),
            ..Default::default()
        };
        let err = client
            .status(
                &endpoints,
                Some("/api/media/f1/stream"),
                0.0,
                None,
                0.5,
                false,
            )
            .await
            .unwrap_err();
        assert_eq!(err.failure, CastFailure::SessionEnded);

        // Redirects are refused by LocalService policy.
        let redir = DlnaServiceEndpoint {
            service_type: "urn:schemas-upnp-org:service:AVTransport:1".into(),
            control_url: "http://192.168.1.50:9197/redirect".into(),
            scpd_url: None,
        };
        assert_eq!(
            client.play(&redir).await.unwrap_err().failure,
            CastFailure::Rejected
        );

        // Oversized SOAP bodies fail closed.
        let huge = DlnaServiceEndpoint {
            service_type: "urn:schemas-upnp-org:service:AVTransport:1".into(),
            control_url: "http://192.168.1.50:9197/oversized".into(),
            scpd_url: None,
        };
        assert_eq!(
            client.play(&huge).await.unwrap_err().failure,
            CastFailure::Protocol
        );

        // RenderingControl GetVolume/GetMute normalization.
        let rc = DlnaServiceEndpoint {
            service_type: "urn:schemas-upnp-org:service:RenderingControl:1".into(),
            control_url: "http://192.168.1.50:9197/rc".into(),
            scpd_url: None,
        };
        assert!((client.get_volume(&rc).await.unwrap() - 0.75).abs() < 1e-6);
        assert!(client.get_mute(&rc).await.unwrap());
        client.set_volume(&rc, 0.42).await.unwrap();

        server.abort();
    }
}
