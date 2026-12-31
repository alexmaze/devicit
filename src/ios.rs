use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::OnceLock;

use anyhow::{Context, Result, anyhow, bail};
use idevice::provider::IdeviceProvider;
use idevice::services::amfi::AmfiClient;
use idevice::services::lockdown::LockdownClient;
use idevice::usbmuxd::{Connection, UsbmuxdAddr, UsbmuxdConnection};
use idevice::{IdeviceService, provider::UsbmuxdProvider};
use parking_lot::Mutex;
use tokio::runtime::Runtime;

use crate::device::{DeviceState, MirrorDevice, Platform, Transport};

fn device_cache() -> &'static Mutex<HashMap<String, MirrorDevice>> {
    static CACHE: OnceLock<Mutex<HashMap<String, MirrorDevice>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

pub fn runtime() -> &'static Runtime {
    static RT: OnceLock<Runtime> = OnceLock::new();
    RT.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .thread_name("devicit-ios")
            .build()
            .expect("无法创建 iOS 运行时")
    })
}

pub fn list_devices() -> Result<Vec<MirrorDevice>> {
    let (tx, rx) = std::sync::mpsc::channel();
    runtime().spawn(async move {
        let _ = tx.send(list_devices_async().await);
    });
    rx.recv_timeout(std::time::Duration::from_secs(4))
        .map_err(|_| anyhow!("读取 iOS 设备列表超时"))?
}

async fn list_devices_async() -> Result<Vec<MirrorDevice>> {
    let mut usbmuxd = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        UsbmuxdConnection::default(),
    )
    .await
    .map_err(|_| anyhow!("连接 usbmuxd 超时"))?
    .context("无法连接 usbmuxd，请确认已安装 Xcode 或 Apple Mobile Device 支持")?;
    let devices = tokio::time::timeout(std::time::Duration::from_secs(2), usbmuxd.get_devices())
        .await
        .map_err(|_| anyhow!("列出 iOS 设备超时"))?
        .context("无法列出 iOS 设备")?;
    let present: HashSet<String> = devices.iter().map(|d| d.udid.clone()).collect();
    device_cache().lock().retain(|udid, _| present.contains(udid));

    let usb_udids: HashSet<String> = devices
        .iter()
        .filter(|d| matches!(d.connection_type, Connection::Usb))
        .map(|d| d.udid.clone())
        .collect();

    let mut seen_udids = HashSet::new();
    let mut out = Vec::with_capacity(devices.len());
    for device in devices {
        let usb = matches!(device.connection_type, Connection::Usb);
        if !usb && usb_udids.contains(&device.udid) {
            continue;
        }
        if !seen_udids.insert(device.udid.clone()) {
            continue;
        }
        let endpoint = match &device.connection_type {
            Connection::Network(ip) => Some(ip.to_string()),
            _ => None,
        };
        if usb {
            if let Some(cached) = device_cache().lock().get(&device.udid).cloned() {
                if matches!(cached.state, DeviceState::Ready | DeviceState::Unsupported) {
                    out.push(cached);
                    continue;
                }
            }
        }
        let info = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            inspect_device(&device.udid, usb, endpoint.clone()),
        )
        .await
        .unwrap_or_else(|_| MirrorDevice {
            platform: Platform::Ios,
            serial: device.udid.clone(),
            name: "iPhone".into(),
            detail: device.udid.clone(),
            state: DeviceState::Offline,
            transport: if usb {
                Transport::Usb
            } else {
                Transport::Network { endpoint }
            },
            hardware_id: Some(device.udid.clone()),
            paired_network_serial: None,
            reason: "读取 iPhone 信息超时，请解锁后重试".into(),
        });
        if usb && matches!(info.state, DeviceState::Ready | DeviceState::Unsupported) {
            device_cache().lock().insert(device.udid.clone(), info.clone());
        }
        out.push(info);
    }
    Ok(out)
}

async fn inspect_device(udid: &str, usb: bool, endpoint: Option<String>) -> MirrorDevice {
    if !usb {
        let detail = endpoint
            .as_ref()
            .map(|ip| format!("{ip} · {udid}"))
            .unwrap_or_else(|| udid.to_string());
        return MirrorDevice {
            platform: Platform::Ios,
            serial: udid.to_string(),
            name: "iOS 设备".into(),
            detail,
            state: DeviceState::Unsupported,
            transport: Transport::Network { endpoint },
            hardware_id: Some(udid.to_string()),
            paired_network_serial: None,
            reason: "iOS 无线投屏将在下期支持".into(),
        };
    }
    match read_device_info(udid).await {
        Ok(info) => info,
        Err(err) => {
            let message = err.to_string();
            let unauthorized = message.contains("Pair")
                || message.contains("pair")
                || message.contains("Trust")
                || message.contains("lockdown")
                || message.contains("Password")
                || message.contains("Invalid Host");
            MirrorDevice {
                platform: Platform::Ios,
                serial: udid.to_string(),
                name: "iPhone".into(),
                detail: udid.to_string(),
                state: if unauthorized {
                    DeviceState::Unauthorized
                } else {
                    DeviceState::Offline
                },
                transport: Transport::Usb,
                hardware_id: Some(udid.to_string()),
                paired_network_serial: None,
                reason: if unauthorized {
                    "请在 iPhone 上信任此电脑".into()
                } else {
                    format!("无法读取设备信息: {message}")
                },
            }
        }
    }
}

