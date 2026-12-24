import { invoke } from "@tauri-apps/api/core";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";

/** What the frame source knows about one day. Mirrors `DaySummary` in Rust. */
export type Day = {
  date: string;
  frameCount: number;
  /** Where the frames come from. Informational only: fetching is the same either way. */
  source: "screenshots" | "video" | "mixed" | "empty";
};

/** Mirrors `FrameTime` in Rust. */
export type FrameTime = {
  /** ISO 8601; naive (local) when estimated. */
  localTime: string;
  /** False when estimated from a video's start time. */
  exact: boolean;
};

/** Day-wide frame indices `start..end` (end exclusive). Mirrors `FrameRange` in Rust. */
export type FrameRange = {
  start: number;
  end: number;
};

/** Whether some of `day`'s frames come from video. */
export function hasVideo(day: Day | null): boolean {
  return day?.source === "video" || day?.source === "mixed";
}

export function listDays(): Promise<Array<string>> {
  return invoke<Array<string>>("list_days");
}

export function getDay(date: string): Promise<Day> {
  return invoke<Day>("get_day", { date });
}

/** How far one job has got with a day. Mirrors `Stage` in Rust. */
export type Stage = "todo" | "partial" | "done";

/** How far OCR and video conversion have got with a day. Mirrors `DayStatus` in Rust. */
export type DayStatus = {
  date: string;
  ocr: Stage;
  video: Stage;
};

/** Every day's `DayStatus`, oldest first. */
export function getDayStatuses(): Promise<Array<DayStatus>> {
  return invoke<Array<DayStatus>>("get_day_statuses");
}

export function getFrameTime(
  date: string,
  index: number,
): Promise<FrameTime | null> {
  return invoke<FrameTime | null>("get_frame_time", { date, index });
}

/**
 * Get frame `index` of `date` ready in the frame source, so that loading its
 * `frameUrl` is quick, without moving read-ahead away from the frame on screen.
 */
export function preloadFrame(date: string, index: number): Promise<void> {
  return invoke<void>("preload_frame", { date, index });
}

/** Mirrors `PendingFrames` in Rust. */
export type PendingFrames = {
  /** The day's frame count when the ranges were found. */
  frameCount: number;
  /** Stretches with neither decoded frames nor full previews. */
  ranges: Array<FrameRange>;
  /**
   * Stretches with no decoded frames, previews or not. Frames outside them
   * come back without a decode, so they can be asked for mid-drag.
   */
  undecoded: Array<FrameRange>;
};

/** The stretches of `date` that still have to be decoded from video. */
export function getPendingFrames(date: string): Promise<PendingFrames> {
  return invoke<PendingFrames>("get_pending_frames", { date });
}

/** A stretch of a day one video holds frame for frame. Mirrors `VideoSpan` in Rust. */
export type VideoSpan = {
  /** Day-wide index of the video's first frame. */
  start: number;
  /** Exclusive. */
  end: number;
  /** The video's file name in the library root. */
  file: string;
  fps: number;
};

/** Mirrors `DayVideos` in Rust. */
export type DayVideos = {
  /** The day's frame count when the spans were found. */
  frameCount: number;
  spans: Array<VideoSpan>;
};

/** The stretches of `date` served from video, for the beta video player. */
export function getDayVideos(date: string): Promise<DayVideos> {
  return invoke<DayVideos>("get_day_videos", { date });
}

/**
 * Calls `handler` with a day's date whenever the frame source has decoded a
 * stretch of it ahead of the viewer, without being asked for a frame there.
 */
export function onFramesDecoded(handler: (date: string) => void): Promise<UnlistenFn> {
  return listen<string>("frames-decoded", (event) => handler(event.payload));
}

/** Calls `handler` with a day's date whenever previews of one of its videos are built. */
export function onPreviewsBuilt(handler: (date: string) => void): Promise<UnlistenFn> {
  return listen<string>("previews-built", (event) => handler(event.payload));
}

/**
 * URL of frame `index` of `date`, served by the `frames` protocol registered in
 * `src-tauri/src/lib.rs`. Usable directly as an `<img src>`.
 *
 * Custom protocols are `frames://localhost/…` on macOS and Linux but
 * `http://frames.localhost/…` on Windows.
 */
export function frameUrl(date: string, index: number): string {
  return `${framesBase()}/${date}/${index}`;
}

/** Where the `frames` protocol is served; see `frameUrl`. */
export function framesBase(): string {
  return protocolBase("frames");
}

/** Where the app's custom protocol `name` is served on this platform. */
function protocolBase(name: string): string {
  return navigator.userAgent.includes("Windows") ? `http://${name}.localhost` : `${name}://localhost`;
}

/**
 * URL of a library video, served with byte ranges by the `videos` protocol
 * registered in `src-tauri/src/lib.rs`. Usable directly as a `<video src>`.
 */
export function videoUrl(file: string): string {
  return `${protocolBase("videos")}/${encodeURIComponent(file)}`;
}
