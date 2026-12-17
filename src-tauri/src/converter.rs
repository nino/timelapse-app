//! Background conversion of screenshot PNGs into `.mov` timelapses.
//!
//! This replaces the `all-timelapses-to-video` / `timelapse-to-video` scripts,
//! which encoded whole days at once. Here the unit of work is one clock hour of
//! screenshots. An hour is converted only once it has ended and OCR has read
//! all of it, and one batch runs at a time, starting at most once every ten
//! minutes, so a backlog (say, after a stretch on battery) is worked off
//! quickly once OCR has caught up. Nothing is encoded unless the machine is on
//! AC power, and an encode in progress is paused while the power is unplugged.
//! A boost (see `boost.rs`) lifts these limits for a while. ffmpeg runs at
//! background priority, except during a boost or while the oldest waiting
//! hour is more than `CATCH_UP_AFTER` old: then it encodes at normal
//! priority, still on AC only, until the backlog is younger again.
//!
//! An hour whose video exists counts as converted. Its PNGs are then deleted,
//! as the scripts did, once `OcrCheck` still agrees that OCR has read them.
//!
//! A batch is converted like this:
//! 1. Hard-link its PNGs into `.cache/.convert-<video>/` as a gapless
//!    `00001.png, 00002.png, …` sequence. Screenshot numbering has gaps (black
//!    frames are deleted), and ffmpeg's `%05d` input stops at the first gap.
//! 2. Encode that folder into `.cache/.convert-<video>/out.mov`.
//! 3. Record in `video_frames` which screenshot each video frame came from,
//!    so the frame source can show a frame's capture time once its PNG is
//!    gone.
//! 4. Rename the finished video into the library root, where the frame
//!    source finds it.
//! 5. Store the preview pack ffmpeg wrote alongside the video in the same
//!    run (every `PREVIEW_STEP`-th frame, small), which the viewer shows
//!    while the scrubber is dragged. Old videos get theirs from
//!    `previews.rs` instead.
//!
//! An interrupted batch leaves only a staging folder behind, which the next
//! run clears.

use crate::activity::{Activity, Encoding, State};
use crate::boost::{self, Boost};
use crate::database::ScreenshotDatabase;
use chrono::{DateTime, Local, NaiveDate, NaiveDateTime, TimeZone, Timelike};
use frame_source::previews::{preview_scale, PackKind, PreviewStore, PREVIEW_QUALITY, PREVIEW_STEP};
use frame_source::filed_at;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Frames per second of the output video, as in `timelapse-to-video`.
const FRAMERATE: &str = "15";

/// Upper bound on frames in one batch. At one capture per second an hour is at
/// most 3600 frames; this only matters when mtimes are unreliable (a library
/// copied from elsewhere can have a whole day stamped with one time).
const MAX_FRAMES_PER_BATCH: usize = 3600;

/// How long after an hour ends before it counts as ended. A screenshot taken
/// in the hour's last second can be written a moment later, and once the hour
/// is converted a late frame would be deleted without being in the video.
const LATE_WRITE_GRACE_SECS: i64 = 60;

/// How often a batch may start. When more hours are ready, the next batch
/// starts this long after the previous one started; an encode that takes
/// longer than this is followed by the next one straight away.
const BATCH_INTERVAL: Duration = Duration::from_secs(10 * 60);

/// How old the oldest hour waiting to be converted must be before encodes
/// run at normal priority instead of in the background. A Mac left on AC
/// overnight clears its videos while nobody uses it, so its oldest waiting
/// hour stays under a day (at most 23 h in the hourly backlog log, November
/// 2026); one that is mostly asleep or on battery outside working hours fell
/// days behind, because a background encode barely outpaced capture. Past
/// this age it encodes as during a boost, on AC only.
const CATCH_UP_AFTER: chrono::Duration = chrono::Duration::hours(36);

/// How long to wait before looking again when there is nothing to convert.
const IDLE_POLL: Duration = Duration::from_secs(5 * 60);

/// How long to wait before re-checking the power source while on battery.
const ON_BATTERY_POLL: Duration = Duration::from_secs(60);

/// How long to wait before looking again when there is nothing to convert
/// during a boost, when OCR may finish an hour at any moment.
const BOOSTED_IDLE_POLL: Duration = Duration::from_secs(30);

/// How often a running encode re-checks the power source.
const ENCODE_POWER_CHECK: Duration = Duration::from_secs(30);

/// How often a running encode checks the stop flag and whether a boost
/// started or ended.
const ENCODE_CHECK: Duration = Duration::from_secs(1);

/// The ffmpeg process of the encode in progress, if any. ffmpeg is a separate
/// process, so quitting the app would leave it running, encoding into a
/// staging folder the next launch deletes; `kill_running_encode` stops it.
static RUNNING_ENCODE: Mutex<Option<Child>> = Mutex::new(None);

/// Prefix of the staging folders under `.cache`.
const STAGING_PREFIX: &str = ".convert-";

/// Where in a batch's staging folder ffmpeg writes the preview images.
const PREVIEWS_DIR: &str = "previews";

/// How the hourly video is scaled and padded; previews start from the same
/// picture.
pub(crate) const VIDEO_FILTER: &str = "scale=1800:1124:force_original_aspect_ratio=decrease,\
     pad=1800:1124:(ow-iw)/2:(oh-ih)/2:black,format=yuv420p";

/// Decides whether OCR has read every PNG of a batch. A batch is converted
/// only once it passes, and a converted hour's PNGs are deleted only once
/// every part of it passes.
pub type OcrCheck = Arc<dyn Fn(&HourBatch) -> bool + Send + Sync>;

/// One clock hour of screenshots from one day folder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HourBatch {
    /// Day folder name, `YYYY-MM-DD`.
    pub day: String,
    /// The hour the frames are filed under, 0–23: see `filed_at`.
    pub hour: u32,
    /// When the first frame is filed: see `filed_at`.
    pub start: NaiveDateTime,
    /// Which slice of the hour this is, from 0. Only non-zero when the hour
    /// has more than `MAX_FRAMES_PER_BATCH` frames.
    pub part: usize,
    /// The PNGs, in frame-number order.
    pub frames: Vec<Frame>,
}

/// One screenshot of a batch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    pub number: u32,
    pub path: PathBuf,
    /// When the file was written, just after the screenshot was taken.
    pub modified: DateTime<Local>,
}

impl HourBatch {
    /// File name of the video: `YYYY-MM-DD--HH-MM-SS--hourly.mov`, where the
    /// date is the day folder's and the time is the first frame's (as filed,
    /// so always within that date), with `-2`, `-3`, … after `hourly` for later
    /// parts of an oversized hour.
    ///
    /// The viewer reads the leading date and time as the video's start, and
    /// sorts these alongside the old script's `YYYY-MM-DD--HH-MM-SS.mov`
    /// videos. The `--hourly` tag is what tells the two apart: the old names
    /// carry the time the script ran, which can be any time of day, so a bare
    /// `YYYY-MM-DD--HH-…` name cannot say whether this hour was converted.
    pub fn video_name(&self) -> String {
        let start = self.start.format("%H-%M-%S");
        match self.part {
            0 => format!("{}--{}--hourly.mov", self.day, start),
            n => format!("{}--{}--hourly-{}.mov", self.day, start, n + 1),
        }
    }
}

/// Why `convert_batch` did not produce a video.
#[derive(Debug, PartialEq, Eq)]
pub enum ConvertError {
    /// The encode was stopped because power was unplugged or the converter
    /// was stopped. The source frames are untouched.
    Interrupted,
    /// Anything else. The source frames are untouched.
    Failed(String),
}

impl std::fmt::Display for ConvertError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ConvertError::Interrupted => write!(f, "conversion interrupted"),
            ConvertError::Failed(reason) => write!(f, "{}", reason),
        }
    }
}

/// Whether the machine is drawing from AC power.
///
/// On macOS this asks `pmset`; if that fails the answer is `false`, so an
/// unreadable power state never leads to encoding on battery. Other platforms
/// have no battery check and always report `true`.
pub fn on_ac_power() -> bool {
    if cfg!(target_os = "macos") {
        let reading = Command::new("pmset")
            .args(["-g", "ps"])
            .output()
            .ok()
            .filter(|output| output.status.success())
            .and_then(|output| parse_pmset_power_source(&String::from_utf8_lossy(&output.stdout)));
        log_power_change(reading);
        reading.unwrap_or(false)
    } else {
        true
    }
}

/// Log a change in the power source, or in whether it could be read at all.
/// Several loops ask, so the last reading is shared.
fn log_power_change(reading: Option<bool>) {
    use std::sync::atomic::AtomicU8;
    // 0: not read yet, 1: unreadable, 2: battery, 3: AC.
    static LAST: AtomicU8 = AtomicU8::new(0);
    let code = match reading {
        None => 1,
        Some(false) => 2,
        Some(true) => 3,
    };
    if LAST.swap(code, Ordering::Relaxed) != code {
        match reading {
            None => crate::diagnostics::warn("power", "Could not read the power source").record(),
            Some(false) => crate::diagnostics::info("power", "On battery").record(),
            Some(true) => crate::diagnostics::info("power", "On AC power").record(),
        }
    }
}

/// Parse the first line of `pmset -g ps`, e.g. `Now drawing from 'AC Power'`.
/// Returns `None` when the output does not name a power source.
fn parse_pmset_power_source(output: &str) -> Option<bool> {
    let first_line = output.lines().next()?;
    let source = first_line.split('\'').nth(1)?;
    Some(source == "AC Power")
}

