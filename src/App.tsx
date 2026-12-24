import React from "react";

import "./App.css";
import { AppPicker } from "./AppPicker";
import { nextInRanges } from "./apps";
import { DayPicker } from "./DayPicker";
import { ExportDialog } from "./ExportDialog";
import { onOpenExport } from "./exportTimelapse";
import { frameUrl, getFrameTime, type FrameRange, type FrameTime, type VideoSpan } from "./frames";
import { useDayApps } from "./hooks/useDayApps";
import { useDayVideos } from "./hooks/useDayVideos";
import { useDayPreviews } from "./hooks/useDayPreviews";
import { useDebounced } from "./hooks/useDebounced";
import { useEventListener } from "./hooks/useEventListener";
import { useGatedImage } from "./hooks/useGatedImage";
import { useInstalledUpdate } from "./hooks/useInstalledUpdate";
import { useLatestLoad } from "./hooks/useLatestLoad";
import { useDay, useDays } from "./hooks/useLibrary";
import {
  useDayMatches,
  useMatchCounts,
  useMatchLines,
  useOcrVersion,
} from "./hooks/useOcrSearch";
import { inRanges, usePendingFrames } from "./hooks/usePendingFrames";
import { usePlayback } from "./hooks/usePlayback";
import { usePreloadedMatch } from "./hooks/usePreloadedMatch";
import { useSettings } from "./hooks/useSettings";
import { useTauriEvent } from "./hooks/useTauriEvent";
import { useTimeout } from "./hooks/useTimeout";
import { OtherDays } from "./OtherDays";
import { PendingStretches } from "./PendingStretches";
import { AppMarks, MatchMarks } from "./ScrubberMarks";
import {
  neighbouringDay,
  nextStop,
  previousStop,
  rangeAt,
  stopAfter,
  stopBefore,
  toStops,
  type DayMatch,
  type Stop,
} from "./search";
import { savedPlaybackSpeed, savePlaybackSpeed, SpeedPicker, type PlaybackSpeed } from "./SpeedPicker";
import { fieldFrame, focusRing, segmentButton } from "./ui";
import { relaunchIntoUpdate } from "./updates";
import { VideoFrame } from "./VideoFrame";
import { setViewerPosition, type ViewerPosition } from "./viewerPosition";

// Frames are captured at this size; used until the first one has loaded.
const DEFAULT_FRAME_SIZE = { width: 1800, height: 1124 };
// How long the viewer must stay on a frame before it is remembered for the
// next launch, so a scrub doesn't save every frame it passes.
const SAVE_POSITION_DELAY_MS = 500;
// How long the scrubber must stay on a frame while dragged before the exact
// frame is asked for; until then a preview stands in for it.
const DRAG_PAUSE_MS = 150;

