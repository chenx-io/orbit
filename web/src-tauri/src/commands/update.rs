//! App self-update (desktop only): settings, checking GitHub Releases, downloading + verifying the installer
//! and installing it in place over the running app.
//!
//! Transport model: **no Tauri event push** (see the module header of `ai.rs` - a background `app.emit` contends
//! with the webview's window message loop). The backend keeps the update state in memory and the frontend polls
//! `update_get_state`; the only output is a state snapshot, so a slow network never blocks the UI thread.
//!
//! Update pipeline:
//! 1. `update_check` (manual) or the background loop (auto, governed by [`UpdateSettings`]) calls the GitHub
//!    Releases API, compares the tag against the running version (semver) and selects the asset for this platform;
//! 2. `update_download` streams that asset into `<app_data_dir>/updates/`, reporting progress, and verifies the
//!    SHA256 against the release's `SHA256SUMS` (the same file `install.sh` / `install.ps1` use);
//! 3. `update_install` replaces the running installation in place (NSIS silent install on Windows, bundle swap on
//!    macOS, `dpkg -i` / `rpm -U` through pkexec on Linux), restarts the app and exits the current process.
//!
//! Settings live in `<app_data_dir>/update_settings.json`, independent from the workspace snapshot (they are
//! app-level, per machine, and must survive "clear data").

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tauri::{AppHandle, State};
use tokio::io::AsyncWriteExt;

use crate::state::AppState;

/// GitHub repository that hosts releases (`install.sh` / Cargo.toml use the same).
pub const REPO: &str = "chenx-io/orbit";
const API_LATEST_URL: &str = "https://api.github.com/repos/chenx-io/orbit/releases/latest";
/// Public release page worth a 302 to the latest tag; not subject to the API's unauthenticated rate limit.
const RELEASE_LATEST_URL: &str = "https://github.com/chenx-io/orbit/releases/latest";
const RELEASE_DOWNLOAD_BASE: &str = "https://github.com/chenx-io/orbit/releases/download";

/// Default auto-check interval: every 6 hours.
pub const DEFAULT_CHECK_INTERVAL_MINUTES: u64 = 6 * 60;
/// Minimum auto-check interval (30 minutes): keeps unauthenticated GitHub API usage well below its 60 req/h limit.
pub const MIN_CHECK_INTERVAL_MINUTES: u64 = 30;
/// Maximum auto-check interval (7 days).
pub const MAX_CHECK_INTERVAL_MINUTES: u64 = 7 * 24 * 60;
/// On first enabled start, wait a little so the first paint / snapshot load is not competing with the request.
const AUTO_CHECK_STARTUP_DELAY_MS: u64 = 8_000;

fn default_true() -> bool {
    true
}

fn default_interval() -> u64 {
    DEFAULT_CHECK_INTERVAL_MINUTES
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Update feature settings, persisted to `<app_data_dir>/update_settings.json`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct UpdateSettings {
    /// Check for updates automatically on startup and every `check_interval_minutes`.
    #[serde(default = "default_true")]
    pub auto_check: bool,
    /// Auto-check interval in minutes (clamped to `MIN..=MAX`).
    #[serde(default = "default_interval")]
    pub check_interval_minutes: u64,
    /// Time (ms since epoch) of the last check attempt. Maintained by the backend so the interval survives restarts;
    /// ignored when the frontend saves settings.
    #[serde(default)]
    pub last_checked_at: Option<i64>,
}

impl Default for UpdateSettings {
    fn default() -> Self {
        Self {
            auto_check: true,
            check_interval_minutes: DEFAULT_CHECK_INTERVAL_MINUTES,
            last_checked_at: None,
        }
    }
}

impl UpdateSettings {
    /// Clamp out-of-range intervals (hand-edited file / older client) into the supported range.
    pub fn normalize(&mut self) {
        self.check_interval_minutes = self
            .check_interval_minutes
            .clamp(MIN_CHECK_INTERVAL_MINUTES, MAX_CHECK_INTERVAL_MINUTES);
    }
}

/// Settings payload sent by the frontend (never carries the backend-maintained `lastCheckedAt`).
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateSettingsInput {
    pub auto_check: bool,
    pub check_interval_minutes: u64,
}

/// Update pipeline phase (serialized camelCase to the frontend).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub enum UpdatePhase {
    #[default]
    Idle,
    Checking,
    UpToDate,
    Available,
    Downloading,
    Downloaded,
    Installing,
    Error,
}

/// Release information shown in the update dialog.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ReleaseInfo {
    /// Version without the `v` prefix (e.g. `0.1.4`).
    pub version: String,
    /// Release tag as published (e.g. `v0.1.4`).
    pub tag: String,
    /// Release notes (Markdown, from the GitHub release body).
    pub notes: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub published_at: Option<String>,
    pub html_url: String,
    /// Asset selected for the current platform (e.g. `Orbit_0.1.4_x64-setup.exe`).
    pub asset_name: String,
    pub asset_size: u64,
}

/// Download progress snapshot.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct DownloadProgress {
    pub downloaded: u64,
    pub total: u64,
    /// 0..=100
    pub percent: u32,
}

/// State snapshot polled by the frontend.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateStatusView {
    pub current_version: String,
    pub phase: UpdatePhase,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub release: Option<ReleaseInfo>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub progress: Option<DownloadProgress>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_checked_at: Option<i64>,
    /// Local path of the verified download (present once downloaded; lets the UI reveal it after an install failure).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub downloaded_path: Option<String>,
}

/// Platform package flavour used to pick the right release asset.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)] // Linux variants are only constructed on Linux (and in tests)
pub(crate) enum TargetOs {
    Windows,
    MacOs,
    LinuxDeb,
    LinuxRpm,
}

impl TargetOs {
    fn label(self) -> &'static str {
        match self {
            TargetOs::Windows => "Windows",
            TargetOs::MacOs => "macOS",
            TargetOs::LinuxDeb => "Linux (deb)",
            TargetOs::LinuxRpm => "Linux (rpm)",
        }
    }
}

#[cfg(target_os = "windows")]
fn current_target() -> Option<TargetOs> {
    Some(TargetOs::Windows)
}

#[cfg(target_os = "macos")]
fn current_target() -> Option<TargetOs> {
    Some(TargetOs::MacOs)
}

#[cfg(target_os = "linux")]
fn current_target() -> Option<TargetOs> {
    linux_package_kind()
}

#[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
fn current_target() -> Option<TargetOs> {
    None
}

/// Detect whether this Linux distribution installs `.deb` or `.rpm` packages.
#[cfg(target_os = "linux")]
fn linux_package_kind() -> Option<TargetOs> {
    let os_release = std::fs::read_to_string("/etc/os-release")
        .unwrap_or_default()
        .to_ascii_lowercase();
    if std::path::Path::new("/etc/debian_version").exists()
        || os_release.contains("debian")
        || os_release.contains("ubuntu")
    {
        return Some(TargetOs::LinuxDeb);
    }
    if std::path::Path::new("/etc/redhat-release").exists()
        || ["rhel", "fedora", "centos", "suse", "rocky", "alma"]
            .iter()
            .any(|k| os_release.contains(k))
    {
        return Some(TargetOs::LinuxRpm);
    }
    // Fall back to whichever package manager is actually installed
    if std::process::Command::new("dpkg")
        .arg("--version")
        .output()
        .is_ok()
    {
        Some(TargetOs::LinuxDeb)
    } else if std::process::Command::new("rpm")
        .arg("--version")
        .output()
        .is_ok()
    {
        Some(TargetOs::LinuxRpm)
    } else {
        None
    }
}

/// One asset of a GitHub release (only the fields the updater needs).
#[derive(Debug, Clone, PartialEq, Eq)]
struct ReleaseAsset {
    name: String,
    url: String,
    size: u64,
}

/// Release payload parsed from the GitHub Releases API.
#[derive(Debug, Clone)]
struct ReleasePayload {
    tag: String,
    version: String,
    notes: String,
    published_at: Option<String>,
    html_url: String,
    draft: bool,
    prerelease: bool,
    assets: Vec<ReleaseAsset>,
}

/// A newer release that has a matching asset for this platform.
#[derive(Debug, Clone)]
struct AvailableUpdate {
    info: ReleaseInfo,
    /// Download URL of the selected asset (backend-only, not exposed to the frontend).
    asset_url: String,
    /// Download URL of `SHA256SUMS` for the integrity check.
    checksums_url: String,
}

