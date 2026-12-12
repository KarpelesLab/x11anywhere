//! XTEST extension (version 2.2): synthetic input.
//!
//! FakeInput events go through the same delivery path as real input:
//! pointer position and button/modifier state are updated, the target window
//! is found by hit-testing the window tree, and core or XI2 events are
//! queued for the interested window.

use super::input::{
    self, InputEvent, BUTTON_PRESS, BUTTON_RELEASE, KEY_PRESS, KEY_RELEASE, MOTION_NOTIFY,
};
use super::wire::{err, error, r32, r8, ri16, Buf};
use super::{xkb, XTEST_MAJOR};
use crate::server::dispatch::DeviceInput;
use crate::server::Server;
use std::collections::HashSet;

#[derive(Debug, Default)]
pub struct XTestState {
    /// Clients that asked to be impervious to server grabs.
    pub impervious: HashSet<u32>,
}

impl XTestState {
    pub fn client_gone(&mut self, client: u32) {
        self.impervious.remove(&client);
    }
}

pub fn encode_get_version(seq: u16) -> Vec<u8> {
    let mut b = Buf::reply(2, seq);
    b.u16(2);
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
    let bad = |code: u8, val: u32| error(code, seq, val, minor as u16, XTEST_MAJOR);
    match minor {
        0 => out.extend(encode_get_version(seq)),
        1 => {
            // CompareCursor: window, cursor
            let (window, cursor) = (r32(data, 0), r32(data, 4));
            if super::window_geometry(server, window).is_none() {
                return out.extend(bad(err::BAD_WINDOW, window));
            }
            // Cursors are inherited from ancestors; CurrentCursor (1) is the
            // cursor of the window under the pointer.
            let target = if cursor == 1 {
                let (px, py) = input::pointer_pos(server);
                effective_cursor(server, input::window_at(server, px, py))
            } else {
                cursor
            };
            let same = effective_cursor(server, window) == target;
            out.extend(Buf::reply(same as u8, seq).finish_reply());
        }
        2 => {
            if data.len() < 32 {
                return out.extend(bad(err::BAD_LENGTH, 0));
            }
            if let Err(v) = fake_input(server, data) {
                out.extend(bad(err::BAD_VALUE, v));
            }
        }
        3 => {
            if r8(data, 0) != 0 {
                server.ext.xtest.impervious.insert(client);
            } else {
                server.ext.xtest.impervious.remove(&client);
            }
        }
        _ => out.extend(bad(err::BAD_REQUEST, 0)),
    }
}

/// Cursor in effect for a window: its own or the nearest ancestor's.
pub fn effective_cursor(server: &Server, window: u32) -> u32 {
    input::ancestry(server, window)
        .into_iter()
        .map(|w| server.ext.window_cursors.get(&w).copied().unwrap_or(0))
        .find(|&c| c != 0)
        .unwrap_or(0)
}

/// Process a FakeInput request body. Err carries the bad value.
///
/// Core events go through the server's normal input path (grabs, focus,
/// propagation, crossing events); XI2 events are delivered afterwards.
pub fn fake_input(server: &mut Server, d: &[u8]) -> Result<(), u32> {
    let kind = r8(d, 0);
    let detail = r8(d, 1);
    let (rx, ry) = (ri16(d, 20) as i32, ri16(d, 22) as i32);
    let time = server.server_time();
    let (px, py) = input::pointer_pos(server);
    let state_before = input::core_state(server);
    match kind {
        KEY_PRESS | KEY_RELEASE => {
            if detail < 8 {
                return Err(detail as u32);
            }
            xkb::key_transition(server, detail, kind == KEY_PRESS, kind);
            server.handle_key_input(DeviceInput {
                code: kind,
                detail,
                time,
                root_x: px as i16,
                root_y: py as i16,
                state: state_before,
            });
            if let Some((source, stop_at)) = input::key_source(server) {
                input::deliver_xi2(
                    server,
                    InputEvent {
                        code: kind,
                        detail,
                        time,
                        root_x: px,
                        root_y: py,
                        state: state_before,
                        source,
                        stop_at,
                    },
                );
            }
        }
        BUTTON_PRESS | BUTTON_RELEASE => {
            if detail == 0 {
                return Err(0);
            }
            let root = server.root_window();
            server.handle_pointer_input(
                root,
                DeviceInput {
                    code: kind,
                    detail,
                    time,
                    root_x: px as i16,
                    root_y: py as i16,
                    state: state_before,
                },
            );
            if detail <= 5 {
                let old = server.ext.xkb.ptr_buttons;
                server.ext.xkb.ptr_buttons = server.pointer_state() & 0x1f00;
                if old != server.ext.xkb.ptr_buttons {
                    xkb::send_state_notify(server, xkb::STATE_POINTER_BUTTONS, 0, kind, 0, 0);
                }
            }
            let source = server.last_pointer_window.id().get();
            input::deliver_xi2(
                server,
                InputEvent {
                    code: kind,
                    detail,
                    time,
                    root_x: px,
                    root_y: py,
                    state: state_before,
                    source,
                    stop_at: None,
                },
            );
        }
        MOTION_NOTIFY => {
            if detail > 1 {
                return Err(detail as u32);
            }
            let (nx, ny) = if detail == 1 {
                (px + rx, py + ry)
            } else {
                (rx, ry)
            };
            input::move_pointer(server, nx, ny, time);
        }
        _ => return Err(kind as u32),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::extensions::wire::r16;

    #[test]
    fn get_version_layout() {
        let r = encode_get_version(7);
        assert_eq!(r.len(), 32);
        assert_eq!(r[0], 1);
        assert_eq!(r[1], 2);
        assert_eq!(r16(&r, 2), 7);
        assert_eq!(r32(&r, 4), 0);
        assert_eq!(r16(&r, 8), 2);
    }
}
