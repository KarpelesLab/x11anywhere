//! XInputExtension: XI 1.x device listing and a minimal XI 2.3 implementation.
//!
//! The device hierarchy is fixed: master pointer (2), master keyboard (3)
//! and their XTEST slave devices (4, 5), like a stock X server with no
//! physical devices. XI2 event selections are stored per client/window and
//! device events (key, button, motion, enter/leave, focus) are delivered to
//! windows that selected them. Device events are delivered from the core
//! input path, so they respect grabs and are frozen/replayed together with
//! the core events. Raw events go to root-window selectors regardless of
//! grabs. XIGrabDevice, XIAllowEvents and XI2 passive button/keycode grabs
//! use the core grab machinery (an `ActiveGrab` / `PassiveGrab` carrying an
//! XI2 mask). XI 2.3 pointer barrier events (BarrierHit / BarrierLeave)
//! come from the XFIXES barriers and XIBarrierReleasePointer releases the
//! pointer through a barrier for one crossing.

use super::input::{self, InputEvent};
use super::wire::{err, error, r16, r32, r8, Buf};
use super::xfixes::BarrierNotify;
use super::{atom, queue_to, window_abs_origin, window_geometry};
use super::{XI_ERROR_BASE, XI_EVENT_BASE, XI_MAJOR};
use crate::backend::BackendEvent;
use crate::protocol::Window;
use crate::server::dispatch::{
    ActiveGrab, DeviceInput, GrabKind, InputDevice, InputOrigin, PassiveGrab, Xi2GrabMask,
    ANY_MODIFIER,
};
use crate::server::Server;
use std::collections::HashMap;

pub const MASTER_POINTER: u16 = 2;
pub const MASTER_KEYBOARD: u16 = 3;
pub const XTEST_POINTER: u16 = 4;
pub const XTEST_KEYBOARD: u16 = 5;
const ALL_DEVICES: u16 = 0;
const ALL_MASTER_DEVICES: u16 = 1;

const SERVER_MAJOR: u16 = 2;
const SERVER_MINOR: u16 = 3;

// XI2 event types
pub const XI_KEY_PRESS: u16 = 2;
pub const XI_ENTER: u16 = 7;
pub const XI_LEAVE: u16 = 8;
pub const XI_FOCUS_IN: u16 = 9;
pub const XI_FOCUS_OUT: u16 = 10;
pub const XI_RAW_KEY_PRESS: u16 = 13;
pub const XI_RAW_MOTION: u16 = 17;
pub const XI_BARRIER_HIT: u16 = 25;
pub const XI_BARRIER_LEAVE: u16 = 26;

/// XIBarrierEvent flags
pub const XI_BARRIER_POINTER_RELEASED: u32 = 1 << 0;
pub const XI_BARRIER_DEVICE_IS_GRABBED: u32 = 1 << 1;

const GENERIC_EVENT: u8 = 35;
const NUM_BUTTONS: u16 = 10;

#[derive(Debug, Clone, Copy)]
struct Device {
    id: u16,
    name: &'static str,
    /// XI2 use: 1 MasterPointer, 2 MasterKeyboard, 3 SlavePointer, 4 SlaveKeyboard
    use_: u16,
    attachment: u16,
}

const DEVICES: [Device; 4] = [
    Device {
        id: MASTER_POINTER,
        name: "Virtual core pointer",
        use_: 1,
        attachment: MASTER_KEYBOARD,
    },
    Device {
        id: MASTER_KEYBOARD,
        name: "Virtual core keyboard",
        use_: 2,
        attachment: MASTER_POINTER,
    },
    Device {
        id: XTEST_POINTER,
        name: "Virtual core XTEST pointer",
        use_: 3,
        attachment: MASTER_POINTER,
    },
    Device {
        id: XTEST_KEYBOARD,
        name: "Virtual core XTEST keyboard",
        use_: 4,
        attachment: MASTER_KEYBOARD,
    },
];

fn is_pointer(d: &Device) -> bool {
    d.use_ == 1 || d.use_ == 3
}

fn device(id: u16) -> Option<&'static Device> {
    DEVICES.iter().find(|d| d.id == id)
}

/// A device of an XFIXES CreatePointerBarrier device list: None for a
/// device that is not a master (BadDevice), otherwise whether it covers
/// the master pointer. XIAllDevices / XIAllMasterDevices cover it.
pub fn barrier_device(id: u16) -> Option<bool> {
    if id == ALL_DEVICES || id == ALL_MASTER_DEVICES {
        return Some(true);
    }
    device(id)
        .filter(|d| d.use_ <= 2)
        .map(|d| d.id == MASTER_POINTER)
}

#[derive(Debug, Default)]
pub struct XiState {
    /// (window, client) -> device id -> event mask bytes
    selections: HashMap<(u32, u32), HashMap<u16, Vec<u8>>>,
    /// client -> pointer device set by XISetClientPointer
    client_pointer: HashMap<u32, u16>,
    /// client -> XI version announced by XIQueryVersion
    versions: HashMap<u32, (u16, u16)>,
    /// The backend reports native relative motion (BackendEvent::RawMotion):
    /// raw motion is no longer derived from its absolute positions
    native_raw_motion: bool,
}

impl XiState {
    pub fn client_gone(&mut self, client: u32) {
        self.selections.retain(|(_, c), _| *c != client);
        self.client_pointer.remove(&client);
        self.versions.remove(&client);
    }

    pub fn retain_windows<F: Fn(u32) -> bool>(&mut self, alive: F) {
        self.selections.retain(|(w, _), _| alive(*w));
    }

    /// Clients selecting `evtype` from master device `dev` on `window`.
    pub fn selecting(&self, window: u32, evtype: u16, dev: u16) -> Vec<u32> {
        if self.selections.is_empty() {
            return Vec::new();
        }
        let byte = (evtype / 8) as usize;
        let bit = 1u8 << (evtype % 8);
        let mut v: Vec<u32> = self
            .selections
            .iter()
            .filter(|((w, _), masks)| {
                *w == window
                    && masks.iter().any(|(&d, m)| {
                        (d == ALL_DEVICES || d == ALL_MASTER_DEVICES || d == dev)
                            && m.get(byte).is_some_and(|b| b & bit != 0)
                    })
            })
            .map(|((_, c), _)| *c)
            .collect();
        v.sort_unstable();
        v
    }

    pub fn selected(&self, window: u32, evtype: u16, dev: u16) -> bool {
        !self.selecting(window, evtype, dev).is_empty()
    }

    /// Did `client` select `evtype` on `window` for any device?
    pub fn client_selected(&self, window: u32, client: u32, evtype: u16) -> bool {
        let byte = (evtype / 8) as usize;
        let bit = 1u8 << (evtype % 8);
        self.selections.get(&(window, client)).is_some_and(|masks| {
            masks
                .values()
                .any(|m| m.get(byte).is_some_and(|b| b & bit != 0))
        })
    }

    pub fn has_selections(&self) -> bool {
        !self.selections.is_empty()
    }

