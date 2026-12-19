//! Background OCR over the screenshot library.
//!
//! The worker walks every day folder in frame-number order, runs text
//! recognition on each PNG whose screen has changed since the last frame it
//! read, stores the text in `screenshots.db` for full-text search, and moves
//! that day's progress mark forward (see `ScreenshotDatabase::record_ocr_frame`).
//! On battery it still reads new screenshots, at background priority and in
//! a batch every few minutes, so the converter (which only encodes on AC
//! power) finds them read once the Mac is plugged in; everything else waits
//! for AC power or a boost that allows battery (see `boost.rs`). Low-power
//! mode stops it altogether. The converter only converts and deletes PNGs
//! that the progress mark covers (`ocr_check`).
//!
//! Days that only exist as video (the old script's whole-day videos, whose
//! screenshots were deleted before OCR existed) are read from the videos
//! instead, a batch at a time whenever there are no new screenshots to read,
//! newest day first. There, frames are counted by their position in the day
//! (see `ScreenshotDatabase::record_video_ocr_frame`). That backlog is large,
//! so OCR first samples every `VIDEO_SAMPLE_STEP`-th frame of every such day
//! (`record_video_ocr_sample`), then reads them all. Nothing waits on those
//! days being read, unlike screenshots, whose PNGs stay until OCR has read
//! every frame of their hour, so screenshots are never sampled.
//!
//! During a boost, screenshots are read several at a time by a pool of
//! recognizers ahead of the frame being handled (see `ocr_readahead`).
//!
//! Recognition itself is Apple's Vision framework, so the worker only runs on
//! macOS; everything else here is platform-independent and tested with a fake
//! recognizer.

use crate::activity::{Activity, State};
use crate::boost::Boost;
use crate::converter::{is_day_folder_name, on_ac_power, OcrCheck, HourBatch};
use crate::database::{DayOcrProgress, LineBox, OcrProgress, ScreenshotDatabase};
use crate::ocr_readahead::ReadAhead;
use frame_source::{DayVideo, FrameSource, RawFrame};
use fast_image_resize::images::{Image, ImageRef};
use fast_image_resize::{FilterType, PixelType, ResizeAlg, ResizeOptions, Resizer};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

/// How long to wait before looking again when there is nothing to read.
const IDLE_SLEEP: Duration = Duration::from_secs(60);

/// A pass at least this long is logged on its own (`log_pass`).
const LONG_PASS: Duration = Duration::from_secs(60);

/// How long to wait before looking for new screenshots again while on
/// battery.
const BATTERY_SLEEP: Duration = Duration::from_secs(5 * 60);

/// How many frames to read between power-source checks. At 0.1–0.3 s for an
/// ordinary frame that is a check every few seconds of work; a big screen's
/// frame, read in tiles, takes about a second, so up to half a minute.
const FRAMES_PER_POWER_CHECK: usize = 30;

/// Most video frames handled per pass when there are no new screenshots, so
/// screenshots that arrive meanwhile wait at most a few minutes. Decoding
/// restarts at the progress mark with each batch.
const VIDEO_FRAMES_PER_PASS: usize = 1800;

/// Before reading every frame of the days that only exist as video, OCR
/// reads every this-many-th frame of all of them: 20 s of screen time apart,
/// since each video frame was one screenshot a second. Text usually stays on
/// screen longer than that, so a search finds most things early, and a
/// sample's text stands for the frames up to the next sample until the full
/// read gets there.
const VIDEO_SAMPLE_STEP: usize = 20;

/// How much decoded video the OCR worker's frame source may cache. It decodes
/// by streaming, which caches nothing, so this only bounds the folder.
const VIDEO_CACHE_CAP_BYTES: u64 = 64 * 1024 * 1024;

/// How many times one frame is given to the recognizer, a pass apart, before
/// it is passed over. A recognizer failure is usually the recognizer's, not
/// the frame's (Vision can lose the Neural Engine for the rest of the
/// process's life, which the helper process `ocr_helper` runs it in is
/// replaced for, and the system's may be busy or broken for a while), so the
/// pass stops there and the frame is tried again rather than marked done
/// unread.
const RECOGNIZER_ATTEMPTS: u32 = 3;

/// How long to wait before trying again after the recognizer failed.
const RETRY_SLEEP: Duration = Duration::from_secs(60);

/// A frame younger than this may still be being written, or may be about to
/// be deleted as all-black, so the worker leaves it for the next pass.
const MIN_FRAME_AGE: Duration = Duration::from_secs(10);

/// Frames are compared at a quarter of the ordinary 1800×1124 frame size (a
/// big screen's bigger frame is shrunk to the same thumbnail).
const THUMB_WIDTH: usize = 450;
const THUMB_HEIGHT: usize = 281;

/// A thumbnail pixel counts as changed when its grey level moves by more than
/// this (out of 255).
const PIXEL_CHANGE: u8 = 24;

/// A frame is read when more than this many thumbnail pixels changed since the
/// last frame that was read. 60 pixels at quarter size is roughly a short
/// word of new text; a blinking cursor or a ticking clock stays below it.
/// Because the comparison is against the last frame *read*, not the previous
/// frame, slow changes such as typing add up until they cross the threshold.
const CHANGED_PIXELS: usize = 60;

/// How many recognizers read screenshots at once during a boost (see
/// `ocr_readahead`): four read about three times as fast as one on Nino's
/// Mac.
const BOOSTED_RECOGNIZERS: usize = 4;

/// How many frames to have handed to the read-ahead pool per recognizer, so
/// none of them waits for the next.
const READ_AHEAD_PER_RECOGNIZER: usize = 2;

/// How far past the frame being handled to look for frames to read ahead.
/// Each frame looked at keeps its thumbnail (about 125 KB) until handled.
const READ_AHEAD_FRAMES: usize = 120;

/// While a pass goes on this long, where its time went is logged this often,
/// so a long backlog shows up before the pass ends.
const PROGRESS_LOG: Duration = Duration::from_secs(10 * 60);

/// One line of recognized text. The box is normalized to the image size, with
/// the origin at the bottom-left corner, as Vision reports it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OcrLine {
    pub text: String,
    pub confidence: f32,
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

pub trait TextRecognizer: Send {
    fn recognize(&self, image: &Path) -> Result<Vec<OcrLine>, String>;
}

/// The platform's text recognizer, if it has one: on macOS, Vision in a
/// helper process (see `ocr_helper`), so that Vision breaking for the rest of
/// a process's life costs a new helper rather than a relaunch of the app.
pub fn system_recognizer() -> Option<Box<dyn TextRecognizer>> {
    #[cfg(target_os = "macos")]
    {
        use crate::ocr_helper::{HelperRecognizer, HELPER_ARG};
        match std::env::current_exe() {
            Ok(exe) => Some(Box::new(HelperRecognizer::new(
                move || {
                    let mut command = std::process::Command::new(&exe);
                    command.arg(HELPER_ARG);
                    command
                },
                || BOOSTED.load(Ordering::Relaxed),
            ))),
            Err(error) => {
                crate::diagnostics::warn("ocr", format!("Reading text in the app's own process: {}", error))
                    .record();
                Some(Box::new(vision::VisionRecognizer))
            }
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        None
    }
}

/// Serve text recognition on stdin and stdout until stdin closes: the helper
/// process `system_recognizer` starts.
pub fn run_helper() {
    #[cfg(target_os = "macos")]
    {
        crate::ocr_helper::exit_with_parent();
        let stdin = std::io::stdin();
        if let Err(error) = crate::ocr_helper::serve(
            &vision::VisionRecognizer,
            stdin.lock(),
            std::io::stdout().lock(),
            set_thread_priority,
        ) {
            eprintln!("OCR helper: {}", error);
        }
    }
}

/// Whether OCR has handled every one of `frame_numbers` in `day`. This is the
/// check the video converter makes before deleting an hour's PNGs; an unknown
/// day, or a database error, reads as "not yet".
pub fn ocr_covers(
    db: &ScreenshotDatabase,
    day: &str,
    frame_numbers: impl IntoIterator<Item = u32>,
) -> bool {
    match db.ocr_done_through(day) {
        Ok(Some(last_frame)) => frame_numbers.into_iter().all(|frame| frame <= last_frame),
        _ => false,
    }
}

/// The video converter's `OcrCheck`: an hour is converted, and its PNGs may
/// go, once OCR has handled every one of them. It keeps its own connection to
/// the library's database; if that cannot be opened, nothing is converted or
/// deleted.
pub fn ocr_check(root: &Path) -> OcrCheck {
    let db = match ScreenshotDatabase::new(ScreenshotDatabase::path_in(root)) {
        Ok(db) => Mutex::new(db),
        Err(error) => {
            crate::diagnostics::error("ocr", format!("Cannot open database for the delete check: {}", error)).record();
            return Arc::new(|_| false);
        }
    };

    Arc::new(move |batch: &HourBatch| {
        let frame_numbers = batch.frames.iter().map(|frame| frame.number);
        db.lock()
            .map(|db| ocr_covers(&db, &batch.day, frame_numbers))
            .unwrap_or(false)
    })
}

/// The number in an `NNNNN.png` path.
fn frame_number(path: &Path) -> Option<u32> {
    path.file_name()?.to_str()?.strip_suffix(".png")?.parse().ok()
}

/// A greyscale thumbnail used to decide whether the screen changed.
#[derive(Debug, Clone, PartialEq)]
pub struct Thumbnail(Vec<u8>);

impl Thumbnail {
    pub fn of(image: &Path) -> Result<Thumbnail, String> {
        let rgb = image::open(image)
            .map_err(|e| format!("Failed to read {}: {}", image.display(), e))?
            .into_rgb8();
        Thumbnail::of_pixels(rgb.width(), rgb.height(), rgb.as_raw())
    }

    /// The thumbnail of a decoded video frame.
    pub fn of_rgb(frame: &RawFrame) -> Result<Thumbnail, String> {
        Thumbnail::of_pixels(frame.width, frame.height, frame.rgb)
    }

    /// Box-filter the RGB pixels down to the thumbnail size first, then take
    /// each small pixel's luma, with `into_luma8`'s weights so video frames
    /// and screenshots are judged alike. Luma is linear, so on an ordinary
    /// 1800×1124 frame this is within rounding of greying the whole frame
    /// and then shrinking it, as this used to, for about a tenth of the
    /// time: the SIMD resize reads each source pixel once, and 126,000
    /// pixels are greyed instead of two million (0.8 ms rather than 9 ms a
    /// frame on five of Nino's screenshots, on a cloud test machine).
    fn of_pixels(width: u32, height: u32, rgb: &[u8]) -> Result<Thumbnail, String> {
        let source = ImageRef::new(width, height, rgb, PixelType::U8x3)
            .map_err(|_| "frame is smaller than its size says")?;
        let mut small = Image::new(THUMB_WIDTH as u32, THUMB_HEIGHT as u32, PixelType::U8x3);
        let options = ResizeOptions::new().resize_alg(ResizeAlg::Convolution(FilterType::Box));
        Resizer::new()
            .resize(&source, &mut small, &options)
            .map_err(|e| format!("Failed to shrink frame: {}", e))?;
        Ok(Thumbnail(
            small
                .buffer()
                .chunks_exact(3)
                .map(|p| ((2126 * p[0] as u32 + 7152 * p[1] as u32 + 722 * p[2] as u32) / 10000) as u8)
                .collect(),
        ))
    }

    pub fn differs_from(&self, other: &Thumbnail) -> bool {
        let changed = self
            .0
            .iter()
            .zip(&other.0)
            .filter(|(a, b)| a.abs_diff(**b) > PIXEL_CHANGE)
            .count();
        changed > CHANGED_PIXELS
    }
}

/// What one pass over the library did.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct PassSummary {
    /// Frames run through text recognition.
    pub recognized: usize,
    /// Frames skipped because the screen had not changed.
    pub skipped: usize,
    /// Frames passed over unread: unreadable, or the recognizer failed on
    /// them `RECOGNIZER_ATTEMPTS` times.
    pub failed: usize,
    /// Whether the pass stopped because the recognizer failed or a result
    /// could not be stored, leaving that frame for a later pass.
    pub stalled: bool,
}

