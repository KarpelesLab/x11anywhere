//! Keyboard model shared by the server and the backends
//!
//! X keycodes are backend specific. To keep the core keyboard mapping
//! (GetKeyboardMapping / GetModifierMapping), XKB and the keycodes in key
//! events consistent, every backend reports keycodes in one scheme and
//! describes that scheme through [`Backend::keyboard_layout`]:
//!
//! - backends that forward to another X server (X11 backend) report the
//!   upstream keycodes and return the upstream mapping,
//! - every other backend reports *evdev* keycodes + 8 (the XFree86/Xorg
//!   "evdev" keycode set used by Linux) and keeps the default layout
//!   ([`KeyboardLayout::default`]): Wayland gets evdev codes natively,
//!   Windows and macOS translate their native key codes with
//!   [`windows_keycode`] and [`macos_keycode`].
//!
//! [`Backend::keyboard_layout`]: super::Backend::keyboard_layout

/// Core keyboard mapping (the GetKeyboardMapping table)
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyboardMapping {
    /// First keycode described by `keysyms`
    pub min_keycode: u8,
    /// Keysyms per keycode (row length of `keysyms`)
    pub keysyms_per_keycode: u8,
    /// `keysyms_per_keycode` keysyms for every keycode from `min_keycode`
    pub keysyms: Vec<u32>,
    /// Columns 3 and 4 hold shift levels 3 and 4 of group 1 (AltGr /
    /// ISO_Level3_Shift and AltGr+Shift) instead of a second group. For
    /// core clients this is the same thing: a Mode_switch keysym bound to
    /// the level 3 modifier (Mod5) selects those columns. XKB reports such
    /// keys with four-level key types.
    pub four_level: bool,
}

impl KeyboardMapping {
    /// Last keycode described by the table
    pub fn max_keycode(&self) -> u8 {
        let per = self.keysyms_per_keycode.max(1) as usize;
        let n = self.keysyms.len() / per;
        (self.min_keycode as usize + n.max(1) - 1).min(255) as u8
    }

    /// Keysyms of one keycode (empty when outside the table)
    pub fn keysyms(&self, keycode: u8) -> &[u32] {
        let per = self.keysyms_per_keycode as usize;
        if keycode < self.min_keycode || per == 0 {
            return &[];
        }
        let start = (keycode - self.min_keycode) as usize * per;
        self.keysyms.get(start..start + per).unwrap_or(&[])
    }

    /// Replace the keysyms of `count` keycodes starting at `first`
    /// (ChangeKeyboardMapping). The row length grows if needed.
    pub fn change(&mut self, first: u8, per: u8, syms: &[u32]) {
        if per == 0 {
            return;
        }
        if per > self.keysyms_per_keycode {
            let old = self.keysyms_per_keycode as usize;
            let new = per as usize;
            let rows = self.keysyms.len().checked_div(old).unwrap_or(0);
            let mut grown = vec![0u32; rows * new];
            for r in 0..rows {
                grown[r * new..r * new + old]
                    .copy_from_slice(&self.keysyms[r * old..r * old + old]);
            }
            self.keysyms = grown;
            self.keysyms_per_keycode = per;
        }
        let row = self.keysyms_per_keycode as usize;
        for (i, chunk) in syms.chunks(per as usize).enumerate() {
            let kc = first as usize + i;
            if kc < self.min_keycode as usize || kc > self.max_keycode() as usize {
                continue;
            }
            let start = (kc - self.min_keycode as usize) * row;
            let dst = &mut self.keysyms[start..start + row];
            dst.fill(0);
            dst[..chunk.len()].copy_from_slice(chunk);
        }
    }
}

/// Core modifier mapping (the GetModifierMapping table)
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModifierMapping {
    pub keycodes_per_modifier: u8,
    /// 8 rows (Shift, Lock, Control, Mod1..Mod5) of `keycodes_per_modifier`
    /// keycodes; 0 = unused slot
    pub keycodes: Vec<u8>,
}

impl ModifierMapping {
    /// Modifier bits (1 << row) bound to a keycode
    pub fn modifiers_of(&self, keycode: u8) -> u8 {
        let per = self.keycodes_per_modifier as usize;
        if keycode == 0 || per == 0 {
            return 0;
        }
        let mut mods = 0u8;
        for (row, chunk) in self.keycodes.chunks(per).take(8).enumerate() {
            if chunk.contains(&keycode) {
                mods |= 1 << row;
            }
        }
        mods
    }
}

