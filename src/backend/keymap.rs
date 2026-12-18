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
    /// The XKB groups of every key when the backend knows them (the
    /// Wayland compositor's XKB keymap). `keysyms` is then their core
    /// conversion as X.Org makes it ([`core_from_groups`]) and XKB reports
    /// these groups; None: XKB derives its view from `keysyms`.
    pub groups: Option<XkbGroups>,
}

/// XKB groups (layouts) of a keyboard
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct XkbGroups {
    /// `keys[keycode - min_keycode][group]` = the keysyms of the group's
    /// shift levels, as many as its key type has (see [`classify_group`]);
    /// no groups for keys without keysyms
    pub keys: Vec<Vec<Vec<u32>>>,
    /// Group names (`name[Group1]="English (US)"`), possibly fewer than
    /// the groups
    pub names: Vec<String>,
}

impl XkbGroups {
    /// Number of groups of the keyboard (the largest of its keys, 1..=4)
    pub fn count(&self) -> usize {
        self.keys
            .iter()
            .map(Vec::len)
            .max()
            .unwrap_or(0)
            .clamp(1, 4)
    }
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
            // The XKB groups follow, as X.Org converts a changed core
            // mapping (the old group widths stand for explicit key types)
            if let Some(groups) = self.groups.as_mut() {
                if let Some(key) = groups.keys.get_mut(kc - self.min_keycode as usize) {
                    let widths: Vec<usize> = key.iter().map(Vec::len).collect();
                    *key = groups_from_core(chunk, &widths);
                }
            }
        }
    }

    /// Core mapping of XKB groups ([`core_from_groups`]), starting at
    /// keycode 8
    pub fn from_groups(groups: XkbGroups) -> KeyboardMapping {
        let (per, keysyms) = core_from_groups(&groups.keys);
        KeyboardMapping {
            min_keycode: 8,
            keysyms_per_keycode: per as u8,
            keysyms,
            four_level: false,
            groups: Some(groups),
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
                groups: None,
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

#[path = "keysym_table.rs"]
mod keysym_table;

/// The key types XKB reports (the canonical types and the four-level types
/// of xkeyboard-config); the discriminant is the key type index
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyType {
    OneLevel = 0,
    TwoLevel = 1,
    Alphabetic = 2,
    Keypad = 3,
    FourLevel = 4,
    FourLevelAlphabetic = 5,
    FourLevelSemialphabetic = 6,
}

impl KeyType {
    /// Number of shift levels
    pub fn levels(self) -> usize {
        match self {
            KeyType::OneLevel => 1,
            KeyType::TwoLevel | KeyType::Alphabetic | KeyType::Keypad => 2,
            _ => 4,
        }
    }
}

fn is_keypad(s: u32) -> bool {
    (0xff80..=0xffbd).contains(&s)
}

/// Key type and level keysyms of one group from the keysyms of its first
/// four levels (missing levels are NoSymbol), the way xkbcommon picks
/// automatic key types: levels 3/4 equal to levels 1/2 add nothing (e.g.
/// `[ 1, exclam, 1, exclam ]`), a level 2 equal to level 1 makes a
/// one-level key, a lowercase/uppercase pair is alphabetic. The keysyms
/// returned are as many as the type has levels.
pub fn classify_group(levels: &[u32]) -> (KeyType, Vec<u32>) {
    let at = |i: usize| levels.get(i).copied().unwrap_or(0);
    let (s0, s1, mut s2, mut s3) = (at(0), at(1), at(2), at(3));
    if (s2, s3) == (s0, s1) {
        (s2, s3) = (0, 0);
    }
    let keypad = is_keypad(s0) || is_keypad(s1);
    if (s2 != 0 || s3 != 0) && !keypad {
        let kt = match (is_lower_upper(s0, s1), is_lower_upper(s2, s3)) {
            (true, true) => KeyType::FourLevelAlphabetic,
            (true, false) => KeyType::FourLevelSemialphabetic,
            _ => KeyType::FourLevel,
        };
        return (kt, vec![s0, s1, s2, s3]);
    }
    if s0 == 0 && s1 == 0 {
        (KeyType::OneLevel, Vec::new())
    } else if s1 == 0 || s1 == s0 {
        (KeyType::OneLevel, vec![s0])
    } else if keypad {
        (KeyType::Keypad, vec![s0, s1])
    } else if is_lower_upper(s0, s1) {
        (KeyType::Alphabetic, vec![s0, s1])
    } else {
        (KeyType::TwoLevel, vec![s0, s1])
    }
}

/// Is `up` the uppercase keysym of the lowercase keysym `lo`?
pub fn is_lower_upper(lo: u32, up: u32) -> bool {
    let (Some(l), Some(u)) = (keysym_to_char(lo), keysym_to_char(up)) else {
        return false;
    };
    if l == u {
        return false;
    }
    let mut upper = l.to_uppercase();
    let mut lower = u.to_lowercase();
    upper.next() == Some(u) && upper.next().is_none() && lower.next() == Some(l)
}

/// The printable character a keysym types, if it stands for exactly one:
/// Latin-1 keysyms, Unicode keysyms (0x01000000 + code point) and the
/// legacy keysyms keysymdef.h maps to a code point
pub fn keysym_to_char(sym: u32) -> Option<char> {
    let cp = match sym {
        0x20..=0x7e | 0xa0..=0xff => sym,
        0x0100_0100..=0x0110_ffff => sym & 0x00ff_ffff,
        _ => {
            let table = keysym_table::KEYSYM_UNICODE;
            let i = table.binary_search_by_key(&sym, |&(k, _)| k).ok()?;
            table[i].1
        }
    };
    char::from_u32(cp).filter(|c| !c.is_control())
}

/// Keysym of an XKB / Xlib keysym name: the names of keysymdef.h,
/// XF86keysym.h and the vendor headers, Unicode `Uxxxx` (also `U+xxxx`)
/// and hexadecimal `0x...`. None for unknown names.
#[cfg_attr(
    not(all(feature = "backend-wayland", unix, not(target_os = "macos"))),
    allow(dead_code)
)]
pub fn keysym_from_name(name: &str) -> Option<u32> {
    let table = keysym_table::KEYSYM_NAMES;
    if let Ok(i) = table.binary_search_by(|&(n, _)| n.as_bytes().cmp(name.as_bytes())) {
        return Some(table[i].1);
    }
    if let Some(hex) = name.strip_prefix("0x") {
        return u32::from_str_radix(hex, 16)
            .ok()
            .filter(|&v| v <= 0x1fff_ffff);
    }
    let hex = name.strip_prefix("U+").or_else(|| name.strip_prefix('U'))?;
    if hex.is_empty() || hex.len() > 8 || !hex.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    let cp = u32::from_str_radix(hex, 16).ok()?;
    // Like xkbcommon: control characters have no keysym, Latin-1 code
    // points are their own keysyms
    match cp {
        0..=0x1f | 0x7f..=0x9f => None,
        0x20..=0xff => Some(cp),
        0x100..=0x10_ffff => Some(0x0100_0000 | cp),
        _ => None,
    }
}

