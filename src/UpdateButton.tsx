import React from "react";

import { useInstalledUpdate } from "./hooks/useInstalledUpdate";
import { primaryButton } from "./ui";
import { relaunchIntoUpdate } from "./updates";

/**
 * Shown once an update has been installed in the background. Clicking it
 * relaunches, after installing a newer release if one has come out since; that
 * can take a while, so the button says it is working.
 */
export function UpdateButton(): React.JSX.Element | null {
  const installedUpdate = useInstalledUpdate();
  const [updating, setUpdating] = React.useState(false);
  if (installedUpdate === null) return null;

  return (
    <button
      type="button"
      title={updating ? "Relaunching into the newest version" : `Relaunch to start version ${installedUpdate} or newer`}
      disabled={updating}
      onClick={(): void => {
        setUpdating(true);
        relaunchIntoUpdate().catch((error: unknown) => {
          console.error("Error relaunching into the update:", error);
          setUpdating(false);
        });
      }}
      className={`h-7.5 shrink-0 text-sm ${primaryButton}`}
    >
      {updating ? "Updating…" : "Update"}
    </button>
  );
}
