//! X11 Extension handlers
//!
//! This module handles requests for X11 extensions like COMPOSITE, XFIXES, DAMAGE, etc.

use super::dispatch::{ActiveGrab, DeviceInput, InputOrigin, Xi2GrabMask};
use super::Server;
use crate::backend::{BackendEvent, RenderTrapezoid};
use crate::protocol::Window;
use std::collections::HashMap;
use std::io::Write;

use std::sync::{Arc, Mutex};

mod damage;
#[cfg(unix)]
pub(crate) mod fdpass;
mod input;
mod region;
mod shape;
mod shm;
mod wire;
mod xfixes;
mod xinput;
mod xkb;
mod xtest;

use region::{Rect, Region};

// Extension opcodes and event/error bases. These must match the registry
// in `Server::init_extensions`.
pub const SHAPE_MAJOR: u8 = 129;
pub const SHAPE_EVENT_BASE: u8 = 64;
pub const SHM_MAJOR: u8 = 130;
pub const SHM_EVENT_BASE: u8 = 65;
pub const SHM_ERROR_BASE: u8 = 128;
pub const XI_MAJOR: u8 = 131;
/// XI 1.x uses 17 event codes (66..=82) and 5 error codes (153..=157).
pub const XI_EVENT_BASE: u8 = 66;
pub const XI_ERROR_BASE: u8 = 153;
pub const XTEST_MAJOR: u8 = 132;
pub const BIG_REQUESTS_MAJOR: u8 = 133;
pub const SYNC_MAJOR: u8 = 134;
pub const XKB_MAJOR: u8 = 135;
pub const XKB_EVENT_BASE: u8 = 85;
pub const XKB_ERROR_BASE: u8 = 137;
pub const XFIXES_MAJOR: u8 = 138;
pub const XFIXES_ERROR_BASE: u8 = 140;
pub const RENDER_MAJOR: u8 = 139;
pub const RANDR_MAJOR: u8 = 140;
pub const COMPOSITE_MAJOR: u8 = 142;
pub const DAMAGE_MAJOR: u8 = 143;
pub const DAMAGE_EVENT_BASE: u8 = 91;
pub const DAMAGE_ERROR_BASE: u8 = 152;

/// Server-side state of the extensions implemented in this module.
#[derive(Debug, Default)]
pub struct ExtState {
    shape: shape::ShapeState,
    damage: damage::DamageState,
    xfixes: xfixes::XFixesState,
    xkb: xkb::XkbState,
    xi: xinput::XiState,
    xtest: xtest::XTestState,
    shm: shm::ShmState,
    /// Window -> cursor set with CreateWindow/ChangeWindowAttributes
    window_cursors: HashMap<u32, u32>,
}

impl ExtState {
    /// Release everything owned by a disconnected client (SHM segments,
    /// damage objects, regions, selections, cursor hides).
    pub fn client_disconnected(&mut self, client: u32) {
        self.shape.client_gone(client);
        self.damage.client_gone(client);
        self.xfixes.client_gone(client);
        self.xkb.client_gone(client);
        self.xi.client_gone(client);
        self.xtest.client_gone(client);
        self.shm.client_gone(client);
    }

    /// True while a client holds an XFIXES HideCursor. Backends can use this
    /// to hide the native cursor.
    pub fn cursor_hidden(&self) -> bool {
        self.xfixes.cursor_hidden()
    }
}

impl Server {
    /// The XKB view of the keyboard layout (cached, refreshed by
    /// `keyboard_changed`)
    pub(crate) fn xkb_keymap(&mut self) -> xkb::Keymap {
        if self.ext.xkb.keymap.is_none() {
            self.ext.xkb.keymap = Some(xkb::Keymap::from_layout(&self.keyboard));
        }
        self.ext.xkb.keymap.clone().unwrap()
    }

    /// Push XFIXES HideCursor/ShowCursor state to the backend when it changed
    pub(crate) fn sync_cursor_visibility(&mut self) {
        let visible = !self.ext.cursor_hidden();
        if visible != self.cursor_visible {
            self.cursor_visible = visible;
            if let Err(e) = self.backend.set_cursor_visible(visible) {
                log::warn!("Backend failed to change cursor visibility: {}", e);
            }
        }
    }

    /// The core keyboard or modifier mapping changed: rebuild the XKB keymap
    pub(crate) fn keyboard_changed(&mut self) {
        self.ext.xkb.keymap = Some(xkb::Keymap::from_layout(&self.keyboard));
    }
}

/// Queue an event (32-byte or XGE GenericEvent) for one client. Events for
/// disconnected clients are dropped; the listener patches the sequence.
fn queue_to(server: &mut Server, client: u32, event: Vec<u8>) {
    if server.live_clients.contains(&client) {
        server.client_events.entry(client).or_default().push(event);
    }
}

fn atom(server: &mut Server, name: &str) -> u32 {
    server.intern_atom(name, false).map(|a| a.0).unwrap_or(0)
}

/// (x, y, width, height, border_width) of a window, root included.
fn window_geometry(server: &Server, window: u32) -> Option<(i16, i16, u16, u16, u16)> {
    if window == server.root_window().id().get() {
        let si = server.get_screen_info();
        return Some((0, 0, si.width, si.height, 0));
    }
    server
        .window_info
        .get(&Window::new(window))
        .map(|i| (i.x, i.y, i.width, i.height, i.border_width))
}

/// (x, y, width, height) of a window or pixmap.
fn drawable_geometry(server: &Server, drawable: u32) -> Option<(i16, i16, u16, u16)> {
    if let Some(p) = server.get_pixmap_info(drawable) {
        return Some((0, 0, p.width, p.height));
    }
    window_geometry(server, drawable).map(|(x, y, w, h, _)| (x, y, w, h))
}

/// Origin (inside the border) of a window in root coordinates.
fn window_abs_origin(server: &Server, window: u32) -> (i32, i32) {
    server.window_origin(Window::new(window))
}

/// Did `client` select XI2 event type `xi_type` on `window` (from either
/// master device)? Used for XI2-over-core precedence.
pub(crate) fn xi2_selected(server: &Server, window: Window, client: u32, xi_type: u16) -> bool {
    server.ext.xi.has_selections()
        && server
            .ext
            .xi
            .client_selected(window.id().get(), client, xi_type)
}

/// Hook for every backend event, called by `Server::poll_and_queue_events`
/// after core event translation: delivers XI2 crossing and focus events.
/// Device events (key, button, motion) are handled by the core input path
/// (see `before_device_event` / `after_device_event` and the XI2 delivery
/// helpers below), so that they freeze and replay with the core events.
pub fn on_backend_event(server: &mut Server, event: &BackendEvent) {
    xinput::on_backend_event(server, event);
}

/// Core state (modifiers | buttons) for an XTEST event processed now
pub(crate) fn xtest_input_state(server: &Server) -> u16 {
    input::core_state(server)
}

/// Called by the core input path when a device event is processed (not
/// when it is queued by a frozen device), before core/XI2 delivery:
/// delivers the XI2 raw event to root-window selectors (raw events ignore
/// grabs).
pub(crate) fn before_device_event(server: &mut Server, ev: &DeviceInput) {
    xinput::deliver_raw(server, ev);
}

/// Called by the core input path after a device event was delivered:
/// updates the XKB state (StateNotify / IndicatorStateNotify).
pub(crate) fn after_device_event(server: &mut Server, ev: &DeviceInput, origin: InputOrigin) {
    input::update_xkb(server, ev, origin);
}

/// Ungrabbed XI2 delivery of a device event, propagating from `source`
/// (stopping after `stop_at`). Returns the window and the first client
/// it was delivered to with that client's XI2 mask there (for implicit
/// grabs).
pub(crate) fn xi2_deliver_normally(
    server: &mut Server,
    ev: &DeviceInput,
    source: Window,
    stop_at: Option<Window>,
) -> Option<(Window, u32, Xi2GrabMask)> {
    input::deliver_xi2(server, input::InputEvent::new(ev, source, stop_at))
}

/// Delivery of a device event through an XI2 grab. Returns true if the
/// grabbing client was sent the event.
pub(crate) fn xi2_deliver_grabbed(
    server: &mut Server,
    grab: &ActiveGrab,
    ev: &DeviceInput,
    source: Window,
) -> bool {
    xinput::deliver_grabbed(server, grab, &input::InputEvent::new(ev, source, None))
}

/// Hook called by the listener before each core request is handled:
/// brings MIT-SHM shared pixmaps the request uses up to date with their
/// segments.
pub fn before_core_request(
    server: &Arc<Mutex<Server>>,
    _client_id: u32,
    header: &[u8],
    data: &[u8],
) {
    let mut guard = server.lock().unwrap();
    shm::before_core_request(&mut guard, header[0], data);
}

impl Server {
    /// Descriptors received (SCM_RIGHTS) from a Unix client, for requests
    /// that take one (MIT-SHM AttachFd)
    #[cfg(unix)]
    pub(crate) fn received_fds(&mut self, client: u32, fds: Vec<std::os::fd::OwnedFd>) {
        self.ext.shm.push_fds(client, fds);
    }

    /// Descriptors to send along with the reply just produced for a client
    /// (MIT-SHM CreateSegment)
    #[cfg(unix)]
    pub(crate) fn take_outgoing_fds(&mut self, client: u32) -> Vec<std::os::fd::OwnedFd> {
        self.ext.shm.take_outgoing_fds(client)
    }
}

/// Hook called by the listener after each core request was handled. It
/// tracks state the extensions need from core requests (window cursors,
/// destroyed resources), writes drawing into MIT-SHM shared pixmaps back
/// to their segments and reports drawing damage to DAMAGE.
pub fn observe_core_request(
    server: &Arc<Mutex<Server>>,
    _client_id: u32,
    header: &[u8],
    data: &[u8],
) {
    let opcode = header[0];
    if !matches!(opcode, 1 | 2 | 4 | 5 | 54 | 61..=77 | 100) {
        return;
    }
    let mut guard = server.lock().unwrap();
    let server = &mut *guard;
    shm::after_core_request(server, opcode, data);
    let r32 = |o: usize| wire::r32(data, o);
    let r16 = |o: usize| wire::r16(data, o) as i32;
    let ri16 = |o: usize| wire::ri16(data, o) as i32;
    match opcode {
        1 | 2 => {
            // CreateWindow / ChangeWindowAttributes: track the cursor attribute
            let (window, mask_off) = if opcode == 1 {
                (r32(0), 24)
            } else {
                (r32(0), 4)
            };
            let mask = r32(mask_off);
            if mask & 0x4000 != 0 {
                let idx = (mask & 0x3fff).count_ones() as usize;
                let cursor = r32(mask_off + 4 + idx * 4);
                if cursor == 0 {
                    server.ext.window_cursors.remove(&window);
                } else {
                    server.ext.window_cursors.insert(window, cursor);
                }
            }
        }
        4 | 5 => {
            // DestroyWindow / DestroySubwindows: drop state of dead windows
            let alive: std::collections::HashSet<u32> =
                server.window_info.keys().map(|w| w.id().get()).collect();
            let root = server.root_window().id().get();
            let ok = |w: u32| w == root || alive.contains(&w);
            server.ext.shape.retain_windows(ok);
            server.ext.xi.retain_windows(ok);
            server.ext.window_cursors.retain(|w, _| ok(*w));
            let pixmaps: std::collections::HashSet<u32> =
                server.pixmap_info.keys().copied().collect();
            server
                .ext
                .damage
                .retain_drawables(|d| ok(d) || pixmaps.contains(&d));
        }
        54 => {
            let pixmap = r32(0);
            server.ext.damage.retain_drawables(|d| d != pixmap);
            server.ext.shm.pixmap_freed(pixmap);
        }
        100 => server.ext.xkb.keymap = None,
        _ => {
            if server.ext.damage.objs.is_empty() {
                return;
            }
            let (drawable, region) = core_drawing_damage(server, header, data, &r32, &r16, &ri16);
            damage::add_damage(server, drawable, &region);
        }
    }
}

/// Area (in drawable coordinates) touched by a core drawing request.
fn core_drawing_damage(
    server: &Server,
    header: &[u8],
    data: &[u8],
    r32: &dyn Fn(usize) -> u32,
    r16: &dyn Fn(usize) -> i32,
    ri16: &dyn Fn(usize) -> i32,
) -> (u32, Region) {
    let opcode = header[0];
    let drawable = if opcode == 62 || opcode == 63 {
        r32(4)
    } else {
        r32(0)
    };
    let (_, _, dw, dh) = drawable_geometry(server, drawable).unwrap_or((0, 0, 0, 0));
    let whole = Region::from_rect(Rect::new(0, 0, dw as i32, dh as i32));
    let gc = server.gcs.get(&crate::protocol::GContext::new(r32(4)));
    let line_margin = || gc.map(line_damage_margin).unwrap_or(1);
    let bbox =
        |pts: &mut dyn Iterator<Item = (i32, i32, i32, i32)>, margin: i32| {
            Region::from_rects(pts.map(|(x, y, w, h)| {
                Rect::new(x - margin, y - margin, w + 2 * margin, h + 2 * margin)
            }))
        };
    let items = |stride: usize, from: usize| {
        (0..data.len().saturating_sub(from) / stride).map(move |i| from + i * stride)
    };
    // Points of a PolyPoint/PolyLine/FillPoly request, made absolute
    let points = |from: usize, relative: bool| {
        let mut pts: Vec<(i32, i32)> = items(4, from).map(|o| (ri16(o), ri16(o + 2))).collect();
        if relative {
            for i in 1..pts.len() {
                pts[i] = (pts[i].0 + pts[i - 1].0, pts[i].1 + pts[i - 1].1);
            }
        }
        pts
    };
    let region = match opcode {
        61 => {
            // ClearArea: zero width/height extend to the window edge
            let (x, y) = (ri16(4), ri16(6));
            let w = if r16(8) == 0 { dw as i32 - x } else { r16(8) };
            let h = if r16(10) == 0 { dh as i32 - y } else { r16(10) };
            Region::from_rect(Rect::new(x, y, w, h))
        }
        62 | 63 => Region::from_rect(Rect::new(ri16(16), ri16(18), r16(20), r16(22))),
        64 => {
            // PolyPoint: one pixel per point
            let pts = points(8, header[1] == 1);
            if pts.len() > MAX_DAMAGE_RECTS {
                points_bbox(&pts, 0)
            } else {
                Region::from_rects(pts.into_iter().map(|(x, y)| Rect::new(x, y, 1, 1)))
            }
        }
        65 => {
            // PolyLine: one box per segment, widened by the line width
            let pts = points(8, header[1] == 1);
            let m = line_margin();
            if pts.len() > MAX_DAMAGE_RECTS || pts.len() == 1 {
                points_bbox(&pts, m)
            } else {
                bbox(
                    &mut pts.windows(2).map(|p| {
                        let ((x1, y1), (x2, y2)) = (p[0], p[1]);
                        (
                            x1.min(x2),
                            y1.min(y2),
                            (x1 - x2).abs() + 1,
                            (y1 - y2).abs() + 1,
                        )
                    }),
                    m,
                )
            }
        }
        66 => {
            let m = line_margin();
            bbox(
                &mut items(8, 8).map(|o| {
                    let (x1, y1, x2, y2) = (ri16(o), ri16(o + 2), ri16(o + 4), ri16(o + 6));
                    (
                        x1.min(x2),
                        y1.min(y2),
                        (x1 - x2).abs() + 1,
                        (y1 - y2).abs() + 1,
                    )
                }),
                m,
            )
        }
        67 | 68 => {
            let m = line_margin();
            let stride = if opcode == 67 { 8 } else { 12 };
            bbox(
                &mut items(stride, 8)
                    .map(|o| (ri16(o), ri16(o + 2), r16(o + 4) + 1, r16(o + 6) + 1)),
                m,
            )
        }
        // FillPoly: bounding box of the (absolute) points
        69 => points_bbox(&points(12, wire::r8(data, 9) == 1), 0),
        70 | 71 => {
            let stride = if opcode == 70 { 8 } else { 12 };
            bbox(
                &mut items(stride, 8).map(|o| (ri16(o), ri16(o + 2), r16(o + 4), r16(o + 6))),
                0,
            )
        }
        72 => Region::from_rect(Rect::new(ri16(12), ri16(14), r16(8), r16(10))),
        74..=77 => text_damage(server, opcode, header[1], data, gc.and_then(|g| g.font)),
        _ => whole.clone(),
    };
    (drawable, region.intersect(&whole))
}

/// Above this many points/segments a drawing request is damaged by its
/// bounding box instead of one rectangle per element
const MAX_DAMAGE_RECTS: usize = 128;

/// How far a line drawn with `gc` can reach beyond its path: half the
/// line width (caps, round joins) or the miter length of the sharpest
/// join X allows (11 degrees, about 5.2 line widths) for wide miter lines
fn line_damage_margin(gc: &crate::backend::BackendGC) -> i32 {
    let lw = gc.line_width as i32;
    if lw > 1 && gc.join_style == crate::protocol::JoinStyle::Miter {
        lw * 11 / 2 + 1
    } else {
        lw / 2 + 1
    }
}

/// Bounding box of points, widened by `margin`
fn points_bbox(pts: &[(i32, i32)], margin: i32) -> Region {
    let (Some(x1), Some(x2), Some(y1), Some(y2)) = (
        pts.iter().map(|p| p.0).min(),
        pts.iter().map(|p| p.0).max(),
        pts.iter().map(|p| p.1).min(),
        pts.iter().map(|p| p.1).max(),
    ) else {
        return Region::empty();
    };
    Region::from_rect(Rect::new(
        x1 - margin,
        y1 - margin,
        x2 - x1 + 1 + 2 * margin,
        y2 - y1 + 1 + 2 * margin,
    ))
}

/// (ascent, descent, character width) of a font for damage bounds: the
/// opened font's metrics, else the server's default font estimate
fn font_extents(server: &Server, font: Option<u32>) -> (i32, i32, i32) {
    match font.and_then(|id| server.fonts.get(id)) {
        Some(f) => {
            let m = &f.metrics;
            (
                (m.font_ascent.max(m.max_bounds.ascent) as i32).max(1),
                (m.font_descent.max(m.max_bounds.descent) as i32).max(0),
                (m.max_bounds.character_width as i32).max(1),
            )
        }
        // Default "fixed" estimate when the font is unknown
        None => (12, 4, 8),
    }
}

