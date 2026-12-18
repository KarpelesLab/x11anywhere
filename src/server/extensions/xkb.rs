//! XKEYBOARD extension (version 1.0).
//!
//! The XKB description is derived from the server's keyboard layout: the
//! backend's XKB groups when it has them (Wayland: the compositor's keymap,
//! whose X.Org core conversion is the core mapping), otherwise the core
//! keyboard mapping (GetKeyboardMapping), so XKB clients (libxkbcommon-x11,
//! Xlib) and core clients see the same keysyms. Key types, modifier map,
//! virtual modifiers, actions and names are synthesized from the keysyms in
//! a way that matches what a standard `pc+us` Xorg keymap reports.

use super::wire::{err, error, r16, r32, r8, Buf};
use super::{atom, queue_to, XKB_ERROR_BASE, XKB_EVENT_BASE, XKB_MAJOR};
use crate::backend::keymap::{classify_group, KeyType, XkbGroups};
use crate::server::Server;
use std::collections::HashMap;

/// Device id reported for the core keyboard (same as the XI2 master keyboard).
pub const KBD_DEVICE_ID: u8 = 3;
const USE_CORE_KBD: u16 = 0x100;

// Map parts (GetMap present/full/partial bits)
const KEY_TYPES: u16 = 1 << 0;
const KEY_SYMS: u16 = 1 << 1;
const MODIFIER_MAP: u16 = 1 << 2;
const EXPLICIT_COMPONENTS: u16 = 1 << 3;
const KEY_ACTIONS: u16 = 1 << 4;
const KEY_BEHAVIORS: u16 = 1 << 5;
const VIRTUAL_MODS: u16 = 1 << 6;
const VIRTUAL_MOD_MAP: u16 = 1 << 7;
const ALL_MAP_PARTS: u16 = 0xff;

// Event types (xkbType) and their SelectEvents bits
const EV_MAP_NOTIFY: u8 = 1;
const SEL_MAP_NOTIFY: u16 = 1 << EV_MAP_NOTIFY;
const EV_STATE_NOTIFY: u8 = 2;
const SEL_STATE_NOTIFY: u16 = 1 << EV_STATE_NOTIFY;
const SEL_INDICATOR_STATE_NOTIFY: u16 = 1 << 4;

// StateNotify "changed" details
pub const STATE_MODIFIER_STATE: u16 = 1 << 0;
pub const STATE_MODIFIER_BASE: u16 = 1 << 1;
pub const STATE_MODIFIER_LATCH: u16 = 1 << 2;
pub const STATE_MODIFIER_LOCK: u16 = 1 << 3;
const STATE_GROUP_STATE: u16 = 1 << 4;
const STATE_GROUP_LOCK: u16 = 1 << 7;
const STATE_COMPAT_STATE: u16 = 1 << 8;
const STATE_GRAB_MODS: u16 = 1 << 9;
const STATE_COMPAT_GRAB_MODS: u16 = 1 << 10;
const STATE_LOOKUP_MODS: u16 = 1 << 11;
const STATE_COMPAT_LOOKUP_MODS: u16 = 1 << 12;
pub const STATE_POINTER_BUTTONS: u16 = 1 << 13;

// Real modifier masks
pub const SHIFT: u8 = 0x01;
pub const LOCK: u8 = 0x02;
pub const CONTROL: u8 = 0x04;
pub const MOD1: u8 = 0x08;
pub const MOD2: u8 = 0x10;
pub const MOD4: u8 = 0x40;
pub const MOD5: u8 = 0x80;

/// Virtual modifiers: (name, real modifier mapping).
const VMODS: [(&str, u8); 4] = [
    ("NumLock", MOD2),
    ("Alt", MOD1),
    ("LevelThree", MOD5),
    ("Super", MOD4),
];

// Action types
const SA_SET_MODS: u8 = 1;
const SA_LOCK_MODS: u8 = 3;
const SA_CLEAR_LOCKS: u8 = 1;
const SA_USE_MOD_MAP_MODS: u8 = 4;

// Key type indexes (`keymap::KeyType`)
const TYPE_ONE_LEVEL: u8 = KeyType::OneLevel as u8;
const TYPE_TWO_LEVEL: u8 = KeyType::TwoLevel as u8;
const TYPE_ALPHABETIC: u8 = KeyType::Alphabetic as u8;
const TYPE_KEYPAD: u8 = KeyType::Keypad as u8;
const TYPE_FOUR_LEVEL: u8 = KeyType::FourLevel as u8;
const TYPE_FOUR_LEVEL_ALPHABETIC: u8 = KeyType::FourLevelAlphabetic as u8;
const TYPE_FOUR_LEVEL_SEMIALPHABETIC: u8 = KeyType::FourLevelSemialphabetic as u8;
const NUM_TYPES: u8 = 7;

/// Supported per-client flags.
const PCF_ALL: u32 = 0x1f;

/// Snapshot of the core keyboard mapping and modifier map.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Keymap {
    pub min: u8,
    pub max: u8,
    /// Keysyms per keycode, indexed by `keycode - min`.
    pub syms: Vec<Vec<u32>>,
    /// Real modifiers per keycode (the core modifier map), indexed by
    /// `keycode - min`.
    pub mods: Vec<u8>,
    /// Keysyms 3 and 4 are shift levels 3/4 of group 1
    /// (`KeyboardMapping::four_level`); otherwise only the first two are
    /// used.
    pub four_level: bool,
    /// The layout's XKB groups (`KeyboardMapping::groups`); None: one group
    /// derived from `syms`
    pub groups: Option<XkbGroups>,
}

/// Per-key XKB data derived from the keysyms.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyDesc {
    /// Key type of group 1
    pub kt: u8,
    /// Keysyms of group 1
    pub syms: Vec<u32>,
    /// (key type, level keysyms) of every group; empty for a key without
    /// keysyms
    pub groups: Vec<(u8, Vec<u32>)>,
    pub mods: u8,
    pub vmods: u16,
    /// (action type, mods) when the key is a modifier key.
    pub action: Option<(u8, u8)>,
}

impl KeyDesc {
    /// Levels of the key's widest group (XKB's per-key group width)
    pub fn width(&self) -> usize {
        self.groups.iter().map(|g| g.1.len()).max().unwrap_or(0)
    }

    /// Keysyms the key has in XKB: groups x width
    pub fn n_syms(&self) -> usize {
        self.groups.len() * self.width()
    }
}

impl Keymap {
    /// Build from a core GetKeyboardMapping reply. The modifier map is
    /// derived from the keysyms.
    pub fn from_core_reply(min: u8, reply: &[u8]) -> Option<Keymap> {
        if reply.len() < 32 || reply[0] != 1 {
            return None;
        }
        let per = reply[1] as usize;
        let n = (reply.len() - 32) / 4;
        if per == 0 {
            return None;
        }
        let keys = n / per;
        let mut syms = Vec::with_capacity(keys);
        for k in 0..keys {
            let mut v: Vec<u32> = (0..per)
                .map(|i| r32(reply, 32 + (k * per + i) * 4))
                .collect();
            while v.last() == Some(&0) {
                v.pop();
            }
            syms.push(v);
        }
        let max = (min as usize + keys).saturating_sub(1).min(255) as u8;
        let mods = syms
            .iter()
            .map(|v| modifier_for_keysym(v.first().copied().unwrap_or(0)).0)
            .collect();
        Some(Keymap {
            min,
            max,
            syms,
            mods,
            four_level: false,
            groups: None,
        })
    }

    /// Build from the server's keyboard layout, the single source of the
    /// core keyboard and modifier mappings.
    pub fn from_layout(layout: &crate::backend::KeyboardLayout) -> Keymap {
        let (min, max) = (layout.min_keycode(), layout.max_keycode());
        let syms = (min..=max)
            .map(|kc| {
                let mut v = layout.mapping.keysyms(kc).to_vec();
                while v.last() == Some(&0) {
                    v.pop();
                }
                v
            })
            .collect();
        let mods = (min..=max)
            .map(|kc| layout.modifiers.modifiers_of(kc))
            .collect();
        Keymap {
            min,
            max,
            syms,
            mods,
            four_level: layout.mapping.four_level,
            groups: layout.mapping.groups.clone(),
        }
    }

    /// Number of groups of the keyboard (1..=4)
    pub fn num_groups(&self) -> u8 {
        self.groups.as_ref().map(|g| g.count() as u8).unwrap_or(1)
    }

    pub fn keysyms(&self, keycode: u8) -> &[u32] {
        if keycode < self.min || keycode > self.max {
            return &[];
        }
        self.syms
            .get((keycode - self.min) as usize)
            .map(|v| v.as_slice())
            .unwrap_or(&[])
    }

