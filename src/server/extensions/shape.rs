//! SHAPE extension (version 1.1).
//!
//! Window shapes are tracked per window and kind (Bounding, Clip, Input).
//! Every change is pushed to the backend (`Backend::set_window_shape`), and
//! again when a shaped window is mapped or reparented, so that native windows
//! are shaped. Pointer hit-testing (`Server::deepest_window_at`) honours the
//! bounding and input shapes through `ShapeState::contains_input`.

use super::region::{Rect, Region};
use super::wire::{err, error, r16, r32, r8, ri16, Buf};
use super::{queue_to, window_geometry, SHAPE_EVENT_BASE, SHAPE_MAJOR};
use crate::backend::ShapeKind;
use crate::protocol::{Drawable, Pixmap, Rectangle, Window};
use crate::server::Server;
use std::collections::{HashMap, HashSet};

pub const KIND_BOUNDING: u8 = 0;
pub const KIND_CLIP: u8 = 1;
pub const KIND_INPUT: u8 = 2;

const OP_SET: u8 = 0;
const OP_UNION: u8 = 1;
const OP_INTERSECT: u8 = 2;
const OP_SUBTRACT: u8 = 3;
const OP_INVERT: u8 = 4;

#[derive(Debug, Default)]
pub struct ShapeState {
    /// Explicit shapes: (window, kind) -> region in window coordinates.
    /// Absence means the window is not shaped for that kind.
    regions: HashMap<(u32, u8), Region>,
    /// Window -> clients that selected ShapeNotify on it.
    selections: HashMap<u32, HashSet<u32>>,
}

impl ShapeState {
    pub fn client_gone(&mut self, client: u32) {
        for set in self.selections.values_mut() {
            set.remove(&client);
        }
        self.selections.retain(|_, s| !s.is_empty());
    }

    pub fn retain_windows<F: Fn(u32) -> bool>(&mut self, alive: F) {
        self.regions.retain(|(w, _), _| alive(*w));
        self.selections.retain(|w, _| alive(*w));
    }

    pub fn is_shaped(&self, window: u32, kind: u8) -> bool {
        self.regions.contains_key(&(window, kind))
    }

    pub fn explicit(&self, window: u32, kind: u8) -> Option<&Region> {
        self.regions.get(&(window, kind))
    }

    /// Whether pointer input at (x, y), relative to the window's interior
    /// origin, falls inside the window's bounding and input shapes (the
    /// caller has already checked the window's outer rectangle).
    pub fn contains_input(&self, window: u32, x: i32, y: i32) -> bool {
        [KIND_BOUNDING, KIND_INPUT].iter().all(|&k| {
            self.explicit(window, k)
                .is_none_or(|r| r.contains_point(x, y))
        })
    }
}

fn backend_kind(kind: u8) -> ShapeKind {
    match kind {
        KIND_BOUNDING => ShapeKind::Bounding,
        KIND_CLIP => ShapeKind::Clip,
        _ => ShapeKind::Input,
    }
}

/// Push the shape of one kind of a window to its native window
fn push_to_backend(server: &mut Server, window: u32, kind: u8) {
    let Some(&native) = server.windows.get(&Window::new(window)) else {
        return;
    };
    // The COMPOSITE overlay keeps receiving native input (compositing
    // managers give it an empty input shape): the server routes it to the
    // redirected windows below, honouring the input shape
    if kind == KIND_INPUT && server.ext.composite.overlay() == Some(window) {
        return;
    }
    let rects: Option<Vec<Rectangle>> = server.ext.shape.explicit(window, kind).map(|r| {
        r.rects()
            .iter()
            .map(|r| {
                let (x, y, w, h) = r.to_wire();
                Rectangle::new(x, y, w, h)
            })
            .collect()
    });
    if let Err(e) = server
        .backend
        .set_window_shape(native, backend_kind(kind), rects.as_deref())
    {
        log::warn!("Backend failed to shape window 0x{:x}: {}", window, e);
    }
}

