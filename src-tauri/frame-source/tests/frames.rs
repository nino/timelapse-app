//! End-to-end tests against real files and the real ffmpeg. Each generated
//! video frame is a flat gray whose level encodes its frame number, so a test
//! can check it got the right frame and not just *a* frame.

use std::fs;
use std::path::Path;
use std::process::Command;
use std::sync::{mpsc, Arc};
use std::time::Duration;

use frame_source::{
    Clip, FrameRange, FrameSource, PackKind, PreviewJob, PreviewStore, Source, Tools, VideoSpan,
    CHUNK_FRAMES, READ_AHEAD_FRAMES,
};
use tempfile::TempDir;

const LEVEL_STEP: usize = 4;

fn make_video(path: &Path, frames: usize, level_offset: usize) {
    let filter = format!(
        "color=c=black:s=32x32:r=15,format=gray,geq=lum='mod(N*{LEVEL_STEP}+{level_offset},256)'"
    );
    let status = Command::new("ffmpeg")
        .args(["-v", "error", "-y", "-f", "lavfi", "-i", &filter])
        .args(["-frames:v", &frames.to_string()])
        // Keyframes every 2 s, like a real encode, so seeking has to decode
        // forward from a keyframe to land on the right frame. No scene-cut
        // keyframes, so the keyframes are known.
        .args([
            "-c:v", "libx264", "-g", "30", "-sc_threshold", "0", "-pix_fmt", "yuv420p", "-qp", "0",
        ])
        .arg(path)
        .status()
        .expect("ffmpeg must be installed to run these tests");
    assert!(status.success());
}

/// Mean gray level of an image, via ffmpeg so the tests need no image crate.
fn gray_level(bytes: &[u8], dir: &Path) -> usize {
    let file = dir.join("probe.jpg");
    fs::write(&file, bytes).unwrap();
    let output = Command::new("ffmpeg")
        .args(["-v", "error", "-i"])
        .arg(&file)
        .args([
            "-vf",
            "scale=1:1",
            "-f",
            "rawvideo",
            "-pix_fmt",
            "gray",
            "-",
        ])
        .output()
        .unwrap();
    assert!(output.status.success());
    usize::from(output.stdout[0])
}

fn assert_frame(
    source: &FrameSource,
    date: &str,
    index: usize,
    expected_level: usize,
    scratch: &Path,
) {
    let frame = source.frame(date, index).unwrap();
    assert_eq!(frame.mime, "image/jpeg");
    let level = gray_level(&frame.bytes, scratch);
    assert!(
        level.abs_diff(expected_level) <= 2,
        "frame {index} of {date}: expected gray {expected_level}, got {level}"
    );
}

struct Library {
    root: TempDir,
    cache: TempDir,
    scratch: TempDir,
}

impl Library {
    fn new() -> Self {
        Self {
            root: TempDir::new().unwrap(),
            cache: TempDir::new().unwrap(),
            scratch: TempDir::new().unwrap(),
        }
    }

    fn source(&self, cap: u64) -> FrameSource {
        // Whatever ffmpeg is on PATH; the app passes its bundled one.
        FrameSource::new(
            self.root.path().to_path_buf(),
            self.cache.path().to_path_buf(),
            cap,
            Tools::new("ffmpeg"),
        )
        .unwrap()
    }
}

#[test]
fn serves_exact_frames_across_chunks_and_videos() {
    let lib = Library::new();
    // Two sessions on one day: 200 frames, then 40 more starting at gray 100.
    make_video(&lib.root.path().join("2024-12-20--09-00-00.mov"), 200, 0);
    make_video(&lib.root.path().join("2024-12-20--17-05-22.mov"), 40, 100);
    let source = lib.source(u64::MAX);

    let day = source.day("2024-12-20").unwrap();
    assert_eq!(day.frame_count, 240);
    assert_eq!(day.source, Source::Video);

    let scratch = lib.scratch.path();
    for index in [
        0,
        1,
        37,
        CHUNK_FRAMES - 1,
        CHUNK_FRAMES,
        CHUNK_FRAMES + 1,
        199,
    ] {
        assert_frame(
            &source,
            "2024-12-20",
            index,
            index * LEVEL_STEP % 256,
            scratch,
        );
    }
    // Frame 200 of the day is frame 0 of the second video.
    assert_frame(&source, "2024-12-20", 200, 100, scratch);
    assert_frame(
        &source,
        "2024-12-20",
        239,
        (100 + 39 * LEVEL_STEP) % 256,
        scratch,
    );

    assert!(source.frame("2024-12-20", 240).is_err());
}

/// A screenshots.db holding `times` (local ISO times) as frames 1, 2, ….
fn write_db(root: &Path, times: &[&str]) {
    let conn = rusqlite::Connection::open(root.join("screenshots.db")).unwrap();
    conn.execute_batch(
        "CREATE TABLE screenshots (id INTEGER PRIMARY KEY, day TEXT, frame_number INTEGER, local_time TEXT)",
    )
    .unwrap();
    for (n, time) in times.iter().enumerate() {
        conn.execute(
            "INSERT INTO screenshots (day, frame_number, local_time) VALUES (substr(?2, 1, 10), ?1, ?2)",
            rusqlite::params![n as i64 + 1, time],
        )
        .unwrap();
    }
}

