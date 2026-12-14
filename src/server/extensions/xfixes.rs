//! XFIXES: regions, cursor visibility (HideCursor/ShowCursor), selection
//! and cursor notifications, cursor images and names, pointer barriers.
//!
//! Regions are shared with DAMAGE (Subtract/Add), SHAPE
//! (SetWindowShapeRegion), RENDER (SetPictureClipRegion) and the core GC
//! clip (SetGCClipRegion).

use super::region::{Rect, Region};
use super::shape::{self, parse_rects};
use super::wire::{err, error, pad4, r16, r32, r8, ri16, Buf};
use super::{queue_to, window_geometry, XFIXES_ERROR_BASE, XFIXES_MAJOR, XI_ERROR_BASE};
use crate::protocol::{Atom, Drawable, GContext, Pixmap, Rectangle, Window};
use crate::server::Server;
use std::collections::HashMap;

/// First XFIXES event code (must match `Server::init_extensions`)
pub const XFIXES_EVENT_BASE: u8 = 87;
const SELECTION_NOTIFY: u8 = XFIXES_EVENT_BASE;
const CURSOR_NOTIFY: u8 = XFIXES_EVENT_BASE + 1;
/// BadBarrier (XFIXES 5)
const BAD_BARRIER: u8 = XFIXES_ERROR_BASE + 1;
const BAD_CURSOR: u8 = 6;
const BAD_GC: u8 = 13;

/// XFixesSelectionNotify subtypes (and their mask bits, 1 << subtype)
pub const SUBTYPE_SET_OWNER: u8 = 0;
pub const SUBTYPE_WINDOW_DESTROY: u8 = 1;
pub const SUBTYPE_CLIENT_CLOSE: u8 = 2;
const SELECTION_MASKS: u32 = 0x7;
/// DisplayCursorNotifyMask
const CURSOR_MASKS: u32 = 0x1;

/// Barrier direction bits: motion allowed in that direction
pub const BARRIER_POSITIVE_X: u32 = 1;
pub const BARRIER_POSITIVE_Y: u32 = 2;
pub const BARRIER_NEGATIVE_X: u32 = 4;
pub const BARRIER_NEGATIVE_Y: u32 = 8;

/// Version reported by QueryVersion (SetClientDisconnectMode is 6.0)
const VERSION: (u32, u32) = (6, 0);

/// A cursor image: premultiplied ARGB pixels, row-major
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CursorImage {
    pub width: u16,
    pub height: u16,
    pub xhot: u16,
    pub yhot: u16,
    pub pixels: Vec<u32>,
}

/// What XFIXES knows about a cursor
#[derive(Debug, Clone, Default)]
struct CursorMeta {
    /// Name atom (SetCursorName; 0 = None)
    name: u32,
    /// Serial number (0 = not assigned yet)
    serial: u32,
    /// Image computed at creation (core cursors)
    image: Option<CursorImage>,
}

/// A pointer barrier, normalized so that x1 <= x2 and y1 <= y2
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Barrier {
    pub owner: u32,
    /// Window given at creation (the `event` window of barrier events)
    pub window: u32,
    pub x1: i32,
    pub y1: i32,
    pub x2: i32,
    pub y2: i32,
    pub directions: u32,
    /// Whether the barrier applies to the master pointer: its device list
    /// is empty or names it (a barrier for the master keyboard only is
    /// accepted but constrains nothing)
    pub pointer: bool,
    /// XI 2.3 barrier event state
    pub track: BarrierTrack,
}

impl Barrier {
    fn vertical(&self) -> bool {
        self.x1 == self.x2
    }

    /// Xorg's barrier_inside_hit_box: the barrier plus 2 pixels on each
    /// blocking side. The pointer leaves the barrier (BarrierLeave) when
    /// it moves out of this box.
    fn inside_hit_box(&self, x: i32, y: i32) -> bool {
        const EXTENT: i32 = 2;
        let (mut x1, mut x2, mut y1, mut y2) = (self.x1, self.x2, self.y1, self.y2);
        let blocked = !self.directions;
        if self.vertical() {
            if blocked & BARRIER_POSITIVE_X != 0 {
                x1 -= EXTENT;
            }
            if blocked & BARRIER_NEGATIVE_X != 0 {
                x2 += EXTENT;
            }
        } else {
            if blocked & BARRIER_POSITIVE_Y != 0 {
                y1 -= EXTENT;
            }
            if blocked & BARRIER_NEGATIVE_Y != 0 {
                y2 += EXTENT;
            }
        }
        x >= x1 && x <= x2 && y >= y1 && y <= y2
    }
}

/// Per-barrier XI 2.3 event state (Xorg's PointerBarrierClient fields)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BarrierTrack {
    /// The pointer is at the barrier (hit or released through it) and has
    /// not left its hit box yet
    pub hit: bool,
    /// Event id of the current hit sequence; a new one after each leave
    pub event_id: u32,
    /// XIBarrierReleasePointer: the pointer passes the barrier while
    /// `event_id` equals this
    pub released_id: Option<u32>,
    /// Time of the last event of this sequence (for dtime)
    pub last_time: Option<u32>,
}

impl Default for BarrierTrack {
    fn default() -> Self {
        BarrierTrack {
            hit: false,
            event_id: 1,
            released_id: None,
            last_time: None,
        }
    }
}

/// An XI_BarrierHit / XI_BarrierLeave event to deliver
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BarrierNotify {
    pub barrier: u32,
    pub owner: u32,
    pub window: u32,
    /// BarrierHit (else BarrierLeave)
    pub hit: bool,
    pub event_id: u32,
    pub time: u32,
    pub dtime: u32,
    /// XIBarrierPointerReleased
    pub released: bool,
    /// Pointer position after the barriers constrained it
    pub root: (i32, i32),
    /// Unconstrained motion of the device
    pub delta: (i32, i32),
}

#[derive(Debug, Default)]
pub struct XFixesState {
    /// region id -> (owning client, region)
    regions: HashMap<u32, (u32, Region)>,
    /// client -> HideCursor nesting count
    hide_counts: HashMap<u32, u32>,
    /// (client, window, selection) -> SelectSelectionInput mask
    selection_inputs: HashMap<(u32, u32, u32), u32>,
    /// (client, window) -> SelectCursorInput mask
    cursor_inputs: HashMap<(u32, u32), u32>,
    /// cursor id -> metadata
    cursors: HashMap<u32, CursorMeta>,
    /// ChangeCursor: cursor id -> cursor it now stands for
    aliases: HashMap<u32, u32>,
    next_serial: u32,
    /// Serial of the cursor last reported as displayed (0 = unknown)
    displayed_serial: u32,
    /// Serial of the default (root) cursor
    default_serial: u32,
    barriers: HashMap<u32, Barrier>,
}

impl XFixesState {
    /// Whether `id` names a region or a pointer barrier
    pub(crate) fn id_in_use(&self, id: u32) -> bool {
        self.regions.contains_key(&id) || self.barriers.contains_key(&id)
    }