    pub fn key(&self, keycode: u8) -> KeyDesc {
        let groups: Vec<(u8, Vec<u32>)> = match &self.groups {
            Some(g) => g
                .keys
                .get(keycode.wrapping_sub(self.min) as usize)
                .filter(|_| keycode >= self.min)
                .map(|key| {
                    key.iter()
                        .take(4)
                        .map(|levels| {
                            let (kt, syms) = classify_group(levels);
                            (kt as u8, syms)
                        })
                        .collect()
                })
                .unwrap_or_default(),
            None => {
                let core = self.keysyms(keycode);
                let n = if self.four_level { 4 } else { 2 };
                let (kt, syms) = classify_group(&core[..core.len().min(n)]);
                if syms.is_empty() {
                    Vec::new()
                } else {
                    vec![(kt as u8, syms)]
                }
            }
        };
        let (kt, syms) = groups
            .first()
            .cloned()
            .unwrap_or((TYPE_ONE_LEVEL, Vec::new()));
        let s0 = syms.first().copied().unwrap_or(0);
        let (_, vmods, action) = modifier_for_keysym(s0);
        let mods = self.modmap(keycode);
        // A modifier key acts on the modifiers it is bound to
        let action = action.map(|(kind, m)| (kind, if mods != 0 { mods } else { m }));
        KeyDesc {
            kt,
            syms,
            groups,
            mods,
            vmods,
            action,
        }
    }

    /// Real modifiers bound to a keycode (the XKB/core modifier map).
    pub fn modmap(&self, keycode: u8) -> u8 {
        if keycode < self.min || keycode > self.max {
            return 0;
        }
        self.mods
            .get((keycode - self.min) as usize)
            .copied()
            .unwrap_or(0)
    }

    fn nkeys(&self) -> usize {
        self.max as usize - self.min as usize + 1
    }
}

/// (real mods, vmods, action) for a modifier keysym.
fn modifier_for_keysym(sym: u32) -> (u8, u16, Option<(u8, u8)>) {
    match sym {
        0xffe1 | 0xffe2 => (SHIFT, 0, Some((SA_SET_MODS, SHIFT))),
        0xffe5 => (LOCK, 0, Some((SA_LOCK_MODS, LOCK))),
        0xffe3 | 0xffe4 => (CONTROL, 0, Some((SA_SET_MODS, CONTROL))),
        0xffe7..=0xffea => (MOD1, 1 << 1, Some((SA_SET_MODS, MOD1))),
        0xff7f => (MOD2, 1 << 0, Some((SA_LOCK_MODS, MOD2))),
        0xffeb..=0xffee => (MOD4, 1 << 3, Some((SA_SET_MODS, MOD4))),
        0xfe03 | 0xff7e => (MOD5, 1 << 2, Some((SA_SET_MODS, MOD5))),
        _ => (0, 0, None),
    }
}

#[derive(Debug, Default, Clone)]
pub struct XkbClient {
    /// Selected event types (bit = xkbType)
    pub selected: u16,
    /// Per event type detail masks
    pub details: HashMap<u8, u32>,
    pub per_client_flags: u32,
    pub auto_ctrls: u32,
    pub auto_ctrls_values: u32,
}

/// Keyboard state shared by XKB (GetState) and XTEST.
#[derive(Debug, Default)]
pub struct XkbState {
    pub base_mods: u8,
    pub latched_mods: u8,
    pub locked_mods: u8,
    /// Effective group (0..=3), held as the locked group: the backend
    /// reports only the effective one (Wayland's `modifiers.group`)
    pub group: u8,
    /// Core button mask (Button1Mask = 0x100 ...)
    pub ptr_buttons: u16,
    pub clients: HashMap<u32, XkbClient>,
    /// Keymap derived from the server keyboard layout; refreshed whenever
    /// the core mapping changes (`Server::keyboard_changed`).
    pub keymap: Option<Keymap>,
    pub debug_flags: u32,
    pub debug_ctrls: u32,
}

impl XkbState {
    pub fn effective_mods(&self) -> u8 {
        self.base_mods | self.latched_mods | self.locked_mods
    }

    /// Group bits of a core event state (bits 13-14)
    pub fn group_state(&self) -> u16 {
        ((self.group & 3) as u16) << 13
    }

    pub fn client_gone(&mut self, client: u32) {
        self.clients.remove(&client);
    }

    /// Indicator state: bit0 Caps Lock, bit1 Num Lock.
    pub fn indicator_state(&self) -> u32 {
        let mut s = 0;
        if self.locked_mods & LOCK != 0 {
            s |= 1;
        }
        if self.locked_mods & MOD2 != 0 {
            s |= 2;
        }
        s
    }
}

/// Update modifier state for a key press/release and emit StateNotify.
/// Returns the core state mask after the transition.
pub fn key_transition(server: &mut Server, keycode: u8, press: bool, event_type: u8) -> u16 {
    if server.ext.xkb.keymap.is_none() {
        server.keyboard_changed();
    }
    let desc = server.ext.xkb.keymap.as_ref().map(|k| k.key(keycode));
    let before = (
        server.ext.xkb.base_mods,
        server.ext.xkb.locked_mods,
        server.ext.xkb.indicator_state(),
    );
    if let Some(KeyDesc {
        action: Some((kind, m)),
        ..
    }) = desc
    {
        let st = &mut server.ext.xkb;
        match (kind, press) {
            (SA_LOCK_MODS, true) => st.locked_mods ^= m,
            (SA_LOCK_MODS, false) => {}
            (_, true) => st.base_mods |= m,
            (_, false) => st.base_mods &= !m,
        }
    }
    let st = &server.ext.xkb;
    let mut changed = 0;
    if st.base_mods != before.0 {
        changed |= STATE_MODIFIER_BASE;
    }
    if st.locked_mods != before.1 {
        changed |= STATE_MODIFIER_LOCK;
    }
    if changed != 0 {
        changed |= STATE_MODIFIER_STATE
            | STATE_COMPAT_STATE
            | STATE_GRAB_MODS
            | STATE_COMPAT_GRAB_MODS
            | STATE_LOOKUP_MODS
            | STATE_COMPAT_LOOKUP_MODS;
        send_state_notify(server, changed, keycode, event_type, 0, 0);
    }
    if server.ext.xkb.indicator_state() != before.2 {
        send_indicator_state_notify(server, before.2);
    }
    server.ext.xkb.effective_mods() as u16
        | server.ext.xkb.ptr_buttons
        | server.ext.xkb.group_state()
}

/// Synchronize XKB state with a core state mask reported by the backend
/// (modifiers and buttons before an input event), emitting StateNotify.
pub fn sync_core_state(server: &mut Server, state: u16) {
    let mods = state as u8;
    let locked = mods & (LOCK | MOD2);
    let base = mods & !(LOCK | MOD2) & !server.ext.xkb.latched_mods;
    let buttons = state & 0x1f00;
    let group = ((state >> 13) & 3) as u8;
    let st = &mut server.ext.xkb;
    let old_ind = st.indicator_state();
    let mut changed = 0;
    if st.group != group {
        changed |= STATE_GROUP_STATE | STATE_GROUP_LOCK;
    }
    if st.base_mods != base {
        changed |= STATE_MODIFIER_BASE;
    }
    if st.locked_mods != locked {
        changed |= STATE_MODIFIER_LOCK;
    }
    if st.ptr_buttons != buttons {
        changed |= STATE_POINTER_BUTTONS;
    }
    if changed == 0 {
        return;
    }
    st.base_mods = base;
    st.locked_mods = locked;
    st.ptr_buttons = buttons;
    st.group = group;
    if changed & (STATE_MODIFIER_BASE | STATE_MODIFIER_LOCK) != 0 {
        changed |= STATE_MODIFIER_STATE | STATE_COMPAT_STATE | STATE_LOOKUP_MODS;
    }
    send_state_notify(server, changed, 0, 0, 0, 0);
    if server.ext.xkb.indicator_state() != old_ind {
        send_indicator_state_notify(server, old_ind);
    }
}

