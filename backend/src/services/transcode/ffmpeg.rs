//! `ffmpeg` invocation for on-demand HLS packaging.
//!
//! Mirrors the `ffprobe` availability-check + invocation pattern in
//! `services/library_scan.rs` (`check_ffprobe_available`, `ffprobe_analyze`):
//! same `Command::new(..).arg("-version").output()` shape for the
//! availability check, same "log a warning with stderr/error, never panic"
//! posture for invocation failures.
//!
//! Two spawn paths, sequenced per `docs/tier1-features-plan.md` §4:
//! - [`spawn_hls_remux`]: stream-copy (`-c copy`) repackage into HLS segments.
//!   Covers the common case where the *container* isn't browser-playable
//!   (e.g. an MKV) but the codecs inside (H.264/AAC) already are — no
//!   re-encode needed, so this is fast and lossless.
//! - [`spawn_hls_transcode`]: full re-encode to H.264/AAC. Needed when the
//!   *codec* itself isn't browser-decodable (HEVC/Dolby Vision rips).
//!   Sequenced second (order of magnitude more expensive than remux).

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, Result};
use tokio::io::AsyncReadExt;
use tokio::process::{Child, Command};
use tracing::warn;

use super::hwaccel::VideoEncoder;
use super::session::TranscodeKind;
use crate::services::library_storage::{TOOL_PROTOCOL_WHITELIST, is_tool_url};

/// Playlist filename written into every session's output directory.
pub const PLAYLIST_FILENAME: &str = "playlist.m3u8";

/// `ffmpeg -hls_segment_filename` pattern (relative segment naming), used
/// under an output directory that is unique per session.
pub const SEGMENT_FILENAME_PATTERN: &str = "seg_%03d.ts";

/// Length of a transcoded segment, in seconds. Key frames are forced at multiples of this.
pub const SEGMENT_SECONDS: u32 = 6;

/// The playlist `ffmpeg` keeps for itself in an on-demand session. Nothing reads it: clients get
/// [`vod_playlist`], which already lists the whole file.
const ENCODER_PLAYLIST_FILENAME: &str = "encoder.m3u8";

/// Check whether the configured `ffmpeg` binary is invocable. Copies the
/// shape of `LibraryScanService::check_ffprobe_available` exactly: a
/// `-version` call, `Ok(status_success)` -> true, anything else -> false with
/// a `warn!` including stderr or the spawn error so an operator can see why
/// HLS transcoding is unavailable without the server refusing to start.
pub async fn ffmpeg_available(ffmpeg_path: &str) -> bool {
    match Command::new(ffmpeg_path).arg("-version").output().await {
        Ok(output) if output.status.success() => true,
        Ok(output) => {
            let stderr = String::from_utf8_lossy(&output.stderr);
            warn!(
                status = ?output.status.code(),
                stderr = %stderr,
                "ffmpeg startup check failed: command returned non-zero status"
            );
            false
        }
        Err(e) => {
            warn!(
                error = %e,
                "ffmpeg startup check failed: command not executable or not found"
            );
            false
        }
    }
}

/// Transcoded audio is mixed down to stereo (mono stays mono). Surround folded down by the
/// player is not safe: some TVs' WebView plays 5.1 AAC by keeping only front left and right, which
/// drops the centre channel and with it nearly all dialogue (music and effects only). ffmpeg's
/// downmix folds the centre and surrounds into both sides. It also keeps the output in a layout AAC
/// has a standard code for: a file's 5.1(side), the usual layout of E-AC-3 and AC-3, would otherwise
/// make ffmpeg describe the channels in a way browsers can't append. Direct play still passes a
/// file's own surround track to players that can decode it.
const AAC_CHANNEL_LAYOUTS: &str = "aformat=channel_layouts=stereo|mono";

/// Full path to the playlist file inside a session's output directory.
pub fn playlist_path(output_dir: &Path) -> PathBuf {
    output_dir.join(PLAYLIST_FILENAME)
}

/// Full path (with the `%03d` pattern) ffmpeg should write segments to.
pub fn segment_filename_pattern(output_dir: &Path) -> PathBuf {
    output_dir.join(SEGMENT_FILENAME_PATTERN)
}

/// Build the argument vector for a stream-copy HLS remux. Pulled out as a
/// pure function (no process spawn) so the exact arguments are unit-testable
/// without running `ffmpeg`.
pub fn build_remux_args(input: &Path, output_dir: &Path) -> Vec<String> {
    vec![
        "-y".to_string(),
        "-i".to_string(),
        input.to_string_lossy().into_owned(),
        "-c".to_string(),
        "copy".to_string(),
        "-f".to_string(),
        "hls".to_string(),
        "-hls_time".to_string(),
        "6".to_string(),
        // Publish segments during encoding; VOD withholds the playlist until EOF.
        "-hls_playlist_type".to_string(),
        "event".to_string(),
        "-hls_segment_filename".to_string(),
        segment_filename_pattern(output_dir)
            .to_string_lossy()
            .into_owned(),
        playlist_path(output_dir).to_string_lossy().into_owned(),
    ]
}

/// Build the argument vector for a full re-encode to H.264/AAC HLS.
pub fn build_transcode_args(input: &Path, output_dir: &Path) -> Vec<String> {
    vec![
        "-y".to_string(),
        "-i".to_string(),
        input.to_string_lossy().into_owned(),
        "-threads".to_string(),
        "2".to_string(),
        "-c:v".to_string(),
        "libx264".to_string(),
        "-pix_fmt".to_string(),
        "yuv420p".to_string(),
        "-force_key_frames".to_string(),
        "expr:gte(t,n_forced*6)".to_string(),
        "-preset".to_string(),
        "veryfast".to_string(),
        "-sn".to_string(),
        "-dn".to_string(),
        "-af".to_string(),
        AAC_CHANNEL_LAYOUTS.to_string(),
        "-c:a".to_string(),
        "aac".to_string(),
        "-f".to_string(),
        "hls".to_string(),
        "-hls_time".to_string(),
        "6".to_string(),
        // Publish segments during encoding; VOD withholds the playlist until EOF.
        "-hls_playlist_type".to_string(),
        "event".to_string(),
        "-hls_segment_filename".to_string(),
        segment_filename_pattern(output_dir)
            .to_string_lossy()
            .into_owned(),
        playlist_path(output_dir).to_string_lossy().into_owned(),
    ]
}

/// [`build_transcode_args`] whose video stays within `limit`.
pub fn build_limited_transcode_args(
    input: &Path,
    output_dir: &Path,
    limit: Option<&OutputLimit>,
) -> Vec<String> {
    let mut args = build_transcode_args(input, output_dir);
    if let Some(limit) = limit
        && let Some(at) = args.iter().position(|arg| arg == "-c:a")
    {
        let mut extra = vec!["-vf".to_owned(), limit.scale_filter()];
        extra.extend(limit.rate_args());
        args.splice(at..at, extra);
    }
    args
}

