//! Shared transcode slots, the HLS cache bounds and segment scans outside the registry lock
//! (design.md Q159, Q160), against synthetic media.
//!
//! "Slow input" is real ffmpeg behind a wrapper that adds `-re`, so every run reads its source
//! at playback speed, as it would from a slow share. Stand-ins replace ffmpeg where only the
//! bookkeeping matters. Run in the serialized, resource-capped lane: these spawn ffmpeg.
#![cfg(unix)]

use std::collections::BTreeMap;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use librarian::services::manager::{HealthStatus, Service, ServicesManager};
use librarian::services::transcode::hwaccel::{HwAccel, HwConfig, HwPreference};
use librarian::services::transcode::limits::SlotPool;
use librarian::services::transcode::service::busy_reason;
use librarian::services::transcode::session::{SessionKey, SessionRegistry, TranscodeSession};
use librarian::services::transcode::{
    TranscodeBusy, TranscodeKind, TranscodeLimits, TranscodeService, TranscodeServiceConfig,
};

const MIB: u64 = 1024 * 1024;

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

/// H.264 picture with a 5.1 AC-3 track (the audio-only conversion case).
fn h264_with_ac3(dir: &Path, name: &str, seconds: u32) -> PathBuf {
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
        .expect("run ffmpeg");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    path
}

fn write_script(path: &Path, body: &str) {
    std::fs::write(path, body).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

/// Real ffmpeg that reads its input at playback speed. Runs `fail_when` matches (a shell
/// `case` pattern over the arguments) fail at once, as a broken device or an unpackageable
/// copy would. It claims a VAAPI encoder, whose probe (to the null muxer) passes. Every call
/// is logged.
fn slow_ffmpeg(dir: &Path, fail_when: &str) -> (PathBuf, PathBuf) {
    let script = dir.join("slow-ffmpeg");
    let log = dir.join("slow-ffmpeg.log");
    write_script(
        &script,
        &format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{log}'\ncase \" $* \" in\n  *\" -version \"*) exec '{real}' -version;;\n  *\" -encoders \"*) printf ' V..... libx264              libx264 H.264\\n V....D h264_vaapi           stand-in\\n'; exit 0;;\n  {fail_when}) echo 'stand-in failure' >&2; exit 1;;\n  *\" -f null \"*) exit 0;;\nesac\nexec '{real}' -re \"$@\"\n",
            log = log.display(),
            real = real_ffmpeg().display(),
        ),
    );
    (script, log)
}

/// An "encoder" that writes nothing and runs until stopped: for cache and slot bookkeeping.
fn idle_ffmpeg(dir: &Path) -> PathBuf {
    let script = dir.join("idle-ffmpeg");
    write_script(
        &script,
        "#!/bin/sh\ncase \" $* \" in\n  *\" -version \"*|*\" -encoders \"*) exit 0;;\nesac\nexec sleep 300\n",
    );
    script
}

fn calls(log: &Path, needle: &str) -> usize {
    std::fs::read_to_string(log)
        .unwrap_or_default()
        .lines()
        .filter(|line| line.contains(needle))
        .count()
}

async fn start(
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
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    service
}

fn software() -> HwConfig {
    HwConfig {
        preference: HwPreference::Software,
        render_device: PathBuf::from("/nonexistent/renderD128"),
    }
}

/// Limits for tests: the background sweep is effectively off (tests sweep explicitly), and
/// nothing is preempted or stopped for idleness unless a test says so.
fn limits(max_concurrent: usize, max_queue: usize) -> TranscodeLimits {
    TranscodeLimits {
        max_concurrent,
        max_queue,
        queue_wait: Duration::from_secs(60),
        cache_max_bytes: 10 * 1024 * MIB,
        min_free_bytes: 0,
        protect_window: Duration::from_secs(3600),
        encoder_idle_stop: Duration::from_secs(3600),
        preempt_after: Duration::from_secs(3600),
        sweep_interval: Duration::from_secs(3600),
    }
}

