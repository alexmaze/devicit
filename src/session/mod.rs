mod android;
mod discovery;
mod record;
mod telemetry;

use std::collections::{HashMap, HashSet};
use std::fs;
use std::net::Shutdown;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, SyncSender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow, bail};
use parking_lot::Mutex;

use crate::adb;
use crate::decoder::{DecodedFrame, Decoder};
use crate::device::{MirrorDevice, Platform};
use crate::harmony;
use crate::harmony_stream::{HarmonyEvent, HarmonySession};
use crate::hdc;
use crate::input::{InputEvent, InputSender};
use crate::ios;
use crate::ios_stream::{IosEvent, IosSession};
use crate::overlay::SharedPointerState;
use crate::paths::{ensure_dir, server_bytes, server_cache_path, support_dir};
use crate::prefs::{NetworkEndpoint, Prefs, QualityPreset};

use self::android::{AndroidSession, connect_android_once, remove_tunnel};
use self::discovery::{DiscoveryCmd, DiscoverySnapshot, deduplicate_devices, spawn_discovery_thread};
use self::record::{
    PassthroughSeed, RecordHandle, RecordTap, spawn_composited_recorder,
    spawn_passthrough_recorder,
};
use self::telemetry::FrameTelemetry;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NetworkActionKind {
    Connect,
    Pair,
    Disconnect,
    SwitchToWireless,
}

#[derive(Clone)]
pub enum UiEvent {
    Devices(Vec<MirrorDevice>),
    NetworkHistory(Vec<NetworkEndpoint>),
    NetworkActionResult {
        action: NetworkActionKind,
        platform: Platform,
        address: Option<String>,
        ok: bool,
        message: String,
    },
    Connecting {
        serial: String,
        name: String,
        platform: Platform,
        is_network: bool,
        stage: String,
    },
    Status {
        serial: Option<String>,
        message: String,
    },
    Error {
        #[allow(dead_code)]
        serial: Option<String>,
        message: String,
    },
    Connected {
        name: String,
        serial: String,
        platform: Platform,
        is_network: bool,
    },
    Disconnected {
        serial: String,
        reason: String,
    },
    Fps {
        serial: String,
        fps: f32,
    },
    Quality {
        serial: String,
        selected: QualityPreset,
        actual: QualityPreset,
    },
    Recording {
        serial: String,
        on: bool,
        elapsed: Duration,
        path: Option<PathBuf>,
    },
    StayAwake {
        serial: String,
        enabled: bool,
    },
    DisplayPower {
        serial: String,
        on: bool,
    },
}

pub enum CommandMsg {
    Start(String),
    Stop(String),
    SetQuality { serial: String, preset: QualityPreset },
    StartRecord(String),
    StopRecord(String),
    PickAdb(PathBuf),
    PickHdc(PathBuf),
    SetStayAwake { serial: String, enabled: bool },
    SetDisplayPower { serial: String, on: bool },
    ConnectNetwork { platform: Platform, address: String },
    DisconnectNetwork { platform: Platform, address: String },
    PairAndroid { address: String, code: String },
    SwitchToWireless { platform: Platform, usb_serial: String },
    RemoveNetworkHistory { platform: Platform, address: String },
    Shutdown,
}

enum WorkerMsg {
    Command(CommandMsg),
    Discovery(DiscoverySnapshot),
    SessionStatus { serial: String, message: String },
    SessionError { serial: String, message: String },
    SessionEnded { serial: String, reason: String },
    RecordFailed { serial: String, message: String },
    ConnectFinished {
        serial: String,
        generation: u64,
        quality_switch: bool,
        result: Result<ConnectedSession, String>,
    },
    NetworkActionFinished {
        action: NetworkActionKind,
        platform: Platform,
        address: Option<String>,
        label: Option<String>,
        adb: Option<PathBuf>,
        hdc: Option<PathBuf>,
        result: Result<String, String>,
    },
}

struct ConnectingTask {
    generation: u64,
    cancel: Arc<AtomicBool>,
    quality_switch: bool,
}

struct ConnectedSession {
    session: LiveSession,
    input: Option<InputSender>,
    selected_quality: QualityPreset,
    actual_quality: QualityPreset,
    stay_awake: Option<bool>,
    stay_awake_original: Option<String>,
    display_on: bool,
    adb: Option<PathBuf>,
    hdc: Option<PathBuf>,
}

struct MailboxInner {
    frame: Option<DecodedFrame>,
    seq: u64,
    consumed_seq: u64,
}

#[derive(Clone)]
pub struct FrameMailbox {
    inner: Arc<Mutex<MailboxInner>>,
    wake_tx: SyncSender<()>,
}

impl FrameMailbox {
    fn new(wake_tx: SyncSender<()>) -> Self {
        Self {
            inner: Arc::new(Mutex::new(MailboxInner {
                frame: None,
                seq: 0,
                consumed_seq: 0,
            })),
            wake_tx,
        }
    }

    /// Publishes a newly decoded frame. Returns `true` if a previously unconsumed frame was overwritten.
    pub fn publish(&self, frame: DecodedFrame) -> bool {
        let overwritten = {
            let mut inner = self.inner.lock();
            let was_unconsumed = inner.seq != inner.consumed_seq && inner.frame.is_some();
            inner.frame = Some(frame);
            inner.seq = inner.seq.wrapping_add(1);
            was_unconsumed
        };
        let _ = self.wake_tx.try_send(());
        overwritten
    }

    pub fn take_if_newer(&self, seen_seq: &mut u64) -> Option<DecodedFrame> {
        let mut inner = self.inner.lock();
        if inner.seq != *seen_seq {
            *seen_seq = inner.seq;
            inner.consumed_seq = inner.seq;
            inner.frame.clone()
        } else {
            None
        }
    }

    pub fn latest(&self) -> Option<DecodedFrame> {
        self.inner.lock().frame.clone()
    }

    pub fn clear(&self) {
        let mut inner = self.inner.lock();
        inner.frame = None;
        inner.consumed_seq = inner.seq;
    }
}

#[derive(Clone)]
pub struct SessionHandle {
    worker_tx: Sender<WorkerMsg>,
    pub events: Arc<Mutex<Vec<UiEvent>>>,
    pub wake_rx: Arc<Mutex<Receiver<()>>>,
    wake_tx: SyncSender<()>,
    inputs: Arc<Mutex<HashMap<String, InputSender>>>,
    pointers: Arc<Mutex<HashMap<String, SharedPointerState>>>,
    mailboxes: Arc<Mutex<HashMap<String, FrameMailbox>>>,
}

impl SessionHandle {
    pub fn send_cmd(&self, cmd: CommandMsg) {
        let _ = self.worker_tx.send(WorkerMsg::Command(cmd));
    }

    pub fn send_input(&self, serial: &str, event: InputEvent) {
        if let Some(tx) = self.inputs.lock().get(serial) {
            tx.send(event);
        }
    }

    pub fn send_key_click(&self, serial: &str, code: i32) {
        self.send_input(serial, InputEvent::KeyClick(code));
    }

    pub fn pointer(&self, serial: &str) -> SharedPointerState {
        let mut pointers = self.pointers.lock();
        pointers
            .entry(serial.to_string())
            .or_insert_with(SharedPointerState::new)
            .clone()
    }

    pub fn mailbox(&self, serial: &str) -> FrameMailbox {
        let mut mailboxes = self.mailboxes.lock();
        mailboxes
            .entry(serial.to_string())
            .or_insert_with(|| FrameMailbox::new(self.wake_tx.clone()))
            .clone()
    }

    pub fn wake_sender(&self) -> SyncSender<()> {
        self.wake_tx.clone()
    }
}

pub fn spawn(prefs: Prefs) -> SessionHandle {
    let (worker_tx, worker_rx) = mpsc::channel();
    let events = Arc::new(Mutex::new(Vec::new()));
    let (wake_tx, wake_rx) = mpsc::sync_channel(1);
    let inputs = Arc::new(Mutex::new(HashMap::new()));
    let pointers = Arc::new(Mutex::new(HashMap::new()));
    let mailboxes = Arc::new(Mutex::new(HashMap::new()));

    let worker_tx_thread = worker_tx.clone();
    let events_thread = events.clone();
    let wake_tx_thread = wake_tx.clone();
    let inputs_thread = inputs.clone();
    let pointers_thread = pointers.clone();
    let mailboxes_thread = mailboxes.clone();

    thread::Builder::new()
        .name("devicit-worker".into())
        .spawn(move || {
            let mut worker = Worker::new(
                prefs,
                worker_tx_thread,
                worker_rx,
                events_thread,
                wake_tx_thread,
                inputs_thread,
                pointers_thread,
                mailboxes_thread,
            );
            worker.run();
        })
        .expect("spawn devicit worker");

    SessionHandle {
        worker_tx,
        events,
        wake_rx: Arc::new(Mutex::new(wake_rx)),
        wake_tx,
        inputs,
        pointers,
        mailboxes,
    }
}