/// Build the argument vector for an audio-only conversion: the video stream is copied
/// untouched and only the audio is encoded to AAC (Q162). Packaged start to finish like a
/// remux, because copied video can only be cut at the source's own key frames.
pub fn build_audio_transcode_args(
    input: &Path,
    output_dir: &Path,
    audio_stream: Option<i32>,
) -> Vec<String> {
    let mut args: Vec<String> = ["-y", "-i"].map(str::to_owned).to_vec();
    args.push(input.to_string_lossy().into_owned());
    args.extend([
        "-map".to_owned(),
        "0:v:0".to_owned(),
        "-map".to_owned(),
        match audio_stream {
            Some(index) => format!("0:{index}"),
            None => "0:a:0?".to_owned(),
        },
    ]);
    args.extend(
        [
            "-c:v",
            "copy",
            // Subtitles are served by their own route; data streams have no place in MPEG-TS.
            "-sn",
            "-dn",
            "-af",
            AAC_CHANNEL_LAYOUTS,
            "-c:a",
            "aac",
            "-f",
            "hls",
            "-hls_time",
            "6",
            // Publish segments during encoding; VOD withholds the playlist until EOF.
            "-hls_playlist_type",
            "event",
            "-hls_segment_filename",
        ]
        .map(str::to_owned),
    );
    args.push(
        segment_filename_pattern(output_dir)
            .to_string_lossy()
            .into_owned(),
    );
    args.push(playlist_path(output_dir).to_string_lossy().into_owned());
    args
}

/// Arguments for a variant packaged start to finish (no known length, or a stream copy).
/// The selected audio is the authorized absolute stream index; subtitles must be delivered
/// separately rather than accidentally mapped into MPEG-TS.
pub fn build_packaged_args(
    kind: TranscodeKind,
    input: &Path,
    output_dir: &Path,
    audio_stream: Option<i32>,
) -> Result<Vec<String>> {
    build_packaged_args_limited(kind, input, output_dir, audio_stream, None)
}

/// [`build_packaged_args`] whose transcoded video stays within `limit` (a Cast quality ceiling).
/// Remux and audio-only stream copies ignore `limit`.
pub fn build_packaged_args_limited(
    kind: TranscodeKind,
    input: &Path,
    output_dir: &Path,
    audio_stream: Option<i32>,
    limit: Option<&OutputLimit>,
) -> Result<Vec<String>> {
    anyhow::ensure!(
        audio_stream.is_none_or(|index| index >= 0),
        "negative audio stream index"
    );
    let mut args = match kind {
        TranscodeKind::Remux => build_remux_args(input, output_dir),
        TranscodeKind::Transcode => build_limited_transcode_args(input, output_dir, limit),
        TranscodeKind::AudioTranscode => {
            return Ok(build_audio_transcode_args(input, output_dir, audio_stream));
        }
    };
    // Keep legacy default selection unchanged; explicit selection maps one video
    // (if present) and precisely the authorized absolute audio index.
    if let Some(index) = audio_stream {
        args.splice(
            3..3,
            [
                "-map".to_owned(),
                "0:v:0?".to_owned(),
                "-map".to_owned(),
                format!("0:{index}"),
                "-sn".to_owned(),
                "-dn".to_owned(),
            ],
        );
    }
    Ok(args)
}

/// What a packaged variant falls back to when its first `ffmpeg` run fails before writing a
/// playlist: a full software re-encode, which plays whatever the stream copy tripped on.
pub fn packaged_fallback(kind: TranscodeKind) -> Option<TranscodeKind> {
    match kind {
        TranscodeKind::Remux | TranscodeKind::AudioTranscode => Some(TranscodeKind::Transcode),
        TranscodeKind::Transcode => None,
    }
}
/// How many segments a file of this length has.
pub fn segment_count(duration_seconds: u32) -> u32 {
    duration_seconds.div_ceil(SEGMENT_SECONDS)
}

/// The whole file as a finished playlist, before any of it has been encoded. Players then know
/// its real length and can seek anywhere in it, and asking for a segment is what encodes it.
pub fn vod_playlist(duration_seconds: u32) -> String {
    let count = segment_count(duration_seconds);
    let mut playlist = format!(
        "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:{}\n#EXT-X-MEDIA-SEQUENCE:0\n#EXT-X-PLAYLIST-TYPE:VOD\n",
        SEGMENT_SECONDS + 1
    );
    for segment in 0..count {
        let remaining = duration_seconds - segment * SEGMENT_SECONDS;
        playlist.push_str(&format!(
            "#EXTINF:{}.000000,\nseg_{segment:03}.ts\n",
            remaining.min(SEGMENT_SECONDS)
        ));
    }
    playlist.push_str("#EXT-X-ENDLIST\n");
    playlist
}

/// A picture subtitle drawn into the video (Q120): PGS, VobSub and DVB subtitles cannot be
/// sent to a browser as text, so a variant with them burned in is encoded instead.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum BurnIn {
    /// A subtitle stream of the file itself, by its absolute ffprobe index.
    Stream(i32),
    /// A VobSub sidecar on this machine, by its `.idx` (ffmpeg finds the `.sub` beside it).
    VobSub(PathBuf),
}

impl BurnIn {
    /// Names the variant in a session key.
    pub fn key(&self) -> String {
        match self {
            Self::Stream(index) => format!("stream:{index}"),
            Self::VobSub(path) => format!("vobsub:{}", path.display()),
        }
    }
}

/// How far before a seek point a burned-in subtitle is read, in seconds, so a picture that is
/// already showing there is drawn too. A picture shown for longer than this before the seek
/// point is lost until the next one, as before; reading further would cost more reading of the
/// source on every seek.
pub const BURN_LOOKBACK_SECONDS: u32 = 10;

/// The subtitle lookback of a run starting at `start_segment`: none at the very start.
pub fn burn_lookback(start_segment: u32) -> u32 {
    (start_segment * SEGMENT_SECONDS).min(BURN_LOOKBACK_SECONDS)
}

/// A subtitle burned into a file whose length is unknown (missing or zero in the catalogue):
/// the whole file is encoded start to finish into a growing playlist, like a packaged variant,
/// because an on-demand playlist must list every segment up front (Q164). The playlist ends
/// with `#EXT-X-ENDLIST` when ffmpeg reaches the end of the file.
pub fn build_packaged_burn_args(
    input: &Path,
    output_dir: &Path,
    audio_stream: Option<i32>,
    burn: &BurnIn,
    limit: Option<&OutputLimit>,
) -> Vec<String> {
    let mut args = build_on_demand_encode_args(
        input,
        output_dir,
        &OnDemandEncode {
            start_segment: 0,
            audio_stream,
            audio_only: false,
            burn: Some(burn),
            limit,
            encoder: &VideoEncoder::Software,
        },
    );
    // Written where the playlist route reads it, as an event playlist that grows.
    if let Some(last) = args.last_mut() {
        *last = playlist_path(output_dir).to_string_lossy().into_owned();
    }
    if let Some(at) = args.iter().position(|arg| arg == "-hls_segment_filename") {
        args.splice(
            at..at,
            ["-hls_playlist_type".to_owned(), "event".to_owned()],
        );
    }
    args
}

