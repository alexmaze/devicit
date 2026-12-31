use std::cell::Cell;
use std::rc::Rc;
use std::time::{Duration, Instant};

use gpui::{
    BoxShadow, Bounds, Context, DevicePixels, Hsla, IntoElement, ObjectFit, ParentElement, Pixels,
    Render, Rgba, Styled, Window, div, hsla, prelude::*, px, rgb, size, svg,
};

use crate::decoder::{DecodedFrame, PixelBuffer};
use crate::icons;
use crate::overlay::{CrosshairSnapshot, PulseKind, SharedPointerState, geom_for_short_side};
use crate::theme;

const SHUTTER_FLASH_DURATION: Duration = Duration::from_millis(180);

/// Dedicated GPUI Entity for rendering only the video surface and optional GPU-primitive crosshair.
/// Keeps high-frequency (60-120fps) frame swaps and mouse-hover crosshair updates isolated from
/// rebuilding the rest of `DevicitApp` (titlebar, side rail, SVG icons, quality bar, footer).
pub(super) struct VideoSurfaceView {
    frame: Option<PixelBuffer>,
    frame_w: u32,
    frame_h: u32,
    pointer: SharedPointerState,
    crosshair_enabled: bool,
    video_bounds: Rc<Cell<Bounds<Pixels>>>,
    flash_started: Option<Instant>,
}

impl VideoSurfaceView {
    pub fn new(
        pointer: SharedPointerState,
        crosshair_enabled: bool,
        video_bounds: Rc<Cell<Bounds<Pixels>>>,
    ) -> Self {
        Self {
            frame: None,
            frame_w: 0,
            frame_h: 0,
            pointer,
            crosshair_enabled,
            video_bounds,
            flash_started: None,
        }
    }

    pub fn trigger_shutter_flash(&mut self, cx: &mut Context<Self>) {
        self.flash_started = Some(Instant::now());
        cx.notify();
    }

    /// Advances the shutter flash animation. Returns `true` while still flashing.
    pub fn tick_flash(&mut self, now: Instant, cx: &mut Context<Self>) -> bool {
        let Some(started) = self.flash_started else {
            return false;
        };
        if now.saturating_duration_since(started) < SHUTTER_FLASH_DURATION {
            cx.notify();
            true
        } else {
            self.flash_started = None;
            cx.notify();
            false
        }
    }

    pub fn set_frame(&mut self, frame: DecodedFrame, cx: &mut Context<Self>) {
        self.frame_w = frame.width;
        self.frame_h = frame.height;
        self.frame = Some(frame.buffer);
        cx.notify();
    }

    pub fn clear_frame(&mut self, cx: &mut Context<Self>) {
        self.frame = None;
        cx.notify();
    }

    pub fn set_crosshair_enabled(&mut self, enabled: bool, cx: &mut Context<Self>) {
        if self.crosshair_enabled != enabled {
            self.crosshair_enabled = enabled;
            cx.notify();
        }
    }

    fn rendered_local_bounds(&self) -> Option<Bounds<Pixels>> {
        if self.frame_w == 0 || self.frame_h == 0 {
            return None;
        }
        let outer = self.video_bounds.get();
        if outer.size.width <= px(0.) || outer.size.height <= px(0.) {
            return None;
        }
        let local_outer = Bounds {
            origin: gpui::point(px(0.), px(0.)),
            size: outer.size,
        };
        Some(ObjectFit::Contain.get_bounds(
            local_outer,
            size(
                DevicePixels(self.frame_w as i32),
                DevicePixels(self.frame_h as i32),
            ),
        ))
    }
}

impl Render for VideoSurfaceView {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        let bounds_cell = self.video_bounds.clone();
        let frame = self.frame.clone();
        let now = Instant::now();
        let crosshair = if self.crosshair_enabled {
            match (self.pointer.snapshot(now), self.rendered_local_bounds()) {
                (Some(snapshot), Some(bounds)) => Some((snapshot, bounds)),
                _ => None,
            }
        } else {
            None
        };
        let flash_alpha = self.flash_started.and_then(|started| {
            let elapsed = now.saturating_duration_since(started);
            if elapsed < SHUTTER_FLASH_DURATION {
                let t = elapsed.as_secs_f32() / SHUTTER_FLASH_DURATION.as_secs_f32();
                let inv = 1.0 - t;
                Some(0.28 * inv * inv)
            } else {
                None
            }
        });

