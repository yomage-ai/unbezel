//! Pure-Rust bidirectional macOS `CGKeyCode` (ANSI `HIToolbox`) <-> canonical [`KeyCode`] tables.

use unbezel_proto::KeyCode;

/// Canonical USB HID Usage Page `0x07` codes carried inside `KeyCode::Unknown(0x0007_00xx)` so
/// punctuation and numpad keys roundtrip cross-platform without altering `KeyCode` wire tags.
const HID_MINUS: u32 = 0x0007_002D;
const HID_EQUAL: u32 = 0x0007_002E;
const HID_BRACKET_LEFT: u32 = 0x0007_002F;
const HID_BRACKET_RIGHT: u32 = 0x0007_0030;
const HID_BACKSLASH: u32 = 0x0007_0031;
const HID_SEMICOLON: u32 = 0x0007_0033;
const HID_QUOTE: u32 = 0x0007_0034;
const HID_GRAVE: u32 = 0x0007_0035;
const HID_COMMA: u32 = 0x0007_0036;
const HID_PERIOD: u32 = 0x0007_0037;
const HID_SLASH: u32 = 0x0007_0038;
const HID_NUM_LOCK: u32 = 0x0007_0053;
const HID_KP_DIVIDE: u32 = 0x0007_0054;
const HID_KP_MULTIPLY: u32 = 0x0007_0055;
const HID_KP_MINUS: u32 = 0x0007_0056;
const HID_KP_PLUS: u32 = 0x0007_0057;
const HID_KP_ENTER: u32 = 0x0007_0058;
const HID_KP_1: u32 = 0x0007_0059;
const HID_KP_2: u32 = 0x0007_005A;
const HID_KP_3: u32 = 0x0007_005B;
const HID_KP_4: u32 = 0x0007_005C;
const HID_KP_5: u32 = 0x0007_005D;
const HID_KP_6: u32 = 0x0007_005E;
const HID_KP_7: u32 = 0x0007_005F;
const HID_KP_8: u32 = 0x0007_0060;
const HID_KP_9: u32 = 0x0007_0061;
const HID_KP_0: u32 = 0x0007_0062;
const HID_KP_DECIMAL: u32 = 0x0007_0063;

