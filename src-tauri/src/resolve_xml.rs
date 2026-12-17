//! An editing timeline for DaVinci Resolve, as Final Cut Pro 7 XML
//! (`xmeml` version 5), which Resolve imports with File → Import →
//! Timeline. Each clip points at a stretch of a video file where it already
//! is, so nothing has to be encoded for frames kept as video; the export
//! encodes only screenshots into a video beside the XML first (`export.rs`).
//!
//! The timeline runs at the library's 15 fps, one frame per capture, and has
//! a marker named after each day where that day starts. Speed changes are
//! left to the editor; a video at another rate is encoded with the
//! screenshots instead (`export::encoded_for_resolve`), so every clip here
//! is at the timeline's rate.

use std::fmt::Write;
use std::path::Path;

/// Frames per second of the timeline.
pub const TIMEBASE: usize = 15;

/// One stretch of a source file on the timeline.
#[derive(Debug, Clone, PartialEq)]
pub struct TimelineClip<'a> {
    pub path: &'a Path,
    /// Frames in the whole file.
    pub file_frames: usize,
    /// The file's frame rate, rounded for the XML's integer timebase.
    pub fps: f64,
    /// First frame of the file used.
    pub first: usize,
    pub count: usize,
    /// The day (`YYYY-MM-DD`) the frames are from.
    pub day: &'a str,
}

/// The whole XML document for a timeline named `name` holding `clips`
/// back to back, in order.
pub fn timeline(name: &str, width: usize, height: usize, clips: &[TimelineClip]) -> String {
    let duration: usize = clips.iter().map(|clip| clip.count).sum();
    let rate = |fps: usize| format!("<rate><timebase>{fps}</timebase><ntsc>FALSE</ntsc></rate>");
    let mut xml = String::new();
    xml.push_str("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!DOCTYPE xmeml>\n<xmeml version=\"5\">\n");
    let _ = writeln!(xml, "<sequence id=\"sequence-1\">\n<name>{}</name>", escape(name));
    let _ = writeln!(xml, "<duration>{duration}</duration>\n{}", rate(TIMEBASE));
    xml.push_str("<timecode><string>00:00:00:00</string><frame>0</frame><displayformat>NDF</displayformat>");
    let _ = writeln!(xml, "{}</timecode>", rate(TIMEBASE));
    xml.push_str("<media>\n<video>\n<format><samplecharacteristics>");
    let _ = writeln!(
        xml,
        "{}<width>{width}</width><height>{height}</height><pixelaspectratio>square</pixelaspectratio></samplecharacteristics></format>",
        rate(TIMEBASE)
    );
    xml.push_str("<track>\n");

    // Each file is described in full the first time, then referred to by id.
    let mut files: Vec<&Path> = Vec::new();
    let mut markers = String::new();
    let mut last_day = "";
    let mut start = 0;
    for (i, clip) in clips.iter().enumerate() {
        let fps = (clip.fps.round() as usize).max(1);
        let end = start + clip.count;
        let file_name = clip.path.file_name().unwrap_or_default().to_string_lossy();
        let _ = writeln!(xml, "<clipitem id=\"clipitem-{}\">", i + 1);
        let _ = writeln!(xml, "<name>{}</name>", escape(&file_name));
        let _ = writeln!(xml, "<enabled>TRUE</enabled><duration>{}</duration>{}", clip.file_frames, rate(fps));
        let _ = writeln!(
            xml,
            "<start>{start}</start><end>{end}</end><in>{}</in><out>{}</out>",
            clip.first,
            clip.first + clip.count
        );
        match files.iter().position(|path| *path == clip.path) {
            Some(n) => {
                let _ = writeln!(xml, "<file id=\"file-{}\"/>", n + 1);
            }
            None => {
                files.push(clip.path);
                let _ = writeln!(xml, "<file id=\"file-{}\">", files.len());
                let _ = writeln!(xml, "<name>{}</name>", escape(&file_name));
                let _ = writeln!(xml, "<pathurl>{}</pathurl>", file_url(clip.path));
                let _ = writeln!(xml, "{}<duration>{}</duration>", rate(fps), clip.file_frames);
                xml.push_str("<media><video></video></media>\n</file>\n");
            }
        }
        xml.push_str("</clipitem>\n");
        if clip.day != last_day {
            let _ = writeln!(
                markers,
                "<marker><name>{}</name><comment></comment><in>{start}</in><out>-1</out></marker>",
                escape(clip.day)
            );
            last_day = clip.day;
        }
        start = end;
    }
    xml.push_str("</track>\n</video>\n</media>\n");
    xml.push_str(&markers);
    xml.push_str("</sequence>\n</xmeml>\n");
    xml
}

/// `file://localhost/…` for an absolute path, percent-encoded like
/// Resolve's own exports.
fn file_url(path: &Path) -> String {
    let mut url = String::from("file://localhost");
    for byte in path.to_string_lossy().bytes() {
        if byte.is_ascii_alphanumeric() || b"/-_.~".contains(&byte) {
            url.push(byte as char);
        } else {
            let _ = write!(url, "%{byte:02X}");
        }
    }
    url
}

fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lays_clips_back_to_back_and_describes_each_file_once() {
        let hour = Path::new("/Users/me/Timelapse/2026-10-04--09-00-00--hourly.mov");
        let shots = Path::new("/Users/me/Movies/Blender & co media/screenshots.mov");
        let clips = [
            TimelineClip { path: hour, file_frames: 3600, fps: 15.0, first: 100, count: 50, day: "2026-10-04" },
            TimelineClip { path: shots, file_frames: 30, fps: 15.0, first: 0, count: 20, day: "2026-10-04" },
            TimelineClip { path: hour, file_frames: 3600, fps: 15.0, first: 900, count: 10, day: "2026-10-04" },
            TimelineClip { path: shots, file_frames: 30, fps: 15.0, first: 20, count: 10, day: "2026-10-05" },
        ];
        let xml = timeline("Blender <2026>", 1800, 1124, &clips);

        assert!(xml.contains("<name>Blender &lt;2026&gt;</name>"));
        assert!(xml.contains("<sequence id=\"sequence-1\">\n<name>Blender &lt;2026&gt;</name>\n<duration>90</duration>"));
        assert!(xml.contains("<start>0</start><end>50</end><in>100</in><out>150</out>"));
        assert!(xml.contains("<start>50</start><end>70</end><in>0</in><out>20</out>"));
        assert!(xml.contains("<start>70</start><end>80</end><in>900</in><out>910</out>"));
        assert!(xml.contains("<start>80</start><end>90</end><in>20</in><out>30</out>"));
        assert_eq!(xml.matches("<pathurl>").count(), 2);
        assert!(xml.contains("<file id=\"file-1\"/>"));
        assert!(xml.contains("<file id=\"file-2\"/>"));
        assert!(xml.contains("<pathurl>file://localhost/Users/me/Movies/Blender%20%26%20co%20media/screenshots.mov</pathurl>"));
        assert!(xml.contains("<marker><name>2026-10-04</name><comment></comment><in>0</in>"));
        assert!(xml.contains("<marker><name>2026-10-05</name><comment></comment><in>80</in>"));
        assert_eq!(xml.matches("<clipitem ").count(), xml.matches("</clipitem>").count());
    }
}
