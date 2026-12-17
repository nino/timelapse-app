//! Exporting a timelapse: one video of a span of time, optionally only the
//! stretches when chosen apps were in front (the export dialog in the main
//! window).
//!
//! An export runs in two steps:
//! 1. `plan` turns the request into a list of `Part`s: for each day in the
//!    span, the day's frames inside the time window and the app filter
//!    (`day_apps`, the same stretches the viewer's app filter plays), as the
//!    frame source stores them (`FrameSource::clips`: runs of screenshots, or
//!    stretches of one video), thinned to every `step`-th frame across the
//!    whole export. The same list makes a DaVinci Resolve timeline
//!    (`resolve_timeline`, `resolve_xml`), which points at the videos where
//!    they are and encodes only the screenshots (and any video at another
//!    rate than the timeline's 15 fps).
//! 2. `render` decodes each part with its own ffmpeg, scaled and padded to
//!    the library's 1800×1124 like the converter's videos, and pipes the raw
//!    frames into one encoder ffmpeg that writes the file. Sources differ in
//!    codec and size (PNGs, the converter's HEVC hours, the old script's
//!    whole-day videos), and the app filter cuts between arbitrary frames,
//!    so stream-copying the source videos together would not give a playable
//!    file with the right frames; the encode is on the GPU's media engine
//!    where ffmpeg has it (`hevc_videotoolbox` on macOS).
//!
//! The export only reads the library. It writes to a hidden partial file
//! beside the chosen output and renames it into place when done, and it
//! refuses an output inside the library, where a file named like a video
//! would become part of a day.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use chrono::NaiveDateTime;
use frame_source::{Clip, FrameRange, FrameSource};
use serde::{Deserialize, Serialize};

use crate::database::ScreenshotDatabase;
use crate::day_apps;
use crate::resolve_xml;

/// Size and rate of the exported video: the converter's.
const WIDTH: usize = 1800;
const HEIGHT: usize = 1124;
const FRAMERATE: &str = "15";
/// Bytes in one raw yuv420p frame.
const FRAME_BYTES: usize = WIDTH * HEIGHT * 3 / 2;

/// How often progress is reported while encoding.
const PROGRESS_EVERY: Duration = Duration::from_millis(250);

/// What the export dialog asks for.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExportRequest {
    /// Local time, `YYYY-MM-DDTHH:MM[:SS]` (a `datetime-local` value).
    pub start: String,
    /// Local time, exclusive.
    pub end: String,
    /// App names as `day_apps` gives them; empty for every frame.
    pub apps: Vec<String>,
    /// Keep every `step`-th frame. A Resolve timeline keeps them all.
    pub step: usize,
    pub output: String,
    #[serde(default)]
    pub format: ExportFormat,
}

/// What an export writes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ExportFormat {
    /// One video file.
    #[default]
    Video,
    /// A DaVinci Resolve timeline (`resolve_xml`) pointing at the library's
    /// videos, with the screenshots it needs encoded into a video in a
    /// "<name> media" folder beside it.
    Resolve,
}

/// An app on the days of a span and about how many frames it was in front
/// for, for the export dialog's app list.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ExportApp {
    pub name: String,
    pub frames: i64,
}

/// Where an export is, sent to the main window as `export-progress`.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExportStatus {
    pub state: ExportState,
    /// Days planned, or frames encoded.
    pub done: usize,
    pub total: usize,
    pub output: String,
    pub error: Option<String>,
    /// Source files ffmpeg could not read, left out of the video.
    pub skipped: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ExportState {
    Planning,
    Encoding,
    Done,
    Failed,
    Cancelled,
}

/// Frames to put in the video, from one source.
#[derive(Debug, Clone, PartialEq)]
pub enum Part {
    /// Screenshots, one frame each: frames `index`, `index + step`, … of
    /// `day`. The converter may turn them into a video and delete them
    /// before the export gets to them; `encode` then reads the same frames
    /// from where the frame source has them by then.
    Images {
        paths: Vec<PathBuf>,
        day: String,
        index: usize,
        step: usize,
    },
    /// Frames `first`, `first + step`, … before `first + count` of a video
    /// of `frames` frames, which holds part of `day`.
    Video {
        path: PathBuf,
        day: String,
        first: usize,
        count: usize,
        step: usize,
        frames: usize,
        fps: f64,
    },
}

impl Part {
    /// How many frames this part puts in the video.
    pub fn frames(&self) -> usize {
        match self {
            Part::Images { paths, .. } => paths.len(),
            Part::Video { count, step, .. } => count.div_ceil(*step),
        }
    }
}

/// Parse a `datetime-local` value.
pub fn parse_local(value: &str) -> Result<NaiveDateTime, String> {
    NaiveDateTime::parse_from_str(value, "%Y-%m-%dT%H:%M:%S")
        .or_else(|_| NaiveDateTime::parse_from_str(value, "%Y-%m-%dT%H:%M"))
        .map_err(|_| format!("Not a date and time: {value:?}"))
}

