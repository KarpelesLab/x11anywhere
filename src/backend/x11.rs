//! X11 Backend - Passthrough to a real X11 server
//!
//! This backend connects to a real X11 server and forwards all protocol messages.
//! It can be used for:
//! - Nested X11 server (like Xephyr)
//! - Protocol debugging and logging
//! - Testing the protocol implementation

use super::*;
use crate::protocol::*;
use std::collections::HashMap;
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

#[path = "x11_clipboard.rs"]
mod clipboard;

pub struct X11Backend {
    display: String,
    connection: Option<UnixStream>,
    setup_info: Option<SetupSuccess>,
    byte_order: ByteOrder,

    // Resource ID mapping (our IDs -> real server IDs)
    window_map: Arc<Mutex<HashMap<usize, u32>>>,
    pixmap_map: Arc<Mutex<HashMap<usize, u32>>>,
    gc_map: Arc<Mutex<HashMap<usize, u32>>>,
    cursor_map: Arc<Mutex<HashMap<usize, u32>>>,

    // Recycled XIDs of freed temporary GCs
    free_gc_ids: Vec<u32>,

    // For generating our own resource IDs
    next_resource_id: usize,
    next_gc_id: usize,
    next_cursor_id: usize,
    resource_id_base: u32,
    resource_id_mask: u32,

    // Default font for text rendering
    default_font_id: Option<u32>,

    // Cursor font for creating standard cursors
    cursor_font_id: Option<u32>,

    // Client font XID -> upstream font XID, for fonts opened via OpenFont
    fonts: HashMap<u32, u32>,
    // Upstream fonts by lower-cased name: (upstream XID, number of client
    // fonts using it). Several client fonts with the same name share one.
    upstream_fonts: HashMap<String, (u32, usize)>,
    // Names of upstream atoms seen in font properties
    upstream_atom_names: HashMap<u32, String>,

    // Events read from the connection while waiting for a reply; delivered
    // by the next poll_events / wait_for_event
    pending_events: std::collections::VecDeque<[u8; 32]>,
    /// Sequence number of the last request sent upstream, to match replies
    /// and errors to their request
    last_sequence: u16,

    // XFIXES major opcode upstream: None = not queried yet, Some(None) =
    // unavailable (an invisible cursor is used to hide the pointer instead)
    xfixes_opcode: Option<Option<u8>>,
    // SHAPE major opcode upstream: None = not queried yet, Some(None) =
    // unavailable (windows are left unshaped)
    shape_opcode: Option<Option<u8>>,
    // Pointer hidden via set_cursor_visible(false)
    cursor_hidden: bool,
    // Upstream invisible cursor XID (fallback when XFIXES is unavailable)
    invisible_cursor: Option<u32>,
    // Upstream cursor XID set on each window (0 = None), to restore them
    // after the invisible-cursor fallback
    window_cursors: HashMap<usize, u32>,
    // Upstream CLIPBOARD/PRIMARY bridge (see x11_clipboard.rs)
    clipboard: clipboard::X11Clipboard,
    // Show the root window contents in an upstream desktop window
    // (`-show-root`)
    show_root: bool,
    // That window: (upstream XID, background pixmap XID, width, height)
    root_mirror: Option<(u32, u32, u16, u16)>,

    debug: bool,
}

/// Build a CreateWindow request (opcode 1) for the root mirror: an
/// InputOutput child of `parent` covering the screen, with `pixmap` as
/// background, no border, selecting the input events delivered to the X
/// root window (reported as `BackendWindow::ROOT`)
fn root_mirror_request(
    wid: u32,
    parent: u32,
    visual: u32,
    pixmap: u32,
    width: u16,
    height: u16,
) -> Vec<u8> {
    let mut req = vec![1, 24];
    req.extend_from_slice(&10u16.to_le_bytes());
    req.extend_from_slice(&wid.to_le_bytes());
    req.extend_from_slice(&parent.to_le_bytes());
    req.extend_from_slice(&[0; 4]); // x, y
    req.extend_from_slice(&width.max(1).to_le_bytes());
    req.extend_from_slice(&height.max(1).to_le_bytes());
    req.extend_from_slice(&0u16.to_le_bytes()); // border width
    req.extend_from_slice(&1u16.to_le_bytes()); // InputOutput
    req.extend_from_slice(&visual.to_le_bytes());
    req.extend_from_slice(&0x801u32.to_le_bytes()); // CWBackPixmap | CWEventMask
    req.extend_from_slice(&pixmap.to_le_bytes());
    req.extend_from_slice(&ROOT_MIRROR_EVENTS.to_le_bytes());
    req
}

/// Events selected on the root mirror: KeyPress, KeyRelease, ButtonPress,
/// ButtonRelease, EnterWindow, LeaveWindow, PointerMotion
const ROOT_MIRROR_EVENTS: u32 = 0x1 | 0x2 | 0x4 | 0x8 | 0x10 | 0x20 | 0x40;

/// Build a ChangeProperty request (opcode 18) replacing a property with
/// 32-bit values
fn change_property32_request(window: u32, property: u32, type_: u32, values: &[u32]) -> Vec<u8> {
    let mut req = vec![18, 0];
    req.extend_from_slice(&((6 + values.len()) as u16).to_le_bytes());
    req.extend_from_slice(&window.to_le_bytes());
    req.extend_from_slice(&property.to_le_bytes());
    req.extend_from_slice(&type_.to_le_bytes());
    req.extend_from_slice(&[32, 0, 0, 0]);
    req.extend_from_slice(&(values.len() as u32).to_le_bytes());
    for v in values {
        req.extend_from_slice(&v.to_le_bytes());
    }
    req
}

/// Build an InternAtom request (opcode 16)
fn intern_atom_request(name: &str, only_if_exists: bool) -> Vec<u8> {
    let mut req = vec![16, only_if_exists as u8];
    req.extend_from_slice(&((2 + name.len().div_ceil(4)) as u16).to_le_bytes());
    req.extend_from_slice(&(name.len() as u16).to_le_bytes());
    req.extend_from_slice(&[0; 2]);
    req.extend_from_slice(name.as_bytes());
    while req.len() % 4 != 0 {
        req.push(0);
    }
    req
}

/// Build a ConfigureWindow request (opcode 12) setting the stack mode
/// (0 = Above, 1 = Below)
fn stack_mode_request(window: u32, mode: u32) -> Vec<u8> {
    let mut req = vec![12, 0];
    req.extend_from_slice(&4u16.to_le_bytes());
    req.extend_from_slice(&window.to_le_bytes());
    req.extend_from_slice(&0x0040u16.to_le_bytes());
    req.extend_from_slice(&[0u8; 2]);
    req.extend_from_slice(&mode.to_le_bytes());
    req
}

/// Build a ReparentWindow request (opcode 7)
fn reparent_window_request(window: u32, parent: u32, x: i16, y: i16) -> Vec<u8> {
    let mut req = vec![7, 0];
    req.extend_from_slice(&4u16.to_le_bytes());
    req.extend_from_slice(&window.to_le_bytes());
    req.extend_from_slice(&parent.to_le_bytes());
    req.extend_from_slice(&x.to_le_bytes());
    req.extend_from_slice(&y.to_le_bytes());
    req
}

/// Build a ConfigureWindow request (opcode 12) for the geometry fields of
/// `config` (stacking is sent by raise_window / lower_window)
fn configure_window_request(window: u32, config: &WindowConfig) -> Vec<u8> {
    let mut mask = 0u16;
    let mut values = Vec::new();
    let fields = [
        (0x01, config.x.map(|v| v as i32 as u32)),
        (0x02, config.y.map(|v| v as i32 as u32)),
        (0x04, config.width.filter(|&v| v > 0).map(|v| v as u32)),
        (0x08, config.height.filter(|&v| v > 0).map(|v| v as u32)),
        (0x10, config.border_width.map(|v| v as u32)),
    ];
    for (bit, value) in fields {
        if let Some(v) = value {
            mask |= bit;
            values.extend_from_slice(&v.to_le_bytes());
        }
    }
    let mut req = vec![12, 0];
    req.extend_from_slice(&((3 + values.len() / 4) as u16).to_le_bytes());
    req.extend_from_slice(&window.to_le_bytes());
    req.extend_from_slice(&mask.to_le_bytes());
    req.extend_from_slice(&[0u8; 2]);
    req.extend_from_slice(&values);
    req
}

/// Build a ConfigureWindow request (opcode 12) setting only the border width
fn border_width_request(window: u32, width: u16) -> Vec<u8> {
    let mut req = vec![12, 0];
    req.extend_from_slice(&4u16.to_le_bytes());
    req.extend_from_slice(&window.to_le_bytes());
    req.extend_from_slice(&0x0010u16.to_le_bytes()); // border-width
    req.extend_from_slice(&[0u8; 2]);
    req.extend_from_slice(&(width as u32).to_le_bytes());
    req
}

/// Build a ChangeWindowAttributes request (opcode 2) with a single value
fn change_window_attribute_request(window: u32, mask: u32, value: u32) -> Vec<u8> {
    let mut req = vec![2, 0];
    req.extend_from_slice(&4u16.to_le_bytes());
    req.extend_from_slice(&window.to_le_bytes());
    req.extend_from_slice(&mask.to_le_bytes());
    req.extend_from_slice(&value.to_le_bytes());
    req
}

/// Build a WarpPointer request (opcode 41) moving the pointer to (x, y)
/// of `dst` from anywhere
fn warp_pointer_request(dst: u32, x: i16, y: i16) -> Vec<u8> {
    let mut req = vec![41, 0];
    req.extend_from_slice(&6u16.to_le_bytes());
    req.extend_from_slice(&0u32.to_le_bytes()); // src-window None
    req.extend_from_slice(&dst.to_le_bytes());
    req.extend_from_slice(&[0; 8]); // src rectangle (unused)
    req.extend_from_slice(&x.to_le_bytes());
    req.extend_from_slice(&y.to_le_bytes());
    req
}

/// Build a ClearArea request (opcode 61) without exposures
fn clear_area_request(window: u32, x: i16, y: i16, width: u16, height: u16) -> Vec<u8> {
    let mut req = vec![61, 0];
    req.extend_from_slice(&4u16.to_le_bytes());
    req.extend_from_slice(&window.to_le_bytes());
    req.extend_from_slice(&x.to_le_bytes());
    req.extend_from_slice(&y.to_le_bytes());
    req.extend_from_slice(&width.to_le_bytes());
    req.extend_from_slice(&height.to_le_bytes());
    req
}

/// Build a CopyPlane request (opcode 63)
#[allow(clippy::too_many_arguments)]
fn copy_plane_request(
    src: u32,
    dst: u32,
    gc: u32,
    src_x: i16,
    src_y: i16,
    dst_x: i16,
    dst_y: i16,
    width: u16,
    height: u16,
    plane: u32,
) -> Vec<u8> {
    let mut req = vec![63, 0];
    req.extend_from_slice(&8u16.to_le_bytes());
    for v in [src, dst, gc] {
        req.extend_from_slice(&v.to_le_bytes());
    }
    for v in [src_x, src_y, dst_x, dst_y] {
        req.extend_from_slice(&v.to_le_bytes());
    }
    req.extend_from_slice(&width.to_le_bytes());
    req.extend_from_slice(&height.to_le_bytes());
    req.extend_from_slice(&plane.to_le_bytes());
    req
}

/// Build a QueryExtension request (opcode 98)
fn query_extension_request(name: &str) -> Vec<u8> {
    let bytes = name.as_bytes();
    let pad = (4 - bytes.len() % 4) % 4;
    let mut req = vec![98, 0];
    req.extend_from_slice(&((2 + (bytes.len() + pad) / 4) as u16).to_le_bytes());
    req.extend_from_slice(&(bytes.len() as u16).to_le_bytes());
    req.extend_from_slice(&[0u8; 2]);
    req.extend_from_slice(bytes);
    req.extend(std::iter::repeat_n(0u8, pad));
    req
}

/// Build an XFIXES request with a single 32-bit argument: QueryVersion
/// (minor 0, argument = client major version, minor version 0) or
/// HideCursor (29) / ShowCursor (30) (argument = window)
fn xfixes_request(major: u8, minor: u8, arg: u32) -> Vec<u8> {
    let mut req = vec![major, minor];
    if minor == 0 {
        req.extend_from_slice(&3u16.to_le_bytes());
        req.extend_from_slice(&arg.to_le_bytes());
        req.extend_from_slice(&0u32.to_le_bytes());
    } else {
        req.extend_from_slice(&2u16.to_le_bytes());
        req.extend_from_slice(&arg.to_le_bytes());
    }
    req
}

/// Build the upstream SHAPE requests that set the `kind` shape of a window:
/// ShapeRectangles (op Set, then Union for rectangles beyond the first
/// batch, keeping requests well below the maximum request length), or
/// ShapeMask with pixmap None to remove the shape.
fn shape_requests(major: u8, kind: ShapeKind, window: u32, rects: Option<&[Rectangle]>) -> Vec<u8> {
    const BATCH: usize = 8000;
    let kind = match kind {
        ShapeKind::Bounding => 0u8,
        ShapeKind::Clip => 1,
        ShapeKind::Input => 2,
    };
    let mut req = Vec::new();
    let Some(rects) = rects else {
        // ShapeMask: op Set, kind, window, offset (0, 0), pixmap None
        req.extend_from_slice(&[major, 2]);
        req.extend_from_slice(&5u16.to_le_bytes());
        req.extend_from_slice(&[0, kind, 0, 0]);
        req.extend_from_slice(&window.to_le_bytes());
        req.extend_from_slice(&[0u8; 8]);
        return req;
    };
    let mut batches: Vec<&[Rectangle]> = rects.chunks(BATCH).collect();
    if batches.is_empty() {
        batches.push(&[]);
    }
    for (i, batch) in batches.into_iter().enumerate() {
        // ShapeRectangles: op (Set, then Union), kind, ordering Unsorted
        req.extend_from_slice(&[major, 1]);
        req.extend_from_slice(&((4 + 2 * batch.len()) as u16).to_le_bytes());
        req.extend_from_slice(&[(i > 0) as u8, kind, 0, 0]);
        req.extend_from_slice(&window.to_le_bytes());
        req.extend_from_slice(&[0u8; 4]);
        for r in batch {
            req.extend_from_slice(&r.x.to_le_bytes());
            req.extend_from_slice(&r.y.to_le_bytes());
            req.extend_from_slice(&r.width.to_le_bytes());
            req.extend_from_slice(&r.height.to_le_bytes());
        }
    }
    req
}

/// Build an OpenFont request (opcode 45): fid(4), name-length(2), pad(2), name
fn open_font_request(font_id: u32, name: &[u8]) -> Vec<u8> {
    let pad = (4 - name.len() % 4) % 4;
    let mut req = Vec::with_capacity(12 + name.len() + pad);
    req.push(45);
    req.push(0);
    req.extend_from_slice(&((3 + (name.len() + pad) / 4) as u16).to_le_bytes());
    req.extend_from_slice(&font_id.to_le_bytes());
    req.extend_from_slice(&(name.len() as u16).to_le_bytes());
    req.extend_from_slice(&[0, 0]);
    req.extend_from_slice(name);
    req.extend(std::iter::repeat_n(0u8, pad));
    req
}

/// Build a PolyText8 (opcode 74) or, when `text` has characters beyond
/// Latin-1, PolyText16 (opcode 75) request drawing `text` at `(x, y)`, split
/// into items of at most 254 characters (the item length limit)
fn poly_text_request(drawable: u32, gc_id: u32, x: i16, y: i16, text: &str) -> Vec<u8> {
    let chars: Vec<u32> = text.chars().map(|c| c as u32).collect();
    let wide = chars.iter().any(|&c| c > 0xff);
    let mut items = Vec::new();
    for chunk in chars.chunks(254) {
        items.push(chunk.len() as u8);
        items.push(0); // delta
        for &c in chunk {
            if wide {
                let c = if c > 0xffff { u32::from('?') } else { c };
                items.extend_from_slice(&[(c >> 8) as u8, c as u8]);
            } else {
                items.push(c as u8);
            }
        }
    }
    let pad = (4 - items.len() % 4) % 4;
    let mut req = Vec::with_capacity(16 + items.len() + pad);
    req.push(if wide { 75 } else { 74 });
    req.push(0);
    req.extend_from_slice(&((4 + (items.len() + pad) / 4) as u16).to_le_bytes());
    req.extend_from_slice(&drawable.to_le_bytes());
    req.extend_from_slice(&gc_id.to_le_bytes());
    req.extend_from_slice(&x.to_le_bytes());
    req.extend_from_slice(&y.to_le_bytes());
    req.extend_from_slice(&items);
    // Zero padding parses as empty items with no effect
    req.extend(std::iter::repeat_n(0u8, pad));
    req
}

/// Parse a QueryFont reply (little-endian) into metrics; the property
/// list is returned as raw (name atom, value) pairs of the replying server
fn parse_query_font_reply(reply: &[u8]) -> Option<(FontMetrics, Vec<(u32, u32)>)> {
    if reply.len() < 60 || reply[0] != 1 {
        return None;
    }
    let u16_at = |o: usize| u16::from_le_bytes([reply[o], reply[o + 1]]);
    let u32_at =
        |o: usize| u32::from_le_bytes([reply[o], reply[o + 1], reply[o + 2], reply[o + 3]]);
    let n_props = u16_at(46) as usize;
    let n_infos = u32_at(56) as usize;
    let infos_at = 60 + n_props * 8;
    if reply.len() < infos_at + n_infos * 12 {
        return None;
    }
    let props = (0..n_props)
        .map(|i| (u32_at(60 + i * 8), u32_at(64 + i * 8)))
        .collect();
    let metrics = FontMetrics {
        min_bounds: CharInfo::decode(&reply[8..20]),
        max_bounds: CharInfo::decode(&reply[24..36]),
        min_char_or_byte2: u16_at(40),
        max_char_or_byte2: u16_at(42),
        default_char: u16_at(44),
        draw_direction: reply[48],
        min_byte1: reply[49],
        max_byte1: reply[50],
        all_chars_exist: reply[51] != 0,
        font_ascent: i16::from_le_bytes([reply[52], reply[53]]),
        font_descent: i16::from_le_bytes([reply[54], reply[55]]),
        properties: Vec::new(),
        char_infos: (0..n_infos)
            .map(|i| CharInfo::decode(&reply[infos_at + i * 12..]))
            .collect(),
    };
    Some((metrics, props))
}

/// Build an ImageText8 (opcode 76) or, when `text` has characters beyond
/// Latin-1, ImageText16 (opcode 77, big-endian CHAR2B) request. At most 255
/// characters are sent (the protocol limit for one request).
fn image_text_request(drawable: u32, gc_id: u32, x: i16, y: i16, text: &str) -> Vec<u8> {
    let chars: Vec<u32> = text.chars().take(255).map(|c| c as u32).collect();
    let wide = chars.iter().any(|&c| c > 0xff);
    let bytes: Vec<u8> = if wide {
        chars
            .iter()
            .flat_map(|&c| {
                let c = if c > 0xffff { u32::from('?') } else { c };
                [(c >> 8) as u8, c as u8]
            })
            .collect()
    } else {
        chars.iter().map(|&c| c as u8).collect()
    };
    let pad = (4 - bytes.len() % 4) % 4;
    let mut req = Vec::with_capacity(16 + bytes.len() + pad);
    req.push(if wide { 77 } else { 76 });
    req.push(chars.len() as u8);
    req.extend_from_slice(&((4 + (bytes.len() + pad) / 4) as u16).to_le_bytes());
    req.extend_from_slice(&drawable.to_le_bytes());
    req.extend_from_slice(&gc_id.to_le_bytes());
    req.extend_from_slice(&x.to_le_bytes());
    req.extend_from_slice(&y.to_le_bytes());
    req.extend_from_slice(&bytes);
    req.extend(std::iter::repeat_n(0u8, pad));
    req
}

