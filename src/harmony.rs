use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};

use crate::device::MirrorDevice;
use crate::hdc::{self, HdcTarget};
use crate::paths::{ensure_dir, harmony_asset_dir};
use crate::prefs::{Prefs, QualityPreset};

pub const REMOTE_DIR: &str = "/data/local/tmp";
pub const REMOTE_AGENT: &str = "/data/local/tmp/agent.so";
pub const REMOTE_SERVER: &str = "/data/local/tmp/libscreen_casting.z.so";
pub const GRPC_SOCKET: &str = "localabstract:scrcpy_grpc_socket";
pub const UITEST_SOCKET: &str = "localabstract:uitest_socket";
pub const TCP_GRPC_PORT: u16 = 5000;
pub const TCP_UITEST_PORT: u16 = 8012;

struct Asset {
    name: &'static str,
    bytes: &'static [u8],
}

const AGENTS: &[Asset] = &[
    Asset {
        name: "uitest_agent_1.1.3.so",
        bytes: include_bytes!("../assets/hosscrcpy/uitest_agent_1.1.3.so"),
    },
    Asset {
        name: "uitest_agent_1.1.5.so",
        bytes: include_bytes!("../assets/hosscrcpy/uitest_agent_1.1.5.so"),
    },
    Asset {
        name: "uitest_agent_1.1.12.so",
        bytes: include_bytes!("../assets/hosscrcpy/uitest_agent_1.1.12.so"),
    },
    Asset {
        name: "uitest_agent_1.2.3.so",
        bytes: include_bytes!("../assets/hosscrcpy/uitest_agent_1.2.3.so"),
    },
    Asset {
        name: "uitest_agent_x86_1.1.12.so",
        bytes: include_bytes!("../assets/hosscrcpy/uitest_agent_x86_1.1.12.so"),
    },
];

const SERVERS: &[Asset] = &[
    Asset {
        name: "libscrcpy_server0.z.so",
        bytes: include_bytes!("../assets/hosscrcpy/libscrcpy/libscrcpy_server0.z.so"),
    },
    Asset {
        name: "libscrcpy_server1.z.so",
        bytes: include_bytes!("../assets/hosscrcpy/libscrcpy/libscrcpy_server1.z.so"),
    },
    Asset {
        name: "libscrcpy_server2.z.so",
        bytes: include_bytes!("../assets/hosscrcpy/libscrcpy/libscrcpy_server2.z.so"),
    },
    Asset {
        name: "libscrcpy_server3.z.so",
        bytes: include_bytes!("../assets/hosscrcpy/libscrcpy/libscrcpy_server3.z.so"),
    },
    Asset {
        name: "libscrcpy_server_5.10-20260114.z.so",
        bytes: include_bytes!("../assets/hosscrcpy/libscrcpy/libscrcpy_server_5.10-20260114.z.so"),
    },
    Asset {
        name: "libscrcpy_server_emulator.z.so",
        bytes: include_bytes!("../assets/hosscrcpy/libscrcpy/libscrcpy_server_emulator.z.so"),
    },
    Asset {
        name: "libscrcpy_server_unix_6.3.1-20260113.z.so",
        bytes: include_bytes!("../assets/hosscrcpy/libscrcpy/libscrcpy_server_unix_6.3.1-20260113.z.so"),
    },
    Asset {
        name: "libscrcpy_server_unix_6.4-20260113.z.so",
        bytes: include_bytes!("../assets/hosscrcpy/libscrcpy/libscrcpy_server_unix_6.4-20260113.z.so"),
    },
    Asset {
        name: "libscrcpy_server_unix_6.5-20260313.z.so",
        bytes: include_bytes!("../assets/hosscrcpy/libscrcpy/libscrcpy_server_unix_6.5-20260313.z.so"),
    },
    Asset {
        name: "libscrcpy_server_unix_6.8-20260801.z.so",
        bytes: include_bytes!("../assets/hosscrcpy/libscrcpy/libscrcpy_server_unix_6.8-20260801.z.so"),
    },
    Asset {
        name: "libscrcpy_server_unix_6.9-20260801.z.so",
        bytes: include_bytes!("../assets/hosscrcpy/libscrcpy/libscrcpy_server_unix_6.9-20260801.z.so"),
    },
];

const TCP_SERVERS: &[&str] = &[
    "libscrcpy_server_5.10-20260114.z.so",
    "libscrcpy_server3.z.so",
    "libscrcpy_server2.z.so",
    "libscrcpy_server1.z.so",
    "libscrcpy_server0.z.so",
];

const UNIX_SERVERS: &[&str] = &[
    "libscrcpy_server_unix_6.9-20260801.z.so",
    "libscrcpy_server_unix_6.8-20260801.z.so",
    "libscrcpy_server_unix_6.5-20260313.z.so",
    "libscrcpy_server_unix_6.4-20260113.z.so",
    "libscrcpy_server_unix_6.3.1-20260113.z.so",
];

#[derive(Debug, Clone, Copy)]
pub struct CaptureParams {
    pub scale: u32,
    pub frame_rate: u32,
    pub bit_rate_mbps: u32,
}