/// Is `name` a day folder name (`YYYY-MM-DD`)?
pub(crate) fn is_day_folder_name(name: &str) -> bool {
    parse_day_folder_name(name).is_some()
}

/// The date of a day folder name (`YYYY-MM-DD`).
fn parse_day_folder_name(name: &str) -> Option<NaiveDate> {
    if name.len() != 10 {
        return None;
    }
    NaiveDate::parse_from_str(name, "%Y-%m-%d").ok()
}

/// Whether clock hour `hour` of `date` ended, with `LATE_WRITE_GRACE_SECS`
/// to spare, by `now`. Measured in real time, so a clock change at the end
/// of the hour doesn't skip the grace; when the clock goes back, the hour's
/// end is the later of its two.
fn hour_has_ended(date: NaiveDate, hour: u32, now: DateTime<Local>) -> bool {
    let start = date.and_hms_opt(hour, 0, 0).expect("every hour exists as a naive time");
    let grace = chrono::Duration::seconds(LATE_WRITE_GRACE_SECS);
    match Local.from_local_datetime(&start).latest() {
        Some(start) => start + chrono::Duration::hours(1) + grace <= now,
        // The hour was skipped when the clock went forward: no frame can be
        // filed in it, but fall back to wall-clock time all the same.
        None => start + chrono::Duration::hours(1) + grace <= now.naive_local(),
    }
}

/// Frame number of a screenshot file name such as `00042.png`.
fn frame_number(file_name: &str) -> Option<u32> {
    file_name.strip_suffix(".png")?.parse().ok()
}

/// Find every hour that is ready to convert, oldest first.
///
/// An hour is ready once it has ended (`now` is past the end of that hour) and
/// its video does not exist yet.
pub fn find_ready_batches(root: &Path, now: DateTime<Local>) -> std::io::Result<Vec<HourBatch>> {
    Ok(find_ended_hours(root, now)?
        .into_iter()
        .flat_map(|hour| hour.parts)
        .filter(|batch| !root.join(batch.video_name()).exists())
        .collect())
}

/// The oldest batch that is ready to convert and that OCR has read in full.
/// Hours OCR has not finished wait, so the video is only made once the text
/// has been read from the full-quality PNGs.
#[cfg(test)]
pub fn next_batch(root: &Path, now: DateTime<Local>, ocr_done: &OcrCheck) -> std::io::Result<Option<HourBatch>> {
    Ok(read_batches(root, now, ocr_done)?.0.into_iter().next())
}

/// Every batch that is ready to convert, split into those OCR has read in
/// full, oldest first, and how many still wait for OCR.
pub fn read_batches(
    root: &Path,
    now: DateTime<Local>,
    ocr_done: &OcrCheck,
) -> std::io::Result<(Vec<HourBatch>, usize)> {
    let (read, unread): (Vec<_>, Vec<_>) =
        find_ready_batches(root, now)?.into_iter().partition(|batch| ocr_done(batch));
    Ok((read, unread.len()))
}

/// Find every hour whose PNGs may be deleted, oldest first, as the batches
/// that make it up.
///
/// That is an hour that has ended, has a video for every part, and passes
/// `ocr_done` for every part. In today's folder the hour holding the
/// highest-numbered frame is kept regardless: `next_filename` numbers new
/// screenshots as `max + 1`, so deleting the newest frame would restart
/// today's numbering at `00001`.
pub fn find_deletable_hours(
    root: &Path,
    now: DateTime<Local>,
    ocr_done: &OcrCheck,
) -> std::io::Result<Vec<Vec<HourBatch>>> {
    Ok(find_ended_hours(root, now)?
        .into_iter()
        .filter(|hour| !hour.holds_todays_newest_frame)
        .filter(|hour| {
            hour.parts
                .iter()
                .all(|batch| root.join(batch.video_name()).exists() && ocr_done(batch))
        })
        .map(|hour| hour.parts)
        .collect())
}

/// Record in the library's database which screenshots each of `parts` was
/// encoded from, so the frame source can time a video's frames once the PNGs
/// are gone. With `only_missing`, a part that already has a record is left
/// alone.
pub fn record_frames(root: &Path, parts: &[HourBatch], only_missing: bool) -> rusqlite::Result<()> {
    let db = ScreenshotDatabase::new(ScreenshotDatabase::path_in(root))?;
    for batch in parts {
        let video = batch.video_name();
        if only_missing && db.has_video_frames(&video)? {
            continue;
        }
        let frames: Vec<_> = batch.frames.iter().map(|frame| (frame.number, frame.modified)).collect();
        db.record_video_frames(&video, &batch.day, &frames)?;
    }
    Ok(())
}

