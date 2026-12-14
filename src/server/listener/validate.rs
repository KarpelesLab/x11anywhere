//! Argument validation of core requests (opcodes 1-127).
//!
//! Before a core request is handled, every resource it names is looked up
//! and its enumerated arguments are range-checked, in the order the X.Org
//! server checks them, so the client gets the error the protocol specifies
//! (BadWindow, BadDrawable, BadGC, BadIDChoice, ...) with the offending
//! value instead of a fallback reply, a silently ignored request or a
//! dropped connection. Handlers can then assume the resources exist.
//!
//! The background-pixmap / border-pixmap window attributes are validated by
//! the window attribute code itself (`border.rs`), not here.

use crate::protocol::{Atom, GContext, Window, WindowClass};
use crate::server::dispatch::error_code;
use crate::server::Server;

pub const BAD_PIXMAP: u8 = 4;
pub const BAD_ATOM: u8 = 5;
pub const BAD_CURSOR: u8 = 6;
pub const BAD_FONT: u8 = 7;
pub const BAD_DRAWABLE: u8 = 9;
pub const BAD_COLOR: u8 = 12;
pub const BAD_GC: u8 = 13;
pub const BAD_ID_CHOICE: u8 = 14;

/// A failed check: the error code and the error's bad-value field
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Reject {
    pub code: u8,
    pub value: u32,
}

type Check = Result<(), Reject>;

fn reject(code: u8, value: u32) -> Check {
    Err(Reject { code, value })
}

fn value_if(bad: bool, value: u32) -> Check {
    if bad {
        reject(error_code::BAD_VALUE, value)
    } else {
        Ok(())
    }
}

fn match_if(bad: bool) -> Check {
    if bad {
        reject(error_code::BAD_MATCH, 0)
    } else {
        Ok(())
    }
}

/// Events that can be selected on a window (SETofEVENT)
const EVENT_MASK_ALL: u32 = 0x01FF_FFFF;
/// Events that can be selected by a pointer grab (SETofPOINTEREVENT)
const POINTER_EVENT_MASK: u32 = 0x7FFC;
/// do-not-propagate-mask: SETofDEVICEEVENT
const DEVICE_EVENT_MASK: u32 = 0x3F4F;
/// Modifier masks of grabs (SETofKEYMASK, including AnyModifier)
const KEY_MASK: u16 = 0x80FF;
/// Depths accepted for pixmaps (root depth, bitmaps and the RENDER formats)
const PIXMAP_DEPTHS: [u8; 7] = [1, 4, 8, 15, 16, 24, 32];
/// The screen's default colormap (announced in the connection setup)
pub const DEFAULT_COLORMAP: u32 = 0x20;
/// Pointer buttons reported by GetPointerMapping
const POINTER_BUTTONS: u8 = 5;

/// Request body accessors (little-endian)
struct Body<'a>(&'a [u8]);

impl Body<'_> {
    fn u8(&self, off: usize) -> u8 {
        self.0.get(off).copied().unwrap_or(0)
    }
    fn u16(&self, off: usize) -> u16 {
        u16::from_le_bytes([self.u8(off), self.u8(off + 1)])
    }
    fn i16(&self, off: usize) -> i16 {
        self.u16(off) as i16
    }
    fn u32(&self, off: usize) -> u32 {
        u32::from_le_bytes([
            self.u8(off),
            self.u8(off + 1),
            self.u8(off + 2),
            self.u8(off + 3),
        ])
    }
    /// The 32-bit values of a value list starting at `off`
    fn values(&self, off: usize) -> Vec<u32> {
        self.0
            .get(off..)
            .unwrap_or(&[])
            .as_chunks::<4>()
            .0
            .iter()
            .map(|c| u32::from_le_bytes(*c))
            .collect()
    }
}

impl Server {
    /// Whether `id` names any resource: a core resource or one of an
    /// extension (RENDER, XFIXES, DAMAGE, SYNC, MIT-SHM, RANDR); all share
    /// one id space
    pub(crate) fn resource_id_in_use(&self, id: u32) -> bool {
        id == 0
            || self.window_info.contains_key(&Window::new(id))
            || self.pixmaps.contains_key(&id)
            || self.gcs.contains_key(&GContext::new(id))
            || self.fonts.get(id).is_some()
            || self.cursors.contains_key(&id)
            || self.colormap_exists(id)
            || self.ext.id_in_use(id)
            || self.render.id_in_use(id)
    }

    /// Whether a client may create a resource with `id` (else BadIDChoice):
    /// it must lie in the client's resource-ID range and not be in use.
    /// Every create request (core and extensions) checks this.
    pub(crate) fn legal_new_id(&self, client: u32, id: u32) -> bool {
        id & !Server::RESOURCE_ID_MASK == Server::resource_id_base_for(client)
            && !self.resource_id_in_use(id)
    }