    /// The XI2 mask `client` selected on `window` for master device `dev`
    /// (union of the AllDevices, AllMasterDevices and `dev` masks)
    pub fn client_mask(&self, window: u32, client: u32, dev: u16) -> Vec<u8> {
        let mut out = Vec::new();
        if let Some(masks) = self.selections.get(&(window, client)) {
            for (&d, m) in masks {
                if d == ALL_DEVICES || d == ALL_MASTER_DEVICES || d == dev {
                    if out.len() < m.len() {
                        out.resize(m.len(), 0);
                    }
                    for (o, b) in out.iter_mut().zip(m) {
                        *o |= b;
                    }
                }
            }
        }
        out
    }
}

/// Master device (and its XTEST slave) of a device event
fn devices_for(code: u8) -> (u16, u16) {
    if code <= input::KEY_RELEASE {
        (MASTER_KEYBOARD, XTEST_KEYBOARD)
    } else {
        (MASTER_POINTER, XTEST_POINTER)
    }
}

/// Master device of an event
pub fn master_for(ev: &InputEvent) -> u16 {
    devices_for(ev.code).0
}

fn fp1616(v: i32) -> u32 {
    (v << 16) as u32
}

/// XI2 button state mask (bit n = button n) from a core state.
fn xi_buttons(state: u16) -> u32 {
    ((state as u32 >> 8) & 0x1f) << 1
}

/// XI2 group info (base, latched, locked, effective) of a core state:
/// the group is held as locked (see `XkbState::group`)
fn group_info(b: &mut Buf, state: u16) {
    let group = ((state >> 13) & 3) as u8;
    b.u8(0).u8(0).u8(group).u8(group);
}

fn mods_info(server: &Server, state: u16) -> (u32, u32, u32, u32) {
    let st = &server.ext.xkb;
    let eff = state as u32 & 0xff;
    (
        st.base_mods as u32 & eff,
        st.latched_mods as u32 & eff,
        st.locked_mods as u32 & eff,
        eff,
    )
}

/// Encode an XIDeviceEvent (KeyPress..Motion).
#[allow(clippy::too_many_arguments)]
pub fn encode_device_event(
    evtype: u16,
    deviceid: u16,
    sourceid: u16,
    detail: u32,
    time: u32,
    root: u32,
    event: u32,
    child: u32,
    root_xy: (i32, i32),
    event_xy: (i32, i32),
    state: u16,
    mods: (u32, u32, u32, u32),
    valuators: bool,
) -> Vec<u8> {
    let mut b = Buf::new();
    b.u8(GENERIC_EVENT)
        .u8(XI_MAJOR)
        .u16(0)
        .u32(0)
        .u16(evtype)
        .u16(deviceid)
        .u32(time)
        .u32(detail)
        .u32(root)
        .u32(event)
        .u32(child)
        .u32(fp1616(root_xy.0))
        .u32(fp1616(root_xy.1))
        .u32(fp1616(event_xy.0))
        .u32(fp1616(event_xy.1))
        .u16(1) // buttons_len
        .u16(valuators as u16) // valuators_len
        .u16(sourceid)
        .u16(0)
        .u32(0) // flags
        .u32(mods.0)
        .u32(mods.1)
        .u32(mods.2)
        .u32(mods.3);
    group_info(&mut b, state);
    b.u32(xi_buttons(state));
    if valuators {
        b.u32(0x3); // valuators 0 (x) and 1 (y)
        b.i32(root_xy.0).u32(0).i32(root_xy.1).u32(0);
    }
    b.finish_generic_event()
}

/// Encode an XIEnterEvent / XIFocusInEvent (and Leave/FocusOut).
#[allow(clippy::too_many_arguments)]
pub fn encode_enter_event(
    evtype: u16,
    deviceid: u16,
    time: u32,
    root: u32,
    event: u32,
    root_xy: (i32, i32),
    event_xy: (i32, i32),
    focus: bool,
    state: u16,
    mods: (u32, u32, u32, u32),
) -> Vec<u8> {
    let mut b = Buf::new();
    b.u8(GENERIC_EVENT)
        .u8(XI_MAJOR)
        .u16(0)
        .u32(0)
        .u16(evtype)
        .u16(deviceid)
        .u32(time)
        .u16(deviceid) // sourceid
        .u8(0) // mode: NotifyNormal
        .u8(0) // detail: NotifyAncestor
        .u32(root)
        .u32(event)
        .u32(0) // child
        .u32(fp1616(root_xy.0))
        .u32(fp1616(root_xy.1))
        .u32(fp1616(event_xy.0))
        .u32(fp1616(event_xy.1))
        .u8(1) // same_screen
        .u8(focus as u8)
        .u16(1) // buttons_len
        .u32(mods.0)
        .u32(mods.1)
        .u32(mods.2)
        .u32(mods.3);
    group_info(&mut b, state);
    b.u32(xi_buttons(state));
    b.finish_generic_event()
}

/// Deliver an XI2 device event to the clients that selected it on `window`
/// (only `only_client`, if given). Returns the receiving clients, None when
/// nobody selected it there (propagation continues).
pub fn deliver_device_event(
    server: &mut Server,
    ev: &InputEvent,
    window: u32,
    child: u32,
    only_client: Option<u32>,
) -> Option<Vec<u32>> {
    let evtype = ev.code as u16; // core codes 2..6 equal XI2 event types 2..6
    let (master, _) = devices_for(ev.code);
    let mut clients = server.ext.xi.selecting(window, evtype, master);
    if let Some(only) = only_client {
        clients.retain(|&c| c == only);
    }
    if clients.is_empty() {
        return None;
    }
    let e = encode_for_window(server, ev, window, child);
    for &c in &clients {
        queue_to(server, c, e.clone());
    }
    Some(clients)
}

/// Encode the XI2 device event as seen from `window`
fn encode_for_window(server: &Server, ev: &InputEvent, window: u32, child: u32) -> Vec<u8> {
    let (master, slave) = devices_for(ev.code);
    let (ox, oy) = window_abs_origin(server, window);
    let root = server.root_window().id().get();
    encode_device_event(
        ev.code as u16,
        master,
        slave,
        ev.detail as u32,
        ev.time,
        root,
        window,
        child,
        (ev.root_x, ev.root_y),
        (ev.root_x - ox, ev.root_y - oy),
        ev.state,
        mods_info(server, ev.state),
        ev.code >= input::BUTTON_PRESS,
    )
}

/// Deliver a device event through an active XI2 grab (Xorg's
/// DeliverGrabbedEvent for XI2 grabs): with owner_events the event goes
/// to the grabbing client as if ungrabbed, if it selected the event on
/// the way to the root; otherwise it is reported relative to the grab
/// window if the grab mask includes it.
pub fn deliver_grabbed(server: &mut Server, grab: &ActiveGrab, ev: &InputEvent) -> bool {
    let Some(xi) = &grab.xi2 else {
        return false;
    };
    let chain = input::ancestry(server, ev.source);
    if grab.owner_events {
        let mut child = 0u32;
        for &w in &chain {
            if deliver_device_event(server, ev, w, child, Some(grab.client)).is_some() {
                return true;
            }
            child = w;
        }
    }
    if !xi.has(ev.code as u16) {
        return false;
    }
    let window = grab.window.id().get();
    let child = chain
        .iter()
        .position(|&w| w == window)
        .and_then(|i| i.checked_sub(1).map(|i| chain[i]))
        .unwrap_or(0);
    let e = encode_for_window(server, ev, window, child);
    queue_to(server, grab.client, e);
    true
}