struct Worker {
    prefs: Prefs,
    worker_tx: Sender<WorkerMsg>,
    worker_rx: Receiver<WorkerMsg>,
    discovery_tx: Sender<DiscoveryCmd>,
    events: Arc<Mutex<Vec<UiEvent>>>,
    wake_tx: SyncSender<()>,
    inputs: Arc<Mutex<HashMap<String, InputSender>>>,
    pointers: Arc<Mutex<HashMap<String, SharedPointerState>>>,
    mailboxes: Arc<Mutex<HashMap<String, FrameMailbox>>>,
    adb: Option<PathBuf>,
    hdc: Option<PathBuf>,
    latest_devices: Vec<MirrorDevice>,
    sessions: HashMap<String, LiveSession>,
    connecting: HashMap<String, ConnectingTask>,
    next_connect_gen: u64,
    want_serials: HashSet<String>,
    auto_attempted: HashSet<String>,
    last_record_tick: Instant,
    last_adb_error: Option<String>,
    last_hdc_error: Option<String>,
    replay_display_off: HashSet<String>,
    missing_poll_counts: HashMap<String, u8>,
}

enum LiveSession {
    Android(AndroidSession),
    Ios(IosLiveSession),
    Harmony(HarmonyLiveSession),
}

struct IosLiveSession {
    serial: String,
    name: String,
    is_network: bool,
    quality: QualityPreset,
    inner: IosSession,
    record_tap: Arc<Mutex<Option<RecordTap>>>,
    record_handle: Option<RecordHandle>,
}

struct HarmonyLiveSession {
    serial: String,
    name: String,
    is_network: bool,
    quality: QualityPreset,
    inner: HarmonySession,
    video_thread: Option<JoinHandle<()>>,
    record_tap: Arc<Mutex<Option<RecordTap>>>,
    record_handle: Option<RecordHandle>,
    seed: Arc<Mutex<PassthroughSeed>>,
}

impl LiveSession {
    fn serial(&self) -> &str {
        match self {
            Self::Android(s) => &s.serial,
            Self::Ios(s) => &s.serial,
            Self::Harmony(s) => &s.serial,
        }
    }

    fn name(&self) -> &str {
        match self {
            Self::Android(s) => &s.name,
            Self::Ios(s) => &s.name,
            Self::Harmony(s) => &s.name,
        }
    }

    fn is_network(&self) -> bool {
        match self {
            Self::Android(s) => s.is_network,
            Self::Ios(s) => s.is_network,
            Self::Harmony(s) => s.is_network,
        }
    }

    fn platform(&self) -> Platform {
        match self {
            Self::Android(_) => Platform::Android,
            Self::Ios(_) => Platform::Ios,
            Self::Harmony(_) => Platform::Harmony,
        }
    }

    fn quality(&self) -> QualityPreset {
        match self {
            Self::Android(s) => s.quality,
            Self::Ios(s) => s.quality,
            Self::Harmony(s) => s.quality,
        }
    }

    fn recording(&self) -> bool {
        self.record_handle().is_some()
    }

    fn record_handle(&self) -> Option<&RecordHandle> {
        match self {
            Self::Android(s) => s.record_handle.as_ref(),
            Self::Ios(s) => s.record_handle.as_ref(),
            Self::Harmony(s) => s.record_handle.as_ref(),
        }
    }

    fn take_record_handle(&mut self) -> Option<RecordHandle> {
        match self {
            Self::Android(s) => {
                *s.record_tap.lock() = None;
                s.record_handle.take()
            }
            Self::Ios(s) => {
                *s.record_tap.lock() = None;
                s.record_handle.take()
            }
            Self::Harmony(s) => {
                *s.record_tap.lock() = None;
                s.record_handle.take()
            }
        }
    }

    fn set_record(&mut self, tap: RecordTap, handle: RecordHandle) {
        match self {
            Self::Android(s) => {
                *s.record_tap.lock() = Some(tap);
                s.record_handle = Some(handle);
            }
            Self::Ios(s) => {
                *s.record_tap.lock() = Some(tap);
                s.record_handle = Some(handle);
            }
            Self::Harmony(s) => {
                *s.record_tap.lock() = Some(tap);
                s.record_handle = Some(handle);
            }
        }
    }

    fn seed(&self) -> Option<Arc<Mutex<PassthroughSeed>>> {
        match self {
            Self::Android(s) => Some(s.seed.clone()),
            Self::Harmony(s) => Some(s.seed.clone()),
            Self::Ios(_) => None,
        }
    }

    fn send_input(&self, event: InputEvent) {
        match self {
            Self::Android(s) => {
                let _ = s.input_tx.send(event);
            }
            Self::Ios(s) => s.inner.send(event),
            Self::Harmony(s) => s.inner.send(event),
        }
    }
}

impl Worker {
    #[allow(clippy::too_many_arguments)]
    fn new(
        prefs: Prefs,
        worker_tx: Sender<WorkerMsg>,
        worker_rx: Receiver<WorkerMsg>,
        events: Arc<Mutex<Vec<UiEvent>>>,
        wake_tx: SyncSender<()>,
        inputs: Arc<Mutex<HashMap<String, InputSender>>>,
        pointers: Arc<Mutex<HashMap<String, SharedPointerState>>>,
        mailboxes: Arc<Mutex<HashMap<String, FrameMailbox>>>,
    ) -> Self {
        let discovery_tx = spawn_discovery_thread(prefs.clone(), worker_tx.clone());
        Self {
            prefs,
            worker_tx,
            worker_rx,
            discovery_tx,
            events,
            wake_tx,
            inputs,
            pointers,
            mailboxes,
            adb: None,
            hdc: None,
            latest_devices: Vec::new(),
            sessions: HashMap::new(),
            connecting: HashMap::new(),
            next_connect_gen: 1,
            want_serials: HashSet::new(),
            auto_attempted: HashSet::new(),
            last_record_tick: Instant::now() - Duration::from_secs(1),
            last_adb_error: None,
            last_hdc_error: None,
            replay_display_off: HashSet::new(),
            missing_poll_counts: HashMap::new(),
        }
    }

    fn emit(&self, event: UiEvent) {
        self.events.lock().push(event);
        let _ = self.wake_tx.try_send(());
    }

    fn emit_status(&self, serial: Option<String>, message: impl Into<String>) {
        self.emit(UiEvent::Status {
            serial,
            message: message.into(),
        });
    }

    fn emit_error(&self, serial: Option<String>, message: impl Into<String>) {
        self.emit(UiEvent::Error {
            serial,
            message: message.into(),
        });
    }

    fn pointer_for(&self, serial: &str) -> SharedPointerState {
        let mut pointers = self.pointers.lock();
        pointers
            .entry(serial.to_string())
            .or_insert_with(SharedPointerState::new)
            .clone()
    }

    fn mailbox_for(&self, serial: &str) -> FrameMailbox {
        let mut mailboxes = self.mailboxes.lock();
        mailboxes
            .entry(serial.to_string())
            .or_insert_with(|| FrameMailbox::new(self.wake_tx.clone()))
            .clone()
    }

    fn send_input(&self, serial: &str, event: InputEvent) {
        if let Some(session) = self.sessions.get(serial) {
            session.send_input(event);
        }
    }

    fn any_recording(&self) -> bool {
        self.sessions.values().any(|s| s.recording())
    }

    fn run(&mut self) {
        self.restore_stay_awake_if_needed();
        self.emit(UiEvent::NetworkHistory(self.prefs.network_history.clone()));
        loop {
            let msg = if self.any_recording() {
                match self.worker_rx.recv_timeout(Duration::from_millis(200)) {
                    Ok(msg) => Some(msg),
                    Err(RecvTimeoutError::Timeout) => None,
                    Err(RecvTimeoutError::Disconnected) => break,
                }
            } else {
                match self.worker_rx.recv() {
                    Ok(msg) => Some(msg),
                    Err(_) => break,
                }
            };

            if let Some(msg) = msg {
                if !self.handle_msg(msg) {
                    break;
                }
                while let Ok(next) = self.worker_rx.try_recv() {
                    if !self.handle_msg(next) {
                        return;
                    }
                }
            }

            self.emit_record_tick();
        }
        let _ = self.discovery_tx.send(DiscoveryCmd::Stop);
    }

