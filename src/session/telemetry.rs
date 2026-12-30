use std::time::{Duration, Instant};

const REPORT_INTERVAL: Duration = Duration::from_secs(10);
const MAX_SAMPLES: usize = 600;

/// Lightweight per-device frame pipeline telemetry.
/// Logs p50/p95 VideoToolbox decode time, p95/max inter-frame gap, FPS, and unconsumed UI frames
/// every 10 seconds at `info` level without impacting hot-path latency.
pub struct FrameTelemetry {
    serial: String,
    platform: &'static str,
    window_start: Instant,
    fps_tick: Instant,
    fps_frames: u32,
    total_frames: u32,
    dropped_ui: u64,
    last_frame_at: Option<Instant>,
    decode_us: Vec<u32>,
    gap_us: Vec<u32>,
}

impl FrameTelemetry {
    pub fn new(serial: String, platform: &'static str) -> Self {
        let now = Instant::now();
        Self {
            serial,
            platform,
            window_start: now,
            fps_tick: now,
            fps_frames: 0,
            total_frames: 0,
            dropped_ui: 0,
            last_frame_at: None,
            decode_us: Vec::with_capacity(MAX_SAMPLES),
            gap_us: Vec::with_capacity(MAX_SAMPLES),
        }
    }

    /// Record one decoded frame. Returns `Some(fps)` once per second for UI stats display.
    pub fn record_frame(&mut self, decode_time: Duration, overwritten_in_mailbox: bool) -> Option<f32> {
        let now = Instant::now();
        self.fps_frames += 1;
        self.total_frames += 1;
        if overwritten_in_mailbox {
            self.dropped_ui += 1;
        }
        if self.decode_us.len() < MAX_SAMPLES {
            self.decode_us
                .push(decode_time.as_micros().min(u32::MAX as u128) as u32);
        }
        if let Some(prev) = self.last_frame_at {
            if self.gap_us.len() < MAX_SAMPLES {
                let gap = now.saturating_duration_since(prev).as_micros();
                self.gap_us.push(gap.min(u32::MAX as u128) as u32);
            }
        }
        self.last_frame_at = Some(now);

        if self.window_start.elapsed() >= REPORT_INTERVAL {
            self.log_summary(now);
        }

        let fps_elapsed = self.fps_tick.elapsed();
        if fps_elapsed >= Duration::from_secs(1) {
            let fps = self.fps_frames as f32 / fps_elapsed.as_secs_f32();
            self.fps_frames = 0;
            self.fps_tick = now;
            Some(fps)
        } else {
            None
        }
    }

    fn log_summary(&mut self, now: Instant) {
        let elapsed = now.saturating_duration_since(self.window_start).as_secs_f32();
        if self.total_frames > 0 && elapsed > 0.1 {
            let avg_fps = self.total_frames as f32 / elapsed;
            let (dec_p50, dec_p95) = percentiles_ms(&mut self.decode_us);
            let (gap_p95, gap_max) = p95_max_ms(&mut self.gap_us);
            log::info!(
                "perf [{} {}] fps={:.1} decode_ms(p50={:.2} p95={:.2}) gap_ms(p95={:.1} max={:.1}) ui_overwritten={}",
                self.platform,
                self.serial,
                avg_fps,
                dec_p50,
                dec_p95,
                gap_p95,
                gap_max,
                self.dropped_ui
            );
        }
        self.window_start = now;
        self.total_frames = 0;
        self.dropped_ui = 0;
        self.decode_us.clear();
        self.gap_us.clear();
    }
}

fn percentiles_ms(samples: &mut [u32]) -> (f32, f32) {
    if samples.is_empty() {
        return (0.0, 0.0);
    }
    samples.sort_unstable();
    let p50 = samples[samples.len() / 2] as f32 / 1000.0;
    let p95_idx = ((samples.len() - 1) * 95) / 100;
    let p95 = samples[p95_idx] as f32 / 1000.0;
    (p50, p95)
}

fn p95_max_ms(samples: &mut [u32]) -> (f32, f32) {
    if samples.is_empty() {
        return (0.0, 0.0);
    }
    samples.sort_unstable();
    let p95_idx = ((samples.len() - 1) * 95) / 100;
    let p95 = samples[p95_idx] as f32 / 1000.0;
    let max = *samples.last().unwrap() as f32 / 1000.0;
    (p95, max)
}
