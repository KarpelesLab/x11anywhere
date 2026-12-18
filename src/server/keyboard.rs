//! Core keyboard model
//!
//! The keyboard layout (keysym table and modifier map) comes from the
//! backend (`Backend::keyboard_layout`, default: evdev US layout) and is the
//! single source for GetKeyboardMapping, GetModifierMapping, the setup
//! min/max keycodes, XKB GetMap and the key state reported by QueryKeymap.

use super::Server;
use crate::backend::KeyboardLayout;

/// MappingNotify request values
const MAPPING_MODIFIER: u8 = 0;
const MAPPING_KEYBOARD: u8 = 1;

/// SetModifierMapping reply status
pub mod modifier_status {
    pub const SUCCESS: u8 = 0;
    pub const BUSY: u8 = 1;
}

const BAD_VALUE: u8 = 2;

fn mapping_notify(request: u8, first: u8, count: u8) -> [u8; 32] {
    let mut event = [0u8; 32];
    event[0] = 34; // MappingNotify
    event[4] = request;
    event[5] = first;
    event[6] = count;
    event
}

impl Server {
    /// The current keyboard layout
    pub fn keyboard_layout(&self) -> &KeyboardLayout {
        &self.keyboard
    }

    /// GetKeyboardMapping: keysyms for `count` keycodes from `first`.
    /// Returns (keysyms-per-keycode, keysyms) or the BadValue value.
    pub fn get_keyboard_mapping(&self, first: u8, count: u8) -> Result<(u8, Vec<u32>), u32> {
        let (min, max) = (self.keyboard.min_keycode(), self.keyboard.max_keycode());
        if first < min {
            return Err(first as u32);
        }
        if count == 0 || first as u32 + count as u32 - 1 > max as u32 {
            return Err(count as u32);
        }
        let per = self.keyboard.mapping.keysyms_per_keycode;
        let mut syms = Vec::with_capacity(count as usize * per as usize);
        for kc in first..=(first as u32 + count as u32 - 1) as u8 {
            syms.extend_from_slice(self.keyboard.mapping.keysyms(kc));
        }
        Ok((per, syms))
    }

    /// ChangeKeyboardMapping. Sends MappingNotify to every client.
    pub fn change_keyboard_mapping(
        &mut self,
        first: u8,
        count: u8,
        per: u8,
        syms: &[u32],
    ) -> Result<(), (u8, u32)> {
        let (min, max) = (self.keyboard.min_keycode(), self.keyboard.max_keycode());
        if first < min {
            return Err((BAD_VALUE, first as u32));
        }
        if count == 0 || first as u32 + count as u32 - 1 > max as u32 {
            return Err((BAD_VALUE, count as u32));
        }
        if per == 0 {
            return Err((BAD_VALUE, 0));
        }
        if syms.len() < count as usize * per as usize {
            return Err((16, 0)); // BadLength
        }
        self.keyboard
            .mapping
            .change(first, per, &syms[..count as usize * per as usize]);
        self.keyboard_changed();
        self.send_mapping_notify(MAPPING_KEYBOARD, first, count);
        Ok(())
    }

    /// GetModifierMapping: (keycodes-per-modifier, 8 rows of keycodes)
    pub fn get_modifier_mapping(&self) -> (u8, Vec<u8>) {
        let m = &self.keyboard.modifiers;
        (m.keycodes_per_modifier, m.keycodes.clone())
    }