/// The complete keyboard description of a backend
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyboardLayout {
    pub mapping: KeyboardMapping,
    pub modifiers: ModifierMapping,
}

impl KeyboardLayout {
    pub fn min_keycode(&self) -> u8 {
        self.mapping.min_keycode
    }

    pub fn max_keycode(&self) -> u8 {
        self.mapping.max_keycode()
    }
}

impl Default for KeyboardLayout {
    /// US layout for evdev keycodes (+8), as reported by Xorg with the
    /// `evdev` rules and the `pc105+us` keymap
    fn default() -> Self {
        const PER: usize = 2;
        let mut keysyms = vec![0u32; 248 * PER];
        for &(keycode, lower, upper) in EVDEV_US {
            let i = (keycode as usize - 8) * PER;
            keysyms[i] = lower;
            keysyms[i + 1] = upper;
        }
        KeyboardLayout {
            mapping: KeyboardMapping {
                min_keycode: 8,
                keysyms_per_keycode: PER as u8,
                keysyms,
                four_level: false,
            },
            modifiers: ModifierMapping {
                keycodes_per_modifier: 2,
                keycodes: vec![
                    50, 62, // Shift: Shift_L, Shift_R
                    66, 0, // Lock: Caps_Lock
                    37, 105, // Control: Control_L, Control_R
                    64, 108, // Mod1: Alt_L, Alt_R
                    77, 0, // Mod2: Num_Lock
                    0, 0, // Mod3
                    133, 134, // Mod4: Super_L, Super_R
                    92, 0, // Mod5: ISO_Level3_Shift
                ],
            },
        }
    }
}