/// The apps in front on the days `start` to `end` take in (whole days), most
/// frames first. Frame counts are estimates where they come from the menu
/// bar (see `menu_app_frames_between`); misspelt menu bar names are snapped
/// to recorded ones the way `day_apps` does.
pub fn apps_between(db: Option<&ScreenshotDatabase>, start: &str, end: &str) -> Result<Vec<ExportApp>, String> {
    let Some(db) = db else { return Ok(Vec::new()) };
    let (start, end) = (parse_local(start)?, parse_local(end)?);
    let first = start.date().format("%Y-%m-%d").to_string();
    let last = end.date().format("%Y-%m-%d").to_string();
    let error = |e: rusqlite::Error| e.to_string();
    let mut frames: Vec<(String, i64)> = db.front_app_frames_between(&first, &last).map_err(error)?;
    let menu = db.menu_app_frames_between(&first, &last).map_err(error)?;
    if !menu.is_empty() {
        let known = db.front_app_names().map_err(error)?;
        for (read, count) in menu {
            let name = day_apps::snap(&read, &known).unwrap_or(&read).to_string();
            match frames.iter_mut().find(|(n, _)| *n == name) {
                Some((_, total)) => *total += count,
                None => frames.push((name, count)),
            }
        }
    }
    frames.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    Ok(frames.into_iter().map(|(name, frames)| ExportApp { name, frames }).collect())
}

/// What `request` puts in the video, in order. `on_day` is told after each
/// day is planned (days done, days in all); returns `None` if `cancelled`
/// was set.
pub fn plan(
    db: Option<&ScreenshotDatabase>,
    source: &FrameSource,
    request: &ExportRequest,
    cancelled: &AtomicBool,
    on_day: &mut dyn FnMut(usize, usize),
) -> Result<Option<Vec<Part>>, String> {
    let start = parse_local(&request.start)?;
    let end = parse_local(&request.end)?;
    if end <= start {
        return Err("The end of the export must be after its start.".into());
    }
    let error = |e: frame_source::Error| e.to_string();
    let first = start.date().format("%Y-%m-%d").to_string();
    let last = end.date().format("%Y-%m-%d").to_string();
    let days: Vec<String> = source
        .days()
        .map_err(error)?
        .into_iter()
        .filter(|day| *day >= first && *day <= last)
        .collect();
    let mut clips = Vec::new();
    for (done, day) in days.iter().enumerate() {
        if cancelled.load(Ordering::Relaxed) {
            return Ok(None);
        }
        let count = source.day(day).map_err(error)?.frame_count;
        // A boundary day whose frames have no known times is taken whole.
        let low = if *day == first {
            source.index_at_time(day, start).map_err(error)?.unwrap_or(0)
        } else {
            0
        };
        let high = if *day == last {
            source.index_at_time(day, end).map_err(error)?.unwrap_or(count)
        } else {
            count
        };
        let window = FrameRange { start: low, end: high.min(count) };
        let ranges = if request.apps.is_empty() {
            vec![window]
        } else {
            let apps = day_apps::day_apps(db, source, day)?;
            let wanted = apps
                .apps
                .iter()
                .filter(|app| request.apps.contains(&app.name))
                .flat_map(|app| app.ranges.iter().copied());
            within(merge(wanted.collect()), window)
        };
        if ranges.iter().any(|r| r.end > r.start) {
            clips.extend(source.clips(day, &ranges).map_err(error)?.into_iter().map(|clip| (day.clone(), clip)));
        }
        on_day(done + 1, days.len());
    }
    Ok(Some(thin(clips, request.step.max(1))))
}

/// `ranges` sorted, with overlapping and touching ones joined.
fn merge(mut ranges: Vec<FrameRange>) -> Vec<FrameRange> {
    ranges.sort_by_key(|r| r.start);
    let mut merged: Vec<FrameRange> = Vec::new();
    for range in ranges {
        match merged.last_mut() {
            Some(last) if range.start <= last.end => last.end = last.end.max(range.end),
            _ => merged.push(range),
        }
    }
    merged
}

/// The parts of sorted, disjoint `ranges` inside `window`.
fn within(ranges: Vec<FrameRange>, window: FrameRange) -> Vec<FrameRange> {
    ranges
        .into_iter()
        .map(|r| FrameRange { start: r.start.max(window.start), end: r.end.min(window.end) })
        .filter(|r| r.end > r.start)
        .collect()
}

