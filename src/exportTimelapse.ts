import { invoke } from "@tauri-apps/api/core";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";

/** An app on the days of a span. Mirrors `ExportApp` in Rust. */
export type ExportApp = {
  name: string;
  /** About how many frames (seconds) it was in front for. */
  frames: number;
};

/** Mirrors `ExportStatus` in Rust. */
export type ExportStatus = {
  state: "planning" | "encoding" | "done" | "failed" | "cancelled";
  /** Days planned, or frames encoded. */
  done: number;
  total: number;
  output: string;
  error: string | null;
  /** Source files that could not be read and were left out. */
  skipped: number;
};

/** What to export. Mirrors `ExportRequest` in Rust. */
export type ExportRequest = {
  /** `YYYY-MM-DDTHH:MM`, local. */
  start: string;
  /** Exclusive. */
  end: string;
  /** Empty for every app. */
  apps: Array<string>;
  /** Keep every `step`-th frame. A Resolve timeline keeps them all. */
  step: number;
  output: string;
  format: ExportFormat;
};

/**
 * One video, or a DaVinci Resolve timeline (FCP 7 XML) that uses the
 * library's videos where they are. Mirrors `ExportFormat` in Rust.
 */
export type ExportFormat = "video" | "resolve";

export const FORMATS: Array<{ value: ExportFormat; label: string }> = [
  { value: "video", label: "Video" },
  { value: "resolve", label: "DaVinci Resolve timeline" },
];

/** Frames per second of an exported video, as of the converter's. */
export const EXPORT_FPS = 15;

/** How much time each second of the exported video covers, by frame step. */
export const SPEEDS: Array<{ value: number; label: string }> = [
  { value: 1, label: "15 s" },
  { value: 4, label: "1 min" },
  { value: 8, label: "2 min" },
  { value: 20, label: "5 min" },
  { value: 60, label: "15 min" },
];

export function getExportApps(start: string, end: string): Promise<Array<ExportApp>> {
  return invoke<Array<ExportApp>>("get_export_apps", { start, end });
}

/** Ask where to save the export; null if cancelled. */
export function chooseExportFile(name: string, format: ExportFormat): Promise<string | null> {
  return invoke<string | null>("choose_export_file", { name, timeline: format === "resolve" });
}

export function startExport(request: ExportRequest): Promise<void> {
  return invoke<void>("start_export", { request });
}

export function cancelExport(): Promise<void> {
  return invoke<void>("cancel_export");
}

/** The running export's status, or the last one's; null if none ran yet. */
export function getExportStatus(): Promise<ExportStatus | null> {
  return invoke<ExportStatus | null>("get_export_status");
}

export function onExportProgress(handler: (status: ExportStatus) => void): Promise<UnlistenFn> {
  return listen<ExportStatus>("export-progress", (event) => handler(event.payload));
}

/** The menu's File → Export Timelapse… (⌘E). */
export function onOpenExport(handler: (payload: null) => void): Promise<UnlistenFn> {
  return listen<null>("export-open", () => handler(null));
}

export function isRunning(status: ExportStatus | null): boolean {
  return status?.state === "planning" || status?.state === "encoding";
}

/** The ended export the dialog last showed, so it is told once how one ended. */
let seenEnd = "";

/** Note that the dialog has shown how `status`'s export ended. */
export function markEndSeen(status: ExportStatus | null): void {
  if (status !== null && (status.state === "done" || status.state === "failed")) seenEnd = JSON.stringify(status);
}

/** Whether `status` says how an export ended and the dialog hasn't shown it, as when it ended while the dialog was closed. */
export function isUnseenEnd(status: ExportStatus | null): boolean {
  return status !== null && (status.state === "done" || status.state === "failed") && JSON.stringify(status) !== seenEnd;
}

/** `date` as a `datetime-local` value, to the minute. */
export function toLocalInput(date: Date): string {
  const pad = (n: number): string => String(n).padStart(2, "0");
  return `${date.getFullYear()}-${pad(date.getMonth() + 1)}-${pad(date.getDate())}T${pad(date.getHours())}:${pad(date.getMinutes())}`;
}

export type RangePreset = "today" | "week" | "month" | "year" | "all";

export const PRESETS: Array<{ value: RangePreset; label: string }> = [
  { value: "today", label: "Today" },
  { value: "week", label: "7 days" },
  { value: "month", label: "This month" },
  { value: "year", label: "This year" },
  { value: "all", label: "All" },
];

/**
 * The span a preset stands for, from a midnight up to now (rounded up to
 * the next minute, as the end is exclusive).
 * `firstDay` (`YYYY-MM-DD`) is where "All" starts.
 */
export function presetRange(
  preset: RangePreset,
  now: Date,
  firstDay: string | null,
): { start: string; end: string } {
  const midnight = (year: number, month: number, day: number): Date => new Date(year, month, day);
  const [y, m, d] = [now.getFullYear(), now.getMonth(), now.getDate()];
  const end = new Date(y, m, d, now.getHours(), now.getMinutes() + 1);
  let start: Date;
  switch (preset) {
    case "today":
      start = midnight(y, m, d);
      break;
    case "week":
      start = midnight(y, m, d - 6);
      break;
    case "month":
      start = midnight(y, m, 1);
      break;
    case "year":
      start = midnight(y, 0, 1);
      break;
    case "all": {
      const [fy, fm, fd] = (firstDay ?? "").split("-").map(Number);
      start = firstDay ? midnight(fy, fm - 1, fd) : midnight(y, m, d);
      break;
    }
  }
  return { start: toLocalInput(start), end: toLocalInput(end) };
}

/** "Blender 2026-01-01 to 2026-12-17.mov", for the save dialog. */
export function suggestedName(apps: Array<string>, start: string, end: string, format: ExportFormat = "video"): string {
  const what = apps.length === 0 ? "Timelapse" : apps.length === 1 ? apps[0] : `${apps[0]} and ${apps.length - 1} more`;
  const from = start.slice(0, 10);
  // The end is exclusive: a span ending at midnight ends the day before.
  const last = end.slice(11) === "00:00" ? previousDay(end.slice(0, 10)) : end.slice(0, 10);
  const days = from === last ? from : `${from} to ${last}`;
  return `${what} ${days}.${format === "resolve" ? "xml" : "mov"}`.replace(/[/:]/g, "-");
}

function previousDay(day: string): string {
  const [y, m, d] = day.split("-").map(Number);
  return toLocalInput(new Date(y, m - 1, d - 1)).slice(0, 10);
}

/** "1h 05m", "12m 30s", "40s". */
export function formatLength(seconds: number): string {
  const s = Math.round(seconds);
  if (s < 60) return `${s}s`;
  const minutes = Math.floor(s / 60);
  if (minutes < 60) return `${minutes}m ${String(s % 60).padStart(2, "0")}s`;
  return `${Math.floor(minutes / 60)}h ${String(minutes % 60).padStart(2, "0")}m`;
}

/** About how long a video of `frames` captures is at frame step `step`. */
export function videoSeconds(frames: number, step: number): number {
  return Math.ceil(frames / step) / EXPORT_FPS;
}