/// Start [`build_packaged_burn_args`].
pub fn spawn_packaged_burn(
    ffmpeg_path: &str,
    input: &Path,
    output_dir: &Path,
    session_id: &str,
    audio_stream: Option<i32>,
    burn: &BurnIn,
    limit: Option<&OutputLimit>,
) -> Result<Child> {
    let args = build_packaged_burn_args(input, output_dir, audio_stream, burn, limit);
    spawn_ffmpeg(ffmpeg_path, &args, session_id)
}

/// Re-encode from `start_segment` to the end of the file. The output keeps the file's own
/// timeline, so a segment is the same wherever the encoder started: a later seek can reuse it.
pub fn build_on_demand_transcode_args(
    input: &Path,
    output_dir: &Path,
    start_segment: u32,
    audio_stream: Option<i32>,
    audio_only: bool,
) -> Vec<String> {
    build_on_demand_transcode_args_with_burn(
        input,
        output_dir,
        start_segment,
        audio_stream,
        audio_only,
        None,
    )
}

/// A ceiling on an encode's picture height and video bitrate: a Cast receiver's
/// quality limit (#85). Smaller sources keep their size.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OutputLimit {
    pub max_height: u32,
    pub max_video_kbps: u32,
}

impl OutputLimit {
    /// Names the variant in a session key.
    pub fn key(&self) -> String {
        format!("limit:{}p:{}k", self.max_height, self.max_video_kbps)
    }

    /// Scale down (never up) to the height, keeping an even width.
    fn scale_filter(&self) -> String {
        format!("scale=-2:'min(ih,{})'", self.max_height)
    }

    fn rate_args(&self) -> [String; 4] {
        [
            "-maxrate".to_owned(),
            format!("{}k", self.max_video_kbps),
            "-bufsize".to_owned(),
            format!("{}k", self.max_video_kbps.saturating_mul(2)),
        ]
    }
}

/// [`build_on_demand_transcode_args`], optionally with a picture subtitle burned in. The
/// subtitle input is seeked like the video, so its pictures stay on the file's timeline.
pub fn build_on_demand_transcode_args_with_burn(
    input: &Path,
    output_dir: &Path,
    start_segment: u32,
    audio_stream: Option<i32>,
    audio_only: bool,
    burn: Option<&BurnIn>,
) -> Vec<String> {
    build_on_demand_transcode_args_limited(
        input,
        output_dir,
        start_segment,
        audio_stream,
        audio_only,
        burn,
        None,
    )
}

/// [`build_on_demand_transcode_args_with_burn`] whose video stays within `limit` (software).
pub fn build_on_demand_transcode_args_limited(
    input: &Path,
    output_dir: &Path,
    start_segment: u32,
    audio_stream: Option<i32>,
    audio_only: bool,
    burn: Option<&BurnIn>,
    limit: Option<&OutputLimit>,
) -> Vec<String> {
    build_on_demand_encode_args(
        input,
        output_dir,
        &OnDemandEncode {
            start_segment,
            audio_stream,
            audio_only,
            burn,
            encoder: &VideoEncoder::Software,
            limit,
        },
    )
}

/// One on-demand encoder run.
#[derive(Debug, Clone, Copy)]
pub struct OnDemandEncode<'a> {
    pub start_segment: u32,
    pub audio_stream: Option<i32>,
    pub audio_only: bool,
    pub burn: Option<&'a BurnIn>,
    /// Software or a hardware encoder; decoding is always software.
    pub encoder: &'a VideoEncoder,
    /// Optional Cast receiver height/bitrate ceiling (#85).
    pub limit: Option<&'a OutputLimit>,
}

/// [`build_on_demand_transcode_args_with_burn`] with the video encoder and output limit chosen.
pub fn build_on_demand_encode_args(
    input: &Path,
    output_dir: &Path,
    run: &OnDemandEncode<'_>,
) -> Vec<String> {
    let OnDemandEncode {
        start_segment,
        audio_stream,
        audio_only,
        burn,
        encoder,
        limit,
    } = *run;
    let limit = limit.filter(|_| !audio_only);
    let offset = (start_segment * SEGMENT_SECONDS).to_string();
    let mut args: Vec<String> = vec!["-y".to_owned()];
    if !audio_only {
        args.extend(encoder.device_args());
    }
    args.extend(["-ss", &offset, "-i"].map(str::to_owned));
    args.push(input.to_string_lossy().into_owned());
    let burn = burn.filter(|_| !audio_only);
    let upload = encoder.upload_filter().filter(|_| !audio_only);
    // Seeking drops a subtitle picture that began before the seek point, so the subtitle is
    // read from a little earlier (Q164). Its own input starts `lookback` seconds sooner and the
    // picture is shifted by as much for the overlay, so both stay on the file's timeline.
    let lookback = burn_lookback(start_segment);
    let subtitle_from = (start_segment * SEGMENT_SECONDS - lookback).to_string();
    match burn {
        Some(BurnIn::VobSub(index_file)) => {
            args.extend(["-ss".to_owned(), subtitle_from, "-i".to_owned()]);
            args.push(index_file.to_string_lossy().into_owned());
        }
        Some(BurnIn::Stream(_)) if lookback > 0 => {
            args.extend(["-ss".to_owned(), subtitle_from, "-i".to_owned()]);
            args.push(input.to_string_lossy().into_owned());
        }
        _ => {}
    }
    if let Some(burn) = burn {
        let subtitle = match burn {
            BurnIn::Stream(index) if lookback > 0 => format!("[1:{index}]"),
            BurnIn::Stream(index) => format!("[0:{index}]"),
            BurnIn::VobSub(_) => "[1:s:0]".to_owned(),
        };
        // `eof_action=pass` keeps the picture going after the last subtitle.
        // Scale on software frames before any VAAPI upload.
        let scale = limit
            .map(|limit| format!(",{}", limit.scale_filter()))
            .unwrap_or_default();
        let upload = upload
            .map(|filter| format!(",{filter}"))
            .unwrap_or_default();
        let graph = if lookback > 0 {
            format!(
                "[0:v:0]setpts=PTS+{lookback}/TB[picture];[picture]{subtitle}overlay=eof_action=pass,setpts=PTS-{lookback}/TB{scale}{upload}[burned]"
            )
        } else {
            format!("[0:v:0]{subtitle}overlay=eof_action=pass{scale}{upload}[burned]")
        };
        args.extend([
            "-filter_complex".to_owned(),
            graph,
            "-map".to_owned(),
            "[burned]".to_owned(),
            "-map".to_owned(),
            match audio_stream {
                Some(index) => format!("0:{index}"),
                None => "0:a:0?".to_owned(),
            },
        ]);
    } else if let Some(index) = audio_stream {
        args.extend([
            "-map".to_owned(),
            "0:v:0?".to_owned(),
            "-map".to_owned(),
            format!("0:{index}"),
        ]);
    }
    let forced_key_frames = format!("expr:gte(t,n_forced*{SEGMENT_SECONDS})");
    let segment_seconds = SEGMENT_SECONDS.to_string();
    let start_number = start_segment.to_string();
    if audio_only {
        // An audiobook's "video" is its cover. Stereo is what every browser's AAC decoder plays.
        args.extend(["-vn", "-sn", "-dn", "-ac", "2"].map(str::to_owned));
    } else {
        if burn.is_none() {
            let mut filters = Vec::new();
            if let Some(limit) = limit {
                filters.push(limit.scale_filter());
            }
            if let Some(filter) = upload {
                filters.push(filter.to_owned());
            }
            if !filters.is_empty() {
                args.extend(["-vf".to_owned(), filters.join(",")]);
            }
        }
        args.extend(
            encoder.codec_args_limited(&forced_key_frames, limit.map(|l| l.max_video_kbps)),
        );
        if encoder.accel().is_none()
            && let Some(limit) = limit
        {
            args.extend(limit.rate_args());
        }
        args.extend(
            [
                // Subtitles are served by their own route. Converting them here wastes work, and
                // an image format would stop the encoder.
                "-sn",
                "-dn",
                "-af",
                AAC_CHANNEL_LAYOUTS,
            ]
            .map(str::to_owned),
        );
    }
    args.extend(
        [
            "-c:a",
            "aac",
            "-output_ts_offset",
            &offset,
            "-start_number",
            &start_number,
            "-f",
            "hls",
            "-hls_time",
            &segment_seconds,
            "-hls_list_size",
            "0",
            // A segment appears only once it's complete, so its existence means it can be served.
            "-hls_flags",
            "temp_file",
            "-hls_segment_filename",
        ]
        .map(str::to_owned),
    );
    args.push(
        segment_filename_pattern(output_dir)
            .to_string_lossy()
            .into_owned(),
    );
    args.push(
        output_dir
            .join(ENCODER_PLAYLIST_FILENAME)
            .to_string_lossy()
            .into_owned(),
    );
    args
}

