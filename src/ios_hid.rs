use std::time::Duration;

use anyhow::{Result, anyhow};
use idevice::core_device::hid::{
    ButtonState, DigitizerEdge, DigitizerEventType, DigitizerTarget, IndigoHidClient,
};
use idevice::ReadWrite;

use crate::control::{
    ACTION_DOWN, ACTION_MOVE, ACTION_UP, KEYCODE_APP_SWITCH, KEYCODE_BACK, KEYCODE_DEL,
    KEYCODE_DPAD_DOWN, KEYCODE_DPAD_LEFT, KEYCODE_DPAD_RIGHT, KEYCODE_DPAD_UP, KEYCODE_ENTER,
    KEYCODE_ESCAPE, KEYCODE_FORWARD_DEL, KEYCODE_HOME, KEYCODE_MOVE_END, KEYCODE_MOVE_HOME,
    KEYCODE_POWER, KEYCODE_SPACE, KEYCODE_TAB, KEYCODE_VOLUME_DOWN, KEYCODE_VOLUME_UP,
};
use crate::input::InputEvent;

const HID_HOME: (u64, u64) = (0x0C, 0x40);
const HID_POWER: (u64, u64) = (0x0C, 0x30);
const HID_VOL_UP: (u64, u64) = (0x0C, 0xE9);
const HID_VOL_DOWN: (u64, u64) = (0x0C, 0xEA);

pub struct IosHid {
    client: IndigoHidClient<Box<dyn ReadWrite>>,
    touching: bool,
    last_x: f64,
    last_y: f64,
    width: u32,
    height: u32,
}

impl IosHid {
    pub fn new(client: IndigoHidClient<Box<dyn ReadWrite>>) -> Self {
        Self {
            client,
            touching: false,
            last_x: 0.0,
            last_y: 0.0,
            width: 0,
            height: 0,
        }
    }

    pub fn set_frame_size(&mut self, width: u32, height: u32) {
        self.width = width;
        self.height = height;
    }

    pub async fn handle(&mut self, event: InputEvent) -> Result<Option<String>> {
        match event {
            InputEvent::Touch {
                action,
                x,
                y,
                width,
                height,
                ..
            } => {
                if width > 0 {
                    self.width = width as u32;
                }
                if height > 0 {
                    self.height = height as u32;
                }
                self.touch(action, x as f64, y as f64).await?;
                Ok(None)
            }
            InputEvent::Scroll {
                x,
                y,
                width,
                height,
                v,
                ..
            } => {
                if width > 0 {
                    self.width = width as u32;
                }
                if height > 0 {
                    self.height = height as u32;
                }
                self.scroll(x as f64, y as f64, v).await?;
                Ok(None)
            }
            InputEvent::Key { action, keycode } => {
                if action == ACTION_UP {
                    self.key_click(keycode).await?;
                }
                Ok(None)
            }
            InputEvent::KeyClick(code) => {
                self.key_click(code).await?;
                Ok(None)
            }
            InputEvent::Text(text) => self.type_text(&text).await,
            InputEvent::Paste(text) => {
                if text.is_ascii() {
                    self.type_text(&text).await
                } else {
                    Ok(Some("iOS 暂不支持直接粘贴中文，请在手机上粘贴".into()))
                }
            }
            InputEvent::Back => {
                self.edge_back().await?;
                Ok(None)
            }
            InputEvent::Recents => {
                self.app_switcher().await?;
                Ok(None)
            }
            InputEvent::ResetVideo | InputEvent::DisplayPower(_) => Ok(None),
        }
    }

    fn normalized(&self, x: f64, y: f64) -> (f64, f64) {
        let width = self.width.max(1) as f64;
        let height = self.height.max(1) as f64;
        ((x / width).clamp(0.0, 1.0), (y / height).clamp(0.0, 1.0))
    }

    async fn send_touch_event(&mut self, x: f64, y: f64, event: DigitizerEventType) -> Result<()> {
        self.send_touch_event_edge(x, y, event, DigitizerEdge::None)
            .await
    }

    async fn send_touch_event_edge(
        &mut self,
        x: f64,
        y: f64,
        event: DigitizerEventType,
        edge: DigitizerEdge,
    ) -> Result<()> {
        self.client
            .send_digitizer(
                self.normalized(x, y),
                None,
                event,
                edge,
                DigitizerTarget::MainScreen,
            )
            .await
            .map_err(|err| anyhow!("触控失败: {err}"))?;
        Ok(())
    }