/// Every `step`-th frame of `clips` (each with its day) taken as one
/// sequence, starting with the first, so the spacing carries on across clips.
fn thin(clips: Vec<(String, Clip)>, step: usize) -> Vec<Part> {
    let mut parts = Vec::new();
    // Frames of the whole sequence before this clip.
    let mut seen = 0;
    for (day, clip) in clips {
        // The first frame of this clip to keep.
        let skip = (step - seen % step) % step;
        match clip {
            Clip::Screenshots { index, paths } => {
                seen += paths.len();
                let kept: Vec<PathBuf> = paths.into_iter().skip(skip).step_by(step).collect();
                if !kept.is_empty() {
                    parts.push(Part::Images { paths: kept, day, index: index + skip, step });
                }
            }
            Clip::Video { path, first, count, frames, fps } => {
                seen += count;
                if skip < count {
                    parts.push(Part::Video { path, day, first: first + skip, count: count - skip, step, frames, fps });
                }
            }
        }
    }
    parts
}

/// The export running now, so it can be cancelled from the dialog or killed
/// when the app quits.
struct Running {
    cancelled: Arc<AtomicBool>,
    /// The ffmpeg processes it has running.
    pids: Mutex<Vec<u32>>,
}

static RUNNING: Mutex<Option<Arc<Running>>> = Mutex::new(None);
static LAST_STATUS: Mutex<Option<ExportStatus>> = Mutex::new(None);

/// The last status of the export running now or that ran last, for a dialog
/// opened after it started.
pub fn last_status() -> Option<ExportStatus> {
    LAST_STATUS.lock().unwrap_or_else(|p| p.into_inner()).clone()
}

/// Stop the running export, if there is one; its partial file is deleted.
pub fn cancel_running() {
    let running = RUNNING.lock().unwrap_or_else(|p| p.into_inner()).clone();
    if let Some(running) = running {
        running.cancelled.store(true, Ordering::Relaxed);
        for pid in running.pids.lock().unwrap_or_else(|p| p.into_inner()).iter() {
            kill(*pid);
        }
    }
}

