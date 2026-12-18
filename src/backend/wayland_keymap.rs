//! Compositor keymap -> X keyboard layout
//!
//! Wayland compositors send their keymap as XKB text (`xkb_keymap { ... }`,
//! format `xkb_v1`); key events carry evdev key codes, and XKB keycodes are
//! evdev + 8, exactly the X keycodes the backend reports. This module reads
//! the keycode names (`xkb_keycodes`), the group 1 symbols (`xkb_symbols`)
//! and the modifier map and builds the core keyboard and modifier mappings
//! from them, so that a layout other than US (or a virtual keyboard with its
//! own keycodes) produces the right keysyms in X clients.
//!
//! The first four shift levels of group 1 are mapped: four keysyms per
//! keycode (base, Shift, AltGr, AltGr+Shift), marked `four_level` so that
//! XKB reports them with four-level key types (the level 3 modifier is the
//! one the keymap binds ISO_Level3_Shift to, Mod5 in the standard keymaps).
//! Core clients see levels 3/4 in the group 2 columns, selected by the
//! modifier holding Mode_switch (Mod5 with xkeyboard-config's `<MDSW>`).
//! Keysym names outside the table below keep the default (US) keysym of
//! the keycode when there is one.

use super::{KeyboardLayout, KeyboardMapping, ModifierMapping};
use std::collections::HashMap;

/// Keysyms per keycode in the generated mapping
const PER: usize = 4;

/// Build an X keyboard layout from an XKB text keymap. None if the text has
/// no keycodes or symbols (not an XKB keymap).
pub fn layout_from_xkb(text: &str) -> Option<KeyboardLayout> {
    let keycodes = section(text, "xkb_keycodes")?;
    let symbols = section(text, "xkb_symbols")?;
    let codes = parse_keycodes(keycodes);
    if codes.is_empty() {
        return None;
    }
    let default = KeyboardLayout::default();
    let mut keysyms = vec![0u32; 248 * PER];
    let mut any = false;
    let mut modmap: [Vec<u8>; 8] = Default::default();
    let mut statements = symbols.split(';').peekable();
    while let Some(stmt) = statements.next() {
        let stmt = stmt.trim();
        if let Some(rest) = stmt.strip_prefix("key ") {
            // `key <NAME> { ... };` the body may contain `;`-free lists only
            // in practice, but join until the braces balance to be safe
            let mut body = rest.to_string();
            while body.matches('{').count() > body.matches('}').count() {
                match statements.next() {
                    Some(more) => {
                        body.push(';');
                        body.push_str(more);
                    }
                    None => break,
                }
            }
            let Some(name) = key_name(&body) else {
                continue;
            };
            let Some(&kc) = codes.get(name) else {
                continue;
            };
            if !(8..=255).contains(&kc) {
                continue;
            }
            let Some(names) = group1_symbols(&body) else {
                continue;
            };
            let i = (kc as usize - 8) * PER;
            let fallback = default.mapping.keysyms(kc as u8);
            for (level, name) in names.iter().take(PER).enumerate() {
                let sym = keysym_from_name(name)
                    .or_else(|| fallback.get(level).copied().filter(|&s| s != 0))
                    .unwrap_or(0);
                keysyms[i + level] = sym;
            }
            // A single level applies to Shift too (like Xorg's core mapping
            // of ONE_LEVEL keys)
            if names.len() == 1 {
                keysyms[i + 1] = keysyms[i];
            }
            // Levels 3/4 equal to levels 1/2 add nothing (e.g. `[ 1, exclam,
            // 1, exclam ]` of some keypad and digit keys)
            if keysyms[i + 2..i + 4] == keysyms[i..i + 2] {
                keysyms[i + 2] = 0;
                keysyms[i + 3] = 0;
            }
            any |= keysyms[i] != 0;
        } else if let Some(rest) = stmt.strip_prefix("modifier_map ") {
            let (mod_name, list) = match rest.split_once('{') {
                Some((m, l)) => (m.trim(), l.trim_end_matches('}')),
                None => continue,
            };
            let Some(index) = modifier_index(mod_name) else {
                continue;
            };
            for item in list.split(',') {
                let item = item.trim().trim_end_matches('}').trim();
                let kc = if let Some(n) = item.strip_prefix('<') {
                    codes.get(n.trim_end_matches('>')).copied()
                } else {
                    // A keysym name: every key whose first level is that keysym
                    keysym_from_name(item).and_then(|sym| {
                        (0..248)
                            .find(|&k| keysyms[k * PER] == sym)
                            .map(|k| k as u32 + 8)
                    })
                };
                if let Some(kc) = kc.filter(|kc| (8..=255).contains(kc)) {
                    if !modmap[index].contains(&(kc as u8)) {
                        modmap[index].push(kc as u8);
                    }
                }
            }
        }
    }
    if !any {
        return None;
    }
    let per_mod = modmap.iter().map(Vec::len).max().unwrap_or(0).max(1);
    let mut mod_keycodes = vec![0u8; 8 * per_mod];
    for (m, kcs) in modmap.iter().enumerate() {
        mod_keycodes[m * per_mod..m * per_mod + kcs.len()].copy_from_slice(kcs);
    }
    let modifiers = if modmap.iter().all(Vec::is_empty) {
        default.modifiers
    } else {
        ModifierMapping {
            keycodes_per_modifier: per_mod as u8,
            keycodes: mod_keycodes,
        }
    };
    Some(KeyboardLayout {
        mapping: KeyboardMapping {
            min_keycode: 8,
            keysyms_per_keycode: PER as u8,
            keysyms,
            four_level: true,
        },
        modifiers,
    })
}