/// Re-apply the explicit shapes of a window to its native window (after it
/// was mapped or reparented: backends may have re-created it)
pub fn reapply(server: &mut Server, window: u32) {
    for kind in [KIND_BOUNDING, KIND_CLIP, KIND_INPUT] {
        if server.ext.shape.is_shaped(window, kind) {
            push_to_backend(server, window, kind);
        }
    }
}

/// The region a window has for `kind` when it is not explicitly shaped.
pub fn default_region(server: &Server, window: u32, kind: u8) -> Region {
    let (_, _, w, h, bw) = window_geometry(server, window).unwrap_or((0, 0, 0, 0, 0));
    let (w, h, bw) = (w as i32, h as i32, bw as i32);
    if kind == KIND_CLIP {
        Region::from_rect(Rect::new(0, 0, w, h))
    } else {
        Region::from_rect(Rect::new(-bw, -bw, w + 2 * bw, h + 2 * bw))
    }
}

/// Effective region (explicit shape or default) for a window and kind.
pub fn effective_region(server: &Server, window: u32, kind: u8) -> Region {
    match server.ext.shape.explicit(window, kind) {
        Some(r) => r.clone(),
        None => default_region(server, window, kind),
    }
}

/// Apply `op` with `src` (None = remove shape) to a window's shape and send
/// ShapeNotify. Used by SHAPE requests and XFIXES SetWindowShapeRegion.
pub fn apply(server: &mut Server, window: u32, kind: u8, op: u8, src: Option<Region>) {
    let key = (window, kind);
    let new = match src {
        None => {
            // A None source removes the shape regardless of the operation
            // (matches the X server for Set; other ops treat None the same).
            None
        }
        Some(src) => {
            let dest = effective_region(server, window, kind);
            Some(match op {
                OP_SET => src,
                OP_UNION => dest.union(&src),
                OP_INTERSECT => dest.intersect(&src),
                OP_SUBTRACT => dest.subtract(&src),
                OP_INVERT => src.subtract(&dest),
                _ => src,
            })
        }
    };
    match new {
        Some(r) => {
            server.ext.shape.regions.insert(key, r);
        }
        None => {
            server.ext.shape.regions.remove(&key);
        }
    }
    push_to_backend(server, window, kind);
    send_notify(server, window, kind);
}

fn send_notify(server: &mut Server, window: u32, kind: u8) {
    let mut clients: Vec<u32> = match server.ext.shape.selections.get(&window) {
        Some(s) if !s.is_empty() => s.iter().copied().collect(),
        _ => return,
    };
    clients.sort_unstable();
    let time = server.server_time();
    let ev = encode_shape_notify(server, window, kind, time);
    for c in clients {
        queue_to(server, c, ev.clone());
    }
}

pub fn encode_shape_notify(server: &Server, window: u32, kind: u8, time: u32) -> Vec<u8> {
    let shaped = server.ext.shape.is_shaped(window, kind);
    let (x, y, w, h) = effective_region(server, window, kind).extents().to_wire();
    let mut b = Buf::new();
    b.u8(SHAPE_EVENT_BASE)
        .u8(kind)
        .u16(0)
        .u32(window)
        .i16(x)
        .i16(y)
        .u16(w)
        .u16(h)
        .u32(time)
        .u8(shaped as u8);
    b.finish_event()
}

pub fn parse_rects(data: &[u8]) -> Vec<Rect> {
    data.as_chunks::<8>()
        .0
        .iter()
        .map(|c| {
            Rect::new(
                ri16(c, 0) as i32,
                ri16(c, 2) as i32,
                r16(c, 4) as i32,
                r16(c, 6) as i32,
            )
        })
        .collect()
}

