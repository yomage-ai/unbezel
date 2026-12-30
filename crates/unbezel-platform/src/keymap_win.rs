//! Pure-Rust bidirectional Windows Virtual-Key (`VK_*`) <-> canonical [`KeyCode`] tables.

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

/// Maps a Windows virtual-key code and extended-key flag to canonical [`KeyCode`].
#[allow(clippy::too_many_lines)]
pub const fn win_vk_to_keycode(vk: u16, extended: bool) -> KeyCode {
    match vk {
        0x08 => KeyCode::Backspace,
        0x09 => KeyCode::Tab,
        0x0D => {
            if extended {
                KeyCode::Unknown(HID_KP_ENTER)
            } else {
                KeyCode::Enter
            }
        }
        0x14 => KeyCode::CapsLock,
        0x1B => KeyCode::Escape,
        0x20 => KeyCode::Space,
        0x21 => KeyCode::PageUp,
        0x22 => KeyCode::PageDown,
        0x23 => KeyCode::End,
        0x24 => KeyCode::Home,
        0x25 => KeyCode::ArrowLeft,
        0x26 => KeyCode::ArrowUp,
        0x27 => KeyCode::ArrowRight,
        0x28 => KeyCode::ArrowDown,
        0x2D => KeyCode::Insert,
        0x2E => KeyCode::Delete,

        0x30 => KeyCode::Digit0,
        0x31 => KeyCode::Digit1,
        0x32 => KeyCode::Digit2,
        0x33 => KeyCode::Digit3,
        0x34 => KeyCode::Digit4,
        0x35 => KeyCode::Digit5,
        0x36 => KeyCode::Digit6,
        0x37 => KeyCode::Digit7,
        0x38 => KeyCode::Digit8,
        0x39 => KeyCode::Digit9,

        0x41 => KeyCode::KeyA,
        0x42 => KeyCode::KeyB,
        0x43 => KeyCode::KeyC,
        0x44 => KeyCode::KeyD,
        0x45 => KeyCode::KeyE,
        0x46 => KeyCode::KeyF,
        0x47 => KeyCode::KeyG,
        0x48 => KeyCode::KeyH,
        0x49 => KeyCode::KeyI,
        0x4A => KeyCode::KeyJ,
        0x4B => KeyCode::KeyK,
        0x4C => KeyCode::KeyL,
        0x4D => KeyCode::KeyM,
        0x4E => KeyCode::KeyN,
        0x4F => KeyCode::KeyO,
        0x50 => KeyCode::KeyP,
        0x51 => KeyCode::KeyQ,
        0x52 => KeyCode::KeyR,
        0x53 => KeyCode::KeyS,
        0x54 => KeyCode::KeyT,
        0x55 => KeyCode::KeyU,
        0x56 => KeyCode::KeyV,
        0x57 => KeyCode::KeyW,
        0x58 => KeyCode::KeyX,
        0x59 => KeyCode::KeyY,
        0x5A => KeyCode::KeyZ,

        0x5B => KeyCode::MetaLeft,
        0x5C => KeyCode::MetaRight,

        0x60 => KeyCode::Unknown(HID_KP_0),
        0x61 => KeyCode::Unknown(HID_KP_1),
        0x62 => KeyCode::Unknown(HID_KP_2),
        0x63 => KeyCode::Unknown(HID_KP_3),
        0x64 => KeyCode::Unknown(HID_KP_4),
        0x65 => KeyCode::Unknown(HID_KP_5),
        0x66 => KeyCode::Unknown(HID_KP_6),
        0x67 => KeyCode::Unknown(HID_KP_7),
        0x68 => KeyCode::Unknown(HID_KP_8),
        0x69 => KeyCode::Unknown(HID_KP_9),
        0x6A => KeyCode::Unknown(HID_KP_MULTIPLY),
        0x6B => KeyCode::Unknown(HID_KP_PLUS),
        0x6D => KeyCode::Unknown(HID_KP_MINUS),
        0x6E => KeyCode::Unknown(HID_KP_DECIMAL),
        0x6F => KeyCode::Unknown(HID_KP_DIVIDE),

        0x70 => KeyCode::F1,
        0x71 => KeyCode::F2,
        0x72 => KeyCode::F3,
        0x73 => KeyCode::F4,
        0x74 => KeyCode::F5,
        0x75 => KeyCode::F6,
        0x76 => KeyCode::F7,
        0x77 => KeyCode::F8,
        0x78 => KeyCode::F9,
        0x79 => KeyCode::F10,
        0x7A => KeyCode::F11,
        0x7B => KeyCode::F12,

        0x90 => KeyCode::Unknown(HID_NUM_LOCK),
        0x91 => KeyCode::ScrollLock,
        0xA0 => KeyCode::ShiftLeft,
        0xA1 => KeyCode::ShiftRight,
        0xA2 => KeyCode::ControlLeft,
        0xA3 => KeyCode::ControlRight,
        0xA4 => KeyCode::AltLeft,
        0xA5 => KeyCode::AltRight,
        0xBA => KeyCode::Unknown(HID_SEMICOLON),
        0xBB => KeyCode::Unknown(HID_EQUAL),
        0xBC => KeyCode::Unknown(HID_COMMA),
        0xBD => KeyCode::Unknown(HID_MINUS),
        0xBE => KeyCode::Unknown(HID_PERIOD),
        0xBF => KeyCode::Unknown(HID_SLASH),
        0xC0 => KeyCode::Unknown(HID_GRAVE),
        0xDB => KeyCode::Unknown(HID_BRACKET_LEFT),
        0xDC => KeyCode::Unknown(HID_BACKSLASH),
        0xDD => KeyCode::Unknown(HID_BRACKET_RIGHT),
        0xDE => KeyCode::Unknown(HID_QUOTE),
        0x10 => {
            if extended {
                KeyCode::ShiftRight
            } else {
                KeyCode::ShiftLeft
            }
        }
        0x11 => {
            if extended {
                KeyCode::ControlRight
            } else {
                KeyCode::ControlLeft
            }
        }
        0x12 => {
            if extended {
                KeyCode::AltRight
            } else {
                KeyCode::AltLeft
            }
        }
        other => KeyCode::Unknown(other as u32),
    }
}