/// Stop the running export, for quitting, and wait up to `limit` for its
/// thread to delete the partial file: the app would otherwise exit first and
/// leave a hidden, possibly huge, file beside the chosen output.
pub fn cancel_running_and_wait(limit: Duration) {
    cancel_running();
    let deadline = Instant::now() + limit;
    while RUNNING.lock().unwrap_or_else(|p| p.into_inner()).is_some() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[cfg(unix)]
fn kill(pid: u32) {
    // SAFETY: kill is a single system call; the pid is one of our children,
    // still unreaped while it is in `pids`, so it can't have been reused.
    unsafe {
        libc::kill(pid as libc::pid_t, libc::SIGKILL);
    }
}

#[cfg(not(unix))]
fn kill(_pid: u32) {}

/// The right to run the one export at a time, held from `claim` until the
/// export ends.
pub struct Claim(Arc<Running>);

/// Claim the right to export, so a second export is refused before it
/// starts rather than after.
pub fn claim() -> Result<Claim, String> {
    let mut slot = RUNNING.lock().unwrap_or_else(|p| p.into_inner());
    if slot.is_some() {
        return Err("An export is already running.".into());
    }
    let running = Arc::new(Running { cancelled: Arc::default(), pids: Mutex::default() });
    *slot = Some(running.clone());
    Ok(Claim(running))
}

impl Drop for Claim {
    fn drop(&mut self) {
        *RUNNING.lock().unwrap_or_else(|p| p.into_inner()) = None;
    }
}

/// Run the export `request` on this thread, telling `report` how it goes,
/// ending with `Done`, `Failed` or `Cancelled`.
pub fn run(
    claim: Claim,
    root: &Path,
    ffmpeg: &Path,
    source: &FrameSource,
    request: ExportRequest,
    report: &dyn Fn(&ExportStatus),
) {
    let running = &claim.0;
    let output = PathBuf::from(&request.output);
    let mut request = request;
    if request.format == ExportFormat::Resolve {
        request.step = 1;
    }
    let status = |state, done, total, error: Option<String>, skipped| {
        let status = ExportStatus { state, done, total, output: request.output.clone(), error, skipped };
        *LAST_STATUS.lock().unwrap_or_else(|p| p.into_inner()) = Some(status.clone());
        report(&status);
    };
    status(ExportState::Planning, 0, 0, None, 0);
    let result = (|| -> Result<Option<usize>, String> {
        check_output(root, &output)?;
        let db = crate::library_db(root)?;
        let mut on_day = |done, total| status(ExportState::Planning, done, total, None, 0);
        let Some(parts) = plan(db.as_deref(), source, &request, &running.cancelled, &mut on_day)? else {
            return Ok(None);
        };
        drop(db);
        if parts.is_empty() {
            return Err("Nothing was captured in that time with those apps.".into());
        }
        // Frames to encode: all of them for a video, only those a Resolve
        // timeline can't use in place.
        let total: usize = parts
            .iter()
            .filter(|part| request.format == ExportFormat::Video || encoded_for_resolve(part))
            .map(Part::frames)
            .sum();
        status(ExportState::Encoding, 0, total, None, 0);
        let mut last_report = Instant::now();
        let mut on_frames = |done| {
            if last_report.elapsed() >= PROGRESS_EVERY {
                last_report = Instant::now();
                status(ExportState::Encoding, done, total, None, 0);
            }
        };
        match request.format {
            ExportFormat::Video => render(ffmpeg, source, &parts, &output, running, &mut on_frames, &mut |_, _| {}),
            ExportFormat::Resolve => resolve_timeline(ffmpeg, source, &parts, &output, running, &mut on_frames),
        }
    })();
    // Free for the next export before saying this one has ended.
    drop(claim);
    match result {
        Ok(Some(skipped)) => status(ExportState::Done, 1, 1, None, skipped),
        Ok(None) => status(ExportState::Cancelled, 0, 0, None, 0),
        Err(e) => status(ExportState::Failed, 0, 0, Some(e), 0),
    }
}

/// Refuse an output inside the library or without a folder to go in.
fn check_output(root: &Path, output: &Path) -> Result<(), String> {
    let folder = output
        .parent()
        .and_then(|parent| parent.canonicalize().ok())
        .ok_or("The folder to save the export in doesn't exist.")?;
    let root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    if folder.starts_with(&root) {
        return Err("Save the export outside the timelapse library.".into());
    }
    if output.file_name().is_none() {
        return Err("Choose a file name for the export.".into());
    }
    Ok(())
}

/// The hidden file an export is written to before it is renamed to `output`.
fn partial_path(output: &Path) -> PathBuf {
    let name = output.file_name().unwrap_or_default().to_string_lossy();
    output.with_file_name(format!(".{name}.partial"))
}

/// Encode `parts` into `output`. `Ok(Some(n))` once written, with how many
/// sources ffmpeg could not read; `Ok(None)` if cancelled. `on_part` is told
/// how many frames each part (by its place in `parts`) put in the video.
fn render(
    ffmpeg: &Path,
    source: &FrameSource,
    parts: &[Part],
    output: &Path,
    running: &Running,
    on_frames: &mut dyn FnMut(usize),
    on_part: &mut dyn FnMut(usize, usize),
) -> Result<Option<usize>, String> {
    let partial = partial_path(output);
    // The screenshot lists for ffmpeg.
    let scratch = std::env::temp_dir().join(format!("timelapse-export-{}", std::process::id()));
    std::fs::create_dir_all(&scratch).map_err(|e| e.to_string())?;
    let result = encode(ffmpeg, source, parts, output, &partial, &scratch, running, on_frames, on_part);
    let _ = std::fs::remove_dir_all(&scratch);
    if !matches!(result, Ok(Some(_))) {
        let _ = std::fs::remove_file(&partial);
    }
    result
}

#[allow(clippy::too_many_arguments)]
fn encode(
    ffmpeg: &Path,
    source: &FrameSource,
    parts: &[Part],
    output: &Path,
    partial: &Path,
    scratch: &Path,
    running: &Running,
    on_frames: &mut dyn FnMut(usize),
    on_part: &mut dyn FnMut(usize, usize),
) -> Result<Option<usize>, String> {
    let mp4 = output
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("mp4"));
    let mut encoder = Command::new(ffmpeg);
    encoder
        .args(["-y", "-loglevel", "error", "-nostats"])
        .args(["-f", "rawvideo", "-pix_fmt", "yuv420p", "-s", &format!("{WIDTH}x{HEIGHT}")])
        .args(["-framerate", FRAMERATE, "-i", "pipe:0"])
        .args(encoder_args(ffmpeg))
        // A keyframe every 10 s, so an editor can seek in it.
        .args(["-g", "150", "-tag:v", "hvc1", "-movflags", "+faststart"])
        .args(["-f", if mp4 { "mp4" } else { "mov" }])
        .arg(partial);
    let mut encoder = Process::spawn(encoder, running, true)?;
    let mut sink = encoder.child.stdin.take().expect("stdin is piped");

    let mut done = 0;
    let mut skipped = 0;
    let mut frame = vec![0u8; FRAME_BYTES];
    // Numbers the screenshot lists in `scratch`.
    let mut lists = 0;
    for (i, part) in parts.iter().enumerate() {
        let before = done;
        for part in current(source, part) {
            let part = part?;
            if running.cancelled.load(Ordering::Relaxed) {
                return Ok(None);
            }
            lists += 1;
            let mut decoder = Process::spawn(decoder_command(ffmpeg, &part, scratch, lists)?, running, false)?;
            let mut stdout = decoder.child.stdout.take().expect("stdout is piped");
            loop {
                match stdout.read_exact(&mut frame) {
                    Ok(()) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => break,
                    Err(e) => return Err(format!("Could not read a decoded frame: {e}")),
                }
                if let Err(e) = sink.write_all(&frame) {
                    if running.cancelled.load(Ordering::Relaxed) {
                        return Ok(None);
                    }
                    drop(sink);
                    let errors = encoder.finish().1;
                    return Err(format!("The encoder stopped: {e}. {errors}").trim().to_string());
                }
                done += 1;
                on_frames(done);
            }
            let (ok, errors) = decoder.finish();
            if running.cancelled.load(Ordering::Relaxed) {
                return Ok(None);
            }
            if !ok {
                skipped += 1;
                crate::diagnostics::warn("export", "Could not read a source")
                    .data(serde_json::json!({ "error": errors.trim() }))
                    .record();
            }
        }
        on_part(i, done - before);
    }
    drop(sink);
    let (ok, errors) = encoder.finish();
    if running.cancelled.load(Ordering::Relaxed) {
        return Ok(None);
    }
    if !ok {
        return Err(format!("The encoder failed: {}", errors.trim()));
    }
    std::fs::rename(partial, output).map_err(|e| format!("Could not save the export: {e}"))?;
    Ok(Some(skipped))
}