#[test]
fn times_legacy_videos_from_the_database_not_the_file_name() {
    let lib = Library::new();
    // Named after when the old script ran, not when the frames were taken.
    make_video(&lib.root.path().join("2025-12-01--09-00-00.mov"), 2, 0);
    make_video(&lib.root.path().join("2025-12-01--09-30-00.mov"), 1, 0);
    make_video(&lib.root.path().join("2025-12-02--09-00-00.mov"), 2, 0);
    write_db(
        lib.root.path(),
        &[
            "2025-12-01T19:54:11+00:00",
            "2025-12-01T19:54:12+00:00",
            "2025-12-01T20:01:00+00:00",
            // 2025-12-02 has one row for two frames: no way to line them up.
            "2025-12-02T10:00:00+00:00",
        ],
    );
    let source = lib.source(u64::MAX);

    let time = source.frame_time("2025-12-01", 2).unwrap().unwrap();
    assert_eq!(
        (time.local_time.as_str(), time.exact),
        ("2025-12-01T20:01:00+00:00", true)
    );
    assert_eq!(source.frame_time("2025-12-02", 0).unwrap(), None);
    // Before the database existed there is nothing to go on.
    make_video(&lib.root.path().join("2024-12-20--09-00-00.mov"), 2, 0);
    assert_eq!(source.frame_time("2024-12-20", 0).unwrap(), None);
}

#[test]
fn skips_broken_and_duplicate_videos() {
    let lib = Library::new();
    make_video(&lib.root.path().join("2024-12-29--11-17-04.mov"), 20, 0);
    fs::copy(
        lib.root.path().join("2024-12-29--11-17-04.mov"),
        lib.root.path().join("2024-12-29--14-17-25.mov"),
    )
    .unwrap();
    fs::write(
        lib.root.path().join("2024-12-29--16-44-03.mov"),
        b"36 bytes of not a video....",
    )
    .unwrap();
    let source = lib.source(u64::MAX);

    assert_eq!(source.day("2024-12-29").unwrap().frame_count, 20);
}

/// An ffmpeg that notes, in `log`, how many of itself were running when it
/// started, then does what the real one does.
#[cfg(unix)]
fn counting_ffmpeg(dir: &Path, log: &Path) -> std::path::PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let script = dir.join("ffmpeg");
    let running = dir.join("running");
    fs::create_dir(&running).unwrap();
    fs::write(
        &script,
        format!(
            "#!/bin/sh\nmkdir '{running}'/$$\nls '{running}' | wc -l >> '{log}'\nsleep 0.05\n\
             ffmpeg \"$@\"\nstatus=$?\nrmdir '{running}'/$$\nexit $status\n",
            running = running.display(),
            log = log.display(),
        ),
    )
    .unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    script
}

#[cfg(unix)]
#[test]
fn probes_each_video_once_and_only_two_at_a_time() {
    let lib = Library::new();
    let days: Vec<String> = (1..=12).map(|d| format!("2025-03-{d:02}")).collect();
    let first = lib.root.path().join(format!("{}--09-00-00.mov", days[0]));
    make_video(&first, 5, 0);
    for day in &days[1..] {
        fs::copy(&first, lib.root.path().join(format!("{day}--09-00-00.mov"))).unwrap();
    }
    let log = lib.scratch.path().join("started");
    let source = FrameSource::new(
        lib.root.path().to_path_buf(),
        lib.cache.path().to_path_buf(),
        u64::MAX,
        Tools::new(counting_ffmpeg(lib.scratch.path(), &log)),
    )
    .unwrap();

    // What holding Cmd+Right across a year does: every day asked about at
    // once, and each by several commands.
    std::thread::scope(|scope| {
        for day in days.iter().cycle().take(days.len() * 4) {
            let source = &source;
            scope.spawn(move || assert_eq!(source.day(day).unwrap().frame_count, 5));
        }
    });

    let running_at_start: Vec<usize> = fs::read_to_string(&log)
        .unwrap()
        .lines()
        .map(|line| line.trim().parse().unwrap())
        .collect();
    assert_eq!(running_at_start.len(), days.len(), "one probe per video: {running_at_start:?}");
    assert!(
        running_at_start.iter().all(|&running| running <= 2),
        "more than two probes ran at once: {running_at_start:?}"
    );
}

#[test]
fn prefers_screenshots_and_tracks_new_ones() {
    let lib = Library::new();
    let day_dir = lib.root.path().join("2026-10-04");
    fs::create_dir(&day_dir).unwrap();
    fs::write(day_dir.join("00001.png"), b"one").unwrap();
    fs::write(day_dir.join("00002.png"), b"two").unwrap();
    // A converted copy of the same day must not be counted twice.
    make_video(&day_dir.join("2026-10-04--09-00-00.mov"), 2, 0);
    let source = lib.source(u64::MAX);

    let day = source.day("2026-10-04").unwrap();
    assert_eq!((day.frame_count, day.source), (2, Source::Screenshots));
    let frame = source.frame("2026-10-04", 1).unwrap();
    assert_eq!(
        (frame.bytes.as_slice(), frame.mime),
        (&b"two"[..], "image/png")
    );

    // The capture loop keeps writing; the next question sees the new frame.
    std::thread::sleep(std::time::Duration::from_millis(20));
    fs::write(day_dir.join("00003.png"), b"three").unwrap();
    assert_eq!(source.day("2026-10-04").unwrap().frame_count, 3);
    assert_eq!(source.frame("2026-10-04", 2).unwrap().bytes, b"three");

    assert!(source.frame_time("2026-10-04", 0).unwrap().unwrap().exact);
}

/// Write a screenshot whose mtime (its capture time) is `time` local.
fn write_shot(dir: &Path, name: &str, body: &[u8], time: &str) {
    let path = dir.join(name);
    fs::write(&path, body).unwrap();
    let local = chrono::NaiveDateTime::parse_from_str(time, "%Y-%m-%d %H:%M:%S")
        .unwrap()
        .and_local_timezone(chrono::Local)
        .unwrap();
    fs::File::options()
        .write(true)
        .open(&path)
        .unwrap()
        .set_modified(local.into())
        .unwrap();
}