/// (X keycode = evdev + 8, unshifted keysym, shifted keysym)
const EVDEV_US: &[(u8, u32, u32)] = &[
    (9, 0xff1b, 0xff1b),           // Escape
    (10, 0x31, 0x21),              // 1 !
    (11, 0x32, 0x40),              // 2 @
    (12, 0x33, 0x23),              // 3 #
    (13, 0x34, 0x24),              // 4 $
    (14, 0x35, 0x25),              // 5 %
    (15, 0x36, 0x5e),              // 6 ^
    (16, 0x37, 0x26),              // 7 &
    (17, 0x38, 0x2a),              // 8 *
    (18, 0x39, 0x28),              // 9 (
    (19, 0x30, 0x29),              // 0 )
    (20, 0x2d, 0x5f),              // - _
    (21, 0x3d, 0x2b),              // = +
    (22, 0xff08, 0xff08),          // BackSpace
    (23, 0xff09, 0xfe20),          // Tab ISO_Left_Tab
    (24, 0x71, 0x51),              // q Q
    (25, 0x77, 0x57),              // w W
    (26, 0x65, 0x45),              // e E
    (27, 0x72, 0x52),              // r R
    (28, 0x74, 0x54),              // t T
    (29, 0x79, 0x59),              // y Y
    (30, 0x75, 0x55),              // u U
    (31, 0x69, 0x49),              // i I
    (32, 0x6f, 0x4f),              // o O
    (33, 0x70, 0x50),              // p P
    (34, 0x5b, 0x7b),              // [ {
    (35, 0x5d, 0x7d),              // ] }
    (36, 0xff0d, 0xff0d),          // Return
    (37, 0xffe3, 0xffe3),          // Control_L
    (38, 0x61, 0x41),              // a A
    (39, 0x73, 0x53),              // s S
    (40, 0x64, 0x44),              // d D
    (41, 0x66, 0x46),              // f F
    (42, 0x67, 0x47),              // g G
    (43, 0x68, 0x48),              // h H
    (44, 0x6a, 0x4a),              // j J
    (45, 0x6b, 0x4b),              // k K
    (46, 0x6c, 0x4c),              // l L
    (47, 0x3b, 0x3a),              // ; :
    (48, 0x27, 0x22),              // ' "
    (49, 0x60, 0x7e),              // ` ~
    (50, 0xffe1, 0xffe1),          // Shift_L
    (51, 0x5c, 0x7c),              // \ |
    (52, 0x7a, 0x5a),              // z Z
    (53, 0x78, 0x58),              // x X
    (54, 0x63, 0x43),              // c C
    (55, 0x76, 0x56),              // v V
    (56, 0x62, 0x42),              // b B
    (57, 0x6e, 0x4e),              // n N
    (58, 0x6d, 0x4d),              // m M
    (59, 0x2c, 0x3c),              // , <
    (60, 0x2e, 0x3e),              // . >
    (61, 0x2f, 0x3f),              // / ?
    (62, 0xffe2, 0xffe2),          // Shift_R
    (63, 0xffaa, 0xffaa),          // KP_Multiply
    (64, 0xffe9, 0xffe7),          // Alt_L Meta_L
    (65, 0x20, 0x20),              // space
    (66, 0xffe5, 0xffe5),          // Caps_Lock
    (67, 0xffbe, 0xffbe),          // F1
    (68, 0xffbf, 0xffbf),          // F2
    (69, 0xffc0, 0xffc0),          // F3
    (70, 0xffc1, 0xffc1),          // F4
    (71, 0xffc2, 0xffc2),          // F5
    (72, 0xffc3, 0xffc3),          // F6
    (73, 0xffc4, 0xffc4),          // F7
    (74, 0xffc5, 0xffc5),          // F8
    (75, 0xffc6, 0xffc6),          // F9
    (76, 0xffc7, 0xffc7),          // F10
    (77, 0xff7f, 0xff7f),          // Num_Lock
    (78, 0xff14, 0xff14),          // Scroll_Lock
    (79, 0xff95, 0xffb7),          // KP_Home KP_7
    (80, 0xff97, 0xffb8),          // KP_Up KP_8
    (81, 0xff9a, 0xffb9),          // KP_Prior KP_9
    (82, 0xffad, 0xffad),          // KP_Subtract
    (83, 0xff96, 0xffb4),          // KP_Left KP_4
    (84, 0xff9d, 0xffb5),          // KP_Begin KP_5
    (85, 0xff98, 0xffb6),          // KP_Right KP_6
    (86, 0xffab, 0xffab),          // KP_Add
    (87, 0xff9c, 0xffb1),          // KP_End KP_1
    (88, 0xff99, 0xffb2),          // KP_Down KP_2
    (89, 0xff9b, 0xffb3),          // KP_Next KP_3
    (90, 0xff9e, 0xffb0),          // KP_Insert KP_0
    (91, 0xff9f, 0xffae),          // KP_Delete KP_Decimal
    (92, 0xfe03, 0xfe03),          // ISO_Level3_Shift
    (94, 0x3c, 0x3e),              // less greater (ISO 102nd key)
    (95, 0xffc8, 0xffc8),          // F11
    (96, 0xffc9, 0xffc9),          // F12
    (104, 0xff8d, 0xff8d),         // KP_Enter
    (105, 0xffe4, 0xffe4),         // Control_R
    (106, 0xffaf, 0xffaf),         // KP_Divide
    (107, 0xff61, 0xff61),         // Print
    (108, 0xffea, 0xffe8),         // Alt_R Meta_R
    (110, 0xff50, 0xff50),         // Home
    (111, 0xff52, 0xff52),         // Up
    (112, 0xff55, 0xff55),         // Prior
    (113, 0xff51, 0xff51),         // Left
    (114, 0xff53, 0xff53),         // Right
    (115, 0xff57, 0xff57),         // End
    (116, 0xff54, 0xff54),         // Down
    (117, 0xff56, 0xff56),         // Next
    (118, 0xff63, 0xff63),         // Insert
    (119, 0xffff, 0xffff),         // Delete
    (121, 0x1008ff12, 0x1008ff12), // XF86AudioMute
    (122, 0x1008ff11, 0x1008ff11), // XF86AudioLowerVolume
    (123, 0x1008ff13, 0x1008ff13), // XF86AudioRaiseVolume
    (125, 0xffbd, 0xffbd),         // KP_Equal
    (127, 0xff13, 0xff13),         // Pause
    (133, 0xffeb, 0xffeb),         // Super_L
    (134, 0xffec, 0xffec),         // Super_R
    (135, 0xff67, 0xff67),         // Menu
    (191, 0xffca, 0xffca),         // F13
    (192, 0xffcb, 0xffcb),         // F14
    (193, 0xffcc, 0xffcc),         // F15
    (194, 0xffcd, 0xffcd),         // F16
    (195, 0xffce, 0xffce),         // F17
    (196, 0xffcf, 0xffcf),         // F18
    (197, 0xffd0, 0xffd0),         // F19
    (198, 0xffd1, 0xffd1),         // F20
];

