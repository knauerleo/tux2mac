//! Linux evdev key codes → macOS virtual key codes (kVK_*). Both describe
//! physical key positions, so the Mac's own keyboard layout (e.g. German)
//! decides which character comes out.
// Only the macOS receiver uses this; the tests run everywhere.
#![cfg_attr(not(target_os = "macos"), allow(dead_code))]

pub struct KeymapOptions {
    /// Swap the key left of "1" (^ on German) with the one next to left
    /// shift (<>). Which is right depends on the Mac's keyboard type.
    pub swap_iso: bool,
    /// Map Alt → Command and Super → Option (Mac positions on a PC
    /// keyboard) instead of Super → Command, Alt → Option.
    pub swap_alt_cmd: bool,
}

pub const KVK_SHIFT: u16 = 0x38;
pub const KVK_RIGHT_SHIFT: u16 = 0x3C;
pub const KVK_CONTROL: u16 = 0x3B;
pub const KVK_RIGHT_CONTROL: u16 = 0x3E;
pub const KVK_OPTION: u16 = 0x3A;
pub const KVK_RIGHT_OPTION: u16 = 0x3D;
pub const KVK_COMMAND: u16 = 0x37;
pub const KVK_RIGHT_COMMAND: u16 = 0x36;
pub const KVK_CAPS_LOCK: u16 = 0x39;

// CGEventFlags, including the device-dependent left/right bits from IOKit.
pub const FLAG_CAPS_LOCK: u64 = 0x0001_0000;
pub const FLAG_SHIFT: u64 = 0x0002_0000;
pub const FLAG_CONTROL: u64 = 0x0004_0000;
pub const FLAG_OPTION: u64 = 0x0008_0000;
pub const FLAG_COMMAND: u64 = 0x0010_0000;

/// Modifier flags a held modifier key contributes, or None for other keys.
pub fn modifier_flags(kvk: u16) -> Option<u64> {
    Some(match kvk {
        KVK_CONTROL => FLAG_CONTROL | 0x0001,
        KVK_RIGHT_CONTROL => FLAG_CONTROL | 0x2000,
        KVK_SHIFT => FLAG_SHIFT | 0x0002,
        KVK_RIGHT_SHIFT => FLAG_SHIFT | 0x0004,
        KVK_COMMAND => FLAG_COMMAND | 0x0008,
        KVK_RIGHT_COMMAND => FLAG_COMMAND | 0x0010,
        KVK_OPTION => FLAG_OPTION | 0x0020,
        KVK_RIGHT_OPTION => FLAG_OPTION | 0x0040,
        _ => return None,
    })
}

