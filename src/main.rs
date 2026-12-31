mod adb;
mod control;
mod decoder;
mod device;
mod encoder;
mod h264;
mod h265;
mod harmony;
mod harmony_input;
mod harmony_stream;
mod hdc;
mod icons;
mod input;
mod instance;
mod ios;
mod ios_hid;
mod ios_stream;
mod keymap;
mod logging;
mod overlay;
mod paths;
mod prefs;
mod protocol;
mod recorder;
mod screenshot;
mod session;
mod text_input;
mod theme;
mod ui;
mod updater;

use gpui::{App, QuitMode, WindowOptions};
use gpui_platform::application;

use crate::instance::{InstanceRole, claim};
use crate::prefs::Prefs;

fn main() {
    if let Err(err) = logging::init() {
        eprintln!("日志初始化失败: {err}");
    }
    match claim() {
        Ok(InstanceRole::Secondary) => {
            eprintln!("devicit 已在运行");
            return;
        }
        Ok(InstanceRole::Primary { activate_rx }) => {
            let prefs = Prefs::load();
            application()
                .with_quit_mode(QuitMode::LastWindowClosed)
                .run(move |cx: &mut App| {
                    ui::open(cx, prefs, activate_rx);
                });
        }
        Err(err) => {
            eprintln!("无法启动: {err}");
        }
    }
}

#[allow(dead_code)]
fn _window_opts() -> WindowOptions {
    WindowOptions::default()
}