/// Start an on-demand encoder at `start_segment`.
#[allow(clippy::too_many_arguments)]
pub fn spawn_on_demand_transcode(
    ffmpeg_path: &str,
    input: &Path,
    output_dir: &Path,
    session_id: &str,
    run: &OnDemandEncode<'_>,
) -> Result<Child> {
    let args = build_on_demand_encode_args(input, output_dir, run);
    spawn_ffmpeg(ffmpeg_path, &args, session_id)
}

/// Spawn `ffmpeg` with the given argument vector. `stdout`/`stderr` are
/// discarded (`Stdio::null()`) rather than piped: ffmpeg writes a continuous
/// stream of progress lines to stderr, and an unread piped fd would fill its
/// OS buffer and deadlock the child once ffmpeg blocks on a full pipe. No
/// `.unwrap()` on any `Child` operation here or in callers (`panic = "abort"`
/// makes an unwrap-on-child-op a full server crash, not just a lost session).
/// `kill_on_drop(true)` is a last-resort safety net if a `Child` handle is
/// ever dropped without an explicit kill (normal shutdown/reap paths always
/// kill explicitly first).
fn spawn_ffmpeg(ffmpeg_path: &str, args: &[String], session_id: &str) -> Result<Child> {
    // An input read through a tool URL (a file on a share) needs the http protocol allowed.
    let whitelist: &[&str] = if args.iter().any(|arg| is_tool_url(arg)) {
        &["-protocol_whitelist", TOOL_PROTOCOL_WHITELIST]
    } else {
        &[]
    };
    Command::new(ffmpeg_path)
        .args(whitelist)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .with_context(|| format!("failed to spawn ffmpeg for HLS session {session_id}"))
}

/// Start a stream-copy HLS remux: `ffmpeg -i {input} -c copy -f hls
/// -hls_time 6 -hls_playlist_type event -hls_segment_filename {out}/seg_%03d.ts
/// {out}/playlist.m3u8`. The primary transcode path — covers incompatible
/// container / compatible codec, the common case.
pub fn spawn_hls_remux(
    ffmpeg_path: &str,
    input: &Path,
    output_dir: &Path,
    session_id: &str,
) -> Result<Child> {
    let args = build_remux_args(input, output_dir);
    spawn_ffmpeg(ffmpeg_path, &args, session_id)
}

/// Start a full re-encode HLS transcode (`-c:v libx264 -c:a aac`) for the
/// incompatible-codec case (HEVC/Dolby Vision). Secondary path per
/// `docs/tier1-features-plan.md` §4 — remux is sequenced first.
pub fn spawn_hls_transcode(
    ffmpeg_path: &str,
    input: &Path,
    output_dir: &Path,
    session_id: &str,
) -> Result<Child> {
    let args = build_transcode_args(input, output_dir);
    spawn_ffmpeg(ffmpeg_path, &args, session_id)
}

/// Start a packaged (start-to-finish) variant; see [`build_packaged_args_limited`].
pub fn spawn_hls_with_audio(
    ffmpeg_path: &str,
    input: &Path,
    output_dir: &Path,
    session_id: &str,
    kind: TranscodeKind,
    audio_stream: Option<i32>,
    limit: Option<&OutputLimit>,
) -> Result<Child> {
    let args = build_packaged_args_limited(kind, input, output_dir, audio_stream, limit)
        .with_context(|| format!("invalid HLS variant for session {session_id}"))?;
    spawn_ffmpeg(ffmpeg_path, &args, session_id)
}

/// Build arguments for a progressive DLNA remux piped to stdout (MPEG-TS for
/// video, MP3 for audio-only). Avoids unbounded HLS cache writes for DLNA.
pub fn build_dlna_progressive_remux_args(
    input: &Path,
    audio_only: bool,
    start_seconds: Option<f64>,
) -> Vec<String> {
    let mut args = vec!["-nostdin".to_owned(), "-v".to_owned(), "error".to_owned()];
    if let Some(start) = start_seconds.filter(|s| s.is_finite() && *s > 0.0) {
        args.extend(["-ss".to_owned(), format!("{start:.3}")]);
    }
    args.extend(["-i".to_owned(), input.to_string_lossy().into_owned()]);
    if audio_only {
        args.extend(
            ["-vn", "-sn", "-dn", "-c:a", "copy", "-f", "mp3", "pipe:1"].map(str::to_owned),
        );
    } else {
        args.extend(["-sn", "-dn", "-c", "copy", "-f", "mpegts", "pipe:1"].map(str::to_owned));
    }
    args
}