    pub fn client_gone(&mut self, client: u32) {
        self.regions.retain(|_, (c, _)| *c != client);
        self.hide_counts.remove(&client);
        self.selection_inputs.retain(|(c, _, _), _| *c != client);
        self.cursor_inputs.retain(|(c, _), _| *c != client);
        self.barriers.retain(|_, b| b.owner != client);
    }

    /// True while any client has an outstanding HideCursor.
    pub fn cursor_hidden(&self) -> bool {
        self.hide_counts.values().any(|&c| c > 0)
    }

    fn new_serial(&mut self) -> u32 {
        self.next_serial = self.next_serial.wrapping_add(1).max(1);
        self.next_serial
    }

    /// A window is gone: drop the event selections made on it
    fn window_gone(&mut self, window: u32) {
        self.selection_inputs.retain(|(_, w, _), _| *w != window);
        self.cursor_inputs.retain(|(_, w), _| *w != window);
    }

    /// A cursor id was created or freed: forget what was known about it
    fn forget_cursor(&mut self, id: u32) {
        self.cursors.remove(&id);
        self.aliases.remove(&id);
        self.aliases.retain(|_, to| *to != id);
    }

    /// The cursor `id` stands for (after ChangeCursor)
    fn resolve(&self, id: u32) -> u32 {
        let mut id = id;
        for _ in 0..8 {
            match self.aliases.get(&id) {
                Some(&to) => id = to,
                None => break,
            }
        }
        id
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
    if server.resource_id_in_use(id) {
        return out.extend(error(err::BAD_ID_CHOICE, seq, id, minor as u16, major));
    }
    let r = shape::effective_region(server, window, shape::KIND_BOUNDING);
    server.ext.xfixes.regions.insert(id, (client, r));
}

// ---------------------------------------------------------------------------
// Selection notification

/// XFixesSelectionNotify event
pub fn encode_selection_notify(
    subtype: u8,
    window: u32,
    owner: u32,
    selection: u32,
    timestamp: u32,
    selection_timestamp: u32,
) -> Vec<u8> {
    let mut b = Buf::new();
    b.u8(SELECTION_NOTIFY).u8(subtype).u16(0);
    b.u32(window)
        .u32(owner)
        .u32(selection)
        .u32(timestamp)
        .u32(selection_timestamp);
    b.finish_event()
}

/// Report a change of the owner of `selection` (already applied to the
/// server's selection table for SetSelectionOwner, not yet cleared for
/// window destruction / client close) to the clients that selected it.
pub fn selection_event(server: &mut Server, selection: u32, subtype: u8) {
    if server.ext.xfixes.selection_inputs.is_empty() {
        return;
    }
    let mut targets: Vec<(u32, u32)> = server
        .ext
        .xfixes
        .selection_inputs
        .iter()
        .filter(|((_, _, s), m)| *s == selection && **m & (1 << subtype) != 0)
        .map(|((c, w, _), _)| (*c, *w))
        .collect();
    if targets.is_empty() {
        return;
    }
    targets.sort_unstable();
    let (owner, sel_time) = server
        .selections
        .get(&Atom(selection))
        .map(|s| (s.owner.id().get(), s.time))
        .unwrap_or((0, 0));
    let owner = if subtype == SUBTYPE_SET_OWNER {
        owner
    } else {
        0
    };
    let now = server.server_time();
    for (client, window) in targets {
        let ev = encode_selection_notify(subtype, window, owner, selection, now, sel_time);
        queue_to(server, client, ev);
    }
}

/// `window` is being destroyed: notify the selections it owns
/// (SelectionWindowDestroy) and drop the selections made on it.
pub fn window_destroyed(server: &mut Server, window: u32) {
    server.ext.xfixes.window_gone(window);
    let owned: Vec<u32> = server
        .selections
        .iter()
        .filter(|(_, s)| s.owner.id().get() == window && window != 0)
        .map(|(a, _)| a.0)
        .collect();
    for selection in owned {
        selection_event(server, selection, SUBTYPE_WINDOW_DESTROY);
    }
}

/// `client` disconnected: notify the selections it owns
/// (SelectionClientClose) before they are released.
pub fn client_selections_released(server: &mut Server, client: u32) {
    let owned: Vec<u32> = server
        .selections
        .iter()
        .filter(|(_, s)| s.client == client && s.owner != Window::NONE)
        .map(|(a, _)| a.0)
        .collect();
    for selection in owned {
        selection_event(server, selection, SUBTYPE_CLIENT_CLOSE);
    }
}

// ---------------------------------------------------------------------------
// Cursors

/// Built-in cursor shapes used for glyph cursors and as a fallback
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BuiltinCursor {
    Arrow,
    IBeam,
    Cross,
}

impl BuiltinCursor {
    /// Shape for a cursor-font glyph
    pub fn for_glyph(glyph: u16) -> BuiltinCursor {
        match glyph {
            152 => BuiltinCursor::IBeam,                          // xterm
            30 | 32 | 34 | 36 | 90 | 130 => BuiltinCursor::Cross, // cross, crosshair, plus, tcross
            _ => BuiltinCursor::Arrow,
        }
    }

