//! Answers "frame N of day D" for a timelapse library.
//!
//! Callers never learn where a frame comes from. A day is assembled hour by
//! hour: an hour that still has screenshots (`<root>/YYYY-MM-DD/NNNNN.png`) is
//! served from them, and an hour whose screenshots the converter has deleted
//! is served from its hourly video (`YYYY-MM-DD--HH-MM-SS--hourly[-N].mov`).
//! A day with neither falls back to the old script's whole-day videos
//! (`YYYY-MM-DD--HH-MM-SS.mov|mp4`), played back to back. Video frames are
//! decoded a chunk at a time into a size-capped LRU cache, so scrubbing
//! through a long day only decodes the stretches actually looked at. A frame
//! whose chunk isn't decoded yet is decoded on its own first, which is several
//! times quicker, and read-ahead then decodes its chunk for the frames after it.
//!
//! Screenshots win when both exist because they are the originals, and the
//! only source for the hour still being captured.
//!
//! With `with_previews`, videos also get small preview images (see
//! `previews`) that the viewer shows while the scrubber is dragged, so it
//! never waits on a decode until the drag stops.

mod cache;
mod gate;
mod library;
pub mod previews;
mod read_ahead;
mod video;

use std::collections::{HashMap, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration as StdDuration, SystemTime};

use chrono::{DateTime, Duration, NaiveDate, NaiveDateTime};
use serde::Serialize;

use cache::ChunkCache;
use gate::Gate;
use library::{Shot, VideoFile, VideoKind};
pub use previews::{PackKind, PreviewStore};
pub use library::{filed_at, parse_screenshot_name, parse_video_name};
use read_ahead::ReadAhead;
pub use video::{RawFrame, Tools};
use video::{Priority, VideoInfo};

/// Frames decoded per ffmpeg run: 10 seconds of a 15 fps timelapse. Large
/// enough that arrow-key scrubbing rarely waits on ffmpeg, small enough that a
/// jump to a new spot comes back quickly.
pub const CHUNK_FRAMES: usize = 150;

/// How close to a chunk it hasn't decoded the viewer has to be, in frames,
/// for read-ahead to start decoding that chunk. The largest keyboard step
/// (Alt+arrow) is 100 frames, so one step never lands on a chunk read-ahead
/// hasn't asked for.
pub const READ_AHEAD_FRAMES: usize = 100;

/// How many preloaded frames are kept: the viewer preloads at most one either
/// side of where it is, so this also covers the step before.
const PRELOADED_FRAMES: usize = 4;

/// How many videos are probed at once. A probe has ffmpeg read the whole
/// file, so this is a limit on disk reads, not on CPU: two keep an SSD busy
/// without filling its queue.
const PROBES_AT_ONCE: usize = 2;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{0}")]
    Io(#[from] std::io::Error),
    #[error("not a day: {0:?}")]
    NotADay(String),
    #[error("frame {index} is past the end of {day} ({count} frames)")]
    OutOfRange {
        day: String,
        index: usize,
        count: usize,
    },
    #[error("{0}")]
    Tool(String),
    #[error("database error: {0}")]
    Database(#[from] rusqlite::Error),
}

/// Where a day's frames come from. Only for display; callers don't need it to
/// fetch frames.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Source {
    Screenshots,
    Video,
    /// Some hours from screenshots, some from converted video.
    Mixed,
    Empty,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DaySummary {
    pub date: String,
    pub frame_count: usize,
    pub source: Source,
}

/// Day-wide frame indices `start..end`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct FrameRange {
    pub start: usize,
    pub end: usize,
}

/// What `FrameSource::pending` found, with the frame count it found it
/// against, so callers can scale the ranges even if the day has changed since
/// they last asked for its summary.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PendingFrames {
    pub frame_count: usize,
    pub ranges: Vec<FrameRange>,
    /// The stretches with no decoded frames, previews or not: a frame
    /// outside them comes back without running ffmpeg, so the viewer can
    /// ask for exact frames there even while the scrubber is dragged.
    pub undecoded: Vec<FrameRange>,
}

/// Where a stretch of a day's frames is stored, for work that reads the
/// files itself instead of asking for frames one at a time (the export).
/// `FrameSource::clips` gives them in day order.
#[derive(Debug, Clone, PartialEq)]
pub enum Clip {
    /// Screenshots, one frame each, in order; the first is frame `index` of
    /// the day.
    Screenshots { index: usize, paths: Vec<PathBuf> },
    /// Frames `first..first + count` of a video of `frames` frames.
    Video {
        path: PathBuf,
        first: usize,
        count: usize,
        frames: usize,
        fps: f64,
    },
}

/// A stretch of a day that one video holds, frame for frame, for a player
/// that reads the video file itself (the viewer's beta video player): frame
/// `start + n` of the day is frame `n` of `file`.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VideoSpan {
    pub start: usize,
    /// Exclusive.
    pub end: usize,
    /// The video's file name in the library root.
    pub file: String,
    pub fps: f64,
}

/// What `FrameSource::day_videos` found, with the frame count it found it
/// against, like `PendingFrames`.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DayVideos {
    pub frame_count: usize,
    pub spans: Vec<VideoSpan>,
}

/// One video's preview pack, placed in its day. Mirrors `PreviewPack` in
/// `src/previews.ts`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DayPreviewPack {
    /// File name, served at `frames://localhost/previews/<name>`.
    pub name: String,
    /// Day-wide index of the video's first frame; the pack's frame indices
    /// count from it.
    pub first_index: usize,
    pub frame_count: usize,
    /// Only the video's keyframes, until its full pack is built.
    pub coarse: bool,
}

/// The preview packs of a day's videos, with the frame count they were
/// placed against. Videos without one yet are left out.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DayPreviews {
    pub frame_count: usize,
    pub packs: Vec<DayPreviewPack>,
}

/// A preview pack to build; see `FrameSource::next_preview_job`.
#[derive(Debug, Clone)]
pub struct PreviewJob {
    /// The day the video belongs to, `YYYY-MM-DD`.
    pub date: String,
    pub video: PathBuf,
    pub kind: PackKind,
    key: String,
    info: Option<VideoInfo>,
}

pub struct Frame {
    pub bytes: Vec<u8>,
    pub mime: &'static str,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FrameTime {
    /// ISO 8601. Has an offset when it came from the database or a file
    /// timestamp; a naive local time when estimated from a video's name.
    pub local_time: String,
    /// False when estimated: an older hourly video's frame lined up with the
    /// database's rows for that hour, or failing that, the video's start
    /// time plus one second per frame.
    pub exact: bool,
}

/// A video that makes up part of a day served only from video.
#[derive(Debug, Clone)]
pub struct DayVideo {
    pub path: PathBuf,
    /// Day-wide index of the video's first frame.
    pub first_index: usize,
    pub frame_count: usize,
    info: VideoInfo,
}

#[derive(Clone, Copy)]
struct Probe {
    len: u64,
    modified: SystemTime,
    fingerprint: (u64, u64),
    /// None for files ffmpeg can't read.
    info: Option<VideoInfo>,
}

/// One run of a day's frames from a single source.
enum Segment {
    /// `shots[range]`, all from one clock hour.
    Screenshots {
        shots: Arc<Vec<Shot>>,
        range: std::ops::Range<usize>,
    },
    Video {
        file: VideoFile,
        info: VideoInfo,
    },
}