impl PassSummary {
    fn handled(&self) -> usize {
        self.recognized + self.skipped + self.failed
    }

    fn count(&mut self, outcome: Outcome) {
        match outcome {
            Outcome::Read => self.recognized += 1,
            Outcome::Unchanged => self.skipped += 1,
            Outcome::Failed => self.failed += 1,
        }
    }
}

/// Where the time went in the frames handled since `take_timings` was last
/// called, for diagnostics: to see what a faster OCR would have to speed up.
#[derive(Debug, Default, Clone)]
pub struct StepTimings {
    /// Making thumbnails to see whether the screen changed (decoding a PNG,
    /// or shrinking a decoded video frame).
    pub compare: Duration,
    /// Getting the image to the recognizer: writing a video frame out as a
    /// PNG (nothing for a screenshot).
    pub prepare: Duration,
    /// Waiting on the recognizer, in all and for the slowest frame.
    pub recognize: Duration,
    pub slowest_read: Duration,
    /// Frames the recognizer read.
    pub reads: u64,
    /// Storing text and progress.
    pub store: Duration,
    /// The size of the last frame read, in pixels.
    pub frame_size: Option<(u32, u32)>,
}

/// How far the worker has looked ahead in a day's frames for frames to read
/// ahead (`OcrWorker::read_ahead`).
struct Plan {
    day: String,
    /// The index of the next frame to look at.
    next: usize,
    /// The thumbnail of the last frame that will have been read by then.
    last: Option<Thumbnail>,
}

/// Makes the recognizers for the read-ahead pool.
pub type RecognizerMaker = Box<dyn Fn() -> Option<Box<dyn TextRecognizer>> + Send>;

/// What became of one frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Read,
    Unchanged,
    /// Passed over unread, and marked done all the same.
    Failed,
}

/// Why a frame was not read.
#[derive(Debug)]
enum FrameError {
    /// The frame itself can't be read (deleted meanwhile, or corrupt), so it
    /// is passed over at once rather than retried forever, which would hold
    /// back the rest of the day.
    Unreadable(String),
    /// The recognizer failed on it.
    Recognizer(String),
    /// Its result could not be stored, so the pass stops and the frame is
    /// tried again later: the frame and the recognizer are fine.
    Database(String),
}

/// The state a pass needs from one call to the next.
pub struct OcrWorker {
    root: PathBuf,
    db: ScreenshotDatabase,
    recognizer: Box<dyn TextRecognizer>,
    /// Thumbnail of the last frame read in each day.
    last_read: HashMap<String, Thumbnail>,
    /// Text of the last frame recorded in each day.
    last_text: HashMap<String, String>,
    activity: Arc<Activity>,
    videos: Option<VideoReader>,
    /// How many times the recognizer has failed on a frame, by day and
    /// number (or video position), until it reads or is passed over, and
    /// the start of the error that says it will be tried again
    /// (`retry_message`).
    attempts: HashMap<(String, u32), (u32, String)>,
    /// Whether a frame was passed over for recognizer failures and none has
    /// been read since. A failure on the next frame then says the recognizer
    /// itself is broken, even in a new helper process, so no more frames are
    /// passed over until one reads.
    recognizer_broken: bool,
    timings: StepTimings,
    /// How many recognizers to read screenshots with: more than one means
    /// reading ahead with a pool of them. Set from outside, during a boost.
    recognizers: Arc<AtomicUsize>,
    make_recognizer: Option<RecognizerMaker>,
    read_ahead: Option<ReadAhead>,
    plan: Option<Plan>,
    /// Thumbnails made while looking ahead, by frame, for when the frame is
    /// handled.
    thumbnails: HashMap<PathBuf, Thumbnail>,
}

/// What the worker needs to read days that only exist as video.
pub struct VideoReader {
    source: FrameSource,
    /// Where a frame is written as a PNG for the recognizer, which reads
    /// files.
    scratch: PathBuf,
    /// Videos ffmpeg failed on, passed over until the app restarts rather than
    /// retried every pass.
    failed: HashSet<PathBuf>,
    /// Sample every this-many-th frame of every day before reading them all
    /// (`VIDEO_SAMPLE_STEP`), or `None` to read them all straight away.
    sample_step: Option<usize>,
}

impl VideoReader {
    pub fn new(source: FrameSource, scratch: PathBuf) -> Self {
        VideoReader {
            source,
            scratch,
            failed: HashSet::new(),
            sample_step: Some(VIDEO_SAMPLE_STEP),
        }
    }

    #[cfg(test)]
    fn sampling_every(mut self, step: Option<usize>) -> Self {
        self.sample_step = step;
        self
    }
}



impl OcrWorker {
    pub fn new(root: PathBuf, db: ScreenshotDatabase, recognizer: Box<dyn TextRecognizer>) -> Self {
        OcrWorker {
            root,
            db,
            recognizer,
            last_read: Default::default(),
            last_text: Default::default(),
            activity: Arc::default(),
            videos: None,
            attempts: HashMap::new(),
            recognizer_broken: false,
            timings: StepTimings::default(),
            recognizers: Arc::new(AtomicUsize::new(1)),
            make_recognizer: None,
            read_ahead: None,
            plan: None,
            thumbnails: HashMap::new(),
        }
    }

    /// Read screenshots with as many recognizers from `make` as the count
    /// `recognizers` returns says (see `ocr_readahead`).
    pub fn reading_ahead_with(mut self, make: RecognizerMaker) -> Self {
        self.make_recognizer = Some(make);
        self
    }

    /// How many recognizers to read screenshots with, for whoever decides.
    pub fn recognizers(&self) -> Arc<AtomicUsize> {
        Arc::clone(&self.recognizers)
    }

    /// Where the time went since the last call (see `StepTimings`).
    pub fn take_timings(&mut self) -> StepTimings {
        std::mem::take(&mut self.timings)
    }

    /// Also read days that only exist as video (`run_video_pass`).
    pub fn with_videos(mut self, videos: VideoReader) -> Self {
        self.videos = Some(videos);
        self
    }

    /// Report progress to `activity`, for the Activity window.
    pub fn reporting_to(mut self, activity: Arc<Activity>) -> Self {
        self.activity = activity;
        self
    }

    /// Handle up to `max_frames` frames, oldest day first, and stop early when
    /// `keep_going` says so (it is asked every `FRAMES_PER_POWER_CHECK`
    /// frames). Frames are handled strictly in order within a day, so the
    /// progress mark never skips a frame: a frame that is too new stops that
    /// day's pass.
    pub fn run_pass(
        &mut self,
        now: SystemTime,
        max_frames: usize,
        keep_going: &mut dyn FnMut() -> bool,
    ) -> std::io::Result<PassSummary> {
        let result = self.screenshot_pass(now, max_frames, keep_going);
        // Text read ahead for frames the pass didn't reach.
        self.forget_read_ahead();
        result
    }

    fn screenshot_pass(
        &mut self,
        now: SystemTime,
        max_frames: usize,
        keep_going: &mut dyn FnMut() -> bool,
    ) -> std::io::Result<PassSummary> {
        let mut summary = PassSummary::default();
        let mut since_log = PassSummary::default();
        let mut logged = Instant::now();

        // Listed up front so the Activity window can say how much is left.
        let mut pending = Vec::new();
        for day in day_folders(&self.root)? {
            let done_through = self.db.ocr_done_through(&day).unwrap_or(None).unwrap_or(0);
            let frames = frames_after(&self.root.join(&day), done_through)?;
            pending.push((day, frames));
        }
        self.activity
            .ocr_pass_started(pending.iter().map(|(_, frames)| frames.len()).sum());

        for (day, frames) in pending {
            for (index, (frame_number, path)) in frames.iter().enumerate() {
                let frame_number = *frame_number;
                if summary.handled() >= max_frames {
                    return Ok(summary);
                }
                if summary.handled() > 0
                    && summary.handled() % FRAMES_PER_POWER_CHECK == 0
                    && !keep_going()
                {
                    return Ok(summary);
                }
                if !old_enough(path, now) {
                    break;
                }

                self.read_ahead(&day, &frames, index, now);
                let result = self.handle_frame(&day, frame_number, path);
                let Some(outcome) = self.settle(&day, frame_number, &format!("{} frame", day), result)
                else {
                    summary.stalled = true;
                    return Ok(summary);
                };
                if outcome == Outcome::Failed {
                    // Frames after it were read ahead as if it had been read.
                    self.forget_read_ahead();
                    self.db
                        .record_ocr_frame(&day, frame_number, None)
                        .map_err(std::io::Error::other)?;
                }
                summary.count(outcome);
                since_log.count(outcome);
                self.activity.ocr_frame_handled(&day, frame_number, outcome);

                if logged.elapsed() >= PROGRESS_LOG {
                    let timings = self.take_timings();
                    crate::diagnostics::info("ocr", "Reading screenshots")
                        .took(logged.elapsed())
                        .data(pass_data(&since_log, &timings, self.recognizers.load(Ordering::Relaxed)))
                        .record();
                    since_log = PassSummary::default();
                    logged = Instant::now();
                }
            }
        }

        Ok(summary)
    }

    /// Hand the frames after `frames[index]` of `day` that will be read to
    /// the read-ahead pool, keeping `READ_AHEAD_PER_RECOGNIZER` per
    /// recognizer in hand, when reading with more than one. Which frames
    /// will be read is worked out the way `read_if_changed` decides it, from
    /// the thumbnail of the last frame read.
    fn read_ahead(&mut self, day: &str, frames: &[(u32, PathBuf)], index: usize, now: SystemTime) {
        self.resize_read_ahead();
        let Some(pool) = self.read_ahead.as_mut() else {
            return;
        };
        // Start over from what is known when there is no plan for this point
        // yet: just before frames[index], the last frame read is last_read.
        let plan = match self.plan.take() {
            Some(plan) if plan.day == day && plan.next > index => plan,
            _ => Plan { day: day.to_string(), next: index, last: self.last_read.get(day).cloned() },
        };
        let mut plan = plan;
        while pool.in_flight() < pool.size() * READ_AHEAD_PER_RECOGNIZER
            && plan.next < frames.len()
            && plan.next < index + READ_AHEAD_FRAMES
        {
            let path = &frames[plan.next].1;
            if !old_enough(path, now) {
                break;
            }
            let started = Instant::now();
            let Ok(thumbnail) = Thumbnail::of(path) else {
                // Unreadable: handling it will say so, and the plan starts
                // over after it.
                break;
            };
            self.timings.compare += started.elapsed();
            if plan.last.as_ref().is_none_or(|last| thumbnail.differs_from(last)) {
                pool.submit(path.clone());
                plan.last = Some(thumbnail.clone());
            }
            self.thumbnails.insert(path.clone(), thumbnail);
            plan.next += 1;
        }
        self.plan = Some(plan);
    }