/// Whether each of `parts` holds exactly the frames its video was recorded
/// with. A frame that joined the hour after its video was made is in no
/// video, so none of that hour's PNGs may go.
pub fn matches_record(root: &Path, parts: &[HourBatch]) -> rusqlite::Result<bool> {
    let db = ScreenshotDatabase::new(ScreenshotDatabase::path_in(root))?;
    for batch in parts {
        let numbers: Vec<u32> = batch.frames.iter().map(|frame| frame.number).collect();
        if db.video_frame_numbers(&batch.video_name())? != numbers {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Delete the PNGs of a converted hour, and return how many went.
pub fn delete_frames(parts: &[HourBatch]) -> usize {
    let mut deleted = 0;
    let mut failed = 0;
    let mut first_error = None;
    for frame in parts.iter().flat_map(|batch| &batch.frames) {
        match std::fs::remove_file(&frame.path) {
            Ok(()) => deleted += 1,
            Err(e) => {
                eprintln!("Could not delete converted frame {:?}: {}", frame.path, e);
                failed += 1;
                first_error.get_or_insert_with(|| format!("{:?}: {}", frame.path, e));
            }
        }
    }
    // One event for the hour, not one a frame.
    if let Some(error) = first_error {
        crate::diagnostics::warn("converter", format!("Could not delete {} converted frames, first {}", failed, error))
            .record();
    }
    deleted
}

/// One ended clock hour of one day folder.
struct EndedHour {
    /// The hour's batches, split at `MAX_FRAMES_PER_BATCH`.
    parts: Vec<HourBatch>,
    /// Whether this hour holds the highest-numbered frame of today's folder.
    holds_todays_newest_frame: bool,
}

/// Every hour that has ended, oldest first.
///
/// Frames are bucketed by `frame_source::filed_at`: the local hour of their
/// mtime, kept within the day folder's date. An hour ends a minute after its
/// last second, so a frame written a moment late still makes it in.
fn find_ended_hours(root: &Path, now: DateTime<Local>) -> std::io::Result<Vec<EndedHour>> {
    let today = now.format("%Y-%m-%d").to_string();
    let mut hours = Vec::new();

    let mut days: Vec<(String, NaiveDate)> = std::fs::read_dir(root)?
        .filter_map(|entry| entry.ok())
        .filter(|entry| entry.file_type().map(|t| t.is_dir()).unwrap_or(false))
        .filter_map(|entry| entry.file_name().to_str().map(str::to_string))
        .filter_map(|name| parse_day_folder_name(&name).map(|date| (name, date)))
        .collect();
    days.sort();

    for (day, date) in days {
        let day_dir = root.join(&day);

        let mut frames: Vec<Frame> = Vec::new();
        for entry in std::fs::read_dir(&day_dir)?.filter_map(|entry| entry.ok()) {
            let Some(number) = entry.file_name().to_str().and_then(frame_number) else {
                continue;
            };
            let Ok(modified) = entry.metadata().and_then(|m| m.modified()) else {
                continue;
            };
            frames.push(Frame {
                number,
                path: entry.path(),
                modified: modified.into(),
            });
        }
        frames.sort_by_key(|frame| frame.number);

        let todays_newest = if day == today {
            frames.last().map(|frame| frame.number)
        } else {
            None
        };

        let filed = |frame: &Frame| filed_at(frame.modified.naive_local(), date);
        let mut by_hour: BTreeMap<u32, Vec<Frame>> = BTreeMap::new();
        for frame in frames {
            by_hour.entry(filed(&frame).hour()).or_default().push(frame);
        }

        for (hour, hour_frames) in by_hour {
            if !hour_has_ended(date, hour, now) {
                continue;
            }
            let holds_todays_newest_frame =
                todays_newest.is_some_and(|newest| hour_frames.iter().any(|frame| frame.number == newest));
            let parts = hour_frames
                .chunks(MAX_FRAMES_PER_BATCH)
                .enumerate()
                .map(|(part, chunk)| HourBatch {
                    day: day.clone(),
                    hour,
                    start: filed(&chunk[0]),
                    part,
                    frames: chunk.to_vec(),
                })
                .collect();
            hours.push(EndedHour {
                parts,
                holds_todays_newest_frame,
            });
        }
    }

    Ok(hours)
}

/// Remove day folders that are empty, except today's, which the photographer
/// is writing into. `all-timelapses-to-video` did the same.
pub fn remove_empty_day_folders(root: &Path, now: DateTime<Local>) -> std::io::Result<usize> {
    let mut removed = 0;
    for entry in std::fs::read_dir(root)?.filter_map(|entry| entry.ok()) {
        let Some(date) = entry.file_name().to_str().and_then(parse_day_folder_name) else {
            continue;
        };
        // Yesterday's folder can still be about to receive the frame taken
        // in its last second.
        if !hour_has_ended(date, 23, now) || !entry.path().is_dir() {
            continue;
        }
        if std::fs::read_dir(entry.path())?.next().is_none() {
            std::fs::remove_dir(entry.path())?;
            removed += 1;
        }
    }
    Ok(removed)
}

/// Delete staging folders left by interrupted conversions.
fn clear_stale_staging(root: &Path) -> std::io::Result<()> {
    let cache_dir = root.join(".cache");
    if !cache_dir.is_dir() {
        return Ok(());
    }
    for entry in std::fs::read_dir(&cache_dir)?.filter_map(|entry| entry.ok()) {
        let is_staging = entry
            .file_name()
            .to_str()
            .is_some_and(|name| name.starts_with(STAGING_PREFIX));
        if is_staging && entry.path().is_dir() {
            std::fs::remove_dir_all(entry.path())?;
        }
    }
    Ok(())
}

/// Convert one batch. `encode` turns a folder of gapless `%05d.png` frames
/// into the video at the given path; it is a parameter so tests can run the
/// publishing and cleanup steps without ffmpeg.
///
/// Returns the published video's file name. The source frames are never
/// modified.
pub fn convert_batch(
    root: &Path,
    batch: &HourBatch,
    previews: Option<&PreviewStore>,
    encode: impl FnOnce(&Path, &Path) -> Result<(), ConvertError>,
) -> Result<String, ConvertError> {
    let failed = |what: &str, e: std::io::Error| ConvertError::Failed(format!("{}: {}", what, e));

    let video_name = batch.video_name();
    let stem = video_name.trim_end_matches(".mov");
    let staging = root.join(".cache").join(format!("{}{}", STAGING_PREFIX, stem));
    if staging.exists() {
        std::fs::remove_dir_all(&staging).map_err(|e| failed("Failed to clear staging folder", e))?;
    }
    std::fs::create_dir_all(&staging).map_err(|e| failed("Failed to create staging folder", e))?;

    let result = (|| {
        for (index, frame) in batch.frames.iter().enumerate() {
            let link = staging.join(format!("{:05}.png", index + 1));
            // A hard link costs nothing and the staging folder sits in the
            // same library, so it is on the same filesystem. Copy if that
            // still fails.
            if std::fs::hard_link(&frame.path, &link).is_err() {
                std::fs::copy(&frame.path, &link).map_err(|e| failed("Failed to stage frame", e))?;
            }
        }

        std::fs::create_dir_all(staging.join(PREVIEWS_DIR)).map_err(|e| failed("Failed to create the previews folder", e))?;
        let staged_video = staging.join("out.mov");
        encode(&staging, &staged_video)?;

        let produced = std::fs::metadata(&staged_video).map(|m| m.len() > 0).unwrap_or(false);
        if !produced {
            return Err(ConvertError::Failed(format!(
                "Encoding {} produced no video",
                stem
            )));
        }

        // `rename` replaces an existing file, and a video already at this
        // name may be one nothing else can regenerate.
        let published = root.join(&video_name);
        if published.exists() {
            return Err(ConvertError::Failed(format!("{} already exists", video_name)));
        }

        // Before publishing, so the video's record is in place when the
        // viewer first sees it. A failure doesn't throw the encode away: the
        // hour's PNGs are only deleted once the record has been written.
        if let Err(e) = record_frames(root, std::slice::from_ref(batch), false) {
            crate::diagnostics::warn("converter", format!("Could not record the frames of {}; will retry before deleting them: {}", video_name, e)).record();
        }
        std::fs::rename(&staged_video, &published)
            .map_err(|e| failed("Failed to publish video", e))?;
        if let Some(store) = previews {
            // Without them the viewer only waits for decodes while dragging
            // over this hour, and the background builder fills them in.
            let stored = frame_source::video_key(&published).map_err(|e| e.to_string()).and_then(|key| {
                store
                    .write_from_dir(&key, PackKind::Full, &staging.join(PREVIEWS_DIR), |n| Some(n * PREVIEW_STEP))
                    .map_err(|e| e.to_string())
            });
            if let Err(e) = stored {
                crate::diagnostics::warn("converter", format!("Could not store the previews of {}: {}", video_name, e)).record();
            }
        }
        Ok(video_name.clone())
    })();

    let _ = std::fs::remove_dir_all(&staging);
    result
}

/// The ffmpeg invocation from `timelapse-to-video`, with a faster preset and
/// a shorter keyframe interval, reading `frames_dir` and writing `output`, under the background
/// policy if `background`. The same run writes every `PREVIEW_STEP`-th frame
/// as a small JPEG into `frames_dir/previews/`, which costs little next to
/// the x265 encode because the frames are already decoded.
fn ffmpeg_command(frames_dir: &Path, output: &Path, background: bool) -> Command {
    // On macOS, run ffmpeg under the background QoS policy: the scheduler
    // throttles it and, on Apple Silicon, keeps it on the efficiency cores,
    // which is most of what keeps the machine cool while it encodes. A boost
    // lifts that while it lasts (`set_background`). One already on when the
    // encode starts leaves taskpolicy out: lifting the policy right after
    // the spawn could come before taskpolicy has applied it.
    let mut command = if cfg!(target_os = "macos") && background {
        let mut command = Command::new("taskpolicy");
        command.arg("-b").arg(crate::paths::ffmpeg());
        command
    } else {
        Command::new(crate::paths::ffmpeg())
    };
    command
        // `-progress pipe:1` reports `frame=N` on stdout, for the Activity
        // window's percentage.
        .args(["-y", "-loglevel", "error", "-nostats", "-progress", "pipe:1"])
        .args(["-framerate", FRAMERATE, "-i"])
        .arg(frames_dir.join("%05d.png"))
        // `slower` rather than the script's `veryslow`: at background
        // priority a `veryslow` encode took about an hour per hour of
        // screenshots, so a backlog never shrank (the hourly backlog log,
        // November 2026). On a synthetic text-scrolling test `slower` took
        // 28% less time for a file 0.5% bigger.
        .args(["-c:v", "libx265", "-crf", "28", "-preset", "slower"])
        // A keyframe every 2 s instead of x265's default of about every
        // 17 s: showing a frame that isn't cached decodes from the keyframe
        // before it, so this caps that at 30 frames. Measured on one of
        // Nino's hours: files about 19% bigger.
        .args(["-g", "30", "-vf"])
        .arg(VIDEO_FILTER)
        .args(["-tag:v", "hvc1"])
        // The index at the front, so a player reading the file in ranges (the
        // viewer's beta video player) finds it without walking the file.
        .args(["-movflags", "+faststart"])
        .arg(output)
        // The second output: options from here on are for it.
        .arg("-vf")
        .arg(format!("select=not(mod(n\\,{PREVIEW_STEP})),{VIDEO_FILTER},{}", preview_scale()))
        .args(["-fps_mode", "passthrough", "-q:v", PREVIEW_QUALITY])
        .arg(frames_dir.join(PREVIEWS_DIR).join("%05d.jpg"));
    command
}

/// Kill the encode in progress, if there is one. The app calls this when it
/// quits or restarts; the hour is converted again from the start on the next
/// launch.
pub fn kill_running_encode() {
    kill_encode_in(&RUNNING_ENCODE);
}

fn kill_encode_in(slot: &Mutex<Option<Child>>) {
    let mut slot = slot.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(child) = slot.as_mut() {
        let _ = child.kill();
        let _ = child.wait();
    }
}

/// What a running encode should do, as `wait_or_kill`'s `check` decides.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Control {
    Run,
    /// Freeze ffmpeg where it is (on battery); `Run` lets it carry on.
    Pause,
    /// Kill ffmpeg (the converter is stopping).
    Stop,
}

/// Put the process `pid` under the background policy `taskpolicy -b` starts
/// ffmpeg with, or take it out of it. Only macOS has that policy; elsewhere
/// this does nothing.
fn set_background(pid: u32, background: bool) {
    #[cfg(target_os = "macos")]
    {
        let priority = if background { libc::PRIO_DARWIN_BG } else { 0 };
        // SAFETY: only changes the scheduling of `pid`, our own unreaped
        // child, so it cannot belong to another process.
        if unsafe { libc::setpriority(libc::PRIO_DARWIN_PROCESS, pid as libc::id_t, priority) } != 0 {
            let error = std::io::Error::last_os_error();
            crate::diagnostics::warn("converter", format!("Could not change ffmpeg's priority: {}", error)).record();
        }
    }
    #[cfg(not(target_os = "macos"))]
    let _ = (pid, background);
}

/// Freeze (`SIGSTOP`) or thaw (`SIGCONT`) `child`. Returns whether that
/// worked; where it can't, the caller kills the encode instead.
fn set_suspended(child: &Child, suspended: bool) -> bool {
    #[cfg(unix)]
    {
        let signal = if suspended { libc::SIGSTOP } else { libc::SIGCONT };
        // SAFETY: `kill` only sends a signal; the pid is our own unreaped
        // child, so it cannot belong to another process.
        unsafe { libc::kill(child.id() as libc::pid_t, signal) == 0 }
    }
    #[cfg(not(unix))]
    {
        let _ = (child, suspended);
        false
    }
}

/// Wait for `child`, asking `check` every `check_every` what it should do:
/// carry on, pause (frozen until `check` says `Run` again; `on_pause` hears
/// of each change) or stop (killed). The child's exit is checked every
/// second. While it runs the child sits in `slot`, where `kill_encode_in` can
/// reach it.
fn wait_or_kill(
    slot: &Mutex<Option<Child>>,
    child: Child,
    check_every: Duration,
    mut check: impl FnMut() -> Control,
    mut on_pause: impl FnMut(bool),
) -> Result<(), ConvertError> {
    *slot.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(child);
    let result = wait_in(slot, check_every, &mut check, &mut on_pause);
    slot.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).take();
    result
}

fn wait_in(
    slot: &Mutex<Option<Child>>,
    check_every: Duration,
    check: &mut impl FnMut() -> Control,
    on_pause: &mut impl FnMut(bool),
) -> Result<(), ConvertError> {
    let mut last_check = Instant::now();
    let mut paused = false;
    loop {
        let mut guard = slot.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some(child) = guard.as_mut() else {
            return Err(ConvertError::Interrupted);
        };
        match child.try_wait() {
            Ok(Some(status)) if status.success() => return Ok(()),
            Ok(Some(status)) => {
                let mut stderr = String::new();
                if let Some(mut pipe) = child.stderr.take() {
                    use std::io::Read;
                    let _ = pipe.read_to_string(&mut stderr);
                }
                return Err(ConvertError::Failed(format!("ffmpeg exited with {}: {}", status, stderr.trim())));
            }
            Ok(None) => {}
            Err(e) => return Err(ConvertError::Failed(format!("Failed to wait for ffmpeg: {}", e))),
        }

        if last_check.elapsed() >= check_every {
            last_check = Instant::now();
            let control = check();
            let stop = match control {
                Control::Stop => true,
                Control::Pause if !paused => {
                    paused = set_suspended(child, true);
                    if paused {
                        on_pause(true);
                    }
                    !paused
                }
                Control::Run if paused => {
                    // Should it fail, the next check tries again.
                    if set_suspended(child, false) {
                        paused = false;
                        on_pause(false);
                    }
                    false
                }
                _ => false,
            };
            if stop {
                // A frozen process still dies of SIGKILL.
                let _ = child.kill();
                let _ = child.wait();
                return Err(ConvertError::Interrupted);
            }
        }
        drop(guard);

        std::thread::sleep(Duration::from_secs(1).min(check_every));
    }
}

/// The frame count in a line of ffmpeg's `-progress` output (`frame=123`).
fn progress_frame(line: &str) -> Option<usize> {
    line.trim().strip_prefix("frame=")?.trim().parse().ok()
}

/// Encode with ffmpeg, pausing while the power is unplugged (unless `boost`
/// allows battery) and giving up if `running` clears. ffmpeg runs at
/// background priority except during a boost or while `catching_up`. `on_progress` is called with
/// the number of frames encoded so far, and `on_pause` with `true` when the
/// encode pauses and `false` when it carries on.
fn encode_with_ffmpeg(
    frames_dir: &Path,
    output: &Path,
    running: &AtomicBool,
    boost: &Boost,
    catching_up: bool,
    on_progress: impl Fn(usize) + Send + 'static,
    on_pause: impl FnMut(bool),
) -> Result<(), ConvertError> {
    let mut boosted = boost.is_on();
    let mut child = ffmpeg_command(frames_dir, output, !(boosted || catching_up))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        // `-loglevel error` keeps stderr short enough that it cannot fill the
        // pipe while nothing reads it.
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| {
            ConvertError::Failed(format!(
                "Failed to run ffmpeg: {}. The app bundles ffmpeg; outside a bundle it must be on PATH.",
                e
            ))
        })?;

    // Read the progress reports as they come; the thread ends when ffmpeg
    // exits and closes the pipe.
    if let Some(stdout) = child.stdout.take() {
        std::thread::spawn(move || {
            use std::io::BufRead;
            for line in std::io::BufReader::new(stdout).lines().map_while(Result::ok) {
                if let Some(frames) = progress_frame(&line) {
                    on_progress(frames);
                }
            }
        });
    }

    // The child is reaped only once it has exited, after which `check` is no
    // longer called, so its pid stays its own while `check` uses it.
    let pid = child.id();
    let mut power: Option<(Instant, bool)> = None;
    wait_or_kill(
        &RUNNING_ENCODE,
        child,
        ENCODE_CHECK,
        || {
            if !running.load(Ordering::SeqCst) {
                return Control::Stop;
            }
            let boosted_now = boost.is_on();
            if boosted_now != boosted {
                boosted = boosted_now;
                if !catching_up {
                    set_background(pid, !boosted);
                }
                // Look at the power again: the boost may allow battery, or
                // its end may forbid it.
                power = None;
            }
            let may_work = boost.may_work(|| match power {
                Some((at, on_ac)) if at.elapsed() < ENCODE_POWER_CHECK => on_ac,
                _ => {
                    let on_ac = on_ac_power();
                    power = Some((Instant::now(), on_ac));
                    on_ac
                }
            });
            if may_work {
                Control::Run
            } else {
                Control::Pause
            }
        },
        on_pause,
    )
}

