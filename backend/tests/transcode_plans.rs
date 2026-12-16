//! Transcode plans and fallbacks against synthetic media (design.md Q157, Q158).
//!
//! Real `ffmpeg` encodes generated video, and a wrapper script stands in for hardware that is
//! missing, fails to start, or for a stream copy ffmpeg cannot package, so every fallback runs
//! without a GPU. Run in the serialized, resource-capped lane: these spawn ffmpeg.
#![cfg(unix)]

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

use librarian::services::manager::{Service, ServicesManager};
use librarian::services::transcode::ffmpeg::{self, OnDemandEncode};
use librarian::services::transcode::hwaccel::{HwAccel, HwConfig, HwPreference, VideoEncoder};
use librarian::services::transcode::{TranscodeKind, TranscodeService, TranscodeServiceConfig};

fn real_ffmpeg() -> PathBuf {
    if let Ok(path) = std::env::var("LIBRARIAN_ACCEPTANCE_FFMPEG") {
        return PathBuf::from(path);
    }
    std::env::var_os("PATH")
        .and_then(|paths| {
            std::env::split_paths(&paths)
                .map(|dir| dir.join("ffmpeg"))
                .find(|candidate| candidate.is_file())
        })
        .expect("ffmpeg on PATH")
}

fn ffprobe() -> PathBuf {
    real_ffmpeg().with_file_name("ffprobe")
}