/// Read a depth-1 (or any depth: non-zero pixels) pixmap into a region.
pub fn region_from_pixmap(server: &mut Server, pixmap: u32) -> Option<Region> {
    let info = server.get_pixmap_info(pixmap)?.clone();
    let (w, h) = (info.width as usize, info.height as usize);
    if w == 0 || h == 0 {
        return Some(Region::empty());
    }
    let drawable = Drawable::Pixmap(Pixmap::new(pixmap));
    match server.get_image(drawable, 0, 0, info.width, info.height, !0, 2) {
        Ok((depth, _, data)) if !data.is_empty() => {
            let stride = data.len() / h;
            if depth == 1 || stride < w {
                Some(super::region::region_from_bitmap(&data, w, h, stride))
            } else {
                let bpp = (stride / w).max(1);
                let mut rects = Vec::new();
                for y in 0..h {
                    let row = &data[y * stride..(y * stride + stride).min(data.len())];
                    let mut x = 0;
                    while x < w {
                        let set = |x: usize| {
                            row.get(x * bpp..x * bpp + bpp)
                                .is_some_and(|p| p.iter().any(|&b| b != 0))
                        };
                        if set(x) {
                            let s = x;
                            while x < w && set(x) {
                                x += 1;
                            }
                            rects.push(Rect::new(s as i32, y as i32, (x - s) as i32, 1));
                        } else {
                            x += 1;
                        }
                    }
                }
                Some(Region::from_rects(rects))
            }
        }
        // Backend cannot read the pixmap back: treat it as fully set.
        _ => Some(Region::from_rect(Rect::new(0, 0, w as i32, h as i32))),
    }
}

fn valid_kind(kind: u8) -> bool {
    kind <= KIND_INPUT
}

/// Handle a SHAPE request. Replies/errors are appended to `out`.
pub fn handle(
    server: &mut Server,
    client: u32,
    minor: u8,
    seq: u16,
    data: &[u8],
    out: &mut Vec<u8>,
) {
    let bad = |code: u8, val: u32| error(code, seq, val, minor as u16, SHAPE_MAJOR);
    match minor {
        0 => out.extend(encode_query_version(seq)),
        1 => {
            // Rectangles: op, kind, ordering, pad, window, xoff, yoff, rects
            if data.len() < 12 {
                return out.extend(bad(err::BAD_LENGTH, 0));
            }
            let (op, kind, ordering) = (r8(data, 0), r8(data, 1), r8(data, 2));
            let window = r32(data, 4);
            if op > OP_INVERT || !valid_kind(kind) || ordering > 3 {
                return out.extend(bad(err::BAD_VALUE, op as u32));
            }
            if window_geometry(server, window).is_none() {
                return out.extend(bad(err::BAD_WINDOW, window));
            }
            let (xo, yo) = (ri16(data, 8) as i32, ri16(data, 10) as i32);
            let src = Region::from_rects(parse_rects(&data[12..])).translated(xo, yo);
            apply(server, window, kind, op, Some(src));
        }
        2 => {
            // Mask: op, kind, pad2, window, xoff, yoff, pixmap
            if data.len() < 16 {
                return out.extend(bad(err::BAD_LENGTH, 0));
            }
            let (op, kind) = (r8(data, 0), r8(data, 1));
            let window = r32(data, 4);
            let pixmap = r32(data, 12);
            if op > OP_INVERT || !valid_kind(kind) {
                return out.extend(bad(err::BAD_VALUE, op as u32));
            }
            if window_geometry(server, window).is_none() {
                return out.extend(bad(err::BAD_WINDOW, window));
            }
            let src = if pixmap == 0 {
                None
            } else {
                match region_from_pixmap(server, pixmap) {
                    Some(r) => Some(r.translated(ri16(data, 8) as i32, ri16(data, 10) as i32)),
                    None => return out.extend(bad(err::BAD_PIXMAP, pixmap)),
                }
            };
            apply(server, window, kind, op, src);
        }
        3 => {
            // Combine: op, destKind, srcKind, pad, dest, xoff, yoff, src
            if data.len() < 16 {
                return out.extend(bad(err::BAD_LENGTH, 0));
            }
            let (op, kind, src_kind) = (r8(data, 0), r8(data, 1), r8(data, 2));
            let (dest, src_win) = (r32(data, 4), r32(data, 12));
            if op > OP_INVERT || !valid_kind(kind) || !valid_kind(src_kind) {
                return out.extend(bad(err::BAD_VALUE, op as u32));
            }
            for w in [dest, src_win] {
                if window_geometry(server, w).is_none() {
                    return out.extend(bad(err::BAD_WINDOW, w));
                }
            }
            let src = effective_region(server, src_win, src_kind)
                .translated(ri16(data, 8) as i32, ri16(data, 10) as i32);
            apply(server, dest, kind, op, Some(src));
        }
        4 => {
            // Offset: kind, pad3, window, xoff, yoff
            if data.len() < 12 {
                return out.extend(bad(err::BAD_LENGTH, 0));
            }
            let kind = r8(data, 0);
            let window = r32(data, 4);
            if !valid_kind(kind) {
                return out.extend(bad(err::BAD_VALUE, kind as u32));
            }
            if window_geometry(server, window).is_none() {
                return out.extend(bad(err::BAD_WINDOW, window));
            }
            let (dx, dy) = (ri16(data, 8) as i32, ri16(data, 10) as i32);
            if let Some(r) = server.ext.shape.regions.get_mut(&(window, kind)) {
                r.translate(dx, dy);
                push_to_backend(server, window, kind);
                send_notify(server, window, kind);
            }
        }
        5 => {
            // QueryExtents
            let window = r32(data, 0);
            if window_geometry(server, window).is_none() {
                return out.extend(bad(err::BAD_WINDOW, window));
            }
            out.extend(encode_query_extents(server, window, seq));
        }
        6 => {
            // SelectInput: window, enable
            let window = r32(data, 0);
            if window_geometry(server, window).is_none() {
                return out.extend(bad(err::BAD_WINDOW, window));
            }
            let sel = &mut server.ext.shape.selections;
            if r8(data, 4) != 0 {
                sel.entry(window).or_default().insert(client);
            } else if let Some(s) = sel.get_mut(&window) {
                s.remove(&client);
                if s.is_empty() {
                    sel.remove(&window);
                }
            }
        }
        7 => {
            // InputSelected
            let window = r32(data, 0);
            if window_geometry(server, window).is_none() {
                return out.extend(bad(err::BAD_WINDOW, window));
            }
            let enabled = server
                .ext
                .shape
                .selections
                .get(&window)
                .is_some_and(|s| s.contains(&client));
            out.extend(Buf::reply(enabled as u8, seq).finish_reply());
        }
        8 => {
            // GetRectangles: window, kind
            let window = r32(data, 0);
            let kind = r8(data, 4);
            if !valid_kind(kind) {
                return out.extend(bad(err::BAD_VALUE, kind as u32));
            }
            if window_geometry(server, window).is_none() {
                return out.extend(bad(err::BAD_WINDOW, window));
            }
            let region = effective_region(server, window, kind);
            out.extend(encode_get_rectangles(&region, seq));
        }
        _ => out.extend(bad(err::BAD_REQUEST, 0)),
    }
}

