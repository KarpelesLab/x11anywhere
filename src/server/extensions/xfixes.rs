//! XFIXES region objects and cursor visibility (HideCursor/ShowCursor).
//!
//! Regions are shared with DAMAGE (Subtract/Add) and SHAPE
//! (SetWindowShapeRegion).

use super::region::{Rect, Region};
use super::shape::{self, parse_rects};
use super::wire::{err, error, r16, r32, r8, ri16, Buf};
use super::{window_geometry, XFIXES_ERROR_BASE, XFIXES_MAJOR};
use crate::server::Server;
use std::collections::HashMap;

#[derive(Debug, Default)]
pub struct XFixesState {
    /// region id -> (owning client, region)
    regions: HashMap<u32, (u32, Region)>,
    /// client -> HideCursor nesting count
    hide_counts: HashMap<u32, u32>,
}

impl XFixesState {
    pub fn client_gone(&mut self, client: u32) {
        self.regions.retain(|_, (c, _)| *c != client);
        self.hide_counts.remove(&client);
    }

    /// True while any client has an outstanding HideCursor.
    pub fn cursor_hidden(&self) -> bool {
        self.hide_counts.values().any(|&c| c > 0)
    }
}

pub fn region(server: &Server, id: u32) -> Option<&Region> {
    server.ext.xfixes.regions.get(&id).map(|(_, r)| r)
}

/// Replace the contents of an existing region (no-op if it doesn't exist).
pub fn set_region(server: &mut Server, id: u32, r: Region) {
    if let Some(e) = server.ext.xfixes.regions.get_mut(&id) {
        e.1 = r;
    }
}

pub fn encode_fetch_region(r: &Region, seq: u16) -> Vec<u8> {
    let (x, y, w, h) = r.extents().to_wire();
    let mut b = Buf::reply(0, seq);
    b.i16(x).i16(y).u16(w).u16(h).zeros(16);
    for rect in r.rects() {
        let (x, y, w, h) = rect.to_wire();
        b.i16(x).i16(y).u16(w).u16(h);
    }
    b.finish_reply()
}

/// COMPOSITE CreateRegionFromBorderClip (region, window): the window's
/// bounding region (windows are not clipped by their siblings here), in
/// window coordinates.
pub fn create_region_from_window(
    server: &mut Server,
    client: u32,
    minor: u8,
    major: u8,
    seq: u16,
    data: &[u8],
    out: &mut Vec<u8>,
) {
    let (id, window) = (r32(data, 0), r32(data, 4));
    if window_geometry(server, window).is_none() {
        return out.extend(error(err::BAD_WINDOW, seq, window, minor as u16, major));
    }
    if server.ext.xfixes.regions.contains_key(&id) {
        return out.extend(error(err::BAD_ID_CHOICE, seq, id, minor as u16, major));
    }
    let r = shape::effective_region(server, window, shape::KIND_BOUNDING);
    server.ext.xfixes.regions.insert(id, (client, r));
}