fn run_ffmpeg(args: &[&str]) {
    let output = Command::new(real_ffmpeg())
        .args(["-nostdin", "-v", "error", "-y"])
        .args(args)
        .output()
        .expect("run ffmpeg");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// H.264 picture with a 5.1 AC-3 track: the case an audio-only conversion is for.
fn h264_with_ac3(dir: &Path, name: &str, size: &str, seconds: u32) -> PathBuf {
    let path = dir.join(name);
    run_ffmpeg(&[
        "-f",
        "lavfi",
        "-i",
        &format!("testsrc2=size={size}:rate=25:duration={seconds}"),
        "-f",
        "lavfi",
        "-i",
        &format!("sine=frequency=440:duration={seconds}"),
        "-filter:a",
        "pan=5.1|FL=c0|FR=c0|FC=c0|LFE=c0|BL=c0|BR=c0",
        "-threads",
        "2",
        "-c:v",
        "libx264",
        "-preset",
        "veryfast",
        "-g",
        "50",
        "-pix_fmt",
        "yuv420p",
        "-c:a",
        "ac3",
        path.to_str().unwrap(),
    ]);
    path
}

/// `codec_name,width,height,pix_fmt,profile` of a stream, or `codec_name,channels` for audio.
fn probe(path: &Path, selector: &str, entries: &str) -> String {
    let output = Command::new(ffprobe())
        .args(["-v", "error", "-select_streams", selector, "-show_entries"])
        .arg(format!("stream={entries}"))
        .args(["-of", "csv=p=0"])
        .arg(path)
        .output()
        .expect("run ffprobe");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    // MPEG-TS lists each stream again under its program: the first row is the stream's.
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or_default()
        .to_owned()
}

/// Hashes of the first `frames` decoded pictures. A copied stream decodes to the same pictures.
fn picture_hashes(path: &Path, frames: u32) -> Vec<String> {
    let output = Command::new(real_ffmpeg())
        .args(["-nostdin", "-v", "error", "-i"])
        .arg(path)
        .args([
            "-map",
            "0:v:0",
            "-frames:v",
            &frames.to_string(),
            "-f",
            "framemd5",
            "-",
        ])
        .output()
        .expect("hash pictures");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter(|line| !line.starts_with('#'))
        .filter_map(|line| line.rsplit(',').next().map(|hash| hash.trim().to_owned()))
        .collect()
}

/// Run ffmpeg to completion and return its own CPU seconds (user + system), read with `wait4`
/// so other tests' processes are not counted.
fn cpu_seconds(args: &[String]) -> f64 {
    let child = Command::new(real_ffmpeg())
        .arg("-nostdin")
        .args(["-v", "error"])
        .args(args)
        .spawn()
        .expect("spawn ffmpeg");
    let pid = child.id() as libc::pid_t;
    let mut status = 0;
    let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
    // SAFETY: `pid` is our own child, not yet waited for; `status` and `usage` are valid.
    let waited = unsafe { libc::wait4(pid, &mut status, 0, &mut usage) };
    assert_eq!(waited, pid);
    assert!(
        libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0,
        "ffmpeg failed: {args:?}"
    );
    std::mem::forget(child);
    let seconds = |time: libc::timeval| time.tv_sec as f64 + time.tv_usec as f64 / 1e6;
    seconds(usage.ru_utime) + seconds(usage.ru_stime)
}

#[test]
fn audio_only_conversion_copies_the_picture_and_costs_a_fraction_of_a_full_encode() {
    let temp = tempfile::tempdir().unwrap();
    let source = h264_with_ac3(temp.path(), "film.mkv", "1280x720", 30);

    let audio_dir = temp.path().join("audio");
    let full_dir = temp.path().join("full");
    std::fs::create_dir_all(&audio_dir).unwrap();
    std::fs::create_dir_all(&full_dir).unwrap();
    let audio_args =
        ffmpeg::build_packaged_args(TranscodeKind::AudioTranscode, &source, &audio_dir, None)
            .unwrap();
    let full_args =
        ffmpeg::build_packaged_args(TranscodeKind::Transcode, &source, &full_dir, None).unwrap();

    let audio_cpu = cpu_seconds(&audio_args);
    let full_cpu = cpu_seconds(&full_args);
    println!(
        "30 s 1280x720 H.264 + 5.1 AC-3: audio-only conversion {audio_cpu:.2} CPU-s, full software re-encode {full_cpu:.2} CPU-s ({:.1}x)",
        full_cpu / audio_cpu.max(0.001)
    );
    assert!(
        audio_cpu * 3.0 < full_cpu,
        "audio-only {audio_cpu:.2}s vs full {full_cpu:.2}s"
    );

    // Finished playlists list every segment.
    for dir in [&audio_dir, &full_dir] {
        let playlist = std::fs::read_to_string(dir.join("playlist.m3u8")).unwrap();
        assert!(
            playlist.contains("#EXT-X-PLAYLIST-TYPE:EVENT"),
            "{playlist}"
        );
        assert!(
            playlist.trim_end().ends_with("#EXT-X-ENDLIST"),
            "{playlist}"
        );
        assert!(playlist.contains("seg_004.ts"), "{playlist}");
    }

    // The picture is the source's own: same stream, same decoded pictures.
    let segment = audio_dir.join("seg_000.ts");
    assert_eq!(
        probe(&segment, "v:0", "codec_name,width,height,pix_fmt,profile"),
        probe(&source, "v:0", "codec_name,width,height,pix_fmt,profile")
    );
    assert_eq!(picture_hashes(&segment, 25), picture_hashes(&source, 25));
    // Audio a browser decodes, folded to stereo (Q154).
    assert_eq!(probe(&segment, "a:0", "codec_name,channels"), "aac,2");

    // The full encode is browser H.264 too, but new pictures.
    let full_segment = full_dir.join("seg_000.ts");
    assert_eq!(
        probe(&full_segment, "v:0", "codec_name,width,height,pix_fmt"),
        "h264,1280,720,yuv420p"
    );
    assert_eq!(probe(&full_segment, "a:0", "codec_name,channels"), "aac,2");
}

#[test]
fn on_demand_software_segments_stay_on_the_six_second_grid() {
    let temp = tempfile::tempdir().unwrap();
    let source = h264_with_ac3(temp.path(), "seek.mkv", "640x360", 24);
    let out = temp.path().join("out");
    std::fs::create_dir_all(&out).unwrap();
    let run = OnDemandEncode {
        start_segment: 2,
        audio_stream: None,
        audio_only: false,
        burn: None,
        encoder: &VideoEncoder::Software,
        limit: None,
    };
    let args = ffmpeg::build_on_demand_encode_args(&source, &out, &run);
    cpu_seconds(&args);
    // A seek to segment 2 writes segment 2 onward, starting at 12 s on the file's timeline.
    assert!(!out.join("seg_001.ts").exists());
    let start = probe(&out.join("seg_002.ts"), "v:0", "start_time");
    let start: f64 = start.parse().unwrap();
    assert!((start - 12.0).abs() < 1.6, "segment 2 starts at {start}");
    assert!(out.join("seg_003.ts").exists());
}

/// A stand-in `ffmpeg`: claims the given hardware encoders, and fails the runs `fail_when`
/// matches (a shell `case` pattern over the arguments). Hardware probes (to the null muxer)
/// that `fail_when` does not match succeed without a device. Every call is logged.
fn fake_ffmpeg(dir: &Path, listed: &[&str], fail_when: &str) -> (PathBuf, PathBuf) {
    let script = dir.join("fake-ffmpeg");
    let log = dir.join("fake-ffmpeg.log");
    let listing: String = listed
        .iter()
        .map(|encoder| format!(" V....D {encoder:<20} stand-in encoder (codec h264)\\n"))
        .collect();
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{log}'\ncase \" $* \" in\n  *\" -encoders \"*) printf ' V..... libx264              libx264 H.264\\n{listing}'; exit 0;;\n  {fail_when}) echo 'Failed to initialise stand-in device: Input/output error' >&2; exit 1;;\n  *\" -f null \"*) exit 0;;\nesac\nexec '{real}' \"$@\"\n",
            log = log.display(),
            real = real_ffmpeg().display(),
        ),
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    (script, log)
}