/// Damage of a PolyText8/16 or ImageText8/16 request: one box per string,
/// from the font's ascent/descent and an advance estimate, widened by a
/// bearing margin (glyph ink can stick out of the advance box).
fn text_damage(server: &Server, opcode: u8, n: u8, data: &[u8], font: Option<u32>) -> Region {
    let wide = opcode == 75 || opcode == 77;
    let (x0, y) = (wire::ri16(data, 8) as i32, wire::ri16(data, 10) as i32);
    let mut font = font;
    let mut boxes = Vec::new();
    let mut add = |font: Option<u32>, x: i32, chars: i32| -> i32 {
        let (asc, desc, cw) = font_extents(server, font);
        let width = chars * cw;
        let margin = (asc + desc) / 4 + 1;
        boxes.push(Rect::new(
            x - margin,
            y - asc - 1,
            width + 2 * margin,
            asc + desc + 2,
        ));
        width
    };
    if opcode >= 76 {
        // ImageText: string length in the request header
        add(font, x0, n as i32);
        return Region::from_rects(boxes);
    }
    let (mut x, mut off) = (x0, 12usize);
    let unit = if wide { 2 } else { 1 };
    while off + 2 <= data.len() {
        let len = data[off] as usize;
        if len == 255 {
            // Font shift: 4-byte font id, most significant byte first
            let Some(id) = data.get(off + 1..off + 5) else {
                break;
            };
            font = Some(u32::from_be_bytes([id[0], id[1], id[2], id[3]]));
            off += 5;
            continue;
        }
        x += data[off + 1] as i8 as i32;
        if len == 0 {
            off += 2; // delta only (or trailing padding)
            continue;
        }
        let chars = len.min(data.len().saturating_sub(off + 2) / unit) as i32;
        x += add(font, x, chars);
        off += 2 + len * unit;
    }
    Region::from_rects(boxes)
}

/// Handle extension request based on major opcode
pub fn handle_extension_request<S: Write>(
    stream: &mut S,
    header: &[u8],
    data: &[u8],
    major_opcode: u8,
    client_id: u32,
    server: &Arc<Mutex<Server>>,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let minor_opcode = header[1];
    let sequence = u16::from_le_bytes([header[2], header[3]]);

    log::debug!(
        "Extension request: major={}, minor={}, seq={}",
        major_opcode,
        minor_opcode,
        sequence
    );

    // Handlers implemented on top of `ExtState` produce their replies into
    // a buffer while holding the server lock.
    let run = |f: &mut dyn FnMut(&mut Server, &mut Vec<u8>)| -> Vec<u8> {
        let mut out = Vec::new();
        let mut guard = server.lock().unwrap();
        f(&mut guard, &mut out);
        out
    };
    let (minor, seq, client) = (minor_opcode, sequence, client_id);
    let out = match major_opcode {
        SHAPE_MAJOR => run(&mut |s, o| shape::handle(s, client, minor, seq, data, o)),
        SHM_MAJOR => run(&mut |s, o| shm::handle(s, client, minor, seq, data, o)),
        XI_MAJOR => run(&mut |s, o| xinput::handle(s, client, minor, seq, data, o)),
        XTEST_MAJOR => run(&mut |s, o| xtest::handle(s, client, minor, seq, data, o)),
        XKB_MAJOR => run(&mut |s, o| {
            let keymap = s.xkb_keymap();
            xkb::handle(s, client, &keymap, minor, seq, data, o)
        }),
        DAMAGE_MAJOR => run(&mut |s, o| damage::handle(s, client, minor, seq, data, o)),
        XFIXES_MAJOR => {
            let mut handled = false;
            let out = run(&mut |s, o| {
                handled = xfixes::handle(s, client, minor, seq, data, o);
                s.sync_cursor_visibility();
            });
            if !handled {
                return handle_xfixes_request(stream, minor_opcode, sequence, data);
            }
            out
        }
        BIG_REQUESTS_MAJOR => return handle_big_requests(stream, minor_opcode, sequence, data),
        SYNC_MAJOR => return handle_sync_request(stream, minor_opcode, sequence, data),
        RENDER_MAJOR => return handle_render_request(stream, minor_opcode, sequence, data, server),
        RANDR_MAJOR => return handle_randr_request(stream, minor_opcode, sequence, data),
        COMPOSITE_MAJOR => return handle_composite_request(stream, minor_opcode, sequence, data),
        _ => {
            log::debug!("Unknown extension major opcode: {}", major_opcode);
            return Ok(());
        }
    };
    stream.write_all(&out)?;
    Ok(())
}

/// Handle BIG-REQUESTS extension
fn handle_big_requests<S: Write>(
    stream: &mut S,
    minor_opcode: u8,
    sequence: u16,
    _data: &[u8],
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    match minor_opcode {
        0 => {
            // BigReqEnable
            log::debug!("BIG-REQUESTS: Enable");
            let reply = encode_big_requests_enable_reply(sequence);
            stream.write_all(&reply)?;
        }
        _ => {
            log::debug!("BIG-REQUESTS: Unhandled minor opcode {}", minor_opcode);
        }
    }
    Ok(())
}

/// Handle SYNC extension requests
fn handle_sync_request<S: Write>(
    stream: &mut S,
    minor_opcode: u8,
    sequence: u16,
    data: &[u8],
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    match minor_opcode {
        0 => {
            // SyncInitialize
            log::debug!("SYNC: Initialize");
            let reply = encode_sync_initialize_reply(sequence);
            stream.write_all(&reply)?;
        }
        1 => {
            // ListSystemCounters
            log::debug!("SYNC: ListSystemCounters");
            let reply = encode_sync_list_system_counters_reply(sequence);
            stream.write_all(&reply)?;
        }
        2 => {
            // CreateCounter
            if data.len() >= 12 {
                let counter = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
                let initial_hi = i32::from_le_bytes([data[4], data[5], data[6], data[7]]);
                let initial_lo = u32::from_le_bytes([data[8], data[9], data[10], data[11]]);
                log::debug!(
                    "SYNC: CreateCounter counter=0x{:x} initial={}:{}",
                    counter,
                    initial_hi,
                    initial_lo
                );
            }
            // No reply
        }
        3 => {
            // SetCounter
            if data.len() >= 12 {
                let counter = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
                let value_hi = i32::from_le_bytes([data[4], data[5], data[6], data[7]]);
                let value_lo = u32::from_le_bytes([data[8], data[9], data[10], data[11]]);
                log::debug!(
                    "SYNC: SetCounter counter=0x{:x} value={}:{}",
                    counter,
                    value_hi,
                    value_lo
                );
            }
            // No reply
        }
        4 => {
            // ChangeCounter
            if data.len() >= 12 {
                let counter = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
                let amount_hi = i32::from_le_bytes([data[4], data[5], data[6], data[7]]);
                let amount_lo = u32::from_le_bytes([data[8], data[9], data[10], data[11]]);
                log::debug!(
                    "SYNC: ChangeCounter counter=0x{:x} amount={}:{}",
                    counter,
                    amount_hi,
                    amount_lo
                );
            }
            // No reply
        }
        5 => {
            // QueryCounter
            if data.len() >= 4 {
                let counter = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
                log::debug!("SYNC: QueryCounter counter=0x{:x}", counter);
                let reply = encode_sync_query_counter_reply(sequence);
                stream.write_all(&reply)?;
            }
        }
        6 => {
            // DestroyCounter
            if data.len() >= 4 {
                let counter = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
                log::debug!("SYNC: DestroyCounter counter=0x{:x}", counter);
            }
            // No reply
        }
        7 => {
            // Await (wait on triggers)
            log::debug!("SYNC: Await (parsed, no wait)");
            // No reply - would block until conditions met, we just return immediately
        }
        8 => {
            // CreateAlarm
            if data.len() >= 4 {
                let alarm = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
                log::debug!("SYNC: CreateAlarm alarm=0x{:x}", alarm);
            }
            // No reply
        }
        9 => {
            // ChangeAlarm
            if data.len() >= 4 {
                let alarm = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
                log::debug!("SYNC: ChangeAlarm alarm=0x{:x}", alarm);
            }
            // No reply
        }
        10 => {
            // QueryAlarm
            if data.len() >= 4 {
                let alarm = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
                log::debug!("SYNC: QueryAlarm alarm=0x{:x}", alarm);
                let reply = encode_sync_query_alarm_reply(sequence);
                stream.write_all(&reply)?;
            }
        }
        11 => {
            // DestroyAlarm
            if data.len() >= 4 {
                let alarm = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
                log::debug!("SYNC: DestroyAlarm alarm=0x{:x}", alarm);
            }
            // No reply
        }
        12 => {
            // SetPriority
            if data.len() >= 8 {
                let id = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
                let priority = i32::from_le_bytes([data[4], data[5], data[6], data[7]]);
                log::debug!("SYNC: SetPriority id=0x{:x} priority={}", id, priority);
            }
            // No reply
        }
        13 => {
            // GetPriority
            if data.len() >= 4 {
                let id = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
                log::debug!("SYNC: GetPriority id=0x{:x}", id);
                let reply = encode_sync_get_priority_reply(sequence);
                stream.write_all(&reply)?;
            }
        }
        14 => {
            // CreateFence
            if data.len() >= 9 {
                let drawable = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
                let fence = u32::from_le_bytes([data[4], data[5], data[6], data[7]]);
                let initially_triggered = data[8] != 0;
                log::debug!(
                    "SYNC: CreateFence drawable=0x{:x} fence=0x{:x} triggered={}",
                    drawable,
                    fence,
                    initially_triggered
                );
            }
            // No reply
        }
        15 => {
            // TriggerFence
            if data.len() >= 4 {
                let fence = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
                log::debug!("SYNC: TriggerFence fence=0x{:x}", fence);
            }
            // No reply
        }
        16 => {
            // ResetFence
            if data.len() >= 4 {
                let fence = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
                log::debug!("SYNC: ResetFence fence=0x{:x}", fence);
            }
            // No reply
        }
        17 => {
            // DestroyFence
            if data.len() >= 4 {
                let fence = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
                log::debug!("SYNC: DestroyFence fence=0x{:x}", fence);
            }
            // No reply
        }
        18 => {
            // QueryFence
            if data.len() >= 4 {
                let fence = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
                log::debug!("SYNC: QueryFence fence=0x{:x}", fence);
                let reply = encode_sync_query_fence_reply(sequence);
                stream.write_all(&reply)?;
            }
        }
        19 => {
            // AwaitFence
            log::debug!("SYNC: AwaitFence (parsed, no wait)");
            // No reply - would block until fences triggered, we just return immediately
        }
        _ => {
            log::debug!("SYNC: Unhandled minor opcode {}", minor_opcode);
        }
    }
    Ok(())
}

/// Handle XFIXES extension requests
fn handle_xfixes_request<S: Write>(
    stream: &mut S,
    minor_opcode: u8,
    sequence: u16,
    data: &[u8],
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    match minor_opcode {
        0 => {
            // XFixesQueryVersion
            log::debug!("XFIXES: QueryVersion");
            let reply = encode_xfixes_query_version_reply(sequence);
            stream.write_all(&reply)?;
        }
        1 => {
            // XFixesChangeSaveSet
            if data.len() >= 8 {
                let mode = data[0];
                let target = data[1];
                let map = data[2];
                let window = u32::from_le_bytes([data[4], data[5], data[6], data[7]]);
                log::debug!(
                    "XFIXES: ChangeSaveSet mode={} target={} map={} window=0x{:x}",
                    mode,
                    target,
                    map,
                    window
                );
            }
            // No reply
        }
        2 => {
            // XFixesSelectSelectionInput
            if data.len() >= 12 {
                let window = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
                let selection = u32::from_le_bytes([data[4], data[5], data[6], data[7]]);
                let event_mask = u32::from_le_bytes([data[8], data[9], data[10], data[11]]);
                log::debug!(
                    "XFIXES: SelectSelectionInput window=0x{:x} selection={} event_mask=0x{:x}",
                    window,
                    selection,
                    event_mask
                );
            }
            // No reply - enables SelectionNotify events
        }
        3 => {
            // XFixesSelectCursorInput
            if data.len() >= 8 {
                let window = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
                let event_mask = u32::from_le_bytes([data[4], data[5], data[6], data[7]]);
                log::debug!(
                    "XFIXES: SelectCursorInput window=0x{:x} event_mask=0x{:x}",
                    window,
                    event_mask
                );
            }
            // No reply - enables CursorNotify events
        }
        4 => {
            // XFixesGetCursorImage
            log::debug!("XFIXES: GetCursorImage");
            // Return a minimal cursor image (1x1 transparent)
            let reply = encode_xfixes_get_cursor_image_reply(sequence);
            stream.write_all(&reply)?;
        }
        20 => {
            // XFixesSetGCClipRegion
            if data.len() >= 12 {
                let gc = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
                let x_origin = i16::from_le_bytes([data[4], data[5]]);
                let y_origin = i16::from_le_bytes([data[6], data[7]]);
                let region = u32::from_le_bytes([data[8], data[9], data[10], data[11]]);
                log::debug!(
                    "XFIXES: SetGCClipRegion gc=0x{:x} origin=({},{}) region=0x{:x}",
                    gc,
                    x_origin,
                    y_origin,
                    region
                );
            }
            // No reply
        }
        22 => {
            // XFixesSetPictureClipRegion
            if data.len() >= 12 {
                let picture = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
                let x_origin = i16::from_le_bytes([data[4], data[5]]);
                let y_origin = i16::from_le_bytes([data[6], data[7]]);
                let region = u32::from_le_bytes([data[8], data[9], data[10], data[11]]);
                log::debug!(
                    "XFIXES: SetPictureClipRegion picture=0x{:x} origin=({},{}) region=0x{:x}",
                    picture,
                    x_origin,
                    y_origin,
                    region
                );
            }
            // No reply
        }
        23 => {
            // XFixesSetCursorName
            if data.len() >= 6 {
                let cursor = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
                let name_len = u16::from_le_bytes([data[4], data[5]]) as usize;
                let name = if data.len() >= 8 + name_len {
                    String::from_utf8_lossy(&data[8..8 + name_len]).to_string()
                } else {
                    String::new()
                };
                log::debug!("XFIXES: SetCursorName cursor=0x{:x} name={}", cursor, name);
            }
            // No reply
        }
        24 => {
            // XFixesGetCursorName
            if data.len() >= 4 {
                let cursor = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
                log::debug!("XFIXES: GetCursorName cursor=0x{:x}", cursor);
                // Return empty name
                let reply = encode_xfixes_get_cursor_name_reply(sequence, 0, "");
                stream.write_all(&reply)?;
            }
        }
        25 => {
            // XFixesGetCursorImageAndName
            log::debug!("XFIXES: GetCursorImageAndName");
            // Return minimal cursor info with empty name
            let reply = encode_xfixes_get_cursor_image_and_name_reply(sequence);
            stream.write_all(&reply)?;
        }
        26 => {
            // XFixesChangeCursor
            if data.len() >= 8 {
                let src = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
                let dst = u32::from_le_bytes([data[4], data[5], data[6], data[7]]);
                log::debug!("XFIXES: ChangeCursor src=0x{:x} dst=0x{:x}", src, dst);
            }
            // No reply
        }
        27 => {
            // XFixesChangeCursorByName
            if data.len() >= 6 {
                let src = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
                let name_len = u16::from_le_bytes([data[4], data[5]]) as usize;
                let name = if data.len() >= 8 + name_len {
                    String::from_utf8_lossy(&data[8..8 + name_len]).to_string()
                } else {
                    String::new()
                };
                log::debug!("XFIXES: ChangeCursorByName src=0x{:x} name={}", src, name);
            }
            // No reply
        }
        31 => {
            // XFixesCreatePointerBarrier (version 5.0+)
            if data.len() >= 28 {
                let barrier = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
                let window = u32::from_le_bytes([data[4], data[5], data[6], data[7]]);
                let x1 = i16::from_le_bytes([data[8], data[9]]);
                let y1 = i16::from_le_bytes([data[10], data[11]]);
                let x2 = i16::from_le_bytes([data[12], data[13]]);
                let y2 = i16::from_le_bytes([data[14], data[15]]);
                let directions = u32::from_le_bytes([data[16], data[17], data[18], data[19]]);
                log::debug!(
                    "XFIXES: CreatePointerBarrier barrier=0x{:x} window=0x{:x} ({},{}) to ({},{}) directions=0x{:x}",
                    barrier,
                    window,
                    x1, y1, x2, y2,
                    directions
                );
            }
            // No reply
        }
        32 => {
            // XFixesDeletePointerBarrier (version 5.0+)
            if data.len() >= 4 {
                let barrier = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
                log::debug!("XFIXES: DeletePointerBarrier barrier=0x{:x}", barrier);
            }
            // No reply
        }
        _ => {
            log::debug!("XFIXES: Unhandled minor opcode {}", minor_opcode);
        }
    }
    Ok(())
}

