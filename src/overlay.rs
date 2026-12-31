use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use objc2_core_video::{
    CVPixelBuffer, CVPixelBufferGetBaseAddressOfPlane, CVPixelBufferGetBytesPerRowOfPlane,
    CVPixelBufferGetHeight, CVPixelBufferGetHeightOfPlane, CVPixelBufferGetPixelFormatType,
    CVPixelBufferGetPlaneCount, CVPixelBufferGetWidth, CVPixelBufferGetWidthOfPlane,
    CVPixelBufferLockBaseAddress, CVPixelBufferLockFlags, CVPixelBufferUnlockBaseAddress,
    kCVPixelFormatType_420YpCbCr8BiPlanarFullRange,
};
use parking_lot::Mutex;

use crate::decoder::{FullRangeBufferPool, PixelBuffer};

pub const CLICK_PULSE: Duration = Duration::from_millis(340);
pub const BACK_PULSE: Duration = Duration::from_millis(420);
const PRESS_SETTLE: Duration = Duration::from_millis(90);
const RELEASE_FADE: Duration = Duration::from_millis(180);
const BACK_IN_END: f32 = 0.18;
const BACK_HOLD_END: f32 = 0.54;

const IDLE_RGB: [f32; 3] = [1.0, 1.0, 1.0];
const ACTIVE_RGB: [f32; 3] = [1.0, 90.0 / 255.0, 95.0 / 255.0];
const BACK_RGB: [f32; 3] = [59.0 / 255.0, 130.0 / 255.0, 246.0 / 255.0];
const CONTRAST_RGB: [f32; 3] = [11.0 / 255.0, 12.0 / 255.0, 16.0 / 255.0];
const SHADOW_RGB: [f32; 3] = [0.0, 0.0, 0.0];

fn rgb_to_yuv(rgb: [f32; 3]) -> [f32; 3] {
    let r = rgb[0] * 255.0;
    let g = rgb[1] * 255.0;
    let b = rgb[2] * 255.0;
    let y = 0.299 * r + 0.587 * g + 0.114 * b;
    let u = -0.168736 * r - 0.331264 * g + 0.5 * b + 128.0;
    let v = 0.5 * r - 0.418688 * g - 0.081312 * b + 128.0;
    [y, u, v]
}

fn lerp(a: f32, b: f32, t: f32) -> f32 {
    a + (b - a) * t.clamp(0.0, 1.0)
}

fn lerp_rgb(a: [f32; 3], b: [f32; 3], t: f32) -> [f32; 3] {
    let t = t.clamp(0.0, 1.0);
    [
        a[0] + (b[0] - a[0]) * t,
        a[1] + (b[1] - a[1]) * t,
        a[2] + (b[2] - a[2]) * t,
    ]
}

fn ease_out_cubic(t: f32) -> f32 {
    let inv = 1.0 - t.clamp(0.0, 1.0);
    1.0 - inv * inv * inv
}

#[derive(Clone, Copy, Debug)]
pub struct CrosshairGeom {
    pub scale: f32,
    pub ring_r: f32,
    pub stroke: f32,
    pub contrast_stroke: f32,
    pub center_r: f32,
    pub pulse_max_r: f32,
    pub shadow_blur: f32,
    pub shadow_offset_y: f32,
    pub glow_blur: f32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PulseKind {
    Touch,
    Back,
}

impl CrosshairGeom {
    pub fn ring_radius(self, active: f32, back: f32) -> f32 {
        let a = active.clamp(0.0, 1.0);
        let b = back.clamp(0.0, 1.0);
        self.ring_r * (1.0 - 0.16 * a + 0.14 * b)
    }

    pub fn active_center_radius(self, active: f32) -> f32 {
        self.center_r * (1.0 + 0.18 * active.clamp(0.0, 1.0))
    }

    pub fn active_stroke(self, effect: f32) -> f32 {
        self.stroke * (1.0 + 0.12 * effect.clamp(0.0, 1.0))
    }

    pub fn back_icon_size(self) -> f32 {
        15.0 * self.scale
    }

    pub fn back_nudge_x(self, back_progress: Option<f32>) -> f32 {
        let Some(p) = back_progress else {
            return 0.0;
        };
        let slide_t = (p / 0.25).clamp(0.0, 1.0);
        (1.0 - ease_out_cubic(slide_t)) * 2.0 * self.scale
    }

    /// Returns `(radius, stroke_width, alpha)` for the expanding click ripple.
    pub fn pulse_state(self, pulse: f32) -> (f32, f32, f32) {
        let t = pulse.clamp(0.0, 1.0);
        let eased = ease_out_cubic(t);
        let radius = self.ring_r + (self.pulse_max_r - self.ring_r) * eased;
        let stroke = (self.stroke * (1.25 - 0.85 * eased)).max(0.6);
        let alpha = (1.0 - t).powf(1.8) * 0.72;
        (radius, stroke, alpha)
    }

