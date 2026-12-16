//! Optional hardware video encoders (VAAPI, Quick Sync, NVENC) with software fallback
//! (`docs/design.md` Q158).
//!
//! Hardware is never required. At startup the service asks `ffmpeg` which H.264 encoders it
//! was built with, checks the render node VAAPI and Quick Sync need, and runs each candidate
//! once on a second of generated video with exactly the arguments a real session would use.
//! Only an encoder that passes is ever selected, and only when the preference allows it.
//!
//! Decoding always stays in software: only the encode moves to the device. Any codec ffmpeg
//! can decode can therefore be sent to any hardware encoder, and a device that cannot decode
//! some profile (10-bit HEVC on an older GPU, say) never comes into it.

use std::fmt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use serde::Serialize;
use tokio::process::Command;

/// Default render node for VAAPI and Quick Sync.
pub const DEFAULT_RENDER_DEVICE: &str = "/dev/dri/renderD128";

/// How long one startup probe may take before the encoder counts as unusable.
const PROBE_TIMEOUT: Duration = Duration::from_secs(15);

/// Hardware encodes are rate-limited rather than left to each driver's default, which for
/// Quick Sync is a few hundred kb/s. Generous for 1080p, adequate for 4K.
const HW_VIDEO_BITRATE: &str = "8M";
const HW_VIDEO_BITRATE_KBPS: u32 = 8_000;
const HW_VIDEO_MAXRATE: &str = "12M";
const HW_VIDEO_BUFSIZE: &str = "16M";

/// The name ffmpeg's `-init_hw_device` gives the VAAPI device.
const VAAPI_DEVICE_NAME: &str = "librarian_va";

/// A hardware H.264 encoder family.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum HwAccel {
    Vaapi,
    Qsv,
    Nvenc,
}

impl HwAccel {
    /// Probe order under `auto`: the encoders least likely to misbehave first.
    pub const ALL: [HwAccel; 3] = [HwAccel::Nvenc, HwAccel::Qsv, HwAccel::Vaapi];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Vaapi => "vaapi",
            Self::Qsv => "qsv",
            Self::Nvenc => "nvenc",
        }
    }

    /// The ffmpeg encoder name.
    pub fn encoder(self) -> &'static str {
        match self {
            Self::Vaapi => "h264_vaapi",
            Self::Qsv => "h264_qsv",
            Self::Nvenc => "h264_nvenc",
        }
    }

    /// Whether the encoder needs the DRM render node to exist.
    fn needs_render_device(self) -> bool {
        matches!(self, Self::Vaapi | Self::Qsv)
    }
}

impl fmt::Display for HwAccel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// What the operator asked for (`TRANSCODE_HW_ACCEL`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum HwPreference {
    /// Software only (the default). Hardware is still detected and reported.
    Software,
    /// The first hardware encoder that passes its probe, else software.
    Auto,
    /// This encoder if it passes its probe, else software.
    Only(HwAccel),
}

impl HwPreference {
    /// Parse the `TRANSCODE_HW_ACCEL` value. Unknown values are an error so a typo is not
    /// silently read as "software".
    pub fn parse(value: &str) -> Result<Self, String> {
        match value.trim().to_ascii_lowercase().as_str() {
            "" | "software" | "none" | "off" | "cpu" => Ok(Self::Software),
            "auto" => Ok(Self::Auto),
            "vaapi" => Ok(Self::Only(HwAccel::Vaapi)),
            "qsv" | "quicksync" => Ok(Self::Only(HwAccel::Qsv)),
            "nvenc" | "nvidia" | "cuda" => Ok(Self::Only(HwAccel::Nvenc)),
            other => Err(format!(
                "unknown TRANSCODE_HW_ACCEL value '{other}' (expected software, auto, vaapi, qsv or nvenc)"
            )),
        }
    }

    pub fn label(self) -> String {
        match self {
            Self::Software => "software".to_owned(),
            Self::Auto => "auto".to_owned(),
            Self::Only(accel) => accel.as_str().to_owned(),
        }
    }