impl X11Backend {
    pub fn new(target_display: &str) -> Self {
        Self {
            display: target_display.to_string(),
            connection: None,
            setup_info: None,
            byte_order: ByteOrder::LSBFirst,
            window_map: Arc::new(Mutex::new(HashMap::new())),
            pixmap_map: Arc::new(Mutex::new(HashMap::new())),
            gc_map: Arc::new(Mutex::new(HashMap::new())),
            cursor_map: Arc::new(Mutex::new(HashMap::new())),
            free_gc_ids: Vec::new(),
            next_resource_id: 1,
            next_gc_id: 1,
            next_cursor_id: 1,
            resource_id_base: 0,
            resource_id_mask: 0,
            default_font_id: None,
            cursor_font_id: None,
            fonts: HashMap::new(),
            upstream_fonts: HashMap::new(),
            upstream_atom_names: HashMap::new(),
            pending_events: std::collections::VecDeque::new(),
            last_sequence: 0,
            xfixes_opcode: None,
            shape_opcode: None,
            cursor_hidden: false,
            invisible_cursor: None,
            window_cursors: HashMap::new(),
            clipboard: clipboard::X11Clipboard::default(),
            show_root: false,
            root_mirror: None,
            debug: true,
        }
    }

    pub fn with_debug(mut self, debug: bool) -> Self {
        self.debug = debug;
        self
    }

    /// Show the X root window contents (`-show-root`): an upstream
    /// desktop window kept below the X windows, whose background is the
    /// root contents
    pub fn with_show_root(mut self, show_root: bool) -> Self {
        self.show_root = show_root;
        self
    }

    /// Upstream atom for `name` (created if needed)
    fn intern_atom(&mut self, name: &str) -> BackendResult<u32> {
        let reply = self.send_request_with_reply(&intern_atom_request(name, false))?;
        if reply.len() < 12 {
            return Err("InternAtom reply too short".into());
        }
        Ok(u32::from_le_bytes([
            reply[8], reply[9], reply[10], reply[11],
        ]))
    }

    /// Create the root mirror window with `pixmap` as background, typed as
    /// a desktop window (window managers keep it below everything, without
    /// decorations), mapped and lowered
    fn create_root_mirror(&mut self, pixmap: u32, width: u16, height: u16) -> BackendResult<u32> {
        let (root, visual) = match self.setup_info {
            Some(ref setup) => (
                setup.roots[0].root.id().get(),
                setup.roots[0].root_visual.get(),
            ),
            None => return Err("Not initialized".into()),
        };
        let wid = self.allocate_server_resource_id();
        self.send_request(&root_mirror_request(
            wid, root, visual, pixmap, width, height,
        ))?;
        let window_type = self.intern_atom("_NET_WM_WINDOW_TYPE")?;
        let desktop = self.intern_atom("_NET_WM_WINDOW_TYPE_DESKTOP")?;
        const ATOM: u32 = 4;
        self.send_request(&change_property32_request(
            wid,
            window_type,
            ATOM,
            &[desktop],
        ))?;
        let mut map = vec![8, 0];
        map.extend_from_slice(&2u16.to_le_bytes());
        map.extend_from_slice(&wid.to_le_bytes());
        self.send_request(&map)?;
        self.send_request(&stack_mode_request(wid, 1))?;
        Ok(wid)
    }

    /// Keep the root mirror below the X windows (after one was lowered)
    fn lower_root_mirror(&mut self) -> BackendResult<()> {
        match self.root_mirror {
            Some((wid, ..)) => self.send_request(&stack_mode_request(wid, 1)),
            None => Ok(()),
        }
    }

    /// Allocate a resource ID on the connected X server
    fn allocate_server_resource_id(&mut self) -> u32 {
        let id = self.resource_id_base | (self.next_resource_id as u32 & self.resource_id_mask);
        self.next_resource_id += 1;
        id
    }

    /// Send a request (or several concatenated requests) to the X server
    fn send_request(&mut self, data: &[u8]) -> BackendResult<()> {
        if let Some(ref mut conn) = self.connection {
            conn.write_all(data)
                .map_err(|e| format!("Failed to send X11 request: {}", e))?;
            self.last_sequence = self.last_sequence.wrapping_add(count_requests(data) as u16);
            if self.debug {
                log::debug!("Sent {} bytes to X server", data.len());
            }
            Ok(())
        } else {
            Err("Not connected to X server".into())
        }
    }

    /// Send a request and read the reply from the X server
    fn send_request_with_reply(&mut self, data: &[u8]) -> BackendResult<Vec<u8>> {
        // Send the request
        self.send_request(data)?;
        self.flush()?;

        // Read the reply header (32 bytes)
        let conn = self
            .connection
            .as_mut()
            .ok_or("Not connected to X server")?;
        let header = read_reply_header(conn, self.last_sequence, &mut self.pending_events)?;

        // Get the additional data length (in 4-byte units)
        let additional_length =
            u32::from_le_bytes([header[4], header[5], header[6], header[7]]) as usize;
        let additional_bytes = additional_length * 4;

        // Read additional data if any
        let mut reply_data = header.to_vec();
        if additional_bytes > 0 {
            let mut additional = vec![0u8; additional_bytes];
            conn.read_exact(&mut additional)
                .map_err(|e| format!("Failed to read reply data: {}", e))?;
            reply_data.extend_from_slice(&additional);
        }

        if self.debug {
            log::debug!("Received {} byte reply from X server", reply_data.len());
        }

        Ok(reply_data)
    }

    /// Allocate an XID for a temporary GC, reusing freed GC IDs first so that
    /// per-operation GCs never exhaust the upstream resource-ID space.
    fn alloc_gc_id(&mut self) -> u32 {
        match self.free_gc_ids.pop() {
            Some(id) => id,
            None => self.allocate_server_resource_id(),
        }
    }

    /// Free a temporary GC on the upstream server and recycle its ID
    fn free_server_gc(&mut self, gc_id: u32) -> BackendResult<()> {
        // FreeGC (opcode 60): opcode(1), unused(1), length(2)=2, gc(4)
        let mut req = Vec::with_capacity(8);
        req.push(60);
        req.push(0);
        req.extend_from_slice(&2u16.to_le_bytes());
        req.extend_from_slice(&gc_id.to_le_bytes());
        self.send_request(&req)?;
        self.free_gc_ids.push(gc_id);
        Ok(())
    }

    /// Map an optional backend pixmap handle to the upstream pixmap XID
    fn server_pixmap_id(&self, pixmap: Option<usize>) -> Option<u32> {
        let p = pixmap?;
        let id = self.pixmap_map.lock().unwrap().get(&p).copied();
        if id.is_none() {
            log::warn!("GC references freed/unknown backend pixmap {}", p);
        }
        id
    }

    /// Build the CreateGC value mask and value list for a BackendGC.
    ///
    /// Every attribute is sent explicitly. Clip rectangles and non-uniform
    /// dash lists cannot be expressed in the value list; they are sent by
    /// [`Self::send_gc_extras`] after the GC is created.
    fn gc_value_list(&self, gc: &BackendGC, font_id: Option<u32>) -> (u32, Vec<u8>) {
        let mut values: Vec<(u32, u32)> = vec![
            (gc_mask::FUNCTION, gc.function as u32),
            (gc_mask::PLANE_MASK, gc.plane_mask),
            (gc_mask::FOREGROUND, gc.foreground),
            (gc_mask::BACKGROUND, gc.background),
            (gc_mask::LINE_WIDTH, gc.line_width as u32),
            (gc_mask::LINE_STYLE, gc.line_style as u32),
            (gc_mask::CAP_STYLE, gc.cap_style as u32),
            (gc_mask::JOIN_STYLE, gc.join_style as u32),
            (gc_mask::FILL_RULE, gc.fill_rule as u32),
            (gc_mask::TILE_STIPPLE_X_ORIGIN, gc.ts_x_origin as i32 as u32),
            (gc_mask::TILE_STIPPLE_Y_ORIGIN, gc.ts_y_origin as i32 as u32),
            (gc_mask::SUBWINDOW_MODE, gc.subwindow_mode as u32),
            // GraphicsExpose/NoExpose events from the upstream server are not
            // forwarded to clients, so don't ask for them.
            (gc_mask::GRAPHICS_EXPOSURES, 0),
            (gc_mask::CLIP_X_ORIGIN, gc.clip_x_origin as i32 as u32),
            (gc_mask::CLIP_Y_ORIGIN, gc.clip_y_origin as i32 as u32),
            (gc_mask::DASH_OFFSET, gc.dash_offset as u32),
            (gc_mask::DASHES, gc.dash_pattern()[0] as u32),
            (gc_mask::ARC_MODE, gc.arc_mode as u32),
        ];

        // Fill style needs its tile/stipple pixmap; fall back to solid if the
        // pixmap is gone so drawing still happens.
        let tile = self.server_pixmap_id(gc.tile);
        let stipple = self.server_pixmap_id(gc.stipple);
        let fill_style = match gc.fill_style {
            FillStyle::Tiled if tile.is_none() => FillStyle::Solid,
            FillStyle::Stippled | FillStyle::OpaqueStippled if stipple.is_none() => {
                FillStyle::Solid
            }
            fs => fs,
        };
        values.push((gc_mask::FILL_STYLE, fill_style as u32));
        if let Some(t) = tile {
            values.push((gc_mask::TILE, t));
        }
        if let Some(s) = stipple {
            values.push((gc_mask::STIPPLE, s));
        }
        if let Some(f) = font_id {
            values.push((gc_mask::FONT, f));
        }
        if gc.clip_rectangles.is_none() {
            if let Some(m) = self.server_pixmap_id(gc.clip_mask) {
                values.push((gc_mask::CLIP_MASK, m));
            }
        }

        // Value list must be in increasing bit order
        values.sort_by_key(|&(bit, _)| bit);
        let mut mask = 0u32;
        let mut list = Vec::with_capacity(values.len() * 4);
        for (bit, value) in values {
            mask |= bit;
            list.extend_from_slice(&value.to_le_bytes());
        }
        (mask, list)
    }

    /// Send SetDashes / SetClipRectangles for GC state that the CreateGC
    /// value list cannot carry.
    fn send_gc_extras(&mut self, gc_id: u32, gc: &BackendGC) -> BackendResult<()> {
        let dashes = gc.dash_pattern();
        if dashes.len() != 2 || dashes[0] != dashes[1] {
            // SetDashes (opcode 58): gc(4), dash-offset(2), n(2), dashes(n)+pad
            let pad = (4 - dashes.len() % 4) % 4;
            let mut req = Vec::with_capacity(12 + dashes.len() + pad);
            req.push(58);
            req.push(0);
            let len = 3 + (dashes.len() + pad) / 4;
            req.extend_from_slice(&(len as u16).to_le_bytes());
            req.extend_from_slice(&gc_id.to_le_bytes());
            req.extend_from_slice(&gc.dash_offset.to_le_bytes());
            req.extend_from_slice(&(dashes.len() as u16).to_le_bytes());
            req.extend_from_slice(&dashes);
            req.extend(std::iter::repeat_n(0u8, pad));
            self.send_request(&req)?;
        }

        if let Some(ref rects) = gc.clip_rectangles {
            // SetClipRectangles (opcode 59): ordering in byte 1,
            // gc(4), clip-x(2), clip-y(2), rectangles(8 each)
            let mut req = Vec::with_capacity(12 + rects.len() * 8);
            req.push(59);
            req.push(gc.clip_ordering);
            let len = 3 + rects.len() * 2;
            req.extend_from_slice(&(len as u16).to_le_bytes());
            req.extend_from_slice(&gc_id.to_le_bytes());
            req.extend_from_slice(&gc.clip_x_origin.to_le_bytes());
            req.extend_from_slice(&gc.clip_y_origin.to_le_bytes());
            for r in rects {
                req.extend_from_slice(&r.x.to_le_bytes());
                req.extend_from_slice(&r.y.to_le_bytes());
                req.extend_from_slice(&r.width.to_le_bytes());
                req.extend_from_slice(&r.height.to_le_bytes());
            }
            self.send_request(&req)?;
        }
        Ok(())
    }

    /// Create a GC on the server with the complete state of `gc`
    fn create_server_gc(&mut self, drawable: u32, gc_id: u32, gc: &BackendGC) -> BackendResult<()> {
        self.create_server_gc_with_font(drawable, gc_id, gc, None)
    }

    /// Open a default font for text rendering
    fn open_default_font(&mut self) -> BackendResult<()> {
        let font_id = self.allocate_server_resource_id();
        // "fixed" is a common fallback font on X11 systems
        self.send_request(&open_font_request(font_id, b"fixed"))?;
        self.default_font_id = Some(font_id);

        if self.debug {
            log::debug!("Opened default font 'fixed' with id 0x{:x}", font_id);
        }

        Ok(())
    }

    /// Ask the upstream server (ListFonts, max 1 name) whether a font name or
    /// pattern exists, so OpenFont is only sent when it cannot fail
    fn upstream_font_exists(&mut self, name: &str) -> BackendResult<bool> {
        let name = name.as_bytes();
        if name.is_empty() || name.len() > u16::MAX as usize {
            return Ok(false);
        }
        let pad = (4 - name.len() % 4) % 4;
        // ListFonts (opcode 49): max-names(2), pattern-length(2), pattern
        let mut req = Vec::with_capacity(8 + name.len() + pad);
        req.push(49);
        req.push(0);
        req.extend_from_slice(&((2 + (name.len() + pad) / 4) as u16).to_le_bytes());
        req.extend_from_slice(&1u16.to_le_bytes());
        req.extend_from_slice(&(name.len() as u16).to_le_bytes());
        req.extend_from_slice(name);
        req.extend(std::iter::repeat_n(0u8, pad));
        let reply = self.send_request_with_reply(&req)?;
        Ok(reply.len() >= 10 && u16::from_le_bytes([reply[8], reply[9]]) > 0)
    }

    /// Upstream font to draw text with `gc`: the GC's font if it was opened
    /// through [`Backend::open_font`], else the default "fixed" font
    fn text_font_for(&self, gc: &BackendGC) -> Option<u32> {
        gc.font
            .and_then(|f| self.fonts.get(&f).copied())
            .or(self.default_font_id)
    }

    /// Create a GC on the server with the complete state of `gc` and an
    /// optional upstream font
    fn create_server_gc_with_font(
        &mut self,
        drawable: u32,
        gc_id: u32,
        gc: &BackendGC,
        font_id: Option<u32>,
    ) -> BackendResult<()> {
        let (value_mask, value_list) = self.gc_value_list(gc, font_id);

        // CreateGC (opcode 55): cid(4), drawable(4), value-mask(4), values
        let mut req = Vec::with_capacity(16 + value_list.len());
        req.push(55);
        req.push(0);
        let len_words = 4 + value_list.len() / 4;
        req.extend_from_slice(&(len_words as u16).to_le_bytes());
        req.extend_from_slice(&gc_id.to_le_bytes());
        req.extend_from_slice(&drawable.to_le_bytes());
        req.extend_from_slice(&value_mask.to_le_bytes());
        req.extend_from_slice(&value_list);
        self.send_request(&req)?;
        self.send_gc_extras(gc_id, gc)?;

        if self.debug {
            log::debug!(
                "Created GC: id=0x{:x}, fg=0x{:x}, bg=0x{:x}, function={:?}, plane_mask=0x{:x}, \
                 line_style={:?}, fill_style={:?}, clip={}, font={:?}",
                gc_id,
                gc.foreground,
                gc.background,
                gc.function,
                gc.plane_mask,
                gc.line_style,
                gc.fill_style,
                gc.has_clip(),
                font_id
            );
        }

        Ok(())
    }

    fn connect_to_display(&mut self) -> BackendResult<()> {
        // Parse display number (format: :display.screen or :display)
        let display_str = self.display.trim_start_matches(':');
        // Split off the screen number if present (e.g., "0.0" -> "0")
        let display_num_str = display_str.split('.').next().unwrap_or(display_str);
        let display_num: usize = display_num_str
            .parse()
            .map_err(|_| format!("Invalid display number: {}", self.display))?;

        // Connect via abstract socket on Linux
        #[cfg(target_os = "linux")]
        let stream = {
            use nix::sys::socket::*;
            use std::os::fd::{AsRawFd, FromRawFd};

            // Create socket
            let socket_fd = socket(
                AddressFamily::Unix,
                SockType::Stream,
                SockFlag::SOCK_CLOEXEC,
                None,
            )
            .map_err(|e| format!("Failed to create socket: {}", e))?;

            // Create abstract socket address
            let abstract_name = format!("/tmp/.X11-unix/X{}", display_num);
            let addr = UnixAddr::new_abstract(abstract_name.as_bytes())
                .map_err(|e| format!("Failed to create abstract address: {}", e))?;

            // Connect
            if let Err(e) = connect(socket_fd.as_raw_fd(), &addr) {
                let _ = unsafe { UnixStream::from_raw_fd(socket_fd.as_raw_fd()) }; // Clean up
                return Err(format!("Failed to connect to display {}: {}", self.display, e).into());
            }

            // Convert to UnixStream
            let stream = unsafe { UnixStream::from_raw_fd(socket_fd.as_raw_fd()) };
            std::mem::forget(socket_fd); // Don't close the fd
            stream
        };

        #[cfg(not(target_os = "linux"))]
        let stream = {
            let path = format!("/tmp/.X11-unix/X{}", display_num);
            UnixStream::connect(&path)
                .map_err(|e| format!("Failed to connect to display {}: {}", self.display, e))?
        };

        self.connection = Some(stream);

        if self.debug {
            log::debug!("X11 backend connected to display {}", self.display);
        }

        Ok(())
    }

    fn read_xauthority(&self, display_num: usize) -> BackendResult<(String, Vec<u8>)> {
        // Get .Xauthority path from env or use default
        let xauth_path = std::env::var("XAUTHORITY")
            .ok()
            .map(PathBuf::from)
            .or_else(|| {
                std::env::var("HOME")
                    .ok()
                    .map(|h| PathBuf::from(h).join(".Xauthority"))
            })
            .ok_or("Could not find .Xauthority file")?;

        if self.debug {
            log::debug!("Reading auth from: {:?}", xauth_path);
        }

        let mut file = std::fs::File::open(&xauth_path)
            .map_err(|e| format!("Failed to open .Xauthority: {}", e))?;

        let mut data = Vec::new();
        file.read_to_end(&mut data)
            .map_err(|e| format!("Failed to read .Xauthority: {}", e))?;

        let mut offset = 0;
        let display_str = format!("{}", display_num);

        // Parse .Xauthority entries
        while offset < data.len() {
            if offset + 2 > data.len() {
                break;
            }
            let family = u16::from_be_bytes([data[offset], data[offset + 1]]);
            offset += 2;

            // Read address
            if offset + 2 > data.len() {
                break;
            }
            let addr_len = u16::from_be_bytes([data[offset], data[offset + 1]]) as usize;
            offset += 2;
            if offset + addr_len > data.len() {
                break;
            }
            let _address = &data[offset..offset + addr_len];
            offset += addr_len;

            // Read display number
            if offset + 2 > data.len() {
                break;
            }
            let num_len = u16::from_be_bytes([data[offset], data[offset + 1]]) as usize;
            offset += 2;
            if offset + num_len > data.len() {
                break;
            }
            let number = String::from_utf8_lossy(&data[offset..offset + num_len]).to_string();
            offset += num_len;

            // Read auth name
            if offset + 2 > data.len() {
                break;
            }
            let name_len = u16::from_be_bytes([data[offset], data[offset + 1]]) as usize;
            offset += 2;
            if offset + name_len > data.len() {
                break;
            }
            let name = String::from_utf8_lossy(&data[offset..offset + name_len]).to_string();
            offset += name_len;

            // Read auth data
            if offset + 2 > data.len() {
                break;
            }
            let data_len = u16::from_be_bytes([data[offset], data[offset + 1]]) as usize;
            offset += 2;
            if offset + data_len > data.len() {
                break;
            }
            let auth_data = data[offset..offset + data_len].to_vec();
            offset += data_len;

            // Check if this entry matches our display
            // Family 0x0100 = FamilyLocal, 0x0000 = FamilyInternet
            if (family == 0x0100 || family == 0x0000) && number == display_str {
                if self.debug {
                    log::debug!("Found auth: {} ({} bytes)", name, auth_data.len());
                }
                return Ok((name, auth_data));
            }
        }

        // No auth found - return empty
        if self.debug {
            log::debug!("No auth entry found for display {}", display_num);
        }
        Ok((String::new(), Vec::new()))
    }