        div()
            .size_full()
            .relative()
            .overflow_hidden()
            .child(
                gpui::canvas(|_, _, _| (), move |bounds, _, _, _| {
                    if bounds_cell.get() != bounds {
                        bounds_cell.set(bounds);
                    }
                })
                .absolute()
                .size_full(),
            )
            .when_some(frame, |el, buffer| {
                el.child(gpui::surface(buffer.0).size_full())
            })
            .when(self.frame.is_none(), |el| {
                el.child(
                    div()
                        .absolute()
                        .inset_0()
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_size(px(12.))
                        .text_color(theme::text_muted())
                        .child("正在等待画面帧…"),
                )
            })
            .when_some(crosshair, |el, (snapshot, bounds)| {
                el.child(render_gpu_crosshair(bounds, snapshot))
            })
            .when_some(flash_alpha, |el, alpha| {
                el.child(div().absolute().inset_0().bg(hsla(0., 0., 1., alpha)))
            })
    }
}

/// Renders the modern frosted touch ring using GPU-native rounded quads, borders, and shadows
/// (zero CPU `PathBuilder` tessellation).
fn render_gpu_crosshair(bounds: Bounds<Pixels>, snapshot: CrosshairSnapshot) -> impl IntoElement {
    let width = f32::from(bounds.size.width);
    let height = f32::from(bounds.size.height);
    if width <= 1.0 || height <= 1.0 {
        return div().into_any_element();
    }
    let geom = geom_for_short_side(width.min(height));
    let cx = f32::from(bounds.origin.x) + snapshot.norm_x * width;
    let cy = f32::from(bounds.origin.y) + snapshot.norm_y * height;

    let active = snapshot.active.clamp(0.0, 1.0);
    let back = snapshot.back.clamp(0.0, 1.0);
    let effect = active.max(back);
    let ring_r = geom.ring_radius(active, back);
    let center_r = geom.active_center_radius(active);
    let stroke = geom.active_stroke(effect);
    let outer_r = ring_r + stroke * 0.5;

    let idle_rgb = rgb(0xffffff);
    let active_rgb = rgb(0xff5a5f);
    let back_rgb = rgb(0x3b82f6);
    let effect_rgb = if active + back > 1e-4 {
        lerp_rgba(active_rgb, back_rgb, back / (active + back))
    } else {
        active_rgb
    };
    let tint = lerp_rgba(idle_rgb, effect_rgb, effect);
    let border_rgb = lerp_rgba(tint, lerp_rgba(back_rgb, idle_rgb, 0.28), back);

    let fill_color = with_alpha(tint, lerp(lerp(0.18, 0.22, active), 0.78, back));
    let border_color = with_alpha(border_rgb, lerp(0.94, 0.98, effect));
    let dot_vis = (1.0 - back * 1.6).clamp(0.0, 1.0);
    let dot_color = with_alpha(tint, lerp(0.96, 1.0, active) * dot_vis);
    let contrast_color = with_alpha(rgb(0x0b0c10), lerp(0.24, 0.08, effect));

    let mut ring_shadows = Vec::with_capacity(2);
    ring_shadows.push(
        BoxShadow::new(
            px(0.),
            px(geom.shadow_offset_y),
            hsla(0., 0., 0., lerp(0.16, 0.07, effect)),
        )
        .blur_radius(px(geom.shadow_blur)),
    );
    if effect > 0.005 {
        ring_shadows.push(
            BoxShadow::new(
                px(0.),
                px(0.),
                Hsla::from(with_alpha(effect_rgb, 0.36 * effect)),
            )
            .blur_radius(px(geom.glow_blur))
            .spread_radius(px(0.5 * geom.scale)),
        );
    }

    let mut layer = div().absolute().inset_0();

    if let Some((pulse, kind)) = snapshot.pulse {
        let (pr, ps, pa) = geom.pulse_state(pulse);
        if pa > 0.005 {
            let ripple_rgb = match kind {
                PulseKind::Touch => active_rgb,
                PulseKind::Back => back_rgb,
            };
            layer = layer.child(ring_quad(cx, cy, pr, ps, with_alpha(ripple_rgb, pa)));
        }
    }

    let contrast_r = outer_r + geom.contrast_stroke * 0.5;
    layer = layer
        .child(touch_ring_quad(
            cx,
            cy,
            ring_r,
            stroke,
            fill_color,
            border_color,
            ring_shadows,
        ))
        .child(ring_quad(
            cx,
            cy,
            contrast_r,
            geom.contrast_stroke,
            contrast_color,
        ));

    if dot_vis > 0.005 {
        let dot_shadows = vec![
            BoxShadow::new(
                px(0.),
                px(0.5 * geom.scale),
                hsla(0., 0., 0., lerp(0.32, 0.14, active) * dot_vis),
            )
            .blur_radius(px(2.5 * geom.scale)),
        ];
        layer = layer.child(disk_quad(cx, cy, center_r, dot_color, dot_shadows));
    }

    if back > 0.005 {
        let icon_size = geom.back_icon_size();
        let nudge_x = geom.back_nudge_x(snapshot.back_progress);
        layer = layer.child(
            div()
                .absolute()
                .left(px(cx + nudge_x - icon_size * 0.5))
                .top(px(cy - icon_size * 0.5))
                .w(px(icon_size))
                .h(px(icon_size))
                .flex()
                .items_center()
                .justify_center()
                .child(
                    svg()
                        .data(icons::BACK_INDICATOR)
                        .size(px(icon_size))
                        .text_color(with_alpha(idle_rgb, 0.98 * back)),
                ),
        );
    }

    layer.into_any_element()
}