async fn read_device_info(udid: &str) -> Result<MirrorDevice> {
    let provider = usb_provider(udid).await?;
    let mut lockdown = LockdownClient::connect(&provider)
        .await
        .context("无法连接 lockdownd")?;
    let pairing = provider
        .get_pairing_file()
        .await
        .context("请在 iPhone 上信任此电脑")?;
    lockdown
        .start_session(&pairing)
        .await
        .context("请在 iPhone 上信任此电脑")?;

    let name = lockdown_string(&mut lockdown, "DeviceName")
        .await
        .unwrap_or_else(|| "iPhone".into());
    let version = lockdown_string(&mut lockdown, "ProductVersion")
        .await
        .unwrap_or_default();
    let product = lockdown_string(&mut lockdown, "ProductType")
        .await
        .unwrap_or_default();
    let major = version
        .split('.')
        .next()
        .and_then(|v| v.parse::<u32>().ok())
        .unwrap_or(0);

    let mut developer_mode = false;
    if let Ok(Ok(mut amfi)) = tokio::time::timeout(
        std::time::Duration::from_millis(800),
        AmfiClient::connect(&provider),
    )
    .await
    {
        developer_mode = amfi.get_developer_mode_status().await.unwrap_or(false);
    }

    let (state, reason) = if major > 0 && major < 27 {
        (
            DeviceState::Unsupported,
            format!("需要 iOS 27 或更高版本，当前为 {version}"),
        )
    } else if !developer_mode {
        (
            DeviceState::Unauthorized,
            "请打开开发者模式：设置 → 隐私与安全性 → 开发者模式".into(),
        )
    } else {
        (DeviceState::Ready, "可投屏".into())
    };

    Ok(MirrorDevice {
        platform: Platform::Ios,
        serial: udid.to_string(),
        name: name.clone(),
        detail: if version.is_empty() {
            udid.to_string()
        } else if product.is_empty() {
            format!("iOS {version} · {udid}")
        } else {
            format!("{product} · iOS {version}")
        },
        state,
        transport: Transport::Usb,
        hardware_id: Some(udid.to_string()),
        paired_network_serial: None,
        reason,
    })
}

async fn lockdown_string(lockdown: &mut LockdownClient, key: &str) -> Option<String> {
    lockdown
        .get_value(Some(key), None)
        .await
        .ok()
        .and_then(|v| v.as_string().map(|s| s.to_string()))
        .filter(|s| !s.is_empty())
}

pub async fn usb_provider(udid: &str) -> Result<UsbmuxdProvider> {
    let mut usbmuxd = UsbmuxdConnection::default()
        .await
        .context("无法连接 usbmuxd")?;
    let device = usbmuxd
        .get_device(udid)
        .await
        .map_err(|err| anyhow!("找不到 iOS 设备 {udid}: {err}"))?;
    if !matches!(device.connection_type, Connection::Usb) {
        bail!("iOS 无线投屏将在下期支持");
    }
    Ok(device.to_provider(UsbmuxdAddr::default(), "devicit"))
}

pub fn ddi_restore_dir() -> Result<PathBuf> {
    let candidates = [
        PathBuf::from("/Library/Developer/DeveloperDiskImages/iOS_DDI/Restore"),
        PathBuf::from(
            "/Applications/Xcode.app/Contents/Developer/Platforms/iPhoneOS.platform/Library/Developer/DeveloperDiskImages/iOS_DDI/Restore",
        ),
    ];
    for path in candidates {
        if path.join("BuildManifest.plist").is_file() {
            return Ok(path);
        }
    }
    if let Ok(output) = std::process::Command::new("/usr/bin/xcode-select")
        .arg("-p")
        .output()
    {
        if output.status.success() {
            let developer = String::from_utf8_lossy(&output.stdout).trim().to_string();
            let path = PathBuf::from(developer)
                .join("Platforms/iPhoneOS.platform/Library/Developer/DeveloperDiskImages/iOS_DDI/Restore");
            if path.join("BuildManifest.plist").is_file() {
                return Ok(path);
            }
        }
    }
    bail!("找不到 iOS Developer Disk Image。请安装 Xcode 27 或更新的命令行工具。")
}

pub fn has_display_service(handshake: &idevice::rsd::RsdHandshake) -> bool {
    handshake
        .services
        .keys()
        .any(|name| name.contains("coredevice.displayservice"))
}