    /// SetModifierMapping; returns the reply status or a BadValue error.
    pub fn set_modifier_mapping(&mut self, per: u8, keycodes: &[u8]) -> Result<u8, u32> {
        let (min, max) = (self.keyboard.min_keycode(), self.keyboard.max_keycode());
        let keycodes = &keycodes[..(8 * per as usize).min(keycodes.len())];
        if let Some(&bad) = keycodes.iter().find(|&&k| k != 0 && (k < min || k > max)) {
            return Err(bad as u32);
        }
        // Busy if a keycode whose modifiers change is logically down
        let new_map = crate::backend::ModifierMapping {
            keycodes_per_modifier: per,
            keycodes: keycodes.to_vec(),
        };
        let busy = (min..=max).any(|kc| {
            self.key_is_down(kc)
                && self.keyboard.modifiers.modifiers_of(kc) != new_map.modifiers_of(kc)
        });
        if busy {
            return Ok(modifier_status::BUSY);
        }
        self.keyboard.modifiers = new_map;
        self.keyboard_changed();
        self.send_mapping_notify(MAPPING_MODIFIER, 0, 0);
        Ok(modifier_status::SUCCESS)
    }

    /// The backend's keyboard layout changed at runtime (for example the
    /// Wayland compositor sent a new keymap): replace the core and XKB
    /// mappings and send MappingNotify (Keyboard, and Modifier when the
    /// modifier map changed) to every client; clients that selected XKB
    /// MapNotify get that instead, as on X.Org.
    pub fn replace_keyboard_layout(&mut self, layout: KeyboardLayout) {
        let keysyms = layout.mapping != self.keyboard.mapping;
        let modmap = layout.modifiers != self.keyboard.modifiers;
        if !keysyms && !modmap {
            return;
        }
        log::info!(
            "Keyboard layout changed (keysyms: {}, modifiers: {}): sending MappingNotify",
            keysyms,
            modmap
        );
        self.keyboard = layout;
        self.keyboard_changed();
        let xkb_clients = self.xkb_map_notify(keysyms, modmap);
        let (min, max) = (self.keyboard.min_keycode(), self.keyboard.max_keycode());
        let count = (max as usize + 1 - min as usize).min(255) as u8;
        let mut clients: Vec<u32> = self
            .live_clients
            .iter()
            .copied()
            .filter(|c| !xkb_clients.contains(c))
            .collect();
        clients.sort_unstable();
        for client in clients {
            if keysyms {
                self.queue_event(client, mapping_notify(MAPPING_KEYBOARD, min, count));
            }
            if modmap {
                self.queue_event(client, mapping_notify(MAPPING_MODIFIER, 0, 0));
            }
        }
    }

    fn send_mapping_notify(&mut self, request: u8, first: u8, count: u8) {
        let event = mapping_notify(request, first, count);
        let mut clients: Vec<u32> = self.live_clients.iter().copied().collect();
        clients.sort_unstable();
        for client in clients {
            self.queue_event(client, event);
        }
    }

    /// Record a key transition in the logical key state
    pub(crate) fn note_key(&mut self, keycode: u8, pressed: bool) {
        let (byte, bit) = ((keycode / 8) as usize, 1u8 << (keycode % 8));
        if pressed {
            self.keys_down[byte] |= bit;
        } else {
            self.keys_down[byte] &= !bit;
        }
    }

    pub fn key_is_down(&self, keycode: u8) -> bool {
        self.keys_down[(keycode / 8) as usize] & (1 << (keycode % 8)) != 0
    }