/// Maps a macOS `CGKeyCode` to canonical [`KeyCode`].
#[allow(clippy::too_many_lines)]
pub const fn mac_cgkeycode_to_keycode(kc: u16) -> KeyCode {
    match kc {
        0x00 => KeyCode::KeyA,
        0x01 => KeyCode::KeyS,
        0x02 => KeyCode::KeyD,
        0x03 => KeyCode::KeyF,
        0x04 => KeyCode::KeyH,
        0x05 => KeyCode::KeyG,
        0x06 => KeyCode::KeyZ,
        0x07 => KeyCode::KeyX,
        0x08 => KeyCode::KeyC,
        0x09 => KeyCode::KeyV,
        0x0B => KeyCode::KeyB,
        0x0C => KeyCode::KeyQ,
        0x0D => KeyCode::KeyW,
        0x0E => KeyCode::KeyE,
        0x0F => KeyCode::KeyR,
        0x10 => KeyCode::KeyY,
        0x11 => KeyCode::KeyT,
        0x12 => KeyCode::Digit1,
        0x13 => KeyCode::Digit2,
        0x14 => KeyCode::Digit3,
        0x15 => KeyCode::Digit4,
        0x16 => KeyCode::Digit6,
        0x17 => KeyCode::Digit5,
        0x18 => KeyCode::Unknown(HID_EQUAL),
        0x19 => KeyCode::Digit9,
        0x1A => KeyCode::Digit7,
        0x1B => KeyCode::Unknown(HID_MINUS),
        0x1C => KeyCode::Digit8,
        0x1D => KeyCode::Digit0,
        0x1E => KeyCode::Unknown(HID_BRACKET_RIGHT),
        0x1F => KeyCode::KeyO,
        0x20 => KeyCode::KeyU,
        0x21 => KeyCode::Unknown(HID_BRACKET_LEFT),
        0x22 => KeyCode::KeyI,
        0x23 => KeyCode::KeyP,
        0x24 => KeyCode::Enter,
        0x25 => KeyCode::KeyL,
        0x26 => KeyCode::KeyJ,
        0x27 => KeyCode::Unknown(HID_QUOTE),
        0x28 => KeyCode::KeyK,
        0x29 => KeyCode::Unknown(HID_SEMICOLON),
        0x2A => KeyCode::Unknown(HID_BACKSLASH),
        0x2B => KeyCode::Unknown(HID_COMMA),
        0x2C => KeyCode::Unknown(HID_SLASH),
        0x2D => KeyCode::KeyN,
        0x2E => KeyCode::KeyM,
        0x2F => KeyCode::Unknown(HID_PERIOD),
        0x30 => KeyCode::Tab,
        0x31 => KeyCode::Space,
        0x32 => KeyCode::Unknown(HID_GRAVE),
        0x33 => KeyCode::Backspace,
        0x35 => KeyCode::Escape,
        0x36 => KeyCode::MetaRight,
        0x37 => KeyCode::MetaLeft,
        0x38 => KeyCode::ShiftLeft,
        0x39 => KeyCode::CapsLock,
        0x3A => KeyCode::AltLeft,
        0x3B => KeyCode::ControlLeft,
        0x3C => KeyCode::ShiftRight,
        0x3D => KeyCode::AltRight,
        0x3E => KeyCode::ControlRight,
        0x41 => KeyCode::Unknown(HID_KP_DECIMAL),
        0x43 => KeyCode::Unknown(HID_KP_MULTIPLY),
        0x45 => KeyCode::Unknown(HID_KP_PLUS),
        0x47 => KeyCode::Unknown(HID_NUM_LOCK),
        0x4B => KeyCode::Unknown(HID_KP_DIVIDE),
        0x4C => KeyCode::Unknown(HID_KP_ENTER),
        0x4E => KeyCode::Unknown(HID_KP_MINUS),
        0x52 => KeyCode::Unknown(HID_KP_0),
        0x53 => KeyCode::Unknown(HID_KP_1),
        0x54 => KeyCode::Unknown(HID_KP_2),
        0x55 => KeyCode::Unknown(HID_KP_3),
        0x56 => KeyCode::Unknown(HID_KP_4),
        0x57 => KeyCode::Unknown(HID_KP_5),
        0x58 => KeyCode::Unknown(HID_KP_6),
        0x59 => KeyCode::Unknown(HID_KP_7),
        0x5B => KeyCode::Unknown(HID_KP_8),
        0x5C => KeyCode::Unknown(HID_KP_9),
        0x60 => KeyCode::F5,
        0x61 => KeyCode::F6,
        0x62 => KeyCode::F7,
        0x63 => KeyCode::F3,
        0x64 => KeyCode::F8,
        0x65 => KeyCode::F9,
        0x67 => KeyCode::F11,
        0x6D => KeyCode::F10,
        0x6F => KeyCode::F12,
        0x72 => KeyCode::Insert,
        0x73 => KeyCode::Home,
        0x74 => KeyCode::PageUp,
        0x75 => KeyCode::Delete,
        0x76 => KeyCode::F4,
        0x77 => KeyCode::End,
        0x78 => KeyCode::F2,
        0x79 => KeyCode::PageDown,
        0x7A => KeyCode::F1,
        0x7B => KeyCode::ArrowLeft,
        0x7C => KeyCode::ArrowRight,
        0x7D => KeyCode::ArrowDown,
        0x7E => KeyCode::ArrowUp,
        other => KeyCode::Unknown(other as u32),
    }
}