/// FP3232 (integral, fraction) of a value
fn fp3232(v: f64) -> (i32, u32) {
    let int = v.floor();
    let frac = ((v - int) * 4294967296.0).clamp(0.0, u32::MAX as f64) as u32;
    (int as i32, frac)
}

/// Relative motion of an XI2 raw event: valuators 0/1, accelerated and raw
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RawDelta {
    pub value: (f64, f64),
    pub raw: (f64, f64),
}

/// Encode an XIRawEvent. `delta` adds valuators 0/1 (relative motion).
pub fn encode_raw_event(
    evtype: u16,
    deviceid: u16,
    sourceid: u16,
    detail: u32,
    time: u32,
    delta: Option<RawDelta>,
) -> Vec<u8> {
    let mut b = Buf::new();
    b.u8(GENERIC_EVENT)
        .u8(XI_MAJOR)
        .u16(0)
        .u32(0)
        .u16(evtype)
        .u16(deviceid)
        .u32(time)
        .u32(detail)
        .u16(sourceid)
        .u16(delta.is_some() as u16) // valuators_len
        .u32(0) // flags
        .u32(0);
    if let Some(d) = delta {
        b.u32(0x3);
        // valuator values, then the raw (unaccelerated) values: FP3232
        for v in [d.value.0, d.value.1, d.raw.0, d.raw.1] {
            let (int, frac) = fp3232(v);
            b.i32(int).u32(frac);
        }
    }
    b.finish_generic_event()
}

/// Encode an XIBarrierEvent (XI_BarrierHit / XI_BarrierLeave).
pub fn encode_barrier_event(e: &BarrierNotify, root: u32, flags: u32) -> Vec<u8> {
    let mut b = Buf::new();
    b.u8(GENERIC_EVENT)
        .u8(XI_MAJOR)
        .u16(0)
        .u32(0)
        .u16(if e.hit {
            XI_BARRIER_HIT
        } else {
            XI_BARRIER_LEAVE
        })
        .u16(MASTER_POINTER)
        .u32(e.time)
        .u32(e.event_id)
        .u32(root)
        .u32(e.window)
        .u32(e.barrier)
        .u32(e.dtime)
        .u32(flags)
        .u16(XTEST_POINTER) // sourceid
        .u16(0)
        .u32(fp1616(e.root.0))
        .u32(fp1616(e.root.1))
        // dx, dy: FP3232 (integer part, fraction)
        .i32(e.delta.0)
        .u32(0)
        .i32(e.delta.1)
        .u32(0);
    b.finish_generic_event()
}

/// Deliver a barrier event. Like Xorg's ProcessBarrierEvent, only the
/// client that created the barrier receives it: through its pointer grab
/// if it grabbed the pointer on the barrier window with an XI2 mask
/// including the event, otherwise if it selected the event on the
/// barrier window (normally the root) with XISelectEvents.
pub fn deliver_barrier_event(server: &mut Server, e: &BarrierNotify) {
    let evtype = if e.hit {
        XI_BARRIER_HIT
    } else {
        XI_BARRIER_LEAVE
    };
    let mut flags = 0;
    if e.released {
        flags |= XI_BARRIER_POINTER_RELEASED;
    }
    let via_grab = match &server.pointer_grab {
        Some(g) => {
            flags |= XI_BARRIER_DEVICE_IS_GRABBED;
            g.client == e.owner
                && g.window.id().get() == e.window
                && g.xi2.as_ref().is_some_and(|m| m.has(evtype))
        }
        None => false,
    };
    let selected = || {
        let mask = server.ext.xi.client_mask(e.window, e.owner, MASTER_POINTER);
        mask.get(evtype as usize / 8)
            .is_some_and(|b| b & (1 << (evtype % 8)) != 0)
    };
    if !via_grab && !selected() {
        return;
    }
    let root = server.root_window().id().get();
    queue_to(server, e.owner, encode_barrier_event(e, root, flags));
}

/// Deliver the XI2 raw event of a device event to the clients that
/// selected it on the root window. Called before the event updates the
/// pointer position (motion deltas are relative to the previous position).
/// Backend motion has no raw event here once the backend reports native
/// relative motion (`deliver_native_raw_motion`).
pub fn deliver_raw(server: &mut Server, ev: &DeviceInput, origin: InputOrigin) {
    if !server.ext.xi.has_selections()
        || !(input::KEY_PRESS..=input::MOTION_NOTIFY).contains(&ev.code)
    {
        return;
    }
    if ev.code == input::MOTION_NOTIFY
        && origin == InputOrigin::Backend
        && server.ext.xi.native_raw_motion
    {
        return;
    }
    let evtype = XI_RAW_KEY_PRESS + (ev.code - input::KEY_PRESS) as u16;
    let (master, slave) = devices_for(ev.code);
    let root = server.root_window().id().get();
    let clients = server.ext.xi.selecting(root, evtype, master);
    if clients.is_empty() {
        return;
    }
    let delta = if evtype == XI_RAW_MOTION {
        let (px, py) = input::pointer_pos(server);
        let (dx, dy) = (ev.root_x as i32 - px, ev.root_y as i32 - py);
        if dx == 0 && dy == 0 {
            return;
        }
        let d = (dx as f64, dy as f64);
        Some(RawDelta { value: d, raw: d })
    } else {
        None
    };
    let e = encode_raw_event(evtype, master, slave, ev.detail as u32, ev.time, delta);
    for c in clients {
        queue_to(server, c, e.clone());
    }
}

/// XI_RawMotion from the backend's native relative motion (accelerated
/// and unaccelerated deltas), to the root-window selectors
fn deliver_native_raw_motion(server: &mut Server, delta: RawDelta, time: u32) {
    server.ext.xi.native_raw_motion = true;
    if !server.ext.xi.has_selections() || (delta.value == (0.0, 0.0) && delta.raw == (0.0, 0.0)) {
        return;
    }
    let root = server.root_window().id().get();
    let clients = server.ext.xi.selecting(root, XI_RAW_MOTION, MASTER_POINTER);
    if clients.is_empty() {
        return;
    }
    let e = encode_raw_event(
        XI_RAW_MOTION,
        MASTER_POINTER,
        XTEST_POINTER,
        0,
        time,
        Some(delta),
    );
    for c in clients {
        queue_to(server, c, e.clone());
    }
}

fn deliver_enter_focus(
    server: &mut Server,
    evtype: u16,
    window: u32,
    root_xy: (i32, i32),
    state: u16,
) {
    let dev = if evtype >= XI_FOCUS_IN {
        MASTER_KEYBOARD
    } else {
        MASTER_POINTER
    };
    let clients = server.ext.xi.selecting(window, evtype, dev);
    if clients.is_empty() {
        return;
    }
    let (ox, oy) = window_abs_origin(server, window);
    let root = server.root_window().id().get();
    let focus = server.focused_window.id().get() == window;
    let time = server.server_time();
    let e = encode_enter_event(
        evtype,
        dev,
        time,
        root,
        window,
        root_xy,
        (root_xy.0 - ox, root_xy.1 - oy),
        focus,
        state,
        mods_info(server, state),
    );
    for c in clients {
        queue_to(server, c, e.clone());
    }
}