/// The keyboard mapping was replaced (new backend layout): send MapNotify
/// for the changed parts to the clients that selected it. Returns those
/// clients; as on X.Org they get no core MappingNotify for these changes
/// (Xlib turns MapNotify into MappingNotify for its application).
pub fn send_map_notify(server: &mut Server, keysyms: bool, modmap: bool) -> Vec<u32> {
    let mut changed = 0u16;
    if keysyms {
        changed |= KEY_SYMS | KEY_ACTIONS | VIRTUAL_MOD_MAP;
    }
    if modmap {
        changed |= MODIFIER_MAP | VIRTUAL_MOD_MAP;
    }
    let clients = wanting_clients(server, SEL_MAP_NOTIFY, EV_MAP_NOTIFY, changed as u32);
    if clients.is_empty() {
        return clients;
    }
    let (min, max) = (
        server.keyboard_layout().min_keycode(),
        server.keyboard_layout().max_keycode(),
    );
    let n = (max as usize + 1 - min as usize).min(255) as u8;
    let range = |bit: u16| if changed & bit != 0 { (min, n) } else { (0, 0) };
    let syms = range(KEY_SYMS);
    let acts = range(KEY_ACTIONS);
    let mmap = range(MODIFIER_MAP);
    let vmmap = range(VIRTUAL_MOD_MAP);
    let mut b = Buf::new();
    b.u8(XKB_EVENT_BASE)
        .u8(EV_MAP_NOTIFY)
        .u16(0)
        .u32(server.server_time())
        .u8(KBD_DEVICE_ID)
        .u8(0) // ptrBtnActions
        .u16(changed)
        .u8(min)
        .u8(max)
        .u8(0) // firstType
        .u8(0) // nTypes: the key types never change
        .u8(syms.0)
        .u8(syms.1)
        .u8(acts.0)
        .u8(acts.1)
        .u8(0) // firstKeyBehavior
        .u8(0)
        .u8(0) // firstKeyExplicit
        .u8(0)
        .u8(mmap.0)
        .u8(mmap.1)
        .u8(vmmap.0)
        .u8(vmmap.1)
        .u16(0); // virtualMods
    let ev = b.finish_event();
    for &c in &clients {
        queue_to(server, c, ev.clone());
    }
    clients
}

/// Clients that selected event `ev` with a detail overlapping `detail`.
fn wanting_clients(server: &Server, sel_bit: u16, ev: u8, detail: u32) -> Vec<u32> {
    let mut v: Vec<u32> = server
        .ext
        .xkb
        .clients
        .iter()
        .filter(|(_, c)| {
            c.selected & sel_bit != 0 && c.details.get(&ev).copied().unwrap_or(0) & detail != 0
        })
        .map(|(&id, _)| id)
        .collect();
    v.sort_unstable();
    v
}

pub fn send_state_notify(
    server: &mut Server,
    changed: u16,
    keycode: u8,
    event_type: u8,
    req_major: u8,
    req_minor: u8,
) {
    let clients = wanting_clients(server, SEL_STATE_NOTIFY, EV_STATE_NOTIFY, changed as u32);
    if clients.is_empty() {
        return;
    }
    let time = server.server_time();
    let ev = encode_state_notify(
        &server.ext.xkb,
        changed,
        keycode,
        event_type,
        req_major,
        req_minor,
        time,
    );
    for c in clients {
        queue_to(server, c, ev.clone());
    }
}

fn send_indicator_state_notify(server: &mut Server, old: u32) {
    let new = server.ext.xkb.indicator_state();
    let changed = old ^ new;
    let clients = wanting_clients(server, SEL_INDICATOR_STATE_NOTIFY, 4, changed);
    if clients.is_empty() {
        return;
    }
    let mut b = Buf::new();
    b.u8(XKB_EVENT_BASE)
        .u8(4)
        .u16(0)
        .u32(server.server_time())
        .u8(KBD_DEVICE_ID)
        .zeros(3)
        .u32(new)
        .u32(changed);
    let ev = b.finish_event();
    for c in clients {
        queue_to(server, c, ev.clone());
    }
}

pub fn encode_state_notify(
    st: &XkbState,
    changed: u16,
    keycode: u8,
    event_type: u8,
    req_major: u8,
    req_minor: u8,
    time: u32,
) -> Vec<u8> {
    let mods = st.effective_mods();
    let mut b = Buf::new();
    b.u8(XKB_EVENT_BASE)
        .u8(EV_STATE_NOTIFY)
        .u16(0)
        .u32(time)
        .u8(KBD_DEVICE_ID)
        .u8(mods)
        .u8(st.base_mods)
        .u8(st.latched_mods)
        .u8(st.locked_mods)
        .u8(st.group) // group
        .i16(0) // baseGroup
        .i16(0) // latchedGroup
        .u8(st.group) // lockedGroup
        .u8(mods) // compatState
        .u8(mods) // grabMods
        .u8(mods) // compatGrabMods
        .u8(mods) // lookupMods
        .u8(mods) // compatLookupMods
        .u16(st.ptr_buttons)
        .u16(changed)
        .u8(keycode)
        .u8(event_type)
        .u8(req_major)
        .u8(req_minor);
    b.finish_event()
}

/// GetMap request fields.
#[derive(Debug, Clone, Copy, Default)]
pub struct GetMapReq {
    pub full: u16,
    pub partial: u16,
    pub first_type: u8,
    pub n_types: u8,
    pub first_key_sym: u8,
    pub n_key_syms: u8,
    pub first_key_act: u8,
    pub n_key_acts: u8,
    pub first_key_behavior: u8,
    pub n_key_behaviors: u8,
    pub virtual_mods: u16,
    pub first_key_explicit: u8,
    pub n_key_explicit: u8,
    pub first_mod_map_key: u8,
    pub n_mod_map_keys: u8,
    pub first_vmod_map_key: u8,
    pub n_vmod_map_keys: u8,
}

impl GetMapReq {
    pub fn parse(d: &[u8]) -> GetMapReq {
        GetMapReq {
            full: r16(d, 2),
            partial: r16(d, 4),
            first_type: r8(d, 6),
            n_types: r8(d, 7),
            first_key_sym: r8(d, 8),
            n_key_syms: r8(d, 9),
            first_key_act: r8(d, 10),
            n_key_acts: r8(d, 11),
            first_key_behavior: r8(d, 12),
            n_key_behaviors: r8(d, 13),
            virtual_mods: r16(d, 14),
            first_key_explicit: r8(d, 16),
            n_key_explicit: r8(d, 17),
            first_mod_map_key: r8(d, 18),
            n_mod_map_keys: r8(d, 19),
            first_vmod_map_key: r8(d, 20),
            n_vmod_map_keys: r8(d, 21),
        }
    }
}

/// Resolve a requested key range for a map part. Err(()) means BadValue.
fn key_range(km: &Keymap, req: &GetMapReq, bit: u16, first: u8, n: u8) -> Result<(u8, u8), ()> {
    if req.full & bit != 0 {
        Ok((km.min, km.nkeys() as u8))
    } else if req.partial & bit != 0 {
        if n == 0 {
            return Ok((first, 0));
        }
        if first < km.min || first as usize + n as usize - 1 > km.max as usize {
            return Err(());
        }
        Ok((first, n))
    } else {
        Ok((0, 0))
    }
}

/// (mods mask, [(entry mods, level)]) of a key type, as xkeyboard-config
/// defines them (LevelThree is Mod5)
fn type_desc(index: u8) -> (u8, Vec<(u8, u8)>) {
    const L3: u8 = MOD5;
    match index {
        TYPE_ONE_LEVEL => (0, vec![]),
        TYPE_TWO_LEVEL => (SHIFT, vec![(SHIFT, 1)]),
        TYPE_ALPHABETIC => (SHIFT | LOCK, vec![(SHIFT, 1), (LOCK, 1)]),
        TYPE_KEYPAD => (SHIFT | MOD2, vec![(SHIFT, 1), (MOD2, 1)]),
        TYPE_FOUR_LEVEL => (SHIFT | L3, vec![(SHIFT, 1), (L3, 2), (SHIFT | L3, 3)]),
        TYPE_FOUR_LEVEL_ALPHABETIC => (
            SHIFT | LOCK | L3,
            vec![
                (SHIFT, 1),
                (LOCK, 1),
                (L3, 2),
                (SHIFT | L3, 3),
                (LOCK | L3, 3),
                (SHIFT | LOCK | L3, 2),
            ],
        ),
        _ => (
            // FOUR_LEVEL_SEMIALPHABETIC: Caps Lock affects levels 1/2 only
            SHIFT | LOCK | L3,
            vec![
                (SHIFT, 1),
                (LOCK, 1),
                (L3, 2),
                (SHIFT | L3, 3),
                (LOCK | L3, 2),
                (SHIFT | LOCK | L3, 3),
            ],
        ),
    }
}

fn type_levels(index: u8) -> u8 {
    match index {
        TYPE_ONE_LEVEL => 1,
        TYPE_FOUR_LEVEL..=TYPE_FOUR_LEVEL_SEMIALPHABETIC => 4,
        _ => 2,
    }
}