    fn perform_handshake(&mut self) -> BackendResult<()> {
        // Get display number for auth lookup
        let display_num: usize = self.display.trim_start_matches(':').parse().unwrap_or(0);

        // Try to get auth from .Xauthority (before borrowing connection)
        let (auth_name, auth_data) = self.read_xauthority(display_num).unwrap_or_else(|e| {
            if self.debug {
                log::debug!("Could not read auth: {}", e);
            }
            (String::new(), Vec::new())
        });

        let stream = self.connection.as_mut().ok_or("Not connected")?;

        // Send setup request
        let mut setup_bytes = Vec::new();
        setup_bytes.push(b'l'); // LSB first
        setup_bytes.push(0); // Padding
        setup_bytes.extend_from_slice(&11u16.to_le_bytes()); // Protocol major
        setup_bytes.extend_from_slice(&0u16.to_le_bytes()); // Protocol minor

        // Auth protocol name
        let auth_name_len = auth_name.len() as u16;
        setup_bytes.extend_from_slice(&auth_name_len.to_le_bytes());

        // Auth protocol data
        let auth_data_len = auth_data.len() as u16;
        setup_bytes.extend_from_slice(&auth_data_len.to_le_bytes());

        setup_bytes.extend_from_slice(&[0u8; 2]); // Padding

        // Add auth name (padded to 4 bytes)
        setup_bytes.extend_from_slice(auth_name.as_bytes());
        let auth_name_pad = (4 - (auth_name.len() % 4)) % 4;
        setup_bytes.extend_from_slice(&vec![0u8; auth_name_pad]);

        // Add auth data (padded to 4 bytes)
        setup_bytes.extend_from_slice(&auth_data);
        let auth_data_pad = (4 - (auth_data.len() % 4)) % 4;
        setup_bytes.extend_from_slice(&vec![0u8; auth_data_pad]);

        stream
            .write_all(&setup_bytes)
            .map_err(|e| format!("Failed to send setup: {}", e))?;

        if self.debug {
            log::debug!("Sent setup request to real X server");
        }

        // Read setup reply
        let mut header = [0u8; 8];
        stream
            .read_exact(&mut header)
            .map_err(|e| format!("Failed to read setup reply: {}", e))?;

        let status = header[0];
        let additional_length = u16::from_le_bytes([header[6], header[7]]);

        if status != 1 {
            // Read failure reason
            let data_len = (additional_length as usize) * 4;
            let mut data = vec![0u8; data_len];
            stream.read_exact(&mut data).ok();
            let reason = String::from_utf8_lossy(&data[..header[1].min(data.len() as u8) as usize]);
            return Err(format!("X server rejected connection: {}", reason).into());
        }

        // Read success data
        let data_len = (additional_length as usize) * 4;
        let mut data = vec![0u8; data_len];
        stream
            .read_exact(&mut data)
            .map_err(|e| format!("Failed to read setup data: {}", e))?;

        if self.debug {
            log::debug!(
                "Real X server sent {} byte header + {} bytes data:",
                header.len(),
                data.len()
            );
            log::debug!("Header: {:02x?}", header);
            // Dump first 64 bytes of data
            for (i, chunk) in data.chunks(16).take(4).enumerate() {
                let hex: String = chunk.iter().map(|b| format!("{:02x} ", b)).collect();
                log::debug!("  {:04x}: {}", i * 16, hex);
            }
        }

        // Parse the setup success
        let setup = self.parse_setup_success(&header, &data)?;

        if self.debug {
            log::debug!("Setup successful:");
            log::debug!("  Resource ID base: 0x{:08x}", setup.resource_id_base);
            log::debug!("  Resource ID mask: 0x{:08x}", setup.resource_id_mask);
            log::debug!("  Vendor: {}", setup.vendor);
            log::debug!("  Screens: {}", setup.roots.len());
        }

        self.resource_id_base = setup.resource_id_base;
        self.resource_id_mask = setup.resource_id_mask;
        self.setup_info = Some(setup);

        Ok(())
    }

    fn parse_setup_success(&self, header: &[u8], data: &[u8]) -> BackendResult<SetupSuccess> {
        let protocol_major = u16::from_le_bytes([header[2], header[3]]);
        let protocol_minor = u16::from_le_bytes([header[4], header[5]]);

        let release_number = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
        let resource_id_base = u32::from_le_bytes([data[4], data[5], data[6], data[7]]);
        let resource_id_mask = u32::from_le_bytes([data[8], data[9], data[10], data[11]]);
        let motion_buffer_size = u32::from_le_bytes([data[12], data[13], data[14], data[15]]);
        let vendor_len = u16::from_le_bytes([data[16], data[17]]) as usize;
        let max_request_length = u16::from_le_bytes([data[18], data[19]]);
        let num_screens = data[20];
        let num_formats = data[21];
        let image_byte_order = if data[22] == 0 {
            ByteOrder::LSBFirst
        } else {
            ByteOrder::MSBFirst
        };
        let bitmap_bit_order = if data[23] == 0 {
            ByteOrder::LSBFirst
        } else {
            ByteOrder::MSBFirst
        };
        let bitmap_scanline_unit = data[24];
        let bitmap_scanline_pad = data[25];
        let min_keycode = data[26];
        let max_keycode = data[27];

        // Vendor string
        let vendor = if data.len() > 32 + vendor_len {
            String::from_utf8_lossy(&data[32..32 + vendor_len]).to_string()
        } else {
            String::new()
        };

        // Parse formats
        let vendor_padded = padded_len(vendor_len);
        let mut offset = 32 + vendor_padded;
        let mut formats = Vec::new();

        for _ in 0..num_formats {
            if offset + 8 <= data.len() {
                formats.push(Format {
                    depth: data[offset],
                    bits_per_pixel: data[offset + 1],
                    scanline_pad: data[offset + 2],
                });
                offset += 8;
            }
        }

        // Parse screens
        let mut roots = Vec::new();
        for _ in 0..num_screens {
            if offset + 40 <= data.len() {
                let root = u32::from_le_bytes([
                    data[offset],
                    data[offset + 1],
                    data[offset + 2],
                    data[offset + 3],
                ]);
                let default_colormap = u32::from_le_bytes([
                    data[offset + 4],
                    data[offset + 5],
                    data[offset + 6],
                    data[offset + 7],
                ]);
                let white_pixel = u32::from_le_bytes([
                    data[offset + 8],
                    data[offset + 9],
                    data[offset + 10],
                    data[offset + 11],
                ]);
                let black_pixel = u32::from_le_bytes([
                    data[offset + 12],
                    data[offset + 13],
                    data[offset + 14],
                    data[offset + 15],
                ]);
                let current_input_masks = u32::from_le_bytes([
                    data[offset + 16],
                    data[offset + 17],
                    data[offset + 18],
                    data[offset + 19],
                ]);
                let width = u16::from_le_bytes([data[offset + 20], data[offset + 21]]);
                let height = u16::from_le_bytes([data[offset + 22], data[offset + 23]]);
                let width_mm = u16::from_le_bytes([data[offset + 24], data[offset + 25]]);
                let height_mm = u16::from_le_bytes([data[offset + 26], data[offset + 27]]);
                let min_maps = u16::from_le_bytes([data[offset + 28], data[offset + 29]]);
                let max_maps = u16::from_le_bytes([data[offset + 30], data[offset + 31]]);
                let root_visual = u32::from_le_bytes([
                    data[offset + 32],
                    data[offset + 33],
                    data[offset + 34],
                    data[offset + 35],
                ]);
                let backing_stores = data[offset + 36];
                let save_unders = data[offset + 37] != 0;
                let root_depth = data[offset + 38];
                let num_depths = data[offset + 39];

                offset += 40;

                // Parse depths and visuals
                let mut depths = Vec::new();
                for _ in 0..num_depths {
                    if offset + 8 <= data.len() {
                        let depth = data[offset];
                        let num_visuals = u16::from_le_bytes([data[offset + 2], data[offset + 3]]);
                        offset += 8;

                        let mut visuals = Vec::new();
                        for _ in 0..num_visuals {
                            if offset + 24 <= data.len() {
                                visuals.push(VisualType {
                                    visual_id: VisualID::new(u32::from_le_bytes([
                                        data[offset],
                                        data[offset + 1],
                                        data[offset + 2],
                                        data[offset + 3],
                                    ])),
                                    class: data[offset + 4],
                                    bits_per_rgb_value: data[offset + 5],
                                    colormap_entries: u16::from_le_bytes([
                                        data[offset + 6],
                                        data[offset + 7],
                                    ]),
                                    red_mask: u32::from_le_bytes([
                                        data[offset + 8],
                                        data[offset + 9],
                                        data[offset + 10],
                                        data[offset + 11],
                                    ]),
                                    green_mask: u32::from_le_bytes([
                                        data[offset + 12],
                                        data[offset + 13],
                                        data[offset + 14],
                                        data[offset + 15],
                                    ]),
                                    blue_mask: u32::from_le_bytes([
                                        data[offset + 16],
                                        data[offset + 17],
                                        data[offset + 18],
                                        data[offset + 19],
                                    ]),
                                });
                                offset += 24;
                            }
                        }

                        depths.push(Depth { depth, visuals });
                    }
                }

                roots.push(Screen {
                    root: Window::new(root),
                    default_colormap: Colormap::new(default_colormap),
                    white_pixel,
                    black_pixel,
                    current_input_masks,
                    width_in_pixels: width,
                    height_in_pixels: height,
                    width_in_millimeters: width_mm,
                    height_in_millimeters: height_mm,
                    min_installed_maps: min_maps,
                    max_installed_maps: max_maps,
                    root_visual: VisualID::new(root_visual),
                    backing_stores,
                    save_unders,
                    root_depth,
                    allowed_depths: depths,
                });
            }
        }

        Ok(SetupSuccess {
            protocol_major_version: protocol_major,
            protocol_minor_version: protocol_minor,
            release_number,
            resource_id_base,
            resource_id_mask,
            motion_buffer_size,
            maximum_request_length: max_request_length,
            image_byte_order,
            bitmap_format_bit_order: bitmap_bit_order,
            bitmap_format_scanline_unit: bitmap_scanline_unit,
            bitmap_format_scanline_pad: bitmap_scanline_pad,
            min_keycode,
            max_keycode,
            vendor,
            pixmap_formats: formats,
            roots,
        })
    }
}

impl Backend for X11Backend {
    fn init(&mut self) -> BackendResult<()> {
        self.connect_to_display()?;
        self.perform_handshake()?;
        // StructureNotify on the upstream root: its ConfigureNotify reports
        // screen size changes (RandR) as BackendEvent::ScreenChanged
        let root = self.root_id()?;
        let mut req = vec![2, 0];
        req.extend_from_slice(&4u16.to_le_bytes());
        req.extend_from_slice(&root.to_le_bytes());
        req.extend_from_slice(&0x800u32.to_le_bytes()); // CWEventMask
        req.extend_from_slice(&0x20000u32.to_le_bytes()); // StructureNotify
        self.send_request(&req)?;
        // Open a default font for text rendering
        // This may fail on systems without the "fixed" font, but we continue anyway
        if let Err(e) = self.open_default_font() {
            if self.debug {
                log::debug!("Could not open default font: {}", e);
            }
        }
        Ok(())
    }

    fn get_screen_info(&self) -> BackendResult<ScreenInfo> {
        let setup = self.setup_info.as_ref().ok_or("Not initialized")?;

        let screen = &setup.roots[0];

        Ok(ScreenInfo {
            width: screen.width_in_pixels,
            height: screen.height_in_pixels,
            width_mm: screen.width_in_millimeters,
            height_mm: screen.height_in_millimeters,
            root_visual: screen.root_visual,
            root_depth: screen.root_depth,
            white_pixel: screen.white_pixel,
            black_pixel: screen.black_pixel,
        })
    }

    fn get_visuals(&self) -> BackendResult<Vec<VisualInfo>> {
        let setup = self.setup_info.as_ref().ok_or("Not initialized")?;

        let screen = &setup.roots[0];
        let mut visuals = Vec::new();

        for depth in &screen.allowed_depths {
            for visual in &depth.visuals {
                visuals.push(VisualInfo {
                    visual_id: visual.visual_id,
                    class: visual.class,
                    bits_per_rgb: visual.bits_per_rgb_value,
                    colormap_entries: visual.colormap_entries,
                    red_mask: visual.red_mask,
                    green_mask: visual.green_mask,
                    blue_mask: visual.blue_mask,
                });
            }
        }

        Ok(visuals)
    }

    fn create_window(&mut self, params: WindowParams) -> BackendResult<BackendWindow> {
        // Allocate IDs
        let our_id = self.next_resource_id;
        self.next_resource_id += 1;
        let server_wid = self.allocate_server_resource_id();

        // Get parent window ID (root is from setup)
        let parent_id = if let Some(parent) = params.parent {
            *self
                .window_map
                .lock()
                .unwrap()
                .get(&parent.0)
                .unwrap_or(&server_wid)
        } else {
            // Use root window from setup
            if let Some(ref setup) = self.setup_info {
                setup.roots[0].root.id().get()
            } else {
                return Err("Not initialized".into());
            }
        };

        // Get visual ID
        let visual_id = if let Some(ref setup) = self.setup_info {
            setup.roots[0].root_visual.get()
        } else {
            return Err("Not initialized".into());
        };

        // Build CreateWindow request (opcode 1)
        let mut req = Vec::new();
        req.push(1); // Opcode: CreateWindow
        req.push(24); // Depth
        req.extend_from_slice(&(8u16.to_le_bytes())); // Length in 4-byte units (8 = 32 bytes)
        req.extend_from_slice(&server_wid.to_le_bytes()); // wid
        req.extend_from_slice(&parent_id.to_le_bytes()); // parent
        req.extend_from_slice(&params.x.to_le_bytes()); // x
        req.extend_from_slice(&params.y.to_le_bytes()); // y
        req.extend_from_slice(&params.width.to_le_bytes()); // width
        req.extend_from_slice(&params.height.to_le_bytes()); // height
        req.extend_from_slice(&params.border_width.to_le_bytes()); // border_width
        req.extend_from_slice(&1u16.to_le_bytes()); // class: InputOutput
        req.extend_from_slice(&visual_id.to_le_bytes()); // visual

        // Value mask and value list
        let mut value_mask = 0u32;
        let mut value_list = Vec::new();

        if let Some(bg) = params.background_pixel {
            value_mask |= 0x00000002; // CWBackPixel
            value_list.extend_from_slice(&bg.to_le_bytes());
        }

        if let Some(border) = params.border_pixel {
            value_mask |= 0x00000008; // CWBorderPixel
            value_list.extend_from_slice(&border.to_le_bytes());
        }

        if params.event_mask != 0 {
            value_mask |= 0x00000800; // CWEventMask
            value_list.extend_from_slice(&params.event_mask.to_le_bytes());
        }

        req.extend_from_slice(&value_mask.to_le_bytes());
        req.extend_from_slice(&value_list);

        // Update length field
        let total_len = req.len();
        let len_words = total_len.div_ceil(4);
        req[2..4].copy_from_slice(&(len_words as u16).to_le_bytes());

        // Pad to 4-byte boundary
        while req.len() % 4 != 0 {
            req.push(0);
        }

        self.send_request(&req)?;

        // Store mapping
        self.window_map.lock().unwrap().insert(our_id, server_wid);

        if self.debug {
            log::debug!(
                "Created window: our_id={}, server_id=0x{:x}",
                our_id,
                server_wid
            );
        }

        Ok(BackendWindow(our_id))
    }

    fn destroy_window(&mut self, window: BackendWindow) -> BackendResult<()> {
        // Destroying an upstream window destroys its subwindows too; the
        // server may destroy those afterwards, so unknown windows are fine.
        let Some(server_wid) = self.window_map.lock().unwrap().remove(&window.0) else {
            return Ok(());
        };
        self.window_cursors.remove(&window.0);
        let mut req = vec![4, 0]; // DestroyWindow
        req.extend_from_slice(&2u16.to_le_bytes());
        req.extend_from_slice(&server_wid.to_le_bytes());
        self.send_request(&req)?;
        self.flush()
    }

    fn map_window(&mut self, window: BackendWindow) -> BackendResult<()> {
        // Get server window ID
        let server_wid = *self
            .window_map
            .lock()
            .unwrap()
            .get(&window.0)
            .ok_or("Window not found")?;

        // Build MapWindow request (opcode 8)
        let mut req = Vec::new();
        req.push(8); // Opcode: MapWindow
        req.push(0); // Padding
        req.extend_from_slice(&2u16.to_le_bytes()); // Length: 2 words = 8 bytes
        req.extend_from_slice(&server_wid.to_le_bytes()); // window

        self.send_request(&req)?;

        if self.debug {
            log::debug!(
                "Mapped window: our_id={}, server_id=0x{:x}",
                window.0,
                server_wid
            );
        }

        Ok(())
    }

    fn unmap_window(&mut self, window: BackendWindow) -> BackendResult<()> {
        let server_wid = self.server_window(window)?;
        let mut req = vec![10, 0]; // UnmapWindow
        req.extend_from_slice(&2u16.to_le_bytes());
        req.extend_from_slice(&server_wid.to_le_bytes());
        self.send_request(&req)?;
        self.flush()
    }

    fn configure_window(
        &mut self,
        window: BackendWindow,
        config: WindowConfig,
    ) -> BackendResult<()> {
        let server_wid = self.server_window(window)?;
        let req = configure_window_request(server_wid, &config);
        if req.len() > 12 {
            self.send_request(&req)?;
            self.flush()?;
        }
        Ok(())
    }

    fn raise_window(&mut self, window: BackendWindow) -> BackendResult<()> {
        // Get X server window ID
        let server_wid = *self
            .window_map
            .lock()
            .unwrap()
            .get(&window.0)
            .ok_or("Window not found")?;

        // ConfigureWindow (opcode 12) with stack-mode = Above (0)
        // Value mask bit 6 (0x40) is stack-mode
        let mut req = Vec::new();
        req.push(12); // Opcode: ConfigureWindow
        req.push(0); // Unused
        req.extend_from_slice(&4u16.to_le_bytes()); // Length: 4 words = 16 bytes
        req.extend_from_slice(&server_wid.to_le_bytes()); // Window
        req.extend_from_slice(&0x0040u16.to_le_bytes()); // Value mask: stack-mode
        req.extend_from_slice(&[0u8; 2]); // Padding
        req.extend_from_slice(&0u32.to_le_bytes()); // Stack mode: Above = 0

        self.send_request(&req)?;
        self.flush()?;

        if self.debug {
            log::debug!("Raised window 0x{:x}", server_wid);
        }
        Ok(())
    }

    fn lower_window(&mut self, window: BackendWindow) -> BackendResult<()> {
        // Get X server window ID
        let server_wid = *self
            .window_map
            .lock()
            .unwrap()
            .get(&window.0)
            .ok_or("Window not found")?;

        // ConfigureWindow (opcode 12) with stack-mode = Below (1)
        // Value mask bit 6 (0x40) is stack-mode
        let mut req = Vec::new();
        req.push(12); // Opcode: ConfigureWindow
        req.push(0); // Unused
        req.extend_from_slice(&4u16.to_le_bytes()); // Length: 4 words = 16 bytes
        req.extend_from_slice(&server_wid.to_le_bytes()); // Window
        req.extend_from_slice(&0x0040u16.to_le_bytes()); // Value mask: stack-mode
        req.extend_from_slice(&[0u8; 2]); // Padding
        req.extend_from_slice(&1u32.to_le_bytes()); // Stack mode: Below = 1

        self.send_request(&req)?;
        self.lower_root_mirror()?;
        self.flush()?;

        if self.debug {
            log::debug!("Lowered window 0x{:x}", server_wid);
        }
        Ok(())
    }