    /// The encoders this preference may select, in order.
    fn candidates(self) -> Vec<HwAccel> {
        match self {
            Self::Software => Vec::new(),
            Self::Auto => HwAccel::ALL.to_vec(),
            Self::Only(accel) => vec![accel],
        }
    }
}

/// Hardware settings, read once at startup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HwConfig {
    pub preference: HwPreference,
    /// Render node for VAAPI and Quick Sync.
    pub render_device: PathBuf,
}

impl Default for HwConfig {
    fn default() -> Self {
        Self {
            preference: HwPreference::Software,
            render_device: PathBuf::from(DEFAULT_RENDER_DEVICE),
        }
    }
}

/// The video encoder one ffmpeg run uses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VideoEncoder {
    /// `libx264`, the long-standing default.
    Software,
    /// A hardware encoder, with the render node it opens (VAAPI).
    Hardware {
        accel: HwAccel,
        render_device: PathBuf,
    },
}

impl VideoEncoder {
    pub fn hardware(accel: HwAccel, render_device: &Path) -> Self {
        Self::Hardware {
            accel,
            render_device: render_device.to_path_buf(),
        }
    }

    pub fn accel(&self) -> Option<HwAccel> {
        match self {
            Self::Software => None,
            Self::Hardware { accel, .. } => Some(*accel),
        }
    }

    pub fn label(&self) -> &'static str {
        match self {
            Self::Software => "software",
            Self::Hardware { accel, .. } => accel.as_str(),
        }
    }

    /// Global options that must come before the first `-i`.
    pub fn device_args(&self) -> Vec<String> {
        match self {
            Self::Hardware {
                accel: HwAccel::Vaapi,
                render_device,
            } => vec![
                "-init_hw_device".to_owned(),
                format!("vaapi={VAAPI_DEVICE_NAME}:{}", render_device.display()),
                "-filter_hw_device".to_owned(),
                VAAPI_DEVICE_NAME.to_owned(),
            ],
            _ => Vec::new(),
        }
    }

    /// Filter appended to the video chain: decoded pictures go to the device as 8-bit 4:2:0.
    pub fn upload_filter(&self) -> Option<&'static str> {
        match self {
            Self::Hardware {
                accel: HwAccel::Vaapi,
                ..
            } => Some("format=nv12,hwupload"),
            _ => None,
        }
    }

    /// Video encoder options, after the inputs and filters. Every encoder gets forced key
    /// frames at segment boundaries as real IDR frames, so on-demand segments line up whoever
    /// encoded them.
    pub fn codec_args(&self, forced_key_frames: &str) -> Vec<String> {
        self.codec_args_limited(forced_key_frames, None)
    }

    /// Like [`Self::codec_args`], honoring an optional Cast bitrate ceiling (`max_video_kbps`)
    /// for hardware encoders so `-b:v`/`-maxrate`/`-bufsize` are never duplicated or exceeded.
    pub fn codec_args_limited(
        &self,
        forced_key_frames: &str,
        max_video_kbps: Option<u32>,
    ) -> Vec<String> {
        match self {
            Self::Software => [
                "-threads",
                "2",
                "-c:v",
                "libx264",
                "-pix_fmt",
                "yuv420p",
                "-force_key_frames",
                forced_key_frames,
                "-preset",
                "veryfast",
            ]
            .into_iter()
            .map(str::to_owned)
            .collect(),
            Self::Hardware { accel, .. } => {
                let mut args = vec!["-c:v".to_owned(), accel.encoder().to_owned()];
                match accel {
                    // Pixel format is set by the upload filter.
                    HwAccel::Vaapi => {}
                    HwAccel::Qsv => args.extend(
                        [
                            "-pix_fmt",
                            "nv12",
                            "-preset",
                            "veryfast",
                            "-forced_idr",
                            "1",
                        ]
                        .into_iter()
                        .map(str::to_owned),
                    ),
                    HwAccel::Nvenc => args.extend(
                        [
                            "-pix_fmt",
                            "yuv420p",
                            "-preset",
                            "p4",
                            "-rc",
                            "vbr",
                            "-forced-idr",
                            "1",
                        ]
                        .into_iter()
                        .map(str::to_owned),
                    ),
                }
                args.extend(["-force_key_frames".to_owned(), forced_key_frames.to_owned()]);
                if let Some(max_kbps) = max_video_kbps {
                    let target_kbps = max_kbps.min(HW_VIDEO_BITRATE_KBPS);
                    args.extend([
                        "-b:v".to_owned(),
                        format!("{target_kbps}k"),
                        "-maxrate".to_owned(),
                        format!("{max_kbps}k"),
                        "-bufsize".to_owned(),
                        format!("{}k", max_kbps.saturating_mul(2)),
                    ]);
                } else {
                    args.extend(
                        [
                            "-b:v",
                            HW_VIDEO_BITRATE,
                            "-maxrate",
                            HW_VIDEO_MAXRATE,
                            "-bufsize",
                            HW_VIDEO_BUFSIZE,
                        ]
                        .into_iter()
                        .map(str::to_owned),
                    );
                }
                args
            }
        }
    }
}

