mod pin;
mod surface;

use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Receiver;
use std::time::{Duration, Instant};

use gpui::{
    App, Bounds, ClipboardItem, Context, DevicePixels, DisplayId, Entity, FocusHandle, Focusable,
    FontWeight, HoverListenerMode, Image, ImageFormat, InteractiveElement, IntoElement, KeyBinding,
    KeyDownEvent, Menu, MenuItem, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent,
    ObjectFit, ParentElement, Pixels, PlatformDisplay, Point, Render, ScrollEvent, SharedString,
    Size, Styled, Subscription, TitlebarOptions, Transformation, Window, WindowBounds,
    WindowControlArea, WindowOptions, actions, div, point, prelude::*, px, radians, relative, rgba,
    size, svg,
};
use objc2::Message;
use objc2_app_kit::{NSCursor, NSView, NSViewLayerContentsPlacement};
use objc2_foundation::{NSPoint, NSRect, NSSize};
use objc2_quartz_core::CATransaction;
use raw_window_handle::RawWindowHandle;

use crate::control::{self, ACTION_DOWN, ACTION_MOVE, ACTION_UP, KEYCODE_HOME};
use crate::device::{DeviceState, MirrorDevice, Platform};
use crate::icons;
use crate::input::InputEvent;
use crate::keymap;
use crate::overlay::SharedPointerState;
use crate::prefs::{CURRENT_LAYOUT_VERSION, NetworkEndpoint, Prefs, QualityPreset};
use crate::screenshot;
use crate::session::{
    self, CommandMsg, FrameMailbox, NetworkActionKind, SessionHandle, UiEvent,
};
use crate::text_input::{TextInput, TextInputEvent};
use crate::theme::{
    self, FOOTER_HEIGHT, IME_DRAWER_HEIGHT, QUALITY_BAR_HEIGHT, RAIL_WIDTH, TITLEBAR_HEIGHT,
    TRAFFIC_LIGHTS_WIDTH, Tooltip,
};
use crate::updater::version::current_version_string;
use crate::updater::{ReleaseInfo, UpdateHandle, UpdateNotice, UpdatePhase, format_bytes};

use self::surface::VideoSurfaceView;

actions!(
    devicit,
    [
        Quit,
        About,
        CheckForUpdates,
        ToggleAutoUpdateCheck,
        PickAdb,
        PickHdc,
        ToggleNetworkPanel,
        ToggleAlwaysOnTop,
        ToggleIme,
        FitAspect,
        ToggleRecord,
        ToggleCrosshair,
        Back,
        Home,
        Recents,
        Power,
        VolUp,
        VolDown,
        ToggleStayAwake,
        ToggleDisplayPower
    ]
);

fn build_menus(auto_check: bool, always_on_top: bool) -> [Menu; 1] {
    [Menu::new("devicit").items([
        MenuItem::action("关于 devicit", About),
        MenuItem::action("检查更新…", CheckForUpdates),
        MenuItem::action("自动检查更新", ToggleAutoUpdateCheck).checked(auto_check),
        MenuItem::separator(),
        MenuItem::action("选择 adb…", PickAdb),
        MenuItem::action("选择 hdc…", PickHdc),
        MenuItem::action("连接网络设备…", ToggleNetworkPanel),
        MenuItem::separator(),
        MenuItem::action("窗口置顶", ToggleAlwaysOnTop).checked(always_on_top),
        MenuItem::action("贴合画面比例", FitAspect),
        MenuItem::action("中文输入栏", ToggleIme),
        MenuItem::action("显示点击标识", ToggleCrosshair),
        MenuItem::action("永不熄屏", ToggleStayAwake),
        MenuItem::action("开关物理屏幕", ToggleDisplayPower),
        MenuItem::separator(),
        MenuItem::action("退出", Quit),
    ])]
}

fn configure_window_layer_placement(window: &Window) {
    let Ok(handle) = raw_window_handle::HasWindowHandle::window_handle(window) else {
        return;
    };
    let RawWindowHandle::AppKit(appkit) = handle.as_raw() else {
        return;
    };
    // SAFETY: `AppKitWindowHandle::ns_view` points to the live `GPUIView` owned by
    // `window`, and GPUI invokes window callbacks on the macOS main thread.
    // Anchoring layer contents to TopLeft prevents AppKit's default
    // `ScaleAxesIndependently` placement from squishing wide multi-pane textures
    // during shrink resizes.
    unsafe {
        let ns_view = appkit.ns_view.cast::<NSView>().as_ref();
        ns_view.setLayerContentsPlacement(NSViewLayerContentsPlacement::TopLeft);
    }
}

fn top_left_anchored_frame(
    cur_origin: (f64, f64),
    cur_size: (f64, f64),
    target_size: (f64, f64),
) -> ((f64, f64), (f64, f64)) {
    let origin_x = cur_origin.0;
    let origin_y = cur_origin.1 + cur_size.1 - target_size.1;
    ((origin_x, origin_y), target_size)
}

fn clamp_appkit_frame_to_visible(
    origin: (f64, f64),
    size: (f64, f64),
    visible_origin: (f64, f64),
    visible_size: (f64, f64),
) -> ((f64, f64), (f64, f64)) {
    if visible_size.0 <= 0.0 || visible_size.1 <= 0.0 {
        return (origin, size);
    }
    let width = size.0.min(visible_size.0).max(1.0);
    let height = size.1.min(visible_size.1).max(1.0);
    let max_x = visible_origin.0 + (visible_size.0 - width).max(0.0);
    let max_y = visible_origin.1 + (visible_size.1 - height).max(0.0);
    let x = origin.0.clamp(visible_origin.0, max_x);
    let y = origin.1.clamp(visible_origin.1, max_y);
    ((x, y), (width, height))
}

pub fn open(cx: &mut App, prefs: Prefs, activate_rx: Receiver<()>) {
    cx.bind_keys([
        KeyBinding::new("cmd-q", Quit, None),
        KeyBinding::new("cmd-shift-n", ToggleNetworkPanel, None),
        KeyBinding::new("cmd-k", ToggleIme, None),
        KeyBinding::new("cmd-0", FitAspect, None),
        KeyBinding::new("cmd-shift-r", ToggleRecord, None),
        KeyBinding::new("cmd-shift-x", ToggleCrosshair, None),
        KeyBinding::new("cmd-shift-b", Back, None),
        KeyBinding::new("cmd-shift-h", Home, None),
        KeyBinding::new("cmd-shift-s", Recents, None),
        KeyBinding::new("cmd-shift-p", Power, None),
        KeyBinding::new("cmd-shift-up", VolUp, None),
        KeyBinding::new("cmd-shift-down", VolDown, None),
    ]);
    cx.on_action(|_: &Quit, cx| cx.quit());
    cx.set_menus(build_menus(prefs.update.auto_check, prefs.always_on_top));

    let handle = session::spawn(prefs.clone());
    let updater = UpdateHandle::spawn(prefs.clone(), handle.wake_sender());
    let (display_id, bounds) = initial_window_placement(cx, &prefs);
    let activate_flag = Arc::new(AtomicBool::new(false));
    {
        let activate_flag = activate_flag.clone();
        let wake_tx = handle.wake_sender();
        std::thread::Builder::new()
            .name("devicit-activate".into())
            .spawn(move || {
                while activate_rx.recv().is_ok() {
                    activate_flag.store(true, Ordering::Relaxed);
                    let _ = wake_tx.try_send(());
                }
            })
            .ok();
    }
    cx.open_window(
        WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            display_id,
            window_min_size: Some(size(px(WINDOW_MIN_WIDTH), px(WINDOW_MIN_HEIGHT))),
            titlebar: Some(TitlebarOptions {
                title: Some("Devicit".into()),
                appears_transparent: true,
                traffic_light_position: Some(point(px(12.), px(12.))),
            }),
            ..Default::default()
        },
        move |window, cx| {
            window.set_window_title("Devicit");
            pin::install(window, prefs.always_on_top);
            configure_window_layer_placement(window);
            let fast_tick = Arc::new(AtomicBool::new(false));
            let view = cx.new(|cx| {
                DevicitApp::new(handle, updater, prefs, fast_tick.clone(), window, cx)
            });
            window.focus(&view.read(cx).focus_handle.clone(), cx);
            let view_clone = view.clone();
            let activate_flag = activate_flag.clone();
            let wake_rx = view.read(cx).session.wake_rx.clone();
            let window_handle = window.window_handle();
            cx.spawn(async move |cx| {
                loop {
                    let wake_rx = wake_rx.clone();
                    let timeout = if fast_tick.load(Ordering::Relaxed) {
                        Duration::from_millis(16)
                    } else {
                        Duration::from_millis(250)
                    };
                    cx.background_executor()
                        .spawn(async move {
                            let rx = wake_rx.lock();
                            let _ = rx.recv_timeout(timeout);
                            while rx.try_recv().is_ok() {}
                        })
                        .await;
                    let activated = activate_flag.swap(false, Ordering::Relaxed);
                    // File dialogs run a modal loop that still drains the main queue.
                    // `AsyncApp::update` panics if the App is already borrowed, so skip
                    // this tick and retry on the next wake instead.
                    let _ = window_handle.update(cx, |_, window, cx| {
                        if activated {
                            pin::recall_external_activate();
                            cx.activate(true);
                        }
                        view_clone.update(cx, |app, cx| app.tick(window, cx));
                    });
                }
            })
            .detach();
            view
        },
    )
    .detach();
    cx.activate(true);
}

const MIN_RESTORE_VISIBLE_OVERLAP: f32 = 80.0;

fn find_display_by_uuid(cx: &App, uuid: &str) -> Option<Rc<dyn PlatformDisplay>> {
    cx.displays().into_iter().find(|display| {
        display
            .uuid()
            .ok()
            .map(|id| id.to_string() == uuid)
            .unwrap_or(false)
    })
}

fn default_window_size_for_visible(visible: Option<Bounds<Pixels>>) -> Size<Pixels> {
    let visible_h = visible
        .map(|b| f32::from(b.size.height))
        .unwrap_or(900.0);
    let height = (visible_h * 0.82)
        .clamp(640.0, 880.0)
        .min(visible_h.max(WINDOW_MIN_HEIGHT));
    let video_h = (height - TITLEBAR_HEIGHT - FOOTER_HEIGHT).max(400.0);
    let width = (video_h * DEFAULT_PANE_ASPECT + RAIL_WIDTH).clamp(360.0, 520.0);
    size(px(width), px(height))
}

fn centered_bounds_in_visible(visible: Bounds<Pixels>, win_size: Size<Pixels>) -> Bounds<Pixels> {
    let vw = f32::from(visible.size.width);
    let vh = f32::from(visible.size.height);
    let width = f32::from(win_size.width).min(vw).max(1.0);
    let height = f32::from(win_size.height).min(vh).max(1.0);
    let x = f32::from(visible.origin.x) + ((vw - width) * 0.5).max(0.0);
    let y = f32::from(visible.origin.y) + ((vh - height) * 0.5).max(0.0);
    Bounds {
        origin: point(px(x.round()), px(y.round())),
        size: size(px(width.round()), px(height.round())),
    }
}

fn clamp_or_center_window_bounds(
    saved: Option<&crate::prefs::WindowGeom>,
    visible: Bounds<Pixels>,
    default_size: Size<Pixels>,
) -> Bounds<Pixels> {
    let vw = f32::from(visible.size.width);
    let vh = f32::from(visible.size.height);
    if vw <= 0.0 || vh <= 0.0 {
        return Bounds {
            origin: visible.origin,
            size: default_size,
        };
    }

    let Some(geom) = saved else {
        return centered_bounds_in_visible(visible, default_size);
    };
    if !geom.x.is_finite()
        || !geom.y.is_finite()
        || !geom.width.is_finite()
        || !geom.height.is_finite()
    {
        return centered_bounds_in_visible(visible, default_size);
    }

    let width = geom.width.max(WINDOW_MIN_WIDTH).min(vw).max(1.0);
    let height = geom.height.max(WINDOW_MIN_HEIGHT).min(vh).max(1.0);

    let vx = f32::from(visible.origin.x);
    let vy = f32::from(visible.origin.y);
    let v_right = vx + vw;
    let v_bottom = vy + vh;

    let overlap_w = (geom.x + width).min(v_right) - geom.x.max(vx);
    let overlap_h = (geom.y + height).min(v_bottom) - geom.y.max(vy);
    let min_overlap_w = MIN_RESTORE_VISIBLE_OVERLAP.min(width);
    let min_overlap_h = MIN_RESTORE_VISIBLE_OVERLAP.min(height);

    if overlap_w < min_overlap_w || overlap_h < min_overlap_h {
        return centered_bounds_in_visible(visible, size(px(width), px(height)));
    }

    let max_x = vx + (vw - width).max(0.0);
    let max_y = vy + (vh - height).max(0.0);
    Bounds {
        origin: point(px(geom.x.clamp(vx, max_x)), px(geom.y.clamp(vy, max_y))),
        size: size(px(width), px(height)),
    }
}

fn initial_window_placement(cx: &App, prefs: &Prefs) -> (Option<DisplayId>, Bounds<Pixels>) {
    let saved = (prefs.layout_version == CURRENT_LAYOUT_VERSION)
        .then_some(prefs.window.as_ref())
        .flatten();
    let display = saved
        .and_then(|geom| geom.display_uuid.as_deref())
        .and_then(|uuid| find_display_by_uuid(cx, uuid))
        .or_else(|| cx.primary_display());
    let display_id = display.as_ref().map(|d| d.id());
    let visible = display.as_ref().map(|d| d.visible_bounds());
    let default_size = default_window_size_for_visible(visible);
    let bounds = match visible {
        Some(visible) => clamp_or_center_window_bounds(saved, visible, default_size),
        None => Bounds::centered(display_id, default_size, cx),
    };
    (display_id, bounds)
}

const WINDOW_MIN_WIDTH: f32 = 320.0;
const WINDOW_MIN_HEIGHT: f32 = 480.0;
const MIN_PANE_ASPECT: f32 = 0.25;
const MAX_PANE_ASPECT: f32 = 4.0;
const DEFAULT_PANE_ASPECT: f32 = 0.45;
const QUALITY_MENU_WIDTH: f32 = 104.0;

fn quality_menu_position(
    trigger: Bounds<Pixels>,
    viewport: Size<Pixels>,
    menu_width: f32,
) -> (f32, f32) {
    let right = f32::from(trigger.origin.x) + f32::from(trigger.size.width);
    let max_left = (f32::from(viewport.width) - menu_width - 8.0).max(8.0);
    let left = (right - menu_width).clamp(8.0, max_left);
    let top = f32::from(trigger.origin.y) + f32::from(trigger.size.height) + 4.0;
    (left, top)
}

fn pane_aspect(frame_w: u32, frame_h: u32) -> f32 {
    if frame_w > 0 && frame_h > 0 {
        (frame_w as f32 / frame_h as f32).clamp(MIN_PANE_ASPECT, MAX_PANE_ASPECT)
    } else {
        DEFAULT_PANE_ASPECT
    }
}

fn pane_flex_grow(aspect: f32) -> f32 {
    // In CSS Flexbox / Taffy, when sum(flex_grow) < 1.0, free space is multiplied
    // by that sum and the remainder stays empty (e.g. a single 9:20 phone with
    // aspect 0.45 only receives 45% of the video width). Scaling by 1 / MIN_PANE_ASPECT
    // guarantees flex_grow >= 1.0 even for a single narrow pane while preserving exact
    // aspect-ratio proportions across multiple panes.
    (aspect / MIN_PANE_ASPECT).max(1.0)
}

struct ToastMsg {
    text: String,
    is_error: bool,
    created: Instant,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NetworkPanelMode {
    Connect,
    Pair,
}

struct ConnectingUiState {
    name: String,
    platform: Platform,
    #[allow(dead_code)]
    is_network: bool,
    stage: String,
    started: Instant,
}

struct DevicePane {
    platform: Platform,
    is_network: bool,
    device_name: String,
    input: Entity<TextInput>,
    surface_view: Entity<VideoSurfaceView>,
    mailbox: FrameMailbox,
    last_frame_seq: u64,
    video_focus: FocusHandle,
    frame_w: u32,
    frame_h: u32,
    fps: f32,
    quality_selected: QualityPreset,
    quality_actual: QualityPreset,
    recording: bool,
    record_elapsed: Duration,
    last_capture: Option<PathBuf>,
    pointer: SharedPointerState,
    crosshair_enabled: bool,
    stay_awake: bool,
    record_with_overlay: bool,
    ime_open: bool,
    did_initial_fit: bool,
    dragging: bool,
    video_bounds: Rc<Cell<Bounds<Pixels>>>,
    quality_trigger_bounds: Rc<Cell<Bounds<Pixels>>>,
    status: String,
    display_on: bool,
}

impl DevicePane {
    #[allow(clippy::too_many_arguments)]
    fn new(
        name: String,
        platform: Platform,
        is_network: bool,
        pointer: SharedPointerState,
        mailbox: FrameMailbox,
        quality: QualityPreset,
        input: Entity<TextInput>,
        video_focus: FocusHandle,
        crosshair_enabled: bool,
        stay_awake: bool,
        display_on: bool,
        cx: &mut Context<DevicitApp>,
    ) -> Self {
        if crosshair_enabled {
            pointer.set_enabled(true);
        }
        let video_bounds = Rc::new(Cell::new(Bounds::default()));
        let surface_pointer = pointer.clone();
        let surface_bounds = video_bounds.clone();
        let surface_view =
            cx.new(|_| VideoSurfaceView::new(surface_pointer, crosshair_enabled, surface_bounds));
        Self {
            platform,
            is_network,
            device_name: name,
            input,
            surface_view,
            mailbox,
            last_frame_seq: 0,
            video_focus,
            frame_w: 0,
            frame_h: 0,
            fps: 0.0,
            quality_selected: quality,
            quality_actual: quality,
            recording: false,
            record_elapsed: Duration::ZERO,
            last_capture: None,
            pointer,
            crosshair_enabled,
            stay_awake,
            record_with_overlay: false,
            ime_open: false,
            did_initial_fit: false,
            dragging: false,
            video_bounds,
            quality_trigger_bounds: Rc::new(Cell::new(Bounds::default())),
            status: "已连接".into(),
            display_on,
        }
    }

    fn pane_width(&self) -> f32 {
        let w = f32::from(self.video_bounds.get().size.width);
        if w > 1.0 { w + RAIL_WIDTH } else { 0.0 }
    }

    fn rendered_video_bounds(&self) -> Option<Bounds<Pixels>> {
        if self.frame_w == 0 || self.frame_h == 0 {
            return None;
        }
        let b = self.video_bounds.get();
        if b.size.width <= px(0.) || b.size.height <= px(0.) {
            return None;
        }
        Some(ObjectFit::Contain.get_bounds(
            b,
            size(
                DevicePixels(self.frame_w as i32),
                DevicePixels(self.frame_h as i32),
            ),
        ))
    }

    fn map_point(&self, pos: Point<Pixels>, allow_outside: bool) -> Option<(i32, i32)> {
        let r = self.rendered_video_bounds()?;
        if r.size.width <= px(0.) || r.size.height <= px(0.) {
            return None;
        }
        if !allow_outside && !r.contains(&pos) {
            return None;
        }
        let nx = ((pos.x - r.origin.x) / r.size.width).clamp(0.0, 1.0);
        let ny = ((pos.y - r.origin.y) / r.size.height).clamp(0.0, 1.0);
        let max_x = self.frame_w.saturating_sub(1) as i32;
        let max_y = self.frame_h.saturating_sub(1) as i32;
        Some((
            ((nx * self.frame_w as f32) as i32).clamp(0, max_x),
            ((ny * self.frame_h as f32) as i32).clamp(0, max_y),
        ))
    }

