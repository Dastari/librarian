//! The ffmpeg runs behind a file's previews: crop readings and storyboard frames.
//!
//! Every input is opened with a fast seek (`-ss` before `-i`, `-noaccurate_seek`) and decodes a
//! handful of frames (crop) or one keyframe (`-skip_frame nokey`, storyboard), so a two-hour film
//! on a share is never read end to end. Several seek points share one ffmpeg run (a batch, design.md
//! Q165): each is its own input with its own filter chain, cut short by `trim` so nothing past
//! the frames needed is decoded. How wide a batch is comes from the caller's [`Pacing`], and every
//! open input holds one of [`MAX_BACKGROUND_DECODERS`] process-wide slots, so background previews
//! never run more decoders than that however they are called. Each run is single-threaded per
//! decoder at the lowest CPU priority and stops when its [`CancellationToken`] fires.
//!
//! Storyboard frames come back as raw RGB files in a work folder under the cache (never next to
//! the media) and are kept there until the sheets are drawn, so a job that stops part way (a
//! restart, a share going offline) picks up where it left off.

use std::future::Future;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command;
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;

use crate::graphql::entities::PictureCrop;
use crate::services::library_storage::{TOOL_PROTOCOL_WHITELIST, is_tool_url};

use super::cropdetect::{
    CROPDETECT_LIMIT, CropBox, CropDecision, FRAMES_PER_POINT, parse_cropdetect, sample_times,
    stable_crop,
};
use super::storyboard::StoryboardLayout;

/// One run may take this long (a slow share, a slow seek).
const RUN_TIMEOUT: Duration = Duration::from_secs(60);
const STDERR_LIMIT: u64 = 512 * 1024;
/// More than this share of frames failing (a quarter) means the sheets are not worth keeping.
const MAX_FAILED_FRAMES_NUMERATOR: u32 = 1;
const MAX_FAILED_FRAMES_DENOMINATOR: u32 = 4;
/// This many frames failing before any frame was decoded means the file has no usable picture.
const UNDECODABLE_AFTER: u32 = 4;
/// JPEG quality of a sheet.
const SHEET_QUALITY: u8 = 72;
/// At most this many background decoders (open seek points) at once, across all preview runs.
pub const MAX_BACKGROUND_DECODERS: usize = 4;
/// Holds the frame filter the tiles in a work folder were drawn with.
const FILTER_MARKER: &str = "filter.txt";

static DECODER_SLOTS: Semaphore = Semaphore::const_new(MAX_BACKGROUND_DECODERS);
static DECODER_LAUNCHES: AtomicU64 = AtomicU64::new(0);

/// How many ffmpeg runs the previews have started since the process began (for logs and the
/// benchmark).
pub fn decoder_launches() -> u64 {
    DECODER_LAUNCHES.load(Ordering::Relaxed)
}

/// How to run ffmpeg.
#[derive(Debug, Clone)]
pub struct Tools {
    pub ffmpeg: String,
}

/// A finished sheet, as JPEG.
pub struct Sheet {
    pub index: u32,
    pub jpeg: Vec<u8>,
}

/// A drawn storyboard and what it cost.
pub struct Rendered {
    pub sheets: Vec<Sheet>,
    /// ffmpeg runs started for it.
    pub runs: u32,
    /// Frames found in the work folder from an earlier, unfinished run.
    pub reused: u32,
    /// Frames ffmpeg could not give (drawn as the frame before).
    pub missing: u32,
}

/// Paces background runs: asked before each run how many seek points it may open, and may wait
/// first (while something is playing, say). The answer is capped at [`MAX_BACKGROUND_DECODERS`].
pub trait Pacing: Send + Sync {
    fn next_batch(&self) -> impl Future<Output = usize> + Send;
}

/// The same width every time, without waiting.
pub struct Steady(pub usize);

impl Pacing for Steady {
    async fn next_batch(&self) -> usize {
        self.0
    }
}

/// The run was stopped or could not start: nothing is known about the file, so the job is
/// tried again later rather than recorded as having no previews.
#[derive(Debug, thiserror::Error)]
pub enum Interrupted {
    #[error("the preview job was cancelled")]
    Cancelled,
    #[error("could not start ffmpeg: {0}")]
    CannotStart(std::io::Error),
}

/// Whether an error from this module means the job should simply be tried again later.
pub fn is_interrupted(error: &anyhow::Error) -> bool {
    error.downcast_ref::<Interrupted>().is_some()
}

/// Run at the lowest CPU priority: the server shares its machine with builds and playback.
fn lowly(program: &str) -> Command {
    let mut command = Command::new(program);
    #[cfg(unix)]
    {
        // SAFETY: `setpriority` is async-signal-safe and touches only the child being started.
        unsafe {
            command.pre_exec(|| {
                libc::setpriority(libc::PRIO_PROCESS, 0, 19);
                Ok(())
            });
        }
    }
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    command
}