/// Body of the first `name "..." { ... };` section (without the braces)
fn section<'a>(text: &'a str, name: &str) -> Option<&'a str> {
    let start = text.find(name)?;
    let open = start + text[start..].find('{')?;
    let mut depth = 0usize;
    for (i, c) in text[open..].char_indices() {
        match c {
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    return Some(&text[open + 1..open + i]);
                }
            }
            _ => {}
        }
    }
    None
}

/// `<NAME> = 38;` and `alias <A> = <B>;` entries of xkb_keycodes
fn parse_keycodes(body: &str) -> HashMap<String, u32> {
    let mut codes = HashMap::new();
    let mut aliases = Vec::new();
    for stmt in body.split(';') {
        let stmt = stmt.trim();
        let (alias, stmt) = match stmt.strip_prefix("alias") {
            Some(rest) => (true, rest.trim()),
            None => (false, stmt),
        };
        let Some((lhs, rhs)) = stmt.split_once('=') else {
            continue;
        };
        let (lhs, rhs) = (lhs.trim(), rhs.trim());
        let Some(name) = lhs.strip_prefix('<').and_then(|n| n.strip_suffix('>')) else {
            continue;
        };
        if alias {
            if let Some(target) = rhs.strip_prefix('<').and_then(|n| n.strip_suffix('>')) {
                aliases.push((name.to_string(), target.to_string()));
            }
        } else if let Ok(kc) = rhs.parse::<u32>() {
            codes.insert(name.to_string(), kc);
        }
    }
    for (alias, target) in aliases {
        if let Some(&kc) = codes.get(&target) {
            codes.entry(alias).or_insert(kc);
        }
    }
    codes
}

/// `NAME` of a `<NAME> { ... }` key statement
fn key_name(body: &str) -> Option<&str> {
    let body = body.trim_start();
    let rest = body.strip_prefix('<')?;
    let end = rest.find('>')?;
    Some(&rest[..end])
}

