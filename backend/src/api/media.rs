//! Media streaming API endpoints
//!
//! Provides HTTP endpoints for browser playback with Range header support.

use std::io::SeekFrom;
use std::net::SocketAddr;
use std::path::Path;
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::extract::Request;
use axum::extract::{ConnectInfo, Path as AxumPath, Query, State};
use axum::http::header::{
    ACCEPT_RANGES, ACCESS_CONTROL_ALLOW_CREDENTIALS, ACCESS_CONTROL_ALLOW_HEADERS,
    ACCESS_CONTROL_ALLOW_METHODS, ACCESS_CONTROL_ALLOW_ORIGIN, ACCESS_CONTROL_EXPOSE_HEADERS,
    ACCESS_CONTROL_MAX_AGE, CACHE_CONTROL, CONTENT_LENGTH, CONTENT_RANGE, CONTENT_TYPE, RANGE,
    RETRY_AFTER,
};
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use graphql_orm::graphql::filters::{IntFilter, StringFilter};
use serde::Deserialize;
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio_util::io::ReaderStream;
use tracing::{debug, error, warn};

use crate::AppState;
use crate::api::auth_guard::require_authenticated_user;
use crate::graphql::AuthUser;
use crate::graphql::entities::{
    AudioStream, AudioStreamWhereInput, CastSession, Library, MediaFile, Subtitle, VideoStream,
    VideoStreamWhereInput,
};
use crate::services::cast::dlna::dlna_content_features;
use crate::services::library_storage::{
    OpenedRead, StorageErrorKind, is_smb_uri, library_storage, tool_input_path,
};
use crate::services::transcode::ffmpeg::{self, MAX_SUBTITLE_BYTES, SubtitleError};
use crate::services::transcode::service::{ProgressiveStreamError, busy_reason, is_unavailable};
use crate::services::transcode::session::{self, RunState, sanitize_segment_name};
use crate::services::transcode::{TranscodeBusy, TranscodeKind, TranscodeService};

/// Create media routes
pub fn router() -> Router<AppState> {
    Router::new()
        .route("/media/{file_id}/stream", get(stream_media))
        .route("/media/{file_id}/dlna/stream", get(dlna_progressive_stream))
        .route("/media/{file_id}/info", get(media_info))
        .route("/media/{file_id}/subtitles/{subtitle}", get(subtitle_vtt))
        .route("/media/{file_id}/cast/artwork", get(cast_artwork))
        .route("/media/{file_id}/hls/playlist.m3u8", get(hls_playlist))
        .route("/media/{file_id}/hls/{segment}", get(hls_segment))
        .route(
            "/media/{file_id}/storyboard/{key}/{sheet}",
            get(storyboard_sheet),
        )
}

/// Query params for stream endpoint
#[derive(Debug, Default, Deserialize)]
pub struct StreamParams {
    /// Short-lived receiver/session/media-bound grant used only by Cast
    /// devices. This is not a user access token and is never persisted.
    #[serde(rename = "castGrant")]
    pub cast_grant: Option<String>,
    /// Cast-owned HLS or progressive DLNA mode selected by the capability decision.
    #[serde(rename = "castMode")]
    pub cast_mode: Option<String>,
    /// Optional start offset in seconds for progressive DLNA streams.
    #[serde(rename = "startSeconds")]
    pub start_seconds: Option<f64>,
    /// Absolute ffprobe stream index, not an ordinal in the audio list.
    #[serde(rename = "audioStream")]
    pub audio_stream: Option<i32>,
    /// A picture subtitle (`Subtitle` id) to burn into a transcoded variant (Q120).
    #[serde(rename = "burnSubtitle")]
    pub burn_subtitle: Option<String>,
}

#[derive(Debug, Clone)]
struct MediaFileRecord {
    id: String,
    library_id: Option<String>,
    path: String,
    size: i64,
    container: Option<String>,
    video_codec: Option<String>,
    audio_codec: Option<String>,
    resolution: Option<String>,
    width: Option<i32>,
    height: Option<i32>,
    duration: Option<i32>,
    is_hdr: bool,
    hdr_type: Option<String>,
    storyboard: Option<crate::graphql::entities::VideoStoryboard>,
}

/// Stream a media file with Range, HEAD, and DLNA header support
async fn stream_media(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    method: Method,
    AxumPath(file_id): AxumPath<String>,
    headers: HeaderMap,
    Query(params): Query<StreamParams>,
) -> Result<Response, StatusCode> {
    let media_file = fetch_media_file(&state, &file_id).await?;
    let cast = if let Some(grant) = params.cast_grant.as_deref() {
        authorize_cast_grant(&state, grant, &file_id, peer).await?;
        true
    } else {
        authorize_browser_media(&state, &headers, &media_file).await?;
        false
    };
    let result: Result<Response, StatusCode> = async {
        let dlna_headers = parse_dlna_request_headers(&headers)?;
        if method != Method::HEAD {
            queue_previews_for_playback(&file_id).await;
        }
        let storage = library_storage();

        match storage.exists(&media_file.path).await {
            Ok(true) => {}
            Err(e) if e.kind() == StorageErrorKind::Unavailable => {
                warn!(
                    media_file_id = %file_id,
                    media_file_path = %media_file.path,
                    error = %e,
                    "Media stream storage is unavailable: media_file_id={}, path={}, error={}",
                    file_id,
                    media_file.path,
                    e
                );
                return Err(StatusCode::SERVICE_UNAVAILABLE);
            }
            // A path that cannot be checked is served as missing, as it always was.
            Ok(false) | Err(_) => {
                warn!(
                    media_file_id = %file_id,
                    media_file_path = %media_file.path,
                    "Media stream path does not exist: media_file_id={}, path={}",
                    file_id,
                    media_file.path
                );
                return Err(StatusCode::NOT_FOUND);
            }
        }

        let content_type = served_content_type(&media_file);
        let emit_dlna = cast || dlna_headers.requested_features || dlna_headers.transfer_mode.is_some();
        let transfer_mode = dlna_headers.transfer_mode.unwrap_or("Streaming");
        let content_features = dlna_content_features(&content_type, false, true, false);

        if method == Method::HEAD {
            let meta = storage.stat(&media_file.path).await.map_err(|e| {
                error!(
                    media_file_id = %file_id,
                    media_file_path = %media_file.path,
                    error = %e,
                    "Failed stating media file for HEAD stream: media_file_id={}, path={}, error={}",
                    file_id,
                    media_file.path,
                    e
                );
                StatusCode::INTERNAL_SERVER_ERROR
            })?;
            let file_size = meta.size;
            let range = if let Some(value) = headers.get(RANGE) {
                let parsed = value
                    .to_str()
                    .ok()
                    .and_then(|value| parse_range_header(value, file_size));
                if headers.get_all(RANGE).iter().count() != 1 || parsed.is_none() {
                    return Ok(Response::builder()
                        .status(StatusCode::RANGE_NOT_SATISFIABLE)
                        .header(CONTENT_RANGE, format!("bytes */{file_size}"))
                        .header(ACCEPT_RANGES, "bytes")
                        .header(CONTENT_LENGTH, "0")
                        .body(Body::empty())
                        .expect("valid range rejection"));
                }
                parsed
            } else {
                None
            };
            let mut builder = match range {
                Some((start, end)) => {
                    let length = end - start + 1;
                    Response::builder()
                        .status(StatusCode::PARTIAL_CONTENT)
                        .header(CONTENT_TYPE, &content_type)
                        .header(CONTENT_LENGTH, length.to_string())
                        .header(CONTENT_RANGE, format!("bytes {start}-{end}/{file_size}"))
                }
                None => Response::builder()
                    .status(StatusCode::OK)
                    .header(CONTENT_TYPE, &content_type)
                    .header(CONTENT_LENGTH, file_size.to_string()),
            }
            .header(ACCEPT_RANGES, "bytes")
            .header(CACHE_CONTROL, "private, max-age=3600");
            if emit_dlna {
                builder = apply_dlna_response_headers(builder, transfer_mode, &content_features, None);
            }
            return Ok(builder.body(Body::empty()).expect("valid HEAD response"));
        }

        let OpenedRead {
            reader: mut file,
            meta: metadata,
        } = storage.open_read(&media_file.path).await.map_err(|e| {
            error!(
                media_file_id = %file_id,
                media_file_path = %media_file.path,
                error = %e,
                "Failed opening media file for stream: media_file_id={}, path={}, error={}",
                file_id,
                media_file.path,
                e
            );
            StatusCode::INTERNAL_SERVER_ERROR
        })?;
        let file_size = metadata.size;

        let range = if let Some(value) = headers.get(RANGE) {
            let parsed = value
                .to_str()
                .ok()
                .and_then(|value| parse_range_header(value, file_size));
            if headers.get_all(RANGE).iter().count() != 1 || parsed.is_none() {
                return Ok(Response::builder()
                    .status(StatusCode::RANGE_NOT_SATISFIABLE)
                    .header(CONTENT_RANGE, format!("bytes */{file_size}"))
                    .header(ACCEPT_RANGES, "bytes")
                    .header(CONTENT_LENGTH, "0")
                    .body(Body::empty())
                    .expect("valid range rejection"));
            }
            parsed
        } else {
            None
        };

        match range {
            Some((start, end)) => {
                let length = end - start + 1;
                debug!(
                    media_file_id = %file_id,
                    start = start,
                    end = end,
                    length = length,
                    file_size = file_size,
                    "Serving partial media content: media_file_id={}, bytes={}-{}, total_size={}",
                    file_id,
                    start,
                    end,
                    file_size
                );

                file.seek(SeekFrom::Start(start)).await.map_err(|e| {
                    error!(
                        media_file_id = %file_id,
                        error = %e,
                        "Failed seeking media stream: media_file_id={}, error={}",
                        file_id,
                        e
                    );
                    StatusCode::INTERNAL_SERVER_ERROR
                })?;

                let limited_file = file.take(length);
                let stream = crate::services::http_server::shutdown_aware_stream(
                    ReaderStream::new(limited_file),
                    &state.services,
                );
                let body = Body::from_stream(stream);
                let content_range = format!("bytes {}-{}/{}", start, end, file_size);

                let mut builder = Response::builder()
                    .status(StatusCode::PARTIAL_CONTENT)
                    .header(CONTENT_TYPE, &content_type)
                    .header(CONTENT_LENGTH, length.to_string())
                    .header(CONTENT_RANGE, content_range)
                    .header(ACCEPT_RANGES, "bytes")
                    .header(CACHE_CONTROL, "private, max-age=3600");
                if emit_dlna {
                    builder = apply_dlna_response_headers(builder, transfer_mode, &content_features, None);
                }
                Ok(builder.body(body).expect("valid partial content response"))
            }
            None => {
                debug!(
                    media_file_id = %file_id,
                    file_size = file_size,
                    "Serving full media content: media_file_id={}, total_size={}",
                    file_id,
                    file_size
                );

                let stream = crate::services::http_server::shutdown_aware_stream(
                    ReaderStream::new(file),
                    &state.services,
                );
                let body = Body::from_stream(stream);

                let mut builder = Response::builder()
                    .status(StatusCode::OK)
                    .header(CONTENT_TYPE, &content_type)
                    .header(CONTENT_LENGTH, file_size.to_string())
                    .header(ACCEPT_RANGES, "bytes")
                    .header(CACHE_CONTROL, "private, max-age=3600");
                if emit_dlna {
                    builder = apply_dlna_response_headers(builder, transfer_mode, &content_features, None);
                }
                Ok(builder.body(body).expect("valid full content response"))
            }
        }
    }
    .await;
    if cast { cast_scoped(result) } else { result }
}