    /// Image with foreground / background colours (0xRRGGBB)
    pub fn image(self, fg: u32, bg: u32) -> CursorImage {
        // '#' = foreground, 'o' = background, ' ' = transparent
        const ARROW: [&str; 17] = [
            "o           ",
            "oo          ",
            "o#o         ",
            "o##o        ",
            "o###o       ",
            "o####o      ",
            "o#####o     ",
            "o######o    ",
            "o#######o   ",
            "o########o  ",
            "o#####ooooo ",
            "o##o##o     ",
            "o#o o##o    ",
            "oo  o##o    ",
            "o    o##o   ",
            "     o##o   ",
            "      oo    ",
        ];
        const IBEAM: [&str; 16] = [
            "ooo ooo", "o##o##o", "ooo#ooo", "  o#o  ", "  o#o  ", "  o#o  ", "  o#o  ", "  o#o  ",
            "  o#o  ", "  o#o  ", "  o#o  ", "  o#o  ", "  o#o  ", "ooo#ooo", "o##o##o", "ooo ooo",
        ];
        let (rows, xhot, yhot): (Vec<String>, u16, u16) = match self {
            BuiltinCursor::Arrow => (ARROW.iter().map(|s| s.to_string()).collect(), 0, 0),
            BuiltinCursor::IBeam => (IBEAM.iter().map(|s| s.to_string()).collect(), 3, 8),
            BuiltinCursor::Cross => {
                let rows = (0..15i32)
                    .map(|y| {
                        (0..15i32)
                            .map(|x| {
                                if x == 7 || y == 7 {
                                    '#'
                                } else if (x - 7).abs() == 1 || (y - 7).abs() == 1 {
                                    'o'
                                } else {
                                    ' '
                                }
                            })
                            .collect()
                    })
                    .collect();
                (rows, 7, 7)
            }
        };
        let width = rows.iter().map(|r| r.len()).max().unwrap_or(0);
        let mut pixels = Vec::with_capacity(width * rows.len());
        for r in &rows {
            let bytes = r.as_bytes();
            for x in 0..width {
                pixels.push(match bytes.get(x) {
                    Some(b'#') => 0xff00_0000 | fg,
                    Some(b'o') => 0xff00_0000 | bg,
                    _ => 0,
                });
            }
        }
        CursorImage {
            width: width as u16,
            height: rows.len() as u16,
            xhot,
            yhot,
            pixels,
        }
    }
}

/// 16-bit-per-channel colour at offset `off` of a request to 0xRRGGBB
fn rgb16(data: &[u8], off: usize) -> u32 {
    let c = |i: usize| (r16(data, off + i * 2) >> 8) as u32;
    (c(0) << 16) | (c(1) << 8) | c(2)
}

/// Bit `x` of an LSB-first bitmap row
fn bitmap_bit(row: &[u8], x: usize) -> bool {
    row.get(x / 8).is_some_and(|b| b & (1 << (x % 8)) != 0)
}

/// Image of a core CreateCursor cursor from its source and mask bitmaps
/// (LSB-first rows of `stride` bytes; `mask` None = all opaque)
pub fn bitmap_cursor_image(
    (width, height): (u16, u16),
    source: &[u8],
    mask: Option<&[u8]>,
    stride: usize,
    fg: u32,
    bg: u32,
    hot: (u16, u16),
) -> CursorImage {
    let (w, h) = (width as usize, height as usize);
    let mut pixels = Vec::with_capacity(w * h);
    for y in 0..h {
        let row = |d: &'_ [u8]| -> Vec<u8> {
            d.get(y * stride..(y * stride + stride).min(d.len()))
                .unwrap_or(&[])
                .to_vec()
        };
        let src = row(source);
        let msk = mask.map(row);
        for x in 0..w {
            let opaque = msk.as_ref().is_none_or(|m| bitmap_bit(m, x));
            pixels.push(match (opaque, bitmap_bit(&src, x)) {
                (false, _) => 0,
                (true, true) => 0xff00_0000 | fg,
                (true, false) => 0xff00_0000 | bg,
            });
        }
    }
    CursorImage {
        width,
        height,
        xhot: hot.0,
        yhot: hot.1,
        pixels,
    }
}

/// Read a depth-1 pixmap as LSB-first rows: (data, stride)
fn read_bitmap(server: &mut Server, pixmap: u32) -> Option<(Vec<u8>, usize, u16, u16)> {
    let info = server.get_pixmap_info(pixmap)?.clone();
    if info.width == 0 || info.height == 0 {
        return None;
    }
    let drawable = Drawable::Pixmap(Pixmap::new(pixmap));
    let (_, _, data) = server
        .get_image(drawable, 0, 0, info.width, info.height, !0, 2)
        .ok()?;
    let stride = data.len() / info.height as usize;
    if stride * 8 < info.width as usize {
        return None;
    }
    Some((data, stride, info.width, info.height))
}

/// Called after a core cursor request (CreateCursor, CreateGlyphCursor,
/// FreeCursor) or a cursor-changing request was handled.
pub fn observe_core_request(server: &mut Server, opcode: u8, data: &[u8]) {
    match opcode {
        93 => {
            // CreateCursor: cid, source, mask, fore, back, x, y
            let cid = r32(data, 0);
            server.ext.xfixes.forget_cursor(cid);
            if !server.cursors.contains_key(&cid) {
                return;
            }
            let (fg, bg) = (rgb16(data, 12), rgb16(data, 18));
            let hot = (r16(data, 24), r16(data, 26));
            let image = read_bitmap(server, r32(data, 4)).map(|(src, stride, w, h)| {
                let mask = match r32(data, 8) {
                    0 => None,
                    m => read_bitmap(server, m)
                        .filter(|(_, s, mw, mh)| *s == stride && (*mw, *mh) == (w, h)),
                };
                let mask = mask.as_ref().map(|(m, ..)| m.as_slice());
                bitmap_cursor_image((w, h), &src, mask, stride, fg, bg, hot)
            });
            add_cursor(server, cid, image);
        }
        94 => {
            // CreateGlyphCursor: cid, source-font, mask-font, chars, fore, back
            let cid = r32(data, 0);
            server.ext.xfixes.forget_cursor(cid);
            if server.cursors.contains_key(&cid) {
                let shape = BuiltinCursor::for_glyph(r16(data, 12));
                let image = shape.image(rgb16(data, 16), rgb16(data, 22));
                add_cursor(server, cid, Some(image));
            }
        }
        95 => server.ext.xfixes.forget_cursor(r32(data, 0)),
        _ => {}
    }
    cursor_changed(server);
}

fn add_cursor(server: &mut Server, cid: u32, image: Option<CursorImage>) {
    let st = &mut server.ext.xfixes;
    if st.cursors.len() >= 256 && st.cursors.len().is_power_of_two() {
        // Drop entries of cursors freed with their client
        let live = &server.cursors;
        st.cursors.retain(|id, _| live.contains_key(id));
    }
    let serial = st.new_serial();
    st.cursors.insert(
        cid,
        CursorMeta {
            name: 0,
            serial,
            image,
        },
    );
}

/// A cursor id was (re)created by another extension (RENDER)
pub fn cursor_created(server: &mut Server, cid: u32) {
    server.ext.xfixes.forget_cursor(cid);
    add_cursor(server, cid, None);
}

/// The cursor shown at the pointer: the active pointer grab's cursor, else
/// the cursor of the window under the pointer or of its nearest ancestor
/// that has one (0 = the default cursor)
pub fn current_cursor(server: &Server) -> u32 {
    if let Some(g) = &server.pointer_grab {
        if g.cursor != 0 {
            return server.ext.xfixes.resolve(g.cursor);
        }
    }
    let mut w = server.last_pointer_window;
    for _ in 0..4096 {
        if let Some(&c) = server.ext.window_cursors.get(&w.id().get()) {
            return server.ext.xfixes.resolve(c);
        }
        match server.window_info.get(&w) {
            Some(info) if info.parent != Window::NONE => w = info.parent,
            _ => break,
        }
    }
    0
}

/// Serial number of a cursor (0 = the default cursor)
fn cursor_serial(server: &mut Server, cursor: u32) -> u32 {
    let st = &mut server.ext.xfixes;
    if cursor == 0 {
        if st.default_serial == 0 {
            st.default_serial = st.new_serial();
        }
        return st.default_serial;
    }
    if let Some(m) = st.cursors.get(&cursor) {
        if m.serial != 0 {
            return m.serial;
        }
    }
    let serial = st.new_serial();
    st.cursors.entry(cursor).or_default().serial = serial;
    serial
}

/// Image of a cursor: tracked image, RENDER ARGB image, else an arrow
pub fn cursor_image(server: &Server, cursor: u32) -> CursorImage {
    if let Some(img) = server
        .ext
        .xfixes
        .cursors
        .get(&cursor)
        .and_then(|m| m.image.clone())
    {
        return img;
    }
    if cursor != 0 {
        if let Some(img) = super::render::cursor_argb(server, cursor) {
            return img;
        }
    }
    BuiltinCursor::Arrow.image(0x000000, 0xffffff)
}