pub fn encode_query_version(seq: u16) -> Vec<u8> {
    let mut b = Buf::reply(0, seq);
    b.u16(1).u16(1);
    b.finish_reply()
}

pub fn encode_query_extents(server: &Server, window: u32, seq: u16) -> Vec<u8> {
    let bshaped = server.ext.shape.is_shaped(window, KIND_BOUNDING);
    let cshaped = server.ext.shape.is_shaped(window, KIND_CLIP);
    let (bx, by, bw, bh) = effective_region(server, window, KIND_BOUNDING)
        .extents()
        .to_wire();
    let (cx, cy, cw, ch) = effective_region(server, window, KIND_CLIP)
        .extents()
        .to_wire();
    let mut b = Buf::reply(0, seq);
    b.u8(bshaped as u8).u8(cshaped as u8).u16(0);
    b.i16(bx).i16(by).u16(bw).u16(bh);
    b.i16(cx).i16(cy).u16(cw).u16(ch);
    b.finish_reply()
}

pub fn encode_get_rectangles(region: &Region, seq: u16) -> Vec<u8> {
    // Ordering YXBanded (3): regions are kept canonical.
    let mut b = Buf::reply(3, seq);
    b.u32(region.rects().len() as u32).zeros(20);
    for r in region.rects() {
        let (x, y, w, h) = r.to_wire();
        b.i16(x).i16(y).u16(w).u16(h);
    }
    b.finish_reply()
}