/// Progressive DLNA remux/transcode fallback (`/api/media/{id}/dlna/stream`).
/// Strictly requires a valid Cast/DLNA grant whose persisted decision matches
/// `castMode` (`remux` or `transcode`). `HEAD` verifies the grant and returns
/// DLNA headers without consuming a transcode slot.
async fn dlna_progressive_stream(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    method: Method,
    AxumPath(file_id): AxumPath<String>,
    headers: HeaderMap,
    Query(params): Query<StreamParams>,
) -> Result<Response, StatusCode> {
    let media_file = fetch_media_file(&state, &file_id).await?;
    let grant = params
        .cast_grant
        .as_deref()
        .ok_or(StatusCode::UNAUTHORIZED)?;
    let (session, claims) = authorize_cast_claims(&state, grant, &file_id, peer).await?;
    let requested_mode = params
        .cast_mode
        .as_deref()
        .map(str::to_ascii_uppercase)
        .ok_or(StatusCode::BAD_REQUEST)?;
    if !matches!(requested_mode.as_str(), "REMUX" | "TRANSCODE") {
        return Err(StatusCode::BAD_REQUEST);
    }
    if session.playback_decision.as_deref() != Some(requested_mode.as_str()) {
        return Err(StatusCode::UNAUTHORIZED);
    }
    let dlna_headers = parse_dlna_request_headers(&headers)?;
    let transfer_mode = dlna_headers.transfer_mode.unwrap_or("Streaming");
    let kind = if requested_mode == "REMUX" {
        TranscodeKind::Remux
    } else {
        TranscodeKind::Transcode
    };

    let start_seconds = match (dlna_headers.time_seek_start, params.start_seconds) {
        (Some(header_start), _) => Some(header_start),
        (None, Some(query_start)) => {
            if !query_start.is_finite() || query_start < 0.0 {
                return Err(StatusCode::BAD_REQUEST);
            }
            Some(query_start)
        }
        (None, None) => None,
    };
    let known_duration = media_file
        .duration
        .filter(|duration| *duration > 0)
        .map(f64::from);
    if let (Some(start), Some(dur)) = (start_seconds, known_duration)
        && start >= dur
    {
        return Err(StatusCode::RANGE_NOT_SATISFIABLE);
    }

    let storage = library_storage();
    match storage.exists(&media_file.path).await {
        Ok(true) => {}
        Err(e) if e.kind() == StorageErrorKind::Unavailable => {
            return Err(StatusCode::SERVICE_UNAVAILABLE);
        }
        Ok(false) | Err(_) => return Err(StatusCode::NOT_FOUND),
    }

    let transcode = state
        .services
        .get_transcode()
        .await
        .ok_or(StatusCode::SERVICE_UNAVAILABLE)?;

    let audio_only = is_audio_only(&media_file);
    let content_type = if audio_only {
        "audio/mpeg"
    } else {
        "video/mp2t"
    };
    let time_seek = known_duration.is_some();
    let content_features = dlna_content_features(content_type, true, false, time_seek);
    let time_seek_header = known_duration.map(|dur| {
        let start = start_seconds.unwrap_or(0.0);
        format!("npt={start:.3}-{dur:.3}/{dur:.3}")
    });

    if method == Method::HEAD {
        if !transcode.is_ffmpeg_available().await {
            return Err(StatusCode::SERVICE_UNAVAILABLE);
        }
        let builder = apply_dlna_response_headers(
            Response::builder()
                .status(StatusCode::OK)
                .header(CONTENT_TYPE, content_type)
                .header(ACCEPT_RANGES, "none")
                .header(CACHE_CONTROL, "private, no-store"),
            transfer_mode,
            &content_features,
            time_seek_header.as_deref(),
        );
        return Ok(builder
            .body(Body::empty())
            .expect("valid DLNA HEAD response"));
    }

    let input = tool_input_path(&media_file.path).await.map_err(|e| {
        error!(
            media_file_id = %file_id,
            error = %e,
            "Cannot give ffmpeg access to source file for progressive DLNA stream"
        );
        StatusCode::SERVICE_UNAVAILABLE
    })?;

    let stream = match transcode
        .start_progressive_stream(
            &file_id,
            &input,
            kind,
            audio_only,
            start_seconds,
            claims.output_limit.as_ref(),
        )
        .await
    {
        Ok(stream) => stream,
        Err(ProgressiveStreamError::Busy(busy)) => {
            return transcode_busy_response(&file_id, &busy);
        }
        Err(ProgressiveStreamError::Unavailable) => {
            return Err(StatusCode::SERVICE_UNAVAILABLE);
        }
        Err(ProgressiveStreamError::SpawnFailed(error)) => {
            error!(
                media_file_id = %file_id,
                error = %error,
                "Failed to spawn progressive DLNA stream"
            );
            return Err(StatusCode::INTERNAL_SERVER_ERROR);
        }
    };

    let builder = apply_dlna_response_headers(
        Response::builder()
            .status(StatusCode::OK)
            .header(CONTENT_TYPE, content_type)
            .header(ACCEPT_RANGES, "none")
            .header(CACHE_CONTROL, "private, no-store"),
        transfer_mode,
        &content_features,
        time_seek_header.as_deref(),
    );
    Ok(builder
        .body(Body::from_stream(
            crate::services::http_server::shutdown_aware_stream(stream, &state.services),
        ))
        .expect("valid progressive DLNA stream response"))
}

struct DlnaRequestHeaders {
    requested_features: bool,
    transfer_mode: Option<&'static str>,
    time_seek_start: Option<f64>,
}

fn parse_dlna_request_headers(headers: &HeaderMap) -> Result<DlnaRequestHeaders, StatusCode> {
    let requested_features = match headers.get("getcontentfeatures.dlna.org") {
        None => false,
        Some(value) => match value.to_str().map(str::trim) {
            Ok("1") => true,
            _ => return Err(StatusCode::BAD_REQUEST),
        },
    };
    let transfer_mode = match headers.get("transfermode.dlna.org") {
        None => None,
        Some(value) => {
            let text = value.to_str().map_err(|_| StatusCode::BAD_REQUEST)?.trim();
            if text.eq_ignore_ascii_case("Streaming") {
                Some("Streaming")
            } else if text.eq_ignore_ascii_case("Background") {
                Some("Background")
            } else {
                return Err(StatusCode::NOT_ACCEPTABLE);
            }
        }
    };
    let time_seek_start = match headers.get("timeseekrange.dlna.org") {
        None => None,
        Some(value) => {
            let text = value.to_str().map_err(|_| StatusCode::BAD_REQUEST)?.trim();
            let parsed = parse_time_seek_range_header(text).ok_or(StatusCode::BAD_REQUEST)?;
            Some(parsed)
        }
    };
    Ok(DlnaRequestHeaders {
        requested_features,
        transfer_mode,
        time_seek_start,
    })
}

/// Parse `TimeSeekRange.dlna.org: npt=<start>-<end?>` into start seconds.
pub(crate) fn parse_time_seek_range_header(raw: &str) -> Option<f64> {
    let npt = raw
        .trim()
        .strip_prefix("npt=")
        .or_else(|| raw.trim().strip_prefix("NPT="))?;
    let npt = npt.split_whitespace().next()?;
    let (start_str, _end_str) = npt.split_once('-')?;
    let start_str = start_str.trim();
    if start_str.is_empty() {
        return None;
    }
    let seconds = if start_str.contains(':') {
        crate::services::cast::dlna::parse_upnp_time(start_str)?
    } else {
        start_str.parse::<f64>().ok()?
    };
    (seconds.is_finite() && seconds >= 0.0).then_some(seconds)
}

fn apply_dlna_response_headers(
    mut builder: axum::http::response::Builder,
    transfer_mode: &str,
    content_features: &str,
    time_seek_range: Option<&str>,
) -> axum::http::response::Builder {
    builder = builder
        .header(
            HeaderName::from_static("transfermode.dlna.org"),
            HeaderValue::from_str(transfer_mode)
                .unwrap_or_else(|_| HeaderValue::from_static("Streaming")),
        )
        .header(
            HeaderName::from_static("contentfeatures.dlna.org"),
            HeaderValue::from_str(content_features).expect("valid DLNA content features"),
        );
    if let Some(time_seek) = time_seek_range
        && let Ok(val) = HeaderValue::from_str(time_seek)
    {
        builder = builder.header(HeaderName::from_static("timeseekrange.dlna.org"), val);
    }
    builder
}

/// Get media file information
async fn media_info(
    State(state): State<AppState>,
    AxumPath(file_id): AxumPath<String>,
    headers: HeaderMap,
    Query(params): Query<StreamParams>,
) -> Result<impl IntoResponse, StatusCode> {
    let media_file = fetch_media_file(&state, &file_id).await?;
    authorize_browser_media(&state, &headers, &media_file).await?;
    let selected_audio = selected_audio_stream(&state, &media_file.id, params.audio_stream).await?;
    let audio_codec = selected_audio
        .as_ref()
        .map(|stream| stream.codec.as_str())
        .or(media_file.audio_codec.as_deref());
    let exists = library_storage()
        .exists(&media_file.path)
        .await
        .unwrap_or(false);
    let content_type = served_content_type(&media_file);

    let chromecast_compatible = is_chromecast_compatible(
        media_file.container.as_deref(),
        media_file.video_codec.as_deref(),
        audio_codec,
    );

    // Browser-playback decision (distinct from `chromecast_compatible` above:
    // cast devices often have hardware HEVC decoders a browser tab doesn't,
    // so the two must stay independently computed — see
    // `docs/design.md`'s transcode-decision-matrix Q entry).
    let mut transcode_decision = browser_decision(&state, &media_file, audio_codec).await?;
    if params.audio_stream.is_some() && transcode_decision == TranscodeDecision::None {
        transcode_decision = TranscodeDecision::Remux;
    }
    // Burning a subtitle in means encoding every picture.
    let burn = selected_burn(&state, &media_file, params.burn_subtitle.as_deref()).await?;
    if burn.is_some() {
        transcode_decision = TranscodeDecision::Transcode;
    }
    let needs_hls = transcode_decision != TranscodeDecision::None;
    let mut playback_url = if needs_hls {
        format!("/api/media/{}/hls/playlist.m3u8", media_file.id)
    } else {
        format!("/api/media/{}/stream", media_file.id)
    };
    let mut query = Vec::new();
    if let Some(index) = params.audio_stream {
        query.push(format!("audioStream={index}"));
    }
    if burn.is_some()
        && let Some(id) = params.burn_subtitle.as_deref()
    {
        query.push(format!("burnSubtitle={}", urlencoding::encode(id)));
    }
    if !query.is_empty() {
        playback_url.push('?');
        playback_url.push_str(&query.join("&"));
    }

    let info = serde_json::json!({
        "id": media_file.id,
        "path": media_file.path,
        "exists": exists,
        "size_bytes": media_file.size,
        "content_type": content_type,
        "container": media_file.container,
        "video_codec": media_file.video_codec,
        "audio_codec": audio_codec,
        "resolution": media_file.resolution,
        "width": media_file.width,
        "height": media_file.height,
        "duration": media_file.duration,
        "is_hdr": media_file.is_hdr,
        "hdr_type": media_file.hdr_type,
        "chromecast_compatible": chromecast_compatible,
        "needs_hls": needs_hls,
        "transcode_decision": transcode_decision.as_str(),
        "playback_url": playback_url,
    });

    Ok(axum::Json(info))
}

