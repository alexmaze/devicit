use std::io::{BufRead, BufReader};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, SyncSender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use parking_lot::Mutex;

use crate::adb;
use crate::control;
use crate::decoder::Decoder;
use crate::input::InputEvent;
use crate::prefs::QualityPreset;
use crate::protocol::{self, VideoMessage, VideoStream};

use super::record::{PassthroughSeed, RecordHandle, RecordTap};
use super::telemetry::FrameTelemetry;
use super::{FrameMailbox, UiEvent, WorkerMsg};

pub(super) struct AndroidSession {
    pub serial: String,
    pub name: String,
    pub socket_name: String,
    pub quality: QualityPreset,
    pub input_tx: Sender<InputEvent>,
    pub child: Child,
    pub stop: Arc<AtomicBool>,
    pub video_shutdown: Option<TcpStream>,
    pub video_thread: Option<JoinHandle<()>>,
    pub record_tap: Arc<Mutex<Option<RecordTap>>>,
    pub record_handle: Option<RecordHandle>,
    pub seed: Arc<Mutex<PassthroughSeed>>,
    pub display_on: bool,
}

#[allow(clippy::too_many_arguments)]
pub(super) fn connect_android_once(
    adb_path: &Path,
    serial: &str,
    fallback_name: String,
    quality: QualityPreset,
    stay_awake: bool,
    mailbox: FrameMailbox,
    events: Arc<Mutex<Vec<UiEvent>>>,
    wake_tx: SyncSender<()>,
    worker_tx: Sender<WorkerMsg>,
    cancel: &AtomicBool,
) -> Result<AndroidSession> {
    if cancel.load(Ordering::Relaxed) {
        bail!("已取消连接");
    }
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
    if cancel.load(Ordering::Relaxed) {
        let _ = adb::run_adb(
            adb_path,
            Some(serial),
            &["reverse", "--remove", &format!("localabstract:{socket_name}")],
        );
        bail!("已取消连接");
    }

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
        format!("stay_awake={stay_awake}"),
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
    let cleanup_reverse = || {
        let _ = adb::run_adb(
            adb_path,
            Some(serial),
            &["reverse", "--remove", &format!("localabstract:{socket_name}")],
        );
    };
    let video = accept_timeout(&listener, Duration::from_secs(8), cancel).inspect_err(|_| {
        let _ = child.kill();
        let _ = child.wait();
        cleanup_reverse();
    })?;
    let control = accept_timeout(&listener, Duration::from_secs(8), cancel).inspect_err(|_| {
        let _ = child.kill();
        let _ = child.wait();
        cleanup_reverse();
    })?;
    video.set_nodelay(true)?;
    control.set_nodelay(true)?;
    video.set_read_timeout(Some(Duration::from_secs(5)))?;

    let mut video_reader = video;
    let stream_name = protocol::read_device_name(&mut video_reader).ok();
    let cached_friendly = adb::cached_friendly_name(serial);
    let name = adb::choose_session_name(
        cached_friendly.as_deref(),
        &fallback_name,
        stream_name.as_deref(),
        serial,
    );
    let codec = protocol::read_codec_id(&mut video_reader).inspect_err(|_| {
        let _ = child.kill();
        let _ = child.wait();
    })?;
    if codec != protocol::CODEC_H264 {
        let _ = child.kill();
        let _ = child.wait();
        bail!("设备未输出 H.264");
    }
    let video = VideoStream::new(video_reader)?;
    let video_shutdown = video.try_clone_shutdown().ok();

    let stop = Arc::new(AtomicBool::new(false));
    let stop_reader = stop.clone();
    let mut control_reader = control.try_clone()?;
    thread::Builder::new()
        .name(format!("devicit-and-cr-{serial}"))
        .spawn(move || {
            while !stop_reader.load(Ordering::Relaxed) {
                match control::drain_device_message(&mut control_reader) {
                    Ok(true) => {}
                    _ => break,
                }
            }
        })
        .ok();

    let (input_tx, input_rx) = mpsc::channel();
    let stop_writer = stop.clone();
    thread::Builder::new()
        .name(format!("devicit-and-cw-{serial}"))
        .spawn(move || control_writer_loop(control, input_rx, stop_writer))
        .ok();

    mailbox.clear();
    let record_tap: Arc<Mutex<Option<RecordTap>>> = Arc::new(Mutex::new(None));
    let seed = Arc::new(Mutex::new(PassthroughSeed::default()));
    let video_thread = spawn_android_decode_thread(
        serial.to_string(),
        video,
        stop.clone(),
        mailbox,
        record_tap.clone(),
        seed.clone(),
        events,
        wake_tx,
        worker_tx,
    );

    Ok(AndroidSession {
        serial: serial.to_string(),
        name,
        socket_name,
        quality,
        input_tx,
        child,
        stop,
        video_shutdown,
        video_thread: Some(video_thread),
        record_tap,
        record_handle: None,
        seed,
        display_on: true,
    })
}

