//! Input helpers shared by XTEST and XInput.
//!
//! Core input processing (grabs, freezing, focus, propagation, crossing
//! events) is done by the server's dispatch code (`Server::handle_pointer_input`
//! / `handle_key_input`). It calls back into the extensions while it
//! processes an event, so that the XI2 and XKB side of a device event is
//! frozen, queued and replayed together with the core event. This module
//! holds the XI2 delivery walk and the XKB state update.

use super::xinput;
use super::xkb;
use crate::protocol::Window;
use crate::server::dispatch::{DeviceInput, InputOrigin, Xi2GrabMask};
use crate::server::Server;

// Core event codes (equal to the XI2 event types for key/button/motion)
pub const KEY_PRESS: u8 = 2;
pub const KEY_RELEASE: u8 = 3;
pub const BUTTON_PRESS: u8 = 4;
pub const BUTTON_RELEASE: u8 = 5;
pub const MOTION_NOTIFY: u8 = 6;

/// Input event description used for XI2 delivery.
#[derive(Debug, Clone, Copy)]
pub struct InputEvent {
    /// Core event code (KeyPress..MotionNotify)
    pub code: u8,
    /// Keycode or button
    pub detail: u8,
    pub time: u32,
    pub root_x: i32,
    pub root_y: i32,
    /// Core state (modifiers | buttons) before the event
    pub state: u16,
    /// Window where propagation starts
    pub source: u32,
    /// Stop propagation at this window (focus window for key events)
    pub stop_at: Option<u32>,
}

impl InputEvent {
    pub fn new(ev: &DeviceInput, source: Window, stop_at: Option<Window>) -> Self {
        InputEvent {
            code: ev.code,
            detail: ev.detail,
            time: ev.time,
            root_x: ev.root_x as i32,
            root_y: ev.root_y as i32,
            state: ev.state,
            source: source.id().get(),
            stop_at: stop_at.map(|w| w.id().get()),
        }
    }
}

/// Chain of windows from `window` up to the root (inclusive).
pub fn ancestry(server: &Server, window: u32) -> Vec<u32> {
    let mut chain = vec![window];
    let mut w = Window::new(window);
    while let Some(p) = server.parent_of(w) {
        if chain.len() > 4096 {
            break;
        }
        chain.push(p.id().get());
        w = p;
    }
    chain
}

/// Deliver an XI2 device event (no grab active): walk from the source
/// towards the root and deliver to the first window where some client
/// selected it. Returns that window, the first receiving client and its
/// XI2 mask there.
pub fn deliver_xi2(server: &mut Server, ev: InputEvent) -> Option<(Window, u32, Xi2GrabMask)> {
    if !server.ext.xi.has_selections() {
        return None;
    }
    let chain = ancestry(server, ev.source);
    let mut child = 0u32;
    for &w in &chain {
        if let Some(clients) = xinput::deliver_device_event(server, &ev, w, child, None) {
            let client = clients[0];
            let deviceid = xinput::master_for(&ev);
            let mask = server.ext.xi.client_mask(w, client, deviceid);
            return Some((Window::new(w), client, Xi2GrabMask { deviceid, mask }));
        }
        if Some(w) == ev.stop_at {
            return None;
        }
        child = w;
    }
    None
}

/// Update the XKB state for a processed device event and send the
/// resulting StateNotify / IndicatorStateNotify events.
pub fn update_xkb(server: &mut Server, ev: &DeviceInput, origin: InputOrigin) {
    let is_key = ev.code == KEY_PRESS || ev.code == KEY_RELEASE;
    match origin {
        InputOrigin::Backend => {
            xkb::sync_core_state(server, ev.state);
            if is_key {
                xkb::key_transition(server, ev.detail, ev.code == KEY_PRESS, ev.code);
            }
        }
        InputOrigin::Xtest => {
            if is_key {
                xkb::key_transition(server, ev.detail, ev.code == KEY_PRESS, ev.code);
            } else if ev.code != MOTION_NOTIFY && ev.detail <= 5 {
                let old = server.ext.xkb.ptr_buttons;
                server.ext.xkb.ptr_buttons = server.pointer_state() & 0x1f00;
                if old != server.ext.xkb.ptr_buttons {
                    xkb::send_state_notify(server, xkb::STATE_POINTER_BUTTONS, 0, ev.code, 0, 0);
                }
            }
        }
    }
}

/// Current pointer position in root coordinates.
pub fn pointer_pos(server: &Server) -> (i32, i32) {
    (server.last_pointer_x as i32, server.last_pointer_y as i32)
}

/// Deepest viewable window under a root position (uses mapped state and
/// stacking order).
pub fn window_at(server: &Server, x: i32, y: i32) -> u32 {
    server
        .deepest_window_at(server.root_window(), x, y)
        .id()
        .get()
}

/// Core state: modifiers and group from XKB, buttons from the dispatch
/// pointer state.
pub fn core_state(server: &Server) -> u16 {
    (server.pointer_state() & 0x1f00)
        | server.ext.xkb.effective_mods() as u16
        | server.ext.xkb.group_state()
}

/// Move the pointer through the core input path (crossing events, core
/// and XI2 MotionNotify, raw motion).
pub fn move_pointer(server: &mut Server, x: i32, y: i32, time: u32) {
    let si = server.get_screen_info();
    let x = x.clamp(0, si.width as i32 - 1);
    let y = y.clamp(0, si.height as i32 - 1);
    let root = server.root_window();
    server.handle_pointer_input_from(
        root,
        DeviceInput {
            code: MOTION_NOTIFY,
            detail: 0,
            time,
            root_x: x as i16,
            root_y: y as i16,
            state: 0, // computed when the event is processed
        },
        InputOrigin::Xtest,
    );
}