/// One seek point as an input: single-threaded decoding from just before `seconds`.
fn seek_input(command: &mut Command, input: &str, seconds: f64, keyframes_only: bool) {
    // A file on a share is read through the loopback tool URL (design.md Q87).
    if is_tool_url(input) {
        command
            .arg("-protocol_whitelist")
            .arg(TOOL_PROTOCOL_WHITELIST);
    }
    if keyframes_only {
        command.args(["-skip_frame", "nokey"]);
    }
    command
        .args(["-threads", "1", "-noaccurate_seek", "-ss"])
        .arg(format!("{:.3}", seconds.max(0.0)))
        .arg("-i")
        .arg(input);
}

async fn read_limited<R: AsyncRead + Unpin>(reader: R, limit: u64) -> std::io::Result<Vec<u8>> {
    let mut output = Vec::new();
    reader.take(limit).read_to_end(&mut output).await?;
    Ok(output)
}

/// Run to completion holding `decoders` slots; stdout up to `stdout_limit` bytes, and stderr as
/// text. Cancelling kills the run.
async fn run(
    mut command: Command,
    stdout_limit: u64,
    decoders: usize,
    cancel: &CancellationToken,
) -> Result<(bool, Vec<u8>, String)> {
    let _slots = if decoders > 0 {
        let wanted = decoders.min(MAX_BACKGROUND_DECODERS) as u32;
        Some(tokio::select! {
            _ = cancel.cancelled() => return Err(Interrupted::Cancelled.into()),
            slots = DECODER_SLOTS.acquire_many(wanted) => slots.context("Decoder slots closed")?,
        })
    } else {
        None
    };
    if cancel.is_cancelled() {
        return Err(Interrupted::Cancelled.into());
    }
    let mut child = command.spawn().map_err(Interrupted::CannotStart)?;
    DECODER_LAUNCHES.fetch_add(1, Ordering::Relaxed);
    let stdout = child.stdout.take().context("ffmpeg has no stdout")?;
    let stderr = child.stderr.take().context("ffmpeg has no stderr")?;
    let work = async {
        let (stdout, stderr, status) = tokio::join!(
            read_limited(stdout, stdout_limit),
            read_limited(stderr, STDERR_LIMIT),
            child.wait()
        );
        Ok::<_, std::io::Error>((stdout?, stderr?, status?))
    };
    let finished = tokio::select! {
        _ = cancel.cancelled() => None,
        finished = tokio::time::timeout(RUN_TIMEOUT, work) => Some(finished),
    };
    match finished {
        Some(Ok(Ok((stdout, stderr, status)))) => Ok((
            status.success(),
            stdout,
            String::from_utf8_lossy(&stderr).into_owned(),
        )),
        Some(Ok(Err(error))) => Err(error).context("ffmpeg failed"),
        Some(Err(_)) => {
            let _ = child.kill().await;
            bail!("ffmpeg took longer than {} seconds", RUN_TIMEOUT.as_secs())
        }
        None => {
            let _ = child.kill().await;
            Err(Interrupted::Cancelled.into())
        }
    }
}

/// The width the pacing allows now, at least one and never more than the slots.
async fn batch_width(pacing: &impl Pacing, cancel: &CancellationToken) -> Result<usize> {
    let width = tokio::select! {
        _ = cancel.cancelled() => return Err(Interrupted::Cancelled.into()),
        width = pacing.next_batch() => width,
    };
    Ok(width.clamp(1, MAX_BACKGROUND_DECODERS))
}

/// Split a `cropdetect` log from a run with several inputs into one log per filter instance
/// (`Parsed_cropdetect_<n>`), in the order the instances appear in the graph.
pub fn split_cropdetect_logs(log: &str) -> Vec<String> {
    let mut groups: Vec<(u32, String)> = Vec::new();
    for line in log.lines() {
        let Some(rest) = line.split("Parsed_cropdetect_").nth(1) else {
            continue;
        };
        let Some(instance) = rest
            .split(|c: char| !c.is_ascii_digit())
            .next()
            .and_then(|digits| digits.parse::<u32>().ok())
        else {
            continue;
        };
        match groups.iter_mut().find(|(seen, _)| *seen == instance) {
            Some((_, text)) => {
                text.push_str(line);
                text.push('\n');
            }
            None => groups.push((instance, format!("{line}\n"))),
        }
    }
    groups.sort_by_key(|(instance, _)| *instance);
    groups.into_iter().map(|(_, text)| text).collect()
}

/// Crop readings at `points`, all in one run. `None` when the run failed outright (one bad seek
/// point can stop the others), so the points are read again one at a time.
async fn read_crop_points(
    tools: &Tools,
    input: &str,
    points: &[f64],
    cancel: &CancellationToken,
) -> Result<Option<Vec<CropBox>>> {
    let mut command = lowly(&tools.ffmpeg);
    command.args(["-hide_banner", "-nostdin", "-nostats", "-loglevel", "info"]);
    for seconds in points {
        seek_input(&mut command, input, *seconds, false);
    }
    let graph = (0..points.len())
        .map(|k| {
            format!(
                "[{k}:v:0]trim=end_frame={FRAMES_PER_POINT},cropdetect=limit={CROPDETECT_LIMIT}:round=2:skip=0:reset=0[c{k}]"
            )
        })
        .collect::<Vec<_>>()
        .join(";");
    command
        .args(["-filter_complex_threads", "1", "-filter_complex"])
        .arg(graph);
    for k in 0..points.len() {
        command
            .arg("-map")
            .arg(format!("[c{k}]"))
            .arg("-frames:v")
            .arg(FRAMES_PER_POINT.to_string())
            .args(["-f", "null", "-"]);
    }
    let (success, _, log) = run(command, 0, points.len(), cancel).await?;
    if !success && points.len() > 1 {
        return Ok(None);
    }
    Ok(Some(
        split_cropdetect_logs(&log)
            .iter()
            .filter_map(|group| parse_cropdetect(group))
            .collect(),
    ))
}