const TYPE_NAMES: [&str; NUM_TYPES as usize] = [
    "ONE_LEVEL",
    "TWO_LEVEL",
    "ALPHABETIC",
    "KEYPAD",
    "FOUR_LEVEL",
    "FOUR_LEVEL_ALPHABETIC",
    "FOUR_LEVEL_SEMIALPHABETIC",
];
const LEVEL_NAMES: [&[&str]; NUM_TYPES as usize] = [
    &["Any"],
    &["Base", "Shift"],
    &["Base", "Caps"],
    &["Base", "Number"],
    &["Base", "Shift", "Alt Base", "Shift Alt"],
    &["Base", "Shift", "Alt Base", "Shift Alt"],
    &["Base", "Shift", "Alt Base", "Shift Alt"],
];
const INDICATOR_NAMES: [&str; 3] = ["Caps Lock", "Num Lock", "Scroll Lock"];

/// Encode an XkbGetMap reply. Returns None for an invalid range (BadValue).
pub fn encode_get_map(km: &Keymap, req: &GetMapReq, seq: u16) -> Option<Vec<u8>> {
    let present = (req.full | req.partial) & ALL_MAP_PARTS;
    let (first_type, n_types) = if req.full & KEY_TYPES != 0 {
        (0, NUM_TYPES)
    } else if req.partial & KEY_TYPES != 0 {
        if req.first_type as u16 + req.n_types as u16 > NUM_TYPES as u16 {
            return None;
        }
        (req.first_type, req.n_types)
    } else {
        (0, 0)
    };
    let syms = key_range(km, req, KEY_SYMS, req.first_key_sym, req.n_key_syms).ok()?;
    let acts = key_range(km, req, KEY_ACTIONS, req.first_key_act, req.n_key_acts).ok()?;
    let behs = key_range(
        km,
        req,
        KEY_BEHAVIORS,
        req.first_key_behavior,
        req.n_key_behaviors,
    )
    .ok()?;
    let expl = key_range(
        km,
        req,
        EXPLICIT_COMPONENTS,
        req.first_key_explicit,
        req.n_key_explicit,
    )
    .ok()?;
    let mmap = key_range(
        km,
        req,
        MODIFIER_MAP,
        req.first_mod_map_key,
        req.n_mod_map_keys,
    )
    .ok()?;
    let vmmap = key_range(
        km,
        req,
        VIRTUAL_MOD_MAP,
        req.first_vmod_map_key,
        req.n_vmod_map_keys,
    )
    .ok()?;
    let virtual_mods = if req.full & VIRTUAL_MODS != 0 {
        0xffff
    } else if req.partial & VIRTUAL_MODS != 0 {
        req.virtual_mods
    } else {
        0
    };
    let keys = |r: (u8, u8)| (0..r.1 as u16).map(move |i| (r.0 as u16 + i) as u8);

    let total_syms: usize = keys(syms).map(|k| km.key(k).n_syms()).sum();
    let act_counts: Vec<u8> = keys(acts)
        .map(|k| {
            let d = km.key(k);
            if d.action.is_some() {
                d.n_syms() as u8
            } else {
                0
            }
        })
        .collect();
    let total_acts: usize = act_counts.iter().map(|&c| c as usize).sum();
    let modmap_keys: Vec<(u8, u8)> = keys(mmap)
        .map(|k| (k, km.modmap(k)))
        .filter(|&(_, m)| m != 0)
        .collect();
    let vmodmap_keys: Vec<(u8, u16)> = keys(vmmap)
        .map(|k| (k, km.key(k).vmods))
        .filter(|&(_, m)| m != 0)
        .collect();

    let mut b = Buf::reply(KBD_DEVICE_ID, seq);
    b.u16(0) // pad
        .u8(km.min)
        .u8(km.max)
        .u16(present)
        .u8(first_type)
        .u8(n_types)
        .u8(NUM_TYPES) // totalTypes
        .u8(syms.0)
        .u16(total_syms as u16)
        .u8(syms.1)
        .u8(acts.0)
        .u16(total_acts as u16)
        .u8(acts.1)
        .u8(behs.0)
        .u8(behs.1)
        .u8(0) // totalKeyBehaviors
        .u8(expl.0)
        .u8(expl.1)
        .u8(0) // totalKeyExplicit
        .u8(mmap.0)
        .u8(mmap.1)
        .u8(modmap_keys.len() as u8)
        .u8(vmmap.0)
        .u8(vmmap.1)
        .u8(vmodmap_keys.len() as u8)
        .u8(0) // pad
        .u16(virtual_mods);
    debug_assert_eq!(b.len(), 40);

    // Key types
    for t in first_type..first_type + n_types {
        let (mask, entries) = type_desc(t);
        b.u8(mask)
            .u8(mask)
            .u16(0)
            .u8(type_levels(t))
            .u8(entries.len() as u8)
            .u8(0) // preserve
            .u8(0);
        for (m, level) in entries {
            b.u8(1).u8(m).u8(level).u8(m).u16(0).u16(0);
        }
    }
    // Key symbol maps
    for k in keys(syms) {
        let d = km.key(k);
        // ktIndex[4], groupInfo (number of groups, out-of-range groups
        // wrap), width, then width keysyms per group
        for g in 0..4 {
            b.u8(d.groups.get(g).map(|g| g.0).unwrap_or(0));
        }
        let width = d.width();
        b.u8(d.groups.len() as u8)
            .u8(width.max(1) as u8)
            .u16(d.n_syms() as u16);
        for (_, levels) in &d.groups {
            for l in 0..width {
                b.u32(levels.get(l).copied().unwrap_or(0));
            }
        }
    }
    // Key actions
    if present & KEY_ACTIONS != 0 {
        b.bytes(&act_counts).align4();
        for (i, k) in keys(acts).enumerate() {
            if act_counts[i] == 0 {
                continue;
            }
            let (kind, m) = km.key(k).action.unwrap_or((0, 0));
            let flags = if kind == SA_SET_MODS {
                SA_CLEAR_LOCKS
            } else {
                0
            };
            for _ in 0..act_counts[i] {
                b.u8(kind).u8(flags).u8(m).u8(m).u8(0).u8(0).u16(0);
            }
        }
    }
    // Key behaviors: none. Virtual mods:
    if present & VIRTUAL_MODS != 0 {
        for i in 0..16 {
            if virtual_mods & (1 << i) != 0 {
                b.u8(VMODS.get(i).map(|v| v.1).unwrap_or(0));
            }
        }
        b.align4();
    }
    // Explicit components: none (list is empty, pad is a no-op).
    if present & MODIFIER_MAP != 0 {
        for (k, m) in &modmap_keys {
            b.u8(*k).u8(*m);
        }
        b.align4();
    }
    if present & VIRTUAL_MOD_MAP != 0 {
        for (k, m) in &vmodmap_keys {
            b.u8(*k).u8(0).u16(*m);
        }
    }
    Some(b.finish_reply())
}

pub fn encode_get_state(st: &XkbState, seq: u16) -> Vec<u8> {
    let mods = st.effective_mods();
    let mut b = Buf::reply(KBD_DEVICE_ID, seq);
    b.u8(mods)
        .u8(st.base_mods)
        .u8(st.latched_mods)
        .u8(st.locked_mods)
        .u8(st.group) // group
        .u8(st.group) // lockedGroup
        .i16(0) // baseGroup
        .i16(0) // latchedGroup
        .u8(mods) // compatState
        .u8(mods) // grabMods
        .u8(mods) // compatGrabMods
        .u8(mods) // lookupMods
        .u8(mods) // compatLookupMods
        .u8(0)
        .u16(st.ptr_buttons);
    b.finish_reply()
}

pub fn encode_get_controls(km: &Keymap, seq: u16) -> Vec<u8> {
    let mut b = Buf::reply(KBD_DEVICE_ID, seq);
    b.u8(1) // mouseKeysDfltBtn
        .u8(km.num_groups()) // numGroups
        .u8(0) // groupsWrap
        .u8(0) // internalMods
        .u8(0) // ignoreLockMods
        .u8(0) // internalRealMods
        .u8(0) // ignoreLockRealMods
        .u8(0)
        .u16(0) // internalVMods
        .u16(0) // ignoreLockVMods
        .u16(660) // repeatDelay
        .u16(40) // repeatInterval
        .u16(300) // slowKeysDelay
        .u16(300) // debounceDelay
        .u16(160) // mouseKeysDelay
        .u16(40) // mouseKeysInterval
        .u16(30) // mouseKeysTimeToMax
        .u16(10) // mouseKeysMaxSpeed
        .i16(0) // mouseKeysCurve
        .u16(0) // accessXOption
        .u16(120) // accessXTimeout
        .u16(0)
        .u16(0)
        .u16(0)
        .u32(0) // accessXTimeoutMask
        .u32(0) // accessXTimeoutValues
        .u32(0x1 | 0x200); // enabledControls: RepeatKeys | AudibleBell
    let mut per_key = [0xffu8; 32];
    for kc in km.min..=km.max {
        if km.modmap(kc) != 0 {
            per_key[kc as usize / 8] &= !(1 << (kc % 8));
        }
    }
    per_key[0] &= !0xff; // keycodes 0..7 don't exist
    b.bytes(&per_key);
    debug_assert_eq!(b.len(), 92);
    b.finish_reply()
}