/// Core keyboard mapping of XKB groups, as X.Org converts its XKB keymap
/// (xkbUtils.c `XkbGetCoreMap`, XKB protocol section 12.4): group 1
/// levels 1-2, group 2 levels 1-2, then the further levels of group 1,
/// those of group 2, and groups 3 and 4. A one-group key is replicated
/// into every group (`ABABCDECDE` for levels ABCDE). Returns (keysyms per
/// keycode, keysyms) for `keys` (keycodes from 8).
pub fn core_from_groups(keys: &[Vec<Vec<u32>>]) -> (usize, Vec<u32>) {
    let mut width = 0usize;
    let mut max_g1 = 0usize;
    let mut max_groups = 0usize;
    for groups in keys {
        let w = |g: usize| groups.get(g).map(Vec::len).unwrap_or(0);
        let n = groups.len();
        let mut tmp = 0;
        if n > 0 {
            tmp += if w(0) <= 2 { 2 } else { w(0) + 2 };
            max_g1 = max_g1.max(w(0));
        }
        if n > 1 {
            if tmp <= 2 {
                tmp += w(1).max(2);
            } else if w(1) > 2 {
                tmp += w(1) - 2;
            }
        }
        tmp += (2..n.min(4)).map(w).sum::<usize>();
        width = width.max(tmp);
        max_groups = max_groups.max(n);
    }
    width = width.max(max_groups * max_g1).max(2);
    let mut out = vec![0u32; keys.len() * width];
    for (k, groups) in keys.iter().enumerate() {
        let core = &mut out[k * width..(k + 1) * width];
        let n = groups.len().min(4);
        let mut n_out = 2;
        if n > 0 {
            let g = &groups[0];
            for (i, &s) in g.iter().enumerate() {
                core[if i < 2 { i } else { 2 + i }] = s;
            }
            if g.len() > 2 {
                n_out = g.len();
            }
        }
        if n == 1 {
            let g = &groups[0];
            let gw = g.len();
            if gw > 0 && width >= 3 {
                core[2] = core[0];
            }
            if gw > 1 && width >= 4 {
                core[3] = core[1];
            }
            let mut idx = 2 + gw;
            while gw > 2 && idx < width && idx < gw * 2 {
                core[idx] = core[idx - gw + 2];
                idx += 1;
            }
            let mut idx = (2 * gw).max(4);
            for _ in 3..=max_groups {
                for &s in g {
                    if idx >= width {
                        break;
                    }
                    core[idx] = s;
                    idx += 1;
                }
            }
        }
        n_out += 2;
        if n > 1 {
            let g = &groups[1];
            for (i, &s) in g.iter().enumerate() {
                if i < 2 {
                    core[2 + i] = s;
                } else {
                    core[n_out + i - 2] = s;
                }
            }
            if g.len() > 2 {
                n_out += g.len() - 2;
            }
        }
        for g in groups.iter().take(n).skip(2) {
            for &s in g {
                core[n_out] = s;
                n_out += 1;
            }
        }
    }
    (width, out)
}

