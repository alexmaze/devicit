use std::path::PathBuf;
use std::sync::mpsc::{self, RecvTimeoutError, Sender, SyncSender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};

use crate::decoder::{DecodedFrame, FullRangeBufferPool};
use crate::encoder::{EncodedFrame, VideoEncoder};
use crate::overlay::{self, SharedPointerState};
use crate::protocol::VideoPacket;
use crate::recorder::Recorder;

use super::WorkerMsg;

const MAX_GOP_PACKETS: usize = 120;
const MAX_GOP_BYTES: usize = 16 * 1024 * 1024;

#[derive(Default)]
pub(super) struct PassthroughSeed {
    pub last_config: Vec<u8>,
    pub width: u32,
    pub height: u32,
    pub gop: Vec<VideoPacket>,
    gop_bytes: usize,
}

impl PassthroughSeed {
    pub fn set_size(&mut self, width: u32, height: u32) {
        if width > 0 && height > 0 {
            self.width = width;
            self.height = height;
        }
    }

    pub fn set_config(&mut self, data: &[u8]) {
        self.last_config.clear();
        self.last_config.extend_from_slice(data);
    }

    pub fn push_packet(&mut self, packet: &VideoPacket) {
        if packet.key_frame {
            self.gop.clear();
            self.gop_bytes = 0;
        }
        if self.gop.len() < MAX_GOP_PACKETS && self.gop_bytes + packet.data.len() <= MAX_GOP_BYTES {
            self.gop_bytes += packet.data.len();
            self.gop.push(packet.clone());
        }
    }
}

pub(super) enum RecordMsg {
    Config {
        data: Vec<u8>,
        width: u32,
        height: u32,
    },
    Packet {
        data: Vec<u8>,
        pts_us: u64,
        key: bool,
    },
    Frame(DecodedFrame),
    Finish,
}

#[derive(Clone)]
pub(super) struct RecordTap {
    tx: SyncSender<RecordMsg>,
    started: Instant,
    composited: bool,
}

impl RecordTap {
    pub fn send_config(&self, data: &[u8], width: u32, height: u32) {
        if !self.composited {
            let _ = self.tx.try_send(RecordMsg::Config {
                data: data.to_vec(),
                width,
                height,
            });
        }
    }

    pub fn send_packet(&self, data: &[u8], key: bool) {
        if !self.composited {
            let pts_us = self.started.elapsed().as_micros() as u64;
            let _ = self.tx.try_send(RecordMsg::Packet {
                data: data.to_vec(),
                pts_us,
                key,
            });
        }
    }

    pub fn send_frame(&self, frame: DecodedFrame) {
        if self.composited {
            let _ = self.tx.try_send(RecordMsg::Frame(frame));
        }
    }
}

pub(super) struct RecordHandle {
    tx: SyncSender<RecordMsg>,
    pub started: Instant,
    join: Option<JoinHandle<Result<PathBuf>>>,
}

impl RecordHandle {
    pub fn finish(mut self) -> Result<PathBuf> {
        let _ = self.tx.send(RecordMsg::Finish);
        if let Some(join) = self.join.take() {
            match join.join() {
                Ok(res) => res,
                Err(_) => bail!("录屏线程异常退出"),
            }
        } else {
            bail!("录屏未运行")
        }
    }
}

pub(super) fn spawn_passthrough_recorder(
    serial: String,
    device_name: &str,
    seed: &PassthroughSeed,
    worker_tx: Sender<WorkerMsg>,
) -> Result<(RecordTap, RecordHandle)> {
    let mut recorder = Recorder::start(device_name)?;
    recorder.set_config(&seed.last_config, seed.width, seed.height);
    for (i, packet) in seed.gop.iter().enumerate() {
        let _ = recorder.push_packet(&packet.data, (i as u64) * 33_333, packet.key_frame);
    }
    let started = Instant::now();
    let (tx, rx) = mpsc::sync_channel::<RecordMsg>(256);
    let tx_tap = tx.clone();
    let join = thread::Builder::new()
        .name(format!("devicit-rec-{serial}"))
        .spawn(move || {
            let mut failed = false;
            while let Ok(msg) = rx.recv() {
                match msg {
                    RecordMsg::Config {
                        data,
                        width,
                        height,
                    } => recorder.set_config(&data, width, height),
                    RecordMsg::Packet { data, pts_us, key } => {
                        if !failed {
                            if let Err(err) = recorder.push_packet(&data, pts_us, key) {
                                failed = true;
                                let _ = worker_tx.send(WorkerMsg::RecordFailed {
                                    serial: serial.clone(),
                                    message: err.to_string(),
                                });
                            }
                        }
                    }
                    RecordMsg::Frame(_) => {}
                    RecordMsg::Finish => break,
                }
            }
            recorder.finish()
        })
        .context("无法启动录屏线程")?;

    let tap = RecordTap {
        tx: tx_tap,
        started,
        composited: false,
    };
    let handle = RecordHandle {
        tx,
        started,
        join: Some(join),
    };
    Ok((tap, handle))
}

struct CompositedRecorderState {
    recorder: Recorder,
    encoder: Option<VideoEncoder>,
    pool: FullRangeBufferPool,
    width: u32,
    height: u32,
    bit_rate: u32,
    started: Instant,
    pointer: SharedPointerState,
    last_pts_us: u64,
    last_encoded_at: Instant,
    last_pointer_version: u64,
    force_next_key: bool,
}