pub fn evdev_to_mac(code: u16, opts: &KeymapOptions) -> Option<u16> {
    let (grave, iso) = if opts.swap_iso {
        (0x32, 0x0A)
    } else {
        (0x0A, 0x32)
    };
    let (alt, ralt, meta, rmeta) = if opts.swap_alt_cmd {
        (KVK_COMMAND, KVK_RIGHT_COMMAND, KVK_OPTION, KVK_RIGHT_OPTION)
    } else {
        (KVK_OPTION, KVK_RIGHT_OPTION, KVK_COMMAND, KVK_RIGHT_COMMAND)
    };
    Some(match code {
        1 => 0x35,  // ESC
        2 => 0x12,  // 1
        3 => 0x13,  // 2
        4 => 0x14,  // 3
        5 => 0x15,  // 4
        6 => 0x17,  // 5
        7 => 0x16,  // 6
        8 => 0x1A,  // 7
        9 => 0x1C,  // 8
        10 => 0x19, // 9
        11 => 0x1D, // 0
        12 => 0x1B, // MINUS
        13 => 0x18, // EQUAL
        14 => 0x33, // BACKSPACE
        15 => 0x30, // TAB
        16 => 0x0C, // Q
        17 => 0x0D, // W
        18 => 0x0E, // E
        19 => 0x0F, // R
        20 => 0x11, // T
        21 => 0x10, // Y
        22 => 0x20, // U
        23 => 0x22, // I
        24 => 0x1F, // O
        25 => 0x23, // P
        26 => 0x21, // LEFTBRACE
        27 => 0x1E, // RIGHTBRACE
        28 => 0x24, // ENTER
        29 => KVK_CONTROL,
        30 => 0x00, // A
        31 => 0x01, // S
        32 => 0x02, // D
        33 => 0x03, // F
        34 => 0x05, // G
        35 => 0x04, // H
        36 => 0x26, // J
        37 => 0x28, // K
        38 => 0x25, // L
        39 => 0x29, // SEMICOLON
        40 => 0x27, // APOSTROPHE
        41 => grave,
        42 => KVK_SHIFT,
        43 => 0x2A, // BACKSLASH
        44 => 0x06, // Z
        45 => 0x07, // X
        46 => 0x08, // C
        47 => 0x09, // V
        48 => 0x0B, // B
        49 => 0x2D, // N
        50 => 0x2E, // M
        51 => 0x2B, // COMMA
        52 => 0x2F, // DOT
        53 => 0x2C, // SLASH
        54 => KVK_RIGHT_SHIFT,
        55 => 0x43, // KPASTERISK
        56 => alt,
        57 => 0x31, // SPACE
        58 => KVK_CAPS_LOCK,
        59 => 0x7A, // F1
        60 => 0x78, // F2
        61 => 0x63, // F3
        62 => 0x76, // F4
        63 => 0x60, // F5
        64 => 0x61, // F6
        65 => 0x62, // F7
        66 => 0x64, // F8
        67 => 0x65, // F9
        68 => 0x6D, // F10
        69 => 0x47, // NUMLOCK → keypad clear
        70 => 0x6B, // SCROLLLOCK → F14
        71 => 0x59, // KP7
        72 => 0x5B, // KP8
        73 => 0x5C, // KP9
        74 => 0x4E, // KPMINUS
        75 => 0x56, // KP4
        76 => 0x57, // KP5
        77 => 0x58, // KP6
        78 => 0x45, // KPPLUS
        79 => 0x53, // KP1
        80 => 0x54, // KP2
        81 => 0x55, // KP3
        82 => 0x52, // KP0
        83 => 0x41, // KPDOT
        86 => iso,  // 102ND
        87 => 0x67, // F11
        88 => 0x6F, // F12
        96 => 0x4C, // KPENTER
        97 => KVK_RIGHT_CONTROL,
        98 => 0x4B, // KPSLASH
        99 => 0x69, // SYSRQ → F13
        100 => ralt,
        102 => 0x73, // HOME
        103 => 0x7E, // UP
        104 => 0x74, // PAGEUP
        105 => 0x7B, // LEFT
        106 => 0x7C, // RIGHT
        107 => 0x77, // END
        108 => 0x7D, // DOWN
        109 => 0x79, // PAGEDOWN
        110 => 0x72, // INSERT → help
        111 => 0x75, // DELETE → forward delete
        117 => 0x51, // KPEQUAL
        119 => 0x71, // PAUSE → F15
        125 => meta,
        126 => rmeta,
        127 => 0x6E, // COMPOSE → context menu
        183 => 0x69, // F13
        184 => 0x6B, // F14
        185 => 0x71, // F15
        186 => 0x6A, // F16
        187 => 0x40, // F17
        188 => 0x4F, // F18
        189 => 0x50, // F19
        190 => 0x5A, // F20
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mapping_is_injective() {
        for swap_iso in [false, true] {
            for swap_alt_cmd in [false, true] {
                let opts = KeymapOptions {
                    swap_iso,
                    swap_alt_cmd,
                };
                let mut seen = std::collections::HashMap::new();
                for code in 0..256u16 {
                    if let Some(kvk) = evdev_to_mac(code, &opts) {
                        // F13–F15 are deliberately reachable twice.
                        if [99, 70, 119].contains(&code) {
                            continue;
                        }
                        if let Some(prev) = seen.insert(kvk, code) {
                            panic!("evdev {prev} and {code} both map to {kvk:#x}");
                        }
                    }
                }
            }
        }
    }
}
