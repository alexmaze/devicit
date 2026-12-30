use std::sync::mpsc;

use tokio::sync::mpsc as tokio_mpsc;

use crate::control::{self, ACTION_DOWN, ACTION_UP};

#[derive(Clone)]
pub enum InputSender {
    Std(mpsc::Sender<InputEvent>),
    Tokio(tokio_mpsc::UnboundedSender<InputEvent>),
}

impl InputSender {
    pub fn send(&self, event: InputEvent) {
        match self {
            Self::Std(tx) => {
                let _ = tx.send(event);
            }
            Self::Tokio(tx) => {
                let _ = tx.send(event);
            }
        }
    }
}

#[derive(Debug, Clone)]
pub enum InputEvent {
    Touch {
        action: u8,
        x: i32,
        y: i32,
        width: u16,
        height: u16,
        pressure: f32,
    },
    Scroll {
        x: i32,
        y: i32,
        width: u16,
        height: u16,
        h: f32,
        v: f32,
    },
    Key {
        action: u8,
        keycode: i32,
    },
    KeyClick(i32),
    Text(String),
    Paste(String),
    Back,
    Recents,
    ResetVideo,
    DisplayPower(bool),
}

impl InputEvent {
    pub fn android_messages(&self) -> Vec<Vec<u8>> {
        match self {
            Self::Touch {
                action,
                x,
                y,
                width,
                height,
                pressure,
            } => vec![control::inject_touch(
                *action,
                *x,
                *y,
                *width,
                *height,
                *pressure,
                if *action == ACTION_UP { 0 } else { 1 },
            )],
            Self::Scroll {
                x,
                y,
                width,
                height,
                h,
                v,
            } => vec![control::inject_scroll(*x, *y, *width, *height, *h, *v)],
            Self::Key { action, keycode } => {
                vec![control::inject_keycode(*action, *keycode, 0, 0)]
            }
            Self::KeyClick(code) => control::key_click(*code),
            Self::Text(text) => vec![control::inject_text(text)],
            Self::Paste(text) => vec![control::set_clipboard(1, true, text)],
            Self::Back => vec![
                control::back_or_screen_on(ACTION_DOWN),
                control::back_or_screen_on(ACTION_UP),
            ],
            Self::Recents => control::key_click(control::KEYCODE_APP_SWITCH),
            Self::ResetVideo => vec![control::reset_video()],
            Self::DisplayPower(on) => vec![control::set_display_power(*on)],
        }
    }
}