/// Translate a macOS virtual key code (kVK_*, as the Swift side reports it:
/// native code + 8) to an evdev X keycode. Unknown keys map to 0.
pub fn macos_keycode(reported: i32) -> u8 {
    let Some(vk) = reported.checked_sub(8).filter(|v| (0..=127).contains(v)) else {
        return 0;
    };
    let evdev: u16 = match vk {
        0 => 30,    // A
        1 => 31,    // S
        2 => 32,    // D
        3 => 33,    // F
        4 => 35,    // H
        5 => 34,    // G
        6 => 44,    // Z
        7 => 45,    // X
        8 => 46,    // C
        9 => 47,    // V
        10 => 86,   // ISO section -> 102nd key
        11 => 48,   // B
        12 => 16,   // Q
        13 => 17,   // W
        14 => 18,   // E
        15 => 19,   // R
        16 => 21,   // Y
        17 => 20,   // T
        18 => 2,    // 1
        19 => 3,    // 2
        20 => 4,    // 3
        21 => 5,    // 4
        22 => 7,    // 6
        23 => 6,    // 5
        24 => 13,   // =
        25 => 10,   // 9
        26 => 8,    // 7
        27 => 12,   // -
        28 => 9,    // 8
        29 => 11,   // 0
        30 => 27,   // ]
        31 => 24,   // O
        32 => 22,   // U
        33 => 26,   // [
        34 => 23,   // I
        35 => 25,   // P
        36 => 28,   // Return
        37 => 38,   // L
        38 => 36,   // J
        39 => 40,   // '
        40 => 37,   // K
        41 => 39,   // ;
        42 => 43,   // backslash
        43 => 51,   // ,
        44 => 53,   // /
        45 => 49,   // N
        46 => 50,   // M
        47 => 52,   // .
        48 => 15,   // Tab
        49 => 57,   // Space
        50 => 41,   // `
        51 => 14,   // Delete (BackSpace)
        53 => 1,    // Escape
        54 => 126,  // Right Command -> Super_R
        55 => 125,  // Command -> Super_L
        56 => 42,   // Shift
        57 => 58,   // Caps Lock
        58 => 56,   // Option -> Alt_L
        59 => 29,   // Control
        60 => 54,   // Right Shift
        61 => 100,  // Right Option -> Alt_R
        62 => 97,   // Right Control
        64 => 187,  // F17
        65 => 83,   // Keypad .
        67 => 55,   // Keypad *
        69 => 78,   // Keypad +
        71 => 69,   // Keypad Clear -> Num_Lock
        72 => 115,  // Volume Up
        73 => 114,  // Volume Down
        74 => 113,  // Mute
        75 => 98,   // Keypad /
        76 => 96,   // Keypad Enter
        78 => 74,   // Keypad -
        79 => 188,  // F18
        80 => 189,  // F19
        81 => 117,  // Keypad =
        82 => 82,   // Keypad 0
        83 => 79,   // Keypad 1
        84 => 80,   // Keypad 2
        85 => 81,   // Keypad 3
        86 => 75,   // Keypad 4
        87 => 76,   // Keypad 5
        88 => 77,   // Keypad 6
        89 => 71,   // Keypad 7
        90 => 190,  // F20
        91 => 72,   // Keypad 8
        92 => 73,   // Keypad 9
        96 => 63,   // F5
        97 => 64,   // F6
        98 => 65,   // F7
        99 => 61,   // F3
        100 => 66,  // F8
        101 => 67,  // F9
        103 => 87,  // F11
        105 => 183, // F13
        106 => 186, // F16
        107 => 184, // F14
        109 => 68,  // F10
        111 => 88,  // F12
        113 => 185, // F15
        114 => 110, // Help -> Insert
        115 => 102, // Home
        116 => 104, // Page Up
        117 => 111, // Forward Delete
        118 => 62,  // F4
        119 => 107, // End
        120 => 60,  // F2
        121 => 109, // Page Down
        122 => 59,  // F1
        123 => 105, // Left
        124 => 106, // Right
        125 => 108, // Down
        126 => 103, // Up
        _ => return 0,
    };
    (evdev + 8) as u8
}

