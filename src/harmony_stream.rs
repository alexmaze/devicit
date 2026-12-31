use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU16, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use bytes::{Buf, BufMut, BytesMut};
use h2::client;
use http::{Method, Request};
use tokio::net::TcpStream;
use tokio::runtime::Runtime;
use tokio::sync::mpsc as tokio_mpsc;

use crate::h264;
use crate::harmony::{self, CaptureParams};
use crate::harmony_input::HarmonyInput;
use crate::hdc;
use crate::input::{InputEvent, InputSender};
use crate::protocol::VideoPacket;

pub enum HarmonyEvent {
    Packet(VideoPacket),
    Status(String),
    Error(String),
    Ended(String),
}

pub struct HarmonySession {
    pub name: String,
    events: Option<Receiver<HarmonyEvent>>,
    input_tx: Option<Sender<InputEvent>>,
    grpc_port: Arc<AtomicU16>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

pub type StatusCallback = Arc<dyn Fn(String) + Send + Sync>;

impl HarmonySession {
    #[allow(clippy::too_many_arguments)]
    pub fn start(
        hdc: &Path,
        serial: &str,
        fallback_name: String,
        quality: crate::prefs::QualityPreset,
        quality_switch: bool,
        is_network: bool,
        on_status: StatusCallback,
        cancel: Arc<AtomicBool>,
    ) -> Result<Self> {
        let (event_tx, event_rx) = mpsc::channel();
        let (input_tx, input_rx) = mpsc::channel();
        let (ready_tx, ready_rx) = mpsc::channel();
        let stop = cancel;
        let grpc_port = Arc::new(AtomicU16::new(0));
        let stop_thread = stop.clone();
        let port_thread = grpc_port.clone();
        let hdc_owned = hdc.to_path_buf();
        let serial_owned = serial.to_string();
        let thread = thread::spawn(move || {
            runtime().block_on(run_session(
                hdc_owned,
                serial_owned,
                fallback_name,
                quality,
                quality_switch,
                is_network,
                on_status,
                event_tx,
                input_rx,
                ready_tx,
                port_thread,
                stop_thread,
            ));
        });

        let deadline = Instant::now() + Duration::from_secs(if is_network { 55 } else { 40 });
        loop {
            if stop.load(Ordering::Relaxed) {
                drop(input_tx);
                bail!("已取消连接");
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                stop.store(true, Ordering::Relaxed);
                drop(input_tx);
                bail!("启动 HarmonyOS 投屏超时");
            }
            match ready_rx.recv_timeout(remaining.min(Duration::from_millis(100))) {
                Ok(Ok(name)) => {
                    return Ok(Self {
                        name,
                        events: Some(event_rx),
                        input_tx: Some(input_tx),
                        grpc_port,
                        stop,
                        thread: Some(thread),
                    });
                }
                Ok(Err(err)) => {
                    stop.store(true, Ordering::Relaxed);
                    drop(input_tx);
                    let _ = thread.join();
                    return Err(anyhow!(err));
                }
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => {
                    bail!("HarmonyOS 投屏线程已退出");
                }
            }
        }
    }

    pub fn send(&self, event: InputEvent) {
        if let Some(ref tx) = self.input_tx {
            let _ = tx.send(event);
        }
    }

    pub fn input_sender(&self) -> Option<InputSender> {
        self.input_tx.clone().map(InputSender::Std)
    }

    pub fn request_idr(&self) {
        let port = self.grpc_port.load(Ordering::Relaxed);
        if port != 0 {
            runtime().spawn(async move {
                let _ = request_idr(port).await;
            });
        }
    }

    #[allow(dead_code)]
    pub fn try_recv(&self) -> Option<HarmonyEvent> {
        self.events.as_ref().and_then(|rx| rx.try_recv().ok())
    }

    pub fn take_events(&mut self) -> Option<Receiver<HarmonyEvent>> {
        self.events.take()
    }

    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        self.input_tx.take();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for HarmonySession {
    fn drop(&mut self) {
        self.stop();
    }
}

fn runtime() -> &'static Runtime {
    use std::sync::OnceLock;
    static RT: OnceLock<Runtime> = OnceLock::new();
    RT.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .thread_name("devicit-harmony")
            .build()
            .expect("无法创建 HarmonyOS 运行时")
    })
}

struct Started {
    name: String,
    grpc_port: u16,
    uitest_port: u16,
    unix: bool,
    input: HarmonyInput,
}