/// GetNames reply. `atoms` resolves names to atoms.
pub fn encode_get_names(
    km: &Keymap,
    which: u32,
    seq: u16,
    atoms: &mut dyn FnMut(&str) -> u32,
) -> Vec<u8> {
    const SUPPORTED: u32 = 0x3fff;
    let which = which & SUPPORTED;
    let indicators: u32 = 0x7;
    let vmods: u16 = (1 << VMODS.len()) - 1;
    let groups: u8 = (1u8 << km.num_groups()) - 1;
    let n_kt_levels: u16 = (0..NUM_TYPES).map(|t| type_levels(t) as u16).sum();
    let mut b = Buf::reply(KBD_DEVICE_ID, seq);
    b.u32(which)
        .u8(km.min)
        .u8(km.max)
        .u8(NUM_TYPES)
        .u8(groups)
        .u16(vmods)
        .u8(km.min) // firstKey
        .u8(km.nkeys() as u8) // nKeys
        .u32(indicators)
        .u8(0) // nRadioGroups
        .u8(0) // nKeyAliases
        .u16(n_kt_levels)
        .u32(0);
    let components = [
        (1 << 0, "evdev+aliases(qwerty)"),
        (1 << 1, "pc(pc105)"),
        (1 << 2, "pc+us+inet(evdev)"),
        (1 << 3, "pc+us+inet(evdev)"),
        (1 << 4, "complete"),
        (1 << 5, "complete"),
    ];
    for (bit, name) in components {
        if which & bit != 0 {
            b.u32(atoms(name));
        }
    }
    if which & (1 << 6) != 0 {
        for n in TYPE_NAMES {
            b.u32(atoms(n));
        }
    }
    if which & (1 << 7) != 0 {
        for t in 0..NUM_TYPES {
            b.u8(type_levels(t));
        }
        b.align4();
        for levels in LEVEL_NAMES {
            for n in levels.iter() {
                b.u32(atoms(n));
            }
        }
    }
    if which & (1 << 8) != 0 {
        for n in INDICATOR_NAMES {
            b.u32(atoms(n));
        }
    }
    if which & (1 << 11) != 0 {
        for (n, _) in VMODS {
            b.u32(atoms(n));
        }
    }
    if which & (1 << 12) != 0 {
        let names = km
            .groups
            .as_ref()
            .map(|g| g.names.as_slice())
            .unwrap_or(&[]);
        for g in 0..km.num_groups() as usize {
            match names.get(g).filter(|n| !n.is_empty()) {
                Some(n) => b.u32(atoms(n)),
                None if g == 0 => b.u32(atoms("English (US)")),
                None => b.u32(0),
            };
        }
    }
    if which & (1 << 9) != 0 {
        for kc in km.min..=km.max {
            b.bytes(&key_name(kc));
        }
    }
    // KeyAliases (bit 10) and RGNames (bit 13): empty lists.
    b.finish_reply()
}

/// Four-byte XKB key name for a keycode ("I008" style, like Xorg uses for
/// keys without a symbolic name).
pub fn key_name(kc: u8) -> [u8; 4] {
    let s = format!("I{:03}", kc);
    let b = s.as_bytes();
    [b[0], b[1], b[2], b[3]]
}

/// Symbol interpretations returned by GetCompatMap: (keysym, action, mods, vmod).
fn sym_interprets() -> Vec<(u32, u8, u8)> {
    vec![
        (0xffe1, SA_SET_MODS, 0xff),
        (0xffe2, SA_SET_MODS, 0xff),
        (0xffe3, SA_SET_MODS, 0xff),
        (0xffe4, SA_SET_MODS, 0xff),
        (0xffe5, SA_LOCK_MODS, 0xff),
        (0xffe9, SA_SET_MODS, 1),
        (0xffea, SA_SET_MODS, 1),
        (0xffeb, SA_SET_MODS, 3),
        (0xffec, SA_SET_MODS, 3),
        (0xff7f, SA_LOCK_MODS, 0),
        (0xfe03, SA_SET_MODS, 2),
    ]
}

pub fn encode_get_compat_map(
    groups: u8,
    get_all: bool,
    first_si: u16,
    n_si: u16,
    seq: u16,
) -> Option<Vec<u8>> {
    let si = sym_interprets();
    let total = si.len() as u16;
    let (first, n) = if get_all {
        (0, total)
    } else {
        if first_si as u32 + n_si as u32 > total as u32 {
            return None;
        }
        (first_si, n_si)
    };
    let groups = groups & 0x0f;
    let mut b = Buf::reply(KBD_DEVICE_ID, seq);
    b.u8(groups).u8(0).u16(first).u16(n).u16(total).zeros(16);
    for &(sym, kind, vmod) in &si[first as usize..(first + n) as usize] {
        let flags = if kind == SA_SET_MODS {
            SA_CLEAR_LOCKS | SA_USE_MOD_MAP_MODS
        } else {
            SA_USE_MOD_MAP_MODS
        };
        // match = AnyOfOrNone (1) with mods = all
        b.u32(sym).u8(0xff).u8(1).u8(vmod).u8(0);
        b.u8(kind).u8(flags).u8(0).u8(0).u8(0).u8(0).u16(0);
    }
    for _ in 0..groups.count_ones() {
        b.u8(0).u8(0).u16(0);
    }
    Some(b.finish_reply())
}

/// Indicator maps: (whichMods, mods, vmods) for Caps Lock / Num Lock / Scroll Lock.
fn indicator_map(i: u32) -> (u8, u8, u16) {
    match i {
        0 => (0x04, LOCK, 0),      // UseLocked
        1 => (0x04, MOD2, 1 << 0), // UseLocked, NumLock vmod
        _ => (0, 0, 0),
    }
}

pub fn encode_get_indicator_map(which: u32, seq: u16) -> Vec<u8> {
    let mut b = Buf::reply(KBD_DEVICE_ID, seq);
    b.u32(which).u32(0x7).u8(32).zeros(15);
    for i in 0..32 {
        if which & (1 << i) != 0 {
            let (which_mods, mods, vmods) = indicator_map(i);
            b.u8(0) // flags
                .u8(0) // whichGroups
                .u8(0) // groups
                .u8(which_mods)
                .u8(mods)
                .u8(mods)
                .u16(vmods)
                .u32(0); // ctrls
        }
    }
    b.finish_reply()
}

pub fn encode_get_indicator_state(st: &XkbState, seq: u16) -> Vec<u8> {
    let mut b = Buf::reply(KBD_DEVICE_ID, seq);
    b.u32(st.indicator_state());
    b.finish_reply()
}

pub fn encode_per_client_flags(c: &XkbClient, seq: u16) -> Vec<u8> {
    let mut b = Buf::reply(KBD_DEVICE_ID, seq);
    b.u32(PCF_ALL)
        .u32(c.per_client_flags)
        .u32(c.auto_ctrls)
        .u32(c.auto_ctrls_values);
    b.finish_reply()
}

pub fn encode_get_device_info(wanted: u16, dev_type: u32, seq: u16) -> Vec<u8> {
    let name = b"Virtual core keyboard";
    let mut b = Buf::reply(KBD_DEVICE_ID, seq);
    b.u16(0) // present
        .u16(0) // supported
        .u16(wanted) // unsupported
        .u16(0) // nDeviceLedFBs
        .u8(0)
        .u8(0)
        .u8(0)
        .u8(0)
        .u8(0) // totalBtns
        .u8(1) // hasOwnState
        .u16(0x0500) // dfltKbdFB (XkbDfltXIId | KbdFeedbackClass)
        .u16(0x0500) // dfltLedFB
        .u16(0)
        .u32(dev_type)
        .u16(name.len() as u16)
        .bytes(name)
        .align4();
    b.finish_reply()
}

fn check_device(spec: u16) -> bool {
    spec == USE_CORE_KBD || spec == KBD_DEVICE_ID as u16
}