/// Read the picture's shape at points across the file and settle it (design.md Q123).
pub async fn detect_crop(
    tools: &Tools,
    input: &str,
    duration_secs: f64,
    width: i32,
    height: i32,
    pacing: &impl Pacing,
    cancel: &CancellationToken,
) -> Result<CropDecision> {
    let points = sample_times(duration_secs);
    if points.is_empty() {
        return Ok(CropDecision::Inconclusive);
    }
    let mut readings: Vec<CropBox> = Vec::new();
    let mut next = 0;
    while next < points.len() {
        let width = batch_width(pacing, cancel).await?;
        let batch = &points[next..(next + width).min(points.len())];
        next += batch.len();
        match read_crop_points(tools, input, batch, cancel).await? {
            Some(found) => readings.extend(found),
            None => {
                for seconds in batch {
                    if let Some(found) =
                        read_crop_points(tools, input, std::slice::from_ref(seconds), cancel)
                            .await?
                    {
                        readings.extend(found);
                    }
                }
            }
        }
    }
    Ok(stable_crop(&readings, width, height))
}

/// Whether this ffmpeg can tone-map HDR (it has `zscale`). Asked once.
async fn can_tonemap(tools: &Tools) -> bool {
    static ANSWER: tokio::sync::OnceCell<bool> = tokio::sync::OnceCell::const_new();
    *ANSWER
        .get_or_init(|| async {
            let mut command = lowly(&tools.ffmpeg);
            command.args(["-hide_banner", "-filters"]);
            match run(command, 1024 * 1024, 0, &CancellationToken::new()).await {
                Ok((_, stdout, _)) => String::from_utf8_lossy(&stdout)
                    .lines()
                    .any(|line| line.split_whitespace().nth(1) == Some("zscale")),
                Err(_) => false,
            }
        })
        .await
}

fn frame_filter(layout: &StoryboardLayout, crop: Option<&PictureCrop>, tonemap: bool) -> String {
    let mut filters = Vec::new();
    if let Some(crop) = crop {
        filters.push(format!(
            "crop={}:{}:{}:{}",
            crop.width, crop.height, crop.left, crop.top
        ));
    }
    filters.push(format!(
        "scale={}:{}:flags=bilinear",
        layout.tile_width, layout.tile_height
    ));
    if tonemap {
        // HDR (PQ/HLG) to SDR, so previews are not washed out. Done after scaling: cheap.
        filters.push(
            "zscale=t=linear:npl=100,format=gbrpf32le,zscale=p=bt709,tonemap=tonemap=hable:desat=0,zscale=t=bt709:m=bt709:r=tv"
                .to_string(),
        );
    }
    filters.push("format=rgb24".to_string());
    filters.join(",")
}

fn tile_path(work_dir: &Path, index: u32) -> PathBuf {
    work_dir.join(format!("{index}.rgb"))
}

/// Whether tile `index` is already in the work folder, whole.
async fn has_tile(work_dir: &Path, index: u32, expected: usize) -> bool {
    tokio::fs::metadata(tile_path(work_dir, index))
        .await
        .is_ok_and(|meta| meta.len() == expected as u64)
}