/// Runs batches in the background for as long as it is started.
pub struct Converter {
    root: PathBuf,
    previews: Option<Arc<PreviewStore>>,
    running: Arc<AtomicBool>,
    ocr_done: OcrCheck,
    activity: Arc<Activity>,
    boost: Arc<Boost>,
}

impl Converter {
    pub fn with_ocr_check(root: PathBuf, ocr_done: OcrCheck) -> Self {
        Converter {
            root,
            previews: None,
            running: Arc::new(AtomicBool::new(false)),
            ocr_done,
            activity: Arc::default(),
            boost: Arc::default(),
        }
    }

    /// Follow `boost`: while one is on, run at full speed.
    pub fn boosted_by(mut self, boost: Arc<Boost>) -> Self {
        self.boost = boost;
        self
    }

    /// Store each new video's previews in `store`.
    pub fn with_previews(mut self, store: Option<Arc<PreviewStore>>) -> Self {
        self.previews = store;
        self
    }

    /// Report progress to `activity`, for the Activity window.
    pub fn reporting_to(mut self, activity: Arc<Activity>) -> Self {
        self.activity = activity;
        self
    }

    /// Spawn the conversion loop. Like `Photographer::start`, this calls
    /// `tokio::spawn`; the loop exits the first time it is polled after
    /// `stop()`.
    pub fn start(&self) {
        self.running.store(true, Ordering::SeqCst);
        let root = self.root.clone();
        let running = Arc::clone(&self.running);
        let ocr_done = Arc::clone(&self.ocr_done);
        let activity = Arc::clone(&self.activity);
        let boost = Arc::clone(&self.boost);
        let previews = self.previews.clone();

        tokio::spawn(async move {
            println!("Starting video conversion background task...");
            if let Err(e) = clear_stale_staging(&root) {
                crate::diagnostics::warn("converter", format!("Failed to clear stale conversion folders: {}", e)).record();
            }

            let mut boost_changes = boost.subscribe();
            let mut deleted_at: Option<Instant> = None;
            while running.load(Ordering::SeqCst) {
                // At most once a minute: a boost can wake the loop every few
                // seconds, and each time would scan the whole library.
                if deleted_at.is_none_or(|at| at.elapsed() >= ON_BATTERY_POLL) {
                    deleted_at = Some(Instant::now());
                    delete_converted(&root, &ocr_done, &activity);
                }
                let (state, wait) = Self::run_once(&root, &running, &ocr_done, &activity, &boost, &previews).await;
                activity.converter_sleeps(state, wait);
                // A boost starting or stopping ends the wait early.
                boost::wait(&mut boost_changes, wait).await;
            }

            println!("Video conversion background task stopped.");
        });
    }

    // Nothing stops the converter yet: it runs for the life of the app. This
    // is here for the same reason as `Photographer::stop`, for whatever
    // command or test needs it first.
    #[allow(dead_code)]
    pub fn stop(&self) {
        self.running.store(false, Ordering::SeqCst);
    }