#[test]
fn stitches_converted_hours_and_remaining_screenshots_in_time_order() {
    let lib = Library::new();
    let root = lib.root.path();
    let day_dir = root.join("2026-10-04");
    fs::create_dir(&day_dir).unwrap();
    // 09:00 was converted in two parts and its screenshots deleted.
    make_video(&root.join("2026-10-04--09-40-00--hourly-2.mov"), 2, 100);
    make_video(&root.join("2026-10-04--09-00-05--hourly.mov"), 3, 0);
    // 10:00 was converted but its screenshots are still here: they win.
    make_video(&root.join("2026-10-04--10-00-00--hourly.mov"), 2, 50);
    write_shot(&day_dir, "07201.png", b"ten", "2026-10-04 10:00:00");
    write_shot(&day_dir, "07202.png", b"ten-oh-one", "2026-10-04 10:00:01");
    // 11:00 is converted and gone again.
    make_video(&root.join("2026-10-04--11-00-00--hourly.mov"), 1, 200);
    let source = lib.source(u64::MAX);

    let day = source.day("2026-10-04").unwrap();
    assert_eq!((day.frame_count, day.source), (8, Source::Mixed));
    let scratch = lib.scratch.path();
    assert_frame(&source, "2026-10-04", 0, 0, scratch);
    assert_frame(&source, "2026-10-04", 2, 2 * LEVEL_STEP, scratch);
    assert_frame(&source, "2026-10-04", 3, 100, scratch);
    assert_eq!(source.frame("2026-10-04", 6).unwrap().bytes, b"ten-oh-one");
    assert_frame(&source, "2026-10-04", 7, 200, scratch);
    assert!(source.frame("2026-10-04", 8).is_err());

    let time = |index| source.frame_time("2026-10-04", index).unwrap().unwrap();
    assert_eq!(
        (time(1).local_time.as_str(), time(1).exact),
        ("2026-10-04T09:00:06", false)
    );
    assert_eq!(
        (time(6).local_time.as_str(), time(6).exact),
        ("2026-10-04T10:00:01", true)
    );
}

/// Record `times` as the converter's `video_frames` rows for `video`.
fn record_video(root: &Path, video: &str, times: &[&str]) {
    let conn = rusqlite::Connection::open(root.join("screenshots.db")).unwrap();
    conn.execute(
        "CREATE TABLE IF NOT EXISTS video_frames (video TEXT, frame_index INTEGER, day TEXT,
                                                  frame_number INTEGER, local_time TEXT)",
        [],
    )
    .unwrap();
    for (index, time) in times.iter().enumerate() {
        conn.execute(
            "INSERT INTO video_frames VALUES (?1, ?2, substr(?1, 1, 10), ?2 + 1, ?3)",
            rusqlite::params![video, index as i64, time],
        )
        .unwrap();
    }
}

#[test]
fn times_hourly_videos_from_the_frames_the_converter_recorded() {
    let lib = Library::new();
    let root = lib.root.path();
    make_video(&root.join("2026-10-04--09-00-05--hourly.mov"), 3, 0);
    // The screen was locked from 09:00:07 to 09:40, so one second per frame
    // would put the last frame at 09:00:07.
    write_db(root, &[]);
    record_video(
        root,
        "2026-10-04--09-00-05--hourly.mov",
        &[
            "2026-10-04T09:00:05.3+02:00",
            "2026-10-04T09:00:06.7+02:00",
            "2026-10-04T09:40:00.1+02:00",
        ],
    );
    let source = lib.source(u64::MAX);

    let time = |index| source.frame_time("2026-10-04", index).unwrap().unwrap();
    assert_eq!(
        (time(0).local_time.as_str(), time(0).exact),
        ("2026-10-04T09:00:05.3+02:00", true)
    );
    assert_eq!(
        (time(2).local_time.as_str(), time(2).exact),
        ("2026-10-04T09:40:00.1+02:00", true)
    );
}

#[test]
fn ignores_a_record_that_does_not_match_the_video() {
    let lib = Library::new();
    let root = lib.root.path();
    make_video(&root.join("2026-10-04--09-00-05--hourly.mov"), 3, 0);
    write_db(root, &[]);
    record_video(
        root,
        "2026-10-04--09-00-05--hourly.mov",
        &["2026-10-04T09:00:05.3+02:00", "2026-10-04T09:40:00.1+02:00"],
    );
    let source = lib.source(u64::MAX);

    let time = source.frame_time("2026-10-04", 1).unwrap().unwrap();
    assert_eq!((time.local_time.as_str(), time.exact), ("2026-10-04T09:00:06", false));
}

#[test]
fn lines_up_unrecorded_hourly_videos_with_the_database() {
    let lib = Library::new();
    let root = lib.root.path();
    // Converted before frames were recorded. Named after its first frame's
    // file time; each row is written a moment after its file.
    make_video(&root.join("2026-10-04--09-00-05--hourly.mov"), 3, 0);
    write_db(
        root,
        &[
            "2026-10-04T08:59:59.9+02:00", // the hour before
            "2026-10-04T09:00:03.6+02:00", // deleted before the conversion
            "2026-10-04T09:00:05.9+02:00",
            "2026-10-04T09:00:07.3+02:00",
            "2026-10-04T09:40:00.1+02:00", // after the screen was locked
            "2026-10-04T10:00:00.5+02:00", // the next hour
        ],
    );
    let source = lib.source(u64::MAX);

    let time = |index| {
        let time = source.frame_time("2026-10-04", index).unwrap().unwrap();
        assert!(!time.exact);
        time.local_time
    };
    assert_eq!(
        [time(0), time(1), time(2)],
        [
            "2026-10-04T09:00:05.9+02:00",
            "2026-10-04T09:00:07.3+02:00",
            "2026-10-04T09:40:00.1+02:00"
        ]
    );
}