fn parse_release(json: &serde_json::Value) -> Result<ReleasePayload, String> {
    let tag = json
        .get("tag_name")
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "更新信息缺少版本号（tag_name）".to_string())?;
    let version = tag.trim_start_matches(['v', 'V']).to_string();
    let assets = json
        .get("assets")
        .and_then(|v| v.as_array())
        .map(|rows| {
            rows.iter()
                .filter_map(|a| {
                    Some(ReleaseAsset {
                        name: a.get("name")?.as_str()?.to_string(),
                        url: a.get("browser_download_url")?.as_str()?.to_string(),
                        size: a.get("size").and_then(|v| v.as_u64()).unwrap_or(0),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    Ok(ReleasePayload {
        version,
        notes: json
            .get("body")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        published_at: json
            .get("published_at")
            .and_then(|v| v.as_str())
            .map(str::to_string),
        html_url: json
            .get("html_url")
            .and_then(|v| v.as_str())
            .map(str::to_string)
            .unwrap_or_else(|| format!("https://github.com/{REPO}/releases/tag/{tag}")),
        draft: json.get("draft").and_then(|v| v.as_bool()).unwrap_or(false),
        prerelease: json
            .get("prerelease")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        assets,
        tag,
    })
}

/// Whether `latest` (tag or version) is strictly newer than `current` (semver ordering, prerelease-aware).
fn is_newer(latest: &str, current: &str) -> Result<bool, String> {
    let parse = |raw: &str, what: &str| {
        semver::Version::parse(raw.trim().trim_start_matches(['v', 'V']))
            .map_err(|e| format!("无法解析{what}版本号 `{raw}`：{e}"))
    };
    let latest = parse(latest, "最新")?;
    let current = parse(current, "当前")?;
    Ok(latest > current)
}

/// Pick the release asset that matches the current platform/arch.
///
/// Kept pure (takes the target explicitly) so the selection can be unit-tested against real release fixtures
/// on any host.
fn select_asset<'a>(
    target: TargetOs,
    arch: &str,
    assets: &'a [ReleaseAsset],
) -> Option<&'a ReleaseAsset> {
    let arch_tokens: &[&str] = match arch {
        "x86_64" => match target {
            TargetOs::LinuxDeb => &["amd64"],
            TargetOs::LinuxRpm => &["x86_64"],
            TargetOs::Windows | TargetOs::MacOs => &["x64", "x86_64"],
        },
        "aarch64" => match target {
            TargetOs::LinuxDeb => &["arm64", "aarch64"],
            TargetOs::LinuxRpm => &["aarch64"],
            TargetOs::Windows | TargetOs::MacOs => &["arm64", "aarch64"],
        },
        _ => &[],
    };
    let suffix = match target {
        TargetOs::Windows => "-setup.exe",
        TargetOs::MacOs => ".app.tar.gz",
        TargetOs::LinuxDeb => ".deb",
        TargetOs::LinuxRpm => ".rpm",
    };
    let candidates: Vec<&ReleaseAsset> = assets
        .iter()
        .filter(|a| a.name.to_ascii_lowercase().ends_with(suffix))
        .collect();
    candidates
        .iter()
        .copied()
        .find(|a| {
            let name = a.name.to_ascii_lowercase();
            arch_tokens.iter().any(|t| name.contains(t))
        })
        // The macOS bundle is arch-agnostic (`Orbit.app.tar.gz`), so it is accepted as the single candidate;
        // Windows / Linux installers always carry an arch tag and must never fall back to a mismatched binary.
        .or_else(|| {
            if target == TargetOs::MacOs && candidates.len() == 1 {
                candidates.first().copied()
            } else {
                None
            }
        })
}

/// Decide whether a release is an update and resolve the asset + checksum URLs for it.
fn evaluate_release(
    payload: ReleasePayload,
    current_version: &str,
    target: Option<TargetOs>,
    arch: &str,
) -> Result<Option<AvailableUpdate>, String> {
    if payload.draft || payload.prerelease {
        // The `/releases/latest` endpoint already excludes these; treat a stray one as "no update".
        return Ok(None);
    }
    if !is_newer(&payload.version, current_version)? {
        return Ok(None);
    }
    let Some(target) = target else {
        return Err(format!(
            "发现新版本 {}，但无法识别当前平台的安装包格式，请到 {} 手动下载",
            payload.version, payload.html_url
        ));
    };
    let Some(asset) = select_asset(target, arch, &payload.assets) else {
        return Err(format!(
            "新版本 {} 没有适配当前平台（{} / {}）的安装包，请到 {} 手动下载",
            payload.version,
            target.label(),
            arch,
            payload.html_url
        ));
    };
    let checksums_url = payload
        .assets
        .iter()
        .find(|a| a.name == "SHA256SUMS")
        .map(|a| a.url.clone())
        .unwrap_or_else(|| format!("{RELEASE_DOWNLOAD_BASE}/{}/SHA256SUMS", payload.tag));
    Ok(Some(AvailableUpdate {
        info: ReleaseInfo {
            version: payload.version.clone(),
            tag: payload.tag.clone(),
            notes: payload.notes.clone(),
            published_at: payload.published_at.clone(),
            html_url: payload.html_url.clone(),
            asset_name: asset.name.clone(),
            asset_size: asset.size,
        },
        asset_url: asset.url.clone(),
        checksums_url,
    }))
}

/// Extract the release tag from a `releases/latest` redirect target (`.../releases/tag/<tag>`).
fn parse_tag_from_location(location: &str) -> Option<String> {
    let marker = "/releases/tag/";
    let index = location.find(marker)?;
    let rest = &location[index + marker.len()..];
    let tag = rest.split(['/', '?', '#']).next()?.trim();
    if tag.is_empty() {
        return None;
    }
    Some(tag.to_string())
}

/// Fallback for a directly served release page: take the first `/releases/tag/<tag>` link in the HTML.
fn parse_tag_from_html(html: &str) -> Option<String> {
    let marker = "/releases/tag/";
    let index = html.find(marker)?;
    let rest = &html[index + marker.len()..];
    let tag: String = rest
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | '+'))
        .collect();
    if tag.is_empty() {
        None
    } else {
        Some(tag)
    }
}

/// Release asset name for a platform/arch, following the naming the release workflow publishes.
///
/// Only used when the API is unavailable (e.g. rate-limited); the API path selects from the real asset list.
fn asset_name_for(target: TargetOs, arch: &str, version: &str) -> Option<String> {
    match target {
        TargetOs::Windows => (arch == "x86_64").then(|| format!("Orbit_{version}_x64-setup.exe")),
        // The macOS bundle archive is arch-agnostic (built on the arm64 runner)
        TargetOs::MacOs => Some("Orbit.app.tar.gz".to_string()),
        TargetOs::LinuxDeb => match arch {
            "x86_64" => Some(format!("Orbit_{version}_amd64.deb")),
            "aarch64" => Some(format!("Orbit_{version}_arm64.deb")),
            _ => None,
        },
        TargetOs::LinuxRpm => match arch {
            "x86_64" => Some(format!("Orbit-{version}-1.x86_64.rpm")),
            "aarch64" => Some(format!("Orbit-{version}-1.aarch64.rpm")),
            _ => None,
        },
    }
}

/// Build the update target from the redirect tag alone (no release notes, no asset sizes).
fn evaluate_from_tag(
    tag: &str,
    current_version: &str,
    target: Option<TargetOs>,
    arch: &str,
    download_base: &str,
) -> Result<Option<AvailableUpdate>, String> {
    let version = tag.trim_start_matches(['v', 'V']).to_string();
    if !is_newer(&version, current_version)? {
        return Ok(None);
    }
    let html_url = format!("https://github.com/{REPO}/releases/tag/{tag}");
    let Some(target) = target else {
        return Err(format!(
            "发现新版本 {version}，但无法识别当前平台的安装包格式，请到 {html_url} 手动下载"
        ));
    };
    let Some(asset_name) = asset_name_for(target, arch, &version) else {
        return Err(format!(
            "新版本 {version} 没有适配当前平台（{} / {}）的安装包，请到 {html_url} 手动下载",
            target.label(),
            arch
        ));
    };
    let base = format!("{download_base}/{tag}");
    Ok(Some(AvailableUpdate {
        info: ReleaseInfo {
            version,
            tag: tag.to_string(),
            // The release notes come from the API; without it the dialog links to the release page instead
            notes: String::new(),
            published_at: None,
            html_url,
            asset_size: 0,
            asset_name: asset_name.clone(),
        },
        asset_url: format!("{base}/{asset_name}"),
        checksums_url: format!("{base}/SHA256SUMS"),
    }))
}

/// Find the expected SHA256 for `asset_name` in a `SHA256SUMS` body (`<hex>  <path>` per line).
///
/// The release workflow hashes files from the nested artifact directories, so paths look like
/// `./macos/Orbit.app.tar.gz`; compare by **file name** (the release asset name is flat).
fn find_checksum(sums: &str, asset_name: &str) -> Option<String> {
    for line in sums.lines() {
        let mut parts = line.split_whitespace();
        let (Some(hash), Some(path)) = (parts.next(), parts.next()) else {
            continue;
        };
        let path = path.trim_start_matches('*');
        let name = Path::new(path)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(path);
        if name == asset_name && hash.len() == 64 && hash.chars().all(|c| c.is_ascii_hexdigit()) {
            return Some(hash.to_ascii_lowercase());
        }
    }
    None
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    bytes.iter().fold(
        String::with_capacity(bytes.len() * 2),
        |mut out, b| {
            let _ = write!(out, "{b:02x}");
            out
        },
    )
}

/// Shell single-quote a path / argument for `sh -c`.
#[cfg(unix)]
fn sh_quote(raw: &str) -> String {
    format!("'{}'", raw.replace('\'', "'\\''"))
}

/// Mutable backend status (never serialized directly; [`UpdateState::view`] projects it for the frontend).
#[derive(Debug, Default)]
struct InnerStatus {
    phase: UpdatePhase,
    error: Option<String>,
    release: Option<ReleaseInfo>,
    asset_url: Option<String>,
    checksums_url: Option<String>,
    downloaded: Option<PathBuf>,
    progress: Option<DownloadProgress>,
}

/// Update runtime state (cloneable; hangs off `AppState`).
#[derive(Clone)]
pub struct UpdateState {
    /// Download directory: `<app_data_dir>/updates`.
    root: PathBuf,
    settings_path: PathBuf,
    settings: Arc<Mutex<UpdateSettings>>,
    status: Arc<Mutex<InnerStatus>>,
    /// Wakes the auto-check loop when settings change.
    notify: Arc<tokio::sync::Notify>,
    /// Serializes checks so a manual click and the auto loop never interleave.
    check_gate: Arc<tokio::sync::Mutex<()>>,
    client: reqwest::Client,
    /// Client that does **not** follow redirects: used to read the `Location` header of the release page
    /// (the download client must follow redirects to GitHub's asset host).
    tag_client: reqwest::Client,
    current_version: String,
    /// Release API endpoint (overridable in tests).
    api_url: String,
    /// `releases/latest` page endpoint (overridable in tests).
    release_latest_url: String,
    /// Base URL for release asset downloads (overridable in tests; used when the API is unavailable).
    download_base: String,
}

impl UpdateState {
    /// Created with `<app_data_dir>` as its root; loads persisted settings (falling back to defaults).
    pub fn new(app_data_dir: &Path) -> Self {
        let settings_path = app_data_dir.join("update_settings.json");
        let mut settings = std::fs::read_to_string(&settings_path)
            .ok()
            .and_then(|text| serde_json::from_str::<UpdateSettings>(&text).ok())
            .unwrap_or_default();
        settings.normalize();
        let agent = format!("Orbit/{}", env!("CARGO_PKG_VERSION"));
        let client = reqwest::Client::builder()
            .user_agent(&agent)
            .connect_timeout(Duration::from_secs(10))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        let tag_client = reqwest::Client::builder()
            .user_agent(&agent)
            .connect_timeout(Duration::from_secs(10))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self {
            root: app_data_dir.join("updates"),
            settings_path,
            settings: Arc::new(Mutex::new(settings)),
            status: Arc::new(Mutex::new(InnerStatus::default())),
            notify: Arc::new(tokio::sync::Notify::new()),
            check_gate: Arc::new(tokio::sync::Mutex::new(())),
            client,
            tag_client,
            current_version: env!("CARGO_PKG_VERSION").to_string(),
            api_url: API_LATEST_URL.to_string(),
            release_latest_url: RELEASE_LATEST_URL.to_string(),
            download_base: RELEASE_DOWNLOAD_BASE.to_string(),
        }
    }

    pub fn settings_snapshot(&self) -> UpdateSettings {
        self.settings
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Validate, persist and apply changed settings; keeps the backend-maintained `last_checked_at`.
    pub fn save_settings(&self, input: UpdateSettingsInput) -> Result<UpdateSettings, String> {
        let mut next = self.settings_snapshot();
        next.auto_check = input.auto_check;
        next.check_interval_minutes = input
            .check_interval_minutes
            .clamp(MIN_CHECK_INTERVAL_MINUTES, MAX_CHECK_INTERVAL_MINUTES);
        persist_settings(&self.settings_path, &next)?;
        *self.settings.lock().unwrap_or_else(|e| e.into_inner()) = next.clone();
        self.notify.notify_one();
        Ok(next)
    }

    /// Snapshot of the current update state for the frontend.
    pub fn view(&self) -> UpdateStatusView {
        let st = self.status.lock().unwrap_or_else(|e| e.into_inner());
        let settings = self.settings_snapshot();
        UpdateStatusView {
            current_version: self.current_version.clone(),
            phase: st.phase,
            error: st.error.clone(),
            release: st.release.clone(),
            progress: st.progress.clone(),
            last_checked_at: settings.last_checked_at,
            downloaded_path: st.downloaded.as_ref().map(|p| p.display().to_string()),
        }
    }

    fn set_phase(&self, phase: UpdatePhase) {
        let mut st = self.status.lock().unwrap_or_else(|e| e.into_inner());
        st.phase = phase;
        st.error = None;
    }

    /// Record a check attempt time (both success and failure), persisted so the interval survives restarts.
    fn touch_last_checked(&self, at: i64) {
        let mut settings = self.settings.lock().unwrap_or_else(|e| e.into_inner());
        settings.last_checked_at = Some(at);
        if let Err(e) = persist_settings(&self.settings_path, &settings) {
            tracing::warn!("[update] saving last check time failed: {e}");
        }
    }

    fn set_progress(&self, downloaded: u64, total: u64) {
        let percent = if total > 0 {
            ((downloaded as f64 / total as f64) * 100.0)
                .floor()
                .min(100.0) as u32
        } else {
            0
        };
        let mut st = self.status.lock().unwrap_or_else(|e| e.into_inner());
        st.progress = Some(DownloadProgress {
            downloaded,
            total,
            percent,
        });
    }

    /// Check for a newer release (manual click or auto loop).
    ///
    /// Never interrupts an in-flight download / install and never discards a verified download: in those phases
    /// it just returns the current snapshot. Network failures are stored as an `Error` phase (not returned as `Err`)
    /// so the dialog can show the message and the auto loop still records the attempt time.
    pub async fn check(&self) -> UpdateStatusView {
        let _gate = self.check_gate.lock().await;
        {
            let phase = self.status.lock().unwrap_or_else(|e| e.into_inner()).phase;
            if matches!(
                phase,
                UpdatePhase::Downloading | UpdatePhase::Downloaded | UpdatePhase::Installing
            ) {
                // Record the attempt: otherwise the auto loop would re-fire immediately while a download is running.
                self.touch_last_checked(now_ms());
                return self.view();
            }
        }
        self.set_phase(UpdatePhase::Checking);

        let evaluated = self.fetch_and_evaluate().await;
        self.touch_last_checked(now_ms());

        match evaluated {
            Ok(Some(available)) => {
                let mut st = self.status.lock().unwrap_or_else(|e| e.into_inner());
                st.phase = UpdatePhase::Available;
                st.error = None;
                st.release = Some(available.info);
                st.asset_url = Some(available.asset_url);
                st.checksums_url = Some(available.checksums_url);
                st.downloaded = None;
                st.progress = None;
            }
            Ok(None) => {
                let mut st = self.status.lock().unwrap_or_else(|e| e.into_inner());
                st.phase = UpdatePhase::UpToDate;
                st.error = None;
                st.release = None;
                st.asset_url = None;
                st.checksums_url = None;
                st.downloaded = None;
                st.progress = None;
            }
            Err(message) => {
                let mut st = self.status.lock().unwrap_or_else(|e| e.into_inner());
                st.phase = UpdatePhase::Error;
                st.error = Some(message);
                st.progress = None;
            }
        }
        self.view()
    }

    async fn fetch_and_evaluate(&self) -> Result<Option<AvailableUpdate>, String> {
        // 1. Latest tag from the release page redirect. This endpoint is NOT governed by the API rate limit
        //    (60 unauthenticated requests/hour per IP), so routine checks never spend API quota.
        let tag = self.fetch_latest_tag().await?;
        let version = tag.trim_start_matches(['v', 'V']).to_string();
        if !is_newer(&version, &self.current_version)? {
            return Ok(None);
        }
        let target = current_target();
        let arch = std::env::consts::ARCH;
        // 2. A newer release exists: fetch release notes / asset list from the API when available.
        //    A rate-limited or failing API call must not block the update - fall through to the release
        //    naming convention (same asset names the workflow publishes).
        match self.fetch_release_payload().await {
            Ok(payload) => match evaluate_release(payload, &self.current_version, target, arch) {
                Ok(Some(found)) => return Ok(Some(found)),
                // API lagging behind the redirect (or a draft): decide from the tag itself
                Ok(None) => {}
                Err(e) => return Err(e),
            },
            Err(reason) => {
                tracing::warn!(
                    "[update] release API unavailable ({reason}); deriving the asset from the release page"
                );
            }
        }
        evaluate_from_tag(
            &tag,
            &self.current_version,
            target,
            arch,
            &self.download_base,
        )
    }

    /// Resolve the latest release tag from `https://github.com/<repo>/releases/latest`.
    ///
    /// Uses a no-redirect client and reads the `Location: .../releases/tag/<tag>` header; falls back to
    /// scanning the HTML when the page is served directly. This web endpoint is not API-rate-limited.
    async fn fetch_latest_tag(&self) -> Result<String, String> {
        let resp = self
            .tag_client
            .get(&self.release_latest_url)
            .header(
                "Accept",
                "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8",
            )
            .timeout(Duration::from_secs(20))
            .send()
            .await
            .map_err(|e| format!("无法连接更新服务（请检查网络）：{e}"))?;
        let status = resp.status();
        if status.is_redirection() {
            if let Some(tag) = resp
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|v| v.to_str().ok())
                .and_then(parse_tag_from_location)
            {
                return Ok(tag);
            }
            return Err(format!("更新服务返回 {status}，但无法解析最新版本地址"));
        }
        if status.is_success() {
            let html = resp.text().await.unwrap_or_default();
            return parse_tag_from_html(&html)
                .ok_or_else(|| "无法从发布页面解析最新版本号".to_string());
        }
        Err(format!("更新服务返回 {status}，请稍后重试"))
    }

    /// Fetch the GitHub Releases API payload (release notes, asset names / sizes / URLs).
    async fn fetch_release_payload(&self) -> Result<ReleasePayload, String> {
        let resp = self
            .client
            .get(&self.api_url)
            .header("Accept", "application/vnd.github+json")
            .timeout(Duration::from_secs(20))
            .send()
            .await
            .map_err(|e| format!("无法连接更新服务（请检查网络）：{e}"))?;
        let status = resp.status();
        let body = resp
            .text()
            .await
            .map_err(|e| format!("读取更新信息失败：{e}"))?;
        if !status.is_success() {
            let detail = serde_json::from_str::<serde_json::Value>(&body)
                .ok()
                .and_then(|v| v.get("message").and_then(|m| m.as_str()).map(str::to_string));
            return Err(match detail {
                Some(message) => format!("更新服务返回 {status}：{message}"),
                None => format!("更新服务返回 {status}"),
            });
        }
        let json: serde_json::Value =
            serde_json::from_str(&body).map_err(|e| format!("更新信息格式无法解析：{e}"))?;
        parse_release(&json)
    }

    /// Start downloading the available update in the background (progress is polled through `view`).
    pub fn start_download(&self) -> Result<(), String> {
        let (asset_url, checksums_url, asset_name, expected_size) = {
            let mut st = self.status.lock().unwrap_or_else(|e| e.into_inner());
            match st.phase {
                UpdatePhase::Downloading | UpdatePhase::Downloaded => return Ok(()),
                UpdatePhase::Installing => return Err("正在安装更新，无法重新下载".to_string()),
                _ => {}
            }
            let Some(release) = st.release.clone() else {
                return Err("当前没有可下载的更新，请先检查更新".to_string());
            };
            let (Some(asset_url), Some(checksums_url)) =
                (st.asset_url.clone(), st.checksums_url.clone())
            else {
                return Err("当前没有可下载的更新，请先检查更新".to_string());
            };
            // The file name comes from release metadata; keep only the final component so it can never escape
            // the download directory (`../../...`).
            let asset_name = Path::new(&release.asset_name)
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .filter(|n| !n.is_empty())
                .ok_or_else(|| "更新包名称无效".to_string())?;
            st.phase = UpdatePhase::Downloading;
            st.error = None;
            st.downloaded = None;
            st.progress = Some(DownloadProgress {
                downloaded: 0,
                total: release.asset_size,
                percent: 0,
            });
            (asset_url, checksums_url, asset_name, release.asset_size)
        };

        // Use Tauri's runtime handle rather than `tokio::spawn`: `start_download` is also called from a
        // synchronous command / the main thread, where there is no ambient Tokio runtime (a bare `tokio::spawn`
        // panicked with "there is no reactor running" and aborted the app).
        let this = self.clone();
        tauri::async_runtime::spawn(async move {
            if let Err(message) = this
                .run_download(&asset_url, &checksums_url, &asset_name, expected_size)
                .await
            {
                let mut st = this.status.lock().unwrap_or_else(|e| e.into_inner());
                st.phase = UpdatePhase::Error;
                st.error = Some(message);
                st.progress = None;
            }
        });
        Ok(())
    }

    async fn run_download(
        &self,
        asset_url: &str,
        checksums_url: &str,
        asset_name: &str,
        expected_size: u64,
    ) -> Result<(), String> {
        tokio::fs::create_dir_all(&self.root)
            .await
            .map_err(|e| format!("无法创建下载目录：{e}"))?;
        // Only one download is ever kept: drop artifacts from earlier attempts / versions
        if let Ok(mut entries) = tokio::fs::read_dir(&self.root).await {
            while let Ok(Some(entry)) = entries.next_entry().await {
                if entry.path().is_file() {
                    let _ = tokio::fs::remove_file(entry.path()).await;
                }
            }
        }
        let target = self.root.join(asset_name);
        let mut resp = self
            .client
            .get(asset_url)
            .send()
            .await
            .map_err(|e| format!("下载更新失败：{e}"))?;
        if !resp.status().is_success() {
            return Err(format!("下载更新失败：服务器返回 {}", resp.status()));
        }
        // Prefer the real Content-Length; fall back to the release metadata size for chunked responses
        let total = resp
            .content_length()
            .filter(|n| *n > 0)
            .unwrap_or(expected_size);
        let mut file = tokio::fs::File::create(&target)
            .await
            .map_err(|e| format!("无法创建下载文件：{e}"))?;
        let mut hasher = Sha256::new();
        let mut downloaded: u64 = 0;
        let mut last_report = tokio::time::Instant::now();
        while let Some(chunk) = resp
            .chunk()
            .await
            .map_err(|e| format!("下载中断：{e}"))?
        {
            file.write_all(&chunk)
                .await
                .map_err(|e| format!("写入下载文件失败：{e}"))?;
            hasher.update(&chunk);
            downloaded += chunk.len() as u64;
            if last_report.elapsed() >= Duration::from_millis(150) {
                self.set_progress(downloaded, total);
                last_report = tokio::time::Instant::now();
            }
        }
        file.flush()
            .await
            .map_err(|e| format!("写入下载文件失败：{e}"))?;
        drop(file);
        let total = total.max(downloaded);
        self.set_progress(downloaded, total);

        // Integrity check against the release's SHA256SUMS (same file install.sh / install.ps1 verify against).
        // On any mismatch / missing checksum the file is removed so a partial or tampered download can never install.
        let digest = hex(&hasher.finalize());
        if let Err(message) = self
            .verify_checksum(checksums_url, asset_name, &digest)
            .await
        {
            let _ = tokio::fs::remove_file(&target).await;
            return Err(message);
        }

        let mut st = self.status.lock().unwrap_or_else(|e| e.into_inner());
        st.downloaded = Some(target);
        st.phase = UpdatePhase::Downloaded;
        st.error = None;
        st.progress = Some(DownloadProgress {
            downloaded,
            total,
            percent: 100,
        });
        Ok(())
    }

    async fn verify_checksum(
        &self,
        checksums_url: &str,
        asset_name: &str,
        actual: &str,
    ) -> Result<(), String> {
        let resp = self
            .client
            .get(checksums_url)
            .timeout(Duration::from_secs(20))
            .send()
            .await
            .map_err(|e| format!("无法获取校验文件：{e}"))?;
        if !resp.status().is_success() {
            return Err(format!("无法获取校验文件：服务器返回 {}", resp.status()));
        }
        let text = resp
            .text()
            .await
            .map_err(|e| format!("读取校验文件失败：{e}"))?;
        let expected = find_checksum(&text, asset_name)
            .ok_or_else(|| format!("校验文件中没有 {asset_name} 的记录，已中止更新"))?;
        if !expected.eq_ignore_ascii_case(actual) {
            return Err(format!(
                "安装包校验失败（期望 {expected}，实际 {actual}），已删除下载文件"
            ));
        }
        Ok(())
    }

    /// Install the verified download in place, restart the app and exit this process.
    ///
    /// Returns `Err` (with the phase set back to `Error`, the download kept) when the installer cannot run, so the
    /// dialog can show the reason and offer to reveal the downloaded file.
    pub async fn install(&self, app: &AppHandle) -> Result<(), String> {
        let file = {
            let mut st = self.status.lock().unwrap_or_else(|e| e.into_inner());
            if st.phase == UpdatePhase::Installing {
                return Ok(());
            }
            let Some(path) = st.downloaded.clone() else {
                return Err("还没有下载完成，无法安装更新".to_string());
            };
            if !path.is_file() {
                let _ = std::fs::remove_file(&path);
                st.downloaded = None;
                st.phase = UpdatePhase::Available;
                return Err("下载的安装包已不存在，请重新下载".to_string());
            }
            let Some(target) = current_target() else {
                st.phase = UpdatePhase::Error;
                st.error = Some("无法识别当前平台的安装包格式，请手动安装下载的文件".to_string());
                return Err("无法识别当前平台的安装包格式，请手动安装下载的文件".to_string());
            };
            st.phase = UpdatePhase::Installing;
            st.error = None;
            (path, target)
        };

        let (path, target) = file;
        let install_path = path.clone();
        let outcome =
            tauri::async_runtime::spawn_blocking(move || install_platform(&install_path, target))
                .await
                .map_err(|e| format!("安装任务异常中止：{e}"))?;

        match outcome {
            Ok(()) => {
                // The installer / relaunch helper takes over from here; exit so files are not locked while upgrading.
                app.exit(0);
                Ok(())
            }
            Err(message) => {
                let mut st = self.status.lock().unwrap_or_else(|e| e.into_inner());
                st.phase = UpdatePhase::Error;
                st.error = Some(message.clone());
                Err(message)
            }
        }
    }

    /// Open the file manager at the downloaded installer (escape hatch when automatic installation fails).
    pub fn reveal_download(&self) -> Result<(), String> {
        let path = self
            .status
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .downloaded
            .clone()
            .ok_or_else(|| "还没有下载好的更新包".to_string())?;
        if !path.is_file() {
            return Err("下载的安装包已不存在".to_string());
        }
        #[cfg(target_os = "macos")]
        let spawn = std::process::Command::new("open")
            .arg("-R")
            .arg(&path)
            .spawn();
        #[cfg(target_os = "windows")]
        let spawn = std::process::Command::new("explorer")
            .arg(path.parent().unwrap_or(Path::new(".")))
            .spawn();
        #[cfg(target_os = "linux")]
        let spawn = std::process::Command::new("xdg-open")
            .arg(path.parent().unwrap_or(Path::new(".")))
            .spawn();
        #[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
        let spawn: Result<std::process::Child, std::io::Error> = Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "unsupported platform",
        ));
        spawn.map_err(|e| format!("无法打开下载目录：{e}"))?;
        Ok(())
    }
}