    fn hover_norm(&self, pos: Point<Pixels>) -> Option<(f32, f32)> {
        let r = self.rendered_video_bounds()?;
        if r.size.width <= px(0.) || r.size.height <= px(0.) || !r.contains(&pos) {
            return None;
        }
        let nx = ((pos.x - r.origin.x) / r.size.width).clamp(0.0, 1.0);
        let ny = ((pos.y - r.origin.y) / r.size.height).clamp(0.0, 1.0);
        Some((nx, ny))
    }
}

struct PendingLayout {
    serials: Vec<String>,
    target_w: f32,
    target_h: f32,
    start_w: f32,
    start_h: f32,
    resized: bool,
    started: Instant,
}

struct DevicitApp {
    session: SessionHandle,
    updater: UpdateHandle,
    update_phase: UpdatePhase,
    update_panel_open: bool,
    focus_handle: FocusHandle,
    prefs: Prefs,
    fast_tick: Arc<AtomicBool>,
    pending_geom_save: Option<Instant>,
    devices: Vec<MirrorDevice>,
    connecting: HashMap<String, ConnectingUiState>,
    panes: HashMap<String, DevicePane>,
    visible_serials: Vec<String>,
    layout_serials: Vec<String>,
    layout_request: Option<Vec<String>>,
    pending_layout: Option<PendingLayout>,
    resize_gen: Rc<Cell<u64>>,
    window_closed: Rc<Cell<bool>>,
    locked_pane_widths: HashMap<String, f32>,
    closing_serials: HashSet<String>,
    close_status: Option<String>,
    focused_serial: Option<String>,
    dragging_serial: Option<String>,
    status: String,
    error: String,
    toast: Option<ToastMsg>,
    add_picker_open: bool,
    add_picker_bounds: Rc<Cell<Bounds<Pixels>>>,
    update_panel_bounds: Rc<Cell<Bounds<Pixels>>>,
    quality_menu_serial: Option<String>,
    network_history: Vec<NetworkEndpoint>,
    network_panel_open: bool,
    network_panel_bounds: Rc<Cell<Bounds<Pixels>>>,
    network_platform: Platform,
    network_mode: NetworkPanelMode,
    network_addr_input: Entity<TextInput>,
    network_pair_addr_input: Entity<TextInput>,
    network_pair_code_input: Entity<TextInput>,
    network_busy: bool,
    network_busy_label: Option<String>,
    network_feedback: Option<(bool, String)>,
    switching_wireless: HashSet<String>,
    pending_focus_network: bool,
    pending_focus_ime: Option<String>,
    pending_focus_video: Option<String>,
    pending_fit: bool,
    vol_hold: Option<(String, i32, Instant, Instant)>,
    cursor_hidden: bool,
    _quit: Subscription,
    _bounds: Subscription,
    _activation: Subscription,
    _input_subs: HashMap<String, Subscription>,
    _network_input_subs: Vec<Subscription>,
}

impl DevicitApp {
    fn new(
        session: SessionHandle,
        updater: UpdateHandle,
        prefs: Prefs,
        fast_tick: Arc<AtomicBool>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let quit = cx.on_app_quit(|this, _| {
            this.window_closed.set(true);
            this.set_system_cursor_hidden(false);
            if this.pending_geom_save.take().is_some() {
                let _ = this.prefs.save_window_geom();
            }
            this.send(CommandMsg::Shutdown);
            async {}
        });
        let bounds = cx.observe_window_bounds(window, |this, window, cx| {
            if !window.is_fullscreen() {
                let b = window.bounds();
                let display_uuid = window
                    .display(cx)
                    .and_then(|display| display.uuid().ok())
                    .map(|uuid| uuid.to_string());
                this.prefs.layout_version = CURRENT_LAYOUT_VERSION;
                this.prefs.window = Some(crate::prefs::WindowGeom {
                    x: f32::from(b.origin.x),
                    y: f32::from(b.origin.y),
                    width: f32::from(b.size.width),
                    height: f32::from(b.size.height),
                    display_uuid,
                });
                // Debounce disk writes instead of blocking UI main thread on every drag/resize pixel.
                this.pending_geom_save = Some(Instant::now());
                this.fast_tick.store(true, Ordering::Relaxed);
            }
            if let Some(pending) = &mut this.pending_layout {
                let cur = window.viewport_size();
                let cur_w = f32::from(cur.width);
                let cur_h = f32::from(cur.height);
                let size_changed = (cur_w - pending.start_w).abs() > 0.5
                    || (cur_h - pending.start_h).abs() > 0.5;
                let matches_target = (cur_w - pending.target_w).abs() <= 2.0
                    && (cur_h - pending.target_h).abs() <= 2.0;
                if size_changed || matches_target {
                    pending.resized = true;
                    cx.notify();
                }
            }
        });
        let activation = cx.observe_window_activation(window, |this, window, _| {
            if window.is_window_active() {
                this.sync_system_cursor();
            } else {
                this.set_system_cursor_hidden(false);
            }
        });
        let update_phase = updater.phase();
        let network_history = prefs.network_history.clone();
        let network_addr_input =
            cx.new(|cx| TextInput::new_field(cx, "192.168.1.100:5555（可省略默认端口）"));
        let network_pair_addr_input =
            cx.new(|cx| TextInput::new_field(cx, "配对地址，如 192.168.1.100:37123"));
        let network_pair_code_input =
            cx.new(|cx| TextInput::new_field(cx, "6 位配对码"));
        let sub_addr = cx.subscribe(&network_addr_input, |this, _, event: &TextInputEvent, cx| {
            match event {
                TextInputEvent::Submit(_) => this.submit_network_connect(cx),
                TextInputEvent::Cancel => {
                    this.network_panel_open = false;
                    this.network_panel_bounds.set(Bounds::default());
                    cx.notify();
                }
            }
        });
        let sub_pair_addr =
            cx.subscribe(&network_pair_addr_input, |this, _, event: &TextInputEvent, cx| {
                match event {
                    TextInputEvent::Submit(_) => this.submit_android_pair(cx),
                    TextInputEvent::Cancel => {
                        this.network_panel_open = false;
                        this.network_panel_bounds.set(Bounds::default());
                        cx.notify();
                    }
                }
            });
        let sub_pair_code =
            cx.subscribe(&network_pair_code_input, |this, _, event: &TextInputEvent, cx| {
                match event {
                    TextInputEvent::Submit(_) => this.submit_android_pair(cx),
                    TextInputEvent::Cancel => {
                        this.network_panel_open = false;
                        this.network_panel_bounds.set(Bounds::default());
                        cx.notify();
                    }
                }
            });
        Self {
            session,
            updater,
            update_phase,
            update_panel_open: false,
            focus_handle: cx.focus_handle(),
            prefs,
            fast_tick,
            pending_geom_save: None,
            devices: Vec::new(),
            connecting: HashMap::new(),
            panes: HashMap::new(),
            visible_serials: Vec::new(),
            layout_serials: Vec::new(),
            layout_request: None,
            pending_layout: None,
            resize_gen: Rc::new(Cell::new(0)),
            window_closed: Rc::new(Cell::new(false)),
            locked_pane_widths: HashMap::new(),
            closing_serials: HashSet::new(),
            close_status: None,
            focused_serial: None,
            dragging_serial: None,
            status: "正在查找设备…".into(),
            error: String::new(),
            toast: None,
            add_picker_open: false,
            add_picker_bounds: Rc::new(Cell::new(Bounds::default())),
            update_panel_bounds: Rc::new(Cell::new(Bounds::default())),
            quality_menu_serial: None,
            network_history,
            network_panel_open: false,
            network_panel_bounds: Rc::new(Cell::new(Bounds::default())),
            network_platform: Platform::Android,
            network_mode: NetworkPanelMode::Connect,
            network_addr_input,
            network_pair_addr_input,
            network_pair_code_input,
            network_busy: false,
            network_busy_label: None,
            network_feedback: None,
            switching_wireless: HashSet::new(),
            pending_focus_network: false,
            pending_focus_ime: None,
            pending_focus_video: None,
            pending_fit: false,
            vol_hold: None,
            cursor_hidden: false,
            _quit: quit,
            _bounds: bounds,
            _activation: activation,
            _input_subs: HashMap::new(),
            _network_input_subs: vec![sub_addr, sub_pair_addr, sub_pair_code],
        }
    }

    fn show_toast(&mut self, text: impl Into<String>, is_error: bool) {
        self.toast = Some(ToastMsg {
            text: text.into(),
            is_error,
            created: Instant::now(),
        });
    }

    fn hidden_ready_devices(&self) -> Vec<MirrorDevice> {
        self.devices
            .iter()
            .filter(|d| {
                d.can_mirror()
                    && !self.visible_serials.iter().any(|s| s == &d.serial)
                    && !self.panes.contains_key(&d.serial)
                    && !self.connecting.contains_key(&d.serial)
            })
            .cloned()
            .collect()
    }

    fn primary_connecting(&self) -> Option<(&String, &ConnectingUiState)> {
        self.connecting
            .iter()
            .min_by_key(|(_, state)| state.started)
    }

    fn spinner_angle(&self) -> f32 {
        let elapsed = self
            .primary_connecting()
            .map(|(_, s)| s.started.elapsed().as_secs_f32())
            .unwrap_or(0.0);
        (elapsed * std::f32::consts::TAU * 1.15) % std::f32::consts::TAU
    }

    fn format_connecting_stage(state: &ConnectingUiState) -> String {
        let secs = state.started.elapsed().as_secs();
        if secs >= 2 {
            format!("{} ({secs}s)", state.stage)
        } else {
            state.stage.clone()
        }
    }

    fn default_connecting_stage(platform: Platform) -> String {
        match platform {
            Platform::Android => "正在连接 Android…".into(),
            Platform::Ios => "正在连接 iPhone…".into(),
            Platform::Harmony => "正在连接 HarmonyOS…".into(),
        }
    }

    fn pane_has_frame(&self, serial: &str) -> bool {
        self.panes
            .get(serial)
            .map(|p| p.frame_w > 0 && p.frame_h > 0)
            .unwrap_or(false)
    }

    fn request_layout(&mut self, serials: Vec<String>) {
        self.layout_request = Some(serials);
    }

    fn ready_visible_serials(&self) -> Vec<String> {
        self.visible_serials
            .iter()
            .filter(|s| self.pane_has_frame(s))
            .cloned()
            .collect()
    }

    fn maybe_request_ready_layout(&mut self) {
        let target = self.ready_visible_serials();
        let active = self
            .pending_layout
            .as_ref()
            .map(|p| &p.serials)
            .unwrap_or(&self.layout_serials);
        if &target != active {
            self.request_layout(target);
        }
    }

    fn focused_pane(&self) -> Option<&DevicePane> {
        self.focused_serial
            .as_ref()
            .and_then(|serial| self.panes.get(serial))
    }

    fn ensure_pane(
        &mut self,
        serial: String,
        name: String,
        platform: Platform,
        is_network: bool,
        cx: &mut Context<Self>,
    ) {
        self.closing_serials.remove(&serial);
        if let Some(pane) = self.panes.get_mut(&serial) {
            pane.device_name = name;
            pane.platform = platform;
            pane.is_network = is_network;
            pane.status = "已连接".into();
            if !self.visible_serials.iter().any(|s| s == &serial) {
                self.visible_serials.push(serial.clone());
            }
            if self.layout_serials.is_empty() || self.layout_serials.iter().any(|s| s == &serial) {
                self.focused_serial = Some(serial.clone());
            }
            self.maybe_request_ready_layout();
            return;
        }
        let input = cx.new(|cx| TextInput::new(cx, "输入中文或文本，回车发送到手机…"));
        let serial_for_sub = serial.clone();
        let sub = cx.subscribe(&input, move |this, _, event: &TextInputEvent, cx| {
            match event {
                TextInputEvent::Submit(text) => {
                    this.commit_text(&serial_for_sub, text.clone());
                    cx.notify();
                }
                TextInputEvent::Cancel => {
                    if let Some(pane) = this.panes.get_mut(&serial_for_sub) {
                        pane.ime_open = false;
                    }
                    this.pending_focus_video = Some(serial_for_sub.clone());
                    cx.notify();
                }
            }
        });
        let disk = Prefs::load();
        self.prefs.devices = disk.devices;
        self.prefs.stay_awake = disk.stay_awake;
        self.prefs.quality = disk.quality;
        let pane = DevicePane::new(
            name,
            platform,
            is_network,
            self.session.pointer(&serial),
            self.session.mailbox(&serial),
            self.prefs.quality_for_device(&serial, platform, is_network),
            input,
            cx.focus_handle(),
            self.prefs.crosshair_for(&serial),
            self.prefs.stay_awake_for(&serial),
            self.prefs.display_on_for(&serial),
            cx,
        );
        self.panes.insert(serial.clone(), pane);
        self._input_subs.insert(serial.clone(), sub);
        if !self.visible_serials.iter().any(|s| s == &serial) {
            self.visible_serials.push(serial.clone());
        }
        if self.layout_serials.is_empty() {
            self.focused_serial = Some(serial);
        }
        self.add_picker_open = false;
    }

    fn remove_pane_immediately(&mut self, serial: &str) {
        if let Some(pane) = self.panes.get_mut(serial) {
            pane.pointer.reset();
            pane.pointer.set_enabled(false);
        }
        self.panes.remove(serial);
        self._input_subs.remove(serial);
        self.visible_serials.retain(|s| s != serial);
        self.locked_pane_widths.remove(serial);
        self.closing_serials.remove(serial);
        if self.focused_serial.as_deref() == Some(serial) {
            self.focused_serial = self
                .layout_serials
                .iter()
                .rev()
                .find(|s| s.as_str() != serial && !self.closing_serials.contains(*s))
                .cloned()
                .or_else(|| self.visible_serials.last().cloned());
        }
        if self.dragging_serial.as_deref() == Some(serial) {
            self.dragging_serial = None;
        }
        if self.vol_hold.as_ref().map(|(s, _, _, _)| s.as_str()) == Some(serial) {
            self.vol_hold = None;
        }
        if self.quality_menu_serial.as_deref() == Some(serial) {
            self.clear_quality_menu();
        }
    }

    fn begin_close_pane(&mut self, serial: &str, reason: String) {
        if self.closing_serials.contains(serial) {
            return;
        }
        if self.quality_menu_serial.as_deref() == Some(serial) {
            self.clear_quality_menu();
        }
        if let Some(pane) = self.panes.get_mut(serial) {
            pane.pointer.reset();
            pane.pointer.set_enabled(false);
            pane.status = reason.clone();
        }
        if self.dragging_serial.as_deref() == Some(serial) {
            self.dragging_serial = None;
        }
        if self.vol_hold.as_ref().map(|(s, _, _, _)| s.as_str()) == Some(serial) {
            self.vol_hold = None;
        }
        self.visible_serials.retain(|s| s != serial);

        let in_layout = self.layout_serials.iter().any(|s| s == serial);
        if in_layout {
            self.closing_serials.insert(serial.to_string());
            if self.visible_serials.is_empty() {
                self.close_status = Some(reason);
            }
            let target = self.ready_visible_serials();
            self.request_layout(target);
        } else {
            if let Some(pending) = &mut self.pending_layout {
                pending.serials.retain(|s| s != serial);
            }
            self.remove_pane_immediately(serial);
            if self.visible_serials.is_empty() {
                self.set_system_cursor_hidden(false);
                self.status = reason;
                self.add_picker_open = false;
            }
            self.maybe_request_ready_layout();
        }
    }

    fn finish_closed_panes(&mut self) {
        let finished: Vec<String> = self
            .closing_serials
            .iter()
            .filter(|s| !self.layout_serials.iter().any(|layout| layout == *s))
            .cloned()
            .collect();
        for serial in finished {
            self.remove_pane_immediately(&serial);
        }
        if self.layout_serials.is_empty() && self.visible_serials.is_empty() {
            self.set_system_cursor_hidden(false);
            if let Some(reason) = self.close_status.take() {
                self.status = reason;
            }
            self.add_picker_open = false;
        }
    }

    fn tick(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let events: Vec<UiEvent> = self.session.events.lock().drain(..).collect();
        let mut dirty = !events.is_empty();

        let next_phase = self.updater.phase();
        if next_phase != self.update_phase {
            if matches!(next_phase, UpdatePhase::Idle) && self.update_panel_open {
                self.update_panel_open = false;
                self.update_panel_bounds.set(Bounds::default());
                self.sync_hover_if_active(window, cx);
            }
            self.update_phase = next_phase;
            dirty = true;
        }
        for notice in self.updater.drain_notices() {
            match notice {
                UpdateNotice::UpToDate { version } => {
                    self.show_toast(format!("当前已是最新版本 (v{version})"), false);
                    dirty = true;
                }
                UpdateNotice::FoundUpdate { manual } => {
                    if manual {
                        self.update_panel_open = true;
                        self.add_picker_open = false;
                        self.network_panel_open = false;
                        self.clear_quality_menu();
                    }
                    dirty = true;
                }
                UpdateNotice::CheckFailed { message } => {
                    self.show_toast(format!("检查更新失败: {message}"), true);
                    dirty = true;
                }
                UpdateNotice::LastCheckRecorded(ts) => {
                    self.prefs.update.last_check_ts = Some(ts);
                    let prefs_snapshot = self.prefs.clone();
                    cx.background_executor()
                        .spawn(async move {
                            let _ = prefs_snapshot.save_update_prefs();
                        })
                        .detach();
                }
                UpdateNotice::ReadyToQuit => {
                    cx.quit();
                    return;
                }
            }
        }
        for event in events {
            match event {
                UiEvent::Devices(devices) => {
                    self.devices = devices;
                    if self.add_picker_open && self.hidden_ready_devices().is_empty() {
                        self.add_picker_open = false;
                        self.add_picker_bounds.set(Bounds::default());
                        self.sync_hover_if_active(window, cx);
                    }
                }
                UiEvent::NetworkHistory(history) => {
                    self.network_history = history;
                }
                UiEvent::NetworkActionResult {
                    action,
                    platform,
                    address,
                    ok,
                    message,
                } => {
                    self.network_busy = false;
                    self.network_busy_label = None;
                    if action == NetworkActionKind::SwitchToWireless {
                        self.switching_wireless.clear();
                    }
                    self.network_feedback = Some((ok, message.clone()));
                    if ok {
                        match action {
                            NetworkActionKind::Connect => {
                                self.network_addr_input.update(cx, |input, cx| input.clear(cx));
                            }
                            NetworkActionKind::Pair => {
                                self.network_pair_code_input
                                    .update(cx, |input, cx| input.clear(cx));
                                if platform == Platform::Android {
                                    if let Some(host_prefix) = address
                                        .as_deref()
                                        .and_then(|addr| addr.rsplit_once(':').map(|(h, _)| h))
                                        .filter(|h| !h.is_empty())
                                    {
                                        let prefill = format!("{host_prefix}:");
                                        self.network_addr_input
                                            .update(cx, |input, cx| input.set_text(prefill, cx));
                                    }
                                    self.network_mode = NetworkPanelMode::Connect;
                                    self.pending_focus_network = true;
                                }
                            }
                            NetworkActionKind::Disconnect | NetworkActionKind::SwitchToWireless => {
                            }
                        }
                    }
                    self.show_toast(message, !ok);
                }
                UiEvent::Connecting {
                    serial,
                    name,
                    platform,
                    is_network,
                    stage,
                } => {
                    self.error.clear();
                    self.status = stage.clone();
                    if self.layout_serials.iter().any(|s| s == &serial) {
                        if let Some(pane) = self.panes.get_mut(&serial) {
                            pane.status = stage;
                        }
                    } else if let Some(entry) = self.connecting.get_mut(&serial) {
                        entry.name = name;
                        entry.platform = platform;
                        entry.is_network = is_network;
                        entry.stage = stage;
                    } else {
                        self.connecting.insert(
                            serial,
                            ConnectingUiState {
                                name,
                                platform,
                                is_network,
                                stage,
                                started: Instant::now(),
                            },
                        );
                    }
                }
                UiEvent::Status { serial, message } => {
                    self.status = message.clone();
                    let is_connecting_serial = serial
                        .as_ref()
                        .map(|s| self.connecting.contains_key(s))
                        .unwrap_or(false);
                    if let Some(serial) = serial.as_ref() {
                        if let Some(entry) = self.connecting.get_mut(serial) {
                            entry.stage = message.clone();
                        }
                        if let Some(pane) = self.panes.get_mut(serial) {
                            pane.status = message.clone();
                        }
                    }
                    if !self.layout_serials.is_empty()
                        && !is_connecting_serial
                        && !message.is_empty()
                        && message != "已连接"
                    {
                        self.show_toast(message, false);
                    }
                }
                UiEvent::Error { serial, message } => {
                    if let Some(serial) = serial.as_ref() {
                        self.connecting.remove(serial);
                    }
                    self.error = message.clone();
                    self.status = message.clone();
                    self.show_toast(message, true);
                }
                UiEvent::Connected {
                    name,
                    serial,
                    platform,
                    is_network,
                } => {
                    self.error.clear();
                    self.ensure_pane(serial.clone(), name.clone(), platform, is_network, cx);
                    if self.pane_has_frame(&serial) {
                        self.connecting.remove(&serial);
                        self.status = "已连接".into();
                    } else {
                        let waiting = "已连接，等待画面…".to_string();
                        self.status = waiting.clone();
                        if let Some(pane) = self.panes.get_mut(&serial) {
                            pane.status = waiting.clone();
                        }
                        if let Some(entry) = self.connecting.get_mut(&serial) {
                            entry.name = name;
                            entry.platform = platform;
                            entry.is_network = is_network;
                            entry.stage = waiting;
                        } else {
                            self.connecting.insert(
                                serial,
                                ConnectingUiState {
                                    name,
                                    platform,
                                    is_network,
                                    stage: waiting,
                                    started: Instant::now(),
                                },
                            );
                        }
                    }
                }
                UiEvent::Disconnected { serial, reason } => {
                    if reason == "正在切换清晰度" {
                        if let Some(pane) = self.panes.get_mut(&serial) {
                            pane.surface_view.update(cx, |v, cx| v.clear_frame(cx));
                            pane.status = reason;
                        }
                    } else {
                        self.connecting.remove(&serial);
                        if self.closing_serials.contains(&serial) {
                            if let Some(pane) = self.panes.get_mut(&serial) {
                                pane.status = reason;
                            }
                        } else if self.panes.contains_key(&serial) {
                            self.begin_close_pane(&serial, reason);
                        } else if self.layout_serials.is_empty() && self.connecting.is_empty() {
                            self.status = reason;
                        }
                    }
                }
                UiEvent::Fps { serial, fps } => {
                    if let Some(pane) = self.panes.get_mut(&serial) {
                        pane.fps = fps;
                    }
                }
                UiEvent::Quality {
                    serial,
                    selected,
                    actual,
                } => {
                    self.prefs.set_device_quality(&serial, selected);
                    if let Some(pane) = self.panes.get_mut(&serial) {
                        pane.quality_selected = selected;
                        pane.quality_actual = actual;
                    }
                }
                UiEvent::Recording {
                    serial,
                    on,
                    elapsed,
                    path,
                } => {
                    if on && self.quality_menu_serial.as_deref() == Some(serial.as_str()) {
                        self.clear_quality_menu();
                    }
                    if let Some(pane) = self.panes.get_mut(&serial) {
                        pane.recording = on;
                        pane.record_elapsed = elapsed;
                        if !on {
                            pane.record_with_overlay = false;
                        }
                        if path.is_some() {
                            pane.last_capture = path;
                        }
                    }
                }
                UiEvent::StayAwake { serial, enabled } => {
                    self.prefs.set_device_stay_awake(&serial, enabled);
                    if let Some(pane) = self.panes.get_mut(&serial) {
                        pane.stay_awake = enabled;
                    }
                }
                UiEvent::DisplayPower { serial, on } => {
                    self.prefs.set_device_display_on(&serial, on);
                    if let Some(pane) = self.panes.get_mut(&serial) {
                        pane.display_on = on;
                    }
                }
            }
        }

        // Pull latest decoded frames directly from each pane's mailbox.
        // Steady-state frames only re-render that pane's lightweight `VideoSurfaceView`
        // without triggering a full `DevicitApp` chrome rebuild.
        let mut need_ready_layout = false;
        let mut need_fit = false;
        for (serial, pane) in &mut self.panes {
            if self.closing_serials.contains(serial) {
                continue;
            }
            if let Some(frame) = pane.mailbox.take_if_newer(&mut pane.last_frame_seq) {
                let width = frame.width;
                let height = frame.height;
                let prev_w = pane.frame_w;
                let prev_h = pane.frame_h;
                pane.surface_view.update(cx, |v, cx| v.set_frame(frame, cx));
                if width != prev_w || height != prev_h {
                    pane.frame_w = width;
                    pane.frame_h = height;
                    let in_layout = self.layout_serials.iter().any(|s| s == serial);
                    if in_layout {
                        dirty = true;
                    }
                    if width > 0 && height > 0 {
                        if self.connecting.remove(serial).is_some() {
                            pane.status = "已连接".into();
                            dirty = true;
                        }
                        let orientation_changed = prev_w > 0
                            && prev_h > 0
                            && ((width > height) != (prev_w > prev_h));
                        if !pane.did_initial_fit || orientation_changed {
                            pane.did_initial_fit = true;
                            if in_layout {
                                need_fit = true;
                            }
                        }
                        need_ready_layout = true;
                    }
                }
            }
        }
        if need_fit {
            self.pending_fit = true;
            dirty = true;
        }
        if need_ready_layout {
            self.maybe_request_ready_layout();
        }

        if let Some(changed_at) = self.pending_geom_save {
            if changed_at.elapsed() >= Duration::from_millis(400) {
                self.pending_geom_save = None;
                let prefs_snapshot = self.prefs.clone();
                cx.background_executor()
                    .spawn(async move {
                        let _ = prefs_snapshot.save_window_geom();
                    })
                    .detach();
            }
        }

        if let Some(toast) = &self.toast {
            let ttl = if toast.is_error {
                Duration::from_secs(5)
            } else {
                Duration::from_secs(3)
            };
            if toast.created.elapsed() > ttl {
                self.toast = None;
                dirty = true;
            }
        }

        if let Some((serial, code, started, last_repeat)) = self.vol_hold.clone() {
            if started.elapsed() > Duration::from_millis(400)
                && last_repeat.elapsed() >= Duration::from_millis(120)
            {
                self.session.send_key_click(&serial, code);
                self.vol_hold = Some((serial, code, started, Instant::now()));
            }
        }

        let now = Instant::now();
        let mut any_animating = false;
        for pane in self.panes.values() {
            if pane.crosshair_enabled && pane.pointer.is_animating(now) {
                any_animating = true;
                pane.surface_view.update(cx, |_, cx| cx.notify());
            }
            if pane
                .surface_view
                .update(cx, |view, cx| view.tick_flash(now, cx))
            {
                any_animating = true;
            }
        }

        if self.sync_layout_transition(window, cx) {
            dirty = true;
        }

        let connecting_active = !self.connecting.is_empty();
        if connecting_active {
            dirty = true;
        } else if !self.layout_serials.is_empty() && self.status == "已连接，等待画面…" {
            self.status = "已连接".into();
            dirty = true;
        }

        let want_fast = any_animating
            || connecting_active
            || self.vol_hold.is_some()
            || self.layout_request.is_some()
            || self.pending_layout.is_some()
            || self.toast.is_some()
            || self.pending_geom_save.is_some();
        self.fast_tick.store(want_fast, Ordering::Relaxed);

        if dirty {
            cx.notify();
        }
    }

    fn send(&self, cmd: CommandMsg) {
        self.session.send_cmd(cmd);
    }