    /// QueryKeymap: bit vector of logically pressed keys
    pub fn query_keymap(&self) -> [u8; 32] {
        self.keys_down
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::null::NullBackend;
    use crate::backend::{KeyboardMapping, ModifierMapping};

    fn server_with(layout: Option<KeyboardLayout>) -> Server {
        let backend = match layout {
            Some(l) => NullBackend::new().with_layout(l),
            None => NullBackend::new(),
        };
        let mut s = Server::new(Box::new(backend)).unwrap();
        s.register_client();
        s
    }

    /// Every keycode's core keysyms and modifiers equal what XKB reports
    fn assert_xkb_matches_core(s: &mut Server) {
        let km = s.xkb_keymap();
        let layout = s.keyboard_layout().clone();
        assert_eq!(
            (km.min, km.max),
            (layout.min_keycode(), layout.max_keycode())
        );
        let (per, all) = s.get_keyboard_mapping(km.min, km.max - km.min + 1).unwrap();
        for kc in km.min..=km.max {
            let i = (kc - km.min) as usize * per as usize;
            let mut core: Vec<u32> = all[i..i + per as usize].to_vec();
            while core.last() == Some(&0) {
                core.pop();
            }
            assert_eq!(km.keysyms(kc), core.as_slice(), "keycode {}", kc);
            assert_eq!(
                km.modmap(kc),
                layout.modifiers.modifiers_of(kc),
                "modmap of keycode {}",
                kc
            );
        }
    }

    #[test]
    fn default_layout_core_and_xkb_agree() {
        let mut s = server_with(None);
        assert_xkb_matches_core(&mut s);
        let (per, syms) = s.get_keyboard_mapping(38, 1).unwrap();
        assert_eq!((per, syms), (2, vec![0x61, 0x41]));
        let (kpm, mods) = s.get_modifier_mapping();
        assert_eq!(kpm, 2);
        assert_eq!(&mods[0..2], &[50, 62]);
        assert_eq!(s.get_keyboard_mapping(7, 1), Err(7));
        assert_eq!(s.get_keyboard_mapping(250, 10), Err(10));
    }

    #[test]
    fn backend_layout_is_used_everywhere() {
        // A small upstream-like layout: keycodes 10..=12, 3 keysyms each
        let layout = KeyboardLayout {
            mapping: KeyboardMapping {
                min_keycode: 10,
                keysyms_per_keycode: 3,
                keysyms: vec![0x61, 0x41, 0, 0xffe1, 0, 0, 0xffe3, 0, 0],
                four_level: false,
                groups: None,
            },
            modifiers: ModifierMapping {
                keycodes_per_modifier: 1,
                keycodes: vec![11, 0, 12, 0, 0, 0, 0, 0],
            },
        };
        let mut s = server_with(Some(layout));
        assert_eq!(s.keyboard_layout().max_keycode(), 12);
        assert_xkb_matches_core(&mut s);
        assert_eq!(s.xkb_keymap().modmap(11), 1);
        assert_eq!(s.xkb_keymap().modmap(12), 4);
        assert_eq!(s.get_keyboard_mapping(9, 1), Err(9));
    }

    #[test]
    fn mapping_changes_update_xkb_and_notify() {
        let mut s = server_with(None);
        s.take_client_events(1);
        s.change_keyboard_mapping(38, 1, 2, &[0x62, 0x42]).unwrap();
        assert_eq!(s.xkb_keymap().keysyms(38), &[0x62, 0x42]);
        let events = s.take_client_events(1);
        assert_eq!(events.len(), 1);
        assert_eq!(&events[0][..7], &[34, 0, 0, 0, 1, 38, 1]);
        assert_xkb_matches_core(&mut s);

        // Modifier mapping: Busy while an affected key is down
        let mut map = s.get_modifier_mapping().1;
        map[0] = 38; // 'b' becomes a Shift key
        s.note_key(38, true);
        assert_eq!(s.set_modifier_mapping(2, &map), Ok(modifier_status::BUSY));
        s.note_key(38, false);
        assert_eq!(
            s.set_modifier_mapping(2, &map),
            Ok(modifier_status::SUCCESS)
        );
        assert_eq!(s.xkb_keymap().modmap(38), 1);
        assert_eq!(s.take_client_events(1)[0][4], 0);
        assert_eq!(s.set_modifier_mapping(1, &[3, 0, 0, 0, 0, 0, 0, 0]), Err(3));
        assert_xkb_matches_core(&mut s);
    }

    #[test]
    fn query_keymap_tracks_keys() {
        let mut s = server_with(None);
        s.note_key(38, true);
        s.note_key(9, true);
        s.note_key(9, false);
        let keys = s.query_keymap();
        assert_eq!(keys[4], 1 << 6);
        assert_eq!(keys[1], 0);
    }
}
