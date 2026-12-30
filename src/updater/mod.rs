pub mod http;
pub mod install;
pub mod version;

use std::collections::HashMap;
use std::fs;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, Sender, SyncSender};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow, bail};
use chrono::Utc;
use parking_lot::Mutex;
use serde::Deserialize;

use crate::paths::{ensure_dir, updates_dir};
use crate::prefs::Prefs;

use self::http::{download_file, extract_origin_key, fetch_text, validate_download_url};
use self::install::{
    Installability, cleanup_stale_staging, detect_installability, spawn_apply_and_relaunch,
    verify_and_extract,
};
use self::version::{SemVer, current_arch, current_platform_key, current_version};

const DEFAULT_MANIFEST_URL: &str =
    "https://github.com/alexmaze/devicit/releases/latest/download/latest.json";
const DEFAULT_RELEASES_API_URL: &str =
    "https://api.github.com/repos/alexmaze/devicit/releases/latest";
const AUTO_CHECK_INITIAL_DELAY: Duration = Duration::from_secs(3);
const AUTO_CHECK_INTERVAL: Duration = Duration::from_secs(12 * 3600);
const METADATA_TIMEOUT_SECS: f64 = 15.0;
const DOWNLOAD_TIMEOUT_SECS: f64 = 300.0;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseInfo {
    pub version: String,
    pub tag: String,
    pub notes: String,
    pub html_url: String,
    #[allow(dead_code)]
    pub published_at: String,
    pub asset_filename: String,
    pub asset_url: String,
    pub asset_sha256: String,
    pub asset_size: Option<u64>,
    pub installability: Installability,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdatePhase {
    Idle,
    Checking {
        manual: bool,
    },
    Available(ReleaseInfo),
    Downloading {
        info: ReleaseInfo,
        received: u64,
        total: Option<u64>,
    },
    Verifying {
        info: ReleaseInfo,
    },
    Installing {
        info: ReleaseInfo,
    },
    Failed {
        message: String,
        info: Option<ReleaseInfo>,
        manual: bool,
    },
}

#[derive(Debug, Clone)]
pub enum UpdateNotice {
    UpToDate { version: String },
    FoundUpdate { manual: bool },
    CheckFailed { message: String },
    LastCheckRecorded(i64),
    ReadyToQuit,
}

enum UpdaterCmd {
    Check { manual: bool },
    SetAutoCheck(bool),
    SkipVersion(String),
    StartInstall,
    DismissFailure,
}

#[derive(Clone)]
pub struct UpdateHandle {
    cmd_tx: Sender<UpdaterCmd>,
    phase: Arc<Mutex<UpdatePhase>>,
    notices: Arc<Mutex<Vec<UpdateNotice>>>,
    cancel_download: Arc<AtomicBool>,
    wake_tx: SyncSender<()>,
}

impl UpdateHandle {
    pub fn spawn(prefs: Prefs, wake_tx: SyncSender<()>) -> Self {
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let phase = Arc::new(Mutex::new(UpdatePhase::Idle));
        let notices = Arc::new(Mutex::new(Vec::new()));
        let cancel_download = Arc::new(AtomicBool::new(false));

        let phase_thread = phase.clone();
        let notices_thread = notices.clone();
        let cancel_thread = cancel_download.clone();
        let wake_thread = wake_tx.clone();

        thread::Builder::new()
            .name("devicit-updater".into())
            .spawn(move || {
                cleanup_stale_staging();
                let mut worker = UpdaterWorker {
                    cmd_rx,
                    phase: phase_thread,
                    notices: notices_thread,
                    cancel_download: cancel_thread,
                    wake_tx: wake_thread,
                    auto_check: prefs.update.auto_check,
                    skipped_version: prefs.update.skipped_version,
                    next_auto_check: prefs
                        .update
                        .auto_check
                        .then(|| Instant::now() + AUTO_CHECK_INITIAL_DELAY),
                    custom_manifest_url: std::env::var("DEVICIT_UPDATE_URL")
                        .ok()
                        .filter(|s| !s.trim().is_empty()),
                };
                worker.run();
            })
            .expect("spawn devicit updater");

        Self {
            cmd_tx,
            phase,
            notices,
            cancel_download,
            wake_tx,
        }
    }

    pub fn phase(&self) -> UpdatePhase {
        self.phase.lock().clone()
    }

    pub fn drain_notices(&self) -> Vec<UpdateNotice> {
        self.notices.lock().drain(..).collect()
    }

    pub fn check_manual(&self) {
        let _ = self.cmd_tx.send(UpdaterCmd::Check { manual: true });
    }

    pub fn set_auto_check(&self, enabled: bool) {
        let _ = self.cmd_tx.send(UpdaterCmd::SetAutoCheck(enabled));
    }

    pub fn skip_version(&self, version: String) {
        let _ = self.cmd_tx.send(UpdaterCmd::SkipVersion(version));
    }

    pub fn start_install(&self) {
        self.cancel_download.store(false, Ordering::Relaxed);
        let _ = self.cmd_tx.send(UpdaterCmd::StartInstall);
    }

    pub fn cancel_download(&self) {
        self.cancel_download.store(true, Ordering::Relaxed);
        let _ = self.wake_tx.try_send(());
    }

    pub fn dismiss_failure(&self) {
        let _ = self.cmd_tx.send(UpdaterCmd::DismissFailure);
    }
}

struct UpdaterWorker {
    cmd_rx: mpsc::Receiver<UpdaterCmd>,
    phase: Arc<Mutex<UpdatePhase>>,
    notices: Arc<Mutex<Vec<UpdateNotice>>>,
    cancel_download: Arc<AtomicBool>,
    wake_tx: SyncSender<()>,
    auto_check: bool,
    skipped_version: Option<String>,
    next_auto_check: Option<Instant>,
    custom_manifest_url: Option<String>,
}

impl UpdaterWorker {
    fn run(&mut self) {
        loop {
            let timeout = match self.next_auto_check {
                Some(deadline) if self.auto_check => {
                    deadline.saturating_duration_since(Instant::now())
                }
                _ => Duration::from_secs(3600),
            };

            match self.cmd_rx.recv_timeout(timeout) {
                Ok(cmd) => self.handle_cmd(cmd),
                Err(RecvTimeoutError::Timeout) => {
                    if self.auto_check {
                        if let Some(deadline) = self.next_auto_check {
                            if Instant::now() >= deadline {
                                self.next_auto_check = Some(Instant::now() + AUTO_CHECK_INTERVAL);
                                self.perform_check(false);
                            }
                        }
                    }
                }
                Err(RecvTimeoutError::Disconnected) => break,
            }
        }
    }

    fn set_phase(&self, next: UpdatePhase) {
        *self.phase.lock() = next;
        let _ = self.wake_tx.try_send(());
    }

    fn push_notice(&self, notice: UpdateNotice) {
        self.notices.lock().push(notice);
        let _ = self.wake_tx.try_send(());
    }

    fn handle_cmd(&mut self, cmd: UpdaterCmd) {
        match cmd {
            UpdaterCmd::Check { manual } => {
                if self.auto_check {
                    self.next_auto_check = Some(Instant::now() + AUTO_CHECK_INTERVAL);
                }
                self.perform_check(manual);
            }
            UpdaterCmd::SetAutoCheck(enabled) => {
                self.auto_check = enabled;
                self.next_auto_check = enabled.then(|| Instant::now() + AUTO_CHECK_INTERVAL);
            }
            UpdaterCmd::SkipVersion(version) => {
                self.skipped_version = Some(version.clone());
                let should_clear = matches!(
                    &*self.phase.lock(),
                    UpdatePhase::Available(info) if info.version == version
                );
                if should_clear {
                    self.set_phase(UpdatePhase::Idle);
                }
            }
            UpdaterCmd::StartInstall => {
                let info = match self.phase.lock().clone() {
                    UpdatePhase::Available(info) => Some(info),
                    UpdatePhase::Failed { info: Some(info), .. } => Some(info),
                    _ => None,
                };
                if let Some(info) = info {
                    self.perform_install(info);
                }
            }
            UpdaterCmd::DismissFailure => {
                let current = self.phase.lock().clone();
                if let UpdatePhase::Failed { info, .. } = current {
                    match info {
                        Some(info) => self.set_phase(UpdatePhase::Available(info)),
                        None => self.set_phase(UpdatePhase::Idle),
                    }
                }
            }
        }
    }

    fn perform_check(&mut self, manual: bool) {
        if matches!(
            &*self.phase.lock(),
            UpdatePhase::Downloading { .. }
                | UpdatePhase::Verifying { .. }
                | UpdatePhase::Installing { .. }
        ) {
            return;
        }

        let previous_available = match self.phase.lock().clone() {
            UpdatePhase::Available(info) => Some(info),
            _ => None,
        };

        self.set_phase(UpdatePhase::Checking { manual });
        log::info!("checking for updates (manual={manual})");

        let now_ts = Utc::now().timestamp();
        let current = current_version();

        match fetch_latest_release(self.custom_manifest_url.as_deref()) {
            Ok(release) => {
                self.push_notice(UpdateNotice::LastCheckRecorded(now_ts));
                let Some(remote_ver) = SemVer::parse(&release.version) else {
                    log::warn!("remote release version is not valid SemVer: {}", release.version);
                    if manual {
                        self.set_phase(UpdatePhase::Idle);
                        self.push_notice(UpdateNotice::CheckFailed {
                            message: format!("远端版本号格式无效: {}", release.version),
                        });
                    } else {
                        self.set_phase(previous_available.map_or(UpdatePhase::Idle, UpdatePhase::Available));
                    }
                    return;
                };

                if remote_ver <= current {
                    log::info!("devicit is up to date (current={current}, latest={remote_ver})");
                    self.set_phase(UpdatePhase::Idle);
                    if manual {
                        self.push_notice(UpdateNotice::UpToDate {
                            version: current.to_string(),
                        });
                    }
                    return;
                }

                if !manual && self.skipped_version.as_deref() == Some(release.version.as_str()) {
                    log::info!("skipping update {} per user preference", release.version);
                    self.set_phase(UpdatePhase::Idle);
                    return;
                }

                log::info!("update available: {} -> {}", current, release.version);
                self.set_phase(UpdatePhase::Available(release));
                self.push_notice(UpdateNotice::FoundUpdate { manual });
            }
            Err(err) => {
                log::warn!("update check failed (manual={manual}): {err:#}");
                if manual {
                    let message = format!("{err}");
                    self.set_phase(previous_available.map_or(UpdatePhase::Idle, UpdatePhase::Available));
                    self.push_notice(UpdateNotice::CheckFailed { message });
                } else {
                    self.set_phase(previous_available.map_or(UpdatePhase::Idle, UpdatePhase::Available));
                }
            }
        }
    }

    fn perform_install(&mut self, info: ReleaseInfo) {
        let (target_app, needs_admin) = match &info.installability {
            Installability::Ready {
                app_path,
                needs_admin,
            } => (app_path.clone(), *needs_admin),
            other => {
                self.set_phase(UpdatePhase::Failed {
                    message: other
                        .unavailable_reason()
                        .unwrap_or("当前环境不支持原地更新")
                        .to_string(),
                    info: Some(info),
                    manual: true,
                });
                return;
            }
        };

        let custom_origin = self
            .custom_manifest_url
            .as_deref()
            .and_then(extract_origin_key);
        if let Err(err) = validate_download_url(&info.asset_url, custom_origin.as_deref()) {
            self.set_phase(UpdatePhase::Failed {
                message: format!("{err}"),
                info: Some(info),
                manual: true,
            });
            return;
        }

        let stage_dir = updates_dir().join(format!("staging-v{}", info.version));
        let _ = fs::remove_dir_all(&stage_dir);
        if let Err(err) = ensure_dir(&stage_dir) {
            self.set_phase(UpdatePhase::Failed {
                message: format!("无法准备更新目录: {err}"),
                info: Some(info),
                manual: true,
            });
            return;
        }
        let zip_path = stage_dir.join(&info.asset_filename);

        self.cancel_download.store(false, Ordering::Relaxed);
        self.set_phase(UpdatePhase::Downloading {
            info: info.clone(),
            received: 0,
            total: info.asset_size,
        });
        log::info!("downloading update {} from {}", info.version, info.asset_url);

        let dl_result = download_file(
            &info.asset_url,
            &zip_path,
            DOWNLOAD_TIMEOUT_SECS,
            &self.cancel_download,
            |received, total| {
                self.set_phase(UpdatePhase::Downloading {
                    info: info.clone(),
                    received,
                    total: total.or(info.asset_size),
                });
            },
        );

        if let Err(err) = dl_result {
            let _ = fs::remove_dir_all(&stage_dir);
            if self.cancel_download.load(Ordering::Relaxed) {
                log::info!("update download cancelled by user");
                self.set_phase(UpdatePhase::Available(info));
            } else {
                log::warn!("update download failed: {err:#}");
                self.set_phase(UpdatePhase::Failed {
                    message: format!("{err}"),
                    info: Some(info),
                    manual: true,
                });
            }
            return;
        }

        self.set_phase(UpdatePhase::Verifying { info: info.clone() });
        log::info!("verifying downloaded update {}", info.version);

        let staged_app = match verify_and_extract(
            &zip_path,
            &info.asset_sha256,
            &info.version,
            &stage_dir,
        ) {
            Ok(path) => path,
            Err(err) => {
                let _ = fs::remove_dir_all(&stage_dir);
                log::warn!("update verification failed: {err:#}");
                self.set_phase(UpdatePhase::Failed {
                    message: format!("{err}"),
                    info: Some(info),
                    manual: true,
                });
                return;
            }
        };

        self.set_phase(UpdatePhase::Installing { info: info.clone() });
        log::info!(
            "spawning updater helper (target={}, needs_admin={needs_admin})",
            target_app.display()
        );

        if let Err(err) =
            spawn_apply_and_relaunch(&staged_app, &stage_dir, &target_app, needs_admin)
        {
            let _ = fs::remove_dir_all(&stage_dir);
            log::error!("failed to spawn update helper: {err:#}");
            self.set_phase(UpdatePhase::Failed {
                message: format!("{err}"),
                info: Some(info),
                manual: true,
            });
            return;
        }

        self.push_notice(UpdateNotice::ReadyToQuit);
    }
}

#[derive(Debug, Deserialize)]
struct LatestManifest {
    version: String,
    #[serde(default)]
    tag: String,
    #[serde(default)]
    published_at: String,
    #[serde(default)]
    html_url: String,
    #[serde(default)]
    notes: String,
    #[serde(default)]
    platforms: HashMap<String, ManifestAsset>,
}

#[derive(Debug, Deserialize)]
struct ManifestAsset {
    filename: String,
    url: String,
    sha256: String,
    #[serde(default)]
    size: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct GhRelease {
    tag_name: String,
    #[serde(default)]
    html_url: String,
    #[serde(default)]
    published_at: Option<String>,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    assets: Vec<GhAsset>,
}

#[derive(Debug, Deserialize)]
struct GhAsset {
    name: String,
    browser_download_url: String,
    #[serde(default)]
    size: Option<u64>,
}

fn fetch_latest_release(custom_manifest_url: Option<&str>) -> Result<ReleaseInfo> {
    let manifest_url = custom_manifest_url.unwrap_or(DEFAULT_MANIFEST_URL);
    let custom_origin = custom_manifest_url.and_then(extract_origin_key);
    validate_download_url(manifest_url, custom_origin.as_deref())?;

    let resp = fetch_text(manifest_url, METADATA_TIMEOUT_SECS)?;
    if resp.status == 200 {
        if let Ok(info) = parse_latest_manifest(&resp.body, current_platform_key(), detect_installability()) {
            validate_download_url(&info.asset_url, custom_origin.as_deref())?;
            return Ok(info);
        }
        if custom_manifest_url.is_some() {
            bail!("无法解析自定义更新清单 latest.json");
        }
    } else if custom_manifest_url.is_some() {
        bail!("拉取更新清单失败: HTTP {}", resp.status);
    }

    // Fallback to GitHub Releases REST API when latest.json is absent (e.g. older releases).
    log::info!(
        "latest.json unavailable (status={}), falling back to GitHub Releases API",
        resp.status
    );
    let api_resp = fetch_text(DEFAULT_RELEASES_API_URL, METADATA_TIMEOUT_SECS)?;
    if api_resp.status == 403 {
        bail!("GitHub API 请求受限（已触发频率限制），请稍后重试");
    }
    if api_resp.status != 200 {
        bail!("检查更新失败: 服务器返回 HTTP {}", api_resp.status);
    }

    let gh: GhRelease = serde_json::from_str(&api_resp.body)
        .map_err(|e| anyhow!("无法解析 GitHub Release 响应: {e}"))?;
    let sums_asset = gh
        .assets
        .iter()
        .find(|a| a.name == "SHA256SUMS.txt")
        .ok_or_else(|| anyhow!("当前发布版本缺少 SHA256SUMS.txt，无法自动校验"))?;
    validate_download_url(&sums_asset.browser_download_url, None)?;
    let sums_resp = fetch_text(&sums_asset.browser_download_url, METADATA_TIMEOUT_SECS)?;
    if sums_resp.status != 200 {
        bail!("拉取 SHA256SUMS.txt 失败: HTTP {}", sums_resp.status);
    }

    let info = parse_github_release(
        &api_resp.body,
        &sums_resp.body,
        current_arch(),
        detect_installability(),
    )?;
    validate_download_url(&info.asset_url, None)?;
    Ok(info)
}

fn parse_latest_manifest(
    json_str: &str,
    platform_key: &str,
    installability: Installability,
) -> Result<ReleaseInfo> {
    let manifest: LatestManifest =
        serde_json::from_str(json_str).map_err(|e| anyhow!("解析 latest.json 失败: {e}"))?;
    let ver = SemVer::parse(&manifest.version)
        .ok_or_else(|| anyhow!("latest.json 版本号无效: {}", manifest.version))?;
    let asset = manifest
        .platforms
        .get(platform_key)
        .ok_or_else(|| anyhow!("更新清单中不包含当前架构 ({platform_key}) 的安装包"))?;
    let tag = if manifest.tag.trim().is_empty() {
        ver.as_tag()
    } else {
        manifest.tag.trim().to_string()
    };
    let html_url = if manifest.html_url.trim().is_empty() {
        format!("https://github.com/alexmaze/devicit/releases/tag/{tag}")
    } else {
        manifest.html_url.trim().to_string()
    };
    Ok(ReleaseInfo {
        version: ver.to_string(),
        tag,
        notes: clean_release_notes(&manifest.notes),
        html_url,
        published_at: manifest.published_at,
        asset_filename: asset.filename.clone(),
        asset_url: asset.url.clone(),
        asset_sha256: asset.sha256.trim().to_ascii_lowercase(),
        asset_size: asset.size,
        installability,
    })
}

fn parse_github_release(
    release_json: &str,
    sha256sums_txt: &str,
    arch: &str,
    installability: Installability,
) -> Result<ReleaseInfo> {
    let gh: GhRelease = serde_json::from_str(release_json)
        .map_err(|e| anyhow!("解析 GitHub Release JSON 失败: {e}"))?;
    let ver = SemVer::parse(&gh.tag_name)
        .ok_or_else(|| anyhow!("GitHub Release tag 不是标准版本号: {}", gh.tag_name))?;
    let expected_zip = format!("Devicit-{}-macos-{arch}.zip", gh.tag_name);
    let zip_asset = gh
        .assets
        .iter()
        .find(|a| a.name == expected_zip)
        .or_else(|| {
            let suffix = format!("-macos-{arch}.zip");
            gh.assets.iter().find(|a| a.name.ends_with(&suffix))
        })
        .ok_or_else(|| anyhow!("发布版本中未找到适用于 macOS {arch} 的 .zip 安装包"))?;

    let sums = parse_sha256sums(sha256sums_txt);
    let sha256 = sums
        .get(&zip_asset.name)
        .cloned()
        .ok_or_else(|| anyhow!("SHA256SUMS.txt 中未找到 {} 的校验值", zip_asset.name))?;

    Ok(ReleaseInfo {
        version: ver.to_string(),
        tag: gh.tag_name,
        notes: clean_release_notes(gh.body.as_deref().unwrap_or("")),
        html_url: gh.html_url,
        published_at: gh.published_at.unwrap_or_default(),
        asset_filename: zip_asset.name.clone(),
        asset_url: zip_asset.browser_download_url.clone(),
        asset_sha256: sha256,
        asset_size: zip_asset.size,
        installability,
    })
}

pub fn parse_sha256sums(text: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for line in text.lines() {
        let mut parts = line.split_whitespace();
        let Some(hash) = parts.next() else {
            continue;
        };
        let Some(name) = parts.last() else {
            continue;
        };
        let hash = hash.to_ascii_lowercase();
        let name = name.trim_start_matches('*');
        if hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit()) && !name.is_empty() {
            map.insert(name.to_string(), hash);
        }
    }
    map
}

/// Extracts concise human-readable lines from GitHub release notes for the popover preview.
pub fn clean_release_notes(raw: &str) -> String {
    let mut lines = Vec::new();
    let mut in_code_block = false;
    let mut skip_install_section = false;

    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("```") {
            in_code_block = !in_code_block;
            continue;
        }
        if in_code_block {
            continue;
        }
        if trimmed.starts_with("### 安装说明") {
            skip_install_section = true;
            continue;
        }
        if trimmed.starts_with("## ") || trimmed.starts_with("### ") {
            skip_install_section = false;
            let heading = trimmed.trim_start_matches('#').trim();
            if !heading.is_empty() && !heading.eq_ignore_ascii_case("What's Changed") {
                lines.push(heading.to_string());
            }
            continue;
        }
        if skip_install_section || trimmed.is_empty() {
            continue;
        }
        if trimmed.starts_with("**Full Changelog**") {
            continue;
        }
        let cleaned = trimmed
            .trim_start_matches("* ")
            .trim_start_matches("- ")
            .replace("**", "");
        if !cleaned.is_empty() {
            lines.push(format!("• {cleaned}"));
        }
    }

    if lines.is_empty() {
        "包含稳定性改进与问题修复。".into()
    } else {
        lines.into_iter().take(6).collect::<Vec<_>>().join("\n")
    }
}

