// App self-update types: mirrors the payloads of the Rust `commands::update` module.

/** Update pipeline phase. */
export type UpdatePhase =
  | "idle"
  | "checking"
  | "upToDate"
  | "available"
  | "downloading"
  | "downloaded"
  | "installing"
  | "error";

/** Release information of a newer version (from the GitHub release). */
export interface UpdateReleaseInfo {
  version: string;
  tag: string;
  notes: string;
  publishedAt?: string;
  htmlUrl: string;
  /** Installer asset selected for this platform. */
  assetName: string;
  assetSize: number;
}

export interface UpdateDownloadProgress {
  downloaded: number;
  total: number;
  /** 0..=100 */
  percent: number;
}

/** Backend update state snapshot (polled). */
export interface UpdateStatus {
  currentVersion: string;
  phase: UpdatePhase;
  error?: string;
  release?: UpdateReleaseInfo;
  progress?: UpdateDownloadProgress;
  lastCheckedAt?: number;
  /** Local path of the verified download (present once downloaded). */
  downloadedPath?: string;
}

/** Update feature settings (persisted by the backend in `<app_data_dir>/update_settings.json`). */
export interface UpdateSettings {
  autoCheck: boolean;
  checkIntervalMinutes: number;
  lastCheckedAt?: number;
}

/** Settings payload accepted by the backend (never carries the backend-maintained `lastCheckedAt`). */
export interface UpdateSettingsInput {
  autoCheck: boolean;
  checkIntervalMinutes: number;
}

/** Selectable auto-check intervals, in minutes. */
export const UPDATE_INTERVAL_OPTIONS = [30, 60, 180, 360, 720, 1440] as const;