/// Handle RENDER extension requests
fn handle_render_request<S: Write>(
    stream: &mut S,
    minor_opcode: u8,
    sequence: u16,
    data: &[u8],
    server: &Arc<Mutex<Server>>,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    match minor_opcode {
        0 => {
            // RenderQueryVersion
            log::debug!("RENDER: QueryVersion");
            let reply = encode_render_query_version_reply(sequence);
            stream.write_all(&reply)?;
        }
        1 => {
            // RenderQueryPictFormats
            log::debug!("RENDER: QueryPictFormats");
            let reply = encode_render_query_pict_formats_reply(sequence);
            stream.write_all(&reply)?;
        }
        4 => {
            // RenderCreatePicture
            // Format: picture(4) + drawable(4) + format(4) + value_mask(4) + values...
            if data.len() >= 16 {
                let picture_id = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
                let drawable = u32::from_le_bytes([data[4], data[5], data[6], data[7]]);
                let format = u32::from_le_bytes([data[8], data[9], data[10], data[11]]);
                log::debug!(
                    "RENDER: CreatePicture picture=0x{:x} drawable=0x{:x} format={}",
                    picture_id,
                    drawable,
                    format
                );
                let mut server = server.lock().unwrap();
                server.create_picture(picture_id, drawable, format);
            }
        }
        5 => {
            // RenderChangePicture - no reply needed
            log::debug!("RENDER: ChangePicture");
        }
        6 => {
            // RenderSetPictureClipRectangles - no reply needed
            log::debug!("RENDER: SetPictureClipRectangles");
        }
        7 => {
            // RenderFreePicture
            if data.len() >= 4 {
                let picture_id = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
                log::debug!("RENDER: FreePicture picture=0x{:x}", picture_id);
                let mut server = server.lock().unwrap();
                server.free_picture(picture_id);
            }
        }
        8 => {
            // RenderComposite - no reply needed
            log::debug!("RENDER: Composite");
        }
        10 => {
            // RenderTrapezoids
            // Format: op(1) + unused(3) + src(4) + dst(4) + mask_format(4) + src_x(2) + src_y(2) + trapezoids...
            if data.len() >= 24 {
                let op = data[0];
                let src_picture = u32::from_le_bytes([data[4], data[5], data[6], data[7]]);
                let dst_picture = u32::from_le_bytes([data[8], data[9], data[10], data[11]]);
                let mask_format = u32::from_le_bytes([data[12], data[13], data[14], data[15]]);
                let src_x = i16::from_le_bytes([data[16], data[17]]);
                let src_y = i16::from_le_bytes([data[18], data[19]]);

                // Each trapezoid is 40 bytes (10 * 4-byte fixed-point values)
                let trap_data = &data[20..];
                let num_trapezoids = trap_data.len() / 40;

                log::debug!(
                    "RENDER: Trapezoids op={} src=0x{:x} dst=0x{:x} mask_format={} src=({},{}) count={}",
                    op,
                    src_picture,
                    dst_picture,
                    mask_format,
                    src_x,
                    src_y,
                    num_trapezoids
                );

                let mut trapezoids = Vec::with_capacity(num_trapezoids);
                for i in 0..num_trapezoids {
                    let offset = i * 40;
                    let trap = RenderTrapezoid {
                        top: i32::from_le_bytes([
                            trap_data[offset],
                            trap_data[offset + 1],
                            trap_data[offset + 2],
                            trap_data[offset + 3],
                        ]),
                        bottom: i32::from_le_bytes([
                            trap_data[offset + 4],
                            trap_data[offset + 5],
                            trap_data[offset + 6],
                            trap_data[offset + 7],
                        ]),
                        left_x1: i32::from_le_bytes([
                            trap_data[offset + 8],
                            trap_data[offset + 9],
                            trap_data[offset + 10],
                            trap_data[offset + 11],
                        ]),
                        left_y1: i32::from_le_bytes([
                            trap_data[offset + 12],
                            trap_data[offset + 13],
                            trap_data[offset + 14],
                            trap_data[offset + 15],
                        ]),
                        left_x2: i32::from_le_bytes([
                            trap_data[offset + 16],
                            trap_data[offset + 17],
                            trap_data[offset + 18],
                            trap_data[offset + 19],
                        ]),
                        left_y2: i32::from_le_bytes([
                            trap_data[offset + 20],
                            trap_data[offset + 21],
                            trap_data[offset + 22],
                            trap_data[offset + 23],
                        ]),
                        right_x1: i32::from_le_bytes([
                            trap_data[offset + 24],
                            trap_data[offset + 25],
                            trap_data[offset + 26],
                            trap_data[offset + 27],
                        ]),
                        right_y1: i32::from_le_bytes([
                            trap_data[offset + 28],
                            trap_data[offset + 29],
                            trap_data[offset + 30],
                            trap_data[offset + 31],
                        ]),
                        right_x2: i32::from_le_bytes([
                            trap_data[offset + 32],
                            trap_data[offset + 33],
                            trap_data[offset + 34],
                            trap_data[offset + 35],
                        ]),
                        right_y2: i32::from_le_bytes([
                            trap_data[offset + 36],
                            trap_data[offset + 37],
                            trap_data[offset + 38],
                            trap_data[offset + 39],
                        ]),
                    };
                    trapezoids.push(trap);
                }

                let mut server = server.lock().unwrap();
                if let Err(e) = server.render_trapezoids(
                    op,
                    src_picture,
                    dst_picture,
                    mask_format,
                    src_x,
                    src_y,
                    &trapezoids,
                ) {
                    log::warn!("RENDER: Trapezoids error: {}", e);
                }
                if let Some(drawable) = server.get_picture(dst_picture).map(|p| p.drawable) {
                    damage::add_damage_whole(&mut server, drawable);
                }
            }
        }
        11 => {
            // RenderTriangles - no reply needed
            log::debug!("RENDER: Triangles");
        }
        17 => {
            // RenderCreateGlyphSet - no reply needed
            log::debug!("RENDER: CreateGlyphSet");
        }
        18 => {
            // RenderReferenceGlyphSet - no reply needed
            log::debug!("RENDER: ReferenceGlyphSet");
        }
        19 => {
            // RenderFreeGlyphSet - no reply needed
            log::debug!("RENDER: FreeGlyphSet");
        }
        20 => {
            // RenderAddGlyphs - no reply needed
            log::debug!("RENDER: AddGlyphs");
        }
        23 => {
            // RenderCompositeGlyphs8 - no reply needed
            log::debug!("RENDER: CompositeGlyphs8");
        }
        24 => {
            // RenderCompositeGlyphs16 - no reply needed
            log::debug!("RENDER: CompositeGlyphs16");
        }
        25 => {
            // RenderCompositeGlyphs32 - no reply needed
            log::debug!("RENDER: CompositeGlyphs32");
        }
        26 => {
            // RenderFillRectangles - no reply needed
            log::debug!("RENDER: FillRectangles");
        }
        27 => {
            // RenderCreateCursor - no reply needed
            log::debug!("RENDER: CreateCursor");
        }
        28 => {
            // RenderSetPictureTransform - no reply needed
            log::debug!("RENDER: SetPictureTransform");
        }
        29 => {
            // RenderQueryFilters
            log::debug!("RENDER: QueryFilters");
            let reply = encode_render_query_filters_reply(sequence);
            stream.write_all(&reply)?;
        }
        30 => {
            // RenderSetPictureFilter - no reply needed
            log::debug!("RENDER: SetPictureFilter");
        }
        31 => {
            // RenderCreateAnimCursor - no reply needed
            log::debug!("RENDER: CreateAnimCursor");
        }
        32 => {
            // RenderAddTraps - no reply needed
            log::debug!("RENDER: AddTraps");
        }
        33 => {
            // RenderCreateSolidFill
            // Format: picture(4) + color(8: red(2) + green(2) + blue(2) + alpha(2))
            if data.len() >= 12 {
                let picture_id = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
                let red = u16::from_le_bytes([data[4], data[5]]);
                let green = u16::from_le_bytes([data[6], data[7]]);
                let blue = u16::from_le_bytes([data[8], data[9]]);
                let alpha = u16::from_le_bytes([data[10], data[11]]);
                log::debug!(
                    "RENDER: CreateSolidFill picture=0x{:x} rgba({},{},{},{})",
                    picture_id,
                    red,
                    green,
                    blue,
                    alpha
                );
                let mut server = server.lock().unwrap();
                server.create_solid_fill(picture_id, red, green, blue, alpha);
            }
        }
        34 => {
            // RenderCreateLinearGradient - no reply needed
            log::debug!("RENDER: CreateLinearGradient");
        }
        35 => {
            // RenderCreateRadialGradient - no reply needed
            log::debug!("RENDER: CreateRadialGradient");
        }
        36 => {
            // RenderCreateConicalGradient - no reply needed
            log::debug!("RENDER: CreateConicalGradient");
        }
        _ => {
            log::debug!("RENDER: Unhandled minor opcode {}", minor_opcode);
        }
    }
    Ok(())
}

/// Handle RANDR extension requests
fn handle_randr_request<S: Write>(
    stream: &mut S,
    minor_opcode: u8,
    sequence: u16,
    data: &[u8],
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    match minor_opcode {
        0 => {
            // RRQueryVersion
            log::debug!("RANDR: QueryVersion");
            let reply = encode_randr_query_version_reply(sequence);
            stream.write_all(&reply)?;
        }
        2 => {
            // RRSelectInput
            if data.len() >= 6 {
                let window = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
                let enable = u16::from_le_bytes([data[4], data[5]]);
                log::debug!(
                    "RANDR: SelectInput window=0x{:x} enable=0x{:x}",
                    window,
                    enable
                );
            }
            // No reply
        }
        4 => {
            // RRGetScreenSizeRange
            if data.len() >= 4 {
                let window = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
                log::debug!("RANDR: GetScreenSizeRange window=0x{:x}", window);
                let reply = encode_randr_get_screen_size_range_reply(sequence);
                stream.write_all(&reply)?;
            }
        }
        5 => {
            // RRSetScreenSize
            if data.len() >= 12 {
                let window = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
                let width = u16::from_le_bytes([data[4], data[5]]);
                let height = u16::from_le_bytes([data[6], data[7]]);
                let mm_width = u32::from_le_bytes([data[8], data[9], data[10], data[11]]);
                log::debug!(
                    "RANDR: SetScreenSize window=0x{:x} {}x{} ({}mm)",
                    window,
                    width,
                    height,
                    mm_width
                );
            }
            // No reply
        }
        6 => {
            // RRGetScreenResources
            if data.len() >= 4 {
                let window = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
                log::debug!("RANDR: GetScreenResources window=0x{:x}", window);
                let reply = encode_randr_get_screen_resources_reply(sequence);
                stream.write_all(&reply)?;
            }
        }
        7 => {
            // RRGetOutputInfo
            if data.len() >= 8 {
                let output = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
                let config_timestamp = u32::from_le_bytes([data[4], data[5], data[6], data[7]]);
                log::debug!(
                    "RANDR: GetOutputInfo output=0x{:x} config_timestamp={}",
                    output,
                    config_timestamp
                );
                let reply = encode_randr_get_output_info_reply(sequence, output);
                stream.write_all(&reply)?;
            }
        }
        8 => {
            // RRListOutputProperties
            if data.len() >= 4 {
                let output = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
                log::debug!("RANDR: ListOutputProperties output=0x{:x}", output);
                let reply = encode_randr_list_output_properties_reply(sequence);
                stream.write_all(&reply)?;
            }
        }
        9 => {
            // RRQueryOutputProperty
            if data.len() >= 8 {
                let output = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
                let property = u32::from_le_bytes([data[4], data[5], data[6], data[7]]);
                log::debug!(
                    "RANDR: QueryOutputProperty output=0x{:x} property={}",
                    output,
                    property
                );
                let reply = encode_randr_query_output_property_reply(sequence);
                stream.write_all(&reply)?;
            }
        }
        13 => {
            // RRGetOutputProperty
            if data.len() >= 24 {
                let output = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
                let property = u32::from_le_bytes([data[4], data[5], data[6], data[7]]);
                log::debug!(
                    "RANDR: GetOutputProperty output=0x{:x} property={}",
                    output,
                    property
                );
                // Return empty property (type=None)
                let reply = encode_randr_get_output_property_reply(sequence);
                stream.write_all(&reply)?;
            }
        }
        18 => {
            // RRGetCrtcInfo
            if data.len() >= 8 {
                let crtc = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
                let config_timestamp = u32::from_le_bytes([data[4], data[5], data[6], data[7]]);
                log::debug!(
                    "RANDR: GetCrtcInfo crtc=0x{:x} config_timestamp={}",
                    crtc,
                    config_timestamp
                );
                let reply = encode_randr_get_crtc_info_reply(sequence, crtc);
                stream.write_all(&reply)?;
            }
        }
        20 => {
            // RRGetCrtcGammaSize
            if data.len() >= 4 {
                let crtc = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
                log::debug!("RANDR: GetCrtcGammaSize crtc=0x{:x}", crtc);
                let reply = encode_randr_get_crtc_gamma_size_reply(sequence);
                stream.write_all(&reply)?;
            }
        }
        21 => {
            // RRGetCrtcGamma
            if data.len() >= 4 {
                let crtc = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
                log::debug!("RANDR: GetCrtcGamma crtc=0x{:x}", crtc);
                let reply = encode_randr_get_crtc_gamma_reply(sequence);
                stream.write_all(&reply)?;
            }
        }
        22 => {
            // RRSetCrtcGamma
            if data.len() >= 6 {
                let crtc = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
                let size = u16::from_le_bytes([data[4], data[5]]);
                log::debug!("RANDR: SetCrtcGamma crtc=0x{:x} size={}", crtc, size);
            }
            // No reply
        }
        23 => {
            // RRGetScreenResourcesCurrent (same as GetScreenResources but faster)
            if data.len() >= 4 {
                let window = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
                log::debug!("RANDR: GetScreenResourcesCurrent window=0x{:x}", window);
                let reply = encode_randr_get_screen_resources_reply(sequence);
                stream.write_all(&reply)?;
            }
        }
        29 => {
            // RRGetOutputPrimary
            if data.len() >= 4 {
                let window = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
                log::debug!("RANDR: GetOutputPrimary window=0x{:x}", window);
                let reply = encode_randr_get_output_primary_reply(sequence);
                stream.write_all(&reply)?;
            }
        }
        30 => {
            // RRGetProviders
            if data.len() >= 4 {
                let window = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
                log::debug!("RANDR: GetProviders window=0x{:x}", window);
                let reply = encode_randr_get_providers_reply(sequence);
                stream.write_all(&reply)?;
            }
        }
        31 => {
            // RRGetProviderInfo
            if data.len() >= 8 {
                let provider = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
                let config_timestamp = u32::from_le_bytes([data[4], data[5], data[6], data[7]]);
                log::debug!(
                    "RANDR: GetProviderInfo provider=0x{:x} config_timestamp={}",
                    provider,
                    config_timestamp
                );
                let reply = encode_randr_get_provider_info_reply(sequence);
                stream.write_all(&reply)?;
            }
        }
        _ => {
            log::debug!("RANDR: Unhandled minor opcode {}", minor_opcode);
        }
    }
    Ok(())
}

/// Handle COMPOSITE extension requests
fn handle_composite_request<S: Write>(
    stream: &mut S,
    minor_opcode: u8,
    sequence: u16,
    data: &[u8],
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    match minor_opcode {
        0 => {
            // CompositeQueryVersion
            log::debug!("COMPOSITE: QueryVersion");
            let reply = encode_composite_query_version_reply(sequence);
            stream.write_all(&reply)?;
        }
        1 => {
            // CompositeRedirectWindow
            if data.len() >= 5 {
                let window = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
                let update = data[4];
                log::debug!(
                    "COMPOSITE: RedirectWindow window=0x{:x} update={}",
                    window,
                    update
                );
            }
            // No reply for RedirectWindow
        }
        2 => {
            // CompositeRedirectSubwindows
            if data.len() >= 5 {
                let window = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
                let update = data[4];
                log::debug!(
                    "COMPOSITE: RedirectSubwindows window=0x{:x} update={}",
                    window,
                    update
                );
            }
            // No reply
        }
        3 => {
            // CompositeUnredirectWindow
            if data.len() >= 5 {
                let window = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
                let update = data[4];
                log::debug!(
                    "COMPOSITE: UnredirectWindow window=0x{:x} update={}",
                    window,
                    update
                );
            }
            // No reply
        }
        4 => {
            // CompositeUnredirectSubwindows
            if data.len() >= 5 {
                let window = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
                let update = data[4];
                log::debug!(
                    "COMPOSITE: UnredirectSubwindows window=0x{:x} update={}",
                    window,
                    update
                );
            }
            // No reply
        }
        6 => {
            // CompositeNameWindowPixmap
            if data.len() >= 8 {
                let window = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
                let pixmap = u32::from_le_bytes([data[4], data[5], data[6], data[7]]);
                log::debug!(
                    "COMPOSITE: NameWindowPixmap window=0x{:x} pixmap=0x{:x}",
                    window,
                    pixmap
                );
            }
            // No reply - creates a pixmap
        }
        7 => {
            // CompositeGetOverlayWindow
            if data.len() >= 4 {
                let window = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
                log::debug!("COMPOSITE: GetOverlayWindow window=0x{:x}", window);
                // Return the root window as overlay for now
                let reply = encode_composite_get_overlay_window_reply(sequence, window);
                stream.write_all(&reply)?;
            }
        }
        8 => {
            // CompositeReleaseOverlayWindow
            if data.len() >= 4 {
                let window = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
                log::debug!("COMPOSITE: ReleaseOverlayWindow window=0x{:x}", window);
            }
            // No reply
        }
        _ => {
            log::debug!("COMPOSITE: Unhandled minor opcode {}", minor_opcode);
        }
    }
    Ok(())
}

// Reply encoders

fn write_u16_le(value: u16) -> [u8; 2] {
    value.to_le_bytes()
}

fn write_u32_le(value: u32) -> [u8; 4] {
    value.to_le_bytes()
}

fn encode_big_requests_enable_reply(sequence: u16) -> Vec<u8> {
    let mut buffer = vec![0u8; 32];
    buffer[0] = 1; // Reply
    buffer[2..4].copy_from_slice(&write_u16_le(sequence));
    buffer[4..8].copy_from_slice(&write_u32_le(0)); // length
                                                    // Maximum request length in 4-byte units (4MB)
    buffer[8..12].copy_from_slice(&write_u32_le(0x100000));
    buffer
}

fn encode_sync_initialize_reply(sequence: u16) -> Vec<u8> {
    let mut buffer = vec![0u8; 32];
    buffer[0] = 1; // Reply
    buffer[2..4].copy_from_slice(&write_u16_le(sequence));
    buffer[4..8].copy_from_slice(&write_u32_le(0)); // length
    buffer[8] = 3; // major version
    buffer[9] = 1; // minor version
    buffer
}

/// Encode SYNC ListSystemCounters reply
/// Returns a single system counter "SERVERTIME" for basic compatibility
fn encode_sync_list_system_counters_reply(sequence: u16) -> Vec<u8> {
    // System counter info: COUNTER (4) + resolution_hi (4) + resolution_lo (4) + name_len (2) + pad + name
    let counter_name = b"SERVERTIME";
    let name_len = counter_name.len() as u16;
    let name_padded = (name_len as usize).div_ceil(4) * 4;

    // One system counter: 4 + 4 + 4 + 2 + 2 + name_padded = 16 + name_padded
    let counter_size = 16 + name_padded;
    let reply_length = counter_size / 4;

    let mut buffer = vec![0u8; 32];
    buffer[0] = 1; // Reply
    buffer[2..4].copy_from_slice(&write_u16_le(sequence));
    buffer[4..8].copy_from_slice(&write_u32_le(reply_length as u32));
    buffer[8..12].copy_from_slice(&write_u32_le(1)); // num_counters

    // System counter entry
    buffer.extend(write_u32_le(0x100)); // COUNTER ID
    buffer.extend(write_u32_le(0)); // resolution_hi
    buffer.extend(write_u32_le(1000)); // resolution_lo (1ms)
    buffer.extend(write_u16_le(name_len));
    buffer.extend([0u8; 2]); // pad
    buffer.extend_from_slice(counter_name);
    while !buffer.len().is_multiple_of(4) {
        buffer.push(0);
    }

    buffer
}

