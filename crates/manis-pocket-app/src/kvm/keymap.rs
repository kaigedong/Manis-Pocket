//! Bidirectional keycode translation between Linux evdev scancodes (wire format),
//! macOS `CGKeyCode`, and Windows virtual-key codes.
//!
//! Using Linux evdev scancodes on the wire matches Wayland (`zwp_virtual_keyboard_v1`),
//! Linux `uinput`, and `lan-mouse`, so Linux ↔ Linux needs zero translation and
//! macOS ↔ Linux translates cleanly in both directions.

/// Linux evdev `KEY_ESC` scancode (used for double-Esc emergency release on Linux).
#[cfg(any(test, target_os = "linux"))]
pub(crate) const EVDEV_KEY_ESC: u16 = 1;
/// Linux evdev modifier scancodes used for `Ctrl + Alt + Esc` emergency release on Linux.
#[cfg(target_os = "linux")]
pub(crate) const EVDEV_KEY_LEFTCTRL: u16 = 29;
#[cfg(target_os = "linux")]
pub(crate) const EVDEV_KEY_RIGHTCTRL: u16 = 97;
#[cfg(target_os = "linux")]
pub(crate) const EVDEV_KEY_LEFTALT: u16 = 56;
#[cfg(target_os = "linux")]
pub(crate) const EVDEV_KEY_RIGHTALT: u16 = 100;

/// `(macos_cg_keycode, linux_evdev_scancode)` mapping table.
#[cfg(any(test, target_os = "macos"))]
const MACOS_EVDEV_MAP: &[(u16, u16)] = &[
    // Letters (QWERTY ANSI)
    (0x00, 30), // A
    (0x0B, 48), // B
    (0x08, 46), // C
    (0x02, 32), // D
    (0x0E, 18), // E
    (0x03, 33), // F
    (0x05, 34), // G
    (0x04, 35), // H
    (0x22, 23), // I
    (0x26, 36), // J
    (0x28, 37), // K
    (0x25, 38), // L
    (0x2E, 50), // M
    (0x2D, 49), // N
    (0x1F, 24), // O
    (0x23, 25), // P
    (0x0C, 16), // Q
    (0x0F, 19), // R
    (0x01, 31), // S
    (0x11, 20), // T
    (0x20, 22), // U
    (0x09, 47), // V
    (0x0D, 17), // W
    (0x07, 45), // X
    (0x10, 21), // Y
    (0x06, 44), // Z
    // Top-row digits
    (0x12, 2),  // 1
    (0x13, 3),  // 2
    (0x14, 4),  // 3
    (0x15, 5),  // 4
    (0x17, 6),  // 5
    (0x16, 7),  // 6
    (0x1A, 8),  // 7
    (0x1C, 9),  // 8
    (0x19, 10), // 9
    (0x1D, 11), // 0
    // Punctuation & symbols
    (0x1B, 12), // Minus
    (0x18, 13), // Equal
    (0x21, 26), // LeftBracket
    (0x1E, 27), // RightBracket
    (0x2A, 43), // Backslash
    (0x29, 39), // Semicolon
    (0x27, 40), // Apostrophe
    (0x32, 41), // Grave
    (0x2B, 51), // Comma
    (0x2F, 52), // Dot
    (0x2C, 53), // Slash
    // Editing & navigation
    (0x35, 1),   // Escape
    (0x33, 14),  // Backspace
    (0x30, 15),  // Tab
    (0x24, 28),  // Return / Enter
    (0x31, 57),  // Space
    (0x39, 58),  // CapsLock
    (0x75, 111), // Forward Delete
    (0x73, 102), // Home
    (0x77, 107), // End
    (0x74, 104), // PageUp
    (0x79, 109), // PageDown
    (0x7E, 103), // Up
    (0x7D, 108), // Down
    (0x7B, 105), // Left
    (0x7C, 106), // Right
    // Function keys
    (0x7A, 59), // F1
    (0x78, 60), // F2
    (0x63, 61), // F3
    (0x76, 62), // F4
    (0x60, 63), // F5
    (0x61, 64), // F6
    (0x62, 65), // F7
    (0x64, 66), // F8
    (0x65, 67), // F9
    (0x6D, 68), // F10
    (0x67, 87), // F11
    (0x6F, 88), // F12
    // Modifiers
    (0x38, 42),  // LeftShift
    (0x3C, 54),  // RightShift
    (0x3B, 29),  // LeftControl
    (0x3E, 97),  // RightControl
    (0x3A, 56),  // LeftOption / LeftAlt
    (0x3D, 100), // RightOption / RightAlt
    (0x37, 125), // LeftCommand / LeftMeta (Super)
    (0x36, 126), // RightCommand / RightMeta (Super)
];

/// Converts a macOS virtual `CGKeyCode` into a Linux evdev `KEY_*` scancode.
#[cfg(any(test, target_os = "macos"))]
#[must_use]
pub(crate) fn macos_to_evdev(macos_code: u16) -> Option<u16> {
    MACOS_EVDEV_MAP
        .iter()
        .find_map(|&(mac, evdev)| (mac == macos_code).then_some(evdev))
}

/// Converts a Linux evdev `KEY_*` scancode into a macOS virtual `CGKeyCode`.
#[cfg(any(test, target_os = "macos"))]
#[must_use]
pub(crate) fn evdev_to_macos(evdev_code: u16) -> Option<u16> {
    MACOS_EVDEV_MAP
        .iter()
        .find_map(|&(mac, evdev)| (evdev == evdev_code).then_some(mac))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn macos_and_evdev_keymaps_round_trip_cleanly() {
        for &(mac, evdev) in MACOS_EVDEV_MAP {
            assert_eq!(macos_to_evdev(mac), Some(evdev), "mac=0x{mac:02x}");
            assert_eq!(evdev_to_macos(evdev), Some(mac), "evdev={evdev}");
        }
        assert_eq!(macos_to_evdev(0x35), Some(EVDEV_KEY_ESC));
    }
}
