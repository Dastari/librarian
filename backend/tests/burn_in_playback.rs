//! Burned-in picture subtitles (#80) and packaged segments that are slow to arrive (#97's
//! seek finding), over HTTP with real ffmpeg and synthetic media only.
//!
//! The fixture is a 36 s H.264/AAC Matroska file with a hand-written PGS (Blu-ray picture)
//! subtitle stream: four white boxes on known windows. Every check decodes the segments the
//! server actually delivered and looks for the box where, and only where, it should be.
//!
//! "Slow input" is real ffmpeg behind a wrapper that adds `-re`, so a run reads its source at
//! playback speed, as it would from a slow share.
mod common;

use common::{GqlClient, TestApp, TestAppOptions, playback};
use reqwest::{Client, StatusCode};
use serde_json::json;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use playback::{BURN_CUES as CUES, ac3_fixture, burn_fixture};

const FPS: f64 = 12.0;
/// The part of the fixture's subtitle box that is measured.
const PROBE: &str = "crop=180:30:70:125,format=gray";

fn real_ffmpeg() -> String {
    std::env::var("LIBRARIAN_ACCEPTANCE_FFMPEG").unwrap_or_else(|_| "ffmpeg".into())
}

fn run_ffmpeg(args: &[&str]) -> Vec<u8> {
    let output = Command::new(real_ffmpeg())
        .args(["-nostdin", "-hide_banner", "-loglevel", "error", "-y"])
        .args(args)
        .output()
        .expect("FFmpeg must be installed");
    assert!(
        output.status.success(),
        "ffmpeg failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}

/// Real ffmpeg reading its input at playback speed.
fn slow_ffmpeg(dir: &Path) -> PathBuf {
    let script = dir.join("slow-ffmpeg");
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\ncase \" $* \" in\n  *\" -version \"*|*\" -encoders \"*|*\" -f null \"*) exec '{real}' \"$@\";;\nesac\nexec '{real}' -re \"$@\"\n",
            real = which(&real_ffmpeg()).display()
        ),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    script
}

fn which(binary: &str) -> PathBuf {
    if binary.contains('/') {
        return PathBuf::from(binary);
    }
    let path = std::env::var_os("PATH").unwrap_or_default();
    std::env::split_paths(&path)
        .map(|dir| dir.join(binary))
        .find(|candidate| candidate.is_file())
        .expect("ffmpeg on PATH")
}

/// Whether the box shows in each frame of a delivered segment.
fn box_frames(segment: &Path) -> Vec<bool> {
    let raw = run_ffmpeg(&[
        "-i",
        segment.to_str().unwrap(),
        "-vf",
        PROBE,
        "-f",
        "rawvideo",
        "pipe:1",
    ]);
    raw.chunks(180 * 30)
        .map(|frame| frame.iter().map(|&v| u64::from(v)).sum::<u64>() / frame.len() as u64 > 200)
        .collect()
}

/// What the box should be at `t`: `None` within a quarter second of a cue's edge.
fn expected(t: f64) -> Option<bool> {
    let near = CUES
        .iter()
        .any(|(start, end)| (t - start).abs() < 0.25 || (t - end).abs() < 0.25);
    (!near).then(|| CUES.iter().any(|(start, end)| t > *start && t < *end))
}

/// Check every frame of segment `n` against the cues; returns how many frames were checked.
fn check_segment(segment: &Path, n: u32, label: &str) -> usize {
    let frames = box_frames(segment);
    assert!(
        frames.len() >= 60,
        "{label} segment {n}: {} frames",
        frames.len()
    );
    let mut checked = 0;
    for (i, shown) in frames.iter().enumerate() {
        let t = f64::from(n * 6) + i as f64 / FPS;
        if let Some(want) = expected(t) {
            assert_eq!(
                *shown,
                want,
                "{label} segment {n}: box at {t:.2}s should be {}",
                if want { "shown" } else { "hidden" }
            );
            checked += 1;
        }
    }
    checked
}

fn cookie(user: &GqlClient) -> String {
    format!(
        "{}={}",
        common::ACCESS_COOKIE,
        user.cookies[common::ACCESS_COOKIE]
    )
}

async fn get(http: &Client, app: &TestApp, user: &GqlClient, path: &str) -> reqwest::Response {
    http.get(format!("{}{path}", app.base_url))
        .header("Cookie", cookie(user))
        .send()
        .await
        .unwrap()
}

async fn save(response: reqwest::Response, path: &Path) {
    std::fs::write(path, response.bytes().await.unwrap()).unwrap();
}

/// This process's ffmpeg children, from `/proc`.
fn ffmpeg_children() -> usize {
    let me = std::process::id().to_string();
    std::fs::read_dir("/proc")
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| {
            std::fs::read_to_string(entry.path().join("status")).is_ok_and(|status| {
                let field = |name: &str| {
                    status
                        .lines()
                        .find_map(|line| line.strip_prefix(name))
                        .map(str::trim)
                        .unwrap_or_default()
                        .to_owned()
                };
                field("PPid:") == me && field("Name:").starts_with("ffmpeg")
            })
        })
        .count()
}