/// Translate a Windows key message (WM_KEYDOWN/WM_KEYUP `wParam` = virtual
/// key, `lParam` = repeat count, scan code and flags) to an evdev X keycode.
///
/// Set-1 scan codes equal evdev codes for non-extended keys; extended
/// (0xE0-prefixed) keys use a table. Messages without a scan code (injected
/// input) fall back to the virtual key. Unknown keys map to 0.
pub fn windows_keycode(wparam: usize, lparam: isize) -> u8 {
    const VK_PAUSE: usize = 0x13;
    let vk = wparam & 0xff;
    let scan = ((lparam >> 16) & 0xff) as u16;
    let extended = (lparam >> 24) & 1 != 0;
    let evdev: u16 = if vk == VK_PAUSE {
        119
    } else if scan == 0 {
        windows_vk_to_evdev(vk)
    } else if extended {
        match scan {
            0x1c => 96,  // KP_Enter
            0x1d => 97,  // Control_R
            0x35 => 98,  // KP_Divide
            0x37 => 99,  // Print
            0x38 => 100, // Alt_R
            0x45 => 69,  // Num_Lock
            0x47 => 102, // Home
            0x48 => 103, // Up
            0x49 => 104, // Prior
            0x4b => 105, // Left
            0x4d => 106, // Right
            0x4f => 107, // End
            0x50 => 108, // Down
            0x51 => 109, // Next
            0x52 => 110, // Insert
            0x53 => 111, // Delete
            0x5b => 125, // Super_L
            0x5c => 126, // Super_R
            0x5d => 127, // Menu
            0x20 => 113, // Mute
            0x2e => 114, // Volume down
            0x30 => 115, // Volume up
            _ => 0,
        }
    } else if scan <= 0x58 {
        scan
    } else {
        match scan {
            0x64..=0x6b => 183 + (scan - 0x64), // F13..F20
            _ => 0,
        }
    };
    if evdev == 0 {
        0
    } else {
        (evdev + 8).min(255) as u8
    }
}

