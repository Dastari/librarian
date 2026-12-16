# Librarian rust_cast patch

- Upstream: `rust_cast` 0.21.0 (`https://github.com/azasypkin/rust-cast`)
- License: MIT (see `LICENSE`)
- Local reason: upstream constructors use unbounded `TcpStream::connect` and do not expose the socket.
- Local change: `connect_without_host_verification_with_timeouts` creates the socket with an OS-level
  connect deadline and applies read/write deadlines before constructing the existing TLS/channel stack.
- Review rule: compare this directory with each upstream release at least quarterly. Remove the local
  fork as soon as upstream exposes an equivalent configured-socket or timeout API.
- Qualification: run the unreachable, accepts-but-never-responds, and disconnect-during-command Cast
  cases before updating the pinned version.

## Cast sessions (#84, #85)

- `MediaChannel::load_with_tracks` sends side-loaded `tracks` (WebVTT text tracks) and `activeTrackIds`
  in LOAD; `MediaChannel::edit_tracks_info` sends `EDIT_TRACKS_INFO` to switch them.
- `Metadata::TvShow` encodes `episode_title` as `"title"` (and decodes `"title"` with `"subtitle"`
  fallback) per the Google Cast `TvShowMediaMetadata` specification.
- A PLAY/PAUSE/STOP/SEEK/EDIT_TRACKS_INFO reply that answers the request but no longer lists the media
  session returns `Internal("Media session is no longer available.")` instead of waiting for the I/O
  deadline.
- `MessageManager::take_buffered` / `CastDevice::take_buffered` drain messages buffered while waiting for
  replies, so Librarian's long-lived pooled connections answer heartbeats and do not accumulate status
  broadcasts.
- `message_manager::encode_frame` / `decode_frames` expose the wire framing for protocol fixtures.
- Librarian builds the crate with its existing `thread_safe` feature so a pooled connection can move
  between blocking worker threads.
