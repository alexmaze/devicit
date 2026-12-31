use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::sync::OnceLock;

use anyhow::Result;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};

use crate::device::Platform;
use crate::paths::{ensure_dir, prefs_path, support_dir};

pub const MAX_NETWORK_HISTORY: usize = 12;

fn prefs_file_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum QualityPreset {
    Smooth,
    Balanced,
    Native,
}

impl Default for QualityPreset {
    fn default() -> Self {
        Self::Balanced
    }
}

impl QualityPreset {
    pub fn label(self) -> &'static str {
        match self {
            Self::Smooth => "流畅",
            Self::Balanced => "均衡",
            Self::Native => "原画",
        }
    }

    pub fn max_size(self) -> u32 {
        match self {
            Self::Smooth => 1280,
            Self::Balanced => 1920,
            Self::Native => 0,
        }
    }

    pub fn bit_rate(self) -> u32 {
        match self {
            Self::Smooth => 4_000_000,
            Self::Balanced => 8_000_000,
            Self::Native => 12_000_000,
        }
    }

    pub fn max_fps(self) -> u32 {
        match self {
            Self::Smooth => 30,
            Self::Balanced => 60,
            Self::Native => 60,
        }
    }

    pub fn next_lower(self) -> Option<Self> {
        match self {
            Self::Native => Some(Self::Balanced),
            Self::Balanced => Some(Self::Smooth),
            Self::Smooth => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WindowGeom {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_uuid: Option<String>,
}

pub const CURRENT_LAYOUT_VERSION: u32 = 2;

fn default_stay_awake() -> bool {
    true
}

fn default_crosshair() -> bool {
    false
}

fn default_display_on() -> bool {
    true
}

fn default_auto_check() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdatePrefs {
    #[serde(default = "default_auto_check")]
    pub auto_check: bool,
    #[serde(default)]
    pub skipped_version: Option<String>,
    #[serde(default)]
    pub last_check_ts: Option<i64>,
}

impl Default for UpdatePrefs {
    fn default() -> Self {
        Self {
            auto_check: default_auto_check(),
            skipped_version: None,
            last_check_ts: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NetworkEndpoint {
    pub platform: Platform,
    pub address: String,
    #[serde(default)]
    pub label: Option<String>,
    #[serde(default)]
    pub last_connected_ts: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DevicePrefs {
    #[serde(default = "default_crosshair")]
    pub crosshair: bool,
    #[serde(default = "default_stay_awake")]
    pub stay_awake: bool,
    #[serde(default)]
    pub quality: Option<QualityPreset>,
    #[serde(default = "default_display_on")]
    pub display_on: bool,
}

impl DevicePrefs {
    fn with_defaults(stay_awake: bool) -> Self {
        Self {
            crosshair: default_crosshair(),
            stay_awake,
            quality: None,
            display_on: default_display_on(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Prefs {
    pub quality: QualityPreset,
    pub last_serial: Option<String>,
    pub adb_path: Option<PathBuf>,
    #[serde(default)]
    pub hdc_path: Option<PathBuf>,
    #[serde(default)]
    pub window: Option<WindowGeom>,
    #[serde(default)]
    pub always_on_top: bool,
    #[serde(default)]
    pub layout_version: u32,
    #[serde(default = "default_stay_awake")]
    pub stay_awake: bool,
    pub stay_awake_dirty: bool,
    pub stay_awake_original: Option<String>,
    #[serde(default)]
    pub stay_awake_originals: HashMap<String, String>,
    #[serde(default)]
    pub devices: HashMap<String, DevicePrefs>,
    #[serde(default)]
    pub update: UpdatePrefs,
    #[serde(default)]
    pub network_history: Vec<NetworkEndpoint>,
}

impl Default for Prefs {
    fn default() -> Self {
        Self {
            quality: QualityPreset::Balanced,
            last_serial: None,
            adb_path: None,
            hdc_path: None,
            window: None,
            always_on_top: false,
            layout_version: CURRENT_LAYOUT_VERSION,
            stay_awake: true,
            stay_awake_dirty: false,
            stay_awake_original: None,
            stay_awake_originals: HashMap::new(),
            devices: HashMap::new(),
            update: UpdatePrefs::default(),
            network_history: Vec::new(),
        }
    }
}

impl Prefs {
    pub fn load() -> Self {
        let path = prefs_path();
        fs::read_to_string(path)
            .ok()
            .and_then(|s| serde_json::from_str::<Self>(&s).ok())
            .map(|mut prefs| {
                prefs.migrate_stay_awake();
                prefs
            })
            .unwrap_or_default()
    }

    pub fn save(&self) -> Result<()> {
        ensure_dir(&support_dir())?;
        let path = prefs_path();
        let tmp = path.with_extension("json.tmp");
        fs::write(&tmp, serde_json::to_string_pretty(self)?)?;
        fs::rename(&tmp, &path)?;
        Ok(())
    }

    pub fn save_window_geom(&self) -> Result<()> {
        let _guard = prefs_file_lock().lock();
        let mut disk = Self::load();
        disk.window = self.window.clone();
        disk.layout_version = self.layout_version;
        disk.save()
    }

    pub fn save_always_on_top(&self) -> Result<()> {
        let _guard = prefs_file_lock().lock();
        let mut disk = Self::load();
        disk.always_on_top = self.always_on_top;
        disk.save()
    }

    pub fn crosshair_for(&self, serial: &str) -> bool {
        self.devices
            .get(serial)
            .map(|device| device.crosshair)
            .unwrap_or_else(default_crosshair)
    }

    pub fn stay_awake_for(&self, serial: &str) -> bool {
        self.devices
            .get(serial)
            .map(|device| device.stay_awake)
            .unwrap_or(self.stay_awake)
    }

    pub fn quality_for(&self, serial: &str) -> QualityPreset {
        self.devices
            .get(serial)
            .and_then(|device| device.quality)
            .unwrap_or(self.quality)
    }

    pub fn quality_for_device(
        &self,
        serial: &str,
        platform: Platform,
        is_network: bool,
    ) -> QualityPreset {
        if let Some(explicit) = self.devices.get(serial).and_then(|device| device.quality) {
            return explicit;
        }
        if is_network && matches!(platform, Platform::Harmony) {
            return QualityPreset::Smooth;
        }
        self.quality
    }

    pub fn upsert_network_history(&mut self, mut entry: NetworkEndpoint) {
        let existing_label = self
            .network_history
            .iter()
            .find(|item| item.platform == entry.platform && item.address == entry.address)
            .and_then(|item| item.label.clone());
        if entry.label.as_deref().map(str::trim).unwrap_or("").is_empty() {
            entry.label = existing_label;
        }
        self.network_history
            .retain(|item| !(item.platform == entry.platform && item.address == entry.address));
        self.network_history.insert(0, entry);
        self.network_history.truncate(MAX_NETWORK_HISTORY);
    }

    pub fn remove_network_history(&mut self, platform: Platform, address: &str) -> bool {
        let before = self.network_history.len();
        self.network_history
            .retain(|item| !(item.platform == platform && item.address == address));
        self.network_history.len() != before
    }

    pub fn save_network_history(&self) -> Result<()> {
        let _guard = prefs_file_lock().lock();
        let mut disk = Self::load();
        disk.network_history = self.network_history.clone();
        disk.save()
    }

    pub fn display_on_for(&self, serial: &str) -> bool {
        self.devices
            .get(serial)
            .map(|device| device.display_on)
            .unwrap_or_else(default_display_on)
    }

    pub fn set_device_crosshair(&mut self, serial: &str, enabled: bool) {
        self.device_entry_mut(serial).crosshair = enabled;
    }

    pub fn set_device_stay_awake(&mut self, serial: &str, enabled: bool) {
        self.device_entry_mut(serial).stay_awake = enabled;
    }

    pub fn set_device_quality(&mut self, serial: &str, quality: QualityPreset) {
        self.device_entry_mut(serial).quality = Some(quality);
    }

    pub fn set_device_display_on(&mut self, serial: &str, on: bool) {
        self.device_entry_mut(serial).display_on = on;
    }

    pub fn save_device_crosshair(&self, serial: &str) -> Result<()> {
        let _guard = prefs_file_lock().lock();
        let mut disk = Self::load();
        disk.set_device_crosshair(serial, self.crosshair_for(serial));
        disk.save()
    }

    pub fn save_update_prefs(&self) -> Result<()> {
        let _guard = prefs_file_lock().lock();
        let mut disk = Self::load();
        disk.update = self.update.clone();
        disk.save()
    }

    pub fn save_session_state(&self) -> Result<()> {
        let _guard = prefs_file_lock().lock();
        let mut disk = Self::load();
        disk.quality = self.quality;
        disk.last_serial = self.last_serial.clone();
        disk.adb_path = self.adb_path.clone();
        disk.hdc_path = self.hdc_path.clone();
        disk.stay_awake = self.stay_awake;
        disk.stay_awake_dirty = self.stay_awake_dirty;
        disk.stay_awake_original = self.stay_awake_original.clone();
        disk.stay_awake_originals = self.stay_awake_originals.clone();
        for (serial, device) in &self.devices {
            disk.set_device_stay_awake(serial, device.stay_awake);
            if let Some(quality) = device.quality {
                disk.set_device_quality(serial, quality);
            }
            disk.set_device_display_on(serial, device.display_on);
        }
        disk.save()
    }

    fn device_entry_mut(&mut self, serial: &str) -> &mut DevicePrefs {
        let stay_awake = self.stay_awake;
        self.devices
            .entry(serial.to_string())
            .or_insert_with(|| DevicePrefs::with_defaults(stay_awake))
    }

    fn migrate_stay_awake(&mut self) {
        if self.stay_awake_originals.is_empty()
            && self.stay_awake_dirty
            && let (Some(serial), Some(original)) =
                (self.last_serial.clone(), self.stay_awake_original.clone())
        {
            self.stay_awake_originals.insert(serial, original);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn old_prefs_json() -> &'static str {
        r#"{
          "quality": "Balanced",
          "last_serial": "SERIAL-A",
          "adb_path": null,
          "window": { "x": 1.0, "y": 2.0, "width": 3.0, "height": 4.0 },
          "layout_version": 2,
          "stay_awake": false,
          "stay_awake_dirty": false,
          "stay_awake_original": "0",
          "stay_awake_originals": {}
        }"#
    }

    #[test]
    fn old_prefs_without_devices_keep_global_stay_awake_default() {
        let prefs: Prefs = serde_json::from_str(old_prefs_json()).unwrap();
        assert!(prefs.devices.is_empty());
        assert!(!prefs.stay_awake_for("SERIAL-A"));
        assert!(!prefs.crosshair_for("SERIAL-A"));
        assert!(!prefs.stay_awake_for("SERIAL-B"));
        assert_eq!(prefs.quality_for("SERIAL-A"), QualityPreset::Balanced);
        assert!(prefs.display_on_for("SERIAL-A"));
        assert!(prefs.update.auto_check);
        assert_eq!(prefs.update.skipped_version, None);
        assert_eq!(prefs.update.last_check_ts, None);
        assert!(!prefs.always_on_top);
    }

    #[test]
    fn always_on_top_roundtrip_preserves_other_fields() {
        let mut disk = Prefs::default();
        disk.set_device_crosshair("SERIAL-A", true);
        disk.always_on_top = true;

        let serialized = serde_json::to_string(&disk).unwrap();
        let parsed: Prefs = serde_json::from_str(&serialized).unwrap();
        assert!(parsed.always_on_top);
        assert!(parsed.crosshair_for("SERIAL-A"));
    }

    #[test]
    fn update_prefs_roundtrip_preserves_other_fields() {
        let mut disk = Prefs::default();
        disk.set_device_crosshair("SERIAL-A", true);
        disk.update.auto_check = false;
        disk.update.skipped_version = Some("0.2.0".into());
        disk.update.last_check_ts = Some(1_767_000_000);

        let serialized = serde_json::to_string(&disk).unwrap();
        let parsed: Prefs = serde_json::from_str(&serialized).unwrap();
        assert!(parsed.crosshair_for("SERIAL-A"));
        assert!(!parsed.update.auto_check);
        assert_eq!(parsed.update.skipped_version.as_deref(), Some("0.2.0"));
        assert_eq!(parsed.update.last_check_ts, Some(1_767_000_000));
    }

    #[test]
    fn device_flags_are_independent_and_fallback_to_defaults() {
        let mut prefs: Prefs = serde_json::from_str(old_prefs_json()).unwrap();
        prefs.set_device_crosshair("SERIAL-A", true);
        prefs.set_device_stay_awake("SERIAL-A", true);
        prefs.set_device_stay_awake("SERIAL-B", false);
        prefs.set_device_quality("SERIAL-A", QualityPreset::Native);
        prefs.set_device_quality("SERIAL-B", QualityPreset::Smooth);
        prefs.set_device_display_on("SERIAL-A", false);

        assert!(prefs.crosshair_for("SERIAL-A"));
        assert!(prefs.stay_awake_for("SERIAL-A"));
        assert!(!prefs.crosshair_for("SERIAL-B"));
        assert!(!prefs.stay_awake_for("SERIAL-B"));
        assert!(!prefs.stay_awake_for("SERIAL-C"));
        assert_eq!(prefs.quality_for("SERIAL-A"), QualityPreset::Native);
        assert_eq!(prefs.quality_for("SERIAL-B"), QualityPreset::Smooth);
        assert_eq!(prefs.quality_for("SERIAL-C"), QualityPreset::Balanced);
        assert!(!prefs.display_on_for("SERIAL-A"));
        assert!(prefs.display_on_for("SERIAL-B"));
    }

    #[test]
    fn writing_crosshair_keeps_existing_stay_awake() {
        let mut prefs = Prefs::default();
        prefs.set_device_stay_awake("SERIAL-A", false);
        prefs.set_device_quality("SERIAL-A", QualityPreset::Native);
        prefs.set_device_display_on("SERIAL-A", false);
        prefs.set_device_crosshair("SERIAL-A", true);
        assert!(prefs.crosshair_for("SERIAL-A"));
        assert!(!prefs.stay_awake_for("SERIAL-A"));
        assert_eq!(prefs.quality_for("SERIAL-A"), QualityPreset::Native);
        assert!(!prefs.display_on_for("SERIAL-A"));
    }

    #[test]
    fn window_geom_merge_keeps_device_flags() {
        let mut disk = Prefs::default();
        disk.set_device_crosshair("SERIAL-A", true);
        disk.set_device_stay_awake("SERIAL-A", false);
        disk.set_device_quality("SERIAL-A", QualityPreset::Smooth);
        disk.set_device_display_on("SERIAL-A", false);
        let mut ui = disk.clone();
        ui.window = Some(WindowGeom {
            x: 10.0,
            y: 20.0,
            width: 30.0,
            height: 40.0,
            display_uuid: Some("11111111-2222-3333-4444-555555555555".into()),
        });
        ui.layout_version = CURRENT_LAYOUT_VERSION;

        let mut merged = disk.clone();
        merged.window = ui.window.clone();
        merged.layout_version = ui.layout_version;

        assert!(merged.crosshair_for("SERIAL-A"));
        assert!(!merged.stay_awake_for("SERIAL-A"));
        assert_eq!(merged.quality_for("SERIAL-A"), QualityPreset::Smooth);
        assert!(!merged.display_on_for("SERIAL-A"));
        assert_eq!(merged.window.as_ref().map(|w| w.x), Some(10.0));
        assert_eq!(
            merged
                .window
                .as_ref()
                .and_then(|w| w.display_uuid.as_deref()),
            Some("11111111-2222-3333-4444-555555555555")
        );
    }

    #[test]
    fn old_window_geom_without_display_uuid_deserializes_as_none() {
        let prefs: Prefs = serde_json::from_str(old_prefs_json()).unwrap();
        let geom = prefs.window.expect("expected saved window geom");
        assert_eq!(geom.x, 1.0);
        assert_eq!(geom.y, 2.0);
        assert_eq!(geom.width, 3.0);
        assert_eq!(geom.height, 4.0);
        assert_eq!(geom.display_uuid, None);
    }

    #[test]
    fn session_merge_keeps_crosshair_when_updating_stay_awake() {
        let mut disk = Prefs::default();
        disk.set_device_crosshair("SERIAL-A", true);
        disk.set_device_stay_awake("SERIAL-A", true);
        disk.set_device_quality("SERIAL-A", QualityPreset::Balanced);
        disk.set_device_display_on("SERIAL-A", true);

        let mut session = disk.clone();
        session.set_device_stay_awake("SERIAL-A", false);
        session.set_device_quality("SERIAL-A", QualityPreset::Native);
        session.set_device_display_on("SERIAL-A", false);

        let mut merged = disk.clone();
        merged.quality = session.quality;
        merged.last_serial = session.last_serial.clone();
        merged.stay_awake = session.stay_awake;
        merged.stay_awake_originals = session.stay_awake_originals.clone();
        for (serial, device) in &session.devices {
            merged.set_device_stay_awake(serial, device.stay_awake);
            if let Some(quality) = device.quality {
                merged.set_device_quality(serial, quality);
            }
            merged.set_device_display_on(serial, device.display_on);
        }

        assert!(merged.crosshair_for("SERIAL-A"));
        assert!(!merged.stay_awake_for("SERIAL-A"));
        assert_eq!(merged.quality_for("SERIAL-A"), QualityPreset::Native);
        assert!(!merged.display_on_for("SERIAL-A"));
    }

    #[test]
    fn harmony_network_defaults_to_smooth_unless_explicitly_set() {
        let mut prefs = Prefs::default();
        assert_eq!(
            prefs.quality_for_device("192.168.1.20:5555", Platform::Harmony, true),
            QualityPreset::Smooth
        );
        assert_eq!(
            prefs.quality_for_device("7GK0226804002234", Platform::Harmony, false),
            QualityPreset::Balanced
        );
        assert_eq!(
            prefs.quality_for_device("192.168.1.10:5555", Platform::Android, true),
            QualityPreset::Balanced
        );
        prefs.set_device_quality("192.168.1.20:5555", QualityPreset::Native);
        assert_eq!(
            prefs.quality_for_device("192.168.1.20:5555", Platform::Harmony, true),
            QualityPreset::Native
        );
    }

    #[test]
    fn network_history_dedups_preserves_label_and_caps_size() {
        let mut prefs: Prefs = serde_json::from_str(old_prefs_json()).unwrap();
        assert!(prefs.network_history.is_empty());

        prefs.upsert_network_history(NetworkEndpoint {
            platform: Platform::Android,
            address: "192.168.1.10:5555".into(),
            label: Some("Pixel 9".into()),
            last_connected_ts: Some(100),
        });
        prefs.upsert_network_history(NetworkEndpoint {
            platform: Platform::Android,
            address: "192.168.1.10:5555".into(),
            label: None,
            last_connected_ts: Some(200),
        });
        assert_eq!(prefs.network_history.len(), 1);
        assert_eq!(prefs.network_history[0].label.as_deref(), Some("Pixel 9"));
        assert_eq!(prefs.network_history[0].last_connected_ts, Some(200));

        for i in 0..20 {
            prefs.upsert_network_history(NetworkEndpoint {
                platform: Platform::Harmony,
                address: format!("192.168.1.{}:5555", 50 + i),
                label: None,
                last_connected_ts: Some(300 + i as i64),
            });
        }
        assert_eq!(prefs.network_history.len(), MAX_NETWORK_HISTORY);
        assert!(prefs.remove_network_history(Platform::Harmony, "192.168.1.69:5555"));
        assert_eq!(prefs.network_history.len(), MAX_NETWORK_HISTORY - 1);
    }
}
