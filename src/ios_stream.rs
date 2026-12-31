use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use idevice::core_device::hid::IndigoHidClient;
use idevice::core_device::{
    CallInfoBlob, DisplayServiceClient, HevcDepacketizer, ReportBlock, RtpPacket, SenderReport,
    build_frame_ack, build_liveness, build_rctl, build_screen_audio_offer, build_screen_video_offer,
    build_start_audio_parameters, build_start_video_parameters, is_rtcp,
};
use idevice::core_device_proxy::CoreDeviceProxy;
use idevice::cryptexd::{Cryptex1Assets, install_ddi};
use idevice::rsd::RsdHandshake;
use idevice::tcp::handle::AdapterHandle;
use idevice::{IdeviceService, RsdService};
use tokio::sync::mpsc as tokio_mpsc;

use crate::control;
use crate::decoder::{DecodedFrame, HevcDecoder};
use crate::h264;
use crate::h265;
use crate::input::{InputEvent, InputSender};
use crate::ios::{self, ddi_restore_dir, has_display_service, usb_provider};
use crate::ios_hid::IosHid;

const CLIENT_SUPPORTED_FEATURES: u64 = 140;

pub type FrameCallback = Arc<dyn Fn(DecodedFrame, Duration) + Send + Sync>;
pub type EventCallback = Arc<dyn Fn(IosEvent) + Send + Sync>;

pub enum IosEvent {
    Status(String),
    Error(String),
    Ended(String),
}

