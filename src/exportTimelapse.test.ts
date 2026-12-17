import { describe, expect, it } from 'bun:test';

import { formatLength, presetRange, suggestedName, toLocalInput, videoSeconds } from './exportTimelapse';

describe('presetRange', () => {
  const now = new Date(2026, 11, 17, 9, 30);

  it('runs from a midnight to now', () => {
    expect(presetRange('today', now, null)).toEqual({ start: '2026-12-17T00:00', end: '2026-12-17T09:31' });
    expect(presetRange('week', now, null).start).toBe('2026-12-11T00:00');
    expect(presetRange('month', now, null).start).toBe('2026-12-01T00:00');
    expect(presetRange('year', now, null).start).toBe('2026-01-01T00:00');
  });

  it('starts "All" at the oldest day', () => {
    expect(presetRange('all', now, '2024-11-13').start).toBe('2024-11-13T00:00');
    expect(presetRange('all', now, null).start).toBe('2026-12-17T00:00');
  });
});

describe('suggestedName', () => {
  it('names the apps and the days, ending the day before a midnight end', () => {
    expect(suggestedName(['Blender'], '2026-01-01T00:00', '2026-12-18T00:00')).toBe('Blender 2026-01-01 to 2026-12-17.mov');
    expect(suggestedName([], '2026-12-17T00:00', '2026-12-18T00:00')).toBe('Timelapse 2026-12-17.mov');
    expect(suggestedName(['Blender', 'Xcode', 'Safari'], '2026-12-17T09:00', '2026-12-17T17:00')).toBe(
      'Blender and 2 more 2026-12-17.mov',
    );
    expect(suggestedName(['A/B'], '2026-12-17T09:00', '2026-12-17T17:00')).toBe('A-B 2026-12-17.mov');
    expect(suggestedName([], '2026-12-17T09:00', '2026-12-17T17:00', 'resolve')).toBe('Timelapse 2026-12-17.xml');
  });
});

describe('lengths', () => {
  it('formats video lengths', () => {
    expect(formatLength(40)).toBe('40s');
    expect(formatLength(750)).toBe('12m 30s');
    expect(formatLength(3900)).toBe('1h 05m');
  });

  it('counts kept frames at 15 fps', () => {
    expect(videoSeconds(150, 1)).toBe(10);
    expect(videoSeconds(150, 4)).toBe(38 / 15);
  });

  it('writes datetime-local values to the minute', () => {
    expect(toLocalInput(new Date(2026, 0, 2, 3, 4, 59))).toBe('2026-01-02T03:04');
  });
});