/// Serve the HLS playlist for a media file, starting a remux/transcode
/// session if one isn't already running. Same auth guard as `stream_media`
/// (must not regress the audit's auth-on-`/api/media` requirement).
async fn hls_playlist(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    AxumPath(file_id): AxumPath<String>,
    headers: HeaderMap,
    Query(params): Query<StreamParams>,
) -> Result<Response, StatusCode> {
    let media_file = fetch_media_file(&state, &file_id).await?;
    let mut limit = None;
    let cast = if let Some(grant) = params.cast_grant.as_deref() {
        let (session, claims) = authorize_cast_claims(&state, grant, &file_id, peer).await?;
        limit = claims.output_limit;
        let requested_mode = params
            .cast_mode
            .as_deref()
            .map(str::to_ascii_uppercase)
            .ok_or(StatusCode::BAD_REQUEST)?;
        if session.playback_decision.as_deref() != Some(requested_mode.as_str()) {
            return Err(StatusCode::UNAUTHORIZED);
        }
        true
    } else {
        authorize_browser_media(&state, &headers, &media_file).await?;
        false
    };
    let result: Result<Response, StatusCode> = async {
        queue_previews_for_playback(&file_id).await;
        if !library_storage()
            .exists(&media_file.path)
            .await
            .unwrap_or(false)
        {
            warn!(
                media_file_id = %file_id,
                media_file_path = %media_file.path,
                "HLS playlist requested but source path does not exist: media_file_id={}, path={}",
                file_id,
                media_file.path
            );
            return Err(StatusCode::NOT_FOUND);
        }

        let selected_audio = selected_audio_stream(&state, &file_id, params.audio_stream).await?;
        let burn = selected_burn(&state, &media_file, params.burn_subtitle.as_deref()).await?;
        let browser = browser_decision(
            &state,
            &media_file,
            selected_audio
                .as_ref()
                .map(|stream| stream.codec.as_str())
                .or(media_file.audio_codec.as_deref()),
        )
        .await?;
        let kind = hls_kind(&params, browser, burn.as_ref())?;

        let transcode = state.services.get_transcode().await.ok_or_else(|| {
            error!(
                media_file_id = %file_id,
                "Transcode service unavailable for HLS playlist request: media_file_id={}",
                file_id
            );
            StatusCode::SERVICE_UNAVAILABLE
        })?;

        // With a known length the whole file is listed up front and encoded as it's asked for, so
        // it can be scrubbed end to end. Stream copies can't do this: their segments are cut at the
        // source's key frames, so where one starts isn't known until it has been written.
        if let Some(duration) = on_demand_duration(kind, &media_file) {
            let bytes = rewrite_playlist(ffmpeg::vod_playlist(duration).as_bytes(), &params)?;
            return Response::builder()
                .status(StatusCode::OK)
                .header(CONTENT_TYPE, "application/vnd.apple.mpegurl")
                .header(CONTENT_LENGTH, bytes.len())
                .header(CACHE_CONTROL, "private, no-cache")
                .body(Body::from(bytes))
                .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR);
        }

        let input = tool_input_path(&media_file.path).await.map_err(|e| {
            error!(
                media_file_id = %file_id,
                media_file_path = %media_file.path,
                error = %e,
                "Cannot give ffmpeg access to the source file: media_file_id={}, path={}, error={}",
                file_id,
                media_file.path,
                e
            );
            StatusCode::SERVICE_UNAVAILABLE
        })?;
        let output_dir = match transcode
            .get_or_start_session_limited(
                &file_id,
                &input,
                kind,
                params.audio_stream,
                burn.as_ref(),
                limit.as_ref(),
            )
            .await
        {
            Ok(dir) => dir,
            Err(e) => {
                if let Some(busy) = busy_reason(&e) {
                    return transcode_busy_response(&file_id, busy);
                }
                if is_unavailable(&e) {
                    return Err(StatusCode::SERVICE_UNAVAILABLE);
                }
                error!(
                    media_file_id = %file_id,
                    error = %e,
                    "Failed to start HLS session: media_file_id={}, error={}",
                    file_id,
                    e
                );
                return Err(StatusCode::INTERNAL_SERVER_ERROR);
            }
        };

        // A stream copy that ffmpeg can't package is restarted once as a full re-encode.
        let playlist_path = match transcode
            .wait_for_packaged_playlist_limited(
                &file_id,
                &input,
                kind,
                params.audio_stream,
                burn.as_ref(),
                limit.as_ref(),
                Duration::from_secs(20),
            )
            .await
        {
            Ok(Some(path)) => path,
            Ok(None) => {
                warn!(
                    media_file_id = %file_id,
                    output_dir = %output_dir.display(),
                    kind = kind.as_str(),
                    "Timed out waiting for HLS playlist to be generated: media_file_id={}",
                    file_id
                );
                return retry_soon_response(PACKAGED_SEGMENT_RETRY_AFTER_SECS);
            }
            Err(error) => {
                if let Some(busy) = busy_reason(&error) {
                    return transcode_busy_response(&file_id, busy);
                }
                if is_unavailable(&error) {
                    return Err(StatusCode::SERVICE_UNAVAILABLE);
                }
                error!(
                    media_file_id = %file_id,
                    media_file_path = %media_file.path,
                    kind = kind.as_str(),
                    error = %error,
                    "HLS packaging failed for '{}': {}",
                    media_file.path,
                    error
                );
                return Err(StatusCode::SERVICE_UNAVAILABLE);
            }
        };

        let mut bytes = tokio::fs::read(&playlist_path).await.map_err(|e| {
            error!(
                media_file_id = %file_id,
                playlist_path = %playlist_path.display(),
                error = %e,
                "Failed reading HLS playlist: media_file_id={}, error={}",
                file_id,
                e
            );
            StatusCode::INTERNAL_SERVER_ERROR
        })?;
        bytes = rewrite_playlist(&bytes, &params)?;

        Response::builder()
            .status(StatusCode::OK)
            .header(CONTENT_TYPE, "application/vnd.apple.mpegurl")
            .header(CONTENT_LENGTH, bytes.len())
            .header(CACHE_CONTROL, "private, no-cache")
            .body(Body::from(bytes))
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
    }
    .await;
    if cast { cast_scoped(result) } else { result }
}

/// Serve one `.ts` segment for an already-started HLS session. Same auth
/// guard as `stream_media`/`hls_playlist`.
async fn hls_segment(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    AxumPath((file_id, segment)): AxumPath<(String, String)>,
    headers: HeaderMap,
    Query(mut params): Query<StreamParams>,
) -> Result<Response, StatusCode> {
    let media_file = fetch_media_file(&state, &file_id).await?;
    let mut limit = None;
    let cast = if let Some(grant) = params.cast_grant.as_deref() {
        let (session, claims) = authorize_cast_claims(&state, grant, &file_id, peer).await?;
        limit = claims.output_limit;
        // Older playlists carried only the grant. Resolve their variant from
        // the already-authorized Cast session while new URIs carry castMode.
        if params.cast_mode.is_none() {
            params.cast_mode = session.playback_decision;
        }
        true
    } else {
        authorize_browser_media(&state, &headers, &media_file).await?;
        false
    };
    let result: Result<Response, StatusCode> = async {
        let selected_audio = selected_audio_stream(&state, &file_id, params.audio_stream).await?;
        let burn = selected_burn(&state, &media_file, params.burn_subtitle.as_deref()).await?;
        let browser = browser_decision(
            &state,
            &media_file,
            selected_audio
                .as_ref()
                .map(|stream| stream.codec.as_str())
                .or(media_file.audio_codec.as_deref()),
        )
        .await?;
        let kind = hls_kind(&params, browser, burn.as_ref())?;

        let Some(segment_name) = sanitize_segment_name(&segment) else {
            warn!(
                media_file_id = %file_id,
                segment = %segment,
                "Rejected HLS segment request with unsafe name: media_file_id={}, segment={}",
                file_id,
                segment
            );
            return Err(StatusCode::BAD_REQUEST);
        };

        let transcode = state
            .services
            .get_transcode()
            .await
            .ok_or(StatusCode::SERVICE_UNAVAILABLE)?;

        if let Some(duration) = on_demand_duration(kind, &media_file) {
            return on_demand_segment_response(
                &transcode,
                &media_file,
                kind,
                params.audio_stream,
                burn.as_ref(),
                limit.as_ref(),
                segment_name,
                duration,
                &headers,
            )
            .await;
        }
        let Some((output_dir, _)) = transcode
            .packaged_progress(&file_id, kind, params.audio_stream, burn.as_ref(), limit.as_ref())
            .await
        else {
            warn!(
                media_file_id = %file_id,
                "HLS segment requested with no active transcode session: media_file_id={}",
                file_id
            );
            return Err(StatusCode::NOT_FOUND);
        };

        let segment_path = output_dir.join(segment_name);
        match wait_for_packaged_segment(
            &transcode,
            &file_id,
            kind,
            params.audio_stream,
            burn.as_ref(),
            limit.as_ref(),
            segment_name,
            PACKAGED_SEGMENT_WAIT,
        )
        .await
        {
            PackagedSegment::Ready => {}
            PackagedSegment::Never => {
                // The run ended without it (past the end of the file, or ffmpeg failed): asking
                // again would never succeed, so the player is told at once rather than retrying.
                warn!(
                    media_file_id = %file_id,
                    segment = %segment_name,
                    "HLS segment will not be written; the packaging run ended without it: media_file_id={}, segment={}",
                    file_id,
                    segment_name
                );
                return Err(StatusCode::NOT_FOUND);
            }
            PackagedSegment::NotYet => {
                // Still being packaged (slow input, or far ahead of the encoder): the player asks
                // again shortly and joins the same run, which no retry restarts or duplicates.
                warn!(
                    media_file_id = %file_id,
                    segment = %segment_name,
                    "Timed out waiting for HLS segment to be generated: media_file_id={}, segment={}",
                    file_id,
                    segment_name
                );
                return retry_soon_response(PACKAGED_SEGMENT_RETRY_AFTER_SECS);
            }
        }

        let bytes = tokio::fs::read(&segment_path).await.map_err(|e| {
            error!(
                media_file_id = %file_id,
                segment = %segment_name,
                error = %e,
                "Failed reading HLS segment: media_file_id={}, segment={}, error={}",
                file_id,
                segment_name,
                e
            );
            StatusCode::INTERNAL_SERVER_ERROR
        })?;

        Ok(bytes_response(bytes, "video/mp2t", &headers))
    }
    .await;
    if cast { cast_scoped(result) } else { result }
}

