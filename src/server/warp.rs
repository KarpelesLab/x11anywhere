//! Pointer warps: the core WarpPointer request and the native pointer.
//!
//! Every warp (WarpPointer, XTEST motion, XIWarpPointer) is processed as
//! pointer motion through the server's input path (grabs, freezing,
//! crossing and MotionNotify events, XFIXES barriers), then the native
//! pointer is moved with `Backend::warp_pointer` when the motion is
//! processed. Backend motion clamped by an XFIXES pointer barrier also
//! moves the native pointer back to the clamped position.

use super::Server;
use crate::protocol::Window;

/// Arguments of a WarpPointer request
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WarpRequest {
    pub src: Window,
    pub dst: Window,
    pub src_x: i16,
    pub src_y: i16,
    pub src_width: u16,
    pub src_height: u16,
    pub dst_x: i16,
    pub dst_y: i16,
}

impl WarpRequest {
    /// Parse the request body (after the 4-byte header); None if short
    pub fn parse(data: &[u8]) -> Option<Self> {
        if data.len() < 20 {
            return None;
        }
        let u32_at =
            |o: usize| u32::from_le_bytes([data[o], data[o + 1], data[o + 2], data[o + 3]]);
        let i16_at = |o: usize| i16::from_le_bytes([data[o], data[o + 1]]);
        Some(WarpRequest {
            src: Window::new(u32_at(0)),
            dst: Window::new(u32_at(4)),
            src_x: i16_at(8),
            src_y: i16_at(10),
            src_width: i16_at(12) as u16,
            src_height: i16_at(14) as u16,
            dst_x: i16_at(16),
            dst_y: i16_at(18),
        })
    }
}

impl Server {
    /// WarpPointer (resources already validated). With a source window,
    /// the pointer moves only if it is in a visible part of that window
    /// and inside the source rectangle (a zero width / height extends to
    /// the window's right / bottom edge). With a destination window, the
    /// pointer moves to (dst-x, dst-y) relative to its origin, otherwise by
    /// (dst-x, dst-y) from its current position. The position is kept on
    /// the screen and inside the confine-to window of an active pointer
    /// grab; events are generated as for a user motion.
    pub fn warp_pointer_request(&mut self, req: &WarpRequest) {
        let (px, py) = (self.last_pointer_x as i32, self.last_pointer_y as i32);
        if req.src != Window::NONE {
            let Some(info) = self.window_info.get(&req.src) else {
                return;
            };
            let (iw, ih) = (info.width as i32, info.height as i32);
            let pointer_window = self.last_pointer_window;
            if !self.is_viewable(req.src)
                || (pointer_window != req.src && !self.is_inferior(req.src, pointer_window))
            {
                return;
            }
            let (ox, oy) = self.window_origin(req.src);
            let (x, y) = (px - ox, py - oy);
            let (sx, sy) = (req.src_x as i32, req.src_y as i32);
            let sw = if req.src_width == 0 {
                iw - sx
            } else {
                req.src_width as i32
            };
            let sh = if req.src_height == 0 {
                ih - sy
            } else {
                req.src_height as i32
            };
            if x < sx || y < sy || x >= sx + sw || y >= sy + sh {
                return;
            }
        }
        let (mut nx, mut ny) = if req.dst != Window::NONE {
            let (ox, oy) = self.window_origin(req.dst);
            (ox + req.dst_x as i32, oy + req.dst_y as i32)
        } else {
            (px + req.dst_x as i32, py + req.dst_y as i32)
        };
        // Confined by an active pointer grab
        let confine = self
            .pointer_grab
            .as_ref()
            .map(|g| g.confine_to)
            .filter(|w| *w != Window::NONE && self.is_viewable(*w));
        if let Some(c) = confine {
            if let Some(info) = self.window_info.get(&c) {
                let (w, h) = (info.width as i32, info.height as i32);
                let (ox, oy) = self.window_origin(c);
                nx = nx.clamp(ox, ox + w.max(1) - 1);
                ny = ny.clamp(oy, oy + h.max(1) - 1);
            }
        }
        let time = self.server_time();
        super::extensions::move_pointer(self, nx, ny, time);
    }

    /// Move the native pointer to a root position the server's pointer
    /// moved to (warps, XTEST, barrier clamping); the echo of the backend
    /// is ignored once
    pub(crate) fn warp_native_pointer(&mut self, x: i16, y: i16) {
        self.pending_warp = Some((x, y));
        if let Err(e) = self.backend.warp_pointer(x, y) {
            log::debug!("Cannot warp the native pointer: {}", e);
            self.pending_warp = None;
            return;
        }
        if let Err(e) = self.backend.flush() {
            log::debug!("Cannot flush the pointer warp: {}", e);
        }
    }