    fn handle_msg(&mut self, msg: WorkerMsg) -> bool {
        match msg {
            WorkerMsg::Command(CommandMsg::Shutdown) => {
                self.stop_all("已退出");
                let _ = self.discovery_tx.send(DiscoveryCmd::Stop);
                return false;
            }
            WorkerMsg::Command(cmd) => self.handle_command(cmd),
            WorkerMsg::Discovery(snapshot) => self.handle_discovery(snapshot),
            WorkerMsg::SessionStatus { serial, message } => {
                self.emit_status(Some(serial), message);
            }
            WorkerMsg::SessionError { serial, message } => {
                self.emit_error(Some(serial), message);
            }
            WorkerMsg::SessionEnded { serial, reason } => {
                if self.sessions.contains_key(&serial) {
                    log::warn!("video stream ended ({serial}): {reason}");
                    self.stop_session(&serial, "连接已断开");
                }
            }
            WorkerMsg::RecordFailed { serial, message } => {
                self.finish_record(&serial, false);
                self.emit_error(Some(serial), format!("录屏写入失败: {message}"));
            }
            WorkerMsg::ConnectFinished {
                serial,
                generation,
                quality_switch,
                result,
            } => {
                self.handle_connect_finished(serial, generation, quality_switch, result);
            }
            WorkerMsg::NetworkActionFinished {
                action,
                platform,
                address,
                label,
                adb,
                hdc,
                result,
            } => {
                self.handle_network_action_finished(action, platform, address, label, adb, hdc, result);
            }
        }
        true
    }

    fn handle_command(&mut self, cmd: CommandMsg) {
        match cmd {
            CommandMsg::Start(serial) => {
                self.want_serials.insert(serial.clone());
                if self.sessions.contains_key(&serial) || self.connecting.contains_key(&serial) {
                    return;
                }
                if let Err(err) = self.begin_connect(&serial, false) {
                    self.want_serials.remove(&serial);
                    self.emit_error(Some(serial), err.to_string());
                }
            }
            CommandMsg::Stop(serial) => {
                self.want_serials.remove(&serial);
                if self.cancel_connecting(&serial, "已取消连接") {
                    return;
                }
                self.stop_session(&serial, "已断开");
            }
            CommandMsg::SetQuality { serial, preset } => {
                if self
                    .sessions
                    .get(&serial)
                    .map(|s| s.recording())
                    .unwrap_or(false)
                {
                    self.emit_error(Some(serial), "录制中不能改清晰度，请先停止录屏");
                    return;
                }
                self.prefs = Prefs::load();
                self.prefs.set_device_quality(&serial, preset);
                let _ = self.prefs.save_session_state();
                if matches!(
                    self.sessions.get(&serial).map(|s| s.platform()),
                    Some(Platform::Ios)
                ) {
                    if let Some(LiveSession::Ios(ios)) = self.sessions.get_mut(&serial) {
                        ios.quality = preset;
                    }
                    self.emit(UiEvent::Quality {
                        serial: serial.clone(),
                        selected: preset,
                        actual: preset,
                    });
                    self.emit_status(Some(serial), "iOS 画面清晰度由系统流决定");
                    return;
                }
                if self.sessions.contains_key(&serial) {
                    self.emit_status(Some(serial.clone()), "正在切换清晰度");
                    if matches!(
                        self.sessions.get(&serial),
                        Some(LiveSession::Android(android)) if !android.display_on
                    ) {
                        self.replay_display_off.insert(serial.clone());
                    }
                    self.stop_session(&serial, "正在切换清晰度");
                    self.want_serials.insert(serial.clone());
                    if let Err(err) = self.begin_connect(&serial, true) {
                        self.replay_display_off.remove(&serial);
                        self.want_serials.remove(&serial);
                        self.emit_error(Some(serial), err.to_string());
                    }
                }
            }
            CommandMsg::StartRecord(serial) => self.start_record(&serial),
            CommandMsg::StopRecord(serial) => self.finish_record(&serial, false),
            CommandMsg::PickAdb(path) => {
                self.prefs.adb_path = Some(path.clone());
                let _ = self.prefs.save_session_state();
                self.adb = None;
                let _ = self.discovery_tx.send(DiscoveryCmd::SetAdb(path));
            }
            CommandMsg::PickHdc(path) => {
                self.prefs.hdc_path = Some(path.clone());
                let _ = self.prefs.save_session_state();
                self.hdc = None;
                let _ = self.discovery_tx.send(DiscoveryCmd::SetHdc(path));
            }
            CommandMsg::SetStayAwake { serial, enabled } => self.set_stay_awake(&serial, enabled),
            CommandMsg::SetDisplayPower { serial, on } => self.set_display_power(&serial, on),
            CommandMsg::ConnectNetwork { platform, address } => {
                self.spawn_connect_network(platform, address);
            }
            CommandMsg::DisconnectNetwork { platform, address } => {
                self.spawn_disconnect_network(platform, address);
            }
            CommandMsg::PairAndroid { address, code } => {
                self.spawn_pair_android(address, code);
            }
            CommandMsg::SwitchToWireless {
                platform,
                usb_serial,
            } => {
                self.spawn_switch_to_wireless(platform, usb_serial);
            }
            CommandMsg::RemoveNetworkHistory { platform, address } => {
                self.prefs = Prefs::load();
                if self.prefs.remove_network_history(platform, &address) {
                    let _ = self.prefs.save_network_history();
                    self.emit(UiEvent::NetworkHistory(self.prefs.network_history.clone()));
                }
            }
            CommandMsg::Shutdown => {}
        }
    }

    fn spawn_connect_network(&mut self, platform: Platform, address: String) {
        let adb = self.adb.clone();
        let hdc = self.hdc.clone();
        let prefs = Prefs::load();
        let worker_tx = self.worker_tx.clone();
        thread::Builder::new()
            .name("devicit-net-connect".into())
            .spawn(move || {
                let (used_adb, used_hdc, resolved_addr, result) = match platform {
                    Platform::Android => match adb.or_else(|| adb::find_adb(&prefs).ok()) {
                        Some(path) => match adb::connect(&path, &address) {
                            Ok(endpoint) => (
                                Some(path),
                                None,
                                Some(endpoint.clone()),
                                Ok(format!("已连接 Android 网络设备 {endpoint}")),
                            ),
                            Err(err) => (Some(path), None, None, Err(err.to_string())),
                        },
                        None => (
                            None,
                            None,
                            None,
                            Err("找不到 adb，请先安装或手动选择 adb 路径".into()),
                        ),
                    },
                    Platform::Harmony => match hdc.or_else(|| hdc::find_hdc(&prefs).ok()) {
                        Some(path) => match hdc::tconn(&path, &address) {
                            Ok(endpoint) => (
                                None,
                                Some(path),
                                Some(endpoint.clone()),
                                Ok(format!("已连接 HarmonyOS 网络设备 {endpoint}")),
                            ),
                            Err(err) => (None, Some(path), None, Err(err.to_string())),
                        },
                        None => (
                            None,
                            None,
                            None,
                            Err("找不到 hdc，请先安装或手动选择 hdc 路径".into()),
                        ),
                    },
                    Platform::Ios => (None, None, None, Err("iOS 无线投屏将在下期支持".into())),
                };
                let _ = worker_tx.send(WorkerMsg::NetworkActionFinished {
                    action: NetworkActionKind::Connect,
                    platform,
                    address: resolved_addr,
                    label: None,
                    adb: used_adb,
                    hdc: used_hdc,
                    result,
                });
            })
            .ok();
    }

    fn spawn_pair_android(&mut self, address: String, code: String) {
        let adb = self.adb.clone();
        let prefs = Prefs::load();
        let worker_tx = self.worker_tx.clone();
        thread::Builder::new()
            .name("devicit-net-pair".into())
            .spawn(move || {
                let (used_adb, result) = match adb.or_else(|| adb::find_adb(&prefs).ok()) {
                    Some(path) => match adb::pair(&path, &address, &code) {
                        Ok(_) => (
                            Some(path),
                            Ok("无线配对成功，可在下方列表点击设备或输入调试端口连接".into()),
                        ),
                        Err(err) => (Some(path), Err(err.to_string())),
                    },
                    None => (
                        None,
                        Err("找不到 adb，请先安装或手动选择 adb 路径".into()),
                    ),
                };
                let _ = worker_tx.send(WorkerMsg::NetworkActionFinished {
                    action: NetworkActionKind::Pair,
                    platform: Platform::Android,
                    address: Some(address),
                    label: None,
                    adb: used_adb,
                    hdc: None,
                    result,
                });
            })
            .ok();
    }

