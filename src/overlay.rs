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
const PRESS_SETTLE: Duration = Duration::from_millis(90);
const RELEASE_FADE: Duration = Duration::from_millis(180);

const IDLE_RGB: [f32; 3] = [1.0, 1.0, 1.0];
const ACTIVE_RGB: [f32; 3] = [1.0, 90.0 / 255.0, 95.0 / 255.0];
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

impl CrosshairGeom {
    pub fn active_ring_radius(self, active: f32) -> f32 {
        self.ring_r * (1.0 - 0.16 * active.clamp(0.0, 1.0))
    }

    pub fn active_center_radius(self, active: f32) -> f32 {
        self.center_r * (1.0 + 0.18 * active.clamp(0.0, 1.0))
    }

    pub fn active_stroke(self, active: f32) -> f32 {
        self.stroke * (1.0 + 0.12 * active.clamp(0.0, 1.0))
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

    pub fn extent(self, pulse: Option<f32>) -> f32 {
        let halo = self.glow_blur.max(self.shadow_blur + self.shadow_offset_y);
        let mut r = self.ring_r + self.stroke * 0.5 + self.contrast_stroke + halo + 2.0;
        if let Some(p) = pulse {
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
    /// Optional 0.0 -> 1.0 linear progress of the touch-down ripple.
    pub pulse: Option<f32>,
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

    fn pulse_at(&self, now: Instant) -> Option<f32> {
        let started = self.ripple_started_at?;
        let raw =
            now.saturating_duration_since(started).as_secs_f32() / CLICK_PULSE.as_secs_f32();
        if raw < 1.0 {
            Some(raw.clamp(0.0, 1.0))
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
        state.ripple_started_at = Some(now);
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
        ripple_active || press_active || release_active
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
    let extent = geom.extent(snapshot.pulse);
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
    let ring_r = geom.active_ring_radius(active);
    let center_r = geom.active_center_radius(active);
    let stroke = geom.active_stroke(active);
    let outer_r = ring_r + stroke * 0.5;
    let tint = lerp_rgb(IDLE_RGB, ACTIVE_RGB, active);

    let mut acc = PremulRgba::default();

    // 1. Borderless coral click ripple (behind the main touch ring).
    if let Some(pulse) = snapshot.pulse {
        let (pr, ps, pa) = geom.pulse_state(pulse);
        if pa > 0.002 {
            acc.over(ACTIVE_RGB, coverage_ring(dist, pr, ps) * pa);
        }
    }

    // 2. Soft neutral ambient drop shadow + active coral outer glow.
    let dy_shadow = dy - geom.shadow_offset_y;
    let dist_shadow = (dx * dx + dy_shadow * dy_shadow).sqrt();
    let shadow_d = (dist_shadow - outer_r).max(0.0);
    let shadow_a = lerp(0.16, 0.07, active) * soft_falloff(shadow_d, geom.shadow_blur);
    acc.over(SHADOW_RGB, shadow_a);

    if active > 0.005 {
        let glow_d = (dist - (outer_r + 0.5 * geom.scale)).max(0.0);
        let glow_a = 0.36 * active * soft_falloff(glow_d, geom.glow_blur);
        acc.over(ACTIVE_RGB, glow_a);
    }

    // 3. Main frosted-glass fill + crisp ring border.
    acc.over(tint, coverage_disk(dist, ring_r) * lerp(0.18, 0.22, active));
    acc.over(
        tint,
        coverage_ring(dist, ring_r, stroke) * lerp(0.94, 0.98, active),
    );

    // 4. Delicate outer contrast hairline (keeps white ring crisp on white UI without cartoon outline).
    let contrast_r = outer_r + geom.contrast_stroke * 0.5;
    let contrast_a = lerp(0.24, 0.08, active);
    acc.over(
        CONTRAST_RGB,
        coverage_ring(dist, contrast_r, geom.contrast_stroke) * contrast_a,
    );

    // 5. Center micro pinpoint dot with subtle local shadow.
    let dy_dot = dy - 0.5 * geom.scale;
    let dist_dot = (dx * dx + dy_dot * dy_dot).sqrt();
    let dot_shadow_d = (dist_dot - center_r).max(0.0);
    let dot_shadow_a = lerp(0.32, 0.14, active) * soft_falloff(dot_shadow_d, 2.5 * geom.scale);
    acc.over(SHADOW_RGB, dot_shadow_a);
    acc.over(
        tint,
        coverage_disk(dist, center_r) * lerp(0.96, 1.0, active),
    );

    acc.to_straight_rgb()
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
        assert_eq!(s0.pulse, Some(0.0));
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
        assert!(geom.extent(Some(1.0)) >= geom.pulse_max_r + 1.0);
    }

    #[test]
    fn touch_ring_sampling_preserves_bright_center_and_coral_ripple() {
        let geom = geom_for_short_side(420.0);
        let idle = CrosshairSnapshot {
            norm_x: 0.5,
            norm_y: 0.5,
            active: 0.0,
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
            pulse: Some(0.5),
        };
        let (pr, _, _) = geom.pulse_state(0.5);
        let (ripple_rgb, ripple_a) =
            sample_touch_ring(100.0 + pr, 100.0, 100.0, 100.0, geom, clicked)
                .expect("ripple ring should be visible");
        assert!(ripple_a > 0.1);
        // Pure coral ripple (no dark outline contaminating it): R >> G, B.
        assert!(ripple_rgb[0] > 0.85 && ripple_rgb[0] > ripple_rgb[1] * 1.8);
    }
}