/// Handle an XKB request. `keymap` is the current snapshot of the server
/// keyboard layout.
pub fn handle(
    server: &mut Server,
    client: u32,
    keymap: &Keymap,
    minor: u8,
    seq: u16,
    data: &[u8],
    out: &mut Vec<u8>,
) {
    let bad = |code: u8, val: u32| error(code, seq, val, minor as u16, XKB_MAJOR);
    // All requests except UseExtension and SetDebuggingFlags start with a deviceSpec.
    if minor != 0 && minor != 101 && !check_device(r16(data, 0)) {
        return out.extend(bad(XKB_ERROR_BASE, r16(data, 0) as u32));
    }
    match minor {
        0 => {
            let (major, minor_v) = (r16(data, 0), r16(data, 2));
            log::debug!("XKB: UseExtension {}.{}", major, minor_v);
            let mut b = Buf::reply((major == 1) as u8, seq);
            b.u16(1).u16(0);
            server.ext.xkb.clients.entry(client).or_default();
            out.extend(b.finish_reply());
        }
        1 => select_events(server, client, data),
        3 => {} // Bell: no audible output from extensions
        4 => out.extend(encode_get_state(&server.ext.xkb, seq)),
        5 => {
            // LatchLockState
            let (affect_locks, locks) = (r8(data, 2), r8(data, 3));
            let (affect_latches, latches) = (r8(data, 6), r8(data, 7));
            let st = &mut server.ext.xkb;
            let (old_lock, old_latch) = (st.locked_mods, st.latched_mods);
            let old_ind = st.indicator_state();
            st.locked_mods = (st.locked_mods & !affect_locks) | (locks & affect_locks);
            st.latched_mods = (st.latched_mods & !affect_latches) | (latches & affect_latches);
            let mut changed = 0;
            if st.locked_mods != old_lock {
                changed |= STATE_MODIFIER_LOCK;
            }
            if st.latched_mods != old_latch {
                changed |= STATE_MODIFIER_LATCH;
            }
            if changed != 0 {
                changed |= STATE_MODIFIER_STATE | STATE_COMPAT_STATE | STATE_LOOKUP_MODS;
                send_state_notify(server, changed, 0, 0, XKB_MAJOR, minor);
            }
            if server.ext.xkb.indicator_state() != old_ind {
                send_indicator_state_notify(server, old_ind);
            }
        }
        6 => out.extend(encode_get_controls(keymap, seq)),
        8 => match encode_get_map(keymap, &GetMapReq::parse(data), seq) {
            Some(r) => out.extend(r),
            None => out.extend(bad(err::BAD_VALUE, 0)),
        },
        10 => {
            let (groups, all, first, n) =
                (r8(data, 2), r8(data, 3) != 0, r16(data, 4), r16(data, 6));
            match encode_get_compat_map(groups, all, first, n, seq) {
                Some(r) => out.extend(r),
                None => out.extend(bad(err::BAD_VALUE, n as u32)),
            }
        }
        12 => out.extend(encode_get_indicator_state(&server.ext.xkb, seq)),
        13 => out.extend(encode_get_indicator_map(r32(data, 4), seq)),
        15 => {
            // GetNamedIndicator: deviceSpec, ledClass, ledID, pad, indicator
            let indicator = r32(data, 8);
            let name = server
                .get_atom_name(crate::protocol::Atom(indicator))
                .map(String::from);
            let ndx = name
                .as_deref()
                .and_then(|n| INDICATOR_NAMES.iter().position(|&x| x == n));
            let mut b = Buf::reply(KBD_DEVICE_ID, seq);
            b.u32(indicator);
            match ndx {
                Some(i) => {
                    let on = server.ext.xkb.indicator_state() & (1 << i) != 0;
                    let (which_mods, mods, vmods) = indicator_map(i as u32);
                    b.u8(1).u8(on as u8).u8(1).u8(i as u8);
                    b.u8(0)
                        .u8(0)
                        .u8(0)
                        .u8(which_mods)
                        .u8(mods)
                        .u8(mods)
                        .u16(vmods)
                        .u32(0);
                    b.u8(1);
                }
                None => {
                    b.zeros(16).u8(1);
                }
            }
            out.extend(b.finish_reply());
        }
        17 => {
            let which = r32(data, 4);
            let r = encode_get_names(keymap, which, seq, &mut |n| atom(server, n));
            out.extend(r);
        }
        19 => {
            // GetGeometry: no geometry is available.
            let mut b = Buf::reply(KBD_DEVICE_ID, seq);
            b.u32(r32(data, 4)).u8(0);
            out.extend(b.finish_reply());
        }
        21 => {
            let (change, value) = (r32(data, 4), r32(data, 8));
            let (ctrls_change, auto_ctrls, auto_values) =
                (r32(data, 12), r32(data, 16), r32(data, 20));
            let c = server.ext.xkb.clients.entry(client).or_default();
            let change = change & PCF_ALL;
            c.per_client_flags = (c.per_client_flags & !change) | (value & change);
            c.auto_ctrls = (c.auto_ctrls & !ctrls_change) | (auto_ctrls & ctrls_change);
            c.auto_ctrls_values =
                (c.auto_ctrls_values & !ctrls_change) | (auto_values & ctrls_change);
            let c = c.clone();
            out.extend(encode_per_client_flags(&c, seq));
        }
        22 => {
            // ListComponents: nothing to list.
            out.extend(Buf::reply(KBD_DEVICE_ID, seq).finish_reply());
        }
        23 => {
            // GetKbdByName: loading keymaps by name is not supported.
            let mut b = Buf::reply(KBD_DEVICE_ID, seq);
            b.u8(keymap.min).u8(keymap.max).u8(0).u8(0).u16(0).u16(0);
            out.extend(b.finish_reply());
        }
        24 => {
            let dev_type = atom(server, "KEYBOARD");
            out.extend(encode_get_device_info(r16(data, 2), dev_type, seq));
        }
        101 => {
            // SetDebuggingFlags: msgLength, pad, affectFlags, flags, affectCtrls, ctrls
            let st = &mut server.ext.xkb;
            let (af, f, ac, c) = (r32(data, 4), r32(data, 8), r32(data, 12), r32(data, 16));
            st.debug_flags = (st.debug_flags & !af) | (f & af);
            st.debug_ctrls = (st.debug_ctrls & !ac) | (c & ac);
            let mut b = Buf::reply(0, seq);
            b.u32(st.debug_flags).u32(st.debug_ctrls).u32(0).u32(0);
            out.extend(b.finish_reply());
        }
        // Set* requests without replies: accepted, the keymap is fixed.
        7 | 9 | 11 | 14 | 16 | 18 | 20 | 25 => {
            log::debug!("XKB: ignoring set request {}", minor);
        }
        _ => out.extend(bad(err::BAD_REQUEST, 0)),
    }
}