/// Persist settings atomically (write a temp file then rename over the target).
fn persist_settings(path: &Path, settings: &UpdateSettings) -> Result<(), String> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("无法创建更新设置目录：{e}"))?;
    }
    let json = serde_json::to_vec_pretty(settings).map_err(|e| e.to_string())?;
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, json).map_err(|e| format!("无法写入更新设置：{e}"))?;
    std::fs::rename(&tmp, path).map_err(|e| format!("无法保存更新设置：{e}"))?;
    Ok(())
}

/// Background auto-check loop: fires when `auto_check` is enabled and the configured interval has elapsed since
/// the last attempt (persisted across restarts); settings changes wake it immediately.
pub fn spawn_auto_check(state: UpdateState) {
    tauri::async_runtime::spawn(async move {
        loop {
            let settings = state.settings_snapshot();
            if !settings.auto_check {
                state.notify.notified().await;
                continue;
            }
            let interval_ms = settings.check_interval_minutes as i64 * 60_000;
            let wait_ms: u64 = match settings.last_checked_at {
                Some(last) => (last + interval_ms - now_ms()).max(0) as u64,
                None => AUTO_CHECK_STARTUP_DELAY_MS,
            };
            let sleep = tokio::time::sleep(Duration::from_millis(wait_ms));
            tokio::pin!(sleep);
            tokio::select! {
                _ = &mut sleep => {
                    let _ = state.check().await;
                }
                _ = state.notify.notified() => {
                    // Settings changed; recompute the due time on the next iteration
                }
            }
        }
    });
}