    /// Start, replace or stop the read-ahead pool to match `recognizers`.
    fn resize_read_ahead(&mut self) {
        let wanted = self.recognizers.load(Ordering::Relaxed);
        if wanted == self.read_ahead.as_ref().map_or(1, ReadAhead::size) {
            return;
        }
        self.forget_read_ahead();
        self.read_ahead = None;
        let Some(make) = self.make_recognizer.as_ref().filter(|_| wanted > 1) else {
            return;
        };
        let Some(recognizers) = (0..wanted).map(|_| make()).collect::<Option<Vec<_>>>() else {
            return;
        };
        match ReadAhead::new(recognizers) {
            Ok(pool) => self.read_ahead = Some(pool),
            Err(error) => {
                crate::diagnostics::warn("ocr", format!("Cannot read ahead: {}", error)).record();
                // Not again for this boost.
                self.make_recognizer = None;
            }
        }
    }

    /// Drop the text read ahead and the plan, after the frames handled
    /// stopped matching it.
    fn forget_read_ahead(&mut self) {
        if let Some(pool) = self.read_ahead.as_mut() {
            pool.clear();
        }
        self.plan = None;
        self.thumbnails.clear();
    }

    /// What to make of handling frame `number` of `day` (`what` names it in
    /// messages): its outcome, or `None` to stop the pass and try the frame
    /// again later. A failed frame's progress is for the caller to record.
    fn settle(
        &mut self,
        day: &str,
        number: u32,
        what: &str,
        result: Result<bool, FrameError>,
    ) -> Option<Outcome> {
        let key = (day.to_string(), number);
        let error = match result {
            Ok(read) => {
                if let Some((_, message)) = self.attempts.remove(&key) {
                    self.activity.ocr_retry_worked(&message, "read on a later try");
                }
                if read {
                    self.recognizer_broken = false;
                    // The recognizer works again, so a frame it failed on is
                    // no longer an error to show while it waits its turn: a
                    // frame from a video waits for every new screenshot to
                    // be read first. It keeps its count of attempts, so one
                    // the recognizer can never read is still passed over.
                    for (_, message) in self.attempts.values() {
                        self.activity.ocr_retry_worked(message, "the text recognizer is reading again");
                    }
                }
                return Some(if read { Outcome::Read } else { Outcome::Unchanged });
            }
            Err(FrameError::Unreadable(error)) => error,
            Err(FrameError::Database(error)) => {
                self.activity
                    .ocr_failed(format!("Could not store the text of {} {}, will try again: {}", what, number, error));
                return None;
            }
            Err(FrameError::Recognizer(error)) => {
                let (attempts, message) =
                    self.attempts.entry(key.clone()).or_insert_with(|| (0, retry_message(what, number)));
                *attempts += 1;
                if *attempts < RECOGNIZER_ATTEMPTS || self.recognizer_broken {
                    self.activity.ocr_failed(format!("{}: {}", message, error));
                    return None;
                }
                self.recognizer_broken = true;
                error
            }
        };
        self.attempts.remove(&key);
        self.activity
            .ocr_failed(format!("Skipped {} {}: {}", what, number, error));
        Some(Outcome::Failed)
    }

    /// Read one frame if the screen changed. Returns whether it was read.
    fn handle_frame(&mut self, day: &str, frame_number: u32, path: &Path) -> Result<bool, FrameError> {
        let thumbnail = match self.thumbnails.remove(path) {
            Some(thumbnail) => thumbnail,
            None => {
                let started = Instant::now();
                let thumbnail = Thumbnail::of(path).map_err(FrameError::Unreadable)?;
                self.timings.compare += started.elapsed();
                thumbnail
            }
        };
        self.read_if_changed(day, thumbnail, &|| Ok(path.to_path_buf()), &|db, result| {
            db.record_ocr_frame(day, frame_number, result)
        })
    }

    /// Run the image `image` gives through the recognizer if `thumbnail`
    /// differs from the last frame read in `day`, and store the result with
    /// `record`. Returns whether it was read.
    fn read_if_changed(
        &mut self,
        day: &str,
        thumbnail: Thumbnail,
        image: &dyn Fn() -> Result<PathBuf, String>,
        record: &dyn Fn(&ScreenshotDatabase, Option<(&str, &[LineBox])>) -> rusqlite::Result<()>,
    ) -> Result<bool, FrameError> {
        let changed = self
            .last_read
            .get(day)
            .is_none_or(|last| thumbnail.differs_from(last));

        if !changed {
            let started = Instant::now();
            record(&self.db, None).map_err(|e| FrameError::Database(e.to_string()))?;
            self.timings.store += started.elapsed();
            return Ok(false);
        }

        let started = Instant::now();
        let image = image().map_err(FrameError::Recognizer)?;
        self.timings.prepare += started.elapsed();
        let started = Instant::now();
        let read_ahead = self.read_ahead.as_mut().and_then(|pool| pool.take(&image));
        let lines = read_ahead
            .unwrap_or_else(|| self.recognizer.recognize(&image))
            .map_err(FrameError::Recognizer)?;
        let took = started.elapsed();
        self.timings.recognize += took;
        self.timings.slowest_read = self.timings.slowest_read.max(took);
        self.timings.reads += 1;
        if let Ok(size) = image::image_dimensions(&image) {
            self.timings.frame_size = Some(size);
        }
        // One line of text per box, so a line's own newlines go.
        let text = lines
            .iter()
            .map(|line| line.text.replace('\n', " "))
            .collect::<Vec<_>>()
            .join("\n");

        // Pixels change without the text changing (video, images, colours).
        // A row already stands for every frame up to the next one, so the
        // same text again needs no row of its own.
        let result = if self.last_text.get(day) == Some(&text) {
            None
        } else {
            Some(lines.iter().map(|l| [l.x, l.y, l.width, l.height]).collect::<Vec<_>>())
        };
        let started = Instant::now();
        record(&self.db, result.as_deref().map(|boxes| (text.as_str(), boxes)))
            .map_err(|e| FrameError::Database(e.to_string()))?;
        self.timings.store += started.elapsed();
        self.last_read.insert(day.to_string(), thumbnail);
        self.last_text.insert(day.to_string(), text);
        Ok(true)
    }

    /// Handle up to `max_frames` frames of days that only exist as video,
    /// newest day first, resuming each day at its progress mark and stopping
    /// early when `keep_going` says so, as `run_pass` does. Days OCR has
    /// started on from screenshots are left alone. Does nothing without
    /// `with_videos`.
    pub fn run_video_pass(
        &mut self,
        max_frames: usize,
        keep_going: &mut dyn FnMut() -> bool,
    ) -> Result<PassSummary, String> {
        let Some(mut videos) = self.videos.take() else {
            return Ok(PassSummary::default());
        };
        let result = self.video_pass(&mut videos, max_frames, keep_going);
        self.videos = Some(videos);
        result
    }

    fn video_pass(
        &mut self,
        videos: &mut VideoReader,
        max_frames: usize,
        keep_going: &mut dyn FnMut() -> bool,
    ) -> Result<PassSummary, String> {
        let mut summary = PassSummary::default();

        // Listed up front, newest first, so the Activity window can say how
        // many days are left. Probing a day's videos is cached after the
        // first pass, so this is cheap from then on.
        let mut pending = Vec::new();
        let mut days = videos.source.days().map_err(|e| e.to_string())?;
        days.reverse();
        let progress: HashMap<String, DayOcrProgress> = self
            .db
            .all_ocr_progress()
            .map_err(|e| e.to_string())?
            .into_iter()
            .map(|row| (row.day.clone(), row))
            .collect();
        for day in days {
            // None until OCR has started on the day.
            let (done, sampled, marked_complete) = match progress.get(&day) {
                None => (0, 0, None),
                Some(DayOcrProgress {
                    progress: OcrProgress::VideoPosition(last),
                    complete,
                    sampled_through,
                    ..
                }) => (*last as usize, *sampled_through as usize, Some(*complete)),
                Some(_) => continue,
            };
            let Some(day_videos) = videos.source.video_only_day(&day).map_err(|e| e.to_string())?
            else {
                continue;
            };
            // A video that failed to decode may lie behind the mark, once
            // later videos moved it on.
            let any_failed = day_videos.iter().any(|video| videos.failed.contains(&video.path));
            let mut unread: Vec<_> = day_videos
                .into_iter()
                .filter(|video| video.first_index + video.frame_count > done)
                .collect();
            // For the day picker. Kept in step every pass, so a video that
            // turns up later, or one that can be read again, clears it.
            let complete = unread.is_empty() && !any_failed;
            if marked_complete.is_some_and(|marked| marked != complete) {
                self.mark_complete(&day, complete);
            }
            unread.retain(|video| !videos.failed.contains(&video.path));
            if !unread.is_empty() {
                pending.push(PendingVideoDay { day, done, sampled, videos: unread, whole: !any_failed });
            }
        }
        let frames_left = pending
            .iter()
            .map(|pending| {
                let left = pending
                    .videos
                    .iter()
                    .map(|video| (video.first_index + video.frame_count - video.first_index.max(pending.done)) as u64)
                    .sum();
                (pending.day.clone(), left)
            })
            .collect();
        self.activity.ocr_video_pass_started(frames_left);

        // First every `VIDEO_SAMPLE_STEP`-th frame of every day, so that a
        // search finds something on each day long before all are read.
        let sampled_days = if videos.sample_step.is_some() { &pending[..] } else { &[] };
        for pending in sampled_days {
            let from = pending.done.max(pending.sampled);
            for video in &pending.videos {
                let end = video.first_index + video.frame_count;
                if end <= from {
                    continue;
                }
                let first = from.saturating_sub(video.first_index);
                match self.read_video(videos, &pending.day, video, first, true, &mut summary, max_frames, keep_going)? {
                    VideoRead::Stopped => return Ok(summary),
                    VideoRead::Finished => self
                        .db
                        .record_video_ocr_sample(&pending.day, end as u32, None)
                        .map_err(|e| e.to_string())?,
                    // The full read below won't get past it either.
                    VideoRead::Failed => break,
                }
            }
            // Kept only while sampling the day, rather than one thumbnail
            // for every day of the backlog.
            let key = sample_key(&pending.day);
            self.last_read.remove(&key);
            self.last_text.remove(&key);
        }

        // Then every frame, day by day.
        for pending in pending {
            let mut finished = pending.whole;
            for video in &pending.videos {
                if videos.failed.contains(&video.path) {
                    finished = false;
                    break;
                }
                let end = video.first_index + video.frame_count;
                let first = pending.done.saturating_sub(video.first_index);
                match self.read_video(videos, &pending.day, video, first, false, &mut summary, max_frames, keep_going)? {
                    VideoRead::Stopped => return Ok(summary),
                    // The container can claim more frames than decode, so a
                    // finished video counts as done up to its end; otherwise
                    // the mark would stop short and the tail be decoded again
                    // every pass.
                    VideoRead::Finished => self
                        .db
                        .record_video_ocr_frame(&pending.day, end as u32, None)
                        .map_err(|e| e.to_string())?,
                    // Later videos would move the mark past this one's
                    // unread frames.
                    VideoRead::Failed => {
                        finished = false;
                        break;
                    }
                }
            }
            if finished {
                self.mark_complete(&pending.day, true);
            }
        }

        Ok(summary)
    }

