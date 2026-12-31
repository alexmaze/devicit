use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::thread;
use std::time::{Duration, Instant};

use crate::adb;
use crate::device::{DeviceState, MirrorDevice, Platform};
use crate::harmony;
use crate::hdc;
use crate::ios;
use crate::prefs::Prefs;

use super::WorkerMsg;

const DISCOVERY_INTERVAL: Duration = Duration::from_millis(1200);
const MISSING_TOOL_BACKOFF: Duration = Duration::from_secs(10);

pub(super) enum DiscoveryCmd {
    SetAdb(PathBuf),
    SetHdc(PathBuf),
    RefreshNow,
    Stop,
}

pub(super) struct DiscoverySnapshot {
    pub devices: Vec<MirrorDevice>,
    pub adb: Option<PathBuf>,
    pub hdc: Option<PathBuf>,
    pub adb_error: Option<String>,
    pub hdc_error: Option<String>,
}

pub(super) fn deduplicate_devices(raw: Vec<MirrorDevice>) -> Vec<MirrorDevice> {
    let mut usb_devices = Vec::new();
    let mut network_devices = Vec::new();
    for dev in raw {
        if dev.is_usb() {
            usb_devices.push(dev);
        } else {
            network_devices.push(dev);
        }
    }

    let mut usb_index: HashMap<(Platform, String), usize> = HashMap::new();
    for (idx, dev) in usb_devices.iter().enumerate() {
        if let Some(hw) = dev.hardware_id.as_ref().filter(|s| !s.is_empty()) {
            usb_index.entry((dev.platform, hw.clone())).or_insert(idx);
        }
    }

    let mut out = usb_devices;
    for net in network_devices {
        if let Some(hw) = net.hardware_id.as_ref().filter(|s| !s.is_empty()) {
            if let Some(&idx) = usb_index.get(&(net.platform, hw.clone())) {
                if net.can_mirror() && out[idx].paired_network_serial.is_none() {
                    out[idx].paired_network_serial = Some(net.serial);
                }
                continue;
            }
        }
        out.push(net);
    }

    out.sort_by(|a, b| {
        device_sort_key(a).cmp(&device_sort_key(b))
    });
    out
}

fn device_sort_key(dev: &MirrorDevice) -> (u8, u8, String, String) {
    let bucket = match (&dev.state, dev.is_usb(), dev.can_mirror()) {
        (_, true, true) => 0,
        (_, false, true) => 1,
        (DeviceState::Unsupported, true, _) => 4,
        (DeviceState::Unsupported, false, _) => 5,
        (_, true, false) => 2,
        (_, false, false) => 3,
    };
    let platform_rank = match dev.platform {
        Platform::Android => 0,
        Platform::Ios => 1,
        Platform::Harmony => 2,
    };
    (
        bucket,
        platform_rank,
        dev.name.to_ascii_lowercase(),
        dev.serial.clone(),
    )
}