#[test]
fn reports_video_frames_that_are_not_decoded_yet() {
    let lib = Library::new();
    let root = lib.root.path();
    let day_dir = root.join("2026-10-04");
    fs::create_dir(&day_dir).unwrap();
    // 09:00 is video, two chunks and a bit; 10:00 is still screenshots.
    let long = 2 * CHUNK_FRAMES + 10;
    make_video(&root.join("2026-10-04--09-00-00--hourly.mov"), long, 0);
    write_shot(&day_dir, "03601.png", b"ten", "2026-10-04 10:00:00");
    make_video(&root.join("2026-10-04--11-00-00--hourly.mov"), 5, 0);
    let source = lib.source(u64::MAX);
    let range = |start, end| FrameRange { start, end };

    assert_eq!(source.pending("2026-10-04").unwrap().frame_count, long + 6);
    // Nothing decoded: both videos are pending, the screenshot between them isn't.
    assert_eq!(
        source.pending("2026-10-04").unwrap().ranges,
        vec![range(0, long), range(long + 1, long + 6)]
    );

    // Showing a frame decodes its whole chunk.
    source.frame("2026-10-04", CHUNK_FRAMES + 3).unwrap();
    assert_eq!(
        source.pending("2026-10-04").unwrap().ranges,
        vec![
            range(0, CHUNK_FRAMES),
            range(2 * CHUNK_FRAMES, long),
            range(long + 1, long + 6),
        ]
    );

    source.frame("2026-10-04", long + 1).unwrap();
    assert_eq!(
        source.pending("2026-10-04").unwrap().ranges,
        vec![range(0, CHUNK_FRAMES), range(2 * CHUNK_FRAMES, long)]
    );
    // Without previews, undecoded and pending are the same.
    assert_eq!(
        source.pending("2026-10-04").unwrap().undecoded,
        vec![range(0, CHUNK_FRAMES), range(2 * CHUNK_FRAMES, long)]
    );

    // A chunk cleared from the cache behind the source's back is pending again.
    for video in fs::read_dir(lib.cache.path()).unwrap() {
        let chunk = video.unwrap().path().join("000000");
        if chunk.is_dir() {
            fs::remove_dir_all(chunk).unwrap();
        }
    }
    assert_eq!(
        source.pending("2026-10-04").unwrap().ranges,
        vec![
            range(0, CHUNK_FRAMES),
            range(2 * CHUNK_FRAMES, long),
            range(long + 1, long + 6)
        ]
    );
}

/// Wait for read-ahead's reports until `date`'s undecoded stretches are
/// `expected`. Read-ahead may decode chunks in any order the viewer's
/// requests leave it, so tests wait on the outcome, not on a count.
fn wait_for_pending(
    source: &FrameSource,
    decoded: &mpsc::Receiver<String>,
    date: &str,
    expected: &[FrameRange],
) {
    while source.pending(date).unwrap().ranges != expected {
        let day = decoded
            .recv_timeout(Duration::from_secs(60))
            .expect("read-ahead should decode a chunk");
        assert_eq!(day, date);
    }
}

#[test]
fn lists_the_videos_a_day_is_played_from() {
    let lib = Library::new();
    let root = lib.root.path();
    let day_dir = root.join("2026-10-04");
    fs::create_dir(&day_dir).unwrap();
    make_video(&root.join("2026-10-04--09-00-00--hourly.mov"), 4, 0);
    write_shot(&day_dir, "03601.png", b"ten", "2026-10-04 10:00:00");
    make_video(&root.join("2026-10-04--11-00-00--hourly.mov"), 3, 0);
    let source = lib.source(u64::MAX);

    let videos = source.day_videos("2026-10-04").unwrap();
    assert_eq!(videos.frame_count, 8);
    let span = |start, end, file: &str| VideoSpan {
        start,
        end,
        file: file.to_owned(),
        fps: 15.0,
    };
    assert_eq!(
        videos.spans,
        vec![
            span(0, 4, "2026-10-04--09-00-00--hourly.mov"),
            span(5, 8, "2026-10-04--11-00-00--hourly.mov"),
        ]
    );

    // Only videos in the library root can be looked up, by bare name.
    assert_eq!(
        source.video_path("2026-10-04--09-00-00--hourly.mov"),
        Some(root.join("2026-10-04--09-00-00--hourly.mov"))
    );
    assert_eq!(source.video_path("2026-10-04--12-00-00--hourly.mov"), None);
    assert_eq!(source.video_path("2026-10-04/03601.png"), None);
    assert_eq!(source.video_path("../2026-10-04--09-00-00--hourly.mov"), None);
    assert_eq!(source.video_path("screenshots.db"), None);
}

#[test]
fn reads_ahead_into_the_next_chunk_before_the_viewer_gets_there() {
    let lib = Library::new();
    make_video(
        &lib.root.path().join("2024-12-20--09-00-00.mov"),
        3 * CHUNK_FRAMES,
        0,
    );
    let (decoded, read_ahead) = mpsc::channel();
    let source = lib.source(u64::MAX).read_ahead(move |date| {
        decoded.send(date.to_owned()).unwrap();
    });
    let range = |start, end| FrameRange { start, end };

    // Mid-chunk, moving forward: only the chunk being viewed gets decoded.
    source.frame("2024-12-20", 0).unwrap();
    source.frame("2024-12-20", 10).unwrap();
    wait_for_pending(
        &source,
        &read_ahead,
        "2024-12-20",
        &[range(CHUNK_FRAMES, 3 * CHUNK_FRAMES)],
    );
    // Within READ_AHEAD_FRAMES of the next chunk: it gets decoded without
    // being asked for.
    source
        .frame("2024-12-20", CHUNK_FRAMES - READ_AHEAD_FRAMES)
        .unwrap();
    wait_for_pending(
        &source,
        &read_ahead,
        "2024-12-20",
        &[range(2 * CHUNK_FRAMES, 3 * CHUNK_FRAMES)],
    );
    // And its frames are the right ones.
    assert_frame(
        &source,
        "2024-12-20",
        CHUNK_FRAMES + 7,
        (CHUNK_FRAMES + 7) * LEVEL_STEP % 256,
        lib.scratch.path(),
    );
}