/// Why an encoder can or cannot be used here.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HwEncoderStatus {
    pub accel: HwAccel,
    pub encoder: &'static str,
    /// ffmpeg was built with it.
    pub compiled: bool,
    /// The render node it needs exists (`None` when it needs none).
    pub device_present: Option<bool>,
    /// The startup probe encoded with it.
    pub usable: bool,
    /// Why it is unusable, or `None`.
    pub reason: Option<String>,
}

/// The host's hardware encoding, as the transcode service sees it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HwCapability {
    pub preference: String,
    pub render_device: String,
    /// Detection has finished.
    pub detected: bool,
    pub encoders: Vec<HwEncoderStatus>,
    /// The encoder new transcodes start with.
    pub active: String,
    /// Why `active` is software when hardware was asked for, or why hardware was dropped.
    pub fallback_reason: Option<String>,
    /// Hardware runs that failed in a row (cleared by a run that works).
    pub consecutive_failures: u32,
}

impl HwCapability {
    pub fn pending(config: &HwConfig) -> Self {
        Self {
            preference: config.preference.label(),
            render_device: config.render_device.display().to_string(),
            detected: false,
            encoders: Vec::new(),
            active: "software".to_owned(),
            fallback_reason: (config.preference != HwPreference::Software)
                .then(|| "hardware detection has not finished".to_owned()),
            consecutive_failures: 0,
        }
    }

    /// One line for the service health message and logs.
    pub fn summary(&self) -> String {
        let usable: Vec<_> = self
            .encoders
            .iter()
            .filter(|status| status.usable)
            .map(|status| status.accel.as_str())
            .collect();
        let mut line = format!(
            "video encoder: {} (preference {}; usable hardware: {})",
            self.active,
            self.preference,
            if usable.is_empty() {
                "none".to_owned()
            } else {
                usable.join(", ")
            }
        );
        if let Some(reason) = &self.fallback_reason {
            line.push_str("; ");
            line.push_str(reason);
        }
        line
    }
}

/// The hardware H.264 encoders listed in `ffmpeg -encoders` output.
pub fn parse_encoders(output: &str) -> Vec<HwAccel> {
    HwAccel::ALL
        .into_iter()
        .filter(|accel| {
            output.lines().any(|line| {
                let mut fields = line.split_whitespace();
                // " V....D h264_vaapi   H.264/AVC (VAAPI) (codec h264)"
                fields.next().is_some_and(|flags| flags.starts_with('V'))
                    && fields.next() == Some(accel.encoder())
            })
        })
        .collect()
}

/// The encoder to use given the probe results, and why it is software if it is.
pub fn select(
    preference: HwPreference,
    statuses: &[HwEncoderStatus],
) -> (Option<HwAccel>, Option<String>) {
    let candidates = preference.candidates();
    if candidates.is_empty() {
        return (None, None);
    }
    if let Some(accel) = candidates.iter().copied().find(|accel| {
        statuses
            .iter()
            .any(|status| status.accel == *accel && status.usable)
    }) {
        return (Some(accel), None);
    }
    let reasons: Vec<_> = candidates
        .iter()
        .map(|accel| {
            let reason = statuses
                .iter()
                .find(|status| status.accel == *accel)
                .and_then(|status| status.reason.clone())
                .unwrap_or_else(|| "not detected".to_owned());
            format!("{accel}: {reason}")
        })
        .collect();
    (
        None,
        Some(format!(
            "using software: no usable hardware encoder ({})",
            reasons.join("; ")
        )),
    )
}