    fn send_to(&self, serial: &str, event: InputEvent) {
        self.session.send_input(serial, event);
    }

    fn hide_pane(&mut self, serial: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.send(CommandMsg::Stop(serial.to_string()));
        self.begin_close_pane(serial, "已断开".into());
        let committed = self.sync_layout_transition(window, cx);
        if committed || self.pending_layout.is_none() {
            cx.notify();
        } else {
            self.fast_tick.store(true, Ordering::Relaxed);
        }
    }

    fn start_device(&mut self, serial: String, cx: &mut Context<Self>) {
        self.add_picker_open = false;
        self.network_panel_open = false;
        self.clear_quality_menu();
        if self.connecting.contains_key(&serial) || self.panes.contains_key(&serial) {
            return;
        }
        let (name, platform, is_network) = self
            .devices
            .iter()
            .find(|d| d.serial == serial)
            .map(|d| (d.name.clone(), d.platform, d.is_network()))
            .unwrap_or_else(|| (serial.clone(), Platform::Android, false));
        let stage = Self::default_connecting_stage(platform);
        self.error.clear();
        self.status = stage.clone();
        self.connecting.insert(
            serial.clone(),
            ConnectingUiState {
                name,
                platform,
                is_network,
                stage,
                started: Instant::now(),
            },
        );
        self.fast_tick.store(true, Ordering::Relaxed);
        self.send(CommandMsg::Start(serial));
        cx.notify();
    }

    fn toggle_network_panel(&mut self, window: &Window, cx: &mut Context<Self>) {
        self.network_panel_open = !self.network_panel_open;
        if self.network_panel_open {
            self.add_picker_open = false;
            self.update_panel_open = false;
            self.clear_quality_menu();
            self.network_feedback = None;
            self.pending_focus_network = true;
        } else {
            self.network_panel_bounds.set(Bounds::default());
            self.sync_hover_if_active(window, cx);
        }
        cx.notify();
    }

    fn submit_network_connect(&mut self, cx: &mut Context<Self>) {
        if self.network_busy {
            return;
        }
        let address = self.network_addr_input.read(cx).text().trim().to_string();
        if address.is_empty() {
            self.network_feedback = Some((false, "请输入设备 IP 或 IP:端口".into()));
            cx.notify();
            return;
        }
        self.network_busy = true;
        self.network_busy_label = Some("正在连接网络设备…".into());
        self.network_feedback = None;
        self.send(CommandMsg::ConnectNetwork {
            platform: self.network_platform,
            address,
        });
        cx.notify();
    }

    fn submit_android_pair(&mut self, cx: &mut Context<Self>) {
        if self.network_busy {
            return;
        }
        let address = self
            .network_pair_addr_input
            .read(cx)
            .text()
            .trim()
            .to_string();
        let code = self
            .network_pair_code_input
            .read(cx)
            .text()
            .trim()
            .to_string();
        if address.is_empty() || code.is_empty() {
            self.network_feedback = Some((false, "请填写配对地址（IP:端口）与 6 位配对码".into()));
            cx.notify();
            return;
        }
        self.network_busy = true;
        self.network_busy_label = Some("正在进行 Android 无线配对…".into());
        self.network_feedback = None;
        self.send(CommandMsg::PairAndroid { address, code });
        cx.notify();
    }

    fn reconnect_network_endpoint(&mut self, platform: Platform, address: String, cx: &mut Context<Self>) {
        if self.network_busy {
            return;
        }
        self.network_busy = true;
        self.network_busy_label = Some(format!("正在连接 {address}…"));
        self.network_feedback = None;
        self.send(CommandMsg::ConnectNetwork { platform, address });
        cx.notify();
    }

    fn disconnect_network_endpoint(&mut self, platform: Platform, address: String, cx: &mut Context<Self>) {
        self.network_feedback = None;
        self.send(CommandMsg::DisconnectNetwork { platform, address });
        cx.notify();
    }

    fn switch_usb_to_wireless(&mut self, platform: Platform, usb_serial: String, cx: &mut Context<Self>) {
        if self.network_busy || self.switching_wireless.contains(&usb_serial) {
            return;
        }
        self.switching_wireless.insert(usb_serial.clone());
        self.network_busy = true;
        self.network_busy_label = Some("正在开启无线调试通道…".into());
        self.network_feedback = None;
        self.send(CommandMsg::SwitchToWireless {
            platform,
            usb_serial,
        });
        cx.notify();
    }

    fn cancel_connecting(&mut self, serial: &str, cx: &mut Context<Self>) {
        self.connecting.remove(serial);
        if self.panes.contains_key(serial) && !self.layout_serials.iter().any(|s| s == serial) {
            self.remove_pane_immediately(serial);
        }
        if self.layout_serials.is_empty() && self.connecting.is_empty() {
            self.status = "已取消连接".into();
        }
        self.send(CommandMsg::Stop(serial.to_string()));
        cx.notify();
    }

    fn chrome_height_for(&self, serials: &[String]) -> f32 {
        let mut h = TITLEBAR_HEIGHT + FOOTER_HEIGHT;
        if !serials.is_empty() {
            h += QUALITY_BAR_HEIGHT;
        }
        if serials
            .iter()
            .any(|s| self.panes.get(s).map(|p| p.ime_open).unwrap_or(false))
        {
            h += IME_DRAWER_HEIGHT;
        }
        h
    }

    fn target_window_size(
        &self,
        serials: &[String],
        window: &Window,
        cx: &App,
    ) -> Option<(f32, f32)> {
        if serials.is_empty() {
            return Some(Self::empty_window_size(window, cx));
        }
        let panes: Vec<(u32, u32)> = serials
            .iter()
            .filter_map(|s| self.panes.get(s).map(|p| (p.frame_w, p.frame_h)))
            .collect();
        if panes.len() != serials.len() || panes.iter().any(|(w, h)| *w == 0 || *h == 0) {
            return None;
        }
        let chrome_h = self.chrome_height_for(serials);
        let display = window.display(cx).or_else(|| cx.primary_display());
        let display_size = display
            .map(|d| d.visible_bounds().size)
            .unwrap_or(size(px(1440.), px(900.)));
        let max_w = (f32::from(display_size.width) * 0.96).floor().max(520.0);
        let max_h = (f32::from(display_size.height) * 0.96).floor().max(540.0);

        let cur = window.viewport_size();
        let any_landscape = panes.iter().any(|(w, h)| *w as f32 / *h as f32 > 1.0);

        let mut target_h =
            f32::from(cur.height).clamp(if any_landscape { WINDOW_MIN_HEIGHT } else { 520.0 }, max_h);
        if any_landscape && target_h > max_h * 0.68 {
            target_h = (max_h * 0.64).max(WINDOW_MIN_HEIGHT);
        }
        let mut video_h = (target_h - chrome_h).max(240.0);
        let rails = RAIL_WIDTH * panes.len() as f32 + panes.len().saturating_sub(1) as f32;
        let mut target_w = panes
            .iter()
            .map(|(w, h)| video_h * (*w as f32 / *h as f32))
            .sum::<f32>()
            + rails;

        if target_w > max_w {
            target_w = max_w;
            let video_budget = (target_w - rails).max(160.0);
            let aspect_sum: f32 = panes.iter().map(|(w, h)| *w as f32 / *h as f32).sum();
            video_h = (video_budget / aspect_sum.max(0.1)).max(240.0);
            target_h = (video_h + chrome_h)
                .round()
                .clamp(WINDOW_MIN_HEIGHT, max_h);
        }
        let min_w = (280.0 * panes.len() as f32).min(max_w).max(WINDOW_MIN_WIDTH);
        target_w = target_w.round().clamp(min_w, max_w);
        target_h = target_h.round().clamp(WINDOW_MIN_HEIGHT, max_h);
        Some((target_w, target_h))
    }

    fn empty_window_size(window: &Window, cx: &App) -> (f32, f32) {
        let display = window.display(cx).or_else(|| cx.primary_display());
        let height = display
            .map(|d| (f32::from(d.visible_bounds().size.height) * 0.82).clamp(640.0, 880.0))
            .unwrap_or(800.0)
            .round();
        let video_h = (height - TITLEBAR_HEIGHT - FOOTER_HEIGHT).max(400.0);
        let width = (video_h * 0.45 + RAIL_WIDTH).clamp(360.0, 520.0).round();
        (width, height)
    }

    fn schedule_window_resize(
        &self,
        window: &mut Window,
        target_w: f32,
        target_h: f32,
        cx: &mut Context<Self>,
    ) {
        let next_gen = self.resize_gen.get().wrapping_add(1);
        self.resize_gen.set(next_gen);

        let Ok(handle) = raw_window_handle::HasWindowHandle::window_handle(window) else {
            window.resize(size(px(target_w), px(target_h)));
            return;
        };
        let RawWindowHandle::AppKit(appkit) = handle.as_raw() else {
            window.resize(size(px(target_w), px(target_h)));
            return;
        };
        // SAFETY: `AppKitWindowHandle::ns_view` points to the live `GPUIView` on the main thread.
        // Retaining both `NSView` and `NSWindow` keeps the Objective-C objects valid until the
        // foreground task runs.
        let (ns_view, ns_window) = unsafe {
            let view_ref = appkit.ns_view.cast::<NSView>().as_ref();
            let Some(win) = view_ref.window() else {
                window.resize(size(px(target_w), px(target_h)));
                return;
            };
            (view_ref.retain(), win)
        };

        let resize_gen = self.resize_gen.clone();
        let window_closed = self.window_closed.clone();
        cx.foreground_executor()
            .spawn(async move {
                if resize_gen.get() != next_gen || window_closed.get() || !ns_window.isVisible() {
                    return;
                }
                let cur_frame = ns_window.frame();
                let target_frame_size = ns_window
                    .frameRectForContentRect(NSRect::new(
                        NSPoint::new(0.0, 0.0),
                        NSSize::new(target_w as f64, target_h as f64),
                    ))
                    .size;
                let ((origin_x, origin_y), (frame_w, frame_h)) = top_left_anchored_frame(
                    (cur_frame.origin.x, cur_frame.origin.y),
                    (cur_frame.size.width, cur_frame.size.height),
                    (target_frame_size.width, target_frame_size.height),
                );
                let ((origin_x, origin_y), (frame_w, frame_h)) =
                    if let Some(screen) = ns_window.screen() {
                        let visible = screen.visibleFrame();
                        clamp_appkit_frame_to_visible(
                            (origin_x, origin_y),
                            (frame_w, frame_h),
                            (visible.origin.x, visible.origin.y),
                            (visible.size.width, visible.size.height),
                        )
                    } else {
                        ((origin_x, origin_y), (frame_w, frame_h))
                    };
                let new_frame = NSRect::new(
                    NSPoint::new(origin_x, origin_y),
                    NSSize::new(frame_w, frame_h),
                );

                // Commit the window frame change and GPUI's transactional Metal presentation
                // inside one CoreAnimation transaction, before returning to the runloop where
                // CADisplayLink could otherwise steal `invalidator.dirty` asynchronously.
                CATransaction::begin();
                CATransaction::setDisableActions(true);
                ns_window.setFrame_display(new_frame, true);
                if let Some(layer) = ns_view.layer() {
                    layer.setNeedsDisplay();
                    layer.displayIfNeeded();
                }
                CATransaction::commit();
            })
            .detach();
    }

    fn fit_window_to_video(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.pending_layout.is_some() || self.layout_request.is_some() {
            return;
        }
        if let Some((target_w, target_h)) = self.target_window_size(&self.layout_serials, window, cx)
        {
            self.schedule_window_resize(window, target_w, target_h, cx);
        }
    }

    fn lock_layout_widths(&mut self, window: &Window) {
        self.locked_pane_widths.clear();
        let viewport_w = f32::from(window.viewport_size().width);
        let fallback = if self.layout_serials.is_empty() {
            viewport_w
        } else {
            (viewport_w / self.layout_serials.len() as f32).max(1.0)
        };
        for (idx, serial) in self.layout_serials.iter().enumerate() {
            let split_border = if idx > 0 { 1.0 } else { 0.0 };
            let width = self
                .panes
                .get(serial)
                .map(|p| p.pane_width())
                .filter(|w| *w > 1.0)
                .map(|w| w + split_border)
                .unwrap_or(fallback);
            self.locked_pane_widths.insert(serial.clone(), width);
        }
    }

    fn commit_pending_layout(&mut self) -> bool {
        let Some(pending) = self.pending_layout.take() else {
            return false;
        };
        let prev = std::mem::replace(&mut self.layout_serials, pending.serials);
        let newly_added = self
            .layout_serials
            .iter()
            .rev()
            .find(|s| !prev.iter().any(|p| p == *s))
            .cloned();

        self.finish_closed_panes();

        if let Some(added) = newly_added {
            self.focused_serial = Some(added.clone());
            self.pending_focus_video = Some(added);
        } else if self
            .focused_serial
            .as_ref()
            .map(|s| !self.layout_serials.iter().any(|layout| layout == s))
            .unwrap_or(true)
        {
            self.focused_serial = self.layout_serials.last().cloned();
            if let Some(serial) = self.focused_serial.clone() {
                self.pending_focus_video = Some(serial);
            }
        }
        self.locked_pane_widths.clear();
        true
    }

    fn sync_layout_transition(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let mut committed = false;
        if let Some(pending) = &self.pending_layout {
            let cur = window.viewport_size();
            let cur_w = f32::from(cur.width);
            let cur_h = f32::from(cur.height);
            let matches_target = (cur_w - pending.target_w).abs() <= 2.0
                && (cur_h - pending.target_h).abs() <= 2.0;
            if pending.resized
                || matches_target
                || pending.started.elapsed() >= Duration::from_millis(120)
            {
                committed |= self.commit_pending_layout();
            } else {
                return false;
            }
        }

        let Some(target) = self.layout_request.clone() else {
            return committed;
        };
        let Some((target_w, target_h)) = self.target_window_size(&target, window, cx) else {
            return committed;
        };
        self.layout_request = None;

        let cur = window.viewport_size();
        let cur_w = f32::from(cur.width);
        let cur_h = f32::from(cur.height);
        let needs_resize = (cur_w - target_w).abs() > 1.5 || (cur_h - target_h).abs() > 1.5;

        if target == self.layout_serials && !needs_resize {
            self.locked_pane_widths.clear();
            return committed;
        }

        if !needs_resize {
            self.pending_layout = Some(PendingLayout {
                serials: target,
                target_w,
                target_h,
                start_w: cur_w,
                start_h: cur_h,
                resized: true,
                started: Instant::now(),
            });
            committed |= self.commit_pending_layout();
            return committed;
        }

        if self.locked_pane_widths.is_empty() {
            self.lock_layout_widths(window);
        }
        self.schedule_window_resize(window, target_w, target_h, cx);
        self.pending_layout = Some(PendingLayout {
            serials: target,
            target_w,
            target_h,
            start_w: cur_w,
            start_h: cur_h,
            resized: false,
            started: Instant::now(),
        });
        committed
    }

    fn clear_quality_menu(&mut self) {
        self.quality_menu_serial = None;
    }

    fn close_quality_menu(&mut self, window: &Window, cx: &mut Context<Self>) {
        if self.quality_menu_serial.take().is_some() {
            self.sync_hover_if_active(window, cx);
        }
    }

    fn point_in_open_panel(open: bool, bounds: Bounds<Pixels>, pos: Point<Pixels>) -> bool {
        open && bounds.size.width > px(0.) && bounds.size.height > px(0.) && bounds.contains(&pos)
    }

    fn pos_in_floating_panel(&self, pos: Point<Pixels>) -> bool {
        self.quality_menu_serial.is_some()
            || Self::point_in_open_panel(self.add_picker_open, self.add_picker_bounds.get(), pos)
            || Self::point_in_open_panel(
                self.update_panel_open,
                self.update_panel_bounds.get(),
                pos,
            )
            || Self::point_in_open_panel(
                self.network_panel_open,
                self.network_panel_bounds.get(),
                pos,
            )
    }

    fn pane_at_video(&self, pos: Point<Pixels>) -> Option<String> {
        if self.pos_in_floating_panel(pos) {
            return None;
        }
        for serial in &self.layout_serials {
            if let Some(pane) = self.panes.get(serial) {
                if pane.video_bounds.get().contains(&pos) {
                    return Some(serial.clone());
                }
            }
        }
        None
    }

    fn clear_pointer_hover(&mut self, cx: &mut Context<Self>) {
        for serial in self.layout_serials.clone() {
            if let Some(pane) = self.panes.get_mut(&serial) {
                if !pane.crosshair_enabled || pane.dragging {
                    continue;
                }
                let prev = pane.pointer.version();
                pane.pointer.set_hover(None);
                if pane.pointer.version() != prev {
                    pane.surface_view.update(cx, |_, cx| cx.notify());
                }
            }
        }
        self.sync_system_cursor();
    }

    fn sync_hover_if_active(&mut self, window: &Window, cx: &mut Context<Self>) {
        if !self.any_crosshair() {
            return;
        }
        if window.is_window_active() {
            self.sync_pointer_hover(window.mouse_position(), cx);
        } else {
            self.set_system_cursor_hidden(false);
        }
    }

    fn sync_pointer_hover(&mut self, pos: Point<Pixels>, cx: &mut Context<Self>) {
        let hover_serial = self.pane_at_video(pos);
        for serial in self.layout_serials.clone() {
            if let Some(pane) = self.panes.get_mut(&serial) {
                if !pane.crosshair_enabled {
                    continue;
                }
                let prev = pane.pointer.version();
                if hover_serial.as_deref() == Some(serial.as_str()) {
                    pane.pointer.set_hover(pane.hover_norm(pos));
                } else if !pane.dragging {
                    pane.pointer.set_hover(None);
                }
                if pane.pointer.version() != prev {
                    pane.surface_view.update(cx, |_, cx| cx.notify());
                }
            }
        }
        self.sync_system_cursor();
    }

    fn any_crosshair(&self) -> bool {
        self.panes.values().any(|p| p.crosshair_enabled)
    }

    fn sync_system_cursor(&mut self) {
        let hide = self.panes.values().any(|pane| {
            pane.crosshair_enabled && pane.pointer.snapshot(Instant::now()).is_some()
        });
        self.set_system_cursor_hidden(hide);
    }

    fn set_system_cursor_hidden(&mut self, hidden: bool) {
        if self.cursor_hidden == hidden {
            return;
        }
        if hidden {
            NSCursor::hide();
        } else {
            NSCursor::unhide();
        }
        self.cursor_hidden = hidden;
    }

    fn send_touch(
        &self,
        serial: &str,
        action: u8,
        pos: Point<Pixels>,
        pressure: f32,
        allow_outside: bool,
    ) -> bool {
        let Some(pane) = self.panes.get(serial) else {
            return false;
        };
        if let Some((x, y)) = pane.map_point(pos, allow_outside) {
            self.send_to(
                serial,
                InputEvent::Touch {
                    action,
                    x,
                    y,
                    width: pane.frame_w as u16,
                    height: pane.frame_h as u16,
                    pressure,
                },
            );
            true
        } else {
            false
        }
    }

    fn release_active_inputs(&mut self, pos: Option<Point<Pixels>>, cx: &mut Context<Self>) {
        self.vol_hold = None;
        if let Some(serial) = self.dragging_serial.clone() {
            if let Some(pane) = self.panes.get_mut(&serial) {
                pane.dragging = false;
            }
            self.dragging_serial = None;
            if let Some(pos) = pos {
                self.send_touch(&serial, ACTION_UP, pos, 0.0, true);
            }
        }
        if self.any_crosshair() {
            for pane in self.panes.values() {
                if pane.crosshair_enabled {
                    pane.pointer.release();
                    pane.surface_view.update(cx, |_, cx| cx.notify());
                }
            }
            self.fast_tick.store(true, Ordering::Relaxed);
            if let Some(pos) = pos {
                self.sync_pointer_hover(pos, cx);
            } else {
                self.sync_system_cursor();
            }
        } else {
            self.set_system_cursor_hidden(false);
        }
    }

    fn toggle_always_on_top(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let next = !self.prefs.always_on_top;
        self.prefs.always_on_top = next;
        pin::set_always_on_top(window, next);
        cx.set_menus(build_menus(self.prefs.update.auto_check, next));
        let prefs_snapshot = self.prefs.clone();
        cx.background_executor()
            .spawn(async move {
                let _ = prefs_snapshot.save_always_on_top();
            })
            .detach();
        cx.notify();
    }

    fn toggle_crosshair(&mut self, serial: &str, window: &Window, cx: &mut Context<Self>) {
        let Some(pane) = self.panes.get_mut(serial) else {
            return;
        };
        let next = !pane.crosshair_enabled;
        pane.crosshair_enabled = next;
        pane.pointer.set_enabled(next);
        pane.surface_view
            .update(cx, |v, cx| v.set_crosshair_enabled(next, cx));
        let recording = pane.recording;
        let record_with_overlay = pane.record_with_overlay;
        if next {
            self.sync_pointer_hover(window.mouse_position(), cx);
        } else {
            pane.pointer.set_hover(None);
            self.sync_system_cursor();
        }
        self.prefs.set_device_crosshair(serial, next);
        let prefs_snapshot = self.prefs.clone();
        let serial_owned = serial.to_string();
        cx.background_executor()
            .spawn(async move {
                let _ = prefs_snapshot.save_device_crosshair(&serial_owned);
            })
            .detach();
        if next && recording && !record_with_overlay {
            self.show_toast("录屏中开启标识仅预览显示，下次录屏会录入准星", false);
        }
    }

    fn toggle_stay_awake(&mut self, serial: &str) {
        let Some(pane) = self.panes.get(serial) else {
            return;
        };
        if !matches!(pane.platform, Platform::Android | Platform::Harmony) {
            self.show_toast("仅 Android 和 HarmonyOS 支持永不熄屏", false);
            return;
        }
        let enabled = !pane.stay_awake;
        if let Some(pane) = self.panes.get_mut(serial) {
            pane.stay_awake = enabled;
        }
        self.prefs.set_device_stay_awake(serial, enabled);
        self.send(CommandMsg::SetStayAwake {
            serial: serial.to_string(),
            enabled,
        });
    }

    fn toggle_display_power(&mut self, serial: &str) {
        let Some(pane) = self.panes.get(serial) else {
            return;
        };
        if matches!(pane.platform, Platform::Harmony) {
            self.show_toast("HarmonyOS 系统限制，无法在关闭物理屏幕后继续投屏", false);
            return;
        }
        if !matches!(pane.platform, Platform::Android) {
            self.show_toast("仅 Android 支持开关物理屏幕", false);
            return;
        }
        let on = !pane.display_on;
        let stay_awake = pane.stay_awake;
        if let Some(pane) = self.panes.get_mut(serial) {
            pane.display_on = on;
        }
        self.prefs.set_device_display_on(serial, on);
        if !on && !stay_awake {
            if let Some(pane) = self.panes.get_mut(serial) {
                pane.stay_awake = true;
            }
            self.prefs.set_device_stay_awake(serial, true);
        }
        self.send(CommandMsg::SetDisplayPower {
            serial: serial.to_string(),
            on,
        });
    }

    fn start_or_stop_record(&mut self, serial: &str) {
        let Some(pane) = self.panes.get_mut(serial) else {
            return;
        };
        if pane.recording {
            self.send(CommandMsg::StopRecord(serial.to_string()));
        } else {
            pane.record_with_overlay = pane.crosshair_enabled;
            if self.quality_menu_serial.as_deref() == Some(serial) {
                self.clear_quality_menu();
            }
            self.send(CommandMsg::StartRecord(serial.to_string()));
        }
    }

