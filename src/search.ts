import { invoke } from "@tauri-apps/api/core";

/** A line of text OCR read, normalized to the frame, origin top-left. */
export type LineBox = {
  x: number;
  y: number;
  width: number;
  height: number;
};

/** Mirrors `DayMatch` in Rust: one OCR'd frame of the day whose text matched. */
export type DayMatch = {
  index: number;
  /** One past the last frame this OCR'd frame's text stands for. */
  endIndex: number;
  /** The OCR'd frame's number, for `getMatchLines`. */
  frame: number;
};

/** Mirrors `DayCount` in Rust. */
export type DayCount = {
  day: string;
  count: number;
};

/**
 * A stretch of the day where the text stayed on screen: back-to-back matches
 * merged, so stepping through matches doesn't stop on every frame where some
 * other part of the screen changed.
 */
export type Stop = {
  index: number;
  endIndex: number;
};

export function searchDay(date: string, query: string): Promise<Array<DayMatch>> {
  return invoke<Array<DayMatch>>("search_ocr_day", { date, query });
}

export function countMatches(query: string): Promise<Array<DayCount>> {
  return invoke<Array<DayCount>>("count_ocr_matches", { query });
}

/** The lines of OCR'd frame `frame` of `date` holding a word of `query`. */
export function getMatchLines(
  date: string,
  frame: number,
  query: string,
): Promise<Array<LineBox>> {
  return invoke<Array<LineBox>>("get_match_lines", { date, frame, query });
}

/** Changes whenever OCR has recorded something a search could find. */
export function getOcrVersion(): Promise<string> {
  return invoke<string>("get_ocr_version");
}

/** `matches` (in index order) merged into the stretches they cover. */
export function toStops(matches: Array<DayMatch>): Array<Stop> {
  const stops: Array<Stop> = [];
  for (const match of matches) {
    const last = stops[stops.length - 1];
    if (last && match.index <= last.endIndex) {
      last.endIndex = Math.max(last.endIndex, match.endIndex);
    } else {
      stops.push({ index: match.index, endIndex: match.endIndex });
    }
  }
  return stops;
}

/** Position in `ranges` of the one covering frame `index`, or -1. */
export function rangeAt(ranges: Array<Stop>, index: number): number {
  return ranges.findIndex((range) => range.index <= index && index < range.endIndex);
}

/** The stop after frame `index`, or null after the last. */
export function stopAfter(stops: Array<Stop>, index: number): Stop | null {
  return stops.find((stop) => stop.index > index) ?? null;
}

/**
 * The stop before the one frame `index` is in (or before `index`, if it is in
 * none), or null before the first.
 */
export function stopBefore(stops: Array<Stop>, index: number): Stop | null {
  const current = rangeAt(stops, index);
  const from = current === -1 ? index : stops[current].index;
  return stops.filter((stop) => stop.index < from).at(-1) ?? null;
}

/** `stopAfter`, wrapping round to the first. */
export function nextStop(stops: Array<Stop>, index: number): Stop | null {
  return stopAfter(stops, index) ?? stops[0] ?? null;
}

/** `stopBefore`, wrapping round to the last. */
export function previousStop(stops: Array<Stop>, index: number): Stop | null {
  return stopBefore(stops, index) ?? stops.at(-1) ?? null;
}

/**
 * The closest day with matches after `day` (`direction` 1) or before it (-1),
 * or null if there is none. `counts` runs newest first, as `countMatches`
 * returns it.
 */
export function neighbouringDay(counts: Array<DayCount>, day: string, direction: 1 | -1): string | null {
  const found =
    direction === 1 ? counts.findLast((c) => c.day > day) : counts.find((c) => c.day < day);
  return found?.day ?? null;
}