    fn set_window_title(&mut self, window: BackendWindow, title: &str) -> BackendResult<()> {
        // Get X server window ID
        let server_wid = *self
            .window_map
            .lock()
            .unwrap()
            .get(&window.0)
            .ok_or("Window not found")?;

        // ChangeProperty (opcode 18) to set WM_NAME (atom 39)
        // Format: opcode(1), mode(1), length(2), window(4), property(4), type(4),
        //         format(1), pad(3), data_length(4), data(...)
        // WM_NAME is typed STRING, which is Latin-1
        let latin1: Vec<u8> = title
            .chars()
            .map(|c| if (c as u32) < 256 { c as u8 } else { b'?' })
            .collect();
        let title_bytes = latin1.as_slice();
        let padded_len = (title_bytes.len() + 3) & !3; // Pad to 4-byte boundary
        let total_len = (24 + padded_len) / 4;

        let mut req = Vec::new();
        req.push(18); // Opcode: ChangeProperty
        req.push(0); // Mode: Replace = 0
        req.extend_from_slice(&(total_len as u16).to_le_bytes()); // Length
        req.extend_from_slice(&server_wid.to_le_bytes()); // Window
        req.extend_from_slice(&39u32.to_le_bytes()); // Property: WM_NAME = 39
        req.extend_from_slice(&31u32.to_le_bytes()); // Type: STRING = 31
        req.push(8); // Format: 8 bits per element
        req.extend_from_slice(&[0u8; 3]); // Padding
        req.extend_from_slice(&(title_bytes.len() as u32).to_le_bytes()); // Data length
        req.extend_from_slice(title_bytes);
        // Pad to 4-byte boundary
        while req.len() < 24 + padded_len {
            req.push(0);
        }

        self.send_request(&req)?;
        self.flush()?;

        if self.debug {
            log::debug!("Set window 0x{:x} title to: {}", server_wid, title);
        }
        Ok(())
    }

    fn clear_area(
        &mut self,
        window: BackendWindow,
        x: i16,
        y: i16,
        width: u16,
        height: u16,
    ) -> BackendResult<()> {
        // The upstream window has the same background: let it paint
        let server_wid = self.server_window(window)?;
        self.send_request(&clear_area_request(server_wid, x, y, width, height))
    }

    fn draw_rectangle(
        &mut self,
        drawable: BackendDrawable,
        gc: &BackendGC,
        x: i16,
        y: i16,
        width: u16,
        height: u16,
    ) -> BackendResult<()> {
        // Get server drawable ID
        let server_drawable = match drawable {
            BackendDrawable::Window(w) => *self
                .window_map
                .lock()
                .unwrap()
                .get(&w.0)
                .ok_or("Window not found")?,
            BackendDrawable::Pixmap(p) => *self
                .pixmap_map
                .lock()
                .unwrap()
                .get(&p)
                .ok_or("Pixmap not found")?,
        };

        let gc_id = self.alloc_gc_id();
        self.create_server_gc(server_drawable, gc_id, gc)?;

        // Build PolyRectangle request (opcode 67)
        let mut req = Vec::new();
        req.push(67); // Opcode: PolyRectangle
        req.push(0); // Padding
        req.extend_from_slice(&5u16.to_le_bytes()); // Length: 5 words
        req.extend_from_slice(&server_drawable.to_le_bytes());
        req.extend_from_slice(&gc_id.to_le_bytes());
        req.extend_from_slice(&x.to_le_bytes());
        req.extend_from_slice(&y.to_le_bytes());
        req.extend_from_slice(&width.to_le_bytes());
        req.extend_from_slice(&height.to_le_bytes());

        self.send_request(&req)?;
        self.free_server_gc(gc_id)?;

        if self.debug {
            log::debug!(
                "Drew rectangle outline: drawable=0x{:x}, x={}, y={}, {}x{}",
                server_drawable,
                x,
                y,
                width,
                height
            );
        }

        Ok(())
    }

    fn fill_rectangle(
        &mut self,
        drawable: BackendDrawable,
        gc: &BackendGC,
        x: i16,
        y: i16,
        width: u16,
        height: u16,
    ) -> BackendResult<()> {
        // Get server drawable ID
        let server_drawable = match drawable {
            BackendDrawable::Window(w) => *self
                .window_map
                .lock()
                .unwrap()
                .get(&w.0)
                .ok_or("Window not found")?,
            BackendDrawable::Pixmap(p) => {
                let map = self.pixmap_map.lock().unwrap();
                log::debug!(
                    "fill_rectangle: looking up backend pixmap {}, map has {} entries: {:?}",
                    p,
                    map.len(),
                    map.keys().collect::<Vec<_>>()
                );
                *map.get(&p).ok_or_else(|| {
                    format!(
                        "Pixmap not found: backend_id={}, available={:?}",
                        p,
                        map.keys().collect::<Vec<_>>()
                    )
                })?
            }
        };

        // Create or get GC on server
        // For simplicity, create a temporary GC for each draw call
        let gc_id = self.alloc_gc_id();
        self.create_server_gc(server_drawable, gc_id, gc)?;

        // Build PolyFillRectangle request (opcode 70)
        // Format: opcode(1), pad(1), length(2), drawable(4), gc(4), rectangles(8 each)
        // Length = 3 + 2*n words where n = number of rectangles
        let mut req = Vec::new();
        req.push(70); // Opcode: PolyFillRectangle
        req.push(0); // Padding
        req.extend_from_slice(&5u16.to_le_bytes()); // Length: 5 words = 20 bytes (1 rectangle)
        req.extend_from_slice(&server_drawable.to_le_bytes()); // drawable
        req.extend_from_slice(&gc_id.to_le_bytes()); // gc
        req.extend_from_slice(&x.to_le_bytes()); // x
        req.extend_from_slice(&y.to_le_bytes()); // y
        req.extend_from_slice(&width.to_le_bytes()); // width
        req.extend_from_slice(&height.to_le_bytes()); // height

        self.send_request(&req)?;
        self.free_server_gc(gc_id)?;

        if self.debug {
            log::debug!(
                "Filled rectangle: drawable=0x{:x}, gc=0x{:x}, fg=0x{:x}, x={}, y={}, {}x{}",
                server_drawable,
                gc_id,
                gc.foreground,
                x,
                y,
                width,
                height
            );
        }

        Ok(())
    }

    fn draw_line(
        &mut self,
        drawable: BackendDrawable,
        gc: &BackendGC,
        x1: i16,
        y1: i16,
        x2: i16,
        y2: i16,
    ) -> BackendResult<()> {
        // Get server drawable ID
        let server_drawable = match drawable {
            BackendDrawable::Window(w) => *self
                .window_map
                .lock()
                .unwrap()
                .get(&w.0)
                .ok_or("Window not found")?,
            BackendDrawable::Pixmap(p) => *self
                .pixmap_map
                .lock()
                .unwrap()
                .get(&p)
                .ok_or("Pixmap not found")?,
        };

        let gc_id = self.alloc_gc_id();
        self.create_server_gc(server_drawable, gc_id, gc)?;

        // Build PolySegment request (opcode 66) for a single line segment
        let mut req = Vec::new();
        req.push(66); // Opcode: PolySegment
        req.push(0); // Padding
        req.extend_from_slice(&5u16.to_le_bytes()); // Length: 5 words (header + 1 segment)
        req.extend_from_slice(&server_drawable.to_le_bytes());
        req.extend_from_slice(&gc_id.to_le_bytes());
        req.extend_from_slice(&x1.to_le_bytes());
        req.extend_from_slice(&y1.to_le_bytes());
        req.extend_from_slice(&x2.to_le_bytes());
        req.extend_from_slice(&y2.to_le_bytes());

        self.send_request(&req)?;
        self.free_server_gc(gc_id)?;

        if self.debug {
            log::debug!(
                "Drew line: drawable=0x{:x}, ({},{}) to ({},{})",
                server_drawable,
                x1,
                y1,
                x2,
                y2
            );
        }

        Ok(())
    }

    fn draw_points(
        &mut self,
        drawable: BackendDrawable,
        gc: &BackendGC,
        points: &[Point],
    ) -> BackendResult<()> {
        if points.is_empty() {
            return Ok(());
        }

        // Get server drawable ID
        let server_drawable = match drawable {
            BackendDrawable::Window(w) => *self
                .window_map
                .lock()
                .unwrap()
                .get(&w.0)
                .ok_or("Window not found")?,
            BackendDrawable::Pixmap(p) => *self
                .pixmap_map
                .lock()
                .unwrap()
                .get(&p)
                .ok_or("Pixmap not found")?,
        };

        let gc_id = self.alloc_gc_id();
        self.create_server_gc(server_drawable, gc_id, gc)?;

        // Build PolyPoint request (opcode 64)
        let mut req = Vec::new();
        req.push(64); // Opcode: PolyPoint
        req.push(0); // Coordinate mode: Origin
        let length = 3 + points.len() as u16; // header + points
        req.extend_from_slice(&length.to_le_bytes());
        req.extend_from_slice(&server_drawable.to_le_bytes());
        req.extend_from_slice(&gc_id.to_le_bytes());

        for point in points {
            req.extend_from_slice(&point.x.to_le_bytes());
            req.extend_from_slice(&point.y.to_le_bytes());
        }

        self.send_request(&req)?;
        self.free_server_gc(gc_id)?;

        if self.debug {
            log::debug!(
                "Drew {} points: drawable=0x{:x}",
                points.len(),
                server_drawable
            );
        }

        Ok(())
    }

    fn draw_text(
        &mut self,
        drawable: BackendDrawable,
        gc: &BackendGC,
        x: i16,
        y: i16,
        text: &str,
    ) -> BackendResult<()> {
        // Use the GC's font (falling back to "fixed")
        let font_id = match self.text_font_for(gc) {
            Some(id) => id,
            None => return Ok(()), // No font available, silently skip
        };

        if text.is_empty() {
            return Ok(());
        }

        // Get server drawable ID
        let server_drawable = match drawable {
            BackendDrawable::Window(w) => *self
                .window_map
                .lock()
                .unwrap()
                .get(&w.0)
                .ok_or("Window not found")?,
            BackendDrawable::Pixmap(p) => *self
                .pixmap_map
                .lock()
                .unwrap()
                .get(&p)
                .ok_or("Pixmap not found")?,
        };

        // Create GC with font
        let gc_id = self.alloc_gc_id();
        self.create_server_gc_with_font(server_drawable, gc_id, gc, Some(font_id))?;
        self.send_request(&image_text_request(server_drawable, gc_id, x, y, text))?;
        self.free_server_gc(gc_id)?;

        if self.debug {
            log::debug!(
                "Drew text: drawable=0x{:x}, ({},{}) \"{}\"",
                server_drawable,
                x,
                y,
                text
            );
        }

        Ok(())
    }

    fn draw_poly_text(
        &mut self,
        drawable: BackendDrawable,
        gc: &BackendGC,
        x: i16,
        y: i16,
        text: &str,
    ) -> BackendResult<()> {
        let Some(font_id) = self.text_font_for(gc) else {
            return Ok(());
        };
        if text.is_empty() {
            return Ok(());
        }
        let server_drawable = match drawable {
            BackendDrawable::Window(w) => *self
                .window_map
                .lock()
                .unwrap()
                .get(&w.0)
                .ok_or("Window not found")?,
            BackendDrawable::Pixmap(p) => *self
                .pixmap_map
                .lock()
                .unwrap()
                .get(&p)
                .ok_or("Pixmap not found")?,
        };
        // PolyText upstream: glyphs only, through the GC function and fill
        let gc_id = self.alloc_gc_id();
        self.create_server_gc_with_font(server_drawable, gc_id, gc, Some(font_id))?;
        self.send_request(&poly_text_request(server_drawable, gc_id, x, y, text))?;
        self.free_server_gc(gc_id)?;
        Ok(())
    }

    fn draw_arcs(
        &mut self,
        drawable: BackendDrawable,
        gc: &BackendGC,
        arcs: &[crate::protocol::Arc],
    ) -> BackendResult<()> {
        if arcs.is_empty() {
            return Ok(());
        }

        // Get server drawable ID
        let server_drawable = match drawable {
            BackendDrawable::Window(w) => *self
                .window_map
                .lock()
                .unwrap()
                .get(&w.0)
                .ok_or("Window not found")?,
            BackendDrawable::Pixmap(p) => *self
                .pixmap_map
                .lock()
                .unwrap()
                .get(&p)
                .ok_or("Pixmap not found")?,
        };

        let gc_id = self.alloc_gc_id();
        self.create_server_gc(server_drawable, gc_id, gc)?;

        // Build PolyArc request (opcode 68)
        // Each arc is 12 bytes (x, y, width, height, angle1, angle2)
        let mut req = Vec::new();
        req.push(68); // Opcode: PolyArc
        req.push(0); // Padding
        let length = 3 + (arcs.len() * 3) as u16; // header + arcs (each arc is 3 words = 12 bytes)
        req.extend_from_slice(&length.to_le_bytes());
        req.extend_from_slice(&server_drawable.to_le_bytes());
        req.extend_from_slice(&gc_id.to_le_bytes());

        for arc in arcs {
            req.extend_from_slice(&arc.x.to_le_bytes());
            req.extend_from_slice(&arc.y.to_le_bytes());
            req.extend_from_slice(&arc.width.to_le_bytes());
            req.extend_from_slice(&arc.height.to_le_bytes());
            req.extend_from_slice(&arc.angle1.to_le_bytes());
            req.extend_from_slice(&arc.angle2.to_le_bytes());
        }

        self.send_request(&req)?;
        self.free_server_gc(gc_id)?;

        if self.debug {
            log::debug!("Drew {} arcs: drawable=0x{:x}", arcs.len(), server_drawable);
        }

        Ok(())
    }

    fn fill_arcs(
        &mut self,
        drawable: BackendDrawable,
        gc: &BackendGC,
        arcs: &[crate::protocol::Arc],
    ) -> BackendResult<()> {
        if arcs.is_empty() {
            return Ok(());
        }

        // Get server drawable ID
        let server_drawable = match drawable {
            BackendDrawable::Window(w) => *self
                .window_map
                .lock()
                .unwrap()
                .get(&w.0)
                .ok_or("Window not found")?,
            BackendDrawable::Pixmap(p) => *self
                .pixmap_map
                .lock()
                .unwrap()
                .get(&p)
                .ok_or("Pixmap not found")?,
        };

        let gc_id = self.alloc_gc_id();
        self.create_server_gc(server_drawable, gc_id, gc)?;

        // Build PolyFillArc request (opcode 71)
        let mut req = Vec::new();
        req.push(71); // Opcode: PolyFillArc
        req.push(0); // Padding
        let length = 3 + (arcs.len() * 3) as u16;
        req.extend_from_slice(&length.to_le_bytes());
        req.extend_from_slice(&server_drawable.to_le_bytes());
        req.extend_from_slice(&gc_id.to_le_bytes());

        for arc in arcs {
            req.extend_from_slice(&arc.x.to_le_bytes());
            req.extend_from_slice(&arc.y.to_le_bytes());
            req.extend_from_slice(&arc.width.to_le_bytes());
            req.extend_from_slice(&arc.height.to_le_bytes());
            req.extend_from_slice(&arc.angle1.to_le_bytes());
            req.extend_from_slice(&arc.angle2.to_le_bytes());
        }

        self.send_request(&req)?;
        self.free_server_gc(gc_id)?;

        if self.debug {
            log::debug!(
                "Filled {} arcs: drawable=0x{:x}",
                arcs.len(),
                server_drawable
            );
        }

        Ok(())
    }

    fn fill_polygon(
        &mut self,
        drawable: BackendDrawable,
        gc: &BackendGC,
        points: &[crate::protocol::Point],
    ) -> BackendResult<()> {
        if points.is_empty() {
            return Ok(());
        }

        // Get server drawable ID
        let server_drawable = match drawable {
            BackendDrawable::Window(w) => *self
                .window_map
                .lock()
                .unwrap()
                .get(&w.0)
                .ok_or("Window not found")?,
            BackendDrawable::Pixmap(p) => *self
                .pixmap_map
                .lock()
                .unwrap()
                .get(&p)
                .ok_or("Pixmap not found")?,
        };

        let gc_id = self.alloc_gc_id();
        self.create_server_gc(server_drawable, gc_id, gc)?;

        // Build FillPoly request (opcode 69)
        let mut req = Vec::new();
        req.push(69); // Opcode: FillPoly
        req.push(0); // Padding
        let length = 4 + points.len() as u16; // header (4 words) + points
        req.extend_from_slice(&length.to_le_bytes());
        req.extend_from_slice(&server_drawable.to_le_bytes());
        req.extend_from_slice(&gc_id.to_le_bytes());
        req.push(2); // shape = Convex
        req.push(0); // coordinate mode = Origin
        req.extend_from_slice(&[0, 0]); // padding

        for point in points {
            req.extend_from_slice(&point.x.to_le_bytes());
            req.extend_from_slice(&point.y.to_le_bytes());
        }

        self.send_request(&req)?;
        self.free_server_gc(gc_id)?;

        if self.debug {
            log::debug!(
                "Filled polygon with {} points: drawable=0x{:x}",
                points.len(),
                server_drawable
            );
        }

        Ok(())
    }

    fn copy_area(
        &mut self,
        src: BackendDrawable,
        dst: BackendDrawable,
        gc: &BackendGC,
        src_x: i16,
        src_y: i16,
        width: u16,
        height: u16,
        dst_x: i16,
        dst_y: i16,
    ) -> BackendResult<()> {
        let server_src = self.server_drawable(src, "Source")?;
        let server_dst = self.server_drawable(dst, "Destination")?;

        let gc_id = self.alloc_gc_id();
        self.create_server_gc(server_dst, gc_id, gc)?;

        // Build CopyArea request (opcode 62)
        // Format: opcode(1), pad(1), length(2), src(4), dst(4), gc(4),
        //         src_x(2), src_y(2), dst_x(2), dst_y(2), width(2), height(2)
        let mut req = Vec::new();
        req.push(62); // Opcode: CopyArea
        req.push(0); // Padding
        req.extend_from_slice(&7u16.to_le_bytes()); // Length: 7 words = 28 bytes
        req.extend_from_slice(&server_src.to_le_bytes());
        req.extend_from_slice(&server_dst.to_le_bytes());
        req.extend_from_slice(&gc_id.to_le_bytes());
        req.extend_from_slice(&src_x.to_le_bytes());
        req.extend_from_slice(&src_y.to_le_bytes());
        req.extend_from_slice(&dst_x.to_le_bytes());
        req.extend_from_slice(&dst_y.to_le_bytes());
        req.extend_from_slice(&width.to_le_bytes());
        req.extend_from_slice(&height.to_le_bytes());

        self.send_request(&req)?;
        self.free_server_gc(gc_id)?;

        if self.debug {
            log::debug!(
                "CopyArea: src=0x{:x} ({},{}) -> dst=0x{:x} ({},{}), {}x{}",
                server_src,
                src_x,
                src_y,
                server_dst,
                dst_x,
                dst_y,
                width,
                height
            );
        }

        Ok(())
    }

    fn copy_plane(
        &mut self,
        src: BackendDrawable,
        dst: BackendDrawable,
        gc: &BackendGC,
        src_x: i16,
        src_y: i16,
        width: u16,
        height: u16,
        dst_x: i16,
        dst_y: i16,
        plane: u32,
    ) -> BackendResult<()> {
        let server_src = self.server_drawable(src, "Source")?;
        let server_dst = self.server_drawable(dst, "Destination")?;
        let gc_id = self.alloc_gc_id();
        self.create_server_gc(server_dst, gc_id, gc)?;
        self.send_request(&copy_plane_request(
            server_src, server_dst, gc_id, src_x, src_y, dst_x, dst_y, width, height, plane,
        ))?;
        self.free_server_gc(gc_id)?;
        Ok(())
    }

    fn create_pixmap(&mut self, width: u16, height: u16, depth: u8) -> BackendResult<usize> {
        // Allocate IDs
        let our_id = self.next_resource_id;
        self.next_resource_id += 1;
        let server_pid = self.allocate_server_resource_id();

        // Get root window as the drawable reference
        let root_drawable = if let Some(ref setup) = self.setup_info {
            setup.roots[0].root.id().get()
        } else {
            return Err("Not initialized".into());
        };

        // Build CreatePixmap request (opcode 53)
        // Format: depth(1), opcode(1), length(2), pid(4), drawable(4), width(2), height(2)
        let mut req = vec![0u8; 16];
        req[0] = 53; // Opcode: CreatePixmap
        req[1] = depth; // depth in header byte
        req[2..4].copy_from_slice(&4u16.to_le_bytes()); // Length: 4 words
        req[4..8].copy_from_slice(&server_pid.to_le_bytes());
        req[8..12].copy_from_slice(&root_drawable.to_le_bytes());
        req[12..14].copy_from_slice(&width.to_le_bytes());
        req[14..16].copy_from_slice(&height.to_le_bytes());

        self.send_request(&req)?;

        // Store the mapping
        self.pixmap_map.lock().unwrap().insert(our_id, server_pid);

        if self.debug {
            log::debug!(
                "Created X11 pixmap: our_id={}, server_pid=0x{:x}, {}x{}, depth={}",
                our_id,
                server_pid,
                width,
                height,
                depth
            );
        }

        Ok(our_id)
    }