/// Fallback for key messages without a scan code
fn windows_vk_to_evdev(vk: usize) -> u16 {
    const LETTERS: [u16; 26] = [
        30, 48, 46, 32, 18, 33, 34, 35, 23, 36, 37, 38, 50, 49, 24, 25, 16, 19, 31, 20, 22, 47, 17,
        45, 21, 44,
    ];
    match vk {
        0x08 => 14,                            // Back
        0x09 => 15,                            // Tab
        0x0d => 28,                            // Return
        0x10 | 0xa0 => 42,                     // Shift / LShift
        0xa1 => 54,                            // RShift
        0x11 | 0xa2 => 29,                     // Control / LControl
        0xa3 => 97,                            // RControl
        0x12 | 0xa4 => 56,                     // Menu (Alt) / LMenu
        0xa5 => 100,                           // RMenu
        0x14 => 58,                            // Capital
        0x1b => 1,                             // Escape
        0x20 => 57,                            // Space
        0x21 => 104,                           // Prior
        0x22 => 109,                           // Next
        0x23 => 107,                           // End
        0x24 => 102,                           // Home
        0x25 => 105,                           // Left
        0x26 => 103,                           // Up
        0x27 => 106,                           // Right
        0x28 => 108,                           // Down
        0x2d => 110,                           // Insert
        0x2e => 111,                           // Delete
        0x30 => 11,                            // 0
        0x31..=0x39 => (vk - 0x31 + 2) as u16, // 1..9
        0x41..=0x5a => LETTERS[vk - 0x41],
        0x5b => 125,                            // LWin
        0x5c => 126,                            // RWin
        0x60 => 82,                             // Numpad0
        0x61..=0x63 => (vk - 0x61 + 79) as u16, // Numpad1..3
        0x64..=0x66 => (vk - 0x64 + 75) as u16, // Numpad4..6
        0x67..=0x69 => (vk - 0x67 + 71) as u16, // Numpad7..9
        0x6a => 55,                             // Multiply
        0x6b => 78,                             // Add
        0x6d => 74,                             // Subtract
        0x6e => 83,                             // Decimal
        0x6f => 98,                             // Divide
        0x70..=0x79 => (vk - 0x70 + 59) as u16, // F1..F10
        0x7a => 87,                             // F11
        0x7b => 88,                             // F12
        0x90 => 69,                             // NumLock
        0x91 => 70,                             // Scroll
        0xba => 39,                             // ;
        0xbb => 13,                             // =
        0xbc => 51,                             // ,
        0xbd => 12,                             // -
        0xbe => 52,                             // .
        0xbf => 53,                             // /
        0xc0 => 41,                             // `
        0xdb => 26,                             // [
        0xdc => 43,                             // backslash
        0xdd => 27,                             // ]
        0xde => 40,                             // '
        0xe2 => 86,                             // OEM_102
        _ => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sym(layout: &KeyboardLayout, kc: u8) -> u32 {
        layout.mapping.keysyms(kc)[0]
    }

    #[test]
    fn default_layout_is_consistent() {
        let l = KeyboardLayout::default();
        assert_eq!((l.min_keycode(), l.max_keycode()), (8, 255));
        // Every keycode in the modifier map carries a modifier keysym
        for &kc in l.modifiers.keycodes.iter().filter(|k| **k != 0) {
            let s = sym(&l, kc);
            assert!(
                (0xffe1..=0xffee).contains(&s) || s == 0xff7f || s == 0xfe03,
                "keycode {} has keysym 0x{:x}",
                kc,
                s
            );
        }
        assert_eq!(l.modifiers.modifiers_of(50), 1);
        assert_eq!(l.modifiers.modifiers_of(66), 2);
        assert_eq!(l.modifiers.modifiers_of(37), 4);
        assert_eq!(l.modifiers.modifiers_of(38), 0);
        assert_eq!(l.mapping.keysyms(38), &[0x61, 0x41]);
        assert!(l.mapping.keysyms(7).is_empty());
    }

    #[test]
    fn native_keycodes_map_to_the_default_table() {
        let l = KeyboardLayout::default();
        // macOS: kVK_ANSI_A (0) reported as 8
        assert_eq!(sym(&l, macos_keycode(8)), 0x61);
        assert_eq!(sym(&l, macos_keycode(56 + 8)), 0xffe1); // Shift
        assert_eq!(sym(&l, macos_keycode(55 + 8)), 0xffeb); // Command
        assert_eq!(sym(&l, macos_keycode(126 + 8)), 0xff52); // Up
        assert_eq!(sym(&l, macos_keycode(89 + 8)), 0xff95); // KP 7
        assert_eq!(macos_keycode(3), 0);
        // Windows: scan code in bits 16..23, extended flag in bit 24
        let msg = |scan: isize, ext: bool| (scan << 16) | if ext { 1 << 24 } else { 0 };
        assert_eq!(sym(&l, windows_keycode(0x41, msg(0x1e, false))), 0x61);
        assert_eq!(sym(&l, windows_keycode(0x11, msg(0x1d, true))), 0xffe4);
        assert_eq!(sym(&l, windows_keycode(0x26, msg(0x48, true))), 0xff52);
        assert_eq!(sym(&l, windows_keycode(0x68, msg(0x48, false))), 0xff97);
        assert_eq!(sym(&l, windows_keycode(0x13, msg(0x45, false))), 0xff13);
        assert_eq!(sym(&l, windows_keycode(0x90, msg(0x45, true))), 0xff7f);
        // Injected input without scan code
        assert_eq!(sym(&l, windows_keycode(0x5a, 0)), 0x7a);
        assert_eq!(sym(&l, windows_keycode(0x70, 0)), 0xffbe);
    }

    #[test]
    fn change_mapping_grows_rows() {
        let mut m = KeyboardLayout::default().mapping;
        m.change(38, 3, &[0x62, 0x42, 0x63]);
        assert_eq!(m.keysyms_per_keycode, 3);
        assert_eq!(m.keysyms(38), &[0x62, 0x42, 0x63]);
        assert_eq!(m.keysyms(39), &[0x73, 0x53, 0]);
        assert_eq!(m.max_keycode(), 255);
    }
}
