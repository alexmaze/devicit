use serde::{Deserialize, Serialize};

use crate::adb::{self, AdbDevice};
use crate::hdc::{self, HdcTarget};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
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
pub enum Transport {
    Usb,
    Network { endpoint: Option<String> },
}

impl Transport {
    pub fn is_usb(&self) -> bool {
        matches!(self, Self::Usb)
    }

    pub fn is_network(&self) -> bool {
        matches!(self, Self::Network { .. })
    }

    #[allow(dead_code)]
    pub fn endpoint(&self) -> Option<&str> {
        match self {
            Self::Usb => None,
            Self::Network { endpoint } => endpoint.as_deref(),
        }
    }

    pub fn label(&self) -> &'static str {
        match self {
            Self::Usb => "USB",
            Self::Network { .. } => "Wi-Fi",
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
    pub transport: Transport,
    pub hardware_id: Option<String>,
    pub paired_network_serial: Option<String>,
    pub reason: String,
}

impl MirrorDevice {
    pub fn from_adb(device: &AdbDevice) -> Self {
        let state = match device.state {
            adb::DeviceState::Device => DeviceState::Ready,
            adb::DeviceState::Unauthorized => DeviceState::Unauthorized,
            adb::DeviceState::Offline => DeviceState::Offline,
            adb::DeviceState::Other(ref other) => DeviceState::Other(other.clone()),
        };
        let transport = if device.usb {
            Transport::Usb
        } else {
            Transport::Network {
                endpoint: Some(device.serial.clone()),
            }
        };
        let hardware_id = device
            .hardware_id
            .clone()
            .filter(|s| !s.is_empty())
            .or_else(|| {
                if device.usb {
                    Some(device.serial.clone())
                } else {
                    None
                }
            });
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
            transport,
            hardware_id,
            paired_network_serial: None,
            reason: device.reason().to_string(),
        }
    }

    pub fn from_hdc(
        target: &HdcTarget,
        name: String,
        detail: String,
        hardware_id: Option<String>,
    ) -> Self {
        let state = match target.state {
            hdc::TargetState::Connected => DeviceState::Ready,
            hdc::TargetState::Unauthorized => DeviceState::Unauthorized,
            hdc::TargetState::Offline => DeviceState::Offline,
            hdc::TargetState::Other(ref other) => DeviceState::Other(other.clone()),
        };
        let reason = match state {
            DeviceState::Ready => "可投屏".into(),
            DeviceState::Unauthorized => {
                if target.usb {
                    "请在手机上信任此电脑并开启 USB 调试".into()
                } else {
                    "请在手机上信任此电脑并确认无线调试已开启".into()
                }
            }
            DeviceState::Offline => "设备离线".into(),
            DeviceState::Unsupported => "暂不支持".into(),
            DeviceState::Other(_) => "设备状态不可用".into(),
        };
        let transport = if target.usb {
            Transport::Usb
        } else {
            Transport::Network {
                endpoint: Some(target.serial.clone()),
            }
        };
        let hardware_id = hardware_id.filter(|s| !s.is_empty()).or_else(|| {
            if target.usb {
                Some(target.serial.clone())
            } else {
                None
            }
        });
        Self {
            platform: Platform::Harmony,
            serial: target.serial.clone(),
            name,
            detail,
            state,
            transport,
            hardware_id,
            paired_network_serial: None,
            reason,
        }
    }

    pub fn is_usb(&self) -> bool {
        self.transport.is_usb()
    }

    pub fn is_network(&self) -> bool {
        self.transport.is_network()
    }

    pub fn disconnect_endpoint(&self) -> Option<&str> {
        if !self.is_network() {
            return None;
        }
        match self.platform {
            Platform::Android => {
                if self.serial.contains("._adb") {
                    None
                } else {
                    Some(self.serial.as_str())
                }
            }
            Platform::Harmony => Some(self.serial.as_str()),
            Platform::Ios => None,
        }
    }

    pub fn can_mirror(&self) -> bool {
        match self.platform {
            Platform::Android | Platform::Harmony => matches!(self.state, DeviceState::Ready),
            Platform::Ios => self.is_usb() && matches!(self.state, DeviceState::Ready),
        }
    }

    pub fn can_auto_mirror(&self) -> bool {
        self.is_usb() && self.can_mirror()
    }

    pub fn transport_badge(&self) -> &'static str {
        self.transport.label()
    }

    pub fn badge(&self) -> &'static str {
        match self.state {
            DeviceState::Ready => "可投屏",
            DeviceState::Unauthorized => "待授权",
            DeviceState::Offline => "离线",
            DeviceState::Unsupported => {
                if self.platform == Platform::Ios && self.is_network() {
                    "无线规划中"
                } else {
                    "暂不支持"
                }
            }
            DeviceState::Other(_) => "不可用",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn network_android_and_harmony_can_mirror_but_not_auto_mirror() {
        let adb_dev = AdbDevice {
            serial: "192.168.1.10:5555".into(),
            state: adb::DeviceState::Device,
            usb: false,
            model: "Pixel 9".into(),
            product: "tokay".into(),
            friendly_name: "Pixel 9".into(),
            hardware_id: Some("ABC123".into()),
        };
        let android = MirrorDevice::from_adb(&adb_dev);
        assert!(android.is_network());
        assert!(android.can_mirror());
        assert!(!android.can_auto_mirror());
        assert_eq!(android.transport_badge(), "Wi-Fi");
        assert_eq!(android.badge(), "可投屏");
        assert_eq!(android.disconnect_endpoint(), Some("192.168.1.10:5555"));

        let hdc_target = HdcTarget {
            serial: "192.168.1.20:5555".into(),
            usb: false,
            state: hdc::TargetState::Connected,
            extra: "localhost".into(),
        };
        let harmony = MirrorDevice::from_hdc(
            &hdc_target,
            "HUAWEI Mate 60 Pro".into(),
            "ALN-AL00 · 192.168.1.20:5555".into(),
            Some("7GK0226804002234".into()),
        );
        assert!(harmony.is_network());
        assert!(harmony.can_mirror());
        assert!(!harmony.can_auto_mirror());
        assert_eq!(harmony.hardware_id.as_deref(), Some("7GK0226804002234"));
    }

    #[test]
    fn ios_network_remains_planned_for_phase_two() {
        let ios = MirrorDevice {
            platform: Platform::Ios,
            serial: "00008130-0001".into(),
            name: "iPhone".into(),
            detail: "192.168.1.30".into(),
            state: DeviceState::Unsupported,
            transport: Transport::Network {
                endpoint: Some("192.168.1.30".into()),
            },
            hardware_id: Some("00008130-0001".into()),
            paired_network_serial: None,
            reason: "iOS 无线投屏将在下期支持".into(),
        };
        assert!(!ios.can_mirror());
        assert!(!ios.can_auto_mirror());
        assert_eq!(ios.badge(), "无线规划中");
        assert_eq!(ios.disconnect_endpoint(), None);
    }
}
