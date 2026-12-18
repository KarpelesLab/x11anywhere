//! Compositor keymap -> X keyboard layout
//!
//! Wayland compositors send their keymap as XKB text (`xkb_keymap { ... }`,
//! format `xkb_v1`); key events carry evdev key codes, and XKB keycodes are
//! evdev + 8, exactly the X keycodes the backend reports. This module reads
//! the keycode names (`xkb_keycodes`), the symbols of every group (layout)
//! of every key and the group names (`xkb_symbols`), and the modifier map,
//! and builds the X keyboard description from them, so that a layout other
//! than US, a multi-layout keymap (e.g. `us,ru`) or a virtual keyboard with
//! its own keycodes produce the right keysyms in X clients.
//!
//! Up to four shift levels of up to four groups are mapped. XKB reports
//! the groups with the key types `keymap::classify_group` picks for them
//! (the level 3 modifier is Mod5, which xkeyboard-config's
//! ISO_Level3_Shift sets); the core keyboard mapping is their conversion as
//! X.Org makes it (`keymap::core_from_groups`): group 1 levels 1-2, group 2
//! levels 1-2, then the higher levels. Keysym names are looked up in the
//! complete keysym table (`keymap::keysym_from_name`); unknown names are
//! NoSymbol, like in xkbcommon.

use super::{KeyboardLayout, KeyboardMapping, ModifierMapping};
use crate::backend::keymap::{classify_group, keysym_from_name, XkbGroups};
use std::collections::HashMap;

/// Groups (layouts) a key can have
const MAX_GROUPS: usize = 4;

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
    let mut keys: Vec<Vec<Vec<u32>>> = vec![Vec::new(); 248];
    let mut names: Vec<String> = Vec::new();
    let mut modmap_items: Vec<(usize, String)> = Vec::new();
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
            let mut groups: Vec<Vec<u32>> = group_symbols(&body)
                .iter()
                .map(|levels| {
                    let syms: Vec<u32> = levels
                        .iter()
                        .take(4)
                        .map(|n| keysym_from_name(n).unwrap_or(0))
                        .collect();
                    classify_group(&syms).1
                })
                .collect();
            while groups.last().is_some_and(Vec::is_empty) {
                groups.pop();
            }
            keys[kc as usize - 8] = groups;
        } else if let Some(rest) = stmt.strip_prefix("name[") {
            // `name[Group2]="Russian"`
            let Some((index, value)) = rest.split_once(']') else {
                continue;
            };
            let Some(g) = group_index(index) else {
                continue;
            };
            let value = value.trim_start().trim_start_matches('=').trim();
            let value = value.trim_matches('"').to_string();
            if names.len() <= g {
                names.resize(g + 1, String::new());
            }
            names[g] = value;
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
                if !item.is_empty() {
                    modmap_items.push((index, item.to_string()));
                }
            }
        }
    }
    if !keys.iter().any(|k| k.first().is_some_and(|g| g[0] != 0)) {
        return None;
    }
    let mut modmap: [Vec<u8>; 8] = Default::default();
    for (index, item) in modmap_items {
        let kc = if let Some(n) = item.strip_prefix('<') {
            codes.get(n.trim_end_matches('>')).copied()
        } else {
            // A keysym name: the first key with that keysym, preferably on
            // its first level (like xkbcomp)
            keysym_from_name(&item)
                .filter(|&sym| sym != 0)
                .and_then(|sym| {
                    let first = |pred: &dyn Fn(&Vec<Vec<u32>>) -> bool| {
                        keys.iter().position(pred).map(|k| k as u32 + 8)
                    };
                    first(&|k| k.iter().any(|g| g.first() == Some(&sym)))
                        .or_else(|| first(&|k| k.iter().any(|g| g.contains(&sym))))
                })
        };
        if let Some(kc) = kc.filter(|kc| (8..=255).contains(kc)) {
            if !modmap[index].contains(&(kc as u8)) {
                modmap[index].push(kc as u8);
            }
        }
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
        mapping: KeyboardMapping::from_groups(XkbGroups { keys, names }),
        modifiers,
    })
}