export function App({
  initialPosition,
}: {
  /** What the viewer showed when the app last quit. */
  initialPosition?: ViewerPosition;
}): React.ReactNode {
  const { days, daysError } = useDays();
  const [selectedDay, setSelectedDay] = React.useState<string | null>(null);
  const { day, dayError } = useDay(selectedDay);
  const frameCount = day?.frameCount ?? 0;
  // Where the viewer is in the selected day. `index: null` means "the newest
  // frame", so the view follows new captures for free and stops following
  // the moment the user scrubs back. A position recorded for another day
  // counts as null, which is what makes opening a day land on its last frame
  // without ever requesting frame 0 first.
  const [position, setPosition] = React.useState<{
    day: string | null;
    index: number | null;
  }>({ day: initialPosition?.day ?? null, index: initialPosition?.index ?? null });
  const followsLiveEdge = position.day !== selectedDay || position.index === null;
  const currentIndex = followsLiveEdge
    ? Math.max(frameCount - 1, 0)
    : Math.min(position.index ?? 0, Math.max(frameCount - 1, 0));
  // A day picked from the "Also on" list opens on its first match once that
  // day's matches have loaded; stepping back into a day opens it on its last.
  const [pendingJump, setPendingJump] = React.useState<{ day: string; to: "first" | "last" } | null>(null);
  const goTo = React.useCallback(
    (index: number): void => {
      // Moving by hand while a jump waits for its matches calls it off: the
      // frame moved to shows, and isn't left again when they arrive.
      setPendingJump(null);
      setPosition({ day: selectedDay, index: index >= frameCount - 1 ? null : index });
    },
    [selectedDay, frameCount],
  );
  const [frameTime, setFrameTime] = React.useState<FrameTime | null>(null);

  // Find bar: what is typed, and the (debounced) query actually searched.
  const [typed, setTyped] = React.useState("");
  const query = useDebounced(typed.trim(), 150);
  const ocrVersion = useOcrVersion();
  const { matches, matchesError } = useDayMatches(selectedDay, query, ocrVersion);
  const stops = React.useMemo(() => toStops(matches ?? []), [matches]);
  const { counts, countsLoading } = useMatchCounts(query, ocrVersion);
  const findInput = React.useRef<HTMLInputElement>(null);
  const installedUpdate = useInstalledUpdate();
  // File → Export Timelapse… (⌘E) opens the export dialog.
  const [exporting, setExporting] = React.useState(false);
  useTauriEvent(onOpenExport, () => setExporting(true), "the export menu item");

  // App filter: playback keeps to the stretches where this app was in front.
  // It stays picked across days.
  const [appFilter, setAppFilter] = React.useState<string | null>(null);
  const dayApps = useDayApps(selectedDay, frameCount, ocrVersion, appFilter !== null);
  const appRanges = React.useMemo(
    (): Array<FrameRange> | null =>
      appFilter === null
        ? null
        : (dayApps?.apps.find((app) => app.name === appFilter)?.ranges ?? []),
    [appFilter, dayApps],
  );

  // Today's day name. Recomputed whenever the day list changes so the
  // "(Today)" label moves over at midnight instead of sticking to launch day.
  // Local date, to match `create_day_dir_if_needed` in Rust.
  const today = React.useMemo(
    // oxlint-disable-next-line react/purity -- reading the clock is the point (see above)
    () => localDateFolder(new Date()),
    // eslint-disable-next-line react-hooks/exhaustive-deps
    [days],
  );
  const newestDay = days.length > 0 ? days[days.length - 1] : null;

  // Open the day the app showed when it last quit, or the newest day (today,
  // while capturing) if that day is gone or there was none. Nothing sets the
  // selection back to null, so this happens once.
  if (selectedDay === null && newestDay !== null) {
    const restored = initialPosition?.day ?? null;
    setSelectedDay(restored !== null && days.includes(restored) ? restored : newestDay);
  }

  // Remember what is on screen for the next launch, once the viewer has
  // stayed put for a moment. Following the newest day's live edge is saved as
  // such, so the next launch follows whatever day is newest by then.
  const savedDay = selectedDay !== null && !(followsLiveEdge && selectedDay === newestDay)
    ? selectedDay
    : null;
  const savedIndex = followsLiveEdge ? null : currentIndex;
  // Until the selected day has loaded, `currentIndex` is a placeholder 0.
  const positionKnown = selectedDay !== null && frameCount > 0;
  useTimeout(
    () => {
      setViewerPosition({ day: savedDay, index: savedIndex }).catch((error: unknown) => {
        console.error("Could not save the viewer position:", error);
      });
    },
    positionKnown ? SAVE_POSITION_DELAY_MS : null,
    `${savedDay}/${savedIndex}`,
  );

  // Roll over to the new day at midnight, but only for someone who was
  // watching the live edge of the previous newest day.
  const [previousNewestDay, setPreviousNewestDay] = React.useState(newestDay);
  if (newestDay !== previousNewestDay) {
    setPreviousNewestDay(newestDay);
    if (previousNewestDay && newestDay && selectedDay === previousNewestDay && followsLiveEdge) {
      setSelectedDay(newestDay);
    }
  }

  if (pendingJump !== null) {
    if (pendingJump.day !== selectedDay) {
      // Left for another day before its matches arrived: forget the jump.
      setPendingJump(null);
    } else if (day !== null && (matches !== null || matchesError !== null)) {
      setPendingJump(null);
      const stop = pendingJump.to === "first" ? stops[0] : stops.at(-1);
      if (stop) goTo(stop.index);
    }
  }
  const openAtMatch = (date: string, to: "first" | "last"): void => {
    setSelectedDay(date);
    setPendingJump({ day: date, to });
  };

  const stepToMatch = React.useCallback(
    (direction: 1 | -1): void => {
      const stop =
        direction === 1 ? nextStop(stops, currentIndex) : previousStop(stops, currentIndex);
      if (stop) goTo(stop.index);
    },
    [stops, currentIndex, goTo],
  );

  // Until the day and its matches have loaded, there is no telling whether it
  // has more; leaving for another day now would skip them. And until the
  // counts have caught up with what is typed, they may name a day that only
  // the previous search was found on.
  const searchLoading =
    day === null ||
    (matches === null && matchesError === null) ||
    countsLoading ||
    typed.trim() !== query;

  // The same across days: past the day's last match comes the first one of
  // the next day that has any. It doesn't wrap round, so the ends show that
  // every match has been seen.
  const acrossDays = (direction: 1 | -1): (() => void) | null => {
    if (selectedDay === null) return null;
    const stop = direction === 1 ? stopAfter(stops, currentIndex) : stopBefore(stops, currentIndex);
    if (stop) return () => goTo(stop.index);
    // Waiting does nothing rather than being null, because a button disabled
    // for a moment loses keyboard focus.
    if (searchLoading) return ignore;
    const date = neighbouringDay(counts, selectedDay, direction);
    if (date === null) return null;
    return () => openAtMatch(date, direction === 1 ? "first" : "last");
  };
  const previousAcrossDays = acrossDays(-1);
  const nextAcrossDays = acrossDays(1);

  // ⌘F / Ctrl+F jumps to the find bar.
  useEventListener("keydown", (e) => {
    if (exporting || e.key.toLowerCase() !== "f" || !(e.metaKey || e.ctrlKey)) return;
    e.preventDefault();
    findInput.current?.focus();
    findInput.current?.select();
  });

  // Keyboard: ←/→ by 1, Shift by 10, Option by 100; ⌘←/⌘→ (Ctrl elsewhere)
  // to the previous/next day.
  useEventListener("keydown", (e) => {
    if (e.key !== "ArrowLeft" && e.key !== "ArrowRight") return;
    // The export dialog covers the viewer and keeps its keys.
    if (exporting) return;
    // An open dropdown keeps its keys; a closed one, which ignores ←/→,
    // passes them on. ⌘←/⌘→ always change the day.
    const inOpenList = e.target instanceof Element && e.target.closest('[role="listbox"]');
    if (inOpenList && !(e.metaKey || e.ctrlKey)) return;
    // In the find bar they move the caret.
    if (e.target instanceof HTMLInputElement && e.target.type !== "range") return;
    const direction = e.key === "ArrowLeft" ? -1 : 1;
    if (e.metaKey || e.ctrlKey) {
      e.preventDefault();
      // `days` runs oldest to newest.
      const at = selectedDay === null ? -1 : days.indexOf(selectedDay);
      const next = at === -1 ? undefined : days[at + direction];
      if (next !== undefined) setSelectedDay(next);
      return;
    }
    if (frameCount === 0) return;
    // Also stops a focused slider from taking its own 1-frame step on top.
    e.preventDefault();
    const step = e.altKey ? 100 : e.shiftKey ? 10 : 1;
    goTo(Math.min(frameCount - 1, Math.max(0, currentIndex + direction * step)));
  });

  // While the scrubber is dragged over video that isn't decoded yet, a small
  // preview of the nearest second is shown at once, and the exact frame is
  // only asked for once the drag pauses on a frame for DRAG_PAUSE_MS. So
  // dragging never waits on a decode, and doesn't queue one per stretch it
  // passes. The preview stays up after the drag ends until the exact frame
  // has loaded. Where the video is decoded already (read-ahead decodes
  // around wherever the viewer has asked for a frame), exact frames cost
  // no more than screenshots, so the drag shows them as it does screenshots.
  const previews = useDayPreviews(day);
  const settings = useSettings();
  const videoPlayer = settings?.videoPlayerBeta === true;
  const [pointerDown, setPointerDown] = React.useState(false);
  const [scrubbing, setScrubbing] = React.useState(false);
  const [restingIndex, setRestingIndex] = React.useState<number | null>(null);
  useTimeout(
    () => setRestingIndex(currentIndex),
    pointerDown ? DRAG_PAUSE_MS : null,
    `${selectedDay}/${currentIndex}`,
  );
  useEventListener("pointerup", () => setPointerDown(false));
  useEventListener("pointercancel", () => setPointerDown(false));
  // A release outside the window may never arrive as a pointerup; left set,
  // every later move would hold back the exact frame.
  useEventListener("blur", () => setPointerDown(false));
  const previewSrc = scrubbing ? (previews?.at(currentIndex) ?? null) : null;
  const moving = pointerDown && restingIndex !== currentIndex;
  // Stretches still to be decoded from video are drawn paler on the scrubber.
  // The video player needs nothing decoded, and screenshots never do.
  const pendingFrames = usePendingFrames(videoPlayer ? null : day);
  // Not known yet counts as not decoded.
  const decoded = pendingFrames !== null && !inRanges(pendingFrames.undecoded, currentIndex);
  const previewStandsIn = previewSrc !== null && !decoded;

  const wantedSrc =
    selectedDay && frameCount > 0 ? frameUrl(selectedDay, currentIndex) : null;

  // Beta: hours kept as video are shown by seeking a <video> of the hour
  // (`VideoFrame`) instead of asking the frame source to decode them. A video
  // the page can't play falls back to decoded frames.
  const dayVideos = useDayVideos(videoPlayer ? day : null);
  const [failedVideos, setFailedVideos] = React.useState<ReadonlySet<string>>(() => new Set());
  const videoSpan =
    dayVideos?.spans.find(
      (span) => span.start <= currentIndex && currentIndex < span.end && span.end <= frameCount,
    ) ?? null;
  // A jump waiting for its match hasn't got a frame to show yet; until then
  // `currentIndex` is the day's last.
  const span = pendingJump === null && videoSpan && !failedVideos.has(videoSpan.file) ? videoSpan : null;
  // What the video player last finished seeking to, and what it showed.
  // Cleared once an <img> frame has replaced it.
  const [videoShown, setVideoShown] = React.useState<{
    day: string;
    span: VideoSpan;
    wanted: number;
    shown: number;
  } | null>(null);
  const spanDay = span ? selectedDay : null;
  const onVideoShown = React.useCallback(
    (wanted: number, shown: number): void => {
      if (spanDay !== null && span !== null) setVideoShown({ day: spanDay, span, wanted, shown });
    },
    [spanDay, span],
  );
  const videoOnScreen =
    span !== null && videoShown?.day === selectedDay && videoShown.span.file === span.file;

  // Changing day keeps the last frame up until the new day's is in, unless
  // the new day turns out to have none. A jump to a match also waits for the
  // match, rather than first loading the day's last frame.
  const waitingForDay = day === null || pendingJump !== null;
  const heldVideo =
    videoShown !== null && (waitingForDay || frameCount > 0) && !videoOnScreen && videoShown.span.file !== span?.file
      ? videoShown
      : null;
  // While the video player shows the frame, the <img> keeps whatever it last
  // showed, underneath, until the player has a frame up.
  const { src, frameFailed, loaded, settled, onLoad, onError } = useGatedImage(
    span || waitingForDay ? undefined : wantedSrc,
    moving && previewStandsIn,
  );
  // Once the <img> has settled on the wanted frame, the video's last frame
  // no longer stands in for it. Checked here rather than in `onLoad`: a
  // failed load must uncover the error, and coming back from a video to the
  // frame the <img> still shows loads nothing at all.
  if (!span && !waitingForDay && videoShown !== null && wantedSrc !== null && settled === wantedSrc) {
    setVideoShown(null);
  }
  // Released, and the exact frame is in (or failed, or the video player has
  // it): back to frames only. Over a video hour the beta player needs no
  // previews.
  if (scrubbing && !pointerDown && (span !== null || settled === wantedSrc)) {
    setScrubbing(false);
  }
  const showPreview = span === null && previewStandsIn && loaded !== wantedSrc;
  const [speed, setSpeed] = React.useState<PlaybackSpeed>(savedPlaybackSpeed);
  const frameShown = span
    ? videoOnScreen && videoShown.wanted === currentIndex
    : wantedSrc !== null && settled === wantedSrc;
  const { playing, togglePlaying } = usePlayback({
    frameMs: 1000 / speed,
    selectedDay,
    frameCount,
    currentIndex,
    ranges: appRanges,
    // The next frame is asked for only once this one is on screen (or has
    // failed), so playback slows down rather than queueing decodes when
    // frames come from video faster than they can be decoded.
    frameShown,
    goTo,
  });
  // When the next « or » would leave the day, get the frame it lands on ready
  // meanwhile. Only once this frame is up, so as not to slow it down, and not
  // while scrubbing or playing, which would pass such points without stopping.
  const mayJump = selectedDay !== null && frameShown && !pointerDown && !playing && !searchLoading;
  usePreloadedMatch(
    mayJump && !stopBefore(stops, currentIndex) ? neighbouringDay(counts, selectedDay, -1) : null,
    query,
    "last",
  );
  usePreloadedMatch(
    mayJump && !stopAfter(stops, currentIndex) ? neighbouringDay(counts, selectedDay, 1) : null,
    query,
    "first",
  );
  const [frameSize, setFrameSize] = React.useState(DEFAULT_FRAME_SIZE);
  // Kept as is when unchanged, so the outlines don't re-render.
  const showFrameSize = (size: { width: number; height: number }): void =>
    setFrameSize((current) =>
      current.width === size.width && current.height === size.height ? current : size,
    );
  // Big screens get bigger frames; the outlines keep the same look on them.
  const outlineScale = frameSize.width / DEFAULT_FRAME_SIZE.width;
  const currentMatch: DayMatch | null = matches?.[rangeAt(matches, currentIndex)] ?? null;
  const matchLines = useMatchLines(selectedDay, currentMatch?.frame ?? null, query);
  // Outline the matching lines only once the frame on screen is the one the
  // match was read from, or stands for: until a new frame has loaded, the
  // browser keeps showing the old one.
  const frameOnScreen = span
    ? videoOnScreen && videoShown.shown === currentIndex
    : loaded === wantedSrc && !frameFailed;
  const highlights = currentMatch && frameOnScreen ? (matchLines ?? []) : [];

  // Capture time of the frame on screen. The last one stays up while the
  // next loads, so scrubbing doesn't flicker "--:--".
  const loadFrameTime = React.useCallback(
    async (isCurrent: () => boolean): Promise<void> => {
      if (!selectedDay || frameCount === 0) return;
      try {
        const time = await getFrameTime(selectedDay, currentIndex);
        if (isCurrent()) setFrameTime(time);
      } catch (error) {
        if (!isCurrent()) return;
        console.error("Error fetching frame time:", error);
        setFrameTime(null);
      }
    },
    [selectedDay, currentIndex, frameCount],
  );
  // One lookup at a time: scrubbing asks at every step, faster than a slow
  // Mac answers, and unanswered lookups queue up in Rust ahead of the frame.
  useLatestLoad(loadFrameTime, { oneAtATime: true });
  const shownFrameTime = selectedDay && frameCount > 0 ? frameTime : null;

  const error = daysError ?? dayError;
  if (error) {
    return (
      <main className="flex items-center justify-center h-screen">
        <div className="text-danger">
          <p>Could not load the timelapse library: {error.message}</p>
        </div>
      </main>
    );
  }

  // The window's minimum width (tauri.conf.json) is what the toolbar needs with
  // the find field at its narrowest (min-w-40) and the app filter at its widest
  // (max-w-48); the pickers keep their full width. minmax(0,1fr) keeps the
  // column the window's width, so nothing can push the scrubber off the edge.
  return (
    <main className="h-screen overflow-hidden grid grid-cols-[minmax(0,1fr)] grid-rows-[min-content_1fr_auto] bg-page text-fg [[data-vibrancy]_&]:bg-transparent">
      {/* On macOS this is also the title bar (tauri.macos.conf.json overlays the
          traffic lights on it), so it drags the window and leaves room for them.
          Tauri's drag handler cancels the mousedown, so a click there would no
          longer take focus away from the find field; blur it by hand. Nothing in
          it is selectable except the find field, so double-clicking it to zoom
          the window doesn't select a label. */}
      <header
        data-tauri-drag-region
        onMouseDown={(e): void => {
          if (e.target instanceof HTMLElement && e.target.hasAttribute("data-tauri-drag-region") && document.activeElement instanceof HTMLElement) {
            document.activeElement.blur();
          }
        }}
        className="titlebar-gradient px-4 py-2 border-b select-none border-border [[data-platform=macos]_&]:pl-[88px]">
        <div data-tauri-drag-region className="flex items-center gap-4">
          <DayPicker days={days} today={today} value={selectedDay} onChange={setSelectedDay} />


          <div data-tauri-drag-region className="ml-auto flex min-w-0 items-center gap-1.5">
            <AppPicker
              dayApps={dayApps}
              value={appFilter}
              onChange={(app: string | null): void => {
                setAppFilter(app);
                // Picking an app moves to its next stretch, unless already in one.
                const ranges = app === null ? null : dayApps?.apps.find((a) => a.name === app)?.ranges;
                if (!ranges || ranges.length === 0) return;
                const next = nextInRanges(ranges, currentIndex) ?? ranges[0].start;
                if (next !== currentIndex) goTo(next);
              }}
            />
            <label className={`${fieldFrame} flex items-center gap-2 w-72 min-w-40 h-7.5 px-2.5`}>
              <svg width="15" height="15" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2" aria-hidden="true" className="shrink-0 text-muted-fg">
                <circle cx="11" cy="11" r="7" />
                <path d="m20 20-3.5-3.5" />
              </svg>
              <input
                ref={findInput}
                type="search"
                aria-label="Find text on screen"
                placeholder="Find text on screen"
                value={typed}
                onChange={(e) => setTyped(e.target.value)}
                onKeyDown={(e) => {
                  if (e.key === "Enter") {
                    e.preventDefault();
                    if (e.metaKey || e.ctrlKey) (e.shiftKey ? previousAcrossDays : nextAcrossDays)?.();
                    else stepToMatch(e.shiftKey ? -1 : 1);
                  } else if (e.key === "Escape") {
                    setTyped("");
                    e.currentTarget.blur();
                  }
                }}
                className="flex-1 min-w-0 bg-transparent text-sm outline-none select-text placeholder:text-muted-fg"
              />
              {query !== "" && (
                <span className="text-xs text-muted-fg whitespace-nowrap tabular-nums" aria-live="polite">
                  {matchLabel(stops, matches, matchesError, currentIndex)}
                </span>
              )}
            </label>
            <div className="flex h-7.5 shrink-0 rounded-xl border border-border bg-card">
              <button
                type="button"
                aria-label="Previous match"
                title="Previous match (Shift+Enter)"
                disabled={stops.length === 0}
                onClick={() => stepToMatch(-1)}
                className={`${segmentButton} rounded-l-[11px]`}
              >
                <svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2" aria-hidden="true">
                  <path d="m15 18-6-6 6-6" />
                </svg>
              </button>
              <button
                type="button"
                aria-label="Next match"
                title="Next match (Enter)"
                disabled={stops.length === 0}
                onClick={() => stepToMatch(1)}
                className={`${segmentButton} rounded-r-[11px] border-l border-border`}
              >
                <svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2" aria-hidden="true">
                  <path d="m9 18 6-6-6-6" />
                </svg>
              </button>
            </div>
            {installedUpdate !== null && (
              <button
                type="button"
                title={`Relaunch to start version ${installedUpdate}`}
                onClick={(): void => {
                  relaunchIntoUpdate().catch((error: unknown) => {
                    console.error("Error relaunching into the update:", error);
                  });
                }}
                className={`h-7.5 shrink-0 rounded-xl bg-primary px-3 text-sm font-medium text-primary-fg transition-colors hover:bg-primary/90 ${focusRing}`}
              >
                Update
              </button>
            )}
          </div>
        </div>

        <OtherDays
          counts={counts}
          selectedDay={selectedDay}
          today={today}
          onPick={(date) => openAtMatch(date, "first")}
          onPrevious={previousAcrossDays}
          onNext={nextAcrossDays}
        />
      </header>

      <div className="relative overflow-hidden">
        {src && (
          // No pointer events on the frame (nor the video, nor the preview):
          // the mouse resting on an image makes WebKit run Live Text on it,
          // and on a text-heavy frame the overlay it adds is laid out again
          // on every step of a window resize, which froze resizing for up to
          // seconds at a time.
          <img
            src={src}
            alt={`Frame ${currentIndex + 1}`}
            onLoad={(e) => {
              const { naturalWidth: width, naturalHeight: height } = e.currentTarget;
              if (width > 0 && height > 0) showFrameSize({ width, height });
              onLoad();
            }}
            onError={onError}
            className={`w-full h-full object-contain absolute inset-0 pointer-events-none ${
              frameFailed ? "invisible" : ""
            }`}
          />
        )}
        {/* The video last on screen stays up until the next frame is: a new
            hour's video until it has a frame, an <img> until it has loaded.
            Keyed by file in one list, so a video moving between the two
            roles keeps its element and doesn't load again. */}
        {[
          heldVideo && (
            <VideoFrame
              key={heldVideo.span.file}
              span={heldVideo.span}
              index={heldVideo.shown}
              visible
              onShown={ignore}
              onSize={ignore}
              onError={ignore}
            />
          ),
          span && (
            <VideoFrame
              key={span.file}
              span={span}
              index={currentIndex}
              visible={videoOnScreen}
              onShown={onVideoShown}
              onSize={showFrameSize}
              onError={() => {
                console.error(`The video player could not play ${span.file}; showing decoded frames instead.`);
                setFailedVideos((failed) => new Set(failed).add(span.file));
              }}
            />
          ),
        ]}
        {showPreview && (
          // Same box and fitting as the frame, which it covers until the
          // frame catches up. Upscaled from 480 wide, so softer.
          <img
            src={previewSrc}
            alt=""
            data-testid="scrub-preview"
            className="w-full h-full object-contain absolute inset-0 pointer-events-none"
          />
        )}
        {highlights.length > 0 && (
          // Same box and aspect fitting as the <img>'s object-contain, so
          // normalized line boxes land on the text.
          <svg
            data-testid="match-highlights"
            viewBox={`0 0 ${frameSize.width} ${frameSize.height}`}
            preserveAspectRatio="xMidYMid meet"
            className="absolute inset-0 w-full h-full pointer-events-none"
            aria-hidden="true"
          >
            {highlights.map((line, i) => (
              <rect
                key={i}
                x={line.x * frameSize.width - 4 * outlineScale}
                y={line.y * frameSize.height - 4 * outlineScale}
                width={line.width * frameSize.width + 8 * outlineScale}
                height={line.height * frameSize.height + 8 * outlineScale}
                rx={4 * outlineScale}
                fill="rgba(250, 204, 21, 0.2)"
                stroke="#facc15"
                strokeWidth={4 * outlineScale}
              />
            ))}
          </svg>
        )}
        {(!src || frameFailed) && !videoOnScreen && !heldVideo && (
          <div className="flex items-center justify-center h-full text-muted-fg text-center">
            <p className="text-xl">
              {frameFailed && !span
                ? "Could not load this frame"
                : days.length === 0
                  ? "No screenshots yet"
                  : selectedDay && day && frameCount === 0
                    ? "Nothing was captured on this day"
                    : "Loading…"}
            </p>
          </div>
        )}
      </div>

      <div className="bg-card px-4 py-3 border-t border-border">
        <div className="flex items-center gap-4">
          <div className="flex h-7.5 shrink-0 rounded-full border border-input bg-field text-fg">
            <button
              type="button"
              aria-label={playing ? "Pause" : "Play"}
              title={playing ? "Pause (Space)" : "Play (Space)"}
              disabled={frameCount === 0 || appRanges?.length === 0}
              onClick={togglePlaying}
              className={`inline-flex w-8.5 items-center justify-center rounded-l-full pl-0.5 transition-colors hover:bg-muted disabled:pointer-events-none disabled:opacity-50 ${focusRing}`}
            >
              {playing ? (
                <svg width="12" height="12" viewBox="0 0 12 12" fill="currentColor" aria-hidden="true">
                  <rect x="2" y="1.5" width="2.75" height="9" rx="0.75" />
                  <rect x="7.25" y="1.5" width="2.75" height="9" rx="0.75" />
                </svg>
              ) : (
                <svg width="12" height="12" viewBox="0 0 12 12" fill="currentColor" aria-hidden="true">
                  <path d="M3.5 1.9v8.2a.6.6 0 0 0 .9.5l6.6-4.1a.6.6 0 0 0 0-1L4.4 1.4a.6.6 0 0 0-.9.5Z" />
                </svg>
              )}
            </button>
            <SpeedPicker
              value={speed}
              onChange={(next) => {
                setSpeed(next);
                savePlaybackSpeed(next);
              }}
              className="rounded-r-full border-l border-input"
            />
          </div>
          <div className="relative flex-1 scrub-track p-1 pt-0 rounded-full">
            <PendingStretches pending={pendingFrames} />
            <MatchMarks stops={stops} frameCount={frameCount} currentIndex={currentIndex} />
            {appRanges && <AppMarks ranges={appRanges} frameCount={frameCount} />}
            <input
              type="range"
              aria-label="Position in day"
              min={0}
              max={Math.max(0, frameCount - 1)}
              value={currentIndex}
              onChange={(e) => goTo(parseInt(e.target.value, 10))}
              onPointerDown={(): void => {
                setPointerDown(true);
                setScrubbing(true);
                setRestingIndex(currentIndex);
              }}
              disabled={frameCount === 0}
              className="relative block w-full h-2 rounded-full appearance-none cursor-pointer
                         disabled:opacity-50 disabled:cursor-not-allowed"
            />
          </div>
          <div
            className="text-sm font-medium text-muted-fg min-w-[60px] text-center tabular-nums"
            title={shownFrameTime && !shownFrameTime.exact ? "Estimated" : undefined}
          >
            {formatFrameTime(shownFrameTime)}
          </div>
        </div>
      </div>
      {exporting && <ExportDialog firstDay={days[0] ?? null} onClose={(): void => setExporting(false)} />}
    </main>
  );
}

/** Callbacks of a held video, which reports nothing. */
function ignore(): void {}

/** "3 of 31" when on a match, otherwise how many there are. */
function matchLabel(
  stops: Array<Stop>,
  matches: Array<DayMatch> | null,
  error: Error | null,
  currentIndex: number,
): string {
  if (error) return "Search failed";
  if (matches === null) return "…";
  if (stops.length === 0) return "No matches";
  const current = rangeAt(stops, currentIndex);
  if (current !== -1) return `${current + 1} of ${stops.length}`;
  return stops.length === 1 ? "1 match" : `${stops.length} matches`;
}

function formatFrameTime(time: FrameTime | null): string {
  if (!time) return "--:--";
  const date = new Date(time.localTime);
  if (Number.isNaN(date.getTime())) return "--:--";
  const hhmm = `${String(date.getHours()).padStart(2, "0")}:${String(
    date.getMinutes(),
  ).padStart(2, "0")}`;
  return time.exact ? hhmm : `~${hhmm}`;
}

function localDateFolder(date: Date): string {
  const month = String(date.getMonth() + 1).padStart(2, "0");
  const day = String(date.getDate()).padStart(2, "0");
  return `${date.getFullYear()}-${month}-${day}`;
}