fn lerp(a: f32, b: f32, t: f32) -> f32 {
    a + (b - a) * t.clamp(0.0, 1.0)
}

fn lerp_rgba(a: Rgba, b: Rgba, t: f32) -> Rgba {
    let t = t.clamp(0.0, 1.0);
    Rgba {
        r: a.r + (b.r - a.r) * t,
        g: a.g + (b.g - a.g) * t,
        b: a.b + (b.b - a.b) * t,
        a: a.a + (b.a - a.a) * t,
    }
}

fn with_alpha(mut color: Rgba, alpha: f32) -> Rgba {
    color.a = alpha.clamp(0.0, 1.0);
    color
}

fn touch_ring_quad(
    cx: f32,
    cy: f32,
    radius: f32,
    stroke: f32,
    fill: Rgba,
    border: Rgba,
    shadows: Vec<BoxShadow>,
) -> impl IntoElement {
    let bw = stroke.max(1.0);
    let diameter = radius * 2.0 + bw;
    let half = diameter * 0.5;
    div()
        .absolute()
        .left(px(cx - half))
        .top(px(cy - half))
        .w(px(diameter))
        .h(px(diameter))
        .rounded_full()
        .bg(fill)
        .border(px(bw))
        .border_color(border)
        .shadow(shadows)
}

fn ring_quad(cx: f32, cy: f32, radius: f32, stroke: f32, color: Rgba) -> impl IntoElement {
    let bw = stroke.max(0.75);
    let diameter = radius * 2.0 + bw;
    let half = diameter * 0.5;
    div()
        .absolute()
        .left(px(cx - half))
        .top(px(cy - half))
        .w(px(diameter))
        .h(px(diameter))
        .rounded_full()
        .border(px(bw))
        .border_color(color)
}

fn disk_quad(
    cx: f32,
    cy: f32,
    radius: f32,
    color: Rgba,
    shadows: Vec<BoxShadow>,
) -> impl IntoElement {
    let d = (radius * 2.0).max(3.0);
    div()
        .absolute()
        .left(px(cx - d * 0.5))
        .top(px(cy - d * 0.5))
        .w(px(d))
        .h(px(d))
        .rounded_full()
        .bg(color)
        .shadow(shadows)
}