    fn spawn_disconnect_network(&mut self, platform: Platform, address: String) {
        self.want_serials.remove(&address);
        if self.connecting.contains_key(&address) {
            self.cancel_connecting(&address, "已断开网络设备");
        }
        if self.sessions.contains_key(&address) {
            self.stop_session(&address, "已断开网络设备");
        }
        let adb = self.adb.clone();
        let hdc = self.hdc.clone();
        let prefs = Prefs::load();
        let worker_tx = self.worker_tx.clone();
        let addr_owned = address.clone();
        thread::Builder::new()
            .name("devicit-net-disconnect".into())
            .spawn(move || {
                let (used_adb, used_hdc, result) = match platform {
                    Platform::Android => match adb.or_else(|| adb::find_adb(&prefs).ok()) {
                        Some(path) => match adb::disconnect(&path, &addr_owned) {
                            Ok(()) => (Some(path), None, Ok(format!("已断开 {addr_owned}"))),
                            Err(err) => (Some(path), None, Err(err.to_string())),
                        },
                        None => (None, None, Err("找不到 adb".into())),
                    },
                    Platform::Harmony => match hdc.or_else(|| hdc::find_hdc(&prefs).ok()) {
                        Some(path) => match hdc::tconn_remove(&path, &addr_owned) {
                            Ok(()) => (None, Some(path), Ok(format!("已断开 {addr_owned}"))),
                            Err(err) => (None, Some(path), Err(err.to_string())),
                        },
                        None => (None, None, Err("找不到 hdc".into())),
                    },
                    Platform::Ios => (None, None, Err("iOS 无线投屏将在下期支持".into())),
                };
                let _ = worker_tx.send(WorkerMsg::NetworkActionFinished {
                    action: NetworkActionKind::Disconnect,
                    platform,
                    address: Some(addr_owned),
                    label: None,
                    adb: used_adb,
                    hdc: used_hdc,
                    result,
                });
            })
            .ok();
    }