/// How long one request waits for a segment. The first after a seek has to start `ffmpeg` and decode
/// up to that point; a client that gives up sooner simply asks again and joins the same encode.
const ON_DEMAND_SEGMENT_WAIT: Duration = Duration::from_secs(40);

/// How long one request waits for a packaged segment that hasn't been written yet.
const PACKAGED_SEGMENT_WAIT: Duration = Duration::from_secs(15);

/// `Retry-After` for a packaged segment still on its way.
const PACKAGED_SEGMENT_RETRY_AFTER_SECS: u64 = 2;

/// How often a waiting packaged-segment request looks again.
const PACKAGED_SEGMENT_POLL: Duration = Duration::from_millis(200);

/// What became of a packaged segment a request waited for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PackagedSegment {
    /// Complete on disk.
    Ready,
    /// The run is still going and may yet write it.
    NotYet,
    /// The run ended (or the session went) without it.
    Never,
}

/// Wait up to `timeout` for a packaged segment to be complete. A segment is complete once the
/// playlist lists it, or once its run has ended and it is on disk: ffmpeg writes a packaged
/// segment in place, so a file that merely exists may still be growing. Each look is cheap
/// (the playlist and one stat); a client that goes away drops this future and stops looking.
#[allow(clippy::too_many_arguments)]
async fn wait_for_packaged_segment(
    transcode: &TranscodeService,
    media_file_id: &str,
    kind: TranscodeKind,
    audio_stream: Option<i32>,
    burn: Option<&ffmpeg::BurnIn>,
    limit: Option<&ffmpeg::OutputLimit>,
    segment_name: &str,
    timeout: Duration,
) -> PackagedSegment {
    let started = tokio::time::Instant::now();
    loop {
        let Some((dir, run)) = transcode
            .packaged_progress(media_file_id, kind, audio_stream, burn, limit)
            .await
        else {
            return PackagedSegment::Never;
        };
        let segment = dir.join(segment_name);
        let written = tokio::fs::metadata(&segment)
            .await
            .is_ok_and(|metadata| metadata.len() > 0);
        let ended = matches!(run, RunState::Finished | RunState::Failed | RunState::Idle);
        if written && (ended || playlist_lists(&dir, segment_name).await) {
            return PackagedSegment::Ready;
        }
        if ended {
            return PackagedSegment::Never;
        }
        if started.elapsed() >= timeout {
            return PackagedSegment::NotYet;
        }
        tokio::time::sleep(PACKAGED_SEGMENT_POLL).await;
    }
}

/// Whether a packaged session's playlist lists `segment_name` (then it is complete).
async fn playlist_lists(dir: &Path, segment_name: &str) -> bool {
    tokio::fs::read_to_string(ffmpeg::playlist_path(dir))
        .await
        .is_ok_and(|playlist| playlist.lines().any(|line| line.trim() == segment_name))
}

/// The length to list for a variant encoded on demand; `None` for one packaged start to finish.
fn on_demand_duration(kind: TranscodeKind, media_file: &MediaFileRecord) -> Option<u32> {
    (kind == TranscodeKind::Transcode)
        .then_some(media_file.duration)
        .flatten()
        .and_then(|duration| u32::try_from(duration).ok())
        .filter(|duration| *duration > 0)
}

/// No picture to encode: nothing but sound, or only a cover image in a video stream's clothing.
fn is_audio_only(media_file: &MediaFileRecord) -> bool {
    media_file.video_codec.as_deref().is_none_or(|codec| {
        matches!(
            codec.to_ascii_lowercase().as_str(),
            "mjpeg" | "png" | "bmp" | "gif" | "webp"
        )
    })
}

#[allow(clippy::too_many_arguments)]
async fn on_demand_segment_response(
    transcode: &TranscodeService,
    media_file: &MediaFileRecord,
    kind: TranscodeKind,
    audio_stream: Option<i32>,
    burn: Option<&ffmpeg::BurnIn>,
    limit: Option<&ffmpeg::OutputLimit>,
    segment_name: &str,
    duration: u32,
    headers: &HeaderMap,
) -> Result<Response, StatusCode> {
    let segment = session::segment_number(segment_name)
        .filter(|segment| *segment < ffmpeg::segment_count(duration))
        .ok_or(StatusCode::NOT_FOUND)?;
    if !library_storage()
        .exists(&media_file.path)
        .await
        .unwrap_or(false)
    {
        return Err(StatusCode::NOT_FOUND);
    }
    let input = tool_input_path(&media_file.path).await.map_err(|e| {
        error!(
            media_file_id = %media_file.id,
            error = %e,
            "Cannot give ffmpeg access to the source file: media_file_id={}, error={}",
            media_file.id,
            e
        );
        StatusCode::SERVICE_UNAVAILABLE
    })?;
    let path = match transcode
        .on_demand_segment_limited(
            &media_file.id,
            &input,
            kind,
            audio_stream,
            segment,
            is_audio_only(media_file),
            burn,
            limit.filter(|_| kind == TranscodeKind::Transcode),
        )
        .await
    {
        Ok(path) => path.ok_or(StatusCode::NOT_FOUND)?,
        Err(e) => {
            if let Some(busy) = busy_reason(&e) {
                return transcode_busy_response(&media_file.id, busy);
            }
            if is_unavailable(&e) {
                return Err(StatusCode::SERVICE_UNAVAILABLE);
            }
            error!(
                media_file_id = %media_file.id,
                segment,
                error = %e,
                "Failed to encode HLS segment: media_file_id={}, segment={}, error={}",
                media_file.id,
                segment,
                e
            );
            return Err(StatusCode::INTERNAL_SERVER_ERROR);
        }
    };
    if !wait_for_nonempty_file(&path, Duration::from_millis(100), ON_DEMAND_SEGMENT_WAIT).await {
        warn!(
            media_file_id = %media_file.id,
            segment,
            "Timed out waiting for on-demand HLS segment: media_file_id={}, segment={}",
            media_file.id,
            segment
        );
        return retry_soon_response(PACKAGED_SEGMENT_RETRY_AFTER_SECS);
    }
    let bytes = match tokio::fs::read(&path).await {
        Ok(bytes) => bytes,
        // Pruned for space between the check and the read: asking again re-encodes it.
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return retry_soon_response(1);
        }
        Err(_) => return Err(StatusCode::INTERNAL_SERVER_ERROR),
    };
    Ok(bytes_response(bytes, "video/mp2t", headers))
}

/// A transcode refused for want of a slot or cache space (Q159): `503` with `Retry-After`, so
/// players back off and ask again instead of failing the stream.
fn transcode_busy_response(
    media_file_id: &str,
    busy: &TranscodeBusy,
) -> Result<Response, StatusCode> {
    warn!(
        media_file_id = %media_file_id,
        retry_after_secs = busy.retry_after_secs(),
        "Transcode refused for media file {media_file_id}: {busy}"
    );
    retry_soon_response(busy.retry_after_secs())
}

fn retry_soon_response(retry_after_secs: u64) -> Result<Response, StatusCode> {
    Response::builder()
        .status(StatusCode::SERVICE_UNAVAILABLE)
        .header(RETRY_AFTER, retry_after_secs.to_string())
        .header(CACHE_CONTROL, "no-store")
        .body(Body::empty())
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
}

/// Poll for a file to exist and be non-empty, up to `timeout`. ffmpeg writes
/// the playlist/segments asynchronously; this bridges the gap between
/// "session started" and "first output ready" without the client needing to
/// retry the whole request.
async fn wait_for_nonempty_file(path: &Path, poll_interval: Duration, timeout: Duration) -> bool {
    let start = tokio::time::Instant::now();
    loop {
        if tokio::fs::metadata(path)
            .await
            .map(|m| m.len() > 0)
            .unwrap_or(false)
        {
            return true;
        }
        if start.elapsed() >= timeout {
            return false;
        }
        tokio::time::sleep(poll_interval).await;
    }
}

/// Only call after authorizing the file: trusted entity queries do not apply
/// the HTTP caller's policy. Match both file and absolute stream index.
async fn selected_audio_stream(
    state: &AppState,
    file_id: &str,
    index: Option<i32>,
) -> Result<Option<AudioStream>, StatusCode> {
    let Some(index) = index else {
        return Ok(None);
    };
    if index < 0 {
        return Err(StatusCode::BAD_REQUEST);
    }
    let rows = AudioStream::query(state.db.pool())
        .filter(AudioStreamWhereInput {
            media_file_id: Some(StringFilter {
                eq: Some(file_id.to_owned()),
                ..Default::default()
            }),
            stream_index: Some(IntFilter {
                eq: Some(index),
                ..Default::default()
            }),
            ..Default::default()
        })
        .fetch_all()
        .await
        .map_err(|error| {
            error!(media_file_id = %file_id, audio_stream = index, %error,
                "Failed querying selected audio stream");
            StatusCode::INTERNAL_SERVER_ERROR
        })?;
    rows.into_iter()
        .next()
        .map(Some)
        .ok_or(StatusCode::NOT_FOUND)
}

/// The picture subtitle to burn in, checked against the file (only after authorizing it): an
/// embedded PGS/VobSub/DVB stream, or a VobSub sidecar on this machine inside the library.
async fn selected_burn(
    state: &AppState,
    media_file: &MediaFileRecord,
    subtitle_id: Option<&str>,
) -> Result<Option<ffmpeg::BurnIn>, StatusCode> {
    let Some(subtitle_id) = subtitle_id.filter(|id| !id.is_empty()) else {
        return Ok(None);
    };
    let row = Subtitle::get(state.db.pool(), &subtitle_id.to_owned())
        .await
        .map_err(|error| {
            error!(media_file_id = %media_file.id, %subtitle_id, %error, "Failed querying the subtitle to burn in");
            StatusCode::INTERNAL_SERVER_ERROR
        })?
        .filter(|row| row.media_file_id == media_file.id)
        .ok_or(StatusCode::NOT_FOUND)?;
    if !row
        .codec
        .as_deref()
        .is_some_and(crate::services::subtitles::is_bitmap_codec)
    {
        return Err(StatusCode::UNSUPPORTED_MEDIA_TYPE);
    }
    if row.source_type.eq_ignore_ascii_case("embedded") {
        return row
            .stream_index
            .filter(|index| *index >= 0)
            .map(|index| Some(ffmpeg::BurnIn::Stream(index)))
            .ok_or(StatusCode::UNSUPPORTED_MEDIA_TYPE);
    }
    // ffmpeg opens a VobSub's pictures by name beside its index, which a loopback URL for a
    // file on a share cannot give it.
    let path = row.file_path.as_deref().ok_or(StatusCode::NOT_FOUND)?;
    if is_smb_uri(path) || !path.to_ascii_lowercase().ends_with(".idx") {
        return Err(StatusCode::UNSUPPORTED_MEDIA_TYPE);
    }
    let library_id = media_file
        .library_id
        .as_ref()
        .ok_or(StatusCode::NOT_FOUND)?;
    let library = Library::get(state.db.pool(), library_id)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
        .ok_or(StatusCode::NOT_FOUND)?;
    if is_smb_uri(&library.path) {
        return Err(StatusCode::UNSUPPORTED_MEDIA_TYPE);
    }
    let root = tokio::fs::canonicalize(&library.path)
        .await
        .map_err(subtitle_path_error)?;
    let index = tokio::fs::canonicalize(path)
        .await
        .map_err(subtitle_path_error)?;
    if !index.starts_with(&root) {
        return Err(StatusCode::FORBIDDEN);
    }
    Ok(Some(ffmpeg::BurnIn::VobSub(index)))
}

