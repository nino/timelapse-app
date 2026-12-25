import { afterAll, beforeEach, describe, expect, it, mock, spyOn } from 'bun:test';
import { act, fireEvent, render, screen, waitFor, within } from '@testing-library/react';

import { App } from './App';
import type { DayApps } from './apps';
import * as frames from './frames';
import { frameUrl, videoUrl, type Day, type DayStatus } from './frames';
import * as dayAppsHook from './hooks/useDayApps';
import * as dayPreviewsHook from './hooks/useDayPreviews';
import * as library from './hooks/useLibrary';
import * as ocrSearch from './hooks/useOcrSearch';
import * as searchModule from './search';
import type { DayCount, DayMatch, LineBox } from './search';
import * as settings from './settings';
import * as updates from './updates';
import * as viewerPosition from './viewerPosition';

// Spied on rather than replaced with `mock.module`: Bun runs every test file in
// one process, and a module mock would also replace the real hooks and
// helpers that useLibrary.test.ts and frames.test.ts are testing.
const useDays = spyOn(library, 'useDays');
const useDay = spyOn(library, 'useDay');
const useDayStatuses = spyOn(library, 'useDayStatuses');
const getFrameTime = spyOn(frames, 'getFrameTime');
const useDayMatches = spyOn(ocrSearch, 'useDayMatches');
const useMatchCounts = spyOn(ocrSearch, 'useMatchCounts');
const useMatchLines = spyOn(ocrSearch, 'useMatchLines');
const useOcrVersion = spyOn(ocrSearch, 'useOcrVersion');
const getPendingFrames = spyOn(frames, 'getPendingFrames');
const onFramesDecoded = spyOn(frames, 'onFramesDecoded');
const setViewerPosition = spyOn(viewerPosition, 'setViewerPosition');
const useDayApps = spyOn(dayAppsHook, 'useDayApps');
const useDayPreviews = spyOn(dayPreviewsHook, 'useDayPreviews');
const getInstalledUpdate = spyOn(updates, 'getInstalledUpdate');
const onUpdateReady = spyOn(updates, 'onUpdateReady');
const relaunchIntoUpdate = spyOn(updates, 'relaunchIntoUpdate').mockResolvedValue(undefined);
const getSettings = spyOn(settings, 'getSettings');
const getDayVideos = spyOn(frames, 'getDayVideos');
const preloadFrame = spyOn(frames, 'preloadFrame');
const searchDay = spyOn(searchModule, 'searchDay');

afterAll(() => {
  setViewerPosition.mockRestore();
  useDays.mockRestore();
  useDay.mockRestore();
  useDayStatuses.mockRestore();
  getFrameTime.mockRestore();
  preloadFrame.mockRestore();
  searchDay.mockRestore();
  onFramesDecoded.mockRestore();
  useDayMatches.mockRestore();
  useMatchCounts.mockRestore();
  useMatchLines.mockRestore();
  useOcrVersion.mockRestore();
  getPendingFrames.mockRestore();
  useDayApps.mockRestore();
  useDayPreviews.mockRestore();
  getInstalledUpdate.mockRestore();
  onUpdateReady.mockRestore();
  relaunchIntoUpdate.mockRestore();
  getSettings.mockRestore();
  getDayVideos.mockRestore();
});

/**
 * Pretend OCR found `query` at `matches[date]` on each day. Other queries
 * find nothing.
 */
function mockSearch(
  query: string,
  matches: Record<string, Array<DayMatch>>,
  counts: Array<DayCount> = [],
  lines: Record<number, Array<LineBox>> = {},
): void {
  useOcrVersion.mockReturnValue('1');
  useMatchLines.mockImplementation((_date: string | null, frame: number | null, q: string) =>
    q === query && frame !== null ? (lines[frame] ?? []) : null,
  );
  useDayMatches.mockImplementation((date: string | null, q: string) => ({
    matches: q === '' ? [] : q === query && date ? (matches[date] ?? []) : [],
    matchesError: null,
  }));
  searchDay.mockImplementation(async (date: string, q: string) => (q === query ? (matches[date] ?? []) : []));
  useMatchCounts.mockImplementation((q: string) => ({
    counts: q === query ? counts : [],
    countsLoading: false,
  }));
}

/** A match whose OCR'd frame number is its index plus one. */
function match(index: number, endIndex = index + 1): DayMatch {
  return { index, endIndex, frame: index + 1 };
}

function dayPicker(): HTMLElement {
  return screen.getByRole('button', { name: 'Day' });
}

/** Open the day picker and choose `date`. */
async function pickDay(date: string): Promise<void> {
  await openDayPicker();
  fireEvent.click(screen.getByRole('option', { name: new RegExp(date) }));
}

async function openDayPicker(): Promise<void> {
  fireEvent.click(dayPicker());
  await screen.findByRole('listbox');
}

function findBar(): HTMLInputElement {
  return screen.getByLabelText('Find text on screen') as HTMLInputElement;
}

/** Type `query` and wait out the find bar's debounce. */
async function search(query: string): Promise<void> {
  fireEvent.change(findBar(), { target: { value: query } });
  await waitFor(() =>
    expect(useDayMatches).toHaveBeenLastCalledWith(expect.anything(), query, expect.anything()),
  );
}

/** Pretend the library holds `counts[date]` frames for each day. */
function mockLibrary(counts: Record<string, number>, source: Day['source'] = 'screenshots'): void {
  useDays.mockReturnValue({ days: Object.keys(counts).sort(), daysError: null });
  useDay.mockImplementation((date: string | null) => ({
    day: date === null ? null : { date, frameCount: counts[date] ?? 0, source },
    dayError: null,
  }));
}

function image(): HTMLImageElement {
  return screen.getByRole('img') as HTMLImageElement;
}

/** Where the scrubber is, as "frame / frames", both counted from 1. */
function position(): string {
  // `hidden`: an open day picker hides the rest of the page from queries.
  const slider = screen.getByRole('slider', { hidden: true }) as HTMLInputElement;
  return `${Number(slider.value) + 1} / ${Number(slider.max) + 1}`;
}

/** The frame currently requested by the `<img>`, as [day, index]. */
function shownFrame(): string {
  return image().getAttribute('src') ?? '';
}

/** Let the in-flight frame finish loading, as the browser would. */
function finishLoading(): void {
  fireEvent.load(image());
}

/**
 * Let the frame-time lookup for the frame on screen resolve inside `act`.
 * Every frame change starts one, and a test that ends before it resolves
 * gets React's "not wrapped in act(...)" warning when it lands afterwards.
 */
async function settleFrameTime(): Promise<void> {
  await act(async () => {});
}

function today(): string {
  const now = new Date();
  const pad = (n: number): string => String(n).padStart(2, '0');
  return `${now.getFullYear()}-${pad(now.getMonth() + 1)}-${pad(now.getDate())}`;
}

