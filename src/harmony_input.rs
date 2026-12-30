use std::fmt::Write as _;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use serde_json::{Value, json};

use crate::control::{
    ACTION_DOWN, ACTION_MOVE, ACTION_UP, KEYCODE_APP_SWITCH, KEYCODE_BACK, KEYCODE_DEL,
    KEYCODE_DPAD_DOWN, KEYCODE_DPAD_LEFT, KEYCODE_DPAD_RIGHT, KEYCODE_DPAD_UP, KEYCODE_ENTER,
    KEYCODE_ESCAPE, KEYCODE_FORWARD_DEL, KEYCODE_HOME, KEYCODE_MOVE_END, KEYCODE_MOVE_HOME,
    KEYCODE_POWER, KEYCODE_SPACE, KEYCODE_TAB, KEYCODE_VOLUME_DOWN, KEYCODE_VOLUME_UP,
};
use crate::hdc;
use crate::input::InputEvent;

#[cfg(test)]
const HEAD: &str = "_uitestkit_rpc_message_head_";
const TAIL: &str = "_uitestkit_rpc_message_tail_";
const MODULE: &str = "com.ohos.devicetest.hypiumApiHelper";
const GESTURE_TIMEOUT: Duration = Duration::from_millis(800);
const HYPIUM_TIMEOUT: Duration = Duration::from_secs(3);

pub struct HarmonyInput {
    hdc: PathBuf,
    serial: String,
    stream: Option<TcpStream>,
    driver: Option<String>,
    next_id: u64,
    last_x: i32,
    last_y: i32,
    width: u16,
    height: u16,
    screen_w: u16,
    screen_h: u16,
    fallback_touch: bool,
    read_buf: Vec<u8>,
    gesture_buf: String,
    current_timeout: Duration,
}

impl HarmonyInput {
    pub fn connect(hdc: &Path, serial: &str, port: u16, screen: Option<(u16, u16)>) -> Result<Self> {
        let (screen_w, screen_h) = screen.unwrap_or((0, 0));
        let mut input = Self {
            hdc: hdc.to_path_buf(),
            serial: serial.to_string(),
            stream: None,
            driver: None,
            next_id: 1,
            last_x: 0,
            last_y: 0,
            width: screen_w,
            height: screen_h,
            screen_w,
            screen_h,
            fallback_touch: false,
            read_buf: Vec::with_capacity(4096),
            gesture_buf: String::with_capacity(160),
            current_timeout: HYPIUM_TIMEOUT,
        };
        input.reconnect(port)?;
        Ok(input)
    }

    pub fn reconnect(&mut self, port: u16) -> Result<()> {
        let stream = TcpStream::connect(("127.0.0.1", port))
            .with_context(|| format!("无法连接 uitest 端口 {port}"))?;
        stream.set_nodelay(true)?;
        stream.set_read_timeout(Some(HYPIUM_TIMEOUT))?;
        stream.set_write_timeout(Some(HYPIUM_TIMEOUT))?;
        self.stream = Some(stream);
        self.driver = None;
        self.read_buf.clear();
        self.current_timeout = HYPIUM_TIMEOUT;
        let _ = self.ensure_driver();
        Ok(())
    }

    pub fn handle(&mut self, event: InputEvent) {
        if let Err(err) = self.handle_inner(event) {
            log::warn!("harmony input: {err}");
        }
    }