    fn free_pixmap(&mut self, pixmap: usize) -> BackendResult<()> {
        // Get and remove the server pixmap ID
        let server_pid = self
            .pixmap_map
            .lock()
            .unwrap()
            .remove(&pixmap)
            .ok_or("Pixmap not found")?;

        // Build FreePixmap request (opcode 54)
        let mut req = vec![0u8; 8];
        req[0] = 54; // Opcode: FreePixmap
        req[1] = 0; // unused
        req[2..4].copy_from_slice(&2u16.to_le_bytes()); // Length: 2 words
        req[4..8].copy_from_slice(&server_pid.to_le_bytes());

        self.send_request(&req)?;

        if self.debug {
            log::debug!(
                "Freed X11 pixmap: our_id={}, server_pid=0x{:x}",
                pixmap,
                server_pid
            );
        }

        Ok(())
    }

    fn put_image(
        &mut self,
        drawable: BackendDrawable,
        gc: &BackendGC,
        width: u16,
        height: u16,
        dst_x: i16,
        dst_y: i16,
        depth: u8,
        format: u8,
        data: &[u8],
    ) -> BackendResult<()> {
        // Get server drawable ID
        let server_drawable = match drawable {
            BackendDrawable::Window(w) => *self
                .window_map
                .lock()
                .unwrap()
                .get(&w.0)
                .ok_or("Window not found")?,
            BackendDrawable::Pixmap(p) => *self
                .pixmap_map
                .lock()
                .unwrap()
                .get(&p)
                .ok_or("Pixmap not found")?,
        };

        let gc_id = self.alloc_gc_id();
        self.create_server_gc(server_drawable, gc_id, gc)?;

        // PutImage requests (opcode 72) no larger than the upstream maximum
        // request length: the image is sent in bands of whole rows
        let max_bytes = self
            .setup_info
            .as_ref()
            .map(|s| s.maximum_request_length as usize * 4)
            .unwrap_or(65535 * 4);
        let mut req = Vec::new();
        for (band_y, band_h, band) in put_image_bands(height, depth, format, data, max_bytes - 24) {
            put_image_request(
                &mut req,
                server_drawable,
                gc_id,
                format,
                width,
                band_h,
                dst_x,
                dst_y.saturating_add(band_y as i16),
                depth,
                &band,
            );
        }

        self.send_request(&req)?;
        self.free_server_gc(gc_id)?;

        if self.debug {
            log::debug!(
                "PutImage: drawable=0x{:x}, {}x{} at ({},{}), depth={}, format={}, {} bytes",
                server_drawable,
                width,
                height,
                dst_x,
                dst_y,
                depth,
                format,
                data.len()
            );
        }

        Ok(())
    }

    /// `-show-root`: the root mirror window shows the root contents as its
    /// background; it is created on the first call, follows the pixmap
    /// (reallocated on screen resizes) and is cleared to repaint it
    fn show_root(&mut self, pixmap: usize, width: u16, height: u16) -> BackendResult<()> {
        if !self.show_root {
            return Ok(());
        }
        let upstream = self
            .server_pixmap_id(Some(pixmap))
            .ok_or("Unknown root contents pixmap")?;
        let wid = match self.root_mirror {
            None => {
                let wid = self.create_root_mirror(upstream, width, height)?;
                log::info!(
                    "Showing the root window contents (upstream window 0x{:x})",
                    wid
                );
                wid
            }
            Some((wid, p, w, h)) => {
                if p != upstream {
                    self.send_request(&change_window_attribute_request(wid, 0x1, upstream))?;
                }
                if (w, h) != (width, height) {
                    let config = WindowConfig {
                        x: None,
                        y: None,
                        width: Some(width),
                        height: Some(height),
                        border_width: None,
                        stack_mode: None,
                    };
                    self.send_request(&configure_window_request(wid, &config))?;
                }
                wid
            }
        };
        self.root_mirror = Some((wid, upstream, width, height));
        self.send_request(&clear_area_request(wid, 0, 0, 0, 0))?;
        self.flush()
    }

    /// The upstream server returns the children's contents in GetImage
    /// of a window
    fn window_images_include_inferiors(&self) -> bool {
        true
    }

    fn get_image(
        &mut self,
        drawable: BackendDrawable,
        x: i16,
        y: i16,
        width: u16,
        height: u16,
        plane_mask: u32,
        format: u8,
    ) -> BackendResult<(u8, u32, Vec<u8>)> {
        // Get server drawable ID
        let server_drawable = match drawable {
            BackendDrawable::Window(w) => *self
                .window_map
                .lock()
                .unwrap()
                .get(&w.0)
                .ok_or("Window not found")?,
            BackendDrawable::Pixmap(p) => *self
                .pixmap_map
                .lock()
                .unwrap()
                .get(&p)
                .ok_or("Pixmap not found")?,
        };

        // Build GetImage request (opcode 73)
        // Format: opcode(1), format(1), length(2), drawable(4), x(2), y(2), width(2), height(2), plane_mask(4)
        let mut req = Vec::new();
        req.push(73); // Opcode: GetImage
        req.push(format); // format: 1=XYPixmap, 2=ZPixmap
        req.extend_from_slice(&5u16.to_le_bytes()); // Length: 5 words = 20 bytes
        req.extend_from_slice(&server_drawable.to_le_bytes());
        req.extend_from_slice(&x.to_le_bytes());
        req.extend_from_slice(&y.to_le_bytes());
        req.extend_from_slice(&width.to_le_bytes());
        req.extend_from_slice(&height.to_le_bytes());
        req.extend_from_slice(&plane_mask.to_le_bytes());

        // Send request and get reply
        let reply = self.send_request_with_reply(&req)?;

        // GetImage reply format:
        // header[0] = 1 (reply type)
        // header[1] = depth
        // header[2..4] = sequence
        // header[4..8] = length (additional data in 4-byte units)
        // header[8..12] = visual
        // header[12..32] = padding
        // data follows header

        if reply.len() < 32 {
            return Err("GetImage reply too short".into());
        }

        let depth = reply[1];
        let visual = u32::from_le_bytes([reply[8], reply[9], reply[10], reply[11]]);

        // Extract image data (skip 32-byte header)
        let image_data = reply[32..].to_vec();

        if self.debug {
            log::debug!(
                "GetImage: drawable=0x{:x}, ({},{}) {}x{}, depth={}, visual=0x{:x}, {} bytes",
                server_drawable,
                x,
                y,
                width,
                height,
                depth,
                visual,
                image_data.len()
            );
        }

        Ok((depth, visual, image_data))
    }

    fn poll_events(&mut self) -> BackendResult<Vec<BackendEvent>> {
        // Collect raw event buffers first to avoid borrow issues
        let mut raw_events: Vec<[u8; 32]> = self.pending_events.drain(..).collect();

        if let Some(ref mut conn) = self.connection {
            // Set non-blocking temporarily
            conn.set_nonblocking(true)
                .map_err(|e| format!("Failed to set non-blocking: {}", e))?;

            loop {
                let mut buf = [0u8; 32];
                match conn.read_exact(&mut buf) {
                    Ok(()) => {
                        raw_events.push(buf);
                    }
                    Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        break; // No more events
                    }
                    Err(_) => {
                        break; // Error, stop reading
                    }
                }
            }

            // Restore blocking mode
            conn.set_nonblocking(false)
                .map_err(|e| format!("Failed to restore blocking: {}", e))?;
        }

        let clipboard_events = self.clip_filter_events(&mut raw_events);
        let screen_events = self.root_resizes(&raw_events);

        // Now parse the events (no longer holding mutable borrow)
        let mut events: Vec<BackendEvent> = raw_events
            .iter()
            .filter_map(|buf| self.parse_x11_event(buf))
            .collect();
        events.extend(clipboard_events);
        events.extend(screen_events);