pub fn format_bytes(bytes: u64) -> String {
    const MB: f64 = 1024.0 * 1024.0;
    const KB: f64 = 1024.0;
    if bytes as f64 >= MB {
        format!("{:.1} MB", bytes as f64 / MB)
    } else if bytes as f64 >= KB {
        format!("{:.0} KB", bytes as f64 / KB)
    } else {
        format!("{bytes} B")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_latest_manifest_json() {
        let json = r####"{
          "schema_version": 1,
          "version": "0.2.0",
          "tag": "v0.2.0",
          "published_at": "2026-12-31T00:00:00Z",
          "html_url": "https://github.com/alexmaze/devicit/releases/tag/v0.2.0",
          "notes": "### 安装说明（macOS Apple Silicon）\n- 下载 dmg\n\n## What's Changed\n* feat: support auto update\n* fix: minor ui tweak\n**Full Changelog**: https://github.com/alexmaze/devicit/compare/v0.1.0...v0.2.0",
          "platforms": {
            "macos-arm64": {
              "filename": "Devicit-v0.2.0-macos-arm64.zip",
              "url": "https://github.com/alexmaze/devicit/releases/download/v0.2.0/Devicit-v0.2.0-macos-arm64.zip",
              "sha256": "511e6e434ead878b6f21323cdddaf46d5a2e16dc48b1948874832a4eb066d60a",
              "size": 15728640
            }
          }
        }"####;
        let info = parse_latest_manifest(json, "macos-arm64", Installability::NotBundled).unwrap();
        assert_eq!(info.version, "0.2.0");
        assert_eq!(info.tag, "v0.2.0");
        assert_eq!(info.asset_filename, "Devicit-v0.2.0-macos-arm64.zip");
        assert_eq!(info.asset_size, Some(15_728_640));
        assert!(info.notes.contains("feat: support auto update"));
        assert!(!info.notes.contains("下载 dmg"));
        assert!(!info.notes.contains("Full Changelog"));
    }

    #[test]
    fn parses_github_release_fallback_with_sha256sums() {
        let release_json = r####"{
          "tag_name": "v0.1.5",
          "html_url": "https://github.com/alexmaze/devicit/releases/tag/v0.1.5",
          "published_at": "2026-12-30T12:00:00Z",
          "body": "## What's Changed\n- fix: reconnect issue",
          "assets": [
            {
              "name": "Devicit-v0.1.5-macos-arm64.zip",
              "browser_download_url": "https://github.com/alexmaze/devicit/releases/download/v0.1.5/Devicit-v0.1.5-macos-arm64.zip",
              "size": 12345678
            },
            {
              "name": "SHA256SUMS.txt",
              "browser_download_url": "https://github.com/alexmaze/devicit/releases/download/v0.1.5/SHA256SUMS.txt",
              "size": 200
            }
          ]
        }"####;
        let sums = "511e6e434ead878b6f21323cdddaf46d5a2e16dc48b1948874832a4eb066d60a  Devicit-v0.1.5-macos-arm64.zip\n";
        let info =
            parse_github_release(release_json, sums, "arm64", Installability::NotBundled).unwrap();
        assert_eq!(info.version, "0.1.5");
        assert_eq!(
            info.asset_sha256,
            "511e6e434ead878b6f21323cdddaf46d5a2e16dc48b1948874832a4eb066d60a"
        );
        assert_eq!(info.notes, "• fix: reconnect issue");
    }
}