fn hls_kind(
    params: &StreamParams,
    browser: TranscodeDecision,
    burn: Option<&ffmpeg::BurnIn>,
) -> Result<TranscodeKind, StatusCode> {
    if burn.is_some() {
        // Receivers get what their cast session decided; burning in is for this browser.
        if params.cast_grant.is_some() {
            return Err(StatusCode::BAD_REQUEST);
        }
        return Ok(TranscodeKind::Transcode);
    }
    match (
        params.cast_grant.as_deref(),
        params.cast_mode.as_deref().map(str::to_ascii_lowercase),
    ) {
        (Some(_), Some(mode)) if mode == "transcode" => Ok(TranscodeKind::Transcode),
        (Some(_), Some(mode)) if mode == "remux" => Ok(TranscodeKind::Remux),
        (Some(_), _) => Err(StatusCode::BAD_REQUEST),
        (None, _) => Ok(match browser {
            TranscodeDecision::Transcode => TranscodeKind::Transcode,
            TranscodeDecision::AudioTranscode => TranscodeKind::AudioTranscode,
            TranscodeDecision::Remux | TranscodeDecision::None => TranscodeKind::Remux,
        }),
    }
}

/// The browser decision for a file and its selected audio codec. An audio-only conversion is
/// kept only when the probed video stream can be copied as it is (Q162).
async fn browser_decision(
    state: &AppState,
    media_file: &MediaFileRecord,
    audio_codec: Option<&str>,
) -> Result<TranscodeDecision, StatusCode> {
    let decision = needs_transcode(
        media_file.container.as_deref(),
        media_file.video_codec.as_deref(),
        audio_codec,
    );
    if decision != TranscodeDecision::AudioTranscode {
        return Ok(decision);
    }
    let video = VideoStream::query(state.db.pool())
        .filter(VideoStreamWhereInput {
            media_file_id: Some(StringFilter {
                eq: Some(media_file.id.clone()),
                ..Default::default()
            }),
            ..Default::default()
        })
        .fetch_all()
        .await
        .map_err(|error| {
            error!(media_file_id = %media_file.id, %error,
                "Failed querying video streams for the playback decision");
            StatusCode::INTERNAL_SERVER_ERROR
        })?
        .into_iter()
        .min_by_key(|stream| stream.stream_index);
    Ok(refine_for_video_copy(
        decision,
        media_file.is_hdr,
        video
            .as_ref()
            .map(|stream| (stream.bit_depth, stream.pixel_format.as_deref())),
    ))
}

/// Downgrade an audio-only conversion to a full one when the H.264 stream itself is not one a
/// browser decodes: HDR, more than 8 bits (Hi10P) or other than 4:2:0 chroma. Unknown details
/// (a file analyzed before streams were recorded) keep the copy.
fn refine_for_video_copy(
    decision: TranscodeDecision,
    is_hdr: bool,
    video: Option<(Option<i32>, Option<&str>)>,
) -> TranscodeDecision {
    if decision != TranscodeDecision::AudioTranscode {
        return decision;
    }
    let (bit_depth, pixel_format) = video.unwrap_or((None, None));
    let deep = bit_depth.is_some_and(|depth| depth > 8);
    let chroma_ok = pixel_format.is_none_or(|format| {
        matches!(
            format.to_ascii_lowercase().as_str(),
            "yuv420p" | "yuvj420p" | "nv12"
        )
    });
    if is_hdr || deep || !chroma_ok {
        TranscodeDecision::Transcode
    } else {
        decision
    }
}

fn rewrite_playlist(bytes: &[u8], params: &StreamParams) -> Result<Vec<u8>, StatusCode> {
    let mut query = Vec::new();
    if let Some(index) = params.audio_stream {
        query.push(format!("audioStream={index}"));
    }
    if let Some(id) = params.burn_subtitle.as_deref().filter(|id| !id.is_empty()) {
        query.push(format!("burnSubtitle={}", urlencoding::encode(id)));
    }
    if let Some(grant) = params.cast_grant.as_deref() {
        query.push(format!("castGrant={}", urlencoding::encode(grant)));
    }
    if let Some(mode) = params.cast_mode.as_deref() {
        query.push(format!("castMode={}", urlencoding::encode(mode)));
    }
    if query.is_empty() {
        return Ok(bytes.to_vec());
    }
    let playlist = std::str::from_utf8(bytes).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let query = query.join("&");
    let mut rewritten = playlist
        .lines()
        .map(|line| {
            if line.starts_with('#') || line.trim().is_empty() {
                line.to_owned()
            } else {
                format!(
                    "{line}{}{query}",
                    if line.contains('?') { '&' } else { '?' }
                )
            }
        })
        .collect::<Vec<_>>()
        .join("\n");
    rewritten.push('\n');
    Ok(rewritten.into_bytes())
}

/// Query of the subtitle route.
#[derive(Debug, Default, Deserialize)]
pub struct SubtitleParams {
    /// Move every cue by this many milliseconds (positive is later), for a subtitle out of step.
    #[serde(rename = "offsetMs")]
    pub offset_ms: Option<i64>,
    /// A receiver's grant for the file the subtitle belongs to (#85).
    #[serde(rename = "castGrant")]
    pub cast_grant: Option<String>,
}

/// The URL suffix is parsed explicitly because Axum does not support a
/// partial capture such as `{subtitle_id}.vtt`.
///
/// Sidecar and downloaded subtitles are read through the storage layer and converted here
/// (`services::subtitles::cues`); embedded text streams come out of ffmpeg as WebVTT and are
/// rewritten the same way, so the offset and the markup rules apply to every kind (Q119).
/// Picture subtitles cannot be text: they are burned in by the HLS route instead (Q120).
async fn subtitle_vtt(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    AxumPath((file_id, subtitle)): AxumPath<(String, String)>,
    headers: HeaderMap,
    Query(params): Query<SubtitleParams>,
) -> Result<Response, StatusCode> {
    let media_file = fetch_media_file(&state, &file_id).await?;
    // A receiver shows the text tracks LOAD offered with its grant (#85).
    if let Some(grant) = params.cast_grant.as_deref() {
        authorize_cast_grant(&state, grant, &file_id, peer).await?;
        let result = subtitle_vtt_body(&state, &file_id, &subtitle, &params, &media_file).await;
        return cast_scoped(result);
    }
    authorize_browser_media(&state, &headers, &media_file).await?;
    subtitle_vtt_body(&state, &file_id, &subtitle, &params, &media_file).await
}

/// The WebVTT for an authorized subtitle of `media_file`.
async fn subtitle_vtt_body(
    state: &AppState,
    file_id: &str,
    subtitle: &str,
    params: &SubtitleParams,
    media_file: &MediaFileRecord,
) -> Result<Response, StatusCode> {
    use crate::services::subtitles::{self, TextFormat, cues};
    let file_id = file_id.to_string();
    let subtitle_id = subtitle
        .strip_suffix(".vtt")
        .filter(|id| !id.is_empty())
        .ok_or(StatusCode::NOT_FOUND)?;
    let row = Subtitle::get(state.db.pool(), &subtitle_id.to_owned()).await.map_err(|error| {
        error!(media_file_id = %file_id, %subtitle_id, %error, "Failed querying subtitle for playback");
        StatusCode::INTERNAL_SERVER_ERROR
    })?.ok_or(StatusCode::NOT_FOUND)?;
    if row.media_file_id != file_id {
        return Err(StatusCode::NOT_FOUND);
    }
    if row.codec.as_deref().is_some_and(subtitles::is_bitmap_codec) {
        return Err(StatusCode::UNSUPPORTED_MEDIA_TYPE);
    }
    let offset_ms = params
        .offset_ms
        .unwrap_or(0)
        .clamp(-subtitles::MAX_OFFSET_MS, subtitles::MAX_OFFSET_MS);
    let library_id = media_file
        .library_id
        .as_ref()
        .ok_or(StatusCode::NOT_FOUND)?;
    let library = Library::get(state.db.pool(), library_id).await
        .map_err(|error| {
            error!(media_file_id = %file_id, %library_id, %error, "Failed querying subtitle library root");
            StatusCode::INTERNAL_SERVER_ERROR
        })?.ok_or(StatusCode::NOT_FOUND)?;
    // A library on a share has no symlinks to resolve: its root is the address as written.
    let remote = is_smb_uri(&library.path);
    let root = if remote {
        library_storage()
            .stat(&library.path)
            .await
            .map_err(subtitle_storage_error)?;
        std::path::PathBuf::from(&library.path)
    } else {
        tokio::fs::canonicalize(&library.path)
            .await
            .map_err(subtitle_path_error)?
    };
    let embedded = row.source_type.eq_ignore_ascii_case("embedded");
    if embedded {
        if !text_subtitle_codec(row.codec.as_deref()) {
            return Err(StatusCode::UNSUPPORTED_MEDIA_TYPE);
        }
        let index = row
            .stream_index
            .filter(|index| *index >= 0)
            .ok_or(StatusCode::UNSUPPORTED_MEDIA_TYPE)?;
        let source = std::path::PathBuf::from(&media_file.path);
        let source = if remote {
            crate::services::library_scan::checked_library_path(&root, &source)
                .map_err(|_| StatusCode::FORBIDDEN)?
        } else {
            tokio::fs::canonicalize(source)
                .await
                .map_err(subtitle_path_error)?
        };
        if !source.starts_with(&root) {
            return Err(StatusCode::FORBIDDEN);
        }
        // ffmpeg reads a file on a share through a loopback URL.
        let source = tool_input_path(&source)
            .await
            .map_err(subtitle_storage_error)?;
        let transcode = state
            .services
            .get_transcode()
            .await
            .ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
        let bytes = transcode.subtitle_webvtt(&source, Some(index), None).await.map_err(|error| {
            warn!(media_file_id = %file_id, %subtitle_id, ?error, "Subtitle WebVTT conversion failed");
            match error {
                SubtitleError::Busy | SubtitleError::Unavailable => StatusCode::SERVICE_UNAVAILABLE,
                SubtitleError::Timeout => StatusCode::GATEWAY_TIMEOUT,
                SubtitleError::TooLarge => StatusCode::PAYLOAD_TOO_LARGE,
                SubtitleError::Conversion => StatusCode::UNPROCESSABLE_ENTITY,
            }
        })?;
        let text = String::from_utf8_lossy(&bytes);
        // A stream with no cues at all is still a valid, empty track.
        let body = match cues::parse(TextFormat::Vtt, &text, None) {
            Ok(list) => subtitles::to_vtt(&list, offset_ms),
            Err(_) => "WEBVTT\n".to_owned(),
        };
        return vtt_response(body);
    }

    if !matches!(
        row.source_type.to_ascii_lowercase().as_str(),
        "external" | "sidecar" | "downloaded"
    ) {
        return Err(StatusCode::UNSUPPORTED_MEDIA_TYPE);
    }
    let path = Path::new(row.file_path.as_deref().ok_or(StatusCode::NOT_FOUND)?);
    let format = row
        .codec
        .as_deref()
        .and_then(TextFormat::from_codec)
        .or_else(|| {
            path.extension()
                .and_then(|ext| ext.to_str())
                .and_then(TextFormat::from_extension)
        })
        .ok_or(StatusCode::UNSUPPORTED_MEDIA_TYPE)?;
    let source = if path.is_absolute() || is_smb_uri(&path.to_string_lossy()) {
        path.to_owned()
    } else {
        root.join(path)
    };
    let source = if remote {
        // Containment on a share is the name check: the path must lie under the root, with no `..`.
        crate::services::library_scan::checked_library_path(&root, &source)
            .map_err(|_| StatusCode::FORBIDDEN)?
    } else {
        tokio::fs::canonicalize(source)
            .await
            .map_err(subtitle_path_error)?
    };
    if !source.starts_with(&root) {
        return Err(StatusCode::FORBIDDEN);
    }
    let meta = library_storage()
        .stat(&source)
        .await
        .map_err(subtitle_storage_error)?;
    if !meta.is_file() {
        return Err(StatusCode::NOT_FOUND);
    }
    if meta.size > MAX_SUBTITLE_BYTES {
        return Err(StatusCode::PAYLOAD_TOO_LARGE);
    }
    let bytes = library_storage()
        .read_all(&source)
        .await
        .map_err(subtitle_storage_error)?;
    let fps = if format == TextFormat::MicroDvd {
        video_frame_rate(state, &file_id).await
    } else {
        None
    };
    let body = subtitles::file_to_vtt(&bytes, format, fps, offset_ms).map_err(|_| {
        warn!(media_file_id = %file_id, %subtitle_id, "A subtitle file holds no subtitles that could be read");
        StatusCode::UNPROCESSABLE_ENTITY
    })?;
    vtt_response(body)
}