    fn handle_inner(&mut self, event: InputEvent) -> Result<()> {
        match event {
            InputEvent::Touch {
                action,
                x,
                y,
                width,
                height,
                ..
            } => {
                self.width = width;
                self.height = height;
                let (x, y) = self.map_to_screen(x, y, width, height);
                self.last_x = x;
                self.last_y = y;
                let api = match action {
                    ACTION_DOWN => "touchDown",
                    ACTION_MOVE => "touchMove",
                    ACTION_UP => "touchUp",
                    _ => return Ok(()),
                };
                self.gesture(api, x, y)
            }
            InputEvent::Scroll {
                x,
                y,
                width,
                height,
                v,
                ..
            } => {
                self.width = width;
                self.height = height;
                let (x, y) = self.map_to_screen(x, y, width, height);
                self.last_x = x;
                self.last_y = y;
                if v.abs() < 0.01 {
                    return self.gesture("AxisStop", x, y);
                }
                if v > 0.0 {
                    self.gesture("AxisDown", x, y)?;
                } else {
                    self.gesture("AxisUp", x, y)?;
                }
                self.gesture("AxisStop", x, y)
            }
            InputEvent::Key { action, keycode } => {
                if action == ACTION_DOWN {
                    self.key_click(keycode)
                } else {
                    Ok(())
                }
            }
            InputEvent::KeyClick(keycode) => self.key_click(keycode),
            InputEvent::Text(text) | InputEvent::Paste(text) => self.input_text(&text),
            InputEvent::Back => self.key_click(KEYCODE_BACK),
            InputEvent::Recents => self.recents(),
            InputEvent::ResetVideo | InputEvent::DisplayPower(_) => Ok(()),
        }
    }

    fn gesture(&mut self, api: &str, x: i32, y: i32) -> Result<()> {
        self.gesture_buf.clear();
        let _ = write!(
            &mut self.gesture_buf,
            r#"{{"module":"{}","method":"Gestures","params":{{"api":"{}","args":{{"x":{},"y":{}}}}}}}"#,
            MODULE, api, x, y
        );
        if self.send_raw_gesture().is_ok() {
            return Ok(());
        }
        self.shell_fallback_touch(api, x, y)
    }

    fn key_click(&mut self, android_code: i32) -> Result<()> {
        if android_code == KEYCODE_HOME {
            if self.hypium("Driver.pressHome", json!([])).is_ok() {
                return Ok(());
            }
            return self.shell_key("Home");
        }
        if android_code == KEYCODE_BACK {
            if self.hypium("Driver.pressBack", json!([])).is_ok() {
                return Ok(());
            }
            return self.shell_key("Back");
        }
        if android_code == KEYCODE_POWER {
            return self.shell_key("Power");
        }
        if android_code == KEYCODE_APP_SWITCH {
            return self.recents();
        }
        let harmony = android_to_harmony_keycode(android_code)
            .ok_or_else(|| anyhow!("不支持的按键 {android_code}"))?;
        if self
            .hypium("Driver.triggerKey", json!([harmony]))
            .is_ok()
        {
            return Ok(());
        }
        self.shell_key(&harmony.to_string())
    }

    fn recents(&mut self) -> Result<()> {
        let (width, height) = self.screen_dims();
        let x = (width / 2).max(1);
        let from_y = (height - 8).max(1);
        let to_y = (height * 52 / 100).max(1);
        if self.recents_gesture(x, from_y, to_y).is_ok() {
            return Ok(());
        }
        hdc::shell(
            &self.hdc,
            &self.serial,
            &format!("uinput -T -m {x} {from_y} {x} {to_y} -k 380 280"),
        )?;
        Ok(())
    }

    fn recents_gesture(&mut self, x: i32, from_y: i32, to_y: i32) -> Result<()> {
        self.gesture("touchDown", x, from_y)?;
        let steps = 10;
        for i in 1..=steps {
            let y = from_y + (to_y - from_y) * i / steps;
            self.gesture("touchMove", x, y)?;
            thread::sleep(Duration::from_millis(16));
        }
        thread::sleep(Duration::from_millis(360));
        self.gesture("touchUp", x, to_y)
    }

    fn screen_dims(&self) -> (i32, i32) {
        let width = if self.screen_w > 0 {
            self.screen_w
        } else {
            self.width.max(1)
        };
        let height = if self.screen_h > 0 {
            self.screen_h
        } else {
            self.height.max(1)
        };
        (width as i32, height as i32)
    }

    fn map_to_screen(&self, x: i32, y: i32, frame_w: u16, frame_h: u16) -> (i32, i32) {
        map_frame_to_screen(x, y, frame_w, frame_h, self.screen_w, self.screen_h)
    }