/// Hook for input coming from the backend, run after the core dispatch
/// processed the event: delivers XI2 enter/leave and focus events. Key,
/// button and motion events are delivered by the core input path.
pub fn on_backend_event(server: &mut Server, event: &BackendEvent) {
    match *event {
        BackendEvent::EnterNotify { window, .. }
        | BackendEvent::LeaveNotify { window, .. }
        | BackendEvent::FocusIn { window }
        | BackendEvent::FocusOut { window } => {
            if !server.ext.xi.has_selections() {
                return;
            }
            let crossing = matches!(
                event,
                BackendEvent::EnterNotify { .. } | BackendEvent::LeaveNotify { .. }
            );
            // Like the core path: crossing events of a frozen pointer are
            // dropped (the queued motion updates the pointer window later)
            if crossing && server.device_frozen(InputDevice::Pointer) {
                return;
            }
            let Some(top) = server.backend_to_x11.get(&window).map(|w| w.id().get()) else {
                return;
            };
            let pos = input::pointer_pos(server);
            let state = server.pointer_state();
            let evtype = match event {
                BackendEvent::EnterNotify { .. } => XI_ENTER,
                BackendEvent::LeaveNotify { .. } => XI_LEAVE,
                BackendEvent::FocusIn { .. } => XI_FOCUS_IN,
                _ => XI_FOCUS_OUT,
            };
            deliver_enter_focus(server, evtype, top, pos, state);
        }
        BackendEvent::RawMotion {
            dx,
            dy,
            dx_unaccel,
            dy_unaccel,
            time,
        } => {
            let delta = RawDelta {
                value: (dx, dy),
                raw: (dx_unaccel, dy_unaccel),
            };
            deliver_native_raw_motion(server, delta, time);
        }
        _ => {}
    }
}

/// Core device of an XI2 device id (None for unknown devices)
fn core_device(dev: u16) -> Option<InputDevice> {
    device(dev).map(|d| {
        if is_pointer(d) {
            InputDevice::Pointer
        } else {
            InputDevice::Keyboard
        }
    })
}

/// Mask bytes of an XI2 request (`len` in 4-byte units at `off`)
fn mask_at(data: &[u8], off: usize, len: usize) -> Option<Vec<u8>> {
    data.get(off..off + len * 4).map(|m| m.to_vec())
}

/// XI2 modifiers value -> core modifier mask (XIAnyModifier -> AnyModifier)
fn core_modifiers(m: u32) -> u16 {
    if m & (1 << 31) != 0 {
        ANY_MODIFIER
    } else {
        (m & 0xff) as u16
    }
}

/// XIPassiveGrabDevice body: register one passive grab per modifier set.
/// Returns the reply or an error.
fn passive_grab(server: &mut Server, client: u32, data: &[u8], seq: u16, minor: u8) -> Vec<u8> {
    let bad = |code: u8, val: u32| error(code, seq, val, minor as u16, XI_MAJOR);
    let (window, cursor, detail) = (r32(data, 4), r32(data, 8), r32(data, 12));
    let (dev, num_mods, mask_len) = (r16(data, 16), r16(data, 18) as usize, r16(data, 20));
    let (grab_type, grab_mode, paired_mode, owner_events) =
        (r8(data, 22), r8(data, 23), r8(data, 24), r8(data, 25) != 0);
    let Some(core_dev) = core_device(dev) else {
        return error(XI_ERROR_BASE, seq, dev as u32, minor as u16, XI_MAJOR);
    };
    if window_geometry(server, window).is_none() {
        return bad(err::BAD_WINDOW, window);
    }
    let Some(mask) = mask_at(data, 28, mask_len as usize) else {
        return bad(err::BAD_LENGTH, 0);
    };
    let mods_off = 28 + mask_len as usize * 4;
    let Some(mods) = data.get(mods_off..mods_off + num_mods * 4) else {
        return bad(err::BAD_LENGTH, 0);
    };
    let mods: Vec<u32> = (0..num_mods).map(|i| r32(mods, i * 4)).collect();
    if grab_mode > 1 || paired_mode > 1 {
        return bad(err::BAD_VALUE, grab_mode.max(paired_mode) as u32);
    }
    // XIGrabtypeButton (0) on a pointer, XIGrabtypeKeycode (1) on a keyboard
    let key = match (grab_type, core_dev) {
        (0, InputDevice::Pointer) => false,
        (1, InputDevice::Keyboard) => true,
        (0 | 1, _) => return bad(err::BAD_MATCH, dev as u32),
        _ => {
            // Enter / FocusIn / touch / gesture grabs are not supported:
            // report every modifier set as not grabbed
            let mut b = Buf::reply(0, seq);
            b.u16(mods.len() as u16).zeros(22);
            for m in mods {
                b.u32(m).u8(1).zeros(3);
            }
            return b.finish_reply();
        }
    };
    if detail > 255 || (key && detail != 0 && detail < 8) {
        return bad(err::BAD_VALUE, detail);
    }
    let (pointer_mode, keyboard_mode) = if key {
        (paired_mode, grab_mode)
    } else {
        (grab_mode, paired_mode)
    };
    let mut failed = Vec::new();
    for m in mods {
        let grab = PassiveGrab {
            client,
            window: Window::new(window),
            detail: detail as u8,
            modifiers: core_modifiers(m),
            owner_events,
            event_mask: 0,
            pointer_mode,
            keyboard_mode,
            confine_to: Window::NONE,
            cursor,
            xi2: Some(Xi2GrabMask {
                deviceid: dev,
                mask: mask.clone(),
            }),
        };
        let res = if key {
            server.grab_key(grab)
        } else {
            server.grab_button(grab)
        };
        match res {
            Ok(()) => {}
            Err(err::BAD_WINDOW) => return bad(err::BAD_WINDOW, window),
            Err(_) => failed.push(m), // conflicting grab: AlreadyGrabbed
        }
    }
    let mut b = Buf::reply(0, seq);
    b.u16(failed.len() as u16).zeros(22);
    for m in failed {
        b.u32(m).u8(1).zeros(3);
    }
    b.finish_reply()
}

// ---------------------------------------------------------------------------
// Requests

fn encode_xi1_device_list(server: &mut Server, seq: u16) -> Vec<u8> {
    let mouse = atom(server, "MOUSE");
    let keyboard = atom(server, "KEYBOARD");
    let mut b = Buf::reply(2, seq); // xi_reply_type = X_ListInputDevices
    b.u8(DEVICES.len() as u8).zeros(23);
    for d in &DEVICES {
        let (ty, classes, use_) = match d.use_ {
            1 => (mouse, 2, 0),    // IsXPointer
            2 => (keyboard, 1, 1), // IsXKeyboard
            3 => (mouse, 2, 4),    // IsXExtensionPointer
            _ => (keyboard, 1, 3), // IsXExtensionKeyboard
        };
        let attached = if d.use_ >= 3 { d.attachment as u8 } else { 0 };
        b.u32(ty).u8(d.id as u8).u8(classes).u8(use_).u8(attached);
    }
    for d in &DEVICES {
        if is_pointer(d) {
            b.u8(1).u8(4).u16(NUM_BUTTONS); // ButtonInfo
            b.u8(2).u8(8 + 12 * 2).u8(2).u8(0).u32(0); // ValuatorInfo, Relative
            for _ in 0..2 {
                b.u32(1).i32(-1).i32(-1);
            }
        } else {
            b.u8(0).u8(8).u8(8).u8(255).u16(248).u16(0); // KeyInfo
        }
    }
    for d in &DEVICES {
        b.u8(d.name.len() as u8).bytes(d.name.as_bytes());
    }
    b.finish_reply()
}