#[allow(clippy::too_many_arguments)]
async fn run_session(
    hdc_path: PathBuf,
    serial: String,
    fallback_name: String,
    quality: crate::prefs::QualityPreset,
    quality_switch: bool,
    is_network: bool,
    on_status: StatusCallback,
    events: Sender<HarmonyEvent>,
    input_rx: Receiver<InputEvent>,
    ready_tx: Sender<Result<String, String>>,
    grpc_port_slot: Arc<AtomicU16>,
    stop: Arc<AtomicBool>,
) {
    match start_capture(
        &hdc_path,
        &serial,
        &fallback_name,
        quality,
        quality_switch,
        is_network,
        &on_status,
        &stop,
    )
    .await
    {
        Ok(started) => {
            if stop.load(Ordering::Relaxed) {
                cleanup(&hdc_path, &serial);
                let _ = ready_tx.send(Err("已取消连接".into()));
                return;
            }
            grpc_port_slot.store(started.grpc_port, Ordering::Relaxed);
            let _ = ready_tx.send(Ok(started.name.clone()));
            if let Err(err) = pump_session(started, events.clone(), input_rx, stop, &hdc_path, &serial)
                .await
            {
                let _ = events.send(HarmonyEvent::Ended(err.to_string()));
            } else {
                let _ = events.send(HarmonyEvent::Ended("连接已断开".into()));
            }
            grpc_port_slot.store(0, Ordering::Relaxed);
            cleanup(&hdc_path, &serial);
        }
        Err(err) => {
            cleanup(&hdc_path, &serial);
            let _ = ready_tx.send(Err(pretty_error(&err.to_string())));
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn start_capture(
    hdc_path: &Path,
    serial: &str,
    fallback_name: &str,
    quality: crate::prefs::QualityPreset,
    quality_switch: bool,
    is_network: bool,
    on_status: &StatusCallback,
    stop: &AtomicBool,
) -> Result<Started> {
    if stop.load(Ordering::Relaxed) {
        bail!("已取消连接");
    }
    on_status("正在准备 HarmonyOS 组件…".into());
    harmony::extract_assets()?;
    if !quality_switch {
        harmony::wakeup(hdc_path, serial);
    }
    let version = harmony::uitest_version(hdc_path, serial)?;
    if harmony::cmp_version(&version, "4.1.4.6") < 0 {
        bail!("系统 uitest {version} 过低，请升级 HarmonyOS NEXT");
    }
    if stop.load(Ordering::Relaxed) {
        bail!("已取消连接");
    }
    let unix = harmony::uses_unix_socket(&version);
    harmony::push_agent(hdc_path, serial, &version, is_network)?;
    on_status("正在启动 HarmonyOS 控制通道…".into());
    start_uitest(hdc_path, serial, stop).await?;
    let params = CaptureParams::from_quality(quality);
    let mut last_err = anyhow!("无法启动投屏扩展");
    for server in harmony::server_candidates_for(serial, &version) {
        if stop.load(Ordering::Relaxed) {
            bail!("已取消连接");
        }
        on_status("正在启动 HarmonyOS 投屏服务…".into());
        match start_with_server(
            hdc_path,
            serial,
            fallback_name,
            unix,
            is_network,
            params,
            server,
            stop,
        )
        .await {
            Ok(started) => {
                harmony::remember_working_server(serial, server);
                return Ok(started);
            }
            Err(err) => {
                if stop.load(Ordering::Relaxed) {
                    bail!("已取消连接");
                }
                log::warn!("harmony server {server} failed: {err}");
                last_err = err;
                let _ = hdc::shell(hdc_path, serial, "pidof uitest");
                stop_casting(hdc_path, serial);
            }
        }
    }
    harmony::invalidate_push_cache(serial);
    Err(last_err)
}

async fn start_uitest(hdc_path: &Path, serial: &str, stop: &AtomicBool) -> Result<()> {
    let _ = hdc::shell_args(hdc_path, serial, &["uitest", "start-daemon", "singleness"]);
    let deadline = Instant::now() + Duration::from_secs(6);
    let mut poll_ms = 50u64;
    while Instant::now() < deadline {
        if stop.load(Ordering::Relaxed) {
            bail!("已取消连接");
        }
        let out = hdc::shell(
            hdc_path,
            serial,
            "cat /proc/net/unix | grep uitest_socket",
        )
        .unwrap_or_default();
        if out.contains("uitest_socket") {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(poll_ms)).await;
        poll_ms = (poll_ms + 30).min(160);
    }
    bail!("无法启动 uitest 控制通道")
}

#[allow(clippy::too_many_arguments)]
async fn start_with_server(
    hdc_path: &Path,
    serial: &str,
    fallback_name: &str,
    unix: bool,
    is_network: bool,
    params: CaptureParams,
    server: &'static str,
    stop: &AtomicBool,
) -> Result<Started> {
    if stop.load(Ordering::Relaxed) {
        bail!("已取消连接");
    }
    harmony::push_server(hdc_path, serial, server, is_network)?;
    let args = params.daemon_args(unix);
    let mut daemon_args = vec![
        "/system/bin/uitest",
        "start-daemon",
        "singleness",
        "--extension-name",
        "libscreen_casting.z.so",
    ];
    let arg_parts: Vec<&str> = args.split_whitespace().collect();
    daemon_args.extend(arg_parts);
    let _ = hdc::shell_args(hdc_path, serial, &daemon_args);
    if unix {
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut ready = false;
        let mut poll_ms = 50u64;
        while Instant::now() < deadline {
            if stop.load(Ordering::Relaxed) {
                bail!("已取消连接");
            }
            let sockets = hdc::shell(
                hdc_path,
                serial,
                "cat /proc/net/unix | grep scrcpy_grpc_socket",
            )
            .unwrap_or_default();
            if sockets.contains("scrcpy_grpc_socket") {
                ready = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(poll_ms)).await;
            poll_ms = (poll_ms + 30).min(160);
        }
        if !ready {
            bail!("投屏扩展 {server} 未能启动");
        }
    } else {
        wait_for_socket(hdc_path, serial, unix).await?;
    }

    let grpc_port = free_port()?;
    let uitest_port = free_port()?;
    if unix {
        hdc::fport(
            hdc_path,
            serial,
            &format!("tcp:{grpc_port}"),
            harmony::GRPC_SOCKET,
        )?;
        hdc::fport(
            hdc_path,
            serial,
            &format!("tcp:{uitest_port}"),
            harmony::UITEST_SOCKET,
        )?;
    } else {
        hdc::fport(
            hdc_path,
            serial,
            &format!("tcp:{grpc_port}"),
            &format!("tcp:{}", harmony::TCP_GRPC_PORT),
        )?;
        hdc::fport(
            hdc_path,
            serial,
            &format!("tcp:{uitest_port}"),
            &format!("tcp:{}", harmony::TCP_UITEST_PORT),
        )?;
    }

    wait_for_tcp(grpc_port, is_network).await?;
    wait_for_tcp(uitest_port, is_network).await?;
    let screen = harmony::screen_size(hdc_path, serial);
    let input = HarmonyInput::connect(hdc_path, serial, uitest_port, screen)?;

    let name = if !fallback_name.is_empty() && fallback_name != "HarmonyOS 设备" {
        fallback_name.to_string()
    } else {
        hdc::param(hdc_path, serial, "const.product.name")
            .ok()
            .or_else(|| hdc::param(hdc_path, serial, "const.product.model").ok())
            .unwrap_or_else(|| fallback_name.to_string())
    };

    Ok(Started {
        name,
        grpc_port,
        uitest_port,
        unix,
        input,
    })
}

async fn pump_session(
    started: Started,
    events: Sender<HarmonyEvent>,
    input_rx: Receiver<InputEvent>,
    stop: Arc<AtomicBool>,
    hdc_path: &Path,
    serial: &str,
) -> Result<()> {
    let (packet_tx, mut packet_rx) = tokio_mpsc::unbounded_channel();
    let grpc_port = started.grpc_port;
    let stop_grpc = stop.clone();
    let grpc_events = events.clone();
    let grpc_task = tokio::spawn(async move {
        if let Err(err) = pull_h264(grpc_port, packet_tx, stop_grpc).await {
            log::warn!("harmony grpc: {err}");
            let _ = grpc_events.send(HarmonyEvent::Error(err.to_string()));
        }
    });

    let input_stop = stop.clone();
    let mut input = started.input;
    let input_thread = thread::Builder::new()
        .name("devicit-harmony-input".into())
        .spawn(move || {
            while !input_stop.load(Ordering::Relaxed) {
                let first = match input_rx.recv() {
                    Ok(event) => event,
                    Err(_) => break,
                };
                if input_stop.load(Ordering::Relaxed) {
                    break;
                }
                let mut batch = vec![first];
                while let Ok(event) = input_rx.try_recv() {
                    batch.push(event);
                }
                for event in coalesce_input_batch(batch) {
                    input.handle(event);
                }
            }
        })
        .expect("spawn harmony input thread");

    let deadline = Instant::now() + Duration::from_secs(12);
    let mut got_frame = false;
    let mut saw_config = false;
    harmony::wakeup(hdc_path, serial);
    let _ = hdc::shell(
        hdc_path,
        serial,
        "uitest uiInput click 10 10",
    );

    let mut check_interval = tokio::time::interval(Duration::from_millis(100));
    check_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    while !stop.load(Ordering::Relaxed) {
        tokio::select! {
            biased;
            packet = packet_rx.recv() => {
                match packet {
                    Some(data) => {
                        for packet in packets_from_annexb(&data, &mut saw_config) {
                            if !packet.config {
                                got_frame = true;
                            }
                            let _ = events.send(HarmonyEvent::Packet(packet));
                        }
                    }
                    None => break,
                }
            }
            _ = check_interval.tick() => {
                if !got_frame && Instant::now() > deadline {
                    let _ = request_idr(started.grpc_port).await;
                    if Instant::now() > deadline + Duration::from_secs(4) {
                        bail!("等待 HarmonyOS 画面超时。请点亮并解锁屏幕后重试");
                    }
                }
            }
        }
    }

    stop.store(true, Ordering::Relaxed);
    let _ = end_capture(started.grpc_port).await;
    grpc_task.abort();
    let _ = input_thread.join();
    let _ = started.uitest_port;
    let _ = started.unix;
    Ok(())
}

fn is_touch_move(event: &InputEvent) -> bool {
    matches!(
        event,
        InputEvent::Touch {
            action: crate::control::ACTION_MOVE,
            ..
        }
    )
}

fn coalesce_input_batch(batch: Vec<InputEvent>) -> Vec<InputEvent> {
    let mut out: Vec<InputEvent> = Vec::with_capacity(batch.len());
    for event in batch {
        if is_touch_move(&event) && out.last().is_some_and(is_touch_move) {
            out.pop();
            out.push(event);
            continue;
        }
        if let InputEvent::Scroll {
            x,
            y,
            width,
            height,
            h,
            v,
        } = event
        {
            if let Some(InputEvent::Scroll {
                x: lx,
                y: ly,
                width: lw,
                height: lh,
                h: lh_delta,
                v: lv_delta,
            }) = out.last_mut()
            {
                *lx = x;
                *ly = y;
                *lw = width;
                *lh = height;
                *lh_delta += h;
                *lv_delta += v;
                continue;
            }
        }
        out.push(event);
    }
    out
}

async fn pull_h264(
    port: u16,
    tx: tokio_mpsc::UnboundedSender<Vec<u8>>,
    stop: Arc<AtomicBool>,
) -> Result<()> {
    let tcp = TcpStream::connect(("127.0.0.1", port))
        .await
        .with_context(|| format!("无法连接投屏 gRPC 端口 {port}"))?;
    tcp.set_nodelay(true)?;
    let (client, connection) = client::handshake(tcp).await.context("gRPC HTTP/2 握手失败")?;
    tokio::spawn(async move {
        if let Err(err) = connection.await {
            log::warn!("harmony h2 connection: {err}");
        }
    });
    let mut client = client.ready().await.context("gRPC 客户端未就绪")?;
    let request = Request::builder()
        .method(Method::POST)
        .uri(format!("http://127.0.0.1:{port}/ScrcpyService/onStart"))
        .header("content-type", "application/grpc")
        .header("te", "trailers")
        .header("grpc-encoding", "identity")
        .body(())
        .unwrap();
    let (response, mut stream) = client.send_request(request, false)?;
    stream.send_data(grpc_frame(&[]), true)?;
    let response = response.await.context("onStart 无响应")?;
    if !response.status().is_success() {
        bail!("onStart HTTP {}", response.status());
    }
    let mut body = response.into_body();
    let mut buf = BytesMut::new();
    let mut messages = 0u32;
    while !stop.load(Ordering::Relaxed) {
        match body.data().await {
            Some(Ok(chunk)) => {
                let _ = body.flow_control().release_capacity(chunk.len());
                buf.extend_from_slice(&chunk);
                while let Some(message) = take_grpc_message(&mut buf)? {
                    messages += 1;
                    if let Some(data) = extract_h264(&message) {
                        if !data.is_empty() {
                            let _ = tx.send(data);
                        }
                    } else if messages <= 3 {
                        log::warn!("harmony grpc message {messages} 无法解析出 H.264");
                    }
                }
            }
            Some(Err(err)) => bail!("读取投屏流失败: {err}"),
            None => {
                let trailers = body.trailers().await.ok().flatten();
                bail!("投屏流结束 messages={messages} trailers={trailers:?}");
            }
        }
    }
    Ok(())
}

async fn request_idr(port: u16) -> Result<()> {
    unary_empty(port, "/ScrcpyService/onRequestIDRFrame").await
}

async fn end_capture(port: u16) -> Result<()> {
    unary_empty(port, "/ScrcpyService/onEnd").await
}

async fn unary_empty(port: u16, path: &str) -> Result<()> {
    let tcp = TcpStream::connect(("127.0.0.1", port)).await?;
    let (client, connection) = client::handshake(tcp).await?;
    tokio::spawn(async move {
        let _ = connection.await;
    });
    let mut client = client.ready().await?;
    let request = Request::builder()
        .method(Method::POST)
        .uri(format!("http://127.0.0.1:{port}{path}"))
        .header("content-type", "application/grpc")
        .header("te", "trailers")
        .body(())
        .unwrap();
    let (response, mut stream) = client.send_request(request, false)?;
    stream.send_data(grpc_frame(&[]), true)?;
    let response = response.await?;
    let mut body = response.into_body();
    while let Some(chunk) = body.data().await {
        let chunk = chunk?;
        let _ = body.flow_control().release_capacity(chunk.len());
    }
    Ok(())
}

fn grpc_frame(payload: &[u8]) -> bytes::Bytes {
    let mut buf = BytesMut::with_capacity(5 + payload.len());
    buf.put_u8(0);
    buf.put_u32(payload.len() as u32);
    buf.extend_from_slice(payload);
    buf.freeze()
}

fn take_grpc_message(buf: &mut BytesMut) -> Result<Option<Vec<u8>>> {
    if buf.len() < 5 {
        return Ok(None);
    }
    let len = u32::from_be_bytes([buf[1], buf[2], buf[3], buf[4]]) as usize;
    if buf.len() < 5 + len {
        return Ok(None);
    }
    buf.advance(5);
    Ok(Some(buf.split_to(len).to_vec()))
}

pub fn extract_h264(message: &[u8]) -> Option<Vec<u8>> {
    let reply = parse_reply(message).ok()?;
    reply.data_bytes.or(reply.payload_data)
}

#[derive(Default)]
struct ReplyMessage {
    data_bytes: Option<Vec<u8>>,
    payload_data: Option<Vec<u8>>,
}

fn parse_reply(buf: &[u8]) -> Result<ReplyMessage> {
    let mut i = 0;
    let mut reply = ReplyMessage::default();
    while i < buf.len() {
        let key = read_varint(buf, &mut i)?;
        let field = (key >> 3) as u32;
        let wire = (key & 7) as u8;
        match (field, wire) {
            (1, 2) => {
                let bytes = read_len_bytes(buf, &mut i)?;
                reply.data_bytes = Some(bytes);
            }
            (2, 0) => {
                let _ = read_varint(buf, &mut i)?;
            }
            (3, 2) => {
                let entry = read_len_bytes(buf, &mut i)?;
                if let Some((k, v)) = parse_map_entry(&entry)? {
                    if k == "data" {
                        reply.payload_data = v;
                    }
                }
            }
            _ => skip_field(buf, &mut i, wire)?,
        }
    }
    Ok(reply)
}

fn parse_map_entry(buf: &[u8]) -> Result<Option<(String, Option<Vec<u8>>)>> {
    let mut i = 0;
    let mut key = String::new();
    let mut value = None;
    while i < buf.len() {
        let tag = read_varint(buf, &mut i)?;
        let field = (tag >> 3) as u32;
        let wire = (tag & 7) as u8;
        match (field, wire) {
            (1, 2) => {
                key = String::from_utf8_lossy(&read_len_bytes(buf, &mut i)?).into_owned();
            }
            (2, 2) => {
                value = parse_param_bytes(&read_len_bytes(buf, &mut i)?)?;
            }
            _ => skip_field(buf, &mut i, wire)?,
        }
    }
    if key.is_empty() {
        Ok(None)
    } else {
        Ok(Some((key, value)))
    }
}

fn parse_param_bytes(buf: &[u8]) -> Result<Option<Vec<u8>>> {
    let mut i = 0;
    let mut bytes = None;
    while i < buf.len() {
        let tag = read_varint(buf, &mut i)?;
        let field = (tag >> 3) as u32;
        let wire = (tag & 7) as u8;
        match (field, wire) {
            (5, 2) => bytes = Some(read_len_bytes(buf, &mut i)?),
            (3, 2) => {
                let text = read_len_bytes(buf, &mut i)?;
                if bytes.is_none() {
                    bytes = Some(text);
                }
            }
            _ => skip_field(buf, &mut i, wire)?,
        }
    }
    Ok(bytes)
}

fn read_varint(buf: &[u8], i: &mut usize) -> Result<u64> {
    let mut shift = 0;
    let mut out = 0u64;
    loop {
        if *i >= buf.len() {
            bail!("protobuf varint 截断");
        }
        let b = buf[*i];
        *i += 1;
        out |= u64::from(b & 0x7f) << shift;
        if b & 0x80 == 0 {
            return Ok(out);
        }
        shift += 7;
        if shift > 63 {
            bail!("protobuf varint 过长");
        }
    }
}

fn read_len_bytes(buf: &[u8], i: &mut usize) -> Result<Vec<u8>> {
    let len = read_varint(buf, i)? as usize;
    if *i + len > buf.len() {
        bail!("protobuf 长度字段截断");
    }
    let out = buf[*i..*i + len].to_vec();
    *i += len;
    Ok(out)
}

fn skip_field(buf: &[u8], i: &mut usize, wire: u8) -> Result<()> {
    match wire {
        0 => {
            let _ = read_varint(buf, i)?;
        }
        1 => {
            if *i + 8 > buf.len() {
                bail!("protobuf 固定64位截断");
            }
            *i += 8;
        }
        2 => {
            let _ = read_len_bytes(buf, i)?;
        }
        5 => {
            if *i + 4 > buf.len() {
                bail!("protobuf 固定32位截断");
            }
            *i += 4;
        }
        _ => bail!("不支持的 protobuf wire type {wire}"),
    }
    Ok(())
}

fn packets_from_annexb(data: &[u8], saw_config: &mut bool) -> Vec<VideoPacket> {
    let mut packets = Vec::with_capacity(2);
    let nals = h264::split_nals(data);
    let mut has_config = false;
    let mut key = false;
    let mut has_slice = false;
    for nal in nals {
        match h264::nal_type(nal) {
            7 | 8 => has_config = true,
            5 => {
                key = true;
                has_slice = true;
            }
            1 => has_slice = true,
            _ => {}
        }
    }
    if has_config {
        packets.push(VideoPacket {
            config: true,
            key_frame: false,
            pts_us: 0,
            data: data.to_vec(),
        });
        *saw_config = true;
    }
    if has_slice || (!*saw_config && !data.is_empty()) {
        packets.push(VideoPacket {
            config: false,
            key_frame: key,
            pts_us: 0,
            data: data.to_vec(),
        });
    }
    packets
}

async fn wait_for_socket(hdc_path: &Path, serial: &str, unix: bool) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(8);
    while Instant::now() < deadline {
        let out = if unix {
            hdc::shell(
                hdc_path,
                serial,
                "cat /proc/net/unix | grep -E 'scrcpy_grpc_socket|uitest_socket'",
            )
            .unwrap_or_default()
        } else {
            hdc::shell(hdc_path, serial, "netstat -an | grep -E '5000|8012'").unwrap_or_default()
        };
        if unix && out.contains("scrcpy_grpc_socket") {
            return Ok(());
        }
        if !unix && (out.contains("5000") || out.contains("8012")) {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    // Some devices hide unix sockets from shell; continue and let fport fail later.
    Ok(())
}

async fn wait_for_tcp(port: u16, is_network: bool) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(if is_network { 10 } else { 6 });
    let mut poll_ms = 40u64;
    while Instant::now() < deadline {
        if TcpStream::connect(("127.0.0.1", port)).await.is_ok() {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(poll_ms)).await;
        poll_ms = (poll_ms + 30).min(120);
    }
    bail!("本地转发端口 {port} 未就绪")
}

fn free_port() -> Result<u16> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    Ok(listener.local_addr()?.port())
}

fn stop_casting(hdc_path: &Path, serial: &str) {
    let _ = hdc::shell_timeout(
        hdc_path,
        serial,
        "ps -ef | grep 'extension-name libscreen_casting' | grep -v grep | awk '{print $2}' | xargs kill -9",
        Duration::from_secs(2),
    );
}

fn cleanup(hdc_path: &Path, serial: &str) {
    let _ = hdc::shell_timeout(
        hdc_path,
        serial,
        "pidof uitest | xargs kill -9",
        Duration::from_secs(2),
    );
    if let Ok(list) = hdc::run_hdc_timeout(
        hdc_path,
        Some(serial),
        &["fport", "ls"],
        Duration::from_secs(2),
    ) {
        for line in list.lines() {
            let line = line.trim();
            if line.is_empty() || line.eq_ignore_ascii_case("[empty]") {
                continue;
            }
            if line.contains("scrcpy_grpc_socket")
                || line.contains("uitest_socket")
                || line.contains("tcp:5000")
                || line.contains("tcp:8012")
            {
                let parts: Vec<&str> = line.split_whitespace().collect();
                if parts.len() >= 3 {
                    let _ = hdc::fport_rm(hdc_path, serial, parts[1], parts[2]);
                }
            }
        }
    }
}

fn pretty_error(message: &str) -> String {
    if message.contains("unauthorized") || message.contains("Unauthorized") {
        "请在手机上信任此电脑并开启 USB 调试".into()
    } else {
        message.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore]
    fn live_harmony_session_gets_packets() {
        let hdc = crate::hdc::find_hdc(&crate::prefs::Prefs::default()).unwrap();
        let serial = "7GK0226804002234";
        let mut session = HarmonySession::start(
            &hdc,
            serial,
            "HarmonyOS".into(),
            crate::prefs::QualityPreset::Balanced,
            false,
            false,
            Arc::new(|_| {}),
            Arc::new(AtomicBool::new(false)),
        )
        .expect("start");
        let mut decoder = crate::decoder::Decoder::new();
        let deadline = Instant::now() + Duration::from_secs(8);
        let mut packets = 0;
        let mut frames = 0;
        while Instant::now() < deadline {
            match session.try_recv() {
                Some(HarmonyEvent::Packet(packet)) => {
                    packets += 1;
                    if packet.config {
                        let _ = decoder.push_config(&packet.data);
                    } else {
                        let _ = decoder.decode(&packet.data, packet.pts_us);
                        if decoder.latest_slot().lock().take().is_some() {
                            frames += 1;
                        }
                    }
                    if packets >= 3 && frames >= 1 {
                        break;
                    }
                }
                Some(HarmonyEvent::Error(msg) | HarmonyEvent::Ended(msg)) => {
                    panic!("session ended: {msg}");
                }
                Some(HarmonyEvent::Status(_)) | None => {
                    thread::sleep(Duration::from_millis(20));
                }
            }
        }
        session.send(crate::input::InputEvent::KeyClick(
            crate::control::KEYCODE_HOME,
        ));
        thread::sleep(Duration::from_millis(400));
        session.stop();
        assert!(packets >= 3, "got {packets} packets");
        assert!(frames >= 1, "decoded {frames} frames from {packets} packets");
    }

    #[test]
    fn parses_payload_bytes_map() {
        // field 3 map entry: key "data", value ParamValue.val_bytes = [0,0,0,1,9]
        let mut param = Vec::new();
        param.push((5 << 3) | 2);
        param.push(5);
        param.extend_from_slice(&[0, 0, 0, 1, 9]);
        let mut entry = Vec::new();
        entry.push((1 << 3) | 2);
        entry.push(4);
        entry.extend_from_slice(b"data");
        entry.push((2 << 3) | 2);
        entry.push(param.len() as u8);
        entry.extend_from_slice(&param);
        let mut msg = Vec::new();
        msg.push((3 << 3) | 2);
        msg.push(entry.len() as u8);
        msg.extend_from_slice(&entry);
        assert_eq!(extract_h264(&msg).unwrap(), vec![0, 0, 0, 1, 9]);
    }
}