#[test]
fn serves_an_undecoded_frame_alone_then_decodes_its_chunk() {
    let lib = Library::new();
    make_video(
        &lib.root.path().join("2024-12-20--09-00-00.mov"),
        2 * CHUNK_FRAMES,
        0,
    );
    let (decoded, read_ahead) = mpsc::channel();
    let source = lib.source(u64::MAX).read_ahead(move |date| {
        decoded.send(date.to_owned()).unwrap();
    });
    let range = |start, end| FrameRange { start, end };

    // A frame in the middle of the second chunk, far from a keyframe.
    let index = CHUNK_FRAMES + 47;
    assert_frame(
        &source,
        "2024-12-20",
        index,
        index * LEVEL_STEP % 256,
        lib.scratch.path(),
    );
    // Its chunk is decoded afterwards, so the next frames come from the cache.
    wait_for_pending(
        &source,
        &read_ahead,
        "2024-12-20",
        &[range(0, CHUNK_FRAMES)],
    );
    assert_frame(
        &source,
        "2024-12-20",
        index + 1,
        (index + 1) * LEVEL_STEP % 256,
        lib.scratch.path(),
    );
    // Past the end is still an error.
    assert!(source.frame("2024-12-20", 2 * CHUNK_FRAMES).is_err());
}

#[cfg(unix)]
#[test]
fn serves_a_preloaded_frame_without_decoding_it_again() {
    use std::os::unix::fs::PermissionsExt;
    let lib = Library::new();
    for day in ["2024-12-20", "2024-12-21"] {
        make_video(&lib.root.path().join(format!("{day}--09-00-00.mov")), 2 * CHUNK_FRAMES, 0);
    }
    let ffmpeg = lib.scratch.path().join("ffmpeg");
    let write_ffmpeg = |script: &str| {
        // Replaced whole, never written in place: a running script can't be.
        let new = lib.scratch.path().join("ffmpeg.new");
        fs::write(&new, script).unwrap();
        fs::set_permissions(&new, fs::Permissions::from_mode(0o755)).unwrap();
        fs::rename(&new, &ffmpeg).unwrap();
    };
    write_ffmpeg("#!/bin/sh\nexec ffmpeg \"$@\"\n");
    let source = FrameSource::new(
        lib.root.path().to_path_buf(),
        lib.cache.path().to_path_buf(),
        u64::MAX,
        Tools::new(&ffmpeg),
    )
    .unwrap()
    .read_ahead(|_| {});

    let index = CHUNK_FRAMES + 47;
    source.preload("2024-12-21", index).unwrap();
    // Probes the other day's video while that still works.
    assert_eq!(source.day("2024-12-20").unwrap().frame_count, 2 * CHUNK_FRAMES);
    // From here on nothing can be decoded.
    write_ffmpeg("#!/bin/sh\nexit 1\n");
    // Only that one frame was: read-ahead stays with the viewer.
    let all = [FrameRange { start: 0, end: 2 * CHUNK_FRAMES }];
    assert_eq!(source.pending("2024-12-21").unwrap().undecoded, all);
    assert_frame(&source, "2024-12-21", index, index * LEVEL_STEP % 256, lib.scratch.path());
    assert!(source.frame("2024-12-21", index + 1).is_err());

    // A preload that fails leaves the frame to be decoded when asked for. On
    // the other day, because read-ahead may still be trying this one's
    // chunks, and a preload leaves a chunk being decoded to it.
    assert!(source.preload("2024-12-20", 3).is_err());
    write_ffmpeg("#!/bin/sh\nexec ffmpeg \"$@\"\n");
    assert_frame(&source, "2024-12-20", 3, 3 * LEVEL_STEP, lib.scratch.path());
}

#[test]
fn reads_back_from_the_end_of_a_day_it_opens_on() {
    let lib = Library::new();
    // Two sessions: 200 frames, then 40.
    make_video(&lib.root.path().join("2024-12-20--09-00-00.mov"), 200, 0);
    make_video(&lib.root.path().join("2024-12-20--17-05-22.mov"), 40, 100);
    let (decoded, read_ahead) = mpsc::channel();
    let source = lib.source(u64::MAX).read_ahead(move |date| {
        decoded.send(date.to_owned()).unwrap();
    });

    // The viewer opens a day on its last frame; that frame's chunk and the
    // first video's two chunks, both within reach behind it, all get decoded.
    source.frame("2024-12-20", 239).unwrap();
    wait_for_pending(&source, &read_ahead, "2024-12-20", &[]);
}

#[test]
fn plays_the_parts_of_an_hour_in_order_when_they_start_together() {
    let lib = Library::new();
    let root = lib.root.path();
    // Frames written after midnight are filed at 23:59:59, so every part of
    // such an hour has the same start.
    make_video(&root.join("2026-10-04--23-59-59--hourly-2.mov"), 1, 100);
    make_video(&root.join("2026-10-04--23-59-59--hourly.mov"), 2, 0);
    let source = lib.source(u64::MAX);

    let scratch = lib.scratch.path();
    assert_frame(&source, "2026-10-04", 0, 0, scratch);
    assert_frame(&source, "2026-10-04", 1, LEVEL_STEP, scratch);
    assert_frame(&source, "2026-10-04", 2, 100, scratch);
}