fn cursor_name(server: &Server, cursor: u32) -> u32 {
    server
        .ext
        .xfixes
        .cursors
        .get(&cursor)
        .map(|m| m.name)
        .unwrap_or(0)
}

/// XFixesCursorNotify (DisplayCursorNotify) event
pub fn encode_cursor_notify(window: u32, serial: u32, time: u32, name: u32) -> Vec<u8> {
    let mut b = Buf::new();
    b.u8(CURSOR_NOTIFY).u8(0).u16(0);
    b.u32(window).u32(serial).u32(time).u32(name);
    b.finish_event()
}

/// Something may have changed the cursor shown at the pointer: send
/// CursorNotify to the selecting clients if it did.
pub fn cursor_changed(server: &mut Server) {
    if server.ext.xfixes.cursor_inputs.is_empty() {
        return;
    }
    let cursor = current_cursor(server);
    let serial = cursor_serial(server, cursor);
    if serial == server.ext.xfixes.displayed_serial {
        return;
    }
    server.ext.xfixes.displayed_serial = serial;
    let name = cursor_name(server, cursor);
    let now = server.server_time();
    let mut targets: Vec<(u32, u32)> = server
        .ext
        .xfixes
        .cursor_inputs
        .iter()
        .filter(|(_, m)| **m & CURSOR_MASKS != 0)
        .map(|(k, _)| *k)
        .collect();
    targets.sort_unstable();
    for (client, window) in targets {
        queue_to(
            server,
            client,
            encode_cursor_notify(window, serial, now, name),
        );
    }
}

/// GetCursorImage reply
pub fn encode_cursor_image(seq: u16, pos: (i16, i16), img: &CursorImage, serial: u32) -> Vec<u8> {
    let mut b = Buf::reply(0, seq);
    b.i16(pos.0).i16(pos.1).u16(img.width).u16(img.height);
    b.u16(img.xhot).u16(img.yhot).u32(serial).zeros(8);
    for p in &img.pixels {
        b.u32(*p);
    }
    b.finish_reply()
}

/// GetCursorImageAndName reply
pub fn encode_cursor_image_and_name(
    seq: u16,
    pos: (i16, i16),
    img: &CursorImage,
    serial: u32,
    atom: u32,
    name: &[u8],
) -> Vec<u8> {
    let mut b = Buf::reply(0, seq);
    b.i16(pos.0).i16(pos.1).u16(img.width).u16(img.height);
    b.u16(img.xhot).u16(img.yhot).u32(serial).u32(atom);
    b.u16(name.len() as u16).u16(0);
    for p in &img.pixels {
        b.u32(*p);
    }
    b.bytes(name);
    b.finish_reply()
}

/// GetCursorName reply
pub fn encode_cursor_name(seq: u16, atom: u32, name: &[u8]) -> Vec<u8> {
    let mut b = Buf::reply(0, seq);
    b.u32(atom).u16(name.len() as u16).zeros(18);
    b.bytes(name);
    b.finish_reply()
}

/// Make every use of a cursor satisfying `matches` use `src` instead
/// (ChangeCursor, ChangeCursorByName)
fn replace_cursor(server: &mut Server, src: u32, matches: &dyn Fn(&Server, u32) -> bool) {
    let windows: Vec<(u32, u32)> = server
        .ext
        .window_cursors
        .iter()
        .map(|(w, c)| (*w, *c))
        .filter(|(_, c)| *c != src && matches(server, *c))
        .collect();
    let mut replaced: Vec<u32> = Vec::new();
    for (w, c) in windows {
        server.ext.window_cursors.insert(w, src);
        if let Err(e) = server.set_window_cursor(Window::new(w), src) {
            log::warn!("XFIXES: ChangeCursor on window 0x{:x}: {}", w, e);
        }
        replaced.push(c);
    }
    if let Some(g) = server.pointer_grab.as_mut() {
        let c = g.cursor;
        if c != 0 && c != src {
            g.cursor = src;
            replaced.push(c);
        }
    }
    // The cursor ids themselves now stand for `src`
    let ids: Vec<u32> = server
        .cursors
        .keys()
        .copied()
        .filter(|&c| c != src && matches(server, c))
        .collect();
    for c in ids {
        server.ext.xfixes.aliases.insert(c, src);
    }
    cursor_changed(server);
}

/// A window's cursor attribute changed (CreateWindow,
/// ChangeWindowAttributes): apply ChangeCursor aliases, report the change
pub fn window_cursor_set(server: &mut Server, window: u32, cursor: u32) {
    let resolved = server.ext.xfixes.resolve(cursor);
    if resolved != cursor && server.cursors.contains_key(&resolved) {
        server.ext.window_cursors.insert(window, resolved);
        let _ = server.set_window_cursor(Window::new(window), resolved);
    }
    cursor_changed(server);
}

// ---------------------------------------------------------------------------
// Pointer barriers

/// Where a barrier blocks a straight move from `from` to `to`:
/// (fraction of the move, clamped coordinate on the blocked axis)
fn barrier_hit(b: &Barrier, from: (i32, i32), to: (i32, i32)) -> Option<(f64, i32)> {
    let (along_from, along_to, across_from, across_to, pos, lo, hi, pos_dir, neg_dir) =
        if b.vertical() {
            (
                from.0,
                to.0,
                from.1,
                to.1,
                b.x1,
                b.y1,
                b.y2,
                BARRIER_POSITIVE_X,
                BARRIER_NEGATIVE_X,
            )
        } else {
            (
                from.1,
                to.1,
                from.0,
                to.0,
                b.y1,
                b.x1,
                b.x2,
                BARRIER_POSITIVE_Y,
                BARRIER_NEGATIVE_Y,
            )
        };
    let d = along_to - along_from;
    // A barrier at `pos` lies between pixels pos-1 and pos
    let (crosses, allowed, clamp, t) = if d > 0 {
        (
            along_from < pos && along_to >= pos,
            b.directions & pos_dir != 0,
            pos - 1,
            (pos - along_from) as f64 / d as f64,
        )
    } else if d < 0 {
        (
            along_from >= pos && along_to < pos,
            b.directions & neg_dir != 0,
            pos,
            (along_from - pos + 1) as f64 / -d as f64,
        )
    } else {
        return None;
    };
    if !crosses || allowed {
        return None;
    }
    let across = across_from as f64 + t.clamp(0.0, 1.0) * (across_to - across_from) as f64;
    let across = across.round() as i32;
    if across < lo || across > hi {
        return None;
    }
    Some((t, clamp))
}

/// Constrain a pointer move from `from` to `to` by the barriers: the
/// pointer stops at the nearest blocking barrier and slides along it.
pub fn constrain_motion<'a>(
    barriers: impl Iterator<Item = &'a Barrier> + Clone,
    from: (i32, i32),
    to: (i32, i32),
) -> (i32, i32) {
    constrain_with(barriers.enumerate(), from, to, |_| false).0
}

