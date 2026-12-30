use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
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

use crate::decoder::{DecodedFrame, HevcDecoder};
use crate::input::InputEvent;
use crate::ios::{self, ddi_restore_dir, has_display_service, usb_provider};
use crate::ios_hid::IosHid;

const CLIENT_SUPPORTED_FEATURES: u64 = 140;

pub enum IosEvent {
    Frame(DecodedFrame),
    Status(String),
    Error(String),
    Ended(String),
}

pub struct IosSession {
    pub name: String,
    events: Receiver<IosEvent>,
    input_tx: Sender<InputEvent>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl IosSession {
    pub fn start(udid: &str, fallback_name: String) -> Result<Self> {
        let (event_tx, event_rx) = mpsc::channel();
        let (input_tx, input_rx) = mpsc::channel();
        let (ready_tx, ready_rx) = mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_thread = stop.clone();
        let udid_owned = udid.to_string();
        let thread = thread::spawn(move || {
            ios::runtime().block_on(run_session(
                udid_owned,
                fallback_name,
                event_tx,
                input_rx,
                ready_tx,
                stop_thread,
            ));
        });

        match ready_rx.recv_timeout(Duration::from_secs(45)) {
            Ok(Ok(name)) => Ok(Self {
                name,
                events: event_rx,
                input_tx,
                stop,
                thread: Some(thread),
            }),
            Ok(Err(err)) => {
                stop.store(true, Ordering::Relaxed);
                let _ = thread.join();
                Err(anyhow!(err))
            }
            Err(RecvTimeoutError::Timeout) => {
                stop.store(true, Ordering::Relaxed);
                bail!("启动 iOS 投屏超时");
            }
            Err(RecvTimeoutError::Disconnected) => {
                bail!("iOS 投屏线程已退出");
            }
        }
    }

    pub fn send(&self, event: InputEvent) {
        let _ = self.input_tx.send(event);
    }

    pub fn input_sender(&self) -> Sender<InputEvent> {
        self.input_tx.clone()
    }

    pub fn try_recv(&self) -> Option<IosEvent> {
        self.events.try_recv().ok()
    }

    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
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
    events: Sender<IosEvent>,
    input_rx: Receiver<InputEvent>,
    ready_tx: Sender<Result<String, String>>,
    stop: Arc<AtomicBool>,
) {
    match start_media(&udid, &fallback_name).await {
        Ok(started) => {
            let _ = ready_tx.send(Ok(started.name.clone()));
            if let Err(err) = pump_session(started, events.clone(), input_rx, stop).await {
                let _ = events.send(IosEvent::Ended(err.to_string()));
            } else {
                let _ = events.send(IosEvent::Ended("连接已断开".into()));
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
    hid: IosHid,
    our_ssrc: u32,
}

async fn start_media(udid: &str, fallback_name: &str) -> Result<StartedSession> {
    let provider = usb_provider(udid).await?;
    let mut started = connect_tunnel(&provider).await?;
    if !has_display_service(&started.handshake) {
        log::info!("iOS displayservice missing, mounting DDI");
        mount_ddi(&mut started.adapter, &mut started.handshake).await?;
        started = connect_tunnel(&provider).await?;
        if !has_display_service(&started.handshake) {
            bail!("已挂载开发者镜像，但仍找不到屏幕流服务。请解锁手机并确认开发者模式已开启。");
        }
    }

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

    tokio::time::sleep(Duration::from_millis(300)).await;
    let hid_client = IndigoHidClient::connect_rsd(&mut started.adapter, &mut started.handshake)
        .await
        .map_err(|err| anyhow!("无法连接 HID 控制: {err}"))?;

    Ok(StartedSession {
        name: fallback_name.to_string(),
        adapter: started.adapter,
        handshake: started.handshake,
        display,
        video_udp,
        audio_udp,
        hid: IosHid::new(hid_client),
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

async fn pump_session(
    mut started: StartedSession,
    events: Sender<IosEvent>,
    input_rx: Receiver<InputEvent>,
    stop: Arc<AtomicBool>,
) -> Result<()> {
    let mut depacketizer = HevcDepacketizer::new();
    let mut decoder = HevcDecoder::new();
    let started_at = Instant::now();
    let mut frames = 0u32;
    let mut media_ssrc = 0u32;
    let mut highest_seq = 0u16;
    let mut last_rctl = Instant::now() - Duration::from_millis(50);
    let mut last_liveness = Instant::now() - Duration::from_secs(1);
    const VIDEO_SENDER_PORT: u16 = 50001;

    while !stop.load(Ordering::Relaxed) {
        while let Ok(event) = input_rx.try_recv() {
            match started.hid.handle(event).await {
                Ok(Some(msg)) => {
                    let _ = events.send(IosEvent::Status(msg));
                }
                Ok(None) => {}
                Err(err) => {
                    let _ = events.send(IosEvent::Error(err.to_string()));
                }
            }
        }
        if started_at.elapsed() > Duration::from_secs(12) && frames == 0 {
            bail!("等待 iOS 画面超时。请解锁手机，并退出正在使用相机或麦克风的 App。");
        }
        if last_rctl.elapsed() >= Duration::from_millis(50) {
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
            last_rctl = Instant::now();
        }
        if last_liveness.elapsed() >= Duration::from_secs(1) {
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
            last_liveness = Instant::now();
        }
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
                            for unit in split_access_units(&annexb) {
                                if let Err(err) = decoder.decode(&unit, pts_us) {
                                    log::warn!("hevc decode: {err}");
                                    continue;
                                }
                                if let Some(frame) = decoder.latest_slot().lock().take() {
                                    started.hid.set_frame_size(frame.width, frame.height);
                                    frames += 1;
                                    if frames == 1 {
                                        log::info!(
                                            "iOS first frame {}x{}",
                                            frame.width,
                                            frame.height
                                        );
                                    }
                                    let ack = build_frame_ack(started.our_ssrc, pkt.timestamp);
                                    let _ = started
                                        .video_udp
                                        .send_to(VIDEO_SENDER_PORT, ack)
                                        .await;
                                    let _ = events.send(IosEvent::Frame(frame));
                                }
                            }
                        }
                    }
                    Err(err) => bail!("视频流中断: {err}"),
                }
            }
            datagram = started.audio_udp.recv() => {
                if datagram.is_err() {
                    log::warn!("audio rtp recv failed");
                }
            }
            _ = tokio::time::sleep(Duration::from_millis(8)) => {
                if stop.load(Ordering::Relaxed) {
                    break;
                }
            }
        }
    }

    let _ = started.display.stop_media_stream().await;
    let _ = started.adapter;
    let _ = started.handshake;
    Ok(())
}

fn split_access_units(data: &[u8]) -> Vec<Vec<u8>> {
    let nals = crate::h264::split_nals(data);
    if nals.is_empty() {
        return Vec::new();
    }
    let mut units = Vec::new();
    let mut current = Vec::new();
    for nal in nals {
        let ty = crate::h265::nal_type(nal);
        if ty == 35 && !current.is_empty() {
            units.push(crate::h264::to_annexb_unit(&current));
            current.clear();
        }
        current.push(nal.to_vec());
    }
    if !current.is_empty() {
        units.push(crate::h264::to_annexb_unit(&current));
    }
    units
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