#[test]
fn serves_a_fully_converted_day_from_its_hourly_videos() {
    let lib = Library::new();
    make_video(
        &lib.root.path().join("2026-10-01--09-10-00--hourly.mov"),
        2,
        0,
    );
    // An old whole-day render of the same day is ignored once hourly videos exist.
    make_video(&lib.root.path().join("2026-10-01--23-00-00.mov"), 5, 0);
    let source = lib.source(u64::MAX);

    assert_eq!(source.days().unwrap(), vec!["2026-10-01"]);
    let day = source.day("2026-10-01").unwrap();
    assert_eq!((day.frame_count, day.source), (2, Source::Video));
}

#[test]
fn lists_days_and_rejects_paths_that_are_not_days() {
    let lib = Library::new();
    fs::create_dir(lib.root.path().join("2026-10-04")).unwrap();
    fs::create_dir(lib.root.path().join(".cache")).unwrap();
    make_video(&lib.root.path().join("2024-12-20--09-00-00.mov"), 2, 0);
    let source = lib.source(u64::MAX);

    assert_eq!(source.days().unwrap(), vec!["2024-12-20", "2026-10-04"]);
    assert!(source.day("../etc").is_err());
    assert!(source.frame(".cache", 0).is_err());
}

#[test]
fn stays_under_its_cache_cap() {
    let lib = Library::new();
    make_video(
        &lib.root.path().join("2024-12-20--09-00-00.mov"),
        CHUNK_FRAMES * 3,
        0,
    );
    let source = lib.source(1);

    // Each chunk alone is over the 1-byte cap, so only the latest survives,
    // and going back to an evicted chunk decodes it again.
    for index in [0, CHUNK_FRAMES, 2 * CHUNK_FRAMES, 5] {
        assert_frame(
            &source,
            "2024-12-20",
            index,
            index * LEVEL_STEP % 256,
            lib.scratch.path(),
        );
    }
    let chunk_dirs = fs::read_dir(lib.cache.path())
        .unwrap()
        .flat_map(|video| fs::read_dir(video.unwrap().path()).unwrap())
        .count();
    assert_eq!(chunk_dirs, 1);
}

#[test]
fn streams_every_frame_of_a_video_only_day() {
    let lib = Library::new();
    make_video(&lib.root.path().join("2024-12-20--09-00-00.mov"), 20, 0);
    make_video(&lib.root.path().join("2024-12-20--17-05-22.mov"), 10, 100);
    let source = lib.source(u64::MAX);

    let videos = source.video_only_day("2024-12-20").unwrap().unwrap();
    let spans: Vec<_> = videos.iter().map(|v| (v.first_index, v.frame_count)).collect();
    assert_eq!(spans, vec![(0, 20), (20, 10)]);

    // From frame 5 of the first video to the end, at the right levels.
    let mut seen = Vec::new();
    source
        .stream_video(&videos[0], 5, &mut |index, frame| {
            assert_eq!((frame.width, frame.height), (32, 32));
            assert_eq!(frame.rgb.len(), 32 * 32 * 3);
            let level = usize::from(frame.rgb[0]);
            assert!(level.abs_diff(index * LEVEL_STEP) <= 2, "frame {index}: gray {level}");
            seen.push(index);
            true
        })
        .unwrap();
    assert_eq!(seen, (5..20).collect::<Vec<_>>());

    // Every fourth frame from frame 5 on, each the frame its index says.
    let mut seen = Vec::new();
    source
        .stream_video_every(&videos[0], 5, 4, &mut |index, frame| {
            let level = usize::from(frame.rgb[0]);
            assert!(level.abs_diff(index * LEVEL_STEP) <= 2, "frame {index}: gray {level}");
            seen.push(index);
            true
        })
        .unwrap();
    assert_eq!(seen, vec![5, 9, 13, 17]);

    // Stopping early.
    let mut count = 0;
    source
        .stream_video(&videos[1], 0, &mut |_, _| {
            count += 1;
            count < 3
        })
        .unwrap();
    assert_eq!(count, 3);

    // Once the day has a screenshot, it is not video-only.
    let day_dir = lib.root.path().join("2024-12-20");
    fs::create_dir_all(&day_dir).unwrap();
    write_shot(&day_dir, "00001.png", b"png", "2024-12-20 09:00:00");
    assert!(source.video_only_day("2024-12-20").unwrap().is_none());
}

#[test]
fn finds_frames_by_number_in_screenshots_and_converted_hours() {
    let lib = Library::new();
    let root = lib.root.path();
    let day_dir = root.join("2026-10-04");
    fs::create_dir(&day_dir).unwrap();
    // 09:00 held frames 1-3 and was converted in two parts; 10:00 is still
    // screenshots, with a gap where frame 5 was deleted.
    make_video(&root.join("2026-10-04--09-00-05--hourly.mov"), 2, 0);
    make_video(&root.join("2026-10-04--09-40-00--hourly-2.mov"), 1, 100);
    write_shot(&day_dir, "00004.png", b"four", "2026-10-04 10:00:00");
    write_shot(&day_dir, "00006.png", b"six", "2026-10-04 10:00:02");
    let conn = rusqlite::Connection::open(root.join("screenshots.db")).unwrap();
    conn.execute_batch(
        "CREATE TABLE screenshots (id INTEGER PRIMARY KEY, day TEXT, frame_number INTEGER, local_time TEXT);
         INSERT INTO screenshots (day, frame_number, local_time) VALUES
             ('2026-10-04', 1, '2026-10-04T09:00:05+02:00'),
             ('2026-10-04', 2, '2026-10-04T09:00:06+02:00'),
             ('2026-10-04', 3, '2026-10-04T09:40:00+02:00'),
             ('2026-10-04', 4, '2026-10-04T10:00:00+02:00'),
             ('2026-10-04', 6, '2026-10-04T10:00:02+02:00'),
             ('2026-10-05', 1, '2026-10-05T09:00:00+02:00');",
    )
    .unwrap();
    let source = lib.source(u64::MAX);

    assert_eq!(
        source
            .indices_of_frames("2026-10-04", &[6, 1, 3, 4, 5, 2, 99])
            .unwrap(),
        vec![Some(4), Some(0), Some(2), Some(3), None, Some(1), None]
    );
}