/// Keysym names of group 1: `symbols[Group1] = [ a, A ]` or the first bare
/// `[ a, A ]` list of the key body
fn group1_symbols(body: &str) -> Option<Vec<String>> {
    let lower = body.to_ascii_lowercase();
    let list_start = match lower
        .find("symbols[group1]")
        .or_else(|| lower.find("symbols[1]"))
    {
        Some(p) => {
            let index_end = p + body[p..].find(']')? + 1;
            index_end + body[index_end..].find('[')?
        }
        // A bare list follows `{` or `,` (lists after `=` are values of
        // other fields, `xxx[` are indices)
        None => body.char_indices().find_map(|(i, c)| {
            (c == '['
                && matches!(
                    body[..i].trim_end().chars().next_back(),
                    Some('{') | Some(',')
                ))
            .then_some(i)
        })?,
    };
    let end = list_start + body[list_start..].find(']')?;
    let list = &body[list_start + 1..end];
    let names: Vec<String> = list
        .split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    (!names.is_empty()).then_some(names)
}

/// Core modifier index of an XKB real modifier name
fn modifier_index(name: &str) -> Option<usize> {
    match name.trim().to_ascii_lowercase().as_str() {
        "shift" => Some(0),
        "lock" => Some(1),
        "control" => Some(2),
        "mod1" => Some(3),
        "mod2" => Some(4),
        "mod3" => Some(5),
        "mod4" => Some(6),
        "mod5" => Some(7),
        _ => None,
    }
}

/// Keysym value of an XKB keysym name: Latin-1 names, Unicode `Uxxxx`,
/// hexadecimal `0x...`, and the common function, keypad, modifier and dead
/// key names. None for unknown names.
pub fn keysym_from_name(name: &str) -> Option<u32> {
    if name == "NoSymbol" {
        return Some(0);
    }
    let bytes = name.as_bytes();
    if bytes.len() == 1 && bytes[0].is_ascii_graphic() {
        return Some(bytes[0] as u32);
    }
    if let Some(hex) = name.strip_prefix("0x") {
        return u32::from_str_radix(hex, 16).ok();
    }
    if let Some(hex) = name.strip_prefix('U') {
        if hex.len() >= 4 && hex.chars().all(|c| c.is_ascii_hexdigit()) {
            let cp = u32::from_str_radix(hex, 16).ok()?;
            // Latin-1 code points are their own keysyms
            return Some(
                if (0x20..=0x7e).contains(&cp) || (0xa0..=0xff).contains(&cp) {
                    cp
                } else {
                    0x0100_0000 | cp
                },
            );
        }
    }
    if let Some(n) = name.strip_prefix('F') {
        if let Ok(n) = n.parse::<u32>() {
            if (1..=35).contains(&n) {
                return Some(0xffbe + n - 1);
            }
        }
    }
    if let Some(n) = name.strip_prefix("KP_") {
        if let Ok(d) = n.parse::<u32>() {
            if d <= 9 {
                return Some(0xffb0 + d);
            }
        }
    }
    if let Some(&(_, v)) = LATIN1.iter().find(|(n, _)| *n == name) {
        return Some(v);
    }
    NAMED.iter().find(|(n, _)| *n == name).map(|&(_, v)| v)
}