pub(super) fn spawn_discovery_thread(
    prefs: Prefs,
    worker_tx: Sender<WorkerMsg>,
) -> Sender<DiscoveryCmd> {
    let (tx, rx) = mpsc::channel();
    thread::Builder::new()
        .name("devicit-discovery".into())
        .spawn(move || {
            let mut prefs = prefs;
            let mut adb: Option<PathBuf> = None;
            let mut hdc: Option<PathBuf> = None;
            let mut last_adb_probe = Instant::now() - MISSING_TOOL_BACKOFF;
            let mut last_hdc_probe = Instant::now() - MISSING_TOOL_BACKOFF;
            let mut last_adb_error: Option<String> = None;
            let mut last_hdc_error: Option<String> = None;

            loop {
                let mut devices = Vec::new();

                if adb.is_none() && last_adb_probe.elapsed() >= MISSING_TOOL_BACKOFF {
                    last_adb_probe = Instant::now();
                    match adb::find_adb(&prefs) {
                        Ok(path) => {
                            adb = Some(path);
                            last_adb_error = None;
                        }
                        Err(err) => {
                            let message = err.to_string();
                            if last_adb_error.as_deref() != Some(message.as_str()) {
                                log::warn!("adb: {message}");
                            }
                            last_adb_error = Some(message);
                        }
                    }
                }
                if let Some(ref adb_path) = adb {
                    match adb::list_devices(adb_path) {
                        Ok(list) => {
                            last_adb_error = None;
                            devices.extend(list.iter().map(MirrorDevice::from_adb));
                        }
                        Err(err) => {
                            let message = err.to_string();
                            if last_adb_error.as_deref() != Some(message.as_str()) {
                                log::warn!("adb: {message}");
                            }
                            last_adb_error = Some(message);
                        }
                    }
                }

                match ios::list_devices() {
                    Ok(list) => devices.extend(list),
                    Err(err) => log::warn!("ios list: {err}"),
                }

                if hdc.is_none() && last_hdc_probe.elapsed() >= MISSING_TOOL_BACKOFF {
                    last_hdc_probe = Instant::now();
                    match hdc::find_hdc(&prefs) {
                        Ok(path) => {
                            hdc = Some(path);
                            last_hdc_error = None;
                        }
                        Err(err) => {
                            let message = err.to_string();
                            if last_hdc_error.as_deref() != Some(message.as_str()) {
                                log::warn!("hdc: {message}");
                            }
                            last_hdc_error = Some(message);
                        }
                    }
                }
                if let Some(ref hdc_path) = hdc {
                    match harmony::list_devices(hdc_path) {
                        Ok(list) => {
                            last_hdc_error = None;
                            devices.extend(list);
                        }
                        Err(err) => {
                            let message = err.to_string();
                            if last_hdc_error.as_deref() != Some(message.as_str()) {
                                log::warn!("hdc: {message}");
                            }
                            last_hdc_error = Some(message);
                        }
                    }
                }

                let devices = deduplicate_devices(devices);

                if worker_tx
                    .send(WorkerMsg::Discovery(DiscoverySnapshot {
                        devices,
                        adb: adb.clone(),
                        hdc: hdc.clone(),
                        adb_error: last_adb_error.clone(),
                        hdc_error: last_hdc_error.clone(),
                    }))
                    .is_err()
                {
                    break;
                }

                match rx.recv_timeout(DISCOVERY_INTERVAL) {
                    Ok(DiscoveryCmd::Stop) | Err(RecvTimeoutError::Disconnected) => break,
                    Ok(DiscoveryCmd::SetAdb(path)) => {
                        prefs.adb_path = Some(path);
                        adb = None;
                        last_adb_probe = Instant::now() - MISSING_TOOL_BACKOFF;
                    }
                    Ok(DiscoveryCmd::SetHdc(path)) => {
                        prefs.hdc_path = Some(path);
                        hdc = None;
                        last_hdc_probe = Instant::now() - MISSING_TOOL_BACKOFF;
                    }
                    Ok(DiscoveryCmd::RefreshNow) | Err(RecvTimeoutError::Timeout) => {}
                }
                while let Ok(cmd) = rx.try_recv() {
                    match cmd {
                        DiscoveryCmd::Stop => return,
                        DiscoveryCmd::SetAdb(path) => {
                            prefs.adb_path = Some(path);
                            adb = None;
                            last_adb_probe = Instant::now() - MISSING_TOOL_BACKOFF;
                        }
                        DiscoveryCmd::SetHdc(path) => {
                            prefs.hdc_path = Some(path);
                            hdc = None;
                            last_hdc_probe = Instant::now() - MISSING_TOOL_BACKOFF;
                        }
                        DiscoveryCmd::RefreshNow => {}
                    }
                }
            }
        })
        .expect("spawn devicit discovery thread");
    tx
}

#[cfg(test)]
mod tests {
    use super::deduplicate_devices;
    use crate::device::{DeviceState, MirrorDevice, Platform, Transport};

    fn make_device(
        platform: Platform,
        serial: &str,
        name: &str,
        usb: bool,
        hw: Option<&str>,
        state: DeviceState,
    ) -> MirrorDevice {
        MirrorDevice {
            platform,
            serial: serial.into(),
            name: name.into(),
            detail: serial.into(),
            state,
            transport: if usb {
                Transport::Usb
            } else {
                Transport::Network {
                    endpoint: Some(serial.into()),
                }
            },
            hardware_id: hw.map(str::to_string),
            paired_network_serial: None,
            reason: "可投屏".into(),
        }
    }

    #[test]
    fn deduplicates_same_hardware_id_preferring_usb_and_recording_network_serial() {
        let raw = vec![
            make_device(
                Platform::Android,
                "192.168.1.10:5555",
                "Xiaomi 14 Pro",
                false,
                Some("2da16aee"),
                DeviceState::Ready,
            ),
            make_device(
                Platform::Android,
                "2da16aee",
                "Xiaomi 14 Pro",
                true,
                Some("2da16aee"),
                DeviceState::Ready,
            ),
            make_device(
                Platform::Harmony,
                "192.168.1.20:5555",
                "HUAWEI Mate 60",
                false,
                Some("7GK0226804002234"),
                DeviceState::Ready,
            ),
        ];

        let out = deduplicate_devices(raw);
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].serial, "2da16aee");
        assert!(out[0].is_usb());
        assert_eq!(
            out[0].paired_network_serial.as_deref(),
            Some("192.168.1.10:5555")
        );
        assert_eq!(out[1].serial, "192.168.1.20:5555");
        assert!(out[1].is_network());
    }

    #[test]
    fn keeps_network_devices_without_matching_usb_or_without_hardware_id() {
        let raw = vec![
            make_device(
                Platform::Android,
                "192.168.1.11:5555",
                "Pixel A",
                false,
                None,
                DeviceState::Ready,
            ),
            make_device(
                Platform::Android,
                "192.168.1.12:5555",
                "Pixel B",
                false,
                None,
                DeviceState::Ready,
            ),
        ];
        let out = deduplicate_devices(raw);
        assert_eq!(out.len(), 2);
    }
}