#[test]
fn finds_frames_on_legacy_days_by_their_database_rank() {
    let lib = Library::new();
    make_video(&lib.root.path().join("2025-12-01--23-00-00.mov"), 3, 0);
    make_video(&lib.root.path().join("2025-12-02--23-00-00.mov"), 3, 0);
    // Frame 3 was a deleted black frame, so the video's third frame is 4.
    write_db(lib.root.path(), &[]);
    let conn = rusqlite::Connection::open(lib.root.path().join("screenshots.db")).unwrap();
    conn.execute_batch(
        "INSERT INTO screenshots (frame_number, local_time) VALUES
             (1, '2025-12-01T09:00:00'), (2, '2025-12-01T09:00:01'), (4, '2025-12-01T09:00:03'),
             (1, '2025-12-02T09:00:00');",
    )
    .unwrap();
    let source = lib.source(u64::MAX);

    assert_eq!(
        source.indices_of_frames("2025-12-01", &[1, 4, 3]).unwrap(),
        vec![Some(0), Some(2), None]
    );
    // One row for three frames: the rows can't say which frame is which.
    assert_eq!(source.indices_of_frames("2025-12-02", &[1]).unwrap(), vec![None]);
}

#[test]
fn finds_frames_in_recorded_videos_exactly() {
    let lib = Library::new();
    let root = lib.root.path();
    // 09:00 was recorded by the converter (frames 1-3); 10:00 was converted
    // before it recorded frames, so it falls back to the hour's rows.
    make_video(&root.join("2026-10-04--09-00-05--hourly.mov"), 3, 0);
    make_video(&root.join("2026-10-04--10-00-00--hourly.mov"), 2, 0);
    record_video(
        root,
        "2026-10-04--09-00-05--hourly.mov",
        &["2026-10-04T09:00:05", "2026-10-04T09:00:06", "2026-10-04T09:30:00"],
    );
    let conn = rusqlite::Connection::open(root.join("screenshots.db")).unwrap();
    conn.execute_batch(
        "CREATE TABLE screenshots (id INTEGER PRIMARY KEY, day TEXT, frame_number INTEGER, local_time TEXT);
         INSERT INTO screenshots (day, frame_number, local_time) VALUES
             ('2026-10-04', 10, '2026-10-04T10:00:00'),
             ('2026-10-04', 11, '2026-10-04T10:00:01');",
    )
    .unwrap();
    let source = lib.source(u64::MAX);

    assert_eq!(
        source.indices_of_frames("2026-10-04", &[3, 11, 1, 10, 4]).unwrap(),
        vec![Some(2), Some(4), Some(0), Some(3), None]
    );
}

fn preview_source(lib: &Library, previews: &Path) -> FrameSource {
    let store = PreviewStore::open(previews.to_path_buf(), u64::MAX).unwrap();
    lib.source(u64::MAX).with_previews(Arc::new(store))
}

/// Mean luma of each image in a pack, in order, with its frame index.
fn pack_lumas(bytes: &[u8], scratch: &Path) -> Vec<(usize, usize)> {
    frame_source::previews::decode_pack(bytes)
        .expect("a valid pack")
        .into_iter()
        .map(|(index, jpeg)| (index, luma(&jpeg, scratch)))
        .collect()
}

/// Mean luma of a JPEG as stored. Unlike `gray_level`, the same for 4:2:0
/// and 4:4:4 JPEGs (previews are 4:4:4), whose conversion to gray differs.
fn luma(bytes: &[u8], dir: &Path) -> usize {
    let file = dir.join("luma.jpg");
    fs::write(&file, bytes).unwrap();
    let output = Command::new("ffmpeg")
        .args(["-v", "error", "-i"])
        .arg(&file)
        .args(["-vf", "scale=1:1", "-f", "rawvideo", "-pix_fmt", "yuvj444p", "-"])
        .output()
        .unwrap();
    assert!(output.status.success());
    usize::from(output.stdout[0])
}

/// Checks that each preview in `pack` looks like the exact frame it stands
/// for, `first_index` being the video's first frame in `date`.
fn assert_previews_match(
    source: &FrameSource,
    date: &str,
    first_index: usize,
    pack: &[u8],
    scratch: &Path,
) -> Vec<usize> {
    let levels = pack_lumas(pack, scratch);
    for &(index, level) in &levels {
        let exact = luma(&source.frame(date, first_index + index).unwrap().bytes, scratch);
        assert!(level.abs_diff(exact) <= 3, "preview of {index}: gray {level}, exact frame {exact}");
    }
    levels.into_iter().map(|(index, _)| index).collect()
}