    pub fn extent(self, back: f32, pulse: Option<(f32, PulseKind)>) -> f32 {
        let halo = self.glow_blur.max(self.shadow_blur + self.shadow_offset_y);
        let max_ring_r = self.ring_radius(0.0, back);
        let max_stroke = self.active_stroke(back);
        let mut r = max_ring_r + max_stroke * 0.5 + self.contrast_stroke + halo + 2.0;
        if let Some((p, _)) = pulse {
            let (pr, ps, _) = self.pulse_state(p);
            r = r.max(pr + ps * 0.5 + 2.0);
        }
        r
    }
}

pub fn geom_for_short_side(short_side: f32) -> CrosshairGeom {
    let s = (short_side / 420.0).clamp(0.75, 2.8);
    CrosshairGeom {
        scale: s,
        ring_r: 10.5 * s,
        stroke: 1.65 * s,
        contrast_stroke: 0.9 * s,
        center_r: 2.0 * s,
        pulse_max_r: 23.0 * s,
        shadow_blur: 6.0 * s,
        shadow_offset_y: 1.5 * s,
        glow_blur: 8.0 * s,
    }
}

#[derive(Clone, Copy, Debug)]
pub struct CrosshairSnapshot {
    pub norm_x: f32,
    pub norm_y: f32,
    /// Smooth 0.0 (idle/hover) -> 1.0 (pressed/active) interpolation factor.
    pub active: f32,
    /// Smooth 0.0 (idle) -> 1.0 (peak blue back button) -> 0.0 interpolation factor.
    pub back: f32,
    /// Optional 0.0 -> 1.0 linear progress of the back animation.
    pub back_progress: Option<f32>,
    /// Optional 0.0 -> 1.0 linear progress of the expanding ripple and its kind.
    pub pulse: Option<(f32, PulseKind)>,
}

#[derive(Clone)]
pub struct SharedPointerState {
    inner: Arc<Mutex<PointerState>>,
}

struct PointerState {
    enabled: bool,
    inside: bool,
    norm_x: f32,
    norm_y: f32,
    pressed: bool,
    press_started_at: Option<Instant>,
    press_from_active: f32,
    release_started_at: Option<Instant>,
    release_from_active: f32,
    ripple_started_at: Option<Instant>,
    ripple_kind: PulseKind,
    back_started_at: Option<Instant>,
    back_from_intensity: f32,
    version: u64,
}

impl PointerState {
    fn active_at(&self, now: Instant) -> f32 {
        if self.pressed {
            let t = self
                .press_started_at
                .map(|started| {
                    now.saturating_duration_since(started).as_secs_f32()
                        / PRESS_SETTLE.as_secs_f32()
                })
                .unwrap_or(1.0);
            lerp(self.press_from_active, 1.0, ease_out_cubic(t))
        } else if let Some(started) = self.release_started_at {
            let t =
                now.saturating_duration_since(started).as_secs_f32() / RELEASE_FADE.as_secs_f32();
            if t >= 1.0 {
                0.0
            } else {
                self.release_from_active * (1.0 - ease_out_cubic(t))
            }
        } else {
            0.0
        }
    }

    fn back_progress_at(&self, now: Instant) -> Option<f32> {
        let started = self.back_started_at?;
        let raw =
            now.saturating_duration_since(started).as_secs_f32() / BACK_PULSE.as_secs_f32();
        if raw < 1.0 {
            Some(raw.clamp(0.0, 1.0))
        } else {
            None
        }
    }

    fn back_at(&self, now: Instant) -> f32 {
        let Some(p) = self.back_progress_at(now) else {
            return 0.0;
        };
        if p < BACK_IN_END {
            lerp(
                self.back_from_intensity,
                1.0,
                ease_out_cubic(p / BACK_IN_END),
            )
        } else if p < BACK_HOLD_END {
            1.0
        } else {
            1.0 - ease_out_cubic((p - BACK_HOLD_END) / (1.0 - BACK_HOLD_END))
        }
    }

    fn pulse_at(&self, now: Instant) -> Option<(f32, PulseKind)> {
        let started = self.ripple_started_at?;
        let raw =
            now.saturating_duration_since(started).as_secs_f32() / CLICK_PULSE.as_secs_f32();
        if raw < 1.0 {
            Some((raw.clamp(0.0, 1.0), self.ripple_kind))
        } else {
            None
        }
    }