/// Maps a canonical [`KeyCode`] to macOS `CGKeyCode`.
#[allow(clippy::too_many_lines)]
pub const fn keycode_to_mac_cgkeycode(code: KeyCode) -> Option<u16> {
    let kc = match code {
        KeyCode::KeyA => 0x00,
        KeyCode::KeyS => 0x01,
        KeyCode::KeyD => 0x02,
        KeyCode::KeyF => 0x03,
        KeyCode::KeyH => 0x04,
        KeyCode::KeyG => 0x05,
        KeyCode::KeyZ => 0x06,
        KeyCode::KeyX => 0x07,
        KeyCode::KeyC => 0x08,
        KeyCode::KeyV => 0x09,
        KeyCode::KeyB => 0x0B,
        KeyCode::KeyQ => 0x0C,
        KeyCode::KeyW => 0x0D,
        KeyCode::KeyE => 0x0E,
        KeyCode::KeyR => 0x0F,
        KeyCode::KeyY => 0x10,
        KeyCode::KeyT => 0x11,
        KeyCode::Digit1 => 0x12,
        KeyCode::Digit2 => 0x13,
        KeyCode::Digit3 => 0x14,
        KeyCode::Digit4 => 0x15,
        KeyCode::Digit6 => 0x16,
        KeyCode::Digit5 => 0x17,
        KeyCode::Digit9 => 0x19,
        KeyCode::Digit7 => 0x1A,
        KeyCode::Digit8 => 0x1C,
        KeyCode::Digit0 => 0x1D,
        KeyCode::KeyO => 0x1F,
        KeyCode::KeyU => 0x20,
        KeyCode::KeyI => 0x22,
        KeyCode::KeyP => 0x23,
        KeyCode::Enter => 0x24,
        KeyCode::KeyL => 0x25,
        KeyCode::KeyJ => 0x26,
        KeyCode::KeyK => 0x28,
        KeyCode::KeyN => 0x2D,
        KeyCode::KeyM => 0x2E,
        KeyCode::Tab => 0x30,
        KeyCode::Space => 0x31,
        KeyCode::Backspace => 0x33,
        KeyCode::Escape => 0x35,
        KeyCode::MetaRight => 0x36,
        KeyCode::MetaLeft => 0x37,
        KeyCode::ShiftLeft => 0x38,
        KeyCode::CapsLock => 0x39,
        KeyCode::AltLeft => 0x3A,
        KeyCode::ControlLeft => 0x3B,
        KeyCode::ShiftRight => 0x3C,
        KeyCode::AltRight => 0x3D,
        KeyCode::ControlRight => 0x3E,
        KeyCode::F5 => 0x60,
        KeyCode::F6 => 0x61,
        KeyCode::F7 => 0x62,
        KeyCode::F3 => 0x63,
        KeyCode::F8 => 0x64,
        KeyCode::F9 => 0x65,
        KeyCode::F11 => 0x67,
        KeyCode::F10 => 0x6D,
        KeyCode::F12 => 0x6F,
        KeyCode::Insert => 0x72,
        KeyCode::Home => 0x73,
        KeyCode::PageUp => 0x74,
        KeyCode::Delete => 0x75,
        KeyCode::F4 => 0x76,
        KeyCode::End => 0x77,
        KeyCode::F2 => 0x78,
        KeyCode::PageDown => 0x79,
        KeyCode::F1 => 0x7A,
        KeyCode::ArrowLeft => 0x7B,
        KeyCode::ArrowRight => 0x7C,
        KeyCode::ArrowDown => 0x7D,
        KeyCode::ArrowUp => 0x7E,
        KeyCode::Unknown(HID_EQUAL) => 0x18,
        KeyCode::Unknown(HID_MINUS) => 0x1B,
        KeyCode::Unknown(HID_BRACKET_RIGHT) => 0x1E,
        KeyCode::Unknown(HID_BRACKET_LEFT) => 0x21,
        KeyCode::Unknown(HID_QUOTE) => 0x27,
        KeyCode::Unknown(HID_SEMICOLON) => 0x29,
        KeyCode::Unknown(HID_BACKSLASH) => 0x2A,
        KeyCode::Unknown(HID_COMMA) => 0x2B,
        KeyCode::Unknown(HID_SLASH) => 0x2C,
        KeyCode::Unknown(HID_PERIOD) => 0x2F,
        KeyCode::Unknown(HID_GRAVE) => 0x32,
        KeyCode::Unknown(HID_KP_DECIMAL) => 0x41,
        KeyCode::Unknown(HID_KP_MULTIPLY) => 0x43,
        KeyCode::Unknown(HID_KP_PLUS) => 0x45,
        KeyCode::Unknown(HID_NUM_LOCK) => 0x47,
        KeyCode::Unknown(HID_KP_DIVIDE) => 0x4B,
        KeyCode::Unknown(HID_KP_ENTER) => 0x4C,
        KeyCode::Unknown(HID_KP_MINUS) => 0x4E,
        KeyCode::Unknown(HID_KP_0) => 0x52,
        KeyCode::Unknown(HID_KP_1) => 0x53,
        KeyCode::Unknown(HID_KP_2) => 0x54,
        KeyCode::Unknown(HID_KP_3) => 0x55,
        KeyCode::Unknown(HID_KP_4) => 0x56,
        KeyCode::Unknown(HID_KP_5) => 0x57,
        KeyCode::Unknown(HID_KP_6) => 0x58,
        KeyCode::Unknown(HID_KP_7) => 0x59,
        KeyCode::Unknown(HID_KP_8) => 0x5B,
        KeyCode::Unknown(HID_KP_9) => 0x5C,
        KeyCode::ScrollLock | KeyCode::Unknown(_) => return None,
    };
    Some(kc)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mac_cgkeycode_roundtrips_all_core_keys() {
        let keys = [
            KeyCode::ControlLeft,
            KeyCode::ControlRight,
            KeyCode::MetaLeft,
            KeyCode::MetaRight,
            KeyCode::AltLeft,
            KeyCode::AltRight,
            KeyCode::ShiftLeft,
            KeyCode::ShiftRight,
            KeyCode::KeyA,
            KeyCode::KeyC,
            KeyCode::KeyV,
            KeyCode::KeyZ,
            KeyCode::Digit0,
            KeyCode::Digit9,
            KeyCode::Escape,
            KeyCode::Enter,
            KeyCode::Tab,
            KeyCode::Backspace,
            KeyCode::Space,
            KeyCode::ArrowUp,
            KeyCode::ArrowDown,
            KeyCode::ArrowLeft,
            KeyCode::ArrowRight,
            KeyCode::F1,
            KeyCode::F12,
            KeyCode::Unknown(HID_MINUS),
            KeyCode::Unknown(HID_EQUAL),
            KeyCode::Unknown(HID_BRACKET_LEFT),
            KeyCode::Unknown(HID_BRACKET_RIGHT),
            KeyCode::Unknown(HID_BACKSLASH),
            KeyCode::Unknown(HID_SEMICOLON),
            KeyCode::Unknown(HID_QUOTE),
            KeyCode::Unknown(HID_GRAVE),
            KeyCode::Unknown(HID_COMMA),
            KeyCode::Unknown(HID_PERIOD),
            KeyCode::Unknown(HID_SLASH),
            KeyCode::Unknown(HID_NUM_LOCK),
            KeyCode::Unknown(HID_KP_DIVIDE),
            KeyCode::Unknown(HID_KP_MULTIPLY),
            KeyCode::Unknown(HID_KP_MINUS),
            KeyCode::Unknown(HID_KP_PLUS),
            KeyCode::Unknown(HID_KP_ENTER),
            KeyCode::Unknown(HID_KP_0),
            KeyCode::Unknown(HID_KP_1),
            KeyCode::Unknown(HID_KP_9),
            KeyCode::Unknown(HID_KP_DECIMAL),
        ];
        for key in keys {
            let kc = keycode_to_mac_cgkeycode(key).expect("mapped");
            assert_eq!(mac_cgkeycode_to_keycode(kc), key, "failed roundtrip for {key:?}");
        }
    }
}
