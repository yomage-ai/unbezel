//! Pure-Rust bidirectional Windows Virtual-Key (`VK_*`) <-> canonical [`KeyCode`] tables.

use unbezel_proto::KeyCode;

/// Maps a Windows virtual-key code and extended-key flag to canonical [`KeyCode`].
pub const fn win_vk_to_keycode(vk: u16, extended: bool) -> KeyCode {
    match vk {
        0x08 => KeyCode::Backspace,
        0x09 => KeyCode::Tab,
        0x0D => KeyCode::Enter,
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

        0x91 => KeyCode::ScrollLock,
        0xA0 => KeyCode::ShiftLeft,
        0xA1 => KeyCode::ShiftRight,
        0xA2 => KeyCode::ControlLeft,
        0xA3 => KeyCode::ControlRight,
        0xA4 => KeyCode::AltLeft,
        0xA5 => KeyCode::AltRight,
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
        ];
        for key in keys {
            let (vk, ext) = keycode_to_win_vk(key).expect("mapped");
            assert_eq!(win_vk_to_keycode(vk, ext), key, "failed roundtrip for {key:?}");
        }
    }
}