fn calls(log: &Path, needle: &str) -> usize {
    std::fs::read_to_string(log)
        .unwrap_or_default()
        .lines()
        .filter(|line| line.contains(needle))
        .count()
}

async fn start_service(
    temp: &Path,
    ffmpeg_path: &Path,
    preference: HwPreference,
    render_device: PathBuf,
) -> TranscodeService {
    let service = TranscodeService::new(
        Arc::new(ServicesManager::new()),
        TranscodeServiceConfig {
            cache_path: temp.join("cache"),
            ffmpeg_path: ffmpeg_path.to_string_lossy().into_owned(),
            hw: HwConfig {
                preference,
                render_device,
            },
            ..TranscodeServiceConfig::default()
        },
    );
    service.start().await.unwrap();
    let started = Instant::now();
    while !service.hw_capability().await.detected {
        assert!(
            started.elapsed() < Duration::from_secs(30),
            "hardware detection did not finish"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    service
}

async fn wait_for(path: &Path, timeout: Duration) {
    let started = Instant::now();
    while !std::fs::metadata(path).is_ok_and(|metadata| metadata.len() > 0) {
        assert!(
            started.elapsed() < timeout,
            "{} never appeared",
            path.display()
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

fn hls_dirs(temp: &Path) -> usize {
    std::fs::read_dir(temp.join("cache/hls")).map_or(0, |entries| entries.count())
}

#[tokio::test]
async fn unusable_hardware_is_reported_and_never_selected() {
    let temp = tempfile::tempdir().unwrap();
    // NVENC is listed but fails its probe; VAAPI is listed but its render node is missing;
    // Quick Sync is not built in.
    let (fake, log) = fake_ffmpeg(temp.path(), &["h264_nvenc", "h264_vaapi"], "*h264_nvenc*");
    let missing = temp.path().join("no-renderD128");
    let service = start_service(temp.path(), &fake, HwPreference::Auto, missing.clone()).await;
    let capability = service.hw_capability().await;
    assert_eq!(capability.active, "software");
    let reason = |accel: HwAccel| {
        capability
            .encoders
            .iter()
            .find(|status| status.accel == accel)
            .and_then(|status| status.reason.clone())
            .unwrap()
    };
    assert!(
        reason(HwAccel::Nvenc).contains(
            "probe failed: ffmpeg exited with status 1: Failed to initialise stand-in device"
        ),
        "{capability:?}"
    );
    assert!(
        reason(HwAccel::Vaapi).contains("not found"),
        "{capability:?}"
    );
    assert!(
        reason(HwAccel::Qsv).contains("built without h264_qsv"),
        "{capability:?}"
    );
    let summary = capability.summary();
    assert!(
        summary.starts_with("video encoder: software (preference auto; usable hardware: none)"),
        "{summary}"
    );
    assert!(summary.contains("nvenc: probe failed"), "{summary}");
    // A device that is not there is never opened.
    assert_eq!(calls(&log, "h264_vaapi"), 0);
    assert_eq!(service.preferred_encoder().await, VideoEncoder::Software);
    let health = service.health().await.unwrap();
    // The hardware summary leads; slot and cache use follow it (Q159).
    let message = health.message.unwrap();
    assert!(message.starts_with(&summary), "{message}");
    assert!(message.contains("transcode slots 0/"), "{message}");

    // Software preference lists hardware without opening it.
    let temp = tempfile::tempdir().unwrap();
    let (fake, log) = fake_ffmpeg(temp.path(), &["h264_vaapi"], "*NEVER*");
    let device = temp.path().join("renderD128");
    std::fs::write(&device, b"").unwrap();
    let software = start_service(temp.path(), &fake, HwPreference::Software, device).await;
    let capability = software.hw_capability().await;
    assert_eq!(capability.active, "software");
    assert_eq!(capability.fallback_reason, None);
    let vaapi = capability
        .encoders
        .iter()
        .find(|status| status.accel == HwAccel::Vaapi)
        .unwrap();
    assert!(vaapi.compiled && vaapi.device_present == Some(true) && !vaapi.usable);
    assert_eq!(calls(&log, "h264_vaapi"), 0);
    software.stop().await.unwrap();
    service.stop().await.unwrap();
}

#[tokio::test]
async fn a_hardware_encoder_that_fails_to_start_falls_back_to_software_and_is_set_aside() {
    let temp = tempfile::tempdir().unwrap();
    let source = h264_with_ac3(temp.path(), "hevc-stand-in.mkv", "640x360", 20);
    // The probe (to the null muxer) passes; every real run with the device fails to start.
    let (fake, log) = fake_ffmpeg(temp.path(), &["h264_vaapi"], "*h264_vaapi*hls*");
    let device = temp.path().join("renderD128");
    std::fs::write(&device, b"").unwrap();
    let service = start_service(
        temp.path(),
        &fake,
        HwPreference::Only(HwAccel::Vaapi),
        device.clone(),
    )
    .await;
    let capability = service.hw_capability().await;
    assert_eq!(capability.active, "vaapi", "{capability:?}");
    assert_eq!(
        service.preferred_encoder().await,
        VideoEncoder::hardware(HwAccel::Vaapi, &device)
    );

    for (index, file) in ["film-1", "film-2", "film-3"].into_iter().enumerate() {
        let segment = service
            .on_demand_segment(
                file,
                &source,
                TranscodeKind::Transcode,
                None,
                0,
                false,
                None,
            )
            .await
            .unwrap()
            .unwrap();
        // The request that hit the failure still gets its segment, encoded in software.
        wait_for(&segment, Duration::from_secs(40)).await;
        assert_eq!(probe(&segment, "v:0", "codec_name,pix_fmt"), "h264,yuv420p");
        assert_eq!(probe(&segment, "a:0", "codec_name,channels"), "aac,2");
        let capability = service.hw_capability().await;
        assert_eq!(capability.consecutive_failures, index as u32 + 1);
        if index < 2 {
            assert_eq!(capability.active, "vaapi");
        }
    }
    // Three failures in a row: hardware is set aside, with the reason in the status.
    let capability = service.hw_capability().await;
    assert_eq!(capability.active, "software");
    let reason = capability.fallback_reason.clone().unwrap();
    assert!(
        reason.contains("vaapi set aside after 3 failed runs in a row"),
        "{reason}"
    );
    assert!(
        service
            .health()
            .await
            .unwrap()
            .message
            .unwrap()
            .contains("set aside")
    );
    let hardware_runs = calls(&log, "-c:v h264_vaapi") - calls(&log, "-f null");
    assert_eq!(hardware_runs, 3);

    // New files go straight to software: no fourth hardware attempt.
    let segment = service
        .on_demand_segment(
            "film-4",
            &source,
            TranscodeKind::Transcode,
            None,
            1,
            false,
            None,
        )
        .await
        .unwrap()
        .unwrap();
    wait_for(&segment, Duration::from_secs(40)).await;
    assert_eq!(calls(&log, "-c:v h264_vaapi") - calls(&log, "-f null"), 3);

    // Stopping kills every encoder and removes every session directory.
    assert_eq!(service.active_session_count().await, 4);
    assert_eq!(hls_dirs(temp.path()), 4);
    service.stop().await.unwrap();
    assert_eq!(service.active_session_count().await, 0);
    assert_eq!(hls_dirs(temp.path()), 0);
}

#[tokio::test]
async fn a_copy_ffmpeg_cannot_package_is_restarted_once_as_a_full_encode() {
    let temp = tempfile::tempdir().unwrap();
    let source = h264_with_ac3(temp.path(), "odd-copy.mkv", "640x360", 12);
    // Stand-in for a copied stream the HLS muxer rejects.
    let (fake, log) = fake_ffmpeg(temp.path(), &[], "*-c:v\\ copy*");
    let service = start_service(
        temp.path(),
        &fake,
        HwPreference::Software,
        temp.path().join("none"),
    )
    .await;
    service
        .get_or_start_session_with_audio("odd", &source, TranscodeKind::AudioTranscode, None)
        .await
        .unwrap();
    let playlist = service
        .wait_for_packaged_playlist(
            "odd",
            &source,
            TranscodeKind::AudioTranscode,
            None,
            Duration::from_secs(30),
        )
        .await
        .unwrap()
        .expect("playlist after fallback");
    assert_eq!(calls(&log, "-c:v copy"), 1);
    assert_eq!(calls(&log, "libx264"), 1);
    wait_for(
        &playlist.with_file_name("seg_000.ts"),
        Duration::from_secs(30),
    )
    .await;
    assert_eq!(
        probe(
            &playlist.with_file_name("seg_000.ts"),
            "v:0",
            "codec_name,pix_fmt"
        ),
        "h264,yuv420p"
    );
    // The fallback is the session's: segment requests for the variant find it.
    assert_eq!(
        service
            .touch_session_with_audio("odd", TranscodeKind::AudioTranscode, None)
            .await,
        Some(playlist.parent().unwrap().to_path_buf())
    );

    // A source the fallback cannot read either fails once more and then stops: no loop.
    let missing = temp.path().join("gone.mkv");
    service
        .get_or_start_session_with_audio("gone", &missing, TranscodeKind::AudioTranscode, None)
        .await
        .unwrap();
    let error = service
        .wait_for_packaged_playlist(
            "gone",
            &missing,
            TranscodeKind::AudioTranscode,
            None,
            Duration::from_secs(30),
        )
        .await
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("also after falling back") || error.contains("ended before"),
        "{error}"
    );
    assert_eq!(calls(&log, "gone.mkv"), 2);
    service.stop().await.unwrap();
    assert_eq!(hls_dirs(temp.path()), 0);
}

/// Real hardware, opt-in: `LIBRARIAN_TEST_HW_ACCEL=nvenc|qsv|vaapi` (and `TRANSCODE_HW_DEVICE`
/// for another render node) on a host with that device. Without it the test only says so.
#[tokio::test]
async fn real_hardware_encoder_is_detected_and_keeps_the_segment_grid() {
    let Ok(accel) = std::env::var("LIBRARIAN_TEST_HW_ACCEL") else {
        println!("skipped: set LIBRARIAN_TEST_HW_ACCEL=nvenc|qsv|vaapi on a host with that device");
        return;
    };
    let HwPreference::Only(accel) = HwPreference::parse(&accel).unwrap() else {
        panic!("LIBRARIAN_TEST_HW_ACCEL must name one encoder");
    };
    let device = PathBuf::from(
        std::env::var("TRANSCODE_HW_DEVICE").unwrap_or_else(|_| "/dev/dri/renderD128".into()),
    );
    let temp = tempfile::tempdir().unwrap();

    // Detection with the real ffmpeg selects it under `auto` or by name.
    let service = start_service(
        temp.path(),
        &real_ffmpeg(),
        HwPreference::Only(accel),
        device.clone(),
    )
    .await;
    let capability = service.hw_capability().await;
    println!("{}", capability.summary());
    assert_eq!(capability.active, accel.as_str(), "{capability:?}");
    service.stop().await.unwrap();

    let source = h264_with_ac3(temp.path(), "grid.mkv", "1280x720", 30);
    let hardware = VideoEncoder::hardware(accel, &device);
    let mut cpu = Vec::new();
    let mut starts = Vec::new();
    for (name, encoder) in [
        ("software", VideoEncoder::Software),
        (accel.as_str(), hardware),
    ] {
        let out = temp.path().join(name);
        std::fs::create_dir_all(&out).unwrap();
        let run = OnDemandEncode {
            start_segment: 2,
            audio_stream: None,
            audio_only: false,
            burn: None,
            encoder: &encoder,
            limit: None,
        };
        cpu.push((
            name,
            cpu_seconds(&ffmpeg::build_on_demand_encode_args(&source, &out, &run)),
        ));
        for segment in 2..5 {
            let path = out.join(format!("seg_{segment:03}.ts"));
            assert_eq!(
                probe(&path, "v:0", "codec_name,width,height,pix_fmt"),
                "h264,1280,720,yuv420p",
                "{name} segment {segment}"
            );
            // Each segment starts where software's does, with a key frame.
            let start: f64 = probe(&path, "v:0", "start_time").parse().unwrap();
            starts.push((name, segment, start));
            let first = Command::new(ffprobe())
                .args([
                    "-v",
                    "error",
                    "-select_streams",
                    "v:0",
                    "-read_intervals",
                    "%+#1",
                ])
                .args([
                    "-show_entries",
                    "frame=key_frame,pict_type",
                    "-of",
                    "csv=p=0",
                ])
                .arg(&path)
                .output()
                .unwrap();
            let first = String::from_utf8_lossy(&first.stdout);
            assert!(
                first.trim().starts_with("1,I"),
                "{name} segment {segment}: {first}"
            );
        }
        // Picture quality against the source over the same 6 s.
        let ssim = Command::new(real_ffmpeg())
            .args(["-nostdin", "-v", "info", "-i"])
            .arg(out.join("seg_003.ts"))
            .args(["-ss", "18", "-t", "6", "-i"])
            .arg(&source)
            .args([
                "-lavfi",
                "[0:v]setpts=PTS-STARTPTS[a];[1:v]setpts=PTS-STARTPTS[b];[a][b]ssim",
                "-f",
                "null",
                "-",
            ])
            .output()
            .unwrap();
        let log = String::from_utf8_lossy(&ssim.stderr);
        let all: f64 = log
            .rsplit("All:")
            .next()
            .and_then(|rest| rest.split_whitespace().next())
            .and_then(|value| value.parse().ok())
            .unwrap_or(0.0);
        println!("{name}: SSIM {all:.4} for segment 3");
        assert!(all > 0.9, "{name} SSIM {all}: {log}");
    }
    println!("on-demand encode of segments 2-4 (18 s, 720p): {cpu:?} CPU-s");
    println!("segment start times: {starts:?}");
    for segment in 2..5 {
        let at = |name: &str| {
            starts
                .iter()
                .find(|(n, s, _)| *n == name && *s == segment)
                .unwrap()
                .2
        };
        assert!(
            (at("software") - at(accel.as_str())).abs() < 0.05,
            "segment {segment}: {starts:?}"
        );
    }
}
