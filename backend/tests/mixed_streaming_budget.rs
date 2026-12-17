//! Synthetic simultaneous mixed-traffic integration tests for the unified HLS +
//! progressive DLNA transcode concurrency/queue budget (`design.md` Q159, Q161).
//!
//! Proves:
//! - One shared `SlotPool` enforces aggregate `TRANSCODE_MAX_CONCURRENT` and
//!   `TRANSCODE_MAX_QUEUE` across simultaneous HLS (on-demand, packaged/audio-only,
//!   Cast output-limited with hardware fallback) and progressive DLNA traffic.
//! - Queued waiter cancellation and active client disconnects immediately free
//!   slots and queue entries for the other traffic class, without leaking `ffmpeg`
//!   processes.
//! - Waiting progressive DLNA requests wake ended HLS runs and preempt quiet
//!   on-demand HLS encoders just like waiting HLS requests.
//! - `TranscodeService::stop()` aborts queued HLS/DLNA waiters immediately, wakes
//!   polled progressive streams, kills and reaps stalled progressive and HLS
//!   children, and allows clean recovery on restart.
//! - HTTP routes (`/api/media/{id}/dlna/stream`, `/api/media/{id}/hls/...`,
//!   `/api/healthz`) report shared busy (`503` + `Retry-After` + `Cache-Control: no-store`)
//!   and health (`transcode_resources.progressiveStreams`, `slotsInUse`, `queued`, `refused`).
#![cfg(unix)]

use std::net::SocketAddr;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use async_graphql::{Request as GqlRequest, Variables};
use axum::body::{Body, to_bytes};
use axum::extract::ConnectInfo;
use axum::http::{Method, Request, StatusCode, header};
use futures::StreamExt;
use graphql_orm::graphql::auth::AuthSubject;
use serde_json::{Value, json};
use tower::ServiceExt;

use librarian::app::{AppState, build_app};
use librarian::app_mode::RunMode;
use librarian::config::Config;
use librarian::services::auth::{AuthConfig, RegisterInput};
use librarian::services::cast::{CastGrantClaims, CastServiceConfig};
use librarian::services::graphql::GraphqlServiceConfig;
use librarian::services::manager::{HealthStatus, Service, ServicesManager};
use librarian::services::transcode::ffmpeg::OutputLimit;
use librarian::services::transcode::hwaccel::{HwConfig, HwPreference};
use librarian::services::transcode::service::{
    ProgressiveStreamError, busy_reason, is_unavailable,
};
use librarian::services::transcode::{
    TranscodeBusy, TranscodeKind, TranscodeLimits, TranscodeService, TranscodeServiceConfig,
};
use librarian::services::{DatabaseServiceConfig, ObjectStorageServiceConfig};

const MIB: u64 = 1024 * 1024;
const RECEIVER_IP: &str = "192.168.1.77";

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

fn write_script(path: &Path, body: &str) {
    std::fs::write(path, body).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

/// Stand-in ffmpeg that stays alive without writing stdout (models slow/stalled runs).
fn sleeping_ffmpeg(dir: &Path) -> PathBuf {
    let script = dir.join("sleep-ffmpeg");
    write_script(
        &script,
        "#!/bin/sh\ncase \" $* \" in\n  *\" -version \"*|*\" -encoders \"*) exit 0;;\nesac\nexec sleep 300\n",
    );
    script
}

/// Stand-in ffmpeg that emits an initial chunk to stdout for progressive streams
/// (`pipe:1`), then sleeps until killed, so HTTP callers can confirm streaming has started
/// before disconnecting.
fn streaming_sleep_ffmpeg(dir: &Path) -> PathBuf {
    let script = dir.join("stream-sleep-ffmpeg");
    write_script(
        &script,
        "#!/bin/sh\ncase \" $* \" in\n  *\" -version \"*|*\" -encoders \"*) exit 0;;\n  *\" pipe:1 \"*) printf 'DLNA-CHUNK\\n'; exec sleep 300;;\nesac\nexec sleep 300\n",
    );
    script
}

/// Real ffmpeg wrapped with `-re` (playback-speed input) that simulates failing VAAPI
/// hardware and logs every invocation.
fn slow_failing_hw_ffmpeg(dir: &Path) -> (PathBuf, PathBuf) {
    let script = dir.join("slow-hw-ffmpeg");
    let log = dir.join("slow-hw-ffmpeg.log");
    write_script(
        &script,
        &format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{log}'\ncase \" $* \" in\n  *\" -version \"*) exec '{real}' -version;;\n  *\" -encoders \"*) printf ' V..... libx264              libx264 H.264\\n V....D h264_vaapi           stand-in\\n'; exit 0;;\n  *\" -f null \"*) exit 0;;\n  *\" h264_vaapi \"*) echo 'synthetic vaapi failure' >&2; exit 1;;\nesac\nexec '{real}' -re \"$@\"\n",
            log = log.display(),
            real = real_ffmpeg().display(),
        ),
    );
    (script, log)
}

/// Generate a small synthetic H.264 + 5.1 AC-3 MKV file via real ffmpeg.
fn synthetic_h264_ac3(dir: &Path, name: &str, seconds: u32) -> PathBuf {
    let path = dir.join(name);
    let output = Command::new(real_ffmpeg())
        .args(["-nostdin", "-v", "error", "-y", "-f", "lavfi", "-i"])
        .arg(format!("testsrc2=size=480x270:rate=25:duration={seconds}"))
        .args(["-f", "lavfi", "-i"])
        .arg(format!("sine=frequency=440:duration={seconds}"))
        .args([
            "-filter:a",
            "pan=5.1|FL=c0|FR=c0|FC=c0|LFE=c0|BL=c0|BR=c0",
            "-threads",
            "2",
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-g",
            "50",
            "-pix_fmt",
            "yuv420p",
            "-c:a",
            "ac3",
        ])
        .arg(&path)
        .output()
        .expect("run ffmpeg to generate synthetic media");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    path
}

