// Self-update bridge (desktop only).
//
// Like the AI event stream, update state is **polled** (`updateGetState`) instead of pushed from Rust:
// a background-thread emit contends with the window message loop for the webview lock (see ai.ts).
import type {
  UpdateSettings,
  UpdateSettingsInput,
  UpdateStatus,
} from "@/data/updateTypes";
import { t } from "@/lib/localeDict";
import { isTauri, tauriInvoke } from "./client";

function ensureDesktop(): void {
  if (!isTauri()) throw new Error(t("update.desktopOnly"));
}

/** Read the update settings (auto-check toggle / interval / last check time). */
export async function updateGetSettings(): Promise<UpdateSettings> {
  ensureDesktop();
  return tauriInvoke<UpdateSettings>("update_get_settings");
}

/** Save the update settings; returns the normalized settings stored by the backend. */
export async function updateSetSettings(
  settings: UpdateSettingsInput,
): Promise<UpdateSettings> {
  ensureDesktop();
  return tauriInvoke<UpdateSettings>("update_set_settings", { settings });
}

/** Poll the current update state snapshot. */
export async function updateGetState(): Promise<UpdateStatus> {
  ensureDesktop();
  return tauriInvoke<UpdateStatus>("update_get_state");
}

/** Check for a newer release now (network / platform failures come back as the `error` phase). */
export async function updateCheck(): Promise<UpdateStatus> {
  ensureDesktop();
  return tauriInvoke<UpdateStatus>("update_check");
}

/** Start downloading the available update (runs in the background; poll `updateGetState` for progress). */
export async function updateDownload(): Promise<void> {
  ensureDesktop();
  await tauriInvoke("update_download");
}

/** Install the verified download in place, restart the app and exit (resolves only on failure paths). */
export async function updateInstall(): Promise<void> {
  ensureDesktop();
  await tauriInvoke("update_install");
}

/** Reveal the downloaded installer in the file manager. */
export async function updateRevealDownload(): Promise<void> {
  ensureDesktop();
  await tauriInvoke("update_reveal_download");
}