    fn take_screenshot(&mut self, serial: &str, cx: &mut Context<Self>) {
        let Some(pane) = self.panes.get(serial) else {
            return;
        };
        let Some(frame) = pane.mailbox.latest() else {
            self.show_toast("当前暂无画面，无法截图", true);
            self.fast_tick.store(true, Ordering::Relaxed);
            cx.notify();
            return;
        };
        let device_name = pane.device_name.clone();
        pane.surface_view
            .update(cx, |v, cx| v.trigger_shutter_flash(cx));
        self.fast_tick.store(true, Ordering::Relaxed);

        let serial_owned = serial.to_string();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { screenshot::capture_frame(&frame, &device_name) })
                .await;
            let _ = this.update(cx, move |this, cx| {
                match result {
                    Ok(shot) => {
                        let image = Image::from_bytes(ImageFormat::Png, shot.png_bytes);
                        cx.write_to_clipboard(ClipboardItem::new_image(&image));
                        if let Some(pane) = this.panes.get_mut(&serial_owned) {
                            pane.last_capture = Some(shot.path);
                        }
                        this.show_toast("已截图并复制到剪贴板", false);
                    }
                    Err(err) => {
                        log::error!("screenshot failed ({serial_owned}): {err:#}");
                        this.show_toast(format!("截图失败: {err}"), true);
                    }
                }
                this.fast_tick.store(true, Ordering::Relaxed);
                cx.notify();
            });
        })
        .detach();
    }

    fn on_video_key(
        &mut self,
        serial: &str,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if event.keystroke.key == "escape" && self.quality_menu_serial.is_some() {
            self.close_quality_menu(window, cx);
            cx.notify();
            return;
        }
        if let Some(pane) = self.panes.get(serial) {
            if pane.input.read(cx).focus_handle.is_focused(window) {
                return;
            }
        }
        let key = event.keystroke.key.as_str();
        let mods = event.keystroke.modifiers;
        if keymap::is_system_key(key, mods.platform, mods.control) {
            return;
        }
        if mods.platform {
            return;
        }
        if let Some(code) = keymap::android_keycode(key) {
            self.send_to(
                serial,
                InputEvent::Key {
                    action: control::ACTION_DOWN,
                    keycode: code,
                },
            );
            self.send_to(
                serial,
                InputEvent::Key {
                    action: control::ACTION_UP,
                    keycode: code,
                },
            );
        } else if let Some(ch) = &event.keystroke.key_char {
            if ch.is_ascii() {
                self.send_to(serial, InputEvent::Text(ch.clone()));
            }
        }
    }

    fn commit_text(&mut self, serial: &str, text: String) {
        if text.is_empty() {
            return;
        }
        self.send_to(serial, InputEvent::Paste(text.clone()));
        let platform = self.panes.get(serial).map(|p| p.platform);
        if matches!(platform, Some(Platform::Ios)) {
            if text.is_ascii() {
                self.show_toast("已发送到 iPhone", false);
            } else {
                self.show_toast("iOS 暂不支持直接粘贴中文，请在手机上粘贴", false);
            }
        } else {
            self.show_toast("已发送到手机", false);
        }
    }

    fn send_input_text(&mut self, serial: &str, cx: &mut Context<Self>) {
        let Some(input) = self.panes.get(serial).map(|p| p.input.clone()) else {
            return;
        };
        let text = input.update(cx, |input, cx| input.take_committed(cx));
        self.commit_text(serial, text);
    }

    fn toggle_ime(&mut self, serial: &str) {
        let Some(pane) = self.panes.get_mut(serial) else {
            return;
        };
        pane.ime_open = !pane.ime_open;
        if pane.ime_open {
            self.pending_focus_ime = Some(serial.to_string());
        } else {
            self.pending_focus_video = Some(serial.to_string());
        }
        self.focused_serial = Some(serial.to_string());
    }

    fn schedule_pick_adb(window: &Window, cx: &mut Context<Self>) {
        // NSOpenPanel runs a modal loop that still drains the main queue.
        // Open it only after the current GPUI borrow is released, and do not
        // hold an App borrow while the panel is up.
        cx.spawn_in(window, async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(16))
                .await;
            let Some(path) = rfd::FileDialog::new().pick_file() else {
                return;
            };
            let _ = this.update_in(cx, move |this, _, cx| {
                this.send(CommandMsg::PickAdb(path));
                this.error.clear();
                this.show_toast("已记住 adb 路径", false);
                cx.notify();
            });
        })
        .detach();
    }

    fn schedule_pick_hdc(window: &Window, cx: &mut Context<Self>) {
        cx.spawn_in(window, async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(16))
                .await;
            let Some(path) = rfd::FileDialog::new().pick_file() else {
                return;
            };
            let _ = this.update_in(cx, move |this, _, cx| {
                this.send(CommandMsg::PickHdc(path));
                this.error.clear();
                this.show_toast("已记住 hdc 路径", false);
                cx.notify();
            });
        })
        .detach();
    }

    fn focused_serial_or_first(&self) -> Option<String> {
        self.focused_serial
            .clone()
            .or_else(|| self.layout_serials.first().cloned())
    }
}

impl Focusable for DevicitApp {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        if let Some(pane) = self.focused_pane() {
            pane.video_focus.clone()
        } else {
            self.focus_handle.clone()
        }
    }
}

impl Render for DevicitApp {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.sync_layout_transition(window, cx);
        if self.pending_fit {
            self.pending_fit = false;
            self.fit_window_to_video(window, cx);
        }
        if self.pending_focus_network {
            self.pending_focus_network = false;
            let focus = if self.network_platform == Platform::Android
                && self.network_mode == NetworkPanelMode::Pair
            {
                self.network_pair_addr_input.read(cx).focus_handle.clone()
            } else {
                self.network_addr_input.read(cx).focus_handle.clone()
            };
            window.focus(&focus, cx);
        } else if let Some(serial) = self.pending_focus_ime.clone() {
            self.pending_focus_ime = None;
            if let Some(pane) = self.panes.get(&serial) {
                let focus = pane.input.read(cx).focus_handle.clone();
                window.focus(&focus, cx);
            }
        } else if let Some(serial) = self.pending_focus_video.clone() {
            self.pending_focus_video = None;
            if let Some(pane) = self.panes.get(&serial) {
                window.focus(&pane.video_focus, cx);
            }
        }

        if !self.add_picker_open {
            self.add_picker_bounds.set(Bounds::default());
        }
        if !self.update_panel_open {
            self.update_panel_bounds.set(Bounds::default());
        }
        if !self.network_panel_open {
            self.network_panel_bounds.set(Bounds::default());
        }
        let quality_menu_valid = self
            .quality_menu_serial
            .as_deref()
            .map(|serial| {
                self.layout_serials.iter().any(|s| s == serial)
                    && self
                        .panes
                        .get(serial)
                        .map(|p| {
                            !p.recording
                                && matches!(p.platform, Platform::Android | Platform::Harmony)
                        })
                        .unwrap_or(false)
            })
            .unwrap_or(false);
        if !quality_menu_valid {
            self.clear_quality_menu();
        }
        let open_quality_serial = self.quality_menu_serial.clone();

        if window.is_window_active() {
            self.sync_system_cursor();
        } else {
            self.set_system_cursor_hidden(false);
        }

        div()
            .id("devicit-root")
            .size_full()
            .relative()
            .flex()
            .flex_col()
            .bg(theme::bg_canvas())
            .text_color(theme::text_primary())
            .on_mouse_move(cx.listener(|this, ev: &MouseMoveEvent, _, cx| {
                if let Some(serial) = this.dragging_serial.clone() {
                    this.send_touch(&serial, ACTION_MOVE, ev.position, 1.0, true);
                }
                if this.any_crosshair() {
                    this.sync_pointer_hover(ev.position, cx);
                }
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, ev: &MouseUpEvent, _, cx| {
                    this.release_active_inputs(Some(ev.position), cx);
                }),
            )
            .on_mouse_up_out(
                MouseButton::Left,
                cx.listener(|this, ev: &MouseUpEvent, _, cx| {
                    this.release_active_inputs(Some(ev.position), cx);
                }),
            )
            .on_action(cx.listener(|this, _: &About, _, cx| {
                this.show_toast(
                    format!(
                        "devicit v{} · scrcpy-server v5.2 (Apache-2.0) · idevice (MIT) · HOScrcpy",
                        current_version_string()
                    ),
                    false,
                );
                cx.notify();
            }))
            .on_action(cx.listener(|this, _: &CheckForUpdates, _, cx| {
                this.updater.check_manual();
                cx.notify();
            }))
            .on_action(cx.listener(|this, _: &ToggleAutoUpdateCheck, _, cx| {
                let next = !this.prefs.update.auto_check;
                this.prefs.update.auto_check = next;
                this.updater.set_auto_check(next);
                cx.set_menus(build_menus(next, this.prefs.always_on_top));
                let prefs_snapshot = this.prefs.clone();
                cx.background_executor()
                    .spawn(async move {
                        let _ = prefs_snapshot.save_update_prefs();
                    })
                    .detach();
                this.show_toast(
                    if next {
                        "已开启自动检查更新"
                    } else {
                        "已关闭自动检查更新"
                    },
                    false,
                );
                cx.notify();
            }))
            .on_action(cx.listener(|_this, _: &PickAdb, window, cx| {
                Self::schedule_pick_adb(window, cx);
            }))
            .on_action(cx.listener(|_this, _: &PickHdc, window, cx| {
                Self::schedule_pick_hdc(window, cx);
            }))
            .on_action(cx.listener(|this, _: &ToggleNetworkPanel, window, cx| {
                this.toggle_network_panel(window, cx);
            }))
            .on_action(cx.listener(|this, _: &ToggleAlwaysOnTop, window, cx| {
                this.toggle_always_on_top(window, cx);
            }))
            .on_action(cx.listener(|this, _: &ToggleIme, _, cx| {
                if let Some(serial) = this.focused_serial_or_first() {
                    this.toggle_ime(&serial);
                    cx.notify();
                }
            }))
            .on_action(cx.listener(|this, _: &FitAspect, window, cx| {
                this.fit_window_to_video(window, cx);
            }))
            .on_action(cx.listener(|this, _: &ToggleRecord, _, _| {
                if let Some(serial) = this.focused_serial_or_first() {
                    this.start_or_stop_record(&serial);
                }
            }))
            .on_action(cx.listener(|this, _: &ToggleCrosshair, window, cx| {
                if let Some(serial) = this.focused_serial_or_first() {
                    this.toggle_crosshair(&serial, window, cx);
                    cx.notify();
                }
            }))
            .on_action(cx.listener(|this, _: &Back, _, _| {
                if let Some(serial) = this.focused_serial_or_first() {
                    this.send_to(&serial, InputEvent::Back);
                }
            }))
            .on_action(cx.listener(|this, _: &Home, _, _| {
                if let Some(serial) = this.focused_serial_or_first() {
                    this.send_to(&serial, InputEvent::KeyClick(KEYCODE_HOME));
                }
            }))
            .on_action(cx.listener(|this, _: &Recents, _, _| {
                if let Some(serial) = this.focused_serial_or_first() {
                    this.send_to(&serial, InputEvent::Recents);
                }
            }))
            .on_action(cx.listener(|this, _: &Power, _, _| {
                if let Some(serial) = this.focused_serial_or_first() {
                    this.send_to(&serial, InputEvent::KeyClick(control::KEYCODE_POWER));
                }
            }))
            .on_action(cx.listener(|this, _: &VolUp, _, _| {
                if let Some(serial) = this.focused_serial_or_first() {
                    this.send_to(&serial, InputEvent::KeyClick(control::KEYCODE_VOLUME_UP));
                }
            }))
            .on_action(cx.listener(|this, _: &VolDown, _, _| {
                if let Some(serial) = this.focused_serial_or_first() {
                    this.send_to(
                        &serial,
                        InputEvent::KeyClick(control::KEYCODE_VOLUME_DOWN),
                    );
                }
            }))
            .on_action(cx.listener(|this, _: &ToggleStayAwake, _, cx| {
                if let Some(serial) = this.focused_serial_or_first() {
                    this.toggle_stay_awake(&serial);
                    cx.notify();
                }
            }))
            .on_action(cx.listener(|this, _: &ToggleDisplayPower, _, cx| {
                if let Some(serial) = this.focused_serial_or_first() {
                    this.toggle_display_power(&serial);
                    cx.notify();
                }
            }))
            .child(self.titlebar(cx))
            .child(self.workspace(window, cx))
            .when(self.layout_serials.is_empty(), |el| el.child(self.footer(cx)))
            .when(self.add_picker_open, |el| el.child(self.add_picker(cx)))
            .when(self.update_panel_open, |el| el.child(self.update_panel(cx)))
            .when(self.network_panel_open, |el| el.child(self.network_panel(cx)))
            .when_some(open_quality_serial, |el, serial| {
                el.child(self.quality_dropdown_overlay(&serial, window, cx))
            })
    }
}

impl DevicitApp {
    fn titlebar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let recording = self.panes.values().any(|p| p.recording);
        let connected = !self.layout_serials.is_empty();
        let connecting = !self.connecting.is_empty();
        let show_plus = !self.hidden_ready_devices().is_empty();
        let dot_color = if recording {
            theme::danger_solid()
        } else if connected {
            theme::success()
        } else if connecting {
            theme::accent()
        } else if !self.error.is_empty() {
            theme::warning()
        } else {
            theme::text_muted()
        };

        let connecting_pill = if connected {
            self.titlebar_connecting_pill(cx)
        } else {
            None
        };
        let update_pill = self.titlebar_update_pill(cx);
        let always_on_top = self.prefs.always_on_top;
        let pin_tip = if always_on_top {
            "取消置顶"
        } else {
            "窗口置顶"
        };

