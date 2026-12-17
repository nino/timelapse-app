import { Dialog, DialogBackdrop, DialogPanel, DialogTitle } from "@headlessui/react";
import React from "react";

import { formatFrames } from "./apps";
import { ensureError } from "./errors";
import {
  cancelExport,
  chooseExportFile,
  formatLength,
  getExportApps,
  getExportStatus,
  isRunning,
  isUnseenEnd,
  markEndSeen,
  onExportProgress,
  presetRange,
  PRESETS,
  FORMATS,
  SPEEDS,
  startExport,
  suggestedName,
  videoSeconds,
  type ExportFormat,
  type ExportStatus,
  type RangePreset,
} from "./exportTimelapse";
import { useAnswer } from "./hooks/useAnswer";
import { useMountEffect } from "./hooks/useMountEffect";
import { useTauriEvent } from "./hooks/useTauriEvent";
import { SegmentedControl } from "./SegmentedControl";
import { fieldFrame, focusRing, plainButton, primaryButton } from "./ui";

/**
 * File → Export Timelapse… (⌘E): pick a span of time and, optionally, the
 * apps whose stretches to keep, and Rust encodes one video of it
 * (`export.rs`). The export carries on if the dialog is closed; opening it
 * again shows how far it has got.
 */
export function ExportDialog({
  onClose,
  firstDay,
}: {
  onClose: () => void;
  /** The library's oldest day, `YYYY-MM-DD`, where "All" starts. */
  firstDay: string | null;
}): React.ReactNode {
  const [range, setRange] = React.useState(() => presetRange("year", new Date(), firstDay));
  // The preset `range` came from; editing a date leaves none picked.
  const [preset, setPreset] = React.useState<RangePreset | "">("year");
  const [apps, setApps] = React.useState<Array<string>>([]);
  const [filter, setFilter] = React.useState("");
  const [step, setStep] = React.useState(1);
  const [format, setFormat] = React.useState<ExportFormat>("video");
  const [status, setStatus] = React.useState<ExportStatus | null>(null);
  const [error, setError] = React.useState<string | null>(null);

  useMountEffect(() => {
    getExportStatus().then(
      (current) => {
        // A progress event that came in first is newer. An export that
        // ended while the dialog was closed is shown once, so a failure
        // isn't lost.
        if (isRunning(current) || isUnseenEnd(current)) setStatus((shown) => shown ?? current);
      },
      (e: unknown) => console.error("Could not read the export status:", e),
    );
  });
  useTauriEvent(onExportProgress, setStatus, "export progress");

  const validRange = range.start !== "" && range.end !== "" && range.end > range.start;
  const key = validRange ? `${range.start}|${range.end}` : null;
  const { value: appList, error: appsError } = useAnswer(key, "", () => getExportApps(range.start, range.end));
  const shownApps = (appList ?? []).filter((app) => app.name.toLowerCase().includes(filter.trim().toLowerCase()));
  const chosenFrames = (appList ?? []).filter((app) => apps.includes(app.name)).reduce((sum, app) => sum + app.frames, 0);

  const running = isRunning(status);
  const close = (): void => {
    markEndSeen(status);
    onClose();
  };

  const exportVideo = async (): Promise<void> => {
    setError(null);
    try {
      const output = await chooseExportFile(suggestedName(apps, range.start, range.end, format), format);
      if (output === null) return;
      await startExport({ start: range.start, end: range.end, apps, step: format === "video" ? step : 1, output, format });
    } catch (e) {
      setError(ensureError(e).message);
    }
  };

  return (
    <Dialog open onClose={close} className="relative z-20">
      <DialogBackdrop className="fixed inset-0 bg-black/30" />
      <div className="fixed inset-0 flex items-center justify-center p-6">
        <DialogPanel className="flex max-h-full w-[32rem] flex-col gap-4 overflow-y-auto rounded-2xl border border-border bg-card p-5 text-sm text-fg">
          <DialogTitle className="text-base font-semibold">Export timelapse</DialogTitle>

          {status !== null && status.state !== "cancelled" ? (
            <Progress
              status={status}
              onDone={(): void => {
                markEndSeen(status);
                setStatus(null);
              }}
            />
          ) : (
            <>
              <section className="flex flex-col gap-2">
                <h3 className="font-medium">Time</h3>
                <SegmentedControl<RangePreset | "">
                  label="Time span"
                  options={PRESETS}
                  value={preset}
                  onChange={(next): void => {
                    if (next === "") return;
                    setPreset(next);
                    setRange(presetRange(next, new Date(), firstDay));
                  }}
                />
                <div className="flex items-center gap-2">
                  <DateField label="From" value={range.start} onChange={(start): void => {
                      setPreset("");
                      setRange({ ...range, start });
                    }} />
                  <span className="text-muted-fg">to</span>
                  <DateField label="To" value={range.end} onChange={(end): void => {
                      setPreset("");
                      setRange({ ...range, end });
                    }} />
                </div>
                {!validRange && <p className="text-danger">The end must be after the start.</p>}
              </section>

              <section className="flex flex-col gap-2">
                <div className="flex items-baseline justify-between">
                  <h3 className="font-medium">Apps</h3>
                  <span className="text-xs text-muted-fg">
                    {apps.length === 0 ? "All apps, everything captured" : `${apps.length} picked`}
                    {apps.length > 0 && (
                      <button type="button" onClick={(): void => setApps([])} className={`ml-2 rounded-md underline underline-offset-2 hover:text-fg ${focusRing}`}>
                        Clear
                      </button>
                    )}
                  </span>
                </div>
                <label className={`${fieldFrame} flex h-7.5 items-center px-2.5`}>
                  <input
                    type="search"
                    aria-label="Filter apps"
                    placeholder="Filter apps"
                    value={filter}
                    onChange={(e): void => setFilter(e.target.value)}
                    className="min-w-0 flex-1 bg-transparent outline-none select-text placeholder:text-muted-fg"
                  />
                </label>
                <ul aria-label="Apps" className="h-48 overflow-y-auto rounded-xl border border-border p-1">
                  {shownApps.map((app) => (
                    <li key={app.name}>
                      <label className="flex h-7 cursor-default items-center gap-2 rounded-[11px] px-2 hover:bg-muted">
                        <input
                          type="checkbox"
                          checked={apps.includes(app.name)}
                          onChange={(e): void =>
                            setApps(e.target.checked ? [...apps, app.name] : apps.filter((name) => name !== app.name))
                          }
                          className={`size-4 shrink-0 rounded accent-primary ${focusRing}`}
                        />
                        <span className="min-w-0 flex-1 truncate">{app.name}</span>
                        <span className="shrink-0 text-xs text-muted-fg tabular-nums">{formatFrames(app.frames)}</span>
                      </label>
                    </li>
                  ))}
                  {appList !== null && shownApps.length === 0 && (
                    <li className="px-2 py-1.5 text-muted-fg">
                      {appList.length === 0 ? "No app was recorded on these days." : "No app matches."}
                    </li>
                  )}
                  {appsError && <li className="px-2 py-1.5 text-danger">Could not list the apps: {appsError.message}</li>}
                </ul>
              </section>

              <section className="flex flex-col gap-2">
                <h3 className="font-medium">Export as</h3>
                <SegmentedControl label="Export as" options={FORMATS} value={format} onChange={setFormat} />
              </section>

              {format === "video" ? (
                <section className="flex flex-col gap-2">
                  <h3 className="font-medium">Each second of video shows</h3>
                  <SegmentedControl label="Speed" options={SPEEDS} value={step} onChange={setStep} />
                  {apps.length > 0 && (
                    <p className="text-muted-fg">
                      About {formatFrames(chosenFrames)} in front, so about {formatLength(videoSeconds(chosenFrames, step))} of video.
                    </p>
                  )}
                </section>
              ) : (
                <p className="text-muted-fg">
                  A timeline at 15 fps, one frame per second captured, with a marker at each day; set the speed in Resolve.
                  Its clips play the videos in your timelapse library where they are, so nothing is copied; screenshots
                  not yet converted are encoded into a media folder beside it.
                </p>
              )}

              {(error ?? status?.error) && <p className="text-danger">{error ?? status?.error}</p>}
              <div className="flex justify-end gap-2">
                <button type="button" onClick={close} className={plainButton}>
                  Close
                </button>
                <button type="button" disabled={!validRange || running} onClick={(): void => void exportVideo()} className={primaryButton}>
                  Export…
                </button>
              </div>
            </>
          )}
        </DialogPanel>
      </div>
    </Dialog>
  );
}