/// Whether a Resolve timeline encodes `part` into its media file rather
/// than using it in place: screenshots, and videos at another rate than the
/// timeline's, which could only keep one frame per capture with a speed
/// change on each clip.
fn encoded_for_resolve(part: &Part) -> bool {
    match part {
        Part::Images { .. } => true,
        Part::Video { fps, .. } => (fps.round() as usize).max(1) != resolve_xml::TIMEBASE,
    }
}

/// Write a Resolve timeline of `parts` to `output` (see `resolve_xml`). The
/// videos at the timeline's rate are used where they are; the rest
/// (`encoded_for_resolve`) is encoded, in order, into one video in a
/// "<name> media" folder beside `output`.
fn resolve_timeline(
    ffmpeg: &Path,
    source: &FrameSource,
    parts: &[Part],
    output: &Path,
    running: &Running,
    on_frames: &mut dyn FnMut(usize),
) -> Result<Option<usize>, String> {
    let stem = output.file_stem().unwrap_or_default().to_string_lossy().into_owned();
    let media_dir = output.with_file_name(format!("{stem} media"));
    let media = media_dir.join("screenshots.mov");
    // How many frames of `media` each part put there, by part.
    let mut encoded = vec![0; parts.len()];
    let images: Vec<(usize, Part)> = parts
        .iter()
        .enumerate()
        .filter(|(_, part)| encoded_for_resolve(part))
        .map(|(i, part)| (i, part.clone()))
        .collect();
    let mut skipped = 0;
    if !images.is_empty() {
        let made_dir = !media_dir.exists();
        std::fs::create_dir_all(&media_dir).map_err(|e| format!("Could not make the media folder: {e}"))?;
        let only: Vec<Part> = images.iter().map(|(_, part)| part.clone()).collect();
        let result = render(ffmpeg, source, &only, &media, running, on_frames, &mut |n, frames| {
            encoded[images[n].0] = frames;
        });
        match result {
            Ok(Some(n)) => skipped = n,
            other => {
                // Only an empty folder this export made; never anything else.
                if made_dir {
                    let _ = std::fs::remove_dir(&media_dir);
                }
                return other;
            }
        }
    }
    let media_frames: usize = encoded.iter().sum();
    let mut clips = Vec::new();
    let mut offset = 0;
    for (part, &frames) in parts.iter().zip(&encoded) {
        match part {
            Part::Video { path, day, first, count, frames: file_frames, fps, .. } if !encoded_for_resolve(part) => {
                clips.push(resolve_xml::TimelineClip { path, file_frames: *file_frames, fps: *fps, first: *first, count: *count, day });
            }
            Part::Images { day, .. } | Part::Video { day, .. } if frames > 0 => {
                clips.push(resolve_xml::TimelineClip {
                    path: &media,
                    file_frames: media_frames,
                    fps: resolve_xml::TIMEBASE as f64,
                    first: offset,
                    count: frames,
                    day,
                });
                offset += frames;
            }
            _ => {}
        }
    }
    let xml = resolve_xml::timeline(&stem, WIDTH, HEIGHT, &clips);
    let partial = partial_path(output);
    std::fs::write(&partial, xml)
        .and_then(|()| std::fs::rename(&partial, output))
        .map_err(|e| {
            let _ = std::fs::remove_file(&partial);
            format!("Could not save the timeline: {e}")
        })?;
    Ok(Some(skipped))
}