    /// Convert at most one batch, and return what the converter waits for
    /// and how long before the next attempt.
    async fn run_once(
        root: &Path,
        running: &Arc<AtomicBool>,
        ocr_done: &OcrCheck,
        activity: &Arc<Activity>,
        boost: &Arc<Boost>,
        previews: &Option<Arc<PreviewStore>>,
    ) -> (State, Duration) {
        let now = Local::now();

        if let Some(left) = boost.low_power_left() {
            return (State::LowPower, left);
        }
        if !boost.may_work(on_ac_power) {
            let poll = if boost.is_on() { boost::BOOSTED_POWER_POLL } else { ON_BATTERY_POLL };
            return (State::OnBattery, poll);
        }
        let idle_poll = if boost.is_on() { BOOSTED_IDLE_POLL } else { IDLE_POLL };

        let batch = match read_batches(root, now, ocr_done) {
            Ok((read, waiting_for_ocr)) => {
                activity.conversion_backlog(read.len().saturating_sub(1), waiting_for_ocr);
                match read.into_iter().next() {
                    Some(batch) => batch,
                    None => return (State::Idle, idle_poll),
                }
            }
            Err(e) => {
                crate::diagnostics::error("converter", format!("Failed to scan for screenshots to convert: {}", e)).record();
                return (State::Idle, idle_poll);
            }
        };

        println!(
            "Converting {} frames from {} {:02}:00",
            batch.frames.len(),
            batch.day,
            batch.hour
        );
        let catching_up = is_far_behind(&batch, now);
        if catching_up {
            crate::diagnostics::info("converter", "Catching up at normal priority")
                .data(serde_json::json!({ "day": batch.day, "hour": batch.hour }))
                .record();
        }
        let started = Instant::now();
        let video_name = batch.video_name();
        activity.encoding_started(Encoding {
            video: video_name.clone(),
            day: batch.day.clone(),
            hour: batch.hour,
            frames: batch.frames.len(),
            started_at: Local::now(),
            frames_done: 0,
            paused_since: None,
            paused_secs: 0,
        });
        let root_owned = root.to_path_buf();
        let running_owned = Arc::clone(running);
        let progress = Arc::clone(activity);
        let pauses = Arc::clone(activity);
        let boost_owned = Arc::clone(boost);
        let previews = previews.clone();
        let result = tokio::task::spawn_blocking(move || {
            convert_batch(&root_owned, &batch, previews.as_deref(), |frames_dir, output| {
                encode_with_ffmpeg(
                    frames_dir,
                    output,
                    &running_owned,
                    &boost_owned,
                    catching_up,
                    move |frames| progress.encoding_progress(frames),
                    |paused| {
                        if paused {
                            let state = if boost_owned.is_low_power() { State::LowPower } else { State::OnBattery };
                            println!("Paused the encode: {:?}", state);
                            pauses.encoding_paused(state);
                        } else {
                            println!("Resumed the encode");
                            pauses.encoding_resumed();
                        }
                    },
                )
            })
        })
        .await
        .unwrap_or_else(|e| Err(ConvertError::Failed(format!("Conversion task panicked: {}", e))));

        let took = started.elapsed();
        match result {
            Ok(video_name) => {
                println!("Published {} after {}s", video_name, took.as_secs());
                activity.encoding_finished(video_name, took, None);
                (State::Resting, rest_after(took, boost.is_on()))
            }
            Err(ConvertError::Interrupted) => {
                println!("Video conversion stopped; the frames were kept");
                activity.encoding_finished(video_name, took, Some("Stopped before it finished".to_string()));
                (State::OnBattery, ON_BATTERY_POLL)
            }
            Err(e) => {
                eprintln!("Video conversion failed, frames kept: {}", e);
                activity.encoding_finished(video_name, took, Some(e.to_string()));
                // Not straight away even during a boost: the same hour is
                // next in line and would likely fail again at once.
                (State::Resting, rest_after(took, false))
            }
        }
    }
}

/// Delete the PNGs of every hour that may go, and remove day folders left
/// empty. Deleting is cheap, so it does not wait for AC power.
fn delete_converted(root: &Path, ocr_done: &OcrCheck, activity: &Activity) {
    let now = Local::now();
    match find_deletable_hours(root, now, ocr_done) {
        Ok(hours) => {
            for parts in hours {
                let hour = format!("{} {:02}:00", parts[0].day, parts[0].hour);
                // Videos converted before frames were recorded get their
                // record here, while the PNGs still say what is in them.
                let kept = match record_frames(root, &parts, true).map(|()| matches_record(root, &parts)) {
                    Err(e) => Some(format!("could not record them: {}", e)),
                    Ok(Ok(true)) => None,
                    Ok(Ok(false)) => Some("some are not in its video".to_string()),
                    Ok(Err(e)) => Some(format!("could not check its video: {}", e)),
                };
                if let Some(why) = kept {
                    crate::diagnostics::warn("converter", format!("Kept the frames of {}: {}", hour, why)).record();
                    continue;
                }
                let deleted = delete_frames(&parts);
                activity.frames_deleted(deleted);
                crate::diagnostics::info("converter", "Deleted converted frames")
                    .data(serde_json::json!({ "day": parts[0].day, "hour": parts[0].hour, "frames": deleted }))
                    .record();
                println!("Deleted {} converted frames from {}", deleted, hour);
            }
        }
        Err(e) => {
            crate::diagnostics::error("converter", format!("Failed to scan for converted screenshots: {}", e)).record();
        }
    }
    if let Err(e) = remove_empty_day_folders(root, now) {
        crate::diagnostics::warn("converter", format!("Failed to remove empty day folders: {}", e)).record();
    }
}

/// Whether `batch`, the oldest hour waiting, started more than
/// `CATCH_UP_AFTER` before `now`, so it is encoded at normal priority.
fn is_far_behind(batch: &HourBatch, now: DateTime<Local>) -> bool {
    now.naive_local() - batch.start > CATCH_UP_AFTER
}