    fn spawn_switch_to_wireless(&mut self, platform: Platform, usb_serial: String) {
        let label = self
            .latest_devices
            .iter()
            .find(|d| d.serial == usb_serial)
            .map(|d| d.name.clone());
        let adb = self.adb.clone();
        let hdc = self.hdc.clone();
        let prefs = Prefs::load();
        let worker_tx = self.worker_tx.clone();
        thread::Builder::new()
            .name("devicit-net-switch".into())
            .spawn(move || {
                let (used_adb, used_hdc, resolved_addr, result) = match platform {
                    Platform::Android => match adb.or_else(|| adb::find_adb(&prefs).ok()) {
                        Some(path) => {
                            match adb::switch_to_tcpip(&path, &usb_serial, adb::DEFAULT_ADB_PORT) {
                                Ok(endpoint) => (
                                    Some(path),
                                    None,
                                    Some(endpoint.clone()),
                                    Ok(format!("无线通道 {endpoint} 已就绪，拔掉 USB 后即可无线投屏")),
                                ),
                                Err(err) => (Some(path), None, None, Err(err.to_string())),
                            }
                        }
                        None => (None, None, None, Err("找不到 adb".into())),
                    },
                    Platform::Harmony => match hdc.or_else(|| hdc::find_hdc(&prefs).ok()) {
                        Some(path) => {
                            match harmony::switch_to_tcp(&path, &usb_serial, hdc::DEFAULT_HDC_PORT) {
                                Ok(endpoint) => (
                                    None,
                                    Some(path),
                                    Some(endpoint.clone()),
                                    Ok(format!("无线通道 {endpoint} 已就绪，拔掉 USB 后即可无线投屏")),
                                ),
                                Err(err) => (None, Some(path), None, Err(err.to_string())),
                            }
                        }
                        None => (None, None, None, Err("找不到 hdc".into())),
                    },
                    Platform::Ios => (None, None, None, Err("iOS 无线投屏将在下期支持".into())),
                };
                let _ = worker_tx.send(WorkerMsg::NetworkActionFinished {
                    action: NetworkActionKind::SwitchToWireless,
                    platform,
                    address: resolved_addr,
                    label,
                    adb: used_adb,
                    hdc: used_hdc,
                    result,
                });
            })
            .ok();
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_network_action_finished(
        &mut self,
        action: NetworkActionKind,
        platform: Platform,
        address: Option<String>,
        label: Option<String>,
        adb: Option<PathBuf>,
        hdc: Option<PathBuf>,
        result: Result<String, String>,
    ) {
        if let Some(path) = adb {
            self.adb = Some(path);
        }
        if let Some(path) = hdc {
            self.hdc = Some(path);
        }
        let _ = self.discovery_tx.send(DiscoveryCmd::RefreshNow);

        match result {
            Ok(message) => {
                if matches!(
                    action,
                    NetworkActionKind::Connect | NetworkActionKind::SwitchToWireless
                ) {
                    if let Some(ref endpoint) = address {
                        self.record_network_history(platform, endpoint, label);
                    }
                }
                self.emit(UiEvent::NetworkActionResult {
                    action,
                    platform,
                    address,
                    ok: true,
                    message,
                });
            }
            Err(message) => {
                self.emit(UiEvent::NetworkActionResult {
                    action,
                    platform,
                    address,
                    ok: false,
                    message,
                });
            }
        }
    }

    fn record_network_history(
        &mut self,
        platform: Platform,
        address: &str,
        label: Option<String>,
    ) {
        if address.is_empty() || address.contains("._adb") {
            return;
        }
        let now_ts = chrono::Utc::now().timestamp();
        self.prefs = Prefs::load();
        self.prefs.upsert_network_history(NetworkEndpoint {
            platform,
            address: address.to_string(),
            label,
            last_connected_ts: Some(now_ts),
        });
        let _ = self.prefs.save_network_history();
        self.emit(UiEvent::NetworkHistory(self.prefs.network_history.clone()));
    }

    fn handle_discovery(&mut self, snapshot: DiscoverySnapshot) {
        if snapshot.adb.is_some() {
            self.adb = snapshot.adb;
        }
        if snapshot.hdc.is_some() {
            self.hdc = snapshot.hdc;
        }
        self.last_adb_error = snapshot.adb_error;
        self.last_hdc_error = snapshot.hdc_error;
        let devices = snapshot.devices;
        self.latest_devices = devices.clone();

        if devices.is_empty() {
            if let Some(err) = &self.last_adb_error {
                if err.contains("adb") {
                    self.emit_error(None, err.clone());
                }
            } else if let Some(err) = &self.last_hdc_error {
                if err.contains("hdc") {
                    self.emit_error(None, err.clone());
                }
            }
        }

        let mut ready_serials: HashSet<&str> = HashSet::new();
        for d in &devices {
            if d.can_mirror() {
                ready_serials.insert(d.serial.as_str());
            }
            if let Some(net_serial) = d.paired_network_serial.as_deref() {
                ready_serials.insert(net_serial);
            }
        }
        self.auto_attempted
            .retain(|serial| ready_serials.contains(serial.as_str()));

        let live: Vec<(String, bool)> = self
            .sessions
            .iter()
            .map(|(serial, session)| (serial.clone(), session.is_network()))
            .collect();
        for (serial, is_network) in live {
            if ready_serials.contains(serial.as_str()) {
                self.missing_poll_counts.remove(&serial);
                continue;
            }
            if is_network {
                let misses = self.missing_poll_counts.entry(serial.clone()).or_insert(0);
                *misses = misses.saturating_add(1);
                if *misses < 3 {
                    continue;
                }
            }
            self.missing_poll_counts.remove(&serial);
            self.want_serials.remove(&serial);
            self.stop_session(&serial, "设备已断开");
        }

        let in_flight: Vec<String> = self.connecting.keys().cloned().collect();
        for serial in in_flight {
            if !ready_serials.contains(serial.as_str()) {
                self.want_serials.remove(&serial);
                self.cancel_connecting(&serial, "设备已断开");
            }
        }

        let pending: Vec<String> = self
            .want_serials
            .iter()
            .filter(|serial| {
                !self.sessions.contains_key(*serial) && !self.connecting.contains_key(*serial)
            })
            .cloned()
            .collect();
        for serial in pending {
            if ready_serials.contains(serial.as_str()) {
                if let Err(err) = self.begin_connect(&serial, false) {
                    log::info!("reconnect pending: {err}");
                }
            }
        }

        if self.sessions.is_empty() && self.connecting.is_empty() && self.want_serials.is_empty() {
            let ready_usb: Vec<_> = devices
                .iter()
                .filter(|d| d.can_auto_mirror())
                .cloned()
                .collect();
            if ready_usb.len() == 1 {
                let serial = ready_usb[0].serial.clone();
                if self.auto_attempted.insert(serial.clone()) {
                    self.want_serials.insert(serial.clone());
                    if let Err(err) = self.begin_connect(&serial, false) {
                        self.want_serials.remove(&serial);
                        self.emit_error(Some(serial), err.to_string());
                    }
                }
            }
        }

        self.emit(UiEvent::Devices(devices));
    }

    fn start_record(&mut self, serial: &str) {
        let mut started = false;
        let mut start_err = None;
        let pointer = self.pointer_for(serial);
        let mailbox = self.mailbox_for(serial);
        let composited = pointer.enabled();
        let worker_tx = self.worker_tx.clone();

        if let Some(session) = self.sessions.get_mut(serial) {
            if session.recording() {
                return;
            }
            let bit_rate = session.quality().bit_rate();
            let device_name = session.name().to_string();
            let force_reencode = composited || matches!(session.platform(), Platform::Ios);

            if force_reencode {
                let initial_frame = mailbox.latest();
                let fallback_size = session
                    .seed()
                    .map(|s| {
                        let g = s.lock();
                        (g.width, g.height)
                    })
                    .unwrap_or((0, 0));
                match spawn_composited_recorder(
                    serial.to_string(),
                    &device_name,
                    initial_frame,
                    fallback_size,
                    bit_rate,
                    pointer,
                    worker_tx,
                ) {
                    Ok((tap, handle)) => {
                        session.set_record(tap, handle);
                        started = true;
                    }
                    Err(err) => start_err = Some(format!("无法开始合成录屏: {err}")),
                }
            } else if let Some(seed_arc) = session.seed() {
                let seed = seed_arc.lock();
                match spawn_passthrough_recorder(serial.to_string(), &device_name, &seed, worker_tx)
                {
                    Ok((tap, handle)) => {
                        drop(seed);
                        session.set_record(tap, handle);
                        match session {
                            LiveSession::Android(_) => session.send_input(InputEvent::ResetVideo),
                            LiveSession::Harmony(h) => h.inner.request_idr(),
                            LiveSession::Ios(_) => {}
                        }
                        started = true;
                    }
                    Err(err) => start_err = Some(format!("无法开始录屏: {err}")),
                }
            }
        }

        if started {
            self.emit(UiEvent::Recording {
                serial: serial.to_string(),
                on: true,
                elapsed: Duration::ZERO,
                path: None,
            });
        }
        if let Some(err) = start_err {
            self.emit_error(Some(serial.to_string()), err);
        }
    }

    fn cancel_connecting(&mut self, serial: &str, reason: &str) -> bool {
        let Some(task) = self.connecting.remove(serial) else {
            return false;
        };
        task.cancel.store(true, Ordering::Relaxed);
        if task.quality_switch {
            self.replay_display_off.remove(serial);
        }
        self.emit(UiEvent::Disconnected {
            serial: serial.to_string(),
            reason: reason.to_string(),
        });
        true
    }

    fn begin_connect(&mut self, serial: &str, quality_switch: bool) -> Result<()> {
        if self.sessions.contains_key(serial) || self.connecting.contains_key(serial) {
            return Ok(());
        }
        let device = self
            .latest_devices
            .iter()
            .find(|d| d.serial == serial)
            .cloned();
        let device = match device {
            Some(d) => d,
            None => {
                let mut devices = Vec::new();
                if let Some(adb) = self.adb.clone().or_else(|| adb::find_adb(&self.prefs).ok()) {
                    self.adb = Some(adb.clone());
                    if let Ok(list) = adb::list_devices(&adb) {
                        devices.extend(list.iter().map(MirrorDevice::from_adb));
                    }
                }
                if let Ok(list) = ios::list_devices() {
                    devices.extend(list);
                }
                if let Some(hdc) = self.hdc.clone().or_else(|| hdc::find_hdc(&self.prefs).ok()) {
                    self.hdc = Some(hdc.clone());
                    if let Ok(list) = harmony::list_devices(&hdc) {
                        devices.extend(list);
                    }
                }
                let devices = deduplicate_devices(devices);
                devices
                    .into_iter()
                    .find(|d| d.serial == serial)
                    .ok_or_else(|| anyhow!("设备已断开"))?
            }
        };
        if !device.can_mirror() {
            bail!("{}", device.reason);
        }

        let generation = self.next_connect_gen;
        self.next_connect_gen = self.next_connect_gen.wrapping_add(1).max(1);
        let cancel = Arc::new(AtomicBool::new(false));
        self.connecting.insert(
            serial.to_string(),
            ConnectingTask {
                generation,
                cancel: cancel.clone(),
                quality_switch,
            },
        );

        let is_network = device.is_network();
        let initial_stage = if quality_switch {
            "正在切换清晰度…".to_string()
        } else {
            match (device.platform, is_network) {
                (Platform::Android, true) => "正在无线连接 Android…".to_string(),
                (Platform::Android, false) => "正在连接 Android…".to_string(),
                (Platform::Ios, _) => "正在连接 iPhone…".to_string(),
                (Platform::Harmony, true) => "正在无线连接 HarmonyOS…".to_string(),
                (Platform::Harmony, false) => "正在连接 HarmonyOS…".to_string(),
            }
        };
        self.emit(UiEvent::Connecting {
            serial: serial.to_string(),
            name: device.name.clone(),
            platform: device.platform,
            is_network,
            stage: initial_stage,
        });

        let serial_owned = serial.to_string();
        let adb = self.adb.clone();
        let hdc = self.hdc.clone();
        let prefs = Prefs::load();
        self.prefs = prefs.clone();
        let mailbox = self.mailbox_for(serial);
        let events = self.events.clone();
        let wake_tx = self.wake_tx.clone();
        let worker_tx = self.worker_tx.clone();

        thread::Builder::new()
            .name(format!("devicit-connect-{serial}"))
            .spawn(move || {
                let result = connect_device_task(
                    device,
                    quality_switch,
                    adb,
                    hdc,
                    prefs,
                    mailbox,
                    events,
                    wake_tx,
                    worker_tx.clone(),
                    cancel,
                )
                .map_err(|err| err.to_string());
                let _ = worker_tx.send(WorkerMsg::ConnectFinished {
                    serial: serial_owned,
                    generation,
                    quality_switch,
                    result,
                });
            })
            .expect("spawn connect thread");

        Ok(())
    }

    fn handle_connect_finished(
        &mut self,
        serial: String,
        generation: u64,
        quality_switch: bool,
        result: Result<ConnectedSession, String>,
    ) {
        let is_current = self
            .connecting
            .get(&serial)
            .map(|task| task.generation == generation)
            .unwrap_or(false);
        if is_current {
            self.connecting.remove(&serial);
        }

        match result {
            Ok(connected) => {
                if let Some(adb) = connected.adb {
                    self.adb = Some(adb);
                }
                if let Some(hdc) = connected.hdc {
                    self.hdc = Some(hdc);
                }
                if let Some(orig) = connected.stay_awake_original {
                    if !self.prefs.stay_awake_originals.contains_key(&serial) {
                        self.prefs
                            .stay_awake_originals
                            .insert(serial.clone(), orig);
                    }
                }
                if !is_current
                    || !self.want_serials.contains(&serial)
                    || self.sessions.contains_key(&serial)
                {
                    let adb = self.adb.clone();
                    let hdc = self.hdc.clone();
                    let still_active = self.connecting.contains_key(&serial)
                        || self.sessions.contains_key(&serial);
                    let original = if still_active {
                        None
                    } else {
                        let orig = self.prefs.stay_awake_originals.remove(&serial);
                        if orig.is_some() {
                            let _ = self.prefs.save_session_state();
                        }
                        orig
                    };
                    thread::Builder::new()
                        .name(format!("devicit-cancel-cleanup-{serial}"))
                        .spawn(move || {
                            teardown_live_session(
                                connected.session,
                                adb,
                                hdc,
                                original,
                                still_active,
                            );
                        })
                        .ok();
                    return;
                }

                let name = connected.session.name().to_string();
                let platform = connected.session.platform();
                let is_network = connected.session.is_network();
                self.prefs.last_serial = Some(serial.clone());
                let _ = self.prefs.save_session_state();
                if is_network {
                    self.record_network_history(platform, &serial, Some(name.clone()));
                }

                self.emit(UiEvent::Connected {
                    name,
                    serial: serial.clone(),
                    platform,
                    is_network,
                });
                self.emit(UiEvent::Quality {
                    serial: serial.clone(),
                    selected: connected.selected_quality,
                    actual: connected.actual_quality,
                });
                if connected.actual_quality != connected.selected_quality {
                    self.emit_status(
                        Some(serial.clone()),
                        format!("编码失败，已自动降到{}", connected.actual_quality.label()),
                    );
                }
                if let Some(input) = connected.input {
                    self.inputs.lock().insert(serial.clone(), input);
                }
                let _ = self.pointer_for(&serial);
                self.sessions.insert(serial.clone(), connected.session);

                if let Some(enabled) = connected.stay_awake {
                    self.emit(UiEvent::StayAwake {
                        serial: serial.clone(),
                        enabled,
                    });
                }
                if matches!(platform, Platform::Android) {
                    let restore_display_off = self.replay_display_off.remove(&serial)
                        || !self.prefs.display_on_for(&serial);
                    if restore_display_off {
                        self.set_display_power(&serial, false);
                    } else {
                        self.emit(UiEvent::DisplayPower {
                            serial: serial.clone(),
                            on: connected.display_on,
                        });
                    }
                } else if matches!(platform, Platform::Harmony) {
                    self.emit(UiEvent::DisplayPower {
                        serial: serial.clone(),
                        on: connected.display_on,
                    });
                }
            }
            Err(err) => {
                if quality_switch {
                    self.replay_display_off.remove(&serial);
                }
                if !is_current || !self.want_serials.contains(&serial) {
                    return;
                }
                self.want_serials.remove(&serial);
                self.emit_error(Some(serial), err);
            }
        }
    }

    fn emit_record_tick(&mut self) {
        if self.last_record_tick.elapsed() < Duration::from_millis(200) {
            return;
        }
        let mut ticks = Vec::new();
        for session in self.sessions.values() {
            if let Some(handle) = session.record_handle() {
                ticks.push((session.serial().to_string(), handle.started.elapsed()));
            }
        }
        if ticks.is_empty() {
            return;
        }
        self.last_record_tick = Instant::now();
        for (serial, elapsed) in ticks {
            self.emit(UiEvent::Recording {
                serial,
                on: true,
                elapsed,
                path: None,
            });
        }
    }

    fn finish_record(&mut self, serial: &str, interrupted: bool) {
        let Some(session) = self.sessions.get_mut(serial) else {
            return;
        };
        let Some(handle) = session.take_record_handle() else {
            return;
        };
        match handle.finish() {
            Ok(path) => {
                self.emit(UiEvent::Recording {
                    serial: serial.to_string(),
                    on: false,
                    elapsed: Duration::ZERO,
                    path: Some(path),
                });
                if interrupted {
                    self.emit_status(Some(serial.to_string()), "连接中断，已尽量保存录屏");
                }
            }
            Err(err) => {
                self.emit(UiEvent::Recording {
                    serial: serial.to_string(),
                    on: false,
                    elapsed: Duration::ZERO,
                    path: None,
                });
                self.emit_error(Some(serial.to_string()), format!("录屏保存失败: {err}"));
            }
        }
    }

    fn stop_all(&mut self, reason: &str) {
        self.want_serials.clear();
        let connecting: Vec<String> = self.connecting.keys().cloned().collect();
        for serial in connecting {
            self.cancel_connecting(&serial, reason);
        }
        let serials: Vec<String> = self.sessions.keys().cloned().collect();
        for serial in serials {
            self.stop_session(&serial, reason);
        }
    }

    fn stop_session(&mut self, serial: &str, reason: &str) {
        self.missing_poll_counts.remove(serial);
        if reason != "正在切换清晰度" {
            self.replay_display_off.remove(serial);
        }
        if self.sessions.contains_key(serial) {
            self.finish_record(serial, true);
        }
        self.inputs.lock().remove(serial);
        if let Some(mailbox) = self.mailboxes.lock().get(serial) {
            mailbox.clear();
        }
        if let Some(session) = self.sessions.remove(serial) {
            let is_quality_switch = reason == "正在切换清晰度";
            let original = if !is_quality_switch && matches!(session.platform(), Platform::Android) {
                let orig = self.prefs.stay_awake_originals.remove(serial);
                if orig.is_some() {
                    let _ = self.prefs.save_session_state();
                }
                orig
            } else {
                None
            };
            teardown_live_session(
                session,
                self.adb.clone(),
                self.hdc.clone(),
                original,
                is_quality_switch,
            );
            self.emit(UiEvent::Disconnected {
                serial: serial.to_string(),
                reason: reason.to_string(),
            });
        }
    }

    fn set_stay_awake(&mut self, serial: &str, enabled: bool) {
        match self.sessions.get(serial).map(|s| s.platform()) {
            Some(Platform::Android) | Some(Platform::Harmony) => {}
            Some(Platform::Ios) => {
                self.emit_error(Some(serial.to_string()), "iOS 暂不支持永不熄屏");
                return;
            }
            None => return,
        }
        if self.prefs.stay_awake_for(serial) == enabled {
            self.emit(UiEvent::StayAwake {
                serial: serial.to_string(),
                enabled,
            });
            return;
        }
        self.prefs.set_device_stay_awake(serial, enabled);
        let _ = self.prefs.save_session_state();
        if matches!(
            self.sessions.get(serial).map(|s| s.platform()),
            Some(Platform::Harmony)
        ) {
            if let Some(hdc) = self.hdc.clone().or_else(|| hdc::find_hdc(&self.prefs).ok()) {
                self.hdc = Some(hdc.clone());
                let _ = harmony::set_stay_awake(&hdc, serial, enabled);
                if enabled {
                    harmony::wakeup(&hdc, serial);
                }
            }
        } else if let Some(adb) = self.adb.clone().or_else(|| adb::find_adb(&self.prefs).ok()) {
            self.adb = Some(adb.clone());
            self.apply_stay_awake_setting(&adb, serial, enabled);
        }
        self.emit(UiEvent::StayAwake {
            serial: serial.to_string(),
            enabled,
        });
        let is_android_network = matches!(
            self.sessions.get(serial),
            Some(LiveSession::Android(android)) if android.is_network
        );
        self.emit_status(
            Some(serial.to_string()),
            if enabled {
                if is_android_network {
                    "已开启永不熄屏（无线模式仅在充电时生效）"
                } else {
                    "已开启永不熄屏"
                }
            } else {
                "已关闭永不熄屏"
            },
        );
    }

    fn apply_stay_awake_setting(&mut self, adb: &PathBuf, serial: &str, enabled: bool) {
        if enabled {
            self.mark_stay_awake(adb, serial);
            let _ = adb::put_setting(adb, serial, "global", "stay_on_while_plugged_in", "7");
            let _ = adb::run_adb(
                adb,
                Some(serial),
                &["shell", "input", "keyevent", "KEYCODE_WAKEUP"],
            );
        } else {
            self.restore_stay_awake(adb, serial);
        }
    }

    fn set_display_power(&mut self, serial: &str, on: bool) {
        match self.sessions.get(serial).map(|s| s.platform()) {
            Some(Platform::Android) => {}
            Some(Platform::Ios) => {
                self.emit_error(Some(serial.to_string()), "iOS 暂不支持开关物理屏幕");
                return;
            }
            Some(Platform::Harmony) => {
                self.emit_error(
                    Some(serial.to_string()),
                    "HarmonyOS 系统限制，无法在关闭物理屏幕后继续投屏",
                );
                return;
            }
            None => return,
        }
        if !on && !self.prefs.stay_awake_for(serial) {
            self.set_stay_awake(serial, true);
        }
        if let Some(LiveSession::Android(android)) = self.sessions.get_mut(serial) {
            android.display_on = on;
        }
        self.send_input(serial, InputEvent::DisplayPower(on));
        self.prefs.set_device_display_on(serial, on);
        let _ = self.prefs.save_session_state();
        self.emit(UiEvent::DisplayPower {
            serial: serial.to_string(),
            on,
        });
    }

    fn mark_stay_awake(&mut self, adb: &PathBuf, serial: &str) {
        if self.prefs.stay_awake_originals.contains_key(serial) {
            return;
        }
        if let Ok(original) = adb::get_setting(adb, serial, "global", "stay_on_while_plugged_in") {
            self.prefs
                .stay_awake_originals
                .insert(serial.to_string(), original);
            let _ = self.prefs.save_session_state();
        }
    }

    fn restore_stay_awake(&mut self, adb: &PathBuf, serial: &str) {
        if let Some(original) = self.prefs.stay_awake_originals.remove(serial) {
            let _ = adb::put_setting(adb, serial, "global", "stay_on_while_plugged_in", &original);
            let _ = self.prefs.save_session_state();
        }
    }

    fn restore_stay_awake_if_needed(&mut self) {
        if self.prefs.stay_awake_originals.is_empty() {
            if self.prefs.stay_awake_dirty {
                if let (Ok(adb), Some(serial), Some(original)) = (
                    adb::find_adb(&self.prefs),
                    self.prefs.last_serial.clone(),
                    self.prefs.stay_awake_original.clone(),
                ) {
                    let _ = adb::put_setting(
                        &adb,
                        &serial,
                        "global",
                        "stay_on_while_plugged_in",
                        &original,
                    );
                }
                self.prefs.stay_awake_dirty = false;
                self.prefs.stay_awake_original = None;
                let _ = self.prefs.save_session_state();
            }
            return;
        }
        if let Ok(adb) = adb::find_adb(&self.prefs) {
            let serials: Vec<String> = self.prefs.stay_awake_originals.keys().cloned().collect();
            for serial in serials {
                self.restore_stay_awake(&adb, &serial);
            }
        }
    }
}

fn teardown_live_session(
    session: LiveSession,
    adb: Option<PathBuf>,
    hdc: Option<PathBuf>,
    stay_awake_original: Option<String>,
    is_quality_switch: bool,
) {
    match session {
        LiveSession::Android(mut android) => {
            android.stop.store(true, Ordering::Relaxed);
            let _ = android.input_tx.send(InputEvent::DisplayPower(true));
            drop(android.input_tx);
            if let Some(sock) = android.video_shutdown.take() {
                let _ = sock.shutdown(Shutdown::Both);
            }
            let _ = android.child.kill();
            let _ = android.child.wait();
            if let Some(t) = android.video_thread.take() {
                let _ = t.join();
            }
            if let Some(adb) = adb {
                remove_tunnel(&adb, &android.serial, &android.tunnel);
                if !is_quality_switch {
                    if let Some(original) = stay_awake_original {
                        let _ = adb::put_setting(
                            &adb,
                            &android.serial,
                            "global",
                            "stay_on_while_plugged_in",
                            &original,
                        );
                    }
                }
            }
        }
        LiveSession::Ios(mut ios) => {
            ios.inner.stop();
        }
        LiveSession::Harmony(mut harmony) => {
            harmony.inner.stop();
            if let Some(t) = harmony.video_thread.take() {
                let _ = t.join();
            }
            if !is_quality_switch {
                if let Some(hdc) = hdc {
                    let _ = harmony::set_stay_awake(&hdc, &harmony.serial, false);
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn connect_device_task(
    device: MirrorDevice,
    quality_switch: bool,
    adb: Option<PathBuf>,
    hdc: Option<PathBuf>,
    prefs: Prefs,
    mailbox: FrameMailbox,
    events: Arc<Mutex<Vec<UiEvent>>>,
    wake_tx: SyncSender<()>,
    worker_tx: Sender<WorkerMsg>,
    cancel: Arc<AtomicBool>,
) -> Result<ConnectedSession> {
    let is_network = device.is_network();
    match device.platform {
        Platform::Android => connect_android_task(
            &device.serial,
            device.name,
            is_network,
            adb,
            prefs,
            mailbox,
            events,
            wake_tx,
            worker_tx,
            cancel,
        ),
        Platform::Ios => connect_ios_task(
            &device.serial,
            device.name,
            prefs,
            mailbox,
            events,
            wake_tx,
            worker_tx,
            cancel,
        ),
        Platform::Harmony => connect_harmony_task(
            &device.serial,
            device.name,
            quality_switch,
            is_network,
            hdc,
            prefs,
            mailbox,
            events,
            wake_tx,
            worker_tx,
            cancel,
        ),
    }
}

fn send_stage(worker_tx: &Sender<WorkerMsg>, serial: &str, message: impl Into<String>) {
    let _ = worker_tx.send(WorkerMsg::SessionStatus {
        serial: serial.to_string(),
        message: message.into(),
    });
}

#[allow(clippy::too_many_arguments)]
fn connect_android_task(
    serial: &str,
    fallback_name: String,
    is_network: bool,
    adb: Option<PathBuf>,
    prefs: Prefs,
    mailbox: FrameMailbox,
    events: Arc<Mutex<Vec<UiEvent>>>,
    wake_tx: SyncSender<()>,
    worker_tx: Sender<WorkerMsg>,
    cancel: Arc<AtomicBool>,
) -> Result<ConnectedSession> {
    if cancel.load(Ordering::Relaxed) {
        bail!("已取消连接");
    }
    let adb_path = match adb {
        Some(p) => p,
        None => adb::find_adb(&prefs)?,
    };

    ensure_dir(&support_dir())?;
    let server_path = server_cache_path();
    let bytes = server_bytes();
    let needs_write = fs::metadata(&server_path)
        .map(|m| m.len() != bytes.len() as u64)
        .unwrap_or(true);
    if needs_write {
        fs::write(&server_path, bytes)?;
    }

    let stay_awake = prefs.stay_awake_for(serial);
    let need_stay_awake_orig = stay_awake && !prefs.stay_awake_originals.contains_key(serial);
    let need_push = !adb::is_server_pushed(serial);

    send_stage(
        &worker_tx,
        serial,
        if need_push {
            "正在推送 Android 投屏组件…"
        } else {
            "正在准备 Android 设备…"
        },
    );

    // Run independent ADB pre-flight steps concurrently instead of sequentially.
    // Note: `scrcpy-server` already runs with `power_on=true`, so a separate blocking
    // `adb shell input keyevent KEYCODE_WAKEUP` (which spawns an extra ART VM) is unnecessary.
    let (sdk_res, orig_res, push_res) = thread::scope(|scope| {
        let h_sdk = scope.spawn(|| adb::sdk_int(&adb_path, serial).unwrap_or(0));
        let h_orig = scope.spawn(|| {
            if need_stay_awake_orig {
                adb::get_setting(&adb_path, serial, "global", "stay_on_while_plugged_in").ok()
            } else {
                None
            }
        });
        let h_push = scope.spawn(|| adb::push_server(&adb_path, serial, &server_path, is_network));
        (
            h_sdk.join().unwrap_or(0),
            h_orig.join().unwrap_or(None),
            h_push
                .join()
                .unwrap_or_else(|_| Err(anyhow!("推送投屏组件失败"))),
        )
    });

    if cancel.load(Ordering::Relaxed) {
        bail!("已取消连接");
    }
    if sdk_res > 0 && sdk_res < 21 {
        bail!("设备 Android API {sdk_res} 低于 21，无法投屏");
    }
    push_res?;

    let selected_quality = prefs.quality_for_device(serial, Platform::Android, is_network);
    let mut quality = selected_quality;
    let mut last_err = anyhow!("无法启动投屏");
    let mut retried_push = false;
    loop {
        if cancel.load(Ordering::Relaxed) {
            bail!("已取消连接");
        }
        send_stage(&worker_tx, serial, "正在启动 Android 投屏服务…");
        match connect_android_once(
            &adb_path,
            serial,
            fallback_name.clone(),
            quality,
            stay_awake,
            is_network,
            mailbox.clone(),
            events.clone(),
            wake_tx.clone(),
            worker_tx.clone(),
            &cancel,
        ) {
            Ok(session) => {
                let input = InputSender::Std(session.input_tx.clone());
                return Ok(ConnectedSession {
                    session: LiveSession::Android(session),
                    input: Some(input),
                    selected_quality,
                    actual_quality: quality,
                    stay_awake: Some(stay_awake),
                    stay_awake_original: orig_res,
                    display_on: true,
                    adb: Some(adb_path),
                    hdc: None,
                });
            }
            Err(err) => {
                if cancel.load(Ordering::Relaxed) {
                    bail!("已取消连接");
                }
                if !retried_push {
                    // In case `/data/local/tmp/scrcpy-server.jar` was cleared on device, re-push once.
                    retried_push = true;
                    adb::invalidate_server_push(serial);
                    send_stage(&worker_tx, serial, "正在重新推送投屏组件…");
                    if adb::push_server(&adb_path, serial, &server_path, is_network).is_ok() {
                        continue;
                    }
                }
                last_err = err;
                if let Some(lower) = quality.next_lower() {
                    quality = lower;
                    continue;
                }
                break;
            }
        }
    }
    Err(last_err)
}

#[allow(clippy::too_many_arguments)]
fn connect_ios_task(
    serial: &str,
    fallback_name: String,
    prefs: Prefs,
    mailbox: FrameMailbox,
    events: Arc<Mutex<Vec<UiEvent>>>,
    wake_tx: SyncSender<()>,
    worker_tx: Sender<WorkerMsg>,
    cancel: Arc<AtomicBool>,
) -> Result<ConnectedSession> {
    if cancel.load(Ordering::Relaxed) {
        bail!("已取消连接");
    }
    let quality = prefs.quality_for(serial);
    mailbox.clear();
    let record_tap: Arc<Mutex<Option<RecordTap>>> = Arc::new(Mutex::new(None));

    let serial_for_frame = serial.to_string();
    let events_for_frame = events.clone();
    let wake_for_frame = wake_tx.clone();
    let tap_for_frame = record_tap.clone();
    let telemetry = Arc::new(Mutex::new(FrameTelemetry::new(serial.to_string(), "ios")));
    let on_frame = Arc::new(move |frame: DecodedFrame, decode_time: Duration| {
        if let Some(tap) = tap_for_frame.lock().as_ref() {
            tap.send_frame(frame.clone());
        }
        let overwritten = mailbox.publish(frame);
        if let Some(fps) = telemetry.lock().record_frame(decode_time, overwritten) {
            events_for_frame.lock().push(UiEvent::Fps {
                serial: serial_for_frame.clone(),
                fps,
            });
            let _ = wake_for_frame.try_send(());
        }
    });

    let serial_for_ev = serial.to_string();
    let worker_tx_ev = worker_tx.clone();
    let on_event = Arc::new(move |ev: IosEvent| match ev {
        IosEvent::Status(message) => {
            let _ = worker_tx_ev.send(WorkerMsg::SessionStatus {
                serial: serial_for_ev.clone(),
                message,
            });
        }
        IosEvent::Error(message) => {
            let _ = worker_tx_ev.send(WorkerMsg::SessionError {
                serial: serial_for_ev.clone(),
                message,
            });
        }
        IosEvent::Ended(reason) => {
            let _ = worker_tx_ev.send(WorkerMsg::SessionEnded {
                serial: serial_for_ev.clone(),
                reason,
            });
        }
    });

    let inner = IosSession::start(serial, fallback_name, on_frame, on_event, cancel)?;
    let name = inner.name.clone();
    let input = inner.input_sender();
    Ok(ConnectedSession {
        session: LiveSession::Ios(IosLiveSession {
            serial: serial.to_string(),
            name,
            is_network: false,
            quality,
            inner,
            record_tap,
            record_handle: None,
        }),
        input,
        selected_quality: quality,
        actual_quality: quality,
        stay_awake: None,
        stay_awake_original: None,
        display_on: true,
        adb: None,
        hdc: None,
    })
}

#[allow(clippy::too_many_arguments)]
fn connect_harmony_task(
    serial: &str,
    fallback_name: String,
    quality_switch: bool,
    is_network: bool,
    hdc: Option<PathBuf>,
    prefs: Prefs,
    mailbox: FrameMailbox,
    events: Arc<Mutex<Vec<UiEvent>>>,
    wake_tx: SyncSender<()>,
    worker_tx: Sender<WorkerMsg>,
    cancel: Arc<AtomicBool>,
) -> Result<ConnectedSession> {
    if cancel.load(Ordering::Relaxed) {
        bail!("已取消连接");
    }
    let hdc_path = match hdc {
        Some(p) => p,
        None => hdc::find_hdc(&prefs)?,
    };
    let stay_awake = prefs.stay_awake_for(serial);
    if !quality_switch && stay_awake {
        let _ = harmony::set_stay_awake(&hdc_path, serial, true);
    }

    let selected_quality = prefs.quality_for_device(serial, Platform::Harmony, is_network);
    let mut quality = selected_quality;
    let mut last_err = anyhow!("无法启动 HarmonyOS 投屏");
    let serial_for_status = serial.to_string();
    let worker_tx_status = worker_tx.clone();
    let on_status: Arc<dyn Fn(String) + Send + Sync> = Arc::new(move |message: String| {
        let _ = worker_tx_status.send(WorkerMsg::SessionStatus {
            serial: serial_for_status.clone(),
            message,
        });
    });

    loop {
        if cancel.load(Ordering::Relaxed) {
            if stay_awake {
                let _ = harmony::set_stay_awake(&hdc_path, serial, false);
            }
            bail!("已取消连接");
        }
        match HarmonySession::start(
            &hdc_path,
            serial,
            fallback_name.clone(),
            quality,
            quality_switch,
            is_network,
            on_status.clone(),
            cancel.clone(),
        ) {
            Ok(mut inner) => {
                let name = inner.name.clone();
                mailbox.clear();
                let record_tap: Arc<Mutex<Option<RecordTap>>> = Arc::new(Mutex::new(None));
                let seed = Arc::new(Mutex::new(PassthroughSeed::default()));
                let event_rx = inner
                    .take_events()
                    .ok_or_else(|| anyhow!("HarmonyOS 事件通道已被占用"))?;

                let video_thread = spawn_harmony_decode_thread(
                    serial.to_string(),
                    event_rx,
                    mailbox,
                    record_tap.clone(),
                    seed.clone(),
                    events,
                    wake_tx,
                    worker_tx,
                );
                let input = inner.input_sender();

                return Ok(ConnectedSession {
                    session: LiveSession::Harmony(HarmonyLiveSession {
                        serial: serial.to_string(),
                        name,
                        is_network,
                        quality,
                        inner,
                        video_thread: Some(video_thread),
                        record_tap,
                        record_handle: None,
                        seed,
                    }),
                    input,
                    selected_quality,
                    actual_quality: quality,
                    stay_awake: Some(stay_awake),
                    stay_awake_original: None,
                    display_on: true,
                    adb: None,
                    hdc: Some(hdc_path),
                });
            }
            Err(err) => {
                if cancel.load(Ordering::Relaxed) {
                    if stay_awake {
                        let _ = harmony::set_stay_awake(&hdc_path, serial, false);
                    }
                    bail!("已取消连接");
                }
                last_err = err;
                if let Some(lower) = quality.next_lower() {
                    quality = lower;
                    continue;
                }
                break;
            }
        }
    }
    if stay_awake {
        let _ = harmony::set_stay_awake(&hdc_path, serial, false);
    }
    Err(last_err)
}

#[allow(clippy::too_many_arguments)]
fn spawn_harmony_decode_thread(
    serial: String,
    event_rx: Receiver<HarmonyEvent>,
    mailbox: FrameMailbox,
    record_tap: Arc<Mutex<Option<RecordTap>>>,
    seed: Arc<Mutex<PassthroughSeed>>,
    events: Arc<Mutex<Vec<UiEvent>>>,
    wake_tx: SyncSender<()>,
    worker_tx: Sender<WorkerMsg>,
) -> JoinHandle<()> {
    thread::Builder::new()
        .name(format!("devicit-hos-vid-{serial}"))
        .spawn(move || {
            let cb_serial = serial.clone();
            let cb_mailbox = mailbox.clone();
            let cb_tap = record_tap.clone();
            let cb_seed = seed.clone();
            let cb_events = events.clone();
            let cb_wake = wake_tx.clone();
            let telemetry = Arc::new(Mutex::new(FrameTelemetry::new(
                serial.clone(),
                "harmony",
            )));
            let cb_telemetry = telemetry.clone();

            let mut decoder = Decoder::with_async_callback(move |frame, decode_time| {
                cb_seed.lock().set_size(frame.width, frame.height);
                if let Some(tap) = cb_tap.lock().as_ref() {
                    tap.send_frame(frame.clone());
                }
                let overwritten = cb_mailbox.publish(frame);
                if let Some(fps) = cb_telemetry.lock().record_frame(decode_time, overwritten) {
                    cb_events.lock().push(UiEvent::Fps {
                        serial: cb_serial.clone(),
                        fps,
                    });
                    let _ = cb_wake.try_send(());
                }
            });

            while let Ok(event) = event_rx.recv() {
                match event {
                    HarmonyEvent::Packet(packet) => {
                        if packet.config {
                            let (w, h) = {
                                let mut s = seed.lock();
                                s.set_config(&packet.data);
                                (s.width, s.height)
                            };
                            if let Err(err) = decoder.push_config(&packet.data) {
                                log::warn!("harmony config decode: {err}");
                            }
                            if let Some(tap) = record_tap.lock().as_ref() {
                                tap.send_config(&packet.data, w, h);
                            }
                        } else {
                            seed.lock().push_packet(&packet);
                            if let Some(tap) = record_tap.lock().as_ref() {
                                tap.send_packet(&packet.data, packet.key_frame);
                            }
                            if let Err(err) = decoder.decode(&packet.data, packet.pts_us) {
                                log::warn!("harmony decode: {err}");
                            }
                        }
                    }
                    HarmonyEvent::Status(message) => {
                        let _ = worker_tx.send(WorkerMsg::SessionStatus {
                            serial: serial.clone(),
                            message,
                        });
                    }
                    HarmonyEvent::Error(message) => {
                        let _ = worker_tx.send(WorkerMsg::SessionError {
                            serial: serial.clone(),
                            message: message.clone(),
                        });
                        let _ = worker_tx.send(WorkerMsg::SessionEnded {
                            serial: serial.clone(),
                            reason: message,
                        });
                        break;
                    }
                    HarmonyEvent::Ended(reason) => {
                        let _ = worker_tx.send(WorkerMsg::SessionEnded {
                            serial: serial.clone(),
                            reason,
                        });
                        break;
                    }
                }
            }
            drop(decoder);
        })
        .expect("spawn harmony video thread")
}
