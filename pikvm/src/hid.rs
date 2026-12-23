//! USB HID keyboard usage IDs (Usage Page 0x07) → PiKVM Web KeyboardEvent.code names.

/// Convert a USB HID keyboard usage ID (page 0x07) to the Web `KeyboardEvent.code`
/// name expected by PiKVM's `/api/ws` and `/api/hid/events/send_key`.
pub fn hid_to_web_code(usage: u8) -> Option<&'static str> {
    Some(match usage {
        0x04 => "KeyA",
        0x05 => "KeyB",
        0x06 => "KeyC",
        0x07 => "KeyD",
        0x08 => "KeyE",
        0x09 => "KeyF",
        0x0A => "KeyG",
        0x0B => "KeyH",
        0x0C => "KeyI",
        0x0D => "KeyJ",
        0x0E => "KeyK",
        0x0F => "KeyL",
        0x10 => "KeyM",
        0x11 => "KeyN",
        0x12 => "KeyO",
        0x13 => "KeyP",
        0x14 => "KeyQ",
        0x15 => "KeyR",
        0x16 => "KeyS",
        0x17 => "KeyT",
        0x18 => "KeyU",
        0x19 => "KeyV",
        0x1A => "KeyW",
        0x1B => "KeyX",
        0x1C => "KeyY",
        0x1D => "KeyZ",
        0x1E => "Digit1",
        0x1F => "Digit2",
        0x20 => "Digit3",
        0x21 => "Digit4",
        0x22 => "Digit5",
        0x23 => "Digit6",
        0x24 => "Digit7",
        0x25 => "Digit8",
        0x26 => "Digit9",
        0x27 => "Digit0",
        0x28 => "Enter",
        0x29 => "Escape",
        0x2A => "Backspace",
        0x2B => "Tab",
        0x2C => "Space",
        0x2D => "Minus",
        0x2E => "Equal",
        0x2F => "BracketLeft",
        0x30 => "BracketRight",
        0x31 | 0x32 => "Backslash",
        0x33 => "Semicolon",
        0x34 => "Quote",
        0x35 => "Backquote",
        0x36 => "Comma",
        0x37 => "Period",
        0x38 => "Slash",
        0x39 => "CapsLock",
        0x3A => "F1",
        0x3B => "F2",
        0x3C => "F3",
        0x3D => "F4",
        0x3E => "F5",
        0x3F => "F6",
        0x40 => "F7",
        0x41 => "F8",
        0x42 => "F9",
        0x43 => "F10",
        0x44 => "F11",
        0x45 => "F12",
        0x46 => "PrintScreen",
        0x47 => "ScrollLock",
        0x48 => "Pause",
        0x49 => "Insert",
        0x4A => "Home",
        0x4B => "PageUp",
        0x4C => "Delete",
        0x4D => "End",
        0x4E => "PageDown",
        0x4F => "ArrowRight",
        0x50 => "ArrowLeft",
        0x51 => "ArrowDown",
        0x52 => "ArrowUp",
        0x53 => "NumLock",
        0x54 => "NumpadDivide",
        0x55 => "NumpadMultiply",
        0x56 => "NumpadSubtract",
        0x57 => "NumpadAdd",
        0x58 => "NumpadEnter",
        0x59 => "Numpad1",
        0x5A => "Numpad2",
        0x5B => "Numpad3",
        0x5C => "Numpad4",
        0x5D => "Numpad5",
        0x5E => "Numpad6",
        0x5F => "Numpad7",
        0x60 => "Numpad8",
        0x61 => "Numpad9",
        0x62 => "Numpad0",
        0x63 => "NumpadDecimal",
        0x64 => "IntlBackslash",
        0x65 => "ContextMenu",
        0x67 => "NumpadEqual",
        0x68 => "F13",
        0x69 => "F14",
        0x6A => "F15",
        0x6B => "F16",
        0x6C => "F17",
        0x6D => "F18",
        0x6E => "F19",
        0x6F => "F20",
        0x70 => "F21",
        0x71 => "F22",
        0x72 => "F23",
        0x73 => "F24",
        0xE0 => "ControlLeft",
        0xE1 => "ShiftLeft",
        0xE2 => "AltLeft",
        0xE3 => "MetaLeft",
        0xE4 => "ControlRight",
        0xE5 => "ShiftRight",
        0xE6 => "AltRight",
        0xE7 => "MetaRight",
        _ => return None,
    })
}

pub fn button_name(bit: u8) -> Option<&'static str> {
    match bit {
        1 => Some("left"),
        2 => Some("right"),
        4 => Some("middle"),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_letters_digits_fkeys_and_modifiers() {
        assert_eq!(hid_to_web_code(0x04), Some("KeyA"));
        assert_eq!(hid_to_web_code(0x1D), Some("KeyZ"));
        assert_eq!(hid_to_web_code(0x1E), Some("Digit1"));
        assert_eq!(hid_to_web_code(0x27), Some("Digit0"));
        assert_eq!(hid_to_web_code(0x45), Some("F12"));
        assert_eq!(hid_to_web_code(0xE0), Some("ControlLeft"));
        assert_eq!(hid_to_web_code(0xE2), Some("AltLeft"));
        assert_eq!(hid_to_web_code(0xE6), Some("AltRight"));
        assert_eq!(hid_to_web_code(0xE3), Some("MetaLeft"));
        assert_eq!(hid_to_web_code(0x4F), Some("ArrowRight"));
        assert_eq!(hid_to_web_code(0x00), None);
    }
}
