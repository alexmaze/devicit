use std::ptr::NonNull;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow, bail};
use objc2_core_foundation::{CFDictionary, CFNumber, CFRetained, CFString, CFType, Type};
use objc2_core_video::{
    CVPixelBuffer, CVPixelBufferCreate, CVPixelBufferGetBaseAddressOfPlane,
    CVPixelBufferGetBytesPerRowOfPlane, CVPixelBufferGetHeight, CVPixelBufferGetHeightOfPlane,
    CVPixelBufferGetPixelFormatType, CVPixelBufferGetPlaneCount, CVPixelBufferGetWidth,
    CVPixelBufferGetWidthOfPlane, CVPixelBufferLockBaseAddress, CVPixelBufferLockFlags,
    CVPixelBufferUnlockBaseAddress, kCVPixelBufferIOSurfacePropertiesKey,
    kCVPixelBufferMetalCompatibilityKey, kCVPixelBufferPixelFormatTypeKey,
    kCVPixelFormatType_420YpCbCr8BiPlanarFullRange,
};
use parking_lot::Mutex;

use crate::decoder::PixelBuffer;

pub const CLICK_PULSE: Duration = Duration::from_millis(260);

const NORMAL_RGB: [f32; 3] = [0.96, 0.97, 0.98];
const HIGHLIGHT_RGB: [f32; 3] = [1.0, 0.35, 0.28];
const OUTLINE_RGB: [f32; 3] = [0.06, 0.07, 0.09];

#[derive(Clone, Copy, Debug)]
pub struct CrosshairGeom {
    pub arm_len: f32,
    pub gap: f32,
    pub ring_r: f32,
    pub stroke: f32,
    pub outline: f32,
    pub center_r: f32,
    pub pulse_max_r: f32,
}

impl CrosshairGeom {
    pub fn extent(self, pulse: Option<f32>) -> f32 {
        let mut r = self.arm_len + self.outline + 2.0;
        if let Some(p) = pulse {
            r = r.max(self.pulse_radius(p) + self.stroke + self.outline + 2.0);
        }
        r
    }

    pub fn pulse_radius(self, pulse: f32) -> f32 {
        let t = pulse.clamp(0.0, 1.0);
        self.ring_r + (self.pulse_max_r - self.ring_r) * t
    }
}

pub fn geom_for_short_side(short_side: f32) -> CrosshairGeom {
    let s = (short_side / 420.0).clamp(0.72, 2.4);
    CrosshairGeom {
        arm_len: 13.0 * s,
        gap: 4.2 * s,
        ring_r: 6.4 * s,
        stroke: 1.55 * s,
        outline: 1.15 * s,
        center_r: 1.55 * s,
        pulse_max_r: 18.0 * s,
    }
}

#[derive(Clone, Copy, Debug)]
pub struct CrosshairSnapshot {
    pub norm_x: f32,
    pub norm_y: f32,
    pub highlighted: bool,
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
    click_started_at: Option<Instant>,
    click_flash_until: Option<Instant>,
    version: u64,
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
                click_started_at: None,
                click_flash_until: None,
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
            state.pressed = false;
            state.click_started_at = None;
            state.click_flash_until = None;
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
        let mut state = self.inner.lock();
        let now = Instant::now();
        state.pressed = true;
        state.click_started_at = Some(now);
        state.click_flash_until = Some(now + CLICK_PULSE);
        state.version = state.version.wrapping_add(1);
    }

    pub fn release(&self) {
        let mut state = self.inner.lock();
        if !state.pressed {
            return;
        }
        state.pressed = false;
        let now = Instant::now();
        state.click_flash_until = Some(now + CLICK_PULSE);
        if state.click_started_at.is_none() {
            state.click_started_at = Some(now);
        }
        state.version = state.version.wrapping_add(1);
    }

    pub fn reset(&self) {
        let mut state = self.inner.lock();
        state.inside = false;
        state.pressed = false;
        state.click_started_at = None;
        state.click_flash_until = None;
        state.version = state.version.wrapping_add(1);
    }

    pub fn version(&self) -> u64 {
        self.inner.lock().version
    }

    pub fn is_animating(&self, now: Instant) -> bool {
        let state = self.inner.lock();
        if !state.enabled {
            return false;
        }
        if state.pressed {
            return true;
        }
        state.click_flash_until.is_some_and(|until| now < until)
    }

    pub fn snapshot(&self, now: Instant) -> Option<CrosshairSnapshot> {
        let state = self.inner.lock();
        if !state.enabled || !state.inside {
            return None;
        }
        let flashing = state.click_flash_until.is_some_and(|until| now < until);
        let highlighted = state.pressed || flashing;
        let pulse = if highlighted {
            let started = state.click_started_at.unwrap_or(now);
            let elapsed = now.saturating_duration_since(started);
            if state.pressed {
                Some((elapsed.as_secs_f32() / CLICK_PULSE.as_secs_f32()).clamp(0.0, 1.0) * 0.45)
            } else {
                Some((elapsed.as_secs_f32() / CLICK_PULSE.as_secs_f32()).clamp(0.0, 1.0))
            }
        } else {
            None
        };
        Some(CrosshairSnapshot {
            norm_x: state.norm_x,
            norm_y: state.norm_y,
            highlighted,
            pulse,
        })
    }
}