    /// Hand `video`'s frames from its frame `first` on to OCR, or with
    /// `sampling` only every `VIDEO_SAMPLE_STEP`-th of them, counting each in
    /// `summary`. A video ffmpeg fails on is added to `videos.failed`.
    #[allow(clippy::too_many_arguments)]
    fn read_video(
        &mut self,
        videos: &mut VideoReader,
        day: &str,
        video: &DayVideo,
        first: usize,
        sampling: bool,
        summary: &mut PassSummary,
        max_frames: usize,
        keep_going: &mut dyn FnMut() -> bool,
    ) -> Result<VideoRead, String> {
        let mut stopped = false;
        let mut stalled = false;
        let mut failure = None;
        let scratch = videos.scratch.as_path();
        let step = if sampling { videos.sample_step.unwrap_or(1) } else { 1 };
        let streamed = videos.source.stream_video_every(video, first, step, &mut |index, frame| {
            if summary.handled() >= max_frames
                || summary.handled() > 0
                    && summary.handled().is_multiple_of(FRAMES_PER_POWER_CHECK)
                    && !keep_going()
            {
                stopped = true;
                return false;
            }
            let position = (video.first_index + index + 1) as u32;
            let result = self.handle_video_frame(day, position, &frame, scratch, sampling);
            let what = format!("{} video frame", day);
            let Some(outcome) = self.settle(day, position, &what, result) else {
                stalled = true;
                return false;
            };
            if outcome == Outcome::Failed {
                let recorded = if sampling {
                    self.db.record_video_ocr_sample(day, position, None)
                } else {
                    self.db.record_video_ocr_frame(day, position, None)
                };
                if let Err(error) = recorded {
                    failure = Some(error.to_string());
                    return false;
                }
            }
            summary.count(outcome);
            if sampling {
                self.activity.ocr_frame_sampled(day, position, outcome);
            } else {
                self.activity.ocr_frame_handled(day, position, outcome);
            }
            true
        });
        if let Some(error) = failure {
            return Err(error);
        }
        if stalled {
            summary.stalled = true;
            return Ok(VideoRead::Stopped);
        }
        if stopped {
            return Ok(VideoRead::Stopped);
        }
        match streamed {
            Ok(()) => Ok(VideoRead::Finished),
            Err(error) => {
                self.activity
                    .ocr_failed(format!("Cannot decode {}: {}", video.path.display(), error));
                videos.failed.insert(video.path.clone());
                Ok(VideoRead::Failed)
            }
        }
    }

    /// Set `day`'s complete flag for the day picker. Only the picker reads
    /// it, so failing to write it doesn't stop OCR.
    fn mark_complete(&self, day: &str, complete: bool) {
        if let Err(error) = self.db.set_video_day_complete(day, complete) {
            eprintln!("OCR: could not mark {} as read to the end: {}", day, error);
        }
    }

    fn handle_video_frame(
        &mut self,
        day: &str,
        position: u32,
        frame: &RawFrame,
        scratch: &Path,
        sampling: bool,
    ) -> Result<bool, FrameError> {
        let started = Instant::now();
        let thumbnail = Thumbnail::of_rgb(frame).map_err(FrameError::Unreadable)?;
        self.timings.compare += started.elapsed();
        // Written only when it is going to be read.
        let image = || {
            let path = scratch.join("video-frame.png");
            write_png(&path, frame)?;
            Ok(path)
        };
        if sampling {
            // Compared with the last sample, not with the full read's last
            // frame, which may be anywhere in the day.
            return self.read_if_changed(&sample_key(day), thumbnail, &image, &|db, result| {
                db.record_video_ocr_sample(day, position, result)
            });
        }
        self.read_if_changed(day, thumbnail, &image, &|db, result| {
            db.record_video_ocr_frame(day, position, result)
        })
    }
}

/// What the sampling pass keeps a day's last sample under in
/// `last_read`/`last_text`, apart from the full read's last frame.
fn sample_key(day: &str) -> String {
    format!("{day} samples")
}

/// A day read from video with frames left to read, as a video pass lists it.
struct PendingVideoDay {
    day: String,
    /// The day's progress mark.
    done: usize,
    /// How far the sampling pass has got.
    sampled: usize,
    /// Its videos with frames past the mark, except ones that failed.
    videos: Vec<DayVideo>,
    /// No video of the day has failed to decode.
    whole: bool,
}

/// How reading one video ended.
enum VideoRead {
    /// It was read to the end.
    Finished,
    /// The pass has to stop: it was told to, reached its frame limit, or the
    /// recognizer failed.
    Stopped,
    /// ffmpeg failed on it.
    Failed,
}

/// Write a decoded frame as a PNG, favouring speed over size: it is read once
/// and overwritten by the next one.
fn write_png(path: &Path, frame: &RawFrame) -> Result<(), String> {
    use image::codecs::png::{CompressionType, FilterType, PngEncoder};
    use image::ImageEncoder;

    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    let file = std::fs::File::create(path).map_err(|e| e.to_string())?;
    let writer = std::io::BufWriter::new(file);
    PngEncoder::new_with_quality(writer, CompressionType::Fast, FilterType::Sub)
        .write_image(frame.rgb, frame.width, frame.height, image::ExtendedColorType::Rgb8)
        .map_err(|e| e.to_string())
}

/// The start of the error shown while frame `number` (`what` names it) waits
/// to be tried again, which is cleared once it reads.
fn retry_message(what: &str, number: u32) -> String {
    format!("Could not read {} {}, will try again", what, number)
}

/// Start reading `root` on a background thread that runs for the life of the
/// app. Returns `false` on platforms without a text recognizer. Days that
/// only exist as video are read too when there is a `work_dir` (outside the
/// library) for decoded frames.
pub fn start_background_ocr(
    root: PathBuf,
    work_dir: Option<PathBuf>,
    activity: Arc<Activity>,
    boost: Arc<Boost>,
) -> bool {
    let Some(recognizer) = system_recognizer() else {
        activity.ocr_unavailable();
        return false;
    };

    std::thread::Builder::new()
        .name("ocr".into())
        .spawn(move || {
            set_thread_priority(false);

            // A connection of its own, so OCR never waits on the capture
            // loop's lock.
            let db = match ScreenshotDatabase::new(ScreenshotDatabase::path_in(&root)) {
                Ok(db) => db,
                Err(error) => {
                    crate::diagnostics::error("ocr", format!("Cannot open database: {}", error)).record();
                    return;
                }
            };
            let videos = work_dir.and_then(|dir| {
                let source = FrameSource::new(
                    root.clone(),
                    dir.join("chunks"),
                    VIDEO_CACHE_CAP_BYTES,
                    frame_source::Tools::new(crate::paths::ffmpeg()),
                );
                match source {
                    Ok(source) => Some(VideoReader::new(source, dir)),
                    Err(error) => {
                        crate::diagnostics::error("ocr", format!("Cannot read videos: {}", error)).record();
                        None
                    }
                }
            });
            let mut worker = OcrWorker::new(root, db, recognizer)
                .reporting_to(activity)
                .reading_ahead_with(Box::new(system_recognizer));
            if let Some(videos) = videos {
                worker = worker.with_videos(videos);
            }
            run_forever(&mut worker, &boost);
        })
        .is_ok()
}

/// Whether the OCR thread last went to the boosted priority, for the helper
/// process to follow.
static BOOSTED: AtomicBool = AtomicBool::new(false);

/// Run this thread at background priority, as the converter runs ffmpeg: on
/// Apple silicon that keeps it on the efficiency cores and lets the system
/// throttle it, so a long backlog does not heat the machine. During a boost
/// (`boosted`) it runs at the user-initiated class instead, so it gets the
/// performance cores.
fn set_thread_priority(boosted: bool) {
    BOOSTED.store(boosted, Ordering::Relaxed);
    #[cfg(target_os = "macos")]
    // SAFETY: only changes the calling thread's own scheduling class.
    unsafe {
        let class = if boosted {
            libc::qos_class_t::QOS_CLASS_USER_INITIATED
        } else {
            libc::qos_class_t::QOS_CLASS_BACKGROUND
        };
        libc::pthread_set_qos_class_self_np(class, 0);
    }
    #[cfg(not(target_os = "macos"))]
    let _ = boosted;
}

/// How much OCR may do right now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Allowed {
    /// Everything: new screenshots, then days that only exist as video.
    All,
    /// On battery: new screenshots only, at background priority with one
    /// recognizer, so that the converter can start as soon as the Mac is
    /// plugged in instead of waiting for OCR to catch up first.
    ScreenshotsOnly,
    /// Nothing, in low-power mode.
    Nothing,
}

/// What `boost` and the power source allow. Only asks `on_ac_power` when
/// that decides it.
fn allowed(boost: &Boost, on_ac_power: impl FnOnce() -> bool) -> Allowed {
    if boost.may_work(on_ac_power) {
        Allowed::All
    } else if boost.is_low_power() {
        Allowed::Nothing
    } else {
        Allowed::ScreenshotsOnly
    }
}

fn run_forever(worker: &mut OcrWorker, boost: &Boost) {
    let activity = Arc::clone(&worker.activity);
    let recognizers = worker.recognizers();
    // A boost starting or stopping ends the sleep early.
    let sleep = |state: State, wait: Duration| {
        activity.ocr_sleeps(state, wait);
        boost.sleep(wait);
    };
    let mut boosted = false;
    let mut tally = crate::diagnostics::Tally::new("ocr");
    // Asked before each pass and every `FRAMES_PER_POWER_CHECK` frames, so a
    // boost's start and end, and the power source changing, reach a pass in
    // progress within seconds. A boost that waits for AC power doesn't boost
    // OCR on battery.
    let mut may_go = |need: Allowed| {
        let now = allowed(boost, on_ac_power);
        let boost_now = boost.is_on() && now == Allowed::All;
        if boost_now != boosted {
            boosted = boost_now;
            set_thread_priority(boosted);
            recognizers.store(if boosted { BOOSTED_RECOGNIZERS } else { 1 }, Ordering::Relaxed);
        }
        match need {
            Allowed::All => now == Allowed::All,
            _ => now != Allowed::Nothing,
        }
    };
    loop {
        if !may_go(Allowed::ScreenshotsOnly) {
            let left = boost.low_power_left().unwrap_or(BATTERY_SLEEP);
            sleep(State::LowPower, left);
            continue;
        }
        let on_battery = !may_go(Allowed::All);

        // New screenshots first: the converter is waiting on them.
        let started = Instant::now();
        let screenshots = worker.run_pass(SystemTime::now(), usize::MAX, &mut || may_go(Allowed::ScreenshotsOnly));
        let result = match screenshots {
            Ok(summary) if summary.handled() == 0 && !summary.stalled && !on_battery => worker
                .run_video_pass(VIDEO_FRAMES_PER_PASS, &mut || may_go(Allowed::All))
                .map(|summary| ("video frames", summary)),
            Ok(summary) => Ok(("screenshots", summary)),
            Err(error) => Err(error.to_string()),
        };
        let took = started.elapsed();
        // On battery, new screenshots are read in a batch every few minutes
        // rather than every minute, which wakes the CPU less often. A boost
        // waiting for AC power looks sooner, so plugging in starts it.
        let idle = match (on_battery, boost.is_on()) {
            (false, _) => IDLE_SLEEP,
            (true, false) => BATTERY_SLEEP,
            (true, true) => crate::boost::BOOSTED_POWER_POLL,
        };
        match result {
            Ok((kind, summary)) if summary.handled() > 0 || summary.stalled => {
                println!(
                    "OCR: read {} {}, skipped {} unchanged, {} failed",
                    summary.recognized, kind, summary.skipped, summary.failed
                );
                let timings = worker.take_timings();
                if summary.handled() > 0 {
                    log_pass(&mut tally, kind, &summary, &timings, took, worker.recognizers.load(Ordering::Relaxed));
                }
                if summary.stalled {
                    sleep(State::Retrying, RETRY_SLEEP);
                }
            }
            Ok(_) => {
                tally.report_if_due();
                sleep(State::Idle, idle)
            }
            Err(error) => {
                activity.ocr_failed(format!("Pass failed: {}", error));
                sleep(State::Idle, idle);
            }
        }
    }
}