    fn clear_animation(&mut self) {
        self.pressed = false;
        self.press_started_at = None;
        self.press_from_active = 0.0;
        self.release_started_at = None;
        self.release_from_active = 0.0;
        self.ripple_started_at = None;
        self.ripple_kind = PulseKind::Touch;
        self.back_started_at = None;
        self.back_from_intensity = 0.0;
    }
}

impl SharedPointerState {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(PointerState {
                enabled: false,
                inside: false,
                norm_x: 0.5,
                norm_y: 0.5,
                pressed: false,
                press_started_at: None,
                press_from_active: 0.0,
                release_started_at: None,
                release_from_active: 0.0,
                ripple_started_at: None,
                ripple_kind: PulseKind::Touch,
                back_started_at: None,
                back_from_intensity: 0.0,
                version: 0,
            })),
        }
    }

    pub fn enabled(&self) -> bool {
        self.inner.lock().enabled
    }

    pub fn set_enabled(&self, enabled: bool) {
        let mut state = self.inner.lock();
        if state.enabled == enabled {
            return;
        }
        state.enabled = enabled;
        if !enabled {
            state.inside = false;
            state.clear_animation();
        }
        state.version = state.version.wrapping_add(1);
    }

    pub fn set_hover(&self, pos: Option<(f32, f32)>) {
        let mut state = self.inner.lock();
        match pos {
            Some((x, y)) => {
                let nx = x.clamp(0.0, 1.0);
                let ny = y.clamp(0.0, 1.0);
                if state.inside
                    && (state.norm_x - nx).abs() < 0.00001
                    && (state.norm_y - ny).abs() < 0.00001
                {
                    return;
                }
                state.inside = true;
                state.norm_x = nx;
                state.norm_y = ny;
            }
            None => {
                if !state.inside && !state.pressed {
                    return;
                }
                state.inside = false;
                state.pressed = false;
            }
        }
        state.version = state.version.wrapping_add(1);
    }

    pub fn press(&self) {
        self.press_at(Instant::now());
    }

    fn press_at(&self, now: Instant) {
        let mut state = self.inner.lock();
        let cur = state.active_at(now);
        state.pressed = true;
        state.press_from_active = cur;
        state.press_started_at = Some(now);
        state.release_started_at = None;
        state.back_started_at = None;
        state.back_from_intensity = 0.0;
        state.ripple_started_at = Some(now);
        state.ripple_kind = PulseKind::Touch;
        state.version = state.version.wrapping_add(1);
    }

    pub fn trigger_back(&self) {
        self.trigger_back_at(Instant::now());
    }

    fn trigger_back_at(&self, now: Instant) {
        let mut state = self.inner.lock();
        let cur_back = state.back_at(now);
        if !state.pressed {
            state.release_started_at = None;
            state.release_from_active = 0.0;
        }
        state.back_from_intensity = cur_back;
        state.back_started_at = Some(now);
        state.ripple_started_at = Some(now);
        state.ripple_kind = PulseKind::Back;
        state.version = state.version.wrapping_add(1);
    }

    pub fn release(&self) {
        self.release_at(Instant::now());
    }

    fn release_at(&self, now: Instant) {
        let mut state = self.inner.lock();
        if !state.pressed {
            return;
        }
        // Ensure even ultra-quick taps visibly show the coral active state before fading back.
        let cur = state.active_at(now).max(0.92);
        state.pressed = false;
        state.release_from_active = cur;
        state.release_started_at = Some(now);
        state.version = state.version.wrapping_add(1);
    }

    pub fn reset(&self) {
        let mut state = self.inner.lock();
        state.inside = false;
        state.clear_animation();
        state.version = state.version.wrapping_add(1);
    }

    pub fn version(&self) -> u64 {
        self.inner.lock().version
    }

    pub fn is_animating(&self, now: Instant) -> bool {
        let state = self.inner.lock();
        if !state.enabled || !state.inside {
            return false;
        }
        let ripple_active = state
            .ripple_started_at
            .is_some_and(|t| now.saturating_duration_since(t) < CLICK_PULSE);
        let press_active = state.pressed
            && state
                .press_started_at
                .is_some_and(|t| now.saturating_duration_since(t) < PRESS_SETTLE);
        let release_active = !state.pressed
            && state
                .release_started_at
                .is_some_and(|t| now.saturating_duration_since(t) < RELEASE_FADE);
        let back_active = state
            .back_started_at
            .is_some_and(|t| now.saturating_duration_since(t) < BACK_PULSE);
        ripple_active || press_active || release_active || back_active
    }

    pub fn snapshot(&self, now: Instant) -> Option<CrosshairSnapshot> {
        let state = self.inner.lock();
        if !state.enabled || !state.inside {
            return None;
        }
        Some(CrosshairSnapshot {
            norm_x: state.norm_x,
            norm_y: state.norm_y,
            active: state.active_at(now),
            back: state.back_at(now),
            back_progress: state.back_progress_at(now),
            pulse: state.pulse_at(now),
        })
    }
}