        Ok(events)
    }

    fn flush(&mut self) -> BackendResult<()> {
        if let Some(stream) = &mut self.connection {
            stream.flush().map_err(|e| format!("Flush failed: {}", e))?;
        }
        Ok(())
    }

    fn wait_for_event(&mut self) -> BackendResult<BackendEvent> {
        while let Some(buf) = self.pending_events.pop_front() {
            if let Some(event) = self.parse_x11_event(&buf) {
                return Ok(event);
            }
        }
        if let Some(ref mut conn) = self.connection {
            let mut buf = [0u8; 32];
            conn.read_exact(&mut buf)
                .map_err(|e| format!("Failed to read event: {}", e))?;

            if let Some(event) = self.parse_x11_event(&buf) {
                return Ok(event);
            }
        }
        Err("No event available".into())
    }

    fn list_system_fonts(&mut self) -> BackendResult<Vec<BackendFontInfo>> {
        if self.connection.is_none() {
            return Ok(Vec::new());
        }

        // Build ListFonts request (opcode 49)
        // Format: opcode(1), unused(1), length(2), max_names(2), pattern_length(2), pattern(...)
        let pattern = "-*-*-*-*-*-*-*-*-*-*-*-*-*-*";
        let pattern_bytes = pattern.as_bytes();
        let padded_len = (pattern_bytes.len() + 3) & !3;
        let total_len = (8 + padded_len) / 4;

        let mut req = Vec::new();
        req.push(49); // Opcode: ListFonts
        req.push(0); // Unused
        req.extend_from_slice(&(total_len as u16).to_le_bytes()); // Length
        req.extend_from_slice(&1000u16.to_le_bytes()); // max-names: up to 1000 fonts
        req.extend_from_slice(&(pattern_bytes.len() as u16).to_le_bytes()); // pattern length
        req.extend_from_slice(pattern_bytes);
        // Pad to 4-byte boundary
        while req.len() < 8 + padded_len {
            req.push(0);
        }

        let reply = self.send_request_with_reply(&req)?;

        // Parse ListFonts reply
        // Format: reply(1), unused(1), sequence(2), length(4), num_fonts(2), unused(22), names...
        if reply.len() < 32 {
            return Err("Invalid ListFonts reply".into());
        }

        let num_fonts = u16::from_le_bytes([reply[8], reply[9]]) as usize;

        if self.debug {
            log::debug!("X11 server returned {} fonts", num_fonts);
        }

        let mut fonts = Vec::new();
        let mut offset = 32; // Start after header

        for _ in 0..num_fonts {
            if offset >= reply.len() {
                break;
            }

            // Each name is: length(1), name(length)
            let name_len = reply[offset] as usize;
            offset += 1;

            if offset + name_len > reply.len() {
                break;
            }

            if let Ok(font_name) = std::str::from_utf8(&reply[offset..offset + name_len]) {
                if let Some(font_info) = Self::parse_xlfd(font_name) {
                    fonts.push(font_info);
                }
            }
            offset += name_len;
        }

        if self.debug {
            log::debug!("Parsed {} valid XLFD fonts from X server", fonts.len());
        }

        Ok(fonts)
    }

    fn query_font_metrics(&mut self, font_name: &str) -> BackendResult<Option<BackendFontInfo>> {
        if self.connection.is_none() {
            return Ok(None);
        }

        // Opening a missing font makes the upstream server answer with an
        // asynchronous error; check first so no error is ever generated
        if !self.upstream_font_exists(font_name)? {
            return Ok(None);
        }

        // Allocate a temporary font ID for querying
        let font_id = self.allocate_server_resource_id();

        // Step 1: Open the font on the upstream X server (opcode 45)
        self.send_request(&open_font_request(font_id, font_name.as_bytes()))?;

        // Step 2: Query the font (opcode 47)
        let mut query_req = Vec::new();
        query_req.push(47); // Opcode: QueryFont
        query_req.push(0); // Padding
        query_req.extend_from_slice(&2u16.to_le_bytes()); // Length: 2 words
        query_req.extend_from_slice(&font_id.to_le_bytes());

        let reply = match self.send_request_with_reply(&query_req) {
            Ok(r) => r,
            Err(e) => {
                if self.debug {
                    log::debug!("QueryFont failed for '{}': {}", font_name, e);
                }
                // Try to close the font even if query failed
                let _ = self.close_upstream_font(font_id);
                return Ok(None);
            }
        };

        // Parse QueryFont reply
        // Format (first 60 bytes):
        // reply(1), unused(1), sequence(2), length(4)
        // min_bounds: left_side_bearing(2), right_side_bearing(2), character_width(2), ascent(2), descent(2), attributes(2) = 12 bytes
        // unused(4)
        // max_bounds: same 12 bytes
        // unused(4)
        // min_char_or_byte2(2), max_char_or_byte2(2), default_char(2)
        // n_properties(2), draw_direction(1), min_byte1(1), max_byte1(1), all_chars_exist(1)
        // font_ascent(2), font_descent(2), n_char_infos(4)
        // Then: properties(8*n) and char_infos(12*n)

        if reply.len() < 60 {
            if self.debug {
                log::debug!("QueryFont reply too short: {} bytes", reply.len());
            }
            let _ = self.close_upstream_font(font_id);
            return Ok(None);
        }

        // Extract metrics from reply
        // min_bounds starts at offset 8
        let min_char_width = i16::from_le_bytes([reply[12], reply[13]]);
        // max_bounds starts at offset 24
        let max_char_width = i16::from_le_bytes([reply[28], reply[29]]);
        // font_ascent at offset 52
        let font_ascent = i16::from_le_bytes([reply[52], reply[53]]);
        // font_descent at offset 54
        let font_descent = i16::from_le_bytes([reply[54], reply[55]]);
        // min_char_or_byte2 at offset 40
        let min_char = u16::from_le_bytes([reply[40], reply[41]]);
        // max_char_or_byte2 at offset 42
        let max_char = u16::from_le_bytes([reply[42], reply[43]]);

        // Step 3: Close the font (opcode 46)
        let _ = self.close_upstream_font(font_id);

        // Calculate average character width
        let avg_char_width = ((min_char_width as i32 + max_char_width as i32) / 2) as u16;

        // Try to parse XLFD name for additional info
        let (family, weight, slant, pixel_size, point_size, registry, encoding) =
            if let Some(parsed) = Self::parse_xlfd(font_name) {
                (
                    parsed.family,
                    parsed.weight,
                    parsed.slant,
                    parsed.pixel_size,
                    parsed.point_size,
                    parsed.registry,
                    parsed.encoding,
                )
            } else {
                // Extract family from simple font name
                (
                    font_name.to_string(),
                    "medium".to_string(),
                    "r".to_string(),
                    (font_ascent + font_descent) as u16,
                    ((font_ascent + font_descent) as u16) * 10,
                    "iso8859".to_string(),
                    "1".to_string(),
                )
            };

        if self.debug {
            log::debug!(
                "QueryFont '{}': ascent={}, descent={}, char_width={}, min_char={}, max_char={}",
                font_name,
                font_ascent,
                font_descent,
                avg_char_width,
                min_char,
                max_char
            );
        }

        Ok(Some(BackendFontInfo {
            xlfd_name: font_name.to_string(),
            family,
            weight,
            slant,
            pixel_size,
            point_size,
            char_width: avg_char_width,
            ascent: font_ascent,
            descent: font_descent,
            registry,
            encoding,
        }))
    }

    /// The upstream server's font names (ListFonts passthrough)
    fn list_font_names(
        &mut self,
        pattern: &str,
        max_names: u16,
    ) -> BackendResult<Option<Vec<String>>> {
        if self.connection.is_none() {
            return Ok(None);
        }
        let reply =
            self.send_request_with_reply(&Self::font_pattern_request(49, pattern, max_names))?;
        if reply.len() < 32 {
            return Ok(None);
        }
        let count = u16::from_le_bytes([reply[8], reply[9]]) as usize;
        let mut names = Vec::with_capacity(count);
        let mut o = 32;
        for _ in 0..count {
            let Some(&len) = reply.get(o) else { break };
            let Some(bytes) = reply.get(o + 1..o + 1 + len as usize) else {
                break;
            };
            names.push(String::from_utf8_lossy(bytes).into_owned());
            o += 1 + len as usize;
        }
        Ok(Some(names))
    }

    /// The upstream server's ListFontsWithInfo replies (font info and
    /// properties; no per-character metrics)
    fn list_fonts_with_info(
        &mut self,
        pattern: &str,
        max_names: u16,
    ) -> BackendResult<Option<Vec<(String, FontMetrics)>>> {
        if self.connection.is_none() {
            return Ok(None);
        }
        self.send_request(&Self::font_pattern_request(50, pattern, max_names))?;
        self.flush()?;
        // Read every reply before resolving property atoms: GetAtomName
        // requests must not be interleaved with the reply series
        let mut raw = Vec::new();
        loop {
            let reply = self.read_reply()?;
            let name_len = reply[1] as usize;
            if name_len == 0 {
                break; // last-reply indicator
            }
            // Same layout as QueryFont with no CHARINFOs; the name follows
            // the properties
            let mut as_query = reply.clone();
            as_query[56..60].copy_from_slice(&0u32.to_le_bytes());
            let Some((metrics, raw_props)) = parse_query_font_reply(&as_query) else {
                continue;
            };
            let name_at = 60 + raw_props.len() * 8;
            let Some(name) = reply.get(name_at..name_at + name_len) else {
                continue;
            };
            let name = String::from_utf8_lossy(name).into_owned();
            raw.push((name, metrics, raw_props));
        }
        let mut fonts = Vec::with_capacity(raw.len());
        for (name, mut metrics, raw_props) in raw {
            metrics.properties = self.resolve_font_properties(raw_props)?;
            fonts.push((name, metrics));
        }
        Ok(Some(fonts))
    }

    /// The upstream server's QueryFont data for `font_name` (the font text
    /// is drawn with), properties included
    fn query_font(&mut self, font_name: &str) -> BackendResult<Option<FontMetrics>> {
        if self.connection.is_none() {
            return Ok(None);
        }
        // Already open (OpenFont): query it directly
        if let Some(&(id, _)) = self.upstream_fonts.get(&font_name.to_ascii_lowercase()) {
            return self.query_upstream_font(id);
        }
        // Opening a missing font makes the upstream server send an
        // asynchronous error; check first
        if !self.upstream_font_exists(font_name)? {
            return Ok(None);
        }
        let id = self.allocate_server_resource_id();
        self.send_request(&open_font_request(id, font_name.as_bytes()))?;
        let metrics = self.query_upstream_font(id);
        let _ = self.close_upstream_font(id);
        metrics
    }

    fn open_font(&mut self, font_id: u32, name: &str) -> BackendResult<()> {
        if self.connection.is_none() {
            return Ok(());
        }
        // A reused client XID replaces the previous font
        self.close_font(font_id)?;
        let key = name.to_ascii_lowercase();
        let upstream = match self.upstream_fonts.get_mut(&key) {
            Some((id, refs)) => {
                *refs += 1;
                *id
            }
            None => {
                if !self.upstream_font_exists(name)? {
                    if self.debug {
                        log::debug!("Font '{}' not found upstream; text uses 'fixed'", name);
                    }
                    return Ok(());
                }
                let id = self.allocate_server_resource_id();
                self.send_request(&open_font_request(id, name.as_bytes()))?;
                self.upstream_fonts.insert(key, (id, 1));
                id
            }
        };
        self.fonts.insert(font_id, upstream);
        if self.debug {
            log::debug!(
                "Font 0x{:x} '{}' -> upstream font 0x{:x}",
                font_id,
                name,
                upstream
            );
        }
        Ok(())
    }

    fn close_font(&mut self, font_id: u32) -> BackendResult<()> {
        let Some(upstream) = self.fonts.remove(&font_id) else {
            return Ok(());
        };
        let key = self
            .upstream_fonts
            .iter()
            .find(|(_, &(id, _))| id == upstream)
            .map(|(k, _)| k.clone());
        if let Some(key) = key {
            let refs = &mut self.upstream_fonts.get_mut(&key).unwrap().1;
            *refs -= 1;
            if *refs == 0 {
                self.upstream_fonts.remove(&key);
                self.close_upstream_font(upstream)?;
            }
        }
        Ok(())
    }

    fn create_standard_cursor(
        &mut self,
        cursor_shape: StandardCursor,
    ) -> BackendResult<BackendCursor> {
        self.create_glyph_cursor(cursor_shape, CursorColor::BLACK, CursorColor::WHITE)
    }

    fn create_glyph_cursor(
        &mut self,
        cursor_shape: StandardCursor,
        foreground: CursorColor,
        background: CursorColor,
    ) -> BackendResult<BackendCursor> {
        if self.connection.is_none() {
            return Ok(BackendCursor::NONE);
        }

        // Ensure cursor font is opened
        self.ensure_cursor_font_opened()?;

        let source_font_id = match self.cursor_font_id {
            Some(id) => id,
            None => return Err("Cursor font not available".into()),
        };

        // Get the glyph index for this cursor shape
        let source_char = cursor_shape as u16;
        let mask_char = source_char + 1; // Mask is typically the next glyph

        // Allocate a cursor ID on the upstream server
        let server_cursor_id = self.allocate_server_resource_id();

        // CreateGlyphCursor (opcode 94)
        // Format: opcode(1), unused(1), length(2), cid(4), source_font(4), mask_font(4),
        //         source_char(2), mask_char(2), fore_red(2), fore_green(2), fore_blue(2),
        //         back_red(2), back_green(2), back_blue(2)
        let mut req = Vec::new();
        req.push(94); // Opcode: CreateGlyphCursor
        req.push(0); // Unused
        req.extend_from_slice(&8u16.to_le_bytes()); // Length: 8 words (32 bytes)
        req.extend_from_slice(&server_cursor_id.to_le_bytes());
        req.extend_from_slice(&source_font_id.to_le_bytes());
        req.extend_from_slice(&source_font_id.to_le_bytes()); // Mask font (same as source)
        req.extend_from_slice(&source_char.to_le_bytes());
        req.extend_from_slice(&mask_char.to_le_bytes());
        Self::push_cursor_colors(&mut req, foreground, background);

        self.send_request(&req)?;
        self.flush()?;

        let our_cursor_id = self.register_cursor(server_cursor_id);

        if self.debug {
            log::debug!(
                "Created cursor: our_id={}, server_id=0x{:x}, shape={:?}",
                our_cursor_id.0,
                server_cursor_id,
                cursor_shape
            );
        }

        Ok(our_cursor_id)
    }

    fn create_pixmap_cursor(
        &mut self,
        source: usize,
        mask: Option<usize>,
        foreground: CursorColor,
        background: CursorColor,
        x_hot: u16,
        y_hot: u16,
    ) -> BackendResult<BackendCursor> {
        if self.connection.is_none() {
            return Ok(BackendCursor::NONE);
        }

        let server_source = self
            .server_pixmap_id(Some(source))
            .ok_or("CreateCursor: source pixmap not found")?;
        let server_mask = match mask {
            Some(m) => self
                .server_pixmap_id(Some(m))
                .ok_or("CreateCursor: mask pixmap not found")?,
            None => 0,
        };

        let server_cursor_id = self.allocate_server_resource_id();

        // CreateCursor (opcode 93): cid(4), source(4), mask(4),
        // fore RGB(6), back RGB(6), x(2), y(2) -> 8 words
        let mut req = Vec::with_capacity(32);
        req.push(93);
        req.push(0);
        req.extend_from_slice(&8u16.to_le_bytes());
        req.extend_from_slice(&server_cursor_id.to_le_bytes());
        req.extend_from_slice(&server_source.to_le_bytes());
        req.extend_from_slice(&server_mask.to_le_bytes());
        Self::push_cursor_colors(&mut req, foreground, background);
        req.extend_from_slice(&x_hot.to_le_bytes());
        req.extend_from_slice(&y_hot.to_le_bytes());

        self.send_request(&req)?;
        self.flush()?;

        let cursor = self.register_cursor(server_cursor_id);
        if self.debug {
            log::debug!(
                "Created pixmap cursor: our_id={}, server_id=0x{:x}, source=0x{:x}, mask=0x{:x}",
                cursor.0,
                server_cursor_id,
                server_source,
                server_mask
            );
        }
        Ok(cursor)
    }

    fn recolor_cursor(
        &mut self,
        cursor: BackendCursor,
        foreground: CursorColor,
        background: CursorColor,
    ) -> BackendResult<()> {
        if self.connection.is_none() || cursor == BackendCursor::NONE {
            return Ok(());
        }
        let server_cursor_id = match self.cursor_map.lock().unwrap().get(&cursor.0) {
            Some(&id) => id,
            None => return Err("Invalid cursor handle".into()),
        };

        // RecolorCursor (opcode 96): cursor(4), fore RGB(6), back RGB(6) -> 5 words
        let mut req = Vec::with_capacity(20);
        req.push(96);
        req.push(0);
        req.extend_from_slice(&5u16.to_le_bytes());
        req.extend_from_slice(&server_cursor_id.to_le_bytes());
        Self::push_cursor_colors(&mut req, foreground, background);

        self.send_request(&req)?;
        self.flush()?;
        Ok(())
    }

    fn free_cursor(&mut self, cursor: BackendCursor) -> BackendResult<()> {
        if cursor == BackendCursor::NONE {
            return Ok(());
        }

        let server_cursor_id = {
            let mut cursor_map = self.cursor_map.lock().unwrap();
            cursor_map.remove(&cursor.0)
        };

        if let Some(server_id) = server_cursor_id {
            if self.connection.is_some() {
                // FreeCursor (opcode 95)
                let mut req = Vec::new();
                req.push(95); // Opcode: FreeCursor
                req.push(0); // Unused
                req.extend_from_slice(&2u16.to_le_bytes()); // Length: 2 words
                req.extend_from_slice(&server_id.to_le_bytes());

                self.send_request(&req)?;
            }

            if self.debug {
                log::debug!(
                    "Freed cursor: our_id={}, server_id=0x{:x}",
                    cursor.0,
                    server_id
                );
            }
        }

        Ok(())
    }

    fn set_window_cursor(
        &mut self,
        window: BackendWindow,
        cursor: BackendCursor,
    ) -> BackendResult<()> {
        if self.connection.is_none() {
            return Ok(());
        }

        let server_window_id = {
            let window_map = self.window_map.lock().unwrap();
            match window_map.get(&window.0) {
                Some(&id) => id,
                None => return Err("Invalid window handle".into()),
            }
        };

        let server_cursor_id = if cursor == BackendCursor::NONE {
            0 // None cursor
        } else {
            let cursor_map = self.cursor_map.lock().unwrap();
            match cursor_map.get(&cursor.0) {
                Some(&id) => id,
                None => return Err("Invalid cursor handle".into()),
            }
        };

        self.window_cursors.insert(window.0, server_cursor_id);
        if self.cursor_hidden && self.invisible_cursor.is_some() {
            // Hidden with the invisible-cursor fallback: applied on show
            return Ok(());
        }

        // ChangeWindowAttributes (opcode 2) with CWCursor
        // Format: opcode(1), unused(1), length(2), window(4), value_mask(4), values...
        // CWCursor mask = 0x4000
        let mut req = Vec::new();
        req.push(2); // Opcode: ChangeWindowAttributes
        req.push(0); // Unused
        req.extend_from_slice(&4u16.to_le_bytes()); // Length: 4 words (16 bytes)
        req.extend_from_slice(&server_window_id.to_le_bytes());
        req.extend_from_slice(&0x4000u32.to_le_bytes()); // CWCursor
        req.extend_from_slice(&server_cursor_id.to_le_bytes());

        self.send_request(&req)?;
        self.flush()?;

        if self.debug {
            log::debug!(
                "Set window cursor: window_id={}, server_window=0x{:x}, cursor_id=0x{:x}",
                window.0,
                server_window_id,
                server_cursor_id
            );
        }

        Ok(())
    }

    fn reparent_window(
        &mut self,
        window: BackendWindow,
        new_parent: Option<BackendWindow>,
        x: i16,
        y: i16,
    ) -> BackendResult<()> {
        let server_wid = self.server_window(window)?;
        let server_parent = match new_parent {
            Some(p) => self.server_window(p)?,
            None => self.root_id()?,
        };
        self.send_request(&reparent_window_request(server_wid, server_parent, x, y))?;
        self.flush()
    }

    fn set_window_border(
        &mut self,
        window: BackendWindow,
        width: u16,
        pixel: Option<u32>,
    ) -> BackendResult<()> {
        let server_wid = self.server_window(window)?;
        if let Some(pixel) = pixel {
            // CWBorderPixel
            self.send_request(&change_window_attribute_request(server_wid, 0x8, pixel))?;
        }
        self.send_request(&border_width_request(server_wid, width))?;
        self.flush()
    }

    fn set_window_background(
        &mut self,
        window: BackendWindow,
        background: WindowBackground,
    ) -> BackendResult<()> {
        let server_wid = self.server_window(window)?;
        // CWBackPixmap (None = 0, ParentRelative = 1, or a pixmap: the
        // upstream server keeps the pixmap alive) or CWBackPixel
        let (mask, value) = match background {
            WindowBackground::None => (0x1, 0),
            WindowBackground::ParentRelative => (0x1, 1),
            WindowBackground::Pixel(pixel) => (0x2, pixel),
            WindowBackground::Pixmap(pixmap) => (
                0x1,
                self.server_pixmap_id(Some(pixmap))
                    .ok_or("Unknown background pixmap")?,
            ),
        };
        self.send_request(&change_window_attribute_request(server_wid, mask, value))?;
        self.flush()
    }

    fn set_window_border_pixmap(
        &mut self,
        window: BackendWindow,
        pixmap: usize,
    ) -> BackendResult<()> {
        let server_wid = self.server_window(window)?;
        let server_pixmap = self
            .server_pixmap_id(Some(pixmap))
            .ok_or("Unknown border pixmap")?;
        // CWBorderPixmap: the upstream server copies the tile as needed
        self.send_request(&change_window_attribute_request(
            server_wid,
            0x4,
            server_pixmap,
        ))?;
        self.flush()
    }

    fn copy_window_border_pixmap(
        &mut self,
        window: BackendWindow,
        _parent: BackendWindow,
    ) -> BackendResult<()> {
        // Upstream windows mirror our hierarchy: CWBorderPixmap CopyFromParent
        let server_wid = self.server_window(window)?;
        self.send_request(&change_window_attribute_request(server_wid, 0x4, 0))?;
        self.flush()
    }

    fn set_window_shape(
        &mut self,
        window: BackendWindow,
        kind: ShapeKind,
        rects: Option<&[Rectangle]>,
    ) -> BackendResult<()> {
        let server_wid = self.server_window(window)?;
        let Some(major) = self.shape()? else {
            return Ok(());
        };
        self.send_request(&shape_requests(major, kind, server_wid, rects))?;
        self.flush()
    }

    fn warp_pointer(&mut self, x: i16, y: i16) -> BackendResult<()> {
        if self.connection.is_none() {
            return Ok(());
        }
        // Top-level windows sit at their X position on the upstream root:
        // root coordinates are upstream root coordinates
        let root = self.root_id()?;
        self.send_request(&warp_pointer_request(root, x, y))?;
        self.flush()
    }

    fn set_cursor_visible(&mut self, visible: bool) -> BackendResult<()> {
        if self.connection.is_none() || self.cursor_hidden != visible {
            return Ok(());
        }
        let root = self.root_id()?;
        if let Some(major) = self.xfixes()? {
            self.send_request(&xfixes_request(major, if visible { 30 } else { 29 }, root))?;
            self.cursor_hidden = !visible;
            return self.flush();
        }
        // No XFIXES upstream: put an invisible cursor on every window
        let windows: Vec<(usize, u32)> = self
            .window_map
            .lock()
            .unwrap()
            .iter()
            .map(|(&k, &v)| (k, v))
            .collect();
        let invisible = if visible {
            0
        } else {
            self.ensure_invisible_cursor()?
        };
        self.cursor_hidden = !visible;
        for (ours, server_wid) in windows {
            let cursor = if visible {
                self.window_cursors.get(&ours).copied().unwrap_or(0)
            } else {
                invisible
            };
            self.send_request(&change_window_attribute_request(server_wid, 0x4000, cursor))?;
        }
        self.flush()
    }

    /// Forward the upstream server's keymap: key events carry upstream
    /// keycodes, so GetKeyboardMapping/GetModifierMapping must describe them.
    fn clipboard_supported(&self, _selection: ClipboardSelection) -> bool {
        self.connection.is_some()
    }

    fn clipboard_set_text(
        &mut self,
        selection: ClipboardSelection,
        text: &str,
    ) -> BackendResult<()> {
        self.clip_set_text(selection, text)
    }

    fn clipboard_get_text(
        &mut self,
        selection: ClipboardSelection,
    ) -> BackendResult<Option<String>> {
        self.clip_get_text(selection)
    }

    fn clipboard_offer(&mut self, selection: ClipboardSelection) -> BackendResult<bool> {
        self.clip_offer(selection)?;
        Ok(true)
    }

    fn clipboard_provide(
        &mut self,
        selection: ClipboardSelection,
        text: Option<&str>,
    ) -> BackendResult<()> {
        self.clip_provide(selection, text)
    }

    fn clipboard_withdraw(&mut self, selection: ClipboardSelection) -> BackendResult<()> {
        self.clip_withdraw(selection)
    }

    fn keyboard_layout(&mut self) -> Option<KeyboardLayout> {
        let (min, max) = self
            .setup_info
            .as_ref()
            .map(|s| (s.min_keycode, s.max_keycode))?;
        if min == 0 || max < min {
            return None;
        }
        let count = max - min + 1;
        // GetKeyboardMapping: opcode 101, length 2, first-keycode, count
        let reply = self
            .send_request_with_reply(&[101, 0, 2, 0, min, count, 0, 0])
            .map_err(|e| log::warn!("Upstream GetKeyboardMapping failed: {}", e))
            .ok()?;
        let per = reply[1];
        let keysyms: Vec<u32> = reply[32..]
            .as_chunks::<4>()
            .0
            .iter()
            .map(|c| u32::from_le_bytes(*c))
            .collect();
        if per == 0 || keysyms.len() != count as usize * per as usize {
            return None;
        }
        // GetModifierMapping: opcode 119, length 1
        let reply = self
            .send_request_with_reply(&[119, 0, 1, 0])
            .map_err(|e| log::warn!("Upstream GetModifierMapping failed: {}", e))
            .ok()?;
        let kpm = reply[1];
        let keycodes = reply.get(32..32 + 8 * kpm as usize)?.to_vec();
        Some(KeyboardLayout {
            mapping: KeyboardMapping {
                min_keycode: min,
                keysyms_per_keycode: per,
                keysyms,
                four_level: false,
                groups: None,
            },
            modifiers: ModifierMapping {
                keycodes_per_modifier: kpm,
                keycodes,
            },
        })
    }
}

impl X11Backend {
    /// Get the parsed setup info from the real X server
    /// This is useful for debugging - we can return this to clients
    pub fn setup_info(&self) -> Option<&SetupSuccess> {
        self.setup_info.as_ref()
    }

    /// Upstream XID of a window
    fn server_window(&self, window: BackendWindow) -> BackendResult<u32> {
        self.window_map
            .lock()
            .unwrap()
            .get(&window.0)
            .copied()
            .ok_or_else(|| "Window not found".into())
    }

    /// Upstream XID of a drawable (`what` names it in the error)
    fn server_drawable(&self, drawable: BackendDrawable, what: &str) -> BackendResult<u32> {
        let id = match drawable {
            BackendDrawable::Window(w) => self.window_map.lock().unwrap().get(&w.0).copied(),
            BackendDrawable::Pixmap(p) => self.pixmap_map.lock().unwrap().get(&p).copied(),
        };
        id.ok_or_else(|| format!("{} drawable not found", what).into())
    }

    /// Upstream root window XID
    fn root_id(&self) -> BackendResult<u32> {
        self.setup_info
            .as_ref()
            .map(|s| s.roots[0].root.id().get())
            .ok_or_else(|| "Not initialized".into())
    }

    /// Major opcode of the upstream XFIXES extension (version 4+, needed
    /// for HideCursor/ShowCursor), queried once
    fn xfixes(&mut self) -> BackendResult<Option<u8>> {
        if let Some(op) = self.xfixes_opcode {
            return Ok(op);
        }
        let reply = self.send_request_with_reply(&query_extension_request("XFIXES"))?;
        let mut opcode = (reply.len() >= 10 && reply[8] != 0).then_some(reply[9]);
        if let Some(major) = opcode {
            // QueryVersion must precede other XFIXES requests
            match self.send_request_with_reply(&xfixes_request(major, 0, 4)) {
                Ok(r) if r.len() >= 12 && u32::from_le_bytes([r[8], r[9], r[10], r[11]]) >= 4 => {}
                _ => opcode = None,
            }
        }
        log::debug!("Upstream XFIXES opcode: {:?}", opcode);
        self.xfixes_opcode = Some(opcode);
        Ok(opcode)
    }

    /// Major opcode of the upstream SHAPE extension, queried once
    fn shape(&mut self) -> BackendResult<Option<u8>> {
        if let Some(op) = self.shape_opcode {
            return Ok(op);
        }
        let reply = self.send_request_with_reply(&query_extension_request("SHAPE"))?;
        let opcode = (reply.len() >= 10 && reply[8] != 0).then_some(reply[9]);
        if opcode.is_none() {
            log::warn!("Upstream X server has no SHAPE extension: windows stay unshaped");
        }
        self.shape_opcode = Some(opcode);
        Ok(opcode)
    }

    /// Create (once) an upstream cursor with an empty mask
    fn ensure_invisible_cursor(&mut self) -> BackendResult<u32> {
        if let Some(c) = self.invisible_cursor {
            return Ok(c);
        }
        let root = self.root_id()?;
        let pix = self.allocate_server_resource_id();
        // CreatePixmap depth 1, 1x1
        let mut req = vec![53, 1];
        req.extend_from_slice(&4u16.to_le_bytes());
        req.extend_from_slice(&pix.to_le_bytes());
        req.extend_from_slice(&root.to_le_bytes());
        req.extend_from_slice(&1u16.to_le_bytes());
        req.extend_from_slice(&1u16.to_le_bytes());
        self.send_request(&req)?;
        // Clear it: CreateGC (foreground 0) + PolyFillRectangle
        let gc = self.alloc_gc_id();
        let mut req = vec![55, 0];
        req.extend_from_slice(&5u16.to_le_bytes());
        req.extend_from_slice(&gc.to_le_bytes());
        req.extend_from_slice(&pix.to_le_bytes());
        req.extend_from_slice(&gc_mask::FOREGROUND.to_le_bytes());
        req.extend_from_slice(&0u32.to_le_bytes());
        self.send_request(&req)?;
        let mut req = vec![70, 0];
        req.extend_from_slice(&5u16.to_le_bytes());
        req.extend_from_slice(&pix.to_le_bytes());
        req.extend_from_slice(&gc.to_le_bytes());
        req.extend_from_slice(&[0, 0, 0, 0, 1, 0, 1, 0]);
        self.send_request(&req)?;
        self.free_server_gc(gc)?;
        // CreateCursor with source = mask = the empty bitmap
        let cursor = self.allocate_server_resource_id();
        let mut req = vec![93, 0];
        req.extend_from_slice(&8u16.to_le_bytes());
        req.extend_from_slice(&cursor.to_le_bytes());
        req.extend_from_slice(&pix.to_le_bytes());
        req.extend_from_slice(&pix.to_le_bytes());
        Self::push_cursor_colors(&mut req, CursorColor::BLACK, CursorColor::BLACK);
        req.extend_from_slice(&[0u8; 4]); // hotspot (0, 0)
        self.send_request(&req)?;
        // FreePixmap: the cursor keeps its own copy
        let mut req = vec![54, 0];
        req.extend_from_slice(&2u16.to_le_bytes());
        req.extend_from_slice(&pix.to_le_bytes());
        self.send_request(&req)?;
        self.invisible_cursor = Some(cursor);
        Ok(cursor)
    }

    /// Append foreground and background cursor colours (6 x CARD16)
    fn push_cursor_colors(req: &mut Vec<u8>, fg: CursorColor, bg: CursorColor) {
        for c in [fg.red, fg.green, fg.blue, bg.red, bg.green, bg.blue] {
            req.extend_from_slice(&c.to_le_bytes());
        }
    }

