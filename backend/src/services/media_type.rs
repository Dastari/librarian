//! The MIME type a media file is served and cast as (design.md Q157).
//!
//! One answer for the browser `/stream` response and the Cast LOAD request, so
//! a receiver is never told "video" about a file it is then sent as audio. The
//! analysed container and streams win over the file name: an `.mp4` holding
//! only sound is `audio/mp4`, and an audiobook's `.m4b` is never `video/mp4`.

use std::path::Path;

/// Cover art travels as a one-frame "video" stream; it is not a picture to play.
pub fn is_cover_art_codec(codec: &str) -> bool {
    matches!(
        codec.trim().to_ascii_lowercase().as_str(),
        "mjpeg" | "png" | "bmp" | "gif" | "webp"
    )
}

/// The MIME type for a file. `container` is ffprobe's `format_name` and
/// `video_codec` its first video stream; both `None` means "not analysed".
/// `stored` is the library row's `contentType`, which older scans filled with
/// the bare kinds `video`/`audio`; a full MIME type there is used only when
/// analysis says nothing.
pub fn media_content_type(
    path: &str,
    stored: Option<&str>,
    container: Option<&str>,
    video_codec: Option<&str>,
    audio_codec: Option<&str>,
) -> String {
    let extension = extension(path);
    if let Some(container) = container.map(str::trim).filter(|value| !value.is_empty()) {
        let has_picture = video_codec
            .map(str::trim)
            .is_some_and(|codec| !codec.is_empty() && !is_cover_art_codec(codec));
        let has_sound = audio_codec.is_some_and(|codec| !codec.trim().is_empty());
        if let Some(measured) = measured_content_type(container, &extension, has_picture, has_sound)
        {
            return measured.to_string();
        }
    }

    let stored = stored.map(str::trim).filter(|value| !value.is_empty());
    if let Some(stored) = stored.filter(|value| is_mime_type(value)) {
        return stored.to_string();
    }
    if let Some(by_name) = content_type_for_extension(&extension) {
        return by_name.to_string();
    }
    match stored.map(str::to_ascii_lowercase).as_deref() {
        Some("audio") => "audio/mp4",
        Some("video") => "video/mp4",
        _ => "application/octet-stream",
    }
    .to_string()
}

fn measured_content_type(
    container: &str,
    extension: &str,
    has_picture: bool,
    has_sound: bool,
) -> Option<&'static str> {
    let container = container.to_ascii_lowercase();
    let has = |name: &str| container.split(',').any(|part| part.trim() == name);
    let audio_only = !has_picture && has_sound;
    Some(if has("mp4") || has("mov") || has("m4a") {
        if audio_only { "audio/mp4" } else { "video/mp4" }
    } else if has("matroska") || has("webm") {
        match (audio_only, extension) {
            (true, "mka") => "audio/x-matroska",
            (true, _) => "audio/webm",
            (false, "webm") => "video/webm",
            (false, _) => "video/x-matroska",
        }
    } else if has("ogg") {
        if audio_only { "audio/ogg" } else { "video/ogg" }
    } else if has("mp3") {
        "audio/mpeg"
    } else if has("flac") {
        "audio/flac"
    } else if has("wav") {
        "audio/wav"
    } else if has("aac") {
        "audio/aac"
    } else if has("mpegts") {
        "video/mp2t"
    } else {
        return None;
    })
}

/// The MIME type a file name implies, for files that were never analysed.
pub fn content_type_for_extension(extension: &str) -> Option<&'static str> {
    Some(match extension {
        "mp4" | "m4v" => "video/mp4",
        "mkv" => "video/x-matroska",
        "webm" => "video/webm",
        "avi" => "video/x-msvideo",
        "mov" => "video/quicktime",
        "wmv" => "video/x-ms-wmv",
        "mpg" | "mpeg" => "video/mpeg",
        "ts" | "m2ts" => "video/mp2t",
        "mp3" => "audio/mpeg",
        "flac" => "audio/flac",
        "aac" => "audio/aac",
        "m4a" | "m4b" => "audio/mp4",
        "mka" => "audio/x-matroska",
        "weba" => "audio/webm",
        // RFC 7845: Opus files are Ogg; `audio/opus` names the RTP payload.
        "ogg" | "oga" | "opus" => "audio/ogg",
        "wav" => "audio/wav",
        _ => return None,
    })
}

fn extension(path: &str) -> String {
    Path::new(path)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase()
}