fn select_events(server: &mut Server, client: u32, d: &[u8]) {
    let affect_which = r16(d, 2);
    let clear = r16(d, 4);
    let select_all = r16(d, 6);
    let affect_map = r16(d, 8);
    let map = r16(d, 10);
    let c = server.ext.xkb.clients.entry(client).or_default();
    let mut off = 12;
    for ev in 0..12u8 {
        let bit = 1u16 << ev;
        if affect_which & bit == 0 {
            continue;
        }
        let (affect, values): (u32, u32) = if clear & bit != 0 {
            (!0, 0)
        } else if select_all & bit != 0 {
            (!0, !0)
        } else if ev == 1 {
            (affect_map as u32, map as u32)
        } else {
            let size = match ev {
                0 | 2 | 6 | 10 | 11 => 2,
                3..=5 => 4,
                _ => 1,
            };
            let rd = |o: usize| match size {
                1 => r8(d, o) as u32,
                2 => r16(d, o) as u32,
                _ => r32(d, o),
            };
            let v = (rd(off), rd(off + size));
            off += 2 * size;
            v
        };
        let det = c.details.entry(ev).or_insert(0);
        *det = (*det & !affect) | (values & affect);
        if *det != 0 {
            c.selected |= bit;
        } else {
            c.selected &= !bit;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    pub fn test_keymap() -> Keymap {
        let mut syms = vec![Vec::new(); 248];
        let set = |s: &mut Vec<Vec<u32>>, kc: u8, v: &[u32]| s[(kc - 8) as usize] = v.to_vec();
        set(&mut syms, 38, &[0x61, 0x41]); // a A
        set(&mut syms, 10, &[0x31, 0x21]); // 1 !
        set(&mut syms, 50, &[0xffe1]); // Shift_L
        set(&mut syms, 66, &[0xffe5]); // Caps_Lock
        set(&mut syms, 65, &[0x20]); // space
        let mods = syms
            .iter()
            .map(|v| modifier_for_keysym(v.first().copied().unwrap_or(0)).0)
            .collect();
        Keymap {
            min: 8,
            max: 255,
            syms,
            mods,
            four_level: false,
            groups: None,
        }
    }

    #[test]
    fn core_reply_parsing() {
        let mut r = vec![0u8; 32];
        r[0] = 1;
        r[1] = 2;
        for s in [0x61u32, 0x41, 0xffe1, 0] {
            r.extend_from_slice(&s.to_le_bytes());
        }
        let km = Keymap::from_core_reply(8, &r).unwrap();
        assert_eq!(km.max, 9);
        assert_eq!(km.keysyms(8), &[0x61, 0x41]);
        assert_eq!(km.keysyms(9), &[0xffe1]);
        assert_eq!(km.key(8).kt, TYPE_ALPHABETIC);
        assert_eq!(km.key(9).kt, TYPE_ONE_LEVEL);
        assert_eq!(km.modmap(9), SHIFT);
    }

    #[test]
    fn get_map_full_layout() {
        let km = test_keymap();
        let req = GetMapReq {
            full: ALL_MAP_PARTS,
            ..Default::default()
        };
        let r = encode_get_map(&km, &req, 9).unwrap();
        assert_eq!(r[0], 1);
        assert_eq!(r[1], KBD_DEVICE_ID);
        assert_eq!(r16(&r, 2), 9);
        assert_eq!(r.len() % 4, 0);
        assert_eq!(r32(&r, 4) as usize, (r.len() - 32) / 4);
        assert_eq!((r[10], r[11]), (8, 255));
        assert_eq!(r16(&r, 12), ALL_MAP_PARTS);
        assert_eq!((r[14], r[15], r[16]), (0, 7, 7)); // firstType, nTypes, totalTypes
        assert_eq!(r[17], 8); // firstKeySym
        assert_eq!(r16(&r, 18), 2 + 2 + 1 + 1 + 1); // totalSyms
        assert_eq!(r[20], 248); // nKeySyms
        assert_eq!(r16(&r, 22), 2); // totalActions (Shift_L, Caps_Lock)
        assert_eq!(r[33], 2); // totalModMapKeys
        assert_eq!(r[36], 0); // totalVModMapKeys
        assert_eq!(r16(&r, 38), 0xffff);

        // Walk the body to validate the computed length.
        let mut off = 40;
        for _ in 0..NUM_TYPES {
            let n_entries = r[off + 5] as usize;
            off += 8 + n_entries * 8;
        }
        for _ in 0..248 {
            let nsyms = r16(&r, off + 6) as usize;
            off += 8 + nsyms * 4;
        }
        off += 248usize.div_ceil(4) * 4; // action counts
        off += 2 * 8; // actions
        off += 16; // vmods
        off += 4; // modmap: 2 entries * 2 bytes
        assert_eq!(off, r.len());
    }

    #[test]
    fn get_map_partial_range() {
        let km = test_keymap();
        let req = GetMapReq {
            partial: KEY_SYMS,
            first_key_sym: 38,
            n_key_syms: 1,
            ..Default::default()
        };
        let r = encode_get_map(&km, &req, 1).unwrap();
        assert_eq!(r16(&r, 12), KEY_SYMS);
        assert_eq!(r[17], 38);
        assert_eq!(r[20], 1);
        assert_eq!(r.len(), 40 + 8 + 8);
        assert_eq!(r[40], TYPE_ALPHABETIC);
        assert_eq!(r[44], 1); // groupInfo
        assert_eq!(r[45], 2); // width
        assert_eq!(r32(&r, 48), 0x61);
        assert_eq!(r32(&r, 52), 0x41);
        let bad = GetMapReq {
            partial: KEY_SYMS,
            first_key_sym: 2,
            n_key_syms: 1,
            ..Default::default()
        };
        assert!(encode_get_map(&km, &bad, 1).is_none());
    }

    #[test]
    fn four_level_keys() {
        let mut km = test_keymap();
        let set = |km: &mut Keymap, kc: u8, v: &[u32]| km.syms[(kc - 8) as usize] = v.to_vec();
        set(&mut km, 26, &[0x65, 0x45, 0x20ac, 0xa2]); // e E EuroSign cent
        set(&mut km, 24, &[0x61, 0x41, 0xe6, 0xc6]); // a A ae AE
        set(&mut km, 10, &[0x26, 0x31, 0xb9, 0xa1]); // & 1 onesuperior exclamdown
        set(&mut km, 11, &[0x31, 0x21, 0, 0]);
        // Without four_level, columns 3/4 are a second group: ignored
        assert_eq!(km.key(26).kt, TYPE_ALPHABETIC);
        assert_eq!(km.key(26).syms, vec![0x65, 0x45]);
        km.four_level = true;
        let e = km.key(26);
        assert_eq!(e.kt, TYPE_FOUR_LEVEL_SEMIALPHABETIC);
        assert_eq!(e.syms, vec![0x65, 0x45, 0x20ac, 0xa2]);
        assert_eq!(km.key(24).kt, TYPE_FOUR_LEVEL_ALPHABETIC);
        assert_eq!(km.key(10).kt, TYPE_FOUR_LEVEL);
        assert_eq!(km.key(11).kt, TYPE_TWO_LEVEL);
        // Level of Mod5 (LevelThree) and Shift+Mod5 in each 4-level type
        let level = |kt: u8, state: u8| {
            let (mask, entries) = type_desc(kt);
            entries
                .iter()
                .find(|(m, _)| *m == state & mask)
                .map(|e| e.1)
                .unwrap_or(0)
        };
        for kt in TYPE_FOUR_LEVEL..=TYPE_FOUR_LEVEL_SEMIALPHABETIC {
            assert_eq!(type_levels(kt), 4);
            assert_eq!(level(kt, MOD5), 2);
            assert_eq!(level(kt, MOD5 | SHIFT), 3);
            assert_eq!(level(kt, SHIFT | MOD2), 1);
        }
        // The GetMap body has 4 keysyms for the key
        let req = GetMapReq {
            partial: KEY_SYMS,
            first_key_sym: 26,
            n_key_syms: 1,
            ..Default::default()
        };
        let r = encode_get_map(&km, &req, 1).unwrap();
        assert_eq!(r[40], TYPE_FOUR_LEVEL_SEMIALPHABETIC);
        assert_eq!((r[44], r[45]), (1, 4)); // groupInfo, width
        assert_eq!(r32(&r, 48 + 8), 0x20ac);
    }

    #[test]
    fn map_notify_replaces_core_mapping_notify() {
        use crate::backend::null::NullBackend;
        let mut s = Server::new(Box::new(NullBackend::new())).unwrap();
        let (xkb_client, core_client) = (s.register_client(), s.register_client());
        // Xlib selects MapNotify (KeyTypes | KeySyms | ModifierMap)
        let mut sel = vec![0u8; 12];
        sel[0..2].copy_from_slice(&USE_CORE_KBD.to_le_bytes());
        sel[2..4].copy_from_slice(&SEL_MAP_NOTIFY.to_le_bytes());
        sel[8..10].copy_from_slice(&7u16.to_le_bytes());
        sel[10..12].copy_from_slice(&7u16.to_le_bytes());
        select_events(&mut s, xkb_client, &sel);
        s.take_client_events(xkb_client);
        s.take_client_events(core_client);

        let mut layout = s.keyboard_layout().clone();
        layout.mapping.change(38, 2, &[0x62, 0x42]);
        layout.modifiers.keycodes[0] = 38;
        s.replace_keyboard_layout(layout.clone());
        assert_eq!(s.get_keyboard_mapping(38, 1).unwrap().1, vec![0x62, 0x42]);
        assert_eq!(s.xkb_keymap().keysyms(38), &[0x62, 0x42]);

        let ev = s.take_client_events(xkb_client);
        assert_eq!(ev.len(), 1);
        assert_eq!((ev[0][0], ev[0][1]), (XKB_EVENT_BASE, EV_MAP_NOTIFY));
        assert_eq!(
            r16(&ev[0], 10),
            KEY_SYMS | KEY_ACTIONS | MODIFIER_MAP | VIRTUAL_MOD_MAP
        );
        assert_eq!((ev[0][16], ev[0][17]), (8, 248)); // firstKeySym, nKeySyms
        let ev = s.take_client_events(core_client);
        assert_eq!(ev.len(), 2);
        assert_eq!(&ev[0][..7], &[34, 0, 0, 0, 1, 8, 248]);
        assert_eq!(ev[1][4], 0); // MappingModifier

        // The same layout again changes nothing
        s.replace_keyboard_layout(layout);
        assert!(s.take_client_events(core_client).is_empty());
    }

    #[test]
    fn state_and_controls_layout() {
        let st = XkbState {
            locked_mods: LOCK,
            base_mods: SHIFT,
            ..Default::default()
        };
        let r = encode_get_state(&st, 3);
        assert_eq!(r.len(), 32);
        assert_eq!(r[8], SHIFT | LOCK);
        assert_eq!(r[9], SHIFT);
        assert_eq!(r[11], LOCK);
        let c = encode_get_controls(&test_keymap(), 3);
        assert_eq!(c.len(), 92);
        assert_eq!(r32(&c, 4), 15);
        assert_eq!(r16(&c, 20), 660);
        // Shift_L (50) does not repeat, 'a' (38) does.
        assert_eq!(c[60 + 50 / 8] & (1 << (50 % 8)), 0);
        assert_ne!(c[60 + 38 / 8] & (1 << (38 % 8)), 0);
    }

    #[test]
    fn names_layout() {
        let km = test_keymap();
        let mut next = 100;
        let r = encode_get_names(&km, 0x3fff, 4, &mut |_| {
            next += 1;
            next
        });
        assert_eq!(r32(&r, 8), 0x3fff);
        assert_eq!(r[14], NUM_TYPES);
        // nKTLevels: 1 + 2 + 2 + 2 + 3 * 4
        assert_eq!(r16(&r, 26), 19);
        // 6 component atoms + 7 type names + levels (7 bytes, padded) +
        // 19 level names + 3 indicators + 4 vmods + 1 group + 248 key names
        let expect = 32 + 6 * 4 + 7 * 4 + 8 + 19 * 4 + 12 + 16 + 4 + 248 * 4;
        assert_eq!(r.len(), expect);
        assert_eq!(&r[expect - 4..], b"I255");
    }

    #[test]
    fn compat_map_and_indicators() {
        let r = encode_get_compat_map(0x1, true, 0, 0, 5).unwrap();
        let n = r16(&r, 12) as usize;
        assert_eq!(n, sym_interprets().len());
        assert_eq!(r16(&r, 14) as usize, n);
        assert_eq!(r.len(), 32 + n * 16 + 4);
        assert!(encode_get_compat_map(0, false, 10, 5, 5).is_none());
        let im = encode_get_indicator_map(0x3, 6);
        assert_eq!(im.len(), 32 + 24);
        assert_eq!(r32(&im, 8), 0x3);
        assert_eq!(im[16], 32);
        assert_eq!(im[32 + 4], LOCK);
    }

    #[test]
    fn device_info_and_flags() {
        let r = encode_get_device_info(0, 77, 2);
        assert_eq!(r32(&r, 28), 77);
        assert_eq!(r16(&r, 32), 21);
        assert_eq!(&r[34..55], b"Virtual core keyboard");
        assert_eq!(r.len(), 56);
        let c = XkbClient {
            per_client_flags: 1,
            ..Default::default()
        };
        let p = encode_per_client_flags(&c, 2);
        assert_eq!(r32(&p, 8), PCF_ALL);
        assert_eq!(r32(&p, 12), 1);
    }

    #[test]
    fn state_notify_layout() {
        let st = XkbState {
            locked_mods: LOCK,
            ..Default::default()
        };
        let e = encode_state_notify(&st, STATE_MODIFIER_LOCK, 66, 2, 0, 0, 1);
        assert_eq!(e.len(), 32);
        assert_eq!(e[0], XKB_EVENT_BASE);
        assert_eq!(e[1], EV_STATE_NOTIFY);
        assert_eq!(e[8], KBD_DEVICE_ID);
        assert_eq!(e[12], LOCK);
        assert_eq!(r16(&e, 26), STATE_MODIFIER_LOCK);
        assert_eq!(e[28], 66);
    }

    #[test]
    fn multi_group_keys() {
        let mut km = test_keymap();
        let mut keys = vec![Vec::new(); 248];
        keys[38 - 8] = vec![vec![0x61, 0x41], vec![0x6c6, 0x6e6]]; // a A / ef EF
        keys[94 - 8] = vec![vec![0x3c, 0x3e, 0x7c, 0xa6], vec![0x2f, 0x7c]];
        keys[9 - 8] = vec![vec![0xff1b]];
        keys[50 - 8] = vec![vec![0xffe1]];
        km.groups = Some(XkbGroups {
            keys,
            names: vec!["English (US)".into(), "Russian".into()],
        });
        assert_eq!(km.num_groups(), 2);
        let d = km.key(38);
        assert_eq!(
            d.groups,
            vec![
                (TYPE_ALPHABETIC, vec![0x61, 0x41]),
                (TYPE_ALPHABETIC, vec![0x6c6, 0x6e6])
            ]
        );
        assert_eq!((d.width(), d.n_syms()), (2, 4));
        let d = km.key(94);
        assert_eq!(
            (d.groups[0].0, d.groups[1].0),
            (TYPE_FOUR_LEVEL, TYPE_TWO_LEVEL)
        );
        assert_eq!((d.width(), d.n_syms()), (4, 8));
        // GetMap: types per group, groupInfo, width, keysyms padded to the
        // width in every group
        let req = GetMapReq {
            partial: KEY_SYMS,
            first_key_sym: 94,
            n_key_syms: 1,
            ..Default::default()
        };
        let r = encode_get_map(&km, &req, 1).unwrap();
        assert_eq!(r16(&r, 18), 8); // totalSyms
        assert_eq!(&r[40..44], &[TYPE_FOUR_LEVEL, TYPE_TWO_LEVEL, 0, 0]);
        assert_eq!((r[44], r[45], r16(&r, 46)), (2, 4, 8));
        let syms: Vec<u32> = (0..8).map(|i| r32(&r, 48 + 4 * i)).collect();
        assert_eq!(syms, vec![0x3c, 0x3e, 0x7c, 0xa6, 0x2f, 0x7c, 0, 0]);
        assert_eq!(r.len(), 40 + 8 + 32);
        // The whole map stays consistent (Shift_L: one group, one action)
        let full = GetMapReq {
            full: ALL_MAP_PARTS,
            ..Default::default()
        };
        let r = encode_get_map(&km, &full, 1).unwrap();
        assert_eq!(r32(&r, 4) as usize, (r.len() - 32) / 4);
        assert_eq!(r16(&r, 18), 4 + 8 + 1 + 1); // totalSyms
        assert_eq!(r16(&r, 22), 1); // totalActions
                                    // Controls and names report two groups
        assert_eq!(encode_get_controls(&km, 1)[9], 2);
        let mut atoms = Vec::new();
        let n = encode_get_names(&km, 1 << 12, 1, &mut |a| {
            atoms.push(a.to_string());
            atoms.len() as u32
        });
        assert_eq!(n[15], 0x3); // groupNames
        assert_eq!(atoms, vec!["English (US)", "Russian"]);
        assert_eq!((r32(&n, 32), r32(&n, 36)), (1, 2));
    }

    #[test]
    fn group_state() {
        use crate::backend::null::NullBackend;
        let mut s = Server::new(Box::new(NullBackend::new())).unwrap();
        let c = s.register_client();
        let mut sel = vec![0u8; 16];
        sel[0..2].copy_from_slice(&USE_CORE_KBD.to_le_bytes());
        sel[2..4].copy_from_slice(&SEL_STATE_NOTIFY.to_le_bytes());
        sel[12..14].copy_from_slice(&0xffffu16.to_le_bytes());
        sel[14..16].copy_from_slice(&0xffffu16.to_le_bytes());
        select_events(&mut s, c, &sel);
        s.take_client_events(c);
        // A backend state with group 2 (bits 13-14 = 1) and Shift
        sync_core_state(&mut s, 0x2000 | SHIFT as u16);
        assert_eq!(s.ext.xkb.group, 1);
        let ev = s.take_client_events(c);
        assert_eq!(ev.len(), 1);
        assert_eq!(ev[0][13], 1); // group
        assert_eq!(ev[0][18], 1); // lockedGroup
        assert_ne!(r16(&ev[0], 26) & (STATE_GROUP_STATE | STATE_GROUP_LOCK), 0);
        let r = encode_get_state(&s.ext.xkb, 1);
        assert_eq!((r[12], r[13]), (1, 1)); // group, lockedGroup
        assert_eq!(
            crate::server::extensions::xtest_input_state(&s) & 0x6000,
            0x2000
        );
        // Back to group 1
        sync_core_state(&mut s, 0);
        assert_eq!(s.ext.xkb.group, 0);
        assert_eq!(s.take_client_events(c)[0][13], 0);
    }
}