fn vtt_response(body: String) -> Result<Response, StatusCode> {
    Response::builder()
        .status(StatusCode::OK)
        .header(CONTENT_TYPE, "text/vtt; charset=utf-8")
        .header(CACHE_CONTROL, "private, no-store")
        .body(Body::from(body))
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
}

/// The first video stream's frame rate, for MicroDVD's frame-numbered cues.
async fn video_frame_rate(state: &AppState, file_id: &str) -> Option<f64> {
    let streams = VideoStream::query(state.db.pool())
        .filter(VideoStreamWhereInput {
            media_file_id: Some(StringFilter {
                eq: Some(file_id.to_owned()),
                ..Default::default()
            }),
            ..Default::default()
        })
        .fetch_all()
        .await
        .ok()?;
    let rate = streams
        .iter()
        .find_map(|stream| stream.avg_frame_rate.clone().or(stream.frame_rate.clone()))?;
    parse_frame_rate(&rate)
}

/// `24000/1001`, `25/1` or `23.976`.
fn parse_frame_rate(raw: &str) -> Option<f64> {
    let value = match raw.split_once('/') {
        Some((num, den)) => num.trim().parse::<f64>().ok()? / den.trim().parse::<f64>().ok()?,
        None => raw.trim().parse::<f64>().ok()?,
    };
    (value.is_finite() && value > 1.0 && value < 200.0).then_some(value)
}

/// The first play of a file without previews makes them next (design.md Q124). Cheap to call
/// on every request: the service looks a file up at most once every few minutes.
async fn queue_previews_for_playback(media_file_id: &str) {
    if let Some(previews) = crate::services::video_preview::video_previews() {
        previews.queue_for_playback(media_file_id).await;
    }
}

/// One storyboard sheet (design.md Q122). The key in the URL names one set of sheets for one
/// version of the file, so a sheet never changes under its URL and may be cached for good.
async fn storyboard_sheet(
    State(state): State<AppState>,
    AxumPath((file_id, key, sheet)): AxumPath<(String, String, String)>,
    headers: HeaderMap,
) -> Result<Response, StatusCode> {
    let media_file = fetch_media_file(&state, &file_id).await?;
    authorize_browser_media(&state, &headers, &media_file).await?;
    let board = media_file
        .storyboard
        .as_ref()
        .ok_or(StatusCode::NOT_FOUND)?;
    if !crate::services::video_preview::valid_storyboard_key(&key) || board.key != key {
        return Err(StatusCode::NOT_FOUND);
    }
    let sheet = sheet
        .strip_suffix(".jpg")
        .and_then(|number| number.parse::<u32>().ok())
        .filter(|number| i64::from(*number) < i64::from(board.sheet_count))
        .ok_or(StatusCode::NOT_FOUND)?;
    let previews =
        crate::services::video_preview::video_previews().ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    let path = crate::services::video_preview::sheet_path(
        previews.cache_path(),
        &media_file.id,
        &key,
        sheet,
    );
    let bytes = match tokio::fs::read(&path).await {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            // The cache was cleared: make the sheets again on the next play.
            debug!(media_file_id = %file_id, sheet = %path.display(), "Storyboard sheet missing from the cache");
            return Err(StatusCode::NOT_FOUND);
        }
        Err(error) => {
            warn!(media_file_id = %file_id, sheet = %path.display(), %error, "Could not read a storyboard sheet");
            return Err(StatusCode::INTERNAL_SERVER_ERROR);
        }
    };
    Response::builder()
        .status(StatusCode::OK)
        .header(CONTENT_TYPE, "image/jpeg")
        .header(CONTENT_LENGTH, bytes.len())
        .header(CACHE_CONTROL, "private, max-age=31536000, immutable")
        .body(Body::from(bytes))
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
}

fn subtitle_storage_error(error: crate::services::library_storage::StorageError) -> StatusCode {
    match error.kind() {
        StorageErrorKind::NotFound => StatusCode::NOT_FOUND,
        StorageErrorKind::PermissionDenied => StatusCode::FORBIDDEN,
        StorageErrorKind::Unavailable => StatusCode::SERVICE_UNAVAILABLE,
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    }
}

fn subtitle_path_error(error: std::io::Error) -> StatusCode {
    match error.kind() {
        std::io::ErrorKind::NotFound => StatusCode::NOT_FOUND,
        std::io::ErrorKind::PermissionDenied => StatusCode::FORBIDDEN,
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    }
}

pub(crate) fn text_subtitle_codec(codec: Option<&str>) -> bool {
    matches!(
        codec.map(str::to_ascii_lowercase).as_deref(),
        Some("subrip" | "srt" | "ass" | "ssa" | "webvtt" | "mov_text" | "text")
    )
}

async fn fetch_media_file(state: &AppState, file_id: &str) -> Result<MediaFileRecord, StatusCode> {
    let id = file_id.to_string();
    let row = MediaFile::get(state.db.pool(), &id).await.map_err(|e| {
        error!(
            media_file_id = %file_id,
            error = %e,
            "Failed querying media file for stream/info: media_file_id={}, error={}",
            file_id,
            e
        );
        StatusCode::INTERNAL_SERVER_ERROR
    })?;

    let Some(media_file) = row else {
        warn!(
            media_file_id = %file_id,
            "Media file not found for stream/info: media_file_id={}",
            file_id
        );
        return Err(StatusCode::NOT_FOUND);
    };

    Ok(MediaFileRecord {
        id: media_file.id,
        library_id: media_file.library_id,
        path: media_file.path,
        size: media_file.size,
        container: media_file.container,
        video_codec: media_file.video_codec,
        audio_codec: media_file.audio_codec,
        resolution: media_file.resolution,
        width: media_file.width,
        height: media_file.height,
        duration: media_file.duration,
        is_hdr: media_file.is_hdr,
        hdr_type: media_file.hdr_type,
        storyboard: media_file.storyboard,
    })
}

async fn authorize_browser_media(
    state: &AppState,
    headers: &HeaderMap,
    media_file: &MediaFileRecord,
) -> Result<AuthUser, StatusCode> {
    let user = require_authenticated_user(state, headers, None).await?;
    if user.is_admin() {
        return Ok(user);
    }
    let library_id = media_file
        .library_id
        .as_ref()
        .ok_or(StatusCode::NOT_FOUND)?;
    let library = Library::get(state.db.pool(), library_id)
        .await
        .map_err(|error| {
            tracing::error!(
                media_file_id = %media_file.id,
                library_id,
                error = %error,
                "Failed to authorize media library ownership"
            );
            StatusCode::INTERNAL_SERVER_ERROR
        })?
        .ok_or(StatusCode::NOT_FOUND)?;
    if library.user_id != user.user_id {
        return Err(StatusCode::NOT_FOUND);
    }
    Ok(user)
}

async fn authorize_cast_grant(
    state: &AppState,
    grant: &str,
    media_file_id: &str,
    peer: SocketAddr,
) -> Result<CastSession, StatusCode> {
    authorize_cast_claims(state, grant, media_file_id, peer)
        .await
        .map(|(session, _)| session)
}

/// [`authorize_cast_grant`], also returning the verified claims (their signed
/// output limit decides which converted variant the receiver gets).
async fn authorize_cast_claims(
    state: &AppState,
    grant: &str,
    media_file_id: &str,
    peer: SocketAddr,
) -> Result<(CastSession, crate::services::cast::CastGrantClaims), StatusCode> {
    let cast = state
        .services
        .get_cast()
        .await
        .ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    let claims = cast
        .verify_grant(grant, chrono::Utc::now().timestamp())
        .map_err(|_| StatusCode::UNAUTHORIZED)?;
    if claims.media_file_id != media_file_id {
        return Err(StatusCode::UNAUTHORIZED);
    }
    let receiver_ip: std::net::IpAddr = claims
        .receiver_address
        .parse()
        .map_err(|_| StatusCode::UNAUTHORIZED)?;
    // A dual-stack listener reports IPv4 receivers as `::ffff:a.b.c.d`.
    if receiver_ip.to_canonical() != peer.ip().to_canonical() {
        return Err(StatusCode::UNAUTHORIZED);
    }

    let session =
        crate::graphql::entities::cast::validate_cast_grant_authority(&state.services, &claims)
            .await
            .map_err(|_| StatusCode::UNAUTHORIZED)?;
    Ok((session, claims))
}

/// The cover the receiver shows for a cast file (#85). The grant names the file
/// and the server picks the picture from the file's own title, so a receiver
/// can reach no other artwork.
async fn cast_artwork(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    AxumPath(file_id): AxumPath<String>,
    Query(params): Query<StreamParams>,
) -> Result<Response, StatusCode> {
    let grant = params
        .cast_grant
        .as_deref()
        .ok_or(StatusCode::UNAUTHORIZED)?;
    authorize_cast_grant(&state, grant, &file_id, peer).await?;
    let source = crate::graphql::entities::cast::cast_artwork_source(&state.services, &file_id)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let result = match source {
        Some(crate::graphql::entities::cast::CastArtworkSource::Cached {
            entity_type,
            entity_id,
            artwork_type,
        }) => Ok(crate::api::artwork::artwork_response(
            &state,
            &entity_type,
            &entity_id,
            &artwork_type,
            Some(CAST_ARTWORK_WIDTH),
        )
        .await),
        _ => Err(StatusCode::NOT_FOUND),
    };
    cast_scoped(result)
}

/// Wide enough for the receiver's idle and player screens.
const CAST_ARTWORK_WIDTH: u32 = 780;