    async fn touch(&mut self, action: u8, x: f64, y: f64) -> Result<()> {
        self.last_x = x;
        self.last_y = y;
        match action {
            ACTION_DOWN => {
                self.touching = true;
                self.send_touch_event(x, y, DigitizerEventType::Start).await?;
                self.send_touch_event(x, y, DigitizerEventType::Position)
                    .await?;
            }
            ACTION_MOVE => {
                self.send_touch_event(x, y, DigitizerEventType::Position)
                    .await?;
            }
            ACTION_UP => {
                self.touching = false;
                tokio::time::sleep(Duration::from_millis(40)).await;
                self.send_touch_event(x, y, DigitizerEventType::End).await?;
            }
            _ => {}
        }
        Ok(())
    }

    async fn scroll(&mut self, x: f64, y: f64, v: f32) -> Result<()> {
        let delta = (v * 48.0) as f64;
        if delta.abs() < 1.0 {
            return Ok(());
        }
        let height = self.height.max(1) as f64;
        let end_y = (y - delta).clamp(1.0, height - 2.0);
        self.drag((x, y), (x, end_y), 8, 12).await
    }

    async fn key_click(&mut self, keycode: i32) -> Result<()> {
        match keycode {
            KEYCODE_HOME => self.hid_button(HID_HOME, 80).await,
            KEYCODE_POWER => self.hid_button(HID_POWER, 200).await,
            KEYCODE_VOLUME_UP => self.hid_button(HID_VOL_UP, 120).await,
            KEYCODE_VOLUME_DOWN => self.hid_button(HID_VOL_DOWN, 120).await,
            KEYCODE_BACK => self.edge_back().await,
            KEYCODE_APP_SWITCH => self.app_switcher().await,
            other => {
                if let Some(usage) = android_to_hid_usage(other) {
                    self.keyboard_click(usage, false).await
                } else {
                    Ok(())
                }
            }
        }
    }

    async fn hid_button(&mut self, (page, usage): (u64, u64), hold_ms: u64) -> Result<()> {
        self.client
            .send_button(page, usage, ButtonState::Down)
            .await
            .map_err(|err| anyhow!("按键失败: {err}"))?;
        tokio::time::sleep(Duration::from_millis(hold_ms)).await;
        self.client
            .send_button(page, usage, ButtonState::Up)
            .await
            .map_err(|err| anyhow!("按键失败: {err}"))?;
        Ok(())
    }

    async fn keyboard_click(&mut self, usage: u64, shift: bool) -> Result<()> {
        if shift {
            self.client
                .send_keyboard(0xE1, ButtonState::Down)
                .await
                .map_err(|err| anyhow!("键盘失败: {err}"))?;
        }
        self.client
            .send_keyboard(usage, ButtonState::Down)
            .await
            .map_err(|err| anyhow!("键盘失败: {err}"))?;
        self.client
            .send_keyboard(usage, ButtonState::Up)
            .await
            .map_err(|err| anyhow!("键盘失败: {err}"))?;
        if shift {
            self.client
                .send_keyboard(0xE1, ButtonState::Up)
                .await
                .map_err(|err| anyhow!("键盘失败: {err}"))?;
        }
        tokio::time::sleep(Duration::from_millis(12)).await;
        Ok(())
    }

    async fn type_text(&mut self, text: &str) -> Result<Option<String>> {
        if !text.is_ascii() {
            return Ok(Some("iOS 暂不支持直接输入中文，请在手机上粘贴".into()));
        }
        for ch in text.chars() {
            if let Some((usage, shift)) = ascii_to_usage(ch) {
                self.keyboard_click(usage, shift).await?;
            }
        }
        Ok(None)
    }

    async fn edge_back(&mut self) -> Result<()> {
        let width = self.width.max(2) as f64;
        let height = self.height.max(2) as f64;
        let y = if self.last_y > 0.0 {
            self.last_y
        } else {
            height * 0.5
        };
        self.edge_drag(
            (2.0, y),
            (width * 0.42, y),
            DigitizerEdge::Left,
            10,
            16,
            0,
        )
        .await
    }

    async fn app_switcher(&mut self) -> Result<()> {
        let width = self.width.max(2) as f64;
        let height = self.height.max(2) as f64;
        let x = width * 0.5;
        self.edge_drag(
            (x, height - 3.0),
            (x, height * 0.55),
            DigitizerEdge::Bottom,
            12,
            16,
            280,
        )
        .await
    }