/// Group index (0-based) of `Group2` / `group2` / `2`
fn group_index(text: &str) -> Option<usize> {
    let t = text.trim().to_ascii_lowercase();
    let n: usize = t.strip_prefix("group").unwrap_or(&t).trim().parse().ok()?;
    (1..=MAX_GROUPS).contains(&n).then(|| n - 1)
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

/// Keysym names of every group's levels: `symbols[Group2]= [ ... ]`
/// entries, or the bare `[ a, A ], [ b, B ]` lists of the key body (one per
/// group, in order). Missing groups between given ones are empty.
fn group_symbols(body: &str) -> Vec<Vec<String>> {
    let lower = body.to_ascii_lowercase();
    let mut groups: Vec<Vec<String>> = Vec::new();
    let mut explicit = false;
    let mut from = 0;
    while let Some(p) = lower[from..].find("symbols[") {
        let p = from + p;
        from = p + 8;
        let Some(close) = body[from..].find(']') else {
            break;
        };
        let Some(g) = group_index(&body[from..from + close]) else {
            continue;
        };
        let after = from + close + 1;
        let Some(open) = body[after..].find('[') else {
            break;
        };
        let start = after + open;
        let Some((names, end)) = level_list(body, start) else {
            break;
        };
        from = end;
        explicit = true;
        if groups.len() <= g {
            groups.resize(g + 1, Vec::new());
        }
        groups[g] = names;
    }
    if explicit {
        return groups;
    }
    // Bare lists follow `{` or `,` (lists after `=` are values of other
    // fields, `xxx[` are indices)
    let mut i = 0;
    while let Some(p) = body[i..].find('[') {
        let start = i + p;
        let prev = body[..start].trim_end().chars().next_back();
        if matches!(prev, Some('{') | Some(',')) {
            match level_list(body, start) {
                Some((names, end)) => {
                    if groups.len() < MAX_GROUPS {
                        groups.push(names);
                    }
                    i = end;
                    continue;
                }
                None => break,
            }
        }
        i = start + 1;
    }
    groups
}

/// The level keysym names of the `[ ... ]` list at `start`, and the index
/// after its `]`. A level with several keysyms (`{ a, b }`) is NoSymbol in
/// X.
fn level_list(body: &str, start: usize) -> Option<(Vec<String>, usize)> {
    let mut names = Vec::new();
    let mut item = String::new();
    let mut depth = 0usize;
    for (i, c) in body[start + 1..].char_indices() {
        match c {
            '{' => {
                depth += 1;
                item.push(c);
            }
            '}' => {
                depth = depth.saturating_sub(1);
                item.push(c);
            }
            ',' | ']' if depth == 0 => {
                let t = item.trim();
                names.push(if t.starts_with('{') {
                    "NoSymbol".to_string()
                } else {
                    t.to_string()
                });
                item.clear();
                if c == ']' {
                    while names.last().is_some_and(String::is_empty) {
                        names.pop();
                    }
                    return Some((names, start + 1 + i + 1));
                }
            }
            _ => item.push(c),
        }
    }
    None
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
        let m = &l.mapping;
        // X.Org's core conversion of a one-group keymap: group 1 replicated
        // into the group 2 columns, levels 3/4 (AltGr) in columns 5/6
        assert_eq!(m.keysyms_per_keycode, 6);
        assert_eq!(m.keysyms(9), &[0xff1b, 0, 0xff1b, 0, 0, 0]);
        assert_eq!(m.keysyms(10), &[0x26, 0x31, 0x26, 0x31, 0xb9, 0xa1]);
        assert_eq!(m.keysyms(24), &[0x61, 0x41, 0x61, 0x41, 0xe6, 0xc6]);
        assert_eq!(m.keysyms(26), &[0x65, 0x45, 0x65, 0x45, 0x20ac, 0xa2]);
        assert_eq!(m.keysyms(38), &[0x71, 0x51, 0x71, 0x51, 0, 0]);
        assert_eq!(m.keysyms(108), &[0xfe03, 0, 0xfe03, 0, 0, 0]);
        // Keys the keymap does not name have no keysyms
        assert_eq!(m.keysyms(25), &[0; 6]);
        // XKB: one group per key, four levels for the AltGr keys
        let groups = m.groups.as_ref().expect("XKB groups");
        assert_eq!(groups.count(), 1);
        assert_eq!(groups.names, vec!["French".to_string()]);
        assert_eq!(groups.keys[26 - 8], vec![vec![0x65, 0x45, 0x20ac, 0xa2]]);
        assert_eq!(groups.keys[38 - 8], vec![vec![0x71, 0x51]]);
        assert_eq!(groups.keys[9 - 8], vec![vec![0xff1b]]);
        assert!(groups.keys[25 - 8].is_empty());
        assert_eq!(l.modifiers.modifiers_of(50), 1);
        assert_eq!(l.modifiers.modifiers_of(37), 4);
        assert_eq!(l.modifiers.modifiers_of(64), 8);
        assert_eq!(l.modifiers.modifiers_of(108), 0x80);
    }

    /// `us,ru` as xkbcommon writes it (abridged), with both spellings of
    /// the group index
    const US_RU: &str = r#"xkb_keymap {
xkb_keycodes "evdev+aliases(qwerty)" {
	<ESC> = 9;
	<AE01> = 10;
	<AE03> = 12;
	<AC01> = 38;
	<LSGT> = 94;
	<LFSH> = 50;
	<FK01> = 67;
	<I172> = 172;
	<LVL3> = 92;
	<GRP> = 200;
};
xkb_types "complete" { };
xkb_symbols "pc+us+ru:2+inet(evdev)" {
	name[Group1]="English (US)";
	name[Group2]="Russian";
	key <ESC> {	[ Escape ] };
	key <AE01> {
		symbols[Group1]= [ 1, exclam ],
		symbols[Group2]= [ 1, exclam ]
	};
	key <AE03> {
		symbols[Group1]= [ 3, numbersign ],
		symbols[Group2]= [ 3, numerosign ]
	};
	key <AC01> {
		type[Group1]= "ALPHABETIC",
		type[Group2]= "ALPHABETIC",
		symbols[1]= [ a, A ],
		symbols[2]= [ Cyrillic_ef, Cyrillic_EF ]
	};
	key <LSGT> {
		type[Group1]= "FOUR_LEVEL",
		symbols[Group1]= [ less, greater, bar, brokenbar ],
		symbols[Group2]= [ slash, bar ]
	};
	key <LFSH> {	[ Shift_L ] };
	key <FK01> {
		type= "CTRL+ALT",
		symbols[Group1]= [ F1, F1, F1, F1, XF86Switch_VT_1 ]
	};
	key <I172> {	[ XF86AudioPlay, XF86AudioPause ] };
	key <LVL3> {	[ ISO_Level3_Shift ] };
	key <GRP> {	[ ISO_Next_Group ], [ ISO_Prev_Group ] };
	modifier_map Shift { Shift_L };
	modifier_map Mod5 { <LVL3> };
};
};
"#;

    #[test]
    fn two_layouts() {
        let l = layout_from_xkb(US_RU).expect("layout");
        let m = &l.mapping;
        let groups = m.groups.as_ref().expect("XKB groups");
        assert_eq!(groups.count(), 2);
        assert_eq!(groups.names, vec!["English (US)", "Russian"]);
        assert_eq!(
            groups.keys[38 - 8],
            vec![vec![0x61, 0x41], vec![0x6c6, 0x6e6]]
        );
        assert_eq!(
            groups.keys[94 - 8],
            vec![vec![0x3c, 0x3e, 0x7c, 0xa6], vec![0x2f, 0x7c]]
        );
        assert_eq!(groups.keys[200 - 8], vec![vec![0xfe08], vec![0xfe0a]]);
        // Core: group 2 in columns 3/4, the 4-level key's levels 3/4 after
        // them; one-group keys replicated. Width: room for the widest
        // group 1 in both groups (X.Org's rule)
        assert_eq!(m.keysyms_per_keycode, 8);
        assert_eq!(m.keysyms(38), &[0x61, 0x41, 0x6c6, 0x6e6, 0, 0, 0, 0]);
        assert_eq!(m.keysyms(12), &[0x33, 0x23, 0x33, 0x6b0, 0, 0, 0, 0]);
        assert_eq!(m.keysyms(94), &[0x3c, 0x3e, 0x2f, 0x7c, 0x7c, 0xa6, 0, 0]);
        assert_eq!(m.keysyms(9), &[0xff1b, 0, 0xff1b, 0, 0, 0, 0, 0]);
        // Names outside the old hand-written table
        assert_eq!(
            &m.keysyms(172)[..4],
            &[0x1008ff14, 0x1008ff31, 0x1008ff14, 0x1008ff31]
        );
        // F1's 5th level (XF86Switch_VT_1) is dropped with its CTRL+ALT type
        assert_eq!(&m.keysyms(67)[..4], &[0xffbe, 0, 0xffbe, 0]);
        assert_eq!(l.modifiers.modifiers_of(50), 1);
        assert_eq!(l.modifiers.modifiers_of(92), 0x80);
    }

    #[test]
    fn not_a_keymap() {
        assert!(layout_from_xkb("").is_none());
        assert!(layout_from_xkb("xkb_keymap { };").is_none());
    }
}
