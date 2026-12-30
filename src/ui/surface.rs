use std::cell::Cell;
use std::rc::Rc;
use std::time::Instant;

use gpui::{
    Bounds, Context, DevicePixels, IntoElement, ObjectFit, ParentElement, Pixels, Render, Rgba,
    Styled, Window, div, prelude::*, px, rgb, size,
};

use crate::decoder::{DecodedFrame, PixelBuffer};
use crate::overlay::{CrosshairGeom, CrosshairSnapshot, SharedPointerState, geom_for_short_side};
use crate::theme;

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
        let crosshair = if self.crosshair_enabled {
            match (
                self.pointer.snapshot(Instant::now()),
                self.rendered_local_bounds(),
            ) {
                (Some(snapshot), Some(bounds)) => Some((snapshot, bounds)),
                _ => None,
            }
        } else {
            None
        };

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
    }
}

/// Renders the crosshair using GPU-native rounded quads/borders (zero CPU `PathBuilder` tessellation).
fn render_gpu_crosshair(bounds: Bounds<Pixels>, snapshot: CrosshairSnapshot) -> impl IntoElement {
    let width = f32::from(bounds.size.width);
    let height = f32::from(bounds.size.height);
    if width <= 1.0 || height <= 1.0 {
        return div().into_any_element();
    }
    let geom = geom_for_short_side(width.min(height));
    let cx = f32::from(bounds.origin.x) + snapshot.norm_x * width;
    let cy = f32::from(bounds.origin.y) + snapshot.norm_y * height;
    let stroke = if snapshot.highlighted {
        geom.stroke * 1.28
    } else {
        geom.stroke
    };
    let mut color = if snapshot.highlighted {
        rgb(0xff5a47)
    } else {
        rgb(0xf4f5f7)
    };
    color.a = 1.0;
    let mut outline = rgb(0x101114);
    outline.a = 0.92;
    let outline_stroke = stroke + geom.outline;

    let mut layer = div()
        .absolute()
        .inset_0()
        .child(ring_quad(cx, cy, geom.ring_r, outline_stroke, outline))
        .child(disk_quad(cx, cy, geom.center_r + geom.outline * 0.5, outline))
        .child(arm_h(cx - geom.arm_len, cx - geom.gap, cy, outline_stroke, outline))
        .child(arm_h(cx + geom.gap, cx + geom.arm_len, cy, outline_stroke, outline))
        .child(arm_v(cx, cy - geom.arm_len, cy - geom.gap, outline_stroke, outline))
        .child(arm_v(cx, cy + geom.gap, cy + geom.arm_len, outline_stroke, outline))
        .child(ring_quad(cx, cy, geom.ring_r, stroke, color))
        .child(disk_quad(cx, cy, geom.center_r, color))
        .child(arm_h(cx - geom.arm_len, cx - geom.gap, cy, stroke, color))
        .child(arm_h(cx + geom.gap, cx + geom.arm_len, cy, stroke, color))
        .child(arm_v(cx, cy - geom.arm_len, cy - geom.gap, stroke, color))
        .child(arm_v(cx, cy + geom.gap, cy + geom.arm_len, stroke, color));

    if let Some(pulse) = snapshot.pulse {
        layer = add_pulse_rings(layer, cx, cy, geom, stroke, outline_stroke, color, outline, pulse);
    }
    layer.into_any_element()
}

#[allow(clippy::too_many_arguments)]
fn add_pulse_rings(
    layer: gpui::Div,
    cx: f32,
    cy: f32,
    geom: CrosshairGeom,
    stroke: f32,
    outline_stroke: f32,
    mut color: Rgba,
    mut outline: Rgba,
    pulse: f32,
) -> gpui::Div {
    let radius = geom.pulse_radius(pulse);
    let fade = (1.0 - pulse.clamp(0.0, 1.0)).powf(1.15);
    outline.a = fade * 0.9;
    color.a = fade;
    layer
        .child(ring_quad(cx, cy, radius, outline_stroke, outline))
        .child(ring_quad(cx, cy, radius, stroke, color))
}

fn ring_quad(cx: f32, cy: f32, radius: f32, stroke: f32, color: Rgba) -> impl IntoElement {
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
        .border(px(bw))
        .border_color(color)
}

fn disk_quad(cx: f32, cy: f32, radius: f32, color: Rgba) -> impl IntoElement {
    let d = (radius * 2.0).max(2.0);
    div()
        .absolute()
        .left(px(cx - d * 0.5))
        .top(px(cy - d * 0.5))
        .w(px(d))
        .h(px(d))
        .rounded_full()
        .bg(color)
}

fn arm_h(x0: f32, x1: f32, cy: f32, thickness: f32, color: Rgba) -> impl IntoElement {
    let t = thickness.max(1.0);
    let pad = t * 0.5;
    let left = x0.min(x1) - pad;
    let width = (x1 - x0).abs() + t;
    div()
        .absolute()
        .left(px(left))
        .top(px(cy - pad))
        .w(px(width))
        .h(px(t))
        .rounded_full()
        .bg(color)
}

fn arm_v(cx: f32, y0: f32, y1: f32, thickness: f32, color: Rgba) -> impl IntoElement {
    let t = thickness.max(1.0);
    let pad = t * 0.5;
    let top = y0.min(y1) - pad;
    let height = (y1 - y0).abs() + t;
    div()
        .absolute()
        .left(px(cx - pad))
        .top(px(top))
        .w(px(t))
        .h(px(height))
        .rounded_full()
        .bg(color)
}
