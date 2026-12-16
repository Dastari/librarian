//! What went wrong talking to a Cast receiver, in words a person can act on.
//!
//! A [`CastError`] carries a [`CastFailure`] kind, whose message is the only text
//! shown to people, and a redacted detail for logs. Receiver replies and SDK
//! errors can quote media URLs (with their grants) and LAN addresses, so the
//! detail never leaves the server unredacted and is never shown.

use std::fmt;
use std::time::Duration;

/// The kind of failure, which decides the message, whether the connection is
/// dropped, and whether the session is over.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CastFailure {
    /// No connection could be opened to the receiver.
    Unreachable,
    /// Recent connection attempts failed; the next one waits for its backoff.
    RetryLater,
    /// An open connection broke mid-request.
    ConnectionLost,
    /// The receiver did not answer before the deadline.
    Timeout,
    /// The receiver would not start its media player.
    LaunchFailed,
    /// The receiver accepted LOAD but could not fetch or decode the media.
    LoadFailed,
    /// The receiver refused the request as invalid for its current state.
    Rejected,
    /// The receiver no longer has the media session (stopped, replaced or taken over).
    SessionEnded,
    /// Too many receivers are in use at once.
    Busy,
    /// An unexpected or malformed reply.
    Protocol,
}

impl CastFailure {
    /// A message safe to show anyone: no addresses, URLs or grants.
    pub fn message(self) -> &'static str {
        match self {
            Self::Unreachable => {
                "The receiver did not answer. Check that it is switched on and on the same network as Librarian, then try again."
            }
            Self::RetryLater => {
                "The receiver is not answering. Librarian is retrying the connection; try again in a few seconds."
            }
            Self::ConnectionLost => {
                "The connection to the receiver dropped. Try again; Librarian reconnects automatically."
            }
            Self::Timeout => "The receiver took too long to respond. Try again.",
            Self::LaunchFailed => {
                "The receiver could not open its media player. Stop any other app casting to it and try again."
            }
            Self::LoadFailed => {
                "The receiver could not play this media. It may not reach Librarian's media address (set LIBRARIAN_ADVERTISED_MEDIA_URL), or it cannot decode this file; enable Cast transcoding or choose a lower quality."
            }
            Self::Rejected => "The receiver refused the request in its current state.",
            Self::SessionEnded => "Playback on the receiver has ended or another app took it over.",
            Self::Busy => "Too many receivers are in use. Stop playback on one and try again.",
            Self::Protocol => "The receiver sent a reply Librarian could not understand.",
        }
    }

    /// A short stable code for logs and tests.
    pub fn code(self) -> &'static str {
        match self {
            Self::Unreachable => "UNREACHABLE",
            Self::RetryLater => "RETRY_LATER",
            Self::ConnectionLost => "CONNECTION_LOST",
            Self::Timeout => "TIMEOUT",
            Self::LaunchFailed => "LAUNCH_FAILED",
            Self::LoadFailed => "LOAD_FAILED",
            Self::Rejected => "REJECTED",
            Self::SessionEnded => "SESSION_ENDED",
            Self::Busy => "BUSY",
            Self::Protocol => "PROTOCOL",
        }
    }

    /// The connection can no longer be trusted and is closed.
    pub fn drops_connection(self) -> bool {
        matches!(
            self,
            Self::ConnectionLost | Self::Timeout | Self::Protocol | Self::Unreachable
        )
    }
}

#[derive(Clone, Debug)]
pub struct CastError {
    pub failure: CastFailure,
    /// Redacted; for logs only.
    detail: String,
    pub retry_after: Option<Duration>,
}

impl CastError {
    pub fn new(failure: CastFailure, detail: impl AsRef<str>) -> Self {
        Self {
            failure,
            detail: redact(detail.as_ref()),
            retry_after: None,
        }
    }

    pub fn retry_later(after: Duration) -> Self {
        Self {
            failure: CastFailure::RetryLater,
            detail: format!("connection backoff, {} ms left", after.as_millis()),
            retry_after: Some(after),
        }
    }