    fn input_text(&mut self, text: &str) -> Result<()> {
        if text.is_empty() {
            return Ok(());
        }
        let point = json!({ "x": self.last_x, "y": self.last_y });
        if self.last_x > 0
            && self
                .hypium("Driver.inputText", json!([point, text]))
                .is_ok()
        {
            return Ok(());
        }
        let escaped = text.replace('\'', "'\\''");
        hdc::shell(
            &self.hdc,
            &self.serial,
            &format!("uitest uiInput text '{escaped}'"),
        )?;
        Ok(())
    }

    fn ensure_driver(&mut self) -> Result<String> {
        if let Some(driver) = &self.driver {
            return Ok(driver.clone());
        }
        let result = self.hypium_raw("Driver.create", None, json!([]))?;
        let driver = match result {
            Value::String(s) => s,
            other => other
                .as_str()
                .map(|s| s.to_string())
                .unwrap_or_else(|| "Driver#0".into()),
        };
        self.driver = Some(driver.clone());
        Ok(driver)
    }

    fn hypium(&mut self, api: &str, args: Value) -> Result<Value> {
        let driver = self.ensure_driver()?;
        let this = if api == "Driver.create" {
            None
        } else {
            Some(driver.as_str())
        };
        self.hypium_raw(api, this, args)
    }

    fn hypium_raw(&mut self, api: &str, this: Option<&str>, args: Value) -> Result<Value> {
        self.drain_pending();
        self.set_read_timeout(HYPIUM_TIMEOUT)?;
        let request_id = format!("{:0>20}", self.next_id);
        self.next_id += 1;
        let request = json!({
            "module": MODULE,
            "method": "callHypiumApi",
            "params": {
                "api": api,
                "this": this,
                "args": args,
                "message_type": "hypium"
            },
            "request_id": request_id,
            "call": "xdevice",
            "client": "127.0.0.1"
        });
        let mut bytes = serde_json::to_vec(&request)?;
        bytes.push(b'\n');
        self.write_all(&bytes)?;
        let response = self.read_response()?;
        if let Some(exception) = response.get("exception") {
            if !exception.is_null() {
                bail!("uitest 异常: {exception}");
            }
        }
        Ok(response.get("result").cloned().unwrap_or(Value::Null))
    }

    fn send_raw_gesture(&mut self) -> Result<()> {
        let stream = self
            .stream
            .as_mut()
            .ok_or_else(|| anyhow!("uitest 未连接"))?;
        stream.write_all(self.gesture_buf.as_bytes())?;
        stream.flush()?;
        self.set_read_timeout(GESTURE_TIMEOUT)?;
        match self.read_response() {
            Ok(_) => Ok(()),
            Err(err) => {
                self.drain_pending();
                Err(err)
            }
        }
    }

    fn set_read_timeout(&mut self, timeout: Duration) -> Result<()> {
        if self.current_timeout == timeout {
            return Ok(());
        }
        let stream = self
            .stream
            .as_mut()
            .ok_or_else(|| anyhow!("uitest 未连接"))?;
        stream.set_read_timeout(Some(timeout))?;
        self.current_timeout = timeout;
        Ok(())
    }

    fn drain_pending(&mut self) {
        self.read_buf.clear();
        let Some(stream) = self.stream.as_mut() else {
            return;
        };
        let prev = self.current_timeout;
        let _ = stream.set_read_timeout(Some(Duration::from_millis(1)));
        let mut chunk = [0u8; 4096];
        loop {
            match stream.read(&mut chunk) {
                Ok(0) => break,
                Ok(_) => {}
                Err(_) => break,
            }
        }
        let _ = stream.set_read_timeout(Some(prev));
    }

    fn write_all(&mut self, bytes: &[u8]) -> Result<()> {
        let stream = self
            .stream
            .as_mut()
            .ok_or_else(|| anyhow!("uitest 未连接"))?;
        stream.write_all(bytes)?;
        stream.flush()?;
        Ok(())
    }