// ─────────────────────────── Platform installers ───────────────────────────

/// macOS: extract `Orbit.app` from the `.app.tar.gz`, swap the target bundle in place, relaunch and exit.
///
/// The target is the running `.app` bundle when launched from one (normal install). A dev build / bare binary
/// has no bundle ancestor - instead of refusing, the release bundle is installed into `/Applications`
/// (or `~/Applications` when that is not writable), which is also what the shell installer does.
#[cfg(target_os = "macos")]
fn install_platform(file: &Path, _target: TargetOs) -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| format!("无法定位当前应用：{e}"))?;
    let exe = exe.canonicalize().unwrap_or(exe);
    let bundle = macos_install_bundle(&exe)?;
    let parent = bundle
        .parent()
        .ok_or_else(|| "无法定位应用所在目录".to_string())?
        .to_path_buf();
    std::fs::create_dir_all(&parent)
        .map_err(|e| format!("无法创建应用目录（{}）：{e}", parent.display()))?;
    let stamp = format!("{}-{}", std::process::id(), now_ms());
    let work = std::env::temp_dir().join(format!("orbit-update-{stamp}"));
    std::fs::create_dir_all(&work).map_err(|e| format!("无法创建临时目录：{e}"))?;
    let out = std::process::Command::new("tar")
        .arg("-xzf")
        .arg(file)
        .arg("-C")
        .arg(&work)
        .output()
        .map_err(|e| format!("无法解压更新包：{e}"))?;
    if !out.status.success() {
        let _ = std::fs::remove_dir_all(&work);
        return Err(format!(
            "解压更新包失败：{}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    let extracted = work.join("Orbit.app");
    if !extracted.join("Contents").is_dir() {
        let _ = std::fs::remove_dir_all(&work);
        return Err("更新包内未找到 Orbit.app，无法自动安装".to_string());
    }
    // Copy next to the target bundle first (`ditto` preserves permissions / symlinks / signatures)
    let staging = parent.join(format!(".Orbit.app.new-{stamp}"));
    let ditto = std::process::Command::new("ditto")
        .arg(&extracted)
        .arg(&staging)
        .output()
        .map_err(|e| format!("复制新版本失败：{e}"))?;
    let _ = std::fs::remove_dir_all(&work);
    if !ditto.status.success() {
        let _ = std::fs::remove_dir_all(&staging);
        return Err(format!(
            "复制新版本失败：{}",
            String::from_utf8_lossy(&ditto.stderr).trim()
        ));
    }
    // Swap: move the old bundle aside (when there is one), put the new one in place, restore on failure
    let had_existing = bundle.exists();
    let backup = parent.join(format!(".Orbit.app.old-{stamp}"));
    if had_existing {
        std::fs::rename(&bundle, &backup).map_err(|e| {
            let _ = std::fs::remove_dir_all(&staging);
            format!(
                "无法替换应用（{} 不可写）：{e}；请到发布页手动下载安装",
                bundle.display()
            )
        })?;
    }
    if let Err(e) = std::fs::rename(&staging, &bundle) {
        if had_existing {
            let _ = std::fs::rename(&backup, &bundle);
        }
        let _ = std::fs::remove_dir_all(&staging);
        return Err(format!("无法替换应用：{e}"));
    }
    // The extracted archive may inherit a quarantine flag; strip it so the new bundle opens without a prompt
    let _ = std::process::Command::new("xattr")
        .args(["-dr", "com.apple.quarantine"])
        .arg(&bundle)
        .status();
    // Relaunch once this process has exited, then clean up the old bundle (only when we created a backup)
    let script = if had_existing {
        format!(
            "sleep 1; rm -rf {}; open -n {}",
            sh_quote(&backup.display().to_string()),
            sh_quote(&bundle.display().to_string())
        )
    } else {
        format!("sleep 1; open -n {}", sh_quote(&bundle.display().to_string()))
    };
    std::process::Command::new("sh")
        .arg("-c")
        .arg(script)
        .spawn()
        .map_err(|e| format!("更新已安装但无法自动重启：{e}；请手动打开 Orbit"))?;
    Ok(())
}

/// Which bundle to replace / create on macOS.
///
/// - Launched from an `.app` (normal install): replace that bundle in place (`.../Orbit.app/Contents/MacOS/orbit`
///   walks up to `.../Orbit.app`);
/// - Dev build / bare binary (`target/debug/orbit`, no bundle ancestor): install the release bundle into the
///   standard location instead — `/Applications/Orbit.app`, or `~/Applications/Orbit.app` when `/Applications`
///   is not writable. That is also where `install.sh` puts the app, so the result is a normal installation.
#[cfg(target_os = "macos")]
fn macos_install_bundle(exe: &Path) -> Result<PathBuf, String> {
    if let Some(bundle) = exe
        .ancestors()
        .find(|p| p.extension().is_some_and(|e| e == "app"))
    {
        if bundle.parent().is_some_and(dir_writable) {
            return Ok(bundle.to_path_buf());
        }
        // Running from a read-only location (e.g. a mounted DMG, or an app directory owned by another user):
        // install a copy into the standard location instead of failing the whole update.
        tracing::info!(
            "[update] running bundle {} is not writable; installing to the default location instead",
            bundle.display()
        );
    }
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .ok_or_else(|| "无法定位用户主目录".to_string())?;
    let dir = if dir_writable(Path::new("/Applications")) {
        PathBuf::from("/Applications")
    } else {
        let fallback = home.join("Applications");
        std::fs::create_dir_all(&fallback)
            .map_err(|e| format!("无法创建目录（{}）：{e}", fallback.display()))?;
        fallback
    };
    let target = dir.join("Orbit.app");
    tracing::info!(
        "[update] not running from a .app bundle ({}); installing the release bundle to {}",
        exe.display(),
        target.display()
    );
    Ok(target)
}

/// Whether `dir` exists and accepts new files.
///
/// `access(2)` is not in std; probing with a temporary file is the portable, race-free-enough check
/// (`/Applications` is group-writable for admin users, the normal case).
#[cfg(target_os = "macos")]
fn dir_writable(dir: &Path) -> bool {
    if !dir.is_dir() {
        return false;
    }
    let probe = dir.join(format!(".orbit-update-probe-{}", std::process::id()));
    match std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(&probe)
    {
        Ok(_) => {
            let _ = std::fs::remove_file(&probe);
            true
        }
        Err(_) => false,
    }
}

/// Linux: upgrade the installed package with dpkg / rpm through pkexec, then relaunch.
#[cfg(target_os = "linux")]
fn install_platform(file: &Path, target: TargetOs) -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| format!("无法定位当前应用：{e}"))?;
    let (tool, args): (&str, Vec<std::ffi::OsString>) = match target {
        TargetOs::LinuxRpm => (
            "rpm",
            vec!["-U".into(), "--replacepkgs".into(), file.as_os_str().to_os_string()],
        ),
        _ => ("dpkg", vec!["-i".into(), file.as_os_str().to_os_string()]),
    };
    // Package managers need root: prefer a graphical polkit prompt, fall back to passwordless sudo.
    let status = match std::process::Command::new("pkexec")
        .arg(tool)
        .args(&args)
        .status()
    {
        Ok(status) => Ok(status),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => std::process::Command::new("sudo")
            .arg("-n")
            .arg(tool)
            .args(&args)
            .status(),
        Err(e) => Err(e),
    };
    match status {
        Ok(s) if s.success() => {}
        Ok(_) => {
            return Err(format!(
                "系统包管理器未完成安装（可能取消了授权）。可手动执行：sudo {} {}",
                tool,
                file.display()
            ))
        }
        Err(e) => {
            return Err(format!(
                "无法执行系统包管理器（{e}）；请手动安装：{}",
                file.display()
            ))
        }
    }
    // Relaunch after this process has exited (detached from it)
    let script = format!("sleep 1; nohup {} >/dev/null 2>&1 &", sh_quote(&exe.display().to_string()));
    std::process::Command::new("sh")
        .arg("-c")
        .arg(script)
        .spawn()
        .map_err(|e| format!("更新已安装但无法自动重启：{e}；请手动启动 Orbit"))?;
    Ok(())
}

