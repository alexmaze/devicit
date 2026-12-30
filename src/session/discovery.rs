use std::path::PathBuf;
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::thread;
use std::time::{Duration, Instant};

use crate::adb;
use crate::device::MirrorDevice;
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
    Stop,
}

pub(super) struct DiscoverySnapshot {
    pub devices: Vec<MirrorDevice>,
    pub adb: Option<PathBuf>,
    pub hdc: Option<PathBuf>,
    pub adb_error: Option<String>,
    pub hdc_error: Option<String>,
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
                    Err(RecvTimeoutError::Timeout) => {}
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
                    }
                }
            }
        })
        .expect("spawn devicit discovery thread");
    tx
}