/// Build arguments for a progressive DLNA transcode piped to stdout (H.264/AAC
/// MPEG-TS for video respecting `limit`, or stereo MP3 for audio-only).
pub fn build_dlna_progressive_transcode_args(
    input: &Path,
    audio_only: bool,
    start_seconds: Option<f64>,
    limit: Option<&OutputLimit>,
) -> Vec<String> {
    let mut args = vec!["-nostdin".to_owned(), "-v".to_owned(), "error".to_owned()];
    if let Some(start) = start_seconds.filter(|s| s.is_finite() && *s > 0.0) {
        args.extend(["-ss".to_owned(), format!("{start:.3}")]);
    }
    args.extend(["-i".to_owned(), input.to_string_lossy().into_owned()]);
    if audio_only {
        args.extend(
            [
                "-vn",
                "-sn",
                "-dn",
                "-ac",
                "2",
                "-c:a",
                "libmp3lame",
                "-b:a",
                "192k",
                "-f",
                "mp3",
                "pipe:1",
            ]
            .map(str::to_owned),
        );
    } else {
        args.extend(
            [
                "-threads", "2", "-c:v", "libx264", "-pix_fmt", "yuv420p", "-preset", "veryfast",
                "-sn", "-dn",
            ]
            .map(str::to_owned),
        );
        if let Some(limit) = limit {
            args.extend(["-vf".to_owned(), limit.scale_filter()]);
            args.extend(limit.rate_args());
        }
        args.extend(
            [
                "-af",
                AAC_CHANNEL_LAYOUTS,
                "-c:a",
                "aac",
                "-f",
                "mpegts",
                "pipe:1",
            ]
            .map(str::to_owned),
        );
    }
    args
}

/// Build arguments for a progressive DLNA audio-only conversion piped to stdout
/// (copied video + stereo AAC MPEG-TS for video, or stereo MP3 for audio-only).
pub fn build_dlna_progressive_audio_transcode_args(
    input: &Path,
    audio_only: bool,
    start_seconds: Option<f64>,
) -> Vec<String> {
    if audio_only {
        return build_dlna_progressive_transcode_args(input, true, start_seconds, None);
    }
    let mut args = vec!["-nostdin".to_owned(), "-v".to_owned(), "error".to_owned()];
    if let Some(start) = start_seconds.filter(|s| s.is_finite() && *s > 0.0) {
        args.extend(["-ss".to_owned(), format!("{start:.3}")]);
    }
    args.extend(["-i".to_owned(), input.to_string_lossy().into_owned()]);
    args.extend(
        [
            "-c:v",
            "copy",
            "-sn",
            "-dn",
            "-af",
            AAC_CHANNEL_LAYOUTS,
            "-c:a",
            "aac",
            "-f",
            "mpegts",
            "pipe:1",
        ]
        .map(str::to_owned),
    );
    args
}

/// Spawn a progressive DLNA remux/transcode child whose output streams on stdout.
/// Caller must retain the returned `Child` until streaming finishes so
/// `kill_on_drop(true)` reaps `ffmpeg` on client disconnect.
pub fn spawn_dlna_progressive(
    ffmpeg_path: &str,
    input: &Path,
    kind: TranscodeKind,
    audio_only: bool,
    start_seconds: Option<f64>,
    limit: Option<&OutputLimit>,
) -> Result<(Child, tokio::process::ChildStdout)> {
    let args = match kind {
        TranscodeKind::Remux => build_dlna_progressive_remux_args(input, audio_only, start_seconds),
        TranscodeKind::Transcode => {
            build_dlna_progressive_transcode_args(input, audio_only, start_seconds, limit)
        }
        TranscodeKind::AudioTranscode => {
            build_dlna_progressive_audio_transcode_args(input, audio_only, start_seconds)
        }
    };
    let whitelist: &[&str] = if args.iter().any(|arg| is_tool_url(arg)) {
        &["-protocol_whitelist", TOOL_PROTOCOL_WHITELIST]
    } else {
        &[]
    };
    let mut child = Command::new(ffmpeg_path)
        .args(whitelist)
        .args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .with_context(|| {
            format!(
                "failed to spawn progressive DLNA ffmpeg for {}",
                input.display()
            )
        })?;
    let stdout = child
        .stdout
        .take()
        .context("progressive DLNA ffmpeg stdout pipe missing")?;
    Ok((child, stdout))
}

/// Hard allocation/output cap, including for embedded subtitles in large files.
pub const MAX_SUBTITLE_BYTES: u64 = 8 * 1024 * 1024;

#[derive(Debug)]
pub enum SubtitleError {
    Busy,
    Unavailable,
    Timeout,
    TooLarge,
    Conversion,
}