/// Latin-1 keysym names (keysymdef.h), values equal to the code point
const LATIN1: &[(&str, u32)] = &[
    ("space", 0x20),
    ("exclam", 0x21),
    ("quotedbl", 0x22),
    ("numbersign", 0x23),
    ("dollar", 0x24),
    ("percent", 0x25),
    ("ampersand", 0x26),
    ("apostrophe", 0x27),
    ("quoteright", 0x27),
    ("parenleft", 0x28),
    ("parenright", 0x29),
    ("asterisk", 0x2a),
    ("plus", 0x2b),
    ("comma", 0x2c),
    ("minus", 0x2d),
    ("period", 0x2e),
    ("slash", 0x2f),
    ("colon", 0x3a),
    ("semicolon", 0x3b),
    ("less", 0x3c),
    ("equal", 0x3d),
    ("greater", 0x3e),
    ("question", 0x3f),
    ("at", 0x40),
    ("bracketleft", 0x5b),
    ("backslash", 0x5c),
    ("bracketright", 0x5d),
    ("asciicircum", 0x5e),
    ("underscore", 0x5f),
    ("grave", 0x60),
    ("quoteleft", 0x60),
    ("braceleft", 0x7b),
    ("bar", 0x7c),
    ("braceright", 0x7d),
    ("asciitilde", 0x7e),
    ("nobreakspace", 0xa0),
    ("exclamdown", 0xa1),
    ("cent", 0xa2),
    ("sterling", 0xa3),
    ("currency", 0xa4),
    ("yen", 0xa5),
    ("brokenbar", 0xa6),
    ("section", 0xa7),
    ("diaeresis", 0xa8),
    ("copyright", 0xa9),
    ("ordfeminine", 0xaa),
    ("guillemotleft", 0xab),
    ("guillemetleft", 0xab),
    ("notsign", 0xac),
    ("hyphen", 0xad),
    ("registered", 0xae),
    ("macron", 0xaf),
    ("degree", 0xb0),
    ("plusminus", 0xb1),
    ("twosuperior", 0xb2),
    ("threesuperior", 0xb3),
    ("acute", 0xb4),
    ("mu", 0xb5),
    ("paragraph", 0xb6),
    ("periodcentered", 0xb7),
    ("cedilla", 0xb8),
    ("onesuperior", 0xb9),
    ("masculine", 0xba),
    ("ordmasculine", 0xba),
    ("guillemotright", 0xbb),
    ("guillemetright", 0xbb),
    ("onequarter", 0xbc),
    ("onehalf", 0xbd),
    ("threequarters", 0xbe),
    ("questiondown", 0xbf),
    ("Agrave", 0xc0),
    ("Aacute", 0xc1),
    ("Acircumflex", 0xc2),
    ("Atilde", 0xc3),
    ("Adiaeresis", 0xc4),
    ("Aring", 0xc5),
    ("AE", 0xc6),
    ("Ccedilla", 0xc7),
    ("Egrave", 0xc8),
    ("Eacute", 0xc9),
    ("Ecircumflex", 0xca),
    ("Ediaeresis", 0xcb),
    ("Igrave", 0xcc),
    ("Iacute", 0xcd),
    ("Icircumflex", 0xce),
    ("Idiaeresis", 0xcf),
    ("ETH", 0xd0),
    ("Eth", 0xd0),
    ("Ntilde", 0xd1),
    ("Ograve", 0xd2),
    ("Oacute", 0xd3),
    ("Ocircumflex", 0xd4),
    ("Otilde", 0xd5),
    ("Odiaeresis", 0xd6),
    ("multiply", 0xd7),
    ("Oslash", 0xd8),
    ("Ooblique", 0xd8),
    ("Ugrave", 0xd9),
    ("Uacute", 0xda),
    ("Ucircumflex", 0xdb),
    ("Udiaeresis", 0xdc),
    ("Yacute", 0xdd),
    ("THORN", 0xde),
    ("Thorn", 0xde),
    ("ssharp", 0xdf),
    ("agrave", 0xe0),
    ("aacute", 0xe1),
    ("acircumflex", 0xe2),
    ("atilde", 0xe3),
    ("adiaeresis", 0xe4),
    ("aring", 0xe5),
    ("ae", 0xe6),
    ("ccedilla", 0xe7),
    ("egrave", 0xe8),
    ("eacute", 0xe9),
    ("ecircumflex", 0xea),
    ("ediaeresis", 0xeb),
    ("igrave", 0xec),
    ("iacute", 0xed),
    ("icircumflex", 0xee),
    ("idiaeresis", 0xef),
    ("eth", 0xf0),
    ("ntilde", 0xf1),
    ("ograve", 0xf2),
    ("oacute", 0xf3),
    ("ocircumflex", 0xf4),
    ("otilde", 0xf5),
    ("odiaeresis", 0xf6),
    ("division", 0xf7),
    ("oslash", 0xf8),
    ("ooblique", 0xf8),
    ("ugrave", 0xf9),
    ("uacute", 0xfa),
    ("ucircumflex", 0xfb),
    ("udiaeresis", 0xfc),
    ("yacute", 0xfd),
    ("thorn", 0xfe),
    ("ydiaeresis", 0xff),
];

