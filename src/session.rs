use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{BufRead, BufReader};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use parking_lot::Mutex;

use crate::adb::{self, AdbDevice};
use crate::control;
use crate::decoder::{DecodedFrame, Decoder, PixelBuffer};
use crate::device::{MirrorDevice, Platform};
use crate::encoder::VideoEncoder;
use crate::harmony;
use crate::harmony_stream::{HarmonyEvent, HarmonySession};
use crate::hdc;
use crate::input::InputEvent;
use crate::ios;
use crate::ios_stream::{IosEvent, IosSession};
use crate::overlay::{self, SharedPointerState};
use crate::paths::{ensure_dir, server_bytes, server_cache_path, support_dir};
use crate::prefs::{Prefs, QualityPreset};
use crate::protocol::{self, VideoMessage, VideoPacket, VideoStream};
use crate::recorder::Recorder;

#[derive(Clone)]
pub enum UiEvent {
    Devices(Vec<MirrorDevice>),
    Status {
        serial: Option<String>,
        message: String,
    },
    Error {
        serial: Option<String>,
        message: String,
    },
    Connected {
        name: String,
        serial: String,
        platform: Platform,
    },
    Disconnected {
        serial: String,
        reason: String,
    },
    Frame {
        serial: String,
        buffer: PixelBuffer,
        width: u32,
        height: u32,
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
    Input { serial: String, event: InputEvent },
    StartRecord(String),
    StopRecord(String),
    PickAdb(PathBuf),
    PickHdc(PathBuf),
    SetStayAwake { serial: String, enabled: bool },
    SetDisplayPower { serial: String, on: bool },
    Shutdown,
}

#[derive(Clone)]
pub struct SessionHandle {
    pub cmd_tx: Sender<CommandMsg>,
    pub events: Arc<Mutex<Vec<UiEvent>>>,
    pub wake_rx: Arc<Mutex<Receiver<()>>>,
    inputs: Arc<Mutex<HashMap<String, Sender<InputEvent>>>>,
    pointers: Arc<Mutex<HashMap<String, SharedPointerState>>>,
}

impl SessionHandle {
    pub fn send_input(&self, serial: &str, event: InputEvent) {
        if let Some(tx) = self.inputs.lock().get(serial) {
            let _ = tx.send(event);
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
}

pub fn spawn(prefs: Prefs) -> SessionHandle {
    let (cmd_tx, cmd_rx) = mpsc::channel();
    let events = Arc::new(Mutex::new(Vec::new()));
    let (wake_tx, wake_rx) = mpsc::sync_channel(1);
    let inputs = Arc::new(Mutex::new(HashMap::new()));
    let pointers = Arc::new(Mutex::new(HashMap::new()));
    let events_thread = events.clone();
    let inputs_thread = inputs.clone();
    let pointers_thread = pointers.clone();
    thread::spawn(move || {
        let mut worker = Worker::new(
            prefs,
            cmd_rx,
            events_thread,
            wake_tx,
            inputs_thread,
            pointers_thread,
        );
        worker.run();
    });
    SessionHandle {
        cmd_tx,
        events,
        wake_rx: Arc::new(Mutex::new(wake_rx)),
        inputs,
        pointers,
    }
}

struct Worker {
    prefs: Prefs,
    cmd_rx: Receiver<CommandMsg>,
    events: Arc<Mutex<Vec<UiEvent>>>,
    wake_tx: mpsc::SyncSender<()>,
    inputs: Arc<Mutex<HashMap<String, Sender<InputEvent>>>>,
    pointers: Arc<Mutex<HashMap<String, SharedPointerState>>>,
    adb: Option<PathBuf>,
    hdc: Option<PathBuf>,
    sessions: HashMap<String, LiveSession>,
    want_serials: HashSet<String>,
    last_poll: Instant,
    last_record_tick: Instant,
    last_adb_error: Option<String>,
    last_hdc_error: Option<String>,
    replay_display_off: HashSet<String>,
}

enum RecordMode {
    Passthrough(Recorder),
    Composited {
        recorder: Recorder,
        encoder: Option<VideoEncoder>,
        width: u32,
        height: u32,
        last_pts_us: u64,
        last_encoded_at: Instant,
        last_pointer_version: u64,
        force_next_key: bool,
    },
}

enum LiveSession {
    Android(AndroidSession),
    Ios(IosLiveSession),
    Harmony(HarmonyLiveSession),
}

struct AndroidSession {
    serial: String,
    name: String,
    socket_name: String,
    quality: QualityPreset,
    video: VideoStream,
    input_tx: Sender<InputEvent>,
    child: Child,
    stop: Arc<AtomicBool>,
    decoder: Decoder,
    record_mode: Option<RecordMode>,
    record_started: Option<Instant>,
    last_frame: Option<DecodedFrame>,
    width: u32,
    height: u32,
    frames: u32,
    fps_tick: Instant,
    last_config: Vec<u8>,
    gop: Vec<VideoPacket>,
    display_on: bool,
}

struct IosLiveSession {
    serial: String,
    name: String,
    quality: QualityPreset,
    inner: IosSession,
    record_mode: Option<RecordMode>,
    record_started: Option<Instant>,
    last_frame: Option<DecodedFrame>,
    width: u32,
    height: u32,
    frames: u32,
    fps_tick: Instant,
}

struct HarmonyLiveSession {
    serial: String,
    name: String,
    quality: QualityPreset,
    inner: HarmonySession,
    decoder: Decoder,
    record_mode: Option<RecordMode>,
    record_started: Option<Instant>,
    last_frame: Option<DecodedFrame>,
    width: u32,
    height: u32,
    frames: u32,
    fps_tick: Instant,
    last_config: Vec<u8>,
    gop: Vec<VideoPacket>,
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
        match self {
            Self::Android(s) => s.record_mode.is_some(),
            Self::Ios(s) => s.record_mode.is_some(),
            Self::Harmony(s) => s.record_mode.is_some(),
        }
    }

    fn record_mode_mut(&mut self) -> &mut Option<RecordMode> {
        match self {
            Self::Android(s) => &mut s.record_mode,
            Self::Ios(s) => &mut s.record_mode,
            Self::Harmony(s) => &mut s.record_mode,
        }
    }

    fn record_started(&self) -> Option<Instant> {
        match self {
            Self::Android(s) => s.record_started,
            Self::Ios(s) => s.record_started,
            Self::Harmony(s) => s.record_started,
        }
    }

    fn set_record_started(&mut self, started: Option<Instant>) {
        match self {
            Self::Android(s) => s.record_started = started,
            Self::Ios(s) => s.record_started = started,
            Self::Harmony(s) => s.record_started = started,
        }
    }

    fn last_frame(&self) -> Option<&DecodedFrame> {
        match self {
            Self::Android(s) => s.last_frame.as_ref(),
            Self::Ios(s) => s.last_frame.as_ref(),
            Self::Harmony(s) => s.last_frame.as_ref(),
        }
    }

    fn width(&self) -> u32 {
        match self {
            Self::Android(s) => s.width,
            Self::Ios(s) => s.width,
            Self::Harmony(s) => s.width,
        }
    }

    fn height(&self) -> u32 {
        match self {
            Self::Android(s) => s.height,
            Self::Ios(s) => s.height,
            Self::Harmony(s) => s.height,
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
    fn new(
        prefs: Prefs,
        cmd_rx: Receiver<CommandMsg>,
        events: Arc<Mutex<Vec<UiEvent>>>,
        wake_tx: mpsc::SyncSender<()>,
        inputs: Arc<Mutex<HashMap<String, Sender<InputEvent>>>>,
        pointers: Arc<Mutex<HashMap<String, SharedPointerState>>>,
    ) -> Self {
        Self {
            prefs,
            cmd_rx,
            events,
            wake_tx,
            inputs,
            pointers,
            adb: None,
            hdc: None,
            sessions: HashMap::new(),
            want_serials: HashSet::new(),
            last_poll: Instant::now() - Duration::from_secs(2),
            last_record_tick: Instant::now() - Duration::from_secs(1),
            last_adb_error: None,
            last_hdc_error: None,
            replay_display_off: HashSet::new(),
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

    fn send_input(&self, serial: &str, event: InputEvent) {
        if let Some(session) = self.sessions.get(serial) {
            session.send_input(event);
        }
    }

    fn run(&mut self) {
        self.restore_stay_awake_if_needed();
        loop {
            if !self.drain_commands() {
                break;
            }
            if self.last_poll.elapsed() > Duration::from_millis(800) {
                self.poll_devices();
                self.last_poll = Instant::now();
            }
            self.pump_video();
            self.pump_composited_record_tick();
            self.emit_record_tick();
            self.maybe_reconnect();
            match self.cmd_rx.recv_timeout(Duration::from_millis(2)) {
                Ok(CommandMsg::Shutdown) => {
                    self.stop_all("已退出");
                    break;
                }
                Ok(cmd) => self.handle(cmd),
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
    }

    fn drain_commands(&mut self) -> bool {
        loop {
            match self.cmd_rx.try_recv() {
                Ok(CommandMsg::Shutdown) => {
                    self.stop_all("已退出");
                    return false;
                }
                Ok(cmd) => self.handle(cmd),
                Err(mpsc::TryRecvError::Empty) => return true,
                Err(mpsc::TryRecvError::Disconnected) => return false,
            }
        }
    }

    fn handle(&mut self, cmd: CommandMsg) {
        match cmd {
            CommandMsg::Start(serial) => {
                self.want_serials.insert(serial.clone());
                if self.sessions.contains_key(&serial) {
                    return;
                }
                if let Err(err) = self.start_session(&serial) {
                    self.emit_error(Some(serial), err.to_string());
                }
            }
            CommandMsg::Stop(serial) => {
                self.want_serials.remove(&serial);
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
                    if let Some(session) = self.sessions.get_mut(&serial) {
                        if let LiveSession::Ios(ios) = session {
                            ios.quality = preset;
                        }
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
                    if let Err(err) = self.start_session(&serial) {
                        self.replay_display_off.remove(&serial);
                        self.emit_error(Some(serial), err.to_string());
                    }
                }
            }
            CommandMsg::Input { serial, event } => self.send_input(&serial, event),
            CommandMsg::StartRecord(serial) => self.start_record(&serial),
            CommandMsg::StopRecord(serial) => self.finish_record(&serial, false),
            CommandMsg::PickAdb(path) => {
                self.prefs.adb_path = Some(path);
                let _ = self.prefs.save_session_state();
                self.adb = None;
            }
            CommandMsg::PickHdc(path) => {
                self.prefs.hdc_path = Some(path);
                let _ = self.prefs.save_session_state();
                self.hdc = None;
            }
            CommandMsg::SetStayAwake { serial, enabled } => self.set_stay_awake(&serial, enabled),
            CommandMsg::SetDisplayPower { serial, on } => self.set_display_power(&serial, on),
            CommandMsg::Shutdown => {}
        }
    }

    fn start_record(&mut self, serial: &str) {
        let mut started = false;
        let mut start_err = None;
        let pointer = self.pointer_for(serial);
        let composited = pointer.enabled();
        if let Some(session) = self.sessions.get_mut(serial) {
            let bit_rate = session.quality().bit_rate();
            match Recorder::start(session.name()) {
                Ok(mut rec) => {
                    session.set_record_started(Some(Instant::now()));
                    let force_reencode =
                        composited || matches!(session.platform(), Platform::Ios);
                    if force_reencode {
                        let width = session
                            .last_frame()
                            .map(|f| f.width)
                            .unwrap_or(session.width());
                        let height = session
                            .last_frame()
                            .map(|f| f.height)
                            .unwrap_or(session.height());
                        rec.set_sps_pps(Vec::new(), Vec::new(), width, height);
                        *session.record_mode_mut() = Some(RecordMode::Composited {
                            recorder: rec,
                            encoder: None,
                            width,
                            height,
                            last_pts_us: 0,
                            last_encoded_at: Instant::now() - Duration::from_millis(40),
                            last_pointer_version: pointer.version(),
                            force_next_key: true,
                        });
                        if let Err(err) =
                            encode_composited_frame(session, &pointer, bit_rate, true)
                        {
                            start_err = Some(format!("无法开始合成录屏: {err}"));
                            *session.record_mode_mut() = None;
                            session.set_record_started(None);
                        } else {
                            started = true;
                        }
                    } else if let LiveSession::Android(android) = session {
                        rec.set_config(&android.last_config, android.width, android.height);
                        seed_recorder(&mut rec, &android.gop);
                        android.record_mode = Some(RecordMode::Passthrough(rec));
                        let _ = android.input_tx.send(InputEvent::ResetVideo);
                        started = true;
                    } else if let LiveSession::Harmony(harmony) = session {
                        rec.set_config(&harmony.last_config, harmony.width, harmony.height);
                        seed_recorder(&mut rec, &harmony.gop);
                        harmony.record_mode = Some(RecordMode::Passthrough(rec));
                        started = true;
                    }
                }
                Err(err) => start_err = Some(format!("无法开始录屏: {err}")),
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

    fn poll_devices(&mut self) {
        let mut devices = Vec::new();
        match self.list_android_devices() {
            Ok(list) => {
                self.last_adb_error = None;
                devices.extend(list.iter().map(MirrorDevice::from_adb));
            }
            Err(err) => {
                let message = err.to_string();
                if self.last_adb_error.as_deref() != Some(message.as_str()) {
                    log::warn!("adb: {message}");
                }
                self.last_adb_error = Some(message);
            }
        }
        match ios::list_devices() {
            Ok(list) => devices.extend(list),
            Err(err) => log::warn!("ios list: {err}"),
        }
        match self.list_harmony_devices() {
            Ok(list) => {
                self.last_hdc_error = None;
                devices.extend(list);
            }
            Err(err) => {
                let message = err.to_string();
                if self.last_hdc_error.as_deref() != Some(message.as_str()) {
                    log::warn!("hdc: {message}");
                }
                self.last_hdc_error = Some(message);
            }
        }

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

        let live: Vec<String> = self.sessions.keys().cloned().collect();
        for serial in live {
            let still_ready = devices
                .iter()
                .any(|d| d.serial == serial && d.can_mirror());
            if !still_ready {
                self.want_serials.remove(&serial);
                self.stop_session(&serial, "设备已断开");
            }
        }

        if self.sessions.is_empty() && self.want_serials.is_empty() {
            let ready: Vec<_> = devices.iter().filter(|d| d.can_mirror()).cloned().collect();
            if ready.len() == 1 {
                let serial = ready[0].serial.clone();
                self.want_serials.insert(serial.clone());
                if let Err(err) = self.start_session(&serial) {
                    self.emit_error(Some(serial), err.to_string());
                }
            }
        }
        self.emit(UiEvent::Devices(devices));
    }

    fn list_android_devices(&mut self) -> Result<Vec<AdbDevice>> {
        if self.adb.is_none() {
            self.adb = Some(adb::find_adb(&self.prefs)?);
        }
        let adb = self.adb.clone().unwrap();
        adb::list_devices(&adb)
    }

    fn list_harmony_devices(&mut self) -> Result<Vec<MirrorDevice>> {
        if self.hdc.is_none() {
            self.hdc = Some(hdc::find_hdc(&self.prefs)?);
        }
        let hdc = self.hdc.clone().unwrap();
        harmony::list_devices(&hdc)
    }

    fn start_session(&mut self, serial: &str) -> Result<()> {
        if self.sessions.contains_key(serial) {
            return Ok(());
        }
        let mut devices = Vec::new();
        if let Ok(list) = self.list_android_devices() {
            devices.extend(list.iter().map(MirrorDevice::from_adb));
        }
        if let Ok(list) = ios::list_devices() {
            devices.extend(list);
        }
        if let Ok(list) = self.list_harmony_devices() {
            devices.extend(list);
        }
        let device = devices
            .iter()
            .find(|d| d.serial == serial)
            .ok_or_else(|| anyhow!("设备已断开"))?;
        if !device.usb {
            bail!("第一期不支持无线投屏");
        }
        if !device.can_mirror() {
            bail!("{}", device.reason);
        }
        match device.platform {
            Platform::Android => self.start_android_session(serial, device.name.clone()),
            Platform::Ios => self.start_ios_session(serial, device.name.clone()),
            Platform::Harmony => self.start_harmony_session(serial, device.name.clone()),
        }
    }

    fn start_android_session(&mut self, serial: &str, fallback_name: String) -> Result<()> {
        let adb_path = match self.adb.clone() {
            Some(p) => p,
            None => adb::find_adb(&self.prefs)?,
        };
        self.adb = Some(adb_path.clone());
        self.prefs = Prefs::load();
        let sdk = adb::sdk_int(&adb_path, serial).unwrap_or(0);
        if sdk > 0 && sdk < 21 {
            bail!("设备 Android API {sdk} 低于 21，无法投屏");
        }

        if self.prefs.stay_awake_for(serial) {
            self.mark_stay_awake(&adb_path, serial);
        }
        let _ = adb::run_adb(
            &adb_path,
            Some(serial),
            &["shell", "input", "keyevent", "KEYCODE_WAKEUP"],
        );

        ensure_dir(&support_dir())?;
        let server_path = server_cache_path();
        fs::write(&server_path, server_bytes())?;
        adb::push_server(&adb_path, serial, &server_path)?;

        let selected_quality = self.prefs.quality_for(serial);
        let mut quality = selected_quality;
        let mut last_err = anyhow!("无法启动投屏");
        loop {
            match self.connect_android_once(&adb_path, serial, fallback_name.clone(), quality) {
                Ok(session) => {
                    self.prefs.last_serial = Some(serial.to_string());
                    let _ = self.prefs.save_session_state();
                    self.emit(UiEvent::Connected {
                        name: session.name.clone(),
                        serial: serial.to_string(),
                        platform: Platform::Android,
                    });
                    self.emit(UiEvent::Quality {
                        serial: serial.to_string(),
                        selected: selected_quality,
                        actual: quality,
                    });
                    if quality != selected_quality {
                        self.emit_status(
                            Some(serial.to_string()),
                            format!("编码失败，已自动降到{}", quality.label()),
                        );
                    }
                    self.inputs
                        .lock()
                        .insert(serial.to_string(), session.input_tx.clone());
                    let _ = self.pointer_for(serial);
                    self.sessions
                        .insert(serial.to_string(), LiveSession::Android(session));
                    self.emit(UiEvent::StayAwake {
                        serial: serial.to_string(),
                        enabled: self.prefs.stay_awake_for(serial),
                    });
                    let restore_display_off = self.replay_display_off.remove(serial)
                        || !self.prefs.display_on_for(serial);
                    if restore_display_off {
                        self.set_display_power(serial, false);
                    } else {
                        self.emit(UiEvent::DisplayPower {
                            serial: serial.to_string(),
                            on: true,
                        });
                    }
                    return Ok(());
                }
                Err(err) => {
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

    fn start_ios_session(&mut self, serial: &str, fallback_name: String) -> Result<()> {
        self.emit_status(Some(serial.to_string()), "正在连接 iPhone…");
        self.prefs = Prefs::load();
        let quality = self.prefs.quality_for(serial);
        let inner = IosSession::start(serial, fallback_name)?;
        let name = inner.name.clone();
        self.prefs.last_serial = Some(serial.to_string());
        let _ = self.prefs.save_session_state();
        self.emit(UiEvent::Connected {
            name: name.clone(),
            serial: serial.to_string(),
            platform: Platform::Ios,
        });
        self.emit(UiEvent::Quality {
            serial: serial.to_string(),
            selected: quality,
            actual: quality,
        });
        self.inputs
            .lock()
            .insert(serial.to_string(), inner.input_sender());
        let _ = self.pointer_for(serial);
        self.sessions.insert(
            serial.to_string(),
            LiveSession::Ios(IosLiveSession {
                serial: serial.to_string(),
                name,
                quality,
                inner,
                record_mode: None,
                record_started: None,
                last_frame: None,
                width: 0,
                height: 0,
                frames: 0,
                fps_tick: Instant::now(),
            }),
        );
        Ok(())
    }

    fn start_harmony_session(&mut self, serial: &str, fallback_name: String) -> Result<()> {
        self.emit_status(Some(serial.to_string()), "正在连接 HarmonyOS…");
        let hdc_path = match self.hdc.clone() {
            Some(p) => p,
            None => hdc::find_hdc(&self.prefs)?,
        };
        self.hdc = Some(hdc_path.clone());
        self.prefs = Prefs::load();
        if self.prefs.stay_awake_for(serial) {
            let _ = harmony::set_stay_awake(&hdc_path, serial, true);
        }
        harmony::wakeup(&hdc_path, serial);
        let selected_quality = self.prefs.quality_for(serial);
        let mut quality = selected_quality;
        let mut last_err = anyhow!("无法启动 HarmonyOS 投屏");
        loop {
            match HarmonySession::start(&hdc_path, serial, fallback_name.clone(), quality) {
                Ok(inner) => {
                    let name = inner.name.clone();
                    self.prefs.last_serial = Some(serial.to_string());
                    let _ = self.prefs.save_session_state();
                    self.emit(UiEvent::Connected {
                        name: name.clone(),
                        serial: serial.to_string(),
                        platform: Platform::Harmony,
                    });
                    self.emit(UiEvent::Quality {
                        serial: serial.to_string(),
                        selected: selected_quality,
                        actual: quality,
                    });
                    if quality != selected_quality {
                        self.emit_status(
                            Some(serial.to_string()),
                            format!("编码失败，已自动降到{}", quality.label()),
                        );
                    }
                    self.inputs
                        .lock()
                        .insert(serial.to_string(), inner.input_sender());
                    let _ = self.pointer_for(serial);
                    self.sessions.insert(
                        serial.to_string(),
                        LiveSession::Harmony(HarmonyLiveSession {
                            serial: serial.to_string(),
                            name,
                            quality,
                            inner,
                            decoder: Decoder::new(),
                            record_mode: None,
                            record_started: None,
                            last_frame: None,
                            width: 0,
                            height: 0,
                            frames: 0,
                            fps_tick: Instant::now(),
                            last_config: Vec::new(),
                            gop: Vec::new(),
                        }),
                    );
                    self.emit(UiEvent::StayAwake {
                        serial: serial.to_string(),
                        enabled: self.prefs.stay_awake_for(serial),
                    });
                    self.emit(UiEvent::DisplayPower {
                        serial: serial.to_string(),
                        on: true,
                    });
                    return Ok(());
                }
                Err(err) => {
                    last_err = err;
                    if let Some(lower) = quality.next_lower() {
                        quality = lower;
                        continue;
                    }
                    break;
                }
            }
        }
        if self.prefs.stay_awake_for(serial) {
            let _ = harmony::set_stay_awake(&hdc_path, serial, false);
        }
        Err(last_err)
    }

    fn connect_android_once(
        &mut self,
        adb_path: &PathBuf,
        serial: &str,
        fallback_name: String,
        quality: QualityPreset,
    ) -> Result<AndroidSession> {
        let scid: u32 = rand_scid();
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let port = listener.local_addr()?.port();
        let socket_name = format!("scrcpy_{scid:08x}");
        adb::run_adb(
            adb_path,
            Some(serial),
            &[
                "reverse",
                &format!("localabstract:{socket_name}"),
                &format!("tcp:{port}"),
            ],
        )?;

        let mut args = vec![
            "shell".to_string(),
            "CLASSPATH=/data/local/tmp/scrcpy-server.jar".to_string(),
            "app_process".to_string(),
            "/".to_string(),
            "com.genymobile.scrcpy.Server".to_string(),
            "5.2".to_string(),
            format!("scid={scid:08x}"),
            "log_level=info".to_string(),
            "audio=false".to_string(),
            "control=true".to_string(),
            "video=true".to_string(),
            "video_codec=h264".to_string(),
            format!("video_bit_rate={}", quality.bit_rate()),
            format!("max_fps={}", quality.max_fps()),
            format!("stay_awake={}", self.prefs.stay_awake_for(serial)),
            "power_on=true".to_string(),
            "clipboard_autosync=false".to_string(),
        ];
        if quality.max_size() > 0 {
            args.push(format!("max_size={}", quality.max_size()));
        }
        let mut child = Command::new(adb_path)
            .arg("-s")
            .arg(serial)
            .args(&args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .context("无法启动 scrcpy-server")?;
        drain_child_logs(&mut child);

        listener.set_nonblocking(true)?;
        let video = accept_timeout(&listener, Duration::from_secs(8)).inspect_err(|_| {
            let _ = child.kill();
        })?;
        let control = accept_timeout(&listener, Duration::from_secs(8)).inspect_err(|_| {
            let _ = child.kill();
        })?;
        video.set_nodelay(true)?;
        control.set_nodelay(true)?;
        video.set_read_timeout(Some(Duration::from_secs(5)))?;

        let mut video_reader = video;
        let name = match protocol::read_device_name(&mut video_reader) {
            Ok(name) if !name.is_empty() => name,
            _ => fallback_name,
        };
        let codec = protocol::read_codec_id(&mut video_reader).inspect_err(|_| {
            let _ = child.kill();
        })?;
        if codec != protocol::CODEC_H264 {
            let _ = child.kill();
            bail!("设备未输出 H.264");
        }
        let video = VideoStream::new(video_reader)?;

        let stop = Arc::new(AtomicBool::new(false));
        let stop_reader = stop.clone();
        let mut control_reader = control.try_clone()?;
        thread::spawn(move || {
            while !stop_reader.load(Ordering::Relaxed) {
                match control::drain_device_message(&mut control_reader) {
                    Ok(true) => {}
                    _ => break,
                }
            }
        });

        let (input_tx, input_rx) = mpsc::channel();
        let stop_writer = stop.clone();
        thread::spawn(move || control_writer_loop(control, input_rx, stop_writer));

        Ok(AndroidSession {
            serial: serial.to_string(),
            name,
            socket_name,
            quality,
            video,
            input_tx,
            child,
            stop,
            decoder: Decoder::new(),
            record_mode: None,
            record_started: None,
            last_frame: None,
            width: 0,
            height: 0,
            frames: 0,
            fps_tick: Instant::now(),
            last_config: Vec::new(),
            gop: Vec::new(),
            display_on: true,
        })
    }

    fn pump_video(&mut self) {
        let serials: Vec<String> = self.sessions.keys().cloned().collect();
        for serial in serials {
            match self.sessions.get(&serial).map(|s| s.platform()) {
                Some(Platform::Android) => self.pump_android_video(&serial),
                Some(Platform::Ios) => self.pump_ios_video(&serial),
                Some(Platform::Harmony) => self.pump_harmony_video(&serial),
                None => {}
            }
        }
    }

    fn pump_android_video(&mut self, serial: &str) {
        let mut disconnected = None;
        let mut frame_event = None;
        let mut fps_event = None;
        let mut record_error = None;
        let pointer = self.pointer_for(serial);
        if let Some(LiveSession::Android(session)) = self.sessions.get_mut(serial) {
            let bit_rate = session.quality.bit_rate();
            loop {
                match session.video.try_read_message() {
                    Ok(None) => break,
                    Ok(Some(VideoMessage::Session(meta))) => {
                        session.width = meta.width;
                        session.height = meta.height;
                        if let Some(RecordMode::Passthrough(rec)) = session.record_mode.as_mut() {
                            rec.set_config(&session.last_config, meta.width, meta.height);
                        }
                    }
                    Ok(Some(VideoMessage::Packet(packet))) => {
                        if packet.config {
                            session.last_config = packet.data.clone();
                            if let Err(err) = session.decoder.push_config(&packet.data) {
                                log::warn!("config decode: {err}");
                            }
                            if let Some(RecordMode::Passthrough(rec)) = session.record_mode.as_mut()
                            {
                                rec.set_config(&packet.data, session.width, session.height);
                            }
                        } else {
                            if packet.key_frame {
                                session.gop.clear();
                            }
                            session.gop.push(packet.clone());
                            if let Some(RecordMode::Passthrough(rec)) = session.record_mode.as_mut()
                            {
                                let pts_us = session
                                    .record_started
                                    .map(|started| started.elapsed().as_micros() as u64)
                                    .unwrap_or(packet.pts_us);
                                if let Err(err) =
                                    rec.push_packet(&packet.data, pts_us, packet.key_frame)
                                {
                                    record_error = Some(err.to_string());
                                }
                            }
                            match session.decoder.decode(&packet.data, packet.pts_us) {
                                Ok(()) => {
                                    if let Some(frame) = session.decoder.latest_slot().lock().take()
                                    {
                                        session.frames += 1;
                                        session.width = frame.width;
                                        session.height = frame.height;
                                        session.last_frame = Some(frame.clone());
                                        frame_event = Some(UiEvent::Frame {
                                            serial: serial.to_string(),
                                            buffer: frame.buffer,
                                            width: frame.width,
                                            height: frame.height,
                                        });
                                    }
                                }
                                Err(err) => log::warn!("decode: {err}"),
                            }
                        }
                    }
                    Err(err) => {
                        disconnected = Some(err.to_string());
                        break;
                    }
                }
            }
            if session.fps_tick.elapsed() >= Duration::from_secs(1) {
                fps_event = Some(UiEvent::Fps {
                    serial: serial.to_string(),
                    fps: session.frames as f32 / session.fps_tick.elapsed().as_secs_f32(),
                });
                session.frames = 0;
                session.fps_tick = Instant::now();
            }
            if frame_event.is_some()
                && matches!(session.record_mode, Some(RecordMode::Composited { .. }))
            {
                if let Err(err) =
                    encode_composited_frame_android(session, &pointer, bit_rate, false)
                {
                    record_error = Some(err.to_string());
                }
            }
        }
        self.finish_pump(serial, frame_event, fps_event, record_error, disconnected);
    }

    fn pump_ios_video(&mut self, serial: &str) {
        let mut disconnected = None;
        let mut frame_event = None;
        let mut fps_event = None;
        let mut record_error = None;
        let mut status = None;
        let mut error = None;
        let pointer = self.pointer_for(serial);
        if let Some(LiveSession::Ios(session)) = self.sessions.get_mut(serial) {
            let bit_rate = session.quality.bit_rate();
            while let Some(event) = session.inner.try_recv() {
                match event {
                    IosEvent::Frame(frame) => {
                        session.frames += 1;
                        session.width = frame.width;
                        session.height = frame.height;
                        session.last_frame = Some(frame.clone());
                        frame_event = Some(UiEvent::Frame {
                            serial: serial.to_string(),
                            buffer: frame.buffer,
                            width: frame.width,
                            height: frame.height,
                        });
                    }
                    IosEvent::Status(msg) => status = Some(msg),
                    IosEvent::Error(msg) => error = Some(msg),
                    IosEvent::Ended(msg) => disconnected = Some(msg),
                }
            }
            if session.fps_tick.elapsed() >= Duration::from_secs(1) {
                fps_event = Some(UiEvent::Fps {
                    serial: serial.to_string(),
                    fps: session.frames as f32 / session.fps_tick.elapsed().as_secs_f32(),
                });
                session.frames = 0;
                session.fps_tick = Instant::now();
            }
            if frame_event.is_some()
                && matches!(session.record_mode, Some(RecordMode::Composited { .. }))
            {
                if let Err(err) = encode_composited_frame_ios(session, &pointer, bit_rate, false) {
                    record_error = Some(err.to_string());
                }
            }
        }
        if let Some(msg) = status {
            self.emit_status(Some(serial.to_string()), msg);
        }
        if let Some(msg) = error {
            self.emit_error(Some(serial.to_string()), msg);
        }
        self.finish_pump(serial, frame_event, fps_event, record_error, disconnected);
    }

    fn pump_harmony_video(&mut self, serial: &str) {
        let mut disconnected = None;
        let mut frame_event = None;
        let mut fps_event = None;
        let mut record_error = None;
        let mut status = None;
        let mut error = None;
        let pointer = self.pointer_for(serial);
        if let Some(LiveSession::Harmony(session)) = self.sessions.get_mut(serial) {
            let bit_rate = session.quality.bit_rate();
            while let Some(event) = session.inner.try_recv() {
                match event {
                    HarmonyEvent::Packet(packet) => {
                        if packet.config {
                            session.last_config = packet.data.clone();
                            if let Err(err) = session.decoder.push_config(&packet.data) {
                                log::warn!("harmony config decode: {err}");
                            }
                            if let Some(RecordMode::Passthrough(rec)) = session.record_mode.as_mut()
                            {
                                rec.set_config(&packet.data, session.width, session.height);
                            }
                        } else {
                            if packet.key_frame {
                                session.gop.clear();
                            }
                            session.gop.push(packet.clone());
                            if let Some(RecordMode::Passthrough(rec)) = session.record_mode.as_mut()
                            {
                                let pts_us = session
                                    .record_started
                                    .map(|started| started.elapsed().as_micros() as u64)
                                    .unwrap_or(packet.pts_us);
                                if let Err(err) =
                                    rec.push_packet(&packet.data, pts_us, packet.key_frame)
                                {
                                    record_error = Some(err.to_string());
                                }
                            }
                            match session.decoder.decode(&packet.data, packet.pts_us) {
                                Ok(()) => {
                                    if let Some(frame) = session.decoder.latest_slot().lock().take()
                                    {
                                        session.frames += 1;
                                        session.width = frame.width;
                                        session.height = frame.height;
                                        session.last_frame = Some(frame.clone());
                                        frame_event = Some(UiEvent::Frame {
                                            serial: serial.to_string(),
                                            buffer: frame.buffer,
                                            width: frame.width,
                                            height: frame.height,
                                        });
                                    }
                                }
                                Err(err) => log::warn!("harmony decode: {err}"),
                            }
                        }
                    }
                    HarmonyEvent::Status(msg) => status = Some(msg),
                    HarmonyEvent::Error(msg) => {
                        error = Some(msg.clone());
                        disconnected = Some(msg);
                    }
                    HarmonyEvent::Ended(msg) => disconnected = Some(msg),
                }
            }
            if session.fps_tick.elapsed() >= Duration::from_secs(1) {
                fps_event = Some(UiEvent::Fps {
                    serial: serial.to_string(),
                    fps: session.frames as f32 / session.fps_tick.elapsed().as_secs_f32(),
                });
                session.frames = 0;
                session.fps_tick = Instant::now();
            }
            if frame_event.is_some()
                && matches!(session.record_mode, Some(RecordMode::Composited { .. }))
            {
                if let Err(err) =
                    encode_composited_frame_harmony(session, &pointer, bit_rate, false)
                {
                    record_error = Some(err.to_string());
                }
            }
        }
        if let Some(msg) = status {
            self.emit_status(Some(serial.to_string()), msg);
        }
        if let Some(msg) = error {
            self.emit_error(Some(serial.to_string()), msg);
        }
        self.finish_pump(serial, frame_event, fps_event, record_error, disconnected);
    }

    fn finish_pump(
        &mut self,
        serial: &str,
        frame_event: Option<UiEvent>,
        fps_event: Option<UiEvent>,
        record_error: Option<String>,
        disconnected: Option<String>,
    ) {
        if let Some(event) = frame_event {
            self.emit(event);
        }
        if let Some(event) = fps_event {
            self.emit(event);
        }
        if let Some(err) = record_error {
            self.finish_record(serial, false);
            self.emit_error(Some(serial.to_string()), format!("录屏写入失败: {err}"));
        }
        if let Some(err) = disconnected {
            log::warn!("video stream ended: {err}");
            self.stop_session(serial, "连接已断开");
        }
    }

    fn pump_composited_record_tick(&mut self) {
        let serials: Vec<String> = self.sessions.keys().cloned().collect();
        for serial in serials {
            let pointer = self.pointer_for(&serial);
            let mut record_error = None;
            if let Some(session) = self.sessions.get_mut(&serial) {
                let bit_rate = session.quality().bit_rate();
                let should_tick = match session.record_mode_mut().as_ref() {
                    Some(RecordMode::Composited {
                        last_encoded_at,
                        last_pointer_version,
                        ..
                    }) => {
                        last_encoded_at.elapsed() >= Duration::from_millis(33)
                            && (pointer.version() != *last_pointer_version
                                || pointer.is_animating(Instant::now()))
                    }
                    _ => false,
                };
                if should_tick {
                    if let Err(err) = encode_composited_frame(session, &pointer, bit_rate, false) {
                        record_error = Some(err.to_string());
                    }
                }
            }
            if let Some(err) = record_error {
                self.finish_record(&serial, false);
                self.emit_error(Some(serial), format!("录屏写入失败: {err}"));
            }
        }
    }

    fn emit_record_tick(&mut self) {
        if self.last_record_tick.elapsed() < Duration::from_millis(200) {
            return;
        }
        let mut ticks = Vec::new();
        for session in self.sessions.values() {
            if let Some(started) = session.record_started() {
                ticks.push((session.serial().to_string(), started.elapsed()));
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

    fn maybe_reconnect(&mut self) {
        let pending: Vec<String> = self
            .want_serials
            .iter()
            .filter(|serial| !self.sessions.contains_key(*serial))
            .cloned()
            .collect();
        if pending.is_empty() {
            return;
        }
        let mut devices = Vec::new();
        if let Ok(list) = self.list_android_devices() {
            devices.extend(list.iter().map(MirrorDevice::from_adb));
        }
        if let Ok(list) = ios::list_devices() {
            devices.extend(list);
        }
        if let Ok(list) = self.list_harmony_devices() {
            devices.extend(list);
        }
        for serial in pending {
            if devices.iter().any(|d| d.serial == serial && d.can_mirror()) {
                if let Err(err) = self.start_session(&serial) {
                    log::info!("reconnect pending: {err}");
                }
            }
        }
    }

    fn finish_record(&mut self, serial: &str, interrupted: bool) {
        let Some(session) = self.sessions.get_mut(serial) else {
            return;
        };
        let Some(mode) = session.record_mode_mut().take() else {
            return;
        };
        session.set_record_started(None);
        let finish_result = match mode {
            RecordMode::Passthrough(rec) => rec.finish(),
            RecordMode::Composited {
                mut recorder,
                mut encoder,
                width,
                height,
                ..
            } => {
                if let Some(encoder) = encoder.as_mut() {
                    match encoder.finish() {
                        Ok(frames) => {
                            if let Err(err) =
                                write_encoded_frames(&mut recorder, frames, width, height)
                            {
                                Err(err)
                            } else {
                                recorder.finish()
                            }
                        }
                        Err(err) => Err(err),
                    }
                } else {
                    recorder.finish()
                }
            }
        };
        match finish_result {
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
        let serials: Vec<String> = self.sessions.keys().cloned().collect();
        for serial in serials {
            self.stop_session(&serial, reason);
        }
    }

    fn stop_session(&mut self, serial: &str, reason: &str) {
        if reason != "正在切换清晰度" {
            self.replay_display_off.remove(serial);
        }
        if self.sessions.contains_key(serial) {
            self.finish_record(serial, true);
        }
        self.inputs.lock().remove(serial);
        if let Some(session) = self.sessions.remove(serial) {
            match session {
                LiveSession::Android(mut android) => {
                    android.stop.store(true, Ordering::Relaxed);
                    let _ = android.input_tx.send(InputEvent::DisplayPower(true));
                    drop(android.input_tx);
                    let _ = android.child.kill();
                    if let Some(adb) = self.adb.clone() {
                        let _ = adb::run_adb(
                            &adb,
                            Some(&android.serial),
                            &[
                                "reverse",
                                "--remove",
                                &format!("localabstract:{}", android.socket_name),
                            ],
                        );
                        self.restore_stay_awake(&adb, &android.serial);
                    }
                }
                LiveSession::Ios(mut ios) => {
                    ios.inner.stop();
                }
                LiveSession::Harmony(mut harmony) => {
                    harmony.inner.stop();
                    if let Some(hdc) = self.hdc.clone() {
                        let _ = harmony::set_stay_awake(&hdc, &harmony.serial, false);
                    }
                }
            }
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
        self.emit_status(
            Some(serial.to_string()),
            if enabled {
                "已开启永不熄屏"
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

fn is_touch_move(event: &InputEvent) -> bool {
    matches!(
        event,
        InputEvent::Touch {
            action: control::ACTION_MOVE,
            ..
        }
    )
}

fn coalesce_input_batch(batch: Vec<InputEvent>) -> Vec<InputEvent> {
    let mut out: Vec<InputEvent> = Vec::with_capacity(batch.len());
    for event in batch {
        if is_touch_move(&event) && out.last().is_some_and(is_touch_move) {
            out.pop();
        }
        out.push(event);
    }
    out
}

fn control_writer_loop(mut stream: TcpStream, rx: Receiver<InputEvent>, stop: Arc<AtomicBool>) {
    while !stop.load(Ordering::Relaxed) {
        let first = match rx.recv_timeout(Duration::from_millis(20)) {
            Ok(event) => event,
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        };
        let mut batch = vec![first];
        while let Ok(event) = rx.try_recv() {
            batch.push(event);
        }
        for event in coalesce_input_batch(batch) {
            for bytes in event.android_messages() {
                if let Err(err) = protocol::write_all(&mut stream, &bytes) {
                    log::warn!("control write failed: {err}");
                    return;
                }
            }
        }
    }
}

fn seed_recorder(rec: &mut Recorder, gop: &[VideoPacket]) {
    for (i, packet) in gop.iter().enumerate() {
        let _ = rec.push_packet(&packet.data, (i as u64) * 33_333, packet.key_frame);
    }
}

fn encode_composited_frame(
    session: &mut LiveSession,
    pointer: &SharedPointerState,
    bit_rate: u32,
    force_key: bool,
) -> Result<()> {
    match session {
        LiveSession::Android(android) => {
            encode_composited_frame_android(android, pointer, bit_rate, force_key)
        }
        LiveSession::Ios(ios) => encode_composited_frame_ios(ios, pointer, bit_rate, force_key),
        LiveSession::Harmony(harmony) => {
            encode_composited_frame_harmony(harmony, pointer, bit_rate, force_key)
        }
    }
}

fn encode_composited_frame_android(
    session: &mut AndroidSession,
    pointer: &SharedPointerState,
    bit_rate: u32,
    force_key: bool,
) -> Result<()> {
    encode_from_parts(
        session.last_frame.clone(),
        session.record_started,
        &mut session.record_mode,
        pointer,
        bit_rate,
        force_key,
    )
}

fn encode_composited_frame_ios(
    session: &mut IosLiveSession,
    pointer: &SharedPointerState,
    bit_rate: u32,
    force_key: bool,
) -> Result<()> {
    encode_from_parts(
        session.last_frame.clone(),
        session.record_started,
        &mut session.record_mode,
        pointer,
        bit_rate,
        force_key,
    )
}

fn encode_composited_frame_harmony(
    session: &mut HarmonyLiveSession,
    pointer: &SharedPointerState,
    bit_rate: u32,
    force_key: bool,
) -> Result<()> {
    encode_from_parts(
        session.last_frame.clone(),
        session.record_started,
        &mut session.record_mode,
        pointer,
        bit_rate,
        force_key,
    )
}

fn encode_from_parts(
    last_frame: Option<DecodedFrame>,
    record_started: Option<Instant>,
    record_mode: &mut Option<RecordMode>,
    pointer: &SharedPointerState,
    bit_rate: u32,
    force_key: bool,
) -> Result<()> {
    let Some(frame) = last_frame else {
        return Ok(());
    };
    let started = record_started.unwrap_or_else(Instant::now);
    let snapshot = pointer.snapshot(Instant::now());
    let pointer_version = pointer.version();

    let Some(RecordMode::Composited {
        recorder,
        encoder,
        width,
        height,
        last_pts_us,
        last_encoded_at,
        last_pointer_version,
        force_next_key,
    }) = record_mode.as_mut()
    else {
        return Ok(());
    };

    if *width == 0 || *height == 0 {
        *width = frame.width;
        *height = frame.height;
    }
    if frame.width != *width || frame.height != *height {
        log::warn!(
            "合成录屏跳过尺寸变化帧: {}x{} -> {}x{}",
            *width,
            *height,
            frame.width,
            frame.height
        );
        return Ok(());
    }

    if encoder.is_none() {
        *encoder = Some(VideoEncoder::new(*width, *height, bit_rate)?);
        recorder.set_sps_pps(Vec::new(), Vec::new(), *width, *height);
    }

    let composited = overlay::composite_crosshair_nv12(&frame.buffer.0, snapshot)?;
    let mut pts_us = started.elapsed().as_micros() as u64;
    if pts_us <= *last_pts_us {
        pts_us = last_pts_us.saturating_add(1);
    }
    let force = force_key || *force_next_key;
    let encoded = encoder
        .as_mut()
        .unwrap()
        .encode(&composited.0, pts_us, force)?;
    write_encoded_frames(recorder, encoded, *width, *height)?;
    *force_next_key = false;
    *last_pts_us = pts_us;
    *last_encoded_at = Instant::now();
    *last_pointer_version = pointer_version;
    Ok(())
}

fn write_encoded_frames(
    recorder: &mut Recorder,
    frames: Vec<crate::encoder::EncodedFrame>,
    width: u32,
    height: u32,
) -> Result<()> {
    for frame in frames {
        if let (Some(sps), Some(pps)) = (frame.sps, frame.pps) {
            recorder.set_sps_pps(sps, pps, width, height);
        }
        recorder.push_packet(&frame.data, frame.pts_us, frame.key)?;
    }
    Ok(())
}

fn drain_child_logs(child: &mut Child) {
    if let Some(stdout) = child.stdout.take() {
        thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                log::info!("server: {line}");
            }
        });
    }
    if let Some(stderr) = child.stderr.take() {
        thread::spawn(move || {
            for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                log::warn!("server: {line}");
            }
        });
    }
}

fn rand_scid() -> u32 {
    use std::time::{SystemTime, UNIX_EPOCH};
    let n = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos() as u32;
    n & 0x7fff_ffff
}

fn accept_timeout(listener: &TcpListener, timeout: Duration) -> Result<TcpStream> {
    let start = Instant::now();
    loop {
        match listener.accept() {
            Ok((stream, _)) => {
                stream.set_nonblocking(false)?;
                return Ok(stream);
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                if start.elapsed() > timeout {
                    bail!("等待设备连接超时");
                }
                thread::sleep(Duration::from_millis(30));
            }
            Err(e) => return Err(e.into()),
        }
    }
}
