use crate::control::*;

pub fn android_keycode(key: &str) -> Option<i32> {
    Some(match key {
        "a" => 29,
        "b" => 30,
        "c" => 31,
        "d" => 32,
        "e" => 33,
        "f" => 34,
        "g" => 35,
        "h" => 36,
        "i" => 37,
        "j" => 38,
        "k" => 39,
        "l" => 40,
        "m" => 41,
        "n" => 42,
        "o" => 43,
        "p" => 44,
        "q" => 45,
        "r" => 46,
        "s" => 47,
        "t" => 48,
        "u" => 49,
        "v" => 50,
        "w" => 51,
        "x" => 52,
        "y" => 53,
        "z" => 54,
        "0" => 7,
        "1" => 8,
        "2" => 9,
        "3" => 10,
        "4" => 11,
        "5" => 12,
        "6" => 13,
        "7" => 14,
        "8" => 15,
        "9" => 16,
        "enter" => KEYCODE_ENTER,
        "escape" => KEYCODE_ESCAPE,
        "backspace" => KEYCODE_DEL,
        "delete" => KEYCODE_FORWARD_DEL,
        "tab" => KEYCODE_TAB,
        "space" => KEYCODE_SPACE,
        "up" => KEYCODE_DPAD_UP,
        "down" => KEYCODE_DPAD_DOWN,
        "left" => KEYCODE_DPAD_LEFT,
        "right" => KEYCODE_DPAD_RIGHT,
        "home" => KEYCODE_MOVE_HOME,
        "end" => KEYCODE_MOVE_END,
        "," => 55,
        "." => 56,
        "/" => 76,
        ";" => 74,
        "'" => 75,
        "[" => 71,
        "]" => 72,
        "\\" => 73,
        "-" => 69,
        "=" => 70,
        "`" => 68,
        _ => return None,
    })
}

pub fn is_system_key(key: &str, platform: bool, control: bool) -> bool {
    if platform && matches!(key, "tab" | "space" | "q" | "c" | "v" | "x") {
        return true;
    }
    if control && key == "space" {
        return true;
    }
    matches!(
        key,
        "fn" | "function" | "volumeup" | "volumedown" | "mute" | "brightnessup" | "brightnessdown"
    )
}