/// Encode SYNC QueryCounter reply
/// Returns a zero counter value
fn encode_sync_query_counter_reply(sequence: u16) -> Vec<u8> {
    let mut buffer = vec![0u8; 32];
    buffer[0] = 1; // Reply
    buffer[2..4].copy_from_slice(&write_u16_le(sequence));
    buffer[4..8].copy_from_slice(&write_u32_le(0)); // length
    buffer[8..12].copy_from_slice(&write_u32_le(0)); // counter_value_hi
    buffer[12..16].copy_from_slice(&write_u32_le(0)); // counter_value_lo
    buffer
}

/// Encode SYNC QueryAlarm reply
/// Returns default alarm state
fn encode_sync_query_alarm_reply(sequence: u16) -> Vec<u8> {
    let mut buffer = vec![0u8; 32 + 8]; // Base + extra
    buffer[0] = 1; // Reply
    buffer[2..4].copy_from_slice(&write_u16_le(sequence));
    buffer[4..8].copy_from_slice(&write_u32_le(2)); // length (8 extra bytes)
                                                    // trigger counter, value_type, value, test_type
    buffer[8..12].copy_from_slice(&write_u32_le(0)); // counter (None)
    buffer[12..16].copy_from_slice(&write_u32_le(0)); // value_type (Absolute)
    buffer[16..20].copy_from_slice(&write_u32_le(0)); // value_hi
    buffer[20..24].copy_from_slice(&write_u32_le(0)); // value_lo
    buffer[24..28].copy_from_slice(&write_u32_le(0)); // test_type (PositiveTransition)
    buffer[28..32].copy_from_slice(&write_u32_le(0)); // delta_hi
                                                      // delta_lo, events, state in extra data
    buffer[32..36].copy_from_slice(&write_u32_le(0)); // delta_lo
    buffer[36] = 1; // events (true)
    buffer[37] = 1; // state (Active)
    buffer[38..40].copy_from_slice(&write_u16_le(0)); // pad
    buffer
}

/// Encode SYNC GetPriority reply
fn encode_sync_get_priority_reply(sequence: u16) -> Vec<u8> {
    let mut buffer = vec![0u8; 32];
    buffer[0] = 1; // Reply
    buffer[2..4].copy_from_slice(&write_u16_le(sequence));
    buffer[4..8].copy_from_slice(&write_u32_le(0)); // length
    buffer[8..12].copy_from_slice(&write_u32_le(0)); // priority (0 = normal)
    buffer
}

/// Encode SYNC QueryFence reply
fn encode_sync_query_fence_reply(sequence: u16) -> Vec<u8> {
    let mut buffer = vec![0u8; 32];
    buffer[0] = 1; // Reply
    buffer[2..4].copy_from_slice(&write_u16_le(sequence));
    buffer[4..8].copy_from_slice(&write_u32_le(0)); // length
    buffer[8] = 1; // triggered (true - fence is always triggered)
    buffer
}

fn encode_xfixes_query_version_reply(sequence: u16) -> Vec<u8> {
    let mut buffer = vec![0u8; 32];
    buffer[0] = 1; // Reply
    buffer[2..4].copy_from_slice(&write_u16_le(sequence));
    buffer[4..8].copy_from_slice(&write_u32_le(0)); // length
    buffer[8..12].copy_from_slice(&write_u32_le(5)); // major version
    buffer[12..16].copy_from_slice(&write_u32_le(0)); // minor version
    buffer
}

fn encode_render_query_version_reply(sequence: u16) -> Vec<u8> {
    let mut buffer = vec![0u8; 32];
    buffer[0] = 1; // Reply
    buffer[2..4].copy_from_slice(&write_u16_le(sequence));
    buffer[4..8].copy_from_slice(&write_u32_le(0)); // length
    buffer[8..12].copy_from_slice(&write_u32_le(0)); // major version
    buffer[12..16].copy_from_slice(&write_u32_le(11)); // minor version
    buffer
}

fn encode_randr_query_version_reply(sequence: u16) -> Vec<u8> {
    let mut buffer = vec![0u8; 32];
    buffer[0] = 1; // Reply
    buffer[2..4].copy_from_slice(&write_u16_le(sequence));
    buffer[4..8].copy_from_slice(&write_u32_le(0)); // length
    buffer[8..12].copy_from_slice(&write_u32_le(1)); // major version
    buffer[12..16].copy_from_slice(&write_u32_le(5)); // minor version
    buffer
}

fn encode_randr_get_screen_size_range_reply(sequence: u16) -> Vec<u8> {
    let mut buffer = vec![0u8; 32];
    buffer[0] = 1; // Reply
    buffer[2..4].copy_from_slice(&write_u16_le(sequence));
    buffer[4..8].copy_from_slice(&write_u32_le(0)); // length
    buffer[8..10].copy_from_slice(&write_u16_le(320)); // min_width
    buffer[10..12].copy_from_slice(&write_u16_le(200)); // min_height
    buffer[12..14].copy_from_slice(&write_u16_le(8192)); // max_width
    buffer[14..16].copy_from_slice(&write_u16_le(8192)); // max_height
    buffer
}

/// Encode RANDR GetScreenResources reply
/// Returns a single CRTC, single output, and a common mode (1920x1080@60)
fn encode_randr_get_screen_resources_reply(sequence: u16) -> Vec<u8> {
    let timestamp: u32 = 1;
    let config_timestamp: u32 = 1;

    // We'll report 1 CRTC, 1 output, 1 mode
    let crtc_id: u32 = 0x50; // CRTC ID
    let output_id: u32 = 0x60; // Output ID

    // Mode info: 1920x1080@60Hz
    let mode_id: u32 = 0x70;
    let mode_width: u16 = 1920;
    let mode_height: u16 = 1080;
    let mode_dot_clock: u32 = 148500000; // 148.5 MHz
    let mode_hsync_start: u16 = 2008;
    let mode_hsync_end: u16 = 2052;
    let mode_htotal: u16 = 2200;
    let mode_hskew: u16 = 0;
    let mode_vsync_start: u16 = 1084;
    let mode_vsync_end: u16 = 1089;
    let mode_vtotal: u16 = 1125;
    let mode_name_len: u16 = 12; // "1920x1080_60"
    let mode_flags: u32 = 0; // No special flags

    // Mode name: "1920x1080_60" (12 bytes, pad to 12)
    let mode_name = b"1920x1080_60";

    // Calculate sizes
    let num_crtcs: u16 = 1;
    let num_outputs: u16 = 1;
    let num_modes: u16 = 1;
    let names_len: u16 = 12; // mode name length

    // ModeInfo is 32 bytes
    // Extra data: CRTCs (4 bytes each) + Outputs (4 bytes each) + ModeInfos (32 bytes each) + names
    let crtcs_bytes = 4 * num_crtcs as usize;
    let outputs_bytes = 4 * num_outputs as usize;
    let modes_bytes = 32 * num_modes as usize;
    let names_bytes = (names_len as usize).div_ceil(4) * 4; // pad to 4
    let extra_len = crtcs_bytes + outputs_bytes + modes_bytes + names_bytes;
    let reply_length = extra_len / 4;

    let mut buffer = vec![0u8; 32];
    buffer[0] = 1; // Reply
    buffer[2..4].copy_from_slice(&write_u16_le(sequence));
    buffer[4..8].copy_from_slice(&write_u32_le(reply_length as u32));
    buffer[8..12].copy_from_slice(&write_u32_le(timestamp));
    buffer[12..16].copy_from_slice(&write_u32_le(config_timestamp));
    buffer[16..18].copy_from_slice(&write_u16_le(num_crtcs));
    buffer[18..20].copy_from_slice(&write_u16_le(num_outputs));
    buffer[20..22].copy_from_slice(&write_u16_le(num_modes));
    buffer[22..24].copy_from_slice(&write_u16_le(names_len));
    // buffer[24..32] unused

    // Append CRTCs
    buffer.extend(write_u32_le(crtc_id));

    // Append Outputs
    buffer.extend(write_u32_le(output_id));

    // Append ModeInfo (32 bytes)
    buffer.extend(write_u32_le(mode_id));
    buffer.extend(write_u16_le(mode_width));
    buffer.extend(write_u16_le(mode_height));
    buffer.extend(write_u32_le(mode_dot_clock));
    buffer.extend(write_u16_le(mode_hsync_start));
    buffer.extend(write_u16_le(mode_hsync_end));
    buffer.extend(write_u16_le(mode_htotal));
    buffer.extend(write_u16_le(mode_hskew));
    buffer.extend(write_u16_le(mode_vsync_start));
    buffer.extend(write_u16_le(mode_vsync_end));
    buffer.extend(write_u16_le(mode_vtotal));
    buffer.extend(write_u16_le(mode_name_len));
    buffer.extend(write_u32_le(mode_flags));

    // Append mode names (padded)
    buffer.extend_from_slice(mode_name);

    buffer
}

/// Encode RANDR GetOutputInfo reply
fn encode_randr_get_output_info_reply(sequence: u16, _output: u32) -> Vec<u8> {
    let timestamp: u32 = 1;
    let crtc_id: u32 = 0x50; // Current CRTC
    let mm_width: u32 = 527; // ~21 inch at 1920px
    let mm_height: u32 = 296;
    let connection: u8 = 0; // Connected
    let subpixel_order: u8 = 0; // Unknown
    let num_crtcs: u16 = 1;
    let num_modes: u16 = 1;
    let num_preferred: u16 = 1;
    let num_clones: u16 = 0;
    let name = b"default";
    let name_len: u16 = name.len() as u16;

    // Extra data: CRTCs + Modes + Clones + Name
    let crtcs_bytes = 4 * num_crtcs as usize;
    let modes_bytes = 4 * num_modes as usize;
    let clones_bytes = 4 * num_clones as usize;
    let name_bytes = (name_len as usize).div_ceil(4) * 4;
    // Extra data: num_clones (2) + name_len (2) + CRTCs + Modes + Clones + Name
    let extra_len = 4 + crtcs_bytes + modes_bytes + clones_bytes + name_bytes;
    let reply_length = extra_len / 4;

    let mut buffer = vec![0u8; 32];
    buffer[0] = 1; // Reply
    buffer[1] = 0; // status
    buffer[2..4].copy_from_slice(&write_u16_le(sequence));
    buffer[4..8].copy_from_slice(&write_u32_le(reply_length as u32));
    buffer[8..12].copy_from_slice(&write_u32_le(timestamp));
    buffer[12..16].copy_from_slice(&write_u32_le(crtc_id));
    buffer[16..20].copy_from_slice(&write_u32_le(mm_width));
    buffer[20..24].copy_from_slice(&write_u32_le(mm_height));
    buffer[24] = connection;
    buffer[25] = subpixel_order;
    buffer[26..28].copy_from_slice(&write_u16_le(num_crtcs));
    buffer[28..30].copy_from_slice(&write_u16_le(num_modes));
    buffer[30..32].copy_from_slice(&write_u16_le(num_preferred));

    // Extra data: num_clones (2) + name_len (2) + CRTCs + Modes + Clones + Name
    buffer.extend(write_u16_le(num_clones));
    buffer.extend(write_u16_le(name_len));

    // CRTCs
    buffer.extend(write_u32_le(0x50)); // CRTC ID

    // Modes
    buffer.extend(write_u32_le(0x70)); // Mode ID

    // Clones (none)

    // Name (padded)
    buffer.extend_from_slice(name);
    // Pad to 4-byte boundary
    while !buffer.len().is_multiple_of(4) {
        buffer.push(0);
    }

    buffer
}

/// Encode RANDR ListOutputProperties reply (empty list)
fn encode_randr_list_output_properties_reply(sequence: u16) -> Vec<u8> {
    let mut buffer = vec![0u8; 32];
    buffer[0] = 1; // Reply
    buffer[2..4].copy_from_slice(&write_u16_le(sequence));
    buffer[4..8].copy_from_slice(&write_u32_le(0)); // length
    buffer[8..10].copy_from_slice(&write_u16_le(0)); // num_atoms
    buffer
}

/// Encode RANDR QueryOutputProperty reply
fn encode_randr_query_output_property_reply(sequence: u16) -> Vec<u8> {
    let mut buffer = vec![0u8; 32];
    buffer[0] = 1; // Reply
    buffer[2..4].copy_from_slice(&write_u16_le(sequence));
    buffer[4..8].copy_from_slice(&write_u32_le(0)); // length
    buffer[8] = 0; // pending
    buffer[9] = 0; // range
    buffer[10] = 0; // immutable
                    // buffer[11..32] unused
    buffer
}

/// Encode RANDR GetOutputProperty reply (empty/not found)
fn encode_randr_get_output_property_reply(sequence: u16) -> Vec<u8> {
    let mut buffer = vec![0u8; 32];
    buffer[0] = 1; // Reply
    buffer[1] = 0; // format
    buffer[2..4].copy_from_slice(&write_u16_le(sequence));
    buffer[4..8].copy_from_slice(&write_u32_le(0)); // length
    buffer[8..12].copy_from_slice(&write_u32_le(0)); // type (None)
    buffer[12..16].copy_from_slice(&write_u32_le(0)); // bytes_after
    buffer[16..20].copy_from_slice(&write_u32_le(0)); // num_items
    buffer
}

/// Encode RANDR GetCrtcInfo reply
fn encode_randr_get_crtc_info_reply(sequence: u16, _crtc: u32) -> Vec<u8> {
    let timestamp: u32 = 1;
    let x: i16 = 0;
    let y: i16 = 0;
    let width: u16 = 1920;
    let height: u16 = 1080;
    let mode_id: u32 = 0x70;
    let rotation: u16 = 1; // RR_Rotate_0
    let rotations: u16 = 1; // Only RR_Rotate_0 supported
    let num_outputs: u16 = 1;
    let num_possible_outputs: u16 = 1;

    let extra_len = 4 * (num_outputs as usize + num_possible_outputs as usize);
    let reply_length = extra_len / 4;

    let mut buffer = vec![0u8; 32];
    buffer[0] = 1; // Reply
    buffer[1] = 0; // status: Success
    buffer[2..4].copy_from_slice(&write_u16_le(sequence));
    buffer[4..8].copy_from_slice(&write_u32_le(reply_length as u32));
    buffer[8..12].copy_from_slice(&write_u32_le(timestamp));
    buffer[12..14].copy_from_slice(&(x as u16).to_le_bytes());
    buffer[14..16].copy_from_slice(&(y as u16).to_le_bytes());
    buffer[16..18].copy_from_slice(&write_u16_le(width));
    buffer[18..20].copy_from_slice(&write_u16_le(height));
    buffer[20..24].copy_from_slice(&write_u32_le(mode_id));
    buffer[24..26].copy_from_slice(&write_u16_le(rotation));
    buffer[26..28].copy_from_slice(&write_u16_le(rotations));
    buffer[28..30].copy_from_slice(&write_u16_le(num_outputs));
    buffer[30..32].copy_from_slice(&write_u16_le(num_possible_outputs));

    // Outputs
    buffer.extend(write_u32_le(0x60)); // Output ID

    // Possible outputs
    buffer.extend(write_u32_le(0x60)); // Output ID

    buffer
}

/// Encode RANDR GetCrtcGammaSize reply
fn encode_randr_get_crtc_gamma_size_reply(sequence: u16) -> Vec<u8> {
    let mut buffer = vec![0u8; 32];
    buffer[0] = 1; // Reply
    buffer[2..4].copy_from_slice(&write_u16_le(sequence));
    buffer[4..8].copy_from_slice(&write_u32_le(0)); // length
    buffer[8..10].copy_from_slice(&write_u16_le(256)); // size (256 entries)
    buffer
}

/// Encode RANDR GetCrtcGamma reply (linear gamma)
fn encode_randr_get_crtc_gamma_reply(sequence: u16) -> Vec<u8> {
    let size: u16 = 256;
    // Each channel is 256 u16 values = 512 bytes
    // Total extra: 3 * 512 = 1536 bytes = 384 words
    let extra_len = 3 * 256 * 2;
    let reply_length = extra_len / 4;

    let mut buffer = vec![0u8; 32];
    buffer[0] = 1; // Reply
    buffer[2..4].copy_from_slice(&write_u16_le(sequence));
    buffer[4..8].copy_from_slice(&write_u32_le(reply_length as u32));
    buffer[8..10].copy_from_slice(&write_u16_le(size));

    // Generate linear gamma ramp (identity)
    for i in 0..256u16 {
        let val = (i << 8) | i; // Scale 0-255 to 0-65535
        buffer.extend(write_u16_le(val)); // Red
    }
    for i in 0..256u16 {
        let val = (i << 8) | i;
        buffer.extend(write_u16_le(val)); // Green
    }
    for i in 0..256u16 {
        let val = (i << 8) | i;
        buffer.extend(write_u16_le(val)); // Blue
    }

    buffer
}

/// Encode RANDR GetOutputPrimary reply
fn encode_randr_get_output_primary_reply(sequence: u16) -> Vec<u8> {
    let mut buffer = vec![0u8; 32];
    buffer[0] = 1; // Reply
    buffer[2..4].copy_from_slice(&write_u16_le(sequence));
    buffer[4..8].copy_from_slice(&write_u32_le(0)); // length
    buffer[8..12].copy_from_slice(&write_u32_le(0x60)); // primary output
    buffer
}

/// Encode RANDR GetProviders reply
fn encode_randr_get_providers_reply(sequence: u16) -> Vec<u8> {
    let timestamp: u32 = 1;
    let num_providers: u16 = 1;
    let provider_id: u32 = 0x80;

    let extra_len = 4 * num_providers as usize;
    let reply_length = extra_len / 4;

    let mut buffer = vec![0u8; 32];
    buffer[0] = 1; // Reply
    buffer[2..4].copy_from_slice(&write_u16_le(sequence));
    buffer[4..8].copy_from_slice(&write_u32_le(reply_length as u32));
    buffer[8..12].copy_from_slice(&write_u32_le(timestamp));
    buffer[12..14].copy_from_slice(&write_u16_le(num_providers));

    // Provider IDs
    buffer.extend(write_u32_le(provider_id));

    buffer
}

