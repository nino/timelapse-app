import { Popover, PopoverButton, PopoverPanel } from "@headlessui/react";
import React from "react";

import { focusRing, menuItem, menuPanel, segmentButton } from "./ui";

// How many other days the find bar names before folding the rest away.
const OTHER_DAYS_SHOWN = 4;

/**
 * The other days the searched text appears on, as links to them. The first
 * few are chips in a row; the rest sit in a scrollable list behind "N more
 * days", so a word found on hundreds of days never pushes the frame away.
 * The open day keeps its place in that list, highlighted, and the list opens
 * scrolled to it, so going through the days one by one means picking the row
 * next to it each time. At the end of the row, buttons step through the
 * matches of every day.
 */
export function OtherDays({
  counts,
  selectedDay,
  today,
  onPick,
  onPrevious,
  onNext,
}: {
  /** Every day with matches, newest first, the open one included. */
  counts: Array<{ day: string; count: number }>;
  selectedDay: string | null;
  today: string;
  onPick: (date: string) => void;
  /** Step to the previous or next match on any day; null when there is none. */
  onPrevious: (() => void) | null;
  onNext: (() => void) | null;
}): React.ReactNode {
  const others = counts.filter(({ day }) => day !== selectedDay);
  if (others.length === 0) return null;
  const shown = others.slice(0, OTHER_DAYS_SHOWN);
  const hiddenCount = others.length - shown.length;
  // Everything older than the last chip, which can include the open day.
  const listed = counts.slice(counts.indexOf(shown[shown.length - 1]) + 1);
  const label = (day: string): string => (day === today ? "Today" : day);
  return (
    <nav aria-label="Other days with matches" className="mt-2 flex items-start gap-2 text-sm">
      <div className="flex min-w-0 flex-1 flex-wrap items-center gap-2">
        <span className="text-muted-fg">Also on</span>
        {shown.map(({ day, count }) => (
          <button
            key={day}
            type="button"
            onClick={() => onPick(day)}
            className={`flex items-center gap-1.5 px-2.5 py-0.5 bg-card border border-border rounded-full transition-colors hover:bg-muted ${focusRing}`}
          >
            {label(day)}
            <span className="text-muted-fg tabular-nums">{count}</span>
          </button>
        ))}
        {hiddenCount > 0 && (
          <Popover>
            <PopoverButton
              className={`flex items-center gap-1.5 rounded-full px-2.5 py-0.5 font-medium text-fg transition-colors hover:bg-muted data-open:bg-muted ${focusRing}`}
            >
              {hiddenCount === 1 ? "1 more day" : `${hiddenCount} more days`}
              <svg width="10" height="10" viewBox="0 0 10 10" fill="none" stroke="currentColor" strokeWidth="1.5" aria-hidden="true">
                <path d="m2.5 4 2.5 2.5L7.5 4" />
              </svg>
            </PopoverButton>
            {/* Styled like the dropdowns' lists. Headless UI sets the max-height
                inline: this variable, or less when the window is shorter. */}
            <PopoverPanel
              anchor={{ to: "bottom start", gap: 4 }}
              className={`${menuPanel} [--anchor-max-height:24rem] min-w-44`}
            >
              {({ close }): React.ReactElement => (
                <>
                  {listed.map(({ day, count }) => {
                    const selected = day === selectedDay;
                    return (
                      <button
                        key={day}
                        ref={selected ? centreInList : undefined}
                        type="button"
                        aria-current={selected || undefined}
                        onClick={() => {
                          if (!selected) onPick(day);
                          close();
                        }}
                        className={`${menuItem} w-full justify-between px-2.5 ${
                          selected
                            ? `bg-primary font-semibold text-primary-fg ${focusRing}`
                            : "outline-none hover:bg-muted focus-visible:bg-muted"
                        }`}
                      >
                        {label(day)}
                        <span className={selected ? undefined : "text-muted-fg"}>{count}</span>
                      </button>
                    );
                  })}
                </>
              )}
            </PopoverPanel>
          </Popover>
        )}
      </div>
      <div className="flex h-6.5 shrink-0 rounded-xl border border-border bg-card">
        <button
          type="button"
          aria-label="Previous match on any day"
          title="Previous match on any day (⇧⌘Enter)"
          disabled={onPrevious === null}
          onClick={onPrevious ?? undefined}
          className={`${segmentButton} rounded-l-[11px]`}
        >
          <svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2" aria-hidden="true">
            <path d="m11 18-6-6 6-6M19 18l-6-6 6-6" />
          </svg>
        </button>
        <button
          type="button"
          aria-label="Next match on any day"
          title="Next match on any day (⌘Enter)"
          disabled={onNext === null}
          onClick={onNext ?? undefined}
          className={`${segmentButton} rounded-r-[11px] border-l border-border`}
        >
          <svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2" aria-hidden="true">
            <path d="m13 18 6-6-6-6M5 18l6-6-6-6" />
          </svg>
        </button>
      </div>
    </nav>
  );
}

/**
 * A ref callback that scrolls a row to the middle of its list. It sets the
 * list's own scroll position because `scrollIntoView` could also scroll the
 * page while the list is still being placed. In a short window the list
 * shrinks to fit just after it opens, which can push the row out of sight, so
 * the row is centred again whenever the list's size changes.
 */
function centreInList(row: HTMLElement | null): (() => void) | undefined {
  const list = row?.parentElement;
  if (!row || !list) return undefined;
  const centre = (): void => {
    const rowBox = row.getBoundingClientRect();
    const listBox = list.getBoundingClientRect();
    list.scrollTop += rowBox.top + rowBox.height / 2 - (listBox.top + listBox.height / 2);
  };
  centre();
  const resized = new ResizeObserver(centre);
  resized.observe(list);
  return () => resized.disconnect();
}