/// The type `/stream` serves a file as: the same answer Cast LOAD sends (Q157).
fn served_content_type(media_file: &MediaFileRecord) -> String {
    crate::services::media_type::media_content_type(
        &media_file.path,
        None,
        media_file.container.as_deref(),
        media_file.video_codec.as_deref(),
        media_file.audio_codec.as_deref(),
    )
}

/// An in-memory body (an HLS segment) with explicit length and single-range
/// support, so a receiver that probes or resumes a segment gets the bytes it
/// asked for. Ranges follow `stream_media`: one range, 416 otherwise.
fn bytes_response(bytes: Vec<u8>, content_type: &'static str, headers: &HeaderMap) -> Response {
    let total = bytes.len() as u64;
    let builder = Response::builder()
        .header(CONTENT_TYPE, content_type)
        .header(ACCEPT_RANGES, "bytes")
        .header(CACHE_CONTROL, "private, max-age=3600");
    let Some(value) = headers.get(RANGE) else {
        return builder
            .status(StatusCode::OK)
            .header(CONTENT_LENGTH, total)
            .body(Body::from(bytes))
            .expect("valid segment response");
    };
    let parsed = value
        .to_str()
        .ok()
        .and_then(|value| parse_range_header(value, total));
    match parsed {
        Some((start, end)) if headers.get_all(RANGE).iter().count() == 1 => {
            let slice = bytes[start as usize..=end as usize].to_vec();
            builder
                .status(StatusCode::PARTIAL_CONTENT)
                .header(CONTENT_LENGTH, slice.len())
                .header(CONTENT_RANGE, format!("bytes {start}-{end}/{total}"))
                .body(Body::from(slice))
                .expect("valid partial segment response")
        }
        _ => builder
            .status(StatusCode::RANGE_NOT_SATISFIABLE)
            .header(CONTENT_RANGE, format!("bytes */{total}"))
            .header(CONTENT_LENGTH, "0")
            .body(Body::empty())
            .expect("valid segment range rejection"),
    }
}

/// Marks a response to a request whose Cast grant was authorized, so
/// [`cast_receiver_cors`] may expose it to the receiver's page.
#[derive(Clone, Copy, Debug)]
struct CastReceiverAccess;

/// The handler result for a grant-authorized request, failures included (a
/// receiver should be able to read a 416 or 503 it caused).
fn cast_scoped(result: Result<Response, StatusCode>) -> Result<Response, StatusCode> {
    let mut response = result.unwrap_or_else(IntoResponse::into_response);
    response.extensions_mut().insert(CastReceiverAccess);
    Ok(response)
}

/// Headers a receiver may send on a Cast media fetch. Range drives seeking.
const CAST_ALLOWED_REQUEST_HEADERS: &str =
    "range, if-range, accept, accept-language, content-language, content-type, cache-control";
/// Headers the receiver's player must read to seek within and size a file.
const CAST_EXPOSED_HEADERS: &str = "content-length, content-range, accept-ranges, content-type";

/// The media file a Cast-capable URL names (`/api/media/{id}/stream`,
/// `/api/media/{id}/hls/...`, `/api/media/{id}/subtitles/...`, or
/// `/api/media/{id}/cast/artwork`) when the query carries a grant; anything
/// else keeps the application-wide CORS policy.
fn cast_media_request(request: &Request) -> Option<(String, String)> {
    let rest = request.uri().path().strip_prefix("/api/media/")?;
    let (file_id, tail) = rest.split_once('/')?;
    if file_id.is_empty()
        || !(tail == "stream"
            || tail == "cast/artwork"
            || tail.starts_with("hls/")
            || tail.starts_with("subtitles/"))
    {
        return None;
    }
    let grant = url::form_urlencoded::parse(request.uri().query()?.as_bytes())
        .find(|(name, _)| name == "castGrant")
        .map(|(_, value)| value.into_owned())
        .filter(|value| !value.is_empty())?;
    Some((file_id.to_string(), grant))
}

fn apply_cast_cors(headers: &mut HeaderMap) {
    // No credentials ride along: the grant in the URL is the whole authority,
    // and it only works from the receiver's own address.
    headers.remove(ACCESS_CONTROL_ALLOW_CREDENTIALS);
    headers.insert(ACCESS_CONTROL_ALLOW_ORIGIN, HeaderValue::from_static("*"));
    headers.insert(
        ACCESS_CONTROL_EXPOSE_HEADERS,
        HeaderValue::from_static(CAST_EXPOSED_HEADERS),
    );
}

/// Receiver CORS for Cast media (Q157). The Default Media Receiver is a web
/// page on Google's origin that fetches manifests, segments and ranged files
/// with XHR/fetch, so it needs CORS — but only for requests carrying a grant
/// that is valid for this file from this peer. Preflights are answered here
/// (the application-wide layer only knows the web app's origins); other
/// methods are exposed only when the handler authorized the grant. Every
/// other endpoint, and grant-less media requests, keep the app-wide policy.
pub async fn cast_receiver_cors(
    State(state): State<AppState>,
    request: Request,
    next: Next,
) -> Response {
    let Some((file_id, grant)) = cast_media_request(&request) else {
        return next.run(request).await;
    };
    if request.method() == Method::OPTIONS {
        let Some(ConnectInfo(peer)) = request
            .extensions()
            .get::<ConnectInfo<SocketAddr>>()
            .copied()
        else {
            return StatusCode::UNAUTHORIZED.into_response();
        };
        if let Err(status) = authorize_cast_grant(&state, &grant, &file_id, peer).await {
            return status.into_response();
        }
        let mut response = StatusCode::NO_CONTENT.into_response();
        let headers = response.headers_mut();
        apply_cast_cors(headers);
        headers.insert(
            ACCESS_CONTROL_ALLOW_METHODS,
            HeaderValue::from_static("GET, HEAD, OPTIONS"),
        );
        headers.insert(
            ACCESS_CONTROL_ALLOW_HEADERS,
            HeaderValue::from_static(CAST_ALLOWED_REQUEST_HEADERS),
        );
        headers.insert(ACCESS_CONTROL_MAX_AGE, HeaderValue::from_static("600"));
        return response;
    }
    let mut response = next.run(request).await;
    if response.extensions().get::<CastReceiverAccess>().is_some() {
        apply_cast_cors(response.headers_mut());
    }
    response
}

/// Parse one byte range. Reject multipart requests deterministically (416 at
/// the route), clamp overshooting ends, and support suffixes without empty-file
/// subtraction or zero-suffix underflow.
pub(crate) fn parse_range_header(header: &str, file_size: u64) -> Option<(u64, u64)> {
    if file_size == 0 {
        return None;
    }
    let range = header.trim().strip_prefix("bytes=")?;
    let (start, end) = range.split_once('-')?;
    let number = |value: &str| -> Option<u64> {
        if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        value.parse().ok()
    };
    if start.is_empty() {
        let suffix = number(end)?;
        return (suffix > 0).then(|| (file_size.saturating_sub(suffix), file_size - 1));
    }
    let start = number(start)?;
    let end = if end.is_empty() {
        file_size - 1
    } else {
        number(end)?.min(file_size - 1)
    };
    (start < file_size && start <= end).then_some((start, end))
}

/// Whether ffprobe's reported container is one a browser `<video>`/`<audio>`
/// element can demux directly (independent of the codecs inside it).
fn compatible_container(container: Option<&str>) -> bool {
    container
        .map(|c| {
            let c = c.to_ascii_lowercase();
            // ffprobe's `format_name` for Matroska (.mkv) and for genuine
            // WebM are indistinguishable — both report "matroska,webm",
            // since WebM is a constrained profile of the same Matroska
            // demuxer. Treat any "matroska"-containing format name as NOT
            // directly browser-playable: this correctly flags the common
            // MKV-rip case (`docs/tier1-features-plan.md` §4's primary
            // remux scenario) at the cost of also conservatively remuxing
            // genuine standalone .webm files, which is still fully correct
            // output (cheap stream-copy), just not the fastest possible path
            // for that rarer case.
            if c.contains("matroska") {
                return false;
            }
            c.contains("mp4") || c.contains("webm") || c.contains("mp3")
        })
        .unwrap_or(false)
}

/// Whether ffprobe's reported video codec is browser-decodable. `None`
/// (audio-only file, no video stream) is trivially compatible.
fn compatible_video_codec(video_codec: Option<&str>) -> bool {
    video_codec
        .map(|v| {
            let v = v.to_ascii_lowercase();
            v.contains("h264") || v.contains("avc") || v.contains("vp8") || v.contains("vp9")
        })
        .unwrap_or(true)
}

/// Whether ffprobe's reported audio codec is browser-decodable. `None`
/// (video-only stream, no audio) is trivially compatible.
fn compatible_audio_codec(audio_codec: Option<&str>) -> bool {
    audio_codec
        .map(|a| {
            let a = a.to_ascii_lowercase();
            a.contains("aac") || a.contains("mp3") || a.contains("opus") || a.contains("vorbis")
        })
        .unwrap_or(true)
}

/// Check if media is Chromecast compatible without transcoding. Kept
/// separate from [needs_transcode]/[TranscodeDecision] on purpose: cast
/// devices often have hardware HEVC/10-bit decoders a browser tab doesn't, so
/// "does this need transcoding for a browser" and "does this need
/// transcoding for the cast receiver" are genuinely different questions that
/// happen to share the same compatible-container/codec predicates today.
fn is_chromecast_compatible(
    container: Option<&str>,
    video_codec: Option<&str>,
    audio_codec: Option<&str>,
) -> bool {
    compatible_container(container)
        && compatible_video_codec(video_codec)
        && compatible_audio_codec(audio_codec)
}

/// Browser HLS-transcode decision: whether (and how) a file needs on-demand
/// repackaging/re-encoding before a browser `<video>`/`<audio>` element can
/// play it. See `docs/design.md`'s transcode-decision-matrix Q entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TranscodeDecision {
    /// Direct play: container and codecs are all browser-compatible.
    None,
    /// Stream-copy repackage into HLS: codecs are fine, only the container
    /// isn't natively playable (e.g. an MKV with H.264/AAC inside).
    Remux,
    /// Full re-encode into HLS: the video codec itself isn't browser-decodable
    /// (e.g. HEVC/Dolby Vision), or neither stream can be kept.
    Transcode,
    /// H.264 video copied as it is, audio converted to AAC (e.g. H.264 with DTS,
    /// AC-3 or TrueHD). Packaged like a remux (Q162).
    AudioTranscode,
}

impl TranscodeDecision {
    fn as_str(self) -> &'static str {
        match self {
            TranscodeDecision::None => "none",
            TranscodeDecision::Remux => "remux",
            TranscodeDecision::Transcode => "transcode",
            TranscodeDecision::AudioTranscode => "audio_transcode",
        }
    }
}

/// Video that MPEG-TS HLS carries to every browser when copied: H.264. VP8/VP9 decode in a
/// browser but have no place in MPEG-TS, so with unplayable audio they are re-encoded.
fn copyable_video_codec(video_codec: Option<&str>) -> bool {
    video_codec.is_some_and(|codec| {
        let codec = codec.to_ascii_lowercase();
        codec.contains("h264") || codec.contains("avc")
    })
}