/// Take the keyframes for tiles `indices` in one run, each written to the work folder. Returns
/// whether ffmpeg finished cleanly; a tile it could not take is simply not there afterwards.
#[allow(clippy::too_many_arguments)]
async fn grab_tiles(
    tools: &Tools,
    input: &str,
    duration_secs: f64,
    layout: &StoryboardLayout,
    filter: &str,
    indices: &[u32],
    work_dir: &Path,
    cancel: &CancellationToken,
) -> Result<bool> {
    let expected = (layout.tile_width * layout.tile_height * 3) as u64;
    let mut command = lowly(&tools.ffmpeg);
    command.args(["-hide_banner", "-nostdin", "-nostats", "-loglevel", "error"]);
    for index in indices {
        seek_input(
            &mut command,
            input,
            layout.frame_time(*index, duration_secs),
            true,
        );
    }
    let graph = (0..indices.len())
        .map(|k| format!("[{k}:v:0]trim=end_frame=1,{filter}[v{k}]"))
        .collect::<Vec<_>>()
        .join(";");
    // A fast seek lands on the keyframe before the point, stamped before zero; with the chain cut
    // to one frame, the default frame-rate sync would drop it and write nothing.
    command
        .args(["-vsync", "passthrough"])
        .args(["-filter_complex_threads", "1", "-filter_complex"])
        .arg(graph);
    let partial = |index: u32| work_dir.join(format!("{index}.rgb.part"));
    for (k, index) in indices.iter().enumerate() {
        command
            .arg("-map")
            .arg(format!("[v{k}]"))
            .args([
                "-frames:v",
                "1",
                "-f",
                "rawvideo",
                "-pix_fmt",
                "rgb24",
                "-y",
            ])
            .arg(partial(*index));
    }
    let outcome = run(command, 0, indices.len(), cancel).await;
    for index in indices {
        let part = partial(*index);
        let whole = tokio::fs::metadata(&part)
            .await
            .is_ok_and(|meta| meta.len() == expected);
        if whole && outcome.is_ok() {
            tokio::fs::rename(&part, tile_path(work_dir, *index))
                .await
                .context("Could not keep a storyboard frame")?;
        } else {
            let _ = tokio::fs::remove_file(&part).await;
        }
    }
    match outcome {
        Ok((success, _, _)) => Ok(success),
        // A timeout counts as frames not taken; a cancelled or unstartable run stops the job.
        Err(error) if is_interrupted(&error) => Err(error),
        Err(_) => Ok(false),
    }
}

/// Make the work folder hold tiles drawn with `filter`, emptying it if they were drawn otherwise.
async fn prepare_work_dir(work_dir: &Path, filter: &str) -> Result<()> {
    let marker = work_dir.join(FILTER_MARKER);
    if tokio::fs::read_to_string(&marker).await.ok().as_deref() != Some(filter) {
        let _ = tokio::fs::remove_dir_all(work_dir).await;
    }
    tokio::fs::create_dir_all(work_dir)
        .await
        .with_context(|| format!("Could not create '{}'", work_dir.display()))?;
    tokio::fs::write(&marker, filter)
        .await
        .context("Could not write the storyboard work marker")?;
    Ok(())
}

/// Draw the storyboard's sheets for `input`, keeping frames in `work_dir` as they are taken and
/// reusing any already there from an earlier, unfinished run. Fails when too many frames could
/// not be taken; returns [`Interrupted`] when cancelled or ffmpeg cannot start.
#[allow(clippy::too_many_arguments)]
pub async fn render_storyboard(
    tools: &Tools,
    input: &str,
    duration_secs: f64,
    layout: &StoryboardLayout,
    crop: Option<&PictureCrop>,
    hdr: bool,
    work_dir: &Path,
    pacing: &impl Pacing,
    cancel: &CancellationToken,
) -> Result<Rendered> {
    let expected = (layout.tile_width * layout.tile_height * 3) as usize;
    let mut runs = 0_u32;
    let mut tonemap = hdr && can_tonemap(tools).await;
    let mut filter = frame_filter(layout, crop, tonemap);
    prepare_work_dir(work_dir, &filter).await?;

    let mut pending = Vec::new();
    let mut taken = 0_u32;
    for index in 0..layout.frame_count {
        if has_tile(work_dir, index, expected).await {
            taken += 1;
        } else {
            pending.push(index);
        }
    }
    let reused = taken;
    let mut failed = 0_u32;
    let mut next = 0;
    while next < pending.len() {
        let width = batch_width(pacing, cancel).await?;
        let batch = &pending[next..(next + width).min(pending.len())];
        let clean = grab_tiles(
            tools,
            input,
            duration_secs,
            layout,
            &filter,
            batch,
            work_dir,
            cancel,
        )
        .await?;
        runs += 1;
        let mut missing = Vec::new();
        for index in batch {
            if !has_tile(work_dir, *index, expected).await {
                missing.push(*index);
            }
        }
        if !clean && batch.len() > 1 && !missing.is_empty() {
            // One bad seek point can stop the whole run: take the rest one at a time.
            let mut still = Vec::new();
            for index in &missing {
                grab_tiles(
                    tools,
                    input,
                    duration_secs,
                    layout,
                    &filter,
                    std::slice::from_ref(index),
                    work_dir,
                    cancel,
                )
                .await?;
                runs += 1;
                if !has_tile(work_dir, *index, expected).await {
                    still.push(*index);
                }
            }
            missing = still;
        }
        if tonemap && taken == 0 && missing.len() == batch.len() {
            // This ffmpeg could not tone-map the stream; draw it as it is, from the start.
            tonemap = false;
            filter = frame_filter(layout, crop, false);
            prepare_work_dir(work_dir, &filter).await?;
            continue;
        }
        taken += (batch.len() - missing.len()) as u32;
        failed += missing.len() as u32;
        if taken == 0 && failed >= UNDECODABLE_AFTER.min(layout.frame_count) {
            bail!("ffmpeg could not decode a picture at any of the first {failed} preview points");
        }
        if failed * MAX_FAILED_FRAMES_DENOMINATOR > layout.frame_count * MAX_FAILED_FRAMES_NUMERATOR
        {
            bail!(
                "ffmpeg gave no frame for {failed} of {} preview points",
                layout.frame_count
            );
        }
        next += batch.len();
    }

    let mut tiles: Vec<Option<Vec<u8>>> = Vec::with_capacity(layout.frame_count as usize);
    for index in 0..layout.frame_count {
        tiles.push(
            tokio::fs::read(tile_path(work_dir, index))
                .await
                .ok()
                .filter(|pixels| pixels.len() == expected),
        );
    }
    let layout = *layout;
    let sheets = tokio::task::spawn_blocking(move || draw_sheets(&layout, &tiles))
        .await
        .context("Drawing the preview sheets stopped")??;
    Ok(Rendered {
        sheets,
        runs,
        reused,
        missing: failed,
    })
}