    fn read_response(&mut self) -> Result<Value> {
        if let Some((value, consumed)) = parse_uitest_payload_with_len(&self.read_buf) {
            self.read_buf.drain(..consumed);
            return Ok(value);
        }
        let mut chunk = [0u8; 4096];
        loop {
            let stream = self
                .stream
                .as_mut()
                .ok_or_else(|| anyhow!("uitest 未连接"))?;
            match stream.read(&mut chunk) {
                Ok(0) => bail!("uitest 连接已断开"),
                Ok(n) => self.read_buf.extend_from_slice(&chunk[..n]),
                Err(err)
                    if err.kind() == std::io::ErrorKind::WouldBlock
                        || err.kind() == std::io::ErrorKind::TimedOut =>
                {
                    if self.read_buf.is_empty() {
                        bail!("读取 uitest 响应超时");
                    }
                    break;
                }
                Err(err) => return Err(err.into()),
            }
            if let Some((value, consumed)) = parse_uitest_payload_with_len(&self.read_buf) {
                self.read_buf.drain(..consumed);
                return Ok(value);
            }
            if self.read_buf.len() > 1_000_000 {
                self.read_buf.clear();
                bail!("uitest 响应过大");
            }
        }
        if let Some((value, consumed)) = parse_uitest_payload_with_len(&self.read_buf) {
            self.read_buf.drain(..consumed);
            Ok(value)
        } else {
            self.read_buf.clear();
            Err(anyhow!("无法解析 uitest 响应"))
        }
    }

    fn shell_fallback_touch(&mut self, api: &str, x: i32, y: i32) -> Result<()> {
        match api {
            "touchDown" => {
                self.fallback_touch = true;
                hdc::shell(
                    &self.hdc,
                    &self.serial,
                    &format!("uinput -T -d {x} {y}"),
                )?;
            }
            "touchMove" if self.fallback_touch => {}
            "touchUp" => {
                self.fallback_touch = false;
                hdc::shell(
                    &self.hdc,
                    &self.serial,
                    &format!("uinput -T -u {x} {y}"),
                )?;
            }
            _ => {}
        }
        Ok(())
    }

    fn shell_key(&self, key: &str) -> Result<()> {
        hdc::shell(
            &self.hdc,
            &self.serial,
            &format!("uitest uiInput keyEvent {key}"),
        )?;
        Ok(())
    }
}

pub fn map_frame_to_screen(
    x: i32,
    y: i32,
    frame_w: u16,
    frame_h: u16,
    screen_w: u16,
    screen_h: u16,
) -> (i32, i32) {
    let frame_w = frame_w.max(1) as i32;
    let frame_h = frame_h.max(1) as i32;
    let (screen_w, screen_h) = oriented_screen(frame_w, frame_h, screen_w, screen_h);
    let sx = ((x as i64 * screen_w as i64) / frame_w as i64) as i32;
    let sy = ((y as i64 * screen_h as i64) / frame_h as i64) as i32;
    (
        sx.clamp(0, screen_w.saturating_sub(1)),
        sy.clamp(0, screen_h.saturating_sub(1)),
    )
}

fn oriented_screen(frame_w: i32, frame_h: i32, screen_w: u16, screen_h: u16) -> (i32, i32) {
    if screen_w == 0 || screen_h == 0 {
        return (frame_w, frame_h);
    }
    let screen_w = screen_w as i32;
    let screen_h = screen_h as i32;
    if (frame_w > frame_h) == (screen_w > screen_h) {
        (screen_w, screen_h)
    } else {
        (screen_h, screen_w)
    }
}

#[cfg(test)]
pub fn parse_uitest_payload(buf: &[u8]) -> Option<Value> {
    parse_uitest_payload_with_len(buf).map(|(v, _)| v)
}