/// Generalizes [is_chromecast_compatible] into the three-way browser
/// playback decision: direct play, stream-copy remux, or full transcode.
fn needs_transcode(
    container: Option<&str>,
    video_codec: Option<&str>,
    audio_codec: Option<&str>,
) -> TranscodeDecision {
    let container_ok = compatible_container(container);
    let video_ok = compatible_video_codec(video_codec);
    let audio_ok = compatible_audio_codec(audio_codec);

    if container_ok && video_ok && audio_ok {
        TranscodeDecision::None
    } else if video_ok && audio_ok {
        // Codecs are already browser-decodable; only the container needs
        // repackaging, which the cheap, lossless stream-copy remux handles.
        TranscodeDecision::Remux
    } else if !audio_ok && copyable_video_codec(video_codec) {
        // Only the audio is the problem: convert it and copy the picture.
        TranscodeDecision::AudioTranscode
    } else {
        // At least one codec itself isn't browser-decodable; a real
        // re-encode is required.
        TranscodeDecision::Transcode
    }
}

#[cfg(test)]
#[path = "media_cast_tests.rs"]
mod cast_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn needs_transcode_none_for_compatible_mp4() {
        assert_eq!(
            needs_transcode(Some("mov,mp4,m4a"), Some("h264"), Some("aac")),
            TranscodeDecision::None
        );
    }

    #[test]
    fn needs_transcode_none_for_compatible_audio_only_file() {
        assert_eq!(
            needs_transcode(Some("mp3"), None, Some("mp3")),
            TranscodeDecision::None
        );
    }

    #[test]
    fn needs_transcode_remux_for_incompatible_container_compatible_codecs() {
        // e.g. an MKV with H.264/AAC inside: no re-encode needed, only
        // repackaging into HLS segments. ffprobe reports this container as
        // "matroska,webm" for both real MKV and real WebM files.
        assert_eq!(
            needs_transcode(Some("matroska,webm"), Some("h264"), Some("aac")),
            TranscodeDecision::Remux
        );
    }

    #[test]
    fn compatible_container_treats_any_matroska_format_name_as_incompatible() {
        // Regression guard: a naive `.contains("webm")` substring check
        // against ffprobe's "matroska,webm" format name would wrongly treat
        // every MKV rip as direct-playable.
        assert!(!compatible_container(Some("matroska,webm")));
        assert!(compatible_container(Some("mov,mp4,m4a,3gp,3g2,mj2")));
        assert!(compatible_container(Some("mp3")));
    }

    #[test]
    fn needs_transcode_transcode_for_incompatible_video_codec() {
        // e.g. an HEVC rip: even repackaged into HLS, a browser still can't
        // decode HEVC, so a real re-encode is required.
        assert_eq!(
            needs_transcode(Some("matroska,webm"), Some("hevc"), Some("aac")),
            TranscodeDecision::Transcode
        );
    }

    #[test]
    fn needs_transcode_audio_only_for_h264_with_incompatible_audio() {
        for audio in ["dts", "ac3", "eac3", "truehd", "flac", "pcm_s24le"] {
            for container in ["mov,mp4,m4a", "matroska,webm", "mpegts"] {
                assert_eq!(
                    needs_transcode(Some(container), Some("h264"), Some(audio)),
                    TranscodeDecision::AudioTranscode,
                    "{container} h264 {audio}"
                );
            }
        }
        assert_eq!(
            TranscodeDecision::AudioTranscode.as_str(),
            "audio_transcode"
        );
    }

    #[test]
    fn needs_transcode_full_when_the_video_cannot_be_copied_into_mpeg_ts() {
        // VP9 decodes in a browser but cannot travel in MPEG-TS; HEVC decodes in neither.
        for video in ["vp9", "vp8", "hevc", "mpeg4", "av1"] {
            assert_eq!(
                needs_transcode(Some("matroska,webm"), Some(video), Some("dts")),
                TranscodeDecision::Transcode,
                "{video}"
            );
        }
        // An audiobook in FLAC has no picture to copy: it stays an (audio-only) on-demand encode.
        assert_eq!(
            needs_transcode(Some("flac"), None, Some("flac")),
            TranscodeDecision::Transcode
        );
        // Unplayable audio does not make good audio need converting.
        assert_eq!(
            needs_transcode(Some("matroska,webm"), Some("h264"), Some("aac")),
            TranscodeDecision::Remux
        );
    }

    #[test]
    fn audio_only_conversion_is_kept_only_for_a_copyable_picture() {
        let audio = TranscodeDecision::AudioTranscode;
        assert_eq!(refine_for_video_copy(audio, false, None), audio);
        assert_eq!(
            refine_for_video_copy(audio, false, Some((Some(8), Some("yuv420p")))),
            audio
        );
        assert_eq!(
            refine_for_video_copy(audio, false, Some((None, Some("yuvj420p")))),
            audio
        );
        // Hi10P, HDR and 4:2:2/4:4:4 H.264 do not decode in browsers: encode the picture too.
        for video in [
            Some((Some(10), Some("yuv420p10le"))),
            Some((Some(8), Some("yuv422p"))),
            Some((None, Some("yuv444p"))),
        ] {
            assert_eq!(
                refine_for_video_copy(audio, false, video),
                TranscodeDecision::Transcode,
                "{video:?}"
            );
        }
        assert_eq!(
            refine_for_video_copy(audio, true, Some((Some(8), Some("yuv420p")))),
            TranscodeDecision::Transcode
        );
        // Other decisions pass through.
        assert_eq!(
            refine_for_video_copy(TranscodeDecision::Remux, true, None),
            TranscodeDecision::Remux
        );
    }

    #[test]
    fn browser_decisions_map_to_hls_variants() {
        let params = StreamParams::default();
        for (decision, kind) in [
            (TranscodeDecision::None, TranscodeKind::Remux),
            (TranscodeDecision::Remux, TranscodeKind::Remux),
            (
                TranscodeDecision::AudioTranscode,
                TranscodeKind::AudioTranscode,
            ),
            (TranscodeDecision::Transcode, TranscodeKind::Transcode),
        ] {
            assert_eq!(hls_kind(&params, decision, None), Ok(kind));
        }
        // A burned-in subtitle encodes the picture whatever the codecs.
        let burn = ffmpeg::BurnIn::Stream(3);
        assert_eq!(
            hls_kind(&params, TranscodeDecision::AudioTranscode, Some(&burn)),
            Ok(TranscodeKind::Transcode)
        );
        // Cast sessions keep the receiver's own decision.
        let cast = StreamParams {
            cast_grant: Some("grant".into()),
            cast_mode: Some("REMUX".into()),
            ..Default::default()
        };
        assert_eq!(
            hls_kind(&cast, TranscodeDecision::AudioTranscode, None),
            Ok(TranscodeKind::Remux)
        );
    }

    #[test]
    fn needs_transcode_remux_for_unknown_container_with_unknown_codecs() {
        // Unknown codecs default to "assume compatible" (same convention
        // `is_chromecast_compatible` already used for its `unwrap_or(true)`
        // codec defaults); only the container defaults to "assume
        // incompatible". So fully-unknown media conservatively remuxes
        // (repackage-only) rather than paying for a full re-encode it may
        // not need.
        assert_eq!(needs_transcode(None, None, None), TranscodeDecision::Remux);
    }

    #[test]
    fn transcode_decision_as_str_matches_json_hint_values() {
        assert_eq!(TranscodeDecision::None.as_str(), "none");
        assert_eq!(TranscodeDecision::Remux.as_str(), "remux");
        assert_eq!(TranscodeDecision::Transcode.as_str(), "transcode");
    }

    #[test]
    fn is_chromecast_compatible_still_matches_none_decision() {
        // Chromecast compatibility and the direct-play (`None`) transcode
        // decision share the same underlying predicates today, even though
        // they're intentionally separate functions (see doc comment above).
        let cases: &[(Option<&str>, Option<&str>, Option<&str>)] = &[
            (Some("mov,mp4,m4a"), Some("h264"), Some("aac")),
            (Some("matroska,webm"), Some("h264"), Some("aac")),
            (Some("matroska,webm"), Some("hevc"), Some("aac")),
            (None, None, None),
        ];
        for (container, video, audio) in cases {
            assert_eq!(
                is_chromecast_compatible(*container, *video, *audio),
                needs_transcode(*container, *video, *audio) == TranscodeDecision::None,
                "container={container:?} video={video:?} audio={audio:?}"
            );
        }
    }

    #[test]
    fn parse_range_header_parses_valid_ranges_and_open_end() {
        assert_eq!(parse_range_header("bytes=0-99", 1000), Some((0, 99)));
        assert_eq!(parse_range_header("bytes=500-", 1000), Some((500, 999)));
        assert_eq!(parse_range_header("bytes=1000-1001", 1000), None);
        assert_eq!(parse_range_header("bytes=100-50", 1000), None);
        assert_eq!(parse_range_header("not-a-range", 1000), None);
    }

    #[test]
    fn ranges_support_suffixes_clamp_ends_and_reject_empty_or_multipart() {
        assert_eq!(parse_range_header("bytes=-3", 10), Some((7, 9)));
        assert_eq!(parse_range_header("bytes=-20", 10), Some((0, 9)));
        assert_eq!(parse_range_header("bytes=3-99", 10), Some((3, 9)));
        for range in ["bytes=0-", "bytes=-1", "bytes=0-0"] {
            assert_eq!(parse_range_header(range, 0), None);
        }
        for range in [
            "bytes=-0",
            "bytes=-",
            "bytes=1-2,4-5",
            "bytes=+1-2",
            "bytes=1--2",
            "bytes=1-+2",
        ] {
            assert_eq!(parse_range_header(range, 10), None, "{range}");
        }
    }

    #[test]
    fn frame_rates_read_as_ffprobe_writes_them() {
        assert_eq!(parse_frame_rate("25/1"), Some(25.0));
        assert!((parse_frame_rate("24000/1001").unwrap() - 23.976).abs() < 0.001);
        assert_eq!(parse_frame_rate("0/0"), None);
        assert_eq!(parse_frame_rate("29.97"), Some(29.97));
    }

    #[test]
    fn playlist_carries_the_burned_in_subtitle() {
        let params = StreamParams {
            audio_stream: None,
            cast_grant: None,
            cast_mode: None,
            start_seconds: None,
            burn_subtitle: Some("sub-1".to_owned()),
        };
        let rewritten = rewrite_playlist(b"#EXTM3U\nseg_000.ts\n", &params).unwrap();
        assert_eq!(
            String::from_utf8(rewritten).unwrap(),
            "#EXTM3U\nseg_000.ts?burnSubtitle=sub-1\n"
        );
    }

    #[test]
    fn playlist_retains_audio_and_both_cast_parameters() {
        let params = StreamParams {
            audio_stream: Some(3),
            cast_grant: Some("a+b&c".to_owned()),
            cast_mode: Some("remux".to_owned()),
            start_seconds: None,
            burn_subtitle: None,
        };
        let rewritten = rewrite_playlist(b"#EXTM3U\n#EXTINF:6,\nseg_000.ts\n", &params).unwrap();
        assert_eq!(
            String::from_utf8(rewritten).unwrap(),
            "#EXTM3U\n#EXTINF:6,\nseg_000.ts?audioStream=3&castGrant=a%2Bb%26c&castMode=remux\n"
        );
    }
}