async fn wait_for_file(path: &Path, timeout: Duration) -> Option<Duration> {
    let started = Instant::now();
    while started.elapsed() < timeout {
        if std::fs::metadata(path).is_ok_and(|metadata| metadata.len() > 0) {
            return Some(started.elapsed());
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    None
}

fn hls_dirs(temp: &Path) -> usize {
    std::fs::read_dir(temp.join("cache/hls")).map_or(0, |entries| entries.count())
}

fn dir_bytes(dir: &Path) -> u64 {
    walk_bytes(dir)
}

fn walk_bytes(dir: &Path) -> u64 {
    std::fs::read_dir(dir).map_or(0, |entries| {
        entries
            .flatten()
            .map(|entry| match entry.metadata() {
                Ok(metadata) if metadata.is_dir() => walk_bytes(&entry.path()),
                Ok(metadata) => metadata.len(),
                Err(_) => 0,
            })
            .sum()
    })
}

/// This process's ffmpeg children: `(count, total resident KiB)`, from `/proc`.
fn ffmpeg_children() -> (usize, u64) {
    let me = std::process::id().to_string();
    let mut count = 0;
    let mut rss_kib = 0;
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
        if field("PPid:") != me || !field("Name:").starts_with("ffmpeg") {
            continue;
        }
        count += 1;
        rss_kib += field("VmRSS:")
            .trim_end_matches("kB")
            .trim()
            .parse::<u64>()
            .unwrap_or(0);
    }
    (count, rss_kib)
}

/// CPU seconds of this process and its reaped children so far.
fn cpu_seconds() -> f64 {
    let read = |who| {
        let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
        // SAFETY: `usage` is a valid, zeroed `rusage` that only this call writes.
        unsafe { libc::getrusage(who, &mut usage) };
        let seconds = |time: libc::timeval| time.tv_sec as f64 + time.tv_usec as f64 / 1e6;
        seconds(usage.ru_utime) + seconds(usage.ru_stime)
    };
    read(libc::RUSAGE_SELF) + read(libc::RUSAGE_CHILDREN)
}

#[derive(Debug, Default, Clone)]
struct Peaks {
    encoders: usize,
    slots_in_use: usize,
    queued: usize,
    rss_mib: u64,
    cache_mib: u64,
}

/// Sample ffmpeg children, slots and the cache every 100 ms until stopped.
fn sample(
    service: Arc<TranscodeService>,
    cache: PathBuf,
    stop: Arc<AtomicBool>,
) -> tokio::task::JoinHandle<Peaks> {
    tokio::spawn(async move {
        let mut peaks = Peaks::default();
        while !stop.load(Ordering::SeqCst) {
            let (encoders, rss_kib) = ffmpeg_children();
            let resources = service.resources().await;
            peaks.encoders = peaks.encoders.max(encoders);
            peaks.slots_in_use = peaks.slots_in_use.max(resources.slots_in_use);
            peaks.queued = peaks.queued.max(resources.queued);
            peaks.rss_mib = peaks.rss_mib.max(rss_kib / 1024);
            peaks.cache_mib = peaks.cache_mib.max(dir_bytes(&cache) / MIB);
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        peaks
    })
}

async fn on_demand(
    service: &TranscodeService,
    file: &str,
    source: &Path,
    segment: u32,
) -> anyhow::Result<PathBuf> {
    Ok(service
        .on_demand_segment(
            file,
            source,
            TranscodeKind::Transcode,
            None,
            segment,
            false,
            None,
        )
        .await?
        .expect("segment inside the file"))
}

fn busy(result: anyhow::Result<impl std::fmt::Debug>) -> TranscodeBusy {
    let error = result.expect_err("expected the request to be refused");
    busy_reason(&error)
        .cloned()
        .unwrap_or_else(|| panic!("not a busy refusal: {error:#}"))
}

/// Encoders never exceed the slots; a full queue refuses at once; a waiter that gives up or
/// times out leaves no trace; a seek keeps its own slot and does not queue behind others.
// Child counts cover the entire test binary. Keep independent fixtures apart
// while each test drives concurrent requests against its own service.
static MEDIA_TEST: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_sessions_share_bounded_slots_with_a_fair_queue() {
    let _guard = MEDIA_TEST.lock().await;
    let temp = tempfile::tempdir().unwrap();
    let source = h264_with_ac3(temp.path(), "film.mkv", 60);
    let (ffmpeg, _log) = slow_ffmpeg(temp.path(), "*NEVER*");
    let mut bounds = limits(2, 1);
    bounds.queue_wait = Duration::from_secs(3);
    let service = start(temp.path(), &ffmpeg, software(), bounds).await;
    let stop = Arc::new(AtomicBool::new(false));
    let sampler = sample(service.clone(), temp.path().join("cache"), stop.clone());

    let first_a = on_demand(&service, "a", &source, 0).await.unwrap();
    let first_b = on_demand(&service, "b", &source, 0).await.unwrap();
    assert_eq!(service.resources().await.slots_in_use, 2);

    // A third viewer waits in line; a fourth finds the line full and is refused at once.
    let waiting = {
        let service = service.clone();
        let source = source.clone();
        tokio::spawn(async move { on_demand(&service, "c", &source, 0).await })
    };
    while service.resources().await.queued == 0 {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let refused_at = Instant::now();
    assert!(matches!(
        busy(on_demand(&service, "d", &source, 0).await),
        TranscodeBusy::QueueFull {
            slots: 2,
            queued: 1
        }
    ));
    assert!(refused_at.elapsed() < Duration::from_millis(500));

    // Both slots are busy, yet a seek within a running session starts at once: its slot
    // moves with it.
    let seek_at = Instant::now();
    let seek = on_demand(&service, "a", &source, 6).await.unwrap();
    assert!(seek_at.elapsed() < Duration::from_secs(2));
    let seek_delay = wait_for_file(&seek, Duration::from_secs(30)).await;
    assert!(seek_delay.is_some(), "seek segment never appeared");

    // The waiter times out: the queue empties and no slot is lost.
    assert!(matches!(
        busy(waiting.await.unwrap()),
        TranscodeBusy::Timeout { slots: 2, .. }
    ));
    let resources = service.resources().await;
    assert_eq!((resources.queued, resources.slots_in_use), (0, 2));

    // A client that goes away while queued leaves the line.
    let gone = {
        let service = service.clone();
        let source = source.clone();
        tokio::spawn(async move { on_demand(&service, "e", &source, 0).await })
    };
    while service.resources().await.queued == 0 {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    gone.abort();
    let _ = gone.await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(service.resources().await.queued, 0);

    // "a" moved on to segment 6 before its segment 0 was written, so only "b" is checked.
    let _ = first_a;
    assert!(
        wait_for_file(&first_b, Duration::from_secs(30))
            .await
            .is_some()
    );
    stop.store(true, Ordering::SeqCst);
    let peaks = sampler.await.unwrap();
    println!(
        "slots 2 / queue 1: peak {} ffmpeg, {} slots, {} queued, {} MiB RSS, {} MiB cache; seek under full slots served in {:?}",
        peaks.encoders,
        peaks.slots_in_use,
        peaks.queued,
        peaks.rss_mib,
        peaks.cache_mib,
        seek_delay
    );
    assert!(peaks.encoders <= 2, "{peaks:?}");
    assert!(peaks.slots_in_use <= 2, "{peaks:?}");

    service.stop().await.unwrap();
    assert_eq!(service.resources().await.slots_in_use, 0);
    assert_eq!(ffmpeg_children().0, 0);
    assert_eq!(hls_dirs(temp.path()), 0);
}

/// A waiting viewer takes the slot of a session that has gone quiet; encoders nobody asks
/// anything of are stopped; a resume after either starts a new run where it is asked for.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn quiet_encoders_are_preempted_and_idle_ones_stopped_then_resume() {
    let _guard = MEDIA_TEST.lock().await;
    let temp = tempfile::tempdir().unwrap();
    let source = h264_with_ac3(temp.path(), "film.mkv", 60);
    let (ffmpeg, log) = slow_ffmpeg(temp.path(), "*NEVER*");
    let mut bounds = limits(1, 4);
    bounds.preempt_after = Duration::from_secs(1);
    bounds.encoder_idle_stop = Duration::from_secs(2);
    let service = start(temp.path(), &ffmpeg, software(), bounds).await;

    let a0 = on_demand(&service, "a", &source, 0).await.unwrap();
    assert!(wait_for_file(&a0, Duration::from_secs(30)).await.is_some());
    // "a" is paused (nothing asked for 1 s): "b" takes its slot.
    tokio::time::sleep(Duration::from_millis(1200)).await;
    let started = Instant::now();
    let b0 = on_demand(&service, "b", &source, 0).await.unwrap();
    let admitted = started.elapsed();
    assert!(admitted < Duration::from_secs(3), "{admitted:?}");
    assert_eq!(service.resources().await.preempted, 1);
    assert!(wait_for_file(&b0, Duration::from_secs(30)).await.is_some());

    // Resuming "a" further on starts a new run there.
    tokio::time::sleep(Duration::from_millis(1200)).await;
    let a3 = on_demand(&service, "a", &source, 3).await.unwrap();
    let resume = wait_for_file(&a3, Duration::from_secs(30)).await;
    assert!(resume.is_some());
    assert_eq!(calls(&log, "-ss 18"), 1, "resume restarted at 18 s");

    // Nobody asks anything for 2 s: the sweep stops the encoder and frees the slot; the
    // segments already written stay and are still served.
    tokio::time::sleep(Duration::from_millis(2500)).await;
    service.sweep_resources().await;
    let resources = service.resources().await;
    assert_eq!(resources.slots_in_use, 0);
    assert!(resources.idle_encoders_stopped >= 1);
    assert_eq!(service.running_encoders().await, 0);
    assert_eq!(on_demand(&service, "a", &source, 3).await.unwrap(), a3);
    assert_eq!(service.resources().await.slots_in_use, 0);
    println!(
        "preempted admission {admitted:?}; resume at segment 3 after preemption served in {resume:?}"
    );
    service.stop().await.unwrap();
    assert_eq!(ffmpeg_children().0, 0);
}

/// Hardware retries, the packaged software fallback and audio-only conversion under load:
/// every retry reuses its slot, encoders never exceed the slots, every request is answered,
/// and when the runs end every slot is free and shutdown leaves nothing behind.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn hardware_retries_and_fallbacks_under_load_release_every_slot() {
    let _guard = MEDIA_TEST.lock().await;
    let temp = tempfile::tempdir().unwrap();
    let source = h264_with_ac3(temp.path(), "film.mkv", 12);
    let broken = temp.path().join("badcopy.mkv");
    std::fs::copy(&source, &broken).unwrap();
    // Hardware runs fail to start; copying `badcopy` fails as an unpackageable stream would.
    let (ffmpeg, log) = slow_ffmpeg(
        temp.path(),
        "*h264_vaapi*hls*|*badcopy*-c:v\\ copy*|*-c:v\\ copy*badcopy*",
    );
    let device = temp.path().join("renderD128");
    std::fs::write(&device, b"").unwrap();
    let mut bounds = limits(2, 8);
    bounds.queue_wait = Duration::from_secs(60);
    let service = start(
        temp.path(),
        &ffmpeg,
        HwConfig {
            preference: HwPreference::Only(HwAccel::Vaapi),
            render_device: device,
        },
        bounds,
    )
    .await;
    assert_eq!(service.hw_capability().await.active, "vaapi");

    let stop = Arc::new(AtomicBool::new(false));
    let sampler = sample(service.clone(), temp.path().join("cache"), stop.clone());
    let cpu_before = cpu_seconds();
    let started = Instant::now();
    let mut clients = Vec::new();
    for file in ["hw-1", "hw-2"] {
        let service = service.clone();
        let source = source.clone();
        clients.push(tokio::spawn(async move {
            let segment = on_demand(&service, file, &source, 0).await?;
            wait_for_file(&segment, Duration::from_secs(60))
                .await
                .ok_or_else(|| anyhow::anyhow!("{file}: no segment"))?;
            anyhow::Ok(format!("{file}: segment 0 in {:?}", started.elapsed()))
        }));
    }
    for (file, input) in [("audio", source.clone()), ("badcopy", broken.clone())] {
        let service = service.clone();
        clients.push(tokio::spawn(async move {
            service
                .get_or_start_session_with_audio(file, &input, TranscodeKind::AudioTranscode, None)
                .await?;
            let playlist = service
                .wait_for_packaged_playlist(
                    file,
                    &input,
                    TranscodeKind::AudioTranscode,
                    None,
                    Duration::from_secs(60),
                )
                .await?
                .ok_or_else(|| anyhow::anyhow!("{file}: playlist timed out"))?;
            wait_for_file(
                &playlist.with_file_name("seg_000.ts"),
                Duration::from_secs(60),
            )
            .await
            .ok_or_else(|| anyhow::anyhow!("{file}: no segment"))?;
            anyhow::Ok(format!(
                "{file}: playlist and segment 0 in {:?}",
                started.elapsed()
            ))
        }));
    }
    let mut answered = Vec::new();
    for client in clients {
        answered.push(client.await.unwrap().unwrap());
    }
    // Software retries for both hardware sessions; one fallback for the broken copy.
    assert_eq!(calls(&log, "-c:v h264_vaapi") - calls(&log, "-f null"), 2);
    assert_eq!(calls(&log, "badcopy"), 2);

    // Let every run finish (12 s of input at playback speed), then sweep.
    let finish = Instant::now();
    while service.running_encoders().await > 0 {
        assert!(
            finish.elapsed() < Duration::from_secs(60),
            "runs never finished"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    service.sweep_resources().await;
    stop.store(true, Ordering::SeqCst);
    let peaks = sampler.await.unwrap();
    let cpu = cpu_seconds() - cpu_before;
    let resources = service.resources().await;
    println!(
        "load (2 slots; 2 on-demand with failing hardware, 1 audio-only, 1 failing copy): {answered:?}; peak {} ffmpeg / {} slots / {} queued, {} MiB RSS, {} MiB cache; {cpu:.1} CPU-s in {:?}; {}",
        peaks.encoders,
        peaks.slots_in_use,
        peaks.queued,
        peaks.rss_mib,
        peaks.cache_mib,
        started.elapsed(),
        resources.summary()
    );
    assert!(peaks.encoders <= 2, "{peaks:?}");
    assert_eq!(resources.slots_in_use, 0, "{resources:?}");
    assert_eq!(resources.queued, 0);
    assert_eq!(resources.sessions, 4);

    service.stop().await.unwrap();
    assert_eq!(ffmpeg_children().0, 0);
    assert_eq!(hls_dirs(temp.path()), 0);
}

fn fill(dir: &Path, segments: impl IntoIterator<Item = u32>, bytes: usize) {
    let data = vec![0x47u8; bytes];
    for segment in segments {
        std::fs::write(dir.join(format!("seg_{segment:03}.ts")), &data).unwrap();
    }
}

/// Over its size bound the cache evicts unused sessions least recently used first, then
/// prunes on-demand segments behind the viewer, and never touches what is being watched.
/// With no room left (an exhausted disk) new runs are refused, health degrades, and what is
/// already on disk is still served.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_cache_stays_in_bounds_and_refuses_new_runs_when_full() {
    let _guard = MEDIA_TEST.lock().await;
    let temp = tempfile::tempdir().unwrap();
    let ffmpeg = idle_ffmpeg(temp.path());
    let source = temp.path().join("film.mkv");
    std::fs::write(&source, b"stand-in").unwrap();
    let mut bounds = limits(4, 4);
    bounds.cache_max_bytes = 30 * MIB;
    bounds.protect_window = Duration::from_secs(1);
    let service = start(temp.path(), &ffmpeg, software(), bounds).await;

    let old = on_demand(&service, "old", &source, 0).await.unwrap();
    let old_dir = old.parent().unwrap().to_path_buf();
    fill(&old_dir, 0..12, MIB as usize);
    let watched = on_demand(&service, "watched", &source, 0).await.unwrap();
    let watched_dir = watched.parent().unwrap().to_path_buf();
    fill(&watched_dir, 0..26, MIB as usize);
    // An orphan a failed start left behind.
    let orphan = temp.path().join("cache/hls/orphan");
    std::fs::create_dir_all(&orphan).unwrap();
    fill(&orphan, 0..2, MIB as usize);
    assert!(
        Command::new("touch")
            .args(["-d", "2 hours ago"])
            .arg(&orphan)
            .status()
            .unwrap()
            .success()
    );

    tokio::time::sleep(Duration::from_millis(1200)).await;
    // Still being watched: segment 20 is on disk.
    assert_eq!(
        on_demand(&service, "watched", &source, 20).await.unwrap(),
        watched_dir.join("seg_020.ts")
    );
    let pass = service.sweep_resources().await;
    println!("eviction pass: {pass:?}");
    assert_eq!(pass.orphans_removed, 1);
    assert_eq!(pass.sessions_evicted, 1);
    assert!(!old_dir.exists() && !orphan.exists());
    assert!(watched_dir.join("seg_000.ts").exists());
    assert!(pass.bytes_after <= 30 * MIB && !pass.full);

    // The viewer moves on to segment 40: pruning drops what is behind it, keeps the last
    // few segments and everything ahead.
    fill(&watched_dir, 26..41, MIB as usize);
    assert!(on_demand(&service, "watched", &source, 40).await.is_ok());
    let pass = service.sweep_resources().await;
    println!("pruning pass: {pass:?}");
    assert_eq!(pass.sessions_evicted, 0);
    assert!(pass.segments_pruned >= 11, "{pass:?}");
    assert!(!watched_dir.join("seg_000.ts").exists());
    for kept in 35..41 {
        assert!(watched_dir.join(format!("seg_{kept:03}.ts")).exists());
    }
    assert!(dir_bytes(&temp.path().join("cache/hls")) <= 30 * MIB);
    // Seeking back to a pruned segment starts a new run there rather than waiting for
    // the old one to "reach" a segment it already passed.
    let back = on_demand(&service, "watched", &source, 3).await.unwrap();
    assert_eq!(back, watched_dir.join("seg_003.ts"));
    assert!(service.running_encoders().await >= 1);

    // The disk "runs out": demand more free space than any volume has.
    let full = TranscodeLimits {
        min_free_bytes: u64::MAX / 2,
        ..limits(4, 4)
    };
    let temp2 = tempfile::tempdir().unwrap();
    let exhausted = start(temp2.path(), &ffmpeg, software(), full).await;
    let refusal = busy(on_demand(&exhausted, "new", &source, 0).await);
    assert!(
        matches!(refusal, TranscodeBusy::CacheFull(_)),
        "{refusal:?}"
    );
    assert_eq!(refusal.retry_after_secs(), 15);
    assert!(
        exhausted
            .get_or_start_session_with_audio("new", &source, TranscodeKind::Remux, None)
            .await
            .is_err()
    );
    let health = exhausted.health().await.unwrap();
    assert_eq!(health.status, HealthStatus::Degraded);
    assert!(health.message.unwrap().contains("cache"));
    let resources = exhausted.resources().await;
    assert!(resources.cache_full);
    assert_eq!(resources.slots_in_use, 0);
    exhausted.stop().await.unwrap();

    service.stop().await.unwrap();
    assert_eq!(hls_dirs(temp.path()), 0);
    assert_eq!(ffmpeg_children().0, 0);
}

/// Q160: a request for one session no longer holds the registry lock while it reads a large
/// segment directory, so other sessions' requests are not stalled behind it; and repeated
/// requests scan only what is new.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn segment_scans_do_not_stall_other_sessions() {
    let _guard = MEDIA_TEST.lock().await;
    const SEGMENTS: u32 = 40_000;
    let temp = tempfile::tempdir().unwrap();
    let registry = Arc::new(SessionRegistry::new());
    let pool = SlotPool::new(4, 4);

    let busy_dir = temp.path().join("busy");
    std::fs::create_dir_all(&busy_dir).unwrap();
    fill(&busy_dir, 0..SEGMENTS, 0);
    let busy_key = SessionKey::new("busy", TranscodeKind::Transcode, None);
    registry
        .insert(TranscodeSession::on_demand(
            "busy".into(),
            "busy".into(),
            busy_dir.clone(),
            TranscodeKind::Transcode,
            None,
        ))
        .await;
    // A run "encoding" from segment 0 that has written all of them.
    let child = tokio::process::Command::new("sleep")
        .arg("300")
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    assert!(
        registry
            .set_encoder(
                &busy_key,
                child,
                librarian::services::transcode::hwaccel::VideoEncoder::Software,
                pool.try_acquire().unwrap(),
            )
            .await
    );

    let other_dir = temp.path().join("other");
    std::fs::create_dir_all(&other_dir).unwrap();
    let other_key = SessionKey::new("other", TranscodeKind::Transcode, None);
    registry
        .insert(TranscodeSession::on_demand(
            "other".into(),
            "other".into(),
            other_dir,
            TranscodeKind::Transcode,
            None,
        ))
        .await;

    // Another viewer's requests, timed while the busy session is asked for repeatedly.
    let stop = Arc::new(AtomicBool::new(false));
    let probe = {
        let registry = registry.clone();
        let stop = stop.clone();
        let key = other_key.clone();
        tokio::spawn(async move {
            let mut latencies = Vec::new();
            while !stop.load(Ordering::SeqCst) {
                let started = Instant::now();
                registry.touch_variant(&key).await.unwrap();
                latencies.push(started.elapsed());
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
            latencies
        })
    };
    let mut plan_times = Vec::new();
    for _ in 0..200 {
        let started = Instant::now();
        // Just past what is written: the running encoder is about to write it.
        let plan = registry
            .plan_segment(&busy_key, SEGMENTS + 1)
            .await
            .unwrap();
        plan_times.push(started.elapsed());
        assert!(format!("{plan:?}").starts_with("Wait"), "{plan:?}");
    }
    stop.store(true, Ordering::SeqCst);
    let mut latencies = probe.await.unwrap();
    latencies.sort();
    let percentile = |p: usize| latencies[(latencies.len() - 1) * p / 100];
    let mut later: Vec<_> = plan_times[1..].to_vec();
    later.sort();
    println!(
        "{SEGMENTS} segments: first request {:?}, later requests median {:?}; other session touch over {} samples: p50 {:?}, p99 {:?}, max {:?}",
        plan_times[0],
        later[later.len() / 2],
        latencies.len(),
        percentile(50),
        percentile(99),
        latencies.last().unwrap()
    );
    // Later requests scan from where the last one stopped.
    assert!(later[later.len() / 2] * 5 < plan_times[0], "{plan_times:?}");
    // The cold scan took far longer than any wait the other viewer saw.
    assert!(*latencies.last().unwrap() < plan_times[0], "{latencies:?}");
    assert!(percentile(99) < Duration::from_millis(20));

    let histogram: BTreeMap<u128, usize> =
        latencies
            .iter()
            .fold(BTreeMap::new(), |mut counts, latency| {
                *counts.entry(latency.as_millis()).or_default() += 1;
                counts
            });
    println!("other-session latency histogram (ms -> samples): {histogram:?}");
    registry.kill_all().await;
}

/// Seeking and resuming beyond what a packaged (audio-only) variant has written, with slow
/// input and the other slots busy. Packaged variants cannot start mid-file, so the wait is
/// how long packaging takes to get there; this measures it against the segment route's 15 s.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn seek_and_resume_beyond_packaged_segments_under_load() {
    let _guard = MEDIA_TEST.lock().await;
    let temp = tempfile::tempdir().unwrap();
    let source = h264_with_ac3(temp.path(), "film.mkv", 60);
    let (ffmpeg, _log) = slow_ffmpeg(temp.path(), "*NEVER*");
    let service = start(temp.path(), &ffmpeg, software(), limits(3, 4)).await;
    let stop = Arc::new(AtomicBool::new(false));
    let sampler = sample(service.clone(), temp.path().join("cache"), stop.clone());

    // Load: two on-demand viewers hold the other slots.
    for file in ["load-1", "load-2"] {
        on_demand(&service, file, &source, 0).await.unwrap();
    }
    let started = Instant::now();
    let dir = service
        .get_or_start_session_with_audio("film", &source, TranscodeKind::AudioTranscode, None)
        .await
        .unwrap();
    let playlist = service
        .wait_for_packaged_playlist(
            "film",
            &source,
            TranscodeKind::AudioTranscode,
            None,
            Duration::from_secs(30),
        )
        .await
        .unwrap()
        .expect("playlist");
    let playlist_after = started.elapsed();

    // Seek to 36 s (segment 6) as soon as the playlist exists, as the segment route would:
    // it waits up to 15 s.
    let seek = dir.join("seg_006.ts");
    let within_route = wait_for_file(&seek, Duration::from_secs(15)).await;
    let seek_after = match within_route {
        Some(_) => started.elapsed(),
        None => {
            wait_for_file(&seek, Duration::from_secs(60))
                .await
                .expect("segment 6 eventually");
            started.elapsed()
        }
    };
    // Resume: the same variant asked for again later is reused and what is written is
    // served at once.
    let resumed_at = Instant::now();
    assert_eq!(
        service
            .get_or_start_session_with_audio("film", &source, TranscodeKind::AudioTranscode, None)
            .await
            .unwrap(),
        dir
    );
    assert_eq!(
        service
            .touch_session_with_audio("film", TranscodeKind::AudioTranscode, None)
            .await,
        Some(dir.clone())
    );
    assert!(dir.join("seg_003.ts").exists());
    let resume_after = resumed_at.elapsed();
    stop.store(true, Ordering::SeqCst);
    let peaks = sampler.await.unwrap();
    println!(
        "packaged audio-only, slow input, 3 slots busy: playlist after {playlist_after:?}; seek to segment 6 {} ({seek_after:?} after start); resume of written segments in {resume_after:?}; peak {} ffmpeg, {} MiB RSS, {} MiB cache",
        if within_route.is_some() {
            "served within the route's 15 s"
        } else {
            "NOT within the route's 15 s (player retries)"
        },
        peaks.encoders,
        peaks.rss_mib,
        peaks.cache_mib,
    );
    assert!(playlist.exists());
    assert!(resume_after < Duration::from_millis(500));
    assert!(peaks.encoders <= 3);
    service.stop().await.unwrap();
    assert_eq!(ffmpeg_children().0, 0);
}