/// `constrain_motion` over keyed barriers, where `passes(key)` lets the
/// pointer through a barrier (XIBarrierReleasePointer). Also returns the
/// barriers met on the way: (key, blocked).
fn constrain_with<'a, K: Copy + PartialEq>(
    barriers: impl Iterator<Item = (K, &'a Barrier)> + Clone,
    from: (i32, i32),
    to: (i32, i32),
    passes: impl Fn(K) -> bool,
) -> ((i32, i32), Vec<(K, bool)>) {
    let mut to = to;
    let mut met: Vec<(K, bool)> = Vec::new();
    let mut clamps = 0;
    while clamps < 4 {
        let nearest = barriers
            .clone()
            .filter(|(k, _)| !met.iter().any(|(m, _)| m == k))
            .filter_map(|(k, b)| barrier_hit(b, from, to).map(|(t, c)| (t, k, c, b.vertical())))
            .min_by(|a, b| a.0.total_cmp(&b.0));
        let Some((_, k, c, vertical)) = nearest else {
            break;
        };
        if passes(k) {
            met.push((k, false));
            continue;
        }
        met.push((k, true));
        clamps += 1;
        if vertical {
            to.0 = c;
        } else {
            to.1 = c;
        }
    }
    (to, met)
}

impl XFixesState {
    /// Move the master pointer from `from` to `to` through the barriers
    /// (XI 2.3 semantics, after Xorg's input_constrain_cursor): returns
    /// the constrained position and the barrier events to deliver. A
    /// blocking barrier sends BarrierHit on each motion against it; a
    /// released barrier lets the pointer through once; leaving a barrier's
    /// hit box sends BarrierLeave and starts a new event id.
    pub fn move_pointer(
        &mut self,
        from: (i32, i32),
        to: (i32, i32),
        time: u32,
    ) -> ((i32, i32), Vec<BarrierNotify>) {
        let (pos, met) = constrain_with(
            self.barriers
                .iter()
                .filter(|(_, b)| b.pointer)
                .map(|(&id, b)| (id, b)),
            from,
            to,
            |id| {
                self.barriers
                    .get(&id)
                    .is_some_and(|b| b.track.released_id == Some(b.track.event_id))
            },
        );
        let delta = (to.0 - from.0, to.1 - from.1);
        let mut events = Vec::new();
        let dtime = |t: &BarrierTrack| t.last_time.map_or(0, |l| time.wrapping_sub(l));
        for (id, blocked) in met {
            let Some(b) = self.barriers.get_mut(&id) else {
                continue;
            };
            b.track.hit = true;
            if blocked {
                events.push(BarrierNotify {
                    barrier: id,
                    owner: b.owner,
                    window: b.window,
                    hit: true,
                    event_id: b.track.event_id,
                    time,
                    dtime: dtime(&b.track),
                    released: false,
                    root: pos,
                    delta,
                });
                b.track.last_time = Some(time);
            }
        }
        for (&id, b) in self.barriers.iter_mut() {
            if !b.track.hit || b.inside_hit_box(pos.0, pos.1) {
                continue;
            }
            let t = &mut b.track;
            events.push(BarrierNotify {
                barrier: id,
                owner: b.owner,
                window: b.window,
                hit: false,
                event_id: t.event_id,
                time,
                dtime: dtime(t),
                released: t.released_id == Some(t.event_id),
                root: pos,
                delta,
            });
            t.hit = false;
            t.event_id = t.event_id.wrapping_add(1).max(1);
            t.last_time = None;
        }
        events.sort_by_key(|e| (!e.hit, e.barrier));
        (pos, events)
    }

    /// XIBarrierReleasePointer for one barrier: Err(BadBarrier) for an
    /// unknown barrier, Err(BadAccess) for another client's barrier. A
    /// stale event id is ignored.
    pub fn release_barrier(&mut self, client: u32, id: u32, event_id: u32) -> Result<(), u8> {
        let b = self.barriers.get_mut(&id).ok_or(BAD_BARRIER)?;
        if b.owner != client {
            return Err(err::BAD_ACCESS);
        }
        if b.track.event_id == event_id {
            b.track.released_id = Some(event_id);
        }
        Ok(())
    }
}

/// Constrain a pointer event to the barriers. Returns the window to search
/// the pointer window from (the root when the position was changed).
/// XI 2.3 barrier events are delivered from here.
pub fn constrain_pointer(
    server: &mut Server,
    base: Window,
    root_x: &mut i16,
    root_y: &mut i16,
    time: u32,
) -> Window {
    if server.ext.xfixes.barriers.is_empty() {
        return base;
    }
    let from = (server.last_pointer_x as i32, server.last_pointer_y as i32);
    let to = (*root_x as i32, *root_y as i32);
    let ((x, y), events) = server.ext.xfixes.move_pointer(from, to, time);
    for e in &events {
        super::xinput::deliver_barrier_event(server, e);
    }
    if (x, y) == to {
        return base;
    }
    *root_x = x as i16;
    *root_y = y as i16;
    server.root_window
}

/// CreatePointerBarrier: parse and validate (BadValue for a barrier that is
/// neither horizontal nor vertical or has no length)
pub fn parse_barrier(owner: u32, data: &[u8]) -> Result<Barrier, u8> {
    let (x1, y1) = (r16(data, 8) as i32, r16(data, 10) as i32);
    let (x2, y2) = (r16(data, 12) as i32, r16(data, 14) as i32);
    if (x1 != x2 && y1 != y2) || (x1 == x2 && y1 == y2) {
        return Err(err::BAD_VALUE);
    }
    let mut directions = r32(data, 16) & 0xf;
    if x1 == x2 {
        directions &= BARRIER_POSITIVE_X | BARRIER_NEGATIVE_X;
    } else {
        directions &= BARRIER_POSITIVE_Y | BARRIER_NEGATIVE_Y;
    }
    Ok(Barrier {
        owner,
        window: r32(data, 4),
        x1: x1.min(x2),
        y1: y1.min(y2),
        x2: x1.max(x2),
        y2: y1.max(y2),
        directions,
        pointer: true,
        track: BarrierTrack::default(),
    })
}

// ---------------------------------------------------------------------------
// Requests

/// Name of a request carrying (id, nbytes, pad, name)
fn request_name(data: &[u8]) -> &[u8] {
    let n = r16(data, 4) as usize;
    data.get(8..8 + n).unwrap_or(&[])
}