/// Lay the tiles out on their sheets. A missing tile repeats the one before it (or stays black).
pub fn draw_sheets(layout: &StoryboardLayout, tiles: &[Option<Vec<u8>>]) -> Result<Vec<Sheet>> {
    let (tile_width, tile_height) = (layout.tile_width, layout.tile_height);
    let mut sheets = Vec::with_capacity(layout.sheet_count as usize);
    let mut previous: Option<&Vec<u8>> = None;
    let mut canvas: Option<(u32, image::RgbImage)> = None;
    let finish = |sheet: u32, image: image::RgbImage| -> Result<Sheet> {
        let mut jpeg = Vec::new();
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, SHEET_QUALITY)
            .encode_image(&image)
            .context("Could not encode a preview sheet")?;
        Ok(Sheet { index: sheet, jpeg })
    };
    for index in 0..layout.frame_count {
        let position = layout.position(index);
        if canvas.as_ref().map(|(sheet, _)| *sheet) != Some(position.sheet) {
            if let Some((sheet, image)) = canvas.take() {
                sheets.push(finish(sheet, image)?);
            }
            let (width, height) = layout.sheet_size(position.sheet);
            canvas = Some((position.sheet, image::RgbImage::new(width, height)));
        }
        let pixels = tiles
            .get(index as usize)
            .and_then(Option::as_ref)
            .or(previous);
        if let (Some(pixels), Some((_, image))) = (pixels, canvas.as_mut())
            && let Some(tile) = image::RgbImage::from_raw(tile_width, tile_height, pixels.clone())
        {
            image::imageops::replace(image, &tile, i64::from(position.x), i64::from(position.y));
            previous = Some(pixels);
        }
    }
    if let Some((sheet, image)) = canvas.take() {
        sheets.push(finish(sheet, image)?);
    }
    Ok(sheets)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::video_preview::storyboard;

    #[test]
    fn sheets_are_drawn_with_missing_tiles_repeating_the_last_one() {
        let layout = storyboard::plan(1_050.0, 16.0 / 9.0).expect("layout");
        assert_eq!((layout.frame_count, layout.sheet_count), (105, 2));
        let tile = |shade: u8| {
            Some(vec![
                shade;
                (layout.tile_width * layout.tile_height * 3) as usize
            ])
        };
        let mut tiles: Vec<Option<Vec<u8>>> = (0..105).map(|i| tile(i as u8)).collect();
        tiles[101] = None;
        let sheets = draw_sheets(&layout, &tiles).expect("sheets");
        assert_eq!(sheets.len(), 2);
        let second = image::load_from_memory(&sheets[1].jpeg)
            .expect("jpeg")
            .to_rgb8();
        assert_eq!(second.dimensions(), (2400, 136));
        // Tile 101 (the second on sheet 2) repeats tile 100's shade.
        let shade = second.get_pixel(240 + 120, 68)[0];
        assert!((i32::from(shade) - 100).abs() <= 3, "shade {shade}");
    }

    /// Makes a small letterboxed video with ffmpeg and runs the real crop detection and
    /// storyboard on it. Skipped where ffmpeg is not installed.
    #[tokio::test]
    async fn previews_are_made_from_a_synthetic_letterboxed_video() {
        let tools = Tools {
            ffmpeg: std::env::var("FFMPEG_PATH").unwrap_or_else(|_| "ffmpeg".to_string()),
        };
        if std::process::Command::new(&tools.ffmpeg)
            .arg("-version")
            .output()
            .is_err()
        {
            eprintln!("ffmpeg is not installed; skipping");
            return;
        }
        let dir = tempfile::tempdir().expect("temp dir");
        let video = dir.path().join("letterboxed.mp4");
        // A 320x134 picture (2.39:1) padded to 320x180 with black bars, 60 seconds long.
        let made = std::process::Command::new(&tools.ffmpeg)
            .args(["-hide_banner", "-v", "error", "-y", "-f", "lavfi", "-i"])
            .arg("testsrc2=size=320x134:rate=25:duration=60")
            .args([
                "-vf",
                "pad=320:180:0:24:black",
                "-c:v",
                "libx264",
                "-g",
                "50",
            ])
            .args(["-pix_fmt", "yuv420p"])
            .arg(&video)
            .status()
            .expect("ffmpeg runs");
        assert!(made.success(), "could not make the test video");
        let input = video.to_string_lossy().into_owned();

        let token = CancellationToken::new();
        let decision = detect_crop(&tools, &input, 60.0, 320, 180, &Steady(4), &token)
            .await
            .expect("crop detection runs");
        let crop = decision.crop().expect("black bars are found");
        assert_eq!((crop.left, crop.width), (0, 320));
        assert!((22..=24).contains(&crop.top), "top {}", crop.top);
        assert!((134..=138).contains(&crop.height), "height {}", crop.height);

        let aspect = storyboard::picture_aspect(320, 180, None, Some((crop.width, crop.height)));
        let layout = storyboard::plan(60.0, aspect).expect("layout");
        assert_eq!(layout.frame_count, 6);
        let work = dir.path().join("work");
        let rendered = render_storyboard(
            &tools,
            &input,
            60.0,
            &layout,
            Some(&crop),
            false,
            &work,
            &Steady(4),
            &token,
        )
        .await
        .expect("storyboard renders");
        // Six frames in batches of four: two runs, not six.
        assert_eq!(rendered.runs, 2);
        assert_eq!(rendered.missing, 0);
        let sheets = rendered.sheets;
        assert_eq!(sheets.len(), 1);
        let sheet = image::load_from_memory(&sheets[0].jpeg)
            .expect("jpeg")
            .to_rgb8();
        assert_eq!(
            sheet.dimensions(),
            (6 * layout.tile_width, layout.tile_height)
        );
        // The bars were cropped away: the tile's top row is picture, not black.
        let top_row_brightness: u32 = (0..layout.tile_width)
            .map(|x| {
                u32::from(
                    sheet
                        .get_pixel(x, 1)
                        .0
                        .iter()
                        .map(|v| u16::from(*v))
                        .sum::<u16>(),
                )
            })
            .sum();
        assert!(
            top_row_brightness / layout.tile_width > 60,
            "top row looks black"
        );

        // A file with no bars says so.
        let plain = dir.path().join("plain.mp4");
        let made = std::process::Command::new(&tools.ffmpeg)
            .args(["-hide_banner", "-v", "error", "-y", "-f", "lavfi", "-i"])
            .arg("testsrc2=size=320x180:rate=25:duration=30")
            .args(["-c:v", "libx264", "-g", "50", "-pix_fmt", "yuv420p"])
            .arg(&plain)
            .status()
            .expect("ffmpeg runs");
        assert!(made.success());
        let decision = detect_crop(
            &tools,
            &plain.to_string_lossy(),
            30.0,
            320,
            180,
            &Steady(4),
            &token,
        )
        .await
        .expect("crop detection runs");
        assert_eq!(decision, CropDecision::FullFrame);
    }

    fn ffmpeg_tools() -> Option<Tools> {
        let tools = Tools {
            ffmpeg: std::env::var("FFMPEG_PATH").unwrap_or_else(|_| "ffmpeg".to_string()),
        };
        match std::process::Command::new(&tools.ffmpeg)
            .arg("-version")
            .output()
        {
            Ok(_) => Some(tools),
            Err(_) => {
                eprintln!("ffmpeg is not installed; skipping");
                None
            }
        }
    }

    /// A synthetic test pattern of `seconds`, `size` pixels, a keyframe every two seconds.
    fn make_video(tools: &Tools, path: &Path, seconds: u32, size: &str) {
        let made = std::process::Command::new(&tools.ffmpeg)
            .args(["-hide_banner", "-v", "error", "-y", "-f", "lavfi", "-i"])
            .arg(format!("testsrc2=size={size}:rate=25:duration={seconds}"))
            .args(["-c:v", "libx264", "-preset", "ultrafast", "-g", "50"])
            .args(["-pix_fmt", "yuv420p"])
            .arg(path)
            .status()
            .expect("ffmpeg runs");
        assert!(made.success(), "could not make the test video");
    }

    /// Cancels its token when asked for the batch after `after` batches.
    struct CancelAfter {
        after: usize,
        asked: std::sync::atomic::AtomicUsize,
        token: CancellationToken,
        width: usize,
    }

    impl Pacing for CancelAfter {
        async fn next_batch(&self) -> usize {
            if self.asked.fetch_add(1, Ordering::SeqCst) >= self.after {
                self.token.cancel();
            }
            self.width
        }
    }

    #[test]
    fn crop_logs_from_one_run_are_split_per_seek_point() {
        let log = "\
[Parsed_trim_0 @ 0x1] something
[Parsed_cropdetect_1 @ 0xa] x1:0 x2:319 y1:24 y2:157 w:320 h:134 x:0 y:24 pts:1 t:0.04 crop=320:134:0:24
[Parsed_cropdetect_3 @ 0xb] x1:0 x2:319 y1:0 y2:179 w:320 h:180 x:0 y:0 pts:1 t:0.04 crop=320:180:0:0
[Parsed_cropdetect_1 @ 0xa] x1:0 x2:319 y1:22 y2:157 w:320 h:136 x:0 y:22 pts:2 t:0.08 crop=320:136:0:22
";
        let groups = split_cropdetect_logs(log);
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0].lines().count(), 2);
        let first = parse_cropdetect(&groups[0]).expect("reading");
        let second = parse_cropdetect(&groups[1]).expect("reading");
        assert_ne!(first, second);
        assert!(split_cropdetect_logs("no readings here").is_empty());
    }

    #[tokio::test]
    async fn a_file_without_a_known_length_starts_no_ffmpeg() {
        let tools = Tools {
            ffmpeg: "/nonexistent/ffmpeg".to_string(),
        };
        let token = CancellationToken::new();
        // A missing ffmpeg would fail the job; nothing is run, so nothing fails.
        let decision = detect_crop(&tools, "/nowhere.mkv", 0.0, 1920, 1080, &Steady(4), &token)
            .await
            .expect("no runs");
        assert_eq!(decision, CropDecision::Inconclusive);
        assert!(storyboard::plan(0.0, 16.0 / 9.0).is_none());
    }

    #[tokio::test]
    async fn ffmpeg_that_cannot_start_is_an_interruption_not_a_bad_file() {
        let tools = Tools {
            ffmpeg: "/nonexistent/ffmpeg".to_string(),
        };
        let dir = tempfile::tempdir().expect("temp dir");
        let layout = storyboard::plan(60.0, 16.0 / 9.0).expect("layout");
        let token = CancellationToken::new();
        let error = render_storyboard(
            &tools,
            "/nowhere.mkv",
            60.0,
            &layout,
            None,
            false,
            &dir.path().join("work"),
            &Steady(4),
            &token,
        )
        .await
        .err()
        .expect("fails");
        assert!(is_interrupted(&error), "{error:#}");
    }

    /// A batch reuses frames kept by an earlier run that was cancelled part way, and a finished
    /// run is not repeated.
    #[tokio::test]
    async fn a_cancelled_storyboard_resumes_from_the_frames_it_kept() {
        let Some(tools) = ffmpeg_tools() else { return };
        let dir = tempfile::tempdir().expect("temp dir");
        let video = dir.path().join("clip.mp4");
        make_video(&tools, &video, 100, "160x90");
        let input = video.to_string_lossy().into_owned();
        let layout = storyboard::plan(100.0, 16.0 / 9.0).expect("layout");
        assert_eq!(layout.frame_count, 10);
        let work = dir.path().join("work");

        let token = CancellationToken::new();
        let pacing = CancelAfter {
            after: 1,
            asked: Default::default(),
            token: token.clone(),
            width: 4,
        };
        let error = render_storyboard(
            &tools, &input, 100.0, &layout, None, false, &work, &pacing, &token,
        )
        .await
        .err()
        .expect("cancelled");
        assert!(matches!(
            error.downcast_ref::<Interrupted>(),
            Some(Interrupted::Cancelled)
        ));
        let kept = (0..10)
            .filter(|index| tile_path(&work, *index).exists())
            .count();
        assert_eq!(kept, 4, "the first batch's frames are kept");

        let token = CancellationToken::new();
        let rendered = render_storyboard(
            &tools,
            &input,
            100.0,
            &layout,
            None,
            false,
            &work,
            &Steady(4),
            &token,
        )
        .await
        .expect("resumes");
        assert_eq!(rendered.reused, 4);
        assert_eq!(rendered.runs, 2, "six frames left, in batches of four");
        assert_eq!(rendered.sheets.len(), 1);

        // Tiles drawn with another filter (another crop) are not reused.
        let crop = PictureCrop {
            left: 0,
            top: 10,
            width: 160,
            height: 70,
            frame_width: 160,
            frame_height: 90,
        };
        let rendered = render_storyboard(
            &tools,
            &input,
            100.0,
            &layout,
            Some(&crop),
            false,
            &work,
            &Steady(4),
            &token,
        )
        .await
        .expect("renders");
        assert_eq!(rendered.reused, 0);
        assert_eq!(rendered.runs, 3);
    }

    #[tokio::test]
    async fn a_corrupt_file_fails_fast_and_a_short_one_still_gets_a_tile() {
        let Some(tools) = ffmpeg_tools() else { return };
        let dir = tempfile::tempdir().expect("temp dir");
        let junk = dir.path().join("junk.mkv");
        std::fs::write(
            &junk,
            (0..200_000_u32)
                .map(|i| (i * 7919 % 251) as u8)
                .collect::<Vec<_>>(),
        )
        .expect("write");
        let layout = storyboard::plan(3600.0, 16.0 / 9.0).expect("layout");
        let token = CancellationToken::new();
        let error = render_storyboard(
            &tools,
            &junk.to_string_lossy(),
            3600.0,
            &layout,
            None,
            false,
            &dir.path().join("junk-work"),
            &Steady(4),
            &token,
        )
        .await
        .err()
        .expect("no picture");
        assert!(
            !is_interrupted(&error),
            "a bad file is recorded, not retried"
        );
        assert!(
            format!("{error:#}").contains("could not decode"),
            "{error:#}"
        );

        // A record claiming a longer film than the file holds: a seek past the end of an MP4
        // lands on its last keyframe, so the tail repeats that frame and nothing is retried.
        let short = dir.path().join("short.mp4");
        make_video(&tools, &short, 3, "160x90");
        let claimed = storyboard::plan(600.0, 16.0 / 9.0).expect("layout");
        let rendered = render_storyboard(
            &tools,
            &short.to_string_lossy(),
            600.0,
            &claimed,
            None,
            false,
            &dir.path().join("short-claim"),
            &Steady(4),
            &token,
        )
        .await
        .expect("renders from the frames the file has");
        assert_eq!(rendered.missing, 0);
        assert_eq!(
            rendered.runs,
            claimed.frame_count.div_ceil(MAX_BACKGROUND_DECODERS as u32)
        );

        // The real three seconds: one tile, from inside the file.
        let layout = storyboard::plan(3.0, 16.0 / 9.0).expect("layout");
        assert_eq!(layout.frame_count, 1);
        let rendered = render_storyboard(
            &tools,
            &short.to_string_lossy(),
            3.0,
            &layout,
            None,
            false,
            &dir.path().join("short-work"),
            &Steady(4),
            &token,
        )
        .await
        .expect("renders");
        assert_eq!((rendered.runs, rendered.missing), (1, 0));
        let decision = detect_crop(
            &tools,
            &short.to_string_lossy(),
            3.0,
            160,
            90,
            &Steady(4),
            &token,
        )
        .await
        .expect("crop runs");
        assert_eq!(decision, CropDecision::FullFrame);
    }

    #[cfg(unix)]
    /// Decoder launches, elapsed time and CPU of the old one-run-per-frame storyboard (width 1)
    /// against batches, with a synthetic real-time stream running alongside. Run with
    /// `cargo test --lib storyboard_benchmark -- --ignored --nocapture`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "benchmark: several minutes of ffmpeg"]
    async fn storyboard_benchmark_alongside_playback() {
        let Some(tools) = ffmpeg_tools() else { return };
        let dir = tempfile::tempdir().expect("temp dir");
        let film = dir.path().join("film.mp4");
        let seconds: u32 = std::env::var("BENCH_SECONDS")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(1800);
        make_video(&tools, &film, seconds, "1280x720");
        let stream_source = dir.path().join("stream.mp4");
        make_video(&tools, &stream_source, 120, "1280x720");
        let input = film.to_string_lossy().into_owned();
        let layout = storyboard::plan(f64::from(seconds), 16.0 / 9.0).expect("layout");

        fn children_cpu() -> (f64, i64) {
            // SAFETY: getrusage writes only into the struct passed.
            let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
            unsafe { libc::getrusage(libc::RUSAGE_CHILDREN, &mut usage) };
            let secs = |t: libc::timeval| t.tv_sec as f64 + t.tv_usec as f64 / 1e6;
            (secs(usage.ru_utime) + secs(usage.ru_stime), usage.ru_maxrss)
        }

        println!(
            "storyboard benchmark: {seconds}s 720p synthetic film, {} frames",
            layout.frame_count
        );
        for (label, width, playback) in [
            ("per-frame, idle", 1, false),
            ("batched, idle", MAX_BACKGROUND_DECODERS, false),
            ("per-frame, with playback", 1, true),
            ("batched, with playback", MAX_BACKGROUND_DECODERS, true),
        ] {
            // A real-time 720p transcode standing in for a viewer's stream.
            let mut stream = playback.then(|| {
                std::process::Command::new(&tools.ffmpeg)
                    .args([
                        "-hide_banner",
                        "-nostdin",
                        "-re",
                        "-stream_loop",
                        "-1",
                        "-i",
                    ])
                    .arg(&stream_source)
                    .args(["-c:v", "libx264", "-preset", "veryfast", "-f", "null", "-"])
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::piped())
                    .spawn()
                    .expect("stream starts")
            });
            let (cpu_before, _) = children_cpu();
            let launches_before = decoder_launches();
            let started = std::time::Instant::now();
            let token = CancellationToken::new();
            let rendered = render_storyboard(
                &tools,
                &input,
                f64::from(seconds),
                &layout,
                None,
                false,
                &dir.path().join(format!("work-{width}-{playback}")),
                &Steady(width),
                &token,
            )
            .await
            .expect("renders");
            let elapsed = started.elapsed().as_secs_f64();
            let (cpu_after, max_rss_kb) = children_cpu();
            let mut stream_note = String::new();
            if let Some(mut child) = stream.take() {
                let _ = child.kill();
                let output = child.wait_with_output().expect("stream output");
                let log = String::from_utf8_lossy(&output.stderr);
                if let Some(speed) = log
                    .rsplit("speed=")
                    .next()
                    .and_then(|tail| tail.split_whitespace().next())
                {
                    stream_note = format!(", stream kept speed={speed}");
                }
            }
            println!(
                "{label}: {} ffmpeg runs ({} counted), {:.1}s elapsed, {:.1}s preview CPU, peak child RSS {} MiB, {} missing{stream_note}",
                rendered.runs,
                decoder_launches() - launches_before,
                elapsed,
                cpu_after - cpu_before,
                max_rss_kb / 1024,
                rendered.missing,
            );
        }
    }
}
