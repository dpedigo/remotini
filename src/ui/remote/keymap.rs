//! Linux evdev key codes to RDP (IBM set 1) scancodes.

use ironrdp::input::Scancode;

/// Highest evdev code whose RDP scancode is the identity (KEY_ESC .. KEY_F12).
const LAST_IDENTITY_KEY: u32 = 88;

/// The evdev code of Pause.
pub const KEY_PAUSE: u32 = 119;

/// Maps an evdev key code (GDK hardware keycode minus 8) to an RDP scancode.
///
/// Returns `None` for keys without an RDP equivalent, and for Pause ([`KEY_PAUSE`]), which is sent
/// as a sequence (`SessionCommand::Pause`).
pub fn evdev_to_scancode(evdev: u32) -> Option<Scancode> {
    if (1..=LAST_IDENTITY_KEY).contains(&evdev) {
        return Some(Scancode::from_u8(false, u8::try_from(evdev).ok()?));
    }
    let (extended, code) = match evdev {
        89 => (false, 0x73),  // KEY_RO
        92 => (false, 0x79),  // KEY_HENKAN
        93 => (false, 0x70),  // KEY_KATAKANAHIRAGANA
        94 => (false, 0x7B),  // KEY_MUHENKAN
        121 => (false, 0x7E), // KEY_KPCOMMA
        122 => (false, 0x72), // KEY_HANGEUL
        123 => (false, 0x71), // KEY_HANJA
        124 => (false, 0x7D), // KEY_YEN
        96 => (true, 0x1C),   // KEY_KPENTER
        97 => (true, 0x1D),   // KEY_RIGHTCTRL
        98 => (true, 0x35),   // KEY_KPSLASH
        99 => (true, 0x37),   // KEY_SYSRQ (Print Screen)
        100 => (true, 0x38),  // KEY_RIGHTALT
        102 => (true, 0x47),  // KEY_HOME
        103 => (true, 0x48),  // KEY_UP
        104 => (true, 0x49),  // KEY_PAGEUP
        105 => (true, 0x4B),  // KEY_LEFT
        106 => (true, 0x4D),  // KEY_RIGHT
        107 => (true, 0x4F),  // KEY_END
        108 => (true, 0x50),  // KEY_DOWN
        109 => (true, 0x51),  // KEY_PAGEDOWN
        110 => (true, 0x52),  // KEY_INSERT
        111 => (true, 0x53),  // KEY_DELETE
        125 => (true, 0x5B),  // KEY_LEFTMETA
        126 => (true, 0x5C),  // KEY_RIGHTMETA
        127 => (true, 0x5D),  // KEY_COMPOSE
        // F13..F23 are 0x64..0x6E, F24 is 0x76.
        183..=193 => (false, 0x64 + u8::try_from(evdev - 183).ok()?),
        194 => (false, 0x76), // KEY_F24
        // Consumer keys, from the HID usage table in Win32's "About keyboard input".
        113 => (true, 0x20), // KEY_MUTE
        114 => (true, 0x2E), // KEY_VOLUMEDOWN
        115 => (true, 0x30), // KEY_VOLUMEUP
        140 => (true, 0x21), // KEY_CALC
        155 => (true, 0x6C), // KEY_MAIL
        157 => (true, 0x6B), // KEY_COMPUTER
        158 => (true, 0x6A), // KEY_BACK
        159 => (true, 0x69), // KEY_FORWARD
        163 => (true, 0x19), // KEY_NEXTSONG
        164 => (true, 0x22), // KEY_PLAYPAUSE
        165 => (true, 0x10), // KEY_PREVIOUSSONG
        166 => (true, 0x24), // KEY_STOPCD
        172 => (true, 0x32), // KEY_HOMEPAGE
        173 => (true, 0x67), // KEY_REFRESH
        _ => return None,
    };
    Some(Scancode::from_u8(extended, code))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sc(extended: bool, code: u8) -> Option<Scancode> {
        Some(Scancode::from_u8(extended, code))
    }

    #[test]
    fn letters_and_enter_are_identity() {
        assert_eq!(evdev_to_scancode(30), sc(false, 0x1E)); // A
        assert_eq!(evdev_to_scancode(28), sc(false, 0x1C)); // Enter
    }

    #[test]
    fn function_keys() {
        assert_eq!(evdev_to_scancode(88), sc(false, 0x58)); // F12
    }

    #[test]
    fn extended_keys() {
        assert_eq!(evdev_to_scancode(97), sc(true, 0x1D)); // RightCtrl
        assert_eq!(evdev_to_scancode(111), sc(true, 0x53)); // Delete
        assert_eq!(evdev_to_scancode(125), sc(true, 0x5B)); // LeftMeta
    }

    #[test]
    fn high_function_keys() {
        assert_eq!(evdev_to_scancode(183), sc(false, 0x64)); // F13
        assert_eq!(evdev_to_scancode(193), sc(false, 0x6E)); // F23
        assert_eq!(evdev_to_scancode(194), sc(false, 0x76)); // F24
    }

    #[test]
    fn media_keys() {
        assert_eq!(evdev_to_scancode(113), sc(true, 0x20)); // Mute
        assert_eq!(evdev_to_scancode(115), sc(true, 0x30)); // Volume up
        assert_eq!(evdev_to_scancode(164), sc(true, 0x22)); // Play/Pause
    }

    #[test]
    fn japanese_keys() {
        assert_eq!(evdev_to_scancode(92), sc(false, 0x79));
        assert_eq!(evdev_to_scancode(93), sc(false, 0x70));
        assert_eq!(evdev_to_scancode(94), sc(false, 0x7B));
        assert_eq!(evdev_to_scancode(121), sc(false, 0x7E));
    }

    #[test]
    fn unmapped_keys() {
        assert_eq!(evdev_to_scancode(0), None);
        assert_eq!(evdev_to_scancode(KEY_PAUSE), None);
        assert_eq!(evdev_to_scancode(500), None);
    }
}
