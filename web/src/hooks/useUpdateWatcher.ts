// Global update watcher (desktop only): loads the update settings once, polls the backend update snapshot and
// raises a toast when a newer release is discovered (or when its download finishes) while the dialog is closed.
//
// Polling instead of Tauri events mirrors the AI event stream: a background emit contends with the window
// message loop (see the ai.rs module header).
import { useEffect } from "react";
import { toast } from "sonner";
import { isTauri } from "@/lib/bridge";
import { tFormat } from "@/lib/localeDict";
import { useAppStore } from "@/store/useStore";

/** Idle poll interval: keeps the menu-bar badge honest without noticeable IPC traffic. */
const IDLE_POLL_MS = 5_000;
/** While a check / download / install is running: smooth progress updates. */
const BUSY_POLL_MS = 600;

export function useUpdateWatcher(): void {
  const setUpdateDialogOpen = useAppStore((s) => s.setUpdateDialogOpen);

  useEffect(() => {
    if (!isTauri()) return;
    void useAppStore.getState().updateLoad();

    let stopped = false;
    let timer: ReturnType<typeof setTimeout> | undefined;
    let notifiedAvailable: string | null = null;
    let notifiedDownloaded: string | null = null;

    const tick = async () => {
      if (stopped) return;
      await useAppStore.getState().updatePoll();
      if (stopped) return;
      const state = useAppStore.getState();
      const status = state.updateStatus;
      const phase = status?.phase;
      const release = status?.release;
      const dialogOpen = state.updateDialogOpen;

      if (
        phase === "available" &&
        release &&
        notifiedAvailable !== release.version
      ) {
        notifiedAvailable = release.version;
        notifiedDownloaded = null;
        if (!dialogOpen) {
          toast.info(tFormat("update.toast.available", release.version), {
            duration: 12_000,
            action: {
              label: tFormat("update.view"),
              onClick: () => setUpdateDialogOpen(true),
            },
          });
        }
      }
      if (
        phase === "downloaded" &&
        release &&
        notifiedDownloaded !== release.version
      ) {
        notifiedDownloaded = release.version;
        if (!dialogOpen) {
          toast.success(tFormat("update.toast.downloaded", release.version), {
            duration: 12_000,
            action: {
              label: tFormat("update.installNow"),
              onClick: () => {
                setUpdateDialogOpen(true);
                void useAppStore.getState().updateInstallNow();
              },
            },
          });
        }
      }

      const busy =
        phase === "checking" ||
        phase === "downloading" ||
        phase === "installing";
      timer = setTimeout(() => void tick(), busy ? BUSY_POLL_MS : IDLE_POLL_MS);
    };
    timer = setTimeout(() => void tick(), 400);
    return () => {
      stopped = true;
      if (timer) clearTimeout(timer);
    };
  }, [setUpdateDialogOpen]);
}