/// Windows: run a detached helper script that waits for this process to exit, runs the NSIS installer silently
/// (in-place upgrade of the per-user install) and restarts the app.
#[cfg(target_os = "windows")]
fn install_platform(file: &Path, _target: TargetOs) -> Result<(), String> {
    use std::os::windows::process::CommandExt;
    let exe = std::env::current_exe().map_err(|e| format!("无法定位当前应用：{e}"))?;
    let script = std::env::temp_dir().join(format!("orbit-update-{}.cmd", std::process::id()));
    let body = format!(
        "@echo off\r\ntimeout /t 1 /nobreak >nul\r\nstart \"\" /wait \"{}\" /S\r\nstart \"\" \"{}\"\r\n",
        file.display(),
        exe.display()
    );
    std::fs::write(&script, body).map_err(|e| format!("无法写入更新脚本：{e}"))?;
    const DETACHED_PROCESS: u32 = 0x0000_0008;
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
    std::process::Command::new("cmd")
        .arg("/C")
        .arg(&script)
        .creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP)
        .spawn()
        .map_err(|e| format!("无法启动更新安装器：{e}"))?;
    Ok(())
}

#[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
fn install_platform(_file: &Path, _target: TargetOs) -> Result<(), String> {
    Err("当前平台不支持自动安装更新，请到发布页手动下载".to_string())
}

// ─────────────────────────── Tauri commands ───────────────────────────

/// Read the update settings (auto-check toggle, interval, last check time).
#[tauri::command]
pub fn update_get_settings(state: State<'_, AppState>) -> UpdateSettings {
    state.update.settings_snapshot()
}

