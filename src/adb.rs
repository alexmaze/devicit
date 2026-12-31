use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Context, Result, anyhow, bail};
use parking_lot::Mutex;

use crate::prefs::Prefs;

static SERVER_STARTED: AtomicBool = AtomicBool::new(false);

#[derive(Default)]
struct AdbCache {
    sdk: HashMap<String, u32>,
    pushed_server: HashSet<String>,
}

fn adb_cache() -> &'static Mutex<AdbCache> {
    static CACHE: OnceLock<Mutex<AdbCache>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(AdbCache::default()))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeviceState {
    Device,
    Unauthorized,
    Offline,
    Other(String),
}

#[derive(Debug, Clone)]
pub struct AdbDevice {
    pub serial: String,
    pub state: DeviceState,
    pub usb: bool,
    pub model: String,
    pub product: String,
}

impl AdbDevice {
    pub fn display_name(&self) -> String {
        if !self.model.is_empty() {
            self.model.clone()
        } else if !self.product.is_empty() {
            self.product.clone()
        } else {
            self.serial.clone()
        }
    }

    pub fn can_mirror(&self) -> bool {
        self.usb && matches!(self.state, DeviceState::Device)
    }

    pub fn reason(&self) -> &'static str {
        if !self.usb {
            return "第一期不支持无线投屏";
        }
        match self.state {
            DeviceState::Device => "可投屏",
            DeviceState::Unauthorized => "请在手机上允许 USB 调试",
            DeviceState::Offline => "设备离线",
            DeviceState::Other(_) => "设备状态不可用",
        }
    }
}

pub fn find_adb(prefs: &Prefs) -> Result<PathBuf> {
    let mut candidates = Vec::new();
    if let Some(path) = &prefs.adb_path {
        candidates.push(path.clone());
    }
    if let Ok(path) = which("adb") {
        candidates.push(path);
    }
    if let Ok(home) = std::env::var("ANDROID_HOME") {
        candidates.push(PathBuf::from(home).join("platform-tools/adb"));
    }
    if let Ok(home) = std::env::var("ANDROID_SDK_ROOT") {
        candidates.push(PathBuf::from(home).join("platform-tools/adb"));
    }
    let user_home = crate::paths::home_dir();
    candidates.push(user_home.join("Library/Android/sdk/platform-tools/adb"));
    candidates.push(PathBuf::from("/opt/homebrew/bin/adb"));
    candidates.push(PathBuf::from("/usr/local/bin/adb"));

    for path in candidates {
        if path.is_file() {
            return Ok(path);
        }
    }
    bail!("找不到 adb。请安装 Android platform-tools，或手动选择 adb。")
}

fn which(name: &str) -> Result<PathBuf> {
    let output = Command::new("/usr/bin/which").arg(name).output()?;
    if !output.status.success() {
        bail!("not found");
    }
    let path = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if path.is_empty() {
        bail!("not found");
    }
    Ok(PathBuf::from(path))
}

pub fn run_adb(adb: &Path, serial: Option<&str>, args: &[&str]) -> Result<String> {
    let mut cmd = Command::new(adb);
    if let Some(serial) = serial {
        cmd.arg("-s").arg(serial);
    }
    cmd.args(args);
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    let output = cmd
        .output()
        .with_context(|| format!("无法执行 adb {}", args.join(" ")))?;
    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).to_string();
    if !output.status.success() {
        bail!(
            "adb {} 失败: {}",
            args.join(" "),
            if stderr.trim().is_empty() {
                stdout.trim()
            } else {
                stderr.trim()
            }
        );
    }
    Ok(stdout)
}

pub fn list_devices(adb: &Path) -> Result<Vec<AdbDevice>> {
    if !SERVER_STARTED.load(Ordering::Relaxed) {
        if run_adb(adb, None, &["start-server"]).is_ok() {
            SERVER_STARTED.store(true, Ordering::Relaxed);
        }
    }
    let output = match run_adb(adb, None, &["devices", "-l"]) {
        Ok(out) => out,
        Err(_) => {
            SERVER_STARTED.store(false, Ordering::Relaxed);
            let _ = run_adb(adb, None, &["start-server"]);
            let out = run_adb(adb, None, &["devices", "-l"])?;
            SERVER_STARTED.store(true, Ordering::Relaxed);
            out
        }
    };
    let mut devices = Vec::new();
    for line in output.lines().skip(1) {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let mut parts = line.split_whitespace();
        let serial = match parts.next() {
            Some(s) => s.to_string(),
            None => continue,
        };
        let state_raw = parts.next().unwrap_or("").to_string();
        let rest: Vec<&str> = parts.collect();
        let usb = rest.iter().any(|p| p.starts_with("usb:")) || !serial.contains(':');
        let model = rest
            .iter()
            .find_map(|p| p.strip_prefix("model:"))
            .unwrap_or("")
            .replace('_', " ");
        let product = rest
            .iter()
            .find_map(|p| p.strip_prefix("product:"))
            .unwrap_or("")
            .to_string();
        let state = match state_raw.as_str() {
            "device" => DeviceState::Device,
            "unauthorized" => DeviceState::Unauthorized,
            "offline" => DeviceState::Offline,
            other => DeviceState::Other(other.to_string()),
        };
        devices.push(AdbDevice {
            serial,
            state,
            usb,
            model,
            product,
        });
    }
    let ready: HashSet<&str> = devices
        .iter()
        .filter(|d| d.usb && matches!(d.state, DeviceState::Device))
        .map(|d| d.serial.as_str())
        .collect();
    {
        let mut cache = adb_cache().lock();
        cache.sdk.retain(|s, _| ready.contains(s.as_str()));
        cache.pushed_server.retain(|s| ready.contains(s.as_str()));
    }
    Ok(devices)
}

pub fn sdk_int(adb: &Path, serial: &str) -> Result<u32> {
    if let Some(&cached) = adb_cache().lock().sdk.get(serial) {
        return Ok(cached);
    }
    let out = run_adb(
        adb,
        Some(serial),
        &["shell", "getprop", "ro.build.version.sdk"],
    )?;
    let sdk: u32 = out
        .trim()
        .parse()
        .map_err(|_| anyhow!("无法读取 Android API 版本"))?;
    adb_cache().lock().sdk.insert(serial.to_string(), sdk);
    Ok(sdk)
}

pub fn is_server_pushed(serial: &str) -> bool {
    adb_cache().lock().pushed_server.contains(serial)
}

pub fn invalidate_server_push(serial: &str) {
    adb_cache().lock().pushed_server.remove(serial);
}

pub fn get_setting(adb: &Path, serial: &str, namespace: &str, key: &str) -> Result<String> {
    let out = run_adb(
        adb,
        Some(serial),
        &["shell", "settings", "get", namespace, key],
    )?;
    Ok(out.trim().to_string())
}

pub fn put_setting(
    adb: &Path,
    serial: &str,
    namespace: &str,
    key: &str,
    value: &str,
) -> Result<()> {
    run_adb(
        adb,
        Some(serial),
        &["shell", "settings", "put", namespace, key, value],
    )?;
    Ok(())
}

pub fn push_server(adb: &Path, serial: &str, local: &Path) -> Result<()> {
    if adb_cache().lock().pushed_server.contains(serial) {
        return Ok(());
    }
    run_adb(
        adb,
        Some(serial),
        &[
            "push",
            local.to_str().unwrap(),
            "/data/local/tmp/scrcpy-server.jar",
        ],
    )?;
    adb_cache().lock().pushed_server.insert(serial.to_string());
    Ok(())
}