/// A movie whose file is `source`, analysed by real ffprobe, then given `duration`
/// (`Some(0)` zero, `None` missing) as a catalogue with no reliable probe would have.
async fn movie_file(
    app: &TestApp,
    admin: &mut GqlClient,
    library: &str,
    source: &Path,
    name: &str,
    duration: Option<Option<i32>>,
) -> String {
    let asset = app.path(&format!("acceptance-assets/{name}"));
    std::fs::create_dir_all(asset.parent().unwrap()).unwrap();
    std::fs::copy(source, &asset).unwrap();
    let movie = playback::movie(admin, library, name).await;
    let id = playback::file(app, admin, library, "movies", name, "movieId", &movie, 36).await;
    if let Some(duration) = duration {
        playback::update(admin, "MediaFile", &id, json!({ "duration": duration })).await;
        let data = admin
            .query(
                "query($id:String!){mediaFile(id:$id){duration}}",
                json!({ "id": id }),
            )
            .await;
        assert_eq!(
            data["mediaFile"]["duration"],
            json!(duration),
            "duration must be stored as given"
        );
    }
    id
}

/// The file's picture subtitle row, as analysis recorded it (or one made for stream 2).
async fn bitmap_subtitle(admin: &mut GqlClient, file_id: &str) -> String {
    let data = admin
        .query(
            "query($where:SubtitleWhereInput!){subtitles(where:$where){edges{node{id codec streamIndex sourceType}}}}",
            json!({ "where": { "mediaFileId": { "eq": file_id } } }),
        )
        .await;
    if let Some(row) = data["subtitles"]["edges"]
        .as_array()
        .unwrap()
        .iter()
        .find(|edge| edge["node"]["codec"] == "hdmv_pgs_subtitle")
    {
        assert_eq!(row["node"]["streamIndex"], 2, "{row}");
        return row["node"]["id"].as_str().unwrap().to_owned();
    }
    playback::create(
        admin,
        "Subtitle",
        json!({
            "mediaFileId": file_id, "sourceType": "embedded", "streamIndex": 2,
            "codec": "hdmv_pgs_subtitle", "isDefault": false, "isForced": false,
            "isHearingImpaired": false
        }),
    )
    .await
}

async fn info(
    http: &Client,
    app: &TestApp,
    admin: &GqlClient,
    file_id: &str,
    subtitle: &str,
) -> serde_json::Value {
    let response = get(
        http,
        app,
        admin,
        &format!("/api/media/{file_id}/info?burnSubtitle={subtitle}"),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK, "info for {file_id}");
    let info: serde_json::Value = response.json().await.unwrap();
    assert_eq!(info["transcode_decision"], "transcode", "{info}");
    assert_eq!(info["needs_hls"], true, "{info}");
    let url = info["playback_url"].as_str().unwrap();
    assert!(
        url.contains("/hls/playlist.m3u8") && url.contains(&format!("burnSubtitle={subtitle}")),
        "{url}"
    );
    info
}