    /// Whether `id` names a colormap (the default one or a created one)
    pub(crate) fn colormap_exists(&self, id: u32) -> bool {
        id == DEFAULT_COLORMAP || self.resource_tracker.has_colormap(id)
    }

    /// Depth of a GC (that of the drawable it was created for)
    pub(crate) fn gc_depth(&self, gc: u32) -> Option<u8> {
        self.gc_depths.get(&GContext::new(gc)).copied()
    }

    fn atom_valid(&self, atom: u32) -> bool {
        atom != 0 && self.get_atom_name(Atom::new(atom)).is_some()
    }

    /// Depth of a drawable: 0 for InputOnly windows, None if it does not exist
    pub(crate) fn drawable_depth(&self, id: u32) -> Option<u8> {
        if let Some(info) = self.pixmap_info.get(&id) {
            return Some(info.depth);
        }
        let info = self.window_info.get(&Window::new(id))?;
        Some(if info.class == WindowClass::InputOnly {
            0
        } else {
            self.get_screen_info().root_depth
        })
    }
}

struct Ctx<'a> {
    s: &'a Server,
    client: u32,
    d: Body<'a>,
}

impl Ctx<'_> {
    fn window(&self, off: usize) -> Check {
        let id = self.d.u32(off);
        if self.s.window_exists(Window::new(id)) {
            Ok(())
        } else {
            reject(error_code::BAD_WINDOW, id)
        }
    }
    /// A window, or None (0)
    fn window_or_none(&self, off: usize) -> Check {
        if self.d.u32(off) == 0 {
            return Ok(());
        }
        self.window(off)
    }
    fn drawable(&self, off: usize) -> Check {
        let id = self.d.u32(off);
        if self.s.drawable_depth(id).is_some() {
            Ok(())
        } else {
            reject(BAD_DRAWABLE, id)
        }
    }
    /// A drawable that can be drawn to or read from (not an InputOnly window)
    fn drawable_io(&self, off: usize) -> Result<u8, Reject> {
        self.drawable(off)?;
        match self.s.drawable_depth(self.d.u32(off)) {
            Some(0) => Err(Reject {
                code: error_code::BAD_MATCH,
                value: 0,
            }),
            Some(depth) => Ok(depth),
            None => unreachable!("checked by drawable()"),
        }
    }
    fn gc(&self, off: usize) -> Check {
        let id = self.d.u32(off);
        if self.s.gcs.contains_key(&GContext::new(id)) {
            Ok(())
        } else {
            reject(BAD_GC, id)
        }
    }
    /// The GC at `off` must have been created for drawables of `depth`
    fn gc_matches(&self, off: usize, depth: u8) -> Check {
        match_if(self.s.gc_depth(self.d.u32(off)).is_some_and(|d| d != depth))
    }
    /// Drawable then GC of a graphics request: the drawable must be
    /// drawable and of the GC's depth
    fn draw(&self, drawable_off: usize, gc_off: usize) -> Result<u8, Reject> {
        self.drawable(drawable_off)?;
        self.gc(gc_off)?;
        let depth = self.drawable_io(drawable_off)?;
        self.gc_matches(gc_off, depth)?;
        Ok(depth)
    }
    fn pixmap(&self, off: usize) -> Check {
        let id = self.d.u32(off);
        if self.s.pixmaps.contains_key(&id) {
            Ok(())
        } else {
            reject(BAD_PIXMAP, id)
        }
    }
    fn font(&self, off: usize) -> Check {
        let id = self.d.u32(off);
        if self.s.font_exists(id) {
            Ok(())
        } else {
            reject(BAD_FONT, id)
        }
    }
    /// A font or a GC (whose font is used)
    fn fontable(&self, off: usize) -> Check {
        let id = self.d.u32(off);
        if self.s.font_exists(id) || self.s.gcs.contains_key(&GContext::new(id)) {
            Ok(())
        } else {
            reject(BAD_FONT, id)
        }
    }
    fn cursor_id(&self, id: u32) -> Check {
        if id == 0 || self.s.cursors.contains_key(&id) {
            Ok(())
        } else {
            reject(BAD_CURSOR, id)
        }
    }
    /// A cursor, or None (0)
    fn cursor_or_none(&self, off: usize) -> Check {
        self.cursor_id(self.d.u32(off))
    }
    fn cursor(&self, off: usize) -> Check {
        let id = self.d.u32(off);
        if id == 0 {
            return reject(BAD_CURSOR, 0);
        }
        self.cursor_id(id)
    }
    fn colormap(&self, off: usize) -> Check {
        let id = self.d.u32(off);
        if self.s.colormap_exists(id) {
            Ok(())
        } else {
            reject(BAD_COLOR, id)
        }
    }
    fn atom(&self, off: usize) -> Check {
        let id = self.d.u32(off);
        if self.s.atom_valid(id) {
            Ok(())
        } else {
            reject(BAD_ATOM, id)
        }
    }
    /// An atom, or None / AnyPropertyType (0)
    fn atom_or_none(&self, off: usize) -> Check {
        if self.d.u32(off) == 0 {
            return Ok(());
        }
        self.atom(off)
    }
    fn new_id(&self, off: usize) -> Check {
        let id = self.d.u32(off);
        if self.s.legal_new_id(self.client, id) {
            Ok(())
        } else {
            reject(BAD_ID_CHOICE, id)
        }
    }
    /// A value list of `mask` must be exactly the rest of the request
    fn value_list_len(&self, off: usize, mask: u32) -> Check {
        if self.d.0.len() != off + 4 * mask.count_ones() as usize {
            return reject(error_code::BAD_LENGTH, 0);
        }
        Ok(())
    }
    /// Window attributes (CreateWindow / ChangeWindowAttributes value list)
    fn window_attributes(&self, off: usize, mask: u32, input_only: bool) -> Check {
        value_if(mask & !0x7FFF != 0, mask)?;
        self.value_list_len(off, mask)?;
        // InputOnly windows only have win-gravity, override-redirect,
        // event-mask, do-not-propagate-mask and cursor
        match_if(input_only && mask & !0x5A20 != 0)?;
        let values = self.d.values(off);
        let mut values = values.iter();
        for bit in 0..15 {
            if mask & (1 << bit) == 0 {
                continue;
            }
            let v = *values.next().unwrap_or(&0);
            match bit {
                4 | 5 => value_if(v > 10, v)?, // bit-gravity, win-gravity
                6 => value_if(v > 2, v)?,      // backing-store
                9 | 10 => value_if(v > 1, v)?, // override-redirect, save-under
                11 => value_if(v & !EVENT_MASK_ALL != 0, v)?,
                12 => value_if(v & !DEVICE_EVENT_MASK != 0, v)?,
                13 if v != 0 && !self.s.colormap_exists(v) => return reject(BAD_COLOR, v),
                14 => self.cursor_id(v)?,
                _ => {}
            }
        }
        Ok(())
    }
    /// Depth of the pixmap `id` (BadPixmap if there is none)
    fn pixmap_depth(&self, id: u32) -> Result<u8, Reject> {
        match self.s.pixmap_info.get(&id) {
            Some(info) if self.s.pixmaps.contains_key(&id) => Ok(info.depth),
            _ => Err(Reject {
                code: BAD_PIXMAP,
                value: id,
            }),
        }
    }
    /// GC components (CreateGC / ChangeGC value list) of a GC of `depth`
    /// (None: unknown, the pixmap depths are not checked)
    fn gc_values(&self, off: usize, mask: u32, depth: Option<u8>) -> Check {
        value_if(mask & !0x7F_FFFF != 0, mask)?;
        self.value_list_len(off, mask)?;
        let values = self.d.values(off);
        let mut values = values.iter();
        for bit in 0..23 {
            if mask & (1 << bit) == 0 {
                continue;
            }
            let v = *values.next().unwrap_or(&0);
            let max = match bit {
                0 => 15,               // function
                5 => 2,                // line-style
                6 => 3,                // cap-style
                7 => 2,                // join-style
                8 => 3,                // fill-style
                9 | 15 | 16 | 22 => 1, // fill-rule, subwindow-mode, exposures, arc-mode
                21 => 255,             // dashes (non-zero CARD8)
                _ => u32::MAX,
            };
            value_if(v > max || (bit == 21 && v == 0), v)?;
            match bit {
                // tile: the GC's depth; stipple and clip-mask: bitmaps
                10 => {
                    let tile = self.pixmap_depth(v)?;
                    match_if(depth.is_some_and(|d| d != tile))?;
                }
                11 => match_if(self.pixmap_depth(v)? != 1)?,
                19 if v != 0 => match_if(self.pixmap_depth(v)? != 1)?,
                14 if !self.s.font_exists(v) => return reject(BAD_FONT, v),
                _ => {}
            }
        }
        Ok(())
    }
}