/// Maps a canonical [`KeyCode`] to `(VK_*, is_extended)` for Win32 `SendInput`.
#[allow(clippy::too_many_lines)]
pub const fn keycode_to_win_vk(code: KeyCode) -> Option<(u16, bool)> {
    let mapped = match code {
        KeyCode::Backspace => (0x08, false),
        KeyCode::Tab => (0x09, false),
        KeyCode::Enter => (0x0D, false),
        KeyCode::CapsLock => (0x14, false),
        KeyCode::Escape => (0x1B, false),
        KeyCode::Space => (0x20, false),
        KeyCode::PageUp => (0x21, true),
        KeyCode::PageDown => (0x22, true),
        KeyCode::End => (0x23, true),
        KeyCode::Home => (0x24, true),
        KeyCode::ArrowLeft => (0x25, true),
        KeyCode::ArrowUp => (0x26, true),
        KeyCode::ArrowRight => (0x27, true),
        KeyCode::ArrowDown => (0x28, true),
        KeyCode::Insert => (0x2D, true),
        KeyCode::Delete => (0x2E, true),

        KeyCode::Digit0 => (0x30, false),
        KeyCode::Digit1 => (0x31, false),
        KeyCode::Digit2 => (0x32, false),
        KeyCode::Digit3 => (0x33, false),
        KeyCode::Digit4 => (0x34, false),
        KeyCode::Digit5 => (0x35, false),
        KeyCode::Digit6 => (0x36, false),
        KeyCode::Digit7 => (0x37, false),
        KeyCode::Digit8 => (0x38, false),
        KeyCode::Digit9 => (0x39, false),

        KeyCode::KeyA => (0x41, false),
        KeyCode::KeyB => (0x42, false),
        KeyCode::KeyC => (0x43, false),
        KeyCode::KeyD => (0x44, false),
        KeyCode::KeyE => (0x45, false),
        KeyCode::KeyF => (0x46, false),
        KeyCode::KeyG => (0x47, false),
        KeyCode::KeyH => (0x48, false),
        KeyCode::KeyI => (0x49, false),
        KeyCode::KeyJ => (0x4A, false),
        KeyCode::KeyK => (0x4B, false),
        KeyCode::KeyL => (0x4C, false),
        KeyCode::KeyM => (0x4D, false),
        KeyCode::KeyN => (0x4E, false),
        KeyCode::KeyO => (0x4F, false),
        KeyCode::KeyP => (0x50, false),
        KeyCode::KeyQ => (0x51, false),
        KeyCode::KeyR => (0x52, false),
        KeyCode::KeyS => (0x53, false),
        KeyCode::KeyT => (0x54, false),
        KeyCode::KeyU => (0x55, false),
        KeyCode::KeyV => (0x56, false),
        KeyCode::KeyW => (0x57, false),
        KeyCode::KeyX => (0x58, false),
        KeyCode::KeyY => (0x59, false),
        KeyCode::KeyZ => (0x5A, false),

        KeyCode::MetaLeft => (0x5B, true),
        KeyCode::MetaRight => (0x5C, true),

        KeyCode::F1 => (0x70, false),
        KeyCode::F2 => (0x71, false),
        KeyCode::F3 => (0x72, false),
        KeyCode::F4 => (0x73, false),
        KeyCode::F5 => (0x74, false),
        KeyCode::F6 => (0x75, false),
        KeyCode::F7 => (0x76, false),
        KeyCode::F8 => (0x77, false),
        KeyCode::F9 => (0x78, false),
        KeyCode::F10 => (0x79, false),
        KeyCode::F11 => (0x7A, false),
        KeyCode::F12 => (0x7B, false),

        KeyCode::ScrollLock => (0x91, false),
        KeyCode::ShiftLeft => (0xA0, false),
        KeyCode::ShiftRight => (0xA1, true),
        KeyCode::ControlLeft => (0xA2, false),
        KeyCode::ControlRight => (0xA3, true),
        KeyCode::AltLeft => (0xA4, false),
        KeyCode::AltRight => (0xA5, true),
        KeyCode::Unknown(HID_SEMICOLON) => (0xBA, false),
        KeyCode::Unknown(HID_EQUAL) => (0xBB, false),
        KeyCode::Unknown(HID_COMMA) => (0xBC, false),
        KeyCode::Unknown(HID_MINUS) => (0xBD, false),
        KeyCode::Unknown(HID_PERIOD) => (0xBE, false),
        KeyCode::Unknown(HID_SLASH) => (0xBF, false),
        KeyCode::Unknown(HID_GRAVE) => (0xC0, false),
        KeyCode::Unknown(HID_BRACKET_LEFT) => (0xDB, false),
        KeyCode::Unknown(HID_BACKSLASH) => (0xDC, false),
        KeyCode::Unknown(HID_BRACKET_RIGHT) => (0xDD, false),
        KeyCode::Unknown(HID_QUOTE) => (0xDE, false),
        KeyCode::Unknown(HID_NUM_LOCK) => (0x90, true),
        KeyCode::Unknown(HID_KP_DIVIDE) => (0x6F, true),
        KeyCode::Unknown(HID_KP_MULTIPLY) => (0x6A, false),
        KeyCode::Unknown(HID_KP_MINUS) => (0x6D, false),
        KeyCode::Unknown(HID_KP_PLUS) => (0x6B, false),
        KeyCode::Unknown(HID_KP_ENTER) => (0x0D, true),
        KeyCode::Unknown(HID_KP_0) => (0x60, false),
        KeyCode::Unknown(HID_KP_1) => (0x61, false),
        KeyCode::Unknown(HID_KP_2) => (0x62, false),
        KeyCode::Unknown(HID_KP_3) => (0x63, false),
        KeyCode::Unknown(HID_KP_4) => (0x64, false),
        KeyCode::Unknown(HID_KP_5) => (0x65, false),
        KeyCode::Unknown(HID_KP_6) => (0x66, false),
        KeyCode::Unknown(HID_KP_7) => (0x67, false),
        KeyCode::Unknown(HID_KP_8) => (0x68, false),
        KeyCode::Unknown(HID_KP_9) => (0x69, false),
        KeyCode::Unknown(HID_KP_DECIMAL) => (0x6E, false),
        KeyCode::Unknown(_) => return None,
    };
    Some(mapped)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn win_vk_roundtrips_all_core_keys() {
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
            let (vk, ext) = keycode_to_win_vk(key).expect("mapped");
            assert_eq!(win_vk_to_keycode(vk, ext), key, "failed roundtrip for {key:?}");
        }
    }
}