/// Arguments for a probe: one second of generated video through `encoder`, discarded.
pub fn probe_args(encoder: &VideoEncoder) -> Vec<String> {
    let mut args: Vec<String> = ["-hide_banner", "-nostdin", "-v", "error"]
        .map(str::to_owned)
        .to_vec();
    args.extend(encoder.device_args());
    args.extend(
        [
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=640x360:rate=25",
            "-t",
            "1",
        ]
        .map(str::to_owned),
    );
    if let Some(filter) = encoder.upload_filter() {
        args.extend(["-vf".to_owned(), filter.to_owned()]);
    }
    args.extend(encoder.codec_args("expr:gte(t,n_forced*1)"));
    args.extend(["-an", "-f", "null", "-"].map(str::to_owned));
    args
}

/// Run `ffmpeg` and keep the last line it wrote to stderr, bounded in time.
async fn run_bounded(ffmpeg_path: &str, args: &[String]) -> Result<String, String> {
    let child = Command::new(ffmpeg_path)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|error| format!("could not run ffmpeg: {error}"))?;
    match tokio::time::timeout(PROBE_TIMEOUT, child.wait_with_output()).await {
        Err(_) => Err(format!("timed out after {}s", PROBE_TIMEOUT.as_secs())),
        Ok(Err(error)) => Err(format!("ffmpeg did not finish: {error}")),
        Ok(Ok(output)) if output.status.success() => {
            Ok(String::from_utf8_lossy(&output.stdout).into_owned())
        }
        Ok(Ok(output)) => {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let last = stderr
                .lines()
                .rev()
                .find(|line| !line.trim().is_empty())
                .unwrap_or("no error output")
                .trim();
            let last: String = last.chars().take(240).collect();
            Err(format!(
                "ffmpeg exited with {}: {last}",
                output
                    .status
                    .code()
                    .map_or_else(|| "a signal".to_owned(), |code| format!("status {code}"))
            ))
        }
    }
}

/// Detect what this host can encode with. Every compiled-in encoder whose device is present is
/// probed (in parallel), whichever one the preference names, so the report is complete.
pub async fn detect(ffmpeg_path: &str, config: &HwConfig) -> Vec<HwEncoderStatus> {
    inspect(ffmpeg_path, config, true).await
}

/// What ffmpeg was built with and which devices exist, without opening any device. Used when
/// the preference is software, so a host that did not ask for hardware never touches its driver.
pub async fn list_without_probing(ffmpeg_path: &str, config: &HwConfig) -> Vec<HwEncoderStatus> {
    inspect(ffmpeg_path, config, false).await
}

async fn inspect(ffmpeg_path: &str, config: &HwConfig, probe: bool) -> Vec<HwEncoderStatus> {
    let listed = run_bounded(
        ffmpeg_path,
        &["-hide_banner".to_owned(), "-encoders".to_owned()],
    )
    .await;
    let compiled = match &listed {
        Ok(output) => parse_encoders(output),
        Err(_) => Vec::new(),
    };
    let device_present = config.render_device.exists();
    let probes = HwAccel::ALL.into_iter().map(|accel| {
        let listed = &listed;
        let compiled = compiled.contains(&accel);
        async move {
            let device = accel.needs_render_device().then_some(device_present);
            let mut status = HwEncoderStatus {
                accel,
                encoder: accel.encoder(),
                compiled,
                device_present: device,
                usable: false,
                reason: None,
            };
            if let Err(error) = listed {
                status.reason = Some(format!("encoder list unavailable: {error}"));
            } else if !compiled {
                status.reason = Some(format!("ffmpeg was built without {}", accel.encoder()));
            } else if device == Some(false) {
                status.reason = Some(format!(
                    "render device {} not found",
                    config.render_device.display()
                ));
            } else if !probe {
                status.reason = Some("not tested: TRANSCODE_HW_ACCEL is software".to_owned());
            } else {
                let encoder = VideoEncoder::hardware(accel, &config.render_device);
                match run_bounded(ffmpeg_path, &probe_args(&encoder)).await {
                    Ok(_) => status.usable = true,
                    Err(error) => status.reason = Some(format!("probe failed: {error}")),
                }
            }
            status
        }
    });
    futures::future::join_all(probes).await
}