pub struct IosSession {
    pub name: String,
    input_tx: Option<tokio_mpsc::UnboundedSender<InputEvent>>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl IosSession {
    pub fn start(
        udid: &str,
        fallback_name: String,
        on_frame: FrameCallback,
        on_event: EventCallback,
        cancel: Arc<AtomicBool>,
    ) -> Result<Self> {
        let (input_tx, input_rx) = tokio_mpsc::unbounded_channel();
        let (ready_tx, ready_rx) = mpsc::channel();
        let stop = cancel;
        let stop_thread = stop.clone();
        let udid_owned = udid.to_string();
        let thread = thread::Builder::new()
            .name(format!("devicit-ios-vid-{udid}"))
            .spawn(move || {
                ios::runtime().block_on(run_session(
                    udid_owned,
                    fallback_name,
                    on_frame,
                    on_event,
                    input_rx,
                    ready_tx,
                    stop_thread,
                ));
            })
            .context("无法启动 iOS 投屏线程")?;

        let deadline = Instant::now() + Duration::from_secs(45);
        loop {
            if stop.load(Ordering::Relaxed) {
                drop(input_tx);
                bail!("已取消连接");
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                stop.store(true, Ordering::Relaxed);
                drop(input_tx);
                bail!("启动 iOS 投屏超时");
            }
            match ready_rx.recv_timeout(remaining.min(Duration::from_millis(100))) {
                Ok(Ok(name)) => {
                    return Ok(Self {
                        name,
                        input_tx: Some(input_tx),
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
                    bail!("iOS 投屏线程已退出");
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
        self.input_tx.clone().map(InputSender::Tokio)
    }

    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        self.input_tx.take();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for IosSession {
    fn drop(&mut self) {
        self.stop();
    }
}

async fn run_session(
    udid: String,
    fallback_name: String,
    on_frame: FrameCallback,
    on_event: EventCallback,
    input_rx: tokio_mpsc::UnboundedReceiver<InputEvent>,
    ready_tx: Sender<Result<String, String>>,
    stop: Arc<AtomicBool>,
) {
    match start_media(&udid, &fallback_name, &on_event, &stop).await {
        Ok(started) => {
            if stop.load(Ordering::Relaxed) {
                let mut display = started.display;
                let _ = display.stop_media_stream().await;
                let _ = ready_tx.send(Err("已取消连接".into()));
                return;
            }
            let _ = ready_tx.send(Ok(started.name.clone()));
            if let Err(err) =
                pump_session(started, on_frame, on_event.clone(), input_rx, stop).await
            {
                on_event(IosEvent::Ended(err.to_string()));
            } else {
                on_event(IosEvent::Ended("连接已断开".into()));
            }
        }
        Err(err) => {
            let _ = ready_tx.send(Err(pretty_ios_error(&err.to_string())));
        }
    }
}

struct StartedSession {
    name: String,
    adapter: AdapterHandle,
    handshake: RsdHandshake,
    display: DisplayServiceClient<Box<dyn idevice::ReadWrite>>,
    video_udp: idevice::tcp::handle::UdpSocketHandle,
    audio_udp: idevice::tcp::handle::UdpSocketHandle,
    our_ssrc: u32,
}

async fn start_media(
    udid: &str,
    fallback_name: &str,
    on_event: &EventCallback,
    stop: &AtomicBool,
) -> Result<StartedSession> {
    if stop.load(Ordering::Relaxed) {
        bail!("已取消连接");
    }
    on_event(IosEvent::Status("正在建立 iPhone 隧道…".into()));
    let provider = usb_provider(udid).await?;
    let mut started = connect_tunnel(&provider).await?;
    if stop.load(Ordering::Relaxed) {
        bail!("已取消连接");
    }
    if !has_display_service(&started.handshake) {
        log::info!("iOS displayservice missing, mounting DDI");
        on_event(IosEvent::Status("正在挂载开发者镜像（首次较慢）…".into()));
        mount_ddi(&mut started.adapter, &mut started.handshake).await?;
        if stop.load(Ordering::Relaxed) {
            bail!("已取消连接");
        }
        on_event(IosEvent::Status("正在重新连接 iPhone 隧道…".into()));
        started = connect_tunnel(&provider).await?;
        if !has_display_service(&started.handshake) {
            bail!("已挂载开发者镜像，但仍找不到屏幕流服务。请解锁手机并确认开发者模式已开启。");
        }
    }

    if stop.load(Ordering::Relaxed) {
        bail!("已取消连接");
    }
    on_event(IosEvent::Status("正在启动 iPhone 画面流…".into()));
    let mut display = DisplayServiceClient::connect_rsd(&mut started.adapter, &mut started.handshake)
        .await
        .map_err(|err| anyhow!("无法连接屏幕流服务: {err}"))?;

    let audio_udp = started
        .adapter
        .bind_udp(0)
        .await
        .context("无法绑定音频端口")?;
    let video_udp = started
        .adapter
        .bind_udp(0)
        .await
        .context("无法绑定视频端口")?;
    let receiver_ip = started.adapter.host_ip().to_string();
    let sender_ip = started.adapter.peer_ip().to_string();
    let call_info = CallInfoBlob {
        call_id: 0,
        client_version: 1,
        device_type: "Mac17,7".into(),
        framework_version: "2205.3.1".into(),
        os_version: "25F71".into(),
        device_name: None,
        audio_device_uid: None,
    };
    let client_session_id = uuid::Uuid::new_v4();

    let audio_call_id = uuid::Uuid::new_v4().to_string().to_uppercase();
    let audio_offer = build_screen_audio_offer(&audio_call_id, &call_info)
        .map_err(|err| anyhow!("无法构造音频协商: {err}"))?;
    let audio_params = build_start_audio_parameters(
        &receiver_ip,
        audio_udp.local_port(),
        &sender_ip,
        50000,
        audio_offer,
        CLIENT_SUPPORTED_FEATURES,
        client_session_id,
    );
    display
        .start_media_stream(audio_params)
        .await
        .map_err(|err| anyhow!(pretty_ios_error(&format!("无法启动音频流: {err}"))))?;

    let call_id = uuid::Uuid::new_v4().to_string().to_uppercase();
    let our_ssrc = uuid::Uuid::new_v4().as_u128() as u32;
    let offer = build_screen_video_offer(&call_id, &call_info, our_ssrc)
        .map_err(|err| anyhow!("无法构造视频协商: {err}"))?;
    let params = build_start_video_parameters(
        &receiver_ip,
        video_udp.local_port(),
        &sender_ip,
        50001,
        offer,
        CLIENT_SUPPORTED_FEATURES,
        1,
        client_session_id,
    );
    display
        .start_media_stream(params)
        .await
        .map_err(|err| anyhow!(pretty_ios_error(&format!("无法启动视频流: {err}"))))?;

    Ok(StartedSession {
        name: fallback_name.to_string(),
        adapter: started.adapter,
        handshake: started.handshake,
        display,
        video_udp,
        audio_udp,
        our_ssrc,
    })
}

struct Tunnel {
    adapter: AdapterHandle,
    handshake: RsdHandshake,
}

async fn connect_tunnel(provider: &idevice::provider::UsbmuxdProvider) -> Result<Tunnel> {
    let proxy = CoreDeviceProxy::connect(provider)
        .await
        .map_err(|err| anyhow!("无法建立 CoreDevice 隧道: {err}"))?;
    let rsd_port = proxy.tunnel_info().server_rsd_port;
    let adapter = proxy
        .create_software_tunnel()
        .map_err(|err| anyhow!("无法创建软件隧道: {err}"))?;
    let mut adapter = adapter.to_async_handle();
    let stream = adapter
        .connect(rsd_port)
        .await
        .map_err(|err| anyhow!("无法连接 RSD: {err}"))?;
    let handshake = RsdHandshake::new(stream)
        .await
        .map_err(|err| anyhow!("RSD 握手失败: {err}"))?;
    Ok(Tunnel { adapter, handshake })
}

async fn mount_ddi(adapter: &mut AdapterHandle, handshake: &mut RsdHandshake) -> Result<()> {
    let restore = ddi_restore_dir()?;
    let assets = Cryptex1Assets::load(&restore)
        .await
        .map_err(|err| anyhow!("无法读取 Developer Disk Image: {err}"))?;
    install_ddi(adapter, handshake, &assets)
        .await
        .map_err(|err| anyhow!("无法挂载 Developer Disk Image: {err}"))?;
    Ok(())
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

fn coalesce_ios_inputs(batch: Vec<InputEvent>) -> Vec<InputEvent> {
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

async fn connect_hid_delayed(
    mut adapter: AdapterHandle,
    mut handshake: RsdHandshake,
    stop: Arc<AtomicBool>,
) -> (
    AdapterHandle,
    RsdHandshake,
    Result<IndigoHidClient<Box<dyn idevice::ReadWrite>>, String>,
) {
    tokio::time::sleep(Duration::from_millis(300)).await;
    let mut last_err = String::new();
    for attempt in 0..2 {
        if stop.load(Ordering::Relaxed) {
            return (adapter, handshake, Err("已取消连接".into()));
        }
        match IndigoHidClient::connect_rsd(&mut adapter, &mut handshake).await {
            Ok(client) => return (adapter, handshake, Ok(client)),
            Err(err) => {
                last_err = format!("无法连接 HID 控制: {err}");
                if attempt == 0 {
                    tokio::time::sleep(Duration::from_millis(300)).await;
                }
            }
        }
    }
    (adapter, handshake, Err(last_err))
}

async fn pump_session(
    mut started: StartedSession,
    on_frame: FrameCallback,
    on_event: EventCallback,
    hid_rx: tokio_mpsc::UnboundedReceiver<InputEvent>,
    stop: Arc<AtomicBool>,
) -> Result<()> {
    // Share latest frame dimensions with the independent HID task so HID sleeps never block video UDP.
    let frame_size = Arc::new(AtomicU64::new(0));
    let decoded_frames = Arc::new(AtomicU32::new(0));

    // Connect HID concurrently with video UDP reception so the 300ms+ HID delay never stalls the first frame.
    let mut hid_connect = Some(Box::pin(connect_hid_delayed(
        started.adapter,
        started.handshake,
        stop.clone(),
    )));
    let mut kept_tunnel: Option<(AdapterHandle, RsdHandshake)> = None;
    let mut pending_hid_rx = Some(hid_rx);
    let mut hid_task: Option<tokio::task::JoinHandle<()>> = None;

    let mut depacketizer = HevcDepacketizer::new();
    let cb_frame_size = frame_size.clone();
    let cb_decoded_frames = decoded_frames.clone();
    let mut decoder = HevcDecoder::with_async_callback(move |frame, decode_time| {
        let packed = ((frame.width as u64) << 32) | (frame.height as u64);
        cb_frame_size.store(packed, Ordering::Relaxed);
        let n = cb_decoded_frames.fetch_add(1, Ordering::Relaxed) + 1;
        if n == 1 {
            log::info!("iOS first frame {}x{}", frame.width, frame.height);
        }
        on_frame(frame, decode_time);
    });

    let started_at = Instant::now();
    let mut media_ssrc = 0u32;
    let mut highest_seq = 0u16;
    const VIDEO_SENDER_PORT: u16 = 50001;

    let mut rctl_interval = tokio::time::interval(Duration::from_millis(50));
    rctl_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut liveness_interval = tokio::time::interval(Duration::from_secs(1));
    liveness_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    while !stop.load(Ordering::Relaxed) {
        tokio::select! {
            biased;
            datagram = started.video_udp.recv() => {
                match datagram {
                    Ok(dg) => {
                        if is_rtcp(&dg.data) {
                            if let Some(sr) = SenderReport::parse_first(&dg.data) {
                                media_ssrc = sr.ssrc;
                            }
                            continue;
                        }
                        if let Some(pkt) = RtpPacket::parse(&dg.data) {
                            media_ssrc = pkt.ssrc;
                            highest_seq = pkt.sequence_number;
                            depacketizer.push(pkt.sequence_number, pkt.timestamp, pkt.payload);
                            let annexb = depacketizer.take_output();
                            if annexb.is_empty() {
                                continue;
                            }
                            let pts_us = (pkt.timestamp as u64).saturating_mul(1_000_000) / 90_000;
                            let nals = h264::split_nals(&annexb);
                            let mut start = 0;
                            let mut submitted = false;
                            for i in 0..nals.len() {
                                if h265::nal_type(nals[i]) == 35 && start < i {
                                    if let Err(err) = decoder.decode_nals(&nals[start..i], pts_us) {
                                        log::warn!("hevc decode: {err}");
                                    } else {
                                        submitted = true;
                                    }
                                    start = i;
                                }
                            }
                            if start < nals.len() {
                                if let Err(err) = decoder.decode_nals(&nals[start..], pts_us) {
                                    log::warn!("hevc decode: {err}");
                                } else {
                                    submitted = true;
                                }
                            }
                            if submitted {
                                let ack = build_frame_ack(started.our_ssrc, pkt.timestamp);
                                let _ = started
                                    .video_udp
                                    .send_to(VIDEO_SENDER_PORT, ack)
                                    .await;
                            }
                        }
                    }
                    Err(err) => {
                        stop.store(true, Ordering::Relaxed);
                        if let Some(task) = hid_task.take() {
                            task.abort();
                        }
                        drop(decoder);
                        bail!("视频流中断: {err}");
                    }
                }
            }
            (adapter, handshake, hid_res) = async {
                hid_connect.as_mut().unwrap().await
            }, if hid_connect.is_some() => {
                hid_connect = None;
                kept_tunnel = Some((adapter, handshake));
                match hid_res {
                    Ok(hid_client) => {
                        if let Some(mut hid_rx) = pending_hid_rx.take() {
                            let hid_stop = stop.clone();
                            let hid_frame_size = frame_size.clone();
                            let hid_event = on_event.clone();
                            let mut hid = IosHid::new(hid_client);
                            hid_task = Some(tokio::spawn(async move {
                                while !hid_stop.load(Ordering::Relaxed) {
                                    let Some(first) = hid_rx.recv().await else {
                                        break;
                                    };
                                    let mut batch = vec![first];
                                    while let Ok(ev) = hid_rx.try_recv() {
                                        batch.push(ev);
                                    }
                                    let packed = hid_frame_size.load(Ordering::Relaxed);
                                    if packed != 0 {
                                        hid.set_frame_size(
                                            (packed >> 32) as u32,
                                            (packed & 0xffff_ffff) as u32,
                                        );
                                    }
                                    for event in coalesce_ios_inputs(batch) {
                                        if hid_stop.load(Ordering::Relaxed) {
                                            break;
                                        }
                                        match hid.handle(event).await {
                                            Ok(Some(msg)) => hid_event(IosEvent::Status(msg)),
                                            Ok(None) => {}
                                            Err(err) => hid_event(IosEvent::Error(err.to_string())),
                                        }
                                    }
                                }
                            }));
                        }
                    }
                    Err(err) => {
                        if !stop.load(Ordering::Relaxed) {
                            on_event(IosEvent::Error(err));
                        }
                    }
                }
            }
            datagram = started.audio_udp.recv() => {
                if datagram.is_err() {
                    log::warn!("audio rtp recv failed");
                }
            }
            _ = rctl_interval.tick() => {
                if stop.load(Ordering::Relaxed) {
                    break;
                }
                let frames = decoded_frames.load(Ordering::Relaxed);
                if started_at.elapsed() > Duration::from_secs(12) && frames == 0 {
                    stop.store(true, Ordering::Relaxed);
                    if let Some(task) = hid_task.take() {
                        task.abort();
                    }
                    drop(decoder);
                    bail!("等待 iOS 画面超时。请解锁手机，并退出正在使用相机或麦克风的 App。");
                }
                let clock_ms = (started_at.elapsed().as_millis() as u16).wrapping_add(1);
                let report = build_rctl(
                    started.our_ssrc,
                    clock_ms,
                    frames.min(u16::MAX as u32) as u16,
                    highest_seq,
                );
                let _ = started
                    .video_udp
                    .send_to(VIDEO_SENDER_PORT, report)
                    .await;
            }
            _ = liveness_interval.tick() => {
                let blocks = if media_ssrc == 0 {
                    Vec::new()
                } else {
                    vec![ReportBlock {
                        source_ssrc: media_ssrc,
                        highest_seq: highest_seq as u32,
                        ..ReportBlock::default()
                    }]
                };
                let report = build_liveness(started.our_ssrc, "devicit", &blocks);
                let _ = started
                    .video_udp
                    .send_to(VIDEO_SENDER_PORT, report)
                    .await;
            }
        }
    }

    stop.store(true, Ordering::Relaxed);
    if let Some(task) = hid_task.take() {
        task.abort();
    }
    drop(decoder);
    let _ = started.display.stop_media_stream().await;
    drop(hid_connect);
    drop(kept_tunnel);
    Ok(())
}

fn pretty_ios_error(message: &str) -> String {
    let lower = message.to_lowercase();
    if lower.contains("camera") || lower.contains("microphone") || message.contains("相机") {
        "请先退出正在使用相机或麦克风的 App，再重新投屏".into()
    } else if lower.contains("developer") || message.contains("开发者") {
        "请打开开发者模式并解锁手机后重试".into()
    } else {
        message.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn coalesces_moves_and_scrolls_preserving_order() {
        let batch = vec![
            InputEvent::Touch {
                action: control::ACTION_DOWN,
                x: 10,
                y: 20,
                width: 100,
                height: 200,
                pressure: 1.0,
            },
            InputEvent::Touch {
                action: control::ACTION_MOVE,
                x: 11,
                y: 21,
                width: 100,
                height: 200,
                pressure: 1.0,
            },
            InputEvent::Touch {
                action: control::ACTION_MOVE,
                x: 15,
                y: 25,
                width: 100,
                height: 200,
                pressure: 1.0,
            },
            InputEvent::Touch {
                action: control::ACTION_UP,
                x: 15,
                y: 25,
                width: 100,
                height: 200,
                pressure: 0.0,
            },
            InputEvent::Scroll {
                x: 50,
                y: 50,
                width: 100,
                height: 200,
                h: 0.5,
                v: 1.0,
            },
            InputEvent::Scroll {
                x: 50,
                y: 52,
                width: 100,
                height: 200,
                h: 0.5,
                v: 2.5,
            },
        ];
        let out = coalesce_ios_inputs(batch);
        assert_eq!(out.len(), 4);
        match &out[1] {
            InputEvent::Touch {
                action, x, y, ..
            } => {
                assert_eq!(*action, control::ACTION_MOVE);
                assert_eq!((*x, *y), (15, 25));
            }
            other => panic!("unexpected: {other:?}"),
        }
        match &out[3] {
            InputEvent::Scroll { h, v, .. } => {
                assert!((*h - 1.0).abs() < 1e-5);
                assert!((*v - 3.5).abs() < 1e-5);
            }
            other => panic!("unexpected: {other:?}"),
        }
    }
}