pub fn composite_crosshair_nv12(
    pool: &mut FullRangeBufferPool,
    src: &PixelBuffer,
    snapshot: Option<CrosshairSnapshot>,
) -> Result<PixelBuffer> {
    let Some(snapshot) = snapshot else {
        // Zero-copy fast path: no crosshair to draw, encode the original CVPixelBuffer directly.
        return Ok(src.clone());
    };
    let src_buf = &src.0;
    let format = CVPixelBufferGetPixelFormatType(src_buf);
    if format != kCVPixelFormatType_420YpCbCr8BiPlanarFullRange {
        bail!("仅支持 NV12 Full-Range 像素合成");
    }
    if CVPixelBufferGetPlaneCount(src_buf) < 2 {
        bail!("像素缓冲不是双平面 NV12");
    }
    let width = CVPixelBufferGetWidth(src_buf);
    let height = CVPixelBufferGetHeight(src_buf);
    if width == 0 || height == 0 {
        bail!("像素缓冲尺寸无效");
    }
    let dest = pool.acquire(width, height)?;
    copy_nv12(src_buf, &dest)?;
    draw_crosshair(&dest, snapshot)?;
    Ok(PixelBuffer(dest))
}

fn copy_nv12(src: &CVPixelBuffer, dest: &CVPixelBuffer) -> Result<()> {
    lock(src, true)?;
    if let Err(err) = lock(dest, false) {
        unlock(src, true);
        return Err(err);
    }
    let result = (|| {
        copy_plane(src, dest, 0)?;
        copy_plane(src, dest, 1)?;
        Ok(())
    })();
    unlock(dest, false);
    unlock(src, true);
    result
}

fn copy_plane(src: &CVPixelBuffer, dest: &CVPixelBuffer, plane: usize) -> Result<()> {
    let src_h = CVPixelBufferGetHeightOfPlane(src, plane);
    let dst_h = CVPixelBufferGetHeightOfPlane(dest, plane);
    let src_stride = CVPixelBufferGetBytesPerRowOfPlane(src, plane);
    let dst_stride = CVPixelBufferGetBytesPerRowOfPlane(dest, plane);
    let src_w = CVPixelBufferGetWidthOfPlane(src, plane);
    let dst_w = CVPixelBufferGetWidthOfPlane(dest, plane);
    if src_h != dst_h || src_w != dst_w {
        bail!("NV12 平面尺寸不一致");
    }
    let src_ptr = CVPixelBufferGetBaseAddressOfPlane(src, plane) as *const u8;
    let dst_ptr = CVPixelBufferGetBaseAddressOfPlane(dest, plane) as *mut u8;
    if src_ptr.is_null() || dst_ptr.is_null() {
        bail!("无法锁定 NV12 平面");
    }
    let row_bytes = if plane == 0 { src_w } else { src_w * 2 };
    unsafe {
        for y in 0..src_h {
            std::ptr::copy_nonoverlapping(
                src_ptr.add(y * src_stride),
                dst_ptr.add(y * dst_stride),
                row_bytes.min(src_stride).min(dst_stride),
            );
        }
    }
    Ok(())
}

fn draw_crosshair(buffer: &CVPixelBuffer, snapshot: CrosshairSnapshot) -> Result<()> {
    lock(buffer, false)?;
    let result = draw_crosshair_locked(buffer, snapshot);
    unlock(buffer, false);
    result
}

fn draw_crosshair_locked(buffer: &CVPixelBuffer, snapshot: CrosshairSnapshot) -> Result<()> {
    let width = CVPixelBufferGetWidth(buffer) as i32;
    let height = CVPixelBufferGetHeight(buffer) as i32;
    let y_stride = CVPixelBufferGetBytesPerRowOfPlane(buffer, 0);
    let uv_stride = CVPixelBufferGetBytesPerRowOfPlane(buffer, 1);
    let y_ptr = CVPixelBufferGetBaseAddressOfPlane(buffer, 0) as *mut u8;
    let uv_ptr = CVPixelBufferGetBaseAddressOfPlane(buffer, 1) as *mut u8;
    if y_ptr.is_null() || uv_ptr.is_null() {
        bail!("无法锁定 NV12 平面");
    }

    let geom = geom_for_short_side(width.min(height) as f32);
    let cx = snapshot.norm_x * (width.saturating_sub(1) as f32);
    let cy = snapshot.norm_y * (height.saturating_sub(1) as f32);
    let extent = geom.extent(snapshot.back, snapshot.pulse);
    let min_x = (cx - extent).floor().max(0.0) as i32;
    let max_x = (cx + extent).ceil().min((width - 1) as f32) as i32;
    let min_y = (cy - extent).floor().max(0.0) as i32;
    let max_y = (cy + extent).ceil().min((height - 1) as f32) as i32;

    // Walk in 2x2 pixel blocks aligned to the 4:2:0 chroma grid so thin colored rings
    // blend smoothly into both Y and UV planes without missing chroma samples.
    let start_x = min_x & !1;
    let start_y = min_y & !1;

    unsafe {
        let mut by = start_y;
        while by <= max_y {
            let mut bx = start_x;
            while bx <= max_x {
                let mut sum_u = 0.0f32;
                let mut sum_v = 0.0f32;
                let mut sum_a = 0.0f32;

                for oy in 0..2 {
                    let y = by + oy;
                    if y < 0 || y >= height {
                        continue;
                    }
                    for ox in 0..2 {
                        let x = bx + ox;
                        if x < 0 || x >= width {
                            continue;
                        }
                        let px = x as f32 + 0.5;
                        let py = y as f32 + 0.5;
                        if let Some((rgb, alpha)) =
                            sample_touch_ring(px, py, cx, cy, geom, snapshot)
                        {
                            let [sy, su, sv] = rgb_to_yuv(rgb);
                            let y_idx = y as usize * y_stride + x as usize;
                            let dst_y = *y_ptr.add(y_idx) as f32;
                            *y_ptr.add(y_idx) = lerp_u8(dst_y, sy, alpha);
                            sum_u += su * alpha;
                            sum_v += sv * alpha;
                            sum_a += alpha;
                        }
                    }
                }

                if sum_a > 0.002 {
                    let uv_x = (bx as usize) & !1;
                    let uv_y = (by as usize) / 2;
                    let uv_idx = uv_y * uv_stride + uv_x;
                    let avg_u = sum_u / sum_a;
                    let avg_v = sum_v / sum_a;
                    let avg_a = (sum_a * 0.25).clamp(0.0, 1.0);
                    let dst_u = *uv_ptr.add(uv_idx) as f32;
                    let dst_v = *uv_ptr.add(uv_idx + 1) as f32;
                    *uv_ptr.add(uv_idx) = lerp_u8(dst_u, avg_u, avg_a);
                    *uv_ptr.add(uv_idx + 1) = lerp_u8(dst_v, avg_v, avg_a);
                }

                bx += 2;
            }
            by += 2;
        }
    }
    Ok(())
}