/// Known length: the whole file is listed up front and encoded where it is asked for. Seeks
/// in the middle of a picture subtitle still draw it, the end of the file is a clean 404, and
/// each seek replaces the run rather than adding one.
#[test]
fn burned_in_subtitles_follow_seeks_with_a_known_length() {
    common::run_app_test(|| async {
        let app = TestApp::start_with(TestAppOptions {
            with_transcode: true,
            ..Default::default()
        })
        .await;
        let mut admin = app.client();
        admin.register_admin("admin", "admin@example.test").await;
        let http = Client::new();
        let source = burn_fixture(&app.path("fixture"));
        let library = playback::library(&app, &mut admin, "Burn Movies", "movies").await;
        let file_id = movie_file(&app, &mut admin, &library, &source, "known.mkv", None).await;
        let subtitle = bitmap_subtitle(&mut admin, &file_id).await;
        let info = info(&http, &app, &admin, &file_id, &subtitle).await;
        assert_eq!(info["duration"], 36, "{info}");

        let base = format!("/api/media/{file_id}/hls");
        let query = format!("burnSubtitle={subtitle}");
        let playlist = get(
            &http,
            &app,
            &admin,
            &format!("{base}/playlist.m3u8?{query}"),
        )
        .await;
        assert_eq!(playlist.status(), StatusCode::OK);
        let playlist = playlist.text().await.unwrap();
        assert!(playlist.contains("#EXT-X-PLAYLIST-TYPE:VOD"), "{playlist}");
        assert!(playlist.trim_end().ends_with("#EXT-X-ENDLIST"));
        assert_eq!(playlist.matches("seg_").count(), 6, "{playlist}");

        let out = app.path("delivered-known");
        std::fs::create_dir_all(&out).unwrap();
        let mut checked = 0;
        let mut peak = 0;
        // Seek into the middle of the long cue first (18 s, then back to 12 s), then the rest.
        for n in [3, 2, 0, 1, 4, 5] {
            let started = Instant::now();
            let response = get(
                &http,
                &app,
                &admin,
                &format!("{base}/seg_{n:03}.ts?{query}"),
            )
            .await;
            assert_eq!(response.status(), StatusCode::OK, "segment {n}");
            peak = peak.max(ffmpeg_children());
            let path = out.join(format!("seg_{n:03}.ts"));
            save(response, &path).await;
            checked += check_segment(&path, n, "known length");
            println!(
                "known length: segment {n} served in {:?}",
                started.elapsed()
            );
        }
        assert!(checked > 300, "only {checked} frames checked");
        assert!(
            peak <= 1,
            "a seek must replace the run, not add one: {peak}"
        );

        // Past the end, and the subtitle selection itself, are refused cleanly.
        let past = get(&http, &app, &admin, &format!("{base}/seg_006.ts?{query}")).await;
        assert_eq!(past.status(), StatusCode::NOT_FOUND);
        let other = get(
            &http,
            &app,
            &admin,
            &format!("{base}/playlist.m3u8?burnSubtitle=not-a-subtitle"),
        )
        .await;
        assert_eq!(other.status(), StatusCode::NOT_FOUND);
        // Picture subtitles are never served as WebVTT; text subtitles carry timing offsets
        // instead of burn-in.
        let bitmap_vtt = get(
            &http,
            &app,
            &admin,
            &format!("/api/media/{file_id}/subtitles/{subtitle}.vtt"),
        )
        .await;
        assert_eq!(bitmap_vtt.status(), StatusCode::UNSUPPORTED_MEDIA_TYPE);
        let srt_path = app.path("media/movies/known-offset.srt");
        std::fs::write(
            &srt_path,
            "1\n00:00:02,000 --> 00:00:05,000\nOffset check cue\n",
        )
        .unwrap();
        let text_sub = playback::create(
            &mut admin,
            "Subtitle",
            json!({
                "mediaFileId": file_id, "sourceType": "sidecar", "filePath": srt_path,
                "codec": "subrip", "language": "eng", "isDefault": false,
                "isForced": false, "isHearingImpaired": false
            }),
        )
        .await;
        let text_burn = get(
            &http,
            &app,
            &admin,
            &format!("/api/media/{file_id}/info?burnSubtitle={text_sub}"),
        )
        .await;
        assert_eq!(text_burn.status(), StatusCode::UNSUPPORTED_MEDIA_TYPE);
        let shifted_later = get(
            &http,
            &app,
            &admin,
            &format!("/api/media/{file_id}/subtitles/{text_sub}.vtt?offsetMs=500"),
        )
        .await;
        assert_eq!(shifted_later.status(), StatusCode::OK);
        let later_vtt = shifted_later.text().await.unwrap();
        assert!(
            later_vtt.contains("00:00:02.500 --> 00:00:05.500"),
            "{later_vtt}"
        );
        let shifted_earlier = get(
            &http,
            &app,
            &admin,
            &format!("/api/media/{file_id}/subtitles/{text_sub}.vtt?offsetMs=-250"),
        )
        .await;
        assert_eq!(shifted_earlier.status(), StatusCode::OK);
        let earlier_vtt = shifted_earlier.text().await.unwrap();
        assert!(
            earlier_vtt.contains("00:00:01.750 --> 00:00:04.750"),
            "{earlier_vtt}"
        );
        println!("known length: {checked} frames matched the cues; peak {peak} ffmpeg");

        app.shutdown().await;
        assert_eq!(ffmpeg_children(), 0, "shutdown must stop every run");
    });
}