/// Function, cursor, keypad, modifier and dead keys (keysymdef.h)
const NAMED: &[(&str, u32)] = &[
    ("BackSpace", 0xff08),
    ("Tab", 0xff09),
    ("Linefeed", 0xff0a),
    ("Clear", 0xff0b),
    ("Return", 0xff0d),
    ("Pause", 0xff13),
    ("Scroll_Lock", 0xff14),
    ("Sys_Req", 0xff15),
    ("Escape", 0xff1b),
    ("Delete", 0xffff),
    ("Multi_key", 0xff20),
    ("Kanji", 0xff21),
    ("Muhenkan", 0xff22),
    ("Henkan_Mode", 0xff23),
    ("Henkan", 0xff23),
    ("Romaji", 0xff24),
    ("Hiragana", 0xff25),
    ("Katakana", 0xff26),
    ("Hiragana_Katakana", 0xff27),
    ("Zenkaku_Hankaku", 0xff2a),
    ("Hangul", 0xff31),
    ("Hangul_Hanja", 0xff34),
    ("Home", 0xff50),
    ("Left", 0xff51),
    ("Up", 0xff52),
    ("Right", 0xff53),
    ("Down", 0xff54),
    ("Prior", 0xff55),
    ("Page_Up", 0xff55),
    ("Next", 0xff56),
    ("Page_Down", 0xff56),
    ("End", 0xff57),
    ("Begin", 0xff58),
    ("Select", 0xff60),
    ("Print", 0xff61),
    ("Execute", 0xff62),
    ("Insert", 0xff63),
    ("Undo", 0xff65),
    ("Redo", 0xff66),
    ("Menu", 0xff67),
    ("Find", 0xff68),
    ("Cancel", 0xff69),
    ("Help", 0xff6a),
    ("Break", 0xff6b),
    ("Mode_switch", 0xff7e),
    ("script_switch", 0xff7e),
    ("Num_Lock", 0xff7f),
    ("KP_Space", 0xff80),
    ("KP_Tab", 0xff89),
    ("KP_Enter", 0xff8d),
    ("KP_F1", 0xff91),
    ("KP_F2", 0xff92),
    ("KP_F3", 0xff93),
    ("KP_F4", 0xff94),
    ("KP_Home", 0xff95),
    ("KP_Left", 0xff96),
    ("KP_Up", 0xff97),
    ("KP_Right", 0xff98),
    ("KP_Down", 0xff99),
    ("KP_Prior", 0xff9a),
    ("KP_Page_Up", 0xff9a),
    ("KP_Next", 0xff9b),
    ("KP_Page_Down", 0xff9b),
    ("KP_End", 0xff9c),
    ("KP_Begin", 0xff9d),
    ("KP_Insert", 0xff9e),
    ("KP_Delete", 0xff9f),
    ("KP_Equal", 0xffbd),
    ("KP_Multiply", 0xffaa),
    ("KP_Add", 0xffab),
    ("KP_Separator", 0xffac),
    ("KP_Subtract", 0xffad),
    ("KP_Decimal", 0xffae),
    ("KP_Divide", 0xffaf),
    ("Shift_L", 0xffe1),
    ("Shift_R", 0xffe2),
    ("Control_L", 0xffe3),
    ("Control_R", 0xffe4),
    ("Caps_Lock", 0xffe5),
    ("Shift_Lock", 0xffe6),
    ("Meta_L", 0xffe7),
    ("Meta_R", 0xffe8),
    ("Alt_L", 0xffe9),
    ("Alt_R", 0xffea),
    ("Super_L", 0xffeb),
    ("Super_R", 0xffec),
    ("Hyper_L", 0xffed),
    ("Hyper_R", 0xffee),
    ("ISO_Lock", 0xfe01),
    ("ISO_Level2_Latch", 0xfe02),
    ("ISO_Level3_Shift", 0xfe03),
    ("ISO_Level3_Latch", 0xfe04),
    ("ISO_Level3_Lock", 0xfe05),
    ("ISO_Group_Shift", 0xff7e),
    ("ISO_Group_Latch", 0xfe06),
    ("ISO_Group_Lock", 0xfe07),
    ("ISO_Next_Group", 0xfe08),
    ("ISO_Prev_Group", 0xfe0a),
    ("ISO_First_Group", 0xfe0c),
    ("ISO_Last_Group", 0xfe0e),
    ("ISO_Level5_Shift", 0xfe11),
    ("ISO_Level5_Latch", 0xfe12),
    ("ISO_Level5_Lock", 0xfe13),
    ("ISO_Left_Tab", 0xfe20),
    ("dead_grave", 0xfe50),
    ("dead_acute", 0xfe51),
    ("dead_circumflex", 0xfe52),
    ("dead_tilde", 0xfe53),
    ("dead_perispomeni", 0xfe53),
    ("dead_macron", 0xfe54),
    ("dead_breve", 0xfe55),
    ("dead_abovedot", 0xfe56),
    ("dead_diaeresis", 0xfe57),
    ("dead_abovering", 0xfe58),
    ("dead_doubleacute", 0xfe59),
    ("dead_caron", 0xfe5a),
    ("dead_cedilla", 0xfe5b),
    ("dead_ogonek", 0xfe5c),
    ("dead_iota", 0xfe5d),
    ("dead_voiced_sound", 0xfe5e),
    ("dead_semivoiced_sound", 0xfe5f),
    ("dead_belowdot", 0xfe60),
    ("dead_hook", 0xfe61),
    ("dead_horn", 0xfe62),
    ("dead_stroke", 0xfe63),
    ("dead_abovecomma", 0xfe64),
    ("dead_abovereversedcomma", 0xfe65),
    ("dead_doublegrave", 0xfe66),
    ("dead_currency", 0xfe6f),
    ("dead_greek", 0xfe8c),
    ("EuroSign", 0x20ac),
    // Common AltGr symbols of European layouts (keysymdef.h)
    ("Lstroke", 0x1a3),
    ("lstroke", 0x1b3),
    ("Dstroke", 0x1d0),
    ("dstroke", 0x1f0),
    ("Hstroke", 0x2a1),
    ("hstroke", 0x2b1),
    ("kra", 0x3a2),
    ("ENG", 0x3bd),
    ("eng", 0x3bf),
    ("Greek_OMEGA", 0x7d9),
    ("leftarrow", 0x8fb),
    ("uparrow", 0x8fc),
    ("rightarrow", 0x8fd),
    ("downarrow", 0x8fe),
    ("emdash", 0xaa9),
    ("endash", 0xaaa),
    ("ellipsis", 0xaae),
    ("trademark", 0xac9),
    ("leftsinglequotemark", 0xad0),
    ("rightsinglequotemark", 0xad1),
    ("leftdoublequotemark", 0xad2),
    ("rightdoublequotemark", 0xad3),
    ("dagger", 0xaf1),
    ("doubledagger", 0xaf2),
    ("singlelowquotemark", 0xafd),
    ("doublelowquotemark", 0xafe),
    ("OE", 0x13bc),
    ("oe", 0x13bd),
    ("Ydiaeresis", 0x13be),
    ("VoidSymbol", 0xffffff),
];

