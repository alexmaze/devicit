use gpui::{
    AnyView, App, Context, IntoElement, Render, Rgba, SharedString, Window, div, prelude::*, px,
    rgb, rgba,
};

pub const TITLEBAR_HEIGHT: f32 = 38.0;
pub const QUALITY_BAR_HEIGHT: f32 = 32.0;
pub const FOOTER_HEIGHT: f32 = 32.0;
pub const RAIL_WIDTH: f32 = 48.0;
pub const IME_DRAWER_HEIGHT: f32 = 44.0;
pub const TRAFFIC_LIGHTS_WIDTH: f32 = 82.0;

pub fn bg_canvas() -> Rgba {
    rgb(0x0b0b0d)
}

pub fn bg_chrome() -> Rgba {
    rgb(0x141416)
}

pub fn bg_rail() -> Rgba {
    rgb(0x18181b)
}

pub fn bg_surface() -> Rgba {
    rgb(0x1d1d22)
}

pub fn bg_elevated() -> Rgba {
    rgb(0x27272e)
}

pub fn bg_track() -> Rgba {
    rgb(0x0f0f12)
}

pub fn bg_hover() -> Rgba {
    rgb(0x2a2a32)
}

pub fn bg_active() -> Rgba {
    rgb(0x34343e)
}

pub fn border_subtle() -> Rgba {
    rgb(0x222228)
}

pub fn border_default() -> Rgba {
    rgb(0x2e2e36)
}

pub fn border_strong() -> Rgba {
    rgb(0x3f3f4a)
}

pub fn text_primary() -> Rgba {
    rgb(0xf4f4f5)
}

pub fn text_secondary() -> Rgba {
    rgb(0xa1a1aa)
}

pub fn text_muted() -> Rgba {
    rgb(0x71717a)
}

pub fn accent() -> Rgba {
    rgb(0x3b82f6)
}

pub fn accent_hover() -> Rgba {
    rgb(0x2563eb)
}

pub fn accent_soft() -> Rgba {
    rgba(0x3b82f626)
}

pub fn accent_border() -> Rgba {
    rgba(0x3b82f675)
}

pub fn danger() -> Rgba {
    rgb(0xf87171)
}

pub fn danger_solid() -> Rgba {
    rgb(0xef4444)
}

pub fn danger_soft() -> Rgba {
    rgba(0xef444426)
}

pub fn danger_border() -> Rgba {
    rgba(0xef444466)
}

pub fn success() -> Rgba {
    rgb(0x34d399)
}

pub fn success_soft() -> Rgba {
    rgba(0x34d39920)
}

pub fn warning() -> Rgba {
    rgb(0xfbbf24)
}

pub fn warning_soft() -> Rgba {
    rgba(0xfbbf2420)
}

pub struct Tooltip {
    label: SharedString,
    shortcut: Option<SharedString>,
}

impl Tooltip {
    pub fn build(
        label: impl Into<SharedString>,
        shortcut: Option<&'static str>,
    ) -> impl Fn(&mut Window, &mut App) -> AnyView + 'static {
        let label = label.into();
        let shortcut = shortcut.map(SharedString::from);
        move |_window, cx| {
            let label = label.clone();
            let shortcut = shortcut.clone();
            cx.new(|_| Self { label, shortcut }).into()
        }
    }
}

impl Render for Tooltip {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .px_2()
            .py_1()
            .rounded_md()
            .bg(rgb(0x202026))
            .border_1()
            .border_color(border_strong())
            .shadow_md()
            .flex()
            .items_center()
            .gap_2()
            .text_xs()
            .text_color(text_primary())
            .child(self.label.clone())
            .when_some(self.shortcut.clone(), |el, key| {
                el.child(
                    div()
                        .px(px(5.))
                        .py(px(1.))
                        .rounded(px(4.))
                        .bg(rgb(0x2e2e36))
                        .text_color(text_secondary())
                        .text_size(px(10.))
                        .child(key),
                )
            })
    }
}