    pub fn detail(&self) -> &str {
        &self.detail
    }

    /// Classify an SDK error raised while connecting.
    pub fn connect(error: &rust_cast::errors::Error) -> Self {
        Self::new(CastFailure::Unreachable, error.to_string())
    }

    /// Classify an SDK error raised by a request on an open connection.
    pub fn request(error: &rust_cast::errors::Error) -> Self {
        use rust_cast::errors::Error;
        let detail = error.to_string();
        let failure = match error {
            Error::Io(io) if is_timeout(io) => CastFailure::Timeout,
            Error::Io(_) | Error::Tls(_) => CastFailure::ConnectionLost,
            Error::Timeout(_) => CastFailure::Timeout,
            Error::Internal(message) => classify_internal(message),
            Error::Parsing(_) | Error::Serialization(_) | Error::Protobuf(_) => {
                CastFailure::Protocol
            }
            Error::Namespace(_) | Error::Dns(_) => CastFailure::Protocol,
        };
        Self::new(failure, detail)
    }

    /// An SDK error while launching the media player or loading media.
    pub fn launch(error: &rust_cast::errors::Error) -> Self {
        let mut classified = Self::request(error);
        if classified.failure == CastFailure::Protocol
            || classified.failure == CastFailure::Rejected
        {
            classified.failure = CastFailure::LaunchFailed;
        }
        classified
    }
}

fn is_timeout(error: &std::io::Error) -> bool {
    matches!(
        error.kind(),
        std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
    )
}

/// The SDK reports receiver refusals as internal errors with fixed wording.
fn classify_internal(message: &str) -> CastFailure {
    let lower = message.to_ascii_lowercase();
    if lower.contains("no longer available") || lower.contains("invalid_media_session_id") {
        CastFailure::SessionEnded
    } else if lower.contains("failed to load media") || lower.contains("load cancelled") {
        CastFailure::LoadFailed
    } else if lower.contains("invalid player state")
        || lower.contains("invalid media request")
        || lower.contains("invalid request")
    {
        CastFailure::Rejected
    } else if lower.contains("launch") {
        CastFailure::LaunchFailed
    } else {
        CastFailure::Protocol
    }
}

impl fmt::Display for CastError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.failure.message())
    }
}

impl std::error::Error for CastError {}

/// The Cast failure inside an `anyhow` error, if any.
pub fn cast_failure(error: &anyhow::Error) -> Option<&CastError> {
    error
        .chain()
        .find_map(|cause| cause.downcast_ref::<CastError>())
}

/// Remove what must never reach a log line or a person: URL queries (Cast
/// grants), whole URLs, and IP addresses.
pub fn redact(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut token_start = None;
    for (idx, ch) in text.char_indices() {
        if ch.is_whitespace() {
            if let Some(start) = token_start.take() {
                out.push_str(&redact_token(&text[start..idx]));
            }
            out.push(ch);
        } else if token_start.is_none() {
            token_start = Some(idx);
        }
    }
    if let Some(start) = token_start {
        out.push_str(&redact_token(&text[start..]));
    }
    out
}

fn redact_token(token: &str) -> String {
    if let Some((key, value)) = token.split_once('=')
        && !key.is_empty()
        && !key.contains("://")
        && !key.contains("castGrant")
        && !key.contains('?')
    {
        let redacted_value = redact_atom(value);
        if redacted_value != value {
            return format!("{key}={redacted_value}");
        }
    }
    redact_atom(token)
}