/// `type/subtype` made of RFC 7230 token characters, parameters allowed.
pub fn is_mime_type(value: &str) -> bool {
    let essence = value.split(';').next().unwrap_or_default().trim();
    let Some((media_type, subtype)) = essence.split_once('/') else {
        return false;
    };
    let is_token = |part: &str| {
        !part.is_empty()
            && part.bytes().all(|byte| {
                byte.is_ascii_alphanumeric()
                    || matches!(
                        byte,
                        b'!' | b'#'
                            | b'$'
                            | b'%'
                            | b'&'
                            | b'\''
                            | b'*'
                            | b'+'
                            | b'-'
                            | b'.'
                            | b'^'
                            | b'_'
                            | b'`'
                            | b'|'
                            | b'~'
                    )
            })
    };
    is_token(media_type) && is_token(subtype)
}

#[cfg(test)]
mod tests {
    use super::*;

    const MP4: &str = "mov,mp4,m4a,3gp,3g2,mj2";

    #[test]
    fn analysed_audio_is_never_advertised_as_video() {
        // (path, stored kind, ffprobe container, video, audio, expected)
        for (path, stored, container, video, audio, expected) in [
            (
                "book.m4b",
                Some("audio"),
                Some(MP4),
                None,
                Some("aac"),
                "audio/mp4",
            ),
            // Cover art is a "video" stream in ffprobe's eyes.
            (
                "book.m4b",
                Some("video"),
                Some(MP4),
                Some("mjpeg"),
                Some("aac"),
                "audio/mp4",
            ),
            (
                "song.mp4",
                Some("video"),
                Some(MP4),
                None,
                Some("alac"),
                "audio/mp4",
            ),
            (
                "song.ogg",
                Some("audio"),
                Some("ogg"),
                None,
                Some("vorbis"),
                "audio/ogg",
            ),
            (
                "song.opus",
                Some("audio"),
                Some("ogg"),
                None,
                Some("opus"),
                "audio/ogg",
            ),
            (
                "song.wav",
                Some("audio"),
                Some("wav"),
                None,
                Some("pcm_s16le"),
                "audio/wav",
            ),
            (
                "song.flac",
                Some("audio"),
                Some("flac"),
                Some("png"),
                Some("flac"),
                "audio/flac",
            ),
            (
                "song.mp3",
                Some("audio"),
                Some("mp3"),
                Some("mjpeg"),
                Some("mp3"),
                "audio/mpeg",
            ),
            (
                "song.mka",
                Some("audio"),
                Some("matroska,webm"),
                None,
                Some("opus"),
                "audio/x-matroska",
            ),
            (
                "song.webm",
                None,
                Some("matroska,webm"),
                None,
                Some("opus"),
                "audio/webm",
            ),
        ] {
            assert_eq!(
                media_content_type(path, stored, container, video, audio),
                expected,
                "{path} {container:?}"
            );
        }
    }

    #[test]
    fn supported_video_containers_keep_their_video_types() {
        for (path, container, video, expected) in [
            ("movie.mp4", MP4, "h264", "video/mp4"),
            ("movie.m4v", MP4, "hevc", "video/mp4"),
            ("movie.mov", MP4, "h264", "video/mp4"),
            ("movie.webm", "matroska,webm", "vp9", "video/webm"),
            ("movie.mkv", "matroska,webm", "h264", "video/x-matroska"),
            ("movie.ts", "mpegts", "h264", "video/mp2t"),
            ("movie.ogv", "ogg", "theora", "video/ogg"),
        ] {
            assert_eq!(
                media_content_type(
                    path,
                    Some("video"),
                    Some(container),
                    Some(video),
                    Some("aac")
                ),
                expected,
                "{path}"
            );
        }
    }

    #[test]
    fn unanalysed_files_use_their_name_then_their_kind() {
        for (path, stored, expected) in [
            ("book.m4b", Some("audio"), "audio/mp4"),
            ("track.opus", Some("audio"), "audio/ogg"),
            ("track.oga", None, "audio/ogg"),
            ("track.wav", Some("video"), "audio/wav"),
            ("movie.mkv", Some("video"), "video/x-matroska"),
            ("movie.mp4", Some(" video/mp4 "), "video/mp4"),
            ("track.xyz", Some("audio"), "audio/mp4"),
            ("clip.xyz", Some("video"), "video/mp4"),
            ("blob.xyz", None, "application/octet-stream"),
        ] {
            assert_eq!(
                media_content_type(path, stored, None, None, None),
                expected,
                "{path}"
            );
        }
    }
}