        div()
            .h(px(TITLEBAR_HEIGHT))
            .w_full()
            .flex_shrink_0()
            .flex()
            .items_center()
            .gap(px(6.))
            .pr(px(10.))
            .bg(theme::bg_chrome())
            .border_b_1()
            .border_color(theme::border_subtle())
            .child(
                div()
                    .flex_1()
                    .h_full()
                    .pl(px(TRAFFIC_LIGHTS_WIDTH))
                    .pr(px(8.))
                    .overflow_hidden()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .window_control_area(WindowControlArea::Drag)
                    .child(
                        div()
                            .w(px(7.))
                            .h(px(7.))
                            .flex_shrink_0()
                            .rounded_full()
                            .bg(dot_color),
                    )
                    .child(
                        div()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .truncate()
                            .text_size(px(12.5))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme::text_primary())
                            .child("Devicit"),
                    ),
            )
            .when_some(connecting_pill, |el, pill| el.child(pill))
            .when_some(update_pill, |el, pill| el.child(pill))
            .child(
                div()
                    .id("titlebar-network")
                    .w(px(24.))
                    .h(px(24.))
                    .flex_shrink_0()
                    .rounded(px(6.))
                    .border_1()
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor_pointer()
                    .when(self.network_panel_open, |el| {
                        el.bg(theme::accent_soft())
                            .border_color(theme::accent_border())
                            .hover(|s| s.bg(rgba(0x3b82f636)))
                    })
                    .when(!self.network_panel_open, |el| {
                        el.bg(theme::bg_surface())
                            .border_color(rgba(0x00000000))
                            .hover(|s| s.bg(theme::bg_hover()))
                            .active(|s| s.bg(theme::bg_active()))
                    })
                    .tooltip(Tooltip::build("连接网络设备", Some("⌘⇧N")))
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.toggle_network_panel(window, cx);
                    }))
                    .child(
                        svg()
                            .data(icons::WIFI)
                            .size(px(13.))
                            .text_color(if self.network_panel_open {
                                theme::accent()
                            } else {
                                theme::text_secondary()
                            }),
                    ),
            )
            .when(show_plus, |el| {
                el.child(
                    div()
                        .id("tab-add")
                        .w(px(24.))
                        .h(px(24.))
                        .rounded(px(6.))
                        .flex()
                        .items_center()
                        .justify_center()
                        .cursor_pointer()
                        .bg(theme::bg_surface())
                        .hover(|s| s.bg(theme::bg_hover()))
                        .tooltip(Tooltip::build("添加设备", None))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.add_picker_open = !this.add_picker_open;
                            if this.add_picker_open {
                                this.update_panel_open = false;
                                this.network_panel_open = false;
                                this.clear_quality_menu();
                            }
                            cx.notify();
                        }))
                        .child(
                            svg()
                                .data(icons::PLUS)
                                .size(px(13.))
                                .text_color(theme::text_secondary()),
                        ),
                )
            })
            .child(
                div()
                    .id("titlebar-always-on-top")
                    .w(px(24.))
                    .h(px(24.))
                    .flex_shrink_0()
                    .rounded(px(6.))
                    .border_1()
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor_pointer()
                    .when(always_on_top, |el| {
                        el.bg(theme::accent_soft())
                            .border_color(theme::accent_border())
                            .hover(|s| s.bg(rgba(0x3b82f636)))
                    })
                    .when(!always_on_top, |el| {
                        el.bg(theme::bg_surface())
                            .border_color(rgba(0x00000000))
                            .hover(|s| s.bg(theme::bg_hover()))
                            .active(|s| s.bg(theme::bg_active()))
                    })
                    .tooltip(Tooltip::build(pin_tip, None))
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.toggle_always_on_top(window, cx);
                    }))
                    .child(
                        svg()
                            .data(icons::PIN)
                            .size(px(13.))
                            .text_color(if always_on_top {
                                theme::accent()
                            } else {
                                theme::text_secondary()
                            }),
                    ),
            )
    }

    fn titlebar_connecting_pill(&self, cx: &mut Context<Self>) -> Option<gpui::AnyElement> {
        let (serial, state) = self.primary_connecting()?;
        let serial_cancel = serial.clone();
        let stage_tip = Self::format_connecting_stage(state);
        let label = if self.connecting.len() > 1 {
            format!("正在连接 {} 台设备…", self.connecting.len())
        } else {
            format!("连接 {}…", state.name)
        };
        let angle = self.spinner_angle();

        let pill = div()
            .id("titlebar-connecting-pill")
            .h(px(22.))
            .pl(px(8.))
            .pr(px(4.))
            .flex_shrink_0()
            .rounded(px(99.))
            .bg(theme::accent_soft())
            .border_1()
            .border_color(theme::accent_border())
            .flex()
            .items_center()
            .gap(px(5.))
            .text_size(px(11.))
            .font_weight(FontWeight::MEDIUM)
            .text_color(theme::accent())
            .tooltip(Tooltip::build(stage_tip, None))
            .child(
                svg()
                    .data(icons::LOADER)
                    .size(px(12.))
                    .flex_shrink_0()
                    .text_color(theme::accent())
                    .with_transformation(Transformation::rotate(radians(angle))),
            )
            .child(div().max_w(px(130.)).truncate().child(label))
            .child(
                div()
                    .id("titlebar-connecting-cancel")
                    .w(px(16.))
                    .h(px(16.))
                    .rounded(px(99.))
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor_pointer()
                    .hover(|s| s.bg(theme::bg_hover()))
                    .tooltip(Tooltip::build("取消连接", None))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.cancel_connecting(&serial_cancel, cx);
                    }))
                    .child(
                        svg()
                            .data(icons::CLOSE)
                            .size(px(9.5))
                            .text_color(theme::accent()),
                    ),
            );

        Some(pill.into_any_element())
    }

    fn titlebar_update_pill(&self, cx: &mut Context<Self>) -> Option<gpui::AnyElement> {
        let (label, tip, is_error, interactive) = match &self.update_phase {
            UpdatePhase::Idle => return None,
            UpdatePhase::Checking { manual: false } => return None,
            UpdatePhase::Checking { manual: true } => (
                "检查中…".to_string(),
                "正在检查更新".to_string(),
                false,
                false,
            ),
            UpdatePhase::Available(info) => (
                format!("v{}", info.version),
                format!("发现新版本 v{}，点击查看更新", info.version),
                false,
                true,
            ),
            UpdatePhase::Downloading {
                received, total, ..
            } => {
                let text = match total {
                    Some(total) if *total > 0 => {
                        let pct = ((*received as f64 / *total as f64) * 100.0).clamp(0.0, 100.0);
                        format!("更新 {:.0}%", pct)
                    }
                    _ => format!("更新 {}", format_bytes(*received)),
                };
                (text, "正在下载更新，点击查看进度".to_string(), false, true)
            }
            UpdatePhase::Verifying { .. } => (
                "校验中…".to_string(),
                "正在校验更新包完整性".to_string(),
                false,
                true,
            ),
            UpdatePhase::Installing { .. } => (
                "重启中…".to_string(),
                "正在应用更新并重启".to_string(),
                false,
                true,
            ),
            UpdatePhase::Failed { .. } => (
                "更新失败".to_string(),
                "点击查看错误详情或重试".to_string(),
                true,
                true,
            ),
        };

        let (bg, border, fg) = if is_error {
            (theme::danger_soft(), theme::danger_border(), theme::danger())
        } else {
            (theme::accent_soft(), theme::accent_border(), theme::accent())
        };

        let pill = div()
            .id("titlebar-update-pill")
            .h(px(22.))
            .px(px(8.))
            .flex_shrink_0()
            .rounded(px(99.))
            .bg(bg)
            .border_1()
            .border_color(border)
            .flex()
            .items_center()
            .gap(px(4.))
            .text_size(px(11.))
            .font_weight(FontWeight::MEDIUM)
            .text_color(fg)
            .tooltip(Tooltip::build(tip, None))
            .when(interactive, |el| {
                el.cursor_pointer()
                    .hover(|s| s.opacity(0.9))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.update_panel_open = !this.update_panel_open;
                        if this.update_panel_open {
                            this.add_picker_open = false;
                            this.network_panel_open = false;
                            this.clear_quality_menu();
                        }
                        cx.notify();
                    }))
            })
            .child(svg().data(icons::UPDATE_ARROW).size(px(12.)).text_color(fg))
            .child(label);

        Some(pill.into_any_element())
    }

    fn floating_panel(
        &self,
        id: &'static str,
        width: f32,
        bounds_cell: Rc<Cell<Bounds<Pixels>>>,
        content: impl IntoElement,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        div()
            .id(id)
            .absolute()
            .top(px(TITLEBAR_HEIGHT + 6.))
            .right(px(10.))
            .w(px(width))
            .occlude()
            .hover_listener_mode(HoverListenerMode::InputModalityIndependent)
            .on_hover(cx.listener(|this, hovered: &bool, window, cx| {
                if !this.any_crosshair() {
                    return;
                }
                if *hovered {
                    this.clear_pointer_hover(cx);
                } else {
                    this.sync_hover_if_active(window, cx);
                }
            }))
            .on_mouse_move(cx.listener(|this, ev: &MouseMoveEvent, _, cx| {
                if let Some(serial) = this.dragging_serial.clone() {
                    this.send_touch(&serial, ACTION_MOVE, ev.position, 1.0, true);
                }
                if this.any_crosshair() {
                    this.clear_pointer_hover(cx);
                }
            }))
            .child(
                gpui::canvas(|_, _, _| (), move |bounds, _, _, _| {
                    if bounds_cell.get() != bounds {
                        bounds_cell.set(bounds);
                    }
                })
                .absolute()
                .inset_0(),
            )
            .child(content)
    }

    fn update_panel(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let any_recording = self.panes.values().any(|p| p.recording);
        let cur_ver = current_version_string();

        let (title, body_el): (&'static str, gpui::AnyElement) = match &self.update_phase {
            UpdatePhase::Available(info) => {
                ("发现新版本", self.update_panel_available(info, &cur_ver, any_recording, cx))
            }
            UpdatePhase::Downloading {
                info,
                received,
                total,
            } => (
                "正在下载更新",
                self.update_panel_downloading(info, *received, *total, cx),
            ),
            UpdatePhase::Verifying { info } => (
                "正在校验更新",
                self.update_panel_busy(
                    &cur_ver,
                    &info.version,
                    "正在校验 SHA-256 摘要、Info.plist 与代码签名…",
                ),
            ),
            UpdatePhase::Installing { info } => (
                "正在安装更新",
                self.update_panel_busy(&cur_ver, &info.version, "正在替换应用并准备自动重启…"),
            ),
            UpdatePhase::Failed { message, info, .. } => (
                "更新失败",
                self.update_panel_failed(message, info.as_ref(), cx),
            ),
            UpdatePhase::Checking { .. } => (
                "检查更新",
                div()
                    .text_size(px(12.))
                    .text_color(theme::text_secondary())
                    .child("正在检查最新版本…")
                    .into_any_element(),
            ),
            UpdatePhase::Idle => (
                "已是最新版本",
                div()
                    .text_size(px(12.))
                    .text_color(theme::text_secondary())
                    .child(format!("当前版本 v{cur_ver} 已是最新"))
                    .into_any_element(),
            ),
        };

        let card = div()
            .w_full()
            .p(px(12.))
            .rounded(px(10.))
            .bg(theme::bg_elevated())
            .border_1()
            .border_color(theme::border_strong())
            .shadow_md()
            .flex()
            .flex_col()
            .gap(px(10.))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_size(px(12.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme::text_primary())
                            .child(title),
                    )
                    .child(
                        div()
                            .id("update-panel-close")
                            .w(px(20.))
                            .h(px(20.))
                            .rounded(px(5.))
                            .flex()
                            .items_center()
                            .justify_center()
                            .cursor_pointer()
                            .hover(|s| s.bg(theme::bg_hover()))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.update_panel_open = false;
                                this.update_panel_bounds.set(Bounds::default());
                                this.sync_hover_if_active(window, cx);
                                cx.notify();
                            }))
                            .child(
                                svg()
                                    .data(icons::CLOSE)
                                    .size(px(11.))
                                    .text_color(theme::text_muted()),
                            ),
                    ),
            )
            .child(body_el);

        self.floating_panel(
            "update-panel",
            288.,
            self.update_panel_bounds.clone(),
            card,
            cx,
        )
    }

    fn update_panel_available(
        &self,
        info: &ReleaseInfo,
        cur_ver: &str,
        any_recording: bool,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let can_self_update = info.installability.can_self_update();
        let unavailable_reason = info.installability.unavailable_reason().map(str::to_string);
        let html_url = info.html_url.clone();
        let html_url_dl = info.html_url.clone();
        let skip_ver = info.version.clone();
        let size_label = info.asset_size.map(format_bytes);

        div()
            .flex()
            .flex_col()
            .gap(px(8.))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_size(px(12.))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme::text_primary())
                            .child(format!("v{cur_ver} → v{}", info.version)),
                    )
                    .when_some(size_label, |el, size_text| {
                        el.child(
                            div()
                                .text_size(px(11.))
                                .text_color(theme::text_muted())
                                .child(size_text),
                        )
                    }),
            )
            .child(
                div()
                    .p(px(8.))
                    .rounded(px(7.))
                    .bg(theme::bg_surface())
                    .border_1()
                    .border_color(theme::border_subtle())
                    .flex()
                    .flex_col()
                    .gap(px(6.))
                    .child(
                        div()
                            .text_size(px(11.5))
                            .text_color(theme::text_secondary())
                            .child(info.notes.clone()),
                    )
                    .child(
                        div()
                            .id("update-open-notes")
                            .self_start()
                            .flex()
                            .items_center()
                            .gap(px(4.))
                            .text_size(px(11.))
                            .text_color(theme::accent())
                            .cursor_pointer()
                            .hover(|s| s.opacity(0.85))
                            .on_click(move |_, _, _| {
                                let _ = std::process::Command::new("open").arg(&html_url).spawn();
                            })
                            .child("查看完整更新日志")
                            .child(
                                svg()
                                    .data(icons::EXTERNAL_LINK)
                                    .size(px(11.))
                                    .text_color(theme::accent()),
                            ),
                    ),
            )
            .when(any_recording && can_self_update, |el| {
                el.child(
                    div()
                        .px(px(8.))
                        .py(px(6.))
                        .rounded(px(6.))
                        .bg(theme::warning_soft())
                        .text_size(px(11.))
                        .text_color(theme::warning())
                        .child("正在录屏中，请先停止录屏后再执行一键更新"),
                )
            })
            .when_some(unavailable_reason, |el, reason| {
                el.child(
                    div()
                        .px(px(8.))
                        .py(px(6.))
                        .rounded(px(6.))
                        .bg(theme::bg_surface())
                        .text_size(px(11.))
                        .text_color(theme::text_secondary())
                        .child(reason),
                )
            })
            .child(if can_self_update {
                let disabled = any_recording;
                div()
                    .id("update-install-now")
                    .w_full()
                    .h(px(30.))
                    .rounded(px(7.))
                    .bg(theme::accent())
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_size(px(12.))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme::text_primary())
                    .when(disabled, |el| el.opacity(0.45))
                    .when(!disabled, |el| {
                        el.cursor_pointer()
                            .hover(|s| s.bg(theme::accent_hover()))
                            .on_click(cx.listener(|this, _, _, cx| {
                                if this.panes.values().any(|p| p.recording) {
                                    this.show_toast("请先停止录屏后再更新", true);
                                    cx.notify();
                                    return;
                                }
                                this.updater.start_install();
                                cx.notify();
                            }))
                    })
                    .child("一键更新并重启")
                    .into_any_element()
            } else {
                div()
                    .id("update-open-release")
                    .w_full()
                    .h(px(30.))
                    .rounded(px(7.))
                    .bg(theme::accent())
                    .hover(|s| s.bg(theme::accent_hover()))
                    .cursor_pointer()
                    .flex()
                    .items_center()
                    .justify_center()
                    .gap(px(5.))
                    .text_size(px(12.))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme::text_primary())
                    .on_click(move |_, _, _| {
                        let _ = std::process::Command::new("open").arg(&html_url_dl).spawn();
                    })
                    .child("打开发布页下载")
                    .child(
                        svg()
                            .data(icons::EXTERNAL_LINK)
                            .size(px(12.))
                            .text_color(theme::text_primary()),
                    )
                    .into_any_element()
            })
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .child(
                        div()
                            .id("update-later")
                            .flex_1()
                            .h(px(26.))
                            .rounded(px(6.))
                            .bg(theme::bg_surface())
                            .border_1()
                            .border_color(theme::border_default())
                            .hover(|s| s.bg(theme::bg_hover()))
                            .cursor_pointer()
                            .flex()
                            .items_center()
                            .justify_center()
                            .text_size(px(11.5))
                            .text_color(theme::text_secondary())
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.update_panel_open = false;
                                this.update_panel_bounds.set(Bounds::default());
                                this.sync_hover_if_active(window, cx);
                                cx.notify();
                            }))
                            .child("稍后提醒"),
                    )
                    .child(
                        div()
                            .id("update-skip")
                            .flex_1()
                            .h(px(26.))
                            .rounded(px(6.))
                            .bg(theme::bg_surface())
                            .border_1()
                            .border_color(theme::border_default())
                            .hover(|s| s.bg(theme::bg_hover()))
                            .cursor_pointer()
                            .flex()
                            .items_center()
                            .justify_center()
                            .text_size(px(11.5))
                            .text_color(theme::text_secondary())
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.prefs.update.skipped_version = Some(skip_ver.clone());
                                let prefs_snapshot = this.prefs.clone();
                                cx.background_executor()
                                    .spawn(async move {
                                        let _ = prefs_snapshot.save_update_prefs();
                                    })
                                    .detach();
                                this.updater.skip_version(skip_ver.clone());
                                this.update_panel_open = false;
                                this.update_panel_bounds.set(Bounds::default());
                                this.sync_hover_if_active(window, cx);
                                this.show_toast(format!("已跳过 v{skip_ver}"), false);
                                cx.notify();
                            }))
                            .child("跳过此版本"),
                    ),
            )
            .into_any_element()
    }

    fn update_panel_downloading(
        &self,
        info: &ReleaseInfo,
        received: u64,
        total: Option<u64>,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let ratio = match total {
            Some(total) if total > 0 => (received as f32 / total as f32).clamp(0.0, 1.0),
            _ => 0.0,
        };
        let progress_text = match total {
            Some(total) if total > 0 => format!(
                "{} / {} · {:.0}%",
                format_bytes(received),
                format_bytes(total),
                ratio * 100.0
            ),
            _ => format!("已下载 {}", format_bytes(received)),
        };

        div()
            .flex()
            .flex_col()
            .gap(px(8.))
            .child(
                div()
                    .text_size(px(12.))
                    .text_color(theme::text_secondary())
                    .child(format!("正在下载 Devicit v{}", info.version)),
            )
            .child(
                div()
                    .w_full()
                    .h(px(6.))
                    .rounded(px(99.))
                    .bg(theme::bg_track())
                    .overflow_hidden()
                    .child(
                        div()
                            .h_full()
                            .w(relative(ratio))
                            .rounded(px(99.))
                            .bg(theme::accent()),
                    ),
            )
            .child(
                div()
                    .text_size(px(11.))
                    .text_color(theme::text_muted())
                    .child(progress_text),
            )
            .child(
                div()
                    .id("update-cancel")
                    .w_full()
                    .h(px(28.))
                    .rounded(px(6.))
                    .bg(theme::bg_surface())
                    .border_1()
                    .border_color(theme::border_default())
                    .hover(|s| s.bg(theme::bg_hover()))
                    .cursor_pointer()
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_size(px(11.5))
                    .text_color(theme::text_primary())
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.updater.cancel_download();
                        cx.notify();
                    }))
                    .child("取消下载"),
            )
            .into_any_element()
    }

    fn update_panel_busy(
        &self,
        cur_ver: &str,
        target_ver: &str,
        status: &str,
    ) -> gpui::AnyElement {
        div()
            .flex()
            .flex_col()
            .gap(px(6.))
            .child(
                div()
                    .text_size(px(12.))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme::text_primary())
                    .child(format!("v{cur_ver} → v{target_ver}")),
            )
            .child(
                div()
                    .text_size(px(11.5))
                    .text_color(theme::text_secondary())
                    .child(status.to_string()),
            )
            .into_any_element()
    }

    fn update_panel_failed(
        &self,
        message: &str,
        info: Option<&ReleaseInfo>,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let has_info = info.is_some();
        let html_url = info.map(|i| i.html_url.clone());

        div()
            .flex()
            .flex_col()
            .gap(px(8.))
            .child(
                div()
                    .p(px(8.))
                    .rounded(px(7.))
                    .bg(theme::danger_soft())
                    .border_1()
                    .border_color(theme::danger_border())
                    .text_size(px(11.5))
                    .text_color(theme::danger())
                    .child(message.to_string()),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .child(
                        div()
                            .id("update-retry")
                            .flex_1()
                            .h(px(28.))
                            .rounded(px(6.))
                            .bg(theme::accent())
                            .hover(|s| s.bg(theme::accent_hover()))
                            .cursor_pointer()
                            .flex()
                            .items_center()
                            .justify_center()
                            .text_size(px(11.5))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme::text_primary())
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if has_info {
                                    this.updater.start_install();
                                } else {
                                    this.updater.check_manual();
                                }
                                cx.notify();
                            }))
                            .child("重试"),
                    )
                    .when_some(html_url, |el, url| {
                        el.child(
                            div()
                                .id("update-failed-open")
                                .flex_1()
                                .h(px(28.))
                                .rounded(px(6.))
                                .bg(theme::bg_surface())
                                .border_1()
                                .border_color(theme::border_default())
                                .hover(|s| s.bg(theme::bg_hover()))
                                .cursor_pointer()
                                .flex()
                                .items_center()
                                .justify_center()
                                .text_size(px(11.5))
                                .text_color(theme::text_primary())
                                .on_click(move |_, _, _| {
                                    let _ = std::process::Command::new("open").arg(&url).spawn();
                                })
                                .child("手动下载"),
                        )
                    })
                    .child(
                        div()
                            .id("update-failed-dismiss")
                            .px(px(10.))
                            .h(px(28.))
                            .rounded(px(6.))
                            .bg(theme::bg_surface())
                            .border_1()
                            .border_color(theme::border_default())
                            .hover(|s| s.bg(theme::bg_hover()))
                            .cursor_pointer()
                            .flex()
                            .items_center()
                            .justify_center()
                            .text_size(px(11.5))
                            .text_color(theme::text_secondary())
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.updater.dismiss_failure();
                                this.update_panel_open = false;
                                this.update_panel_bounds.set(Bounds::default());
                                this.sync_hover_if_active(window, cx);
                                cx.notify();
                            }))
                            .child("关闭"),
                    ),
            )
            .into_any_element()
    }

    fn device_identity(&self, serial: &str) -> impl IntoElement {
        let pane = self.panes.get(serial);
        let name = pane
            .map(|p| p.device_name.clone())
            .filter(|n| !n.is_empty())
            .unwrap_or_else(|| serial.to_string());
        let platform = pane.map(|p| p.platform).unwrap_or(Platform::Android);
        let is_network = pane.map(|p| p.is_network).unwrap_or(false);
        let recording = pane.map(|p| p.recording).unwrap_or(false);
        let platform_icon = match platform {
            Platform::Android => icons::ANDROID,
            Platform::Ios => icons::IOS,
            Platform::Harmony => icons::HARMONY,
        };

        div()
            .max_w_full()
            .min_w_0()
            .flex()
            .items_center()
            .gap(px(6.))
            .child(
                svg()
                    .data(platform_icon)
                    .size(px(14.))
                    .flex_shrink_0()
                    .text_color(if recording {
                        theme::danger()
                    } else {
                        theme::text_secondary()
                    }),
            )
            .child(
                div()
                    .min_w_0()
                    .truncate()
                    .text_size(px(11.5))
                    .text_color(theme::text_primary())
                    .child(name),
            )
            .when(is_network, |el| {
                el.child(
                    svg()
                        .data(icons::WIFI)
                        .size(px(11.5))
                        .flex_shrink_0()
                        .text_color(theme::accent()),
                )
            })
    }

    fn workspace(&mut self, window: &Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.layout_serials.is_empty() {
            return self.empty_state(cx).into_any_element();
        }

        let serials = self.layout_serials.clone();

        div()
            .flex_1()
            .min_h_0()
            .w_full()
            .overflow_hidden()
            .flex()
            .flex_row()
            .children(serials.into_iter().enumerate().map(|(idx, serial)| {
                self.pane_view(&serial, idx > 0, window, cx)
                    .into_any_element()
            }))
            .into_any_element()
    }

    fn add_picker(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let devices = self.hidden_ready_devices();
        let card = div()
            .w_full()
            .p(px(8.))
            .rounded(px(10.))
            .bg(theme::bg_elevated())
            .border_1()
            .border_color(theme::border_strong())
            .shadow_md()
            .flex()
            .flex_col()
            .gap(px(6.))
            .child(
                div()
                    .px(px(4.))
                    .text_size(px(11.))
                    .text_color(theme::text_muted())
                    .child("选择要展示的设备"),
            )
            .children(devices.into_iter().map(|d| {
                let serial = d.serial.clone();
                let is_network = d.is_network();
                div()
                    .id(SharedString::from(format!("add-{}", serial)))
                    .px(px(8.))
                    .py(px(7.))
                    .rounded(px(7.))
                    .cursor_pointer()
                    .hover(|s| s.bg(theme::bg_hover()))
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(6.))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.start_device(serial.clone(), cx);
                        this.add_picker_bounds.set(Bounds::default());
                        this.sync_hover_if_active(window, cx);
                    }))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_size(px(12.))
                            .text_color(theme::text_primary())
                            .child(format!("{} · {}", d.platform.label(), d.name)),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .px(px(5.))
                            .py(px(1.))
                            .rounded(px(4.))
                            .bg(if is_network {
                                theme::accent_soft()
                            } else {
                                theme::bg_surface()
                            })
                            .text_size(px(10.))
                            .text_color(if is_network {
                                theme::accent()
                            } else {
                                theme::text_muted()
                            })
                            .child(d.transport_badge()),
                    )
            }));

        self.floating_panel(
            "add-picker",
            272.,
            self.add_picker_bounds.clone(),
            card,
            cx,
        )
    }

    fn network_panel(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let is_android = self.network_platform == Platform::Android;
        let is_pair_mode = is_android && self.network_mode == NetworkPanelMode::Pair;
        let usb_switchable: Vec<MirrorDevice> = self
            .devices
            .iter()
            .filter(|d| {
                d.is_usb()
                    && d.can_mirror()
                    && matches!(d.platform, Platform::Android | Platform::Harmony)
            })
            .cloned()
            .collect();

        let platform_tabs = div()
            .p(px(2.))
            .rounded(px(7.))
            .bg(theme::bg_track())
            .border_1()
            .border_color(theme::border_subtle())
            .flex()
            .items_center()
            .gap(px(2.))
            .children([Platform::Android, Platform::Harmony].into_iter().map(|plat| {
                let active = self.network_platform == plat;
                div()
                    .id(SharedString::from(format!("net-plat-{}", plat.label())))
                    .flex_1()
                    .h(px(24.))
                    .rounded(px(5.))
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_size(px(11.5))
                    .border_1()
                    .cursor_pointer()
                    .when(active, |el| {
                        el.bg(theme::bg_elevated())
                            .border_color(theme::border_strong())
                            .text_color(theme::text_primary())
                            .font_weight(FontWeight::MEDIUM)
                    })
                    .when(!active, |el| {
                        el.border_color(rgba(0x00000000))
                            .text_color(theme::text_secondary())
                            .hover(|s| s.text_color(theme::text_primary()))
                    })
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.network_platform = plat;
                        if plat != Platform::Android {
                            this.network_mode = NetworkPanelMode::Connect;
                        }
                        this.network_feedback = None;
                        this.pending_focus_network = true;
                        cx.notify();
                    }))
                    .child(plat.label())
            }));

        let mode_tabs = if is_android {
            Some(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .children(
                        [
                            (NetworkPanelMode::Connect, "IP 直连"),
                            (NetworkPanelMode::Pair, "无线配对 (Android 11+)"),
                        ]
                        .into_iter()
                        .map(|(mode, label)| {
                            let active = self.network_mode == mode;
                            div()
                                .id(SharedString::from(format!("net-mode-{label}")))
                                .px(px(8.))
                                .py(px(3.))
                                .rounded(px(5.))
                                .text_size(px(11.))
                                .cursor_pointer()
                                .when(active, |el| {
                                    el.bg(theme::accent_soft())
                                        .text_color(theme::accent())
                                        .font_weight(FontWeight::MEDIUM)
                                })
                                .when(!active, |el| {
                                    el.bg(theme::bg_surface())
                                        .text_color(theme::text_secondary())
                                        .hover(|s| s.bg(theme::bg_hover()))
                                })
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.network_mode = mode;
                                    this.network_feedback = None;
                                    this.pending_focus_network = true;
                                    cx.notify();
                                }))
                                .child(label)
                        }),
                    ),
            )
        } else {
            None
        };

        let form_body = if is_pair_mode {
            div()
                .flex()
                .flex_col()
                .gap(px(7.))
                .child(self.network_pair_addr_input.clone())
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .child(self.network_pair_code_input.clone())
                        .child(
                            div()
                                .id("net-pair-submit")
                                .h(px(30.))
                                .px(px(12.))
                                .flex_shrink_0()
                                .rounded(px(7.))
                                .bg(theme::accent())
                                .flex()
                                .items_center()
                                .justify_center()
                                .text_size(px(11.5))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(theme::text_primary())
                                .when(self.network_busy, |el| el.opacity(0.5))
                                .when(!self.network_busy, |el| {
                                    el.cursor_pointer()
                                        .hover(|s| s.bg(theme::accent_hover()))
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.submit_android_pair(cx);
                                        }))
                                })
                                .child(if self.network_busy { "配对中…" } else { "配对" }),
                        ),
                )
                .child(
                    div()
                        .text_size(px(10.5))
                        .text_color(theme::text_muted())
                        .child("在手机「开发者选项 → 无线调试 → 使用配对码配对设备」查看地址与配对码"),
                )
                .into_any_element()
        } else {
            let hint = if is_android {
                "输入手机局域网 IP:端口（如 192.168.1.10:5555，省略端口默认 5555）"
            } else {
                "在手机「开发者选项 → 无线调试」查看 IP:端口，省略端口默认 5555"
            };
            div()
                .flex()
                .flex_col()
                .gap(px(7.))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .child(self.network_addr_input.clone())
                        .child(
                            div()
                                .id("net-connect-submit")
                                .h(px(30.))
                                .px(px(12.))
                                .flex_shrink_0()
                                .rounded(px(7.))
                                .bg(theme::accent())
                                .flex()
                                .items_center()
                                .justify_center()
                                .text_size(px(11.5))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(theme::text_primary())
                                .when(self.network_busy, |el| el.opacity(0.5))
                                .when(!self.network_busy, |el| {
                                    el.cursor_pointer()
                                        .hover(|s| s.bg(theme::accent_hover()))
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.submit_network_connect(cx);
                                        }))
                                })
                                .child(if self.network_busy { "连接中…" } else { "连接" }),
                        ),
                )
                .child(
                    div()
                        .text_size(px(10.5))
                        .text_color(theme::text_muted())
                        .child(hint),
                )
                .into_any_element()
        };

        let feedback_el = if let Some((ok, ref msg)) = self.network_feedback {
            Some(
                div()
                    .px(px(8.))
                    .py(px(6.))
                    .rounded(px(6.))
                    .bg(if ok {
                        theme::success_soft()
                    } else {
                        theme::danger_soft()
                    })
                    .text_size(px(11.))
                    .text_color(if ok { theme::success() } else { theme::danger() })
                    .child(msg.clone()),
            )
        } else if let Some(ref busy) = self.network_busy_label {
            Some(
                div()
                    .px(px(8.))
                    .py(px(6.))
                    .rounded(px(6.))
                    .bg(theme::accent_soft())
                    .text_size(px(11.))
                    .text_color(theme::accent())
                    .child(busy.clone()),
            )
        } else {
            None
        };

        let usb_section = if !usb_switchable.is_empty() {
            Some(
                div()
                    .pt(px(8.))
                    .border_t_1()
                    .border_color(theme::border_subtle())
                    .flex()
                    .flex_col()
                    .gap(px(5.))
                    .child(
                        div()
                            .text_size(px(10.5))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme::text_muted())
                            .child("USB 一键切无线"),
                    )
                    .children(usb_switchable.into_iter().map(|d| {
                        let serial = d.serial.clone();
                        let platform = d.platform;
                        let switching = self.switching_wireless.contains(&d.serial);
                        let already_paired = d.paired_network_serial.is_some();
                        div()
                            .px(px(8.))
                            .py(px(5.))
                            .rounded(px(7.))
                            .bg(theme::bg_surface())
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap(px(8.))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .text_size(px(11.5))
                                    .text_color(theme::text_primary())
                                    .child(format!("{} · {}", d.platform.label(), d.name)),
                            )
                            .child(if already_paired {
                                div()
                                    .flex_shrink_0()
                                    .px(px(6.))
                                    .py(px(2.))
                                    .rounded(px(5.))
                                    .bg(theme::success_soft())
                                    .text_size(px(10.))
                                    .text_color(theme::success())
                                    .child("无线已就绪")
                                    .into_any_element()
                            } else {
                                div()
                                    .id(SharedString::from(format!("net-usb-sw-{serial}")))
                                    .flex_shrink_0()
                                    .px(px(8.))
                                    .py(px(3.))
                                    .rounded(px(5.))
                                    .bg(theme::bg_elevated())
                                    .border_1()
                                    .border_color(theme::border_strong())
                                    .text_size(px(10.5))
                                    .text_color(theme::text_primary())
                                    .when(self.network_busy || switching, |el| el.opacity(0.5))
                                    .when(!self.network_busy && !switching, |el| {
                                        el.cursor_pointer()
                                            .hover(|s| s.bg(theme::bg_hover()))
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.switch_usb_to_wireless(
                                                    platform,
                                                    serial.clone(),
                                                    cx,
                                                );
                                            }))
                                    })
                                    .child(if switching { "开启中…" } else { "开启无线" })
                                    .into_any_element()
                            })
                    })),
            )
        } else {
            None
        };

        let history_section = if !self.network_history.is_empty() {
            Some(
                div()
                    .pt(px(8.))
                    .border_t_1()
                    .border_color(theme::border_subtle())
                    .flex()
                    .flex_col()
                    .gap(px(5.))
                    .child(
                        div()
                            .text_size(px(10.5))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme::text_muted())
                            .child("最近连接"),
                    )
                    .children(self.network_history.iter().take(6).cloned().map(|item| {
                        let matched_device = self.devices.iter().find(|d| {
                            d.platform == item.platform
                                && (d.serial == item.address
                                    || d.paired_network_serial.as_deref()
                                        == Some(item.address.as_str()))
                        });
                        let is_paired_usb = matched_device
                            .map(|d| d.serial != item.address)
                            .unwrap_or(false);
                        let is_ready_direct = matched_device
                            .map(|d| d.serial == item.address && d.can_mirror())
                            .unwrap_or(false);
                        let is_attached = matched_device.is_some();
                        let is_healthy = is_ready_direct || is_paired_usb;
                        let is_unauthorized = matched_device
                            .map(|d| {
                                d.serial == item.address
                                    && matches!(d.state, DeviceState::Unauthorized)
                            })
                            .unwrap_or(false);
                        let is_stale_offline = is_attached && !is_healthy;
                        let is_active = self.panes.contains_key(&item.address)
                            || self.connecting.contains_key(&item.address);
                        let dot_color = if is_healthy {
                            theme::success()
                        } else if is_unauthorized {
                            theme::warning()
                        } else {
                            theme::text_muted()
                        };
                        let subtitle = if is_paired_usb {
                            format!("{} · USB 优先", item.address)
                        } else if let Some(dev) = matched_device.filter(|d| !d.can_mirror()) {
                            format!("{} · {}", item.address, dev.badge())
                        } else {
                            item.address.clone()
                        };
                        let title = item
                            .label
                            .as_deref()
                            .filter(|s| !s.is_empty())
                            .map(|label| format!("{} · {}", item.platform.label(), label))
                            .unwrap_or_else(|| {
                                format!("{} · {}", item.platform.label(), item.address)
                            });
                        let addr_mirror = item.address.clone();
                        let addr_reconn = item.address.clone();
                        let addr_disc = item.address.clone();
                        let addr_del = item.address.clone();
                        let plat = item.platform;
                        div()
                            .px(px(8.))
                            .py(px(6.))
                            .rounded(px(7.))
                            .bg(theme::bg_surface())
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap(px(6.))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .flex()
                                    .flex_col()
                                    .gap(px(1.))
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap(px(5.))
                                            .child(
                                                div()
                                                    .w(px(6.))
                                                    .h(px(6.))
                                                    .flex_shrink_0()
                                                    .rounded_full()
                                                    .bg(dot_color),
                                            )
                                            .child(
                                                div()
                                                    .truncate()
                                                    .text_size(px(11.5))
                                                    .text_color(theme::text_primary())
                                                    .child(title),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .truncate()
                                            .text_size(px(10.))
                                            .text_color(if is_unauthorized {
                                                theme::warning()
                                            } else {
                                                theme::text_muted()
                                            })
                                            .child(subtitle),
                                    ),
                            )
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .flex()
                                    .items_center()
                                    .gap(px(4.))
                                    .when(is_ready_direct && !is_active, |el| {
                                        el.child(
                                            div()
                                                .id(SharedString::from(format!(
                                                    "net-hist-start-{}",
                                                    addr_mirror
                                                )))
                                                .px(px(7.))
                                                .py(px(3.))
                                                .rounded(px(5.))
                                                .bg(theme::accent_soft())
                                                .text_size(px(10.5))
                                                .text_color(theme::accent())
                                                .cursor_pointer()
                                                .hover(|s| s.bg(rgba(0x3b82f638)))
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.start_device(addr_mirror.clone(), cx);
                                                }))
                                                .child("投屏"),
                                        )
                                    })
                                    .when(!is_healthy, |el| {
                                        el.child(
                                            div()
                                                .id(SharedString::from(format!(
                                                    "net-hist-reconn-{}",
                                                    addr_reconn
                                                )))
                                                .px(px(7.))
                                                .py(px(3.))
                                                .rounded(px(5.))
                                                .bg(theme::bg_elevated())
                                                .border_1()
                                                .border_color(theme::border_strong())
                                                .text_size(px(10.5))
                                                .text_color(theme::text_primary())
                                                .when(self.network_busy, |el| el.opacity(0.5))
                                                .when(!self.network_busy, |el| {
                                                    el.cursor_pointer()
                                                        .hover(|s| s.bg(theme::bg_hover()))
                                                        .on_click(cx.listener(
                                                            move |this, _, _, cx| {
                                                                this.reconnect_network_endpoint(
                                                                    plat,
                                                                    addr_reconn.clone(),
                                                                    cx,
                                                                );
                                                            },
                                                        ))
                                                })
                                                .child("重连"),
                                        )
                                    })
                                    .when(is_attached || is_stale_offline, |el| {
                                        el.child(
                                            div()
                                                .id(SharedString::from(format!(
                                                    "net-hist-disc-{}",
                                                    addr_disc
                                                )))
                                                .px(px(6.))
                                                .py(px(3.))
                                                .rounded(px(5.))
                                                .bg(theme::bg_elevated())
                                                .text_size(px(10.5))
                                                .text_color(theme::text_secondary())
                                                .cursor_pointer()
                                                .hover(|s| {
                                                    s.bg(theme::danger_soft())
                                                        .text_color(theme::danger())
                                                })
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.disconnect_network_endpoint(
                                                        plat,
                                                        addr_disc.clone(),
                                                        cx,
                                                    );
                                                }))
                                                .child("断开"),
                                        )
                                    })
                                    .when(!is_attached, |el| {
                                        el.child(
                                            div()
                                                .id(SharedString::from(format!(
                                                    "net-hist-del-{}",
                                                    addr_del
                                                )))
                                                .w(px(20.))
                                                .h(px(20.))
                                                .rounded(px(5.))
                                                .flex()
                                                .items_center()
                                                .justify_center()
                                                .cursor_pointer()
                                                .hover(|s| s.bg(theme::bg_hover()))
                                                .tooltip(Tooltip::build("移除历史记录", None))
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.send(CommandMsg::RemoveNetworkHistory {
                                                        platform: plat,
                                                        address: addr_del.clone(),
                                                    });
                                                    cx.notify();
                                                }))
                                                .child(
                                                    svg()
                                                        .data(icons::CLOSE)
                                                        .size(px(10.))
                                                        .text_color(theme::text_muted()),
                                                ),
                                        )
                                    }),
                            )
                    })),
            )
        } else {
            None
        };

        let card = div()
            .w_full()
            .p(px(12.))
            .rounded(px(10.))
            .bg(theme::bg_elevated())
            .border_1()
            .border_color(theme::border_strong())
            .shadow_md()
            .flex()
            .flex_col()
            .gap(px(9.))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(6.))
                            .child(
                                svg()
                                    .data(icons::WIFI)
                                    .size(px(13.))
                                    .text_color(theme::accent()),
                            )
                            .child(
                                div()
                                    .text_size(px(12.5))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(theme::text_primary())
                                    .child("连接网络设备"),
                            ),
                    )
                    .child(
                        div()
                            .id("network-panel-close")
                            .w(px(20.))
                            .h(px(20.))
                            .rounded(px(5.))
                            .flex()
                            .items_center()
                            .justify_center()
                            .cursor_pointer()
                            .hover(|s| s.bg(theme::bg_hover()))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.network_panel_open = false;
                                this.network_panel_bounds.set(Bounds::default());
                                this.sync_hover_if_active(window, cx);
                                cx.notify();
                            }))
                            .child(
                                svg()
                                    .data(icons::CLOSE)
                                    .size(px(11.))
                                    .text_color(theme::text_muted()),
                            ),
                    ),
            )
            .child(platform_tabs)
            .when_some(mode_tabs, |el, tabs| el.child(tabs))
            .child(form_body)
            .when_some(feedback_el, |el, fb| el.child(fb))
            .when_some(usb_section, |el, sec| el.child(sec))
            .when_some(history_section, |el, sec| el.child(sec))
            .child(
                div()
                    .pt(px(4.))
                    .text_size(px(10.))
                    .text_color(theme::text_muted())
                    .child("iOS 无线投屏将在下期支持（当前仅支持 USB）"),
            );

        self.floating_panel(
            "network-panel",
            316.,
            self.network_panel_bounds.clone(),
            card,
            cx,
        )
    }

    fn pane_view(
        &mut self,
        serial: &str,
        split: bool,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let serial_owned = serial.to_string();
        let ime_open = self.panes.get(serial).map(|p| p.ime_open).unwrap_or(false);
        let focused = self.focused_serial.as_deref() == Some(serial);
        let locked_width = self.locked_pane_widths.get(serial).copied();
        let aspect = self
            .panes
            .get(serial)
            .map(|p| pane_aspect(p.frame_w, p.frame_h))
            .unwrap_or(DEFAULT_PANE_ASPECT);
        let fixed_chrome = RAIL_WIDTH + if split { 1.0 } else { 0.0 };

        div()
            .id(SharedString::from(format!("pane-{serial}")))
            .when(locked_width.is_some(), |el| {
                let width = locked_width.unwrap_or(0.0);
                el.w(px(width))
                    .min_w(px(width))
                    .max_w(px(width))
                    .flex_none()
                    .flex_shrink_0()
            })
            .when(locked_width.is_none(), |el| {
                el.flex_basis(px(fixed_chrome))
                    .flex_grow(pane_flex_grow(aspect))
                    .flex_shrink(1.0)
                    .min_w_0()
            })
            .h_full()
            .flex()
            .flex_col()
            .relative()
            .when(split, |el| {
                el.border_l_1().border_color(theme::border_subtle())
            })
            .when(focused && self.layout_serials.len() > 1, |el| {
                el.bg(theme::bg_canvas())
            })
            .child(self.device_chrome_bar(&serial_owned, cx))
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .min_w_0()
                    .w_full()
                    .flex()
                    .flex_row()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .h_full()
                            .flex()
                            .flex_col()
                            .child(self.video_stage(&serial_owned, window, cx))
                            .when(ime_open, |el| {
                                el.child(self.ime_drawer(&serial_owned, cx))
                            }),
                    )
                    .child(self.side_rail(&serial_owned, cx)),
            )
            .child(self.pane_footer(&serial_owned, cx))
    }

    fn device_chrome_bar(&self, serial: &str, cx: &mut Context<Self>) -> impl IntoElement {
        let serial_focus = serial.to_string();
        let serial_hide = serial.to_string();
        let show_quality = self
            .panes
            .get(serial)
            .map(|p| matches!(p.platform, Platform::Android | Platform::Harmony))
            .unwrap_or(false);

        div()
            .id(SharedString::from(format!("tab-{serial}")))
            .h(px(QUALITY_BAR_HEIGHT))
            .w_full()
            .flex_shrink_0()
            .pl(px(8.))
            .flex()
            .items_center()
            .cursor_pointer()
            .bg(theme::bg_chrome())
            .border_b_1()
            .border_color(theme::border_subtle())
            .on_click(cx.listener(move |this, _, window, cx| {
                this.focused_serial = Some(serial_focus.clone());
                if let Some(pane) = this.panes.get(&serial_focus) {
                    window.focus(&pane.video_focus, cx);
                }
                cx.notify();
            }))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .flex()
                            .items_center()
                            .child(self.device_identity(serial)),
                    )
                    .when(show_quality, |el| {
                        el.child(self.quality_dropdown_trigger(serial, cx))
                    }),
            )
            .child(
                div()
                    .w(px(RAIL_WIDTH))
                    .h_full()
                    .flex_shrink_0()
                    .pl(px(1.))
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(
                        div()
                            .id(SharedString::from(format!("tab-close-{serial}")))
                            .w(px(22.))
                            .h(px(22.))
                            .rounded(px(6.))
                            .flex()
                            .items_center()
                            .justify_center()
                            .cursor_pointer()
                            .bg(theme::bg_surface())
                            .hover(|s| s.bg(theme::bg_hover()))
                            .active(|s| s.bg(theme::bg_active()))
                            .tooltip(Tooltip::build("关闭设备", None))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                cx.stop_propagation();
                                this.hide_pane(&serial_hide, window, cx);
                            }))
                            .child(
                                svg()
                                    .data(icons::CLOSE)
                                    .size(px(11.))
                                    .text_color(theme::text_muted()),
                            ),
                    ),
            )
    }

    fn quality_dropdown_trigger(&self, serial: &str, cx: &mut Context<Self>) -> impl IntoElement {
        let pane = self.panes.get(serial);
        let locked = pane.map(|p| p.recording).unwrap_or(false);
        let selected_preset = pane
            .map(|p| p.quality_selected)
            .unwrap_or(QualityPreset::Balanced);
        let open = !locked && self.quality_menu_serial.as_deref() == Some(serial);
        let trigger_bounds = pane
            .map(|p| p.quality_trigger_bounds.clone())
            .unwrap_or_else(|| Rc::new(Cell::new(Bounds::default())));
        let serial_click = serial.to_string();

        div()
            .id(SharedString::from(format!("quality-{serial}")))
            .relative()
            .flex_shrink_0()
            .h(px(22.))
            .pl(px(8.))
            .pr(px(6.))
            .rounded(px(6.))
            .border_1()
            .flex()
            .items_center()
            .gap(px(4.))
            .text_size(px(11.))
            .font_weight(FontWeight::MEDIUM)
            .when(locked, |el| {
                el.bg(theme::bg_surface())
                    .border_color(theme::border_subtle())
                    .text_color(theme::text_secondary())
                    .opacity(0.48)
                    .tooltip(Tooltip::build("录屏中不可切换清晰度", None))
            })
            .when(!locked && open, |el| {
                el.cursor_pointer()
                    .bg(theme::accent_soft())
                    .border_color(theme::accent_border())
                    .text_color(theme::accent())
                    .hover(|s| s.bg(rgba(0x3b82f636)))
            })
            .when(!locked && !open, |el| {
                el.cursor_pointer()
                    .bg(theme::bg_surface())
                    .border_color(theme::border_default())
                    .text_color(theme::text_secondary())
                    .hover(|s| {
                        s.bg(theme::bg_hover())
                            .border_color(theme::border_strong())
                            .text_color(theme::text_primary())
                    })
                    .active(|s| s.bg(theme::bg_active()))
                    .tooltip(Tooltip::build("切换画质", None))
            })
            .when(!locked, |el| {
                el.on_click(cx.listener(move |this, _, window, cx| {
                    cx.stop_propagation();
                    this.focused_serial = Some(serial_click.clone());
                    if this.quality_menu_serial.as_deref() == Some(serial_click.as_str()) {
                        this.close_quality_menu(window, cx);
                    } else {
                        this.add_picker_open = false;
                        this.update_panel_open = false;
                        this.network_panel_open = false;
                        this.quality_menu_serial = Some(serial_click.clone());
                        if this.any_crosshair() {
                            this.clear_pointer_hover(cx);
                        }
                    }
                    cx.notify();
                }))
            })
            .child(
                gpui::canvas(|_, _, _| (), move |bounds, _, _, _| {
                    if trigger_bounds.get() != bounds {
                        trigger_bounds.set(bounds);
                    }
                })
                .absolute()
                .inset_0(),
            )
            .child(selected_preset.label())
            .child(
                svg()
                    .data(icons::CHEVRON_DOWN)
                    .size(px(11.))
                    .flex_shrink_0()
                    .text_color(if open {
                        theme::accent()
                    } else {
                        theme::text_muted()
                    })
                    .when(open, |el| {
                        el.with_transformation(Transformation::rotate(radians(
                            std::f32::consts::PI,
                        )))
                    }),
            )
    }

    fn quality_dropdown_overlay(
        &self,
        serial: &str,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let pane = self.panes.get(serial);
        let selected_preset = pane
            .map(|p| p.quality_selected)
            .unwrap_or(QualityPreset::Balanced);
        let trigger_bounds = pane
            .map(|p| p.quality_trigger_bounds.get())
            .unwrap_or_default();
        let (menu_left, menu_top) =
            quality_menu_position(trigger_bounds, window.viewport_size(), QUALITY_MENU_WIDTH);
        let serial_owned = serial.to_string();
        let presets = [
            QualityPreset::Smooth,
            QualityPreset::Balanced,
            QualityPreset::Native,
        ];

        div()
            .id("quality-menu-layer")
            .absolute()
            .inset_0()
            .child(
                div()
                    .id("quality-menu-backdrop")
                    .absolute()
                    .inset_0()
                    .occlude()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _, window, cx| {
                            cx.stop_propagation();
                            this.close_quality_menu(window, cx);
                            cx.notify();
                        }),
                    )
                    .on_mouse_down(
                        MouseButton::Right,
                        cx.listener(|this, _, window, cx| {
                            cx.stop_propagation();
                            this.close_quality_menu(window, cx);
                            cx.notify();
                        }),
                    )
                    .on_mouse_down(
                        MouseButton::Middle,
                        cx.listener(|this, _, window, cx| {
                            cx.stop_propagation();
                            this.close_quality_menu(window, cx);
                            cx.notify();
                        }),
                    )
                    .on_mouse_move(cx.listener(|this, _, _, cx| {
                        if this.any_crosshair() {
                            this.clear_pointer_hover(cx);
                        }
                    })),
            )
            .child(
                div()
                    .id(SharedString::from(format!("quality-menu-{serial}")))
                    .absolute()
                    .left(px(menu_left))
                    .top(px(menu_top))
                    .w(px(QUALITY_MENU_WIDTH))
                    .p(px(4.))
                    .rounded(px(8.))
                    .bg(theme::bg_elevated())
                    .border_1()
                    .border_color(theme::border_strong())
                    .shadow_md()
                    .occlude()
                    .flex()
                    .flex_col()
                    .gap(px(2.))
                    .children(presets.into_iter().map(|preset| {
                        let selected = selected_preset == preset;
                        let serial_click = serial_owned.clone();
                        div()
                            .id(SharedString::from(format!(
                                "q-{}-{}",
                                serial_owned,
                                preset.label()
                            )))
                            .h(px(26.))
                            .px(px(8.))
                            .rounded(px(5.))
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap(px(8.))
                            .text_size(px(11.5))
                            .cursor_pointer()
                            .when(selected, |el| {
                                el.bg(theme::accent_soft())
                                    .text_color(theme::text_primary())
                                    .font_weight(FontWeight::MEDIUM)
                            })
                            .when(!selected, |el| {
                                el.text_color(theme::text_secondary())
                                    .hover(|s| {
                                        s.bg(theme::bg_hover()).text_color(theme::text_primary())
                                    })
                                    .active(|s| s.bg(theme::bg_active()))
                            })
                            .on_click(cx.listener(move |this, _, window, cx| {
                                if this
                                    .panes
                                    .get(&serial_click)
                                    .map(|p| !p.recording && p.quality_selected != preset)
                                    .unwrap_or(false)
                                {
                                    this.send(CommandMsg::SetQuality {
                                        serial: serial_click.clone(),
                                        preset,
                                    });
                                }
                                this.close_quality_menu(window, cx);
                                cx.notify();
                            }))
                            .child(preset.label())
                            .when(selected, |el| {
                                el.child(
                                    svg()
                                        .data(icons::CHECK)
                                        .size(px(12.))
                                        .flex_shrink_0()
                                        .text_color(theme::accent()),
                                )
                            })
                    })),
            )
    }

    fn video_stage(
        &mut self,
        serial: &str,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let serial_owned = serial.to_string();
        let pane = self.panes.get(serial);
        let surface_view = pane.map(|p| p.surface_view.clone());
        let video_focus = pane
            .map(|p| p.video_focus.clone())
            .unwrap_or_else(|| self.focus_handle.clone());
        let input_focused = pane
            .map(|p| p.input.read(cx).focus_handle.is_focused(window))
            .unwrap_or(false);
        let serial_keys = serial_owned.clone();
        let serial_down = serial_owned.clone();
        let serial_exit = serial_owned.clone();
        let serial_right = serial_owned.clone();
        let serial_mid = serial_owned.clone();
        let serial_scroll = serial_owned.clone();

        div()
            .id(SharedString::from(format!("video-{serial}")))
            .flex_1()
            .min_h_0()
            .w_full()
            .relative()
            .bg(theme::bg_canvas())
            .track_focus(&video_focus)
            .when(!input_focused, |el| {
                el.on_key_down(cx.listener(move |this, ev: &KeyDownEvent, window, cx| {
                    this.focused_serial = Some(serial_keys.clone());
                    this.on_video_key(&serial_keys, ev, window, cx);
                }))
            })
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, ev: &MouseDownEvent, window, cx| {
                    this.focused_serial = Some(serial_down.clone());
                    if let Some(pane) = this.panes.get(&serial_down) {
                        window.focus(&pane.video_focus, cx);
                    }
                    this.sync_pointer_hover(ev.position, cx);
                    if this.send_touch(&serial_down, ACTION_DOWN, ev.position, 1.0, false) {
                        if let Some(pane) = this.panes.get_mut(&serial_down) {
                            pane.dragging = true;
                            if pane.crosshair_enabled {
                                pane.pointer.press();
                                pane.surface_view.update(cx, |_, cx| cx.notify());
                                this.fast_tick.store(true, Ordering::Relaxed);
                            }
                        }
                        this.dragging_serial = Some(serial_down.clone());
                    }
                }),
            )
            .on_mouse_exit(cx.listener(move |this, _, _, cx| {
                if let Some(pane) = this.panes.get_mut(&serial_exit) {
                    if pane.crosshair_enabled && !pane.dragging {
                        pane.pointer.set_hover(None);
                        pane.surface_view.update(cx, |_, cx| cx.notify());
                        this.sync_system_cursor();
                    }
                }
            }))
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |this, ev: &MouseDownEvent, window, cx| {
                    this.focused_serial = Some(serial_right.clone());
                    if let Some(pane) = this.panes.get(&serial_right) {
                        window.focus(&pane.video_focus, cx);
                    }
                    this.sync_pointer_hover(ev.position, cx);
                    let in_video = this
                        .panes
                        .get(&serial_right)
                        .is_some_and(|pane| pane.map_point(ev.position, false).is_some());
                    if in_video {
                        this.send_to(&serial_right, InputEvent::Back);
                        if let Some(pane) = this.panes.get(&serial_right) {
                            if pane.crosshair_enabled {
                                pane.pointer.trigger_back();
                                pane.surface_view.update(cx, |_, cx| cx.notify());
                                this.fast_tick.store(true, Ordering::Relaxed);
                            }
                        }
                    }
                }),
            )
            .on_mouse_down(
                MouseButton::Middle,
                cx.listener(move |this, ev: &MouseDownEvent, window, cx| {
                    this.focused_serial = Some(serial_mid.clone());
                    if let Some(pane) = this.panes.get(&serial_mid) {
                        window.focus(&pane.video_focus, cx);
                        if pane.map_point(ev.position, false).is_some() {
                            this.send_to(&serial_mid, InputEvent::KeyClick(KEYCODE_HOME));
                        }
                    }
                }),
            )
            .on_scroll(cx.listener(move |this, ev: &ScrollEvent, _, _| {
                this.focused_serial = Some(serial_scroll.clone());
                if let Some(pane) = this.panes.get(&serial_scroll) {
                    if let Some((x, y)) = pane.map_point(ev.position, false) {
                        let delta = ev.delta.pixel_delta(px(16.));
                        this.send_to(
                            &serial_scroll,
                            InputEvent::Scroll {
                                x,
                                y,
                                width: pane.frame_w as u16,
                                height: pane.frame_h as u16,
                                h: f32::from(delta.x) / 16.0,
                                v: f32::from(delta.y) / 16.0,
                            },
                        );
                    }
                }
            }))
            .when_some(surface_view, |el, view| el.child(view))
    }

    fn ime_drawer(&self, serial: &str, cx: &mut Context<Self>) -> impl IntoElement {
        let serial_send = serial.to_string();
        let serial_close = serial.to_string();
        let input = self.panes.get(serial).map(|p| p.input.clone());
        div()
            .h(px(IME_DRAWER_HEIGHT))
            .w_full()
            .flex_shrink_0()
            .px(px(8.))
            .bg(theme::bg_surface())
            .border_t_1()
            .border_color(theme::border_subtle())
            .flex()
            .items_center()
            .gap(px(6.))
            .when_some(input, |el, input| el.child(input))
            .child(
                div()
                    .id(SharedString::from(format!("ime-send-{serial}")))
                    .h(px(30.))
                    .px(px(10.))
                    .flex_shrink_0()
                    .rounded(px(7.))
                    .bg(theme::accent())
                    .hover(|s| s.bg(theme::accent_hover()))
                    .text_color(theme::text_primary())
                    .text_size(px(12.))
                    .font_weight(FontWeight::MEDIUM)
                    .flex()
                    .items_center()
                    .gap(px(4.))
                    .cursor_pointer()
                    .tooltip(Tooltip::build("发送到手机", Some("↵")))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.send_input_text(&serial_send, cx);
                    }))
                    .child(
                        svg()
                            .data(icons::SEND)
                            .size(px(13.))
                            .text_color(theme::text_primary()),
                    )
                    .child("发送"),
            )
            .child(
                div()
                    .id(SharedString::from(format!("ime-close-{serial}")))
                    .w(px(26.))
                    .h(px(26.))
                    .flex_shrink_0()
                    .rounded(px(6.))
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_color(theme::text_muted())
                    .hover(|s| s.bg(theme::bg_hover()).text_color(theme::text_primary()))
                    .cursor_pointer()
                    .tooltip(Tooltip::build("收起输入栏", Some("Esc")))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if let Some(pane) = this.panes.get_mut(&serial_close) {
                            pane.ime_open = false;
                        }
                        this.pending_focus_video = Some(serial_close.clone());
                        cx.notify();
                    }))
                    .child(
                        svg()
                            .data(icons::CLOSE)
                            .size(px(14.))
                            .text_color(theme::text_muted()),
                    ),
            )
    }

    fn side_rail(&self, serial: &str, cx: &mut Context<Self>) -> impl IntoElement {
        let rail_divider = || {
            div()
                .w(px(22.))
                .h(px(1.))
                .my(px(3.))
                .bg(theme::border_subtle())
        };
        let serial_power = serial.to_string();
        let serial_back = serial.to_string();
        let serial_home = serial.to_string();
        let serial_recents = serial.to_string();
        let android = self
            .panes
            .get(serial)
            .map(|p| matches!(p.platform, Platform::Android))
            .unwrap_or(false);
        let harmony = self
            .panes
            .get(serial)
            .map(|p| matches!(p.platform, Platform::Harmony))
            .unwrap_or(false);

        div()
            .w(px(RAIL_WIDTH))
            .h_full()
            .flex_shrink_0()
            .py(px(8.))
            .bg(theme::bg_rail())
            .border_l_1()
            .border_color(theme::border_subtle())
            .flex()
            .flex_col()
            .items_center()
            .gap(px(4.))
            .child(self.rail_record_btn(serial, cx))
            .child(self.rail_screenshot_btn(serial, cx))
            .child(self.rail_crosshair_btn(serial, cx))
            .child(self.rail_ime_btn(serial, cx))
            .child(rail_divider())
            .when(android || harmony, |el| {
                el.child(self.rail_stay_awake_btn(serial, cx))
            })
            .when(android, |el| {
                el.child(self.rail_display_power_btn(serial, cx))
            })
            .child(self.rail_icon_btn(
                SharedString::from(format!("rail-power-{serial}")),
                icons::POWER,
                "电源键",
                Some("⌘⇧P"),
                cx,
                move |this, _, _, _| {
                    this.focused_serial = Some(serial_power.clone());
                    this.send_to(&serial_power, InputEvent::KeyClick(control::KEYCODE_POWER));
                },
            ))
            .child(self.rail_vol_btn(
                serial,
                SharedString::from(format!("rail-vol-up-{serial}")),
                icons::VOLUME_UP,
                "音量+",
                Some("⌘⇧↑"),
                control::KEYCODE_VOLUME_UP,
                cx,
            ))
            .child(self.rail_vol_btn(
                serial,
                SharedString::from(format!("rail-vol-down-{serial}")),
                icons::VOLUME_DOWN,
                "音量-",
                Some("⌘⇧↓"),
                control::KEYCODE_VOLUME_DOWN,
                cx,
            ))
            .child(rail_divider())
            .child(self.rail_icon_btn(
                SharedString::from(format!("rail-back-{serial}")),
                icons::BACK,
                "返回（右键）",
                Some("⌘⇧B"),
                cx,
                move |this, _, _, _| {
                    this.focused_serial = Some(serial_back.clone());
                    this.send_to(&serial_back, InputEvent::Back);
                },
            ))
            .child(self.rail_icon_btn(
                SharedString::from(format!("rail-home-{serial}")),
                icons::HOME,
                "主屏幕（中键）",
                Some("⌘⇧H"),
                cx,
                move |this, _, _, _| {
                    this.focused_serial = Some(serial_home.clone());
                    this.send_to(&serial_home, InputEvent::KeyClick(KEYCODE_HOME));
                },
            ))
            .child(self.rail_icon_btn(
                SharedString::from(format!("rail-recents-{serial}")),
                icons::RECENTS,
                "多任务",
                Some("⌘⇧S"),
                cx,
                move |this, _, _, _| {
                    this.focused_serial = Some(serial_recents.clone());
                    this.send_to(&serial_recents, InputEvent::Recents);
                },
            ))
            .child(div().flex_1())
            .child(rail_divider())
            .child(self.rail_icon_btn(
                SharedString::from(format!("rail-fit-{serial}")),
                icons::FIT_SCREEN,
                "贴合画面比例",
                Some("⌘0"),
                cx,
                |this, _, window, cx| {
                    this.fit_window_to_video(window, cx);
                },
            ))
    }

    fn rail_record_btn(&self, serial: &str, cx: &mut Context<Self>) -> impl IntoElement {
        let recording = self
            .panes
            .get(serial)
            .map(|p| p.recording)
            .unwrap_or(false);
        let label = if recording {
            "停止录屏"
        } else {
            "开始录屏"
        };
        let icon = if recording {
            icons::STOP
        } else {
            icons::RECORD
        };
        let serial_owned = serial.to_string();

        div()
            .id(SharedString::from(format!("record-{serial}")))
            .w(px(34.))
            .h(px(34.))
            .rounded(px(8.))
            .border_1()
            .flex()
            .items_center()
            .justify_center()
            .cursor_pointer()
            .when(recording, |el| {
                el.bg(theme::danger_soft())
                    .border_color(theme::danger_border())
                    .text_color(theme::danger())
                    .hover(|s| s.bg(rgba(0xef444438)))
            })
            .when(!recording, |el| {
                el.border_color(rgba(0x00000000))
                    .text_color(theme::text_secondary())
                    .hover(|s| s.bg(theme::bg_hover()).text_color(theme::text_primary()))
                    .active(|s| s.bg(theme::bg_active()))
            })
            .tooltip(Tooltip::build(label, Some("⌘⇧R")))
            .on_click(cx.listener(move |this, _, _, _| {
                this.focused_serial = Some(serial_owned.clone());
                this.start_or_stop_record(&serial_owned);
            }))
            .child(svg().data(icon).size(px(17.)).text_color(if recording {
                theme::danger()
            } else {
                theme::text_secondary()
            }))
    }

    fn rail_screenshot_btn(&self, serial: &str, cx: &mut Context<Self>) -> impl IntoElement {
        let serial_owned = serial.to_string();
        self.rail_icon_btn(
            SharedString::from(format!("rail-screenshot-{serial}")),
            icons::CAMERA,
            "一键截图（保存并复制）",
            None,
            cx,
            move |this, _, _, cx| {
                this.focused_serial = Some(serial_owned.clone());
                this.take_screenshot(&serial_owned, cx);
            },
        )
    }

    fn rail_crosshair_btn(&self, serial: &str, cx: &mut Context<Self>) -> impl IntoElement {
        let enabled = self
            .panes
            .get(serial)
            .map(|p| p.crosshair_enabled)
            .unwrap_or(false);
        let label = if enabled {
            "隐藏点击标识"
        } else {
            "显示点击标识"
        };
        let serial_owned = serial.to_string();

        div()
            .id(SharedString::from(format!("rail-crosshair-{serial}")))
            .w(px(34.))
            .h(px(34.))
            .rounded(px(8.))
            .border_1()
            .flex()
            .items_center()
            .justify_center()
            .cursor_pointer()
            .when(enabled, |el| {
                el.bg(theme::accent_soft())
                    .border_color(theme::accent_border())
                    .text_color(theme::accent())
                    .hover(|s| s.bg(rgba(0x3b82f636)))
            })
            .when(!enabled, |el| {
                el.border_color(rgba(0x00000000))
                    .text_color(theme::text_secondary())
                    .hover(|s| s.bg(theme::bg_hover()).text_color(theme::text_primary()))
                    .active(|s| s.bg(theme::bg_active()))
            })
            .tooltip(Tooltip::build(label, Some("⌘⇧X")))
            .on_click(cx.listener(move |this, _, window, cx| {
                this.focused_serial = Some(serial_owned.clone());
                this.toggle_crosshair(&serial_owned, window, cx);
                cx.notify();
            }))
            .child(
                svg()
                    .data(icons::CROSSHAIR)
                    .size(px(17.))
                    .text_color(if enabled {
                        theme::accent()
                    } else {
                        theme::text_secondary()
                    }),
            )
    }

    fn rail_stay_awake_btn(&self, serial: &str, cx: &mut Context<Self>) -> impl IntoElement {
        let enabled = self
            .panes
            .get(serial)
            .map(|p| p.stay_awake)
            .unwrap_or_else(|| self.prefs.stay_awake_for(serial));
        let label = if enabled {
            "关闭永不熄屏"
        } else {
            "开启永不熄屏"
        };

        div()
            .id(SharedString::from(format!("rail-stay-awake-{serial}")))
            .w(px(34.))
            .h(px(34.))
            .rounded(px(8.))
            .border_1()
            .flex()
            .items_center()
            .justify_center()
            .cursor_pointer()
            .when(enabled, |el| {
                el.bg(theme::accent_soft())
                    .border_color(theme::accent_border())
                    .text_color(theme::accent())
                    .hover(|s| s.bg(rgba(0x3b82f636)))
            })
            .when(!enabled, |el| {
                el.border_color(rgba(0x00000000))
                    .text_color(theme::text_secondary())
                    .hover(|s| s.bg(theme::bg_hover()).text_color(theme::text_primary()))
                    .active(|s| s.bg(theme::bg_active()))
            })
            .tooltip(Tooltip::build(label, None))
            .on_click(cx.listener({
                let serial_owned = serial.to_string();
                move |this, _, _, cx| {
                    this.focused_serial = Some(serial_owned.clone());
                    this.toggle_stay_awake(&serial_owned);
                    cx.notify();
                }
            }))
            .child(
                svg()
                    .data(icons::STAY_AWAKE)
                    .size(px(17.))
                    .text_color(if enabled {
                        theme::accent()
                    } else {
                        theme::text_secondary()
                    }),
            )
    }

    fn rail_display_power_btn(&self, serial: &str, cx: &mut Context<Self>) -> impl IntoElement {
        let display_on = self
            .panes
            .get(serial)
            .map(|p| p.display_on)
            .unwrap_or(true);
        let label = if display_on {
            "关闭物理屏幕"
        } else {
            "打开物理屏幕"
        };
        let icon = if display_on {
            icons::SCREEN_ON
        } else {
            icons::SCREEN_OFF
        };
        let serial_owned = serial.to_string();

        div()
            .id(SharedString::from(format!("rail-display-power-{serial}")))
            .w(px(34.))
            .h(px(34.))
            .rounded(px(8.))
            .border_1()
            .flex()
            .items_center()
            .justify_center()
            .cursor_pointer()
            .when(!display_on, |el| {
                el.bg(theme::accent_soft())
                    .border_color(theme::accent_border())
                    .text_color(theme::accent())
                    .hover(|s| s.bg(rgba(0x3b82f636)))
            })
            .when(display_on, |el| {
                el.border_color(rgba(0x00000000))
                    .text_color(theme::text_secondary())
                    .hover(|s| s.bg(theme::bg_hover()).text_color(theme::text_primary()))
                    .active(|s| s.bg(theme::bg_active()))
            })
            .tooltip(Tooltip::build(label, None))
            .on_click(cx.listener(move |this, _, _, cx| {
                this.focused_serial = Some(serial_owned.clone());
                this.toggle_display_power(&serial_owned);
                cx.notify();
            }))
            .child(svg().data(icon).size(px(17.)).text_color(if display_on {
                theme::text_secondary()
            } else {
                theme::accent()
            }))
    }

    fn rail_ime_btn(&self, serial: &str, cx: &mut Context<Self>) -> impl IntoElement {
        let open = self.panes.get(serial).map(|p| p.ime_open).unwrap_or(false);
        let label = if open {
            "收起中文输入栏"
        } else {
            "中文输入栏"
        };
        let serial_owned = serial.to_string();

        div()
            .id(SharedString::from(format!("rail-ime-{serial}")))
            .w(px(34.))
            .h(px(34.))
            .rounded(px(8.))
            .border_1()
            .flex()
            .items_center()
            .justify_center()
            .cursor_pointer()
            .when(open, |el| {
                el.bg(theme::accent_soft())
                    .border_color(theme::accent_border())
                    .text_color(theme::accent())
                    .hover(|s| s.bg(rgba(0x3b82f636)))
            })
            .when(!open, |el| {
                el.border_color(rgba(0x00000000))
                    .text_color(theme::text_secondary())
                    .hover(|s| s.bg(theme::bg_hover()).text_color(theme::text_primary()))
                    .active(|s| s.bg(theme::bg_active()))
            })
            .tooltip(Tooltip::build(label, Some("⌘K")))
            .on_click(cx.listener(move |this, _, _, cx| {
                this.toggle_ime(&serial_owned);
                cx.notify();
            }))
            .child(
                svg()
                    .data(icons::KEYBOARD)
                    .size(px(17.))
                    .text_color(if open {
                        theme::accent()
                    } else {
                        theme::text_secondary()
                    }),
            )
    }

    fn rail_icon_btn(
        &self,
        id: SharedString,
        icon: &'static [u8],
        label: &'static str,
        shortcut: Option<&'static str>,
        cx: &mut Context<Self>,
        f: impl Fn(&mut Self, &gpui::ClickEvent, &mut Window, &mut Context<Self>) + 'static,
    ) -> impl IntoElement {
        div()
            .id(id)
            .w(px(34.))
            .h(px(34.))
            .rounded(px(8.))
            .flex()
            .items_center()
            .justify_center()
            .text_color(theme::text_secondary())
            .hover(|s| s.bg(theme::bg_hover()).text_color(theme::text_primary()))
            .active(|s| s.bg(theme::bg_active()))
            .cursor_pointer()
            .tooltip(Tooltip::build(label, shortcut))
            .on_click(cx.listener(f))
            .child(
                svg()
                    .data(icon)
                    .size(px(17.))
                    .text_color(theme::text_secondary()),
            )
    }

    fn rail_vol_btn(
        &self,
        serial: &str,
        id: SharedString,
        icon: &'static [u8],
        label: &'static str,
        shortcut: Option<&'static str>,
        code: i32,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let serial_owned = serial.to_string();
        div()
            .id(id)
            .w(px(34.))
            .h(px(34.))
            .rounded(px(8.))
            .flex()
            .items_center()
            .justify_center()
            .text_color(theme::text_secondary())
            .hover(|s| s.bg(theme::bg_hover()).text_color(theme::text_primary()))
            .active(|s| s.bg(theme::bg_active()))
            .cursor_pointer()
            .tooltip(Tooltip::build(label, shortcut))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, _, _, _| {
                    this.focused_serial = Some(serial_owned.clone());
                    this.send_to(&serial_owned, InputEvent::KeyClick(code));
                    let now = Instant::now();
                    this.vol_hold = Some((serial_owned.clone(), code, now, now));
                    this.fast_tick.store(true, Ordering::Relaxed);
                }),
            )
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _, _, _| {
                    this.vol_hold = None;
                }),
            )
            .child(
                svg()
                    .data(icon)
                    .size(px(17.))
                    .text_color(theme::text_secondary()),
            )
    }

    fn empty_state(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let missing_adb = self.error.contains("adb");
        let missing_hdc = self.error.contains("hdc");
        let has_devices = !self.devices.is_empty();
        let active_connecting = self.primary_connecting();
        let is_connecting = active_connecting.is_some();
        let spinner_angle = self.spinner_angle();
        let mut device_cards = Vec::with_capacity(self.devices.len());
        for d in &self.devices {
            device_cards.push(self.device_card(d, spinner_angle, cx));
        }

        let heading = if let Some((_, state)) = active_connecting {
            if self.connecting.len() > 1 {
                format!("正在连接 {} 台设备…", self.connecting.len())
            } else {
                format!("正在连接 {}", state.name)
            }
        } else if has_devices {
            "选择要投屏的设备".to_string()
        } else {
            "等待连接 Android、iPhone 或 HarmonyOS".to_string()
        };

        let subheading = if let Some((_, state)) = active_connecting {
            Self::format_connecting_stage(state)
        } else if has_devices {
            "点击下方设备开始投屏，或通过右上角 Wi-Fi 图标连接网络设备".to_string()
        } else {
            "USB 直连即可自动识别；也可点击下方按钮连接局域网 Android / HarmonyOS 设备".to_string()
        };

        div()
            .flex_1()
            .size_full()
            .px(px(24.))
            .py(px(28.))
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .bg(theme::bg_canvas())
            .child(
                div()
                    .w_full()
                    .max_w(px(320.))
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap(px(16.))
                    .child(
                        div()
                            .w(px(52.))
                            .h(px(52.))
                            .rounded(px(14.))
                            .bg(if is_connecting {
                                theme::accent_soft()
                            } else {
                                theme::bg_surface()
                            })
                            .border_1()
                            .border_color(if is_connecting {
                                theme::accent_border()
                            } else {
                                theme::border_default()
                            })
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(if is_connecting {
                                svg()
                                    .data(icons::LOADER)
                                    .size(px(22.))
                                    .text_color(theme::accent())
                                    .with_transformation(Transformation::rotate(radians(
                                        spinner_angle,
                                    )))
                                    .into_any_element()
                            } else {
                                svg()
                                    .data(icons::SMARTPHONE)
                                    .size(px(24.))
                                    .text_color(theme::text_secondary())
                                    .into_any_element()
                            }),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .items_center()
                            .gap(px(6.))
                            .child(
                                div()
                                    .text_size(px(15.))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(theme::text_primary())
                                    .child(heading),
                            )
                            .child(
                                div()
                                    .text_size(px(12.))
                                    .text_color(if is_connecting {
                                        theme::accent()
                                    } else {
                                        theme::text_secondary()
                                    })
                                    .text_center()
                                    .child(subheading),
                            ),
                    )
                    .when(!self.error.is_empty(), |el| {
                        el.child(
                            div()
                                .w_full()
                                .px(px(12.))
                                .py(px(10.))
                                .rounded(px(9.))
                                .bg(theme::danger_soft())
                                .border_1()
                                .border_color(theme::danger_border())
                                .flex()
                                .flex_col()
                                .gap(px(8.))
                                .child(
                                    div()
                                        .text_size(px(12.))
                                        .text_color(theme::danger())
                                        .child(self.error.clone()),
                                )
                                .when(missing_adb, |el| {
                                    el.child(
                                        div()
                                            .id("pick-adb-btn")
                                            .self_start()
                                            .px(px(10.))
                                            .py(px(5.))
                                            .rounded(px(6.))
                                            .bg(theme::bg_elevated())
                                            .border_1()
                                            .border_color(theme::border_strong())
                                            .hover(|s| s.bg(theme::bg_hover()))
                                            .text_size(px(11.5))
                                            .text_color(theme::text_primary())
                                            .cursor_pointer()
                                            .on_click(cx.listener(|_this, _, window, cx| {
                                                Self::schedule_pick_adb(window, cx);
                                            }))
                                            .child("选择 adb 路径…"),
                                    )
                                })
                                .when(missing_hdc, |el| {
                                    el.child(
                                        div()
                                            .id("pick-hdc-btn")
                                            .self_start()
                                            .px(px(10.))
                                            .py(px(5.))
                                            .rounded(px(6.))
                                            .bg(theme::bg_elevated())
                                            .border_1()
                                            .border_color(theme::border_strong())
                                            .hover(|s| s.bg(theme::bg_hover()))
                                            .text_size(px(11.5))
                                            .text_color(theme::text_primary())
                                            .cursor_pointer()
                                            .on_click(cx.listener(|_this, _, window, cx| {
                                                Self::schedule_pick_hdc(window, cx);
                                            }))
                                            .child("选择 hdc 路径…"),
                                    )
                                }),
                        )
                    })
                    .when(has_devices, |el| {
                        el.child(
                            div()
                                .w_full()
                                .flex()
                                .flex_col()
                                .gap(px(8.))
                                .children(device_cards),
                        )
                    })
                    .child(
                        div()
                            .id("empty-connect-network")
                            .px(px(12.))
                            .py(px(6.))
                            .rounded(px(8.))
                            .bg(theme::bg_surface())
                            .border_1()
                            .border_color(theme::border_default())
                            .hover(|s| {
                                s.bg(theme::bg_elevated())
                                    .border_color(theme::border_strong())
                            })
                            .active(|s| s.bg(theme::bg_active()))
                            .cursor_pointer()
                            .flex()
                            .items_center()
                            .gap(px(6.))
                            .text_size(px(11.5))
                            .text_color(theme::text_secondary())
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.toggle_network_panel(window, cx);
                            }))
                            .child(
                                svg()
                                    .data(icons::WIFI)
                                    .size(px(13.))
                                    .text_color(theme::accent()),
                            )
                            .child("连接网络设备…"),
                    ),
            )
    }

    fn device_card(
        &self,
        d: &MirrorDevice,
        spinner_angle: f32,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let serial = d.serial.clone();
        let serial_cancel = d.serial.clone();
        let serial_switch = d.serial.clone();
        let platform = d.platform;
        let is_network = d.is_network();
        let connecting_state = self.connecting.get(&d.serial);
        let is_connecting = connecting_state.is_some();
        let can = d.can_mirror() && !is_connecting;
        let can_switch_wireless = d.is_usb()
            && d.can_mirror()
            && !is_connecting
            && matches!(d.platform, Platform::Android | Platform::Harmony)
            && d.paired_network_serial.is_none();
        let is_switching = self.switching_wireless.contains(&d.serial);
        let disconnect_addr = if !is_connecting {
            d.disconnect_endpoint().map(str::to_string)
        } else {
            None
        };
        let reconnect_addr = if !is_connecting && matches!(d.state, DeviceState::Offline) {
            d.disconnect_endpoint().map(str::to_string)
        } else {
            None
        };
        let badge_text = if is_connecting { "连接中" } else { d.badge() };
        let (badge_bg, badge_fg) = if is_connecting {
            (theme::accent_soft(), theme::accent())
        } else {
            match d.state {
                DeviceState::Ready => (theme::success_soft(), theme::success()),
                DeviceState::Unauthorized => (theme::warning_soft(), theme::warning()),
                DeviceState::Offline | DeviceState::Unsupported | DeviceState::Other(_) => {
                    (theme::bg_elevated(), theme::text_muted())
                }
            }
        };

        let detail_text = if let Some(state) = connecting_state {
            Self::format_connecting_stage(state)
        } else if d.can_mirror() {
            if d.is_usb() && d.paired_network_serial.is_some() {
                format!("{} · 无线已就绪", d.detail)
            } else {
                d.detail.clone()
            }
        } else {
            d.reason.clone()
        };

        div()
            .id(SharedString::from(format!("dev-{}", serial)))
            .w_full()
            .px(px(12.))
            .py(px(10.))
            .rounded(px(10.))
            .bg(if is_connecting {
                theme::bg_elevated()
            } else {
                theme::bg_surface()
            })
            .border_1()
            .border_color(if is_connecting {
                theme::accent_border()
            } else {
                theme::border_default()
            })
            .flex()
            .items_center()
            .gap(px(10.))
            .when(can, |el| {
                el.cursor_pointer()
                    .hover(|s| {
                        s.bg(theme::bg_elevated())
                            .border_color(theme::border_strong())
                    })
                    .active(|s| s.bg(theme::bg_active()))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.start_device(serial.clone(), cx);
                    }))
            })
            .when(!d.can_mirror() && !is_connecting, |el| el.opacity(0.65))
            .child(
                div()
                    .w(px(32.))
                    .h(px(32.))
                    .flex_shrink_0()
                    .rounded(px(8.))
                    .bg(if is_connecting || is_network {
                        theme::accent_soft()
                    } else {
                        theme::bg_elevated()
                    })
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(if is_connecting {
                        svg()
                            .data(icons::LOADER)
                            .size(px(16.))
                            .text_color(theme::accent())
                            .with_transformation(Transformation::rotate(radians(spinner_angle)))
                            .into_any_element()
                    } else if is_network {
                        svg()
                            .data(icons::WIFI)
                            .size(px(16.))
                            .text_color(theme::accent())
                            .into_any_element()
                    } else {
                        svg()
                            .data(icons::SMARTPHONE)
                            .size(px(16.))
                            .text_color(theme::text_secondary())
                            .into_any_element()
                    }),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap(px(2.))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(5.))
                            .child(
                                div()
                                    .truncate()
                                    .text_size(px(13.))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(theme::text_primary())
                                    .child(format!("{} · {}", d.platform.label(), d.name)),
                            )
                            .when(is_network, |el| {
                                el.child(
                                    div()
                                        .flex_shrink_0()
                                        .px(px(5.))
                                        .py(px(1.))
                                        .rounded(px(4.))
                                        .bg(theme::accent_soft())
                                        .text_size(px(9.5))
                                        .text_color(theme::accent())
                                        .child("Wi-Fi"),
                                )
                            }),
                    )
                    .child(
                        div()
                            .truncate()
                            .text_size(px(11.))
                            .text_color(if is_connecting {
                                theme::accent()
                            } else {
                                theme::text_muted()
                            })
                            .child(detail_text),
                    ),
            )
            .child(
                div()
                    .flex_shrink_0()
                    .px(px(7.))
                    .py(px(2.))
                    .rounded(px(99.))
                    .bg(badge_bg)
                    .text_size(px(10.5))
                    .text_color(badge_fg)
                    .child(badge_text),
            )
            .when(can_switch_wireless, |el| {
                el.child(
                    div()
                        .id(SharedString::from(format!("card-sw-{}", serial_switch)))
                        .w(px(22.))
                        .h(px(22.))
                        .flex_shrink_0()
                        .rounded(px(6.))
                        .flex()
                        .items_center()
                        .justify_center()
                        .when(is_switching, |el| el.opacity(0.5))
                        .when(!is_switching, |el| {
                            el.cursor_pointer()
                                .hover(|s| s.bg(theme::bg_hover()))
                                .active(|s| s.bg(theme::bg_active()))
                                .tooltip(Tooltip::build("一键开启无线连接", None))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    cx.stop_propagation();
                                    this.switch_usb_to_wireless(
                                        platform,
                                        serial_switch.clone(),
                                        cx,
                                    );
                                }))
                        })
                        .child(
                            svg()
                                .data(icons::WIFI)
                                .size(px(12.))
                                .text_color(theme::text_secondary()),
                        ),
                )
            })
            .when_some(reconnect_addr, |el, endpoint| {
                el.child(
                    div()
                        .id(SharedString::from(format!("card-reconn-{}", endpoint)))
                        .px(px(7.))
                        .py(px(3.))
                        .flex_shrink_0()
                        .rounded(px(5.))
                        .bg(theme::accent_soft())
                        .text_size(px(10.5))
                        .text_color(theme::accent())
                        .when(self.network_busy, |el| el.opacity(0.5))
                        .when(!self.network_busy, |el| {
                            el.cursor_pointer()
                                .hover(|s| s.bg(rgba(0x3b82f638)))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    cx.stop_propagation();
                                    this.reconnect_network_endpoint(
                                        platform,
                                        endpoint.clone(),
                                        cx,
                                    );
                                }))
                        })
                        .child("重连"),
                )
            })
            .when_some(disconnect_addr, |el, endpoint| {
                el.child(
                    div()
                        .id(SharedString::from(format!("card-disc-{}", endpoint)))
                        .w(px(22.))
                        .h(px(22.))
                        .flex_shrink_0()
                        .rounded(px(6.))
                        .flex()
                        .items_center()
                        .justify_center()
                        .cursor_pointer()
                        .hover(|s| s.bg(theme::danger_soft()))
                        .tooltip(Tooltip::build("断开网络设备", None))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            this.disconnect_network_endpoint(platform, endpoint.clone(), cx);
                        }))
                        .child(
                            svg()
                                .data(icons::UNLINK)
                                .size(px(11.5))
                                .text_color(theme::text_secondary()),
                        ),
                )
            })
            .when(is_connecting, |el| {
                el.child(
                    div()
                        .id(SharedString::from(format!("cancel-{}", serial_cancel)))
                        .w(px(22.))
                        .h(px(22.))
                        .flex_shrink_0()
                        .rounded(px(6.))
                        .flex()
                        .items_center()
                        .justify_center()
                        .cursor_pointer()
                        .hover(|s| s.bg(theme::bg_hover()))
                        .active(|s| s.bg(theme::bg_active()))
                        .tooltip(Tooltip::build("取消连接", None))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.cancel_connecting(&serial_cancel, cx);
                        }))
                        .child(
                            svg()
                                .data(icons::CLOSE)
                                .size(px(11.))
                                .text_color(theme::text_secondary()),
                        ),
                )
            })
            .when(can, |el| {
                el.child(
                    svg()
                        .data(icons::CHEVRON_RIGHT)
                        .size(px(14.))
                        .flex_shrink_0()
                        .text_color(theme::text_muted()),
                )
            })
            .into_any_element()
    }

    fn footer(&self, _cx: &mut Context<Self>) -> impl IntoElement {
        let left_info = if let Some(toast) = &self.toast {
            div()
                .overflow_hidden()
                .truncate()
                .text_color(if toast.is_error {
                    theme::danger()
                } else {
                    theme::text_secondary()
                })
                .child(toast.text.clone())
                .into_any_element()
        } else {
            div()
                .overflow_hidden()
                .truncate()
                .child(self.status.clone())
                .into_any_element()
        };

        div()
            .h(px(FOOTER_HEIGHT))
            .w_full()
            .flex_shrink_0()
            .px(px(10.))
            .bg(theme::bg_chrome())
            .border_t_1()
            .border_color(theme::border_subtle())
            .flex()
            .items_center()
            .text_size(px(11.))
            .text_color(theme::text_muted())
            .child(left_info)
    }

    fn pane_footer(&self, serial: &str, cx: &mut Context<Self>) -> impl IntoElement {
        let pane = self.panes.get(serial);
        let focused_serial = self
            .focused_serial
            .clone()
            .or_else(|| self.visible_serials.first().cloned());
        let show_toast = focused_serial.as_deref() == Some(serial);

        let left_info = if show_toast {
            if let Some(toast) = &self.toast {
                div()
                    .overflow_hidden()
                    .truncate()
                    .text_color(if toast.is_error {
                        theme::danger()
                    } else {
                        theme::text_secondary()
                    })
                    .child(toast.text.clone())
                    .into_any_element()
            } else {
                self.pane_footer_stats(pane)
            }
        } else {
            self.pane_footer_stats(pane)
        };

        let recording = pane.map(|p| p.recording).unwrap_or(false);
        let record_elapsed = pane.map(|p| p.record_elapsed).unwrap_or_default();
        let last_capture = pane.and_then(|p| p.last_capture.clone());
        let serial_dismiss = serial.to_string();

        let right_info = if recording {
            let secs = record_elapsed.as_secs();
            div()
                .flex_shrink_0()
                .flex()
                .items_center()
                .gap(px(5.))
                .text_color(theme::danger())
                .font_weight(FontWeight::MEDIUM)
                .child(
                    div()
                        .w(px(6.))
                        .h(px(6.))
                        .rounded_full()
                        .bg(theme::danger_solid()),
                )
                .child(format!("录制 {:02}:{:02}", secs / 60, secs % 60))
                .into_any_element()
        } else if let Some(path) = last_capture {
            div()
                .flex_shrink_0()
                .flex()
                .items_center()
                .gap(px(4.))
                .child(
                    div()
                        .id(SharedString::from(format!("reveal-{serial}")))
                        .px(px(6.))
                        .h(px(18.))
                        .rounded(px(4.))
                        .bg(theme::bg_elevated())
                        .border_1()
                        .border_color(theme::border_default())
                        .hover(|s| s.bg(theme::bg_hover()).text_color(theme::text_primary()))
                        .flex()
                        .items_center()
                        .gap(px(4.))
                        .text_size(px(10.5))
                        .text_color(theme::text_secondary())
                        .cursor_pointer()
                        .tooltip(Tooltip::build(
                            format!(
                                "在 Finder 中显示 {}",
                                path.file_name().and_then(|n| n.to_str()).unwrap_or("")
                            ),
                            None,
                        ))
                        .on_click(move |_, _, _| {
                            let _ = std::process::Command::new("open")
                                .arg("-R")
                                .arg(&path)
                                .status();
                        })
                        .child(
                            svg()
                                .data(icons::FOLDER)
                                .size(px(11.))
                                .text_color(theme::text_secondary()),
                        )
                        .child("在 Finder 中显示"),
                )
                .child(
                    div()
                        .id(SharedString::from(format!("dismiss-rec-{serial}")))
                        .w(px(18.))
                        .h(px(18.))
                        .rounded(px(4.))
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_color(theme::text_muted())
                        .hover(|s| s.bg(theme::bg_hover()).text_color(theme::text_primary()))
                        .cursor_pointer()
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if let Some(pane) = this.panes.get_mut(&serial_dismiss) {
                                pane.last_capture = None;
                            }
                            cx.notify();
                        }))
                        .child(
                            svg()
                                .data(icons::CLOSE)
                                .size(px(10.))
                                .text_color(theme::text_muted()),
                        ),
                )
                .into_any_element()
        } else {
            div().into_any_element()
        };

        div()
            .h(px(FOOTER_HEIGHT))
            .w_full()
            .flex_shrink_0()
            .px(px(10.))
            .bg(theme::bg_chrome())
            .border_t_1()
            .border_color(theme::border_subtle())
            .flex()
            .items_center()
            .justify_between()
            .gap(px(8.))
            .text_size(px(11.))
            .text_color(theme::text_muted())
            .child(div().flex_1().min_w_0().overflow_hidden().child(left_info))
            .child(right_info)
    }

    fn pane_footer_stats(&self, pane: Option<&DevicePane>) -> gpui::AnyElement {
        let Some(pane) = pane else {
            return div().into_any_element();
        };
        let stats = if pane.frame_w > 0 && pane.frame_h > 0 {
            format!("{}×{} · {:.0} fps", pane.frame_w, pane.frame_h, pane.fps)
        } else {
            pane.status.clone()
        };
        div()
            .flex()
            .items_center()
            .gap(px(6.))
            .overflow_hidden()
            .child(div().truncate().child(stats))
            .when(pane.quality_actual != pane.quality_selected, |el| {
                el.child(
                    div()
                        .px(px(5.))
                        .py(px(0.5))
                        .rounded(px(4.))
                        .bg(theme::warning_soft())
                        .text_color(theme::warning())
                        .text_size(px(10.))
                        .child(format!("实际 {}", pane.quality_actual.label())),
                )
            })
            .when(
                matches!(pane.platform, Platform::Android) && !pane.display_on,
                |el| {
                    el.child(
                        div()
                            .px(px(5.))
                            .py(px(0.5))
                            .rounded(px(4.))
                            .bg(theme::accent_soft())
                            .text_color(theme::accent())
                            .text_size(px(10.))
                            .child("物理屏已关"),
                    )
                },
            )
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use crate::device::Platform;

    use super::{
        ConnectingUiState, DEFAULT_PANE_ASPECT, DevicitApp, MIN_PANE_ASPECT, QUALITY_MENU_WIDTH,
        clamp_appkit_frame_to_visible, clamp_or_center_window_bounds, pane_aspect, pane_flex_grow,
        quality_menu_position, top_left_anchored_frame,
    };

    #[test]
    fn single_portrait_pane_flex_grow_fills_full_free_space() {
        let aspect = pane_aspect(576, 1280);
        assert!(aspect < 1.0);
        assert!(pane_flex_grow(aspect) >= 1.0);
        assert!(pane_flex_grow(pane_aspect(0, 0)) >= 1.0);
        assert!(pane_flex_grow(MIN_PANE_ASPECT) >= 1.0);
        assert!(pane_flex_grow(DEFAULT_PANE_ASPECT) >= 1.0);
    }

    #[test]
    fn multi_pane_flex_grow_preserves_aspect_ratio_proportions() {
        let portrait = pane_aspect(1080, 2400);
        let landscape = pane_aspect(2400, 1080);
        let grow_p = pane_flex_grow(portrait);
        let grow_l = pane_flex_grow(landscape);
        assert!(grow_p + grow_l >= 1.0);
        let expected_ratio = landscape / portrait;
        let actual_ratio = grow_l / grow_p;
        assert!((actual_ratio - expected_ratio).abs() < 1e-5);
    }

    #[test]
    fn connecting_stage_shows_elapsed_seconds_after_two_seconds() {
        let fresh = ConnectingUiState {
            name: "iPhone".into(),
            platform: Platform::Ios,
            is_network: false,
            stage: "正在连接 iPhone…".into(),
            started: Instant::now(),
        };
        assert_eq!(DevicitApp::format_connecting_stage(&fresh), "正在连接 iPhone…");

        let slow = ConnectingUiState {
            name: "iPhone".into(),
            platform: Platform::Ios,
            is_network: false,
            stage: "正在挂载开发者镜像（首次较慢）…".into(),
            started: Instant::now() - Duration::from_secs(4),
        };
        assert_eq!(
            DevicitApp::format_connecting_stage(&slow),
            "正在挂载开发者镜像（首次较慢）… (4s)"
        );
    }

    #[test]
    fn open_floating_panel_blocks_video_hit_test_within_its_bounds() {
        let panel = gpui::Bounds {
            origin: gpui::point(gpui::px(120.), gpui::px(44.)),
            size: gpui::size(gpui::px(260.), gpui::px(80.)),
        };
        let inside = gpui::point(gpui::px(200.), gpui::px(70.));
        let outside = gpui::point(gpui::px(80.), gpui::px(200.));

        assert!(DevicitApp::point_in_open_panel(true, panel, inside));
        assert!(!DevicitApp::point_in_open_panel(true, panel, outside));
        assert!(!DevicitApp::point_in_open_panel(false, panel, inside));
        assert!(!DevicitApp::point_in_open_panel(
            true,
            gpui::Bounds::default(),
            inside
        ));
    }

    #[test]
    fn top_left_anchored_frame_preserves_top_left_across_shrink_grow_and_height_change() {
        // Width shrink (2 panes -> 1 pane), height unchanged: origin stays fixed.
        let (origin, size) =
            top_left_anchored_frame((120.0, 200.0), (720.0, 800.0), (360.0, 800.0));
        assert_eq!(origin, (120.0, 200.0));
        assert_eq!(size, (360.0, 800.0));

        // Width grow (1 pane -> 2 panes), height unchanged: origin stays fixed.
        let (origin, size) =
            top_left_anchored_frame((120.0, 200.0), (360.0, 800.0), (720.0, 800.0));
        assert_eq!(origin, (120.0, 200.0));
        assert_eq!(size, (720.0, 800.0));

        // Height shrink/grow: AppKit bottom-left origin shifts so top edge (origin.y + height) stays pinned.
        let (origin, size) =
            top_left_anchored_frame((120.0, 200.0), (720.0, 800.0), (360.0, 620.0));
        assert_eq!(origin.0, 120.0);
        assert_eq!(origin.1 + size.1, 200.0 + 800.0);
        assert_eq!(origin.1, 380.0);
        assert_eq!(size, (360.0, 620.0));
    }

    #[test]
    fn clamp_or_center_keeps_valid_window_and_pulls_partial_edge_overflow_inside() {
        let visible = gpui::Bounds {
            origin: gpui::point(gpui::px(0.), gpui::px(38.)),
            size: gpui::size(gpui::px(1512.), gpui::px(874.)),
        };
        let default_size = gpui::size(gpui::px(420.), gpui::px(720.));

        // Fully visible saved geometry is preserved.
        let saved = crate::prefs::WindowGeom {
            x: 200.0,
            y: 80.0,
            width: 420.0,
            height: 760.0,
            display_uuid: Some("display-a".into()),
        };
        let b = clamp_or_center_window_bounds(Some(&saved), visible, default_size);
        assert_eq!(f32::from(b.origin.x), 200.0);
        assert_eq!(f32::from(b.origin.y), 80.0);
        assert_eq!(f32::from(b.size.width), 420.0);
        assert_eq!(f32::from(b.size.height), 760.0);

        // Partially overhanging right and bottom edges is pulled completely inside visible bounds.
        let edge = crate::prefs::WindowGeom {
            x: 1300.0,
            y: 400.0,
            width: 420.0,
            height: 760.0,
            display_uuid: None,
        };
        let b = clamp_or_center_window_bounds(Some(&edge), visible, default_size);
        assert_eq!(f32::from(b.origin.x), 1512.0 - 420.0);
        assert_eq!(f32::from(b.origin.y), 38.0 + 874.0 - 760.0);
    }

    #[test]
    fn clamp_or_center_recenters_offscreen_or_titlebar_only_saved_window() {
        let visible = gpui::Bounds {
            origin: gpui::point(gpui::px(0.), gpui::px(38.)),
            size: gpui::size(gpui::px(1512.), gpui::px(874.)),
        };
        let default_size = gpui::size(gpui::px(420.), gpui::px(720.));

        // Saved from a larger external monitor, completely outside primary display.
        let offscreen = crate::prefs::WindowGeom {
            x: 1900.0,
            y: 950.0,
            width: 420.0,
            height: 760.0,
            display_uuid: Some("disconnected-display".into()),
        };
        let b = clamp_or_center_window_bounds(Some(&offscreen), visible, default_size);
        assert_eq!(f32::from(b.origin.x), ((1512.0 - 420.0) * 0.5_f32).round());
        assert_eq!(
            f32::from(b.origin.y),
            (38.0 + (874.0 - 760.0) * 0.5_f32).round()
        );

        // Only top titlebar peeking out at the bottom edge of visible bounds.
        let titlebar_only = crate::prefs::WindowGeom {
            x: 300.0,
            y: 880.0, // visible bottom is 912 -> only 32px visible
            width: 420.0,
            height: 760.0,
            display_uuid: None,
        };
        let b = clamp_or_center_window_bounds(Some(&titlebar_only), visible, default_size);
        assert_eq!(f32::from(b.origin.x), ((1512.0 - 420.0) * 0.5_f32).round());
        assert_eq!(
            f32::from(b.origin.y),
            (38.0 + (874.0 - 760.0) * 0.5_f32).round()
        );

        // Non-finite coordinates fall back to centered default size.
        let corrupt = crate::prefs::WindowGeom {
            x: f32::NAN,
            y: 100.0,
            width: 420.0,
            height: 760.0,
            display_uuid: None,
        };
        let b = clamp_or_center_window_bounds(Some(&corrupt), visible, default_size);
        assert_eq!(f32::from(b.size.width), 420.0);
        assert_eq!(f32::from(b.size.height), 720.0);
        assert_eq!(f32::from(b.origin.x), ((1512.0 - 420.0) * 0.5_f32).round());
    }

    #[test]
    fn clamp_appkit_frame_keeps_resized_window_inside_visible_screen() {
        // Primary screen visibleFrame in AppKit bottom-left coordinates: y=70..944, x=0..1512.
        let visible_origin = (0.0, 70.0);
        let visible_size = (1512.0, 874.0);

        // Growing width near right edge pulls origin_x left so window stays on screen.
        let (origin, size) = top_left_anchored_frame((1200.0, 144.0), (300.0, 800.0), (720.0, 800.0));
        let (origin, size) =
            clamp_appkit_frame_to_visible(origin, size, visible_origin, visible_size);
        assert_eq!(origin, (1512.0 - 720.0, 144.0));
        assert_eq!(size, (720.0, 800.0));

        // Growing height near bottom edge pushes origin_y up above the Dock.
        let (origin, size) = top_left_anchored_frame((200.0, 80.0), (420.0, 480.0), (420.0, 800.0));
        let (origin, size) =
            clamp_appkit_frame_to_visible(origin, size, visible_origin, visible_size);
        assert_eq!(origin, (200.0, 70.0));
        assert_eq!(size, (420.0, 800.0));

        // Secondary display with negative/offset AppKit origin works identically.
        let (origin, size) =
            clamp_appkit_frame_to_visible((-100.0, -50.0), (420.0, 760.0), (-1440.0, 0.0), (1440.0, 875.0));
        assert_eq!(origin, (-1440.0 + 1440.0 - 420.0, 0.0));
        assert_eq!(size, (420.0, 760.0));
    }

    #[test]
    fn quality_menu_position_aligns_right_edge_to_trigger_and_clamps_in_viewport() {
        let viewport = gpui::size(gpui::px(420.), gpui::px(760.));
        let trigger = gpui::Bounds {
            origin: gpui::point(gpui::px(316.), gpui::px(43.)),
            size: gpui::size(gpui::px(56.), gpui::px(22.)),
        };
        let (left, top) = quality_menu_position(trigger, viewport, QUALITY_MENU_WIDTH);
        assert_eq!(left, 316.0 + 56.0 - QUALITY_MENU_WIDTH);
        assert_eq!(top, 43.0 + 22.0 + 4.0);

        // Near left edge of narrow viewport: clamped to 8px inset.
        let left_trigger = gpui::Bounds {
            origin: gpui::point(gpui::px(20.), gpui::px(43.)),
            size: gpui::size(gpui::px(56.), gpui::px(22.)),
        };
        let (left, _) = quality_menu_position(left_trigger, viewport, QUALITY_MENU_WIDTH);
        assert_eq!(left, 8.0);
    }
}