/// Validate the arguments of core request `opcode` (`detail` is the
/// header's second byte, `data` the request after the 4-byte header).
/// The request's minimum length has already been checked.
pub fn check_core_request(
    server: &Server,
    client: u32,
    opcode: u8,
    detail: u8,
    data: &[u8],
) -> Result<(), Reject> {
    let c = Ctx {
        s: server,
        client,
        d: Body(data),
    };
    let d = &c.d;
    match opcode {
        1 => {
            // CreateWindow: wid, parent, x, y, width, height, border-width,
            // class, visual, value-mask, value-list
            c.new_id(0)?;
            c.window(4)?;
            let class = d.u16(18);
            value_if(class > 2, class as u32)?;
            value_if(d.u16(12) == 0 || d.u16(14) == 0, 0)?;
            let parent_input_only = server
                .get_window_info(Window::new(d.u32(4)))
                .is_some_and(|p| p.class == WindowClass::InputOnly);
            let input_only = class == 2 || (class == 0 && parent_input_only);
            let screen = server.get_screen_info();
            if input_only {
                match_if(d.u16(16) != 0 || detail != 0)?;
            } else {
                match_if(parent_input_only)?;
                match_if(detail != 0 && detail != screen.root_depth)?;
            }
            let visual = d.u32(20);
            match_if(visual != 0 && visual != screen.root_visual.get())?;
            c.window_attributes(28, d.u32(24), input_only)
        }
        2 => {
            // ChangeWindowAttributes: window, value-mask, value-list
            c.window(0)?;
            let input_only = server
                .get_window_info(Window::new(d.u32(0)))
                .is_some_and(|w| w.class == WindowClass::InputOnly);
            c.window_attributes(8, d.u32(4), input_only)
        }
        // window
        3..=5 | 8..=11 | 15 | 21 | 38 | 39 | 83 => c.window(0),
        6 => {
            // ChangeSaveSet: mode, window (not one of the client's own)
            value_if(detail > 1, detail as u32)?;
            c.window(0)?;
            match_if(server.window_owner(Window::new(d.u32(0))) == client)
        }
        7 => {
            // ReparentWindow: window, parent
            c.window(0)?;
            c.window(4)
        }
        12 => {
            // ConfigureWindow: window, value-mask, value-list
            c.window(0)?;
            let mask = d.u16(4) as u32;
            value_if(mask & !0x7F != 0, mask)?;
            c.value_list_len(8, mask)?;
            let values = d.values(8);
            let mut values = values.iter();
            for bit in 0..7 {
                if mask & (1 << bit) == 0 {
                    continue;
                }
                let v = *values.next().unwrap_or(&0);
                match bit {
                    5 if !server.window_exists(Window::new(v)) => {
                        return reject(error_code::BAD_WINDOW, v)
                    }
                    6 => value_if(v > 4, v)?,
                    _ => {}
                }
            }
            Ok(())
        }
        13 => {
            // CirculateWindow: direction, window
            value_if(detail > 1, detail as u32)?;
            c.window(0)
        }
        14 => c.drawable(0), // GetGeometry
        16 => {
            // InternAtom: only-if-exists, name
            value_if(detail > 1, detail as u32)?;
            if data.len() < 4 + d.u16(0) as usize {
                return reject(error_code::BAD_LENGTH, 0);
            }
            Ok(())
        }
        17 | 23 => c.atom(0), // GetAtomName, GetSelectionOwner
        18 => {
            // ChangeProperty: mode, window, property, type, format, data
            value_if(detail > 2, detail as u32)?;
            let format = d.u8(12);
            value_if(!matches!(format, 8 | 16 | 32), format as u32)?;
            let bytes = d.u32(16) as u64 * (format as u64 / 8);
            if (data.len() as u64) < 20 + bytes {
                return reject(error_code::BAD_LENGTH, 0);
            }
            c.window(0)?;
            c.atom(4)?;
            c.atom(8)
        }
        19 => {
            // DeleteProperty: window, property
            c.window(0)?;
            c.atom(4)
        }
        20 => {
            // GetProperty: delete, window, property, type
            value_if(detail > 1, detail as u32)?;
            c.window(0)?;
            c.atom(4)?;
            c.atom_or_none(8)
        }
        22 => {
            // SetSelectionOwner: owner, selection
            c.window_or_none(0)?;
            c.atom(4)
        }
        24 => {
            // ConvertSelection: requestor, selection, target, property
            c.window(0)?;
            c.atom(4)?;
            c.atom(8)?;
            c.atom_or_none(12)
        }
        25 => {
            // SendEvent: propagate, destination (PointerWindow / InputFocus)
            value_if(detail > 1, detail as u32)?;
            if d.u32(0) > 1 {
                c.window(0)?;
            }
            value_if(d.u32(4) & !EVENT_MASK_ALL != 0, d.u32(4))
        }
        26 | 28 => {
            // GrabPointer / GrabButton: owner-events, grab-window,
            // event-mask, pointer-mode, keyboard-mode, confine-to, cursor
            value_if(detail > 1, detail as u32)?;
            c.window(0)?;
            let mask = d.u16(4) as u32;
            value_if(mask & !POINTER_EVENT_MASK != 0, mask)?;
            value_if(d.u8(6) > 1, d.u8(6) as u32)?;
            value_if(d.u8(7) > 1, d.u8(7) as u32)?;
            c.window_or_none(8)?;
            c.cursor_or_none(12)?;
            if opcode == 28 {
                let modifiers = d.u16(18);
                value_if(modifiers & !KEY_MASK != 0, modifiers as u32)?;
            }
            Ok(())
        }
        29 | 34 => {
            // UngrabButton / UngrabKey: grab-window, modifiers
            c.window(0)?;
            let modifiers = d.u16(4);
            value_if(modifiers & !KEY_MASK != 0, modifiers as u32)
        }
        30 => {
            // ChangeActivePointerGrab: cursor, time, event-mask
            c.cursor_or_none(0)?;
            let mask = d.u16(8) as u32;
            value_if(mask & !POINTER_EVENT_MASK != 0, mask)
        }
        31 => {
            // GrabKeyboard: owner-events, grab-window, time, modes
            value_if(detail > 1, detail as u32)?;
            c.window(0)?;
            value_if(d.u8(8) > 1, d.u8(8) as u32)?;
            value_if(d.u8(9) > 1, d.u8(9) as u32)
        }
        33 => {
            // GrabKey: owner-events, grab-window, modifiers, key, modes
            value_if(detail > 1, detail as u32)?;
            c.window(0)?;
            let modifiers = d.u16(4);
            value_if(modifiers & !KEY_MASK != 0, modifiers as u32)?;
            let key = d.u8(6);
            let layout = server.keyboard_layout();
            value_if(
                key != 0 && (key < layout.min_keycode() || key > layout.max_keycode()),
                key as u32,
            )?;
            value_if(d.u8(7) > 1, d.u8(7) as u32)?;
            value_if(d.u8(8) > 1, d.u8(8) as u32)
        }
        40 => {
            // TranslateCoordinates: src-window, dst-window
            c.window(0)?;
            c.window(4)
        }
        41 => {
            // WarpPointer: src-window (or None), dst-window (or None)
            c.window_or_none(0)?;
            c.window_or_none(4)
        }
        42 => {
            // SetInputFocus: revert-to, focus (None / PointerRoot / window)
            value_if(detail > 2, detail as u32)?;
            if d.u32(0) > 1 {
                c.window(0)?;
            }
            Ok(())
        }
        45 => {
            // OpenFont: fid, name
            c.new_id(0)?;
            if data.len() < 8 + d.u16(4) as usize {
                return reject(error_code::BAD_LENGTH, 0);
            }
            Ok(())
        }
        46 => c.font(0),          // CloseFont
        47 | 48 => c.fontable(0), // QueryFont, QueryTextExtents
        53 => {
            // CreatePixmap: depth, pid, drawable, width, height
            c.new_id(0)?;
            c.drawable(4)?;
            value_if(d.u16(8) == 0 || d.u16(10) == 0, 0)?;
            let root_depth = server.get_screen_info().root_depth;
            value_if(
                !PIXMAP_DEPTHS.contains(&detail) && detail != root_depth,
                detail as u32,
            )
        }
        54 => c.pixmap(0), // FreePixmap
        55 => {
            // CreateGC: cid, drawable (not InputOnly), value-mask,
            // value-list. The GC gets the drawable's depth.
            c.new_id(0)?;
            let depth = c.drawable_io(4)?;
            c.gc_values(12, d.u32(8), Some(depth))
        }
        56 => {
            // ChangeGC: gc, value-mask, value-list
            c.gc(0)?;
            c.gc_values(8, d.u32(4), server.gc_depth(d.u32(0)))
        }
        57 => {
            // CopyGC: src-gc, dst-gc (of the same depth), value-mask
            c.gc(0)?;
            c.gc(4)?;
            if let Some(depth) = server.gc_depth(d.u32(4)) {
                c.gc_matches(0, depth)?;
            }
            value_if(d.u32(8) & !0x7F_FFFF != 0, d.u32(8))
        }
        58 => {
            // SetDashes: gc, dash-offset, dashes (non-empty, no zero)
            c.gc(0)?;
            let n = d.u16(6) as usize;
            let Some(dashes) = data.get(8..8 + n) else {
                return reject(error_code::BAD_LENGTH, 0);
            };
            value_if(n == 0, 0)?;
            value_if(dashes.contains(&0), 0)
        }
        59 => {
            // SetClipRectangles: ordering, gc
            value_if(detail > 3, detail as u32)?;
            c.gc(0)
        }
        60 => c.gc(0), // FreeGC
        61 => {
            // ClearArea: exposures, window (not InputOnly)
            value_if(detail > 1, detail as u32)?;
            c.window(0)?;
            c.drawable_io(0).map(|_| ())
        }
        62 | 63 => {
            // CopyArea / CopyPlane: src, dst, gc (same depths for CopyArea)
            c.drawable(0)?;
            c.drawable(4)?;
            c.gc(8)?;
            let src = c.drawable_io(0)?;
            let dst = c.drawable_io(4)?;
            c.gc_matches(8, dst)?;
            if opcode == 62 {
                match_if(src != dst)?;
            } else {
                let plane = d.u32(24);
                value_if(
                    plane.count_ones() != 1 || (src < 32 && plane >= 1u32 << src),
                    plane,
                )?;
            }
            Ok(())
        }
        64 | 65 => {
            // PolyPoint / PolyLine: coordinate-mode, drawable, gc
            value_if(detail > 1, detail as u32)?;
            c.draw(0, 4).map(|_| ())
        }
        66..=68 | 70 | 71 => c.draw(0, 4).map(|_| ()),
        69 => {
            // FillPoly: drawable, gc, shape, coordinate-mode
            c.draw(0, 4)?;
            value_if(d.u8(8) > 2, d.u8(8) as u32)?;
            value_if(d.u8(9) > 1, d.u8(9) as u32)
        }
        72 => {
            // PutImage: format, drawable, gc, width, height, dst-x, dst-y,
            // left-pad, depth, data (exactly the image size)
            let depth = c.draw(0, 4)?;
            put_image_length(d, detail, depth)
        }
        73 => {
            // GetImage: format, drawable, x, y, width, height
            value_if(detail != 1 && detail != 2, detail as u32)?;
            c.drawable(0)?;
            c.drawable_io(0)?;
            get_image_bounds(server, d)
        }
        74..=77 => c.draw(0, 4).map(|_| ()), // PolyText, ImageText
        78 => {
            // CreateColormap: alloc, mid, window, visual
            value_if(detail > 1, detail as u32)?;
            c.new_id(0)?;
            c.window(4)?;
            match_if(d.u32(8) != server.get_screen_info().root_visual.get())?;
            // TrueColor is a static class: AllocAll is not possible
            match_if(detail != 0)
        }
        79 | 81 | 82 | 84 | 85 | 88 | 92 => c.colormap(0),
        80 => {
            // CopyColormapAndFree: mid, src-cmap
            c.new_id(0)?;
            c.colormap(4)
        }
        86 | 87 => {
            // AllocColorCells / AllocColorPlanes: contiguous, cmap, colors
            value_if(detail > 1, detail as u32)?;
            c.colormap(0)?;
            value_if(d.u16(4) == 0, 0)
        }
        89 | 90 => {
            // StoreColors / StoreNamedColor: the cells of a TrueColor
            // colormap are read-only
            c.colormap(0)?;
            if opcode == 90 {
                if data.len() < 12 + d.u16(8) as usize {
                    return reject(error_code::BAD_LENGTH, 0);
                }
                let name = String::from_utf8_lossy(&data[12..12 + d.u16(8) as usize]);
                if crate::protocol::rgb::lookup(&name).is_none() {
                    return reject(error_code::BAD_NAME, 0);
                }
            } else if data.len() <= 4 {
                return Ok(());
            }
            reject(error_code::BAD_ACCESS, 0)
        }
        91 => {
            // QueryColors: cmap, pixels (within the 24-bit TrueColor range)
            c.colormap(0)?;
            let depth = server.get_screen_info().root_depth;
            let limit = if depth >= 32 {
                u32::MAX
            } else {
                (1 << depth) - 1
            };
            match d.values(4).into_iter().find(|&p| p > limit) {
                Some(p) => reject(error_code::BAD_VALUE, p),
                None => Ok(()),
            }
        }
        93 => {
            // CreateCursor: cid, source, mask, colours, x, y
            c.new_id(0)?;
            c.pixmap(4)?;
            if d.u32(8) != 0 {
                c.pixmap(8)?;
            }
            let src = server.pixmap_info.get(&d.u32(4));
            match_if(src.is_none_or(|p| p.depth != 1))?;
            if let (Some(src), Some(mask)) = (src, server.pixmap_info.get(&d.u32(8))) {
                match_if(mask.depth != 1 || mask.width != src.width || mask.height != src.height)?;
            }
            let src = src.expect("checked above");
            match_if(d.u16(24) > src.width || d.u16(26) > src.height)
        }
        94 => {
            // CreateGlyphCursor: cid, source-font, mask-font
            c.new_id(0)?;
            c.font(4)?;
            if d.u32(8) != 0 {
                c.font(8)?;
            }
            Ok(())
        }
        95 | 96 => c.cursor(0), // FreeCursor, RecolorCursor
        97 => {
            // QueryBestSize: class, drawable (InputOnly only for Cursor)
            value_if(detail > 2, detail as u32)?;
            c.drawable(0)?;
            match_if(detail != 0 && server.drawable_depth(d.u32(0)) == Some(0))
        }
        98 => {
            // QueryExtension: name
            if data.len() < 4 + d.u16(0) as usize {
                return reject(error_code::BAD_LENGTH, 0);
            }
            Ok(())
        }
        102 => keyboard_control(server, d),
        104 => {
            // Bell: percent in -100..100
            let percent = detail as i8;
            value_if(!(-100..=100).contains(&percent), percent as u8 as u32)
        }
        105 => {
            // ChangePointerControl: numerator, denominator, threshold,
            // do-acceleration, do-threshold
            let (num, den, threshold) = (d.i16(0), d.i16(2), d.i16(4));
            let (do_accel, do_threshold) = (d.u8(6), d.u8(7));
            value_if(do_accel > 1, do_accel as u32)?;
            value_if(do_threshold > 1, do_threshold as u32)?;
            if do_accel == 1 {
                value_if(num < -1, num as u16 as u32)?;
                value_if(den == 0 || den < -1, den as u16 as u32)?;
            }
            if do_threshold == 1 {
                value_if(threshold < -1, threshold as u16 as u32)?;
            }
            Ok(())
        }
        107 => {
            // SetScreenSaver: timeout, interval, prefer-blanking,
            // allow-exposures
            let (timeout, interval) = (d.i16(0), d.i16(2));
            value_if(timeout < -1, timeout as u16 as u32)?;
            value_if(interval < -1, interval as u16 as u32)?;
            value_if(d.u8(4) > 2, d.u8(4) as u32)?;
            value_if(d.u8(5) > 2, d.u8(5) as u32)
        }
        109 => {
            // ChangeHosts: mode
            value_if(detail > 1, detail as u32)
        }
        111 | 115 => value_if(detail > 1, detail as u32), // SetAccessControl, ForceScreenSaver
        114 => {
            // RotateProperties: window, properties (valid, no duplicates)
            c.window(0)?;
            let n = d.u16(4) as usize;
            if data.len() < 8 + 4 * n {
                return reject(error_code::BAD_LENGTH, 0);
            }
            let atoms = &d.values(8)[..n];
            for (i, &atom) in atoms.iter().enumerate() {
                if !server.atom_valid(atom) {
                    return reject(BAD_ATOM, atom);
                }
                match_if(atoms[..i].contains(&atom))?;
            }
            Ok(())
        }
        116 => {
            // SetPointerMapping: one entry per button, no duplicate buttons
            value_if(detail != POINTER_BUTTONS, detail as u32)?;
            let Some(map) = data.get(..detail as usize) else {
                return reject(error_code::BAD_LENGTH, 0);
            };
            for (i, &b) in map.iter().enumerate() {
                value_if(b != 0 && map[..i].contains(&b), b as u32)?;
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

/// Checks the X.Org server makes before the new id of an extension
/// request: given the request's first word, whether they pass (if not, the
/// extension reports the error)
type Precheck = fn(&Server, u32) -> bool;

/// Where extension request `major`/`minor` carries the id of a resource it
/// creates: (offset of the new id, checks made before the id's)
fn extension_new_id(major: u8, minor: u8) -> Option<(usize, Option<Precheck>)> {
    use crate::server::extensions::*;
    let at = |off: usize| Some((off, None));
    let drawable_exists: Precheck = |s, id| s.drawable_depth(id).is_some();
    let window_viewable: Precheck = |s, id| s.is_viewable(Window::new(id));
    match (major, minor) {
        // MIT-SHM Attach, CreatePixmap, AttachFd, CreateSegment
        (SHM_MAJOR, 1 | 5 | 6 | 7) => at(0),
        // SYNC CreateCounter, CreateAlarm; CreateFence (after its drawable)
        (SYNC_MAJOR, 2 | 8) => at(0),
        (SYNC_MAJOR, 14) => Some((4, Some(drawable_exists))),
        // XFIXES CreateRegion*, CreatePointerBarrier
        (XFIXES_MAJOR, 5..=9 | 31) => at(0),
        // RENDER CreatePicture, CreateGlyphSet, ReferenceGlyphSet,
        // CreateCursor, CreateAnimCursor, Create*Gradient / SolidFill
        (RENDER_MAJOR, 4 | 17 | 18 | 27 | 31 | 33..=36) => at(0),
        // RANDR CreateLease
        (RANDR_MAJOR, 45) => at(4),
        // COMPOSITE CreateRegionFromBorderClip; NameWindowPixmap (after
        // its window, which must be viewable)
        (COMPOSITE_MAJOR, 5) => at(0),
        (COMPOSITE_MAJOR, 6) => Some((4, Some(window_viewable))),
        // DAMAGE Create
        (DAMAGE_MAJOR, 1) => at(0),
        _ => None,
    }
}

/// Validate the id of the resource an extension request creates: it must
/// lie in the client's range and not name any resource, of the core
/// protocol or of any extension (BadIDChoice). Requests too short for
/// their fixed part are left to the extension (BadLength comes first).
pub fn check_extension_request(
    server: &Server,
    client: u32,
    major: u8,
    minor: u8,
    data: &[u8],
) -> Result<(), Reject> {
    let Some((id_off, precheck)) = extension_new_id(major, minor) else {
        return Ok(());
    };
    let min_len = crate::server::extensions::request_min_len(major, minor).unwrap_or(0);
    if data.len() < min_len.max(id_off + 4) {
        return Ok(());
    }
    let d = Body(data);
    if precheck.is_some_and(|passes| !passes(server, d.u32(0))) {
        return Ok(());
    }
    let c = Ctx {
        s: server,
        client,
        d,
    };
    c.new_id(id_off)
}

/// Whether graphics request `opcode` reads or draws a window that has no
/// backend surface (the root window), so there is nothing to do
pub fn draws_on_unbacked_window(server: &Server, opcode: u8, data: &[u8]) -> bool {
    let d = Body(data);
    let drawables: &[usize] = match opcode {
        62 | 63 => &[0, 4],
        64..=72 | 74..=77 => &[0],
        _ => return false,
    };
    drawables.iter().any(|&off| {
        let window = Window::new(d.u32(off));
        server.window_info.contains_key(&window) && !server.windows.contains_key(&window)
    })
}

/// Bits per pixel of ZPixmap images of `depth` (the pixmap formats
/// announced in the connection setup; scanlines are padded to 32 bits)
pub fn bits_per_pixel(depth: u8) -> u8 {
    match depth {
        1 => 1,
        2..=8 => 8,
        9..=16 => 16,
        _ => 32,
    }
}

/// The pixmap formats announced in the connection setup: (depth,
/// bits-per-pixel), one per depth pixmaps can have
pub fn pixmap_formats(root_depth: u8) -> Vec<(u8, u8)> {
    let mut depths = PIXMAP_DEPTHS.to_vec();
    if !depths.contains(&root_depth) {
        depths.push(root_depth);
        depths.sort_unstable();
    }
    depths.into_iter().map(|d| (d, bits_per_pixel(d))).collect()
}

/// PutImage of `format` on a drawable of `depth`: the depth and left-pad
/// must suit the format, and the data must be exactly the image, as the
/// X.Org server checks
fn put_image_length(d: &Body, format: u8, depth: u8) -> Check {
    let (width, height) = (d.u16(8) as u64, d.u16(10) as u64);
    let (left_pad, image_depth) = (d.u8(16), d.u8(17));
    let bitmap_row = |w: u64| w.div_ceil(32) * 4;
    let row = match format {
        0 => {
            match_if(image_depth != 1 || left_pad >= 32)?;
            bitmap_row(width + left_pad as u64)
        }
        1 => {
            match_if(image_depth != depth || left_pad >= 32)?;
            bitmap_row(width + left_pad as u64) * image_depth as u64
        }
        2 => {
            match_if(image_depth != depth || left_pad != 0)?;
            bitmap_row(width * bits_per_pixel(image_depth) as u64)
        }
        _ => return reject(error_code::BAD_VALUE, format as u32),
    };
    if height != 0 && row >= i32::MAX as u64 / height {
        return reject(error_code::BAD_LENGTH, 0);
    }
    if d.0.len() as u64 != 20 + (row * height).next_multiple_of(4) {
        return reject(error_code::BAD_LENGTH, 0);
    }
    Ok(())
}

/// GetImage: the rectangle must lie inside a pixmap, or inside a viewable
/// window (including its border)
fn get_image_bounds(server: &Server, d: &Body) -> Check {
    let id = d.u32(0);
    let (x, y) = (d.i16(4) as i32, d.i16(6) as i32);
    let (w, h) = (d.u16(8) as i32, d.u16(10) as i32);
    if let Some(p) = server.pixmap_info.get(&id) {
        return match_if(x < 0 || y < 0 || x + w > p.width as i32 || y + h > p.height as i32);
    }
    let window = Window::new(id);
    let Some(info) = server.get_window_info(window) else {
        return Ok(());
    };
    let bw = info.border_width as i32;
    match_if(
        !server.is_viewable(window)
            || x < -bw
            || y < -bw
            || x + w > info.width as i32 + bw
            || y + h > info.height as i32 + bw,
    )
}

/// ChangeKeyboardControl value list
fn keyboard_control(server: &Server, d: &Body) -> Check {
    let mask = d.u32(0);
    value_if(mask & !0xFF != 0, mask)?;
    if d.0.len() != 4 + 4 * mask.count_ones() as usize {
        return reject(error_code::BAD_LENGTH, 0);
    }
    let values = d.values(4);
    let mut values = values.iter();
    let mut led = false;
    let mut key = false;
    let layout = server.keyboard_layout();
    for bit in 0..8 {
        if mask & (1 << bit) == 0 {
            continue;
        }
        let v = *values.next().unwrap_or(&0);
        let signed = v as i32;
        match bit {
            0 | 1 => value_if(!(-1..=100).contains(&signed), v)?, // percents
            2 | 3 => value_if(signed < -1, v)?,                   // pitch, duration
            4 => {
                value_if(!(1..=32).contains(&v), v)?;
                led = true;
            }
            5 => value_if(v > 1, v)?,
            6 => {
                value_if(
                    v > 255 || (v as u8) < layout.min_keycode() || (v as u8) > layout.max_keycode(),
                    v,
                )?;
                key = true;
            }
            _ => value_if(v > 2, v)?, // auto-repeat-mode
        }
    }
    // led needs led-mode, key needs auto-repeat-mode
    match_if(led && mask & 0x20 == 0)?;
    match_if(key && mask & 0x80 == 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn body_accessors_tolerate_short_data() {
        let d = Body(&[1, 2, 3]);
        assert_eq!(d.u16(0), 0x0201);
        assert_eq!(d.u32(0), 0x0003_0201);
        assert_eq!(d.u32(8), 0);
        assert!(d.values(1).is_empty());
    }
}