/// Passes that keep up with new screenshots go into the hourly summary; a
/// pass long enough to be a backlog, and every pass over video, is logged on
/// its own.
fn log_pass(
    tally: &mut crate::diagnostics::Tally,
    kind: &str,
    summary: &PassSummary,
    timings: &StepTimings,
    took: Duration,
    recognizers: usize,
) {
    let video = kind == "video frames";
    if video || took >= LONG_PASS {
        // A long pass has logged its timings as it went ("Reading
        // screenshots"); these are the rest.
        crate::diagnostics::info("ocr", format!("Read {}", kind))
            .took(took)
            .data(pass_data(summary, timings, recognizers))
            .record();
    } else {
        let ms = |duration: Duration| duration.as_millis() as u64;
        tally.count("recognized", summary.recognized as u64);
        tally.count("skipped", summary.skipped as u64);
        tally.count("failed", summary.failed as u64);
        tally.count("compareMs", ms(timings.compare));
        tally.count("prepareMs", ms(timings.prepare));
        tally.count("storeMs", ms(timings.store));
        tally.time_many("read", timings.reads, timings.recognize, timings.slowest_read);
        tally.time("pass", took);
    }
    tally.report_if_due();
}

/// What a pass (or part of one) did and where its time went, for
/// diagnostics. `recognizers` above one means it read ahead with that many.
fn pass_data(summary: &PassSummary, timings: &StepTimings, recognizers: usize) -> serde_json::Value {
    let ms = |duration: Duration| duration.as_millis() as u64;
    let average_read = timings.recognize.checked_div(timings.reads as u32).unwrap_or_default();
    serde_json::json!({
        "recognized": summary.recognized,
        "skipped": summary.skipped,
        "failed": summary.failed,
        "boosted": recognizers > 1,
        "recognizers": recognizers,
        "compareMs": ms(timings.compare),
        "prepareMs": ms(timings.prepare),
        "recognizeMs": ms(timings.recognize),
        "averageReadMs": ms(average_read),
        "slowestReadMs": ms(timings.slowest_read),
        "storeMs": ms(timings.store),
        "frameSize": timings.frame_size,
    })
}

/// Day folder names under `root`, oldest first.
fn day_folders(root: &Path) -> std::io::Result<Vec<String>> {
    let mut days: Vec<String> = std::fs::read_dir(root)?
        .filter_map(|entry| entry.ok())
        .filter(|entry| entry.file_type().map(|t| t.is_dir()).unwrap_or(false))
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|name| is_day_folder_name(name))
        .collect();
    days.sort();
    Ok(days)
}