fn redact_atom(token: &str) -> String {
    let trimmed = token.trim_matches(|c: char| "()[]{}<>\"',;".contains(c));
    if trimmed.contains("://") || trimmed.contains("castGrant") || trimmed.contains('?') {
        return token.replace(trimmed, "[url]");
    }
    // Trim trailing sentence punctuation (e.g. "192.168.1.20.") when checking IP literals.
    let ip_trimmed = trimmed.trim_end_matches('.');
    // Addresses, with or without a port: a.b.c.d, a.b.c.d:p, IPv6 and [IPv6]:p.
    let bare = ip_trimmed.trim_start_matches('[');
    let host = match bare.rsplit_once("]:") {
        Some((host, _)) => host,
        None => bare.trim_end_matches(']'),
    };
    let looks_ipv4 = {
        let candidate = host.split(':').next().unwrap_or(host);
        candidate.parse::<std::net::Ipv4Addr>().is_ok()
    };
    let looks_ipv6 = host.contains(':') && host.parse::<std::net::Ipv6Addr>().is_ok();
    if !ip_trimmed.is_empty() && (looks_ipv4 || looks_ipv6) {
        return token.replace(ip_trimmed, "[address]");
    }
    token.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redaction_removes_addresses_urls_and_grants() {
        let text = "connect to 192.168.1.20:8009 failed; LOAD http://10.0.0.2:3001/api/media/x/stream?castGrant=v2.abc.def refused by [fd00::5]:8009 and fd00::6 (os error 111)";
        let redacted = redact(text);
        for secret in [
            "192.168",
            "10.0.0.2",
            "castGrant",
            "v2.abc",
            "fd00",
            "/api/media",
        ] {
            assert!(!redacted.contains(secret), "{secret} leaked: {redacted}");
        }
        assert!(redacted.contains("os error 111"));

        // Structured key=value, trailing periods, and newline/tab boundaries are redacted too.
        let structured = concat!(
            "peer=192.168.1.20:8009\turl=\"http://10.0.0.2/s?castGrant=v2.secret\"\n",
            "from 192.168.1.30."
        );
        let redacted = redact(structured);
        for secret in ["192.168", "10.0.0.2", "castGrant", "v2.secret"] {
            assert!(!redacted.contains(secret), "{secret} leaked: {redacted}");
        }
        assert!(redacted.contains("peer=[address]"), "{redacted}");
        assert!(redacted.contains("url=\"[url]\""), "{redacted}");
        assert!(redacted.contains("from [address]."), "{redacted}");
    }

    #[test]
    fn sdk_errors_map_to_actionable_kinds() {
        use rust_cast::errors::Error;
        let io = |kind| Error::Io(std::io::Error::new(kind, "x"));
        assert_eq!(
            CastError::request(&io(std::io::ErrorKind::ConnectionReset)).failure,
            CastFailure::ConnectionLost
        );
        assert_eq!(
            CastError::request(&io(std::io::ErrorKind::TimedOut)).failure,
            CastFailure::Timeout
        );
        assert_eq!(
            CastError::request(&Error::Internal("Failed to load media.".into())).failure,
            CastFailure::LoadFailed
        );
        assert_eq!(
            CastError::request(&Error::Internal(
                "Load failed because of invalid media request (reason: X).".into()
            ))
            .failure,
            CastFailure::Rejected
        );
        assert_eq!(
            CastError::request(&Error::Internal(
                "Invalid request (INVALID_MEDIA_SESSION_ID).".into()
            ))
            .failure,
            CastFailure::SessionEnded
        );
        assert_eq!(
            CastError::launch(&Error::Parsing("bad".into())).failure,
            CastFailure::LaunchFailed
        );
        assert_eq!(
            CastError::connect(&io(std::io::ErrorKind::ConnectionRefused)).failure,
            CastFailure::Unreachable
        );
    }

    #[test]
    fn displayed_text_is_the_safe_message_only() {
        let error = CastError::new(CastFailure::LoadFailed, "http://192.168.1.2/x?castGrant=s");
        let shown = error.to_string();
        assert_eq!(shown, CastFailure::LoadFailed.message());
        assert!(!error.detail().contains("castGrant"));
        let wrapped = anyhow::Error::new(error).context("while loading");
        assert_eq!(
            cast_failure(&wrapped).map(|error| error.failure),
            Some(CastFailure::LoadFailed)
        );
    }
}
