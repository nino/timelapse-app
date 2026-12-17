import { describe, expect, it } from 'bun:test';
import { render, screen, waitFor } from '@testing-library/react';
import React from 'react';

import type { DayApps } from './apps';
import { AppPicker } from './AppPicker';

const withSafari: DayApps = { apps: [{ name: 'Safari', frames: 90, ranges: [{ start: 0, end: 20 }] }] };
const withoutSafari: DayApps = { apps: [{ name: 'Blender', frames: 90, ranges: [{ start: 0, end: 20 }] }] };

function label(): HTMLElement {
  return screen.getByText('Safari');
}

function crossedOut(): boolean {
  return label().classList.contains('line-through');
}

function Picker({ dayApps, value = 'Safari' }: { dayApps: DayApps | null; value?: string | null }): React.ReactNode {
  return <AppPicker dayApps={dayApps} value={value} onChange={(): void => {}} />;
}

describe('AppPicker', () => {
  it("crosses out a picked app the day doesn't have", () => {
    const { rerender } = render(<Picker dayApps={withoutSafari} />);
    expect(crossedOut()).toBe(true);
    rerender(<Picker dayApps={withSafari} />);
    expect(crossedOut()).toBe(false);
  });

  it('keeps it crossed out while the next day loads, until that day is known', () => {
    const { rerender } = render(<Picker dayApps={withoutSafari} />);
    rerender(<Picker dayApps={null} />);
    expect(crossedOut()).toBe(true);
    rerender(<Picker dayApps={withSafari} />);
    expect(crossedOut()).toBe(false);
  });

  it('stops holding the crossed-out state after a short while', async () => {
    const { rerender } = render(<Picker dayApps={withoutSafari} />);
    rerender(<Picker dayApps={null} />);
    expect(crossedOut()).toBe(true);
    await waitFor(() => expect(crossedOut()).toBe(false), { timeout: 1000 });
    // The next load starts with nothing to hold.
    rerender(<Picker dayApps={withoutSafari} />);
    expect(crossedOut()).toBe(true);
  });

  it("doesn't cross out an app that was on the previous day while the next loads", () => {
    const { rerender } = render(<Picker dayApps={withSafari} />);
    rerender(<Picker dayApps={null} />);
    expect(crossedOut()).toBe(false);
  });

  it("doesn't carry the state over to a different app", () => {
    const { rerender } = render(<Picker dayApps={withoutSafari} value="Xcode" />);
    rerender(<Picker dayApps={null} value="Safari" />);
    expect(crossedOut()).toBe(false);
  });
});