/// Zero or missing length: no on-demand playlist can be listed, so the file is encoded start to
/// finish with the subtitle into a growing playlist, which ends at the end of the file.
#[test]
fn burned_in_subtitles_play_without_a_known_length() {
    common::run_app_test(|| async {
        let app = TestApp::start_with(TestAppOptions {
            with_transcode: true,
            ..Default::default()
        })
        .await;
        let mut admin = app.client();
        admin.register_admin("admin", "admin@example.test").await;
        let http = Client::new();
        let source = burn_fixture(&app.path("fixture"));
        let library = playback::library(&app, &mut admin, "Burn Movies", "movies").await;
        for (name, duration) in [("zero.mkv", Some(0)), ("missing.mkv", None)] {
            let file_id =
                movie_file(&app, &mut admin, &library, &source, name, Some(duration)).await;
            let subtitle = bitmap_subtitle(&mut admin, &file_id).await;
            info(&http, &app, &admin, &file_id, &subtitle).await;
            let base = format!("/api/media/{file_id}/hls");
            let query = format!("burnSubtitle={subtitle}");

            let started = Instant::now();
            let first = get(
                &http,
                &app,
                &admin,
                &format!("{base}/playlist.m3u8?{query}"),
            )
            .await;
            assert_eq!(first.status(), StatusCode::OK, "{name}");
            let first = first.text().await.unwrap();
            assert!(first.contains("#EXT-X-PLAYLIST-TYPE:EVENT"), "{first}");
            for line in first.lines().filter(|line| line.starts_with("seg_")) {
                assert!(
                    line.ends_with(&query),
                    "segment URIs keep the subtitle: {line}"
                );
            }
            // The playlist grows until ffmpeg reaches the end of the file.
            let playlist = loop {
                let body = get(
                    &http,
                    &app,
                    &admin,
                    &format!("{base}/playlist.m3u8?{query}"),
                )
                .await
                .text()
                .await
                .unwrap();
                if body.trim_end().ends_with("#EXT-X-ENDLIST") {
                    break body;
                }
                assert!(
                    started.elapsed() < Duration::from_secs(90),
                    "{name}: no end of stream: {body}"
                );
                tokio::time::sleep(Duration::from_millis(250)).await;
            };
            let segments: Vec<_> = playlist
                .lines()
                .filter(|line| line.starts_with("seg_"))
                .collect();
            assert_eq!(segments.len(), 6, "{playlist}");
            let out = app.path(&format!("delivered-{name}"));
            std::fs::create_dir_all(&out).unwrap();
            let mut checked = 0;
            for (n, uri) in segments.iter().enumerate() {
                let response = get(&http, &app, &admin, &format!("{base}/{uri}")).await;
                assert_eq!(response.status(), StatusCode::OK, "{uri}");
                let path = out.join(format!("seg_{n:03}.ts"));
                save(response, &path).await;
                checked += check_segment(&path, n as u32, name);
            }
            assert!(checked > 300, "{name}: only {checked} frames checked");
            // Once the run has ended, a segment it never wrote is refused at once.
            let asked = Instant::now();
            let past = get(&http, &app, &admin, &format!("{base}/seg_006.ts?{query}")).await;
            assert_eq!(past.status(), StatusCode::NOT_FOUND, "{name}");
            assert!(
                asked.elapsed() < Duration::from_secs(2),
                "{:?}",
                asked.elapsed()
            );
            println!(
                "{name}: end of stream after {:?}; {checked} frames matched the cues",
                started.elapsed()
            );
        }
        app.shutdown().await;
        assert_eq!(ffmpeg_children(), 0);
    });
}