    /// Backend motion to a root position: false if it is the echo of the
    /// last native warp (ignored)
    pub(crate) fn accept_backend_motion(&mut self, x: i16, y: i16) -> bool {
        self.pending_warp.take() != Some((x, y))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::null::NullBackend;
    use crate::backend::BackendEvent;
    use crate::protocol::{VisualID, WindowClass};
    use crate::server::dispatch::{event_mask, WindowAttributes};
    use std::sync::{Arc, Mutex};

    type Log = Arc<Mutex<Vec<String>>>;

    fn server() -> (Server, Log) {
        let log: Log = Default::default();
        let backend = NullBackend::new().with_log(log.clone());
        let mut s = Server::new(Box::new(backend)).unwrap();
        s.register_client();
        (s, log)
    }

    fn warps(log: &Log) -> Vec<String> {
        let mut l = log.lock().unwrap();
        let out = l
            .iter()
            .filter(|e| e.starts_with("warp"))
            .cloned()
            .collect();
        l.clear();
        out
    }

    fn window(s: &mut Server, id: u32, x: i16, y: i16, w: u16, h: u16) {
        let root = s.root_window();
        s.create_window(
            1,
            Window::new(id),
            root,
            x,
            y,
            w,
            h,
            0,
            WindowClass::InputOutput,
            VisualID::new(0x21),
            &WindowAttributes::default(),
        )
        .unwrap();
        s.map_window(Window::new(id), 1).unwrap();
        s.set_client_event_mask(
            Window::new(id),
            1,
            event_mask::POINTER_MOTION | event_mask::ENTER_WINDOW | event_mask::LEAVE_WINDOW,
        );
    }

    fn warp(s: &mut Server, src: u32, dst: u32, rect: (i16, i16, u16, u16), to: (i16, i16)) {
        s.warp_pointer_request(&WarpRequest {
            src: Window::new(src),
            dst: Window::new(dst),
            src_x: rect.0,
            src_y: rect.1,
            src_width: rect.2,
            src_height: rect.3,
            dst_x: to.0,
            dst_y: to.1,
        });
    }

    fn pos(s: &Server) -> (i16, i16, u32) {
        let (x, y, w) = s.get_pointer_position();
        (x, y, w.id().get())
    }

    #[test]
    fn parse_request() {
        let mut d = Vec::new();
        for v in [5u32, 6] {
            d.extend(v.to_le_bytes());
        }
        for v in [1i16, 2, 3, 4, -7, 8] {
            d.extend(v.to_le_bytes());
        }
        let r = WarpRequest::parse(&d).unwrap();
        assert_eq!((r.src.id().get(), r.dst.id().get()), (5, 6));
        assert_eq!((r.src_x, r.src_y, r.src_width, r.src_height), (1, 2, 3, 4));
        assert_eq!((r.dst_x, r.dst_y), (-7, 8));
        assert!(WarpRequest::parse(&d[..19]).is_none());
    }

    #[test]
    fn absolute_and_relative_warps_move_the_native_pointer() {
        let (mut s, log) = server();
        window(&mut s, 0x40_0001, 100, 100, 50, 50);
        s.take_client_events(1);
        warps(&log);

        // Absolute, relative to the destination window: Enter + Motion
        warp(&mut s, 0, 0x40_0001, (0, 0, 0, 0), (10, 20));
        assert_eq!(pos(&s), (110, 120, 0x40_0001));
        assert_eq!(warps(&log), vec!["warp 110 120"]);
        let codes: Vec<u8> = s.take_client_events(1).iter().map(|e| e[0]).collect();
        assert_eq!(codes, vec![7, 6]); // EnterNotify, MotionNotify

        // Relative (no destination window)
        warp(&mut s, 0, 0, (0, 0, 0, 0), (-5, 3));
        assert_eq!(pos(&s), (105, 123, 0x40_0001));
        assert_eq!(warps(&log), vec!["warp 105 123"]);
        let codes: Vec<u8> = s.take_client_events(1).iter().map(|e| e[0]).collect();
        assert_eq!(codes, vec![6]);

        // Out of the window: LeaveNotify
        let root = s.root_window().id().get();
        warp(&mut s, 0, root, (0, 0, 0, 0), (5, 5));
        assert_eq!(pos(&s), (5, 5, root));
        let codes: Vec<u8> = s.take_client_events(1).iter().map(|e| e[0]).collect();
        assert_eq!(codes, vec![8]); // LeaveNotify

        // Kept on the screen
        warp(&mut s, 0, 0, (0, 0, 0, 0), (-100, -100));
        assert_eq!(pos(&s), (0, 0, root));
        assert_eq!(warps(&log), vec!["warp 5 5", "warp 0 0"]);
    }

    #[test]
    fn source_window_condition() {
        let (mut s, log) = server();
        window(&mut s, 0x40_0001, 100, 100, 50, 50);
        window(&mut s, 0x40_0002, 300, 300, 50, 50);
        let root = s.root_window().id().get();
        warp(&mut s, 0, root, (0, 0, 0, 0), (120, 120));
        warps(&log);

        // Pointer not in the source window: no move
        warp(&mut s, 0x40_0002, root, (0, 0, 0, 0), (1, 1));
        assert_eq!(pos(&s), (120, 120, 0x40_0001));
        // In the window but outside the source rectangle
        warp(&mut s, 0x40_0001, root, (0, 0, 10, 10), (1, 1));
        assert_eq!(pos(&s), (120, 120, 0x40_0001));
        // Zero width/height extend to the window edges
        warp(&mut s, 0x40_0001, root, (15, 15, 0, 0), (1, 1));
        assert_eq!(pos(&s), (1, 1, root));
        assert_eq!(warps(&log), vec!["warp 1 1"]);
    }

    fn ext(s: Server, major: u8, minor: u8, data: &[u8]) -> Server {
        use crate::server::extensions::handle_extension_request;
        let srv = Arc::new(Mutex::new(s));
        let mut out = Vec::new();
        handle_extension_request(&mut out, &[major, minor, 1, 0], data, major, 1, &srv).unwrap();
        assert!(out.is_empty(), "error {:?}", out);
        Arc::try_unwrap(srv).ok().unwrap().into_inner().unwrap()
    }

    #[test]
    fn xtest_xi2_and_barriers_move_the_native_pointer() {
        use crate::server::extensions::{XFIXES_MAJOR, XI_MAJOR, XTEST_MAJOR};
        let (mut s, log) = server();
        window(&mut s, 0x40_0001, 0, 0, 400, 400);
        // XTEST FakeInput motion (absolute)
        let mut fake = vec![6u8, 0, 0, 0];
        fake.extend([0u8; 16]);
        fake.extend(30i16.to_le_bytes());
        fake.extend(40i16.to_le_bytes());
        fake.extend([0u8; 8]);
        s = ext(s, XTEST_MAJOR, 2, &fake);
        assert_eq!(warps(&log), vec!["warp 30 40"]);
        // XIWarpPointer: src, dst, src_x/y (FP16.16), src_w/h, dst_x/y, device
        let mut xi = Vec::new();
        xi.extend(0u32.to_le_bytes());
        xi.extend(0x40_0001u32.to_le_bytes());
        xi.extend([0u8; 12]);
        xi.extend((50i32 << 16).to_le_bytes());
        xi.extend((60i32 << 16).to_le_bytes());
        xi.extend(2u16.to_le_bytes());
        xi.extend([0u8; 2]);
        s = ext(s, XI_MAJOR, 41, &xi);
        assert_eq!(warps(&log), vec!["warp 50 60"]);
        // A vertical barrier at x = 100: backend motion across it is
        // clamped and the native pointer is put back
        let root = s.root_window().id().get();
        let mut b = Vec::new();
        b.extend(0x40_0100u32.to_le_bytes());
        b.extend(root.to_le_bytes());
        for v in [100u16, 0, 100, 400] {
            b.extend(v.to_le_bytes());
        }
        b.extend([0u8; 8]);
        s = ext(s, XFIXES_MAJOR, 31, &b);
        let native = s.windows[&Window::new(0x40_0001)];
        s.process_backend_event(BackendEvent::MotionNotify {
            window: native,
            state: 0,
            time: 0,
            x: 150,
            y: 60,
        });
        assert_eq!(pos(&s), (99, 60, 0x40_0001));
        assert_eq!(warps(&log), vec!["warp 99 60"]);
        // Unclamped backend motion does not warp
        s.process_backend_event(BackendEvent::MotionNotify {
            window: native,
            state: 0,
            time: 0,
            x: 80,
            y: 60,
        });
        assert_eq!(pos(&s), (80, 60, 0x40_0001));
        assert!(warps(&log).is_empty());
    }

    #[test]
    fn native_echo_is_ignored_once() {
        let (mut s, _log) = server();
        window(&mut s, 0x40_0001, 100, 100, 50, 50);
        warp(&mut s, 0, 0x40_0001, (0, 0, 0, 0), (10, 10));
        s.take_client_events(1);
        let native = s.windows[&Window::new(0x40_0001)];
        let motion = |x, y| BackendEvent::MotionNotify {
            window: native,
            state: 0,
            time: 0,
            x,
            y,
        };
        // The echo of the warp: no MotionNotify
        s.process_backend_event(motion(10, 10));
        assert!(s.take_client_events(1).is_empty());
        // Real motion afterwards is delivered, even to the same place
        s.process_backend_event(motion(10, 10));
        assert_eq!(s.take_client_events(1).len(), 1);
    }
}