pub fn composite_crosshair_nv12(
    src: &CVPixelBuffer,
    snapshot: Option<CrosshairSnapshot>,
) -> Result<PixelBuffer> {
    let format = CVPixelBufferGetPixelFormatType(src);
    if format != kCVPixelFormatType_420YpCbCr8BiPlanarFullRange {
        bail!("仅支持 NV12 Full-Range 像素合成");
    }
    if CVPixelBufferGetPlaneCount(src) < 2 {
        bail!("像素缓冲不是双平面 NV12");
    }
    let width = CVPixelBufferGetWidth(src);
    let height = CVPixelBufferGetHeight(src);
    if width == 0 || height == 0 {
        bail!("像素缓冲尺寸无效");
    }
    let dest = create_full_range_buffer(width, height)?;
    copy_nv12(src, &dest)?;
    if let Some(snapshot) = snapshot {
        draw_crosshair(&dest, snapshot)?;
    }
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
    let color = if snapshot.highlighted {
        HIGHLIGHT_RGB
    } else {
        NORMAL_RGB
    };
    let stroke = if snapshot.highlighted {
        geom.stroke * 1.28
    } else {
        geom.stroke
    };
    let extent = geom.extent(snapshot.pulse);
    let min_x = (cx - extent).floor() as i32;
    let max_x = (cx + extent).ceil() as i32;
    let min_y = (cy - extent).floor() as i32;
    let max_y = (cy + extent).ceil() as i32;

    unsafe {
        for y in min_y.max(0)..=max_y.min(height - 1) {
            for x in min_x.max(0)..=max_x.min(width - 1) {
                let px = x as f32 + 0.5;
                let py = y as f32 + 0.5;
                if let Some((rgb, alpha)) =
                    sample_crosshair(px, py, cx, cy, geom, stroke, color, snapshot.pulse)
                {
                    blend_nv12(
                        y_ptr, uv_ptr, y_stride, uv_stride, width, height, x, y, rgb, alpha,
                    );
                }
            }
        }
    }
    Ok(())
}

fn sample_crosshair(
    px: f32,
    py: f32,
    cx: f32,
    cy: f32,
    geom: CrosshairGeom,
    stroke: f32,
    color: [f32; 3],
    pulse: Option<f32>,
) -> Option<([f32; 3], f32)> {
    let dx = px - cx;
    let dy = py - cy;
    let dist = (dx * dx + dy * dy).sqrt();
    let outline = stroke + geom.outline;

    let mut best: Option<([f32; 3], f32)> = None;
    let mut consider = |rgb: [f32; 3], alpha: f32| {
        if alpha <= 0.01 {
            return;
        }
        match best {
            Some((_, a)) if a >= alpha => {}
            _ => best = Some((rgb, alpha.min(1.0))),
        }
    };

    // Dark outline under the compact crosshair so it stays visible on white/black UI.
    consider(OUTLINE_RGB, coverage_ring(dist, geom.ring_r, outline));
    consider(
        OUTLINE_RGB,
        coverage_disk(dist, geom.center_r + geom.outline * 0.7),
    );
    consider(
        OUTLINE_RGB,
        coverage_arms(dx, dy, geom.gap, geom.arm_len, outline),
    );

    consider(color, coverage_ring(dist, geom.ring_r, stroke));
    consider(color, coverage_disk(dist, geom.center_r));
    consider(color, coverage_arms(dx, dy, geom.gap, geom.arm_len, stroke));

    if let Some(pulse) = pulse {
        let radius = geom.pulse_radius(pulse);
        let fade = (1.0 - pulse.clamp(0.0, 1.0)).powf(1.15);
        consider(OUTLINE_RGB, coverage_ring(dist, radius, outline) * fade);
        consider(color, coverage_ring(dist, radius, stroke) * fade * 0.95);
    }

    best
}

fn coverage_disk(dist: f32, radius: f32) -> f32 {
    (radius + 0.6 - dist).clamp(0.0, 1.0)
}

fn coverage_ring(dist: f32, radius: f32, stroke: f32) -> f32 {
    let half = stroke * 0.5;
    (half + 0.55 - (dist - radius).abs()).clamp(0.0, 1.0)
}

fn coverage_arms(dx: f32, dy: f32, gap: f32, arm_len: f32, stroke: f32) -> f32 {
    let h = coverage_segment(dx, dy, gap, 0.0, arm_len, 0.0, stroke)
        .max(coverage_segment(dx, dy, -gap, 0.0, -arm_len, 0.0, stroke));
    let v = coverage_segment(dx, dy, 0.0, gap, 0.0, arm_len, stroke)
        .max(coverage_segment(dx, dy, 0.0, -gap, 0.0, -arm_len, stroke));
    h.max(v)
}