fn software_hw() -> HwConfig {
    HwConfig {
        preference: HwPreference::Software,
        render_device: PathBuf::from("/nonexistent/renderD128"),
    }
}

fn test_limits(max_concurrent: usize, max_queue: usize) -> TranscodeLimits {
    TranscodeLimits {
        max_concurrent,
        max_queue,
        queue_wait: Duration::from_secs(15),
        cache_max_bytes: 10 * 1024 * MIB,
        min_free_bytes: 0,
        protect_window: Duration::from_secs(3600),
        encoder_idle_stop: Duration::from_secs(3600),
        preempt_after: Duration::from_secs(3600),
        sweep_interval: Duration::from_secs(3600),
    }
}

async fn start_service(
    temp: &Path,
    ffmpeg: &Path,
    hw: HwConfig,
    limits: TranscodeLimits,
) -> Arc<TranscodeService> {
    let service = Arc::new(TranscodeService::new(
        Arc::new(ServicesManager::new()),
        TranscodeServiceConfig {
            cache_path: temp.join("cache"),
            ffmpeg_path: ffmpeg.to_string_lossy().into_owned(),
            hw,
            limits,
            ..TranscodeServiceConfig::default()
        },
    ));
    service.start().await.unwrap();
    let started = Instant::now();
    while !service.hw_capability().await.detected {
        assert!(started.elapsed() < Duration::from_secs(30));
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    service
}

async fn wait_until<F, Fut>(timeout: Duration, desc: &str, mut cond: F)
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    let started = Instant::now();
    while !cond().await {
        assert!(started.elapsed() < timeout, "timed out waiting for: {desc}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

async fn wait_for_file(path: &Path, timeout: Duration) -> bool {
    let started = Instant::now();
    while started.elapsed() < timeout {
        if std::fs::metadata(path).is_ok_and(|m| m.len() > 0) {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    false
}

/// Count direct child processes of this test process matching `sleep` or `ffmpeg`.
fn direct_media_children() -> usize {
    let me = std::process::id().to_string();
    let mut count = 0;
    for entry in std::fs::read_dir("/proc").into_iter().flatten().flatten() {
        let Ok(status) = std::fs::read_to_string(entry.path().join("status")) else {
            continue;
        };
        let field = |name: &str| {
            status
                .lines()
                .find_map(|line| line.strip_prefix(name))
                .map(str::trim)
                .unwrap_or_default()
                .to_owned()
        };
        if field("PPid:") != me {
            continue;
        }
        let name = field("Name:");
        if name.starts_with("ffmpeg") || name == "sleep" {
            count += 1;
        }
    }
    count
}

fn hls_dirs(temp: &Path) -> usize {
    std::fs::read_dir(temp.join("cache/hls")).map_or(0, |entries| entries.count())
}

// Child counts cover the entire test binary. Keep independent fixtures apart
// while each test drives concurrent requests against its own service.
static MEDIA_TEST: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[tokio::test]
async fn mixed_hls_and_dlna_share_single_concurrency_and_queue_budget() {
    let _guard = MEDIA_TEST.lock().await;
    let temp = tempfile::tempdir().unwrap();
    let ffmpeg = sleeping_ffmpeg(temp.path());
    let input = temp.path().join("media.mkv");
    std::fs::write(&input, b"synthetic").unwrap();

    let service = start_service(temp.path(), &ffmpeg, software_hw(), test_limits(2, 2)).await;

    // Slot 1: HLS on-demand transcode.
    service
        .on_demand_segment(
            "hls-1",
            &input,
            TranscodeKind::Transcode,
            None,
            0,
            false,
            None,
        )
        .await
        .expect("HLS should acquire slot 1");

    // Slot 2: progressive DLNA stream.
    let dlna_1 = service
        .start_progressive_stream("dlna-1", &input, TranscodeKind::Remux, false, None, None)
        .await
        .expect("DLNA should acquire slot 2");

    let resources = service.resources().await;
    assert_eq!(resources.slots_total, 2);
    assert_eq!(resources.slots_in_use, 2);
    assert_eq!(resources.sessions, 1);
    assert_eq!(resources.progressive_streams, 1);
    assert_eq!(resources.queued, 0);
    assert_eq!(service.running_encoders().await, 2);

    let health = service.health().await.unwrap();
    assert_eq!(health.status, HealthStatus::Healthy);
    let msg = health.message.unwrap_or_default();
    assert!(
        msg.contains("transcode slots 2/2 in use (1 progressive), 0 waiting"),
        "{msg}"
    );

    // Queue 1 HLS waiter + 1 progressive DLNA waiter (filling shared queue 2/2).
    let queued_hls = {
        let service = Arc::clone(&service);
        let input = input.clone();
        tokio::spawn(async move {
            service
                .on_demand_segment(
                    "hls-2",
                    &input,
                    TranscodeKind::Transcode,
                    None,
                    0,
                    false,
                    None,
                )
                .await
        })
    };
    wait_until(Duration::from_secs(5), "queued == 1", || async {
        service.resources().await.queued == 1
    })
    .await;

    let queued_dlna = {
        let service = Arc::clone(&service);
        let input = input.clone();
        tokio::spawn(async move {
            service
                .start_progressive_stream(
                    "dlna-2",
                    &input,
                    TranscodeKind::Transcode,
                    false,
                    None,
                    None,
                )
                .await
        })
    };
    wait_until(Duration::from_secs(5), "queued == 2", || async {
        service.resources().await.queued == 2
    })
    .await;

    // Both HLS and progressive DLNA overflow requests are refused immediately with QueueFull.
    let overflow_hls = service
        .on_demand_segment(
            "hls-overflow",
            &input,
            TranscodeKind::Transcode,
            None,
            0,
            false,
            None,
        )
        .await
        .unwrap_err();
    assert_eq!(
        busy_reason(&overflow_hls),
        Some(&TranscodeBusy::QueueFull {
            slots: 2,
            queued: 2
        })
    );

    let overflow_dlna = service
        .start_progressive_stream(
            "dlna-overflow",
            &input,
            TranscodeKind::Remux,
            false,
            None,
            None,
        )
        .await;
    assert!(matches!(
        overflow_dlna,
        Err(ProgressiveStreamError::Busy(TranscodeBusy::QueueFull {
            slots: 2,
            queued: 2
        }))
    ));
    assert_eq!(service.resources().await.refused, 2);

    // Dropping the active DLNA stream frees its slot for the FIFO head (queued HLS waiter).
    drop(dlna_1);
    queued_hls
        .await
        .unwrap()
        .expect("FIFO queued HLS waiter should acquire the freed DLNA slot");

    let mid = service.resources().await;
    assert_eq!(mid.slots_in_use, 2);
    assert_eq!(mid.progressive_streams, 0);
    assert_eq!(mid.queued, 1);

    // Abort the second waiter and confirm recovery.
    queued_dlna.abort();
    let _ = queued_dlna.await;
    wait_until(
        Duration::from_secs(5),
        "queued drops to 0 after abort",
        || async { service.resources().await.queued == 0 },
    )
    .await;

    service.stop().await.unwrap();
    assert_eq!(service.resources().await.slots_in_use, 0);
    assert_eq!(service.active_progressive_count(), 0);
    assert_eq!(service.running_encoders().await, 0);
    assert_eq!(direct_media_children(), 0);
}

#[tokio::test]
async fn queued_waiter_cancellation_and_disconnect_free_budget_across_traffic_classes() {
    let _guard = MEDIA_TEST.lock().await;
    let temp = tempfile::tempdir().unwrap();
    let ffmpeg = sleeping_ffmpeg(temp.path());
    let input = temp.path().join("clip.mkv");
    std::fs::write(&input, b"synthetic").unwrap();

    let service = start_service(temp.path(), &ffmpeg, software_hw(), test_limits(1, 1)).await;

    // Progressive DLNA holds the single shared slot.
    let active_dlna = service
        .start_progressive_stream("dlna-hold", &input, TranscodeKind::Remux, false, None, None)
        .await
        .expect("DLNA holds slot 1");

    // HLS request enters the single queue spot.
    let cancelled_hls = {
        let service = Arc::clone(&service);
        let input = input.clone();
        tokio::spawn(async move {
            service
                .on_demand_segment(
                    "hls-waiter",
                    &input,
                    TranscodeKind::Transcode,
                    None,
                    0,
                    false,
                    None,
                )
                .await
        })
    };
    wait_until(Duration::from_secs(5), "HLS waiter queued", || async {
        service.resources().await.queued == 1
    })
    .await;

    // A progressive DLNA request is refused while HLS occupies the queue.
    assert!(matches!(
        service
            .start_progressive_stream(
                "dlna-blocked",
                &input,
                TranscodeKind::Remux,
                false,
                None,
                None
            )
            .await,
        Err(ProgressiveStreamError::Busy(TranscodeBusy::QueueFull {
            slots: 1,
            queued: 1
        }))
    ));

    // Client cancels the queued HLS request -> queue spot opens immediately for DLNA.
    cancelled_hls.abort();
    let _ = cancelled_hls.await;
    wait_until(
        Duration::from_secs(5),
        "queue cleared after HLS abort",
        || async { service.resources().await.queued == 0 },
    )
    .await;

    let cancelled_dlna = {
        let service = Arc::clone(&service);
        let input = input.clone();
        tokio::spawn(async move {
            service
                .start_progressive_stream(
                    "dlna-waiter",
                    &input,
                    TranscodeKind::Remux,
                    false,
                    None,
                    None,
                )
                .await
        })
    };
    wait_until(Duration::from_secs(5), "DLNA waiter queued", || async {
        service.resources().await.queued == 1
    })
    .await;

    // Client cancels the queued DLNA request -> queue spot opens immediately for HLS.
    cancelled_dlna.abort();
    let _ = cancelled_dlna.await;
    wait_until(
        Duration::from_secs(5),
        "queue cleared after DLNA abort",
        || async { service.resources().await.queued == 0 },
    )
    .await;

    let next_hls = {
        let service = Arc::clone(&service);
        let input = input.clone();
        tokio::spawn(async move {
            service
                .on_demand_segment(
                    "hls-after-disconnect",
                    &input,
                    TranscodeKind::Transcode,
                    None,
                    0,
                    false,
                    None,
                )
                .await
        })
    };
    wait_until(
        Duration::from_secs(5),
        "second HLS waiter queued",
        || async { service.resources().await.queued == 1 },
    )
    .await;

    // Disconnecting the active DLNA client frees the slot immediately for the queued HLS request.
    drop(active_dlna);
    next_hls
        .await
        .unwrap()
        .expect("queued HLS request succeeds after active DLNA disconnect");
    assert_eq!(service.active_progressive_count(), 0);
    assert_eq!(service.resources().await.slots_in_use, 1);
    assert_eq!(service.resources().await.queued, 0);

    service.stop().await.unwrap();
    assert_eq!(service.resources().await.slots_in_use, 0);
    assert_eq!(direct_media_children(), 0);
}

#[tokio::test]
async fn waiting_dlna_preempts_quiet_hls_and_hls_recovers_after_dlna_disconnect() {
    let _guard = MEDIA_TEST.lock().await;
    let temp = tempfile::tempdir().unwrap();
    let ffmpeg = sleeping_ffmpeg(temp.path());
    let input = temp.path().join("quiet.mkv");
    std::fs::write(&input, b"synthetic").unwrap();

    let mut limits = test_limits(1, 2);
    limits.preempt_after = Duration::from_millis(150);
    limits.queue_wait = Duration::from_secs(5);

    let service = start_service(temp.path(), &ffmpeg, software_hw(), limits).await;

    service
        .on_demand_segment(
            "hls-quiet",
            &input,
            TranscodeKind::Transcode,
            None,
            0,
            false,
            None,
        )
        .await
        .expect("HLS acquires the single slot");
    assert_eq!(service.resources().await.slots_in_use, 1);

    // Wait past preempt_after so the on-demand HLS encoder is eligible for preemption.
    tokio::time::sleep(Duration::from_millis(250)).await;

    let dlna = service
        .start_progressive_stream(
            "dlna-urgent",
            &input,
            TranscodeKind::Remux,
            false,
            None,
            None,
        )
        .await
        .expect("waiting progressive DLNA should preempt the quiet on-demand HLS encoder");
    let resources = service.resources().await;
    assert_eq!(resources.slots_in_use, 1);
    assert_eq!(resources.progressive_streams, 1);
    assert!(
        resources.preempted >= 1,
        "expected quiet HLS preemption, got {resources:?}"
    );

    // After DLNA finishes/disconnects, HLS recovers cleanly on the same session.
    drop(dlna);
    assert_eq!(service.resources().await.slots_in_use, 0);

    service
        .on_demand_segment(
            "hls-quiet",
            &input,
            TranscodeKind::Transcode,
            None,
            1,
            false,
            None,
        )
        .await
        .expect("HLS recovers after progressive DLNA releases the slot");
    assert_eq!(service.resources().await.slots_in_use, 1);
    assert_eq!(service.active_progressive_count(), 0);

    service.stop().await.unwrap();
    assert_eq!(direct_media_children(), 0);
}

#[tokio::test]
async fn shutdown_aborts_queued_waiters_kills_stalled_streams_and_recovers_on_restart() {
    let _guard = MEDIA_TEST.lock().await;
    let temp = tempfile::tempdir().unwrap();
    let ffmpeg = sleeping_ffmpeg(temp.path());
    let input = temp.path().join("shutdown.mkv");
    std::fs::write(&input, b"synthetic").unwrap();

    let service = start_service(temp.path(), &ffmpeg, software_hw(), test_limits(2, 4)).await;

    // 1 active HLS encoder + 1 active stalled progressive DLNA stream.
    service
        .on_demand_segment(
            "hls-active",
            &input,
            TranscodeKind::Transcode,
            None,
            0,
            false,
            None,
        )
        .await
        .unwrap();
    let mut stalled_dlna = service
        .start_progressive_stream(
            "dlna-stalled",
            &input,
            TranscodeKind::Remux,
            false,
            None,
            None,
        )
        .await
        .unwrap();

    // Actively poll the stalled progressive stream on a background task (stdout has no data,
    // so only cancellation wakeup can terminate it).
    let polled_dlna = tokio::spawn(async move { stalled_dlna.next().await });

    // 1 queued HLS waiter + 1 queued progressive DLNA waiter.
    let queued_hls = {
        let service = Arc::clone(&service);
        let input = input.clone();
        tokio::spawn(async move {
            service
                .on_demand_segment(
                    "hls-queued",
                    &input,
                    TranscodeKind::Transcode,
                    None,
                    0,
                    false,
                    None,
                )
                .await
        })
    };
    let queued_dlna = {
        let service = Arc::clone(&service);
        let input = input.clone();
        tokio::spawn(async move {
            service
                .start_progressive_stream(
                    "dlna-queued",
                    &input,
                    TranscodeKind::Remux,
                    false,
                    None,
                    None,
                )
                .await
        })
    };

    wait_until(
        Duration::from_secs(5),
        "2 slots active and 2 queued",
        || async {
            let r = service.resources().await;
            r.slots_in_use == 2 && r.progressive_streams == 1 && r.queued == 2
        },
    )
    .await;

    let stop_started = Instant::now();
    service.stop().await.unwrap();
    assert!(
        stop_started.elapsed() < Duration::from_secs(5),
        "stop() should complete promptly"
    );

    // Polled progressive stream woke up immediately on shutdown and returned EOF (None).
    let stream_next = tokio::time::timeout(Duration::from_secs(3), polled_dlna)
        .await
        .expect("polled progressive stream must wake on shutdown")
        .unwrap();
    assert!(stream_next.is_none());

    // Both queued waiters aborted immediately with Unavailable (not Busy/Timeout, no refused count).
    let hls_res = tokio::time::timeout(Duration::from_secs(3), queued_hls)
        .await
        .expect("queued HLS waiter must wake on shutdown")
        .unwrap();
    let hls_err = hls_res.unwrap_err();
    assert!(
        is_unavailable(&hls_err),
        "expected TranscodeUnavailable, got: {hls_err:?}"
    );
    assert!(busy_reason(&hls_err).is_none());

    let dlna_res = tokio::time::timeout(Duration::from_secs(3), queued_dlna)
        .await
        .expect("queued DLNA waiter must wake on shutdown")
        .unwrap();
    assert!(matches!(dlna_res, Err(ProgressiveStreamError::Unavailable)));

    let after_stop = service.resources().await;
    assert_eq!(after_stop.slots_in_use, 0);
    assert_eq!(after_stop.queued, 0);
    assert_eq!(after_stop.progressive_streams, 0);
    assert_eq!(after_stop.sessions, 0);
    assert_eq!(after_stop.refused, 0);
    assert_eq!(direct_media_children(), 0);

    // Requests arriving while stopped fail cleanly with Unavailable.
    assert!(matches!(
        service
            .start_progressive_stream(
                "dlna-stopped",
                &input,
                TranscodeKind::Remux,
                false,
                None,
                None
            )
            .await,
        Err(ProgressiveStreamError::Unavailable)
    ));
    let hls_stopped = service
        .on_demand_segment(
            "hls-stopped",
            &input,
            TranscodeKind::Transcode,
            None,
            0,
            false,
            None,
        )
        .await
        .unwrap_err();
    assert!(is_unavailable(&hls_stopped));

    // Restart recovers cleanly for both HLS and progressive DLNA.
    service.start().await.unwrap();
    let recovered_dlna = service
        .start_progressive_stream(
            "dlna-recovered",
            &input,
            TranscodeKind::Remux,
            false,
            None,
            None,
        )
        .await
        .expect("progressive DLNA works after restart");
    service
        .on_demand_segment(
            "hls-recovered",
            &input,
            TranscodeKind::Transcode,
            None,
            0,
            false,
            None,
        )
        .await
        .expect("HLS works after restart");
    assert_eq!(service.resources().await.slots_in_use, 2);
    drop(recovered_dlna);
    service.stop().await.unwrap();
    assert_eq!(direct_media_children(), 0);
}

#[tokio::test]
async fn simultaneous_mixed_real_ffmpeg_traffic_enforces_aggregate_limit_and_preserves_cast_limit_hw_fallback()
 {
    let _guard = MEDIA_TEST.lock().await;
    let temp = tempfile::tempdir().unwrap();
    let source = synthetic_h264_ac3(temp.path(), "mixed.mkv", 10);
    let (ffmpeg, log) = slow_failing_hw_ffmpeg(temp.path());

    // Fake render node so VAAPI probe passes, then real runs fail and fall back to software.
    let render_node = temp.path().join("renderD128");
    std::fs::write(&render_node, b"").unwrap();

    let mut limits = test_limits(2, 8);
    limits.queue_wait = Duration::from_secs(45);

    let service = start_service(
        temp.path(),
        &ffmpeg,
        HwConfig {
            preference: HwPreference::Auto,
            render_device: render_node,
        },
        limits,
    )
    .await;
    assert_eq!(service.hw_capability().await.active, "vaapi");

    let stop_sampler = Arc::new(AtomicBool::new(false));
    let sampler = {
        let service = Arc::clone(&service);
        let stop_sampler = Arc::clone(&stop_sampler);
        tokio::spawn(async move {
            let mut peak_slots = 0usize;
            let mut peak_encoders = 0usize;
            let mut peak_queued = 0usize;
            while !stop_sampler.load(Ordering::Relaxed) {
                let r = service.resources().await;
                let running = service.running_encoders().await;
                peak_slots = peak_slots.max(r.slots_in_use);
                peak_encoders = peak_encoders.max(running);
                peak_queued = peak_queued.max(r.queued);
                tokio::time::sleep(Duration::from_millis(40)).await;
            }
            (peak_slots, peak_encoders, peak_queued)
        })
    };

    let cast_limit = OutputLimit {
        max_height: 240,
        max_video_kbps: 800,
    };

    // Launch simultaneous mixed traffic exceeding max_concurrent=2:
    // 1. Cast limited HLS on-demand transcode (hits failing VAAPI -> falls back to software with Cast OutputLimit intact)
    let cast_hls = {
        let service = Arc::clone(&service);
        let source = source.clone();
        tokio::spawn(async move {
            let seg = service
                .on_demand_segment_limited(
                    "cast-limited",
                    &source,
                    TranscodeKind::Transcode,
                    None,
                    0,
                    false,
                    None,
                    Some(&cast_limit),
                )
                .await
                .unwrap()
                .unwrap();
            assert!(wait_for_file(&seg, Duration::from_secs(30)).await);
        })
    };

    // 2. Progressive DLNA remux reading chunks until EOF
    let dlna_remux = {
        let service = Arc::clone(&service);
        let source = source.clone();
        tokio::spawn(async move {
            let mut stream = service
                .start_progressive_stream(
                    "dlna-remux",
                    &source,
                    TranscodeKind::Remux,
                    false,
                    None,
                    None,
                )
                .await
                .unwrap();
            let mut total = 0usize;
            while let Some(chunk) = stream.next().await {
                total += chunk.unwrap().len();
            }
            assert!(total > 0, "DLNA remux produced no bytes");
        })
    };

    // 3. Progressive DLNA transcode with Cast OutputLimit that disconnects after first chunk
    let dlna_disconnect = {
        let service = Arc::clone(&service);
        let source = source.clone();
        tokio::spawn(async move {
            let mut stream = service
                .start_progressive_stream(
                    "dlna-tx-disconnect",
                    &source,
                    TranscodeKind::Transcode,
                    false,
                    None,
                    Some(&cast_limit),
                )
                .await
                .unwrap();
            let first = stream
                .next()
                .await
                .expect("expected first progressive chunk")
                .unwrap();
            assert!(!first.is_empty());
            // Disconnect mid-stream by dropping stream immediately.
            drop(stream);
        })
    };

    // 4. Browser packaged AudioTranscode (H.264 copy + AAC audio)
    let hls_audio_tx = {
        let service = Arc::clone(&service);
        let source = source.clone();
        tokio::spawn(async move {
            service
                .get_or_start_session_with_audio(
                    "browser-audio-tx",
                    &source,
                    TranscodeKind::AudioTranscode,
                    None,
                )
                .await
                .unwrap();
            let playlist = service
                .wait_for_packaged_playlist(
                    "browser-audio-tx",
                    &source,
                    TranscodeKind::AudioTranscode,
                    None,
                    Duration::from_secs(30),
                )
                .await
                .unwrap()
                .expect("packaged playlist should be created");
            assert!(std::fs::metadata(&playlist).unwrap().len() > 0);
        })
    };

    let (r1, r2, r3, r4) = tokio::join!(cast_hls, dlna_remux, dlna_disconnect, hls_audio_tx);
    r1.unwrap();
    r2.unwrap();
    r3.unwrap();
    r4.unwrap();

    // Wait for background HLS runs to finish cleanly and sweep resources.
    wait_until(Duration::from_secs(30), "all encoders finish", || async {
        service.running_encoders().await == 0
    })
    .await;
    service.sweep_resources().await;

    stop_sampler.store(true, Ordering::SeqCst);
    let (peak_slots, peak_encoders, _peak_queued) = sampler.await.unwrap();

    assert!(
        peak_slots <= 2,
        "shared SlotPool exceeded max_concurrent=2: peak_slots={peak_slots}"
    );
    assert!(
        peak_encoders <= 2,
        "aggregate running encoders exceeded max_concurrent=2: peak_encoders={peak_encoders}"
    );

    // Verify Cast OutputLimit survived BOTH the hardware VAAPI attempt AND the software fallback!
    let log_text = std::fs::read_to_string(&log).unwrap();
    let hw_limited = log_text.lines().any(|line| {
        line.contains("h264_vaapi")
            && line.contains("scale=-2:'min(ih,240)',format=nv12,hwupload")
            && line.contains("-maxrate 800k")
    });
    let sw_fallback_limited = log_text.lines().any(|line| {
        line.contains("libx264")
            && line.contains("-hls_flags temp_file")
            && line.contains("scale=-2:'min(ih,240)'")
            && line.contains("-maxrate 800k")
    });
    assert!(
        hw_limited,
        "expected VAAPI attempt to preserve Cast OutputLimit:\n{log_text}"
    );
    assert!(
        sw_fallback_limited,
        "expected software fallback after VAAPI failure to preserve Cast OutputLimit:\n{log_text}"
    );

    let final_res = service.resources().await;
    assert_eq!(final_res.slots_in_use, 0, "{final_res:?}");
    assert_eq!(final_res.queued, 0, "{final_res:?}");
    assert_eq!(final_res.progressive_streams, 0, "{final_res:?}");

    service.stop().await.unwrap();
    assert_eq!(hls_dirs(temp.path()), 0);
    assert_eq!(direct_media_children(), 0);
}

fn test_http_config(root: &Path) -> Config {
    let path = |name: &str| root.join(name).display().to_string();
    Config {
        host: Some("127.0.0.1".into()),
        port: 0,
        database_url: format!("sqlite://{}", path("mixed.db")),
        jwt_secret: String::new(),
        tvdb_api_key: None,
        tmdb_api_key: None,
        media_path: path("media"),
        downloads_path: path("downloads"),
        cache_path: path("cache"),
        ffmpeg_path: None,
        transcode_hw_accel: None,
        transcode_hw_device: None,
        session_path: path("session"),
        storage_backend: "local".into(),
        storage_path: path("storage"),
        backup_path: path("backups"),
        torrent_enable_dht: false,
        torrent_listen_port: 0,
        torrent_max_concurrent: 1,
        cast_auto_discovery: false,
        cast_discovery_interval_secs: 3600,
        cast_discovery_timeout_ms: 1500,
        cast_discovery_retention_days: 30,
        advertised_media_url: None,
        run_mode: RunMode::Server,
        tray_autostart: false,
        cors_origins: vec!["http://localhost:3003".into()],
        secure_cookies: false,
        trusted_proxies: Vec::new(),
        indexer_trusted_networks: Vec::new(),
    }
}

async fn gql_create(
    schema: &librarian::graphql::LibrarianSchema,
    entity: &str,
    input: Value,
) -> String {
    let field = format!("create{entity}");
    let node = format!("{}{}", entity[..1].to_ascii_lowercase(), &entity[1..]);
    let response = schema
        .execute(
            GqlRequest::new(format!(
                "mutation($input:Create{entity}Input!) {{ {field}(input:$input) {{ success error {node} {{ id }} }} }}"
            ))
            .variables(Variables::from_json(json!({ "input": input })))
            .data(AuthSubject::from_parts(
                "system",
                vec!["admin".into()],
                vec![],
                None,
            ))
            .data(librarian::graphql::AuthUser::system_admin()),
        )
        .await;
    assert!(response.errors.is_empty(), "{:?}", response.errors);
    let data = response.data.into_json().unwrap();
    assert_eq!(data[&field]["success"], json!(true), "{data}");
    data[&field][&node]["id"].as_str().unwrap().to_owned()
}

#[tokio::test]
async fn http_mixed_hls_dlna_busy_health_and_disconnect_recovery() {
    let _guard = MEDIA_TEST.lock().await;
    let temp = tempfile::tempdir().unwrap();
    let ffmpeg = streaming_sleep_ffmpeg(temp.path());
    let movie = temp.path().join("film.mkv");
    std::fs::write(&movie, b"synthetic-video").unwrap();

    let services = ServicesManager::builder()
        .add_service(DatabaseServiceConfig {
            database_url: format!("sqlite://{}", temp.path().join("mixed.db").display()),
            connect_timeout: Duration::from_secs(5),
        })
        .add_service(ObjectStorageServiceConfig {
            backend: "local".into(),
            local_path: temp.path().join("storage"),
        })
        .add_service(AuthConfig {
            jwt_secret: "mixed-streaming-test-jwt-secret-0123456789abcdef".to_string(),
            access_token_ttl_seconds: 15 * 60,
            refresh_token_ttl_seconds: 30 * 24 * 60 * 60,
        })
        .add_service(GraphqlServiceConfig { server_port: 0 })
        .add_service(CastServiceConfig {
            auto_discovery: false,
            ..Default::default()
        })
        .add_service(TranscodeServiceConfig {
            cache_path: temp.path().join("cache"),
            ffmpeg_path: ffmpeg.display().to_string(),
            hw: software_hw(),
            limits: test_limits(1, 0),
            ..Default::default()
        })
        .add_api_routes("health", |_| librarian::api::health::router())
        .add_api_routes("media", |_| librarian::api::media::router())
        .start()
        .await
        .unwrap();

    let auth = services.get_auth().await.unwrap();
    let login = auth
        .register(RegisterInput {
            email: "mixed-http@example.test".into(),
            name: "Mixed HTTP".into(),
            password: "mixed-http-test-password".into(),
            invite_token: None,
        })
        .await
        .unwrap();
    let token = login.tokens.access_token.clone();
    let authority = auth.authenticate_access_token(&token).await.unwrap();
    let schema = services
        .get_graphql()
        .await
        .unwrap()
        .schema()
        .await
        .unwrap();

    let library_id = gql_create(
        &schema,
        "Library",
        json!({
            "userId": authority.user_id,
            "name": "Mixed Media",
            "path": temp.path().display().to_string(),
            "libraryType": "movies",
            "autoScan": false,
            "autoOrganize": false,
            "namingPattern": "",
            "scanIntervalMinutes": 60,
            "watchForChanges": false,
            "scanning": false
        }),
    )
    .await;
    // HEVC MKV with known duration so browser HLS hits on-demand transcode.
    let file_id = gql_create(
        &schema,
        "MediaFile",
        json!({
            "libraryId": library_id,
            "path": movie.display().to_string(),
            "size": 15,
            "duration": 120,
            "container": "matroska,webm",
            "videoCodec": "hevc",
            "audioCodec": "aac",
            "contentType": "video",
            "isHdr": false,
            "addedAt": chrono::Utc::now().to_rfc3339()
        }),
    )
    .await;
    let dlna_details = librarian::services::cast::describe::DiscoveryDetails {
        protocol: librarian::services::cast::describe::PROTOCOL_DLNA.into(),
        dlna: Some(librarian::services::cast::describe::DlnaEndpoints {
            av_transport: Some(librarian::services::cast::describe::DlnaServiceEndpoint {
                service_type: "urn:schemas-upnp-org:service:AVTransport:1".into(),
                control_url: format!("http://{RECEIVER_IP}:9197/upnp/avt"),
                scpd_url: None,
            }),
            ..Default::default()
        }),
        ..Default::default()
    }
    .to_json();
    let device_id = gql_create(
        &schema,
        "CastDevice",
        json!({
            "name": "Synthetic DLNA Renderer",
            "address": RECEIVER_IP,
            "port": 9197,
            "deviceType": "DLNA_RENDERER",
            "isFavorite": false,
            "isManual": false,
            "enabled": true,
            "playbackSupported": true,
            "discoveryDetails": dlna_details
        }),
    )
    .await;
    let expires_at =
        CastGrantClaims::expiry_for_duration(chrono::Utc::now().timestamp(), Some(600));
    let session_id = gql_create(
        &schema,
        "CastSession",
        json!({
            "userId": authority.user_id,
            "mediaFileId": file_id,
            "deviceId": device_id,
            "streamUrl": format!("/api/media/{file_id}/dlna/stream"),
            "receiverAddress": RECEIVER_IP,
            "grantExpiresAt": chrono::DateTime::from_timestamp(expires_at, 0).unwrap().to_rfc3339(),
            "playbackDecision": "REMUX",
            "playerState": "STARTING",
            "currentPosition": 0.0,
            "duration": 120.0,
            "volume": 0.5,
            "isMuted": false,
            "startedAt": chrono::Utc::now().to_rfc3339()
        }),
    )
    .await;
    let claims = CastGrantClaims::new(
        session_id,
        file_id.clone(),
        authority.user_id.clone(),
        RECEIVER_IP.into(),
        expires_at,
        authority.session_id.to_string(),
        authority.roles.clone(),
        device_id,
        9197,
    );
    let grant = services
        .get_cast()
        .await
        .unwrap()
        .mint_grant(&claims)
        .unwrap();

    let db = services.get_database().await.unwrap().pool().clone();
    let app = build_app(AppState {
        db,
        schema,
        services: Arc::clone(&services),
        config: Arc::new(test_http_config(temp.path())),
    })
    .await;

    let send = |mut req: Request<Body>, ip: &str| {
        let peer: SocketAddr = format!("{ip}:50000").parse().unwrap();
        req.extensions_mut().insert(ConnectInfo(peer));
        app.clone().oneshot(req)
    };

    let dlna_url = format!(
        "/api/media/{file_id}/dlna/stream?castGrant={}&castMode=remux",
        urlencoding::encode(&grant)
    );

    // 1. Start progressive DLNA stream and read its first chunk so it holds the single shared slot.
    let dlna_res = send(
        Request::builder()
            .method(Method::GET)
            .uri(&dlna_url)
            .body(Body::empty())
            .unwrap(),
        RECEIVER_IP,
    )
    .await
    .unwrap();
    assert_eq!(dlna_res.status(), StatusCode::OK);
    let mut dlna_body = dlna_res.into_body().into_data_stream();
    let first_chunk = dlna_body
        .next()
        .await
        .expect("stream yielded chunk")
        .unwrap();
    assert_eq!(first_chunk.as_ref(), b"DLNA-CHUNK\n");

    // 2. /api/healthz shows 1/1 shared slot in use with 1 progressive stream.
    let health_res = send(
        Request::builder()
            .method(Method::GET)
            .uri("/api/healthz")
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .body(Body::empty())
            .unwrap(),
        "127.0.0.1",
    )
    .await
    .unwrap();
    assert_eq!(health_res.status(), StatusCode::OK);
    let health_json: Value =
        serde_json::from_slice(&to_bytes(health_res.into_body(), 64 * 1024).await.unwrap())
            .unwrap();
    assert_eq!(health_json["transcode_resources"]["slotsTotal"], json!(1));
    assert_eq!(health_json["transcode_resources"]["slotsInUse"], json!(1));
    assert_eq!(
        health_json["transcode_resources"]["progressiveStreams"],
        json!(1)
    );
    assert_eq!(health_json["transcode_resources"]["queued"], json!(0));

    // 3. HEAD on DLNA progressive stream still succeeds without needing a slot.
    let head_res = send(
        Request::builder()
            .method(Method::HEAD)
            .uri(&dlna_url)
            .body(Body::empty())
            .unwrap(),
        RECEIVER_IP,
    )
    .await
    .unwrap();
    assert_eq!(head_res.status(), StatusCode::OK);

    // 4. Browser HLS on-demand segment request is refused with 503 + Retry-After + no-store
    // because the progressive DLNA stream holds the single shared slot.
    let hls_busy = send(
        Request::builder()
            .method(Method::GET)
            .uri(format!("/api/media/{file_id}/hls/seg_000.ts"))
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .body(Body::empty())
            .unwrap(),
        "127.0.0.1",
    )
    .await
    .unwrap();
    assert_eq!(hls_busy.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(hls_busy.headers().get(header::RETRY_AFTER).unwrap(), "5");
    assert_eq!(
        hls_busy.headers().get(header::CACHE_CONTROL).unwrap(),
        "no-store"
    );

    // 5. Disconnect the DLNA client (drop body stream) -> slot and progressive count return to 0.
    drop(dlna_body);
    let transcode = services.get_transcode().await.unwrap();
    wait_until(
        Duration::from_secs(5),
        "slot released after HTTP DLNA disconnect",
        || async {
            let r = transcode.resources().await;
            r.slots_in_use == 0 && r.progressive_streams == 0
        },
    )
    .await;

    // 6. Now an HLS on-demand session takes the single slot -> progressive DLNA gets 503 + Retry-After + no-store.
    transcode
        .on_demand_segment(
            &file_id,
            &movie,
            TranscodeKind::Transcode,
            None,
            0,
            false,
            None,
        )
        .await
        .expect("HLS acquires freed slot");

    let dlna_busy = send(
        Request::builder()
            .method(Method::GET)
            .uri(&dlna_url)
            .body(Body::empty())
            .unwrap(),
        RECEIVER_IP,
    )
    .await
    .unwrap();
    assert_eq!(dlna_busy.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(dlna_busy.headers().get(header::RETRY_AFTER).unwrap(), "5");
    assert_eq!(
        dlna_busy.headers().get(header::CACHE_CONTROL).unwrap(),
        "no-store"
    );

    // /api/healthz reflects both refusals and the active HLS slot (0 progressive).
    let health_res2 = send(
        Request::builder()
            .method(Method::GET)
            .uri("/api/healthz")
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .body(Body::empty())
            .unwrap(),
        "127.0.0.1",
    )
    .await
    .unwrap();
    let health_json2: Value =
        serde_json::from_slice(&to_bytes(health_res2.into_body(), 64 * 1024).await.unwrap())
            .unwrap();
    assert_eq!(health_json2["transcode_resources"]["slotsInUse"], json!(1));
    assert_eq!(
        health_json2["transcode_resources"]["progressiveStreams"],
        json!(0)
    );
    assert_eq!(health_json2["transcode_resources"]["refused"], json!(2));

    services.stop_all().await.unwrap();
    assert_eq!(direct_media_children(), 0);
}