    /// Record an upstream cursor XID and return our backend handle for it
    fn register_cursor(&mut self, server_cursor_id: u32) -> BackendCursor {
        let our_cursor_id = self.next_cursor_id;
        self.next_cursor_id += 1;
        self.cursor_map
            .lock()
            .unwrap()
            .insert(our_cursor_id, server_cursor_id);
        BackendCursor(our_cursor_id)
    }

    /// Close a font on the upstream X server (opcode 46)
    /// Read one reply from the upstream server (events read meanwhile are
    /// queued; an error is returned as Err)
    fn read_reply(&mut self) -> BackendResult<Vec<u8>> {
        let conn = self
            .connection
            .as_mut()
            .ok_or("Not connected to X server")?;
        let header = read_reply_header(conn, self.last_sequence, &mut self.pending_events)?;
        let extra = u32::from_le_bytes([header[4], header[5], header[6], header[7]]) as usize * 4;
        let mut reply = header.to_vec();
        reply.resize(32 + extra, 0);
        conn.read_exact(&mut reply[32..])
            .map_err(|e| format!("Failed to read reply data: {}", e))?;
        Ok(reply)
    }

    /// Request with a pattern: max-names(2), pattern-length(2), pattern
    /// (ListFonts = 49, ListFontsWithInfo = 50)
    fn font_pattern_request(opcode: u8, pattern: &str, max_names: u16) -> Vec<u8> {
        let name = &pattern.as_bytes()[..pattern.len().min(u16::MAX as usize - 8)];
        let pad = (4 - name.len() % 4) % 4;
        let mut req = Vec::with_capacity(8 + name.len() + pad);
        req.push(opcode);
        req.push(0);
        req.extend_from_slice(&((2 + (name.len() + pad) / 4) as u16).to_le_bytes());
        req.extend_from_slice(&max_names.to_le_bytes());
        req.extend_from_slice(&(name.len() as u16).to_le_bytes());
        req.extend_from_slice(name);
        req.extend(std::iter::repeat_n(0u8, pad));
        req
    }

    /// Resolve the (name atom, value) properties of an upstream font reply
    fn resolve_font_properties(
        &mut self,
        raw_props: Vec<(u32, u32)>,
    ) -> BackendResult<Vec<fontmetrics::FontProp>> {
        let mut props = Vec::with_capacity(raw_props.len());
        for (name_atom, value) in raw_props {
            let Some(name) = self.upstream_atom_name(name_atom)? else {
                continue;
            };
            let value = if fontmetrics::is_atom_property(&name) {
                match self.upstream_atom_name(value)? {
                    Some(v) => FontPropValue::Atom(v),
                    None => continue,
                }
            } else {
                FontPropValue::Card(value)
            };
            props.push(fontmetrics::FontProp { name, value });
        }
        Ok(props)
    }

    /// Name of an upstream atom (GetAtomName), cached
    fn upstream_atom_name(&mut self, atom: u32) -> BackendResult<Option<String>> {
        if atom == 0 {
            return Ok(None);
        }
        if let Some(name) = self.upstream_atom_names.get(&atom) {
            return Ok(Some(name.clone()));
        }
        // GetAtomName (opcode 17): atom(4)
        let mut req = vec![17, 0];
        req.extend_from_slice(&2u16.to_le_bytes());
        req.extend_from_slice(&atom.to_le_bytes());
        let reply = match self.send_request_with_reply(&req) {
            Ok(r) => r,
            Err(_) => return Ok(None), // BadAtom
        };
        if reply.len() < 32 {
            return Ok(None);
        }
        let len = u16::from_le_bytes([reply[8], reply[9]]) as usize;
        let Some(bytes) = reply.get(32..32 + len) else {
            return Ok(None);
        };
        let name = String::from_utf8_lossy(bytes).into_owned();
        self.upstream_atom_names.insert(atom, name.clone());
        Ok(Some(name))
    }

    /// The upstream QueryFont reply for upstream font `font_id`, with the
    /// property atoms resolved to names
    fn query_upstream_font(&mut self, font_id: u32) -> BackendResult<Option<FontMetrics>> {
        let mut req = vec![47, 0]; // QueryFont
        req.extend_from_slice(&2u16.to_le_bytes());
        req.extend_from_slice(&font_id.to_le_bytes());
        let reply = match self.send_request_with_reply(&req) {
            Ok(r) => r,
            Err(e) => {
                log::debug!("Upstream QueryFont 0x{:x} failed: {}", font_id, e);
                return Ok(None);
            }
        };
        let Some((mut metrics, raw_props)) = parse_query_font_reply(&reply) else {
            return Ok(None);
        };
        metrics.properties = self.resolve_font_properties(raw_props)?;
        Ok(Some(metrics))
    }

    fn close_upstream_font(&mut self, font_id: u32) -> BackendResult<()> {
        let mut req = Vec::new();
        req.push(46); // Opcode: CloseFont
        req.push(0); // Padding
        req.extend_from_slice(&2u16.to_le_bytes()); // Length: 2 words
        req.extend_from_slice(&font_id.to_le_bytes());

        self.send_request(&req)?;
        self.flush()?;

        if self.debug {
            log::debug!("Closed upstream font 0x{:x}", font_id);
        }

        Ok(())
    }

    /// Ensure the cursor font is opened on the upstream X server
    fn ensure_cursor_font_opened(&mut self) -> BackendResult<()> {
        if self.cursor_font_id.is_some() {
            return Ok(());
        }

        if self.connection.is_none() {
            return Err("Not connected to X server".into());
        }

        // Allocate a font ID for the cursor font
        let font_id = self.allocate_server_resource_id();

        self.send_request(&open_font_request(font_id, b"cursor"))?;
        self.flush()?;

        self.cursor_font_id = Some(font_id);

        if self.debug {
            log::debug!("Opened cursor font with id 0x{:x}", font_id);
        }

        Ok(())
    }

    /// Parse an XLFD font name into BackendFontInfo
    fn parse_xlfd(xlfd: &str) -> Option<BackendFontInfo> {
        // XLFD format:
        // -foundry-family-weight-slant-setwidth-addstyle-pixel-point-resx-resy-spacing-avgwidth-registry-encoding
        let parts: Vec<&str> = xlfd.split('-').collect();
        if parts.len() < 15 {
            return None;
        }

        // parts[0] is empty (string starts with -)
        // parts[1] = foundry
        // parts[2] = family
        // parts[3] = weight
        // parts[4] = slant
        // parts[5] = setwidth
        // parts[6] = addstyle
        // parts[7] = pixel size
        // parts[8] = point size (decipoints)
        // parts[9] = resx
        // parts[10] = resy
        // parts[11] = spacing
        // parts[12] = avgwidth
        // parts[13] = registry
        // parts[14] = encoding

        let family = parts[2].to_string();
        let weight = parts[3].to_string();
        let slant = parts[4].to_string();

        let pixel_size = parts[7].parse().unwrap_or(0);
        let point_size = parts[8].parse().unwrap_or(0);
        let char_width = parts[12].parse().unwrap_or(0);

        let registry = parts[13].to_string();
        let encoding = parts[14].to_string();

        // For ascent/descent, we'd need to query font properties
        // Use reasonable defaults based on pixel size
        let ascent = if pixel_size > 0 {
            pixel_size as i16 * 3 / 4
        } else {
            10
        };
        let descent = if pixel_size > 0 {
            pixel_size as i16 / 4
        } else {
            3
        };

        Some(BackendFontInfo {
            xlfd_name: xlfd.to_string(),
            family,
            weight,
            slant,
            pixel_size,
            point_size,
            char_width,
            ascent,
            descent,
            registry,
            encoding,
        })
    }

    /// Get a cloned connection to the real X server for direct passthrough
    /// This is useful for bidirectional proxying
    pub fn clone_connection(&self) -> BackendResult<UnixStream> {
        match &self.connection {
            Some(stream) => stream
                .try_clone()
                .map_err(|e| format!("Failed to clone connection: {}", e).into()),
            None => Err("Backend not initialized".into()),
        }
    }

    /// ConfigureNotify events of the upstream root: update the screen size
    /// reported by `get_screen_info` (millimetres scaled to keep the DPI)
    /// and report the change
    fn root_resizes(&mut self, raw_events: &[[u8; 32]]) -> Vec<BackendEvent> {
        let mut events = Vec::new();
        let Some(setup) = self.setup_info.as_mut() else {
            return events;
        };
        let screen = &mut setup.roots[0];
        let root = screen.root.id().get();
        for ev in raw_events {
            if ev[0] & 0x7f != 22 || u32::from_le_bytes([ev[8], ev[9], ev[10], ev[11]]) != root {
                continue;
            }
            let width = u16::from_le_bytes([ev[20], ev[21]]);
            let height = u16::from_le_bytes([ev[22], ev[23]]);
            if width == 0 || height == 0 {
                continue;
            }
            if (width, height) == (screen.width_in_pixels, screen.height_in_pixels) {
                continue;
            }
            let scale = |mm: u16, new: u16, old: u16| {
                (mm as u32 * new as u32 / (old as u32).max(1)).min(u16::MAX as u32) as u16
            };
            screen.width_in_millimeters =
                scale(screen.width_in_millimeters, width, screen.width_in_pixels);
            screen.height_in_millimeters = scale(
                screen.height_in_millimeters,
                height,
                screen.height_in_pixels,
            );
            screen.width_in_pixels = width;
            screen.height_in_pixels = height;
            events.push(BackendEvent::ScreenChanged {
                width,
                height,
                width_mm: screen.width_in_millimeters,
                height_mm: screen.height_in_millimeters,
            });
        }
        events
    }

    /// Look up our BackendWindow ID from a server window ID (the root
    /// mirror: `BackendWindow::ROOT`)
    fn server_wid_to_backend(&self, server_wid: u32) -> Option<BackendWindow> {
        if self.root_mirror.is_some_and(|(wid, ..)| wid == server_wid) {
            return Some(BackendWindow::ROOT);
        }
        let window_map = self.window_map.lock().unwrap();
        for (&our_id, &srv_id) in window_map.iter() {
            if srv_id == server_wid {
                return Some(BackendWindow(our_id));
            }
        }
        None
    }

    /// Parse an X11 event from 32 bytes into a BackendEvent
    fn parse_x11_event(&self, buf: &[u8; 32]) -> Option<BackendEvent> {
        if buf[0] == 0 {
            log::debug!(
                "Upstream error {} (request {}, major {}, minor {}, value 0x{:x})",
                buf[1],
                u16::from_le_bytes([buf[2], buf[3]]),
                buf[10],
                u16::from_le_bytes([buf[8], buf[9]]),
                u32::from_le_bytes([buf[4], buf[5], buf[6], buf[7]])
            );
            return None;
        }
        let event_code = buf[0] & 0x7F; // Mask off the "sent-event" bit

        // Window the event is about: the event window of input events is
        // at bytes 12-15 (4-7 is the time); structure events carry the
        // window at 8-11 (4-7 is the window the event was selected on)
        let window_at = match event_code {
            2..=8 => 12,
            17..=19 | 22 => 8,
            _ => 4,
        };
        let window_id = u32::from_le_bytes([
            buf[window_at],
            buf[window_at + 1],
            buf[window_at + 2],
            buf[window_at + 3],
        ]);
        let window = self.server_wid_to_backend(window_id)?;

        match event_code {
            2 => {
                // KeyPress
                let keycode = buf[1];
                let time = u32::from_le_bytes([buf[4], buf[5], buf[6], buf[7]]);
                let event_x = i16::from_le_bytes([buf[24], buf[25]]);
                let event_y = i16::from_le_bytes([buf[26], buf[27]]);
                let state = u16::from_le_bytes([buf[28], buf[29]]);
                Some(BackendEvent::KeyPress {
                    window,
                    keycode,
                    state,
                    time,
                    x: event_x,
                    y: event_y,
                })
            }
            3 => {
                // KeyRelease
                let keycode = buf[1];
                let time = u32::from_le_bytes([buf[4], buf[5], buf[6], buf[7]]);
                let event_x = i16::from_le_bytes([buf[24], buf[25]]);
                let event_y = i16::from_le_bytes([buf[26], buf[27]]);
                let state = u16::from_le_bytes([buf[28], buf[29]]);
                Some(BackendEvent::KeyRelease {
                    window,
                    keycode,
                    state,
                    time,
                    x: event_x,
                    y: event_y,
                })
            }
            4 => {
                // ButtonPress
                let button = buf[1];
                let time = u32::from_le_bytes([buf[4], buf[5], buf[6], buf[7]]);
                let event_x = i16::from_le_bytes([buf[24], buf[25]]);
                let event_y = i16::from_le_bytes([buf[26], buf[27]]);
                let state = u16::from_le_bytes([buf[28], buf[29]]);
                Some(BackendEvent::ButtonPress {
                    window,
                    button,
                    state,
                    time,
                    x: event_x,
                    y: event_y,
                })
            }
            5 => {
                // ButtonRelease
                let button = buf[1];
                let time = u32::from_le_bytes([buf[4], buf[5], buf[6], buf[7]]);
                let event_x = i16::from_le_bytes([buf[24], buf[25]]);
                let event_y = i16::from_le_bytes([buf[26], buf[27]]);
                let state = u16::from_le_bytes([buf[28], buf[29]]);
                Some(BackendEvent::ButtonRelease {
                    window,
                    button,
                    state,
                    time,
                    x: event_x,
                    y: event_y,
                })
            }
            6 => {
                // MotionNotify
                let time = u32::from_le_bytes([buf[4], buf[5], buf[6], buf[7]]);
                let event_x = i16::from_le_bytes([buf[24], buf[25]]);
                let event_y = i16::from_le_bytes([buf[26], buf[27]]);
                let state = u16::from_le_bytes([buf[28], buf[29]]);
                Some(BackendEvent::MotionNotify {
                    window,
                    state,
                    time,
                    x: event_x,
                    y: event_y,
                })
            }
            7 => {
                // EnterNotify
                let time = u32::from_le_bytes([buf[4], buf[5], buf[6], buf[7]]);
                let event_x = i16::from_le_bytes([buf[24], buf[25]]);
                let event_y = i16::from_le_bytes([buf[26], buf[27]]);
                Some(BackendEvent::EnterNotify {
                    window,
                    x: event_x,
                    y: event_y,
                    time,
                })
            }
            8 => {
                // LeaveNotify
                let time = u32::from_le_bytes([buf[4], buf[5], buf[6], buf[7]]);
                let event_x = i16::from_le_bytes([buf[24], buf[25]]);
                let event_y = i16::from_le_bytes([buf[26], buf[27]]);
                Some(BackendEvent::LeaveNotify {
                    window,
                    x: event_x,
                    y: event_y,
                    time,
                })
            }
            9 => {
                // FocusIn
                Some(BackendEvent::FocusIn { window })
            }
            10 => {
                // FocusOut
                Some(BackendEvent::FocusOut { window })
            }
            12 => {
                // Expose
                let x = u16::from_le_bytes([buf[8], buf[9]]);
                let y = u16::from_le_bytes([buf[10], buf[11]]);
                let width = u16::from_le_bytes([buf[12], buf[13]]);
                let height = u16::from_le_bytes([buf[14], buf[15]]);
                Some(BackendEvent::Expose {
                    window,
                    x,
                    y,
                    width,
                    height,
                })
            }
            17 => {
                // DestroyNotify
                Some(BackendEvent::DestroyNotify { window })
            }
            18 => {
                // UnmapNotify
                Some(BackendEvent::UnmapNotify { window })
            }
            19 => {
                // MapNotify
                Some(BackendEvent::MapNotify { window })
            }
            22 => {
                // ConfigureNotify: event, window, above-sibling, x, y,
                // width, height
                let x = i16::from_le_bytes([buf[16], buf[17]]);
                let y = i16::from_le_bytes([buf[18], buf[19]]);
                let width = u16::from_le_bytes([buf[20], buf[21]]);
                let height = u16::from_le_bytes([buf[22], buf[23]]);
                Some(BackendEvent::Configure {
                    window,
                    x,
                    y,
                    width,
                    height,
                })
            }
            _ => {
                // Unknown or unsupported event
                if self.debug {
                    log::debug!("Ignoring X11 event code {}", event_code);
                }
                None
            }
        }
    }
}

/// Split PutImage data into bands of whole rows of at most `max_data`
/// bytes: (first row, rows, data). XYPixmap data holds one bitmap per
/// plane, each band takes its rows from every plane.
fn put_image_bands(
    height: u16,
    depth: u8,
    format: u8,
    data: &[u8],
    max_data: usize,
) -> Vec<(u16, u16, Vec<u8>)> {
    let planes = if format == 1 {
        depth.max(1) as usize
    } else {
        1
    };
    let h = height as usize;
    if h == 0 || data.len() <= max_data || !data.len().is_multiple_of(h * planes) {
        return vec![(0, height, data.to_vec())];
    }
    let row = data.len() / (h * planes);
    let plane_size = row * h;
    let rows_per = (max_data / (row * planes)).max(1);
    let mut bands = Vec::new();
    let mut y = 0;
    while y < h {
        let n = rows_per.min(h - y);
        let mut band = Vec::with_capacity(n * row * planes);
        for p in 0..planes {
            band.extend_from_slice(&data[p * plane_size + y * row..p * plane_size + (y + n) * row]);
        }
        bands.push((y as u16, n as u16, band));
        y += n;
    }
    bands
}

/// Append a PutImage request: format, drawable, gc, size, position,
/// left-pad 0, depth, then the data padded to 4 bytes
#[allow(clippy::too_many_arguments)]
fn put_image_request(
    req: &mut Vec<u8>,
    drawable: u32,
    gc: u32,
    format: u8,
    width: u16,
    height: u16,
    x: i16,
    y: i16,
    depth: u8,
    data: &[u8],
) {
    let data_pad = (4 - data.len() % 4) % 4;
    let words = (24 + data.len() + data_pad) / 4;
    req.push(72);
    req.push(format);
    req.extend_from_slice(&(words as u16).to_le_bytes());
    req.extend_from_slice(&drawable.to_le_bytes());
    req.extend_from_slice(&gc.to_le_bytes());
    req.extend_from_slice(&width.to_le_bytes());
    req.extend_from_slice(&height.to_le_bytes());
    req.extend_from_slice(&x.to_le_bytes());
    req.extend_from_slice(&y.to_le_bytes());
    req.push(0);
    req.push(depth);
    req.extend_from_slice(&[0, 0]);
    req.extend_from_slice(data);
    req.extend(std::iter::repeat_n(0u8, data_pad));
}

/// Number of X requests in `data` (concatenated requests, BIG-REQUESTS
/// lengths honoured)
fn count_requests(data: &[u8]) -> usize {
    let (mut off, mut n) = (0usize, 0usize);
    while off + 4 <= data.len() {
        let words = u16::from_le_bytes([data[off + 2], data[off + 3]]) as usize;
        let len = if words == 0 && off + 8 <= data.len() {
            u32::from_le_bytes([data[off + 4], data[off + 5], data[off + 6], data[off + 7]])
                as usize
                * 4
        } else {
            words * 4
        };
        n += 1;
        if len == 0 {
            break;
        }
        off += len;
    }
    n
}

/// Read up to the reply (or error) of request `sequence`: events read
/// meanwhile are queued, errors and stray replies of earlier requests
/// (e.g. an asynchronous error of a request without reply) are skipped so
/// they cannot be taken for this request's answer and desynchronize the
/// stream.
fn read_reply_header<R: Read>(
    conn: &mut R,
    sequence: u16,
    pending_events: &mut std::collections::VecDeque<[u8; 32]>,
) -> BackendResult<[u8; 32]> {
    let mut header = [0u8; 32];
    loop {
        conn.read_exact(&mut header)
            .map_err(|e| format!("Failed to read reply header: {}", e))?;
        let seq = u16::from_le_bytes([header[2], header[3]]);
        match header[0] {
            0 if seq == sequence => {
                return Err(format!("X11 error: code={}", header[1]).into());
            }
            0 => log::debug!(
                "Upstream error {} for earlier request {} (major {})",
                header[1],
                seq,
                header[10]
            ),
            1 if seq == sequence => return Ok(header),
            1 => {
                // Reply to an earlier request nobody waits for: skip it
                let extra = u32::from_le_bytes([header[4], header[5], header[6], header[7]]);
                let mut rest = vec![0u8; extra as usize * 4];
                conn.read_exact(&mut rest)
                    .map_err(|e| format!("Failed to read reply data: {}", e))?;
                log::debug!("Skipped upstream reply to earlier request {}", seq);
            }
            // An event arrived before the reply: keep it for poll_events
            _ => pending_events.push_back(header),
        }
    }
}

