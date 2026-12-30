use anyhow::Result;

pub const TYPE_INJECT_KEYCODE: u8 = 0;
pub const TYPE_INJECT_TEXT: u8 = 1;
pub const TYPE_INJECT_TOUCH: u8 = 2;
pub const TYPE_INJECT_SCROLL: u8 = 3;
pub const TYPE_BACK_OR_SCREEN_ON: u8 = 4;
pub const TYPE_SET_CLIPBOARD: u8 = 9;
pub const TYPE_SET_DISPLAY_POWER: u8 = 10;
pub const TYPE_RESET_VIDEO: u8 = 17;

pub const ACTION_DOWN: u8 = 0;
pub const ACTION_UP: u8 = 1;
pub const ACTION_MOVE: u8 = 2;

pub const KEYCODE_HOME: i32 = 3;
pub const KEYCODE_BACK: i32 = 4;
pub const KEYCODE_DPAD_UP: i32 = 19;
pub const KEYCODE_DPAD_DOWN: i32 = 20;
pub const KEYCODE_DPAD_LEFT: i32 = 21;
pub const KEYCODE_DPAD_RIGHT: i32 = 22;
pub const KEYCODE_VOLUME_UP: i32 = 24;
pub const KEYCODE_VOLUME_DOWN: i32 = 25;
pub const KEYCODE_POWER: i32 = 26;
pub const KEYCODE_TAB: i32 = 61;
pub const KEYCODE_SPACE: i32 = 62;
pub const KEYCODE_ENTER: i32 = 66;
pub const KEYCODE_DEL: i32 = 67;
pub const KEYCODE_FORWARD_DEL: i32 = 112;
pub const KEYCODE_ESCAPE: i32 = 111;
pub const KEYCODE_APP_SWITCH: i32 = 187;
pub const KEYCODE_MOVE_HOME: i32 = 122;
pub const KEYCODE_MOVE_END: i32 = 123;

pub const POINTER_ID_MOUSE: u64 = u64::MAX;
pub const BUTTON_PRIMARY: i32 = 1;

fn push_u16(buf: &mut Vec<u8>, v: u16) {
    buf.extend_from_slice(&v.to_be_bytes());
}
fn push_u32(buf: &mut Vec<u8>, v: u32) {
    buf.extend_from_slice(&v.to_be_bytes());
}
fn push_i32(buf: &mut Vec<u8>, v: i32) {
    buf.extend_from_slice(&v.to_be_bytes());
}
fn push_u64(buf: &mut Vec<u8>, v: u64) {
    buf.extend_from_slice(&v.to_be_bytes());
}
fn push_i64(buf: &mut Vec<u8>, v: i64) {
    buf.extend_from_slice(&v.to_be_bytes());
}

fn float_to_u16fp(v: f32) -> u16 {
    let v = v.clamp(0.0, 1.0);
    (v * 65535.0).round() as u16
}

fn float_to_i16fp(v: f32) -> i16 {
    let v = (v / 16.0).clamp(-1.0, 1.0);
    (v * 32767.0).round() as i16
}

pub fn inject_keycode(action: u8, keycode: i32, repeat: i32, metastate: i32) -> Vec<u8> {
    let mut buf = Vec::with_capacity(14);
    buf.push(TYPE_INJECT_KEYCODE);
    buf.push(action);
    push_i32(&mut buf, keycode);
    push_i32(&mut buf, repeat);
    push_i32(&mut buf, metastate);
    buf
}

pub fn inject_text(text: &str) -> Vec<u8> {
    let bytes = text.as_bytes();
    let mut buf = Vec::with_capacity(5 + bytes.len());
    buf.push(TYPE_INJECT_TEXT);
    push_u32(&mut buf, bytes.len() as u32);
    buf.extend_from_slice(bytes);
    buf
}

pub fn inject_touch(
    action: u8,
    x: i32,
    y: i32,
    screen_w: u16,
    screen_h: u16,
    pressure: f32,
    buttons: i32,
) -> Vec<u8> {
    let mut buf = Vec::with_capacity(32);
    buf.push(TYPE_INJECT_TOUCH);
    buf.push(action);
    push_u64(&mut buf, POINTER_ID_MOUSE);
    push_i32(&mut buf, x);
    push_i32(&mut buf, y);
    push_u16(&mut buf, screen_w);
    push_u16(&mut buf, screen_h);
    push_u16(&mut buf, float_to_u16fp(pressure));
    push_i32(
        &mut buf,
        if action == ACTION_DOWN {
            BUTTON_PRIMARY
        } else {
            0
        },
    );
    push_i32(&mut buf, buttons);
    buf
}

pub fn inject_scroll(x: i32, y: i32, screen_w: u16, screen_h: u16, h: f32, v: f32) -> Vec<u8> {
    let mut buf = Vec::with_capacity(21);
    buf.push(TYPE_INJECT_SCROLL);
    push_i32(&mut buf, x);
    push_i32(&mut buf, y);
    push_u16(&mut buf, screen_w);
    push_u16(&mut buf, screen_h);
    buf.extend_from_slice(&float_to_i16fp(h).to_be_bytes());
    buf.extend_from_slice(&float_to_i16fp(v).to_be_bytes());
    push_i32(&mut buf, 0);
    buf
}

pub fn back_or_screen_on(action: u8) -> Vec<u8> {
    vec![TYPE_BACK_OR_SCREEN_ON, action]
}

pub fn set_clipboard(sequence: u64, paste: bool, text: &str) -> Vec<u8> {
    let bytes = text.as_bytes();
    let mut buf = Vec::with_capacity(14 + bytes.len());
    buf.push(TYPE_SET_CLIPBOARD);
    push_u64(&mut buf, sequence);
    buf.push(if paste { 1 } else { 0 });
    push_u32(&mut buf, bytes.len() as u32);
    buf.extend_from_slice(bytes);
    buf
}

pub fn set_display_power(on: bool) -> Vec<u8> {
    vec![TYPE_SET_DISPLAY_POWER, if on { 1 } else { 0 }]
}

pub fn reset_video() -> Vec<u8> {
    vec![TYPE_RESET_VIDEO]
}

pub fn key_click(keycode: i32) -> Vec<Vec<u8>> {
    vec![
        inject_keycode(ACTION_DOWN, keycode, 0, 0),
        inject_keycode(ACTION_UP, keycode, 0, 0),
    ]
}

pub fn drain_device_message(reader: &mut impl std::io::Read) -> Result<bool> {
    let mut ty = [0u8; 1];
    match reader.read_exact(&mut ty) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(false),
        Err(e) => return Err(e.into()),
    }
    match ty[0] {
        0 => {
            let mut lenb = [0u8; 4];
            reader.read_exact(&mut lenb)?;
            let len = u32::from_be_bytes(lenb) as usize;
            let mut skip = vec![0u8; len];
            reader.read_exact(&mut skip)?;
        }
        1 => {
            let mut seq = [0u8; 8];
            reader.read_exact(&mut seq)?;
        }
        2 => {
            let mut hdr = [0u8; 4];
            reader.read_exact(&mut hdr)?;
            let len = u16::from_be_bytes([hdr[2], hdr[3]]) as usize;
            let mut skip = vec![0u8; len];
            reader.read_exact(&mut skip)?;
        }
        other => {
            log::warn!("unknown device message {other}");
            return Ok(false);
        }
    }
    Ok(true)
}

#[allow(dead_code)]
fn _keep_i64() {
    let mut b = Vec::new();
    push_i64(&mut b, 0);
}
