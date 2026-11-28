//! Virtual-key → Web KeyboardEvent.code mapping for the desktop cat (Mac
//! KeyBuddy.keys parity: physical ANSI locations only, no character
//! translation). Only codes present in the KICK75 SVG animate.

/// Left/right modifier resolution uses the LL hook's extended-key flag.
pub fn vk_to_code(vk: u16, extended: bool) -> Option<&'static str> {
    let code = match vk {
        0x41..=0x5A => return Some(LETTERS[(vk - 0x41) as usize]),
        0x30..=0x39 => return Some(DIGITS[(vk - 0x30) as usize]),
        0x20 => "Space",
        0x0D => "Enter",
        0x08 => "Backspace",
        0x09 => "Tab",
        0x1B => "Escape",
        0x14 => "CapsLock",
        0x25 => "ArrowLeft",
        0x26 => "ArrowUp",
        0x27 => "ArrowRight",
        0x28 => "ArrowDown",
        0x21 => "PageUp",
        0x22 => "PageDown",
        0x24 => "Home",
        0x23 => "End",
        0x2E => "Delete",
        0x70..=0x7B => return Some(F_KEYS[(vk - 0x70) as usize]),
        0x10 => {
            if extended {
                "ShiftRight"
            } else {
                "ShiftLeft"
            }
        }
        0x11 => {
            // The KICK75 ANSI board only draws the left control keycap (Mac
            // table maps the right control onto ControlLeft too).
            "ControlLeft"
        }
        0x12 => {
            if extended {
                "AltRight"
            } else {
                "AltLeft"
            }
        }
        0xA0 => "ShiftLeft",
        0xA1 => "ShiftRight",
        0xA2 => "ControlLeft",
        0xA3 => "ControlLeft",
        0xA4 => "AltLeft",
        0xA5 => "AltRight",
        0x5B | 0x5C => "MetaLeft",
        0xBA => "Semicolon",
        0xBB => "Equal",
        0xBC => "Comma",
        0xBD => "Minus",
        0xBE => "Period",
        0xBF => "Slash",
        0xC0 => "Backquote",
        0xDB => "BracketLeft",
        0xDC => "Backslash",
        0xDD => "BracketRight",
        0xDE => "Quote",
        _ => return None,
    };
    Some(code)
}

const LETTERS: [&str; 26] = [
    "KeyA", "KeyB", "KeyC", "KeyD", "KeyE", "KeyF", "KeyG", "KeyH", "KeyI", "KeyJ", "KeyK", "KeyL", "KeyM", "KeyN",
    "KeyO", "KeyP", "KeyQ", "KeyR", "KeyS", "KeyT", "KeyU", "KeyV", "KeyW", "KeyX", "KeyY", "KeyZ",
];
const DIGITS: [&str; 10] = ["Digit0", "Digit1", "Digit2", "Digit3", "Digit4", "Digit5", "Digit6", "Digit7", "Digit8", "Digit9"];
const F_KEYS: [&str; 12] = ["F1", "F2", "F3", "F4", "F5", "F6", "F7", "F8", "F9", "F10", "F11", "F12"];

// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn letters_digits_and_specials_map() {
        assert_eq!(vk_to_code(0x41, false), Some("KeyA"));
        assert_eq!(vk_to_code(0x5A, false), Some("KeyZ"));
        assert_eq!(vk_to_code(0x31, false), Some("Digit1"));
        assert_eq!(vk_to_code(0x20, false), Some("Space"));
        assert_eq!(vk_to_code(0x0D, false), Some("Enter"));
        assert_eq!(vk_to_code(0x14, false), Some("CapsLock"));
        assert_eq!(vk_to_code(0x1B, false), Some("Escape"));
        assert_eq!(vk_to_code(0x25, false), Some("ArrowLeft"));
        assert_eq!(vk_to_code(0x74, false), Some("F5"));
        assert_eq!(vk_to_code(0x7B, false), Some("F12"));
    }

    #[test]
    fn modifiers_resolve_left_right() {
        assert_eq!(vk_to_code(0x10, false), Some("ShiftLeft"));
        assert_eq!(vk_to_code(0x10, true), Some("ShiftRight"));
        assert_eq!(vk_to_code(0xA0, false), Some("ShiftLeft"));
        assert_eq!(vk_to_code(0xA1, false), Some("ShiftRight"));
        assert_eq!(vk_to_code(0x12, false), Some("AltLeft"));
        assert_eq!(vk_to_code(0x12, true), Some("AltRight"));
        assert_eq!(vk_to_code(0xA2, false), Some("ControlLeft"));
        assert_eq!(vk_to_code(0xA3, false), Some("ControlLeft"), "right control shares the left keycap (Mac parity)");
        assert_eq!(vk_to_code(0x5B, false), Some("MetaLeft"));
        assert_eq!(vk_to_code(0x5C, false), Some("MetaLeft"));
    }

    #[test]
    fn unmapped_keys_return_none() {
        assert_eq!(vk_to_code(0x13, false), None, "Pause is not on the board");
        assert_eq!(vk_to_code(0x2D, false), None, "Insert is not on the board");
        assert_eq!(vk_to_code(0x00, false), None);
    }
}