function DateField({
  label,
  value,
  onChange,
}: {
  label: string;
  value: string;
  onChange: (value: string) => void;
}): React.ReactNode {
  return (
    <label className={`${fieldFrame} flex h-7.5 min-w-0 flex-1 items-center px-2.5`}>
      <input
        type="datetime-local"
        aria-label={label}
        value={value}
        onChange={(e): void => onChange(e.target.value)}
        className="min-w-0 flex-1 bg-transparent tabular-nums outline-none select-text"
      />
    </label>
  );
}

/** How the export is going, or how it ended. */
function Progress({ status, onDone }: { status: ExportStatus; onDone: () => void }): React.ReactNode {
  const percent = status.total > 0 ? Math.floor((status.done / status.total) * 100) : 0;
  if (status.state === "done") {
    return (
      <>
        <p>
          Saved to <span className="break-all font-medium select-text">{status.output}</span>.
          {status.output.toLowerCase().endsWith(".xml") && " In Resolve, open it with File → Import → Timeline…"}
          {status.skipped > 0 && ` ${status.skipped} source files could not be read and were left out.`}
        </p>
        <div className="flex justify-end">
          <button type="button" onClick={onDone} className={plainButton}>
            Export another
          </button>
        </div>
      </>
    );
  }
  if (status.state === "failed") {
    return (
      <>
        <p className="text-danger">The export failed: {status.error}</p>
        <div className="flex justify-end">
          <button type="button" onClick={onDone} className={plainButton}>
            Back
          </button>
        </div>
      </>
    );
  }
  const what =
    status.state === "planning"
      ? status.total > 0
        ? `Finding frames: day ${status.done} of ${status.total}`
        : "Finding frames"
      : `Encoding: ${status.done.toLocaleString()} of ${status.total.toLocaleString()} frames`;
  return (
    <>
      <p>{what}</p>
      <span
        role="progressbar"
        aria-label="Export progress"
        aria-valuemin={0}
        aria-valuemax={100}
        aria-valuenow={percent}
        className="h-1.5 w-full overflow-hidden rounded-full bg-track"
      >
        <span className="block h-full bg-primary" style={{ width: `${percent}%` }} />
      </span>
      <p className="text-muted-fg">You can close this; the export carries on.</p>
      <div className="flex justify-end">
        <button type="button" onClick={(): void => void cancelExport()} className={plainButton}>
          Cancel export
        </button>
      </div>
    </>
  );
}
