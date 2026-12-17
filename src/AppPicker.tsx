import { Listbox, ListboxButton, ListboxOptions } from "@headlessui/react";
import React from "react";

import { formatFrames, type DayApps } from "./apps";
import { Chevron, DropdownOption, passShortcutsOn } from "./Dropdown";
import { useTimeout } from "./hooks/useTimeout";
import { dropdownButton, menuPanel } from "./ui";

// How long a picked app stays crossed out while the next day's apps load, so
// stepping between days it isn't on doesn't flash it un-crossed.
const MISSING_HOLD_MS = 200;

/**
 * The app filter beside the find bar, built like the day picker: "All apps",
 * then the day's apps, most-used first, with how long each was in front.
 * A picked app stays picked on other days, even ones it isn't on.
 */
export function AppPicker({
  dayApps,
  value,
  onChange,
}: {
  /** Null while the day's apps load. */
  dayApps: DayApps | null;
  value: string | null;
  onChange: (app: string | null) => void;
}): React.ReactNode {
  const apps = dayApps?.apps ?? [];
  const missing = useHeldMissing(
    value,
    dayApps === null ? null : value !== null && !apps.some((app) => app.name === value),
  );
  return (
    <Listbox value={value} onChange={onChange}>
      <ListboxButton
        aria-label="App"
        onKeyPressCapture={passShortcutsOn}
        title="Only play the times an app was in front"
        className={`${dropdownButton} max-w-48 pl-3 ${
          value === null ? "text-muted-fg" : "font-medium text-fg"
        }`}
      >
        <svg width="15" height="15" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2" aria-hidden="true" className="shrink-0 text-muted-fg">
          <rect x="3" y="4" width="18" height="16" rx="3" />
          <path d="M3 9h18" />
        </svg>
        <span className={`truncate ${missing ? "line-through decoration-muted-fg" : ""}`}>
          {value ?? "All apps"}
        </span>
        <Chevron />
      </ListboxButton>
      <ListboxOptions
        anchor={{ to: "bottom end", gap: 4 }}
        className={`${menuPanel} w-64`}
      >
        <AppOption value={null} label="All apps" />
        {missing && value !== null && <AppOption value={value} label={value} detail="Not on this day" />}
        {apps.map((app) => (
          <AppOption key={app.name} value={app.name} label={app.name} detail={formatFrames(app.frames)} />
        ))}
        {dayApps !== null && apps.length === 0 && (
          <p className="px-2.5 py-1.5 text-muted-fg">
            No app was recorded on this day.
          </p>
        )}
      </ListboxOptions>
    </Listbox>
  );
}

function AppOption({
  value,
  label,
  detail,
}: {
  value: string | null;
  label: string;
  detail?: string;
}): React.ReactNode {
  return (
    <DropdownOption value={value}>
      <span className="min-w-0 flex-1 truncate">{label}</span>
      {detail !== undefined && (
        <span className="shrink-0 text-xs font-normal text-muted-fg">{detail}</span>
      )}
    </DropdownOption>
  );
}

/**
 * Whether `value` is crossed out: `known` once the day's apps are in, and
 * while they load (`known` null), what it last was for this same `value`, for
 * up to MISSING_HOLD_MS.
 */
function useHeldMissing(value: string | null, known: boolean | null): boolean {
  const [last, setLast] = React.useState<{ value: string | null; missing: boolean }>({ value, missing: false });
  const [holdOver, setHoldOver] = React.useState(false);
  const loading = known === null;
  if (!loading && (last.value !== value || last.missing !== known)) setLast({ value, missing: known });
  if (!loading && holdOver) setHoldOver(false);
  useTimeout(() => setHoldOver(true), loading && last.missing ? MISSING_HOLD_MS : null);
  if (!loading) return known;
  return last.value === value && last.missing && !holdOver;
}