/// Read stdout incrementally under a hard cap. Never use `output()` here:
/// malformed/large input must not allocate an unbounded subtitle response.
/// `input_format` forces the sidecar demuxer so a disguised playlist cannot
/// cause ffmpeg to open additional local or remote sources.
pub async fn subtitle_webvtt(
    ffmpeg_path: &str,
    input: &Path,
    stream_index: Option<i32>,
    input_format: Option<&str>,
) -> std::result::Result<Vec<u8>, SubtitleError> {
    let mut command = Command::new(ffmpeg_path);
    // Local input may only be a file or a pipe; a file on a share arrives as a loopback URL.
    let whitelist = if is_tool_url(&input.to_string_lossy()) {
        TOOL_PROTOCOL_WHITELIST
    } else {
        "file,pipe"
    };
    command.args([
        "-nostdin",
        "-v",
        "error",
        "-threads",
        "1",
        "-protocol_whitelist",
        whitelist,
    ]);
    if let Some(format) = input_format {
        command.args(["-f", format]);
    }
    command.arg("-i").arg(input);
    let mapping = match stream_index {
        Some(index) if index >= 0 => format!("0:{index}"),
        Some(_) => return Err(SubtitleError::Conversion),
        None => "0:s:0".to_owned(),
    };
    let mut child = command
        .args(["-map", &mapping, "-c:s", "webvtt", "-f", "webvtt", "pipe:1"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .map_err(|error| {
            warn!(input_path = %input.display(), %error, "Failed to spawn subtitle conversion");
            SubtitleError::Unavailable
        })?;
    let stdout = child.stdout.take().ok_or(SubtitleError::Conversion)?;
    let result = tokio::time::timeout(Duration::from_secs(20), async {
        let mut bytes = Vec::new();
        stdout
            .take(MAX_SUBTITLE_BYTES + 1)
            .read_to_end(&mut bytes)
            .await
            .map_err(|_| SubtitleError::Conversion)?;
        if bytes.len() as u64 > MAX_SUBTITLE_BYTES {
            return Err(SubtitleError::TooLarge);
        }
        let status = child.wait().await.map_err(|_| SubtitleError::Conversion)?;
        if !status.success() || !bytes.starts_with(b"WEBVTT") {
            return Err(SubtitleError::Conversion);
        }
        Ok(bytes)
    })
    .await
    .unwrap_or(Err(SubtitleError::Timeout));
    if result.is_err() {
        let _ = child.start_kill();
        let _ = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
    }
    result
}

#[cfg(test)]
mod tests {
    #[test]
    fn output_limit_scales_down_and_caps_the_video_bitrate() {
        let limit = OutputLimit {
            max_height: 720,
            max_video_kbps: 4000,
        };
        let joined = build_on_demand_transcode_args_limited(
            Path::new("/in.mkv"),
            Path::new("/out"),
            0,
            None,
            false,
            None,
            Some(&limit),
        )
        .join(" ");
        assert!(joined.contains("-vf scale=-2:'min(ih,720)'"), "{joined}");
        assert!(joined.contains("-maxrate 4000k -bufsize 8000k"), "{joined}");
        let burned = build_on_demand_transcode_args_limited(
            Path::new("/in.mkv"),
            Path::new("/out"),
            0,
            None,
            false,
            Some(&BurnIn::Stream(4)),
            Some(&limit),
        )
        .join(" ");
        assert!(
            burned.contains("overlay=eof_action=pass,scale=-2:'min(ih,720)'[burned]"),
            "{burned}"
        );
        assert!(!burned.contains("-vf"), "{burned}");
        // Sound alone has no picture to limit.
        let audio = build_on_demand_transcode_args_limited(
            Path::new("/in.m4b"),
            Path::new("/out"),
            0,
            None,
            true,
            None,
            Some(&limit),
        )
        .join(" ");
        assert!(
            !audio.contains("maxrate") && !audio.contains("scale="),
            "{audio}"
        );
        // Without a limit nothing changes.
        let plain =
            build_on_demand_transcode_args(Path::new("/in.mkv"), Path::new("/out"), 0, None, false)
                .join(" ");
        assert!(
            !plain.contains("maxrate") && !plain.contains("-vf"),
            "{plain}"
        );
        assert_eq!(limit.key(), "limit:720p:4000k");
        let full =
            build_limited_transcode_args(Path::new("/in.mkv"), Path::new("/out"), Some(&limit))
                .join(" ");
        assert!(
            full.contains("-vf scale=-2:'min(ih,720)' -maxrate 4000k -bufsize 8000k -c:a aac"),
            "{full}"
        );
    }

    #[test]
    fn dlna_progressive_remux_and_transcode_args_cover_video_audio_seek_and_limits() {
        let remux = build_dlna_progressive_remux_args(Path::new("/in.mkv"), false, Some(45.5));
        let remux_joined = remux.join(" ");
        assert!(
            remux_joined.contains("-ss 45.500 -i /in.mkv"),
            "{remux_joined}"
        );
        assert!(
            remux_joined.contains("-c copy -f mpegts pipe:1"),
            "{remux_joined}"
        );

        let limit = OutputLimit {
            max_height: 720,
            max_video_kbps: 6000,
        };
        let video_tx = build_dlna_progressive_transcode_args(
            Path::new("/in.mkv"),
            false,
            Some(12.0),
            Some(&limit),
        )
        .join(" ");
        assert!(video_tx.contains("-ss 12.000 -i /in.mkv"), "{video_tx}");
        assert!(video_tx.contains("-c:v libx264"), "{video_tx}");
        assert!(
            video_tx.contains("-vf scale=-2:'min(ih,720)'"),
            "{video_tx}"
        );
        assert!(
            video_tx.contains("-maxrate 6000k -bufsize 12000k"),
            "{video_tx}"
        );
        assert!(video_tx.contains("-f mpegts pipe:1"), "{video_tx}");

        let audio_tx =
            build_dlna_progressive_transcode_args(Path::new("/in.flac"), true, None, Some(&limit))
                .join(" ");
        assert!(
            audio_tx.contains("-vn -sn -dn -ac 2 -c:a libmp3lame"),
            "{audio_tx}"
        );
        assert!(audio_tx.contains("-f mp3 pipe:1"), "{audio_tx}");
        assert!(!audio_tx.contains("scale="), "{audio_tx}");
    }

    #[test]
    fn burn_in_overlays_the_subtitle_and_keeps_the_audio() {
        let args = build_on_demand_transcode_args_with_burn(
            Path::new("/in.mkv"),
            Path::new("/out"),
            2,
            Some(1),
            false,
            Some(&BurnIn::Stream(4)),
        );
        let joined = args.join(" ");
        // From segment 2 (12 s) the subtitle is read from 10 s earlier and shifted back onto
        // the picture, so a picture already showing at 12 s is drawn.
        assert!(joined.starts_with("-y -ss 12 -i /in.mkv -ss 2 -i /in.mkv -filter_complex [0:v:0]setpts=PTS+10/TB[picture];[picture][1:4]overlay=eof_action=pass,setpts=PTS-10/TB[burned] -map [burned] -map 0:1"), "{joined}");
        // Never further back than the start of the file.
        let early = build_on_demand_transcode_args_with_burn(
            Path::new("/in.mkv"),
            Path::new("/out"),
            1,
            None,
            false,
            Some(&BurnIn::Stream(4)),
        )
        .join(" ");
        assert!(early.starts_with("-y -ss 6 -i /in.mkv -ss 0 -i /in.mkv -filter_complex [0:v:0]setpts=PTS+6/TB[picture];[picture][1:4]overlay"), "{early}");
        let vobsub = build_on_demand_transcode_args_with_burn(
            Path::new("/in.mkv"),
            Path::new("/out"),
            0,
            None,
            false,
            Some(&BurnIn::VobSub(PathBuf::from("/m/Film.idx"))),
        )
        .join(" ");
        assert!(vobsub.starts_with("-y -ss 0 -i /in.mkv -ss 0 -i /m/Film.idx -filter_complex [0:v:0][1:s:0]overlay=eof_action=pass[burned] -map [burned] -map 0:a:0?"), "{vobsub}");
        // Still no subtitle stream in the output.
        assert!(vobsub.contains(" -sn "));
        let vobsub_seek = build_on_demand_transcode_args_with_burn(
            Path::new("/in.mkv"),
            Path::new("/out"),
            5,
            None,
            false,
            Some(&BurnIn::VobSub(PathBuf::from("/m/Film.idx"))),
        )
        .join(" ");
        assert!(vobsub_seek.starts_with("-y -ss 30 -i /in.mkv -ss 20 -i /m/Film.idx -filter_complex [0:v:0]setpts=PTS+10/TB[picture];[picture][1:s:0]overlay=eof_action=pass,setpts=PTS-10/TB[burned]"), "{vobsub_seek}");
    }

    #[test]
    fn packaged_subtitle_burn_respects_cast_limits() {
        let limit = OutputLimit {
            max_height: 720,
            max_video_kbps: 4000,
        };
        let args = build_packaged_burn_args(
            Path::new("/in.mkv"),
            Path::new("/out"),
            None,
            &BurnIn::Stream(3),
            Some(&limit),
        );
        let graph = after(&args, "-filter_complex").unwrap();
        assert!(graph.contains("overlay=eof_action=pass,scale=-2:'min(ih,720)'[burned]"));
        assert_eq!(after(&args, "-maxrate").as_deref(), Some("4000k"));
        assert_eq!(after(&args, "-hls_playlist_type").as_deref(), Some("event"));
    }

    #[test]
    fn unknown_length_burn_in_is_packaged_start_to_finish() {
        let args = build_packaged_burn_args(
            Path::new("/in.mkv"),
            Path::new("/out"),
            Some(1),
            &BurnIn::Stream(3),
            None,
        );
        let joined = args.join(" ");
        assert!(joined.starts_with("-y -ss 0 -i /in.mkv -filter_complex [0:v:0][0:3]overlay=eof_action=pass[burned] -map [burned] -map 0:1"), "{joined}");
        assert_eq!(after(&args, "-hls_playlist_type").as_deref(), Some("event"));
        assert_eq!(after(&args, "-start_number").as_deref(), Some("0"));
        assert_eq!(after(&args, "-output_ts_offset").as_deref(), Some("0"));
        assert!(args.contains(&"libx264".to_owned()));
        assert_eq!(
            args.last().map(String::as_str),
            Some(Path::new("/out").join(PLAYLIST_FILENAME).to_str().unwrap())
        );
        assert!(!joined.contains(ENCODER_PLAYLIST_FILENAME));
    }

    use super::*;

    #[test]
    fn vod_playlist_lists_the_whole_file_and_is_closed() {
        let playlist = vod_playlist(14);
        assert!(playlist.contains("#EXT-X-PLAYLIST-TYPE:VOD"));
        assert!(playlist.contains("#EXTINF:6.000000,\nseg_000.ts"));
        assert!(playlist.contains("#EXTINF:6.000000,\nseg_001.ts"));
        // Two seconds left over.
        assert!(playlist.contains("#EXTINF:2.000000,\nseg_002.ts"));
        assert!(playlist.ends_with("#EXT-X-ENDLIST\n"));
        assert_eq!(segment_count(14), 3);
        assert_eq!(segment_count(12), 2);
    }

    /// The value after a flag, for asserting on what an encoder is told.
    fn after(args: &[String], flag: &str) -> Option<String> {
        args.iter()
            .position(|arg| arg == flag)
            .and_then(|index| args.get(index + 1).cloned())
    }

    #[test]
    fn video_transcodes_only_write_aac_layouts_browsers_can_append() {
        let on_demand =
            build_on_demand_transcode_args(Path::new("/in.mkv"), Path::new("/out"), 0, None, false);
        let full = build_transcode_args(Path::new("/in.mkv"), Path::new("/out"));
        for args in [&on_demand, &full] {
            assert_eq!(after(args, "-af").as_deref(), Some(AAC_CHANNEL_LAYOUTS));
            assert!(args.contains(&"-sn".to_string()));
            assert!(args.contains(&"-dn".to_string()));
        }
    }

    #[test]
    fn a_chosen_audio_track_gets_the_same_layouts() {
        let args = build_on_demand_transcode_args(
            Path::new("/in.mkv"),
            Path::new("/out"),
            0,
            Some(2),
            false,
        );
        assert_eq!(after(&args, "-af").as_deref(), Some(AAC_CHANNEL_LAYOUTS));
        assert!(args.contains(&"0:2".to_string()));
    }

    #[test]
    fn an_audiobook_is_not_encoded_as_video() {
        let args =
            build_on_demand_transcode_args(Path::new("/in.m4b"), Path::new("/out"), 10, None, true);
        assert!(args.contains(&"-vn".to_string()));
        assert!(!args.contains(&"libx264".to_string()));
        assert!(args.contains(&"aac".to_string()));
        assert!(args.contains(&"60".to_string()));
    }

    #[test]
    fn on_demand_args_seek_to_the_segment_and_keep_the_file_timeline() {
        let args = build_on_demand_transcode_args(
            Path::new("/in.mkv"),
            Path::new("/out"),
            700,
            Some(2),
            false,
        );
        let after = |flag: &str| args[args.iter().position(|arg| arg == flag).unwrap() + 1].clone();
        assert_eq!(after("-ss"), "4200");
        assert_eq!(after("-output_ts_offset"), "4200");
        assert_eq!(after("-start_number"), "700");
        assert_eq!(after("-hls_flags"), "temp_file");
        // The seek comes before the input, and the selected audio after it.
        let position = |flag: &str| args.iter().position(|arg| arg == flag).unwrap();
        assert!(position("-ss") < position("-i"));
        assert!(position("-i") < position("-map"));
        assert!(args.contains(&"0:2".to_string()));
    }

    #[test]
    fn remux_args_use_stream_copy_and_expected_hls_flags() {
        let input = Path::new("/media/movies/Movie (2020)/movie.mkv");
        let output_dir = Path::new("/data/cache/hls/mf1/sess1");
        let args = build_remux_args(input, output_dir);

        assert_eq!(args[0], "-y");
        assert_eq!(args[1], "-i");
        assert_eq!(args[2], "/media/movies/Movie (2020)/movie.mkv");
        assert_eq!(args[3], "-c");
        assert_eq!(args[4], "copy");
        assert_eq!(args[5], "-f");
        assert_eq!(args[6], "hls");
        assert_eq!(args[7], "-hls_time");
        assert_eq!(args[8], "6");
        assert_eq!(args[9], "-hls_playlist_type");
        assert_eq!(args[10], "event");
        assert_eq!(args[11], "-hls_segment_filename");
        assert_eq!(args[12], "/data/cache/hls/mf1/sess1/seg_%03d.ts");
        assert_eq!(args[13], "/data/cache/hls/mf1/sess1/playlist.m3u8");
        // Never re-encodes in the remux path.
        assert!(!args.contains(&"libx264".to_string()));
    }

    #[test]
    fn transcode_args_reencode_video_and_audio() {
        let input = Path::new("/media/movies/Movie (2020)/movie.mkv");
        let output_dir = Path::new("/data/cache/hls/mf1/sess2");
        let args = build_transcode_args(input, output_dir);

        assert!(args.contains(&"-c:v".to_string()));
        assert!(args.contains(&"libx264".to_string()));
        assert!(args.contains(&"-c:a".to_string()));
        assert!(args.contains(&"aac".to_string()));
        assert!(args.contains(&"-hls_time".to_string()));
        assert_eq!(
            args.last().unwrap(),
            "/data/cache/hls/mf1/sess2/playlist.m3u8"
        );
    }

    #[test]
    fn audio_only_conversion_copies_the_picture_and_encodes_selected_audio() {
        let args = build_audio_transcode_args(Path::new("/in.mkv"), Path::new("/out"), Some(3));
        let joined = args.join(" ");
        assert!(
            joined.starts_with("-y -i /in.mkv -map 0:v:0 -map 0:3 -c:v copy -sn -dn"),
            "{joined}"
        );
        assert_eq!(after(&args, "-c:v").as_deref(), Some("copy"));
        assert_eq!(after(&args, "-c:a").as_deref(), Some("aac"));
        assert_eq!(after(&args, "-af").as_deref(), Some(AAC_CHANNEL_LAYOUTS));
        assert_eq!(after(&args, "-hls_playlist_type").as_deref(), Some("event"));
        assert!(!args.contains(&"libx264".to_string()));
        assert_eq!(args.last().unwrap(), "/out/playlist.m3u8");
        // Without a selection the first audio is taken, if there is one.
        let default = build_audio_transcode_args(Path::new("/in.mkv"), Path::new("/out"), None);
        assert!(default.contains(&"0:a:0?".to_string()));
        assert_eq!(
            build_packaged_args(
                TranscodeKind::AudioTranscode,
                Path::new("/in.mkv"),
                Path::new("/out"),
                Some(3)
            )
            .unwrap(),
            args
        );
    }

    #[test]
    fn packaged_variants_map_the_selected_audio_and_fall_back_to_a_full_encode() {
        let remux = build_packaged_args(
            TranscodeKind::Remux,
            Path::new("/in.mkv"),
            Path::new("/out"),
            Some(2),
        )
        .unwrap();
        assert!(
            remux
                .join(" ")
                .starts_with("-y -i /in.mkv -map 0:v:0? -map 0:2 -sn -dn -c copy")
        );
        assert_eq!(
            build_packaged_args(
                TranscodeKind::Remux,
                Path::new("/in.mkv"),
                Path::new("/out"),
                None
            )
            .unwrap(),
            build_remux_args(Path::new("/in.mkv"), Path::new("/out"))
        );
        assert!(
            build_packaged_args(
                TranscodeKind::Transcode,
                Path::new("/in.mkv"),
                Path::new("/out"),
                Some(-1)
            )
            .is_err()
        );
        assert_eq!(
            packaged_fallback(TranscodeKind::Remux),
            Some(TranscodeKind::Transcode)
        );
        assert_eq!(
            packaged_fallback(TranscodeKind::AudioTranscode),
            Some(TranscodeKind::Transcode)
        );
        // A full encode has nothing cheaper to fall back from.
        assert_eq!(packaged_fallback(TranscodeKind::Transcode), None);
        let fallback = build_packaged_args(
            TranscodeKind::Transcode,
            Path::new("/in.mkv"),
            Path::new("/out"),
            Some(2),
        )
        .unwrap();
        assert!(fallback.contains(&"libx264".to_string()));
        assert!(fallback.contains(&"0:2".to_string()));
    }

    #[test]
    fn on_demand_hardware_runs_keep_seek_timeline_and_audio() {
        use crate::services::transcode::hwaccel::{HwAccel, VideoEncoder};
        let vaapi = VideoEncoder::hardware(HwAccel::Vaapi, Path::new("/dev/dri/renderD128"));
        let run = OnDemandEncode {
            start_segment: 10,
            audio_stream: Some(2),
            audio_only: false,
            burn: None,
            encoder: &vaapi,
            limit: None,
        };
        let args = build_on_demand_encode_args(Path::new("/in.mkv"), Path::new("/out"), &run);
        let joined = args.join(" ");
        // The device is opened before the input; the seek still precedes the input.
        assert!(joined.starts_with("-y -init_hw_device vaapi=librarian_va:/dev/dri/renderD128 -filter_hw_device librarian_va -ss 60 -i /in.mkv -map 0:v:0? -map 0:2 -vf format=nv12,hwupload -c:v h264_vaapi"), "{joined}");
        assert_eq!(after(&args, "-output_ts_offset").as_deref(), Some("60"));
        assert_eq!(after(&args, "-start_number").as_deref(), Some("10"));
        assert_eq!(after(&args, "-af").as_deref(), Some(AAC_CHANNEL_LAYOUTS));
        assert!(!args.contains(&"libx264".to_string()));

        // Burned-in subtitles are uploaded after the overlay, inside the same graph.
        let burn = BurnIn::Stream(4);
        let burned = build_on_demand_encode_args(
            Path::new("/in.mkv"),
            Path::new("/out"),
            &OnDemandEncode {
                burn: Some(&burn),
                ..run
            },
        )
        .join(" ");
        assert!(
            burned.contains(
                "-filter_complex [0:v:0]setpts=PTS+10/TB[picture];[picture][1:4]overlay=eof_action=pass,setpts=PTS-10/TB,format=nv12,hwupload[burned]"
            ),
            "{burned}"
        );
        assert!(!burned.contains("-vf "));

        // Audio-only runs never open a device.
        let audio = build_on_demand_encode_args(
            Path::new("/in.m4b"),
            Path::new("/out"),
            &OnDemandEncode {
                audio_only: true,
                audio_stream: None,
                ..run
            },
        );
        assert!(!audio.contains(&"-init_hw_device".to_string()));
        assert!(!audio.contains(&"h264_vaapi".to_string()));
        assert!(audio.contains(&"-vn".to_string()));

        // Software runs are exactly what they were.
        let software = build_on_demand_encode_args(
            Path::new("/in.mkv"),
            Path::new("/out"),
            &OnDemandEncode {
                encoder: &VideoEncoder::Software,
                ..run
            },
        );
        assert_eq!(
            software,
            build_on_demand_transcode_args(
                Path::new("/in.mkv"),
                Path::new("/out"),
                10,
                Some(2),
                false
            )
        );

        // Cast output limits compose cleanly with VAAPI: software scale before hwupload,
        // single -vf, and capped hardware rate control without duplicate -maxrate/-bufsize.
        let limit = OutputLimit {
            max_height: 720,
            max_video_kbps: 4000,
        };
        let limited_hw = build_on_demand_encode_args(
            Path::new("/in.mkv"),
            Path::new("/out"),
            &OnDemandEncode {
                limit: Some(&limit),
                ..run
            },
        );
        let limited_hw_joined = limited_hw.join(" ");
        assert!(
            limited_hw_joined.contains("-vf scale=-2:'min(ih,720)',format=nv12,hwupload"),
            "{limited_hw_joined}"
        );
        assert_eq!(limited_hw.iter().filter(|a| a.as_str() == "-vf").count(), 1);
        assert_eq!(
            limited_hw
                .iter()
                .filter(|a| a.as_str() == "-maxrate")
                .count(),
            1
        );
        assert!(
            limited_hw_joined.contains("-b:v 4000k -maxrate 4000k -bufsize 8000k"),
            "{limited_hw_joined}"
        );

        // Burn-in + output limit + VAAPI keeps scale after overlay and before hwupload.
        let burned_limited_hw = build_on_demand_encode_args(
            Path::new("/in.mkv"),
            Path::new("/out"),
            &OnDemandEncode {
                burn: Some(&burn),
                limit: Some(&limit),
                ..run
            },
        )
        .join(" ");
        assert!(
            burned_limited_hw.contains(
                "overlay=eof_action=pass,setpts=PTS-10/TB,scale=-2:'min(ih,720)',format=nv12,hwupload[burned]"
            ),
            "{burned_limited_hw}"
        );
        assert!(!burned_limited_hw.contains("-vf "), "{burned_limited_hw}");
    }

    #[test]
    fn playlist_and_segment_paths_are_under_output_dir() {
        let output_dir = Path::new("/tmp/session-x");
        assert_eq!(
            playlist_path(output_dir),
            PathBuf::from("/tmp/session-x/playlist.m3u8")
        );
        assert_eq!(
            segment_filename_pattern(output_dir),
            PathBuf::from("/tmp/session-x/seg_%03d.ts")
        );
    }
}