#[allow(clippy::too_many_arguments)]
fn spawn_android_decode_thread(
    serial: String,
    mut video: VideoStream,
    stop: Arc<AtomicBool>,
    mailbox: FrameMailbox,
    record_tap: Arc<Mutex<Option<RecordTap>>>,
    seed: Arc<Mutex<PassthroughSeed>>,
    events: Arc<Mutex<Vec<UiEvent>>>,
    wake_tx: SyncSender<()>,
    worker_tx: Sender<WorkerMsg>,
) -> JoinHandle<()> {
    thread::Builder::new()
        .name(format!("devicit-and-vid-{serial}"))
        .spawn(move || {
            let cb_serial = serial.clone();
            let cb_mailbox = mailbox.clone();
            let cb_tap = record_tap.clone();
            let cb_seed = seed.clone();
            let cb_events = events.clone();
            let cb_wake = wake_tx.clone();
            let telemetry = Arc::new(Mutex::new(FrameTelemetry::new(
                serial.clone(),
                "android",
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

            while !stop.load(Ordering::Relaxed) {
                match video.read_message_blocking() {
                    Ok(None) => continue,
                    Ok(Some(VideoMessage::Session(meta))) => {
                        let mut s = seed.lock();
                        s.set_size(meta.width, meta.height);
                        if let Some(tap) = record_tap.lock().as_ref() {
                            tap.send_config(&s.last_config, meta.width, meta.height);
                        }
                    }
                    Ok(Some(VideoMessage::Packet(packet))) => {
                        if packet.config {
                            let (w, h) = {
                                let mut s = seed.lock();
                                s.set_config(&packet.data);
                                (s.width, s.height)
                            };
                            if let Err(err) = decoder.push_config(&packet.data) {
                                log::warn!("config decode: {err}");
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
                                log::warn!("decode: {err}");
                            }
                        }
                    }
                    Err(err) => {
                        if !stop.load(Ordering::Relaxed) {
                            let _ = worker_tx.send(WorkerMsg::SessionEnded {
                                serial: serial.clone(),
                                reason: err.to_string(),
                            });
                        }
                        break;
                    }
                }
            }
            drop(decoder);
        })
        .expect("spawn android video thread")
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
        let first = match rx.recv() {
            Ok(event) => event,
            Err(_) => break,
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

fn accept_timeout(
    listener: &TcpListener,
    timeout: Duration,
    cancel: &AtomicBool,
) -> Result<TcpStream> {
    let start = Instant::now();
    loop {
        if cancel.load(Ordering::Relaxed) {
            bail!("已取消连接");
        }
        match listener.accept() {
            Ok((stream, _)) => {
                stream.set_nonblocking(false)?;
                return Ok(stream);
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                if start.elapsed() > timeout {
                    bail!("等待设备连接超时");
                }
                thread::sleep(Duration::from_millis(5));
            }
            Err(e) => return Err(e.into()),
        }
    }
}