#[cfg(test)]
mod tests {
    use super::*;

    const ENCODERS: &str = "Encoders:\n V..... = Video\n ------\n V..... libx264              libx264 H.264\n V....D h264_nvenc           NVIDIA NVENC H.264 encoder (codec h264)\n V....D h264_vaapi           H.264/AVC (VAAPI) (codec h264)\n A..... aac                  AAC\n";

    fn status(accel: HwAccel, usable: bool, reason: Option<&str>) -> HwEncoderStatus {
        HwEncoderStatus {
            accel,
            encoder: accel.encoder(),
            compiled: true,
            device_present: None,
            usable,
            reason: reason.map(str::to_owned),
        }
    }

    #[test]
    fn encoders_are_read_from_ffmpeg_listing() {
        assert_eq!(
            parse_encoders(ENCODERS),
            vec![HwAccel::Nvenc, HwAccel::Vaapi]
        );
        assert!(parse_encoders(" A..... aac  AAC\n").is_empty());
        // A description mentioning an encoder is not the encoder.
        assert!(parse_encoders(" V..... nvenc  alias of h264_nvenc\n").is_empty());
    }

    #[test]
    fn preferences_parse_and_reject_typos() {
        assert_eq!(HwPreference::parse(""), Ok(HwPreference::Software));
        assert_eq!(HwPreference::parse("Software"), Ok(HwPreference::Software));
        assert_eq!(HwPreference::parse("AUTO"), Ok(HwPreference::Auto));
        assert_eq!(
            HwPreference::parse("vaapi"),
            Ok(HwPreference::Only(HwAccel::Vaapi))
        );
        assert_eq!(
            HwPreference::parse("quicksync"),
            Ok(HwPreference::Only(HwAccel::Qsv))
        );
        assert_eq!(
            HwPreference::parse("nvenc"),
            Ok(HwPreference::Only(HwAccel::Nvenc))
        );
        assert!(HwPreference::parse("vaapy").is_err());
    }

    #[test]
    fn software_preference_never_selects_hardware() {
        let statuses = [status(HwAccel::Vaapi, true, None)];
        assert_eq!(select(HwPreference::Software, &statuses), (None, None));
    }

    #[test]
    fn auto_selects_the_first_usable_encoder() {
        let statuses = [
            status(HwAccel::Nvenc, false, Some("probe failed: no device")),
            status(
                HwAccel::Qsv,
                false,
                Some("ffmpeg was built without h264_qsv"),
            ),
            status(HwAccel::Vaapi, true, None),
        ];
        assert_eq!(
            select(HwPreference::Auto, &statuses),
            (Some(HwAccel::Vaapi), None)
        );
    }

    #[test]
    fn an_unusable_explicit_choice_falls_back_to_software_with_its_reason() {
        let statuses = [
            status(HwAccel::Nvenc, true, None),
            status(
                HwAccel::Qsv,
                false,
                Some("render device /dev/dri/renderD128 not found"),
            ),
        ];
        let (selected, reason) = select(HwPreference::Only(HwAccel::Qsv), &statuses);
        assert_eq!(selected, None);
        let reason = reason.unwrap();
        assert!(
            reason.contains("qsv: render device /dev/dri/renderD128 not found"),
            "{reason}"
        );
        // Nothing detected at all is still a reason.
        let (_, reason) = select(HwPreference::Auto, &[]);
        assert!(reason.unwrap().contains("vaapi: not detected"));
    }