/// The `NNNNN.png` frames in `day_dir` numbered above `done_through`, in order.
/// A folder that is gone has none: the converter removes empty day folders
/// (`converter::remove_empty_day_folders`), which can happen between
/// `day_folders` listing it and this reading it.
fn frames_after(day_dir: &Path, done_through: u32) -> std::io::Result<Vec<(u32, PathBuf)>> {
    let entries = match std::fs::read_dir(day_dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let mut frames: Vec<(u32, PathBuf)> = entries
        .filter_map(|entry| entry.ok())
        .filter_map(|entry| Some((frame_number(&entry.path())?, entry.path())))
        .filter(|(number, _)| *number > done_through)
        .collect();
    frames.sort();
    Ok(frames)
}

fn old_enough(path: &Path, now: SystemTime) -> bool {
    std::fs::metadata(path)
        .and_then(|metadata| metadata.modified())
        .map(|modified| now.duration_since(modified).unwrap_or_default() >= MIN_FRAME_AGE)
        .unwrap_or(false)
}

#[cfg(target_os = "macos")]
mod vision {
    use super::{OcrLine, TextRecognizer};
    use crate::ocr_tiles::{assemble, tiles};
    use objc2::rc::{autoreleasepool, Retained};
    use objc2::AnyThread;
    use objc2_core_foundation::{CGPoint, CGRect, CGSize};
    use objc2_foundation::{NSArray, NSDictionary, NSString, NSURL};
    use objc2_vision::{
        VNImageRequestHandler, VNRecognizeTextRequest, VNRequest, VNRequestTextRecognitionLevel,
    };
    use std::path::Path;

    /// Vision's text recognizer in accurate mode, reading a big frame in tiles
    /// (see `ocr_tiles`). Fast mode was tried on real
    /// captures and garbles too much text to be worth indexing.
    pub struct VisionRecognizer;

    impl TextRecognizer for VisionRecognizer {
        fn recognize(&self, image: &Path) -> Result<Vec<OcrLine>, String> {
            let path = image.to_str().ok_or("image path is not valid UTF-8")?;
            let (width, height) = image::image_dimensions(image)
                .map_err(|e| format!("Failed to read {}: {}", image.display(), e))?;
            let tiles = tiles(width, height);

            autoreleasepool(|_| {
                let url = NSURL::fileURLWithPath(&NSString::from_str(path));
                let options = NSDictionary::new();
                // SAFETY: an empty options dictionary is valid for any key and
                // value type.
                let handler = unsafe {
                    VNImageRequestHandler::initWithURL_options(
                        VNImageRequestHandler::alloc(),
                        &url,
                        &options,
                    )
                };

                // One request per tile, limited to it by its region of
                // interest, all performed on the one decoded image.
                let requests: Vec<_> = tiles
                    .iter()
                    .map(|tile| {
                        let request = VNRecognizeTextRequest::new();
                        request.setRecognitionLevel(VNRequestTextRecognitionLevel::Accurate);
                        // No language correction: on 40 of Nino's frames it
                        // found no word the uncorrected text missed, and
                        // reading took 102 ms a frame instead of 124.
                        request.setUsesLanguageCorrection(false);
                        let region = tile.region();
                        let region = CGRect::new(
                            CGPoint::new(region.x, region.y),
                            CGSize::new(region.width, region.height),
                        );
                        // SAFETY: the region lies within the unit square.
                        unsafe { request.setRegionOfInterest(region) };
                        request
                    })
                    .collect();
                let as_requests: Vec<Retained<VNRequest>> = requests
                    .iter()
                    .map(|request| Retained::into_super(Retained::into_super(request.clone())))
                    .collect();

                handler
                    .performRequests_error(&NSArray::from_retained_slice(&as_requests))
                    .map_err(|error| error.localizedDescription().to_string())?;

                let read = tiles
                    .iter()
                    .zip(&requests)
                    .map(|(tile, request)| {
                        let mut lines = Vec::new();
                        for observation in request.results().iter().flat_map(|results| results.iter()) {
                            let Some(best) = observation.topCandidates(1).firstObject() else {
                                continue;
                            };
                            // SAFETY: a plain property read on a finished
                            // observation. The box is relative to the tile.
                            let bounds = unsafe { observation.boundingBox() };
                            lines.push(OcrLine {
                                text: best.string().to_string(),
                                confidence: best.confidence(),
                                x: bounds.origin.x,
                                y: bounds.origin.y,
                                width: bounds.size.width,
                                height: bounds.size.height,
                            });
                        }
                        (*tile, lines)
                    })
                    .collect();
                Ok(assemble(read))
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::converter::Frame;
    use image::{GrayImage, Luma};
    use std::cell::RefCell;
    use std::fs::{File, FileTimes};
    use std::rc::Rc;
    use tempfile::TempDir;

    const DAY_1: &str = "2024-01-01";
    const DAY_2: &str = "2024-01-02";

    #[test]
    fn on_battery_ocr_reads_screenshots_only() {
        let boost = Boost::default();
        assert_eq!(allowed(&boost, || true), Allowed::All);
        assert_eq!(allowed(&boost, || false), Allowed::ScreenshotsOnly);

        boost.start(Duration::from_secs(60), false);
        assert_eq!(allowed(&boost, || false), Allowed::ScreenshotsOnly, "a boost that waits for AC power");
        boost.set_allow_battery(true);
        assert_eq!(allowed(&boost, || false), Allowed::All);

        boost.start_low_power(Duration::from_secs(60));
        assert_eq!(allowed(&boost, || true), Allowed::Nothing);
    }

    /// Returns one line naming the file it was given, and remembers the call.
    struct FakeRecognizer {
        seen: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    }

    impl TextRecognizer for FakeRecognizer {
        fn recognize(&self, image: &Path) -> Result<Vec<OcrLine>, String> {
            let name = image.file_name().unwrap().to_str().unwrap().to_string();
            self.seen.lock().unwrap().push(name.clone());
            Ok(vec![OcrLine {
                text: format!("text of {}", name),
                confidence: 1.0,
                x: 0.1,
                y: 0.2,
                width: 0.3,
                height: 0.04,
            }])
        }
    }

    /// Write a white image of the app's capture size with black rectangles,
    /// each `(x, y, width, height)` in full-size pixels.
    fn write_image(path: &Path, rects: &[(u32, u32, u32, u32)]) {
        let mut canvas = GrayImage::from_pixel(1800, 1124, Luma([255]));
        for &(x, y, width, height) in rects {
            for py in y..y + height {
                for px in x..x + width {
                    canvas.put_pixel(px, py, Luma([0]));
                }
            }
        }
        canvas.save(path).unwrap();
    }

    /// A white frame with a black square of side `block` at `(x, y)`, or no
    /// square for 0.
    fn write_frame(path: &Path, block: u32, x: u32, y: u32) {
        let rects: &[(u32, u32, u32, u32)] = if block > 0 { &[(x, y, block, block)] } else { &[] };
        write_image(path, rects);
    }

    fn set_age(path: &Path, age: Duration) {
        let time = SystemTime::now() - age;
        File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_times(FileTimes::new().set_modified(time).set_accessed(time))
            .unwrap();
    }

    /// Write frame `number` of `day`, a minute old unless `fresh`.
    fn frame(root: &Path, day: &str, number: u32, block: u32, fresh: bool) -> PathBuf {
        let dir = root.join(day);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(format!("{:05}.png", number));
        write_frame(&path, block, 100, 100);
        if !fresh {
            set_age(&path, Duration::from_secs(60));
        }
        path
    }

    struct Library {
        _temp_dir: TempDir,
        root: PathBuf,
        seen: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
        worker: OcrWorker,
    }

    impl Library {
        fn new() -> Library {
            let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
            Library::with(seen.clone(), Box::new(FakeRecognizer { seen }))
        }

        fn with(
            seen: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
            recognizer: Box<dyn TextRecognizer>,
        ) -> Library {
            let temp_dir = TempDir::new().unwrap();
            let root = temp_dir.path().to_path_buf();
            let db = ScreenshotDatabase::new(ScreenshotDatabase::path_in(&root)).unwrap();
            let worker = OcrWorker::new(root.clone(), db, recognizer);
            Library { _temp_dir: temp_dir, root, seen, worker }
        }

        /// Read ahead with `count` recognizers from `make`.
        fn reading_ahead(&mut self, count: usize, make: RecognizerMaker) {
            let db = ScreenshotDatabase::new(ScreenshotDatabase::path_in(&self.root)).unwrap();
            let placeholder = OcrWorker::new(self.root.clone(), db, Box::new(FakeRecognizer { seen: Default::default() }));
            let worker = std::mem::replace(&mut self.worker, placeholder);
            self.worker = worker.reading_ahead_with(make);
            self.worker.recognizers().store(count, Ordering::Relaxed);
        }

        fn pass(&mut self) -> PassSummary {
            self.worker
                .run_pass(SystemTime::now(), usize::MAX, &mut || true)
                .unwrap()
        }

        fn seen(&self) -> Vec<String> {
            self.seen.lock().unwrap().clone()
        }

        fn done_through(&self, day: &str) -> Option<u32> {
            self.worker.db.ocr_done_through(day).unwrap()
        }
    }

    #[test]
    fn reports_progress_to_the_activity_window() {
        let mut library = Library::new();
        let activity = Arc::new(Activity::default());
        let db = ScreenshotDatabase::new(ScreenshotDatabase::path_in(&library.root)).unwrap();
        library.worker = OcrWorker::new(library.root.clone(), db, Box::new(SameText))
            .reporting_to(Arc::clone(&activity));
        frame(&library.root, DAY_1, 1, 0, false);
        frame(&library.root, DAY_1, 2, 0, false);
        frame(&library.root, DAY_1, 3, 0, true);

        library.pass();

        let ocr = activity.snapshot(false, || true).ocr;
        assert_eq!((ocr.recognized, ocr.skipped), (1, 1));
        assert_eq!(ocr.current.map(|f| (f.day, f.number)), Some((DAY_1.to_string(), 2)));
        // The fresh frame waits for the next pass.
        assert_eq!(ocr.remaining, 1);
    }

    #[test]
    fn small_changes_do_not_count_but_bigger_ones_do() {
        let temp_dir = TempDir::new().unwrap();
        let path = |name: &str| temp_dir.path().join(name);

        write_frame(&path("blank.png"), 0, 0, 0);
        write_frame(&path("blank_again.png"), 0, 0, 0);
        // About the size of a text cursor: 2 px wide, 18 px tall.
        write_image(&path("cursor.png"), &[(500, 500, 2, 18)]);
        // A block of new text, roughly a word or two of 13 px type.
        write_frame(&path("word.png"), 40, 300, 300);

        let blank = Thumbnail::of(&path("blank.png")).unwrap();
        assert!(!Thumbnail::of(&path("blank_again.png")).unwrap().differs_from(&blank));
        assert!(!Thumbnail::of(&path("cursor.png")).unwrap().differs_from(&blank));
        assert!(Thumbnail::of(&path("word.png")).unwrap().differs_from(&blank));
    }

    /// Shrinking first and greying after gives the thumbnail that greying
    /// the whole frame and shrinking it gave, which the change thresholds
    /// were tuned on: on a noisy 1800×1124 frame, which shrinks by exactly
    /// 4, no pixel is more than 2 grey levels out.
    #[test]
    fn thumbnails_match_greying_the_whole_frame_first() {
        let (width, height) = (1800, 1124);
        let mut seed = 1u32;
        let rgb: Vec<u8> = (0..width * height * 3)
            .map(|_| {
                seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12_345);
                (seed >> 16) as u8
            })
            .collect();
        let image = image::RgbImage::from_raw(width, height, rgb.clone()).unwrap();
        let expected = image::imageops::thumbnail(
            &image::DynamicImage::ImageRgb8(image).into_luma8(),
            THUMB_WIDTH as u32,
            THUMB_HEIGHT as u32,
        )
        .into_raw();
        let Thumbnail(got) = Thumbnail::of_rgb(&RawFrame { width, height, rgb: &rgb }).unwrap();
        assert_eq!(got.len(), expected.len());
        let worst = got.iter().zip(&expected).map(|(a, b)| a.abs_diff(*b)).max().unwrap();
        assert!(worst <= 2, "a pixel is {} grey levels out", worst);
    }

    /// A big screen's frame shrinks by a fraction, where the filter weighs
    /// pixels on a block's edge differently from the old one, so check what
    /// matters there: a cursor still isn't a change and a word still is.
    #[test]
    fn big_screen_frames_tell_a_cursor_from_a_word() {
        let (width, height) = (2700u32, 1520u32);
        let frame = |rects: &[(u32, u32, u32, u32)]| {
            let mut rgb = vec![255u8; (width * height * 3) as usize];
            for &(x, y, w, h) in rects {
                for py in y..y + h {
                    for px in x..x + w {
                        let at = ((py * width + px) * 3) as usize;
                        rgb[at..at + 3].fill(0);
                    }
                }
            }
            Thumbnail::of_rgb(&RawFrame { width, height, rgb: &rgb }).unwrap()
        };
        let blank = frame(&[]);
        assert!(!frame(&[(700, 700, 3, 27)]).differs_from(&blank));
        assert!(frame(&[(400, 400, 60, 60)]).differs_from(&blank));
    }

    #[test]
    fn reads_changed_frames_and_skips_unchanged_ones() {
        let mut library = Library::new();
        frame(&library.root, DAY_1, 1, 0, false);
        frame(&library.root, DAY_1, 2, 0, false);
        frame(&library.root, DAY_1, 3, 200, false);
        frame(&library.root, DAY_1, 4, 200, false);

        let summary = library.pass();

        assert_eq!(summary, PassSummary { recognized: 2, skipped: 2, ..Default::default() });
        assert_eq!(library.seen(), vec!["00001.png", "00003.png"]);
        assert_eq!(library.done_through(DAY_1), Some(4));

        // Timed for diagnostics.
        let timings = library.worker.take_timings();
        assert_eq!(timings.reads, 2);
        assert_eq!(timings.frame_size, Some((1800, 1124)));
        assert_eq!(library.worker.take_timings().reads, 0);

        let hits = library.worker.db.search_ocr("00003", 10).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!((hits[0].day.as_str(), hits[0].frame_number), (DAY_1, 3));

        // Nothing new, nothing done.
        assert_eq!(library.pass(), PassSummary::default());
    }

    /// Reads the same text off every frame.
    struct SameText;

    impl TextRecognizer for SameText {
        fn recognize(&self, _image: &Path) -> Result<Vec<OcrLine>, String> {
            Ok(vec![OcrLine {
                text: "a video\nplaying".into(),
                confidence: 1.0,
                x: 0.0,
                y: 0.0,
                width: 1.0,
                height: 1.0,
            }])
        }
    }

    #[test]
    fn same_text_again_gets_no_row() {
        let mut library = Library::with(Default::default(), Box::new(SameText));
        frame(&library.root, DAY_1, 1, 0, false);
        frame(&library.root, DAY_1, 2, 200, false);
        frame(&library.root, DAY_1, 3, 0, false);
        frame(&library.root, DAY_2, 1, 0, false);

        let summary = library.pass();

        // The pixels changed each time, so every frame was read.
        assert_eq!(summary, PassSummary { recognized: 4, ..Default::default() });
        assert_eq!(library.done_through(DAY_1), Some(3));
        let db = &library.worker.db;
        // Vision's one line with a newline in it stays one line.
        assert_eq!(
            db.ocr_lines(DAY_1, 1).unwrap(),
            Some(("a video playing".to_string(), vec![[0.0, 0.0, 1.0, 1.0]]))
        );
        assert_eq!(db.ocr_lines(DAY_1, 2).unwrap(), None);
        assert_eq!(db.ocr_lines(DAY_1, 3).unwrap(), None);
        assert!(db.ocr_lines(DAY_2, 1).unwrap().is_some());
    }

    #[test]
    fn stops_at_a_frame_that_may_still_be_written() {
        let mut library = Library::new();
        frame(&library.root, DAY_1, 1, 0, false);
        frame(&library.root, DAY_1, 2, 200, true);
        frame(&library.root, DAY_1, 3, 0, false);

        library.pass();
        assert_eq!(library.done_through(DAY_1), Some(1));

        set_age(&library.root.join(DAY_1).join("00002.png"), Duration::from_secs(60));
        library.pass();
        assert_eq!(library.done_through(DAY_1), Some(3));
        assert_eq!(library.seen(), vec!["00001.png", "00002.png", "00003.png"]);
    }

    #[test]
    fn walks_days_in_order_and_ignores_other_files() {
        let mut library = Library::new();
        frame(&library.root, DAY_2, 1, 0, false);
        frame(&library.root, DAY_1, 1, 0, false);
        // Gaps in the numbering, as all-black frames leave.
        frame(&library.root, DAY_1, 5, 200, false);
        std::fs::write(library.root.join(DAY_1).join("notes.txt"), "x").unwrap();
        std::fs::create_dir_all(library.root.join(".cache").join("00001.png")).unwrap();
        std::fs::create_dir_all(library.root.join("not-a-day")).unwrap();

        library.pass();

        // Each day starts with no previous frame to compare against, so its
        // first frame is always read.
        assert_eq!(library.seen(), vec!["00001.png", "00005.png", "00001.png"]);
        assert_eq!(library.done_through(DAY_1), Some(5));
        assert_eq!(library.done_through(DAY_2), Some(1));
    }

    #[test]
    fn passes_over_an_unreadable_frame() {
        let mut library = Library::new();
        frame(&library.root, DAY_1, 1, 0, false);
        let broken = library.root.join(DAY_1).join("00002.png");
        std::fs::write(&broken, "not a png").unwrap();
        set_age(&broken, Duration::from_secs(60));
        frame(&library.root, DAY_1, 3, 200, false);

        let summary = library.pass();

        assert_eq!(summary, PassSummary { recognized: 2, failed: 1, ..Default::default() });
        assert_eq!(library.done_through(DAY_1), Some(3));
    }

    /// Fails while `broken` is set, as Vision does once it has lost the
    /// Neural Engine; otherwise reads like `FakeRecognizer`.
    struct Breakable {
        broken: std::sync::Arc<std::sync::atomic::AtomicBool>,
        inner: FakeRecognizer,
    }

    impl TextRecognizer for Breakable {
        fn recognize(&self, image: &Path) -> Result<Vec<OcrLine>, String> {
            if self.broken.load(std::sync::atomic::Ordering::SeqCst) {
                return Err("CRImageReaderError error 1".into());
            }
            self.inner.recognize(image)
        }
    }

    fn breakable() -> (Library, std::sync::Arc<std::sync::atomic::AtomicBool>) {
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let broken = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
        let recognizer = Breakable { broken: broken.clone(), inner: FakeRecognizer { seen: seen.clone() } };
        (Library::with(seen, Box::new(recognizer)), broken)
    }

    #[test]
    fn a_recognizer_failure_stops_the_pass_without_moving_the_mark() {
        let (mut library, broken) = breakable();
        frame(&library.root, DAY_1, 1, 0, false);
        frame(&library.root, DAY_1, 2, 200, false);

        let summary = library.pass();
        assert_eq!(summary, PassSummary { stalled: true, ..Default::default() });
        assert_eq!(library.done_through(DAY_1), None);
        let last_error = || library.worker.activity.snapshot(false, || true).ocr.last_error;
        assert!(last_error().is_some());

        broken.store(false, std::sync::atomic::Ordering::SeqCst);
        let summary = library.pass();
        assert_eq!(summary, PassSummary { recognized: 2, ..Default::default() });
        assert_eq!(library.seen(), vec!["00001.png", "00002.png"]);
        assert_eq!(library.done_through(DAY_1), Some(2));
        // Read on the retry, so the error saying it would be retried goes.
        let last_error = library.worker.activity.snapshot(false, || true).ocr.last_error;
        assert!(last_error.is_none());
    }

    #[test]
    fn a_frame_the_recognizer_keeps_failing_on_is_passed_over() {
        let (mut library, broken) = breakable();
        frame(&library.root, DAY_1, 1, 0, false);
        frame(&library.root, DAY_1, 2, 200, false);

        for _ in 1..RECOGNIZER_ATTEMPTS {
            assert!(library.pass().stalled);
        }
        // The last attempt gives up on frame 1, and frame 2's first one
        // stops the pass.
        let summary = library.pass();
        assert_eq!(summary, PassSummary { failed: 1, stalled: true, ..Default::default() });
        assert_eq!(library.done_through(DAY_1), Some(1));

        // A second frame failing says the recognizer is broken, not the
        // frame, so frame 2 is never passed over.
        for _ in 0..RECOGNIZER_ATTEMPTS * 2 {
            assert_eq!(library.pass(), PassSummary { stalled: true, ..Default::default() });
        }
        assert_eq!(library.done_through(DAY_1), Some(1));

        broken.store(false, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(library.pass().recognized, 1);
        assert_eq!(library.seen(), vec!["00002.png"]);
    }

    /// Frames 1–8 of `DAY_1`, some of them unchanged.
    fn eight_frames(library: &Library) {
        for (number, block) in [(1, 0), (2, 0), (3, 200), (4, 300), (5, 300), (6, 0), (7, 400), (8, 400)] {
            frame(&library.root, DAY_1, number, block, false);
        }
    }

    fn texts(library: &Library) -> Vec<(u32, String)> {
        let mut hits: Vec<_> = library
            .worker
            .db
            .search_ocr("text", 100)
            .unwrap()
            .into_iter()
            .map(|hit| (hit.frame_number, hit.snippet))
            .collect();
        hits.sort();
        hits
    }

    #[test]
    fn reading_ahead_with_several_recognizers_stores_the_same_text() {
        let mut one_at_a_time = Library::new();
        eight_frames(&one_at_a_time);
        let expected = one_at_a_time.pass();

        let mut library = Library::new();
        eight_frames(&library);
        let pool_seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = pool_seen.clone();
        library.reading_ahead(3, Box::new(move || Some(Box::new(FakeRecognizer { seen: seen.clone() }) as _)));

        assert_eq!(library.pass(), expected);
        assert_eq!(library.done_through(DAY_1), Some(8));
        assert_eq!(texts(&library), texts(&one_at_a_time));
        // Every frame read was read by the pool, each once.
        assert!(library.seen().is_empty());
        let mut pool_seen = pool_seen.lock().unwrap().clone();
        pool_seen.sort();
        assert_eq!(pool_seen, one_at_a_time.seen());
    }

    #[test]
    fn reading_ahead_recovers_from_a_failure() {
        let mut library = Library::new();
        eight_frames(&library);
        let broken = std::sync::Arc::new(AtomicBool::new(true));
        let (pool_broken, seen) = (broken.clone(), library.seen.clone());
        library.reading_ahead(
            2,
            Box::new(move || {
                Some(Box::new(Breakable { broken: pool_broken.clone(), inner: FakeRecognizer { seen: seen.clone() } }) as _)
            }),
        );

        // The first frame's text comes back as a failure, so the pass stops
        // with nothing recorded, as it does reading one at a time.
        assert_eq!(library.pass(), PassSummary { stalled: true, ..Default::default() });
        assert_eq!(library.done_through(DAY_1), None);

        broken.store(false, Ordering::SeqCst);
        let summary = library.pass();
        assert_eq!(summary, PassSummary { recognized: 5, skipped: 3, ..Default::default() });
        assert_eq!(library.done_through(DAY_1), Some(8));

        let mut one_at_a_time = Library::new();
        eight_frames(&one_at_a_time);
        one_at_a_time.pass();
        assert_eq!(texts(&library), texts(&one_at_a_time));
    }

    #[test]
    fn stops_reading_ahead_when_told_to() {
        let mut library = Library::new();
        eight_frames(&library);
        let seen = library.seen.clone();
        library.reading_ahead(2, Box::new(move || Some(Box::new(FakeRecognizer { seen: seen.clone() }) as _)));
        library.worker.recognizers().store(1, Ordering::Relaxed);

        library.pass();
        assert!(library.worker.read_ahead.is_none());
        assert_eq!(library.seen().len(), 5);
    }

    #[test]
    fn resumes_from_the_progress_mark() {
        let mut library = Library::new();
        frame(&library.root, DAY_1, 1, 0, false);
        frame(&library.root, DAY_1, 2, 200, false);
        library.worker.db.record_ocr_frame(DAY_1, 1, None).unwrap();

        library.pass();

        assert_eq!(library.seen(), vec!["00002.png"]);
    }

    #[test]
    fn stops_when_told_to() {
        let mut library = Library::new();
        for number in 1..=FRAMES_PER_POWER_CHECK as u32 + 5 {
            frame(&library.root, DAY_1, number, 0, false);
        }

        let asked = Rc::new(RefCell::new(0));
        let asked_clone = Rc::clone(&asked);
        let summary = library
            .worker
            .run_pass(SystemTime::now(), usize::MAX, &mut || {
                *asked_clone.borrow_mut() += 1;
                false
            })
            .unwrap();

        assert_eq!(*asked.borrow(), 1);
        assert_eq!(summary.handled(), FRAMES_PER_POWER_CHECK);
        assert_eq!(library.done_through(DAY_1), Some(FRAMES_PER_POWER_CHECK as u32));
    }

    #[test]
    fn a_day_folder_removed_after_listing_has_no_frames() {
        let temp_dir = TempDir::new().unwrap();
        // The converter removed it between `day_folders` and this.
        assert!(frames_after(&temp_dir.path().join(DAY_1), 0).unwrap().is_empty());
        // Any other failure still fails the pass.
        let file = temp_dir.path().join("not-a-folder");
        std::fs::write(&file, b"").unwrap();
        assert!(frames_after(&file, 0).is_err());
    }

    #[test]
    fn ocr_covers_only_frames_up_to_the_mark() {
        let temp_dir = TempDir::new().unwrap();
        let db = ScreenshotDatabase::new(ScreenshotDatabase::path_in(temp_dir.path())).unwrap();

        assert!(!ocr_covers(&db, DAY_1, [1, 2]));

        db.record_ocr_frame(DAY_1, 10, None).unwrap();
        assert!(ocr_covers(&db, DAY_1, [3, 7, 10]));
        assert!(!ocr_covers(&db, DAY_1, [9, 10, 11]));
        assert!(!ocr_covers(&db, DAY_2, [1]));
    }

    #[test]
    fn ocr_check_waits_for_ocr() {
        let temp_dir = TempDir::new().unwrap();
        let root = temp_dir.path();
        let check = ocr_check(root);
        let batch = |numbers: &[u32]| HourBatch {
            day: DAY_1.to_string(),
            hour: 9,
            start: chrono::Local::now().naive_local(),
            part: 0,
            frames: numbers
                .iter()
                .map(|&number| Frame {
                    number,
                    path: root.join(DAY_1).join(format!("{:05}.png", number)),
                    modified: chrono::Local::now(),
                })
                .collect(),
        };

        assert!(!check(&batch(&[1, 2])));

        // OCR's own connection records progress; the check sees it.
        let db = ScreenshotDatabase::new(ScreenshotDatabase::path_in(root)).unwrap();
        db.record_ocr_frame(DAY_1, 2, None).unwrap();

        assert!(check(&batch(&[1, 2])));
        assert!(!check(&batch(&[2, 3])));
    }

    /// Encode `blocks` (see `write_frame`) as a 15 fps video at `path`, or
    /// return false when there is no ffmpeg to do it.
    fn write_video(path: &Path, blocks: &[u32]) -> bool {
        let frames = TempDir::new().unwrap();
        for (i, &block) in blocks.iter().enumerate() {
            write_frame(&frames.path().join(format!("{:05}.png", i + 1)), block, 100, 100);
        }
        std::process::Command::new("ffmpeg")
            .args(["-v", "error", "-y", "-framerate", "15", "-i"])
            .arg(frames.path().join("%05d.png"))
            .args(["-c:v", "libx264", "-qp", "0", "-pix_fmt", "yuv420p"])
            .arg(path)
            .status()
            .map(|status| status.success())
            .unwrap_or(false)
    }

    impl Library {
        fn with_videos(mut self) -> Library {
            let source = FrameSource::new(
                self.root.clone(),
                self.root.join(".ocr").join("chunks"),
                VIDEO_CACHE_CAP_BYTES,
                frame_source::Tools::new("ffmpeg"),
            )
            .unwrap();
            let scratch = self.root.join(".ocr");
            // Most tests here are about reading every frame; the sampling
            // pass's own tests turn it on with `sampling_every`.
            let videos = VideoReader::new(source, scratch).sampling_every(None);
            self.worker = self.worker.with_videos(videos);
            self
        }

        fn sampling_every(mut self, step: usize) -> Library {
            let videos = self.worker.videos.take().unwrap().sampling_every(Some(step));
            self.worker.videos = Some(videos);
            self
        }

        fn video_pass(&mut self, max_frames: usize) -> PassSummary {
            self.worker.run_video_pass(max_frames, &mut || true).unwrap()
        }

        fn progress(&self, day: &str) -> Option<OcrProgress> {
            self.worker.db.ocr_progress(day).unwrap()
        }

        /// Whether `day` is marked as read to the end of its videos.
        fn complete(&self, day: &str) -> bool {
            self.worker
                .db
                .all_ocr_progress()
                .unwrap()
                .into_iter()
                .any(|row| row.day == day && row.complete)
        }
    }

    #[test]
    fn reads_days_that_only_exist_as_video() {
        let mut library = Library::new().with_videos();
        // Day 1 as two of the old script's videos, day 2 as one.
        if !write_video(&library.root.join("2024-01-01--18-00-00.mov"), &[0, 0, 200])
            || !write_video(&library.root.join("2024-01-01--23-00-00.mov"), &[200, 0])
            || !write_video(&library.root.join("2024-01-02--20-00-00.mov"), &[0, 300])
        {
            eprintln!("skipping: ffmpeg with libx264 is not available");
            return;
        }

        let summary = library.video_pass(usize::MAX);

        // Newest day first; within a day, only frames that changed.
        assert_eq!(summary, PassSummary { recognized: 5, skipped: 2, ..Default::default() });
        assert_eq!(library.seen().len(), 5);
        assert_eq!(library.progress(DAY_1), Some(OcrProgress::VideoPosition(5)));
        assert_eq!(library.progress(DAY_2), Some(OcrProgress::VideoPosition(2)));
        assert!(library.complete(DAY_1) && library.complete(DAY_2));
        let mut hits: Vec<_> = library
            .worker
            .db
            .search_ocr("video", 10)
            .unwrap()
            .into_iter()
            .map(|hit| (hit.day, hit.frame_number, hit.from_video))
            .collect();
        hits.sort();
        // The fake reads the same text off every video frame, so each day
        // keeps only its first row.
        assert_eq!(
            hits,
            vec![(DAY_1.to_string(), 1, true), (DAY_2.to_string(), 1, true)]
        );

        // Done is done.
        assert_eq!(library.video_pass(usize::MAX), PassSummary::default());
    }

    #[test]
    fn video_passes_stop_and_resume() {
        let mut library = Library::new().with_videos();
        if !write_video(&library.root.join("2024-01-01--18-00-00.mov"), &[0, 200, 0, 200, 0]) {
            eprintln!("skipping: ffmpeg with libx264 is not available");
            return;
        }

        assert_eq!(library.video_pass(2).handled(), 2);
        assert_eq!(library.progress(DAY_1), Some(OcrProgress::VideoPosition(2)));
        assert!(!library.complete(DAY_1));
        // Counted at the start of the pass, and down as frames are read.
        let left = library.worker.activity.ocr_video_frames_left().unwrap();
        assert_eq!(left.get(DAY_1), Some(&3));

        assert_eq!(library.video_pass(usize::MAX).handled(), 3);
        assert_eq!(library.progress(DAY_1), Some(OcrProgress::VideoPosition(5)));
        assert!(library.complete(DAY_1));
        // Every frame differs from the one before it, so all are read.
        assert_eq!(library.seen().len(), 5);
    }

    #[test]
    fn samples_every_video_day_before_reading_them_all() {
        let mut library = Library::new().with_videos().sampling_every(2);
        if !write_video(&library.root.join("2024-01-01--18-00-00.mov"), &[0, 200, 0, 200, 0, 200])
            || !write_video(&library.root.join("2024-01-02--20-00-00.mov"), &[0, 300, 300, 0])
        {
            eprintln!("skipping: ffmpeg with libx264 is not available");
            return;
        }
        let sampled = |library: &Library, day: &str| {
            let rows = library.worker.db.all_ocr_progress().unwrap();
            rows.into_iter().find(|row| row.day == day).map(|row| row.sampled_through)
        };

        // Newest day first: day 2's positions 1 and 3, then day 1's 1 and 3,
        // before the pass runs out of frames. Day 2's third frame looks like
        // its first, and is compared with that sample, not with the frame
        // before it.
        let summary = library.video_pass(4);
        assert_eq!(summary, PassSummary { recognized: 3, skipped: 1, ..Default::default() });
        assert_eq!(sampled(&library, DAY_2), Some(4));
        assert_eq!(sampled(&library, DAY_1), Some(3));
        // Samples don't count down what is left to read in full.
        let left = library.worker.activity.ocr_video_frames_left().unwrap();
        assert_eq!((left.get(DAY_1), left.get(DAY_2)), (Some(&6), Some(&4)));
        // Nothing is read through yet, but both days are searchable.
        assert_eq!(library.progress(DAY_1), Some(OcrProgress::VideoPosition(0)));
        assert_eq!(library.progress(DAY_2), Some(OcrProgress::VideoPosition(0)));
        let mut hits: Vec<_> = library
            .worker
            .db
            .search_ocr("video", 10)
            .unwrap()
            .into_iter()
            .map(|hit| (hit.day, hit.frame_number, hit.from_video))
            .collect();
        hits.sort();
        assert_eq!(hits, vec![(DAY_1.to_string(), 1, true), (DAY_2.to_string(), 1, true)]);
        // A sample's text stands for the frames after it up to how far
        // sampling has got.
        let matches = library.worker.db.search_ocr_in_day(DAY_1, "video").unwrap();
        assert_eq!(matches[0].done_through, Some(3));

        // Then the rest of day 1's samples (positions 4 and 6), and then
        // every frame, newest day first.
        let summary = library.video_pass(usize::MAX);
        assert_eq!(summary.handled(), 2 + 4 + 6);
        assert_eq!(sampled(&library, DAY_1), Some(6));
        assert_eq!(library.progress(DAY_1), Some(OcrProgress::VideoPosition(6)));
        assert_eq!(library.progress(DAY_2), Some(OcrProgress::VideoPosition(4)));
        assert!(library.complete(DAY_1) && library.complete(DAY_2));
        // Each day's last sample is forgotten once the day is sampled.
        assert!(library.worker.last_read.keys().all(|key| !key.ends_with("samples")));

        assert_eq!(library.video_pass(usize::MAX), PassSummary::default());
    }

    #[test]
    fn samples_only_what_is_left_of_a_day() {
        let mut library = Library::new().with_videos().sampling_every(2);
        if !write_video(&library.root.join("2024-01-01--18-00-00.mov"), &[0, 200, 0])
            || !write_video(&library.root.join("2024-01-01--23-00-00.mov"), &[200, 0, 200])
        {
            eprintln!("skipping: ffmpeg with libx264 is not available");
            return;
        }
        // Read through the first video before sampling existed.
        library.worker.db.record_video_ocr_frame(DAY_1, 3, None).unwrap();

        // Sampling starts at the mark: positions 4 and 6, then the full read
        // covers 4 to 6.
        let summary = library.video_pass(usize::MAX);
        assert_eq!(summary.handled(), 2 + 3);
        assert_eq!(library.progress(DAY_1), Some(OcrProgress::VideoPosition(6)));
    }

    #[test]
    fn a_recognizer_failure_stops_a_video_pass_too() {
        let (library, broken) = breakable();
        let mut library = library.with_videos();
        if !write_video(&library.root.join("2024-01-01--18-00-00.mov"), &[0, 200]) {
            eprintln!("skipping: ffmpeg with libx264 is not available");
            return;
        }

        assert_eq!(library.video_pass(usize::MAX), PassSummary { stalled: true, ..Default::default() });
        assert_eq!(library.progress(DAY_1), None);

        broken.store(false, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(library.video_pass(usize::MAX).recognized, 2);
        assert_eq!(library.progress(DAY_1), Some(OcrProgress::VideoPosition(2)));
    }

    #[test]
    fn a_video_frame_waiting_for_another_try_stops_showing_once_screenshots_read() {
        let (library, broken) = breakable();
        let mut library = library.with_videos();
        if !write_video(&library.root.join("2024-01-01--18-00-00.mov"), &[0, 200]) {
            eprintln!("skipping: ffmpeg with libx264 is not available");
            return;
        }
        let last_error = |library: &Library| library.worker.activity.snapshot(false, || true).ocr.last_error;

        assert!(library.video_pass(usize::MAX).stalled);
        assert!(last_error(&library).is_some());

        // New screenshots are read before the video frame's next try.
        broken.store(false, std::sync::atomic::Ordering::SeqCst);
        frame(&library.root, DAY_2, 1, 0, false);
        assert_eq!(library.pass().recognized, 1);
        assert!(last_error(&library).is_none());

        // The frame is still tried again, and still counts its attempts.
        broken.store(true, std::sync::atomic::Ordering::SeqCst);
        for _ in 1..RECOGNIZER_ATTEMPTS - 1 {
            assert!(library.video_pass(usize::MAX).stalled);
        }
        assert_eq!(library.video_pass(usize::MAX).failed, 1);
        assert_eq!(library.progress(DAY_1), Some(OcrProgress::VideoPosition(1)));
    }

    #[test]
    fn leaves_days_with_screenshots_to_the_screenshot_pass() {
        let mut library = Library::new().with_videos();
        // An hour converted to video, with OCR already done from its PNGs.
        if !write_video(&library.root.join("2024-01-01--09-00-00--hourly.mov"), &[0, 200]) {
            eprintln!("skipping: ffmpeg with libx264 is not available");
            return;
        }
        library.worker.db.record_ocr_frame(DAY_1, 2, None).unwrap();
        // And a day still in screenshots.
        frame(&library.root, DAY_2, 1, 0, false);

        assert_eq!(library.video_pass(usize::MAX), PassSummary::default());
        assert_eq!(library.progress(DAY_1), Some(OcrProgress::FrameNumber(2)));
        assert_eq!(library.progress(DAY_2), None);
    }

    #[test]
    fn an_empty_day_folder_stays_a_screenshot_day() {
        // Today's folder before its first frame (the screen is locked).
        let mut library = Library::new().with_videos();
        std::fs::create_dir(library.root.join(DAY_1)).unwrap();

        library.video_pass(usize::MAX);
        assert_eq!(library.progress(DAY_1), None);

        frame(&library.root, DAY_1, 1, 0, false);
        library.pass();
        assert_eq!(library.progress(DAY_1), Some(OcrProgress::FrameNumber(1)));
    }

    #[test]
    fn a_new_video_unmarks_a_finished_day() {
        let mut library = Library::new().with_videos();
        if !write_video(&library.root.join("2024-01-01--18-00-00.mov"), &[0, 200]) {
            eprintln!("skipping: ffmpeg with libx264 is not available");
            return;
        }
        library.video_pass(usize::MAX);
        assert!(library.complete(DAY_1));

        write_video(&library.root.join("2024-01-01--23-00-00.mov"), &[0]);
        // Finding it unmarks the day before anything is read.
        assert_eq!(library.video_pass(0).handled(), 0);
        assert!(!library.complete(DAY_1));
        assert_eq!(library.video_pass(usize::MAX).handled(), 1);
        assert!(library.complete(DAY_1));
        assert_eq!(library.progress(DAY_1), Some(OcrProgress::VideoPosition(3)));
    }

    #[test]
    fn a_day_with_a_failed_video_is_not_finished() {
        let mut library = Library::new().with_videos();
        let path = library.root.join("2024-01-01--18-00-00.mov");
        if !write_video(&path, &[0, 200]) {
            eprintln!("skipping: ffmpeg with libx264 is not available");
            return;
        }
        library.video_pass(usize::MAX);
        assert!(library.complete(DAY_1));

        // As if decoding it had failed this session.
        library.worker.videos.as_mut().unwrap().failed.insert(path);
        library.video_pass(usize::MAX);
        assert!(!library.complete(DAY_1));
    }

    /// Runs the real Vision recognizer on a capture named by `OCR_TEST_IMAGE`:
    /// `OCR_TEST_IMAGE=~/Timelapse/2024-01-01/00001.png cargo test vision -- --ignored --nocapture`
    #[cfg(target_os = "macos")]
    #[test]
    #[ignore]
    fn vision_reads_a_real_capture() {
        let image = std::env::var("OCR_TEST_IMAGE").expect("set OCR_TEST_IMAGE");
        let started = std::time::Instant::now();
        let lines = vision::VisionRecognizer.recognize(Path::new(&image)).unwrap();
        println!("{} lines in {:?}", lines.len(), started.elapsed());
        for line in lines.iter().take(20) {
            println!("{:.2} {}", line.confidence, line.text);
        }
        assert!(!lines.is_empty());
    }
    /// Runs a real video pass over a library named by `OCR_TEST_LIBRARY`,
    /// reading at most `OCR_TEST_FRAMES` frames (default 900) of its newest
    /// video-only day. The library is only read; the database and decoded
    /// frames go to a temporary folder.
    /// `OCR_TEST_LIBRARY=~/Timelapse cargo test vision_reads_real_videos -- --ignored --nocapture`
    #[cfg(target_os = "macos")]
    #[test]
    #[ignore]
    fn vision_reads_real_videos() {
        let library = std::env::var("OCR_TEST_LIBRARY").expect("set OCR_TEST_LIBRARY");
        let library = PathBuf::from(library);
        let frames = std::env::var("OCR_TEST_FRAMES").map_or(900, |n| n.parse().unwrap());
        let work = TempDir::new().unwrap();
        let db = ScreenshotDatabase::new(ScreenshotDatabase::path_in(work.path())).unwrap();
        let source = FrameSource::new(
            library.clone(),
            work.path().join("chunks"),
            VIDEO_CACHE_CAP_BYTES,
            frame_source::Tools::new("ffmpeg"),
        )
        .unwrap();
        let mut worker = OcrWorker::new(library, db, Box::new(vision::VisionRecognizer))
            .with_videos(VideoReader::new(source, work.path().to_path_buf()));

        let started = std::time::Instant::now();
        let summary = worker.run_video_pass(frames, &mut || true).unwrap();
        let elapsed = started.elapsed();
        println!(
            "{:?} in {:?}: {:.1} frames/s",
            summary,
            elapsed,
            summary.handled() as f64 / elapsed.as_secs_f64()
        );

        let (day, frame, text): (String, u32, String) =
            rusqlite::Connection::open(ScreenshotDatabase::path_in(work.path()))
                .unwrap()
                .query_row(
                    "SELECT day, frame_number, text FROM ocr_frames
                     ORDER BY length(text) DESC LIMIT 1",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )
                .unwrap();
        println!("Longest text, frame {} of {}:", frame, day);
        for line in text.lines().take(15) {
            println!("  {}", line);
        }
        assert!(summary.recognized > 0);
    }
}