#[derive(Clone, Copy, Default)]
struct PremulRgba {
    r: f32,
    g: f32,
    b: f32,
    a: f32,
}

impl PremulRgba {
    fn over(&mut self, rgb: [f32; 3], alpha: f32) {
        let a = alpha.clamp(0.0, 1.0);
        if a <= 0.001 {
            return;
        }
        let inv = 1.0 - a;
        self.r = rgb[0] * a + self.r * inv;
        self.g = rgb[1] * a + self.g * inv;
        self.b = rgb[2] * a + self.b * inv;
        self.a = a + self.a * inv;
    }

    fn to_straight_rgb(self) -> Option<([f32; 3], f32)> {
        if self.a <= 0.002 {
            return None;
        }
        let inv_a = 1.0 / self.a;
        Some((
            [
                (self.r * inv_a).clamp(0.0, 1.0),
                (self.g * inv_a).clamp(0.0, 1.0),
                (self.b * inv_a).clamp(0.0, 1.0),
            ],
            self.a.clamp(0.0, 1.0),
        ))
    }
}

fn sample_touch_ring(
    px: f32,
    py: f32,
    cx: f32,
    cy: f32,
    geom: CrosshairGeom,
    snapshot: CrosshairSnapshot,
) -> Option<([f32; 3], f32)> {
    let dx = px - cx;
    let dy = py - cy;
    let dist = (dx * dx + dy * dy).sqrt();
    let active = snapshot.active.clamp(0.0, 1.0);
    let back = snapshot.back.clamp(0.0, 1.0);
    let effect = active.max(back);
    let effect_rgb = if active + back > 1e-4 {
        lerp_rgb(ACTIVE_RGB, BACK_RGB, back / (active + back))
    } else {
        ACTIVE_RGB
    };
    let ring_r = geom.ring_radius(active, back);
    let center_r = geom.active_center_radius(active);
    let stroke = geom.active_stroke(effect);
    let outer_r = ring_r + stroke * 0.5;
    let tint = lerp_rgb(IDLE_RGB, effect_rgb, effect);
    let border_rgb = lerp_rgb(tint, lerp_rgb(BACK_RGB, IDLE_RGB, 0.28), back);
    let fill_alpha = lerp(lerp(0.18, 0.22, active), 0.78, back);

    let mut acc = PremulRgba::default();

    // 1. Borderless click/back ripple (behind the main touch ring).
    if let Some((pulse, kind)) = snapshot.pulse {
        let (pr, ps, pa) = geom.pulse_state(pulse);
        if pa > 0.002 {
            let ripple_rgb = match kind {
                PulseKind::Touch => ACTIVE_RGB,
                PulseKind::Back => BACK_RGB,
            };
            acc.over(ripple_rgb, coverage_ring(dist, pr, ps) * pa);
        }
    }

    // 2. Soft neutral ambient drop shadow + active/back outer glow.
    let dy_shadow = dy - geom.shadow_offset_y;
    let dist_shadow = (dx * dx + dy_shadow * dy_shadow).sqrt();
    let shadow_d = (dist_shadow - outer_r).max(0.0);
    let shadow_a = lerp(0.16, 0.07, effect) * soft_falloff(shadow_d, geom.shadow_blur);
    acc.over(SHADOW_RGB, shadow_a);

    if effect > 0.005 {
        let glow_d = (dist - (outer_r + 0.5 * geom.scale)).max(0.0);
        let glow_a = 0.36 * effect * soft_falloff(glow_d, geom.glow_blur);
        acc.over(effect_rgb, glow_a);
    }

    // 3. Main frosted-glass / blue-badge fill + crisp ring border.
    acc.over(tint, coverage_disk(dist, ring_r) * fill_alpha);
    acc.over(
        border_rgb,
        coverage_ring(dist, ring_r, stroke) * lerp(0.94, 0.98, effect),
    );

    // 4. Delicate outer contrast hairline (keeps white ring crisp on white UI without cartoon outline).
    let contrast_r = outer_r + geom.contrast_stroke * 0.5;
    let contrast_a = lerp(0.24, 0.08, effect);
    acc.over(
        CONTRAST_RGB,
        coverage_ring(dist, contrast_r, geom.contrast_stroke) * contrast_a,
    );

    // 5. Center micro pinpoint dot with subtle local shadow (fades out while back icon shows).
    let dot_vis = (1.0 - back * 1.6).clamp(0.0, 1.0);
    if dot_vis > 0.005 {
        let dy_dot = dy - 0.5 * geom.scale;
        let dist_dot = (dx * dx + dy_dot * dy_dot).sqrt();
        let dot_shadow_d = (dist_dot - center_r).max(0.0);
        let dot_shadow_a =
            lerp(0.32, 0.14, active) * dot_vis * soft_falloff(dot_shadow_d, 2.5 * geom.scale);
        acc.over(SHADOW_RGB, dot_shadow_a);
        acc.over(
            tint,
            coverage_disk(dist, center_r) * lerp(0.96, 1.0, active) * dot_vis,
        );
    }

    // 6. Internal crisp white back chevron matching `icons::BACK_INDICATOR`.
    if back > 0.005 {
        let icon_size = geom.back_icon_size();
        let unit = icon_size / 24.0;
        let lx = dx - geom.back_nudge_x(snapshot.back_progress);
        let ly = dy;
        let top = (2.5 * unit, -5.5 * unit);
        let mid = (-3.0 * unit, 0.0);
        let bot = (2.5 * unit, 5.5 * unit);
        let d_chevron = sd_segment(lx, ly, top.0, top.1, mid.0, mid.1)
            .min(sd_segment(lx, ly, mid.0, mid.1, bot.0, bot.1));
        let half_stroke = 1.2 * unit;
        let cov = (half_stroke + 0.55 - d_chevron).clamp(0.0, 1.0);
        if cov > 0.002 {
            acc.over(IDLE_RGB, cov * 0.98 * back);
        }
    }

    acc.to_straight_rgb()
}