impl Segment {
    fn len(&self) -> usize {
        match self {
            Segment::Screenshots { range, .. } => range.len(),
            Segment::Video { info, .. } => info.frame_count,
        }
    }
}

type PlanStamps = ((Option<SystemTime>, Option<SystemTime>), Arc<Vec<Segment>>);

/// A frame decoded ahead of being asked for, named by its video's cache key
/// and its index there. The bytes are set once it is decoded (None if that
/// failed), so that a viewer who gets there first waits for that decode
/// rather than starting another.
struct Preloaded {
    key: String,
    index: usize,
    bytes: Arc<OnceLock<Option<Vec<u8>>>>,
}

type StepTimer = Box<dyn Fn(&'static str, StdDuration) + Send + Sync>;

pub struct FrameSource {
    root: PathBuf,
    tools: Tools,
    cache: Arc<ChunkCache>,
    /// None unless `read_ahead` switched it on.
    read_ahead: Option<ReadAhead>,
    /// Told how long each step of serving a frame took. See `time_steps`.
    step_timer: Option<StepTimer>,
    /// The last frame asked for, to tell which way the viewer is moving.
    last_frame: Mutex<Option<(String, usize)>>,
    /// The latest frames `preload` was asked for, oldest first.
    preloaded: Mutex<VecDeque<Preloaded>>,
    /// None unless `with_previews` switched them on.
    previews: Option<Arc<PreviewStore>>,
    /// Where the viewer is, for building previews around it first: the day
    /// and frame last asked for, and a count of changes of day.
    viewing: Mutex<Viewing>,
    viewing_changed: Condvar,
    /// Per-video facts keyed by path, valid while size and mtime match.
    probes: Mutex<HashMap<PathBuf, Probe>>,
    /// Probes take turns through this. See `gate`.
    probe_gate: Gate,
    /// One lock per video, held while it is probed, so that callers asking
    /// about the same video at once wait for one probe and don't each run
    /// their own.
    probing: Mutex<HashMap<PathBuf, Arc<Mutex<()>>>>,
    /// Each day's plan and the (day folder, root) mtimes it was made at.
    /// See `plan`.
    plans: Mutex<HashMap<NaiveDate, Arc<Mutex<Option<PlanStamps>>>>>,
    /// Screenshot listings keyed by day, valid while the folder's mtime
    /// matches. Today's folder changes every second; older ones never do.
    /// A changed folder is listed again, reusing what the old listing knew
    /// (see `library::list_screenshots`).
    screenshots: Mutex<HashMap<NaiveDate, (SystemTime, Arc<Vec<Shot>>)>>,
    /// Every frame number and capture time the database has for a day, in
    /// frame-number order. Only asked for days served from legacy videos,
    /// which never change.
    day_times: Mutex<HashMap<NaiveDate, Arc<Vec<(u32, String)>>>>,
    /// Per hourly video, the frame number and capture time the converter
    /// recorded for each of its frames. See `recorded_frames`.
    recorded_frames: Mutex<HashMap<PathBuf, Arc<Vec<(u32, String)>>>>,
    /// The capture times the database has around an hourly video's hour, in
    /// time order. Only asked for videos the converter recorded no
    /// frames for; the hour has ended, so its rows no longer change.
    hour_times: Mutex<HashMap<PathBuf, Arc<Vec<String>>>>,
    /// One read-only connection to the library database, opened on first
    /// use and shared by every caller, one at a time. Opening one per call
    /// runs the app out of file descriptors: while any other connection in
    /// the process has the database open (the capture loop's always does),
    /// SQLite can't close a connection's file without dropping that one's
    /// locks, so it keeps the descriptor for reuse instead. The process
    /// then holds as many as were ever open at once, and fast scrubbing,
    /// which asks for a frame time at every step, had hundreds open at once.
    db: Mutex<Option<rusqlite::Connection>>,
}

impl FrameSource {
    /// `cache_dir` should be outside the library: it is disposable, and the
    /// library may be synced. `tools` says which ffmpeg to run; the app passes
    /// its bundled one.
    pub fn new(
        root: PathBuf,
        cache_dir: PathBuf,
        cache_cap_bytes: u64,
        tools: Tools,
    ) -> std::io::Result<Self> {
        Ok(Self {
            root,
            tools,
            cache: Arc::new(ChunkCache::open(cache_dir, cache_cap_bytes)?),
            read_ahead: None,
            step_timer: None,
            last_frame: Mutex::new(None),
            preloaded: Mutex::new(VecDeque::new()),
            previews: None,
            viewing: Mutex::new(Viewing::default()),
            viewing_changed: Condvar::new(),
            probes: Mutex::new(HashMap::new()),
            probe_gate: Gate::new(PROBES_AT_ONCE),
            probing: Mutex::new(HashMap::new()),
            plans: Mutex::new(HashMap::new()),
            screenshots: Mutex::new(HashMap::new()),
            day_times: Mutex::new(HashMap::new()),
            recorded_frames: Mutex::new(HashMap::new()),
            hour_times: Mutex::new(HashMap::new()),
            db: Mutex::new(None),
        })
    }

    /// Decode video chunks in the background before the viewer reaches them:
    /// once a frame is asked for within `READ_AHEAD_FRAMES` of a chunk that
    /// isn't decoded, in the direction the viewer is moving (both ways for
    /// the first frame asked for), that chunk is decoded at low priority,
    /// nearest first, one at a time. `on_decoded` is called with the day
    /// after each one, from the read-ahead thread.
    pub fn read_ahead(mut self, on_decoded: impl Fn(&str) + Send + Sync + 'static) -> Self {
        self.read_ahead = Some(ReadAhead::start(
            Arc::clone(&self.cache),
            self.tools.clone(),
            Box::new(on_decoded),
        ));
        self
    }

    /// Call `timer` with how long each step of `frame` and `frame_time` took:
    /// `plan` (listing the day), `readPng`, `videoFrame` and `dbTime`, so the
    /// app can tell where a slow scrub spends its time.
    pub fn time_steps(mut self, timer: impl Fn(&'static str, StdDuration) + Send + Sync + 'static) -> Self {
        self.step_timer = Some(Box::new(timer));
        self
    }

    /// Run `step`, telling the step timer (if any) how long it took.
    fn timed<T>(&self, name: &'static str, step: impl FnOnce() -> T) -> T {
        let Some(timer) = &self.step_timer else {
            return step();
        };
        let started = std::time::Instant::now();
        let result = step();
        timer(name, started.elapsed());
        result
    }

    /// Keep preview packs of videos in `store` and serve them (`day_previews`,
    /// `preview_pack`). Building them is up to the caller: the converter
    /// writes them for new videos, and `next_preview_job` / `build_preview`
    /// say what is missing and build it.
    pub fn with_previews(mut self, store: Arc<PreviewStore>) -> Self {
        self.previews = Some(store);
        self
    }

    /// The preview packs of `date`'s videos. Empty without `with_previews`.
    pub fn day_previews(&self, date: &str) -> Result<DayPreviews, Error> {
        let segments = self.plan(parse_date(date)?)?;
        let mut packs = Vec::new();
        let mut offset = 0;
        for segment in segments.iter() {
            if let (Segment::Video { file, info }, Some(store)) = (segment, &self.previews) {
                if let Some((name, kind)) = store.best(&cache_key(file)?) {
                    packs.push(DayPreviewPack {
                        name,
                        first_index: offset,
                        frame_count: info.frame_count,
                        coarse: kind == PackKind::Keyframes,
                    });
                }
            }
            offset += segment.len();
        }
        Ok(DayPreviews {
            frame_count: offset,
            packs,
        })
    }

    /// The bytes of the preview pack called `name`, or `None` if there is
    /// no such pack.
    pub fn preview_pack(&self, name: &str) -> Result<Option<Vec<u8>>, Error> {
        match &self.previews {
            Some(store) => store.read(name),
            None => Ok(None),
        }
    }

    /// The most useful preview pack not built yet, other than those `skip`
    /// rules out (say, ones that failed). For the day the viewer is on, the
    /// keyframe packs of its videos come first, since they take a fraction
    /// of a second each, then their full packs, both nearest the viewer
    /// first. Then full packs for the rest of the library, newest first,
    /// but only while the store has room: building past its cap would only
    /// evict packs to make room for others.
    pub fn next_preview_job(&self, skip: &dyn Fn(&PreviewJob) -> bool) -> Option<PreviewJob> {
        let store = self.previews.as_ref()?;
        let (viewing, finished) = {
            let viewing = self.viewing.lock().unwrap();
            (viewing.at.clone(), viewing.finished.clone())
        };
        if let Some((date, index)) = viewing {
            // Planning today's day re-lists its folder, which changes every
            // second, so a day with nothing left isn't planned again until
            // the viewer moves to another one.
            if finished.as_deref() != Some(date.as_str()) {
                if let Some(job) = self.preview_job_near(store, &date, index, skip) {
                    return Some(job);
                }
                self.viewing.lock().unwrap().finished = Some(date);
            }
        }
        if store.nearly_full() {
            return None;
        }
        let videos = library::list_root_videos(&self.root).ok()?;
        videos.into_iter().find_map(|file| {
            let key = cache_key(&file).ok()?;
            let job = PreviewJob {
                date: file.start.format("%Y-%m-%d").to_string(),
                video: file.path,
                kind: PackKind::Full,
                key,
                info: None,
            };
            (!store.has(&job.key, PackKind::Full) && !skip(&job)).then_some(job)
        })
    }

    fn preview_job_near(
        &self,
        store: &PreviewStore,
        date: &str,
        index: usize,
        skip: &dyn Fn(&PreviewJob) -> bool,
    ) -> Option<PreviewJob> {
        let segments = self.plan(parse_date(date).ok()?).ok()?;
        let mut videos = Vec::new();
        let mut offset = 0;
        for segment in segments.iter() {
            if let Segment::Video { file, info } = segment {
                let end = offset + info.frame_count;
                let distance = if index < offset {
                    offset - index
                } else {
                    index.saturating_sub(end.saturating_sub(1))
                };
                if let Ok(key) = cache_key(file) {
                    videos.push((distance, file, *info, key));
                }
            }
            offset += segment.len();
        }
        videos.sort_by_key(|(distance, ..)| *distance);
        let job = |file: &VideoFile, info: VideoInfo, key: &str, kind| PreviewJob {
            date: date.to_owned(),
            video: file.path.clone(),
            kind,
            key: key.to_owned(),
            info: Some(info),
        };
        let coarse = videos
            .iter()
            .filter(|(_, _, _, key)| store.best(key).is_none())
            .map(|(_, file, info, key)| job(file, *info, key, PackKind::Keyframes));
        let full = videos
            .iter()
            .filter(|(_, _, _, key)| !store.has(key, PackKind::Full))
            .map(|(_, file, info, key)| job(file, *info, key, PackKind::Full));
        coarse.chain(full).find(|job| !skip(job))
    }

    /// Build `job`'s pack, running ffmpeg at background priority. Returns
    /// how many preview images it holds.
    pub fn build_preview(&self, job: &PreviewJob) -> Result<usize, Error> {
        let store = self
            .previews
            .as_ref()
            .ok_or_else(|| Error::Tool("previews are off".into()))?;
        // The converter may have written it since the job was picked.
        if store.has(&job.key, PackKind::Full) {
            return Ok(0);
        }
        store.build(&self.tools, &job.key, &job.video, job.kind, job.info)
    }

    /// Wait until the viewer moves to another day, or `timeout` passes.
    /// `seen` is what the previous call returned (0 the first time); the
    /// return value is the one to pass next time.
    pub fn wait_for_viewer(&self, seen: u64, timeout: StdDuration) -> u64 {
        let viewing = self.viewing.lock().unwrap();
        let (viewing, _) = self
            .viewing_changed
            .wait_timeout_while(viewing, timeout, |v| v.day_changes == seen)
            .unwrap();
        viewing.day_changes
    }

    fn note_viewer(&self, date: &str, index: usize) {
        let mut viewing = self.viewing.lock().unwrap();
        let new_day = viewing.at.as_ref().is_none_or(|(day, _)| day != date);
        viewing.at = Some((date.to_owned(), index));
        if new_day {
            viewing.day_changes += 1;
            self.viewing_changed.notify_all();
        }
    }

    /// Every day with screenshots or videos, oldest first, as `YYYY-MM-DD`.
    /// Cheap: it reads directory names only.
    pub fn days(&self) -> Result<Vec<String>, Error> {
        match library::list_days(&self.root) {
            Ok(days) => Ok(days
                .iter()
                .map(|d| d.format("%Y-%m-%d").to_string())
                .collect()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
            Err(e) => Err(e.into()),
        }
    }

    pub fn day(&self, date: &str) -> Result<DaySummary, Error> {
        let segments = self.plan(parse_date(date)?)?;
        let has = |video: bool| {
            segments
                .iter()
                .any(|s| matches!(s, Segment::Video { .. }) == video)
        };
        let source = match (has(false), has(true)) {
            (false, false) => Source::Empty,
            (true, false) => Source::Screenshots,
            (false, true) => Source::Video,
            (true, true) => Source::Mixed,
        };
        Ok(DaySummary {
            date: date.to_owned(),
            frame_count: segments.iter().map(Segment::len).sum(),
            source,
        })
    }

    pub fn frame(&self, date: &str, index: usize) -> Result<Frame, Error> {
        let day = parse_date(date)?;
        let segments = self.timed("plan", || self.plan(day))?;
        if self.previews.is_some() {
            self.note_viewer(date, index);
        }
        let frame = self.frame_in(day, date, &segments, index);
        // After this frame's own decode, so the two don't compete.
        if frame.is_ok() {
            self.queue_read_ahead(date, &segments, index);
        }
        frame
    }

    /// Get frame `index` of `date` ready, so that `frame` returns it at once.
    /// For a frame the viewer may jump to: it doesn't count as the viewer
    /// being there, so read-ahead and the preview builder stay where they are.
    pub fn preload(&self, date: &str, index: usize) -> Result<(), Error> {
        let segments = self.plan(parse_date(date)?)?;
        let (Segment::Video { file, info }, local) = locate(&segments, date, index)? else {
            return Ok(()); // a screenshot only has to be read
        };
        let key = cache_key(file)?;
        let chunk = local / CHUNK_FRAMES;
        if self.cache.contains(&key, chunk) || self.cache.filling(&key, chunk) {
            return Ok(());
        }
        let bytes = {
            let mut preloaded = self.preloaded.lock().unwrap();
            if preloaded.iter().any(|p| p.key == key && p.index == local) {
                return Ok(());
            }
            if preloaded.len() == PRELOADED_FRAMES {
                preloaded.pop_front();
            }
            let bytes = Arc::new(OnceLock::new());
            preloaded.push_back(Preloaded { key, index: local, bytes: Arc::clone(&bytes) });
            bytes
        };
        let mut result = Ok(());
        bytes.get_or_init(|| {
            video::extract_frame(&self.tools, &file.path, *info, local).unwrap_or_else(|e| {
                result = Err(e);
                None
            })
        });
        result
    }

    /// The frame `preload` decoded, waiting for it if it is still being
    /// decoded. None if it wasn't asked for, or failed.
    fn preloaded_frame(&self, key: &str, index: usize) -> Option<Vec<u8>> {
        let bytes = {
            let preloaded = self.preloaded.lock().unwrap();
            let found = preloaded.iter().find(|p| p.key == key && p.index == index)?;
            Arc::clone(&found.bytes)
        };
        bytes.wait().clone()
    }

    fn frame_in(
        &self,
        day: NaiveDate,
        date: &str,
        segments: &[Segment],
        index: usize,
    ) -> Result<Frame, Error> {
        let (segment, local) = locate(segments, date, index)?;
        match segment {
            Segment::Screenshots { shots, range } => Ok(Frame {
                bytes: self.timed("readPng", || {
                    fs::read(self.day_dir(day).join(&shots[range.start + local].name))
                })?,
                mime: "image/png",
            }),
            Segment::Video { file, info } => self.timed("videoFrame", || {
                let chunk = local / CHUNK_FRAMES;
                let name = format!("{:04}.jpg", local % CHUNK_FRAMES + 1);
                let key = cache_key(file)?;
                let chunk_dir = || {
                    self.cache.get_or_fill(&key, chunk, |out| {
                        video::extract_frames(
                            &self.tools,
                            &file.path,
                            *info,
                            chunk * CHUNK_FRAMES,
                            CHUNK_FRAMES,
                            out,
                            Priority::Now,
                        )
                        .map(|_| ())
                    })
                };
                // Not decoded and nobody decoding it: decode just this frame,
                // which comes back several times sooner than the whole chunk,
                // and leave the chunk to read-ahead (`queue_read_ahead`).
                if self.read_ahead.is_some()
                    && !self.cache.contains(&key, chunk)
                    && !self.cache.filling(&key, chunk)
                {
                    let bytes = match self.preloaded_frame(&key, local) {
                        Some(bytes) => Some(bytes),
                        None => video::extract_frame(&self.tools, &file.path, *info, local)?,
                    };
                    return match bytes {
                        Some(bytes) => Ok(Frame {
                            bytes,
                            mime: "image/jpeg",
                        }),
                        None => Err(Error::OutOfRange {
                            day: date.to_owned(),
                            index,
                            count: segments.iter().map(Segment::len).sum(),
                        }),
                    };
                }
                let dir = chunk_dir()?;
                let bytes = match fs::read(dir.join(&name)) {
                    Ok(bytes) => bytes,
                    Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
                    // The chunk is whole but shorter than the container's frame
                    // count claimed, so this frame doesn't exist.
                    Err(_) if dir.is_dir() => {
                        return Err(Error::OutOfRange {
                            day: date.to_owned(),
                            index,
                            count: segments.iter().map(Segment::len).sum(),
                        })
                    }
                    // Evicted between being handed out and being read: decode
                    // it again.
                    Err(_) => fs::read(chunk_dir()?.join(&name))?,
                };
                Ok(Frame {
                    bytes,
                    mime: "image/jpeg",
                })
            }),
        }
    }

    /// Hand the read-ahead thread the undecoded chunks near `index`, in place
    /// of whatever it still had queued: first the chunk holding `index` if
    /// `frame_in` served it as a single frame, then the ones nearby.
    fn queue_read_ahead(&self, date: &str, segments: &[Segment], index: usize) {
        let Some(read_ahead) = &self.read_ahead else {
            return;
        };
        let job = |file: &VideoFile, info: &VideoInfo, chunk: usize| {
            let key = cache_key(file).ok()?;
            (!self.cache.contains(&key, chunk) && !self.cache.filling(&key, chunk)).then(|| {
                read_ahead::Job {
                    date: date.to_owned(),
                    key,
                    chunk,
                    video: file.path.clone(),
                    info: *info,
                }
            })
        };
        let mut jobs = Vec::new();
        if let Ok((Segment::Video { file, info }, local)) = locate(segments, date, index) {
            jobs.extend(job(file, info, local / CHUNK_FRAMES));
        }
        let previous = self
            .last_frame
            .lock()
            .unwrap()
            .replace((date.to_owned(), index))
            .and_then(|(last_date, last)| (last_date == date).then_some(last));
        let (back, ahead) = match previous {
            Some(last) if index > last => (0, READ_AHEAD_FRAMES),
            Some(last) if index < last => (READ_AHEAD_FRAMES, 0),
            Some(_) if jobs.is_empty() => return, // the same frame again
            Some(_) => (0, 0),
            None => (READ_AHEAD_FRAMES, READ_AHEAD_FRAMES),
        };
        let lens: Vec<_> = segments
            .iter()
            .map(|s| (s.len(), matches!(s, Segment::Video { .. })))
            .collect();
        for (segment, chunk) in chunks_near(&lens, index, back, ahead) {
            if let Segment::Video { file, info } = &segments[segment] {
                jobs.extend(job(file, info, chunk));
            }
        }
        read_ahead.replace(jobs);
    }

    /// The stretches of `date` whose frames would have to be decoded from
    /// video before they can be shown, in order and merged where they touch.
    /// Screenshots are always ready.
    pub fn pending(&self, date: &str) -> Result<PendingFrames, Error> {
        let segments = self.plan(parse_date(date)?)?;
        let mut pending: Vec<FrameRange> = Vec::new();
        let mut undecoded: Vec<FrameRange> = Vec::new();
        let mut offset = 0;
        for segment in segments.iter() {
            if let Segment::Video { file, info } = segment {
                let key = cache_key(file)?;
                // A full preview pack shows the stretch while dragging; only
                // a keyframe one still leaves it pending.
                let previewed = self
                    .previews
                    .as_ref()
                    .is_some_and(|store| store.has(&key, PackKind::Full));
                for chunk in 0..info.frame_count.div_ceil(CHUNK_FRAMES) {
                    if self.cache.contains(&key, chunk) {
                        continue;
                    }
                    let start = offset + chunk * CHUNK_FRAMES;
                    let end = offset + ((chunk + 1) * CHUNK_FRAMES).min(info.frame_count);
                    push_range(&mut undecoded, start, end);
                    if !previewed {
                        push_range(&mut pending, start, end);
                    }
                }
            }
            offset += segment.len();
        }
        Ok(PendingFrames {
            frame_count: offset,
            ranges: pending,
            undecoded,
        })
    }

    /// The stretches of `date` served from video, in order, with the video
    /// that holds each. Screenshot hours are left out.
    pub fn day_videos(&self, date: &str) -> Result<DayVideos, Error> {
        let segments = self.plan(parse_date(date)?)?;
        let mut spans = Vec::new();
        let mut offset = 0;
        for segment in segments.iter() {
            if let Segment::Video { file, info } = segment {
                if let Some(name) = file.path.file_name().and_then(|n| n.to_str()) {
                    spans.push(VideoSpan {
                        start: offset,
                        end: offset + info.frame_count,
                        file: name.to_owned(),
                        fps: info.fps,
                    });
                }
            }
            offset += segment.len();
        }
        Ok(DayVideos {
            frame_count: offset,
            spans,
        })
    }

    /// Where the frames of `ranges` (day-wide indices, in order and not
    /// overlapping) are stored, in day order: a clip per run of screenshots
    /// from one hour or per stretch of one video. A range past the day's end
    /// is cut short.
    pub fn clips(&self, date: &str, ranges: &[FrameRange]) -> Result<Vec<Clip>, Error> {
        let segments = self.plan(parse_date(date)?)?;
        let mut clips = Vec::new();
        let mut offset = 0;
        for segment in segments.iter() {
            let len = segment.len();
            for range in ranges {
                let start = range.start.max(offset);
                let end = range.end.min(offset + len);
                if start >= end {
                    continue;
                }
                let (first, count) = (start - offset, end - start);
                match segment {
                    Segment::Screenshots { shots, range: shot_range } => {
                        let day_dir = self.day_dir(parse_date(date)?);
                        let at = shot_range.start + first;
                        clips.push(Clip::Screenshots {
                            index: start,
                            paths: shots[at..at + count].iter().map(|shot| day_dir.join(&shot.name)).collect(),
                        });
                    }
                    Segment::Video { file, info } => clips.push(Clip::Video {
                        path: file.path.clone(),
                        first,
                        count,
                        frames: info.frame_count,
                        fps: info.fps,
                    }),
                }
            }
            offset += len;
        }
        Ok(clips)
    }

    /// The first frame of `date` captured at or after `time` (local), or the
    /// day's frame count if none was; `None` when the day's frames have no
    /// known times. Found by bisecting `frame_time`, which assumes frames are
    /// in capture order, as they are within a day.
    pub fn index_at_time(&self, date: &str, time: NaiveDateTime) -> Result<Option<usize>, Error> {
        let count = self.day(date)?.frame_count;
        let (mut low, mut high) = (0, count);
        while low < high {
            let middle = low + (high - low) / 2;
            let Some(at) = self.frame_time(date, middle)? else {
                return Ok(None);
            };
            let Some(at) = at
                .local_time
                .get(..19)
                .and_then(|t| NaiveDateTime::parse_from_str(t, "%Y-%m-%dT%H:%M:%S").ok())
            else {
                return Ok(None);
            };
            if at < time {
                low = middle + 1;
            } else {
                high = middle;
            }
        }
        Ok(Some(low))
    }

    /// Where the library video named `name` is, if `name` is a bare file
    /// name the frame source reads as a video and the file exists. Nothing
    /// else in the library can be reached through it.
    pub fn video_path(&self, name: &str) -> Option<PathBuf> {
        if name.contains(['/', '\\']) || parse_video_name(name).is_none() {
            return None;
        }
        let path = self.root.join(name);
        path.is_file().then_some(path)
    }

    pub fn frame_time(&self, date: &str, index: usize) -> Result<Option<FrameTime>, Error> {
        let day = parse_date(date)?;
        let segments = self.timed("plan", || self.plan(day))?;
        let Ok((segment, local)) = locate(&segments, date, index) else {
            return Ok(None);
        };
        match segment {
            Segment::Screenshots { shots, range } => {
                let shot = &shots[range.start + local];
                if let Some(local_time) = self.timed("dbTime", || self.db_time(date, shot.number))? {
                    return Ok(Some(FrameTime {
                        local_time,
                        exact: true,
                    }));
                }
                // Not in the database (it only goes back to late 2025): the
                // file's mtime is when it was written, which is when it was
                // captured.
                Ok(Some(FrameTime {
                    local_time: shot.modified.format("%Y-%m-%dT%H:%M:%S").to_string(),
                    exact: true,
                }))
            }
            Segment::Video { file, .. } if file.kind == VideoKind::Legacy => {
                // The old script named its videos after the capture day and the
                // time *it ran*, so the name says nothing about when frames
                // were taken. It did encode every screenshot of the day in
                // frame-number order, so when the database has exactly as many
                // rows for the day as the videos have frames, row N is frame N.
                let times = self.day_times(day)?;
                let total: usize = segments.iter().map(Segment::len).sum();
                Ok((times.len() == total).then(|| FrameTime {
                    local_time: times[index].1.clone(),
                    exact: true,
                }))
            }
            Segment::Video { file, info } => {
                // The converter records which screenshot each frame of an
                // hourly video was made from, and when it was taken. A record
                // that doesn't match the video frame for frame is not used.
                let recorded = self.recorded_frames(file);
                if recorded.len() == info.frame_count {
                    return Ok(Some(FrameTime {
                        local_time: recorded[local].1.clone(),
                        exact: true,
                    }));
                }
                // Videos converted before it did: the video holds the hour's
                // screenshots in frame-number order, which within a day is
                // capture order, and the database rows come in time order. The video is named after its first frame's file
                // time, and a row is written just after its file, more than
                // a second after the row before; so the first frame's row is
                // the first one not before that second. Rows of screenshots
                // deleted before the conversion would shift the frames after
                // them, so this is still an estimate.
                let rows = self.hour_times(file);
                let start = file.start.format("%Y-%m-%dT%H:%M:%S").to_string();
                let first = rows.partition_point(|time| time.get(..19).is_some_and(|t| t < start.as_str()));
                if let Some(time) = rows.get(first + local) {
                    return Ok(Some(FrameTime {
                        local_time: time.clone(),
                        exact: false,
                    }));
                }
                // An hourly video is named after its first frame. One capture
                // per second is the norm, but black frames and pauses leave
                // gaps a video can't record.
                let estimate = file.start + Duration::seconds(local as i64);
                Ok(Some(FrameTime {
                    local_time: estimate.format("%Y-%m-%dT%H:%M:%S").to_string(),
                    exact: false,
                }))
            }
        }
    }

    /// The videos `date` is made of, in order, when every one of its frames
    /// comes from video; `None` when any hour of it is still screenshots.
    /// For days whose screenshots were deleted before anything read them
    /// (all of the old script's days), so their frames can be read from the
    /// videos instead.
    pub fn video_only_day(&self, date: &str) -> Result<Option<Vec<DayVideo>>, Error> {
        let mut videos = Vec::new();
        let mut first_index = 0;
        for segment in self.plan(parse_date(date)?)?.iter() {
            let Segment::Video { file, info } = segment else {
                return Ok(None);
            };
            let info = *info;
            videos.push(DayVideo {
                path: file.path.clone(),
                first_index,
                frame_count: info.frame_count,
                info,
            });
            first_index += info.frame_count;
        }
        Ok(Some(videos))
    }

    /// Decode `video`'s frames from its frame `first` on, without the chunk
    /// cache, for work that reads every frame once. `on_frame` gets each
    /// frame's index within the video and stops the decode by returning
    /// false. See `video::stream_frames`.
    pub fn stream_video(
        &self,
        video: &DayVideo,
        first: usize,
        on_frame: &mut dyn FnMut(usize, RawFrame) -> bool,
    ) -> Result<(), Error> {
        self.stream_video_every(video, first, 1, on_frame)
    }

    /// `stream_video` for only every `step`-th frame from `first` on.
    pub fn stream_video_every(
        &self,
        video: &DayVideo,
        first: usize,
        step: usize,
        on_frame: &mut dyn FnMut(usize, RawFrame) -> bool,
    ) -> Result<(), Error> {
        video::stream_frames(&self.tools, &video.path, video.info, first, step, on_frame)
    }

    /// Where frames recorded by number (as OCR records them) sit in the day:
    /// for each of `numbers`, the day-wide index of screenshot `NNNNN`, or
    /// `None` if the day no longer has that frame.
    ///
    /// A screenshot still on disk is found exactly, and so is one in an
    /// hourly video whose frames the converter recorded in `video_frames`.
    /// For a video converted before it did, the video holds the hour's
    /// screenshots in frame-number order, so the frame's rank among the
    /// database rows for that hour is its place in the video. That is an
    /// estimate: a row and its file can fall in different hours by a
    /// fraction of a second.
    ///
    /// A day served only from legacy videos holds every screenshot of the day
    /// in frame-number order, so there a frame's rank among the day's
    /// database rows is its index, but only when the counts agree, the same
    /// rule `frame_time` uses for those days.
    pub fn indices_of_frames(
        &self,
        date: &str,
        numbers: &[u32],
    ) -> Result<Vec<Option<usize>>, Error> {
        let day = parse_date(date)?;
        let segments = self.plan(day)?;
        let total: usize = segments.iter().map(Segment::len).sum();
        let legacy_only = segments.iter().all(
            |s| matches!(s, Segment::Video { file, .. } if file.kind == VideoKind::Legacy),
        );
        if legacy_only {
            let rows = self.day_times(day)?;
            if rows.len() != total {
                return Ok(vec![None; numbers.len()]);
            }
            let mut index_of = HashMap::new();
            for (index, (number, _)) in rows.iter().enumerate() {
                index_of.entry(*number).or_insert(index);
            }
            return Ok(numbers.iter().map(|n| index_of.get(n).copied()).collect());
        }

        let mut by_number = HashMap::new();
        // Clock hour -> (first index, length) of each part of its video.
        let mut video_hours: HashMap<NaiveDateTime, Vec<(usize, usize)>> = HashMap::new();
        let mut start = 0;
        for segment in segments.iter() {
            match segment {
                Segment::Screenshots { shots, range } => {
                    for (i, shot) in shots[range.clone()].iter().enumerate() {
                        by_number.insert(shot.number, start + i);
                    }
                }
                Segment::Video { file, info } => {
                    // The converter records which screenshot each frame came
                    // from; only a record that matches the video frame for
                    // frame is used.
                    let recorded = self.recorded_frames(file);
                    if recorded.len() == info.frame_count {
                        for (i, (number, _)) in recorded.iter().enumerate() {
                            by_number.entry(*number).or_insert(start + i);
                        }
                    } else {
                        video_hours
                            .entry(file.hour())
                            .or_default()
                            .push((start, segment.len()));
                    }
                }
            }
            start += segment.len();
        }

        let needs_db =
            !video_hours.is_empty() && numbers.iter().any(|n| !by_number.contains_key(n));
        let hours = if needs_db {
            self.frame_hours(date)?
        } else {
            FrameHours::default()
        };

        Ok(numbers
            .iter()
            .map(|n| {
                if let Some(&index) = by_number.get(n) {
                    return Some(index);
                }
                let hour = hours.hour_of.get(n)?;
                let mut rank = hours.numbers[hour].binary_search(n).ok()?;
                let parts = video_hours.get(hour)?;
                for &(first, len) in parts {
                    if rank < len {
                        return Some(first + rank);
                    }
                    rank -= len;
                }
                // More rows than the video has frames: the end of the hour is
                // the closest place there is.
                parts.last().and_then(|&(first, len)| (first + len).checked_sub(1))
            })
            .collect())
    }

    /// The day's database rows grouped by the local clock hour they were
    /// captured in.
    fn frame_hours(&self, date: &str) -> Result<FrameHours, Error> {
        let mut hours = FrameHours::default();
        let day = parse_date(date)?;
        // Keyed on the day folder the frame was written to, like the OCR rows
        // being looked up: a capture just before midnight can be stamped
        // with the next day's time.
        let rows = self.with_db(|conn| {
            let mut statement = conn.prepare(
                "SELECT frame_number, local_time FROM screenshots
                 WHERE day = ?1
                 ORDER BY frame_number",
            )?;
            let rows = statement
                .query_map([date], |row| Ok((row.get::<_, u32>(0)?, row.get::<_, String>(1)?)))?
                .collect::<Result<Vec<_>, _>>()?;
            Ok(rows)
        })?;
        for (number, time) in rows.unwrap_or_default() {
            let Some(hour) = local_hour(&time, day) else {
                continue;
            };
            // A number listed twice (an old library's reused black frame)
            // counts once, in the hour it was first captured.
            if let std::collections::hash_map::Entry::Vacant(entry) = hours.hour_of.entry(number) {
                entry.insert(hour);
                hours.numbers.entry(hour).or_default().push(number);
            }
        }
        Ok(hours)
    }

    fn day_dir(&self, day: NaiveDate) -> PathBuf {
        self.root.join(day.format("%Y-%m-%d").to_string())
    }

    /// The day's frames as an ordered list of segments. See the module docs
    /// for which source wins.
    ///
    /// Kept per day while the day folder's and the library root's mtimes are
    /// unchanged: every file that goes into a plan (a screenshot, a video in
    /// the day folder or the root) is added, renamed into place or removed
    /// in one of those two folders. Scrubbing asks for a plan twice a step
    /// (the frame and its time), and on a slow Mac listing a day folder of
    /// tens of thousands of screenshots for each made the asks pile up for
    /// seconds. The lock is held while a plan is made, so callers asking at
    /// once wait for one plan instead of each making their own. Each day has
    /// its own lock, so a day whose videos are being probed for the first
    /// time (the preview builder walks the library) holds up no other day.
    fn plan(&self, day: NaiveDate) -> Result<Arc<Vec<Segment>>, Error> {
        let mtime = |path: &Path| -> Result<Option<SystemTime>, Error> {
            match fs::metadata(path) {
                Ok(meta) => Ok(Some(meta.modified()?)),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
                Err(e) => Err(e.into()),
            }
        };
        let slot = self.plans.lock().unwrap().entry(day).or_default().clone();
        let mut slot = slot.lock().unwrap();
        let stamps = (mtime(&self.day_dir(day))?, mtime(&self.root)?);
        if let Some((known, segments)) = &*slot {
            if *known == stamps {
                return Ok(segments.clone());
            }
        }
        let segments = Arc::new(self.make_plan(day)?);
        *slot = Some((stamps, segments.clone()));
        Ok(segments)
    }

    fn make_plan(&self, day: NaiveDate) -> Result<Vec<Segment>, Error> {
        let shots = self.list_screenshots(day)?;

        let mut videos = Vec::new();
        let mut seen = Vec::new();
        for file in library::list_videos(&self.root, day)? {
            let probe = self.probe(&file.path)?;
            let Some(info) = probe.info else { continue };
            if seen.contains(&probe.fingerprint) {
                continue;
            }
            seen.push(probe.fingerprint);
            videos.push((file, info));
        }

        // (hour, start, part, segment): sorted by hour, then by when it
        // starts, then by part, so the parts of a split hour stay in order
        // even when they start at the same filed time.
        let mut timeline = Vec::new();
        let mut start = 0;
        while start < shots.len() {
            let hour = shots[start].hour(day);
            let mut end = start + 1;
            while end < shots.len() && shots[end].hour(day) == hour {
                end += 1;
            }
            timeline.push((
                hour,
                shots[start].modified,
                0,
                Segment::Screenshots {
                    shots: shots.clone(),
                    range: start..end,
                },
            ));
            start = end;
        }
        let hours_with_shots: Vec<_> = timeline.iter().map(|(hour, _, _, _)| *hour).collect();
        let mut legacy = Vec::new();
        for (file, info) in videos {
            match file.kind {
                VideoKind::Hourly { part } if !hours_with_shots.contains(&file.hour()) => {
                    timeline.push((file.hour(), file.start, part, Segment::Video { file, info }));
                }
                VideoKind::Hourly { .. } => {} // its screenshots are still here
                VideoKind::Legacy => legacy.push(Segment::Video { file, info }),
            }
        }
        if timeline.is_empty() {
            // Only the old script's videos: they are already in start order.
            return Ok(legacy);
        }
        timeline.sort_by_key(|(hour, start, part, _)| (*hour, *start, *part));
        Ok(timeline
            .into_iter()
            .map(|(_, _, _, segment)| segment)
            .collect())
    }

    fn list_screenshots(&self, day: NaiveDate) -> Result<Arc<Vec<Shot>>, Error> {
        let dir = self.day_dir(day);
        // Held while listing, so that callers asking at once (every scrub
        // step asks for a frame and for its time) share one listing instead
        // of each making their own.
        let mut listings = self.screenshots.lock().unwrap();
        let modified = match fs::metadata(&dir) {
            Ok(meta) => meta.modified()?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Arc::default()),
            Err(e) => return Err(e.into()),
        };
        let known = match listings.get(&day) {
            Some((stamp, shots)) if *stamp == modified => return Ok(shots.clone()),
            Some((_, shots)) => shots.clone(),
            None => Arc::default(),
        };
        let shots = Arc::new(library::list_screenshots(&dir, &known)?);
        listings.insert(day, (modified, shots.clone()));
        Ok(shots)
    }

    fn probe(&self, path: &Path) -> Result<Probe, Error> {
        let meta = fs::metadata(path)?;
        let (len, modified) = (meta.len(), meta.modified()?);
        let known = || {
            let probes = self.probes.lock().unwrap();
            probes
                .get(path)
                .filter(|probe| probe.len == len && probe.modified == modified)
                .copied()
        };
        if let Some(probe) = known() {
            return Ok(probe);
        }
        let this_video = {
            let mut probing = self.probing.lock().unwrap();
            Arc::clone(probing.entry(path.to_owned()).or_default())
        };
        let _only_probe = this_video.lock().unwrap();
        // Someone else asking about the same day may have probed this video
        // while this call waited.
        if let Some(probe) = known() {
            return Ok(probe);
        }
        let _turn = self.probe_gate.enter();
        let probe = Probe {
            len,
            modified,
            fingerprint: library::fingerprint(path)?,
            info: video::probe(&self.tools, path)?,
        };
        self.probes.lock().unwrap().insert(path.to_owned(), probe);
        Ok(probe)
    }

    fn day_times(&self, day: NaiveDate) -> Result<Arc<Vec<(u32, String)>>, Error> {
        if let Some(times) = self.day_times.lock().unwrap().get(&day) {
            return Ok(times.clone());
        }
        let times = self.with_db(|conn| {
            let mut statement = conn.prepare(
                "SELECT frame_number, local_time FROM screenshots
                 WHERE substr(local_time, 1, 10) = ?1
                 ORDER BY frame_number, id",
            )?;
            let times = statement
                .query_map([day.format("%Y-%m-%d").to_string()], |row| {
                    Ok((row.get::<_, u32>(0)?, row.get::<_, String>(1)?))
                })?
                .collect::<Result<Vec<_>, _>>()?;
            Ok(times)
        })?;
        let Some(times) = times else {
            return Ok(Arc::default());
        };
        let times = Arc::new(times);
        self.day_times.lock().unwrap().insert(day, times.clone());
        Ok(times)
    }

    /// The capture times of the screenshots in `video`'s clock hour, in time
    /// order. The row of a screenshot is written after its file, so the
    /// hour's last rows can fall in the first minute of the next hour (or
    /// day). Frame numbers restart every day, so ordering by them would put
    /// the next day's first rows before this hour's. Empty when the database
    /// can't say.
    fn hour_times(&self, video: &VideoFile) -> Arc<Vec<String>> {
        if let Some(times) = self.hour_times.lock().unwrap().get(&video.path) {
            return times.clone();
        }
        let format = |time: chrono::NaiveDateTime| time.format("%Y-%m-%dT%H:%M:%S").to_string();
        let hour = video.hour();
        let query = |conn: &rusqlite::Connection| -> rusqlite::Result<Vec<String>> {
            // `local_time` is ISO 8601, so comparing it as text against the
            // hour's bounds compares times. The day folders around the hour
            // (a capture just before midnight can be stamped with the next
            // day's time) let `screenshots_day_frame` narrow the rows first,
            // instead of every row in the library being read.
            let day = |time: chrono::NaiveDateTime| time.format("%Y-%m-%d").to_string();
            conn.prepare(
                "SELECT local_time FROM screenshots
                 WHERE day >= ?3 AND day <= ?4 AND local_time >= ?1 AND local_time < ?2
                 ORDER BY local_time, id",
            )?
            .query_map(
                rusqlite::params![
                    format(hour),
                    format(hour + Duration::minutes(61)),
                    day(hour - Duration::days(1)),
                    day(hour + Duration::minutes(61)),
                ],
                |row| row.get::<_, String>(0),
            )?
            .collect()
        };
        let Ok(Some(times)) = self.with_db(|conn| Ok(query(conn)?)) else {
            return Arc::default();
        };
        let times = Arc::new(times);
        self.hour_times
            .lock()
            .unwrap()
            .insert(video.path.clone(), times.clone());
        times
    }

    /// The frame number and capture time of each frame of `video`, as the
    /// converter recorded them. Empty for a video converted before it
    /// recorded frames, for a database from before it did, and when the
    /// database can't be read.
    fn recorded_frames(&self, video: &VideoFile) -> Arc<Vec<(u32, String)>> {
        if let Some(frames) = self.recorded_frames.lock().unwrap().get(&video.path) {
            return frames.clone();
        }
        let Some(name) = video.path.file_name().and_then(|name| name.to_str()) else {
            return Arc::default();
        };
        let query = |conn: &rusqlite::Connection| -> rusqlite::Result<Vec<(u32, String)>> {
            let has_table: bool = conn.query_row(
                "SELECT EXISTS (SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'video_frames')",
                [],
                |row| row.get(0),
            )?;
            if !has_table {
                return Ok(Vec::new());
            }
            conn.prepare(
                "SELECT frame_number, local_time FROM video_frames WHERE video = ?1 ORDER BY frame_index",
            )?
            .query_map([name], |row| Ok((row.get::<_, u32>(0)?, row.get::<_, String>(1)?)))?
            .collect()
        };
        let Ok(Some(frames)) = self.with_db(|conn| Ok(query(conn)?)) else {
            return Arc::default();
        };
        // The record is written before the video is published, or, for an
        // older video, before its screenshots are deleted, which is the
        // first time the video is served. Either way it is final by now.
        let frames = Arc::new(frames);
        self.recorded_frames
            .lock()
            .unwrap()
            .insert(video.path.clone(), frames.clone());
        frames
    }

    /// Run `query` on the shared read-only connection (see `db`), opening it
    /// first if need be. `Ok(None)` while the library has no database.
    fn with_db<T>(
        &self,
        query: impl FnOnce(&rusqlite::Connection) -> Result<T, Error>,
    ) -> Result<Option<T>, Error> {
        let path = self.root.join("screenshots.db");
        let mut db = self.db.lock().unwrap();
        if !path.is_file() {
            *db = None;
            return Ok(None);
        }
        let conn = match db.take() {
            Some(conn) => conn,
            None => {
                let conn = rusqlite::Connection::open_with_flags(
                    &path,
                    rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
                )?;
                // In WAL mode a reader only waits while a writer sets the log
                // up or a checkpoint resets it, both quick.
                conn.busy_timeout(StdDuration::from_secs(2))?;
                conn
            }
        };
        let result = query(&conn);
        *db = Some(conn);
        result.map(Some)
    }

    fn db_time(&self, date: &str, frame_number: u32) -> Result<Option<String>, Error> {
        // Frame numbers restart every day, so the day folder has to be part
        // of the key; `screenshots_day_frame` indexes the two together, so
        // this is a lookup rather than a scan of every row.
        let time = self.with_db(|conn| {
            let result = conn.query_row(
                "SELECT local_time FROM screenshots
                 WHERE day = ?2 AND frame_number = ?1
                 ORDER BY id DESC LIMIT 1",
                rusqlite::params![frame_number, date],
                |row| row.get::<_, String>(0),
            );
            match result {
                Ok(time) => Ok(Some(time)),
                Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
                Err(e) => Err(e.into()),
            }
        })?;
        Ok(time.flatten())
    }
}

#[derive(Default)]
struct Viewing {
    at: Option<(String, usize)>,
    day_changes: u64,
    /// A day whose videos all had their packs when last looked at.
    finished: Option<String>,
}

/// Frame numbers of one day by capture hour; see `FrameSource::frame_hours`.
#[derive(Default)]
struct FrameHours {
    hour_of: HashMap<u32, NaiveDateTime>,
    /// Ascending within each hour.
    numbers: HashMap<NaiveDateTime, Vec<u32>>,
}

/// The local clock hour of a database timestamp (RFC 3339 with an offset, as
/// the capture loop writes it, or a naive local time) in day folder `day`,
/// filed the way the converter files screenshots.
fn local_hour(time: &str, day: NaiveDate) -> Option<NaiveDateTime> {
    let local = DateTime::parse_from_rfc3339(time)
        .map(|t| t.naive_local())
        .or_else(|_| NaiveDateTime::parse_from_str(time, "%Y-%m-%dT%H:%M:%S%.f"))
        .ok()?;
    Some(library::truncate_to_hour(filed_at(local, day)))
}

/// Append `start..end` to `ranges`, merged into the last range if they touch.
fn push_range(ranges: &mut Vec<FrameRange>, start: usize, end: usize) {
    match ranges.last_mut() {
        Some(last) if last.end == start => last.end = end,
        _ => ranges.push(FrameRange { start, end }),
    }
}

fn parse_date(date: &str) -> Result<NaiveDate, Error> {
    library::parse_day(date).ok_or_else(|| Error::NotADay(date.to_owned()))
}

/// The video chunks, as (segment, chunk within it), with frames from `back`
/// frames before `index` to `ahead` frames after it, nearest first, leaving
/// out the chunk holding `index`. `segments` are (frame count, is video).
fn chunks_near(
    segments: &[(usize, bool)],
    index: usize,
    back: usize,
    ahead: usize,
) -> Vec<(usize, usize)> {
    let lo = index.saturating_sub(back);
    let hi = index.saturating_add(ahead);
    let mut found = Vec::new();
    let mut offset = 0;
    for (segment, &(len, is_video)) in segments.iter().enumerate() {
        let end = offset + len;
        if is_video && len > 0 && lo < end && offset <= hi {
            let first = (lo.max(offset) - offset) / CHUNK_FRAMES;
            let last = (hi.min(end - 1) - offset) / CHUNK_FRAMES;
            for chunk in first..=last {
                let start = offset + chunk * CHUNK_FRAMES;
                let stop = (start + CHUNK_FRAMES).min(end);
                let distance = if index < start {
                    start - index
                } else if index >= stop {
                    index - (stop - 1)
                } else {
                    continue; // the chunk being shown
                };
                found.push((distance, segment, chunk));
            }
        }
        offset = end;
    }
    found.sort();
    found
        .into_iter()
        .map(|(_, segment, chunk)| (segment, chunk))
        .collect()
}

/// The segment holding day-wide frame `index`, and the index within it.
fn locate<'a>(
    segments: &'a [Segment],
    date: &str,
    index: usize,
) -> Result<(&'a Segment, usize), Error> {
    let mut local = index;
    for segment in segments {
        if local < segment.len() {
            return Ok((segment, local));
        }
        local -= segment.len();
    }
    Err(Error::OutOfRange {
        day: date.to_owned(),
        index,
        count: segments.iter().map(Segment::len).sum(),
    })
}

/// Cache folder name for a video: its stem plus its size, so a re-rendered
/// video with the same name doesn't reuse stale frames.
fn cache_key(video: &VideoFile) -> Result<String, Error> {
    video_key(&video.path)
}

/// `cache_key` for the video at `path`, which is also the key its preview
/// packs are stored under.
pub fn video_key(path: &Path) -> Result<String, Error> {
    let stem = path.file_stem().unwrap_or_default().to_string_lossy();
    Ok(format!("{stem}-{}", fs::metadata(path)?.len()))
}

#[cfg(test)]
mod tests {
    use super::*;

    const C: usize = CHUNK_FRAMES;

    #[test]
    fn reads_ahead_only_near_the_edge_of_a_chunk() {
        let video = [(3 * C, true)];
        // Mid-chunk, the next chunk is further than the window.
        assert_eq!(chunks_near(&video, 10, 0, 100), vec![]);
        assert_eq!(chunks_near(&video, C - 100, 0, 100), vec![(0, 1)]);
        assert_eq!(chunks_near(&video, C - 101, 0, 100), vec![]);
        // Going backwards, the previous one.
        assert_eq!(chunks_near(&video, C + 99, 100, 0), vec![(0, 0)]);
        assert_eq!(chunks_near(&video, C + 100, 100, 0), vec![]);
        // Nothing past the ends of the day.
        assert_eq!(chunks_near(&video, 3 * C - 1, 0, 100), vec![]);
        assert_eq!(chunks_near(&video, 0, 100, 0), vec![]);
    }

    #[test]
    fn reads_ahead_across_segments_nearest_first() {
        // 200 frames of video, 5 screenshots, 40 frames of video.
        let day = [(200, true), (5, false), (40, true)];
        // From the last frame of the day, both ways: the first video's
        // second chunk is 40 frames back, its first chunk 90.
        assert_eq!(chunks_near(&day, 244, 100, 100), vec![(0, 1), (0, 0)]);
        // From a screenshot, the videos on either side.
        assert_eq!(chunks_near(&day, 203, 100, 100), vec![(2, 0), (0, 1), (0, 0)]);
        // Screenshots are never read ahead.
        assert_eq!(chunks_near(&[(500, false)], 10, 100, 100), vec![]);
    }
}