/// How long to wait after a batch that took `took`, so that the next one
/// starts `BATCH_INTERVAL` after this one started. During a boost the next
/// one starts straight away.
fn rest_after(took: Duration, boosted: bool) -> Duration {
    if boosted {
        Duration::ZERO
    } else {
        BATCH_INTERVAL.saturating_sub(took)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use std::fs::{self, File, FileTimes};
    use std::time::SystemTime;
    use tempfile::TempDir;

    fn at(day: &str, hour: u32, minute: u32) -> DateTime<Local> {
        let date = NaiveDate::parse_from_str(day, "%Y-%m-%d").unwrap();
        Local
            .from_local_datetime(&date.and_hms_opt(hour, minute, 0).unwrap())
            .single()
            .unwrap()
    }

    /// Write a screenshot `<root>/<day>/<number>.png` stamped with `when`.
    fn frame(root: &Path, day: &str, number: u32, when: DateTime<Local>) -> PathBuf {
        let dir = root.join(day);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join(format!("{:05}.png", number));
        fs::write(&path, format!("frame {}", number)).unwrap();
        File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_times(FileTimes::new().set_modified(SystemTime::from(when)))
            .unwrap();
        path
    }

    /// An encoder that writes a placeholder video and records how many frames
    /// it was handed.
    fn fake_encode(seen: &mut usize) -> impl FnOnce(&Path, &Path) -> Result<(), ConvertError> + '_ {
        move |frames_dir, output| {
            *seen = fs::read_dir(frames_dir)
                .unwrap()
                .filter(|entry| entry.as_ref().unwrap().path().extension().is_some_and(|ext| ext == "png"))
                .count();
            fs::write(output, b"video").unwrap();
            Ok(())
        }
    }

    #[test]
    fn parses_pmset_power_source() {
        let ac = "Now drawing from 'AC Power'\n -InternalBattery-0 (id=1)\t100%; charged; 0:00 remaining present: true\n";
        let battery = "Now drawing from 'Battery Power'\n -InternalBattery-0 (id=1)\t80%; discharging\n";
        let ups = "Now drawing from 'UPS Power'\n";
        assert_eq!(parse_pmset_power_source(ac), Some(true));
        assert_eq!(parse_pmset_power_source(battery), Some(false));
        assert_eq!(parse_pmset_power_source(ups), Some(false));
        assert_eq!(parse_pmset_power_source(""), None);
        assert_eq!(parse_pmset_power_source("something else"), None);
    }

    #[test]
    fn groups_frames_by_hour_and_skips_the_hour_in_progress() {
        let temp = TempDir::new().unwrap();
        let root = temp.path();
        frame(root, "2026-10-01", 1, at("2026-10-01", 9, 10));
        frame(root, "2026-10-01", 2, at("2026-10-01", 9, 50));
        frame(root, "2026-10-01", 4, at("2026-10-01", 10, 5));
        frame(root, "2026-10-01", 5, at("2026-10-01", 11, 30));

        let batches = find_ready_batches(root, at("2026-10-01", 11, 45)).unwrap();

        // Hours that ended convert; 11:00 is still going.
        let summary: Vec<(u32, usize)> = batches.iter().map(|b| (b.hour, b.frames.len())).collect();
        assert_eq!(summary, vec![(9, 2), (10, 1)]);
        assert_eq!(batches[0].video_name(), "2026-10-01--09-10-00--hourly.mov");
    }

    #[test]
    fn files_a_frame_written_after_midnight_under_its_folders_last_hour() {
        let temp = TempDir::new().unwrap();
        let root = temp.path();
        frame(root, "2026-10-01", 1, at("2026-10-01", 0, 10));
        frame(root, "2026-10-01", 2, at("2026-10-01", 23, 30));
        // Taken at 23:59:59 and written just after midnight, into the folder
        // of the day it was taken.
        frame(root, "2026-10-01", 3, at("2026-10-02", 0, 0));

        let batches = find_ready_batches(root, at("2026-10-02", 0, 5)).unwrap();

        let summary: Vec<(u32, String, usize)> = batches
            .iter()
            .map(|b| (b.hour, b.video_name(), b.frames.len()))
            .collect();
        assert_eq!(
            summary,
            vec![
                (0, "2026-10-01--00-10-00--hourly.mov".to_string(), 1),
                (23, "2026-10-01--23-30-00--hourly.mov".to_string(), 2),
            ]
        );
    }

    #[test]
    fn a_frame_written_after_midnight_alone_is_named_within_its_day() {
        let temp = TempDir::new().unwrap();
        let root = temp.path();
        frame(root, "2026-10-01", 1, at("2026-10-02", 0, 0));

        let batches = find_ready_batches(root, at("2026-10-02", 0, 5)).unwrap();

        assert_eq!(batches.len(), 1);
        assert_eq!(batches[0].hour, 23);
        assert_eq!(batches[0].video_name(), "2026-10-01--23-59-59--hourly.mov");
    }

    #[test]
    fn waits_a_minute_after_the_hour_for_late_writes() {
        let temp = TempDir::new().unwrap();
        let root = temp.path();
        frame(root, "2026-10-01", 1, at("2026-10-01", 9, 30));
        let just_after = at("2026-10-01", 10, 0) + chrono::Duration::seconds(30);

        assert!(find_ready_batches(root, just_after).unwrap().is_empty());
        assert_eq!(find_ready_batches(root, at("2026-10-01", 10, 1)).unwrap().len(), 1);
    }

    #[test]
    fn skips_hours_that_already_have_a_video() {
        let temp = TempDir::new().unwrap();
        let root = temp.path();
        frame(root, "2026-10-04", 1, at("2026-10-04", 8, 0));
        frame(root, "2026-10-04", 2, at("2026-10-04", 9, 0));
        fs::write(root.join("2026-10-04--08-00-00--hourly.mov"), b"done").unwrap();

        let batches = find_ready_batches(root, at("2026-10-04", 12, 0)).unwrap();

        let hours: Vec<u32> = batches.iter().map(|b| b.hour).collect();
        assert_eq!(hours, vec![9]);
    }

    // The old script named a whole day's video after the time it ran, so
    // `2026-10-01--09-…` from it says nothing about 09:00 of that day.
    #[test]
    fn a_legacy_video_does_not_mark_an_hour_converted() {
        let temp = TempDir::new().unwrap();
        let root = temp.path();
        frame(root, "2026-10-01", 1, at("2026-10-01", 9, 0));
        fs::write(root.join("2026-10-01--09-00-00.mov"), b"whole day").unwrap();
        let now = at("2026-10-02", 0, 0);

        assert_eq!(find_ready_batches(root, now).unwrap().len(), 1);
        assert!(find_deletable_hours(root, now, &always(true)).unwrap().is_empty());
    }

    fn always(answer: bool) -> OcrCheck {
        Arc::new(move |_| answer)
    }

    #[test]
    fn deletes_only_converted_hours_that_pass_the_check() {
        let temp = TempDir::new().unwrap();
        let root = temp.path();
        let converted = frame(root, "2026-10-01", 1, at("2026-10-01", 8, 0));
        frame(root, "2026-10-01", 2, at("2026-10-01", 9, 0));
        fs::write(root.join("2026-10-01--08-00-00--hourly.mov"), b"video").unwrap();
        let now = at("2026-10-02", 0, 0);

        assert!(
            find_deletable_hours(root, now, &always(false)).unwrap().is_empty(),
            "nothing goes until the check agrees"
        );

        let hours = find_deletable_hours(root, now, &always(true)).unwrap();
        assert_eq!(hours.len(), 1, "09:00 has no video yet");
        assert_eq!(delete_frames(&hours[0]), 1);
        assert!(!converted.exists());
        assert!(
            find_ready_batches(root, now).unwrap().iter().all(|b| b.hour != 8),
            "a deleted hour is not converted again"
        );
    }

    #[test]
    fn keeps_the_hour_with_todays_newest_frame() {
        let temp = TempDir::new().unwrap();
        let root = temp.path();
        frame(root, "2026-10-04", 1, at("2026-10-04", 8, 0));
        frame(root, "2026-10-04", 2, at("2026-10-04", 9, 0));
        fs::write(root.join("2026-10-04--08-00-00--hourly.mov"), b"video").unwrap();
        fs::write(root.join("2026-10-04--09-00-00--hourly.mov"), b"video").unwrap();

        // Both hours are converted, but deleting 00002.png would make the next
        // screenshot 00001.png again.
        let hours = find_deletable_hours(root, at("2026-10-04", 12, 0), &always(true)).unwrap();
        let deletable: Vec<u32> = hours.iter().map(|parts| parts[0].hour).collect();
        assert_eq!(deletable, vec![8]);

        // The same layout on a past day can go entirely.
        let hours = find_deletable_hours(root, at("2026-10-05", 12, 0), &always(true)).unwrap();
        let deletable: Vec<u32> = hours.iter().map(|parts| parts[0].hour).collect();
        assert_eq!(deletable, vec![8, 9]);
    }

    #[test]
    fn an_oversized_hour_is_deleted_only_once_every_part_is_converted() {
        let temp = TempDir::new().unwrap();
        let root = temp.path();
        let when = at("2026-10-01", 9, 0);
        for n in 1..=(MAX_FRAMES_PER_BATCH as u32 + 1) {
            frame(root, "2026-10-01", n, when);
        }
        fs::write(root.join("2026-10-01--09-00-00--hourly.mov"), b"part 1").unwrap();
        let now = at("2026-10-02", 0, 0);

        assert!(find_deletable_hours(root, now, &always(true)).unwrap().is_empty());

        fs::write(root.join("2026-10-01--09-00-00--hourly-2.mov"), b"part 2").unwrap();
        let hours = find_deletable_hours(root, now, &always(true)).unwrap();
        assert_eq!(hours.len(), 1);
        assert_eq!(hours[0].len(), 2);
    }

    #[test]
    fn orders_frames_by_number_and_ignores_other_files() {
        let temp = TempDir::new().unwrap();
        let root = temp.path();
        let when = at("2026-10-01", 9, 0);
        let f10 = frame(root, "2026-10-01", 10, when);
        let f9 = frame(root, "2026-10-01", 9, when);
        fs::write(root.join("2026-10-01").join("notes.txt"), b"x").unwrap();
        fs::create_dir_all(root.join(".cache").join("2026-10-01")).unwrap();
        fs::create_dir_all(root.join("not-a-day")).unwrap();
        fs::write(root.join("2026-09-30--10-00-00.mov"), b"video").unwrap();

        let batches = find_ready_batches(root, at("2026-10-02", 0, 0)).unwrap();

        assert_eq!(batches.len(), 1);
        let paths: Vec<PathBuf> = batches[0].frames.iter().map(|frame| frame.path.clone()).collect();
        assert_eq!(paths, vec![f9, f10]);
    }

    #[test]
    fn splits_oversized_hours() {
        let temp = TempDir::new().unwrap();
        let root = temp.path();
        let when = at("2026-10-01", 9, 0);
        for n in 1..=(MAX_FRAMES_PER_BATCH as u32 + 5) {
            frame(root, "2026-10-01", n, when);
        }

        let batches = find_ready_batches(root, at("2026-10-02", 0, 0)).unwrap();

        let sizes: Vec<usize> = batches.iter().map(|b| b.frames.len()).collect();
        assert_eq!(sizes, vec![MAX_FRAMES_PER_BATCH, 5]);
        let names: Vec<String> = batches.iter().map(HourBatch::video_name).collect();
        assert_eq!(names, vec!["2026-10-01--09-00-00--hourly.mov", "2026-10-01--09-00-00--hourly-2.mov"]);
    }

    #[test]
    fn converting_publishes_the_video_and_keeps_the_frames() {
        let temp = TempDir::new().unwrap();
        let root = temp.path();
        let a = frame(root, "2026-10-01", 1, at("2026-10-01", 9, 0));
        let b = frame(root, "2026-10-01", 7, at("2026-10-01", 9, 1));
        let keep = frame(root, "2026-10-01", 8, at("2026-10-01", 10, 0));
        let batch = find_ready_batches(root, at("2026-10-02", 0, 0)).unwrap().remove(0);

        let mut seen = 0;
        let name = convert_batch(root, &batch, None, fake_encode(&mut seen)).unwrap();

        assert_eq!(name, "2026-10-01--09-00-00--hourly.mov");
        assert_eq!(seen, 2, "the gap between 1 and 7 should be closed up");
        assert_eq!(fs::read(root.join(&name)).unwrap(), b"video");
        assert_eq!(fs::read(&a).unwrap(), b"frame 1", "converting never deletes frames");
        assert_eq!(fs::read(&b).unwrap(), b"frame 7");
        assert!(keep.exists());
        assert!(
            find_ready_batches(root, at("2026-10-02", 0, 0)).unwrap().iter().all(|b| b.hour != 9),
            "a converted hour is not offered again"
        );
        assert!(
            fs::read_dir(root.join(".cache")).unwrap().next().is_none(),
            "the staging folder is cleaned up"
        );
    }

    /// The recorded (day, frame number, local time) of each frame of `video`,
    /// in video order.
    fn recorded(root: &Path, video: &str) -> Vec<(String, u32, String)> {
        let conn = rusqlite::Connection::open(ScreenshotDatabase::path_in(root)).unwrap();
        let mut statement = conn
            .prepare("SELECT day, frame_number, local_time FROM video_frames WHERE video = ?1 ORDER BY frame_index")
            .unwrap();
        let rows = statement
            .query_map([video], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        rows
    }

    #[test]
    fn converting_records_which_screenshot_each_video_frame_is() {
        let temp = TempDir::new().unwrap();
        let root = temp.path();
        frame(root, "2026-10-01", 1, at("2026-10-01", 9, 0));
        frame(root, "2026-10-01", 7, at("2026-10-01", 9, 40));
        // Frame 1 has a database row, written a moment after its file; frame
        // 7 has none, so its file time stands in.
        let captured = at("2026-10-01", 9, 0) + chrono::Duration::milliseconds(300);
        ScreenshotDatabase::new(ScreenshotDatabase::path_in(root))
            .unwrap()
            .insert_screenshot("2026-10-01", 1, captured.into(), captured)
            .unwrap();
        let batch = find_ready_batches(root, at("2026-10-02", 0, 0)).unwrap().remove(0);

        let mut seen = 0;
        let name = convert_batch(root, &batch, None, fake_encode(&mut seen)).unwrap();

        assert_eq!(
            recorded(root, &name),
            vec![
                ("2026-10-01".to_string(), 1, captured.to_rfc3339()),
                ("2026-10-01".to_string(), 7, at("2026-10-01", 9, 40).to_rfc3339()),
            ]
        );
    }

    #[test]
    fn a_database_it_cannot_write_does_not_waste_the_encode() {
        let temp = TempDir::new().unwrap();
        let root = temp.path();
        frame(root, "2026-10-01", 1, at("2026-10-01", 9, 0));
        fs::create_dir(ScreenshotDatabase::path_in(root)).unwrap();
        let batch = find_ready_batches(root, at("2026-10-02", 0, 0)).unwrap().remove(0);

        let mut seen = 0;
        let name = convert_batch(root, &batch, None, fake_encode(&mut seen)).unwrap();

        assert!(root.join(&name).exists());
        let hours = find_deletable_hours(root, at("2026-10-02", 0, 0), &always(true)).unwrap();
        assert!(
            record_frames(root, &hours[0], true).is_err(),
            "so run_once keeps the PNGs"
        );
    }

    #[test]
    fn a_failed_encode_records_nothing() {
        let temp = TempDir::new().unwrap();
        let root = temp.path();
        frame(root, "2026-10-01", 1, at("2026-10-01", 9, 0));
        let batch = find_ready_batches(root, at("2026-10-02", 0, 0)).unwrap().remove(0);

        let _ = convert_batch(root, &batch, None, |_, _| Err(ConvertError::Interrupted));

        assert!(!ScreenshotDatabase::path_in(root).exists() || recorded(root, &batch.video_name()).is_empty());
    }

    #[test]
    fn records_videos_converted_before_frames_were_recorded() {
        let temp = TempDir::new().unwrap();
        let root = temp.path();
        frame(root, "2026-10-01", 3, at("2026-10-01", 9, 0));
        frame(root, "2026-10-01", 4, at("2026-10-01", 9, 1));
        fs::write(root.join("2026-10-01--09-00-00--hourly.mov"), b"video").unwrap();
        let hours = find_deletable_hours(root, at("2026-10-02", 0, 0), &always(true)).unwrap();

        record_frames(root, &hours[0], true).unwrap();
        let numbers: Vec<u32> = recorded(root, "2026-10-01--09-00-00--hourly.mov")
            .into_iter()
            .map(|(_, number, _)| number)
            .collect();
        assert_eq!(numbers, vec![3, 4]);

        // An existing record is what the video was encoded from; it stays.
        let mut fewer = hours[0].clone();
        fewer[0].frames.truncate(1);
        record_frames(root, &fewer, true).unwrap();
        assert_eq!(recorded(root, "2026-10-01--09-00-00--hourly.mov").len(), 2);
    }

    #[test]
    fn failed_encode_keeps_the_frames() {
        let temp = TempDir::new().unwrap();
        let root = temp.path();
        let a = frame(root, "2026-10-01", 1, at("2026-10-01", 9, 0));
        let batch = find_ready_batches(root, at("2026-10-02", 0, 0)).unwrap().remove(0);

        let result = convert_batch(root, &batch, None, |_, _| Err(ConvertError::Interrupted));

        assert_eq!(result, Err(ConvertError::Interrupted));
        assert!(a.exists());
        assert!(!root.join("2026-10-01--09-00-00--hourly.mov").exists());
        assert!(fs::read_dir(root.join(".cache")).unwrap().next().is_none());
    }

    #[test]
    fn empty_output_is_not_published() {
        let temp = TempDir::new().unwrap();
        let root = temp.path();
        let a = frame(root, "2026-10-01", 1, at("2026-10-01", 9, 0));
        let batch = find_ready_batches(root, at("2026-10-02", 0, 0)).unwrap().remove(0);

        let result = convert_batch(root, &batch, None, |_, output| {
            fs::write(output, b"").unwrap();
            Ok(())
        });

        assert!(matches!(result, Err(ConvertError::Failed(_))));
        assert!(a.exists());
        assert!(!root.join("2026-10-01--09-00-00--hourly.mov").exists());
    }

    #[test]
    fn an_existing_video_is_never_overwritten() {
        let temp = TempDir::new().unwrap();
        let root = temp.path();
        frame(root, "2026-10-01", 1, at("2026-10-01", 9, 0));
        let batch = find_ready_batches(root, at("2026-10-02", 0, 0)).unwrap().remove(0);
        // Appears while the batch is encoding.
        fs::write(root.join("2026-10-01--09-00-00--hourly.mov"), b"earlier").unwrap();

        let mut seen = 0;
        let result = convert_batch(root, &batch, None, fake_encode(&mut seen));

        assert!(matches!(result, Err(ConvertError::Failed(_))));
        assert_eq!(fs::read(root.join("2026-10-01--09-00-00--hourly.mov")).unwrap(), b"earlier");
    }

    #[test]
    fn removes_empty_past_day_folders_only() {
        let temp = TempDir::new().unwrap();
        let root = temp.path();
        fs::create_dir_all(root.join("2026-10-01")).unwrap();
        fs::create_dir_all(root.join("2026-10-04")).unwrap();
        frame(root, "2026-10-02", 1, at("2026-10-02", 9, 0));
        fs::create_dir_all(root.join(".cache")).unwrap();

        let removed = remove_empty_day_folders(root, at("2026-10-04", 12, 0)).unwrap();

        assert_eq!(removed, 1);
        assert!(!root.join("2026-10-01").exists());
        assert!(root.join("2026-10-04").exists(), "today's folder stays");
        assert!(root.join("2026-10-02").exists(), "folders with frames stay");
        assert!(root.join(".cache").exists());
    }

    #[test]
    fn keeps_yesterdays_empty_folder_for_a_minute_after_midnight() {
        let temp = TempDir::new().unwrap();
        let root = temp.path();
        fs::create_dir_all(root.join("2026-10-01")).unwrap();
        let just_after = at("2026-10-02", 0, 0) + chrono::Duration::seconds(30);

        assert_eq!(remove_empty_day_folders(root, just_after).unwrap(), 0);
        assert_eq!(remove_empty_day_folders(root, at("2026-10-02", 0, 1)).unwrap(), 1);
    }

    #[test]
    fn a_frame_that_joined_after_conversion_keeps_its_hour() {
        let temp = TempDir::new().unwrap();
        let root = temp.path();
        frame(root, "2026-10-01", 1, at("2026-10-01", 23, 30));
        let now = at("2026-10-02", 0, 5);
        let batch = find_ready_batches(root, now).unwrap().remove(0);
        let mut seen = 0;
        convert_batch(root, &batch, None, fake_encode(&mut seen)).unwrap();
        let hours = find_deletable_hours(root, now, &always(true)).unwrap();
        assert!(matches_record(root, &hours[0]).unwrap());

        // Written very late, after its hour was converted.
        frame(root, "2026-10-01", 2, at("2026-10-02", 0, 3));

        let hours = find_deletable_hours(root, now, &always(true)).unwrap();
        assert_eq!(hours[0][0].frames.len(), 2);
        assert!(!matches_record(root, &hours[0]).unwrap());
    }

    #[test]
    fn clears_stale_staging_but_not_frame_caches() {
        let temp = TempDir::new().unwrap();
        let root = temp.path();
        let stale = root.join(".cache").join(".convert-2026-10-01--09-00-00");
        let frames = root.join(".cache").join("2026-09-30--10-00-00");
        fs::create_dir_all(&stale).unwrap();
        fs::create_dir_all(&frames).unwrap();

        clear_stale_staging(root).unwrap();

        assert!(!stale.exists());
        assert!(frames.exists());
    }

    #[test]
    fn batches_start_every_ten_minutes_while_behind() {
        let minutes = |m: u64| Duration::from_secs(m * 60);
        assert_eq!(rest_after(minutes(4), false), minutes(6));
        assert_eq!(rest_after(Duration::ZERO, false), minutes(10));
        assert_eq!(rest_after(minutes(10), false), Duration::ZERO);
        assert_eq!(rest_after(minutes(25), false), Duration::ZERO);
    }

    #[test]
    fn encodes_at_normal_priority_once_the_oldest_hour_is_a_day_and_a_half_old() {
        let batch = |start: DateTime<Local>| HourBatch {
            day: start.format("%Y-%m-%d").to_string(),
            hour: 9,
            start: start.naive_local(),
            part: 0,
            frames: Vec::new(),
        };
        let now = at("2026-11-16", 12, 0);
        // A night's backlog on a Mac left on AC: background priority.
        assert!(!is_far_behind(&batch(at("2026-11-15", 13, 0)), now));
        assert!(!is_far_behind(&batch(at("2026-11-15", 0, 0)), now));
        // Days behind, as on a laptop that sleeps outside working hours.
        assert!(is_far_behind(&batch(at("2026-11-14", 23, 0)), now));
        assert!(is_far_behind(&batch(at("2026-11-10", 9, 0)), now));
    }

    #[test]
    fn batches_follow_each_other_during_a_boost() {
        assert_eq!(rest_after(Duration::from_secs(60), true), Duration::ZERO);
    }

    #[test]
    fn converts_only_hours_ocr_has_read() {
        let temp = TempDir::new().unwrap();
        let root = temp.path();
        frame(root, "2026-10-01", 1, at("2026-10-01", 8, 0));
        frame(root, "2026-10-01", 2, at("2026-10-01", 9, 0));
        frame(root, "2026-10-01", 3, at("2026-10-01", 10, 0));
        let now = at("2026-10-02", 0, 0);

        assert_eq!(next_batch(root, now, &always(false)).unwrap(), None);

        let read_through = |last: u32| -> OcrCheck {
            Arc::new(move |batch: &HourBatch| batch.frames.iter().all(|f| f.number <= last))
        };
        assert_eq!(next_batch(root, now, &read_through(2)).unwrap().unwrap().hour, 8);

        fs::write(root.join("2026-10-01--08-00-00--hourly.mov"), b"video").unwrap();
        assert_eq!(next_batch(root, now, &read_through(2)).unwrap().unwrap().hour, 9);

        fs::write(root.join("2026-10-01--09-00-00--hourly.mov"), b"video").unwrap();
        assert_eq!(
            next_batch(root, now, &read_through(2)).unwrap(),
            None,
            "10:00 waits for OCR"
        );
    }

    #[test]
    fn reads_the_frame_count_from_progress_lines() {
        assert_eq!(progress_frame("frame=123"), Some(123));
        assert_eq!(progress_frame("frame=  7\n"), Some(7));
        assert_eq!(progress_frame("fps=2.5"), None);
        assert_eq!(progress_frame("progress=continue"), None);
    }

    #[test]
    fn wait_or_kill_stops_a_running_process() {
        let child = Command::new("sleep").arg("30").spawn().unwrap();
        let started = Instant::now();

        let slot = Mutex::new(None);
        let result = wait_or_kill(&slot, child, Duration::from_millis(50), || Control::Stop, |_| {});

        assert_eq!(result, Err(ConvertError::Interrupted));
        assert!(started.elapsed() < Duration::from_secs(10));
        assert!(slot.lock().unwrap().is_none());
    }

    #[test]
    fn quitting_kills_the_running_encode() {
        let child = Command::new("sleep").arg("30").spawn().unwrap();
        let pid = child.id();
        let slot = Mutex::new(None);
        let started = Instant::now();

        let result = std::thread::scope(|scope| {
            let waiter = scope.spawn(|| wait_or_kill(&slot, child, Duration::from_secs(60), || Control::Run, |_| {}));
            while slot.lock().unwrap().is_none() {
                std::thread::sleep(Duration::from_millis(10));
            }
            kill_encode_in(&slot);
            waiter.join().unwrap()
        });

        assert!(result.is_err(), "a killed encode is not published");
        assert!(started.elapsed() < Duration::from_secs(10));
        assert!(slot.lock().unwrap().is_none());
        let alive = Command::new("kill").args(["-0", &pid.to_string()]).status().unwrap().success();
        assert!(!alive, "the process is gone, not orphaned");
    }

    #[test]
    fn wait_or_kill_reports_failure() {
        let child = Command::new("false").stderr(Stdio::piped()).spawn().unwrap();
        let result = wait_or_kill(&Mutex::new(None), child, Duration::from_secs(60), || Control::Run, |_| {});
        assert!(matches!(result, Err(ConvertError::Failed(_))));
    }

    /// The process state `ps` reports for `pid`: `T` while it is stopped.
    fn process_state(pid: u32) -> String {
        let output = Command::new("ps").args(["-o", "stat=", "-p", &pid.to_string()]).output().unwrap();
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    }

    #[test]
    fn unplugging_pauses_the_encode_and_plugging_in_resumes_it() {
        let child = Command::new("sleep").arg("30").spawn().unwrap();
        let pid = child.id();
        let slot = Mutex::new(None);
        // Battery for two checks, then AC, then the converter stops.
        let mut checks = [Control::Pause, Control::Pause, Control::Run, Control::Stop].into_iter();
        let mut events = Vec::new();

        let result = wait_or_kill(
            &slot,
            child,
            Duration::from_millis(50),
            || checks.next().unwrap_or(Control::Stop),
            |paused| events.push((paused, process_state(pid))),
        );

        assert_eq!(result, Err(ConvertError::Interrupted));
        assert_eq!(events.len(), 2, "one pause and one resume: {:?}", events);
        assert!(events[0].0 && events[0].1.starts_with('T'), "frozen while paused: {:?}", events);
        assert!(!events[1].0 && !events[1].1.starts_with('T'), "running again: {:?}", events);
    }

    #[test]
    fn a_paused_encode_still_dies_when_the_app_quits() {
        let child = Command::new("sleep").arg("30").spawn().unwrap();
        let slot = Mutex::new(None);
        let started = Instant::now();

        let result = std::thread::scope(|scope| {
            let waiter = scope.spawn(|| {
                wait_or_kill(&slot, child, Duration::from_millis(20), || Control::Pause, |_| {})
            });
            std::thread::sleep(Duration::from_millis(200));
            kill_encode_in(&slot);
            waiter.join().unwrap()
        });

        assert!(result.is_err());
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    /// Pausing and killing signal the process `ffmpeg_command` starts, which
    /// on macOS is `taskpolicy`. That only reaches ffmpeg because taskpolicy
    /// execs it in place rather than forking.
    #[cfg(target_os = "macos")]
    #[test]
    fn taskpolicy_runs_its_command_in_its_own_process() {
        let mut child = Command::new("taskpolicy").args(["-b", "sleep", "30"]).spawn().unwrap();
        // The exec can take a while on a busy machine, so look until it has
        // happened rather than once after a fixed wait.
        let started = Instant::now();
        let name = loop {
            let output = Command::new("ps").args(["-o", "comm=", "-p", &child.id().to_string()]).output().unwrap();
            let name = String::from_utf8_lossy(&output.stdout).trim().to_string();
            if name.ends_with("sleep") || started.elapsed() > Duration::from_secs(10) {
                break name;
            }
            std::thread::sleep(Duration::from_millis(100));
        };
        let _ = child.kill();
        let _ = child.wait();
        assert!(name.ends_with("sleep"), "process {} is {:?}", child.id(), name);
    }

    /// End to end with the real ffmpeg command, when ffmpeg (with libx265) is
    /// installed. Skipped otherwise, since the rest of the suite does not need
    /// it.
    #[test]
    fn encodes_a_real_batch_with_ffmpeg() {
        let ffmpeg = crate::paths::ffmpeg();
        let has_x265 = Command::new(&ffmpeg)
            .args(["-hide_banner", "-encoders"])
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).contains("libx265"))
            .unwrap_or(false);
        if !has_x265 || cfg!(target_os = "macos") && Command::new("taskpolicy").output().is_err() {
            eprintln!("skipping: ffmpeg with libx265 is not available");
            return;
        }

        let temp = TempDir::new().unwrap();
        let root = temp.path();
        let day_dir = root.join("2026-10-01");
        fs::create_dir_all(&day_dir).unwrap();
        let status = Command::new(&ffmpeg)
            .args(["-loglevel", "error", "-f", "lavfi", "-i", "testsrc=size=320x200:rate=15", "-frames:v", "6"])
            .arg(day_dir.join("%05d.png"))
            .status()
            .unwrap();
        assert!(status.success());
        // Leave a gap, as a deleted frame does.
        fs::remove_file(day_dir.join("00003.png")).unwrap();
        for n in [1, 2, 4, 5, 6] {
            let path = day_dir.join(format!("{:05}.png", n));
            File::options()
                .write(true)
                .open(&path)
                .unwrap()
                .set_times(FileTimes::new().set_modified(SystemTime::from(at("2026-10-01", 9, n))))
                .unwrap();
        }
        let batch = find_ready_batches(root, at("2026-10-02", 0, 0)).unwrap().remove(0);

        let running = AtomicBool::new(true);
        let progress = Arc::new(std::sync::Mutex::new(Vec::new()));
        let reported = Arc::clone(&progress);
        let previews = TempDir::new().unwrap();
        let store = PreviewStore::open(previews.path().to_path_buf(), u64::MAX).unwrap();
        let name = convert_batch(root, &batch, Some(&store), |dir, out| {
            encode_with_ffmpeg(dir, out, &running, &Boost::default(), false, move |frames| reported.lock().unwrap().push(frames), |_| {})
        })
        .unwrap();
        // The reader thread may still be draining the pipe for a moment.
        for _ in 0..50 {
            if progress.lock().unwrap().last() == Some(&5) {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(progress.lock().unwrap().last(), Some(&5), "progress reaches every frame");

        // Only ffmpeg is bundled, so inspect the result with it rather than
        // ffprobe: framecrc prints one line per packet without decoding, and
        // the stream line on stderr names the codec and size.
        let probe = Command::new(&ffmpeg)
            .args(["-hide_banner", "-i"])
            .arg(root.join(&name))
            .args(["-map", "0:v:0", "-c", "copy", "-f", "framecrc", "-"])
            .output()
            .unwrap();
        assert!(probe.status.success());
        let stream = String::from_utf8_lossy(&probe.stderr);
        assert!(
            stream.contains("Video: hevc") && stream.contains("1800x1124"),
            "an 1800x1124 HEVC stream: {}",
            stream
        );
        let frames = String::from_utf8_lossy(&probe.stdout)
            .lines()
            .filter(|line| !line.starts_with('#'))
            .count();
        assert_eq!(frames, 5, "all five frames, gap closed");
        assert_eq!(fs::read_dir(&day_dir).unwrap().count(), 5, "the PNGs are kept");

        // The same run wrote a preview of every 15th frame: here, the first.
        let key = frame_source::video_key(&root.join(&name)).unwrap();
        let pack = store.read(&frame_source::previews::pack_name(&key, PackKind::Full)).unwrap().unwrap();
        let pack = frame_source::previews::decode_pack(&pack).unwrap();
        assert_eq!(pack.iter().map(|(index, _)| *index).collect::<Vec<_>>(), vec![0]);
        let preview = temp.path().join("preview.jpg");
        fs::write(&preview, &pack[0].1).unwrap();
        let probe = Command::new(&ffmpeg).args(["-hide_banner", "-i"]).arg(&preview).output().unwrap();
        let stream = String::from_utf8_lossy(&probe.stderr);
        assert!(stream.contains("480x300"), "a 480-wide preview: {}", stream);
    }
}