/// Encode RANDR GetProviderInfo reply
fn encode_randr_get_provider_info_reply(sequence: u16) -> Vec<u8> {
    let timestamp: u32 = 1;
    let capabilities: u32 = 0x0F; // Source Output, Sink Output, Source Offload, Sink Offload
    let num_crtcs: u16 = 1;
    let num_outputs: u16 = 1;
    let num_associated_providers: u16 = 0;
    let name = b"X11Anywhere";
    let name_len: u16 = name.len() as u16;

    let crtcs_bytes = 4 * num_crtcs as usize;
    let outputs_bytes = 4 * num_outputs as usize;
    let providers_bytes = 4 * num_associated_providers as usize;
    let name_bytes = (name_len as usize).div_ceil(4) * 4;
    let extra_len = crtcs_bytes + outputs_bytes + providers_bytes + name_bytes;
    let reply_length = extra_len / 4;

    let mut buffer = vec![0u8; 32];
    buffer[0] = 1; // Reply
    buffer[1] = 0; // status
    buffer[2..4].copy_from_slice(&write_u16_le(sequence));
    buffer[4..8].copy_from_slice(&write_u32_le(reply_length as u32));
    buffer[8..12].copy_from_slice(&write_u32_le(timestamp));
    buffer[12..16].copy_from_slice(&write_u32_le(capabilities));
    buffer[16..18].copy_from_slice(&write_u16_le(num_crtcs));
    buffer[18..20].copy_from_slice(&write_u16_le(num_outputs));
    buffer[20..22].copy_from_slice(&write_u16_le(num_associated_providers));
    buffer[22..24].copy_from_slice(&write_u16_le(name_len));

    // CRTCs
    buffer.extend(write_u32_le(0x50));

    // Outputs
    buffer.extend(write_u32_le(0x60));

    // Associated providers (none)

    // Name (padded)
    buffer.extend_from_slice(name);
    while !buffer.len().is_multiple_of(4) {
        buffer.push(0);
    }

    buffer
}

fn encode_composite_query_version_reply(sequence: u16) -> Vec<u8> {
    let mut buffer = vec![0u8; 32];
    buffer[0] = 1; // Reply
    buffer[2..4].copy_from_slice(&write_u16_le(sequence));
    buffer[4..8].copy_from_slice(&write_u32_le(0)); // length
    buffer[8..12].copy_from_slice(&write_u32_le(0)); // major version
    buffer[12..16].copy_from_slice(&write_u32_le(4)); // minor version
    buffer
}

fn encode_composite_get_overlay_window_reply(sequence: u16, overlay_window: u32) -> Vec<u8> {
    let mut buffer = vec![0u8; 32];
    buffer[0] = 1; // Reply
    buffer[2..4].copy_from_slice(&write_u16_le(sequence));
    buffer[4..8].copy_from_slice(&write_u32_le(0)); // length
    buffer[8..12].copy_from_slice(&write_u32_le(overlay_window)); // overlay window
    buffer
}

/// Encode a PICTFORMINFO structure (28 bytes)
#[allow(clippy::too_many_arguments)]
fn encode_pictforminfo(
    id: u32,
    format_type: u8,
    depth: u8,
    red_shift: u16,
    red_mask: u16,
    green_shift: u16,
    green_mask: u16,
    blue_shift: u16,
    blue_mask: u16,
    alpha_shift: u16,
    alpha_mask: u16,
    colormap: u32,
) -> Vec<u8> {
    let mut buf = vec![0u8; 28];
    buf[0..4].copy_from_slice(&write_u32_le(id));
    buf[4] = format_type; // 0=indexed, 1=direct
    buf[5] = depth;
    // buf[6..8] unused
    // DIRECTFORMAT starts at offset 8 (16 bytes)
    buf[8..10].copy_from_slice(&write_u16_le(red_shift));
    buf[10..12].copy_from_slice(&write_u16_le(red_mask));
    buf[12..14].copy_from_slice(&write_u16_le(green_shift));
    buf[14..16].copy_from_slice(&write_u16_le(green_mask));
    buf[16..18].copy_from_slice(&write_u16_le(blue_shift));
    buf[18..20].copy_from_slice(&write_u16_le(blue_mask));
    buf[20..22].copy_from_slice(&write_u16_le(alpha_shift));
    buf[22..24].copy_from_slice(&write_u16_le(alpha_mask));
    buf[24..28].copy_from_slice(&write_u32_le(colormap));
    buf
}

fn encode_render_query_pict_formats_reply(sequence: u16) -> Vec<u8> {
    // Define picture formats we support
    // Format IDs start at 1 (0 is reserved for None)
    let formats: Vec<Vec<u8>> = vec![
        // Format 1: 32-bit ARGB (depth 32, with alpha)
        encode_pictforminfo(
            1,    // id
            1,    // type: direct
            32,   // depth
            16,   // red_shift
            0xff, // red_mask
            8,    // green_shift
            0xff, // green_mask
            0,    // blue_shift
            0xff, // blue_mask
            24,   // alpha_shift
            0xff, // alpha_mask
            0,    // colormap
        ),
        // Format 2: 24-bit RGB (depth 24, no alpha)
        encode_pictforminfo(
            2,    // id
            1,    // type: direct
            24,   // depth
            16,   // red_shift
            0xff, // red_mask
            8,    // green_shift
            0xff, // green_mask
            0,    // blue_shift
            0xff, // blue_mask
            0,    // alpha_shift
            0,    // alpha_mask
            0,    // colormap
        ),
        // Format 3: 8-bit alpha only
        encode_pictforminfo(
            3,    // id
            1,    // type: direct
            8,    // depth
            0,    // red_shift
            0,    // red_mask
            0,    // green_shift
            0,    // green_mask
            0,    // blue_shift
            0,    // blue_mask
            0,    // alpha_shift
            0xff, // alpha_mask
            0,    // colormap
        ),
        // Format 4: 1-bit alpha
        encode_pictforminfo(
            4,   // id
            1,   // type: direct
            1,   // depth
            0,   // red_shift
            0,   // red_mask
            0,   // green_shift
            0,   // green_mask
            0,   // blue_shift
            0,   // blue_mask
            0,   // alpha_shift
            0x1, // alpha_mask
            0,   // colormap
        ),
    ];

    let num_formats = formats.len() as u32;

    // Build screen info with depths and visuals
    // PICTSCREEN: num_depths(4) + fallback(4) + depths
    // PICTDEPTH: depth(1) + unused(1) + num_visuals(2) + unused(4) + visuals
    // PICTVISUAL: visual(4) + format(4)

    // We have one screen with depths 24 and 32, each with one visual
    // Visual IDs: use 0x21 for TrueColor (typical default)
    let visual_id: u32 = 0x21;

    // Build depth 24 with one visual pointing to format 2 (24-bit RGB)
    let mut depth24 = vec![0u8; 8]; // PICTDEPTH header
    depth24[0] = 24; // depth
    depth24[2..4].copy_from_slice(&write_u16_le(1)); // num_visuals = 1
                                                     // PICTVISUAL for depth 24
    let mut visual24 = vec![0u8; 8];
    visual24[0..4].copy_from_slice(&write_u32_le(visual_id));
    visual24[4..8].copy_from_slice(&write_u32_le(2)); // format 2 (24-bit RGB)
    depth24.extend(visual24);

    // Build depth 32 with one visual pointing to format 1 (32-bit ARGB)
    let mut depth32 = vec![0u8; 8]; // PICTDEPTH header
    depth32[0] = 32; // depth
    depth32[2..4].copy_from_slice(&write_u16_le(1)); // num_visuals = 1
                                                     // PICTVISUAL for depth 32
    let mut visual32 = vec![0u8; 8];
    visual32[0..4].copy_from_slice(&write_u32_le(visual_id + 1)); // different visual
    visual32[4..8].copy_from_slice(&write_u32_le(1)); // format 1 (32-bit ARGB)
    depth32.extend(visual32);

    // Build screen info
    let mut screen = vec![0u8; 8]; // PICTSCREEN header
    screen[0..4].copy_from_slice(&write_u32_le(2)); // num_depths = 2
    screen[4..8].copy_from_slice(&write_u32_le(2)); // fallback format = 2 (24-bit RGB)
    screen.extend(depth24);
    screen.extend(depth32);

    let num_screens: u32 = 1;
    let num_depths: u32 = 2;
    let num_visuals: u32 = 2;
    let num_subpixels: u32 = 0; // No subpixel info

    // Calculate total size of variable-length data
    let formats_size: usize = formats.iter().map(|f| f.len()).sum();
    let screen_size = screen.len();
    let subpixels_size: usize = 0;
    let total_extra = formats_size + screen_size + subpixels_size;

    // Reply length is in 4-byte units, after the first 32 bytes
    let reply_length = total_extra / 4;

    // Build the reply
    let mut buffer = vec![0u8; 32];
    buffer[0] = 1; // Reply
    buffer[2..4].copy_from_slice(&write_u16_le(sequence));
    buffer[4..8].copy_from_slice(&write_u32_le(reply_length as u32));
    buffer[8..12].copy_from_slice(&write_u32_le(num_formats));
    buffer[12..16].copy_from_slice(&write_u32_le(num_screens));
    buffer[16..20].copy_from_slice(&write_u32_le(num_depths));
    buffer[20..24].copy_from_slice(&write_u32_le(num_visuals));
    buffer[24..28].copy_from_slice(&write_u32_le(num_subpixels));
    // buffer[28..32] unused

    // Append formats
    for format in formats {
        buffer.extend(format);
    }

    // Append screen info
    buffer.extend(screen);

    // No subpixels

    buffer
}

fn encode_render_query_filters_reply(sequence: u16) -> Vec<u8> {
    // Provide common filter names that X11 apps expect
    // Filter names: "nearest", "bilinear", "convolution", "fast", "good", "best"
    let filters = ["nearest", "bilinear", "convolution", "fast", "good", "best"];

    // Calculate alias count (we provide standard aliases)
    let aliases: [(u16, &str); 3] = [
        (0, "fast"), // fast -> nearest
        (1, "good"), // good -> bilinear
        (1, "best"), // best -> bilinear
    ];

    // Build the filter name list with padding
    let mut filter_data = Vec::new();
    for name in &filters {
        filter_data.push(name.len() as u8);
        filter_data.extend(name.as_bytes());
    }
    // Pad to 4-byte boundary
    while filter_data.len() % 4 != 0 {
        filter_data.push(0);
    }

    // Build alias list (each is 2 bytes)
    let mut alias_data = Vec::new();
    for (idx, _) in &aliases {
        alias_data.extend(write_u16_le(*idx));
    }
    // Pad to 4-byte boundary
    while alias_data.len() % 4 != 0 {
        alias_data.push(0);
    }

    let num_filters = filters.len() as u32;
    let num_aliases = aliases.len() as u32;
    let total_extra = filter_data.len() + alias_data.len();
    let reply_length = total_extra / 4;

    let mut buffer = vec![0u8; 32];
    buffer[0] = 1; // Reply
    buffer[2..4].copy_from_slice(&write_u16_le(sequence));
    buffer[4..8].copy_from_slice(&write_u32_le(reply_length as u32));
    buffer[8..12].copy_from_slice(&write_u32_le(num_aliases));
    buffer[12..16].copy_from_slice(&write_u32_le(num_filters));
    // buffer[16..32] unused

    buffer.extend(alias_data);
    buffer.extend(filter_data);

    buffer
}

/// Encode GetCursorImage reply
/// Returns a minimal 1x1 transparent cursor
fn encode_xfixes_get_cursor_image_reply(sequence: u16) -> Vec<u8> {
    // Cursor image is 1x1 pixel (transparent)
    let width: u16 = 1;
    let height: u16 = 1;
    let cursor_serial: u32 = 1;

    // Image data is 1 ARGB pixel (4 bytes = 1 word)
    let image_data_len: u32 = 1; // in 4-byte units

    let mut buffer = vec![0u8; 32];
    buffer[0] = 1; // Reply
    buffer[2..4].copy_from_slice(&write_u16_le(sequence));
    buffer[4..8].copy_from_slice(&write_u32_le(image_data_len)); // length
    buffer[8..10].copy_from_slice(&write_u16_le(0)); // x hotspot
    buffer[10..12].copy_from_slice(&write_u16_le(0)); // y hotspot
    buffer[12..14].copy_from_slice(&write_u16_le(width));
    buffer[14..16].copy_from_slice(&write_u16_le(height));
    buffer[16..20].copy_from_slice(&write_u32_le(0)); // xhot (fixed-point, unused)
    buffer[20..24].copy_from_slice(&write_u32_le(0)); // yhot (fixed-point, unused)
    buffer[24..28].copy_from_slice(&write_u32_le(cursor_serial));
    // buffer[28..32] unused

    // Append 1 transparent ARGB pixel (4 bytes)
    buffer.extend([0u8; 4]);

    buffer
}

/// Encode GetCursorName reply
fn encode_xfixes_get_cursor_name_reply(sequence: u16, atom: u32, name: &str) -> Vec<u8> {
    let name_bytes = name.as_bytes();
    let name_len = name_bytes.len() as u16;
    // Pad name to 4-byte boundary
    let padded_len = (name_len as usize + 3) & !3;
    let extra_words = padded_len / 4;

    let mut buffer = vec![0u8; 32];
    buffer[0] = 1; // Reply
    buffer[2..4].copy_from_slice(&write_u16_le(sequence));
    buffer[4..8].copy_from_slice(&write_u32_le(extra_words as u32)); // length
    buffer[8..12].copy_from_slice(&write_u32_le(atom)); // atom
    buffer[12..14].copy_from_slice(&write_u16_le(name_len)); // name length
                                                             // buffer[14..32] unused

    // Append name (padded)
    buffer.extend(name_bytes);
    buffer.resize(32 + padded_len, 0);

    buffer
}