fn button_labels(server: &mut Server) -> Vec<u32> {
    let names = [
        "Button Left",
        "Button Middle",
        "Button Right",
        "Button Wheel Up",
        "Button Wheel Down",
        "Button Horiz Wheel Left",
        "Button Horiz Wheel Right",
    ];
    let mut v: Vec<u32> = names.iter().map(|n| atom(server, n)).collect();
    v.resize(NUM_BUTTONS as usize, 0);
    v
}

fn encode_xi_device_info(server: &mut Server, d: &Device, b: &mut Buf) {
    let source = match d.id {
        MASTER_POINTER => XTEST_POINTER,
        MASTER_KEYBOARD => XTEST_KEYBOARD,
        id => id,
    };
    let num_classes = if is_pointer(d) { 3 } else { 1 };
    b.u16(d.id)
        .u16(d.use_)
        .u16(d.attachment)
        .u16(num_classes)
        .u16(d.name.len() as u16)
        .u8(1) // enabled
        .u8(0)
        .bytes(d.name.as_bytes())
        .align4();
    if is_pointer(d) {
        let labels = button_labels(server);
        // ButtonClass: type, len, sourceid, num_buttons, state mask, labels
        let mask_words = (NUM_BUTTONS as usize).div_ceil(32);
        b.u16(1)
            .u16((2 + mask_words + NUM_BUTTONS as usize) as u16)
            .u16(source)
            .u16(NUM_BUTTONS);
        b.zeros(mask_words * 4);
        for l in labels {
            b.u32(l);
        }
        let (px, py) = input::pointer_pos(server);
        for (i, (label, value)) in [("Rel X", px), ("Rel Y", py)].into_iter().enumerate() {
            let label = atom(server, label);
            // ValuatorClass: 11 words
            b.u16(2).u16(11).u16(source).u16(i as u16).u32(label);
            b.i32(-1).u32(0).i32(-1).u32(0); // min, max (FP3232)
            b.i32(value).u32(0); // value
            b.u32(1).u8(0).zeros(3); // resolution, mode Relative
        }
    } else {
        // KeyClass: type, len, sourceid, num_keys, keycodes
        b.u16(0).u16(2 + 248).u16(source).u16(248);
        for kc in 8u32..=255 {
            b.u32(kc);
        }
    }
}

pub fn encode_xi_query_device(server: &mut Server, deviceid: u16, seq: u16) -> Option<Vec<u8>> {
    let list: Vec<Device> = match deviceid {
        ALL_DEVICES => DEVICES.to_vec(),
        ALL_MASTER_DEVICES => DEVICES.iter().filter(|d| d.use_ <= 2).copied().collect(),
        id => vec![*device(id)?],
    };
    let mut b = Buf::reply(0, seq);
    b.u16(list.len() as u16).zeros(22);
    for d in &list {
        encode_xi_device_info(server, d, &mut b);
    }
    Some(b.finish_reply())
}

pub fn encode_xi_query_pointer(server: &Server, window: u32, seq: u16) -> Vec<u8> {
    let (px, py) = input::pointer_pos(server);
    let (ox, oy) = window_abs_origin(server, window);
    let under = input::window_at(server, px, py);
    let chain = input::ancestry(server, under);
    let child = chain
        .iter()
        .position(|&w| w == window)
        .and_then(|i| if i > 0 { Some(chain[i - 1]) } else { None })
        .unwrap_or(0);
    let st = &server.ext.xkb;
    let mut b = Buf::reply(0, seq);
    b.u32(server.root_window().id().get())
        .u32(child)
        .u32(fp1616(px))
        .u32(fp1616(py))
        .u32(fp1616(px - ox))
        .u32(fp1616(py - oy))
        .u8(1) // same_screen
        .u8(0)
        .u16(1) // buttons_len
        .u32(st.base_mods as u32)
        .u32(st.latched_mods as u32)
        .u32(st.locked_mods as u32)
        .u32(st.effective_mods() as u32)
        .u8(0)
        .u8(0)
        .u8(0)
        .u8(0)
        .u32(xi_buttons(st.ptr_buttons));
    b.finish_reply()
}

