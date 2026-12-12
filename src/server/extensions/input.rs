//! Input helpers shared by XTEST and XInput.
//!
//! Core input delivery (grabs, focus, propagation, crossing events) is done
//! by the server's dispatch code (`Server::handle_pointer_input` /
//! `handle_key_input`); this module adds the XI2 side: finding the window
//! that should receive an XI2 device event and queueing it per client.

use super::xinput;
use crate::protocol::Window;
use crate::server::dispatch::{DeviceInput, POINTER_ROOT};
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

/// Deliver an XI2 device event: walk from the source towards the root and
/// deliver to the first window where some client selected it.
pub fn deliver_xi2(server: &mut Server, ev: InputEvent) {
    if !server.ext.xi.has_selections() {
        return;
    }
    let chain = ancestry(server, ev.source);
    let mut child = 0u32;
    for &w in &chain {
        if xinput::deliver_device_event(server, &ev, w, child) {
            return;
        }
        if Some(w) == ev.stop_at {
            return;
        }
        child = w;
    }
}

/// (source window, stop-at window) for keyboard events, following the core
/// focus rules. None when focus is None (events are discarded).
pub fn key_source(server: &Server) -> Option<(u32, Option<u32>)> {
    let focus = server.focused_window;
    let pointer = server.last_pointer_window;
    if focus == Window::NONE {
        None
    } else if focus == POINTER_ROOT || !server.window_exists(focus) {
        Some((pointer.id().get(), None))
    } else if pointer == focus || server.is_inferior(focus, pointer) {
        Some((pointer.id().get(), Some(focus.id().get())))
    } else {
        Some((focus.id().get(), Some(focus.id().get())))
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

/// Core state: modifiers from XKB, buttons from the dispatch pointer state.
pub fn core_state(server: &Server) -> u16 {
    (server.pointer_state() & 0x1f00) | server.ext.xkb.effective_mods() as u16
}

/// Move the pointer through the core path (crossing + MotionNotify) and
/// deliver the XI2 motion event.
pub fn move_pointer(server: &mut Server, x: i32, y: i32, time: u32) {
    let si = server.get_screen_info();
    let x = x.clamp(0, si.width as i32 - 1);
    let y = y.clamp(0, si.height as i32 - 1);
    let state = core_state(server);
    let root = server.root_window();
    server.handle_pointer_input(
        root,
        DeviceInput {
            code: MOTION_NOTIFY,
            detail: 0,
            time,
            root_x: x as i16,
            root_y: y as i16,
            state,
        },
    );
    let source = server.last_pointer_window.id().get();
    deliver_xi2(
        server,
        InputEvent {
            code: MOTION_NOTIFY,
            detail: 0,
            time,
            root_x: x,
            root_y: y,
            state,
            source,
            stop_at: None,
        },
    );
}