#[cfg(test)]
mod tests {
    use super::*;

    const FR: &str = r#"xkb_keymap {
xkb_keycodes "evdev+aliases(azerty)" {
	minimum = 8;
	maximum = 255;
	<ESC>                = 9;
	<AE01>               = 10;
	<AD01>               = 24;
	<AD03>               = 26;
	<AC01>               = 38;
	<LFSH>               = 50;
	<LCTL>               = 37;
	<LALT>               = 64;
	<RALT>               = 108;
	alias <ALGR>         = <RALT>;
	indicator 1 = "Caps Lock";
};

xkb_types "complete" {
	virtual_modifiers NumLock,Alt,LevelThree;
	type "ONE_LEVEL" {
		modifiers= none;
		level_name[1]= "Any";
	};
};

xkb_compatibility "complete" {
	interpret Shift_L+AnyOf(all) {
		action= SetMods(modifiers=Shift,clearLocks);
	};
};

xkb_symbols "pc+fr+inet(evdev)" {
	name[Group1]="French";
	key <ESC>                {	[          Escape ] };
	key <AE01>               {
		type= "FOUR_LEVEL_ALPHABETIC",
		symbols[Group1]= [       ampersand,               1,      onesuperior,       exclamdown ]
	};
	key <AD01>               {
		type= "FOUR_LEVEL_SEMIALPHABETIC",
		symbols[Group1]= [               a,               A,       ae,               AE ]
	};
	key <AD03>               {
		type= "FOUR_LEVEL_SEMIALPHABETIC",
		symbols[Group1]= [               e,               E,         EuroSign,         cent ]
	};
	key <AC01>               {	[               q,               Q ] };
	key <LFSH>               {	[         Shift_L ] };
	key <LCTL>               {	[       Control_L ] };
	key <LALT>               {	[           Alt_L,          Meta_L ] };
	key <RALT>               {
		type= "ONE_LEVEL",
		symbols[Group1]= [ ISO_Level3_Shift ]
	};
	modifier_map Shift { <LFSH> };
	modifier_map Control { <LCTL> };
	modifier_map Mod1 { <LALT>, Meta_L };
	modifier_map Mod5 { <ALGR> };
};

};
"#;

    #[test]
    fn french_keymap() {
        let l = layout_from_xkb(FR).expect("layout");
        assert!(l.mapping.four_level);
        assert_eq!(l.mapping.keysyms(9), &[0xff1b, 0xff1b, 0, 0]);
        assert_eq!(l.mapping.keysyms(10), &[0x26, 0x31, 0xb9, 0xa1]);
        // Levels 3/4: AltGr symbols
        assert_eq!(l.mapping.keysyms(24), &[0x61, 0x41, 0xe6, 0xc6]);
        assert_eq!(l.mapping.keysyms(26), &[0x65, 0x45, 0x20ac, 0xa2]);
        assert_eq!(l.mapping.keysyms(38), &[0x71, 0x51, 0, 0]);
        assert_eq!(l.mapping.keysyms(108), &[0xfe03, 0xfe03, 0, 0]);
        // Keys the keymap does not name have no keysyms
        assert_eq!(l.mapping.keysyms(25), &[0, 0, 0, 0]);
        assert_eq!(l.modifiers.modifiers_of(50), 1);
        assert_eq!(l.modifiers.modifiers_of(37), 4);
        assert_eq!(l.modifiers.modifiers_of(64), 8);
        assert_eq!(l.modifiers.modifiers_of(108), 0x80);
    }

    #[test]
    fn keysym_names() {
        assert_eq!(keysym_from_name("a"), Some(0x61));
        assert_eq!(keysym_from_name("eacute"), Some(0xe9));
        assert_eq!(keysym_from_name("U20AC"), Some(0x10020ac));
        assert_eq!(keysym_from_name("U0041"), Some(0x41));
        assert_eq!(keysym_from_name("0x1008ff12"), Some(0x1008ff12));
        assert_eq!(keysym_from_name("F12"), Some(0xffc9));
        assert_eq!(keysym_from_name("KP_7"), Some(0xffb7));
        assert_eq!(keysym_from_name("dead_circumflex"), Some(0xfe52));
        assert_eq!(keysym_from_name("XF86Unknown"), None);
    }

    #[test]
    fn not_a_keymap() {
        assert!(layout_from_xkb("").is_none());
        assert!(layout_from_xkb("xkb_keymap { };").is_none());
    }
}