impl CompositedRecorderState {
    fn encode_one(&mut self, frame: &DecodedFrame, force_key: bool) -> Result<()> {
        if self.width == 0 || self.height == 0 {
            self.width = frame.width;
            self.height = frame.height;
        }
        if frame.width != self.width || frame.height != self.height {
            log::warn!(
                "合成录屏跳过尺寸变化帧: {}x{} -> {}x{}",
                self.width,
                self.height,
                frame.width,
                frame.height
            );
            return Ok(());
        }
        if self.encoder.is_none() {
            self.encoder = Some(VideoEncoder::new(self.width, self.height, self.bit_rate)?);
            self.recorder
                .set_sps_pps(Vec::new(), Vec::new(), self.width, self.height);
        }
        let snapshot = self.pointer.snapshot(Instant::now());
        let pointer_version = self.pointer.version();
        let composited = overlay::composite_crosshair_nv12(&mut self.pool, &frame.buffer, snapshot)?;
        let mut pts_us = self.started.elapsed().as_micros() as u64;
        if pts_us <= self.last_pts_us {
            pts_us = self.last_pts_us.saturating_add(1);
        }
        let force = force_key || self.force_next_key;
        let encoded = self
            .encoder
            .as_mut()
            .unwrap()
            .encode(&composited.0, pts_us, force)?;
        write_encoded_frames(&mut self.recorder, encoded, self.width, self.height)?;
        self.force_next_key = false;
        self.last_pts_us = pts_us;
        self.last_encoded_at = Instant::now();
        self.last_pointer_version = pointer_version;
        Ok(())
    }

    fn finish(mut self) -> Result<PathBuf> {
        if let Some(enc) = self.encoder.as_mut() {
            let frames = enc.finish()?;
            write_encoded_frames(&mut self.recorder, frames, self.width, self.height)?;
        }
        self.recorder.finish()
    }
}

pub(super) fn spawn_composited_recorder(
    serial: String,
    device_name: &str,
    initial_frame: Option<DecodedFrame>,
    fallback_size: (u32, u32),
    bit_rate: u32,
    pointer: SharedPointerState,
    worker_tx: Sender<WorkerMsg>,
) -> Result<(RecordTap, RecordHandle)> {
    let mut recorder = Recorder::start(device_name)?;
    let init_w = initial_frame
        .as_ref()
        .map(|f| f.width)
        .unwrap_or(fallback_size.0);
    let init_h = initial_frame
        .as_ref()
        .map(|f| f.height)
        .unwrap_or(fallback_size.1);
    recorder.set_sps_pps(Vec::new(), Vec::new(), init_w, init_h);

    let started = Instant::now();
    let (tx, rx) = mpsc::sync_channel::<RecordMsg>(4);
    let tx_tap = tx.clone();

    let join = thread::Builder::new()
        .name(format!("devicit-rec-comp-{serial}"))
        .spawn(move || {
            let initial_pointer_version = pointer.version();
            let mut state = CompositedRecorderState {
                recorder,
                encoder: None,
                pool: FullRangeBufferPool::new(),
                width: init_w,
                height: init_h,
                bit_rate,
                started,
                pointer,
                last_pts_us: 0,
                last_encoded_at: Instant::now() - Duration::from_millis(40),
                last_pointer_version: initial_pointer_version,
                force_next_key: true,
            };
            let mut last_frame = initial_frame;
            let mut failed = false;

            if let Some(ref frame) = last_frame {
                if let Err(err) = state.encode_one(frame, true) {
                    failed = true;
                    let _ = worker_tx.send(WorkerMsg::RecordFailed {
                        serial: serial.clone(),
                        message: format!("无法开始合成录屏: {err}"),
                    });
                }
            }

            loop {
                let wait = if state.pointer.enabled() {
                    Duration::from_millis(33)
                } else {
                    Duration::from_millis(200)
                };
                match rx.recv_timeout(wait) {
                    Ok(RecordMsg::Frame(mut frame)) => {
                        let mut finish_now = false;
                        while let Ok(next) = rx.try_recv() {
                            match next {
                                RecordMsg::Frame(newer) => frame = newer,
                                RecordMsg::Finish => {
                                    finish_now = true;
                                    break;
                                }
                                _ => {}
                            }
                        }
                        if !failed {
                            if let Err(err) = state.encode_one(&frame, false) {
                                failed = true;
                                let _ = worker_tx.send(WorkerMsg::RecordFailed {
                                    serial: serial.clone(),
                                    message: err.to_string(),
                                });
                            }
                        }
                        last_frame = Some(frame);
                        if finish_now {
                            break;
                        }
                    }
                    Ok(RecordMsg::Finish) => break,
                    Ok(_) => {}
                    Err(RecvTimeoutError::Timeout) => {
                        if !failed
                            && state.last_encoded_at.elapsed() >= Duration::from_millis(33)
                            && (state.pointer.version() != state.last_pointer_version
                                || state.pointer.is_animating(Instant::now()))
                        {
                            if let Some(ref frame) = last_frame {
                                if let Err(err) = state.encode_one(frame, false) {
                                    failed = true;
                                    let _ = worker_tx.send(WorkerMsg::RecordFailed {
                                        serial: serial.clone(),
                                        message: err.to_string(),
                                    });
                                }
                            }
                        }
                    }
                    Err(RecvTimeoutError::Disconnected) => break,
                }
            }

            state.finish()
        })
        .context("无法启动合成录屏线程")?;

    let tap = RecordTap {
        tx: tx_tap,
        started,
        composited: true,
    };
    let handle = RecordHandle {
        tx,
        started,
        join: Some(join),
    };
    Ok((tap, handle))
}

fn write_encoded_frames(
    recorder: &mut Recorder,
    frames: Vec<EncodedFrame>,
    width: u32,
    height: u32,
) -> Result<()> {
    for frame in frames {
        if let (Some(sps), Some(pps)) = (frame.sps, frame.pps) {
            recorder.set_sps_pps(sps, pps, width, height);
        }
        recorder.push_avcc_packet(&frame.data, frame.pts_us, frame.key)?;
    }
    Ok(())
}