    #[test]
    fn hardware_encoders_decode_in_software_and_force_idr_key_frames() {
        let keys = "expr:gte(t,n_forced*6)";
        let vaapi = VideoEncoder::hardware(HwAccel::Vaapi, Path::new("/dev/dri/renderD129"));
        assert_eq!(
            vaapi.device_args(),
            [
                "-init_hw_device",
                "vaapi=librarian_va:/dev/dri/renderD129",
                "-filter_hw_device",
                "librarian_va"
            ]
        );
        assert_eq!(vaapi.upload_filter(), Some("format=nv12,hwupload"));
        for encoder in [
            vaapi,
            VideoEncoder::hardware(HwAccel::Qsv, Path::new(DEFAULT_RENDER_DEVICE)),
            VideoEncoder::hardware(HwAccel::Nvenc, Path::new(DEFAULT_RENDER_DEVICE)),
        ] {
            let args = encoder.codec_args(keys);
            let joined = args.join(" ");
            assert!(joined.contains(&format!("-c:v {}", encoder.accel().unwrap().encoder())));
            assert!(
                joined.contains(&format!("-force_key_frames {keys}")),
                "{joined}"
            );
            assert!(joined.contains("-maxrate 12M"), "{joined}");
            // No hardware decoding: any codec ffmpeg can decode reaches the encoder.
            assert!(!joined.contains("-hwaccel"));
            assert!(!encoder.device_args().join(" ").contains("-hwaccel"));
        }
        let qsv = VideoEncoder::hardware(HwAccel::Qsv, Path::new(DEFAULT_RENDER_DEVICE));
        assert!(qsv.codec_args(keys).join(" ").contains("-forced_idr 1"));
        let nvenc = VideoEncoder::hardware(HwAccel::Nvenc, Path::new(DEFAULT_RENDER_DEVICE));
        assert!(nvenc.codec_args(keys).join(" ").contains("-forced-idr 1"));
    }

    #[test]
    fn software_encoding_is_unchanged() {
        assert_eq!(
            VideoEncoder::Software.codec_args("expr:gte(t,n_forced*6)"),
            [
                "-threads",
                "2",
                "-c:v",
                "libx264",
                "-pix_fmt",
                "yuv420p",
                "-force_key_frames",
                "expr:gte(t,n_forced*6)",
                "-preset",
                "veryfast"
            ]
        );
        assert!(VideoEncoder::Software.device_args().is_empty());
        assert!(VideoEncoder::Software.upload_filter().is_none());
    }

    #[test]
    fn probes_use_the_session_encoder_arguments() {
        let vaapi = VideoEncoder::hardware(HwAccel::Vaapi, Path::new(DEFAULT_RENDER_DEVICE));
        let args = probe_args(&vaapi).join(" ");
        assert!(args.starts_with("-hide_banner -nostdin -v error -init_hw_device vaapi=librarian_va:/dev/dri/renderD128 -filter_hw_device librarian_va -f lavfi"), "{args}");
        assert!(
            args.contains("-vf format=nv12,hwupload -c:v h264_vaapi"),
            "{args}"
        );
        assert!(args.ends_with("-an -f null -"));
    }

    #[tokio::test]
    async fn detection_reports_a_missing_ffmpeg_without_failing() {
        let config = HwConfig {
            preference: HwPreference::Auto,
            render_device: PathBuf::from("/nonexistent/renderD128"),
        };
        let statuses = detect("/nonexistent/ffmpeg-binary", &config).await;
        assert_eq!(statuses.len(), 3);
        for status in &statuses {
            assert!(!status.usable);
            assert!(
                status
                    .reason
                    .as_deref()
                    .unwrap()
                    .starts_with("encoder list unavailable"),
                "{status:?}"
            );
        }
        let (selected, reason) = select(config.preference, &statuses);
        assert_eq!(selected, None);
        assert!(reason.unwrap().starts_with("using software"));
    }

    #[test]
    fn capability_summary_names_the_active_encoder_and_why() {
        let mut capability = HwCapability::pending(&HwConfig {
            preference: HwPreference::Only(HwAccel::Vaapi),
            render_device: PathBuf::from(DEFAULT_RENDER_DEVICE),
        });
        assert!(capability.summary().contains("detection has not finished"));
        capability.encoders = vec![status(HwAccel::Vaapi, true, None)];
        capability.active = "vaapi".into();
        capability.fallback_reason = None;
        assert_eq!(
            capability.summary(),
            "video encoder: vaapi (preference vaapi; usable hardware: vaapi)"
        );
    }
}
