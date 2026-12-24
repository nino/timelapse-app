import React from "react";

import { preloadFrame } from "../frames";
import { searchDay, toStops } from "../search";
import { useLatestLoad } from "./useLatestLoad";

/**
 * Get `date`'s first or last match of `query` ready to show, for a viewer
 * that may jump there next. Null for `date` starts nothing, but lets what
 * was started finish. Each target is only prepared once, however often it
 * comes and goes.
 */
export function usePreloadedMatch(date: string | null, query: string, end: "first" | "last"): void {
  const latest = React.useRef("");
  const load = React.useCallback(async (): Promise<void> => {
    if (date === null) return;
    const target = JSON.stringify([date, query]);
    if (latest.current === target) return;
    latest.current = target;
    try {
      const stops = toStops(await searchDay(date, query));
      const stop = end === "first" ? stops[0] : stops.at(-1);
      if (stop && latest.current === target) await preloadFrame(date, stop.index);
    } catch (error) {
      // The jump still works, only slower.
      console.warn("Could not preload the next match:", error);
    }
  }, [date, query, end]);
  useLatestLoad(load);
}