/// Handle an XFIXES request.
pub fn handle(
    server: &mut Server,
    client: u32,
    minor: u8,
    seq: u16,
    data: &[u8],
    out: &mut Vec<u8>,
) {
    let bad = |code: u8, val: u32| error(code, seq, val, minor as u16, XFIXES_MAJOR);
    let bad_region = |id: u32| error(XFIXES_ERROR_BASE, seq, id, minor as u16, XFIXES_MAJOR);
    // Fetch a source region or emit BadRegion.
    macro_rules! src {
        ($id:expr) => {
            match region(server, $id) {
                Some(r) => r.clone(),
                None => {
                    out.extend(bad_region($id));
                    return;
                }
            }
        };
    }
    macro_rules! dst_exists {
        ($id:expr) => {
            if !server.ext.xfixes.regions.contains_key(&$id) {
                out.extend(bad_region($id));
                return;
            }
        };
    }
    macro_rules! cursor {
        ($id:expr) => {{
            let id = $id;
            if !server.cursors.contains_key(&id) {
                out.extend(bad(BAD_CURSOR, id));
                return;
            }
            server.ext.xfixes.resolve(id)
        }};
    }
    macro_rules! window {
        ($id:expr) => {{
            let id = $id;
            if window_geometry(server, id).is_none() {
                out.extend(bad(err::BAD_WINDOW, id));
                return;
            }
            id
        }};
    }
    let create = |server: &mut Server, out: &mut Vec<u8>, id: u32, r: Region| {
        if server.resource_id_in_use(id) {
            out.extend(bad(err::BAD_ID_CHOICE, id));
        } else {
            server.ext.xfixes.regions.insert(id, (client, r));
        }
    };
    match minor {
        0 => {
            // QueryVersion: the lower of the client's and ours
            let client_version = (r32(data, 0), r32(data, 4));
            let (major, minor) = client_version.min(VERSION);
            let mut b = Buf::reply(0, seq);
            b.u32(major).u32(minor);
            out.extend(b.finish_reply());
        }
        1 => {
            // ChangeSaveSet: windows are never reparented away from their
            // clients here, so the save set has nothing to do
            window!(r32(data, 4));
        }
        2 => {
            // SelectSelectionInput: window, selection, mask
            let window = window!(r32(data, 0));
            let (selection, mask) = (r32(data, 4), r32(data, 8));
            if mask & !SELECTION_MASKS != 0 {
                return out.extend(bad(err::BAD_VALUE, mask));
            }
            let key = (client, window, selection);
            let inputs = &mut server.ext.xfixes.selection_inputs;
            if mask == 0 {
                inputs.remove(&key);
            } else {
                inputs.insert(key, mask);
            }
        }
        3 => {
            // SelectCursorInput: window, mask
            let window = window!(r32(data, 0));
            let mask = r32(data, 4);
            if mask & !CURSOR_MASKS != 0 {
                return out.extend(bad(err::BAD_VALUE, mask));
            }
            if mask == 0 {
                server.ext.xfixes.cursor_inputs.remove(&(client, window));
            } else {
                if server.ext.xfixes.cursor_inputs.is_empty() {
                    // Start tracking from the cursor shown now
                    let c = current_cursor(server);
                    server.ext.xfixes.displayed_serial = cursor_serial(server, c);
                }
                server
                    .ext
                    .xfixes
                    .cursor_inputs
                    .insert((client, window), mask);
            }
        }
        4 | 25 => {
            // GetCursorImage / GetCursorImageAndName
            let cursor = current_cursor(server);
            let serial = cursor_serial(server, cursor);
            let img = cursor_image(server, cursor);
            let pos = (server.last_pointer_x, server.last_pointer_y);
            if minor == 4 {
                out.extend(encode_cursor_image(seq, pos, &img, serial));
            } else {
                let atom = cursor_name(server, cursor);
                let name = server
                    .get_atom_name(Atom(atom))
                    .filter(|_| atom != 0)
                    .unwrap_or("")
                    .as_bytes()
                    .to_vec();
                out.extend(encode_cursor_image_and_name(
                    seq, pos, &img, serial, atom, &name,
                ));
            }
        }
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
        8 => {
            // CreateRegionFromGC: the GC's clip rectangles (empty when
            // unclipped); clip masks are not kept as regions
            let gc = r32(data, 4);
            let Some(g) = server.gcs.get(&GContext::new(gc)) else {
                return out.extend(bad(BAD_GC, gc));
            };
            if g.clip_mask.is_some() {
                return out.extend(bad(err::BAD_MATCH, gc));
            }
            let rects: Vec<Rect> = g
                .clip_rectangles
                .iter()
                .flatten()
                .map(|r| Rect::new(r.x as i32, r.y as i32, r.width as i32, r.height as i32))
                .collect();
            create(server, out, r32(data, 0), Region::from_rects(rects));
        }
        9 => {
            // CreateRegionFromPicture: the picture's clip (empty when
            // unclipped), relative to the clip origin as in X.Org
            let picture = r32(data, 4);
            match super::render::picture_clip(server, picture) {
                Ok(clip) => create(server, out, r32(data, 0), clip.unwrap_or_default()),
                Err(code) => out.extend(bad(code, picture)),
            }
        }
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
        20 => {
            // SetGCClipRegion: gc, x origin, y origin, region (None: unclipped)
            let (gc, rid) = (r32(data, 0), r32(data, 8));
            if !server.gcs.contains_key(&GContext::new(gc)) {
                return out.extend(bad(BAD_GC, gc));
            }
            let rects = if rid == 0 {
                None
            } else {
                let r = src!(rid);
                Some(
                    r.rects()
                        .iter()
                        .map(|r| {
                            let (x, y, width, height) = r.to_wire();
                            Rectangle {
                                x,
                                y,
                                width,
                                height,
                            }
                        })
                        .collect::<Vec<_>>(),
                )
            };
            if let Some(g) = server.gcs.get_mut(&GContext::new(gc)) {
                match rects {
                    // Region rectangles are YX-banded
                    Some(rects) => g.set_clip_rectangles(ri16(data, 4), ri16(data, 6), rects, 3),
                    None => {
                        g.clip_rectangles = None;
                        g.clip_mask = None;
                        g.clip_x_origin = ri16(data, 4);
                        g.clip_y_origin = ri16(data, 6);
                    }
                }
            }
        }
        21 => {
            // SetWindowShapeRegion: dest, destKind, pad3, xOff, yOff, region
            let (window, kind) = (r32(data, 0), r8(data, 4));
            let rid = r32(data, 12);
            window!(window);
            if kind > shape::KIND_INPUT {
                return out.extend(bad(err::BAD_VALUE, kind as u32));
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
        23 => {
            // SetCursorName: cursor, nbytes, pad, name
            let cursor = cursor!(r32(data, 0));
            let name = String::from_utf8_lossy(request_name(data)).into_owned();
            let atom = server.intern_atom(&name, false).map(|a| a.0).unwrap_or(0);
            server.ext.xfixes.cursors.entry(cursor).or_default().name = atom;
        }
        24 => {
            // GetCursorName: cursor
            let cursor = cursor!(r32(data, 0));
            let atom = cursor_name(server, cursor);
            let name = match atom {
                0 => Vec::new(),
                a => server
                    .get_atom_name(Atom(a))
                    .unwrap_or("")
                    .as_bytes()
                    .to_vec(),
            };
            out.extend(encode_cursor_name(seq, atom, &name));
        }
        26 => {
            // ChangeCursor: source, destination
            let src = cursor!(r32(data, 0));
            let dst = cursor!(r32(data, 4));
            if src != dst {
                replace_cursor(server, src, &|s, c| s.ext.xfixes.resolve(c) == dst);
            }
        }
        27 => {
            // ChangeCursorByName: source, nbytes, pad, name
            let src = cursor!(r32(data, 0));
            let name = String::from_utf8_lossy(request_name(data)).into_owned();
            // An unknown name names no cursor
            if let Some(atom) = server.intern_atom(&name, true).filter(|a| a.0 != 0) {
                replace_cursor(server, src, &|s, c| {
                    cursor_name(s, s.ext.xfixes.resolve(c)) == atom.0
                });
            }
        }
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
            let window = window!(r32(data, 0));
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
        31 => {
            // CreatePointerBarrier: barrier, window, x1, y1, x2, y2,
            // directions, pad, num_devices, devices
            let id = r32(data, 0);
            window!(r32(data, 4));
            let ndev = r16(data, 22) as usize;
            if data.len() < 24 + pad4(ndev * 2) {
                return out.extend(bad(err::BAD_LENGTH, 0));
            }
            if server.resource_id_in_use(id) {
                return out.extend(bad(err::BAD_ID_CHOICE, id));
            }
            // The devices must be master devices (BadDevice otherwise);
            // the barrier constrains the master pointer only if the list
            // is empty or names it
            let mut pointer = ndev == 0;
            for i in 0..ndev {
                let dev = r16(data, 24 + i * 2);
                match super::xinput::barrier_device(dev) {
                    Some(p) => pointer |= p,
                    None => return out.extend(bad(XI_ERROR_BASE, dev as u32)),
                }
            }
            match parse_barrier(client, data) {
                Ok(mut b) => {
                    b.pointer = pointer;
                    server.ext.xfixes.barriers.insert(id, b);
                }
                Err(code) => out.extend(bad(code, 0)),
            }
        }
        32 => {
            // DeletePointerBarrier: barrier
            let id = r32(data, 0);
            if server.ext.xfixes.barriers.remove(&id).is_none() {
                out.extend(bad(BAD_BARRIER, id));
            }
        }
        33 => {
            // SetClientDisconnectMode: clients are always terminated
            log::debug!("XFIXES: SetClientDisconnectMode {}", r32(data, 0));
        }
        34 => {
            // GetClientDisconnectMode: Default
            let mut b = Buf::reply(0, seq);
            b.u32(0);
            out.extend(b.finish_reply());
        }
        _ => out.extend(bad(err::BAD_REQUEST, 0)),
    }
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

    #[test]
    fn selection_notify_layout() {
        let ev = encode_selection_notify(SUBTYPE_SET_OWNER, 0x200, 0x300, 1, 50, 40);
        assert_eq!(ev.len(), 32);
        assert_eq!((ev[0], ev[1]), (87, 0));
        assert_eq!(
            (
                r32(&ev, 4),
                r32(&ev, 8),
                r32(&ev, 12),
                r32(&ev, 16),
                r32(&ev, 20)
            ),
            (0x200, 0x300, 1, 50, 40)
        );
    }

    #[test]
    fn cursor_notify_layout() {
        let ev = encode_cursor_notify(0x200, 7, 99, 42);
        assert_eq!(ev.len(), 32);
        assert_eq!((ev[0], ev[1]), (88, 0));
        assert_eq!(
            (r32(&ev, 4), r32(&ev, 8), r32(&ev, 12), r32(&ev, 16)),
            (0x200, 7, 99, 42)
        );
    }

    #[test]
    fn cursor_reply_layouts() {
        let img = CursorImage {
            width: 2,
            height: 3,
            xhot: 1,
            yhot: 2,
            pixels: (1..=6).collect(),
        };
        let r = encode_cursor_image(5, (10, -1), &img, 9);
        assert_eq!(r.len(), 32 + 24);
        assert_eq!(r32(&r, 4), 6);
        assert_eq!((ri16(&r, 8), ri16(&r, 10)), (10, -1));
        assert_eq!(
            (r16(&r, 12), r16(&r, 14), r16(&r, 16), r16(&r, 18)),
            (2, 3, 1, 2)
        );
        assert_eq!(r32(&r, 20), 9);
        assert_eq!((r32(&r, 32), r32(&r, 52)), (1, 6));

        let r = encode_cursor_image_and_name(5, (0, 0), &img, 9, 77, b"hand2");
        assert_eq!(r.len(), 32 + 24 + 8);
        assert_eq!(r32(&r, 4), 8);
        assert_eq!((r32(&r, 20), r32(&r, 24), r16(&r, 28)), (9, 77, 5));
        assert_eq!(&r[56..61], b"hand2");

        let r = encode_cursor_name(5, 77, b"left_ptr");
        assert_eq!(r.len(), 40);
        assert_eq!((r32(&r, 4), r32(&r, 8), r16(&r, 12)), (2, 77, 8));
        assert_eq!(&r[32..40], b"left_ptr");
    }

    #[test]
    fn builtin_images() {
        let a = BuiltinCursor::Arrow.image(0x000000, 0xffffff);
        assert_eq!(a.pixels.len(), a.width as usize * a.height as usize);
        assert_eq!(a.pixels[0], 0xffffffff); // outline at the tip
        assert_eq!(a.pixels[a.width as usize * 2 + 1], 0xff000000); // body
        let c = BuiltinCursor::Cross.image(0xff0000, 0x00ff00);
        assert_eq!((c.width, c.height, c.xhot, c.yhot), (15, 15, 7, 7));
        assert_eq!(c.pixels[7 * 15 + 7], 0xffff0000);
        assert_eq!(c.pixels[0], 0);
        assert_eq!(BuiltinCursor::for_glyph(152), BuiltinCursor::IBeam);
        assert_eq!(BuiltinCursor::for_glyph(68), BuiltinCursor::Arrow);
    }

    #[test]
    fn bitmap_cursor() {
        // 3x2: source 101 / 010, mask 111 / 011
        let src = [0b101u8, 0, 0, 0, 0b010, 0, 0, 0];
        let mask = [0b111u8, 0, 0, 0, 0b110, 0, 0, 0];
        let img = bitmap_cursor_image((3, 2), &src, Some(&mask), 4, 0x112233, 0x445566, (1, 1));
        assert_eq!(
            img.pixels,
            vec![
                0xff112233, 0xff445566, 0xff112233, // row 0
                0, 0xff112233, 0xff445566, // row 1
            ]
        );
        let img = bitmap_cursor_image((3, 2), &src, None, 4, 0x112233, 0x445566, (0, 0));
        assert_eq!(img.pixels[3], 0xff445566);
    }

    fn barrier(x1: i32, y1: i32, x2: i32, y2: i32, directions: u32) -> Barrier {
        Barrier {
            owner: 1,
            window: 1,
            x1,
            y1,
            x2,
            y2,
            directions,
            pointer: true,
            track: BarrierTrack::default(),
        }
    }

    #[test]
    fn barrier_clamping() {
        // Vertical barrier at x = 100 for y in 0..=200
        let v = [barrier(100, 0, 100, 200, 0)];
        assert_eq!(constrain_motion(v.iter(), (90, 50), (120, 60)), (99, 60));
        assert_eq!(constrain_motion(v.iter(), (120, 50), (80, 50)), (100, 50));
        // Moving along or away from it is free
        assert_eq!(constrain_motion(v.iter(), (99, 50), (99, 150)), (99, 150));
        assert_eq!(constrain_motion(v.iter(), (99, 50), (50, 50)), (50, 50));
        // Passing beyond its end is free
        assert_eq!(
            constrain_motion(v.iter(), (90, 300), (120, 300)),
            (120, 300)
        );
        // Already at the barrier, pushing further: stays
        assert_eq!(constrain_motion(v.iter(), (99, 50), (130, 52)), (99, 52));
        // Allowed direction passes
        let p = [barrier(100, 0, 100, 200, BARRIER_POSITIVE_X)];
        assert_eq!(constrain_motion(p.iter(), (90, 50), (120, 50)), (120, 50));
        assert_eq!(constrain_motion(p.iter(), (120, 50), (90, 50)), (100, 50));
        // Horizontal barrier and a corner of two barriers
        let h = [barrier(0, 100, 200, 100, BARRIER_NEGATIVE_Y)];
        assert_eq!(constrain_motion(h.iter(), (50, 90), (60, 130)), (60, 99));
        assert_eq!(constrain_motion(h.iter(), (50, 130), (50, 10)), (50, 10));
        let corner = [barrier(100, 0, 100, 200, 0), barrier(0, 100, 200, 100, 0)];
        assert_eq!(
            constrain_motion(corner.iter(), (90, 90), (150, 150)),
            (99, 99)
        );
    }

    #[test]
    fn barrier_events_and_release() {
        let mut st = XFixesState::default();
        st.barriers.insert(7, barrier(100, 0, 100, 200, 0));
        // Approaching without reaching: nothing
        let (p, ev) = st.move_pointer((80, 50), (95, 50), 10);
        assert_eq!((p, ev.len()), ((95, 50), 0));
        // Hitting it: BarrierHit, dx/dy unclamped, dtime 0 for the first
        let (p, ev) = st.move_pointer((95, 50), (110, 52), 20);
        assert_eq!(p, (99, 52));
        assert_eq!(ev.len(), 1);
        let hit = ev[0];
        assert!(hit.hit && !hit.released);
        assert_eq!((hit.barrier, hit.event_id, hit.dtime), (7, 1, 0));
        assert_eq!((hit.root, hit.delta), ((99, 52), (15, 2)));
        // Pushing again: same event id, dtime since the previous hit
        let (p, ev) = st.move_pointer((99, 52), (104, 52), 25);
        assert_eq!(p, (99, 52));
        assert_eq!((ev[0].event_id, ev[0].dtime), (1, 5));
        // Sliding along it inside the hit box: no event
        let (_, ev) = st.move_pointer((99, 52), (98, 60), 30);
        assert!(ev.is_empty());
        // Moving away: BarrierLeave with the same id, then a new id
        let (_, ev) = st.move_pointer((98, 60), (90, 60), 40);
        assert_eq!(ev.len(), 1);
        assert!(!ev[0].hit && !ev[0].released);
        assert_eq!((ev[0].event_id, ev[0].dtime), (1, 15));
        let (_, ev) = st.move_pointer((90, 60), (120, 60), 50);
        assert_eq!((ev[0].hit, ev[0].event_id), (true, 2));
        // A stale event id is ignored; only the owner can release
        assert_eq!(st.release_barrier(1, 7, 1), Ok(()));
        assert_eq!(st.release_barrier(2, 7, 2), Err(err::BAD_ACCESS));
        assert_eq!(st.release_barrier(1, 8, 2), Err(BAD_BARRIER));
        let (p, _) = st.move_pointer((99, 60), (120, 60), 55);
        assert_eq!(p, (99, 60));
        // Released: the pointer passes through once, no BarrierHit; it
        // gets a BarrierLeave flagged PointerReleased once out of the box
        assert_eq!(st.release_barrier(1, 7, 2), Ok(()));
        let (p, ev) = st.move_pointer((99, 60), (101, 60), 60);
        assert_eq!((p, ev.len()), ((101, 60), 0));
        let (p, ev) = st.move_pointer((101, 60), (130, 60), 70);
        assert_eq!(p, (130, 60));
        assert_eq!(ev.len(), 1);
        assert!(!ev[0].hit && ev[0].released);
        assert_eq!(ev[0].event_id, 2);
        // The release was for one crossing: back across, it blocks again
        let (p, ev) = st.move_pointer((130, 60), (90, 60), 80);
        assert_eq!(p, (100, 60));
        assert_eq!((ev[0].hit, ev[0].event_id), (true, 3));
        // A barrier not applying to the master pointer does nothing
        let mut st = XFixesState::default();
        let mut kbd = barrier(100, 0, 100, 200, 0);
        kbd.pointer = false;
        st.barriers.insert(7, kbd);
        let (p, ev) = st.move_pointer((95, 50), (110, 50), 1);
        assert_eq!((p, ev.len()), ((110, 50), 0));
    }

    #[test]
    fn barrier_hit_box() {
        let b = barrier(100, 0, 100, 200, 0);
        assert!(b.inside_hit_box(98, 10) && b.inside_hit_box(102, 10));
        assert!(!b.inside_hit_box(97, 10) && !b.inside_hit_box(103, 10));
        assert!(!b.inside_hit_box(100, 201));
        // Only the blocking sides are extended
        let b = barrier(100, 0, 100, 200, BARRIER_POSITIVE_X);
        assert!(b.inside_hit_box(102, 10) && !b.inside_hit_box(98, 10));
    }

    #[test]
    fn barrier_parsing() {
        let req = |x1: u16, y1: u16, x2: u16, y2: u16, dirs: u32| {
            let mut d = vec![0u8; 24];
            d[8..10].copy_from_slice(&x1.to_le_bytes());
            d[10..12].copy_from_slice(&y1.to_le_bytes());
            d[12..14].copy_from_slice(&x2.to_le_bytes());
            d[14..16].copy_from_slice(&y2.to_le_bytes());
            d[16..20].copy_from_slice(&dirs.to_le_bytes());
            d
        };
        let b = parse_barrier(3, &req(10, 50, 10, 20, 0xf)).unwrap();
        assert_eq!(
            (b.x1, b.y1, b.x2, b.y2, b.directions, b.owner),
            (10, 20, 10, 50, BARRIER_POSITIVE_X | BARRIER_NEGATIVE_X, 3)
        );
        assert_eq!(parse_barrier(1, &req(0, 0, 5, 5, 0)), Err(err::BAD_VALUE));
        assert_eq!(parse_barrier(1, &req(5, 5, 5, 5, 0)), Err(err::BAD_VALUE));
    }
}