/// `part` as the library stores its frames now. A run of screenshots the
/// converter has deleted since the plan (an export can take hours) is read
/// from the video it became instead; the day's frame indices stay the same.
fn current(source: &FrameSource, part: &Part) -> Vec<Result<Part, String>> {
    match part {
        Part::Images { paths, day, index, step } if paths.iter().any(|path| !path.exists()) => {
            let end = index + (paths.len() - 1) * step + 1;
            match source.clips(day, &[FrameRange { start: *index, end }]) {
                Ok(clips) => thin(clips.into_iter().map(|clip| (day.clone(), clip)).collect(), *step)
                    .into_iter()
                    .map(Ok)
                    .collect(),
                Err(e) => vec![Err(e.to_string())],
            }
        }
        _ => vec![Ok(part.clone())],
    }
}

/// How to encode: on the media engine where this ffmpeg has it, else x265.
fn encoder_args(ffmpeg: &Path) -> Vec<&'static str> {
    static HAS_VIDEOTOOLBOX: OnceLock<bool> = OnceLock::new();
    let videotoolbox = *HAS_VIDEOTOOLBOX.get_or_init(|| {
        cfg!(target_os = "macos")
            && Command::new(ffmpeg)
                .args(["-hide_banner", "-encoders"])
                .output()
                .is_ok_and(|out| String::from_utf8_lossy(&out.stdout).contains("hevc_videotoolbox"))
    });
    if videotoolbox {
        vec!["-c:v", "hevc_videotoolbox", "-q:v", "60", "-allow_sw", "1"]
    } else {
        vec!["-c:v", "libx265", "-crf", "26", "-preset", "fast", "-x265-params", "log-level=error"]
    }
}

/// An ffmpeg that writes `part`'s frames to stdout as raw 1800×1124 yuv420p.
fn decoder_command(ffmpeg: &Path, part: &Part, scratch: &Path, i: usize) -> Result<Command, String> {
    let mut command = Command::new(ffmpeg);
    command.args(["-v", "error", "-nostdin"]);
    let filter = match part {
        Part::Images { paths, .. } => {
            // One concat list per run of screenshots; each image is a frame.
            let list = scratch.join(format!("{i}.ffconcat"));
            let mut text = String::from("ffconcat version 1.0\n");
            for path in paths {
                let path = path.to_string_lossy().replace('\'', "'\\''");
                text.push_str(&format!("file '{path}'\n"));
            }
            std::fs::write(&list, text).map_err(|e| e.to_string())?;
            command.args(["-f", "concat", "-safe", "0", "-i"]).arg(list);
            crate::converter::VIDEO_FILTER.to_string()
        }
        Part::Video { path, first, step, fps, .. } => {
            // A quarter frame early, as `frame_source` seeks: ffmpeg keeps
            // frames at or after the seek point, and float rounding could
            // otherwise start one frame late. `n` counts from there.
            if *first > 0 {
                command.args(["-ss", &format!("{:.6}", (*first as f64 - 0.25) / fps)]);
            }
            command.arg("-i").arg(path);
            if *step > 1 {
                format!("select=not(mod(n\\,{step})),{}", crate::converter::VIDEO_FILTER)
            } else {
                crate::converter::VIDEO_FILTER.to_string()
            }
        }
    };
    command
        .args(["-vf", &filter])
        .args(["-frames:v", &part.frames().to_string()])
        .args(["-fps_mode", "passthrough", "-f", "rawvideo", "-pix_fmt", "yuv420p", "-"]);
    Ok(command)
}

/// A running ffmpeg, registered with the export so it can be killed, with
/// its stderr drained on another thread so it can't fill and stall it.
struct Process<'a> {
    child: Child,
    errors: Option<std::thread::JoinHandle<String>>,
    running: &'a Running,
}

impl<'a> Process<'a> {
    fn spawn(mut command: Command, running: &'a Running, stdin: bool) -> Result<Self, String> {
        let mut child = command
            .stdin(if stdin { Stdio::piped() } else { Stdio::null() })
            .stdout(if stdin { Stdio::null() } else { Stdio::piped() })
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("Could not run ffmpeg: {e}"))?;
        running.pids.lock().unwrap_or_else(|p| p.into_inner()).push(child.id());
        let mut stderr = child.stderr.take().expect("stderr is piped");
        let errors = std::thread::spawn(move || {
            let mut text = String::new();
            let _ = stderr.read_to_string(&mut text);
            text
        });
        Ok(Self { child, errors: Some(errors), running })
    }

    /// Wait for it to exit: whether it succeeded, and what it logged.
    fn finish(&mut self) -> (bool, String) {
        let ok = self.child.wait().is_ok_and(|status| status.success());
        self.forget();
        let errors = self.errors.take().and_then(|h| h.join().ok()).unwrap_or_default();
        (ok, errors)
    }

    fn forget(&self) {
        let id = self.child.id();
        self.running.pids.lock().unwrap_or_else(|p| p.into_inner()).retain(|&pid| pid != id);
    }
}