/// Change the update settings (persisted; wakes the auto-check loop).
#[tauri::command]
pub fn update_set_settings(
    state: State<'_, AppState>,
    settings: UpdateSettingsInput,
) -> Result<UpdateSettings, String> {
    state.update.save_settings(settings)
}

/// Current update state snapshot (polled by the frontend; no event push).
#[tauri::command]
pub fn update_get_state(state: State<'_, AppState>) -> UpdateStatusView {
    state.update.view()
}

/// Check for a newer release now (works even when auto-check is off).
///
/// Network / platform failures are reported inside the returned snapshot's `phase: error` / `error` field (the
/// command itself only fails on unexpected internal errors), so the dialog renders one consistent state.
#[tauri::command]
pub async fn update_check(state: State<'_, AppState>) -> Result<UpdateStatusView, String> {
    Ok(state.update.check().await)
}

/// Start downloading the available update; progress is polled through `update_get_state`.
#[tauri::command]
pub async fn update_download(state: State<'_, AppState>) -> Result<(), String> {
    state.update.start_download()
}

/// Install the verified download in place and restart the app (closes this process on success).
#[tauri::command]
pub async fn update_install(app: AppHandle, state: State<'_, AppState>) -> Result<(), String> {
    state.update.install(&app).await
}

/// Reveal the downloaded installer in the file manager (used when automatic installation fails).
#[tauri::command]
pub fn update_reveal_download(state: State<'_, AppState>) -> Result<(), String> {
    state.update.reveal_download()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::io::{Read, Write};
    use std::net::{SocketAddr, TcpListener};

    /// Compact fixture mirroring a real release payload (asset names from the v0.1.3 release).
    fn release_json(tag: &str, base: &str, draft: bool, prerelease: bool) -> serde_json::Value {
        let assets = [
            ("Orbit-0.1.3-1.aarch64.rpm", "rpm-aarch64"),
            ("Orbit-0.1.3-1.x86_64.rpm", "rpm-x86_64"),
            ("orbit-cli-darwin-aarch64.tar.gz", "cli"),
            ("Orbit.app.tar.gz", "app-tar"),
            ("Orbit_0.1.3_amd64.deb", "deb-amd64"),
            ("Orbit_0.1.3_arm64.deb", "deb-arm64"),
            ("Orbit_0.1.3_x64-setup.exe", "setup"),
            ("SHA256SUMS", "sums"),
        ];
        json!({
            "tag_name": tag,
            "body": "## Changes\n- thing",
            "html_url": format!("https://github.com/{REPO}/releases/tag/{tag}"),
            "published_at": "2026-12-28T08:44:13Z",
            "draft": draft,
            "prerelease": prerelease,
            "assets": assets.iter().map(|(name, key)| json!({
                "name": name,
                "browser_download_url": format!("{base}/{key}"),
                "size": 1234
            })).collect::<Vec<_>>()
        })
    }

    fn assets_of(json: &serde_json::Value) -> Vec<ReleaseAsset> {
        parse_release(json).unwrap().assets
    }

    #[test]
    fn semver_comparison_handles_prefixes_and_prereleases() {
        assert!(is_newer("0.1.4", "0.1.3").unwrap());
        assert!(is_newer("v0.2.0", "0.1.3").unwrap());
        assert!(!is_newer("0.1.3", "0.1.3").unwrap());
        assert!(!is_newer("0.1.2", "0.1.3").unwrap());
        // A pre-release is older than its release, so moving from 0.2.0-beta to 0.2.0 is an update
        assert!(is_newer("0.2.0", "0.2.0-beta.1").unwrap());
        assert!(!is_newer("0.2.0-beta.1", "0.2.0").unwrap());
        assert!(is_newer("not-a-version", "0.1.3").is_err());
    }

    #[test]
    fn asset_selection_matches_each_platform_and_arch() {
        let json = release_json("v0.1.3", "https://example.test", false, false);
        let assets = assets_of(&json);
        let pick = |target, arch| select_asset(target, arch, &assets).map(|a| a.name.as_str());
        assert_eq!(
            pick(TargetOs::Windows, "x86_64"),
            Some("Orbit_0.1.3_x64-setup.exe")
        );
        assert_eq!(pick(TargetOs::MacOs, "aarch64"), Some("Orbit.app.tar.gz"));
        assert_eq!(
            pick(TargetOs::LinuxDeb, "x86_64"),
            Some("Orbit_0.1.3_amd64.deb")
        );
        assert_eq!(
            pick(TargetOs::LinuxDeb, "aarch64"),
            Some("Orbit_0.1.3_arm64.deb")
        );
        assert_eq!(
            pick(TargetOs::LinuxRpm, "x86_64"),
            Some("Orbit-0.1.3-1.x86_64.rpm")
        );
        assert_eq!(
            pick(TargetOs::LinuxRpm, "aarch64"),
            Some("Orbit-0.1.3-1.aarch64.rpm")
        );
        // An unsupported architecture must not fall back to the wrong binary
        assert_eq!(pick(TargetOs::LinuxRpm, "riscv64"), None);
        // Windows has a single arch-tagged installer; a mismatched arch must not silently pick it
        assert_eq!(pick(TargetOs::Windows, "aarch64"), None);
    }

    #[test]
    fn evaluate_release_reports_newer_release_and_platform_errors() {
        let json = release_json("v0.1.3", "https://example.test", false, false);
        let payload = parse_release(&json).unwrap();
        assert_eq!(payload.version, "0.1.3");
        assert_eq!(payload.notes, "## Changes\n- thing");

        let newer = evaluate_release(payload.clone(), "0.1.2", Some(TargetOs::LinuxDeb), "x86_64")
            .unwrap()
            .expect("0.1.3 must be an update for 0.1.2");
        assert_eq!(newer.info.version, "0.1.3");
        assert_eq!(newer.info.asset_name, "Orbit_0.1.3_amd64.deb");
        assert_eq!(newer.asset_url, "https://example.test/deb-amd64");
        assert_eq!(newer.checksums_url, "https://example.test/sums");

        // Same version → no update
        assert!(
            evaluate_release(payload.clone(), "0.1.3", Some(TargetOs::MacOs), "aarch64")
                .unwrap()
                .is_none()
        );
        // Drafts are ignored
        let draft =
            parse_release(&release_json("v0.2.0", "https://example.test", true, false)).unwrap();
        assert!(evaluate_release(draft, "0.1.2", Some(TargetOs::MacOs), "aarch64")
            .unwrap()
            .is_none());
        // Unknown platform / missing asset → readable error mentioning the release page
        let unknown = evaluate_release(payload.clone(), "0.1.2", None, "x86_64").unwrap_err();
        assert!(unknown.contains("0.1.3"), "{unknown}");
        let unsupported = evaluate_release(
            payload.clone(),
            "0.1.2",
            Some(TargetOs::Windows),
            "aarch64",
        )
        .unwrap_err();
        assert!(unsupported.contains("Windows"), "{unsupported}");
        assert!(unsupported.contains("releases/tag/v0.1.3"), "{unsupported}");

        // Without a SHA256SUMS asset the URL is derived from the tag
        let no_sums = json!({
            "tag_name": "v0.1.4", "body": "", "assets": [
                { "name": "Orbit.app.tar.gz", "browser_download_url": "https://example.test/app", "size": 5 }
            ]
        });
        let payload = parse_release(&no_sums).unwrap();
        let update = evaluate_release(payload, "0.1.3", Some(TargetOs::MacOs), "aarch64")
            .unwrap()
            .unwrap();
        assert_eq!(
            update.checksums_url,
            format!("{RELEASE_DOWNLOAD_BASE}/v0.1.4/SHA256SUMS")
        );
    }

    #[test]
    fn checksum_lookup_matches_asset_names() {
        // Real release format: nested artifact dirs (`./deb/...`, `./macos/...`)
        let sums = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa  ./deb/Orbit_0.1.3_amd64.deb\n\
                    bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb  ./macos/Orbit.app.tar.gz\n";
        assert_eq!(
            find_checksum(sums, "Orbit.app.tar.gz").as_deref(),
            Some("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb")
        );
        // A `*` binary marker is accepted; a different name or malformed hash is not
        let marked = "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc *Orbit_0.1.3_x64-setup.exe";
        assert!(find_checksum(marked, "Orbit_0.1.3_x64-setup.exe").is_some());
        assert!(find_checksum(marked, "Orbit_0.1.4_x64-setup.exe").is_none());
        assert!(find_checksum("xyz  Orbit.app.tar.gz", "Orbit.app.tar.gz").is_none());
    }

    #[test]
    fn settings_default_clamp_and_persist_across_restarts() {
        let dir = std::env::temp_dir().join(format!("orbit-update-settings-{}", uuid::Uuid::new_v4()));
        let state = UpdateState::new(&dir);
        let defaults = state.settings_snapshot();
        assert!(defaults.auto_check, "auto check is on by default");
        assert_eq!(defaults.check_interval_minutes, DEFAULT_CHECK_INTERVAL_MINUTES);
        assert_eq!(defaults.last_checked_at, None);

        // Out-of-range interval is clamped into the supported range
        let saved = state
            .save_settings(UpdateSettingsInput {
                auto_check: false,
                check_interval_minutes: 1,
            })
            .unwrap();
        assert!(!saved.auto_check);
        assert_eq!(saved.check_interval_minutes, MIN_CHECK_INTERVAL_MINUTES);
        let saved = state
            .save_settings(UpdateSettingsInput {
                auto_check: true,
                check_interval_minutes: u64::MAX,
            })
            .unwrap();
        assert_eq!(saved.check_interval_minutes, MAX_CHECK_INTERVAL_MINUTES);

        // The backend-maintained last-checked time survives a settings save and a restart
        state.touch_last_checked(1_700_000_000_000);
        let reloaded = UpdateState::new(&dir);
        assert_eq!(
            reloaded.settings_snapshot().last_checked_at,
            Some(1_700_000_000_000)
        );
        assert_eq!(
            reloaded.settings_snapshot().check_interval_minutes,
            MAX_CHECK_INTERVAL_MINUTES
        );
        let saved = reloaded
            .save_settings(UpdateSettingsInput {
                auto_check: false,
                check_interval_minutes: 720,
            })
            .unwrap();
        assert_eq!(saved.last_checked_at, Some(1_700_000_000_000));
        assert_eq!(saved.check_interval_minutes, 720);

        // A corrupt settings file falls back to defaults instead of failing startup
        std::fs::write(dir.join("update_settings.json"), b"{not json").unwrap();
        let recovered = UpdateState::new(&dir);
        assert!(recovered.settings_snapshot().auto_check);
        assert_eq!(
            recovered.settings_snapshot().check_interval_minutes,
            DEFAULT_CHECK_INTERVAL_MINUTES
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// One canned response of the fake GitHub server.
    struct Res {
        status: &'static str,
        location: Option<String>,
        body: Vec<u8>,
    }

    fn res_ok(body: Vec<u8>) -> Res {
        Res {
            status: "200 OK",
            location: None,
            body,
        }
    }

    fn res_redirect(location: &str) -> Res {
        Res {
            status: "302 Found",
            location: Some(location.to_string()),
            body: Vec::new(),
        }
    }

    /// Serve the given routes over plain HTTP/1.1 (one request per connection, enough for the updater).
    fn serve(listener: TcpListener, routes: Vec<(String, Res)>) {
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { break };
                let mut buf = [0u8; 2048];
                let n = stream.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let path = req
                    .lines()
                    .next()
                    .and_then(|l| l.split_whitespace().nth(1))
                    .unwrap_or("/")
                    .to_string();
                let (status, location, body) = match routes.iter().find(|(p, _)| *p == path) {
                    Some((_, res)) => (res.status, res.location.clone(), res.body.clone()),
                    None => ("404 Not Found", None, b"{}".to_vec()),
                };
                let head = match location {
                    Some(loc) => format!(
                        "HTTP/1.1 {status}\r\nLocation: {loc}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    ),
                    None => format!(
                        "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    ),
                };
                let _ = stream.write_all(head.as_bytes());
                let _ = stream.write_all(&body);
                let _ = stream.flush();
            }
        });
    }

    /// All installer asset names the release workflow publishes for v9.9.9.
    fn all_asset_names() -> Vec<String> {
        [
            asset_name_for(TargetOs::MacOs, "aarch64", "9.9.9"),
            asset_name_for(TargetOs::Windows, "x86_64", "9.9.9"),
            asset_name_for(TargetOs::LinuxDeb, "x86_64", "9.9.9"),
            asset_name_for(TargetOs::LinuxDeb, "aarch64", "9.9.9"),
            asset_name_for(TargetOs::LinuxRpm, "x86_64", "9.9.9"),
            asset_name_for(TargetOs::LinuxRpm, "aarch64", "9.9.9"),
        ]
        .into_iter()
        .flatten()
        .collect()
    }

    /// Build a fake GitHub server:
    /// - `/tag/latest` → 302 to `.../releases/tag/v9.9.9` (the rate-limit-free release page check)
    /// - `/releases/latest` → API payload (or a 403 rate-limit error when `rate_limited`)
    /// - `/SHA256SUMS`, `/asset/<name>` (API-provided URLs), `/dl/v9.9.9/<name>` and `/dl/v9.9.9/SHA256SUMS`
    ///   (URLs derived from the tag when the API is unavailable)
    fn fake_release_server(payload: &[u8], digest: &str, rate_limited: bool) -> SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let base = format!("http://{addr}");
        let names = all_asset_names();
        let release = json!({
            "tag_name": "v9.9.9",
            "body": "notes",
            "html_url": "https://github.com/test/releases/tag/v9.9.9",
            "draft": false,
            "prerelease": false,
            "assets": names.iter().map(|name| json!({
                "name": name,
                "browser_download_url": format!("{base}/asset/{name}"),
                "size": payload.len()
            })).chain(std::iter::once(json!({
                "name": "SHA256SUMS",
                "browser_download_url": format!("{base}/SHA256SUMS"),
                "size": 128
            }))).collect::<Vec<_>>()
        });
        let sums = names
            .iter()
            .map(|n| format!("{digest}  {n}\n"))
            .collect::<String>();
        let mut routes: Vec<(String, Res)> = vec![
            (
                "/tag/latest".to_string(),
                res_redirect(&format!(
                    "https://github.com/{REPO}/releases/tag/v9.9.9"
                )),
            ),
            (
                "/releases/latest".to_string(),
                if rate_limited {
                    Res {
                        status: "403 Forbidden",
                        location: None,
                        body: br#"{"message":"API rate limit exceeded for 127.0.0.1."}"#.to_vec(),
                    }
                } else {
                    res_ok(serde_json::to_vec(&release).unwrap())
                },
            ),
            ("/SHA256SUMS".to_string(), res_ok(sums.clone().into_bytes())),
            (
                "/dl/v9.9.9/SHA256SUMS".to_string(),
                res_ok(sums.into_bytes()),
            ),
        ];
        for name in &names {
            routes.push((format!("/asset/{name}"), res_ok(payload.to_vec())));
            routes.push((
                format!("/dl/v9.9.9/{name}"),
                res_ok(payload.to_vec()),
            ));
        }
        serve(listener, routes);
        addr
    }

    /// Update state pointed at a fake server (both the API and the release page / download base).
    fn test_state(dir: &Path, addr: SocketAddr) -> UpdateState {
        let mut state = UpdateState::new(dir);
        state.api_url = format!("http://{addr}/releases/latest");
        state.release_latest_url = format!("http://{addr}/tag/latest");
        state.download_base = format!("http://{addr}/dl");
        state.current_version = "0.1.0".into();
        state
    }

    #[tokio::test]
    async fn check_finds_the_release_and_download_verifies_the_checksum() {
        let payload = b"fake-installer-bytes".to_vec();
        let digest = hex(&Sha256::digest(&payload));
        let addr = fake_release_server(&payload, &digest, false);
        let dir = std::env::temp_dir().join(format!("orbit-update-flow-{}", uuid::Uuid::new_v4()));
        let mut state = test_state(&dir, addr);

        // The same release is no longer an update once we are on that version (run first: it shares the status)
        state.current_version = "9.9.9".into();
        let view = state.check().await;
        assert_eq!(view.phase, UpdatePhase::UpToDate);
        assert!(view.release.is_none());
        state.current_version = "0.1.0".into();

        let view = state.check().await;
        assert_eq!(view.phase, UpdatePhase::Available, "{:?}", view.error);
        let release = view.release.clone().expect("release info");
        assert_eq!(release.version, "9.9.9");
        assert_eq!(release.notes, "notes");
        assert!(
            all_asset_names().contains(&release.asset_name),
            "unexpected asset {}",
            release.asset_name
        );
        // The API path carries the release notes and the asset size
        assert_eq!(release.notes, "notes");
        assert_eq!(release.asset_size, payload.len() as u64);
        assert!(view.last_checked_at.is_some());
        assert_eq!(view.progress, None);

        // Download runs in the background; poll until the phase settles
        state.start_download().unwrap();
        let mut final_view = state.view();
        for _ in 0..200 {
            final_view = state.view();
            if matches!(
                final_view.phase,
                UpdatePhase::Downloaded | UpdatePhase::Error
            ) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(
            final_view.phase,
            UpdatePhase::Downloaded,
            "{:?}",
            final_view.error
        );
        let path = final_view.downloaded_path.clone().expect("downloaded path");
        assert_eq!(std::fs::read(&path).unwrap(), payload);
        assert_eq!(final_view.progress.as_ref().unwrap().percent, 100);
        assert_eq!(
            Path::new(&path).file_name().unwrap().to_string_lossy(),
            final_view.release.unwrap().asset_name
        );
        // A check while a verified download is held must not throw it away
        let kept = state.check().await;
        assert_eq!(kept.phase, UpdatePhase::Downloaded);
        assert_eq!(kept.downloaded_path.as_deref(), Some(path.as_str()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// macOS bundle resolution: launched from a bundle -> replace that bundle; dev / bare binary -> install
    /// to /Applications (or ~/Applications), never fail with "not running from a .app".
    #[cfg(target_os = "macos")]
    #[test]
    fn macos_install_target_prefers_the_running_bundle_and_falls_back_to_applications() {
        let bundled = Path::new("/Applications/Orbit.app/Contents/MacOS/Orbit");
        assert_eq!(
            macos_install_bundle(bundled).unwrap(),
            PathBuf::from("/Applications/Orbit.app")
        );
        // A bundle in a writable location outside /Applications is replaced in place as well
        let tools = std::env::temp_dir().join(format!("orbit-update-tools-{}", uuid::Uuid::new_v4()));
        let bundle = tools.join("Orbit.app");
        std::fs::create_dir_all(bundle.join("Contents/MacOS")).unwrap();
        let custom = bundle.join("Contents/MacOS/orbit");
        assert_eq!(macos_install_bundle(&custom).unwrap(), bundle);
        let _ = std::fs::remove_dir_all(&tools);

        // A bundle in a read-only / missing location (e.g. a mounted DMG) falls back to the standard location
        let readonly = Path::new("/nonexistent-readonly/Orbit.app/Contents/MacOS/orbit");
        let target = macos_install_bundle(readonly).unwrap();
        assert_eq!(target.file_name().unwrap(), "Orbit.app");

        // Dev binary (no `.app` ancestor): falls back to a standard install location instead of erroring
        let dev = Path::new("/Users/me/orbit/web/src-tauri/target/debug/orbit");
        let target = macos_install_bundle(dev).unwrap();
        assert_eq!(target.file_name().unwrap(), "Orbit.app");
        let parent = target.parent().unwrap();
        assert!(
            parent == Path::new("/Applications")
                || (parent.ends_with("Applications") && parent.starts_with("/Users"))
                || (parent.ends_with("Applications") && parent.starts_with("/Volumes")),
            "unexpected install directory: {}",
            parent.display()
        );
        // A directory that merely *contains* `.app` in its name is not a bundle ancestor
        let tricky = Path::new("/Users/me/orbit-app/target/debug/orbit");
        let target = macos_install_bundle(tricky).unwrap();
        assert_eq!(target.file_name().unwrap(), "Orbit.app");
        assert!(!target.starts_with("/Users/me/orbit-app/target"));
    }

    /// Regression test: `start_download` used `tokio::spawn` while being called from a **synchronous** Tauri
    /// command on the main thread, where no Tokio runtime is entered - the panic ("there is no reactor running")
    /// killed the app the moment the user clicked "Download update". Run the whole flow without an ambient runtime.
    #[test]
    fn download_starts_without_an_ambient_tokio_runtime() {
        let payload = b"fake-installer-bytes".to_vec();
        let digest = hex(&Sha256::digest(&payload));
        let addr = fake_release_server(&payload, &digest, false);
        let dir = std::env::temp_dir().join(format!("orbit-update-sync-{}", uuid::Uuid::new_v4()));
        let state = test_state(&dir, addr);

        // A short-lived runtime only for the check; it is dropped before `start_download` below.
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let view = runtime.block_on(state.check());
        drop(runtime);
        assert_eq!(view.phase, UpdatePhase::Available, "{:?}", view.error);

        // Must not panic even though this thread is not inside any Tokio runtime context
        state.start_download().unwrap();
        let mut final_view = state.view();
        for _ in 0..300 {
            final_view = state.view();
            if matches!(
                final_view.phase,
                UpdatePhase::Downloaded | UpdatePhase::Error
            ) {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(
            final_view.phase,
            UpdatePhase::Downloaded,
            "{:?}",
            final_view.error
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn release_page_tag_parsing_and_asset_naming() {
        // Redirect Location: absolute and relative forms
        assert_eq!(
            parse_tag_from_location("https://github.com/chenx-io/orbit/releases/tag/v0.1.4").as_deref(),
            Some("v0.1.4")
        );
        assert_eq!(
            parse_tag_from_location("/chenx-io/orbit/releases/tag/v1.2.3-rc.1?foo=1").as_deref(),
            Some("v1.2.3-rc.1")
        );
        assert_eq!(parse_tag_from_location("https://github.com/chenx-io/orbit/releases"), None);
        // Directly served page fallback
        assert_eq!(
            parse_tag_from_html("<a href=\"/chenx-io/orbit/releases/tag/v0.2.0\">x</a>").as_deref(),
            Some("v0.2.0")
        );
        assert_eq!(parse_tag_from_html("<html>nothing here</html>"), None);

        // Asset naming convention of the release workflow
        assert_eq!(
            asset_name_for(TargetOs::Windows, "x86_64", "0.1.4").as_deref(),
            Some("Orbit_0.1.4_x64-setup.exe")
        );
        assert_eq!(asset_name_for(TargetOs::Windows, "aarch64", "0.1.4"), None);
        assert_eq!(
            asset_name_for(TargetOs::MacOs, "aarch64", "0.1.4").as_deref(),
            Some("Orbit.app.tar.gz")
        );
        assert_eq!(
            asset_name_for(TargetOs::LinuxDeb, "x86_64", "0.1.4").as_deref(),
            Some("Orbit_0.1.4_amd64.deb")
        );
        assert_eq!(
            asset_name_for(TargetOs::LinuxDeb, "aarch64", "0.1.4").as_deref(),
            Some("Orbit_0.1.4_arm64.deb")
        );
        assert_eq!(
            asset_name_for(TargetOs::LinuxRpm, "x86_64", "0.1.4").as_deref(),
            Some("Orbit-0.1.4-1.x86_64.rpm")
        );
        assert_eq!(
            asset_name_for(TargetOs::LinuxRpm, "aarch64", "0.1.4").as_deref(),
            Some("Orbit-0.1.4-1.aarch64.rpm")
        );
        assert_eq!(asset_name_for(TargetOs::LinuxDeb, "riscv64", "0.1.4"), None);

        // Tag-only evaluation builds the download + checksum URLs without any API call
        let update = evaluate_from_tag(
            "v0.1.4",
            "0.1.3",
            Some(TargetOs::MacOs),
            "aarch64",
            "https://example.test/dl",
        )
        .unwrap()
        .expect("newer tag must be an update");
        assert_eq!(update.info.version, "0.1.4");
        assert_eq!(update.info.asset_name, "Orbit.app.tar.gz");
        assert_eq!(
            update.asset_url,
            "https://example.test/dl/v0.1.4/Orbit.app.tar.gz"
        );
        assert_eq!(
            update.checksums_url,
            "https://example.test/dl/v0.1.4/SHA256SUMS"
        );
        assert_eq!(update.info.notes, "");
        // Same version → no update
        assert!(evaluate_from_tag(
            "v0.1.3",
            "0.1.3",
            Some(TargetOs::MacOs),
            "aarch64",
            "https://example.test/dl"
        )
        .unwrap()
        .is_none());
        // Platform without a matching asset → readable error pointing at the release page
        let err = evaluate_from_tag(
            "v0.1.4",
            "0.1.3",
            Some(TargetOs::Windows),
            "aarch64",
            "https://example.test/dl",
        )
        .unwrap_err();
        assert!(err.contains("releases/tag/v0.1.4"), "{err}");
    }

    #[tokio::test]
    async fn rate_limited_api_still_resolves_and_downloads_from_the_release_page() {
        let payload = b"fake-installer-bytes".to_vec();
        let digest = hex(&Sha256::digest(&payload));
        // API returns 403 rate-limit; only the release page redirect + derived asset URLs are usable
        let addr = fake_release_server(&payload, &digest, true);
        let dir = std::env::temp_dir().join(format!("orbit-update-limited-{}", uuid::Uuid::new_v4()));
        let state = test_state(&dir, addr);

        let view = state.check().await;
        assert_eq!(view.phase, UpdatePhase::Available, "{:?}", view.error);
        let release = view.release.clone().expect("release info");
        assert_eq!(release.version, "9.9.9");
        // Without the API there are no notes/sizes - the dialog links to the release page instead
        assert_eq!(release.notes, "");
        assert_eq!(release.asset_size, 0);
        assert_eq!(
            release.html_url,
            format!("https://github.com/{REPO}/releases/tag/v9.9.9")
        );
        let expected_asset = asset_name_for(
            current_target().expect("test host has a supported target"),
            std::env::consts::ARCH,
            "9.9.9",
        )
        .expect("test host has an installer asset");
        assert_eq!(release.asset_name, expected_asset);

        // The derived download + checksum URLs work end to end
        state.start_download().unwrap();
        let mut final_view = state.view();
        for _ in 0..200 {
            final_view = state.view();
            if matches!(
                final_view.phase,
                UpdatePhase::Downloaded | UpdatePhase::Error
            ) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(
            final_view.phase,
            UpdatePhase::Downloaded,
            "{:?}",
            final_view.error
        );
        let path = final_view.downloaded_path.expect("downloaded path");
        assert_eq!(std::fs::read(&path).unwrap(), payload);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Opt-in smoke test against the real GitHub Releases API (run with `cargo test -- --ignored`):
    /// verifies field names / asset selection still match what a live release serves.
    #[tokio::test]
    #[ignore = "hits the live GitHub Releases API"]
    async fn live_github_check_parses_the_current_release() {
        let dir = std::env::temp_dir().join(format!("orbit-update-live-{}", uuid::Uuid::new_v4()));
        let state = UpdateState::new(&dir);
        let view = state.check().await;
        match view.phase {
            UpdatePhase::Available => {
                let release = view.release.as_ref().expect("release info for an available update");
                assert!(!release.version.is_empty());
                assert!(!release.asset_name.is_empty());
                assert!(!release.html_url.is_empty());
                println!("available: {} -> {}", release.version, release.asset_name);
            }
            UpdatePhase::UpToDate => println!("up to date: {}", view.current_version),
            other => panic!("unexpected phase {other:?}: {:?}", view.error),
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn download_with_a_bad_checksum_fails_and_removes_the_file() {
        let payload = b"tampered-bytes".to_vec();
        let wrong = "0".repeat(64);
        let addr = fake_release_server(&payload, &wrong, false);
        let dir = std::env::temp_dir().join(format!("orbit-update-badsum-{}", uuid::Uuid::new_v4()));
        let state = test_state(&dir, addr);

        let view = state.check().await;
        assert_eq!(view.phase, UpdatePhase::Available);

        state.start_download().unwrap();
        let mut final_view = state.view();
        for _ in 0..200 {
            final_view = state.view();
            if matches!(
                final_view.phase,
                UpdatePhase::Downloaded | UpdatePhase::Error
            ) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(final_view.phase, UpdatePhase::Error);
        assert!(
            final_view.error.as_deref().unwrap_or("").contains("校验失败"),
            "{:?}",
            final_view.error
        );
        assert!(final_view.downloaded_path.is_none());
        // The rejected file must not stay on disk for a later install to pick up
        let entries: Vec<_> = std::fs::read_dir(dir.join("updates"))
            .map(|rd| rd.flatten().collect())
            .unwrap_or_default();
        assert!(entries.is_empty(), "leftover files: {entries:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