fn coverage_segment(px: f32, py: f32, x0: f32, y0: f32, x1: f32, y1: f32, stroke: f32) -> f32 {
    let dist = dist_to_segment(px, py, x0, y0, x1, y1);
    (stroke * 0.5 + 0.55 - dist).clamp(0.0, 1.0)
}

fn dist_to_segment(px: f32, py: f32, x0: f32, y0: f32, x1: f32, y1: f32) -> f32 {
    let vx = x1 - x0;
    let vy = y1 - y0;
    let wx = px - x0;
    let wy = py - y0;
    let len2 = vx * vx + vy * vy;
    let t = if len2 <= f32::EPSILON {
        0.0
    } else {
        ((wx * vx + wy * vy) / len2).clamp(0.0, 1.0)
    };
    let dx = px - (x0 + t * vx);
    let dy = py - (y0 + t * vy);
    (dx * dx + dy * dy).sqrt()
}

unsafe fn blend_nv12(
    y_ptr: *mut u8,
    uv_ptr: *mut u8,
    y_stride: usize,
    uv_stride: usize,
    width: i32,
    height: i32,
    x: i32,
    y: i32,
    rgb: [f32; 3],
    alpha: f32,
) {
    if x < 0 || y < 0 || x >= width || y >= height || alpha <= 0.0 {
        return;
    }
    let (sy, su, sv) = rgb_to_yuv(rgb);
    let y_idx = y as usize * y_stride + x as usize;
    let dst_y = unsafe { *y_ptr.add(y_idx) } as f32;
    unsafe {
        *y_ptr.add(y_idx) = lerp_u8(dst_y, sy, alpha);
    }

    let uv_x = (x as usize) & !1;
    let uv_y = (y as usize) / 2;
    let uv_idx = uv_y * uv_stride + uv_x;
    let dst_u = unsafe { *uv_ptr.add(uv_idx) } as f32;
    let dst_v = unsafe { *uv_ptr.add(uv_idx + 1) } as f32;
    // UV is subsampled; blend a bit softer so the chroma plane doesn't sparkle.
    let chroma_a = (alpha * 0.85).min(1.0);
    unsafe {
        *uv_ptr.add(uv_idx) = lerp_u8(dst_u, su, chroma_a);
        *uv_ptr.add(uv_idx + 1) = lerp_u8(dst_v, sv, chroma_a);
    }
}

fn rgb_to_yuv(rgb: [f32; 3]) -> (f32, f32, f32) {
    let r = rgb[0] * 255.0;
    let g = rgb[1] * 255.0;
    let b = rgb[2] * 255.0;
    let y = 0.299 * r + 0.587 * g + 0.114 * b;
    let u = -0.168736 * r - 0.331264 * g + 0.5 * b + 128.0;
    let v = 0.5 * r - 0.418688 * g - 0.081312 * b + 128.0;
    (y, u, v)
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

fn create_full_range_buffer(width: usize, height: usize) -> Result<CFRetained<CVPixelBuffer>> {
    let format = CFNumber::new_i32(kCVPixelFormatType_420YpCbCr8BiPlanarFullRange as i32);
    let metal = CFNumber::new_i32(1);
    let iosurface = CFDictionary::<CFString, CFType>::from_slices(&[], &[]);
    let keys = unsafe {
        [
            kCVPixelBufferPixelFormatTypeKey,
            kCVPixelBufferIOSurfacePropertiesKey,
            kCVPixelBufferMetalCompatibilityKey,
        ]
    };
    let format_ty: &CFType = &format;
    let iosurface_ty: &CFType = &iosurface;
    let metal_ty: &CFType = &metal;
    let values = [format_ty, iosurface_ty, metal_ty];
    let attrs = CFDictionary::from_slices(&keys, &values);
    let mut ptr: *mut CVPixelBuffer = std::ptr::null_mut();
    let attrs_opaque =
        unsafe { &*(&*attrs as *const CFDictionary<CFString, CFType>).cast::<CFDictionary>() };
    let status = unsafe {
        CVPixelBufferCreate(
            None,
            width,
            height,
            kCVPixelFormatType_420YpCbCr8BiPlanarFullRange,
            Some(attrs_opaque),
            NonNull::new(&mut ptr).unwrap(),
        )
    };
    if status != 0 || ptr.is_null() {
        bail!("无法创建合成像素缓冲: {status}");
    }
    cf_from_create(ptr)
}

fn cf_from_create<T: Type>(ptr: *mut T) -> Result<CFRetained<T>> {
    let ptr = NonNull::new(ptr).ok_or_else(|| anyhow!("CoreFoundation 返回空指针"))?;
    Ok(unsafe { CFRetained::from_raw(ptr) })
}