/// XKB groups of a key from its core keysyms, as X.Org converts a core
/// mapping change (XKBMisc.c `XkbKeyTypesForCoreSymbols`); `widths` are the
/// level counts of the key's groups so far, which keep their levels.
pub fn groups_from_core(core: &[u32], widths: &[usize]) -> Vec<Vec<u32>> {
    let sym = |i: usize| core.get(i).copied().unwrap_or(0);
    let width = |g: usize| widths.get(g).copied().unwrap_or(2).max(2);
    let (w1, w2) = (width(0), width(1));
    let mut g1 = vec![sym(0), sym(1)];
    g1.extend((2..w1).map(|i| sym(2 + i)));
    let mut g2 = vec![sym(2), sym(3)];
    g2.extend((2..w2).map(|i| sym(w1 + i)));
    // A one-group key replicated into group 2 (ABABCDECDE)
    let replicated = widths.len() <= 1
        && g2[..2] == g1[..2]
        && (2..w1).all(|i| matches!(sym(i + w1), 0) || sym(i + w1) == sym(2 + i));
    let mut groups = vec![g1];
    if !replicated {
        groups.push(g2);
        let mut next = w1 + w2;
        for &w in widths.iter().take(4).skip(2) {
            let w = w.max(1);
            groups.push((0..w).map(|i| sym(next + i)).collect());
            next += w;
        }
        if widths.len() <= 2 && next < core.len() && core[next..].iter().any(|&s| s != 0) {
            groups.push(core[next..].iter().take(4).copied().collect());
        }
    }
    let mut groups: Vec<Vec<u32>> = groups.iter().map(|g| classify_group(g).1).collect();
    while groups.last().is_some_and(Vec::is_empty) {
        groups.pop();
    }
    // An empty group 2 takes group 1's keysyms; identical groups are one
    if groups.len() > 1 && groups[1].is_empty() {
        groups[1] = groups[0].clone();
    }
    if groups.iter().all(|g| *g == groups[0]) {
        groups.truncate(1);
    }
    groups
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

    #[test]
    fn keysym_names() {
        let n = keysym_from_name;
        assert_eq!(n("a"), Some(0x61));
        assert_eq!(n("eacute"), Some(0xe9));
        assert_eq!(n("NoSymbol"), Some(0));
        assert_eq!(n("VoidSymbol"), Some(0xffffff));
        assert_eq!(n("F12"), Some(0xffc9));
        assert_eq!(n("F35"), Some(0xffe0));
        assert_eq!(n("KP_7"), Some(0xffb7));
        // Cyrillic, Greek
        assert_eq!(n("Cyrillic_ef"), Some(0x6c6));
        assert_eq!(n("Cyrillic_EF"), Some(0x6e6));
        assert_eq!(n("Cyrillic_io"), Some(0x6a3));
        assert_eq!(n("Ukrainian_ghe_with_upturn"), Some(0x6ad));
        assert_eq!(n("numerosign"), Some(0x6b0));
        assert_eq!(n("Greek_alpha"), Some(0x7e1));
        assert_eq!(n("Greek_OMEGA"), Some(0x7d9));
        assert_eq!(n("Greek_finalsmallsigma"), Some(0x7f3));
        // Dead keys
        assert_eq!(n("dead_circumflex"), Some(0xfe52));
        assert_eq!(n("dead_acute"), Some(0xfe51));
        assert_eq!(n("dead_belowdot"), Some(0xfe60));
        assert_eq!(n("dead_greek"), Some(0xfe8c));
        assert_eq!(n("dead_perispomeni"), Some(0xfe53));
        // XF86 media and vendor keys
        assert_eq!(n("XF86AudioPlay"), Some(0x1008ff14));
        assert_eq!(n("XF86AudioMute"), Some(0x1008ff12));
        assert_eq!(n("XF86MonBrightnessUp"), Some(0x1008ff02));
        assert_eq!(n("XF86Switch_VT_1"), Some(0x1008fe01));
        assert_eq!(n("SunCopy"), Some(0x1005ff72));
        // Others
        assert_eq!(n("Hangul"), Some(0xff31));
        assert_eq!(n("ISO_Next_Group"), Some(0xfe08));
        assert_eq!(n("Arabic_alef"), Some(0x5c7));
        assert_eq!(n("hebrew_aleph"), Some(0xce0));
        assert_eq!(n("Thai_kokai"), Some(0xda1));
        assert_eq!(n("kana_A"), Some(0x4b1));
        assert_eq!(n("EuroSign"), Some(0x20ac));
        // Numeric forms
        assert_eq!(n("U20AC"), Some(0x10020ac));
        assert_eq!(n("U+20AC"), Some(0x10020ac));
        assert_eq!(n("U0041"), Some(0x41));
        assert_eq!(n("U0444"), Some(0x1000444));
        assert_eq!(n("U1F600"), Some(0x101f600));
        assert_eq!(n("U0007"), None);
        assert_eq!(n("U110000"), None);
        assert_eq!(n("0x1008ff12"), Some(0x1008ff12));
        assert_eq!(n("0x6c6"), Some(0x6c6));
        // Unknown names; case matters
        assert_eq!(n("XF86Unknown"), None);
        assert_eq!(n("cyrillic_ef"), None);
        assert_eq!(n("U"), Some(0x55));
        assert_eq!(n(""), None);
    }

    #[test]
    fn keysym_case() {
        assert_eq!(keysym_to_char(0x6c6), Some('ф'));
        assert_eq!(keysym_to_char(0x1000444), Some('ф'));
        assert_eq!(keysym_to_char(0xff1b), None);
        assert!(is_lower_upper(0x61, 0x41));
        assert!(is_lower_upper(0xe9, 0xc9));
        assert!(is_lower_upper(0x6c6, 0x6e6)); // Cyrillic ef
        assert!(is_lower_upper(0x7e1, 0x7c1)); // Greek alpha
        assert!(is_lower_upper(0x1b3, 0x1a3)); // l/L stroke
        assert!(!is_lower_upper(0x41, 0x61));
        assert!(!is_lower_upper(0x31, 0x21));
        assert!(!is_lower_upper(0xdf, 0xdf)); // ssharp
        assert!(!is_lower_upper(0xf7, 0xd7)); // division, multiply
    }

    #[test]
    fn group_classification() {
        use KeyType::*;
        assert_eq!(classify_group(&[]), (OneLevel, vec![]));
        assert_eq!(classify_group(&[0xff1b]), (OneLevel, vec![0xff1b]));
        assert_eq!(
            classify_group(&[0xffbe, 0xffbe, 0xffbe, 0xffbe]).0,
            OneLevel
        );
        assert_eq!(classify_group(&[0x6c6, 0x6e6]).0, Alphabetic);
        assert_eq!(
            classify_group(&[0x31, 0x21, 0x31, 0x21]),
            (TwoLevel, vec![0x31, 0x21])
        );
        assert_eq!(classify_group(&[0xff95, 0xffb7]).0, Keypad);
        assert_eq!(
            classify_group(&[0x65, 0x45, 0x20ac, 0xa2]).0,
            FourLevelSemialphabetic
        );
        assert_eq!(
            classify_group(&[0x61, 0x41, 0xe6, 0xc6]).0,
            FourLevelAlphabetic
        );
        assert_eq!(classify_group(&[0x3c, 0x3e, 0x7c, 0xa6]).0, FourLevel);
        assert_eq!(FourLevel.levels(), 4);
    }

    #[test]
    fn core_conversion_like_xorg() {
        // One group, four levels: ABABCD (X.Org shows `e E e E EuroSign cent`)
        let keys = vec![
            vec![vec![0x65, 0x45, 0x20ac, 0xa2]],
            vec![vec![0xff1b]],
            vec![],
        ];
        let (per, core) = core_from_groups(&keys);
        assert_eq!(per, 6);
        assert_eq!(&core[..6], &[0x65, 0x45, 0x65, 0x45, 0x20ac, 0xa2]);
        assert_eq!(&core[6..12], &[0xff1b, 0, 0xff1b, 0, 0, 0]);
        assert_eq!(&core[12..], &[0; 6]);
        // Two groups
        let keys = vec![
            vec![vec![0x61, 0x41], vec![0x6c6, 0x6e6]],
            vec![vec![0x3c, 0x3e, 0x7c, 0xa6], vec![0x2f, 0x7c]],
            vec![
                vec![0x71, 0x51, 0x40, 0x7d9],
                vec![0x6ca, 0x6ea, 0x40, 0x7d9],
            ],
        ];
        let (per, core) = core_from_groups(&keys);
        assert_eq!(per, 8);
        assert_eq!(&core[..8], &[0x61, 0x41, 0x6c6, 0x6e6, 0, 0, 0, 0]);
        assert_eq!(&core[8..16], &[0x3c, 0x3e, 0x2f, 0x7c, 0x7c, 0xa6, 0, 0]);
        assert_eq!(
            &core[16..],
            &[0x71, 0x51, 0x6ca, 0x6ea, 0x40, 0x7d9, 0x40, 0x7d9]
        );
        // One-group keys on a three-group keyboard: ABABCDECDE.. AB
        let keys = vec![
            vec![vec![0x61, 0x41]],
            vec![vec![0x62, 0x42], vec![0x63, 0x43], vec![0x64, 0x44]],
        ];
        let (per, core) = core_from_groups(&keys);
        assert_eq!(per, 6);
        assert_eq!(&core[..6], &[0x61, 0x41, 0x61, 0x41, 0x61, 0x41]);
        assert_eq!(&core[6..], &[0x62, 0x42, 0x63, 0x43, 0x64, 0x44]);
    }

    #[test]
    fn core_changes_update_the_groups() {
        // A two-group keyboard
        let mut m = KeyboardMapping::from_groups(XkbGroups {
            keys: vec![
                vec![vec![0x61, 0x41], vec![0x6c6, 0x6e6]],
                vec![vec![0x65, 0x45, 0x20ac, 0xa2]],
            ],
            names: vec![],
        });
        assert_eq!(m.keysyms_per_keycode, 8);
        // Changing the core row of a two-group key changes both groups
        m.change(8, 4, &[0x62, 0x42, 0x6c9, 0x6e9]);
        let g = m.groups.as_ref().unwrap();
        assert_eq!(g.keys[0], vec![vec![0x62, 0x42], vec![0x6c9, 0x6e9]]);
        // The four-level one-group key keeps its levels 3/4
        m.change(9, 6, &[0x66, 0x46, 0x66, 0x46, 0xe6, 0xc6]);
        let g = m.groups.as_ref().unwrap();
        assert_eq!(g.keys[1], vec![vec![0x66, 0x46, 0xe6, 0xc6]]);
        // xmodmap's `keycode 9 = x X`: one two-level group
        m.change(9, 2, &[0x78, 0x58]);
        assert_eq!(m.groups.as_ref().unwrap().keys[1], vec![vec![0x78, 0x58]]);
        // Two different pairs make two groups
        m.change(9, 4, &[0x78, 0x58, 0x6d4, 0x6f4]);
        assert_eq!(
            m.groups.as_ref().unwrap().keys[1],
            vec![vec![0x78, 0x58], vec![0x6d4, 0x6f4]]
        );
    }
}