pub fn handle(
    server: &mut Server,
    client: u32,
    minor: u8,
    seq: u16,
    data: &[u8],
    out: &mut Vec<u8>,
) {
    let bad = |code: u8, val: u32| error(code, seq, val, minor as u16, XI_MAJOR);
    let bad_device = |id: u32| error(XI_ERROR_BASE, seq, id, minor as u16, XI_MAJOR);
    match minor {
        1 => {
            // GetExtensionVersion
            let mut b = Buf::reply(1, seq);
            b.u16(SERVER_MAJOR).u16(SERVER_MINOR).u8(1);
            out.extend(b.finish_reply());
        }
        2 => out.extend(encode_xi1_device_list(server, seq)),
        3 => {
            // OpenDevice: only slave devices can be opened.
            let id = r8(data, 0) as u16;
            match device(id) {
                Some(d) if d.use_ >= 3 => {
                    let mut b = Buf::reply(3, seq);
                    if is_pointer(d) {
                        b.u8(2).zeros(23);
                        b.u8(1).u8(XI_EVENT_BASE + 3); // ButtonClass: DeviceButtonPress
                        b.u8(2).u8(XI_EVENT_BASE + 5); // ValuatorClass: DeviceMotionNotify
                    } else {
                        b.u8(1).zeros(23);
                        b.u8(0).u8(XI_EVENT_BASE + 1); // KeyClass: DeviceKeyPress
                    }
                    out.extend(b.finish_reply());
                }
                _ => out.extend(bad_device(id as u32)),
            }
        }
        7 => {
            // GetSelectedExtensionEvents: XI 1.x selections are not tracked.
            out.extend(Buf::reply(7, seq).finish_reply());
        }
        13 => {
            // GrabDevice: always succeeds.
            out.extend(Buf::reply(13, seq).finish_reply());
        }
        30 => out.extend(Buf::reply(30, seq).finish_reply()), // QueryDeviceState: no classes
        36 => out.extend(Buf::reply(36, seq).finish_reply()), // ListDeviceProperties
        39 => {
            let mut b = Buf::reply(39, seq);
            b.zeros(13).u8(r8(data, 16));
            out.extend(b.finish_reply());
        }
        4 | 6 | 8 | 14..=19 | 21 | 23 | 25 | 31 | 37 | 38 => {}
        // XI 1.x requests with a reply, on devices without the matching
        // classes: SetDeviceMode, Set{DeviceModifier,DeviceButton}Mapping,
        // SetDeviceValuators and ChangeDeviceControl succeed (status 0);
        // the queries report empty lists
        5 | 27 | 29 | 33 | 35 => out.extend(Buf::reply(minor, seq).finish_reply()),
        9 | 10 | 22 | 24 | 26 | 28 => out.extend(Buf::reply(minor, seq).finish_reply()),
        11 | 12 => {
            // ChangeKeyboardDevice / ChangePointerDevice: the core devices
            // cannot be replaced
            out.extend(bad_device(r8(data, 0) as u32))
        }
        20 => {
            // GetDeviceFocus: the core focus
            let (focus, revert) = server.get_input_focus();
            let mut b = Buf::reply(20, seq);
            b.u32(focus.id().get()).u32(0).u8(revert);
            out.extend(b.finish_reply());
        }
        // GetDeviceControl: no device controls
        34 => out.extend(bad(err::BAD_VALUE, r16(data, 0) as u32)),
        40 => {
            // XIQueryPointer: window, deviceid
            let (window, dev) = (r32(data, 0), r16(data, 4));
            if !device(dev).is_some_and(is_pointer) {
                return out.extend(bad_device(dev as u32));
            }
            if window_geometry(server, window).is_none() {
                return out.extend(bad(err::BAD_WINDOW, window));
            }
            out.extend(encode_xi_query_pointer(server, window, seq));
        }
        41 => {
            // XIWarpPointer
            let dst = r32(data, 4);
            let (dx, dy) = (r32(data, 20) as i32 >> 16, r32(data, 24) as i32 >> 16);
            let (nx, ny) = if dst != 0 {
                let (ox, oy) = window_abs_origin(server, dst);
                (ox + dx, oy + dy)
            } else {
                let (px, py) = input::pointer_pos(server);
                (px + dx, py + dy)
            };
            let time = server.server_time();
            input::move_pointer(server, nx, ny, time);
        }
        44 => {
            let dev = r16(data, 4);
            if !device(dev).is_some_and(|d| d.use_ == 1) {
                return out.extend(bad_device(dev as u32));
            }
            server.ext.xi.client_pointer.insert(client, dev);
        }
        45 => {
            let set = server.ext.xi.client_pointer.get(&client).copied();
            let mut b = Buf::reply(0, seq);
            b.u8(set.is_some() as u8)
                .u8(0)
                .u16(set.unwrap_or(MASTER_POINTER));
            out.extend(b.finish_reply());
        }
        46 => {
            // XISelectEvents: window, num_masks, pad, masks
            let window = r32(data, 0);
            if window_geometry(server, window).is_none() {
                return out.extend(bad(err::BAD_WINDOW, window));
            }
            let num = r16(data, 4) as usize;
            let mut off = 8;
            let mut parsed = Vec::with_capacity(num);
            for _ in 0..num {
                let dev = r16(data, off);
                let len = r16(data, off + 2) as usize * 4;
                let Some(mask) = data.get(off + 4..off + 4 + len) else {
                    return out.extend(bad(err::BAD_LENGTH, 0));
                };
                if dev > ALL_MASTER_DEVICES && device(dev).is_none() {
                    return out.extend(bad_device(dev as u32));
                }
                // Raw events (13..=17) can only be selected on the root window
                let raw = mask.get(1).is_some_and(|b| b & 0xe0 != 0)
                    || mask.get(2).is_some_and(|b| b & 0x03 != 0);
                if raw && window != server.root_window().id().get() {
                    return out.extend(bad(err::BAD_VALUE, window));
                }
                parsed.push((dev, mask.to_vec()));
                off += 4 + len;
            }
            let entry = server
                .ext
                .xi
                .selections
                .entry((window, client))
                .or_default();
            for (dev, mask) in parsed {
                if mask.iter().all(|&b| b == 0) {
                    entry.remove(&dev);
                } else {
                    entry.insert(dev, mask);
                }
            }
            if entry.is_empty() {
                server.ext.xi.selections.remove(&(window, client));
            }
        }
        47 => {
            let (maj, min) = (r16(data, 0), r16(data, 2));
            let (rmaj, rmin) = if (maj, min) < (SERVER_MAJOR, SERVER_MINOR) {
                (maj, min)
            } else {
                (SERVER_MAJOR, SERVER_MINOR)
            };
            server.ext.xi.versions.insert(client, (rmaj, rmin));
            let mut b = Buf::reply(0, seq);
            b.u16(rmaj).u16(rmin);
            out.extend(b.finish_reply());
        }
        48 => match encode_xi_query_device(server, r16(data, 0), seq) {
            Some(r) => out.extend(r),
            None => out.extend(bad_device(r16(data, 0) as u32)),
        },
        49 => {
            // XISetFocus: window, time, deviceid
            let window = r32(data, 0);
            server.set_input_focus(crate::protocol::Window::new(window), 1);
        }
        50 => {
            let mut b = Buf::reply(0, seq);
            b.u32(server.focused_window.id().get());
            out.extend(b.finish_reply());
        }
        51 => {
            // XIGrabDevice: window, time, cursor, deviceid, mode,
            // paired_device_mode, owner_events, pad, mask_len, mask
            let (window, time, cursor) = (r32(data, 0), r32(data, 4), r32(data, 8));
            let dev = r16(data, 12);
            let (mode, paired_mode, owner_events) = (r8(data, 14), r8(data, 15), r8(data, 16) != 0);
            let Some(core_dev) = core_device(dev) else {
                return out.extend(bad_device(dev as u32));
            };
            if window_geometry(server, window).is_none() {
                return out.extend(bad(err::BAD_WINDOW, window));
            }
            if mode > 1 || paired_mode > 1 {
                return out.extend(bad(err::BAD_VALUE, mode.max(paired_mode) as u32));
            }
            let Some(mask) = mask_at(data, 20, r16(data, 18) as usize) else {
                return out.extend(bad(err::BAD_LENGTH, 0));
            };
            let grab = ActiveGrab {
                client,
                window: Window::new(window),
                owner_events,
                event_mask: 0,
                confine_to: Window::NONE,
                cursor,
                time,
                kind: GrabKind::Active,
                detail: 0,
                xi2: Some(Xi2GrabMask {
                    deviceid: dev,
                    mask,
                }),
            };
            let status = server.try_active_grab(core_dev, grab, mode, paired_mode);
            let mut b = Buf::reply(0, seq);
            b.u8(status);
            out.extend(b.finish_reply());
        }
        52 => {
            // XIUngrabDevice: time, deviceid
            let (time, dev) = (r32(data, 0), r16(data, 4));
            match core_device(dev) {
                Some(d) => server.ungrab_device(d, client, time),
                None => out.extend(bad_device(dev as u32)),
            }
        }
        53 => {
            // XIAllowEvents: time, deviceid, event_mode
            let (time, dev, mode) = (r32(data, 0), r16(data, 4), r8(data, 6));
            let Some(d) = core_device(dev) else {
                return out.extend(bad_device(dev as u32));
            };
            // XIAsyncDevice, XISyncDevice, XIReplayDevice, XIAsyncPairedDevice,
            // XIAsyncPair, XISyncPair -> core AllowEvents modes
            let pointer = d == InputDevice::Pointer;
            let core_mode = match (mode, pointer) {
                (0, true) | (3, false) => 0, // AsyncPointer
                (1, true) => 1,              // SyncPointer
                (2, true) => 2,              // ReplayPointer
                (0, false) | (3, true) => 3, // AsyncKeyboard
                (1, false) => 4,             // SyncKeyboard
                (2, false) => 5,             // ReplayKeyboard
                (4, _) => 6,                 // AsyncBoth
                (5, _) => 7,                 // SyncBoth
                (6 | 7, _) => return,        // touch accept/reject: no touch
                _ => return out.extend(bad(err::BAD_VALUE, mode as u32)),
            };
            server.allow_events(client, core_mode, time);
        }
        54 => out.extend(passive_grab(server, client, data, seq, minor)),
        55 => {
            // XIPassiveUngrabDevice: grab_window, detail, deviceid,
            // num_modifiers, grab_type, pad, modifiers
            let (window, detail, dev) = (r32(data, 0), r32(data, 4), r16(data, 8));
            let (num_mods, grab_type) = (r16(data, 10) as usize, r8(data, 12));
            if core_device(dev).is_none() {
                return out.extend(bad_device(dev as u32));
            }
            if window_geometry(server, window).is_none() {
                return out.extend(bad(err::BAD_WINDOW, window));
            }
            if grab_type > 1 || detail > 255 {
                return; // unsupported grab types were never registered
            }
            for i in 0..num_mods {
                let m = core_modifiers(r32(data, 16 + i * 4));
                server.xi2_passive_ungrab(
                    grab_type == 1,
                    client,
                    Window::new(window),
                    detail as u8,
                    m,
                );
            }
        }
        56 => out.extend(Buf::reply(0, seq).finish_reply()), // XIListProperties
        59 => out.extend(Buf::reply(0, seq).finish_reply()), // XIGetProperty: None
        60 => {
            // XIGetSelectedEvents
            let window = r32(data, 0);
            if window_geometry(server, window).is_none() {
                return out.extend(bad(err::BAD_WINDOW, window));
            }
            let masks = server
                .ext
                .xi
                .selections
                .get(&(window, client))
                .cloned()
                .unwrap_or_default();
            let mut devs: Vec<_> = masks.into_iter().collect();
            devs.sort();
            let mut b = Buf::reply(0, seq);
            b.u16(devs.len() as u16).zeros(22);
            for (dev, mask) in devs {
                b.u16(dev)
                    .u16(mask.len().div_ceil(4) as u16)
                    .bytes(&mask)
                    .align4();
            }
            out.extend(b.finish_reply());
        }
        43 => {
            // XIChangeHierarchy: the device hierarchy is fixed
            out.extend(bad(err::BAD_IMPLEMENTATION, 0));
        }
        61 => {
            // XIBarrierReleasePointer: num_barriers, then (deviceid, pad,
            // barrier, eventid) entries
            let num = r32(data, 0) as usize;
            if data.len() < 4 + num.saturating_mul(12) {
                return out.extend(bad(err::BAD_LENGTH, 0));
            }
            for i in 0..num {
                let off = 4 + i * 12;
                let (dev, barrier, eventid) =
                    (r16(data, off), r32(data, off + 4), r32(data, off + 8));
                if device(dev).is_none() {
                    return out.extend(bad_device(dev as u32));
                }
                if let Err(code) = server.ext.xfixes.release_barrier(client, barrier, eventid) {
                    return out.extend(bad(code, barrier));
                }
            }
        }
        42 | 57 | 58 => {}
        _ => out.extend(bad(err::BAD_REQUEST, 0)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn raw_motion_values() {
        assert_eq!(fp3232(1.5), (1, 0x8000_0000));
        assert_eq!(fp3232(-0.25), (-1, 0xc000_0000));
        assert_eq!(fp3232(3.0), (3, 0));
        let d = RawDelta {
            value: (2.5, -1.0),
            raw: (1.25, -0.5),
        };
        let e = encode_raw_event(XI_RAW_MOTION, 2, 4, 0, 9, Some(d));
        assert_eq!(r16(&e, 8), XI_RAW_MOTION);
        assert_eq!(r16(&e, 22), 1); // valuators_len
        assert_eq!(r32(&e, 32), 0x3);
        let vals: Vec<u32> = (0..8).map(|i| r32(&e, 36 + i * 4)).collect();
        assert_eq!(
            vals,
            vec![
                2,
                0x8000_0000,
                (-1i32) as u32,
                0,
                1,
                0x4000_0000,
                (-1i32) as u32,
                0x8000_0000
            ]
        );
    }

    #[test]
    fn native_raw_motion_replaces_derived() {
        use crate::backend::null::NullBackend;
        let mut s = Server::new(Box::new(NullBackend::new())).unwrap();
        assert_eq!(s.register_client(), 1);
        let root = s.root_window();
        let mut mask = HashMap::new();
        mask.insert(ALL_MASTER_DEVICES, vec![0, 0, 1 << (XI_RAW_MOTION - 16)]);
        s.ext.xi.selections.insert((root.id().get(), 1), mask);
        let motion = |s: &mut Server, x: i16| {
            s.handle_pointer_input(
                root,
                DeviceInput {
                    code: input::MOTION_NOTIFY,
                    detail: 0,
                    time: 1,
                    root_x: x,
                    root_y: 0,
                    state: 0,
                },
            );
        };
        let raw = |s: &mut Server| -> Vec<Vec<u8>> {
            s.take_client_events(1)
                .into_iter()
                .filter(|e| e[0] == GENERIC_EVENT && r16(e, 8) == XI_RAW_MOTION)
                .collect()
        };
        // Derived from absolute positions until the backend reports its own
        motion(&mut s, 10);
        assert_eq!(raw(&mut s).len(), 1);
        on_backend_event(
            &mut s,
            &BackendEvent::RawMotion {
                dx: 1.5,
                dy: 0.0,
                dx_unaccel: 1.0,
                dy_unaccel: 0.0,
                time: 5,
            },
        );
        let ev = raw(&mut s);
        assert_eq!(ev.len(), 1);
        assert_eq!((r32(&ev[0], 36), r32(&ev[0], 40)), (1, 0x8000_0000));
        motion(&mut s, 20);
        assert!(raw(&mut s).is_empty());
    }

    #[test]
    fn barrier_events_end_to_end() {
        use crate::backend::null::NullBackend;
        use crate::server::extensions::{handle_extension_request, XFIXES_MAJOR};
        use std::sync::{Arc, Mutex};
        let mut srv = Server::new(Box::new(NullBackend::new())).unwrap();
        assert_eq!(srv.register_client(), 1);
        assert_eq!(srv.register_client(), 2);
        let root = srv.root_window();
        let rid = root.id().get();
        let s = Arc::new(Mutex::new(srv));
        let req = |major: u8, minor: u8, client: u32, data: &[u8]| {
            let mut out = Vec::new();
            handle_extension_request(&mut out, &[major, minor, 7, 0], data, major, client, &s)
                .unwrap();
            out
        };
        let barrier = |id: u32, devs: &[u16]| {
            let mut b = Vec::new();
            b.extend(id.to_le_bytes());
            b.extend(rid.to_le_bytes());
            for v in [100u16, 0, 100, 400] {
                b.extend(v.to_le_bytes());
            }
            b.extend(0u32.to_le_bytes()); // directions
            b.extend([0u8; 2]);
            b.extend((devs.len() as u16).to_le_bytes());
            for d in devs {
                b.extend(d.to_le_bytes());
            }
            b.resize(b.len().div_ceil(4) * 4, 0);
            b
        };
        // Slave devices are refused; client 1's barrier names the pointer
        let e = req(XFIXES_MAJOR, 31, 1, &barrier(0x20_0001, &[XTEST_POINTER]));
        assert_eq!((e[0], e[1]), (0, XI_ERROR_BASE));
        assert!(req(XFIXES_MAJOR, 31, 1, &barrier(0x20_0001, &[MASTER_POINTER])).is_empty());
        // Client 2 selects barrier events too, but only the creator gets them
        let mut sel = Vec::new();
        sel.extend(rid.to_le_bytes());
        sel.extend(1u16.to_le_bytes());
        sel.extend([0u8; 2]);
        sel.extend(ALL_MASTER_DEVICES.to_le_bytes());
        sel.extend(1u16.to_le_bytes());
        sel.extend([0, 0, 0, 0x06]); // bits 25 (hit) and 26 (leave)
        assert!(req(XI_MAJOR, 46, 1, &sel).is_empty());
        assert!(req(XI_MAJOR, 46, 2, &sel).is_empty());
        let motion = |x: i16, time: u32| {
            s.lock().unwrap().handle_pointer_input(
                root,
                DeviceInput {
                    code: input::MOTION_NOTIFY,
                    detail: 0,
                    time,
                    root_x: x,
                    root_y: 50,
                    state: 0,
                },
            );
        };
        let barrier_events = |client: u32| -> Vec<Vec<u8>> {
            s.lock()
                .unwrap()
                .take_client_events(client)
                .into_iter()
                .filter(|e| e[0] == GENERIC_EVENT && r16(e, 8) >= XI_BARRIER_HIT)
                .collect()
        };
        motion(90, 10);
        motion(120, 20);
        assert_eq!(s.lock().unwrap().get_pointer_position().0, 99);
        let ev = barrier_events(1);
        assert_eq!(ev.len(), 1);
        let e = &ev[0];
        assert_eq!(e.len(), 68);
        assert_eq!(r32(e, 4), 9);
        assert_eq!((r16(e, 8), r16(e, 10), r32(e, 12)), (XI_BARRIER_HIT, 2, 20));
        assert_eq!((r32(e, 16), r32(e, 20), r32(e, 24)), (1, rid, rid));
        assert_eq!((r32(e, 28), r32(e, 32), r32(e, 36)), (0x20_0001, 0, 0));
        assert_eq!((r32(e, 44), r32(e, 48)), (99 << 16, 50 << 16));
        // dx = 30 (unclamped), FP3232
        assert_eq!((r32(e, 52), r32(e, 56), r32(e, 60)), (30, 0, 0));
        assert!(barrier_events(2).is_empty());
        // Release for the current event id, another client can't
        let rel = |dev: u16, id: u32, eventid: u32| {
            let mut d = Vec::new();
            d.extend(1u32.to_le_bytes());
            d.extend(dev.to_le_bytes());
            d.extend([0u8; 2]);
            d.extend(id.to_le_bytes());
            d.extend(eventid.to_le_bytes());
            d
        };
        let e = req(XI_MAJOR, 61, 2, &rel(MASTER_POINTER, 0x20_0001, 1));
        assert_eq!((e[0], e[1]), (0, err::BAD_ACCESS));
        let e = req(XI_MAJOR, 61, 1, &rel(MASTER_POINTER, 0x20_0009, 1));
        assert_eq!((e[0], e[1]), (0, super::super::XFIXES_ERROR_BASE + 1));
        let e = req(XI_MAJOR, 61, 1, &rel(42, 0x20_0001, 1));
        assert_eq!((e[0], e[1]), (0, XI_ERROR_BASE));
        assert!(req(XI_MAJOR, 61, 1, &rel(MASTER_POINTER, 0x20_0001, 1)).is_empty());
        motion(130, 30);
        assert_eq!(s.lock().unwrap().get_pointer_position().0, 130);
        let ev = barrier_events(1);
        assert_eq!(ev.len(), 1);
        assert_eq!(r16(&ev[0], 8), XI_BARRIER_LEAVE);
        assert_eq!(
            (r32(&ev[0], 16), r32(&ev[0], 36)),
            (1, XI_BARRIER_POINTER_RELEASED)
        );
        // A barrier for the master keyboard only does not block
        assert!(req(XFIXES_MAJOR, 32, 1, &0x20_0001u32.to_le_bytes()).is_empty());
        assert!(req(XFIXES_MAJOR, 31, 1, &barrier(0x20_0002, &[MASTER_KEYBOARD])).is_empty());
        motion(60, 40);
        assert_eq!(s.lock().unwrap().get_pointer_position().0, 60);
        assert!(barrier_events(1).is_empty());
    }

    #[test]
    fn device_event_layout() {
        let e = encode_device_event(
            4,
            MASTER_POINTER,
            XTEST_POINTER,
            1,
            1000,
            1,
            0x200,
            0,
            (10, 20),
            (3, 4),
            0x100,
            (0, 0, 0, 0),
            true,
        );
        assert_eq!(e[0], 35);
        assert_eq!(e[1], XI_MAJOR);
        assert_eq!(e.len(), 80 + 4 + 4 + 16);
        assert_eq!(r32(&e, 4) as usize, (e.len() - 32) / 4);
        assert_eq!(r16(&e, 8), 4);
        assert_eq!(r16(&e, 10), MASTER_POINTER);
        assert_eq!(r32(&e, 16), 1);
        assert_eq!(r32(&e, 32), 10 << 16);
        assert_eq!(r32(&e, 44), 4 << 16);
        assert_eq!(r16(&e, 48), 1);
        assert_eq!(r16(&e, 50), 1);
        assert_eq!(r16(&e, 52), XTEST_POINTER);
        assert_eq!(r32(&e, 80), 0b10); // button 1 down
        assert_eq!(r32(&e, 84), 0x3);
    }

    #[test]
    fn enter_event_layout() {
        let e = encode_enter_event(
            XI_ENTER,
            2,
            5,
            1,
            0x200,
            (1, 2),
            (1, 2),
            false,
            0,
            (0, 0, 0, 0),
        );
        assert_eq!(e.len(), 76);
        assert_eq!(r32(&e, 4), 11);
        assert_eq!(r16(&e, 8), XI_ENTER);
        assert_eq!(r32(&e, 24), 0x200);
        assert_eq!(r16(&e, 50), 1);
    }

    #[test]
    fn selection_matching() {
        let mut st = XiState::default();
        let mut m = HashMap::new();
        m.insert(ALL_MASTER_DEVICES, vec![1 << 4, 0, 0, 0]); // ButtonPress
        st.selections.insert((0x200, 1), m);
        assert!(st.selected(0x200, 4, MASTER_POINTER));
        assert!(!st.selected(0x200, 5, MASTER_POINTER));
        assert!(!st.selected(0x201, 4, MASTER_POINTER));
        st.client_gone(1);
        assert!(!st.has_selections());
    }
}