impl Drop for Process<'_> {
    /// One still running when the export gives up is killed.
    fn drop(&mut self) {
        if self.errors.is_some() {
            let _ = self.child.kill();
            let _ = self.child.wait();
            self.forget();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn video(first: usize, count: usize) -> (String, Clip) {
        ("d".into(), Clip::Video { path: PathBuf::from("v.mov"), first, count, frames: 100, fps: 15.0 })
    }

    fn shots(index: usize, names: &[&str]) -> (String, Clip) {
        ("d".into(), Clip::Screenshots { index, paths: names.iter().map(PathBuf::from).collect() })
    }

    fn images(index: usize, step: usize, names: &[&str]) -> Part {
        Part::Images { paths: names.iter().map(PathBuf::from).collect(), day: "d".into(), index, step }
    }

    #[test]
    fn thinning_keeps_the_spacing_across_clips() {
        let parts = thin(vec![shots(0, &["a", "b", "c"]), video(10, 5), shots(20, &["d", "e"])], 2);
        assert_eq!(
            parts,
            vec![
                images(0, 2, &["a", "c"]),
                // Sequence positions 3-7: keep 4 and 6, frames 11 and 13.
                Part::Video { path: PathBuf::from("v.mov"), day: "d".into(), first: 11, count: 4, step: 2, frames: 100, fps: 15.0 },
                // Positions 8 and 9: keep 8.
                images(20, 2, &["d"]),
            ]
        );
        assert_eq!(parts.iter().map(Part::frames).sum::<usize>(), 5);
    }

    #[test]
    fn a_resolve_timeline_encodes_videos_at_another_rate() {
        let at = |fps: f64| Part::Video { path: PathBuf::from("v.mov"), day: "d".into(), first: 0, count: 1, step: 1, frames: 1, fps };
        assert!(!encoded_for_resolve(&at(15.0)));
        assert!(encoded_for_resolve(&at(29.97)));
        assert!(encoded_for_resolve(&images(0, 1, &["a"])));
    }

    #[test]
    fn thinning_drops_a_clip_with_no_frame_to_keep() {
        let parts = thin(vec![shots(0, &["a"]), video(0, 2), shots(9, &["b"])], 4);
        assert_eq!(parts, vec![images(0, 4, &["a"])]);
        assert_eq!(thin(vec![video(5, 3)], 1)[0].frames(), 3);
    }

    #[test]
    fn app_ranges_are_merged_and_cut_to_the_window() {
        let r = |start, end| FrameRange { start, end };
        let merged = merge(vec![r(10, 20), r(0, 5), r(5, 8), r(15, 30)]);
        assert_eq!(merged, vec![r(0, 8), r(10, 30)]);
        assert_eq!(within(merged, r(6, 12)), vec![r(6, 8), r(10, 12)]);
    }

    #[test]
    fn refuses_an_output_inside_the_library() {
        let library = tempfile::TempDir::new().unwrap();
        std::fs::create_dir(library.path().join("2026-10-04")).unwrap();
        let outside = tempfile::TempDir::new().unwrap();
        assert!(check_output(library.path(), &library.path().join("a.mov")).is_err());
        assert!(check_output(library.path(), &library.path().join("2026-10-04/a.mov")).is_err());
        assert!(check_output(library.path(), &outside.path().join("missing/a.mov")).is_err());
        assert!(check_output(library.path(), &outside.path().join("a.mov")).is_ok());
        assert_eq!(partial_path(Path::new("/x/Blender.mov")), PathBuf::from("/x/.Blender.mov.partial"));
    }

    fn ffmpeg(args: &[&str]) -> std::process::Output {
        let output = Command::new("ffmpeg").args(["-v", "error", "-y"]).args(args).output().unwrap();
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
        output
    }

    fn set_mtime(path: &Path, time: &str) {
        let local = NaiveDateTime::parse_from_str(time, "%Y-%m-%d %H:%M:%S")
            .unwrap()
            .and_local_timezone(chrono::Local)
            .unwrap();
        std::fs::File::options().write(true).open(path).unwrap().set_modified(local.into()).unwrap();
    }

    /// Exports share one claim, so the tests that run one take turns.
    static SERIAL: Mutex<()> = Mutex::new(());

    /// A library with an hourly video of 30 frames at 09:00 (09:00:00 to
    /// 09:00:29, as estimated from its name) and three screenshots at 10:00.
    fn small_library() -> (tempfile::TempDir, tempfile::TempDir, FrameSource) {
        let library = tempfile::TempDir::new().unwrap();
        let root = library.path();
        let video = root.join("2026-10-04--09-00-00--hourly.mov");
        ffmpeg(&["-f", "lavfi", "-i", "testsrc=size=320x200:rate=15", "-frames:v", "30", "-c:v", "libx264", "-pix_fmt", "yuv420p", video.to_str().unwrap()]);
        let day = root.join("2026-10-04");
        std::fs::create_dir(&day).unwrap();
        for (n, time) in [(1, "10:00:00"), (2, "10:00:01"), (3, "10:00:02")] {
            let png = day.join(format!("{n:05}.png"));
            ffmpeg(&["-f", "lavfi", "-i", "testsrc=size=400x250", "-frames:v", "1", png.to_str().unwrap()]);
            set_mtime(&png, &format!("2026-10-04 {time}"));
        }
        let cache = tempfile::TempDir::new().unwrap();
        let source = FrameSource::new(root.to_path_buf(), cache.path().to_path_buf(), u64::MAX, frame_source::Tools::new("ffmpeg")).unwrap();
        (library, cache, source)
    }

    fn frame_count(video: &Path) -> usize {
        let packets = ffmpeg(&["-i", video.to_str().unwrap(), "-map", "0:v:0", "-c", "copy", "-f", "framecrc", "-"]);
        String::from_utf8_lossy(&packets.stdout).lines().filter(|l| !l.starts_with('#')).count()
    }

    #[test]
    fn exports_a_time_window_from_video_and_screenshots() {
        let _turn = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
        let (library, _cache, source) = small_library();
        let root = library.path();
        let day = root.join("2026-10-04");
        let video = root.join("2026-10-04--09-00-00--hourly.mov");
        let out_dir = tempfile::TempDir::new().unwrap();
        let output = out_dir.path().join("export.mov");
        let request = ExportRequest {
            start: "2026-10-04T09:00:10".into(),
            end: "2026-10-04T10:00:02".into(),
            apps: Vec::new(),
            step: 2,
            output: output.to_string_lossy().into_owned(),
            format: ExportFormat::Video,
        };
        let statuses = Mutex::new(Vec::new());
        // Only one export at a time. (One test, as the claim is global.)
        let held = claim().unwrap();
        assert!(claim().is_err());
        run(held, root, Path::new("ffmpeg"), &source, request, &|s| statuses.lock().unwrap().push(s.clone()));

        let statuses = statuses.into_inner().unwrap();
        let last = statuses.last().unwrap();
        assert_eq!(last.state, ExportState::Done, "{:?}", last.error);
        assert_eq!(last.skipped, 0);
        // Video frames 10-29 and screenshots 1-2: 22 frames, every 2nd kept.
        let encoding = statuses.iter().find(|s| s.state == ExportState::Encoding).unwrap();
        assert_eq!(encoding.total, 11);
        assert_eq!(frame_count(&output), 11);
        assert!(!partial_path(&output).exists());
        // Nothing in the library was touched.
        assert_eq!(std::fs::read_dir(&day).unwrap().count(), 3);
        assert!(video.exists());
        // The next export may start.
        drop(claim().unwrap());
    }

    #[test]
    fn a_resolve_timeline_uses_videos_in_place_and_encodes_only_screenshots() {
        let _turn = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
        let (library, _cache, source) = small_library();
        let root = library.path();
        let out_dir = tempfile::TempDir::new().unwrap();
        let output = out_dir.path().join("Blender.xml");
        let request = ExportRequest {
            start: "2026-10-04T09:00:10".into(),
            end: "2026-10-04T10:00:02".into(),
            apps: Vec::new(),
            // Ignored: a timeline keeps every frame.
            step: 4,
            output: output.to_string_lossy().into_owned(),
            format: ExportFormat::Resolve,
        };
        let statuses = Mutex::new(Vec::new());
        run(claim().unwrap(), root, Path::new("ffmpeg"), &source, request, &|s| statuses.lock().unwrap().push(s.clone()));

        let statuses = statuses.into_inner().unwrap();
        let last = statuses.last().unwrap();
        assert_eq!(last.state, ExportState::Done, "{:?}", last.error);
        // Only the two screenshots are encoded.
        assert_eq!(statuses.iter().find(|s| s.state == ExportState::Encoding).unwrap().total, 2);
        let media = out_dir.path().join("Blender media/screenshots.mov");
        assert_eq!(frame_count(&media), 2);
        let xml = std::fs::read_to_string(&output).unwrap();
        // Video frames 10-29 straight from the library, then the screenshots.
        assert!(xml.contains("<start>0</start><end>20</end><in>10</in><out>30</out>"), "{xml}");
        assert!(xml.contains("<start>20</start><end>22</end><in>0</in><out>2</out>"), "{xml}");
        assert!(xml.contains("2026-10-04--09-00-00--hourly.mov</pathurl>"));
        assert!(xml.contains("screenshots.mov</pathurl>"));
        assert!(!partial_path(&output).exists());
        assert!(!partial_path(&media).exists());
    }
}