fn sd_segment(px: f32, py: f32, ax: f32, ay: f32, bx: f32, by: f32) -> f32 {
    let pax = px - ax;
    let pay = py - ay;
    let bax = bx - ax;
    let bay = by - ay;
    let denom = bax * bax + bay * bay;
    let h = if denom > f32::EPSILON {
        ((pax * bax + pay * bay) / denom).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let rx = pax - bax * h;
    let ry = pay - bay * h;
    (rx * rx + ry * ry).sqrt()
}

fn soft_falloff(dist: f32, blur: f32) -> f32 {
    if blur <= f32::EPSILON {
        return if dist <= 0.0 { 1.0 } else { 0.0 };
    }
    let t = (dist / blur).clamp(0.0, 1.0);
    (1.0 - t).powf(2.2)
}

fn coverage_disk(dist: f32, radius: f32) -> f32 {
    (radius + 0.55 - dist).clamp(0.0, 1.0)
}

fn coverage_ring(dist: f32, radius: f32, stroke: f32) -> f32 {
    let half = stroke * 0.5;
    (half + 0.55 - (dist - radius).abs()).clamp(0.0, 1.0)
}

fn lerp_u8(src: f32, dst: f32, alpha: f32) -> u8 {
    (src + (dst - src) * alpha.clamp(0.0, 1.0))
        .round()
        .clamp(0.0, 255.0) as u8
}

fn lock(buffer: &CVPixelBuffer, read_only: bool) -> Result<()> {
    let flags = if read_only {
        CVPixelBufferLockFlags::ReadOnly
    } else {
        CVPixelBufferLockFlags(0)
    };
    let status = unsafe { CVPixelBufferLockBaseAddress(buffer, flags) };
    if status != 0 {
        bail!("无法锁定像素缓冲: {status}");
    }
    Ok(())
}

fn unlock(buffer: &CVPixelBuffer, read_only: bool) {
    let flags = if read_only {
        CVPixelBufferLockFlags::ReadOnly
    } else {
        CVPixelBufferLockFlags(0)
    };
    unsafe {
        CVPixelBufferUnlockBaseAddress(buffer, flags);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quick_tap_animates_ripple_and_smooth_release() {
        let state = SharedPointerState::new();
        state.set_enabled(true);
        state.set_hover(Some((0.5, 0.5)));

        let t0 = Instant::now();
        state.press_at(t0);
        let s0 = state.snapshot(t0).unwrap();
        assert_eq!(s0.pulse, Some((0.0, PulseKind::Touch)));
        assert!(state.is_animating(t0));

        // Quick 20ms tap release still guarantees visible coral highlight.
        let t_rel = t0 + Duration::from_millis(20);
        state.release_at(t_rel);
        let s_rel = state.snapshot(t_rel).unwrap();
        assert!(s_rel.active >= 0.9, "quick tap active={}", s_rel.active);
        assert!(s_rel.pulse.is_some());

        // Mid-release: fading back smoothly while ripple continues.
        let t_mid = t_rel + Duration::from_millis(90);
        let s_mid = state.snapshot(t_mid).unwrap();
        assert!(s_mid.active > 0.0 && s_mid.active < s_rel.active);
        assert!(s_mid.pulse.is_some());
        assert!(state.is_animating(t_mid));

        // After ripple & release complete: back to idle, no longer animating.
        let t_end = t0 + Duration::from_millis(400);
        let s_end = state.snapshot(t_end).unwrap();
        assert_eq!(s_end.active, 0.0);
        assert_eq!(s_end.pulse, None);
        assert!(!state.is_animating(t_end));
    }

    #[test]
    fn long_press_finishes_ripple_and_settles_without_spinning() {
        let state = SharedPointerState::new();
        state.set_enabled(true);
        state.set_hover(Some((0.3, 0.7)));

        let t0 = Instant::now();
        state.press_at(t0);

        // Held past CLICK_PULSE: stays fully active, ripple completed, no idle animation spin.
        let t_hold = t0 + Duration::from_millis(500);
        let s_hold = state.snapshot(t_hold).unwrap();
        assert!((s_hold.active - 1.0).abs() < 1e-4);
        assert_eq!(s_hold.pulse, None);
        assert!(!state.is_animating(t_hold));

        // Releasing after long press smoothly fades back over RELEASE_FADE without firing a stale ripple.
        state.release_at(t_hold);
        assert!(state.is_animating(t_hold + Duration::from_millis(60)));
        let s_after_rel = state.snapshot(t_hold + Duration::from_millis(60)).unwrap();
        assert!(s_after_rel.active > 0.0 && s_after_rel.active < 1.0);
        assert_eq!(s_after_rel.pulse, None);
        assert!(!state.is_animating(t_hold + Duration::from_millis(200)));
    }

    #[test]
    fn pulse_state_eases_out_and_thins_cleanly() {
        let geom = geom_for_short_side(420.0);
        let (r0, s0, a0) = geom.pulse_state(0.0);
        let (rm, sm, am) = geom.pulse_state(0.5);
        let (r1, s1, a1) = geom.pulse_state(1.0);

        assert!((r0 - geom.ring_r).abs() < 1e-4);
        assert!((r1 - geom.pulse_max_r).abs() < 1e-4);
        // Ease-out cubic covers >75% of distance by halfway.
        assert!(rm > (geom.ring_r + geom.pulse_max_r) * 0.5);
        assert!(s0 > sm && sm > s1);
        assert!(a0 > am && am > a1 && a1.abs() < 1e-5);
        assert!(geom.extent(0.0, Some((1.0, PulseKind::Touch))) >= geom.pulse_max_r + 1.0);
    }

    #[test]
    fn touch_ring_sampling_preserves_bright_center_and_coral_ripple() {
        let geom = geom_for_short_side(420.0);
        let idle = CrosshairSnapshot {
            norm_x: 0.5,
            norm_y: 0.5,
            active: 0.0,
            back: 0.0,
            back_progress: None,
            pulse: None,
        };
        let (center_rgb, center_a) = sample_touch_ring(100.0, 100.0, 100.0, 100.0, geom, idle)
            .expect("center dot should be visible");
        assert!(center_a > 0.95);
        assert!(center_rgb[0] > 0.9 && center_rgb[1] > 0.9 && center_rgb[2] > 0.9);

        let clicked = CrosshairSnapshot {
            norm_x: 0.5,
            norm_y: 0.5,
            active: 1.0,
            back: 0.0,
            back_progress: None,
            pulse: Some((0.5, PulseKind::Touch)),
        };
        let (pr, _, _) = geom.pulse_state(0.5);
        let (ripple_rgb, ripple_a) =
            sample_touch_ring(100.0 + pr, 100.0, 100.0, 100.0, geom, clicked)
                .expect("ripple ring should be visible");
        assert!(ripple_a > 0.1);
        // Pure coral ripple (no dark outline contaminating it): R >> G, B.
        assert!(ripple_rgb[0] > 0.85 && ripple_rgb[0] > ripple_rgb[1] * 1.8);
    }

    #[test]
    fn back_trigger_animates_blue_envelope_and_restores_cleanly() {
        let state = SharedPointerState::new();
        state.set_enabled(true);
        state.set_hover(Some((0.5, 0.5)));

        let t0 = Instant::now();
        state.trigger_back_at(t0);
        let s0 = state.snapshot(t0).unwrap();
        assert_eq!(s0.pulse, Some((0.0, PulseKind::Back)));
        assert_eq!(s0.back_progress, Some(0.0));
        assert!(state.is_animating(t0));

        // During hold window (~120ms): peak blue intensity and active blue ripple.
        let t_hold = t0 + Duration::from_millis(120);
        let s_hold = state.snapshot(t_hold).unwrap();
        assert!((s_hold.back - 1.0).abs() < 1e-4, "back={}", s_hold.back);
        assert!(s_hold.pulse.is_some_and(|(_, kind)| kind == PulseKind::Back));
        assert!(state.is_animating(t_hold));

        // During restore fade (~320ms): smoothly fading back towards idle.
        let t_fade = t0 + Duration::from_millis(320);
        let s_fade = state.snapshot(t_fade).unwrap();
        assert!(s_fade.back > 0.0 && s_fade.back < 1.0, "back={}", s_fade.back);
        assert!(state.is_animating(t_fade));

        // After BACK_PULSE completes: fully back to idle, no idle spin.
        let t_end = t0 + Duration::from_millis(450);
        let s_end = state.snapshot(t_end).unwrap();
        assert_eq!(s_end.back, 0.0);
        assert_eq!(s_end.back_progress, None);
        assert_eq!(s_end.pulse, None);
        assert!(!state.is_animating(t_end));
    }

    #[test]
    fn rapid_back_and_left_click_override_cleanly() {
        let state = SharedPointerState::new();
        state.set_enabled(true);
        state.set_hover(Some((0.5, 0.5)));

        let t0 = Instant::now();
        state.trigger_back_at(t0);
        // Rapid second back at 280ms smoothly continues from current intensity without dropping to 0.
        let t_re = t0 + Duration::from_millis(280);
        let before_re = state.snapshot(t_re).unwrap().back;
        assert!(before_re > 0.1);
        state.trigger_back_at(t_re);
        let at_re = state.snapshot(t_re).unwrap();
        assert!((at_re.back - before_re).abs() < 1e-4);
        assert_eq!(at_re.pulse, Some((0.0, PulseKind::Back)));

        // Left-click during back animation immediately switches to red touch feedback.
        let t_click = t_re + Duration::from_millis(80);
        state.press_at(t_click);
        let s_click = state.snapshot(t_click).unwrap();
        assert_eq!(s_click.back, 0.0);
        assert_eq!(s_click.back_progress, None);
        assert_eq!(s_click.pulse, Some((0.0, PulseKind::Touch)));
    }

    #[test]
    fn back_ring_sampling_renders_blue_badge_white_chevron_and_blue_ripple() {
        let geom = geom_for_short_side(420.0);
        let snapshot = CrosshairSnapshot {
            norm_x: 0.5,
            norm_y: 0.5,
            active: 0.0,
            back: 1.0,
            back_progress: Some(0.35),
            pulse: Some((0.5, PulseKind::Back)),
        };

        // Apex of chevron `‹` at (-3.0/24 * icon_size, 0) renders bright white.
        let unit = geom.back_icon_size() / 24.0;
        let (apex_rgb, apex_a) =
            sample_touch_ring(100.0 - 3.0 * unit, 100.0, 100.0, 100.0, geom, snapshot)
                .expect("back chevron apex should be visible");
        assert!(apex_a > 0.95);
        assert!(apex_rgb[0] > 0.9 && apex_rgb[1] > 0.9 && apex_rgb[2] > 0.9);

        // Interior of blue badge away from chevron renders vivid blue (B >> R).
        let (badge_rgb, badge_a) =
            sample_touch_ring(100.0 - 7.5 * geom.scale, 100.0, 100.0, 100.0, geom, snapshot)
                .expect("blue badge fill should be visible");
        assert!(badge_a > 0.7);
        assert!(badge_rgb[2] > 0.85 && badge_rgb[2] > badge_rgb[0] * 2.5);

        // Expanding ripple is pure blue (B >> R).
        let (pr, _, _) = geom.pulse_state(0.5);
        let (ripple_rgb, ripple_a) =
            sample_touch_ring(100.0 + pr, 100.0, 100.0, 100.0, geom, snapshot)
                .expect("blue ripple ring should be visible");
        assert!(ripple_a > 0.1);
        assert!(ripple_rgb[2] > 0.85 && ripple_rgb[2] > ripple_rgb[0] * 2.5);
    }
}