/// Handle XFIXES region and cursor-visibility requests. Returns false when
/// the opcode is not one of those handled here.
pub fn handle(
    server: &mut Server,
    client: u32,
    minor: u8,
    seq: u16,
    data: &[u8],
    out: &mut Vec<u8>,
) -> bool {
    let bad = |code: u8, val: u32| error(code, seq, val, minor as u16, XFIXES_MAJOR);
    let bad_region = |id: u32| error(XFIXES_ERROR_BASE, seq, id, minor as u16, XFIXES_MAJOR);
    // Fetch a source region or emit BadRegion.
    macro_rules! src {
        ($id:expr) => {
            match region(server, $id) {
                Some(r) => r.clone(),
                None => {
                    out.extend(bad_region($id));
                    return true;
                }
            }
        };
    }
    macro_rules! dst_exists {
        ($id:expr) => {
            if !server.ext.xfixes.regions.contains_key(&$id) {
                out.extend(bad_region($id));
                return true;
            }
        };
    }
    let create = |server: &mut Server, out: &mut Vec<u8>, id: u32, r: Region| match server
        .ext
        .xfixes
        .regions
        .entry(id)
    {
        std::collections::hash_map::Entry::Occupied(_) => out.extend(bad(err::BAD_ID_CHOICE, id)),
        std::collections::hash_map::Entry::Vacant(v) => {
            v.insert((client, r));
        }
    };
    match minor {
        5 => {
            let r = Region::from_rects(parse_rects(data.get(4..).unwrap_or(&[])));
            create(server, out, r32(data, 0), r);
        }
        6 => {
            let bitmap = r32(data, 4);
            match shape::region_from_pixmap(server, bitmap) {
                Some(r) => create(server, out, r32(data, 0), r),
                None => out.extend(bad(err::BAD_PIXMAP, bitmap)),
            }
        }
        7 => {
            let (window, kind) = (r32(data, 4), r8(data, 8));
            if window_geometry(server, window).is_none() {
                out.extend(bad(err::BAD_WINDOW, window));
            } else if kind > shape::KIND_CLIP {
                out.extend(bad(err::BAD_VALUE, kind as u32));
            } else {
                let r = shape::effective_region(server, window, kind);
                create(server, out, r32(data, 0), r);
            }
        }
        // FromGC / FromPicture: GC and picture clip lists are not tracked,
        // which the protocol reports as "no clip" (BadMatch).
        8 | 9 => out.extend(bad(err::BAD_MATCH, r32(data, 4))),
        10 => {
            let id = r32(data, 0);
            if server.ext.xfixes.regions.remove(&id).is_none() {
                out.extend(bad_region(id));
            }
        }
        11 => {
            let id = r32(data, 0);
            dst_exists!(id);
            let r = Region::from_rects(parse_rects(data.get(4..).unwrap_or(&[])));
            set_region(server, id, r);
        }
        12 => {
            let s = src!(r32(data, 0));
            dst_exists!(r32(data, 4));
            set_region(server, r32(data, 4), s);
        }
        13..=15 => {
            let a = src!(r32(data, 0));
            let b = src!(r32(data, 4));
            let d = r32(data, 8);
            dst_exists!(d);
            let r = match minor {
                13 => a.union(&b),
                14 => a.intersect(&b),
                _ => a.subtract(&b),
            };
            set_region(server, d, r);
        }
        16 => {
            let s = src!(r32(data, 0));
            let bounds = Rect::new(
                ri16(data, 4) as i32,
                ri16(data, 6) as i32,
                r16(data, 8) as i32,
                r16(data, 10) as i32,
            );
            let d = r32(data, 12);
            dst_exists!(d);
            set_region(server, d, Region::from_rect(bounds).subtract(&s));
        }
        17 => {
            let id = r32(data, 0);
            dst_exists!(id);
            let (dx, dy) = (ri16(data, 4) as i32, ri16(data, 6) as i32);
            if let Some(e) = server.ext.xfixes.regions.get_mut(&id) {
                e.1.translate(dx, dy);
            }
        }
        18 => {
            let s = src!(r32(data, 0));
            dst_exists!(r32(data, 4));
            set_region(server, r32(data, 4), Region::from_rect(s.extents()));
        }
        19 => {
            let s = src!(r32(data, 0));
            out.extend(encode_fetch_region(&s, seq));
        }
        21 => {
            // SetWindowShapeRegion: dest, destKind, pad3, xOff, yOff, region
            let (window, kind) = (r32(data, 0), r8(data, 4));
            let rid = r32(data, 12);
            if window_geometry(server, window).is_none() {
                out.extend(bad(err::BAD_WINDOW, window));
                return true;
            }
            if kind > shape::KIND_INPUT {
                out.extend(bad(err::BAD_VALUE, kind as u32));
                return true;
            }
            let src = if rid == 0 {
                None
            } else {
                let r = src!(rid);
                Some(r.translated(ri16(data, 8) as i32, ri16(data, 10) as i32))
            };
            shape::apply(server, window, kind, 0, src);
        }
        22 => super::render::xfixes_set_picture_clip_region(server, seq, data, out),
        28 => {
            // ExpandRegion: source, destination, left, right, top, bottom
            let s = src!(r32(data, 0));
            let d = r32(data, 4);
            dst_exists!(d);
            let (l, r, t, b) = (
                r16(data, 8) as i32,
                r16(data, 10) as i32,
                r16(data, 12) as i32,
                r16(data, 14) as i32,
            );
            let expanded = Region::from_rects(s.rects().iter().map(|x| Rect {
                x1: x.x1 - l,
                y1: x.y1 - t,
                x2: x.x2 + r,
                y2: x.y2 + b,
            }));
            set_region(server, d, expanded);
        }
        29 | 30 => {
            let window = r32(data, 0);
            if window_geometry(server, window).is_none() {
                out.extend(bad(err::BAD_WINDOW, window));
                return true;
            }
            let counts = &mut server.ext.xfixes.hide_counts;
            if minor == 29 {
                *counts.entry(client).or_insert(0) += 1;
            } else {
                match counts.get_mut(&client) {
                    Some(c) if *c > 0 => {
                        *c -= 1;
                        if *c == 0 {
                            counts.remove(&client);
                        }
                    }
                    _ => out.extend(bad(err::BAD_MATCH, window)),
                }
            }
            log::debug!(
                "XFIXES: cursor {}",
                if server.ext.xfixes.cursor_hidden() {
                    "hidden"
                } else {
                    "visible"
                }
            );
        }
        _ => return false,
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fetch_region_layout() {
        let r = Region::from_rects([Rect::new(0, 0, 2, 2), Rect::new(4, 0, 2, 2)]);
        let rep = encode_fetch_region(&r, 9);
        assert_eq!(rep.len(), 32 + 16);
        assert_eq!(r32(&rep, 4), 4);
        assert_eq!(
            (r16(&rep, 8), r16(&rep, 10), r16(&rep, 12), r16(&rep, 14)),
            (0, 0, 6, 2)
        );
        assert_eq!(r16(&rep, 40), 4);
    }

    #[test]
    fn hide_counts() {
        let mut st = XFixesState::default();
        assert!(!st.cursor_hidden());
        st.hide_counts.insert(1, 2);
        assert!(st.cursor_hidden());
        st.client_gone(1);
        assert!(!st.cursor_hidden());
    }
}