/// A packaged segment the run hasn't reached waits for a bounded time, then answers `503` with
/// `Retry-After`. A client that keeps asking gets it once written, with no second run started;
/// a client that gives up costs nothing; a segment the finished run never wrote is a quick 404.
/// Then, with an unknown-length burn-in run still going, shutdown stops every run.
#[test]
fn slow_packaged_segments_answer_retry_after_and_cancel_cleanly() {
    common::run_app_test(|| async {
        let fixture = std::env::temp_dir().join(format!("burn-slow-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&fixture).unwrap();
        let wrapper = slow_ffmpeg(&fixture);
        let app = TestApp::start_with(TestAppOptions {
            with_transcode: true,
            transcode_ffmpeg_path: Some(wrapper.to_string_lossy().into_owned()),
            ..Default::default()
        })
        .await;
        let mut admin = app.client();
        admin.register_admin("admin", "admin@example.test").await;
        let http = Client::new();
        let library = playback::library(&app, &mut admin, "Slow Movies", "movies").await;
        let ac3 = ac3_fixture(&fixture, 48);
        let file_id = movie_file(&app, &mut admin, &library, &ac3, "slow-ac3.mkv", None).await;
        let info: serde_json::Value =
            get(&http, &app, &admin, &format!("/api/media/{file_id}/info"))
                .await
                .json()
                .await
                .unwrap();
        assert_eq!(info["transcode_decision"], "audio_transcode", "{info}");
        let base = format!("/api/media/{file_id}/hls");

        let started = Instant::now();
        let playlist = get(&http, &app, &admin, &format!("{base}/playlist.m3u8")).await;
        assert_eq!(playlist.status(), StatusCode::OK);
        let playlist_after = started.elapsed();

        // A client that gives up while waiting: its request is dropped, nothing else starts.
        let impatient = Client::builder()
            .timeout(Duration::from_secs(2))
            .build()
            .unwrap();
        let gave_up = impatient
            .get(format!("{}{base}/seg_007.ts", app.base_url))
            .header("Cookie", cookie(&admin))
            .send()
            .await;
        assert!(gave_up.is_err_and(|error| error.is_timeout()));

        // A player resuming at 36 s asks for segment 6 and honours Retry-After.
        let mut attempts = Vec::new();
        let mut peak = ffmpeg_children();
        let ready_after = loop {
            let asked = Instant::now();
            let response = get(&http, &app, &admin, &format!("{base}/seg_006.ts")).await;
            peak = peak.max(ffmpeg_children());
            let status = response.status();
            let retry_after = response
                .headers()
                .get("retry-after")
                .and_then(|value| value.to_str().ok())
                .map(str::to_owned);
            attempts.push((status.as_u16(), asked.elapsed(), retry_after.clone()));
            if status == StatusCode::OK {
                let bytes = response.bytes().await.unwrap();
                assert!(!bytes.is_empty());
                break started.elapsed();
            }
            assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{attempts:?}");
            assert_eq!(retry_after.as_deref(), Some("2"), "{attempts:?}");
            assert!(
                asked.elapsed() < Duration::from_secs(17),
                "each wait is bounded: {attempts:?}"
            );
            assert!(started.elapsed() < Duration::from_secs(120), "{attempts:?}");
            tokio::time::sleep(Duration::from_secs(2)).await;
        };
        assert!(attempts.len() >= 2, "segment 6 should not be ready at once");
        assert!(peak <= 1, "retries must not start runs: peak {peak}");
        println!(
            "slow audio-only conversion: playlist after {playlist_after:?}; segment 6 after {ready_after:?} in {} attempts {attempts:?}; peak {peak} ffmpeg",
            attempts.len()
        );

        // After the run ends, a segment past the end is refused at once, not retried.
        loop {
            let body = get(&http, &app, &admin, &format!("{base}/playlist.m3u8"))
                .await
                .text()
                .await
                .unwrap();
            if body.trim_end().ends_with("#EXT-X-ENDLIST") {
                break;
            }
            assert!(started.elapsed() < Duration::from_secs(150), "{body}");
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        let asked = Instant::now();
        let past = get(&http, &app, &admin, &format!("{base}/seg_050.ts")).await;
        assert_eq!(past.status(), StatusCode::NOT_FOUND);
        assert!(asked.elapsed() < Duration::from_secs(2));

        // Cancellation: an unknown-length burn-in run in progress is stopped with the service.
        let source = burn_fixture(&fixture);
        let burn_id = movie_file(
            &app,
            &mut admin,
            &library,
            &source,
            "slow-burn.mkv",
            Some(Some(0)),
        )
        .await;
        let subtitle = bitmap_subtitle(&mut admin, &burn_id).await;
        let playlist = get(
            &http,
            &app,
            &admin,
            &format!("/api/media/{burn_id}/hls/playlist.m3u8?burnSubtitle={subtitle}"),
        )
        .await;
        assert_eq!(playlist.status(), StatusCode::OK);
        assert!(!playlist.text().await.unwrap().contains("#EXT-X-ENDLIST"));
        assert_eq!(ffmpeg_children(), 1, "the burn-in run is still going");
        let stopping = Instant::now();
        app.shutdown().await;
        let deadline = Instant::now() + Duration::from_secs(5);
        while ffmpeg_children() > 0 && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert_eq!(ffmpeg_children(), 0, "shutdown must stop the run");
        println!(
            "cancellation: burn-in run stopped {:?} after shutdown began",
            stopping.elapsed()
        );
        let _ = std::fs::remove_dir_all(&fixture);
    });
}
