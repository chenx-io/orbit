// App self-update domain: settings, polled status snapshot, dialog visibility and the update pipeline actions.
//
// The backend owns the state machine (idle → checking → available → downloading → downloaded → installing);
// this slice only mirrors it via `updatePoll` (called by `useUpdateWatcher` and the dialog) and forwards commands.
import type { StateCreator } from "zustand";
import type { UpdateSettings, UpdateStatus } from "@/data/updateTypes";
import {
  updateCheck,
  updateDownload,
  updateGetSettings,
  updateGetState,
  updateInstall,
  updateRevealDownload,
  updateSetSettings,
} from "@/lib/bridge";
import type { AppState } from "../types";

export interface UpdateSlice {
  updateStatus: UpdateStatus | null;
  updateSettings: UpdateSettings | null;
  updateDialogOpen: boolean;
  setUpdateDialogOpen: (open: boolean) => void;
  /** Load settings + current status (called once on startup and whenever the dialog opens). */
  updateLoad: () => Promise<void>;
  /** Refresh only the status snapshot (polled by the watcher). */
  updatePoll: () => Promise<void>;
  /** Persist changed settings; returns after the backend normalized and stored them. */
  updateSaveSettings: (patch: Partial<UpdateSettings>) => Promise<void>;
  /** Manual "check for updates" click. */
  updateCheckNow: () => Promise<void>;
  /** Start downloading the available update in the background. */
  updateStartDownload: () => Promise<void>;
  /** Install the downloaded update in place (the app restarts on success). */
  updateInstallNow: () => Promise<void>;
  /** Reveal the downloaded installer in the file manager (throws on failure). */
  updateReveal: () => Promise<void>;
}

function messageOf(e: unknown): string {
  return e instanceof Error ? e.message : String(e);
}

/** Merge an action error into the current snapshot so the dialog shows it in the error state. */
function withError(status: UpdateStatus | null, message: string): UpdateStatus {
  return {
    currentVersion: status?.currentVersion ?? "",
    ...status,
    phase: "error",
    error: message,
  } as UpdateStatus;
}

export const createUpdateSlice: StateCreator<AppState, [], [], UpdateSlice> = (
  set,
  get,
) => ({
  updateStatus: null,
  updateSettings: null,
  updateDialogOpen: false,

  setUpdateDialogOpen: (open) => set({ updateDialogOpen: open }),

  updateLoad: async () => {
    try {
      const [settings, status] = await Promise.all([
        updateGetSettings(),
        updateGetState(),
      ]);
      set({ updateSettings: settings, updateStatus: status });
    } catch {
      // Desktop-only feature: never let a failed bootstrap break the app (the watcher only runs on Tauri)
    }
  },

  updatePoll: async () => {
    try {
      const status = await updateGetState();
      const current = get().updateStatus;
      const unchanged =
        current !== null && JSON.stringify(current) === JSON.stringify(status);
      if (!unchanged) set({ updateStatus: status });
      // Keep the settings' last-checked time aligned with the backend (no extra IPC: the status carries it)
      const settings = get().updateSettings;
      if (settings && status.lastCheckedAt !== settings.lastCheckedAt) {
        set({
          updateSettings: { ...settings, lastCheckedAt: status.lastCheckedAt },
        });
      }
    } catch {
      // Transient IPC failure while polling: keep the last snapshot
    }
  },

  updateSaveSettings: async (patch) => {
    const current = get().updateSettings;
    if (!current) return;
    const next = { ...current, ...patch };
    try {
      const saved = await updateSetSettings({
        autoCheck: next.autoCheck,
        checkIntervalMinutes: next.checkIntervalMinutes,
      });
      set({ updateSettings: saved });
      // Enabling auto-check (or shortening the interval) can trigger an immediate backend check
      await get().updatePoll();
    } catch (e) {
      // The caller (dialog) reports this; do not overwrite the update pipeline state with a settings error
      throw new Error(messageOf(e));
    }
  },

  updateCheckNow: async () => {
    try {
      const status = await updateCheck();
      set({ updateStatus: status });
    } catch (e) {
      set({ updateStatus: withError(get().updateStatus, messageOf(e)) });
    }
  },

  updateStartDownload: async () => {
    try {
      await updateDownload();
      await get().updatePoll();
    } catch (e) {
      set({ updateStatus: withError(get().updateStatus, messageOf(e)) });
    }
  },

  updateInstallNow: async () => {
    try {
      await updateInstall();
    } catch (e) {
      // The backend sets the `error` phase itself; pull it for display
      await get().updatePoll();
      const status = get().updateStatus;
      if (!status?.error) {
        set({ updateStatus: withError(status, messageOf(e)) });
      }
    }
  },

  updateReveal: async () => {
    await updateRevealDownload();
  },
});
