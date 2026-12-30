use crate::adb::{self, AdbDevice};
use crate::hdc::{self, HdcTarget};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Platform {
    Android,
    Ios,
    Harmony,
}

impl Platform {
    pub fn label(self) -> &'static str {
        match self {
            Self::Android => "Android",
            Self::Ios => "iOS",
            Self::Harmony => "HarmonyOS",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeviceState {
    Ready,
    Unauthorized,
    Offline,
    Unsupported,
    Other(String),
}

#[derive(Debug, Clone)]
pub struct MirrorDevice {
    pub platform: Platform,
    pub serial: String,
    pub name: String,
    pub detail: String,
    pub state: DeviceState,
    pub usb: bool,
    pub reason: String,
}

impl MirrorDevice {
    pub fn from_adb(device: &AdbDevice) -> Self {
        let state = if !device.usb {
            DeviceState::Unsupported
        } else {
            match device.state {
                adb::DeviceState::Device => DeviceState::Ready,
                adb::DeviceState::Unauthorized => DeviceState::Unauthorized,
                adb::DeviceState::Offline => DeviceState::Offline,
                adb::DeviceState::Other(ref other) => DeviceState::Other(other.clone()),
            }
        };
        Self {
            platform: Platform::Android,
            serial: device.serial.clone(),
            name: device.display_name(),
            detail: if device.model.is_empty() {
                device.serial.clone()
            } else {
                format!("{} · {}", device.model, device.serial)
            },
            state,
            usb: device.usb,
            reason: device.reason().to_string(),
        }
    }

    pub fn from_hdc(target: &HdcTarget, name: String, detail: String) -> Self {
        let state = if !target.usb {
            DeviceState::Unsupported
        } else {
            match target.state {
                hdc::TargetState::Connected => DeviceState::Ready,
                hdc::TargetState::Unauthorized => DeviceState::Unauthorized,
                hdc::TargetState::Offline => DeviceState::Offline,
                hdc::TargetState::Other(ref other) => DeviceState::Other(other.clone()),
            }
        };
        let reason = if !target.usb {
            "第一期不支持无线投屏".into()
        } else {
            match state {
                DeviceState::Ready => "可投屏".into(),
                DeviceState::Unauthorized => "请在手机上信任此电脑并开启 USB 调试".into(),
                DeviceState::Offline => "设备离线".into(),
                DeviceState::Unsupported => "暂不支持".into(),
                DeviceState::Other(_) => "设备状态不可用".into(),
            }
        };
        Self {
            platform: Platform::Harmony,
            serial: target.serial.clone(),
            name,
            detail,
            state,
            usb: target.usb,
            reason,
        }
    }

    pub fn can_mirror(&self) -> bool {
        self.usb && matches!(self.state, DeviceState::Ready)
    }

    pub fn badge(&self) -> &'static str {
        if !self.usb {
            return "无线暂不支持";
        }
        match self.state {
            DeviceState::Ready => "可投屏",
            DeviceState::Unauthorized => "待授权",
            DeviceState::Offline => "离线",
            DeviceState::Unsupported => "暂不支持",
            DeviceState::Other(_) => "不可用",
        }
    }
}