#[test]
fn builds_previews_around_the_viewer_coarse_first() {
    let lib = Library::new();
    let previews = TempDir::new().unwrap();
    // Grays 32–228, inside video range (16–235): scaling clamps grays
    // outside it, which real captures never have.
    make_video(&lib.root.path().join("2024-12-20--09-00-00.mov"), 50, 32);
    make_video(&lib.root.path().join("2024-12-20--17-05-22.mov"), 40, 40);
    make_video(&lib.root.path().join("2024-12-19--09-00-00.mov"), 20, 0);
    let source = preview_source(&lib, previews.path());
    let scratch = lib.scratch.path();
    let never = |_: &PreviewJob| false;

    assert_eq!(source.day_previews("2024-12-20").unwrap().packs, vec![]);
    // Nobody is looking yet: the library pass, newest video first.
    let job = source.next_preview_job(&never).unwrap();
    assert_eq!((job.date.as_str(), job.kind), ("2024-12-20", PackKind::Full));
    assert!(job.video.ends_with("2024-12-20--17-05-22.mov"));

    // Viewing the second video: keyframe packs first, nearest first.
    source.frame("2024-12-20", 70).unwrap();
    let mut built = Vec::new();
    while let Some(job) = source.next_preview_job(&never) {
        source.build_preview(&job).unwrap();
        let name = job.video.file_name().unwrap().to_string_lossy().into_owned();
        built.push((job.date, name, job.kind));
        if built.len() == 2 {
            // Coarse packs are served until the full ones exist.
            let day = source.day_previews("2024-12-20").unwrap();
            assert!(day.packs.iter().all(|pack| pack.coarse));
            let pack = source.preview_pack(&day.packs[0].name).unwrap().unwrap();
            // Only the keyframes, each placed at its own frame.
            let indices = assert_previews_match(&source, "2024-12-20", 0, &pack, scratch);
            assert_eq!(indices, vec![0, 30]);
            // That asked for exact frames, which moved the viewer; put it back.
            source.frame("2024-12-20", 70).unwrap();
        }
    }
    let kinds: Vec<_> = built.iter().map(|(d, n, k)| (d.as_str(), &n[..19], *k)).collect();
    assert_eq!(
        kinds,
        vec![
            ("2024-12-20", "2024-12-20--17-05-2", PackKind::Keyframes),
            ("2024-12-20", "2024-12-20--09-00-0", PackKind::Keyframes),
            ("2024-12-20", "2024-12-20--17-05-2", PackKind::Full),
            ("2024-12-20", "2024-12-20--09-00-0", PackKind::Full),
            ("2024-12-19", "2024-12-19--09-00-0", PackKind::Full),
        ]
    );

    let day = source.day_previews("2024-12-20").unwrap();
    assert_eq!(day.frame_count, 90);
    assert_eq!(
        day.packs
            .iter()
            .map(|p| (p.first_index, p.frame_count, p.coarse))
            .collect::<Vec<_>>(),
        vec![(0, 50, false), (50, 40, false)]
    );
    let pack = source.preview_pack(&day.packs[1].name).unwrap().unwrap();
    let indices = assert_previews_match(&source, "2024-12-20", 50, &pack, scratch);
    assert_eq!(indices, vec![0, 15, 30]);
    // Fully previewed, so nothing is drawn as pending.
    assert_eq!(source.pending("2024-12-20").unwrap().ranges, vec![]);
}

#[test]
fn a_kept_plan_follows_conversion_of_an_hour() {
    let lib = Library::new();
    let root = lib.root.path();
    let day_dir = root.join("2026-10-04");
    fs::create_dir(&day_dir).unwrap();
    write_shot(&day_dir, "00001.png", b"nine", "2026-10-04 09:00:00");
    write_shot(&day_dir, "00002.png", b"ten", "2026-10-04 10:00:00");
    let source = lib.source(u64::MAX);
    let day = source.day("2026-10-04").unwrap();
    assert_eq!((day.frame_count, day.source), (2, Source::Screenshots));
    // Asked again with nothing changed: the same answer, from the kept plan.
    assert_eq!(source.frame("2026-10-04", 1).unwrap().bytes, b"ten");

    // The converter publishes 09:00 as video, then deletes its screenshot.
    std::thread::sleep(std::time::Duration::from_millis(20));
    make_video(&root.join("2026-10-04--09-00-00--hourly.mov"), 3, 0);
    fs::remove_file(day_dir.join("00001.png")).unwrap();

    let day = source.day("2026-10-04").unwrap();
    assert_eq!((day.frame_count, day.source), (4, Source::Mixed));
    assert_eq!(source.frame("2026-10-04", 3).unwrap().bytes, b"ten");
}

#[test]
fn says_where_ranges_of_a_day_are_stored_and_finds_frames_by_time() {
    let lib = Library::new();
    let root = lib.root.path();
    let day_dir = root.join("2026-10-04");
    fs::create_dir(&day_dir).unwrap();
    make_video(&root.join("2026-10-04--09-00-00--hourly.mov"), 4, 0);
    write_shot(&day_dir, "07201.png", b"a", "2026-10-04 10:00:00");
    write_shot(&day_dir, "07202.png", b"b", "2026-10-04 10:00:01");
    write_shot(&day_dir, "07203.png", b"c", "2026-10-04 10:00:02");
    let source = lib.source(u64::MAX);

    let clips = source
        .clips("2026-10-04", &[FrameRange { start: 1, end: 3 }, FrameRange { start: 3, end: 6 }, FrameRange { start: 6, end: 99 }])
        .unwrap();
    assert_eq!(
        clips,
        vec![
            Clip::Video { path: root.join("2026-10-04--09-00-00--hourly.mov"), first: 1, count: 2, frames: 4, fps: 15.0 },
            Clip::Video { path: root.join("2026-10-04--09-00-00--hourly.mov"), first: 3, count: 1, frames: 4, fps: 15.0 },
            Clip::Screenshots { index: 4, paths: vec![day_dir.join("07201.png"), day_dir.join("07202.png")] },
            Clip::Screenshots { index: 6, paths: vec![day_dir.join("07203.png")] },
        ]
    );

    let at = |time: &str| {
        let time = chrono::NaiveDateTime::parse_from_str(time, "%Y-%m-%d %H:%M:%S").unwrap();
        source.index_at_time("2026-10-04", time).unwrap()
    };
    // The video's frames are estimated at one a second from 09:00:00.
    assert_eq!(at("2026-10-04 00:00:00"), Some(0));
    assert_eq!(at("2026-10-04 09:00:02"), Some(2));
    assert_eq!(at("2026-10-04 09:30:00"), Some(4));
    assert_eq!(at("2026-10-04 10:00:01"), Some(5));
    assert_eq!(at("2026-10-04 23:00:00"), Some(7));
}