describe('App', () => {
  beforeEach(() => {
    mock.clearAllMocks();
    getFrameTime.mockResolvedValue(null);
    preloadFrame.mockResolvedValue(undefined);
    mockSearch('', {});
    getPendingFrames.mockResolvedValue({ frameCount: 0, ranges: [], undecoded: [] });
    onFramesDecoded.mockResolvedValue((): void => {});
    setViewerPosition.mockResolvedValue(undefined);
    useDayStatuses.mockReturnValue(new Map());
    useDayApps.mockReturnValue(null);
    useDayPreviews.mockReturnValue(null);
    getInstalledUpdate.mockResolvedValue(null);
    onUpdateReady.mockResolvedValue((): void => {});
    getSettings.mockResolvedValue({ updateAutomatically: true, sendErrorReports: false, videoPlayerBeta: false });
    getDayVideos.mockResolvedValue({ frameCount: 0, spans: [] });
  });

  describe('Library states', () => {
    it('shows a library error', () => {
      useDays.mockReturnValue({ days: [], daysError: new Error('no access') });
      useDay.mockReturnValue({ day: null, dayError: null });
      render(<App />);
      expect(screen.getByText(/Could not load the timelapse library: no access/)).toBeInTheDocument();
    });

    it('shows a day error', () => {
      useDays.mockReturnValue({ days: ['2026-10-04'], daysError: null });
      useDay.mockReturnValue({ day: null, dayError: new Error('ffprobe missing') });
      render(<App />);
      expect(screen.getByText(/ffprobe missing/)).toBeInTheDocument();
    });

    it('says when there is nothing yet', () => {
      mockLibrary({});
      render(<App />);
      expect(screen.getByText('No screenshots yet')).toBeInTheDocument();
      expect(screen.getByRole('slider')).toBeDisabled();
    });

    it('says when a day has no frames', async () => {
      mockLibrary({ '2024-12-24': 0 }, 'empty');
      render(<App />);
      await waitFor(() => {
        expect(screen.getByText('Nothing was captured on this day')).toBeInTheDocument();
      });
    });
  });

  describe('One view for every day', () => {
    it('has no Images/Videos tabs and no refresh button', async () => {
      mockLibrary({ '2024-12-20': 10, '2026-10-04': 3 });
      render(<App />);
      expect(screen.queryByRole('button', { name: /Images|Videos|Refresh/ })).not.toBeInTheDocument();
      expect(screen.queryByText(/Refresh/)).not.toBeInTheDocument();
      await settleFrameTime();
    });

    it('opens the newest day on its last frame', async () => {
      mockLibrary({ '2024-12-20': 10, '2026-10-04': 3 });
      render(<App />);
      await waitFor(() => expect(shownFrame()).toBe(frameUrl('2026-10-04', 2)));
      expect(dayPicker()).toHaveTextContent('2026-10-04');
      expect(position()).toBe('3 / 3');
    });

    it('keeps the mouse off the frame, so WebKit never runs Live Text on it', async () => {
      // Live Text's overlay on a text-heavy frame froze window resizing.
      mockLibrary({ '2026-10-04': 3 });
      render(<App />);
      await waitFor(() => expect(shownFrame()).toBe(frameUrl('2026-10-04', 2)));
      expect(image()).toHaveClass('pointer-events-none');
      await settleFrameTime();
    });

    it('lists days newest first and marks today', async () => {
      mockLibrary({ '2024-12-20': 10, [today()]: 3 });
      render(<App />);
      await openDayPicker();
      const options = screen.getAllByRole('option').map((o) => o.textContent?.trim());
      expect(options).toEqual([`${today()} (Today)`, '2024-12-20']);
      await settleFrameTime();
    });

    it('groups the days under a header per month', async () => {
      mockLibrary({ '2026-09-03': 1, '2026-09-30': 1, '2026-10-01': 1, '2026-10-04': 3 });
      render(<App />);
      await openDayPicker();
      const groups = screen.getAllByRole('group');
      expect(groups.map((g) => g.getAttribute('aria-label'))).toEqual(['October 2026', 'September 2026']);
      expect(within(groups[1]).getAllByRole('option').map((o) => o.textContent?.trim())).toEqual([
        '2026-09-30',
        '2026-09-03',
      ]);
      // The headers aren't options, so the arrow keys step straight across them.
      fireEvent.keyDown(screen.getByRole('listbox'), { key: 'ArrowDown' });
      await waitFor(() =>
        expect(screen.getByRole('option', { name: /2026-10-01/ })).toHaveAttribute('data-focus'),
      );
      fireEvent.keyDown(screen.getByRole('listbox'), { key: 'ArrowDown' });
      await waitFor(() =>
        expect(screen.getByRole('option', { name: /2026-09-30/ })).toHaveAttribute('data-focus'),
      );
      await settleFrameTime();
    });

    it('serves a video day exactly like a screenshot day', async () => {
      mockLibrary({ '2024-12-20': 7059 }, 'video');
      render(<App />);
      await waitFor(() => expect(shownFrame()).toBe(frameUrl('2024-12-20', 7058)));
    });

    it('switches days from the picker', async () => {
      mockLibrary({ '2024-12-20': 10, '2026-10-04': 3 });
      render(<App />);
      await waitFor(() => expect(shownFrame()).toBe(frameUrl('2026-10-04', 2)));
      finishLoading();

      await pickDay('2024-12-20');
      await waitFor(() => expect(shownFrame()).toBe(frameUrl('2024-12-20', 9)));
    });

    it('steps frames with the arrow keys while the closed day picker has focus', async () => {
      mockLibrary({ '2024-12-20': 10, '2026-10-04': 3 });
      render(<App />);
      await waitFor(() => expect(position()).toBe('3 / 3'));
      fireEvent.keyDown(dayPicker(), { key: 'ArrowLeft' });
      expect(position()).toBe('2 / 3');
      await settleFrameTime();
    });

    it('leaves the arrow keys to the open day picker, except Cmd+arrows', async () => {
      mockLibrary({ '2024-12-20': 10, '2026-10-04': 3 });
      render(<App />);
      await waitFor(() => expect(position()).toBe('3 / 3'));
      await openDayPicker();
      fireEvent.keyDown(screen.getByRole('listbox'), { key: 'ArrowLeft' });
      expect(position()).toBe('3 / 3');
      fireEvent.keyDown(screen.getByRole('listbox'), { key: 'ArrowLeft', metaKey: true });
      await waitFor(() => expect(dayPicker()).toHaveTextContent('2024-12-20'));
      await settleFrameTime();
    });
  });

  describe('Remembering what was on screen', () => {
    it('reopens the day and frame shown when the app quit', async () => {
      mockLibrary({ '2024-12-20': 10, '2026-10-04': 3 });
      render(<App initialPosition={{ day: '2024-12-20', index: 4 }} />);
      await waitFor(() => expect(shownFrame()).toBe(frameUrl('2024-12-20', 4)));
      expect(dayPicker()).toHaveTextContent('2024-12-20');
      expect(position()).toBe('5 / 10');
      // The newest day's frames were never asked for.
      expect(useDay).not.toHaveBeenCalledWith('2026-10-04');
    });

    it("reopens a day's last frame when that is where it was", async () => {
      mockLibrary({ '2024-12-20': 10, '2026-10-04': 3 });
      render(<App initialPosition={{ day: '2024-12-20', index: null }} />);
      await waitFor(() => expect(shownFrame()).toBe(frameUrl('2024-12-20', 9)));
    });

    it('opens the newest day when the saved one is gone', async () => {
      mockLibrary({ '2024-12-20': 10, '2026-10-04': 3 });
      render(<App initialPosition={{ day: '2023-01-01', index: 4 }} />);
      await waitFor(() => expect(shownFrame()).toBe(frameUrl('2026-10-04', 2)));
      expect(position()).toBe('3 / 3');
    });

    it('saves the frame once the scrubber stops, not every frame it passes', async () => {
      mockLibrary({ '2024-12-20': 10, '2026-10-04': 100 });
      render(<App />);
      await waitFor(() => expect(shownFrame()).toBe(frameUrl('2026-10-04', 99)));
      finishLoading();
      for (const value of ['50', '40', '30', '5']) {
        fireEvent.change(screen.getByRole('slider'), { target: { value } });
      }
      await waitFor(() => expect(setViewerPosition).toHaveBeenCalled(), { timeout: 2000 });
      expect(setViewerPosition).toHaveBeenCalledTimes(1);
      expect(setViewerPosition).toHaveBeenCalledWith({ day: '2026-10-04', index: 5 });
    });

    it("saves following the newest day's live edge as such", async () => {
      mockLibrary({ '2024-12-20': 10, '2026-10-04': 100 });
      render(<App />);
      await waitFor(() => expect(setViewerPosition).toHaveBeenCalled(), { timeout: 2000 });
      expect(setViewerPosition).toHaveBeenLastCalledWith({ day: null, index: null });
      setViewerPosition.mockClear();

      await pickDay('2024-12-20');
      await waitFor(() => expect(setViewerPosition).toHaveBeenCalled(), { timeout: 2000 });
      expect(setViewerPosition).toHaveBeenLastCalledWith({ day: '2024-12-20', index: null });
    });
  });

  describe('Scrubbing', () => {
    it('moves with the slider', async () => {
      mockLibrary({ '2026-10-04': 100 });
      render(<App />);
      await waitFor(() => expect(shownFrame()).toBe(frameUrl('2026-10-04', 99)));
      finishLoading();

      fireEvent.change(screen.getByRole('slider'), { target: { value: '5' } });
      await waitFor(() => expect(shownFrame()).toBe(frameUrl('2026-10-04', 5)));
      expect(position()).toBe('6 / 100');
    });

    it('waits for the current frame before requesting the next, then skips to the latest', async () => {
      mockLibrary({ '2026-10-04': 100 });
      render(<App />);
      await waitFor(() => expect(shownFrame()).toBe(frameUrl('2026-10-04', 99)));

      const slider = screen.getByRole('slider');
      fireEvent.change(slider, { target: { value: '10' } });
      fireEvent.change(slider, { target: { value: '20' } });
      fireEvent.change(slider, { target: { value: '30' } });
      // Still loading frame 99, so nothing new has been requested.
      expect(shownFrame()).toBe(frameUrl('2026-10-04', 99));

      finishLoading();
      await waitFor(() => expect(shownFrame()).toBe(frameUrl('2026-10-04', 30)));
    });

    it('steps with the arrow keys: 1, Shift 10, Option 100', async () => {
      mockLibrary({ '2026-10-04': 500 });
      render(<App />);
      await waitFor(() => expect(position()).toBe('500 / 500'));

      fireEvent.keyDown(window, { key: 'ArrowLeft' });
      expect(position()).toBe('499 / 500');
      fireEvent.keyDown(window, { key: 'ArrowLeft', shiftKey: true });
      expect(position()).toBe('489 / 500');
      fireEvent.keyDown(window, { key: 'ArrowLeft', altKey: true });
      expect(position()).toBe('389 / 500');
      fireEvent.keyDown(window, { key: 'ArrowRight', altKey: true });
      fireEvent.keyDown(window, { key: 'ArrowRight', altKey: true });
      expect(position()).toBe('500 / 500');
      await settleFrameTime();
    });

    it('keeps Shift and Option steps when the slider has focus', async () => {
      mockLibrary({ '2026-10-04': 500 });
      render(<App />);
      await waitFor(() => expect(position()).toBe('500 / 500'));

      const slider = screen.getByRole('slider');
      const event = fireEvent.keyDown(slider, { key: 'ArrowLeft', shiftKey: true });
      expect(event).toBe(false); // default prevented: no extra native step
      expect(position()).toBe('490 / 500');
      await settleFrameTime();
    });

    it('says when a frame cannot be loaded', async () => {
      mockLibrary({ '2026-10-04': 3 });
      render(<App />);
      await waitFor(() => expect(shownFrame()).toBe(frameUrl('2026-10-04', 2)));
      fireEvent.error(image());
      expect(screen.getByText('Could not load this frame')).toBeInTheDocument();
    });
  });

  describe('Playback', () => {
    function playButton(): HTMLElement {
      return screen.getByRole('button', { name: /^(Play|Pause)$/ });
    }

    it('plays forward one frame at a time, waiting for each to load', async () => {
      mockLibrary({ '2026-10-04': 100 });
      render(<App initialPosition={{ day: '2026-10-04', index: 10 }} />);
      await waitFor(() => expect(shownFrame()).toBe(frameUrl('2026-10-04', 10)));
      finishLoading();

      fireEvent.click(playButton());
      expect(playButton()).toHaveAccessibleName('Pause');
      await waitFor(() => expect(shownFrame()).toBe(frameUrl('2026-10-04', 11)));
      // Frame 11 hasn't loaded, so playback waits for it.
      await act(() => new Promise((resolve) => setTimeout(resolve, 150)));
      expect(shownFrame()).toBe(frameUrl('2026-10-04', 11));

      finishLoading();
      await waitFor(() => expect(shownFrame()).toBe(frameUrl('2026-10-04', 12)));
      finishLoading();

      fireEvent.click(playButton());
      expect(playButton()).toHaveAccessibleName('Play');
      await act(() => new Promise((resolve) => setTimeout(resolve, 150)));
      expect(position()).toBe('13 / 100');
      await settleFrameTime();
    });

    it('stops at the last frame, and starts over from there', async () => {
      mockLibrary({ '2026-10-04': 3 });
      render(<App initialPosition={{ day: '2026-10-04', index: 1 }} />);
      await waitFor(() => expect(shownFrame()).toBe(frameUrl('2026-10-04', 1)));
      finishLoading();

      fireEvent.click(playButton());
      await waitFor(() => expect(shownFrame()).toBe(frameUrl('2026-10-04', 2)));
      finishLoading();
      await waitFor(() => expect(playButton()).toHaveAccessibleName('Play'));
      expect(position()).toBe('3 / 3');

      fireEvent.click(playButton());
      await waitFor(() => expect(shownFrame()).toBe(frameUrl('2026-10-04', 0)));
      expect(playButton()).toHaveAccessibleName('Pause');
      await settleFrameTime();
    });

    it('toggles with Space, but not while typing in the find bar', async () => {
      mockLibrary({ '2026-10-04': 100 });
      render(<App initialPosition={{ day: '2026-10-04', index: 10 }} />);
      await waitFor(() => expect(shownFrame()).toBe(frameUrl('2026-10-04', 10)));

      fireEvent.keyDown(findBar(), { key: ' ' });
      expect(playButton()).toHaveAccessibleName('Play');
      fireEvent.keyDown(window, { key: ' ' });
      expect(playButton()).toHaveAccessibleName('Pause');
      fireEvent.keyDown(window, { key: ' ' });
      expect(playButton()).toHaveAccessibleName('Play');
      await settleFrameTime();
    });

    it('plays at the picked speed and remembers it', async () => {
      localStorage.removeItem('playbackSpeed');
      mockLibrary({ '2026-10-04': 100 });
      const { unmount } = render(<App initialPosition={{ day: '2026-10-04', index: 10 }} />);
      await waitFor(() => expect(shownFrame()).toBe(frameUrl('2026-10-04', 10)));
      finishLoading();

      const speed = screen.getByRole('button', { name: 'Playback speed' });
      expect(speed).toHaveTextContent('15 fps');
      fireEvent.click(speed);
      fireEvent.click(await screen.findByRole('option', { name: '5 fps' }));
      expect(speed).toHaveTextContent('5 fps');

      // At 5 fps a frame stays up for 200 ms, even once it has loaded.
      fireEvent.click(playButton());
      await waitFor(() => expect(shownFrame()).toBe(frameUrl('2026-10-04', 11)));
      finishLoading();
      await act(() => new Promise((resolve) => setTimeout(resolve, 100)));
      expect(shownFrame()).toBe(frameUrl('2026-10-04', 11));
      await waitFor(() => expect(shownFrame()).toBe(frameUrl('2026-10-04', 12)));
      fireEvent.click(playButton());
      await settleFrameTime();
      unmount();

      render(<App initialPosition={{ day: '2026-10-04', index: 10 }} />);
      expect(screen.getByRole('button', { name: 'Playback speed' })).toHaveTextContent('5 fps');
      localStorage.removeItem('playbackSpeed');
      await settleFrameTime();
    });

    it('stops when another day is opened', async () => {
      mockLibrary({ '2026-10-03': 50, '2026-10-04': 100 });
      render(<App initialPosition={{ day: '2026-10-04', index: 10 }} />);
      await waitFor(() => expect(shownFrame()).toBe(frameUrl('2026-10-04', 10)));

      fireEvent.click(playButton());
      await pickDay('2026-10-03');
      await waitFor(() => expect(position()).toBe('50 / 50'));
      expect(playButton()).toHaveAccessibleName('Play');
      await settleFrameTime();
    });
  });

  describe('Frame times', () => {
    it('shows the capture time', async () => {
      getFrameTime.mockResolvedValue({
        localTime: '2026-10-04T14:05:09+01:00',
        exact: true,
      });
      mockLibrary({ '2026-10-04': 3 });
      render(<App />);
      const expected = new Date('2026-10-04T14:05:09+01:00');
      const hhmm = `${String(expected.getHours()).padStart(2, '0')}:${String(expected.getMinutes()).padStart(2, '0')}`;
      await waitFor(() => expect(screen.getByText(hhmm)).toBeInTheDocument());
      expect(getFrameTime).toHaveBeenLastCalledWith('2026-10-04', 2);
    });

    it('marks estimated times', async () => {
      getFrameTime.mockResolvedValue({ localTime: '2024-12-20T12:48:38', exact: false });
      mockLibrary({ '2024-12-20': 3 }, 'video');
      render(<App />);
      await waitFor(() => expect(screen.getByText('~12:48')).toBeInTheDocument());
    });
  });

  describe('Live updates', () => {
    it('follows new captures while on the newest frame', async () => {
      mockLibrary({ '2026-10-04': 3 });
      const { rerender } = render(<App />);
      await waitFor(() => expect(shownFrame()).toBe(frameUrl('2026-10-04', 2)));
      finishLoading();

      mockLibrary({ '2026-10-04': 4 });
      rerender(<App />);
      await waitFor(() => expect(shownFrame()).toBe(frameUrl('2026-10-04', 3)));
      expect(position()).toBe('4 / 4');
    });

    it('stays on a scrubbed-back frame when new captures arrive', async () => {
      mockLibrary({ '2026-10-04': 10 });
      const { rerender } = render(<App />);
      await waitFor(() => expect(shownFrame()).toBe(frameUrl('2026-10-04', 9)));
      finishLoading();
      fireEvent.change(screen.getByRole('slider'), { target: { value: '2' } });
      await waitFor(() => expect(shownFrame()).toBe(frameUrl('2026-10-04', 2)));
      finishLoading();

      mockLibrary({ '2026-10-04': 11 });
      rerender(<App />);
      await waitFor(() => expect(position()).toBe('3 / 11'));
      expect(shownFrame()).toBe(frameUrl('2026-10-04', 2));
    });

    it('moves to the new day at midnight when following the live edge', async () => {
      mockLibrary({ '2026-10-04': 3 });
      const { rerender } = render(<App />);
      await waitFor(() => expect(dayPicker()).toHaveTextContent('2026-10-04'));

      mockLibrary({ '2026-10-04': 3, '2026-10-05': 1 });
      rerender(<App />);
      await waitFor(() => expect(dayPicker()).toHaveTextContent('2026-10-05'));
    });

    it('stays on an older day when a new day appears', async () => {
      mockLibrary({ '2026-10-03': 3, '2026-10-04': 3 });
      const { rerender } = render(<App />);
      await waitFor(() => expect(dayPicker()).toHaveTextContent('2026-10-04'));
      await pickDay('2026-10-03');

      mockLibrary({ '2026-10-03': 3, '2026-10-04': 3, '2026-10-05': 1 });
      await act(async () => rerender(<App />));
      await openDayPicker();
      expect(screen.getByRole('option', { name: /2026-10-05/ })).toBeInTheDocument();
      expect(dayPicker()).toHaveTextContent('2026-10-03');
    });
  });

  it('shows how far OCR and video conversion have got with each day in the picker', async () => {
    mockLibrary({ '2026-10-03': 3, '2026-10-04': 3 });
    useDayStatuses.mockImplementation((open: boolean): Map<string, DayStatus> =>
      open
        ? new Map([
            ['2026-10-03', { date: '2026-10-03', ocr: 'done', video: 'done' }],
            ['2026-10-04', { date: '2026-10-04', ocr: 'partial', video: 'todo' }],
          ])
        : new Map(),
    );
    render(<App />);
    await openDayPicker();

    expect(screen.getByRole('option', { name: /2026-10-03/ })).toHaveTextContent(
      'OCR done, video done',
    );
    expect(screen.getByRole('option', { name: /2026-10-04/ })).toHaveTextContent(
      'OCR partly done, video not started',
    );
  });

  describe('Find in timeline', () => {
    it('counts matches and steps through them with Enter and Shift+Enter', async () => {
      mockLibrary({ '2026-10-04': 100 });
      mockSearch('cargo', { '2026-10-04': [match(10, 12), match(12, 15), match(40), match(70, 75)] });
      render(<App />);
      await waitFor(() => expect(position()).toBe('100 / 100'));

      await search('cargo');
      // Back-to-back matches count as one stretch.
      expect(screen.getByText('3 matches')).toBeInTheDocument();

      // From the live edge, Enter wraps round to the first match.
      fireEvent.keyDown(findBar(), { key: 'Enter' });
      expect(position()).toBe('11 / 100');
      expect(screen.getByText('1 of 3')).toBeInTheDocument();
      fireEvent.keyDown(findBar(), { key: 'Enter' });
      expect(position()).toBe('41 / 100');
      fireEvent.keyDown(findBar(), { key: 'Enter', shiftKey: true });
      expect(position()).toBe('11 / 100');
      fireEvent.keyDown(findBar(), { key: 'Enter', shiftKey: true });
      expect(position()).toBe('71 / 100');
      expect(screen.getByText('3 of 3')).toBeInTheDocument();

      fireEvent.click(screen.getByRole('button', { name: 'Next match' }));
      expect(position()).toBe('11 / 100');
      await settleFrameTime();
    });

    it('marks the matches on the scrubber', async () => {
      // 101 frames, so frame N sits at N% along the track.
      mockLibrary({ '2026-10-04': 101 });
      mockSearch('cargo', { '2026-10-04': [match(10, 20), match(50), match(100)] });
      render(<App />);
      await search('cargo');

      const marks = Array.from(screen.getByTestId('match-marks').children) as Array<HTMLElement>;
      expect(marks.map((m) => [m.style.left, m.style.width])).toEqual([
        ['10%', '9%'],
        ['50%', '0%'],
        ['100%', '0%'],
      ]);
      await settleFrameTime();
    });

    it('says when nothing matches, and clears with Escape', async () => {
      mockLibrary({ '2026-10-04': 100 });
      render(<App />);
      await search('nothing');
      expect(screen.getByText('No matches')).toBeInTheDocument();
      expect(screen.getByRole('button', { name: 'Next match' })).toBeDisabled();

      fireEvent.keyDown(findBar(), { key: 'Escape' });
      expect(findBar()).toHaveValue('');
      await settleFrameTime();
    });

    it('leaves the arrow keys to the find bar while typing', async () => {
      mockLibrary({ '2026-10-04': 100 });
      render(<App />);
      await waitFor(() => expect(position()).toBe('100 / 100'));
      fireEvent.keyDown(findBar(), { key: 'ArrowLeft' });
      expect(position()).toBe('100 / 100');
      await settleFrameTime();
    });

    it('opens the previous and next day on Cmd+Left and Cmd+Right', async () => {
      mockLibrary({ '2026-10-03': 5, '2026-10-04': 100 });
      render(<App />);
      await waitFor(() => expect(dayPicker()).toHaveTextContent('2026-10-04'));
      fireEvent.keyDown(window, { key: 'ArrowLeft', metaKey: true });
      await waitFor(() => expect(dayPicker()).toHaveTextContent('2026-10-03'));
      expect(position()).toBe('5 / 5');
      // The oldest day has nothing before it.
      fireEvent.keyDown(window, { key: 'ArrowLeft', metaKey: true });
      expect(dayPicker()).toHaveTextContent('2026-10-03');
      fireEvent.keyDown(window, { key: 'ArrowRight', metaKey: true });
      await waitFor(() => expect(dayPicker()).toHaveTextContent('2026-10-04'));
      await settleFrameTime();
    });

    it('leaves Cmd+Left to the find bar while it has focus', async () => {
      mockLibrary({ '2026-10-03': 5, '2026-10-04': 100 });
      render(<App />);
      await waitFor(() => expect(dayPicker()).toHaveTextContent('2026-10-04'));
      fireEvent.keyDown(findBar(), { key: 'ArrowLeft', metaKey: true });
      expect(dayPicker()).toHaveTextContent('2026-10-04');
      await settleFrameTime();
    });

    // WebKit sends a keypress for ⌘ shortcuts and keeps a cancelled one from
    // the menu, so a dropdown that cancelled them blocked ⌘H, ⌥⌘A and co.
    it('leaves Cmd shortcuts to the menu while a dropdown has focus', async () => {
      mockLibrary({ '2026-10-04': 100 });
      render(<App />);
      for (const name of ['Day', 'App', 'Playback speed']) {
        const button = screen.getByRole('button', { name });
        expect(fireEvent.keyPress(button, { key: 'h', charCode: 104, keyCode: 104, which: 104, metaKey: true })).toBe(true);
        expect(fireEvent.keyPress(button, { key: 'a', charCode: 97, keyCode: 97, which: 97, ctrlKey: true })).toBe(true);
      }
      await settleFrameTime();
    });

    it('focuses the find bar on Cmd+F', async () => {
      mockLibrary({ '2026-10-04': 100 });
      render(<App />);
      fireEvent.keyDown(window, { key: 'f', metaKey: true });
      expect(document.activeElement).toBe(findBar());
      await settleFrameTime();
    });

    it('unfocuses the find bar when the header, which drags the window, is clicked', async () => {
      mockLibrary({ '2026-10-04': 100 });
      render(<App />);
      findBar().focus();
      fireEvent.mouseDown(screen.getByRole('banner'));
      expect(document.activeElement).not.toBe(findBar());
      await settleFrameTime();
    });

    it('outlines the matching lines on the frame the match stands for', async () => {
      mockLibrary({ '2026-10-04': 100 });
      const line = { x: 0.5, y: 0.25, width: 0.25, height: 0.125 };
      mockSearch('cargo', { '2026-10-04': [match(10, 20)] }, [], { 11: [line] });
      render(<App />);
      await waitFor(() => expect(shownFrame()).toBe(frameUrl('2026-10-04', 99)));
      finishLoading();
      await search('cargo');
      expect(screen.queryByTestId('match-highlights')).not.toBeInTheDocument();

      fireEvent.change(screen.getByRole('slider'), { target: { value: '15' } });
      await waitFor(() => expect(shownFrame()).toBe(frameUrl('2026-10-04', 15)));
      // Not until the frame has loaded: the old one is still on screen.
      expect(screen.queryByTestId('match-highlights')).not.toBeInTheDocument();
      finishLoading();
      expect(useMatchLines).toHaveBeenLastCalledWith('2026-10-04', 11, 'cargo');
      const rect = screen.getByTestId('match-highlights').querySelector('rect');
      // 1800×1124 until a frame reports its own size; 4px of padding around.
      expect(rect?.getAttribute('x')).toBe(String(900 - 4));
      expect(rect?.getAttribute('y')).toBe(String(281 - 4));

      // A big screen's frame, twice the size: the padding grows with it.
      Object.defineProperty(image(), 'naturalWidth', { value: 3600, configurable: true });
      Object.defineProperty(image(), 'naturalHeight', { value: 2248, configurable: true });
      finishLoading();
      const bigRect = screen.getByTestId('match-highlights').querySelector('rect');
      expect(bigRect?.getAttribute('x')).toBe(String(1800 - 8));
      expect(bigRect?.getAttribute('stroke-width')).toBe('8');
      await settleFrameTime();
    });

    it('lists other days with matches and opens one on its first match', async () => {
      mockLibrary({ '2026-10-01': 50, '2026-10-02': 50, '2026-10-04': 100 });
      mockSearch(
        'cargo',
        { '2026-10-02': [match(7), match(30)] },
        [
          { day: '2026-10-04', count: 0 },
          { day: '2026-10-02', count: 2 },
          { day: '2026-10-01', count: 1 },
        ],
      );
      render(<App />);
      await waitFor(() => expect(dayPicker()).toHaveTextContent('2026-10-04'));
      await search('cargo');

      const otherDays = screen.getByRole('navigation', { name: 'Other days with matches' });
      expect(otherDays).toHaveTextContent('Also on2026-10-0222026-10-011');
      fireEvent.click(screen.getByRole('button', { name: /2026-10-02/ }));
      await waitFor(() => expect(position()).toBe('8 / 50'));
      expect(dayPicker()).toHaveTextContent('2026-10-02');
      await settleFrameTime();
    });

    it('steps through the matches of every day, stopping at the ends', async () => {
      mockLibrary({ '2026-10-01': 50, '2026-10-02': 50, '2026-10-03': 50, '2026-10-04': 100 });
      mockSearch(
        'cargo',
        { '2026-10-01': [match(5)], '2026-10-03': [match(7), match(30)], '2026-10-04': [match(20)] },
        [
          { day: '2026-10-04', count: 1 },
          { day: '2026-10-03', count: 2 },
          { day: '2026-10-01', count: 1 },
        ],
      );
      render(<App />);
      await search('cargo');
      const at = (day: string, frame: string): Promise<void> =>
        waitFor(() => {
          expect(dayPicker()).toHaveTextContent(day);
          expect(position()).toBe(frame);
        });
      const previous = screen.getByRole('button', { name: 'Previous match on any day' });
      const next = screen.getByRole('button', { name: 'Next match on any day' });

      // From the live edge: today's match first, then back over the days,
      // skipping the one without any.
      expect(next).toBeDisabled();
      fireEvent.click(previous);
      await at('2026-10-04', '21 / 100');
      fireEvent.click(previous);
      await at('2026-10-03', '31 / 50');
      fireEvent.click(previous);
      await at('2026-10-03', '8 / 50');
      fireEvent.keyDown(findBar(), { key: 'Enter', metaKey: true, shiftKey: true });
      await at('2026-10-01', '6 / 50');
      expect(previous).toBeDisabled();

      fireEvent.keyDown(findBar(), { key: 'Enter', metaKey: true });
      await at('2026-10-03', '8 / 50');
      fireEvent.click(next);
      await at('2026-10-03', '31 / 50');
      fireEvent.click(next);
      await at('2026-10-04', '21 / 100');
      expect(next).toBeDisabled();
      await settleFrameTime();
    });

    it('preloads the match either side of the day, once its own frame is up', async () => {
      mockLibrary({ '2026-10-02': 50, '2026-10-03': 50, '2026-10-04': 100 });
      mockSearch(
        'cargo',
        { '2026-10-02': [match(5), match(20, 25), match(25)], '2026-10-03': [match(7), match(30)], '2026-10-04': [match(3), match(9)] },
        ['04', '03', '02'].map((d) => ({ day: `2026-10-${d}`, count: 2 })),
      );
      render(<App initialPosition={{ day: '2026-10-03', index: 7 }} />);
      await search('cargo');
      await settleFrameTime();
      expect(preloadFrame).not.toHaveBeenCalled();

      // On the day's first match, only « leaves the day. It lands on the
      // start of the day before's last stretch.
      finishLoading();
      await waitFor(() => expect(preloadFrame.mock.calls).toEqual([['2026-10-02', 20]]));

      // On its last, only » does.
      fireEvent.click(screen.getByRole('button', { name: 'Next match on any day' }));
      finishLoading();
      await waitFor(() => expect(preloadFrame.mock.calls).toEqual([['2026-10-02', 20], ['2026-10-04', 3]]));

      // Coming back to one that is ready asks for nothing.
      fireEvent.click(screen.getByRole('button', { name: 'Previous match on any day' }));
      finishLoading();
      await settleFrameTime();
      expect(preloadFrame).toHaveBeenCalledTimes(2);
    });

    it('keeps the last frame up while stepping into another day, until the match has loaded', async () => {
      mockLibrary({ '2026-10-03': 50, '2026-10-04': 100 });
      mockSearch('cargo', { '2026-10-03': [match(7)], '2026-10-04': [match(20)] }, [
        { day: '2026-10-04', count: 1 },
        { day: '2026-10-03', count: 1 },
      ]);
      const { rerender } = render(<App initialPosition={{ day: '2026-10-04', index: 20 }} />);
      await search('cargo');
      finishLoading();
      const ready = { useDay: useDay.getMockImplementation()!, useDayMatches: useDayMatches.getMockImplementation()! };

      // The day loads, then its matches; all along the old frame stays, and
      // the day's last frame is never asked for.
      useDay.mockImplementation(() => ({ day: null, dayError: null }));
      useDayMatches.mockImplementation(() => ({ matches: null, matchesError: null }));
      fireEvent.click(screen.getByRole('button', { name: 'Previous match on any day' }));
      expect(dayPicker()).toHaveTextContent('2026-10-03');
      expect(shownFrame()).toBe(frameUrl('2026-10-04', 20));
      expect(screen.queryByText('Loading…')).not.toBeInTheDocument();
      useDay.mockImplementation(ready.useDay);
      rerender(<App />);
      expect(shownFrame()).toBe(frameUrl('2026-10-04', 20));
      useDayMatches.mockImplementation(ready.useDayMatches);
      rerender(<App />);
      expect(shownFrame()).toBe(frameUrl('2026-10-03', 7));
      await settleFrameTime();
    });

    it('calls the jump off when the scrubber is moved before the matches arrive', async () => {
      mockLibrary({ '2026-10-03': 50, '2026-10-04': 100 });
      mockSearch('cargo', { '2026-10-03': [match(7)], '2026-10-04': [match(20)] }, [
        { day: '2026-10-04', count: 1 },
        { day: '2026-10-03', count: 1 },
      ]);
      const { rerender } = render(<App initialPosition={{ day: '2026-10-04', index: 20 }} />);
      await search('cargo');
      finishLoading();
      const ready = useDayMatches.getMockImplementation()!;
      useDayMatches.mockImplementation(() => ({ matches: null, matchesError: null }));
      fireEvent.click(screen.getByRole('button', { name: 'Previous match on any day' }));

      fireEvent.change(screen.getByRole('slider'), { target: { value: '30' } });
      expect(shownFrame()).toBe(frameUrl('2026-10-03', 30));
      useDayMatches.mockImplementation(ready);
      rerender(<App />);
      expect(position()).toBe('31 / 50');
      await settleFrameTime();
    });

    it('does not step past a day whose matches are still loading', async () => {
      mockLibrary({ '2026-10-02': 50, '2026-10-03': 50, '2026-10-04': 100 });
      mockSearch('cargo', {}, ['04', '03', '02'].map((d) => ({ day: `2026-10-${d}`, count: 1 })));
      useDayMatches.mockImplementation((date: string | null) => ({
        matches: date === '2026-10-04' ? [] : null,
        matchesError: null,
      }));
      render(<App />);
      await search('cargo');
      fireEvent.click(screen.getByRole('button', { name: 'Previous match on any day' }));
      fireEvent.click(screen.getByRole('button', { name: 'Previous match on any day' }));
      expect(dayPicker()).toHaveTextContent('2026-10-03');
      await settleFrameTime();
    });

    it('keeps focus on the step button while the newest day loads', async () => {
      mockLibrary({ '2026-10-03': 50, '2026-10-04': 100 });
      mockSearch('cargo', {}, ['04', '03'].map((d) => ({ day: `2026-10-${d}`, count: 1 })));
      useDayMatches.mockImplementation((date: string | null) => ({
        matches: date === '2026-10-03' ? [] : null,
        matchesError: null,
      }));
      render(<App initialPosition={{ day: '2026-10-03', index: 10 }} />);
      await search('cargo');
      const next = screen.getByRole('button', { name: 'Next match on any day' });
      fireEvent.click(next);
      expect(dayPicker()).toHaveTextContent('2026-10-04');
      // Disabling it would drop its focus, though the day may have more.
      expect(next).toBeEnabled();
      await settleFrameTime();
    });

    it("does not leave the day by the previous search's days", async () => {
      mockLibrary({ '2026-10-03': 50, '2026-10-04': 100 });
      mockSearch('cargo', {});
      // Still what the search before this one found.
      useMatchCounts.mockReturnValue({ counts: [{ day: '2026-10-03', count: 1 }], countsLoading: true });
      render(<App />);
      await search('cargo');
      fireEvent.click(screen.getByRole('button', { name: 'Previous match on any day' }));
      expect(dayPicker()).toHaveTextContent('2026-10-04');
      await settleFrameTime();
    });

    it('forgets the jump to a first match when another day is picked first', async () => {
      mockLibrary({ '2026-10-02': 50, '2026-10-03': 50, '2026-10-04': 100 });
      // 10-02's matches never arrive while it is selected.
      useOcrVersion.mockReturnValue('1');
      useMatchLines.mockReturnValue(null);
      useMatchCounts.mockReturnValue({ counts: [{ day: '2026-10-02', count: 1 }], countsLoading: false });
      useDayMatches.mockImplementation(() => ({ matches: null, matchesError: null }));
      render(<App />);
      await search('cargo');
      fireEvent.click(screen.getByRole('button', { name: /2026-10-02/ }));
      await pickDay('2026-10-03');
      await waitFor(() => expect(position()).toBe('50 / 50'));

      // Now the matches are there, and 10-02 is opened from the picker.
      useDayMatches.mockImplementation((date: string | null) => ({
        matches: date === '2026-10-02' ? [match(7)] : [],
        matchesError: null,
      }));
      await pickDay('2026-10-02');
      await waitFor(() => expect(dayPicker()).toHaveTextContent('2026-10-02'));
      await settleFrameTime();
      expect(position()).toBe('50 / 50');
    });

    it('keeps all but the first few other days in a list that closes again', async () => {
      mockLibrary({ '2026-09-02': 50, '2026-10-04': 100 });
      const counts = ['07', '06', '05', '03', '02', '01'].map((d) => ({ day: `2026-09-${d}`, count: 1 }));
      mockSearch('cargo', { '2026-09-02': [match(7)] }, counts);
      render(<App />);
      await search('cargo');
      expect(screen.queryByRole('button', { name: /2026-09-02/ })).not.toBeInTheDocument();

      fireEvent.click(screen.getByRole('button', { name: /^2 more days/ }));
      expect(await screen.findByRole('button', { name: /2026-09-02/ })).toBeInTheDocument();
      fireEvent.click(screen.getByRole('button', { name: /^2 more days/ }));
      await waitFor(() => expect(screen.queryByRole('button', { name: /2026-09-02/ })).not.toBeInTheDocument());

      // Picking a day from the list opens it and closes the list.
      fireEvent.click(screen.getByRole('button', { name: /^2 more days/ }));
      fireEvent.click(await screen.findByRole('button', { name: /2026-09-02/ }));
      await waitFor(() => expect(dayPicker()).toHaveTextContent('2026-09-02'));
      await waitFor(() => expect(screen.queryByRole('button', { name: /2026-09-01/ })).not.toBeInTheDocument());

      // The open day keeps its place in the list, marked, but isn't counted.
      fireEvent.click(screen.getByRole('button', { name: /^1 more day/ }));
      expect(await screen.findByRole('button', { name: /2026-09-02/ })).toHaveAttribute('aria-current', 'true');
      expect(screen.getByRole('button', { name: /2026-09-01/ })).not.toHaveAttribute('aria-current');
      await settleFrameTime();
    });

    it('opens the list of other days scrolled to the open day', async () => {
      mockLibrary({ '2026-09-02': 50, '2026-10-04': 100 });
      const counts = ['07', '06', '05', '03', '02', '01'].map((d) => ({ day: `2026-09-${d}`, count: 1 }));
      mockSearch('cargo', { '2026-09-02': [match(7)] }, counts);
      // happy-dom does no layout: a 100px list whose rows sit 500px down.
      const box = spyOn(HTMLElement.prototype, 'getBoundingClientRect').mockImplementation(function (
        this: HTMLElement,
      ): DOMRect {
        return this.hasAttribute('aria-current') ? new DOMRect(0, 500, 100, 20) : new DOMRect(0, 0, 100, 100);
      });
      try {
        render(<App initialPosition={{ day: '2026-09-02', index: 7 }} />);
        await search('cargo');
        fireEvent.click(screen.getByRole('button', { name: /^1 more day/ }));
        const row = await screen.findByRole('button', { name: /2026-09-02/ });
        expect(row.parentElement?.scrollTop).toBe(460);
        await settleFrameTime();
      } finally {
        box.mockRestore();
      }
    });
  });

  describe('App filter', () => {
    const apps: DayApps = {
      apps: [
        { name: 'Blender', frames: 7200, ranges: [{ start: 20, end: 22 }, { start: 50, end: 52 }] },
        { name: 'Safari', frames: 90, ranges: [{ start: 0, end: 20 }] },
      ],
    };

    function playButton(): HTMLElement {
      return screen.getByRole('button', { name: /^(Play|Pause)$/ });
    }

    async function pickApp(name: string): Promise<void> {
      fireEvent.click(screen.getByRole('button', { name: 'App' }));
      fireEvent.click(await screen.findByRole('option', { name: new RegExp(`^${name}`) }));
    }

    it("lists the day's apps with how long each was in front", async () => {
      mockLibrary({ '2026-10-04': 100 });
      useDayApps.mockReturnValue(apps);
      render(<App initialPosition={{ day: '2026-10-04', index: 10 }} />);
      expect(screen.getByRole('button', { name: 'App' })).toHaveTextContent('All apps');
      fireEvent.click(screen.getByRole('button', { name: 'App' }));
      const options = await screen.findAllByRole('option');
      expect(options.map((o) => o.textContent)).toEqual(['All apps', 'Blender2h 00m', 'Safari1m']);
      await settleFrameTime();
    });

    it("plays only the app's stretches, jumping over the gaps", async () => {
      mockLibrary({ '2026-10-04': 100 });
      useDayApps.mockReturnValue(apps);
      render(<App initialPosition={{ day: '2026-10-04', index: 10 }} />);
      await waitFor(() => expect(shownFrame()).toBe(frameUrl('2026-10-04', 10)));
      finishLoading();

      // Picking it moves to its next stretch and marks them all.
      await pickApp('Blender');
      expect(screen.getByRole('button', { name: 'App' })).toHaveTextContent('Blender');
      await waitFor(() => expect(shownFrame()).toBe(frameUrl('2026-10-04', 20)));
      expect(screen.getByTestId('app-marks').children).toHaveLength(2);
      finishLoading();

      fireEvent.click(playButton());
      await waitFor(() => expect(shownFrame()).toBe(frameUrl('2026-10-04', 21)));
      finishLoading();
      await waitFor(() => expect(shownFrame()).toBe(frameUrl('2026-10-04', 50)));
      finishLoading();
      await waitFor(() => expect(shownFrame()).toBe(frameUrl('2026-10-04', 51)));
      finishLoading();
      // That was its last stretch.
      await waitFor(() => expect(playButton()).toHaveAccessibleName('Play'));
      expect(position()).toBe('52 / 100');

      // Playing again starts over from its first stretch.
      fireEvent.click(playButton());
      await waitFor(() => expect(shownFrame()).toBe(frameUrl('2026-10-04', 20)));
      expect(playButton()).toHaveAccessibleName('Pause');

      // "All apps" plays everything again.
      fireEvent.click(playButton());
      await pickApp('All apps');
      expect(screen.queryByTestId('app-marks')).toBeNull();
      await settleFrameTime();
    });

    it('stays paused after scrubbing past the last stretch, even once the filter is cleared', async () => {
      mockLibrary({ '2026-10-04': 100 });
      useDayApps.mockReturnValue(apps);
      render(<App initialPosition={{ day: '2026-10-04', index: 10 }} />);
      await waitFor(() => expect(shownFrame()).toBe(frameUrl('2026-10-04', 10)));
      finishLoading();
      await pickApp('Blender');
      await waitFor(() => expect(shownFrame()).toBe(frameUrl('2026-10-04', 20)));
      finishLoading();

      fireEvent.click(playButton());
      expect(playButton()).toHaveAccessibleName('Pause');
      fireEvent.change(screen.getByRole('slider'), { target: { value: '80' } });
      await waitFor(() => expect(playButton()).toHaveAccessibleName('Play'));

      await pickApp('All apps');
      finishLoading();
      await act(() => new Promise((resolve) => setTimeout(resolve, 150)));
      expect(playButton()).toHaveAccessibleName('Play');
      expect(position()).toBe('81 / 100');
      await settleFrameTime();
    });

    it('keeps the app picked on a day it is not on, with nothing to play', async () => {
      mockLibrary({ '2026-10-03': 50, '2026-10-04': 100 });
      useDayApps.mockImplementation((date) =>
        date === '2026-10-04' ? apps : { apps: [] },
      );
      render(<App initialPosition={{ day: '2026-10-04', index: 10 }} />);
      await pickApp('Blender');
      await pickDay('2026-10-03');

      expect(screen.getByRole('button', { name: 'App' })).toHaveTextContent('Blender');
      expect(playButton()).toBeDisabled();
      fireEvent.click(screen.getByRole('button', { name: 'App' }));
      expect(await screen.findByRole('option', { name: /Not on this day/ })).toBeInTheDocument();
      expect(screen.getByText('No app was recorded on this day.')).toBeInTheDocument();
      await settleFrameTime();
    });
  });

  describe('Decoding progress', () => {
    it('pales the stretches of the scrubber that are not decoded yet', async () => {
      let decoded: (date: string) => void = () => {};
      onFramesDecoded.mockImplementation((handler) => {
        decoded = handler;
        return Promise.resolve((): void => {});
      });
      const rest = [{ start: 150, end: 300 }];
      getPendingFrames.mockResolvedValue({ frameCount: 300, ranges: rest, undecoded: rest });
      mockLibrary({ '2026-10-01': 300 }, 'video');
      render(<App />);
      const stretches = (): NodeListOf<HTMLElement> =>
        document.querySelectorAll<HTMLElement>('[data-pending-stretch]');
      await waitFor(() => expect(stretches()).toHaveLength(1));
      expect(stretches()[0].style.left).toBe('50%');
      expect(stretches()[0].style.width).toBe('50%');
      expect(getPendingFrames).toHaveBeenCalledWith('2026-10-01');

      // Read-ahead reports decoding the rest, so the scrubber asks again.
      getPendingFrames.mockResolvedValue({ frameCount: 300, ranges: [], undecoded: [] });
      act(() => decoded('2026-10-01'));
      await waitFor(() => expect(stretches()).toHaveLength(0));
      await settleFrameTime();
    });
  });

  describe('Beta video player', () => {
    const hour = '2026-10-01--09-00-00--hourly.mov';

    function mockVideoDay(videoPlayerBeta: boolean): void {
      getSettings.mockResolvedValue({ updateAutomatically: true, sendErrorReports: false, videoPlayerBeta });
      // Frames 0-199 are an hour of video, 200-299 still screenshots.
      getDayVideos.mockResolvedValue({
        frameCount: 300,
        spans: [{ start: 0, end: 200, file: hour, fps: 15 }],
      });
      mockLibrary({ '2026-10-01': 300 }, 'mixed');
    }

    function video(): HTMLVideoElement | null {
      return document.querySelector('video');
    }

    it('plays the hours kept as video in a video element when turned on', async () => {
      mockVideoDay(true);
      render(<App />);
      await waitFor(() => expect(shownFrame()).toBe(frameUrl('2026-10-01', 299)));
      expect(video()).toBeNull();
      finishLoading();
      await waitFor(() => expect(getDayVideos).toHaveBeenCalledWith('2026-10-01'));
      await act(async () => {});

      fireEvent.keyDown(window, { key: 'ArrowLeft', altKey: true });
      await waitFor(() => expect(video()).not.toBeNull());
      expect(video()?.getAttribute('src')).toBe(videoUrl(hour));
      // The last frame stays up underneath until the video has one.
      expect(shownFrame()).toBe(frameUrl('2026-10-01', 299));
      expect(video()).toHaveClass('invisible');
      // Nothing to decode, so nothing is drawn as pending.
      expect(document.querySelectorAll('[data-pending-stretch]')).toHaveLength(0);
      await settleFrameTime();
    });

    it('falls back to decoded frames when the video will not play', async () => {
      mockVideoDay(true);
      render(<App />);
      await waitFor(() => expect(shownFrame()).toBe(frameUrl('2026-10-01', 299)));
      finishLoading();
      fireEvent.keyDown(window, { key: 'ArrowLeft', altKey: true });
      await waitFor(() => expect(video()).not.toBeNull());

      const consoleError = spyOn(console, 'error').mockImplementation(() => {});
      fireEvent.error(video() as HTMLVideoElement);
      consoleError.mockRestore();
      await waitFor(() => expect(video()).toBeNull());
      await waitFor(() => expect(shownFrame()).toBe(frameUrl('2026-10-01', 199)));
      await settleFrameTime();
    });

    it('keeps the last video frame up until the frame after it has loaded', async () => {
      mockVideoDay(true);
      render(<App />);
      await waitFor(() => expect(shownFrame()).toBe(frameUrl('2026-10-01', 299)));
      finishLoading();
      await waitFor(() => expect(getDayVideos).toHaveBeenCalledWith('2026-10-01'));
      await act(async () => {});
      fireEvent.keyDown(window, { key: 'ArrowLeft', altKey: true });
      await waitFor(() => expect(video()).not.toBeNull());

      // The video loads and lands on frame 199.
      const element = video() as HTMLVideoElement;
      Object.defineProperty(element, 'readyState', { value: 1 });
      fireEvent(element, new Event('loadedmetadata'));
      expect(element.currentTime).toBeCloseTo(199.5 / 15);
      fireEvent(element, new Event('seeked'));
      await waitFor(() => expect(element).not.toHaveClass('invisible'));

      // Back into the screenshots: the video stays up until the image loads.
      fireEvent.keyDown(window, { key: 'ArrowRight' });
      await waitFor(() => expect(shownFrame()).toBe(frameUrl('2026-10-01', 200)));
      expect(video()).toBe(element);
      expect(element).not.toHaveClass('invisible');
      finishLoading();
      await waitFor(() => expect(video()).toBeNull());
      await settleFrameTime();
    });

    it('waits for the match when jumping into a video day', async () => {
      mockVideoDay(true);
      mockLibrary({ '2026-10-01': 200, '2026-10-02': 50 }, 'video');
      getDayVideos.mockImplementation(async (date: string) => ({
        frameCount: 200,
        spans: date === '2026-10-01' ? [{ start: 0, end: 200, file: hour, fps: 15 }] : [],
      }));
      mockSearch('cargo', { '2026-10-01': [match(7)], '2026-10-02': [match(20)] }, [
        { day: '2026-10-02', count: 1 },
        { day: '2026-10-01', count: 1 },
      ]);
      const { rerender } = render(<App initialPosition={{ day: '2026-10-02', index: 20 }} />);
      await search('cargo');
      finishLoading();
      const ready = useDayMatches.getMockImplementation()!;
      useDayMatches.mockImplementation(() => ({ matches: null, matchesError: null }));
      fireEvent.click(screen.getByRole('button', { name: 'Previous match on any day' }));
      await waitFor(() => expect(getDayVideos).toHaveBeenCalledWith('2026-10-01'));
      await act(async () => {});
      expect(video()).toBeNull();
      expect(shownFrame()).toBe(frameUrl('2026-10-02', 20));

      useDayMatches.mockImplementation(ready);
      rerender(<App />);
      expect(video()).toHaveAttribute('aria-label', 'Frame 8');
      await settleFrameTime();
    });

    it('stays off unless turned on', async () => {
      mockVideoDay(false);
      render(<App />);
      await waitFor(() => expect(shownFrame()).toBe(frameUrl('2026-10-01', 299)));
      finishLoading();
      fireEvent.keyDown(window, { key: 'ArrowLeft', altKey: true });
      await waitFor(() => expect(shownFrame()).toBe(frameUrl('2026-10-01', 199)));
      expect(video()).toBeNull();
      expect(getDayVideos).not.toHaveBeenCalled();
      await settleFrameTime();
    });
  });

  describe('Previews while dragging', () => {
    /** A preview for every 15th frame, named after it. */
    function mockPreviews(): void {
      useDayPreviews.mockReturnValue({ at: (index) => `blob:preview-${Math.round(index / 15) * 15}` });
    }

    function preview(): HTMLImageElement | null {
      return screen.queryByTestId('scrub-preview') as HTMLImageElement | null;
    }

    function slider(): HTMLInputElement {
      return screen.getByRole('slider') as HTMLInputElement;
    }

    function drag(to: number): void {
      fireEvent.change(slider(), { target: { value: String(to) } });
    }

    /** Frames `start..end` of the 300 are not decoded yet; everything is previewed. */
    function mockUndecoded(start: number, end: number): void {
      getPendingFrames.mockResolvedValue({ frameCount: 300, ranges: [], undecoded: [{ start, end }] });
    }

    it('shows the nearest preview while dragging and holds the exact frame back', async () => {
      mockPreviews();
      mockUndecoded(0, 300);
      mockLibrary({ '2026-10-01': 300 }, 'video');
      render(<App />);
      await settleFrameTime();
      await waitFor(() => expect(getPendingFrames).toHaveBeenCalled());
      finishLoading();
      expect(shownFrame()).toBe(frameUrl('2026-10-01', 299));
      expect(preview()).toBeNull();

      fireEvent.pointerDown(slider());
      drag(100);
      expect(preview()?.getAttribute('src')).toBe('blob:preview-105');
      drag(40);
      expect(preview()?.getAttribute('src')).toBe('blob:preview-45');
      // Still moving: no exact frame asked for.
      expect(shownFrame()).toBe(frameUrl('2026-10-01', 299));

      // Paused on a frame: the exact frame loads and replaces the preview.
      await waitFor(() => expect(shownFrame()).toBe(frameUrl('2026-10-01', 40)));
      expect(preview()).not.toBeNull();
      finishLoading();
      expect(preview()).toBeNull();
      await settleFrameTime();
    });

    it('keeps the preview after release until the exact frame is in, then lets go', async () => {
      mockPreviews();
      mockUndecoded(0, 300);
      mockLibrary({ '2026-10-01': 300 }, 'video');
      render(<App />);
      await settleFrameTime();
      await waitFor(() => expect(getPendingFrames).toHaveBeenCalled());
      finishLoading();

      fireEvent.pointerDown(slider());
      drag(200);
      fireEvent.pointerUp(window);
      expect(shownFrame()).toBe(frameUrl('2026-10-01', 200));
      expect(preview()?.getAttribute('src')).toBe('blob:preview-195');
      finishLoading();
      expect(preview()).toBeNull();

      // Arrow keys after the drag show exact frames only.
      fireEvent.keyDown(window, { key: 'ArrowLeft' });
      expect(preview()).toBeNull();
      await settleFrameTime();
    });

    it('drags through exact frames where the video is decoded, previews where not', async () => {
      mockPreviews();
      mockUndecoded(150, 300);
      mockLibrary({ '2026-10-01': 300 }, 'video');
      render(<App />);
      await settleFrameTime();
      await waitFor(() => expect(getPendingFrames).toHaveBeenCalled());
      finishLoading();

      fireEvent.pointerDown(slider());
      // Decoded: the exact frame at once, with no preview over it.
      drag(100);
      expect(shownFrame()).toBe(frameUrl('2026-10-01', 100));
      expect(preview()).toBeNull();
      finishLoading();
      drag(101);
      expect(shownFrame()).toBe(frameUrl('2026-10-01', 101));
      expect(preview()).toBeNull();
      finishLoading();

      // Not decoded: the preview, and the exact frame held back.
      drag(200);
      expect(preview()?.getAttribute('src')).toBe('blob:preview-195');
      expect(shownFrame()).toBe(frameUrl('2026-10-01', 101));
      fireEvent.pointerUp(window);
      await settleFrameTime();
    });

    it('holds exact frames back until it knows what is decoded', async () => {
      mockPreviews();
      getPendingFrames.mockReturnValue(new Promise(() => {}));
      mockLibrary({ '2026-10-01': 300 }, 'video');
      render(<App />);
      await settleFrameTime();
      finishLoading();

      fireEvent.pointerDown(slider());
      drag(100);
      expect(preview()?.getAttribute('src')).toBe('blob:preview-105');
      expect(shownFrame()).toBe(frameUrl('2026-10-01', 299));
      fireEvent.pointerUp(window);
      await settleFrameTime();
    });

    it('drags through exact frames where there are no previews', async () => {
      mockLibrary({ '2026-10-01': 300 });
      render(<App />);
      await settleFrameTime();
      finishLoading();

      fireEvent.pointerDown(slider());
      drag(100);
      expect(preview()).toBeNull();
      expect(shownFrame()).toBe(frameUrl('2026-10-01', 100));
      fireEvent.pointerUp(window);
      await settleFrameTime();
    });
  });

  describe('Updates', () => {
    it('shows no Update button until an update is installed', async () => {
      mockLibrary({ '2026-10-04': 3 });
      render(<App />);
      await settleFrameTime();
      expect(screen.queryByRole('button', { name: 'Update' })).not.toBeInTheDocument();
    });

    it('offers an update installed in the background, and relaunches only when clicked', async () => {
      let announce: (version: string) => void = () => {};
      onUpdateReady.mockImplementation((handler) => {
        announce = handler;
        return Promise.resolve((): void => {});
      });
      mockLibrary({ '2026-10-04': 3 });
      render(<App />);
      await settleFrameTime();

      act(() => announce('0.2.40'));
      const button = screen.getByRole('button', { name: 'Update' });
      expect(button).toHaveAttribute('title', 'Relaunch to start version 0.2.40 or newer');
      expect(relaunchIntoUpdate).not.toHaveBeenCalled();

      fireEvent.click(button);
      expect(relaunchIntoUpdate).toHaveBeenCalledTimes(1);
      expect(screen.getByRole('button', { name: 'Updating…' })).toBeDisabled();
    });

    it('offers the update again when relaunching fails', async () => {
      const logged = spyOn(console, 'error').mockImplementation(() => {});
      getInstalledUpdate.mockResolvedValue('0.2.40');
      relaunchIntoUpdate.mockRejectedValueOnce(new Error('no'));
      mockLibrary({ '2026-10-04': 3 });
      render(<App />);
      fireEvent.click(await screen.findByRole('button', { name: 'Update' }));
      expect(await screen.findByRole('button', { name: 'Update' })).toBeEnabled();
      expect(logged).toHaveBeenCalled();
      logged.mockRestore();
    });

    it('offers an update installed before the window opened', async () => {
      getInstalledUpdate.mockResolvedValue('0.2.40');
      mockLibrary({ '2026-10-04': 3 });
      render(<App />);
      expect(await screen.findByRole('button', { name: 'Update' })).toBeInTheDocument();
    });
  });
});