/// Encode GetCursorImageAndName reply
/// Returns a minimal 1x1 transparent cursor with empty name
fn encode_xfixes_get_cursor_image_and_name_reply(sequence: u16) -> Vec<u8> {
    let width: u16 = 1;
    let height: u16 = 1;
    let cursor_serial: u32 = 1;
    let name_len: u16 = 0;

    // Image data is 1 ARGB pixel (4 bytes = 1 word)
    // No name data (name_len = 0)
    let image_data_len: u32 = 1;

    let mut buffer = vec![0u8; 32];
    buffer[0] = 1; // Reply
    buffer[2..4].copy_from_slice(&write_u16_le(sequence));
    buffer[4..8].copy_from_slice(&write_u32_le(image_data_len)); // length
    buffer[8..10].copy_from_slice(&write_u16_le(0)); // x hotspot
    buffer[10..12].copy_from_slice(&write_u16_le(0)); // y hotspot
    buffer[12..14].copy_from_slice(&write_u16_le(width));
    buffer[14..16].copy_from_slice(&write_u16_le(height));
    buffer[16..20].copy_from_slice(&write_u32_le(0)); // xhot
    buffer[20..24].copy_from_slice(&write_u32_le(0)); // yhot
    buffer[24..28].copy_from_slice(&write_u32_le(cursor_serial));
    buffer[28..30].copy_from_slice(&write_u16_le(0)); // cursor-atom (None)
    buffer[30..32].copy_from_slice(&write_u16_le(name_len));

    // Append 1 transparent ARGB pixel (4 bytes)
    buffer.extend([0u8; 4]);

    buffer
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::null::NullBackend;
    use crate::protocol::{VisualID, WindowClass};
    use crate::server::dispatch::InputDevice;
    use wire::{r16, r32};

    type Srv = Arc<Mutex<Server>>;

    /// Root window id
    const ROOT: u32 = crate::server::dispatch::ROOT_WINDOW_ID;

    /// Server with clients 1 and 2 connected
    fn server() -> Srv {
        let mut srv = Server::new(Box::new(NullBackend::new())).unwrap();
        assert_eq!(srv.register_client(), 1);
        assert_eq!(srv.register_client(), 2);
        Arc::new(Mutex::new(srv))
    }

    /// Create and map a window owned by client 1, selecting `mask` for client 1
    #[allow(clippy::too_many_arguments)]
    fn window(s: &Srv, id: u32, parent: u32, x: i16, y: i16, w: u16, h: u16, mask: u32) {
        let mut g = s.lock().unwrap();
        g.create_window(
            1,
            Window::new(id),
            Window::new(parent),
            x,
            y,
            w,
            h,
            0,
            WindowClass::InputOutput,
            VisualID::new(0x21),
            &crate::server::dispatch::WindowAttributes::default(),
        )
        .unwrap();
        g.map_window(Window::new(id), 1).unwrap();
        g.set_client_event_mask(Window::new(id), 1, mask);
        g.take_client_events(1);
        g.take_client_events(2);
    }

    fn req(s: &Srv, major: u8, minor: u8, client: u32, data: &[u8]) -> Vec<u8> {
        let header = [major, minor, 7, 0];
        let mut out = Vec::new();
        handle_extension_request(&mut out, &header, data, major, client, s).unwrap();
        out
    }

    /// Events queued for a client
    fn events_for(s: &Srv, client: u32) -> Vec<Vec<u8>> {
        s.lock().unwrap().take_client_events(client)
    }

    fn events(s: &Srv) -> Vec<Vec<u8>> {
        events_for(s, 1)
    }

    fn le(parts: &[&[u8]]) -> Vec<u8> {
        parts.concat()
    }

    #[test]
    fn shape_end_to_end() {
        let s = server();
        window(&s, 0x200, ROOT, 10, 10, 100, 50, 0);
        assert!(req(
            &s,
            SHAPE_MAJOR,
            6,
            1,
            &le(&[&0x200u32.to_le_bytes(), &[1, 0, 0, 0]])
        )
        .is_empty());
        let sel = req(&s, SHAPE_MAJOR, 7, 1, &0x200u32.to_le_bytes());
        assert_eq!(sel[1], 1);
        // Set bounding to two overlapping rectangles, offset by (5, 5)
        let body = le(&[
            &[0, 0, 0, 0],
            &0x200u32.to_le_bytes(),
            &5i16.to_le_bytes(),
            &5i16.to_le_bytes(),
            &[0, 0, 0, 0, 20, 0, 20, 0],
            &[10, 0, 10, 0, 20, 0, 20, 0],
        ]);
        assert!(req(&s, SHAPE_MAJOR, 1, 1, &body).is_empty());
        assert!(events_for(&s, 2).is_empty()); // only the selecting client
        let ev = events(&s);
        assert_eq!(ev.len(), 1);
        assert_eq!(ev[0][0], SHAPE_EVENT_BASE);
        assert_eq!(ev[0][1], 0);
        assert_eq!(r32(&ev[0], 4), 0x200);
        assert_eq!(
            (
                r16(&ev[0], 8),
                r16(&ev[0], 10),
                r16(&ev[0], 12),
                r16(&ev[0], 14)
            ),
            (5, 5, 30, 30)
        );
        assert_eq!(ev[0][20], 1);

        let ext = req(&s, SHAPE_MAJOR, 5, 1, &0x200u32.to_le_bytes());
        assert_eq!(ext.len(), 32);
        assert_eq!((ext[8], ext[9]), (1, 0));
        assert_eq!(
            (r16(&ext, 20), r16(&ext, 22), r16(&ext, 24), r16(&ext, 26)),
            (0, 0, 100, 50)
        );

        let rects = req(
            &s,
            SHAPE_MAJOR,
            8,
            1,
            &le(&[&0x200u32.to_le_bytes(), &[0, 0, 0, 0]]),
        );
        assert_eq!(r32(&rects, 8), 3);
        assert_eq!(r32(&rects, 4), 6);
        assert_eq!(rects.len(), 32 + 24);

        // Unshaped clip region of a window reports its size
        let clip = req(
            &s,
            SHAPE_MAJOR,
            8,
            1,
            &le(&[&0x200u32.to_le_bytes(), &[1, 0, 0, 0]]),
        );
        assert_eq!(r32(&clip, 8), 1);
        assert_eq!((r16(&clip, 36), r16(&clip, 38)), (100, 50));

        // Mask with None removes the shape
        let mask = le(&[&[0, 0, 0, 0], &0x200u32.to_le_bytes(), &[0; 4], &[0; 4]]);
        assert!(req(&s, SHAPE_MAJOR, 2, 1, &mask).is_empty());
        let ext = req(&s, SHAPE_MAJOR, 5, 1, &0x200u32.to_le_bytes());
        assert_eq!(ext[8], 0);

        // Errors
        let e = req(&s, SHAPE_MAJOR, 5, 1, &0x999u32.to_le_bytes());
        assert_eq!((e[0], e[1]), (0, 3));
        assert_eq!(e[10], SHAPE_MAJOR);
        assert_eq!(r16(&e, 8), 5);
    }

    fn caps_lock_keycode(s: &Srv) -> Option<u8> {
        let km = s.lock().unwrap().xkb_keymap();
        (km.min..=km.max).find(|&k| km.keysyms(k).first() == Some(&0xffe5))
    }

    #[test]
    fn xkb_client_flow() {
        let s = server();
        let r = req(&s, XKB_MAJOR, 0, 1, &[1, 0, 0, 0]);
        assert_eq!((r[0], r[1], r16(&r, 8), r16(&r, 10)), (1, 1, 1, 0));
        // GetDeviceInfo(UseCoreKbd)
        let r = req(&s, XKB_MAJOR, 24, 1, &[0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        assert_eq!(r[1], 3);
        assert_eq!(r32(&r, 4) as usize, (r.len() - 32) / 4);
        // Unknown device -> BadKeyboard
        let r = req(&s, XKB_MAJOR, 4, 1, &[9, 0, 0, 0]);
        assert_eq!((r[0], r[1]), (0, XKB_ERROR_BASE));
        // Full GetMap is consistent with the core mapping
        let mut gm = vec![0u8; 24];
        gm[0..2].copy_from_slice(&0x100u16.to_le_bytes());
        gm[2..4].copy_from_slice(&0xffu16.to_le_bytes());
        let r = req(&s, XKB_MAJOR, 8, 1, &gm);
        assert_eq!(r32(&r, 4) as usize, (r.len() - 32) / 4);
        assert_eq!((r[10], r[11]), (8, 255));
        // Every other reply-bearing request answers with a well-formed reply
        for (minor, body) in [
            (4u8, vec![0, 1, 0, 0]),
            (6, vec![0, 1, 0, 0]),
            (10, vec![0, 1, 1, 1, 0, 0, 0, 0]),
            (12, vec![0, 1, 0, 0]),
            (13, vec![0, 1, 0, 0, 7, 0, 0, 0]),
            (17, vec![0, 1, 0, 0, 0xff, 0x3f, 0, 0]),
            (
                21,
                vec![
                    0, 1, 0, 0, 1, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
                ],
            ),
        ] {
            let r = req(&s, XKB_MAJOR, minor, 1, &body);
            assert_eq!(r[0], 1, "minor {}", minor);
            assert_eq!(r32(&r, 4) as usize, (r.len() - 32) / 4, "minor {}", minor);
        }
        // PerClientFlags stored DetectableAutoRepeat
        let r = req(
            &s,
            XKB_MAJOR,
            21,
            1,
            &[
                0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
            ],
        );
        assert_eq!(r32(&r, 12), 1);

        // Select StateNotify (selectAll) and press Caps_Lock through XTEST
        let sel = le(&[
            &0x100u16.to_le_bytes(),
            &(1u16 << 2).to_le_bytes(),
            &0u16.to_le_bytes(),
            &(1u16 << 2).to_le_bytes(),
            &[0, 0, 0, 0],
        ]);
        assert!(req(&s, XKB_MAJOR, 1, 1, &sel).is_empty());
        let Some(caps) = caps_lock_keycode(&s) else {
            return; // keymap without Caps_Lock: nothing more to check
        };
        let mut fake = vec![0u8; 32];
        fake[0] = 2;
        fake[1] = caps;
        req(&s, XTEST_MAJOR, 2, 1, &fake);
        let ev = events(&s);
        let st: Vec<_> = ev
            .iter()
            .filter(|e| e[0] == XKB_EVENT_BASE && e[1] == 2)
            .collect();
        assert_eq!(st.len(), 1);
        assert_eq!(st[0][12], xkb::LOCK);
        let r = req(&s, XKB_MAJOR, 4, 1, &[0, 1, 0, 0]);
        assert_eq!(r[11], xkb::LOCK);
        let r = req(&s, XKB_MAJOR, 12, 1, &[0, 1, 0, 0]);
        assert_eq!(r32(&r, 8) & 1, 1);
    }

    fn fake(kind: u8, detail: u8, x: i16, y: i16) -> Vec<u8> {
        let mut d = vec![0u8; 32];
        d[0] = kind;
        d[1] = detail;
        d[20..22].copy_from_slice(&x.to_le_bytes());
        d[22..24].copy_from_slice(&y.to_le_bytes());
        d
    }

    #[test]
    fn xtest_core_delivery() {
        let s = server();
        let r = req(&s, XTEST_MAJOR, 0, 1, &[2, 0, 2, 0]);
        assert_eq!((r[1], r16(&r, 8)), (2, 2));
        window(&s, 0x200, ROOT, 10, 10, 100, 50, 0x4 | 0x8 | 0x40);
        window(&s, 0x201, 0x200, 5, 5, 20, 20, 0);
        assert!(req(&s, XTEST_MAJOR, 2, 1, &fake(6, 0, 20, 30)).is_empty());
        let ev = events(&s);
        assert_eq!(ev.len(), 1);
        let m = &ev[0];
        assert_eq!(m[0], 6);
        assert_eq!(r32(m, 12), 0x200); // event window (propagated from child)
        assert_eq!(r32(m, 16), 0x201); // child
        assert_eq!((r16(m, 20), r16(m, 22)), (20, 30));
        assert_eq!((r16(m, 24), r16(m, 26)), (10, 20));
        req(&s, XTEST_MAJOR, 2, 1, &fake(4, 1, 0, 0));
        req(&s, XTEST_MAJOR, 2, 1, &fake(6, 1, 2, 0)); // relative motion
        req(&s, XTEST_MAJOR, 2, 1, &fake(5, 1, 0, 0));
        let ev = events(&s);
        assert_eq!(ev.iter().map(|e| e[0]).collect::<Vec<_>>(), vec![4, 6, 5]);
        assert_eq!(r16(&ev[0], 28), 0); // state before press
        assert_eq!(r16(&ev[1], 20), 22);
        assert_eq!(r16(&ev[1], 28), 0x100); // Button1 held during motion
        assert_eq!(r16(&ev[2], 28), 0x100);
        // Bad event type
        let e = req(&s, XTEST_MAJOR, 2, 1, &fake(9, 0, 0, 0));
        assert_eq!((e[0], e[1]), (0, 2));
        // CompareCursor with no cursors set
        let cc = le(&[&0x200u32.to_le_bytes(), &0u32.to_le_bytes()]);
        assert_eq!(req(&s, XTEST_MAJOR, 1, 1, &cc)[1], 1);
    }

    #[test]
    fn xtest_hit_testing_uses_mapped_state_and_stacking() {
        let s = server();
        window(&s, 0x200, ROOT, 0, 0, 100, 100, 0x4);
        window(&s, 0x201, ROOT, 0, 0, 100, 100, 0x4); // stacked above 0x200
        {
            // Unmapped window on top must be ignored
            let mut g = s.lock().unwrap();
            g.create_window(
                1,
                Window::new(0x202),
                Window::new(ROOT),
                0,
                0,
                100,
                100,
                0,
                WindowClass::InputOutput,
                VisualID::new(0x21),
                &crate::server::dispatch::WindowAttributes::default(),
            )
            .unwrap();
            g.set_client_event_mask(Window::new(0x202), 1, 0x4);
        }
        req(&s, XTEST_MAJOR, 2, 1, &fake(6, 0, 50, 50));
        req(&s, XTEST_MAJOR, 2, 1, &fake(4, 1, 0, 0));
        let presses: Vec<_> = events(&s).into_iter().filter(|e| e[0] == 4).collect();
        assert_eq!(presses.len(), 1);
        assert_eq!(r32(&presses[0], 12), 0x201);
    }

    #[test]
    fn xinput_flow() {
        let s = server();
        let r = req(&s, XI_MAJOR, 47, 1, &[2, 0, 2, 0]);
        assert_eq!((r16(&r, 8), r16(&r, 10)), (2, 2));
        let r = req(&s, XI_MAJOR, 47, 1, &[2, 0, 9, 0]);
        assert_eq!((r16(&r, 8), r16(&r, 10)), (2, 3));
        // XIQueryDevice(AllDevices): walk the device list
        let r = req(&s, XI_MAJOR, 48, 1, &[0, 0, 0, 0]);
        assert_eq!(r32(&r, 4) as usize, (r.len() - 32) / 4);
        let n = r16(&r, 8);
        assert_eq!(n, 4);
        let mut off = 32;
        for _ in 0..n {
            let classes = r16(&r, off + 6);
            let name_len = r16(&r, off + 8) as usize;
            off += 12 + name_len.div_ceil(4) * 4;
            for _ in 0..classes {
                off += r16(&r, off + 2) as usize * 4;
            }
        }
        assert_eq!(off, r.len());
        // ListInputDevices
        let r = req(&s, XI_MAJOR, 2, 1, &[]);
        assert_eq!((r[1], r[8]), (2, 4));
        assert_eq!(r32(&r, 4) as usize, (r.len() - 32) / 4);
        // GetExtensionVersion
        let r = req(&s, XI_MAJOR, 1, 1, &[15, 0, 0, 0]);
        assert_eq!((r[1], r16(&r, 8), r[12]), (1, 2, 1));

        // XI2 selection takes precedence over the core mask on a window
        window(&s, 0x200, ROOT, 0, 0, 100, 100, 0x4);
        let sel = le(&[
            &0x200u32.to_le_bytes(),
            &1u16.to_le_bytes(),
            &0u16.to_le_bytes(),
            &1u16.to_le_bytes(), // XIAllMasterDevices
            &1u16.to_le_bytes(),
            &[1 << 4, 0, 0, 0],
        ]);
        assert!(req(&s, XI_MAJOR, 46, 1, &sel).is_empty());
        let got = req(&s, XI_MAJOR, 60, 1, &0x200u32.to_le_bytes());
        assert_eq!(r16(&got, 8), 1);
        assert_eq!((r16(&got, 32), r16(&got, 34), got[36]), (1, 1, 1 << 4));
        req(&s, XTEST_MAJOR, 2, 1, &fake(6, 0, 30, 40));
        req(&s, XTEST_MAJOR, 2, 1, &fake(4, 3, 0, 0));
        // The core ButtonPress also goes through dispatch; pick the XI2 event
        let ev: Vec<_> = events(&s).into_iter().filter(|e| e[0] == 35).collect();
        assert_eq!(ev.len(), 1);
        assert_eq!((ev[0][0], ev[0][1]), (35, XI_MAJOR));
        assert_eq!(r16(&ev[0], 8), 4);
        assert_eq!(r32(&ev[0], 16), 3);
        assert_eq!(r32(&ev[0], 24), 0x200);
        assert_eq!(r32(&ev[0], 40), 30 << 16);
        // XIQueryPointer reflects the pointer and button 3
        let qp = req(
            &s,
            XI_MAJOR,
            40,
            1,
            &le(&[&0x200u32.to_le_bytes(), &2u16.to_le_bytes(), &[0, 0]]),
        );
        assert_eq!(r32(&qp, 4), 7);
        assert_eq!(r32(&qp, 16), 30 << 16);
        assert_eq!(r32(&qp, 56), 1 << 3);
        // Keyboard device is not a pointer
        let e = req(
            &s,
            XI_MAJOR,
            40,
            1,
            &le(&[&0x200u32.to_le_bytes(), &3u16.to_le_bytes(), &[0, 0]]),
        );
        assert_eq!((e[0], e[1]), (0, XI_ERROR_BASE));
        // Disconnect drops selections
        s.lock().unwrap().ext.client_disconnected(1);
        assert!(!s.lock().unwrap().ext.xi.has_selections());
    }

    #[test]
    fn damage_tracking() {
        let s = server();
        window(&s, 0x200, ROOT, 0, 0, 100, 100, 0);
        let r = req(&s, DAMAGE_MAJOR, 0, 1, &[1, 0, 0, 0, 1, 0, 0, 0]);
        assert_eq!((r32(&r, 8), r32(&r, 12)), (1, 1));
        let create = |id: u32, level: u8| {
            le(&[
                &id.to_le_bytes(),
                &0x200u32.to_le_bytes(),
                &[level, 0, 0, 0],
            ])
        };
        assert!(req(&s, DAMAGE_MAJOR, 1, 1, &create(0x300, 0)).is_empty());
        assert!(req(&s, DAMAGE_MAJOR, 1, 1, &create(0x301, 3)).is_empty());
        let e = req(&s, DAMAGE_MAJOR, 1, 1, &create(0x300, 0));
        assert_eq!(e[1], 14); // BadIDChoice
                              // PolyFillRectangle on the window
        let header = [70u8, 0, 1, 0];
        let data = le(&[
            &0x200u32.to_le_bytes(),
            &0u32.to_le_bytes(),
            &[1, 0, 2, 0, 3, 0, 4, 0],
        ]);
        observe_core_request(&s, 1, &header, &data);
        let ev = events(&s);
        assert_eq!(ev.len(), 2);
        for e in &ev {
            assert_eq!(e[0], DAMAGE_EVENT_BASE);
            assert_eq!(r32(e, 4), 0x200);
            assert_eq!(
                (r16(e, 16), r16(e, 18), r16(e, 20), r16(e, 22)),
                (1, 2, 3, 4)
            );
            assert_eq!((r16(e, 28), r16(e, 30)), (100, 100));
        }
        // NonEmpty doesn't report again; Raw does
        observe_core_request(&s, 1, &header, &data);
        assert_eq!(events(&s).len(), 1);
        // Subtract everything from the NonEmpty object, then damage again
        let sub = le(&[
            &0x301u32.to_le_bytes(),
            &0u32.to_le_bytes(),
            &0u32.to_le_bytes(),
        ]);
        assert!(req(&s, DAMAGE_MAJOR, 3, 1, &sub).is_empty());
        observe_core_request(&s, 1, &header, &data);
        assert_eq!(events(&s).len(), 2);
        // Destroy, then destroy again -> BadDamage
        assert!(req(&s, DAMAGE_MAJOR, 2, 1, &0x300u32.to_le_bytes()).is_empty());
        let e = req(&s, DAMAGE_MAJOR, 2, 1, &0x300u32.to_le_bytes());
        assert_eq!(e[1], DAMAGE_ERROR_BASE);
    }

    #[test]
    fn damage_bounds_of_points_lines_and_text() {
        use crate::backend::gc_mask;
        let s = server();
        window(&s, 0x200, ROOT, 0, 0, 200, 200, 0);
        // Raw-level damage object: one event per damaged rectangle
        let create = le(&[
            &0x300u32.to_le_bytes(),
            &0x200u32.to_le_bytes(),
            &[0, 0, 0, 0],
        ]);
        assert!(req(&s, DAMAGE_MAJOR, 1, 1, &create).is_empty());
        {
            let mut g = s.lock().unwrap();
            let d = g.resolve_drawable(0x200);
            g.create_gc(crate::protocol::GContext::new(0x600), d, &[])
                .unwrap();
            let wide = [(gc_mask::LINE_WIDTH, 10)];
            g.create_gc(crate::protocol::GContext::new(0x601), d, &wide)
                .unwrap();
            let round = [(gc_mask::LINE_WIDTH, 10), (gc_mask::JOIN_STYLE, 1)];
            g.create_gc(crate::protocol::GContext::new(0x602), d, &round)
                .unwrap();
        }
        let rects = |opcode: u8, mode: u8, gc: u32, body: &[i16]| {
            let mut data = le(&[&0x200u32.to_le_bytes(), &gc.to_le_bytes()]);
            for v in body {
                data.extend_from_slice(&v.to_le_bytes());
            }
            observe_core_request(&s, 1, &[opcode, mode, 1, 0], &data);
            events(&s)
                .iter()
                .map(|e| (r16(e, 16) as i16, r16(e, 18) as i16, r16(e, 20), r16(e, 22)))
                .collect::<Vec<_>>()
        };
        // PolyPoint: one pixel per point, CoordModePrevious accumulates
        assert_eq!(
            rects(64, 0, 0x600, &[5, 5, 50, 60]),
            vec![(5, 5, 1, 1), (50, 60, 1, 1)]
        );
        assert_eq!(
            rects(64, 1, 0x600, &[5, 5, 1, 2]),
            vec![(5, 5, 1, 1), (6, 7, 1, 1)]
        );
        // PolyLine: segment boxes widened by the line width
        assert_eq!(rects(65, 0, 0x600, &[10, 10, 20, 10]), vec![(9, 9, 13, 3)]);
        assert_eq!(rects(65, 1, 0x600, &[10, 10, 10, 0]), vec![(9, 9, 13, 3)]);
        assert_eq!(
            rects(65, 0, 0x602, &[50, 50, 60, 50]),
            vec![(44, 44, 23, 13)]
        );
        // Wide miter lines: allow for the longest miter
        assert_eq!(
            rects(65, 0, 0x601, &[100, 100, 101, 100]),
            vec![(44, 44, 114, 113)]
        );
        // FillPoly with relative coordinates
        let fp = [0x0100i16, 0, 1, 2, 10, 0, 0, 10]; // shape 0, mode 1
        assert_eq!(rects(69, 0, 0x600, &fp), vec![(1, 2, 11, 11)]);
        // PolyText8 "abc" at (10, 30), default font metrics (12/4/8)
        let mut pt = le(&[
            &10i16.to_le_bytes(),
            &30i16.to_le_bytes(),
            &[3, 0],
            b"abc",
            &[0],
        ]);
        pt.resize(pt.len().div_ceil(4) * 4, 0);
        let mut data = le(&[&0x200u32.to_le_bytes(), &0x600u32.to_le_bytes(), &pt]);
        observe_core_request(&s, 1, &[74, 0, 1, 0], &data);
        let ev = events(&s);
        assert_eq!(ev.len(), 1);
        assert_eq!(
            (
                r16(&ev[0], 16),
                r16(&ev[0], 18),
                r16(&ev[0], 20),
                r16(&ev[0], 22)
            ),
            (5, 17, 34, 18)
        );
        // Two items with a delta: one box each
        data.truncate(8);
        data.extend_from_slice(&le(&[&0i16.to_le_bytes(), &100i16.to_le_bytes()]));
        data.extend_from_slice(&[1, 0, b'a', 2, 20, b'b', b'c', 0]);
        observe_core_request(&s, 1, &[74, 0, 1, 0], &data);
        let xs: Vec<_> = events(&s).iter().map(|e| r16(e, 16) as i16).collect();
        assert_eq!(xs, vec![0, 23]); // first box clipped at the window edge
                                     // ImageText8 "ab" at (100, 50)
        let it = le(&[
            &0x200u32.to_le_bytes(),
            &0x600u32.to_le_bytes(),
            &100i16.to_le_bytes(),
            &50i16.to_le_bytes(),
            b"ab\0\0",
        ]);
        observe_core_request(&s, 1, &[76, 2, 1, 0], &it);
        let ev = events(&s);
        assert_eq!(
            (
                r16(&ev[0], 16),
                r16(&ev[0], 18),
                r16(&ev[0], 20),
                r16(&ev[0], 22)
            ),
            (95, 37, 26, 18)
        );
    }

    #[test]
    fn xfixes_regions_and_cursor() {
        let s = server();
        window(&s, 0x200, ROOT, 0, 0, 100, 100, 0);
        let rects = |id: u32, r: &[[i16; 4]]| {
            let mut v = id.to_le_bytes().to_vec();
            for x in r {
                for c in x {
                    v.extend_from_slice(&c.to_le_bytes());
                }
            }
            v
        };
        assert!(req(&s, XFIXES_MAJOR, 5, 1, &rects(0x400, &[[0, 0, 10, 10]])).is_empty());
        assert!(req(&s, XFIXES_MAJOR, 5, 1, &rects(0x401, &[[5, 0, 10, 10]])).is_empty());
        assert!(req(&s, XFIXES_MAJOR, 5, 1, &rects(0x402, &[])).is_empty());
        let op = le(&[
            &0x400u32.to_le_bytes(),
            &0x401u32.to_le_bytes(),
            &0x402u32.to_le_bytes(),
        ]);
        assert!(req(&s, XFIXES_MAJOR, 15, 1, &op).is_empty()); // Subtract
        let f = req(&s, XFIXES_MAJOR, 19, 1, &0x402u32.to_le_bytes());
        assert_eq!((r16(&f, 8), r16(&f, 12), r16(&f, 14)), (0, 5, 10));
        assert_eq!(r32(&f, 4), 2);
        // Damage Add with an XFIXES region
        assert!(req(
            &s,
            DAMAGE_MAJOR,
            1,
            1,
            &le(&[
                &0x300u32.to_le_bytes(),
                &0x200u32.to_le_bytes(),
                &[0, 0, 0, 0]
            ])
        )
        .is_empty());
        assert!(req(
            &s,
            DAMAGE_MAJOR,
            4,
            1,
            &le(&[&0x200u32.to_le_bytes(), &0x402u32.to_le_bytes()])
        )
        .is_empty());
        assert_eq!(events(&s).len(), 1);
        // SetWindowShapeRegion feeds SHAPE
        let swsr = le(&[
            &0x200u32.to_le_bytes(),
            &[0, 0, 0, 0],
            &[0, 0, 0, 0],
            &0x402u32.to_le_bytes(),
        ]);
        assert!(req(&s, XFIXES_MAJOR, 21, 1, &swsr).is_empty());
        let ext = req(&s, SHAPE_MAJOR, 5, 1, &0x200u32.to_le_bytes());
        assert_eq!((ext[8], r16(&ext, 16)), (1, 5));
        // Bad region
        let e = req(&s, XFIXES_MAJOR, 19, 1, &0x999u32.to_le_bytes());
        assert_eq!((e[0], e[1]), (0, XFIXES_ERROR_BASE));
        // Hide/Show cursor
        let w = 0x200u32.to_le_bytes();
        assert!(req(&s, XFIXES_MAJOR, 29, 1, &w).is_empty());
        assert!(s.lock().unwrap().ext.cursor_hidden());
        assert!(req(&s, XFIXES_MAJOR, 30, 1, &w).is_empty());
        assert!(!s.lock().unwrap().ext.cursor_hidden());
        assert_eq!(req(&s, XFIXES_MAJOR, 30, 1, &w)[1], 8); // BadMatch
        req(&s, XFIXES_MAJOR, 29, 2, &w);
        s.lock().unwrap().ext.client_disconnected(2);
        assert!(!s.lock().unwrap().ext.cursor_hidden());
        // Regions are freed with their client
        s.lock().unwrap().ext.client_disconnected(1);
        let e = req(&s, XFIXES_MAJOR, 19, 1, &0x400u32.to_le_bytes());
        assert_eq!(e[1], XFIXES_ERROR_BASE);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn shm_attach_put_get() {
        let s = server();
        window(&s, 0x200, ROOT, 0, 0, 16, 16, 0);
        // SAFETY: private segment for the test, removed right after attach.
        let id = unsafe { libc::shmget(libc::IPC_PRIVATE, 4096, libc::IPC_CREAT | 0o600) };
        if id < 0 {
            return;
        }
        let attach = |seg: u32, ro: u8| {
            le(&[
                &seg.to_le_bytes(),
                &(id as u32).to_le_bytes(),
                &[ro, 0, 0, 0],
            ])
        };
        assert!(req(&s, SHM_MAJOR, 1, 1, &attach(0x500, 0)).is_empty());
        assert!(req(&s, SHM_MAJOR, 1, 1, &attach(0x501, 1)).is_empty());
        unsafe { libc::shmctl(id, libc::IPC_RMID, std::ptr::null_mut()) };
        // GetImage 4x4 ZPixmap into the segment
        let gi = |seg: u32| {
            le(&[
                &0x200u32.to_le_bytes(),
                &[0, 0, 0, 0, 4, 0, 4, 0],
                &u32::MAX.to_le_bytes(),
                &[2, 0, 0, 0],
                &seg.to_le_bytes(),
                &0u32.to_le_bytes(),
            ])
        };
        let r = req(&s, SHM_MAJOR, 4, 1, &gi(0x500));
        assert_eq!((r[0], r[1]), (1, 24));
        assert_eq!(r32(&r, 12), 64);
        let e = req(&s, SHM_MAJOR, 4, 1, &gi(0x501));
        assert_eq!((e[0], e[1]), (0, 10)); // read-only segment: BadAccess
                                           // PutImage with completion event; GC 0x600 must exist
        {
            let mut g = s.lock().unwrap();
            let d = g.resolve_drawable(0x200);
            g.create_gc(crate::protocol::GContext::new(0x600), d, &[])
                .unwrap();
        }
        let pi = le(&[
            &0x200u32.to_le_bytes(),
            &0x600u32.to_le_bytes(),
            &[4, 0, 4, 0, 1, 0, 1, 0, 2, 0, 2, 0, 0, 0, 0, 0],
            &[24, 2, 1, 0],
            &0x501u32.to_le_bytes(),
            &0u32.to_le_bytes(),
        ]);
        assert!(req(&s, SHM_MAJOR, 3, 1, &pi).is_empty());
        let ev = events(&s);
        assert_eq!(ev.len(), 1);
        assert_eq!(ev[0][0], SHM_EVENT_BASE);
        // Out of range source rectangle
        let mut bad = pi.clone();
        bad[12] = 4;
        assert_eq!(req(&s, SHM_MAJOR, 3, 1, &bad)[1], 2);
        // Detach, then unknown segment -> BadShmSeg
        assert!(req(&s, SHM_MAJOR, 2, 1, &0x500u32.to_le_bytes()).is_empty());
        assert_eq!(
            req(&s, SHM_MAJOR, 2, 1, &0x500u32.to_le_bytes())[1],
            SHM_ERROR_BASE
        );
        s.lock().unwrap().ext.client_disconnected(1);
        assert!(s.lock().unwrap().ext.shm.segs_is_empty());
    }

    /// A memfd holding `data`
    #[cfg(target_os = "linux")]
    fn memfd(data: &[u8]) -> std::os::fd::OwnedFd {
        use std::io::Write as _;
        use std::os::fd::FromRawFd;
        // SAFETY: memfd_create with a static name, result checked.
        let fd = unsafe { libc::memfd_create(c"test".as_ptr(), 0) };
        assert!(fd >= 0);
        // SAFETY: new descriptor owned by the File.
        let mut f = unsafe { std::fs::File::from_raw_fd(fd) };
        f.write_all(data).unwrap();
        f.into()
    }

    /// Read `len` bytes of a descriptor's contents from offset 0
    #[cfg(target_os = "linux")]
    fn fd_contents(fd: &std::os::fd::OwnedFd, len: usize) -> Vec<u8> {
        use std::os::unix::fs::FileExt;
        let f = std::fs::File::from(fd.try_clone().unwrap());
        let mut v = vec![0u8; len];
        f.read_exact_at(&mut v, 0).unwrap();
        v
    }

    #[cfg(target_os = "linux")]
    fn fd_write(fd: &std::os::fd::OwnedFd, data: &[u8]) {
        use std::os::unix::fs::FileExt;
        let f = std::fs::File::from(fd.try_clone().unwrap());
        f.write_all_at(data, 0).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn shm_attach_fd_maps_a_memfd() {
        let s = server();
        window(&s, 0x200, ROOT, 0, 0, 16, 16, 0);
        let attach = |seg: u32, ro: u8| le(&[&seg.to_le_bytes(), &[ro, 0, 0, 0]]);
        // No descriptor passed: BadMatch
        let e = req(&s, SHM_MAJOR, 6, 1, &attach(0x500, 0));
        assert_eq!((e[0], e[1]), (0, 8));
        // Empty file: BadMatch
        s.lock().unwrap().received_fds(1, vec![memfd(&[])]);
        assert_eq!(req(&s, SHM_MAJOR, 6, 1, &attach(0x500, 0))[1], 8);
        // 2x2 depth-24 image (16 bytes) at offset 0
        let pixels: Vec<u8> = (1..=16).collect();
        let fd = memfd(&pixels);
        s.lock()
            .unwrap()
            .received_fds(1, vec![fd.try_clone().unwrap()]);
        assert!(req(&s, SHM_MAJOR, 6, 1, &attach(0x500, 0)).is_empty());
        // Reusing the id: BadIDChoice (the queued descriptor is consumed)
        s.lock().unwrap().received_fds(1, vec![memfd(&[0; 4])]);
        assert_eq!(req(&s, SHM_MAJOR, 6, 1, &attach(0x500, 0))[1], 14);
        // A shared pixmap on the segment starts with the segment contents
        let cp = le(&[
            &0x700u32.to_le_bytes(),
            &0x200u32.to_le_bytes(),
            &[2, 0, 2, 0, 24, 0, 0, 0],
            &0x500u32.to_le_bytes(),
            &0u32.to_le_bytes(),
        ]);
        assert!(req(&s, SHM_MAJOR, 5, 1, &cp).is_empty());
        {
            let g = s.lock().unwrap();
            assert!(g.ext.shm.is_shared_pixmap(0x700));
            assert_eq!(g.get_pixmap_info(0x700).unwrap().width, 2);
        }
        // ShmGetImage writes into the mapping (the null backend reads zeros)
        let gi = le(&[
            &0x200u32.to_le_bytes(),
            &[0, 0, 0, 0, 2, 0, 2, 0],
            &u32::MAX.to_le_bytes(),
            &[2, 0, 0, 0],
            &0x500u32.to_le_bytes(),
            &0u32.to_le_bytes(),
        ]);
        assert_eq!(req(&s, SHM_MAJOR, 4, 1, &gi)[0], 1);
        assert_eq!(fd_contents(&fd, 16), vec![0; 16]);
        // Detach keeps the mapping alive for the pixmap; freeing both unmaps
        assert!(req(&s, SHM_MAJOR, 2, 1, &0x500u32.to_le_bytes()).is_empty());
        assert!(s.lock().unwrap().ext.shm.is_shared_pixmap(0x700));
        observe_core_request(&s, 1, &[54, 0, 1, 0], &0x700u32.to_le_bytes());
        assert!(!s.lock().unwrap().ext.shm.has_shared_pixmaps());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn shm_create_segment_and_shared_pixmap_sync() {
        let s = server();
        window(&s, 0x200, ROOT, 0, 0, 16, 16, 0);
        let r = req(&s, SHM_MAJOR, 0, 1, &[]);
        assert_eq!((r[1], r16(&r, 8), r16(&r, 10)), (1, 1, 2));
        // CreateSegment: 64 bytes, the reply passes one descriptor
        let cs = le(&[&0x500u32.to_le_bytes(), &64u32.to_le_bytes(), &[0, 0, 0, 0]]);
        let r = req(&s, SHM_MAJOR, 7, 1, &cs);
        assert_eq!((r[0], r[1], r.len(), r32(&r, 4)), (1, 1, 32, 0));
        let mut fds = s.lock().unwrap().take_outgoing_fds(1);
        assert_eq!(fds.len(), 1);
        let fd = fds.pop().unwrap();
        assert_eq!(
            std::fs::File::from(fd.try_clone().unwrap())
                .metadata()
                .unwrap()
                .len(),
            64
        );
        assert_eq!(req(&s, SHM_MAJOR, 7, 1, &cs)[1], 14); // id in use
        let zero = le(&[&0x501u32.to_le_bytes(), &0u32.to_le_bytes(), &[0, 0, 0, 0]]);
        assert_eq!(req(&s, SHM_MAJOR, 7, 1, &zero)[1], 2);

        // 4x2 depth-24 shared pixmap at offset 16 (32 bytes)
        let cp = le(&[
            &0x700u32.to_le_bytes(),
            &0x200u32.to_le_bytes(),
            &[4, 0, 2, 0, 24, 0, 0, 0],
            &0x500u32.to_le_bytes(),
            &16u32.to_le_bytes(),
        ]);
        assert!(req(&s, SHM_MAJOR, 5, 1, &cp).is_empty());
        let shadow = |s: &Srv| {
            s.lock()
                .unwrap()
                .ext
                .shm
                .shared_pixmap_shadow(0x700)
                .unwrap()
                .to_vec()
        };
        assert_eq!(shadow(&s), vec![0; 32]);
        // Out of the segment: BadValue
        let mut big = cp.clone();
        big[0] = 1;
        big[8] = 8;
        assert_eq!(req(&s, SHM_MAJOR, 5, 1, &big)[1], 2);

        // The client writes into the segment; a CopyArea from the pixmap
        // uploads the new contents first
        let mut seg: Vec<u8> = vec![0xaa; 16];
        seg.extend((0..32).map(|i| i as u8));
        fd_write(&fd, &seg);
        {
            let mut g = s.lock().unwrap();
            let d = g.resolve_drawable(0x200);
            g.create_gc(crate::protocol::GContext::new(0x600), d, &[])
                .unwrap();
        }
        let copy = le(&[
            &0x700u32.to_le_bytes(),
            &0x200u32.to_le_bytes(),
            &0x600u32.to_le_bytes(),
            &[0, 0, 0, 0, 0, 0, 0, 0, 4, 0, 2, 0],
        ]);
        before_core_request(&s, 1, &[62, 0, 1, 0], &copy);
        assert_eq!(shadow(&s), seg[16..].to_vec());
        // Unchanged contents are not uploaded again (shadow compare)
        observe_core_request(&s, 1, &[62, 0, 1, 0], &copy);
        assert_eq!(
            fd_contents(&fd, 48),
            seg,
            "drawing into the window leaves the segment"
        );

        // Drawing into the pixmap is written back to the segment (the
        // null backend reads back zeros); bytes outside it are untouched
        let fill = le(&[
            &0x700u32.to_le_bytes(),
            &0x600u32.to_le_bytes(),
            &[0, 0, 0, 0, 1, 0, 1, 0],
        ]);
        before_core_request(&s, 1, &[70, 0, 1, 0], &fill);
        observe_core_request(&s, 1, &[70, 0, 1, 0], &fill);
        let after = fd_contents(&fd, 48);
        assert_eq!(&after[..16], &seg[..16]);
        assert_eq!(&after[16..], &[0u8; 32][..]);
        assert_eq!(shadow(&s), vec![0; 32]);

        // The GC tile referencing the shared pixmap is synced too
        fd_write(&fd, &seg);
        s.lock()
            .unwrap()
            .change_gc(
                crate::protocol::GContext::new(0x600),
                &[(crate::backend::gc_mask::TILE, 0x700)],
            )
            .unwrap();
        let fill_window = le(&[
            &0x200u32.to_le_bytes(),
            &0x600u32.to_le_bytes(),
            &[0, 0, 0, 0, 1, 0, 1, 0],
        ]);
        before_core_request(&s, 1, &[70, 0, 1, 0], &fill_window);
        assert_eq!(shadow(&s), seg[16..].to_vec());

        // Disconnect releases segments and shared pixmaps
        s.lock().unwrap().ext.client_disconnected(1);
        assert!(!s.lock().unwrap().ext.shm.has_shared_pixmaps());
    }

    /// XISelectEvents body for one window and the master devices
    fn xi_select(window: u32, mask: [u8; 4]) -> Vec<u8> {
        le(&[
            &window.to_le_bytes(),
            &1u16.to_le_bytes(),
            &0u16.to_le_bytes(),
            &1u16.to_le_bytes(), // XIAllMasterDevices
            &1u16.to_le_bytes(),
            &mask,
        ])
    }

    #[test]
    fn xi2_takes_precedence_over_core() {
        use crate::server::dispatch::event_mask as em;
        let s = server();
        window(
            &s,
            0x200,
            ROOT,
            0,
            0,
            100,
            100,
            em::BUTTON_PRESS | em::BUTTON_RELEASE | em::KEY_PRESS | em::ENTER_WINDOW,
        );
        // Client 2 selects core KeyPress on the same window
        s.lock()
            .unwrap()
            .set_client_event_mask(Window::new(0x200), 2, em::KEY_PRESS);
        // Client 1 selects XI2 ButtonPress (4) and KeyPress (2)
        assert!(req(
            &s,
            XI_MAJOR,
            46,
            1,
            &xi_select(0x200, [1 << 4 | 1 << 2, 0, 0, 0])
        )
        .is_empty());

        req(&s, XTEST_MAJOR, 2, 1, &fake(6, 0, 30, 40));
        let ev = events(&s);
        // Core EnterNotify still arrives (no XI2 Enter selection)
        assert!(ev.iter().any(|e| e[0] == 7));
        req(&s, XTEST_MAJOR, 2, 1, &fake(4, 1, 0, 0));
        let ev = events(&s);
        assert!(ev.iter().any(|e| e[0] == 35 && r16(e, 8) == 4));
        assert!(!ev.iter().any(|e| e[0] == 4), "core ButtonPress suppressed");
        // The XI2 press started an implicit XI2 grab: the release is
        // reported through it only if XI2-selected (it is not), never as
        // a core event (Xorg semantics)
        assert!(s
            .lock()
            .unwrap()
            .pointer_grab
            .as_ref()
            .is_some_and(|g| g.xi2.is_some()));
        req(&s, XTEST_MAJOR, 2, 1, &fake(5, 1, 0, 0));
        assert!(events(&s).is_empty());
        assert!(s.lock().unwrap().pointer_grab.is_none());

        // Keys: client 1 only gets XI2, client 2 still gets the core event
        let kc = caps_lock_keycode(&s).unwrap() - 28; // some letter key
        req(&s, XTEST_MAJOR, 2, 1, &fake(2, kc, 0, 0));
        let ev1 = events_for(&s, 1);
        assert!(ev1.iter().any(|e| e[0] == 35 && r16(e, 8) == 2));
        assert!(!ev1.iter().any(|e| e[0] == 2));
        assert!(events_for(&s, 2).iter().any(|e| e[0] == 2));
        req(&s, XTEST_MAJOR, 2, 1, &fake(3, kc, 0, 0));
    }

    /// Core event codes / XI2 event types of the events in `ev`
    fn kinds(ev: &[Vec<u8>]) -> Vec<(u8, u16)> {
        ev.iter()
            .map(|e| (e[0], if e[0] == 35 { r16(e, 8) } else { 0 }))
            .collect()
    }

    #[test]
    fn xi2_and_core_events_freeze_and_replay_together() {
        use crate::server::dispatch::PassiveGrab;
        let s = server();
        window(&s, 0x200, ROOT, 0, 0, 100, 100, 0);
        // Client 1: synchronous passive core grab of button 1, raw events
        s.lock()
            .unwrap()
            .grab_button(PassiveGrab {
                client: 1,
                window: Window::new(0x200),
                detail: 1,
                modifiers: crate::server::dispatch::ANY_MODIFIER,
                owner_events: false,
                event_mask: crate::server::dispatch::event_mask::BUTTON_PRESS,
                pointer_mode: 0,
                keyboard_mode: 1,
                confine_to: Window::NONE,
                cursor: 0,
                xi2: None,
            })
            .unwrap();
        // RawButtonPress (15), RawButtonRelease (16), RawMotion (17)
        assert!(req(&s, XI_MAJOR, 46, 1, &xi_select(ROOT, [0, 0x80, 0x03, 0])).is_empty());
        // Client 2: XI2 ButtonPress/Release/Motion on the window
        let m = (1 << 4 | 1 << 5 | 1 << 6) as u8;
        assert!(req(&s, XI_MAJOR, 46, 2, &xi_select(0x200, [m, 0, 0, 0])).is_empty());

        req(&s, XTEST_MAJOR, 2, 1, &fake(6, 0, 10, 10));
        assert_eq!(kinds(&events_for(&s, 1)), vec![(35, 17)]);
        assert_eq!(kinds(&events_for(&s, 2)), vec![(35, 6)]);

        // The press activates the synchronous grab: core press to client 1,
        // nothing (but the raw event) elsewhere; the pointer freezes
        req(&s, XTEST_MAJOR, 2, 1, &fake(4, 1, 0, 0));
        assert_eq!(kinds(&events_for(&s, 1)), vec![(35, 15), (4, 0)]);
        assert!(events_for(&s, 2).is_empty());
        assert!(s.lock().unwrap().device_frozen(InputDevice::Pointer));
        // Motion and release are queued: no core, XI2 or raw event yet
        req(&s, XTEST_MAJOR, 2, 1, &fake(6, 0, 20, 20));
        req(&s, XTEST_MAJOR, 2, 1, &fake(5, 1, 0, 0));
        assert!(events_for(&s, 1).is_empty());
        assert!(events_for(&s, 2).is_empty());

        // ReplayPointer: the press is redelivered without the grab (XI2 to
        // client 2, starting an implicit XI2 grab), then the queued motion
        // and release follow in order, XI2 and raw alike
        s.lock().unwrap().allow_events(1, 2, 0);
        assert_eq!(kinds(&events_for(&s, 1)), vec![(35, 17), (35, 16)]);
        let ev2 = events_for(&s, 2);
        assert_eq!(kinds(&ev2), vec![(35, 4), (35, 6), (35, 5)]);
        assert_eq!(r32(&ev2[1], 24), 0x200);
        assert_eq!(r32(&ev2[1], 32), 20 << 16);
        assert_eq!(r32(&ev2[2], 80), 0b10, "button 1 down before the release");
        let g = s.lock().unwrap();
        assert!(g.pointer_grab.is_none());
        assert!(!g.device_frozen(InputDevice::Pointer));
    }

    #[test]
    fn xi_grab_device_freezes_xkb_state_and_xi2_events() {
        let s = server();
        window(&s, 0x200, ROOT, 0, 0, 100, 100, 0);
        s.lock().unwrap().set_input_focus(Window::new(0x200), 1);
        events(&s);
        let Some(caps) = caps_lock_keycode(&s) else {
            return;
        };
        // Client 2 selects XKB StateNotify
        assert_eq!(req(&s, XKB_MAJOR, 0, 2, &[1, 0, 0, 0])[1], 1);
        let sel = le(&[
            &0x100u16.to_le_bytes(),
            &(1u16 << 2).to_le_bytes(),
            &0u16.to_le_bytes(),
            &(1u16 << 2).to_le_bytes(),
            &[0, 0, 0, 0],
        ]);
        assert!(req(&s, XKB_MAJOR, 1, 2, &sel).is_empty());
        // Client 1: XIGrabDevice(keyboard, Sync, paired Async) for KeyPress
        let grab = le(&[
            &0x200u32.to_le_bytes(),
            &0u32.to_le_bytes(),
            &0u32.to_le_bytes(),
            &3u16.to_le_bytes(),
            &[0, 1, 0, 0],
            &1u16.to_le_bytes(),
            &[1 << 2 | 1 << 3, 0, 0, 0],
        ]);
        let r = req(&s, XI_MAJOR, 51, 1, &grab);
        assert_eq!((r[0], r[8]), (1, 0));
        assert!(s.lock().unwrap().device_frozen(InputDevice::Keyboard));
        // Caps_Lock while frozen: no XI2 event, no XKB state change yet
        req(&s, XTEST_MAJOR, 2, 1, &fake(2, caps, 0, 0));
        assert!(events_for(&s, 1).is_empty());
        assert!(events_for(&s, 2).is_empty());
        assert_eq!(s.lock().unwrap().ext.xkb.locked_mods, 0);
        // Another client cannot thaw it; XIAllowEvents(AsyncDevice) can
        let allow = |mode: u8| le(&[&0u32.to_le_bytes(), &3u16.to_le_bytes(), &[mode, 0]]);
        assert!(req(&s, XI_MAJOR, 53, 2, &allow(0)).is_empty());
        assert!(events_for(&s, 1).is_empty());
        assert!(req(&s, XI_MAJOR, 53, 1, &allow(0)).is_empty());
        let ev1 = events_for(&s, 1);
        assert_eq!(kinds(&ev1), vec![(35, 2)]);
        assert_eq!(r32(&ev1[0], 16), caps as u32);
        assert_eq!(r32(&ev1[0], 24), 0x200);
        let st: Vec<_> = events_for(&s, 2)
            .into_iter()
            .filter(|e| e[0] == XKB_EVENT_BASE && e[1] == 2)
            .collect();
        assert_eq!(st.len(), 1);
        assert_eq!(s.lock().unwrap().ext.xkb.locked_mods, xkb::LOCK);
        // XIUngrabDevice releases the grab; bad device -> BadDevice
        let ungrab = |dev: u16| le(&[&0u32.to_le_bytes(), &dev.to_le_bytes(), &[0, 0]]);
        assert!(req(&s, XI_MAJOR, 52, 1, &ungrab(3)).is_empty());
        assert!(s.lock().unwrap().keyboard_grab.is_none());
        assert_eq!(req(&s, XI_MAJOR, 52, 1, &ungrab(9))[1], XI_ERROR_BASE);
        req(&s, XTEST_MAJOR, 2, 1, &fake(3, caps, 0, 0));
    }

    #[test]
    fn xi2_raw_events_go_to_root_selectors_regardless_of_grabs() {
        let s = server();
        window(&s, 0x200, ROOT, 0, 0, 100, 100, 0);
        // Raw events only on the root window
        let e = req(&s, XI_MAJOR, 46, 2, &xi_select(0x200, [0, 0x20, 0, 0]));
        assert_eq!((e[0], e[1]), (0, 2));
        // RawKeyPress (13), RawButtonPress (15), RawMotion (17)
        assert!(req(&s, XI_MAJOR, 46, 2, &xi_select(ROOT, [0, 0xa0, 0x02, 0])).is_empty());
        // Client 1 holds an active pointer grab
        let status = s.lock().unwrap().grab_pointer(
            1,
            Window::new(0x200),
            false,
            0x4,
            1,
            1,
            Window::NONE,
            0,
            0,
        );
        assert_eq!(status, 0);
        req(&s, XTEST_MAJOR, 2, 1, &fake(6, 0, 30, 40));
        req(&s, XTEST_MAJOR, 2, 1, &fake(6, 0, 30, 40)); // no movement: no raw motion
        req(&s, XTEST_MAJOR, 2, 1, &fake(4, 2, 0, 0));
        let ev = events_for(&s, 2);
        assert_eq!(kinds(&ev), vec![(35, 17), (35, 15)]);
        let m = &ev[0];
        assert_eq!(r32(m, 4) as usize, (m.len() - 32) / 4);
        assert_eq!((r16(m, 10), r16(m, 20), r16(m, 22)), (2, 4, 1));
        assert_eq!(r32(m, 32), 0x3);
        assert_eq!((r32(m, 36), r32(m, 44)), (30, 40));
        assert_eq!((r32(m, 52), r32(m, 60)), (30, 40)); // raw values
        assert_eq!((r16(&ev[1], 10), r32(&ev[1], 16)), (2, 2));
        assert_eq!(r16(&ev[1], 22), 0);
        // The grabbing client got the core press
        assert_eq!(kinds(&events_for(&s, 1)), vec![(4, 0)]);
        req(&s, XTEST_MAJOR, 2, 1, &fake(5, 2, 0, 0));
        let kc = caps_lock_keycode(&s).unwrap_or(38);
        req(&s, XTEST_MAJOR, 2, 1, &fake(2, kc, 0, 0));
        let ev = events_for(&s, 2);
        assert_eq!(kinds(&ev), vec![(35, 13)]);
        assert_eq!((r16(&ev[0], 10), r32(&ev[0], 16)), (3, kc as u32));
        req(&s, XTEST_MAJOR, 2, 1, &fake(3, kc, 0, 0));
    }

    /// XIPassiveGrabDevice body
    #[allow(clippy::too_many_arguments)]
    fn xi_passive_grab(
        window: u32,
        detail: u32,
        dev: u16,
        grab_type: u8,
        mode: u8,
        owner: u8,
        mask: [u8; 4],
        mods: &[u32],
    ) -> Vec<u8> {
        let mut v = le(&[
            &0u32.to_le_bytes(),
            &window.to_le_bytes(),
            &0u32.to_le_bytes(),
            &detail.to_le_bytes(),
            &dev.to_le_bytes(),
            &(mods.len() as u16).to_le_bytes(),
            &1u16.to_le_bytes(),
            &[grab_type, mode, 1, owner, 0, 0],
            &mask,
        ]);
        for m in mods {
            v.extend_from_slice(&m.to_le_bytes());
        }
        v
    }

    #[test]
    fn xi2_passive_button_grab_activates() {
        let s = server();
        // Client 1 selects core ButtonPress/Release on the window
        window(&s, 0x200, ROOT, 0, 0, 100, 100, 0x4 | 0x8);
        let any = 1u32 << 31;
        let press_release = [1 << 4 | 1 << 5, 0, 0, 0];
        let r = req(
            &s,
            XI_MAJOR,
            54,
            2,
            &xi_passive_grab(0x200, 1, 2, 0, 1, 0, press_release, &[any]),
        );
        assert_eq!((r[0], r16(&r, 8)), (1, 0));
        assert_eq!(r32(&r, 4), 0);
        // A conflicting XI2 grab of client 1 fails for that modifier set
        let r = req(
            &s,
            XI_MAJOR,
            54,
            1,
            &xi_passive_grab(0x200, 1, 2, 0, 1, 0, press_release, &[0]),
        );
        assert_eq!((r16(&r, 8), r32(&r, 32), r[36]), (1, 0, 1));
        // Keycode grabs need a keyboard; Enter grabs are reported failed
        let e = req(
            &s,
            XI_MAJOR,
            54,
            2,
            &xi_passive_grab(0x200, 38, 2, 1, 1, 0, [0; 4], &[0]),
        );
        assert_eq!((e[0], e[1]), (0, 8));
        let r = req(
            &s,
            XI_MAJOR,
            54,
            2,
            &xi_passive_grab(0x200, 0, 2, 2, 1, 0, [0; 4], &[0]),
        );
        assert_eq!(r16(&r, 8), 1);

        req(&s, XTEST_MAJOR, 2, 1, &fake(6, 0, 30, 40));
        events(&s);
        req(&s, XTEST_MAJOR, 2, 1, &fake(4, 1, 0, 0));
        {
            let g = s.lock().unwrap();
            let grab = g.pointer_grab.as_ref().expect("grab activated");
            assert_eq!(
                (grab.client, grab.kind),
                (2, crate::server::dispatch::GrabKind::Passive)
            );
        }
        assert!(events_for(&s, 1).is_empty(), "core press not delivered");
        let ev = events_for(&s, 2);
        assert_eq!(kinds(&ev), vec![(35, 4)]);
        assert_eq!((r32(&ev[0], 16), r32(&ev[0], 24)), (1, 0x200));
        req(&s, XTEST_MAJOR, 2, 1, &fake(5, 1, 0, 0));
        assert_eq!(kinds(&events_for(&s, 2)), vec![(35, 5)]);
        assert!(s.lock().unwrap().pointer_grab.is_none());

        // XIPassiveUngrabDevice: the next press goes to the core selector
        let ungrab = le(&[
            &0x200u32.to_le_bytes(),
            &1u32.to_le_bytes(),
            &2u16.to_le_bytes(),
            &1u16.to_le_bytes(),
            &[0, 0, 0, 0],
            &any.to_le_bytes(),
        ]);
        assert!(req(&s, XI_MAJOR, 55, 2, &ungrab).is_empty());
        req(&s, XTEST_MAJOR, 2, 1, &fake(4, 1, 0, 0));
        assert_eq!(kinds(&events_for(&s, 1)), vec![(4, 0)]);
        assert!(events_for(&s, 2).is_empty());
        req(&s, XTEST_MAJOR, 2, 1, &fake(5, 1, 0, 0));

        // Fixed hierarchy; no device properties
        let e = req(&s, XI_MAJOR, 43, 1, &[0, 0, 0, 0]);
        assert_eq!((e[0], e[1]), (0, 17));
        let r = req(&s, XI_MAJOR, 56, 1, &[2, 0, 0, 0]);
        assert_eq!((r[0], r16(&r, 8), r.len()), (1, 0, 32));
        let r = req(&s, XI_MAJOR, 59, 1, &[0; 20]);
        assert_eq!((r[0], r32(&r, 8), r32(&r, 16), r.len()), (1, 0, 0, 32));
    }

    #[test]
    fn xfixes_hide_cursor_reaches_backend() {
        let log = Arc::new(Mutex::new(Vec::new()));
        let mut srv = Server::new(Box::new(NullBackend::new().with_log(log.clone()))).unwrap();
        srv.register_client();
        srv.register_client();
        let s = Arc::new(Mutex::new(srv));
        window(&s, 0x200, ROOT, 0, 0, 10, 10, 0);
        let w = 0x200u32.to_le_bytes();
        req(&s, XFIXES_MAJOR, 29, 1, &w);
        req(&s, XFIXES_MAJOR, 29, 2, &w);
        req(&s, XFIXES_MAJOR, 30, 1, &w);
        assert_eq!(*log.lock().unwrap(), vec!["cursor_visible false"]);
        // The last hider disconnects: the cursor comes back
        s.lock().unwrap().disconnect_client(2);
        assert_eq!(log.lock().unwrap().last().unwrap(), "cursor_visible true");
    }
}