#[cfg(test)]
mod gc_tests {
    use super::*;

    #[test]
    fn upstream_events_use_the_right_fields() {
        let backend = X11Backend::new(":0");
        backend.window_map.lock().unwrap().insert(5, 0x400005);
        let w = 0x400005u32.to_le_bytes();
        // ConfigureNotify selected on the parent (event = parent 0x400001)
        let mut ev = [0u8; 32];
        ev[0] = 22;
        ev[4..8].copy_from_slice(&0x400001u32.to_le_bytes());
        ev[8..12].copy_from_slice(&w);
        ev[16..18].copy_from_slice(&10i16.to_le_bytes());
        ev[18..20].copy_from_slice(&(-3i16).to_le_bytes());
        ev[20..22].copy_from_slice(&165u16.to_le_bytes());
        ev[22..24].copy_from_slice(&52u16.to_le_bytes());
        match backend.parse_x11_event(&ev) {
            Some(BackendEvent::Configure {
                window,
                x,
                y,
                width,
                height,
            }) => assert_eq!((window.0, x, y, width, height), (5, 10, -3, 165, 52)),
            other => panic!("{other:?}"),
        }
        // ButtonPress: time at 4, event window at 12
        let mut ev = [0u8; 32];
        ev[0] = 4;
        ev[1] = 1;
        ev[4..8].copy_from_slice(&1234u32.to_le_bytes());
        ev[12..16].copy_from_slice(&w);
        ev[24..26].copy_from_slice(&7i16.to_le_bytes());
        match backend.parse_x11_event(&ev) {
            Some(BackendEvent::ButtonPress {
                window, time, x, ..
            }) => assert_eq!((window.0, time, x), (5, 1234, 7)),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn root_mirror_input_is_reported_on_the_root() {
        let mut backend = X11Backend::new(":0");
        backend.root_mirror = Some((0x400009, 0x40000a, 640, 480));
        let mut ev = [0u8; 32];
        ev[0] = 4;
        ev[1] = 3;
        ev[12..16].copy_from_slice(&0x400009u32.to_le_bytes());
        ev[24..26].copy_from_slice(&300i16.to_le_bytes());
        ev[26..28].copy_from_slice(&200i16.to_le_bytes());
        match backend.parse_x11_event(&ev) {
            Some(BackendEvent::ButtonPress {
                window,
                button,
                x,
                y,
                ..
            }) => assert_eq!((window, button, x, y), (BackendWindow::ROOT, 3, 300, 200)),
            other => panic!("{other:?}"),
        }
        ev[0] = 7; // EnterNotify
        assert!(matches!(
            backend.parse_x11_event(&ev),
            Some(BackendEvent::EnterNotify { window, .. }) if window == BackendWindow::ROOT
        ));
    }

    #[test]
    fn large_put_image_is_split_into_bands() {
        // 310x232 ZPixmap at 32 bpp: 287680 bytes > 262116
        let data: Vec<u8> = (0..310 * 232 * 4).map(|i| (i / 1240) as u8).collect();
        let bands = put_image_bands(232, 24, 2, &data, 65535 * 4 - 24);
        assert_eq!(bands.len(), 2);
        assert_eq!((bands[0].0, bands[0].1), (0, 211));
        assert_eq!((bands[1].0, bands[1].1), (211, 21));
        assert_eq!(bands[1].2[0], 211);
        assert!(bands.iter().all(|b| b.2.len() <= 65535 * 4 - 24));
        let mut req = Vec::new();
        for (y, h, band) in &bands {
            put_image_request(&mut req, 1, 2, 2, 310, *h, 0, *y as i16, 24, band);
        }
        assert_eq!(count_requests(&req), 2);
        assert_eq!(req.len(), 2 * 24 + data.len());
        // XYPixmap: every band takes its rows from each plane
        let xy: Vec<u8> = (0..2 * 4 * 4).map(|i| i as u8).collect();
        let bands = put_image_bands(4, 2, 1, &xy, 16);
        assert_eq!(bands.len(), 2);
        assert_eq!(
            bands[0].2,
            vec![0, 1, 2, 3, 4, 5, 6, 7, 16, 17, 18, 19, 20, 21, 22, 23]
        );
        // Small images are sent whole
        assert_eq!(put_image_bands(2, 24, 2, &[0; 16], 100).len(), 1);
    }

    #[test]
    fn upstream_root_resize_is_reported() {
        let mut backend = X11Backend::new(":0");
        backend.setup_info = Some(SetupSuccess {
            protocol_major_version: 11,
            protocol_minor_version: 0,
            release_number: 0,
            resource_id_base: 0,
            resource_id_mask: 0,
            motion_buffer_size: 0,
            maximum_request_length: 65535,
            image_byte_order: ByteOrder::LSBFirst,
            bitmap_format_bit_order: ByteOrder::LSBFirst,
            bitmap_format_scanline_unit: 32,
            bitmap_format_scanline_pad: 32,
            min_keycode: 8,
            max_keycode: 255,
            vendor: String::new(),
            pixmap_formats: Vec::new(),
            roots: vec![Screen {
                root: Window::new(0x3a7),
                default_colormap: Colormap::new(0x20),
                white_pixel: 0xffffff,
                black_pixel: 0,
                current_input_masks: 0,
                width_in_pixels: 1280,
                height_in_pixels: 800,
                width_in_millimeters: 320,
                height_in_millimeters: 200,
                min_installed_maps: 1,
                max_installed_maps: 1,
                root_visual: VisualID::new(0x21),
                backing_stores: 0,
                save_unders: false,
                root_depth: 24,
                allowed_depths: Vec::new(),
            }],
        });
        let mut ev = [0u8; 32];
        ev[0] = 22;
        ev[4..8].copy_from_slice(&0x3a7u32.to_le_bytes());
        ev[8..12].copy_from_slice(&0x3a7u32.to_le_bytes());
        ev[20..22].copy_from_slice(&640u16.to_le_bytes());
        ev[22..24].copy_from_slice(&400u16.to_le_bytes());
        match backend.root_resizes(&[ev]).as_slice() {
            [BackendEvent::ScreenChanged {
                width: 640,
                height: 400,
                width_mm: 160,
                height_mm: 100,
            }] => {}
            other => panic!("{other:?}"),
        }
        let si = backend.get_screen_info().unwrap();
        assert_eq!((si.width, si.height, si.width_mm), (640, 400, 160));
        // Same size again: nothing to report
        assert!(backend.root_resizes(&[ev]).is_empty());
    }

    #[test]
    fn replies_are_matched_by_sequence() {
        // two requests (4 + 8 bytes) then a BIG-REQUESTS one of 3 words
        let mut reqs = vec![1, 0, 1, 0, 2, 0, 2, 0, 0, 0, 0, 0];
        reqs.extend([3, 0, 0, 0, 3, 0, 0, 0, 0, 0, 0, 0]);
        assert_eq!(count_requests(&reqs), 3);

        let packet = |kind: u8, seq: u16, extra: u32| {
            let mut p = vec![0u8; 32];
            p[0] = kind;
            p[2..4].copy_from_slice(&seq.to_le_bytes());
            p[4..8].copy_from_slice(&extra.to_le_bytes());
            p
        };
        // async error of request 4, stray reply of 4 with payload, an
        // event, then the reply of 5
        let mut stream = packet(0, 4, 0);
        stream.extend(packet(1, 4, 1));
        stream.extend([9, 9, 9, 9]);
        stream.extend(packet(12, 4, 0));
        stream.extend(packet(1, 5, 0));
        let mut pending = std::collections::VecDeque::new();
        let mut conn = std::io::Cursor::new(stream);
        let header = read_reply_header(&mut conn, 5, &mut pending).unwrap();
        assert_eq!(u16::from_le_bytes([header[2], header[3]]), 5);
        assert_eq!(pending.len(), 1);
        // an error of the awaited request is reported
        let mut conn = std::io::Cursor::new(packet(0, 6, 0));
        assert!(read_reply_header(&mut conn, 6, &mut pending).is_err());
    }

    #[test]
    fn root_mirror_request_layouts() {
        let req = root_mirror_request(0x20_0001, 0x100, 0x21, 0x20_0002, 640, 480);
        assert_eq!(req.len(), 40);
        assert_eq!(u16::from_le_bytes([req[2], req[3]]) as usize * 4, req.len());
        assert_eq!(&req[0..2], &[1, 24]);
        assert_eq!(u32::from_le_bytes(req[28..32].try_into().unwrap()), 0x801);
        assert_eq!(
            u32::from_le_bytes(req[32..36].try_into().unwrap()),
            0x20_0002
        );
        assert_eq!(
            u32::from_le_bytes(req[36..40].try_into().unwrap()),
            ROOT_MIRROR_EVENTS
        );
        let req = change_property32_request(1, 2, 4, &[7]);
        assert_eq!(u16::from_le_bytes([req[2], req[3]]) as usize * 4, req.len());
        let req = intern_atom_request("_NET_WM_WINDOW_TYPE", false);
        assert_eq!(u16::from_le_bytes([req[2], req[3]]) as usize * 4, req.len());
        let req = stack_mode_request(1, 1);
        assert_eq!(u16::from_le_bytes([req[2], req[3]]) as usize * 4, req.len());
    }

    #[test]
    fn shape_request_layouts() {
        let r = [Rectangle::new(-1, 2, 3, 4)];
        let req = shape_requests(129, ShapeKind::Input, 0x400001, Some(&r));
        assert_eq!(req.len(), 24);
        assert_eq!(&req[..8], &[129, 1, 6, 0, 0, 2, 0, 0]);
        assert_eq!(&req[8..12], &0x400001u32.to_le_bytes());
        assert_eq!(&req[16..24], &[0xff, 0xff, 2, 0, 3, 0, 4, 0]);
        assert_eq!(count_requests(&req), 1);
        // Empty shape: one request without rectangles
        let req = shape_requests(129, ShapeKind::Bounding, 1, Some(&[]));
        assert_eq!(req.len(), 16);
        // Unshape: ShapeMask with pixmap None
        let req = shape_requests(129, ShapeKind::Clip, 1, None);
        assert_eq!(&req[..8], &[129, 2, 5, 0, 0, 1, 0, 0]);
        assert_eq!(req.len(), 20);
        // Many rectangles: Set then Union batches
        let many = vec![Rectangle::new(0, 0, 1, 1); 8001];
        let req = shape_requests(129, ShapeKind::Bounding, 1, Some(&many));
        assert_eq!(count_requests(&req), 2);
        assert_eq!(req[4], 0);
        assert_eq!(req[16 + 8000 * 8 + 4], 1);
    }

    #[test]
    fn window_op_request_layouts() {
        let r = reparent_window_request(0x10, 0x20, -1, 2);
        assert_eq!(r.len(), 16);
        assert_eq!(&r[..4], &[7, 0, 4, 0]);
        assert_eq!(&r[12..], &[0xff, 0xff, 2, 0]);
        let cfg = WindowConfig {
            x: Some(-2),
            y: None,
            width: Some(300),
            height: None,
            border_width: Some(1),
            stack_mode: None,
        };
        let r = configure_window_request(0x10, &cfg);
        assert_eq!(r.len(), 24);
        assert_eq!(&r[2..4], &[6, 0]);
        assert_eq!(&r[8..10], &[0x15, 0]);
        assert_eq!(
            &r[12..],
            &[0xfe, 0xff, 0xff, 0xff, 0x2c, 1, 0, 0, 1, 0, 0, 0]
        );
        let r = border_width_request(0x10, 3);
        assert_eq!(r.len(), 16);
        assert_eq!(&r[8..10], &[0x10, 0]);
        assert_eq!(&r[12..], &[3, 0, 0, 0]);
        let r = change_window_attribute_request(0x10, 0x8, 0xff0000);
        assert_eq!(&r[..4], &[2, 0, 4, 0]);
        assert_eq!(&r[8..], &[8, 0, 0, 0, 0, 0, 0xff, 0]);
        let r = copy_plane_request(1, 2, 3, 4, 5, 6, 7, 8, 9, 0x80);
        assert_eq!(r.len(), 32);
        assert_eq!(&r[..4], &[63, 0, 8, 0]);
        assert_eq!(&r[28..], &[0x80, 0, 0, 0]);
        let r = query_extension_request("XFIXES");
        assert_eq!(r.len(), 16);
        assert_eq!(&r[2..6], &[4, 0, 6, 0]);
        assert_eq!(&r[8..14], b"XFIXES");
        assert_eq!(
            xfixes_request(140, 0, 4),
            vec![140, 0, 3, 0, 4, 0, 0, 0, 0, 0, 0, 0]
        );
        assert_eq!(
            xfixes_request(140, 29, 0x1ab),
            vec![140, 29, 2, 0, 0xab, 1, 0, 0]
        );
    }

    #[test]
    fn gc_value_list_round_trips() {
        let backend = X11Backend::new(":99");
        backend.pixmap_map.lock().unwrap().insert(5, 0x4000_0005);
        backend.pixmap_map.lock().unwrap().insert(6, 0x4000_0006);

        let gc = BackendGC {
            function: GCFunction::Xor,
            plane_mask: 0x00ff_00ff,
            foreground: 0x123456,
            line_width: 2,
            line_style: LineStyle::OnOffDash,
            fill_style: FillStyle::Tiled,
            tile: Some(5),
            stipple: Some(6),
            ts_x_origin: -3,
            clip_x_origin: 7,
            clip_y_origin: -8,
            clip_mask: Some(6),
            dash_offset: 1,
            dashes: vec![3, 3],
            arc_mode: ArcMode::Chord,
            graphics_exposures: false,
            ..Default::default()
        };
        let (mask, list) = backend.gc_value_list(&gc, Some(0x77));
        assert_eq!(mask, gc_mask::ALL, "every attribute is sent");

        let values = parse_gc_value_list(mask, &list, true);
        // Map upstream pixmap XIDs back to backend handles
        let resolve = |id: u32| match id {
            0x4000_0005 => Some(5),
            0x4000_0006 => Some(6),
            _ => None,
        };
        let mut parsed = BackendGC::default();
        parsed.apply_values(&values, &resolve).unwrap();
        let expected = BackendGC {
            font: Some(0x77),
            ..gc
        };
        assert_eq!(parsed, expected);
    }

    #[test]
    fn open_font_request_layout() {
        let req = open_font_request(0x0040_0001, b"9x15");
        assert_eq!(req.len(), 16);
        assert_eq!(req[0], 45);
        assert_eq!(u16::from_le_bytes([req[2], req[3]]), 4);
        assert_eq!(&req[4..8], &0x0040_0001u32.to_le_bytes());
        assert_eq!(u16::from_le_bytes([req[8], req[9]]), 4);
        assert_eq!(&req[12..16], b"9x15");
        let req = open_font_request(1, b"fixed");
        assert_eq!(req.len(), 20);
        assert_eq!(u16::from_le_bytes([req[2], req[3]]) as usize * 4, req.len());
    }

    #[test]
    fn image_text_requests() {
        let req = image_text_request(0x10, 0x20, 3, -4, "hi\u{e9}");
        assert_eq!((req[0], req[1]), (76, 3));
        assert_eq!(u16::from_le_bytes([req[2], req[3]]) as usize * 4, req.len());
        assert_eq!(&req[12..14], &3i16.to_le_bytes());
        assert_eq!(&req[14..16], &(-4i16).to_le_bytes());
        assert_eq!(&req[16..19], &[b'h', b'i', 0xe9]);

        // Characters beyond Latin-1 switch to ImageText16 (big-endian CHAR2B)
        let req = image_text_request(0x10, 0x20, 0, 0, "a\u{263a}");
        assert_eq!((req[0], req[1]), (77, 2));
        assert_eq!(u16::from_le_bytes([req[2], req[3]]) as usize * 4, req.len());
        assert_eq!(&req[16..20], &[0x00, b'a', 0x26, 0x3a]);

        let long: String = std::iter::repeat_n('x', 300).collect();
        let req = image_text_request(0, 0, 0, 0, &long);
        assert_eq!(req[1], 255);
    }

    #[test]
    fn poly_text_requests() {
        let req = poly_text_request(0x10, 0x20, 3, -4, "hi");
        assert_eq!(req[0], 74);
        assert_eq!(u16::from_le_bytes([req[2], req[3]]) as usize * 4, req.len());
        assert_eq!(&req[16..20], &[2, 0, b'h', b'i']);

        let req = poly_text_request(0, 0, 0, 0, "\u{263a}");
        assert_eq!(req[0], 75);
        assert_eq!(&req[16..20], &[1, 0, 0x26, 0x3a]);

        // Long strings are split into items of at most 254 characters
        let long: String = std::iter::repeat_n('x', 300).collect();
        let req = poly_text_request(0, 0, 0, 0, &long);
        assert_eq!(req[16], 254);
        assert_eq!(req[16 + 2 + 254], 46);
        assert_eq!(u16::from_le_bytes([req[2], req[3]]) as usize * 4, req.len());
    }

    #[test]
    fn query_font_reply_parsing() {
        let m = FontMetrics::from_char_infos(
            (0, 0),
            (0x41, 0x42),
            0x41,
            10,
            2,
            Vec::new(),
            vec![CharInfo::new(0, 5, 6, 9, 0), CharInfo::new(1, 7, 8, 10, 2)],
        );
        // Encode as the upstream server would: 60 bytes, 1 prop, 2 infos
        let mut r = vec![0u8; 60 + 8 + 24];
        r[0] = 1;
        r[8..20].copy_from_slice(&m.min_bounds.encode());
        r[24..36].copy_from_slice(&m.max_bounds.encode());
        r[40..42].copy_from_slice(&0x41u16.to_le_bytes());
        r[42..44].copy_from_slice(&0x42u16.to_le_bytes());
        r[44..46].copy_from_slice(&0x41u16.to_le_bytes());
        r[46..48].copy_from_slice(&1u16.to_le_bytes());
        r[52..54].copy_from_slice(&10i16.to_le_bytes());
        r[54..56].copy_from_slice(&2i16.to_le_bytes());
        r[56..60].copy_from_slice(&2u32.to_le_bytes());
        r[60..64].copy_from_slice(&18u32.to_le_bytes());
        r[64..68].copy_from_slice(&99u32.to_le_bytes());
        r[68..80].copy_from_slice(&m.char_infos[0].encode());
        r[80..92].copy_from_slice(&m.char_infos[1].encode());
        let (parsed, props) = parse_query_font_reply(&r).unwrap();
        assert_eq!(props, vec![(18, 99)]);
        assert_eq!(parsed.char_infos, m.char_infos);
        assert_eq!(parsed.min_bounds, m.min_bounds);
        assert_eq!(parsed.max_bounds, m.max_bounds);
        assert_eq!(parsed.text_width(&[0x41, 0x42, 0x43]), 6 + 8 + 6);
        // Truncated replies are rejected
        assert!(parse_query_font_reply(&r[..80]).is_none());
    }

    #[test]
    fn text_uses_gc_font() {
        let mut backend = X11Backend::new(":99");
        backend.default_font_id = Some(0x100);
        backend.fonts.insert(0x0200_0001, 0x101);
        let mut gc = BackendGC::default();
        assert_eq!(backend.text_font_for(&gc), Some(0x100));
        gc.font = Some(0x0200_0001);
        assert_eq!(backend.text_font_for(&gc), Some(0x101));
        gc.font = Some(0x0200_0002); // unknown -> default
        assert_eq!(backend.text_font_for(&gc), Some(0x100));
    }

    #[test]
    fn missing_tile_falls_back_to_solid() {
        let backend = X11Backend::new(":99");
        let gc = BackendGC {
            fill_style: FillStyle::Tiled,
            tile: Some(42),
            clip_rectangles: Some(vec![]),
            clip_mask: None,
            ..Default::default()
        };
        let (mask, list) = backend.gc_value_list(&gc, None);
        assert_eq!(
            mask & (gc_mask::TILE | gc_mask::FONT | gc_mask::CLIP_MASK),
            0
        );
        let values = parse_gc_value_list(mask, &list, true);
        assert!(values.contains(&(gc_mask::FILL_STYLE, FillStyle::Solid as u32)));
    }
}