impl CaptureParams {
    pub fn from_quality(quality: QualityPreset) -> Self {
        match quality {
            QualityPreset::Smooth => Self {
                scale: 1,
                frame_rate: 60,
                bit_rate_mbps: 12,
            },
            QualityPreset::Balanced => Self {
                scale: 1,
                frame_rate: 90,
                bit_rate_mbps: 20,
            },
            QualityPreset::Native => Self {
                scale: 1,
                frame_rate: 120,
                bit_rate_mbps: 30,
            },
        }
    }

    pub fn daemon_args(self, unix: bool) -> String {
        if !unix {
            return format!("-p {TCP_GRPC_PORT}");
        }
        let bit_rate = self.bit_rate_mbps << 10 << 10;
        format!(
            "-scale {} -frameRate {} -bitRate {} -p {} -iFrameInterval 2000 -repeatInterval 33",
            self.scale, self.frame_rate, bit_rate, TCP_GRPC_PORT
        )
    }
}

pub fn list_devices(hdc: &Path) -> Result<Vec<MirrorDevice>> {
    let targets = hdc::list_targets(hdc)?;
    Ok(targets.iter().map(|target| inspect_target(hdc, target)).collect())
}

fn inspect_target(hdc: &Path, target: &HdcTarget) -> MirrorDevice {
    if !target.usb {
        return MirrorDevice::from_hdc(
            target,
            "HarmonyOS 设备".into(),
            target.serial.clone(),
        );
    }
    if !matches!(target.state, hdc::TargetState::Connected) {
        return MirrorDevice::from_hdc(target, "HarmonyOS 设备".into(), target.serial.clone());
    }
    let name = hdc::param(hdc, &target.serial, "const.product.name")
        .ok()
        .filter(|s| !s.is_empty() && !s.contains("fail"))
        .or_else(|| {
            hdc::param(hdc, &target.serial, "const.product.model")
                .ok()
                .filter(|s| !s.is_empty())
        })
        .unwrap_or_else(|| "HarmonyOS 设备".into());
    let model = hdc::param(hdc, &target.serial, "const.product.model")
        .unwrap_or_default();
    let detail = if model.is_empty() {
        target.serial.clone()
    } else {
        format!("{model} · {}", target.serial)
    };
    MirrorDevice::from_hdc(target, name, detail)
}

pub fn find_hdc(prefs: &Prefs) -> Result<PathBuf> {
    hdc::find_hdc(prefs)
}

pub fn uitest_version(hdc: &Path, serial: &str) -> Result<String> {
    let out = hdc::shell(hdc, serial, "/system/bin/uitest --version")?;
    parse_version(&out).ok_or_else(|| anyhow!("无法读取 uitest 版本: {}", out.trim()))
}

pub fn parse_version(text: &str) -> Option<String> {
    for token in text.split_whitespace() {
        let cleaned = token.trim_matches(|c: char| !c.is_ascii_digit() && c != '.');
        if cleaned.chars().filter(|c| *c == '.').count() >= 2
            && cleaned.chars().all(|c| c.is_ascii_digit() || c == '.')
        {
            return Some(cleaned.to_string());
        }
    }
    None
}

pub fn cmp_version(left: &str, right: &str) -> i32 {
    let parse = |s: &str| -> Vec<u32> {
        s.split('.')
            .map(|p| p.parse::<u32>().unwrap_or(0))
            .collect()
    };
    let a = parse(left);
    let b = parse(right);
    let n = a.len().max(b.len());
    for i in 0..n {
        let lv = *a.get(i).unwrap_or(&0);
        let rv = *b.get(i).unwrap_or(&0);
        if lv != rv {
            return lv as i32 - rv as i32;
        }
    }
    0
}

pub fn uses_unix_socket(version: &str) -> bool {
    cmp_version(version, "6.0.2.1") >= 0
}

pub fn agent_name(version: &str, arch: &str) -> &'static str {
    if arch.contains("x86") {
        return "uitest_agent_x86_1.1.12.so";
    }
    if cmp_version(version, "5.1.1.2") < 0 {
        "uitest_agent_1.1.3.so"
    } else if cmp_version(version, "5.1.1.3") < 0 {
        "uitest_agent_1.1.5.so"
    } else if cmp_version(version, "6.0.2.1") < 0 {
        "uitest_agent_1.1.12.so"
    } else {
        "uitest_agent_1.2.3.so"
    }
}

pub fn server_candidates(version: &str) -> Vec<&'static str> {
    if uses_unix_socket(version) {
        UNIX_SERVERS.to_vec()
    } else {
        TCP_SERVERS.to_vec()
    }
}

pub fn extract_assets() -> Result<PathBuf> {
    let dir = harmony_asset_dir();
    ensure_dir(&dir)?;
    ensure_dir(&dir.join("libscrcpy"))?;
    for asset in AGENTS {
        write_asset(&dir.join(asset.name), asset.bytes)?;
    }
    for asset in SERVERS {
        write_asset(&dir.join("libscrcpy").join(asset.name), asset.bytes)?;
    }
    Ok(dir)
}