fn parse_uitest_payload_with_len(buf: &[u8]) -> Option<(Value, usize)> {
    let text = std::str::from_utf8(buf).ok()?;
    let json_start = text.find('{')?;
    let json = first_json_object(&text[json_start..])?;
    let value = serde_json::from_str(json).ok()?;
    let mut consumed = json_start + json.len();
    if let Some(after) = text.get(consumed..) {
        if after.starts_with(TAIL) {
            consumed += TAIL.len();
        }
    }
    Some((value, consumed))
}

fn first_json_object(text: &str) -> Option<&str> {
    let bytes = text.as_bytes();
    let mut depth = 0i32;
    let mut in_string = false;
    let mut escape = false;
    for (i, &b) in bytes.iter().enumerate() {
        if in_string {
            if escape {
                escape = false;
            } else if b == b'\\' {
                escape = true;
            } else if b == b'"' {
                in_string = false;
            }
            continue;
        }
        match b {
            b'"' => in_string = true,
            b'{' => depth += 1,
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    return Some(&text[..=i]);
                }
            }
            _ => {}
        }
    }
    None
}

pub fn android_to_harmony_keycode(code: i32) -> Option<i32> {
    Some(match code {
        KEYCODE_HOME => 1,
        KEYCODE_BACK => 2,
        KEYCODE_VOLUME_UP => 16,
        KEYCODE_VOLUME_DOWN => 17,
        KEYCODE_POWER => 18,
        7..=16 => 2000 + (code - 7),
        29..=54 => 2017 + (code - 29),
        KEYCODE_DPAD_UP => 2012,
        KEYCODE_DPAD_DOWN => 2013,
        KEYCODE_DPAD_LEFT => 2014,
        KEYCODE_DPAD_RIGHT => 2015,
        KEYCODE_TAB => 2049,
        KEYCODE_SPACE => 2050,
        KEYCODE_ENTER => 2054,
        KEYCODE_DEL => 2055,
        KEYCODE_ESCAPE => 2070,
        KEYCODE_FORWARD_DEL => 2071,
        KEYCODE_MOVE_HOME => 2081,
        KEYCODE_MOVE_END => 2082,
        55 => 2043,
        56 => 2044,
        68 => 2056,
        69 => 2057,
        70 => 2058,
        71 => 2059,
        72 => 2060,
        73 => 2061,
        74 => 2062,
        75 => 2063,
        76 => 2064,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_android_home_and_letters() {
        assert_eq!(android_to_harmony_keycode(KEYCODE_HOME), Some(1));
        assert_eq!(android_to_harmony_keycode(29), Some(2017));
        assert_eq!(android_to_harmony_keycode(KEYCODE_VOLUME_UP), Some(16));
    }

    #[test]
    fn parses_framed_and_plain_json() {
        let framed = format!("{HEAD}{{\"result\":\"Driver#0\"}}{TAIL}");
        assert_eq!(
            parse_uitest_payload(framed.as_bytes()).unwrap()["result"],
            "Driver#0"
        );
        assert_eq!(
            parse_uitest_payload(br#"{"result":1}"#).unwrap()["result"],
            1
        );
        assert_eq!(
            parse_uitest_payload(br#"{"result":null}{"result":2}"#).unwrap()["result"],
            Value::Null
        );
    }

    #[test]
    fn parses_concatenated_responses_incrementally() {
        let mut buf = format!(
            "{HEAD}{{\"result\":1}}{TAIL}{HEAD}{{\"result\":2}}{TAIL}"
        )
        .into_bytes();
        let (v1, n1) = parse_uitest_payload_with_len(&buf).unwrap();
        assert_eq!(v1["result"], 1);
        buf.drain(..n1);
        let (v2, n2) = parse_uitest_payload_with_len(&buf).unwrap();
        assert_eq!(v2["result"], 2);
        buf.drain(..n2);
        assert!(buf.is_empty());
    }

    #[test]
    fn maps_scaled_frame_coords_to_physical_screen() {
        assert_eq!(
            map_frame_to_screen(320, 708, 640, 1416, 1280, 2832),
            (640, 1416)
        );
        assert_eq!(
            map_frame_to_screen(100, 200, 1280, 2832, 1280, 2832),
            (100, 200)
        );
    }
}