    async fn edge_drag(
        &mut self,
        from: (f64, f64),
        to: (f64, f64),
        edge: DigitizerEdge,
        steps: u32,
        delay_ms: u64,
        hold_ms: u64,
    ) -> Result<()> {
        self.last_x = from.0;
        self.last_y = from.1;
        self.send_touch_event_edge(from.0, from.1, DigitizerEventType::Start, edge)
            .await?;
        for i in 1..=steps {
            let t = i as f64 / steps as f64;
            let x = from.0 + (to.0 - from.0) * t;
            let y = from.1 + (to.1 - from.1) * t;
            self.last_x = x;
            self.last_y = y;
            self.send_touch_event_edge(x, y, DigitizerEventType::Position, edge)
                .await?;
            tokio::time::sleep(Duration::from_millis(delay_ms)).await;
        }
        if hold_ms > 0 {
            tokio::time::sleep(Duration::from_millis(hold_ms)).await;
        }
        self.send_touch_event_edge(to.0, to.1, DigitizerEventType::End, edge)
            .await?;
        Ok(())
    }

    async fn drag(&mut self, from: (f64, f64), to: (f64, f64), steps: u32, delay_ms: u64) -> Result<()> {
        self.touch(ACTION_DOWN, from.0, from.1).await?;
        for i in 1..=steps {
            let t = i as f64 / steps as f64;
            let x = from.0 + (to.0 - from.0) * t;
            let y = from.1 + (to.1 - from.1) * t;
            self.touch(ACTION_MOVE, x, y).await?;
            tokio::time::sleep(Duration::from_millis(delay_ms)).await;
        }
        self.touch(ACTION_UP, to.0, to.1).await?;
        Ok(())
    }
}

fn android_to_hid_usage(keycode: i32) -> Option<u64> {
    Some(match keycode {
        29..=54 => 0x04 + (keycode - 29) as u64,
        7..=16 => {
            if keycode == 7 {
                0x27
            } else {
                0x1E + (keycode - 8) as u64
            }
        }
        KEYCODE_ENTER => 0x28,
        KEYCODE_ESCAPE => 0x29,
        KEYCODE_DEL => 0x2A,
        KEYCODE_TAB => 0x2B,
        KEYCODE_SPACE => 0x2C,
        KEYCODE_FORWARD_DEL => 0x4C,
        KEYCODE_DPAD_RIGHT => 0x4F,
        KEYCODE_DPAD_LEFT => 0x50,
        KEYCODE_DPAD_DOWN => 0x51,
        KEYCODE_DPAD_UP => 0x52,
        KEYCODE_MOVE_HOME => 0x4A,
        KEYCODE_MOVE_END => 0x4D,
        68 => 0x35,
        69 => 0x2D,
        70 => 0x2E,
        71 => 0x2F,
        72 => 0x30,
        73 => 0x31,
        74 => 0x33,
        75 => 0x34,
        55 => 0x36,
        56 => 0x37,
        76 => 0x38,
        _ => return None,
    })
}

fn ascii_to_usage(c: char) -> Option<(u64, bool)> {
    Some(match c {
        'a'..='z' => (0x04 + (c as u64 - 'a' as u64), false),
        'A'..='Z' => (0x04 + (c as u64 - 'A' as u64), true),
        '1'..='9' => (0x1E + (c as u64 - '1' as u64), false),
        '0' => (0x27, false),
        '\n' => (0x28, false),
        '\t' => (0x2B, false),
        ' ' => (0x2C, false),
        '!' => (0x1E, true),
        '@' => (0x1F, true),
        '#' => (0x20, true),
        '$' => (0x21, true),
        '%' => (0x22, true),
        '^' => (0x23, true),
        '&' => (0x24, true),
        '*' => (0x25, true),
        '(' => (0x26, true),
        ')' => (0x27, true),
        '-' => (0x2D, false),
        '_' => (0x2D, true),
        '=' => (0x2E, false),
        '+' => (0x2E, true),
        '[' => (0x2F, false),
        '{' => (0x2F, true),
        ']' => (0x30, false),
        '}' => (0x30, true),
        '\\' => (0x31, false),
        '|' => (0x31, true),
        ';' => (0x33, false),
        ':' => (0x33, true),
        '\'' => (0x34, false),
        '"' => (0x34, true),
        '`' => (0x35, false),
        '~' => (0x35, true),
        ',' => (0x36, false),
        '<' => (0x36, true),
        '.' => (0x37, false),
        '>' => (0x37, true),
        '/' => (0x38, false),
        '?' => (0x38, true),
        _ => return None,
    })
}