fn write_asset(path: &Path, bytes: &[u8]) -> Result<()> {
    if path.is_file() {
        if let Ok(meta) = fs::metadata(path) {
            if meta.len() == bytes.len() as u64 {
                return Ok(());
            }
        }
    }
    fs::write(path, bytes).with_context(|| format!("无法写出 {}", path.display()))
}

pub fn local_agent_path(name: &str) -> PathBuf {
    harmony_asset_dir().join(name)
}

pub fn local_server_path(name: &str) -> PathBuf {
    harmony_asset_dir().join("libscrcpy").join(name)
}

pub fn device_arch(hdc: &Path, serial: &str) -> String {
    hdc::shell(hdc, serial, "uname -m")
        .unwrap_or_default()
        .trim()
        .to_string()
}

pub fn wakeup(hdc: &Path, serial: &str) {
    let _ = hdc::shell(hdc, serial, "power-shell wakeup");
}

pub fn screen_size(hdc: &Path, serial: &str) -> Option<(u16, u16)> {
    let dump = hdc::shell(hdc, serial, "hidumper -s RenderService -a screen").ok()?;
    parse_screen_size(&dump)
}

pub fn parse_screen_size(dump: &str) -> Option<(u16, u16)> {
    for line in dump.lines() {
        if !line.contains("isVirtual=false") {
            continue;
        }
        if let Some(size) = parse_resolution_token(line, "physical resolution=")
            .or_else(|| parse_resolution_token(line, "render resolution="))
        {
            return Some(size);
        }
    }
    parse_resolution_token(dump, "physical resolution=")
        .or_else(|| parse_resolution_token(dump, "render resolution="))
}

fn parse_resolution_token(text: &str, key: &str) -> Option<(u16, u16)> {
    let rest = text.split(key).nth(1)?;
    let token = rest.split(|c: char| c == ',' || c.is_whitespace()).next()?;
    let (w, h) = token.split_once('x')?;
    let width = w.parse().ok()?;
    let height = h.parse().ok()?;
    if width == 0 || height == 0 {
        None
    } else {
        Some((width, height))
    }
}

pub fn set_stay_awake(hdc: &Path, serial: &str, enabled: bool) -> Result<()> {
    if enabled {
        hdc::shell(hdc, serial, "power-shell timeout -o 2147483647")?;
    } else {
        hdc::shell(hdc, serial, "power-shell timeout -r")?;
    }
    Ok(())
}

pub fn is_cloud_device(hdc: &Path, serial: &str) -> bool {
    hdc::shell(hdc, serial, "file /system/lib64/libCPHMediaEngine.z.so")
        .map(|out| !out.contains("No such file or directory"))
        .unwrap_or(false)
}

pub fn push_agent(hdc: &Path, serial: &str, version: &str) -> Result<()> {
    extract_assets()?;
    let arch = device_arch(hdc, serial);
    let name = agent_name(version, &arch);
    let local = local_agent_path(name);
    if !local.is_file() {
        bail!("缺少 uitest agent: {name}");
    }
    hdc::file_send(hdc, serial, &local, REMOTE_AGENT)
}

pub fn push_server(hdc: &Path, serial: &str, name: &str) -> Result<()> {
    extract_assets()?;
    let local = if is_cloud_device(hdc, serial) {
        local_server_path("libscrcpy_server_emulator.z.so")
    } else {
        local_server_path(name)
    };
    if !local.is_file() {
        bail!("缺少投屏组件: {name}");
    }
    hdc::file_send(hdc, serial, &local, REMOTE_SERVER)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_compare_and_agent_pick() {
        assert!(cmp_version("7.0.0.1", "6.0.2.1") > 0);
        assert!(uses_unix_socket("7.0.0.1"));
        assert!(!uses_unix_socket("5.1.0.0"));
        assert_eq!(agent_name("7.0.0.1", "aarch64"), "uitest_agent_1.2.3.so");
        assert_eq!(agent_name("5.1.1.1", "aarch64"), "uitest_agent_1.1.3.so");
        assert_eq!(
            server_candidates("7.0.0.1")[0],
            "libscrcpy_server_unix_6.9-20260801.z.so"
        );
    }

    #[test]
    fn parse_uitest_version_line() {
        assert_eq!(parse_version("7.0.0.1\n").as_deref(), Some("7.0.0.1"));
        assert_eq!(
            parse_version("uitest version 6.0.2.1").as_deref(),
            Some("6.0.2.1")
        );
    }

    #[test]
    fn parse_physical_screen_size() {
        let dump = "screen[0]: id=0, render resolution=1280x2832, physical resolution=1280x2832, isVirtual=false\n\
                    screen[1]: render resolution=640x1416, isVirtual=true";
        assert_eq!(parse_screen_size(dump), Some((1280, 2832)));
    }

    #[test]
    fn harmony_quality_keeps_native_scale() {
        assert_eq!(CaptureParams::from_quality(QualityPreset::Smooth).scale, 1);
        assert_eq!(CaptureParams::from_quality(QualityPreset::Balanced).frame_rate, 90);
        assert_eq!(CaptureParams::from_quality(QualityPreset::Native).frame_rate, 120);
    }
}
