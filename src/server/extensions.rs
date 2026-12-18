//! X11 Extension handlers
//!
//! This module handles requests for X11 extensions like COMPOSITE, XFIXES, DAMAGE, etc.

use super::dispatch::{ActiveGrab, DeviceInput, InputOrigin, Xi2GrabMask};
use super::Server;
use crate::backend::BackendEvent;
use crate::protocol::{Atom, Window};
use std::collections::HashMap;
use std::io::Write;

use std::sync::{Arc, Mutex};

pub(crate) mod composite;
mod damage;
#[cfg(unix)]
pub(crate) mod fdpass;
mod input;
mod randr;
mod region;
pub(crate) mod render;
mod shape;
mod shm;
mod sync;
pub(crate) mod wire;
mod xfixes;
mod xinput;
mod xkb;
mod xtest;

pub(crate) use input::move_pointer;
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
pub const RANDR_EVENT_BASE: u8 = 89;
pub const RANDR_ERROR_BASE: u8 = 147;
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
    randr: randr::RandrState,
    sync: sync::SyncState,
    composite: composite::CompositeState,
    /// Window -> cursor set with CreateWindow/ChangeWindowAttributes
    window_cursors: HashMap<u32, u32>,
}

impl ExtState {
    /// Whether `id` names a resource of an extension: SHM segments, damage
    /// objects, XFIXES regions and barriers, SYNC counters, alarms and
    /// fences, RANDR modes (RENDER pictures and glyph sets are in
    /// `Server::render`)
    pub(crate) fn id_in_use(&self, id: u32) -> bool {
        self.shm.id_in_use(id)
            || self.damage.id_in_use(id)
            || self.xfixes.id_in_use(id)
            || self.sync.id_in_use(id)
            || self.randr.id_in_use(id)
    }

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
        self.randr.client_gone(client);
    }

    /// True while a client holds an XFIXES HideCursor. Backends can use this
    /// to hide the native cursor.
    pub fn cursor_hidden(&self) -> bool {
        self.xfixes.cursor_hidden()
    }

    /// Whether pointer input at (x, y), relative to the window's interior
    /// origin, is inside the window's SHAPE bounding and input regions
    pub fn shape_contains_input(&self, window: u32, x: i32, y: i32) -> bool {
        self.shape.contains_input(window, x, y)
    }

    /// Explicit SHAPE region of a window (`clip`: the clip shape, else
    /// the bounding shape), relative to its interior origin; None when the
    /// window is not shaped for that kind
    pub(crate) fn window_shape(
        &self,
        window: u32,
        clip: bool,
    ) -> Option<Vec<crate::backend::region::Rect>> {
        let kind = if clip {
            shape::KIND_CLIP
        } else {
            shape::KIND_BOUNDING
        };
        self.shape.explicit(window, kind).map(|r| {
            r.rects()
                .iter()
                .map(|r| crate::backend::region::Rect::new(r.x1, r.y1, r.width(), r.height()))
                .collect()
        })
    }
}

/// Release the extension state of a disconnected client that needs the
/// whole server (SYNC: destroying its counters releases other clients)
pub fn client_gone(server: &mut Server, client: u32) {
    sync::client_gone(server, client);
    composite::client_gone(server, client);
}

/// Periodic work (called whenever backend events are polled, i.e. after
/// every request batch): SYNC system counters advance, COMPOSITE copies
/// automatically redirected windows back
pub fn tick(server: &mut Server) {
    sync::tick(server);
    composite::flush(server);
}

impl Server {
    /// Whether a client is blocked (SYNC Await / AwaitFence): its requests
    /// must not be processed until it is released
    pub fn client_blocked(&self, client: u32) -> bool {
        self.ext.sync.blocked(client)
    }
}

/// Set (or remove, with None) a SHAPE region of a window, as the SHAPE
/// requests do (`clip`: the clip shape, else the bounding shape)
#[cfg(test)]
pub(crate) fn set_window_shape_for_tests(
    server: &mut Server,
    window: u32,
    clip: bool,
    rects: Option<&[crate::backend::region::Rect]>,
) {
    let kind = if clip {
        shape::KIND_CLIP
    } else {
        shape::KIND_BOUNDING
    };
    let src = rects.map(|rects| {
        region::Region::from_rects(rects.iter().map(|r| region::Rect::new(r.x, r.y, r.w, r.h)))
    });
    shape::apply(server, window, kind, 0, src);
}

/// A window was mapped or reparented: re-apply its native shapes
pub fn window_shape_reapply(server: &mut Server, window: Window) {
    shape::reapply(server, window.id().get());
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

    /// XKB MapNotify for a replaced keyboard layout; returns the clients
    /// that received it (see `xkb::send_map_notify`)
    pub(crate) fn xkb_map_notify(&mut self, keysyms: bool, modmap: bool) -> Vec<u32> {
        xkb::send_map_notify(self, keysyms, modmap)
    }
}

/// Extension state that depends on the backend (called once the server
/// is set up)
pub fn init(server: &mut Server) {
    randr::init(server);
}

/// The backend's screen changed size (root window already resized)
pub fn screen_changed(server: &mut Server) {
    randr::screen_changed(server);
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
    if matches!(
        event,
        BackendEvent::MotionNotify { .. }
            | BackendEvent::EnterNotify { .. }
            | BackendEvent::LeaveNotify { .. }
    ) {
        xfixes::cursor_changed(server);
    }
}

/// Core state (modifiers | buttons) for an XTEST event processed now
pub(crate) fn xtest_input_state(server: &Server) -> u16 {
    input::core_state(server)
}

/// Called by the core input path when a device event is processed (not
/// when it is queued by a frozen device), before core/XI2 delivery:
/// delivers the XI2 raw event to root-window selectors (raw events ignore
/// grabs).
pub(crate) fn before_device_event(server: &mut Server, ev: &DeviceInput, origin: InputOrigin) {
    sync::input_happened(server);
    xinput::deliver_raw(server, ev, origin);
}

/// Called by the core input path after a device event was delivered:
/// updates the XKB state (StateNotify / IndicatorStateNotify).
pub(crate) fn after_device_event(server: &mut Server, ev: &DeviceInput, origin: InputOrigin) {
    input::update_xkb(server, ev, origin);
    if origin == InputOrigin::Xtest {
        xfixes::cursor_changed(server);
    }
}

/// Called by the core input path before a pointer event is processed:
/// XFIXES pointer barriers constrain its position. Returns the window to
/// look for the pointer window from.
pub(crate) fn constrain_pointer(server: &mut Server, base: Window, ev: &mut DeviceInput) -> Window {
    let base = composite::input_base(server, base);
    xfixes::constrain_pointer(server, base, &mut ev.root_x, &mut ev.root_y, ev.time)
}

/// SetSelectionOwner changed the owner of `selection` (XFIXES
/// SetSelectionOwnerNotify)
pub(crate) fn selection_owner_changed(server: &mut Server, selection: Atom) {
    xfixes::selection_event(server, selection.0, xfixes::SUBTYPE_SET_OWNER);
}

/// A window is being destroyed (before the selections it owns are
/// released): XFIXES SelectionWindowDestroyNotify, per-window XFIXES state.
/// Per-window SHAPE, XI, RANDR and cursor state is dropped too: windows
/// destroyed with their client (not by DestroyWindow) would otherwise
/// leave it to a later window reusing the XID.
pub(crate) fn window_destroyed(server: &mut Server, window: Window) {
    let id = window.id().get();
    xfixes::window_destroyed(server, id);
    server.ext.shape.retain_windows(|w| w != id);
    server.ext.xi.retain_windows(|w| w != id);
    server.ext.randr.retain_windows(|w| w != id);
    server.ext.window_cursors.remove(&id);
}

/// A client's selections are about to be released on disconnect (XFIXES
/// SelectionClientCloseNotify)
pub(crate) fn client_selections_released(server: &mut Server, client: u32) {
    xfixes::client_selections_released(server, client);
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
    if !matches!(
        opcode,
        1 | 2 | 4 | 5 | 8 | 10 | 12 | 26 | 27 | 30 | 54 | 61..=77 | 93..=95 | 100
    ) {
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
                xfixes::window_cursor_set(server, window, cursor);
            }
            if let Some(values) = data.get(mask_off + 4..) {
                composite::window_attributes(server, window, opcode == 1, mask, values);
            }
        }
        // Map/Unmap/Configure, pointer grabs, cursors: the cursor shown at
        // the pointer may have changed
        8 | 10 | 12 | 26 | 27 | 30 | 93..=95 => xfixes::observe_core_request(server, opcode, data),
        4 | 5 => {
            // DestroyWindow / DestroySubwindows: drop state of dead windows
            let alive: std::collections::HashSet<u32> =
                server.window_info.keys().map(|w| w.id().get()).collect();
            let root = server.root_window().id().get();
            let ok = |w: u32| w == root || alive.contains(&w);
            server.ext.shape.retain_windows(ok);
            server.ext.xi.retain_windows(ok);
            server.ext.randr.retain_windows(ok);
            composite::retain_windows(server);
            server.ext.window_cursors.retain(|w, _| ok(*w));
            let pixmaps: std::collections::HashSet<u32> =
                server.pixmap_info.keys().copied().collect();
            server
                .ext
                .damage
                .retain_drawables(|d| ok(d) || pixmaps.contains(&d));
            xfixes::cursor_changed(server);
        }
        54 => {
            let pixmap = r32(0);
            server.ext.damage.retain_drawables(|d| d != pixmap);
            server.ext.shm.pixmap_freed(pixmap);
            server.ext.composite.pixmap_freed(pixmap);
        }
        100 => server.ext.xkb.keymap = None,
        _ => {
            render::observe_core_drawing(server, header, data);
            if server.ext.damage.objs.is_empty() {
                return;
            }
            if matches!(opcode, 76 | 77) {
                // ImageText: the damage box needs the GC font's metrics,
                // computed on first use (PolyText computed them to draw)
                server.gc_font_metrics(crate::protocol::GContext::new(r32(4)));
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
/// opened font's metrics (if computed yet; drawing text computes them),
/// else the server's default font estimate
fn font_extents(server: &Server, font: Option<u32>) -> (i32, i32, i32) {
    let metrics = font
        .and_then(|id| server.fonts.get(id))
        .and_then(|f| f.metrics.clone().or_else(|| server.fonts.cached(&f.name)));
    match metrics {
        Some(m) => (
            (m.font_ascent.max(m.max_bounds.ascent) as i32).max(1),
            (m.font_descent.max(m.max_bounds.descent) as i32).max(0),
            (m.max_bounds.character_width as i32).max(1),
        ),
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
    if let Some(e) = request_check(major_opcode, minor_opcode, sequence, data.len()) {
        stream.write_all(&e)?;
        return Ok(());
    }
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
        XFIXES_MAJOR => run(&mut |s, o| {
            xfixes::handle(s, client, minor, seq, data, o);
            s.sync_cursor_visibility();
        }),
        BIG_REQUESTS_MAJOR => return handle_big_requests(stream, minor_opcode, sequence, data),
        SYNC_MAJOR => run(&mut |s, o| sync::handle(s, client, minor, seq, data, o)),
        RENDER_MAJOR => run(&mut |s, o| render::handle(s, client, minor, seq, data, o)),
        RANDR_MAJOR => run(&mut |s, o| randr::handle(s, client, minor, seq, data, o)),
        COMPOSITE_MAJOR if minor == 5 => run(&mut |s, o| {
            // CreateRegionFromBorderClip: region, window
            xfixes::create_region_from_window(s, client, minor, COMPOSITE_MAJOR, seq, data, o)
        }),
        COMPOSITE_MAJOR => run(&mut |s, o| composite::handle(s, client, minor, seq, data, o)),
        _ => wire::error(wire::err::BAD_REQUEST, seq, 0, minor as u16, major_opcode),
    };
    stream.write_all(&out)?;
    Ok(())
}

/// Validate an extension request before dispatching it: `BadRequest` for
/// majors that are not an extension and for minor opcodes the extension
/// does not have, `BadLength` for requests shorter than their fixed part.
/// RENDER validates its own requests.
fn request_check(major: u8, minor: u8, seq: u16, len: usize) -> Option<Vec<u8>> {
    use crate::protocol::limits::ext_request_min_len;
    let ext = match limits_ext(major) {
        Some(ext) => ext,
        None if major == RENDER_MAJOR => return None,
        None => {
            log::debug!("Request for unknown major opcode {}", major);
            return Some(wire::error(
                wire::err::BAD_REQUEST,
                seq,
                0,
                minor as u16,
                major,
            ));
        }
    };
    let code = match ext_request_min_len(ext, minor) {
        None => wire::err::BAD_REQUEST,
        Some(min) if len < min => wire::err::BAD_LENGTH,
        Some(_) => return None,
    };
    log::debug!(
        "Rejecting request major={} minor={} length={} (error {})",
        major,
        minor,
        len,
        code
    );
    Some(wire::error(code, seq, 0, minor as u16, major))
}

/// The `protocol::limits` table of an extension (RENDER has none: it
/// validates its own requests)
fn limits_ext(major: u8) -> Option<crate::protocol::limits::Ext> {
    use crate::protocol::limits::Ext;
    Some(match major {
        SHAPE_MAJOR => Ext::Shape,
        SHM_MAJOR => Ext::Shm,
        XI_MAJOR => Ext::XInput,
        XTEST_MAJOR => Ext::XTest,
        BIG_REQUESTS_MAJOR => Ext::BigRequests,
        SYNC_MAJOR => Ext::Sync,
        XKB_MAJOR => Ext::Xkb,
        XFIXES_MAJOR => Ext::XFixes,
        RANDR_MAJOR => Ext::RandR,
        COMPOSITE_MAJOR => Ext::Composite,
        DAMAGE_MAJOR => Ext::Damage,
        _ => return None,
    })
}

/// Size of the fixed part of extension request `major`/`minor`, if known
pub(crate) fn request_min_len(major: u8, minor: u8) -> Option<usize> {
    crate::protocol::limits::ext_request_min_len(limits_ext(major)?, minor)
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
            let e = wire::error(
                wire::err::BAD_REQUEST,
                sequence,
                0,
                minor_opcode as u16,
                BIG_REQUESTS_MAJOR,
            );
            stream.write_all(&e)?;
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::null::NullBackend;
    use crate::protocol::{VisualID, WindowClass};
    use crate::server::dispatch::InputDevice;
    use wire::{r16, r32, ri16};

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
    fn xfixes_selection_notify() {
        let s = server();
        window(&s, 0x200, ROOT, 0, 0, 10, 10, 0);
        window(&s, 0x300, ROOT, 0, 0, 10, 10, 0);
        let sel =
            |w: u32, mask: u32| le(&[&w.to_le_bytes(), &1u32.to_le_bytes(), &mask.to_le_bytes()]);
        // Client 2 watches PRIMARY (all subtypes) on the root window
        assert!(req(&s, XFIXES_MAJOR, 2, 2, &sel(ROOT, 7)).is_empty());
        assert_eq!(req(&s, XFIXES_MAJOR, 2, 2, &sel(ROOT, 8))[1], 2); // BadValue
        assert_eq!(req(&s, XFIXES_MAJOR, 2, 2, &sel(0x999, 1))[1], 3); // BadWindow
        let take = |s: &Srv| {
            events_for(s, 2)
                .into_iter()
                .map(|e| (e[0], e[1], r32(&e, 4), r32(&e, 8), r32(&e, 12)))
                .collect::<Vec<_>>()
        };
        {
            let mut g = s.lock().unwrap();
            g.set_selection_owner(1, Window::new(0x200), Atom::PRIMARY, 0)
                .unwrap();
            // Another selection: not reported
            g.set_selection_owner(1, Window::new(0x200), Atom::SECONDARY, 0)
                .unwrap();
        }
        assert_eq!(take(&s), vec![(87, 0, ROOT, 0x200, 1)]);
        // The owner window is destroyed
        s.lock()
            .unwrap()
            .destroy_window(Window::new(0x200))
            .unwrap();
        assert_eq!(take(&s), vec![(87, 1, ROOT, 0, 1)]);
        // The owner client disconnects
        s.lock()
            .unwrap()
            .set_selection_owner(1, Window::new(0x300), Atom::PRIMARY, 0)
            .unwrap();
        assert_eq!(take(&s)[0].1, 0);
        s.lock().unwrap().disconnect_client(1);
        assert_eq!(take(&s), vec![(87, 2, ROOT, 0, 1)]);
        // Mask 0 removes the selection
        assert!(req(&s, XFIXES_MAJOR, 2, 2, &sel(ROOT, 0)).is_empty());
        s.lock()
            .unwrap()
            .set_selection_owner(2, Window::NONE, Atom::PRIMARY, 0)
            .unwrap();
        assert!(take(&s).is_empty());
    }

    #[test]
    fn xfixes_cursor_names_images_and_notify() {
        let s = server();
        window(&s, 0x200, ROOT, 0, 0, 50, 50, 0);
        // CreateGlyphCursor 0x700 (xterm) red on green, seen by the hook
        let glyph = le(&[
            &0x700u32.to_le_bytes(),
            &[0; 8],
            &152u16.to_le_bytes(),
            &153u16.to_le_bytes(),
            &[0xff, 0xff, 0, 0, 0, 0],
            &[0, 0, 0xff, 0xff, 0, 0],
        ]);
        {
            let mut g = s.lock().unwrap();
            let c = crate::backend::CursorColor::BLACK;
            g.create_glyph_cursor(0x700, crate::backend::StandardCursor::Xterm, c, c)
                .unwrap();
            g.create_glyph_cursor(0x701, crate::backend::StandardCursor::LeftPtr, c, c)
                .unwrap();
        }
        observe_core_request(&s, 1, &[94, 0, 1, 0], &glyph);
        // Client 2 selects CursorNotify; the default cursor is shown
        let csel = le(&[&ROOT.to_le_bytes(), &1u32.to_le_bytes()]);
        assert!(req(&s, XFIXES_MAJOR, 3, 2, &csel).is_empty());
        let img = req(&s, XFIXES_MAJOR, 4, 1, &[]);
        let default_serial = r32(&img, 20);
        assert_eq!(r32(&img, 4), r16(&img, 12) as u32 * r16(&img, 14) as u32);
        // Pointer into 0x200, which gets cursor 0x700
        req(&s, XTEST_MAJOR, 2, 1, &fake(6, 0, 10, 10));
        assert!(events_for(&s, 2).is_empty());
        let cwa = le(&[
            &0x200u32.to_le_bytes(),
            &0x4000u32.to_le_bytes(),
            &0x700u32.to_le_bytes(),
        ]);
        observe_core_request(&s, 1, &[2, 0, 1, 0], &cwa);
        let ev = events_for(&s, 2);
        assert_eq!(ev.len(), 1);
        assert_eq!((ev[0][0], r32(&ev[0], 4), r32(&ev[0], 16)), (88, ROOT, 0));
        let serial = r32(&ev[0], 8);
        assert_ne!(serial, default_serial);
        // The image is the I-beam in the glyph's colours
        let img = req(&s, XFIXES_MAJOR, 4, 1, &[]);
        assert_eq!((ri16(&img, 8), ri16(&img, 10)), (10, 10));
        assert_eq!((r16(&img, 12), r16(&img, 14)), (7, 16));
        assert_eq!(
            (r16(&img, 16), r16(&img, 18), r32(&img, 20)),
            (3, 8, serial)
        );
        assert_eq!(r32(&img, 32 + 4 * (7 + 1)), 0xffff0000); // row 1, x 1
        assert_eq!(r32(&img, 32), 0xff00ff00);
        // Names
        let name = |c: u32, n: &[u8]| {
            let mut v = le(&[
                &c.to_le_bytes(),
                &(n.len() as u16).to_le_bytes(),
                &[0, 0],
                n,
            ]);
            v.resize(wire::pad4(v.len()), 0);
            v
        };
        assert!(req(&s, XFIXES_MAJOR, 23, 1, &name(0x700, b"text")).is_empty());
        assert!(req(&s, XFIXES_MAJOR, 23, 1, &name(0x701, b"left_ptr")).is_empty());
        let r = req(&s, XFIXES_MAJOR, 24, 1, &0x700u32.to_le_bytes());
        let text = s.lock().unwrap().intern_atom("text", true).unwrap().0;
        assert_eq!(
            (r32(&r, 8), r16(&r, 12), &r[32..36]),
            (text, 4, &b"text"[..])
        );
        assert_eq!(req(&s, XFIXES_MAJOR, 24, 1, &0x799u32.to_le_bytes())[1], 6); // BadCursor
        let r = req(&s, XFIXES_MAJOR, 25, 1, &[]);
        assert_eq!((r32(&r, 24), r16(&r, 28)), (text, 4));
        assert_eq!(&r[32 + 7 * 16 * 4..][..4], b"text");
        // ChangeCursorByName("text") -> 0x701: the window now shows 0x701
        assert!(req(&s, XFIXES_MAJOR, 27, 1, &name(0x701, b"text")).is_empty());
        let ev = events_for(&s, 2);
        let lp = s.lock().unwrap().intern_atom("left_ptr", true).unwrap().0;
        assert_eq!((ev.len(), r32(&ev[0], 16)), (1, lp));
        let r = req(&s, XFIXES_MAJOR, 24, 1, &0x700u32.to_le_bytes());
        assert_eq!(r32(&r, 8), lp); // 0x700 now stands for 0x701
                                    // Moving to the root shows the default cursor again
        req(&s, XTEST_MAJOR, 2, 1, &fake(6, 0, 80, 80));
        let ev = events_for(&s, 2);
        assert_eq!((ev.len(), r32(&ev[0], 8)), (1, default_serial));
        // FreeCursor forgets the name
        observe_core_request(&s, 1, &[95, 0, 1, 0], &0x701u32.to_le_bytes());
        s.lock().unwrap().free_cursor(0x701).unwrap();
        assert_eq!(req(&s, XFIXES_MAJOR, 24, 1, &0x701u32.to_le_bytes())[1], 6);
    }

    #[test]
    fn xfixes_pointer_barriers() {
        let s = server();
        let barrier = |id: u32, x1: u16, y1: u16, x2: u16, y2: u16, dirs: u32| {
            le(&[
                &id.to_le_bytes(),
                &ROOT.to_le_bytes(),
                &x1.to_le_bytes(),
                &y1.to_le_bytes(),
                &x2.to_le_bytes(),
                &y2.to_le_bytes(),
                &dirs.to_le_bytes(),
                &[0, 0, 0, 0],
            ])
        };
        req(&s, XTEST_MAJOR, 2, 1, &fake(6, 0, 50, 50));
        assert!(req(
            &s,
            XFIXES_MAJOR,
            31,
            1,
            &barrier(0x600, 100, 0, 100, 500, 0)
        )
        .is_empty());
        assert_eq!(
            req(&s, XFIXES_MAJOR, 31, 1, &barrier(0x600, 1, 0, 1, 5, 0))[1],
            14
        );
        assert_eq!(
            req(&s, XFIXES_MAJOR, 31, 1, &barrier(0x601, 0, 0, 5, 5, 0))[1],
            2
        );
        let pos = |s: &Srv| {
            let g = s.lock().unwrap();
            let (x, y, _) = g.get_pointer_position();
            (x, y)
        };
        req(&s, XTEST_MAJOR, 2, 1, &fake(6, 0, 150, 60));
        assert_eq!(pos(&s), (99, 60));
        // Deleting the barrier frees the pointer
        assert!(req(&s, XFIXES_MAJOR, 32, 1, &0x600u32.to_le_bytes()).is_empty());
        assert_eq!(
            req(&s, XFIXES_MAJOR, 32, 1, &0x600u32.to_le_bytes())[1],
            XFIXES_ERROR_BASE + 1
        );
        req(&s, XTEST_MAJOR, 2, 1, &fake(6, 0, 150, 60));
        assert_eq!(pos(&s), (150, 60));
        // Barriers go away with their client
        assert!(req(
            &s,
            XFIXES_MAJOR,
            31,
            2,
            &barrier(0x602, 0, 100, 500, 100, 0)
        )
        .is_empty());
        req(&s, XTEST_MAJOR, 2, 1, &fake(6, 0, 150, 160));
        assert_eq!(pos(&s), (150, 99));
        s.lock().unwrap().disconnect_client(2);
        req(&s, XTEST_MAJOR, 2, 1, &fake(6, 0, 150, 160));
        assert_eq!(pos(&s), (150, 160));
    }

    #[test]
    fn xfixes_query_version_and_gc_clip() {
        let s = server();
        let v = |maj: u32, min: u32| le(&[&maj.to_le_bytes(), &min.to_le_bytes()]);
        let r = req(&s, XFIXES_MAJOR, 0, 1, &v(4, 0));
        assert_eq!((r32(&r, 8), r32(&r, 12)), (4, 0));
        let r = req(&s, XFIXES_MAJOR, 0, 1, &v(7, 0));
        assert_eq!((r32(&r, 8), r32(&r, 12)), (6, 0));
        // SetGCClipRegion / CreateRegionFromGC round trip
        {
            let mut g = s.lock().unwrap();
            g.create_gc(
                crate::protocol::GContext::new(0x800),
                crate::protocol::Drawable::Window(Window::new(ROOT)),
                &[],
            )
            .unwrap();
        }
        let rects = le(&[
            &0x400u32.to_le_bytes(),
            &[0, 0, 0, 0, 4, 0, 4, 0],
            &[10, 0, 0, 0, 2, 0, 2, 0],
        ]);
        assert!(req(&s, XFIXES_MAJOR, 5, 1, &rects).is_empty());
        let set = le(&[
            &0x800u32.to_le_bytes(),
            &[3, 0, 4, 0],
            &0x400u32.to_le_bytes(),
        ]);
        assert!(req(&s, XFIXES_MAJOR, 20, 1, &set).is_empty());
        let from_gc = le(&[&0x401u32.to_le_bytes(), &0x800u32.to_le_bytes()]);
        assert!(req(&s, XFIXES_MAJOR, 8, 1, &from_gc).is_empty());
        let f = req(&s, XFIXES_MAJOR, 19, 1, &0x401u32.to_le_bytes());
        assert_eq!(r32(&f, 4), 6); // three banded rectangles
        assert_eq!((r16(&f, 12), r16(&f, 14)), (12, 4));
        let bad = le(&[&0x402u32.to_le_bytes(), &0x899u32.to_le_bytes()]);
        assert_eq!(req(&s, XFIXES_MAJOR, 8, 1, &bad)[1], 13); // BadGC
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

    #[test]
    fn shape_reaches_backend_and_hit_testing() {
        let log = Arc::new(Mutex::new(Vec::new()));
        let mut srv = Server::new(Box::new(NullBackend::new().with_log(log.clone()))).unwrap();
        srv.register_client();
        srv.register_client();
        let s = Arc::new(Mutex::new(srv));
        window(&s, 0x200, ROOT, 0, 0, 100, 50, 0);
        window(&s, 0x201, 0x200, 10, 10, 20, 20, 0);
        let native = |w: u32| s.lock().unwrap().windows[&Window::new(w)].0;
        let (n200, n201) = (native(0x200), native(0x201));
        let shapes = || {
            log.lock()
                .unwrap()
                .iter()
                .filter(|l| l.starts_with("shape"))
                .cloned()
                .collect::<Vec<_>>()
        };
        let rects = |kind: u8, w: u32, r: &[u8]| {
            let body = le(&[&[0, kind, 0, 0], &w.to_le_bytes(), &[0; 4], r]);
            assert!(req(&s, SHAPE_MAJOR, 1, 1, &body).is_empty());
        };
        // Bounding shape: the left half of 0x200
        rects(0, 0x200, &[0, 0, 0, 0, 50, 0, 50, 0]);
        assert_eq!(
            shapes(),
            vec![format!("shape {} Bounding Some(\"0,0,50x50\")", n200)]
        );
        let at = |x, y| {
            let g = s.lock().unwrap();
            g.deepest_window_at(g.root_window(), x, y).id().get()
        };
        assert_eq!(at(20, 5), 0x200);
        assert_eq!(at(70, 5), ROOT);
        assert_eq!(at(15, 15), 0x201);
        // Empty input shape: the child no longer takes pointer input
        rects(2, 0x201, &[]);
        assert_eq!(
            shapes().last().unwrap(),
            &format!("shape {} Input Some(\"\")", n201)
        );
        assert_eq!(at(15, 15), 0x200);
        // Shapes are re-applied when the window is mapped again
        log.lock().unwrap().clear();
        s.lock().unwrap().unmap_window(Window::new(0x200)).unwrap();
        s.lock().unwrap().map_window(Window::new(0x200), 1).unwrap();
        assert_eq!(
            shapes(),
            vec![format!("shape {} Bounding Some(\"0,0,50x50\")", n200)]
        );
        // Offset moves the native shape; Mask None removes it
        let off = le(&[
            &[0, 0, 0, 0],
            &0x200u32.to_le_bytes(),
            &5i16.to_le_bytes(),
            &[0, 0],
        ]);
        assert!(req(&s, SHAPE_MAJOR, 4, 1, &off).is_empty());
        assert_eq!(
            shapes().last().unwrap(),
            &format!("shape {} Bounding Some(\"5,0,50x50\")", n200)
        );
        let mask = le(&[&[0, 0, 0, 0], &0x200u32.to_le_bytes(), &[0; 4], &[0; 4]]);
        assert!(req(&s, SHAPE_MAJOR, 2, 1, &mask).is_empty());
        assert_eq!(
            shapes().last().unwrap(),
            &format!("shape {} Bounding None", n200)
        );
        assert_eq!(at(70, 5), 0x200);
    }

    fn i64_le(v: i64) -> Vec<u8> {
        le(&[&((v >> 32) as i32).to_le_bytes(), &(v as u32).to_le_bytes()])
    }

    fn r64(d: &[u8], off: usize) -> i64 {
        ((r32(d, off) as i32 as i64) << 32) | r32(d, off + 4) as i64
    }

    /// SYNC Await condition: counter, Absolute, value, test type, threshold
    fn wait_cond(counter: u32, value: i64, test: u32, threshold: i64) -> Vec<u8> {
        le(&[
            &counter.to_le_bytes(),
            &0u32.to_le_bytes(),
            &i64_le(value),
            &test.to_le_bytes(),
            &i64_le(threshold),
        ])
    }

    fn blocked(s: &Srv, client: u32) -> bool {
        s.lock().unwrap().client_blocked(client)
    }

    #[test]
    fn sync_counters_and_await() {
        let s = server();
        let c = 0x40_0001u32;
        let counter = |v: i64| le(&[&c.to_le_bytes(), &i64_le(v)]);
        assert!(req(&s, SYNC_MAJOR, 2, 1, &counter(0)).is_empty());
        // Same id again: BadIDChoice
        assert_eq!(req(&s, SYNC_MAJOR, 2, 1, &counter(0))[1], 14);
        let q = req(&s, SYNC_MAJOR, 5, 1, &c.to_le_bytes());
        assert_eq!(r64(&q, 8), 0);

        // Client 2 waits for counter >= 5 (PositiveComparison)
        assert!(req(&s, SYNC_MAJOR, 7, 2, &wait_cond(c, 5, 2, 0)).is_empty());
        assert!(blocked(&s, 2));
        assert!(req(&s, SYNC_MAJOR, 3, 1, &counter(3)).is_empty());
        assert!(blocked(&s, 2));
        assert!(events_for(&s, 2).is_empty());
        // ChangeCounter by 2 reaches 5: client 2 is released
        assert!(req(&s, SYNC_MAJOR, 4, 1, &counter(2)).is_empty());
        assert!(!blocked(&s, 2));
        let ev = events_for(&s, 2);
        assert_eq!(ev.len(), 1);
        assert_eq!(ev[0][0], sync::SYNC_EVENT_BASE);
        assert_eq!(r32(&ev[0], 4), c);
        assert_eq!((r64(&ev[0], 8), r64(&ev[0], 16)), (5, 5));
        assert_eq!((r16(&ev[0], 28), ev[0][30]), (0, 0));

        // Already true: no blocking; threshold 1 suppresses the event
        assert!(req(&s, SYNC_MAJOR, 7, 2, &wait_cond(c, 5, 2, 1)).is_empty());
        assert!(!blocked(&s, 2));
        assert!(events_for(&s, 2).is_empty());

        // Transitions need a change; destroying the counter releases
        assert!(req(&s, SYNC_MAJOR, 7, 2, &wait_cond(c, 5, 0, 0)).is_empty());
        assert!(blocked(&s, 2));
        assert!(req(&s, SYNC_MAJOR, 6, 1, &c.to_le_bytes()).is_empty());
        assert!(!blocked(&s, 2));
        let ev = events_for(&s, 2);
        assert_eq!((ev.len(), ev[0][30]), (1, 1));
        assert_eq!(req(&s, SYNC_MAJOR, 5, 1, &c.to_le_bytes())[1], 129);

        // A client waiting on a counter owned by a client that disconnects
        assert!(req(&s, SYNC_MAJOR, 2, 1, &counter(0)).is_empty());
        assert!(req(&s, SYNC_MAJOR, 7, 2, &wait_cond(c, 1, 2, 0)).is_empty());
        assert!(blocked(&s, 2));
        s.lock().unwrap().disconnect_client(1);
        assert!(!blocked(&s, 2));
        assert_eq!(events_for(&s, 2)[0][30], 1);
    }

    #[test]
    fn sync_system_counters() {
        let s = server();
        let list = req(&s, SYNC_MAJOR, 1, 1, &[]);
        assert_eq!(r32(&list, 8), 2);
        assert_eq!(r32(&list, 32), sync::SERVERTIME);
        assert_eq!(r16(&list, 44), 10);
        assert_eq!(&list[46..56], b"SERVERTIME");
        // 14 + 10 bytes, padded to 24
        assert_eq!(r32(&list, 56), sync::IDLETIME);
        assert_eq!(&list[70..78], b"IDLETIME");
        assert_eq!(list.len(), 32 + 24 + 24);
        let st = sync::SERVERTIME.to_le_bytes();
        // System counters cannot be set or destroyed
        let set = le(&[&st, &i64_le(0)]);
        assert_eq!(req(&s, SYNC_MAJOR, 3, 1, &set)[1], 10);
        assert_eq!(req(&s, SYNC_MAJOR, 6, 1, &st)[1], 10);
        // SERVERTIME advances; an Await on it is released by the clock
        let t0 = r64(&req(&s, SYNC_MAJOR, 5, 1, &st), 8);
        let cond = wait_cond(sync::SERVERTIME, t0 + 20, 2, 0);
        assert!(req(&s, SYNC_MAJOR, 7, 2, &cond).is_empty());
        assert!(blocked(&s, 2));
        std::thread::sleep(std::time::Duration::from_millis(30));
        s.lock().unwrap().poll_and_queue_events();
        assert!(!blocked(&s, 2));
        let t1 = r64(&req(&s, SYNC_MAJOR, 5, 1, &st), 8);
        assert!(t1 >= t0 + 20);
        // IDLETIME restarts on input
        let it = sync::IDLETIME.to_le_bytes();
        assert!(r64(&req(&s, SYNC_MAJOR, 5, 1, &it), 8) >= 20);
        let root = s.lock().unwrap().root_window();
        s.lock().unwrap().handle_pointer_input(
            root,
            DeviceInput {
                code: 6,
                detail: 0,
                time: 1,
                root_x: 1,
                root_y: 1,
                state: 0,
            },
        );
        assert!(r64(&req(&s, SYNC_MAJOR, 5, 1, &it), 8) < 20);
    }

    #[test]
    fn sync_alarms() {
        let s = server();
        let c = 0x40_0001u32;
        let a = 0x40_0002u32;
        let counter = |v: i64| le(&[&c.to_le_bytes(), &i64_le(v)]);
        req(&s, SYNC_MAJOR, 2, 1, &counter(0));
        // Alarm: counter, value 10, PositiveComparison, delta 5 (events default on)
        let mask = 1u32 | 4 | 8 | 16;
        let body = le(&[
            &a.to_le_bytes(),
            &mask.to_le_bytes(),
            &c.to_le_bytes(),
            &i64_le(10),
            &2u32.to_le_bytes(),
            &i64_le(5),
        ]);
        assert!(req(&s, SYNC_MAJOR, 8, 1, &body).is_empty());
        assert!(events(&s).is_empty());
        req(&s, SYNC_MAJOR, 3, 1, &counter(12));
        let ev = events(&s);
        assert_eq!(ev.len(), 1);
        assert_eq!(ev[0][0], sync::SYNC_EVENT_BASE + 1);
        assert_eq!(r32(&ev[0], 4), a);
        assert_eq!((r64(&ev[0], 8), r64(&ev[0], 16)), (12, 10));
        assert_eq!(ev[0][28], 0); // Active
                                  // The test value moved past the counter: 15
        let q = req(&s, SYNC_MAJOR, 10, 1, &a.to_le_bytes());
        assert_eq!(r32(&q, 8), c);
        assert_eq!(r64(&q, 28), 5);
        req(&s, SYNC_MAJOR, 3, 1, &counter(14));
        assert!(events(&s).is_empty());
        req(&s, SYNC_MAJOR, 3, 1, &counter(21));
        let ev = events(&s);
        assert_eq!(r64(&ev[0], 16), 15);
        req(&s, SYNC_MAJOR, 3, 1, &counter(24));
        assert!(events(&s).is_empty()); // next test value is 25

        // Delta with the wrong sign: BadMatch
        let bad = le(&[&a.to_le_bytes(), &16u32.to_le_bytes(), &i64_le(-1)]);
        assert_eq!(req(&s, SYNC_MAJOR, 9, 1, &bad)[1], 8);
        // Delta 0 with a comparison: Inactive after firing once
        let zero = le(&[&a.to_le_bytes(), &16u32.to_le_bytes(), &i64_le(0)]);
        assert!(req(&s, SYNC_MAJOR, 9, 1, &zero).is_empty());
        req(&s, SYNC_MAJOR, 3, 1, &counter(30));
        let ev = events(&s);
        assert_eq!((ev.len(), ev[0][28]), (1, 1));
        req(&s, SYNC_MAJOR, 3, 1, &counter(40));
        assert!(events(&s).is_empty());
        // Client 2 selects events, then the alarm is destroyed
        let sel = le(&[&a.to_le_bytes(), &32u32.to_le_bytes(), &1u32.to_le_bytes()]);
        req(&s, SYNC_MAJOR, 9, 2, &sel);
        events(&s);
        events_for(&s, 2);
        assert!(req(&s, SYNC_MAJOR, 11, 1, &a.to_le_bytes()).is_empty());
        assert_eq!(events_for(&s, 2)[0][28], 2); // Destroyed
        assert_eq!(req(&s, SYNC_MAJOR, 10, 1, &a.to_le_bytes())[1], 130);
    }

    #[test]
    fn sync_fences() {
        let s = server();
        window(&s, 0x200, ROOT, 0, 0, 10, 10, 0);
        let f = 0x40_0003u32;
        let body = le(&[&0x200u32.to_le_bytes(), &f.to_le_bytes(), &[0, 0, 0, 0]]);
        assert!(req(&s, SYNC_MAJOR, 14, 1, &body).is_empty());
        assert_eq!(req(&s, SYNC_MAJOR, 18, 1, &f.to_le_bytes())[8], 0);
        // ResetFence of an untriggered fence: BadMatch
        assert_eq!(req(&s, SYNC_MAJOR, 16, 1, &f.to_le_bytes())[1], 8);
        assert!(req(&s, SYNC_MAJOR, 19, 2, &f.to_le_bytes()).is_empty());
        assert!(blocked(&s, 2));
        assert!(req(&s, SYNC_MAJOR, 15, 1, &f.to_le_bytes()).is_empty());
        assert!(!blocked(&s, 2));
        assert_eq!(req(&s, SYNC_MAJOR, 18, 1, &f.to_le_bytes())[8], 1);
        // Triggered: AwaitFence returns at once
        assert!(req(&s, SYNC_MAJOR, 19, 2, &f.to_le_bytes()).is_empty());
        assert!(!blocked(&s, 2));
        assert!(req(&s, SYNC_MAJOR, 16, 1, &f.to_le_bytes()).is_empty());
        assert!(req(&s, SYNC_MAJOR, 19, 2, &f.to_le_bytes()).is_empty());
        assert!(blocked(&s, 2));
        // Destroying the fence releases the waiter; it is then unknown
        assert!(req(&s, SYNC_MAJOR, 17, 1, &f.to_le_bytes()).is_empty());
        assert!(!blocked(&s, 2));
        assert_eq!(req(&s, SYNC_MAJOR, 18, 1, &f.to_le_bytes())[1], 131);
    }

    #[test]
    fn composite_redirect_name_window_pixmap_and_overlay() {
        let mut srv = Server::new(Box::new(NullBackend::new().with_pixel_store())).unwrap();
        srv.register_client();
        srv.register_client();
        let s = Arc::new(Mutex::new(srv));
        window(&s, 0x200, ROOT, 10, 10, 4, 3, 0);
        let w = 0x200u32.to_le_bytes();
        let redirect = |minor: u8, client: u32, win: &[u8; 4], update: u8| {
            req(
                &s,
                COMPOSITE_MAJOR,
                minor,
                client,
                &le(&[win, &[update, 0, 0, 0]]),
            )
        };
        let v = req(&s, COMPOSITE_MAJOR, 0, 1, &[0, 0, 0, 0, 4, 0, 0, 0]);
        assert_eq!((r32(&v, 8), r32(&v, 12)), (0, 4));
        // Not redirected: no named pixmap
        let name = |pixmap: u32| req(&s, COMPOSITE_MAJOR, 6, 1, &le(&[&w, &pixmap.to_le_bytes()]));
        assert_eq!(name(0x40_0010)[1], 8);
        // Manual redirection of the root's children; a second manual
        // redirection is BadAccess, unredirecting what is not is BadValue
        let root = ROOT.to_le_bytes();
        assert!(redirect(2, 1, &root, 1).is_empty());
        assert_eq!(redirect(2, 2, &root, 1)[1], 10);
        assert!(redirect(2, 2, &root, 0).is_empty());
        assert_eq!(redirect(4, 2, &root, 1)[1], 2);
        assert_eq!(redirect(1, 1, &root, 0)[1], 8); // the root itself
                                                    // Window contents drawn through PutImage land in the backing pixmap
        let put = |s: &Srv, base: u32| {
            let px: Vec<u8> = (0..12u32).flat_map(|i| (base + i).to_le_bytes()).collect();
            let mut g = s.lock().unwrap();
            let gc = crate::protocol::GContext::new(0x40_0020);
            let d = crate::protocol::Drawable::Window(Window::new(0x200));
            g.create_gc(gc, d, &[]).unwrap();
            g.put_image(d, gc, 4, 3, 0, 0, 24, 2, &px).unwrap();
            g.free_gc(gc);
            px
        };
        let px = put(&s, 0x10_0000);
        assert!(name(0x40_0010).is_empty());
        assert_eq!(name(0x40_0010)[1], 14); // id in use
        let read = |s: &Srv| {
            let mut g = s.lock().unwrap();
            let p = crate::protocol::Drawable::Pixmap(crate::protocol::Pixmap::new(0x40_0010));
            g.get_image(p, 0, 0, 4, 3, !0, 2).unwrap().2
        };
        assert_eq!(read(&s), px);
        // The named pixmap is the backing pixmap: later drawing shows at once
        let px2 = put(&s, 0x20_0000);
        assert_eq!(read(&s), px2);
        // Overlay window: a real, mapped, screen-sized InputOutput window
        let o = req(&s, COMPOSITE_MAJOR, 7, 1, &root);
        let overlay = r32(&o, 8);
        let o2 = req(&s, COMPOSITE_MAJOR, 7, 2, &root);
        assert_eq!(r32(&o2, 8), overlay);
        {
            let g = s.lock().unwrap();
            let info = g.window_info.get(&Window::new(overlay)).unwrap();
            assert!(info.mapped && info.override_redirect);
            assert_eq!(info.class, WindowClass::InputOutput);
            assert_eq!(info.parent, Window::new(ROOT));
            assert_eq!((info.width, info.height), (1920, 1080));
        }
        // Destroyed once both clients released it
        assert!(req(&s, COMPOSITE_MAJOR, 8, 1, &root).is_empty());
        assert!(s.lock().unwrap().window_exists(Window::new(overlay)));
        s.lock().unwrap().disconnect_client(2);
        assert!(!s.lock().unwrap().window_exists(Window::new(overlay)));
        // Client 1's redirection and named pixmap stay valid
        assert_eq!(read(&s), px2);
    }

    /// (major, extension) of every extension validated by the dispatcher
    fn validated_extensions() -> Vec<(u8, crate::protocol::limits::Ext)> {
        use crate::protocol::limits::Ext;
        vec![
            (SHAPE_MAJOR, Ext::Shape),
            (SHM_MAJOR, Ext::Shm),
            (XI_MAJOR, Ext::XInput),
            (XTEST_MAJOR, Ext::XTest),
            (BIG_REQUESTS_MAJOR, Ext::BigRequests),
            (SYNC_MAJOR, Ext::Sync),
            (XKB_MAJOR, Ext::Xkb),
            (XFIXES_MAJOR, Ext::XFixes),
            (RANDR_MAJOR, Ext::RandR),
            (COMPOSITE_MAJOR, Ext::Composite),
            (DAMAGE_MAJOR, Ext::Damage),
        ]
    }

    /// Assert `out` is exactly one X error with `code` for major/minor
    fn assert_error(out: &[u8], code: u8, major: u8, minor: u8) {
        assert_eq!(out.len(), 32, "major {major} minor {minor}: {out:?}");
        assert_eq!(
            (out[0], out[1], r16(out, 8), out[10]),
            (0, code, minor as u16, major),
            "major {major} minor {minor}"
        );
        assert_eq!(r16(out, 2), 7, "sequence");
    }

    #[test]
    fn unknown_minor_opcodes_get_bad_request() {
        use crate::protocol::limits::ext_request_min_len;
        let s = server();
        for (major, ext) in validated_extensions() {
            for minor in 0..=255u8 {
                if ext_request_min_len(ext, minor).is_none() {
                    let out = req(&s, major, minor, 1, &[0; 64]);
                    assert_error(&out, 1, major, minor);
                }
            }
        }
        // RENDER (0.11) has requests 0..=36
        for minor in 37..=255u8 {
            let out = req(&s, RENDER_MAJOR, minor, 1, &[0; 64]);
            assert_error(&out, 1, RENDER_MAJOR, minor);
        }
    }

    #[test]
    fn unknown_major_opcodes_get_bad_request() {
        let s = server();
        let registered: Vec<u8> = s
            .lock()
            .unwrap()
            .extensions
            .values()
            .map(|e| e.major_opcode)
            .collect();
        for major in 128..=255u8 {
            if !registered.contains(&major) {
                let out = req(&s, major, 3, 1, &[]);
                assert_error(&out, 1, major, 3);
            }
        }
    }

    #[test]
    fn short_requests_get_bad_length() {
        use crate::protocol::limits::ext_request_min_len;
        let s = server();
        for (major, ext) in validated_extensions() {
            for minor in 0..=255u8 {
                match ext_request_min_len(ext, minor) {
                    Some(min) if min > 0 => {
                        let out = req(&s, major, minor, 1, &vec![0; min - 4]);
                        assert_error(&out, 16, major, minor);
                    }
                    _ => {}
                }
            }
        }
    }

    /// Minor opcodes of requests that have a reply
    fn reply_minors(major: u8) -> &'static [u8] {
        match major {
            SHAPE_MAJOR => &[0, 5, 7, 8],
            SHM_MAJOR => &[0, 4, 7],
            XI_MAJOR => &[
                1, 2, 3, 5, 7, 9, 10, 11, 12, 13, 20, 22, 24, 26, 27, 28, 29, 30, 33, 34, 35, 36,
                39, 40, 45, 47, 48, 50, 51, 54, 56, 59, 60,
            ],
            XTEST_MAJOR => &[0, 1],
            BIG_REQUESTS_MAJOR => &[0],
            SYNC_MAJOR => &[0, 1, 5, 10, 13, 18],
            XKB_MAJOR => &[0, 4, 6, 8, 10, 12, 13, 15, 17, 21, 22, 23, 24, 101],
            XFIXES_MAJOR => &[0, 4, 19, 24, 25, 34],
            RANDR_MAJOR => &[
                0, 2, 5, 6, 8, 9, 10, 11, 15, 16, 20, 21, 22, 23, 25, 27, 28, 29, 31, 32, 33, 36,
                37, 41, 42, 45,
            ],
            COMPOSITE_MAJOR => &[0, 7],
            _ => &[0],
        }
    }

    /// Every implemented request with a reply answers (reply or error),
    /// whatever its arguments, and no handler panics on minimal requests.
    #[test]
    fn requests_with_replies_always_answer() {
        use crate::protocol::limits::ext_request_min_len;
        let s = server();
        window(&s, 0x200, ROOT, 0, 0, 10, 10, 0);
        for (major, ext) in validated_extensions() {
            for minor in 0..=255u8 {
                let Some(min) = ext_request_min_len(ext, minor) else {
                    continue;
                };
                // SHM Attach would attach SysV segment 0
                if major == SHM_MAJOR && minor == 1 {
                    continue;
                }
                for body in [vec![0u8; min], vec![0xff; min]] {
                    let out = req(&s, major, minor, 1, &body);
                    if reply_minors(major).contains(&minor) {
                        assert!(!out.is_empty(), "no answer: major {major} minor {minor}");
                    }
                    if !out.is_empty() && out[0] == 1 {
                        let len = 32 + 4 * r32(&out, 4) as usize;
                        assert!(out.len() >= len, "reply length major {major} minor {minor}");
                    }
                }
            }
        }
    }

    fn randr(s: &Srv, minor: u8, data: &[u8]) -> Vec<u8> {
        req(s, RANDR_MAJOR, minor, 1, data)
    }

    #[test]
    fn randr_version_and_screen_resources() {
        let s = server();
        let root = ROOT.to_le_bytes();
        let r = randr(&s, 0, &le(&[&1u32.to_le_bytes(), &6u32.to_le_bytes()]));
        assert_eq!((r[0], r32(&r, 8), r32(&r, 12)), (1, 1, 6));
        let r = randr(&s, 0, &le(&[&1u32.to_le_bytes(), &2u32.to_le_bytes()]));
        assert_eq!(r32(&r, 12), 2);

        // GetScreenResourcesCurrent (the request zenity waits for) and
        // GetScreenResources: one CRTC, one output, the current mode
        for minor in [8, 25] {
            let r = randr(&s, minor, &root);
            assert_eq!(r[0], 1);
            assert_eq!(r.len(), 32 + 4 * r32(&r, 4) as usize);
            assert_eq!((r16(&r, 16), r16(&r, 18), r16(&r, 20)), (1, 1, 1));
            assert_eq!(r32(&r, 32), randr::CRTC);
            assert_eq!(r32(&r, 36), randr::OUTPUT);
            assert_eq!(r32(&r, 40), randr::MODE);
            assert_eq!((r16(&r, 44), r16(&r, 46)), (1920, 1080));
            let names = r16(&r, 22) as usize;
            assert_eq!(&r[72..72 + names], b"1920x1080");
        }
        // Bad window
        let e = randr(&s, 25, &0x999u32.to_le_bytes());
        assert_eq!((e[0], e[1]), (0, 3));

        // GetOutputInfo / GetCrtcInfo match the screen
        let r = randr(&s, 9, &le(&[&randr::OUTPUT.to_le_bytes(), &[0; 4]]));
        assert_eq!((r[0], r[1], r32(&r, 12)), (1, 0, randr::CRTC));
        assert_eq!((r32(&r, 16), r32(&r, 20), r[24]), (508, 285, 0));
        assert_eq!(&r[44..51], b"default");
        let e = randr(&s, 9, &[0; 8]);
        assert_eq!((e[0], e[1]), (0, RANDR_ERROR_BASE));
        let r = randr(&s, 20, &le(&[&randr::CRTC.to_le_bytes(), &[0; 4]]));
        assert_eq!(
            (r16(&r, 16), r16(&r, 18), r32(&r, 20)),
            (1920, 1080, randr::MODE)
        );
        assert_eq!(r32(&r, 32), randr::OUTPUT);
        let e = randr(&s, 20, &[0; 8]);
        assert_eq!(e[1], RANDR_ERROR_BASE + 1);

        // Size range, primary, providers, monitors
        let r = randr(&s, 6, &root);
        assert_eq!(
            (r16(&r, 8), r16(&r, 10), r16(&r, 12), r16(&r, 14)),
            (1920, 1080, 1920, 1080)
        );
        let r = randr(&s, 31, &root);
        assert_eq!(r32(&r, 8), randr::OUTPUT);
        let r = randr(&s, 32, &root);
        assert_eq!((r16(&r, 12), r32(&r, 32)), (1, randr::PROVIDER));
        let r = randr(&s, 33, &le(&[&randr::PROVIDER.to_le_bytes(), &[0; 4]]));
        assert_eq!((r[0], r32(&r, 12), r16(&r, 22)), (1, 0, 11));
        let r = randr(&s, 42, &le(&[&root, &[1, 0, 0, 0]]));
        assert_eq!((r32(&r, 12), r32(&r, 16)), (1, 1));
        assert_eq!((r[36], r[37], r16(&r, 38)), (1, 1, 1));
        assert_eq!(
            (r16(&r, 44), r16(&r, 46), r32(&r, 56)),
            (1920, 1080, randr::OUTPUT)
        );

        // 1.0 GetScreenInfo: one size, 60 Hz
        let r = randr(&s, 5, &root);
        assert_eq!((r16(&r, 20), r16(&r, 26), r16(&r, 28)), (1, 60, 2));
        assert_eq!((r16(&r, 32), r16(&r, 34)), (1920, 1080));
        assert_eq!((r16(&r, 40), r16(&r, 42)), (1, 60));
    }

    #[test]
    fn randr_configuration_requests() {
        let s = server();
        let root = ROOT.to_le_bytes();
        let crtc = randr::CRTC.to_le_bytes();
        // SetCrtcConfig to the current configuration succeeds; another
        // position fails; a stale config time is reported
        let cfg = |x: i16, ts: u32| {
            le(&[
                &crtc,
                &[0; 4],
                &ts.to_le_bytes(),
                &x.to_le_bytes(),
                &0i16.to_le_bytes(),
                &randr::MODE.to_le_bytes(),
                &1u16.to_le_bytes(),
                &[0; 2],
                &randr::OUTPUT.to_le_bytes(),
            ])
        };
        assert_eq!(randr(&s, 21, &cfg(0, 0))[1], 0);
        assert_eq!(randr(&s, 21, &cfg(10, 0))[1], 3);
        assert_eq!(randr(&s, 21, &cfg(0, 5))[1], 1);
        // SetScreenSize: only the current size
        let size = |w: u16| le(&[&root, &w.to_le_bytes(), &1080u16.to_le_bytes(), &[0; 8]]);
        assert!(randr(&s, 7, &size(1920)).is_empty());
        assert_eq!(randr(&s, 7, &size(800))[1], 2);
        // Panning: disabled, the full CRTC, or Failed
        let pan = |w: u16| {
            le(&[
                &crtc,
                &[0; 4],
                &[0; 4],
                &w.to_le_bytes(),
                &1080u16.to_le_bytes(),
                &[0; 16],
            ])
        };
        assert_eq!(randr(&s, 29, &pan(1920))[1], 0);
        assert_eq!(r16(&randr(&s, 28, &crtc), 16), 1920);
        assert_eq!(randr(&s, 29, &pan(4000))[1], 3);
        // Transform round trip
        let one = 0x10000u32.to_le_bytes();
        let mut t = crtc.to_vec();
        for v in [
            &one, &[0; 4], &[0; 4], &[0; 4], &one, &[0; 4], &[0; 4], &[0; 4], &one,
        ] {
            t.extend_from_slice(v);
        }
        t.extend(le(&[&4u16.to_le_bytes(), &[0; 2], b"best"]));
        assert!(randr(&s, 26, &t).is_empty());
        let r = randr(&s, 27, &crtc);
        assert_eq!((r[44], r16(&r, 88), &r[96..100]), (1, 4, &b"best"[..]));
        // Gamma
        assert_eq!(r16(&randr(&s, 22, &crtc), 8), 256);
        let r = randr(&s, 23, &crtc);
        assert_eq!((r.len(), r16(&r, 32 + 2 * 255)), (32 + 1536, 0xffff));
        // Modes: create, add to the output, delete
        let mut m = root.to_vec();
        m.extend(le(&[
            &[0; 4],
            &800u16.to_le_bytes(),
            &600u16.to_le_bytes(),
            &[0; 16],
        ]));
        m.extend(le(&[
            &[0; 2],
            &7u16.to_le_bytes(),
            &[0; 4],
            b"800x600",
            &[0],
        ]));
        let r = randr(&s, 16, &m);
        let mode = r32(&r, 8);
        assert_ne!(mode, 0);
        let om = le(&[&randr::OUTPUT.to_le_bytes(), &mode.to_le_bytes()]);
        assert!(randr(&s, 18, &om).is_empty());
        let r = randr(&s, 9, &le(&[&randr::OUTPUT.to_le_bytes(), &[0; 4]]));
        assert_eq!((r16(&r, 28), r32(&r, 44)), (2, mode));
        // In use by the output
        assert_eq!(randr(&s, 17, &mode.to_le_bytes())[1], 10);
        // Setting the CRTC to it fails (the backend sets the size)
        let mut c = cfg(0, 0);
        c[16..20].copy_from_slice(&mode.to_le_bytes());
        assert_eq!(randr(&s, 21, &c)[1], 3);
        assert!(randr(&s, 19, &om).is_empty());
        assert!(randr(&s, 17, &mode.to_le_bytes()).is_empty());
        assert_eq!(randr(&s, 17, &mode.to_le_bytes())[1], RANDR_ERROR_BASE + 2);
        // Leases are not supported
        assert_eq!(
            randr(&s, 45, &le(&[&root, &0x200_0001u32.to_le_bytes(), &[0; 4]]))[1],
            8
        );
        assert_eq!(randr(&s, 46, &[0; 8])[1], RANDR_ERROR_BASE + 4);
        // Offload not supported
        let p = le(&[
            &randr::PROVIDER.to_le_bytes(),
            &randr::PROVIDER.to_le_bytes(),
            &[0; 4],
        ]);
        assert_eq!(randr(&s, 34, &p)[1], 2);
    }

    #[test]
    fn randr_output_properties_and_monitors() {
        let s = server();
        window(&s, 0x200, ROOT, 0, 0, 10, 10, 0);
        let w = 0x200u32.to_le_bytes();
        let out = randr::OUTPUT.to_le_bytes();
        // Select OutputProperty notifications
        assert!(randr(&s, 4, &le(&[&w, &8u16.to_le_bytes(), &[0; 2]])).is_empty());
        // No properties (no EDID)
        assert_eq!(r16(&randr(&s, 10, &out), 8), 0);
        let prop = atom(&mut s.lock().unwrap(), "Backlight").to_le_bytes();
        assert_eq!(randr(&s, 11, &le(&[&out, &prop]))[1], 15);
        let r = randr(&s, 15, &le(&[&out, &prop, &[0; 16]]));
        assert_eq!((r[0], r[1], r32(&r, 8)), (1, 0, 0));
        // Configure as a range, then change within / outside it
        let cfg = le(&[
            &out,
            &prop,
            &[0, 1, 0, 0],
            &0i32.to_le_bytes(),
            &100i32.to_le_bytes(),
        ]);
        assert!(randr(&s, 12, &cfg).is_empty());
        let change = |v: i32| {
            le(&[
                &out,
                &prop,
                &19u32.to_le_bytes(),
                &[32, 0, 0, 0],
                &1u32.to_le_bytes(),
                &v.to_le_bytes(),
            ])
        };
        assert!(randr(&s, 13, &change(50)).is_empty());
        assert_eq!(randr(&s, 13, &change(500))[1], 2);
        let ev = events_for(&s, 1);
        assert_eq!(ev.len(), 1);
        assert_eq!(
            (ev[0][0], ev[0][1], r32(&ev[0], 4)),
            (RANDR_EVENT_BASE + 1, 2, 0x200)
        );
        assert_eq!((r32(&ev[0], 12), ev[0][20]), (u32::from_le_bytes(prop), 0));
        let r = randr(
            &s,
            15,
            &le(&[&out, &prop, &[0; 4], &[0; 4], &1u32.to_le_bytes(), &[0; 4]]),
        );
        assert_eq!(
            (r[1], r32(&r, 8), r32(&r, 16), r32(&r, 32)),
            (32, 19, 1, 50)
        );
        let r = randr(&s, 11, &le(&[&out, &prop]));
        assert_eq!((r[9], r32(&r, 4), r32(&r, 36)), (1, 2, 100));
        assert_eq!(r32(&randr(&s, 10, &out), 32), u32::from_le_bytes(prop));
        assert!(randr(&s, 14, &le(&[&out, &prop])).is_empty());
        assert_eq!(events_for(&s, 1)[0][20], 1);
        assert_eq!(r16(&randr(&s, 10, &out), 8), 0);

        // A user monitor covering the output replaces the automatic one
        let name = atom(&mut s.lock().unwrap(), "LEFT").to_le_bytes();
        let mon = le(&[
            &w,
            &name,
            &[1, 0],
            &1u16.to_le_bytes(),
            &[0; 4],
            &960u16.to_le_bytes(),
            &1080u16.to_le_bytes(),
            &[0; 8],
            &out,
        ]);
        assert!(randr(&s, 43, &mon).is_empty());
        let r = randr(&s, 42, &le(&[&w, &[1, 0, 0, 0]]));
        assert_eq!(
            (r32(&r, 12), r32(&r, 32), r[37], r16(&r, 44)),
            (1, u32::from_le_bytes(name), 0, 960)
        );
        assert!(randr(&s, 44, &le(&[&w, &name])).is_empty());
        assert_eq!(randr(&s, 44, &le(&[&w, &name]))[1], 2);
        assert_eq!(r[36], 1);
        // Unknown atom
        let mut bad = mon.clone();
        bad[4..8].copy_from_slice(&0xfffffu32.to_le_bytes());
        assert_eq!(randr(&s, 43, &bad)[1], 5);
    }

    #[test]
    fn randr_screen_change_notifications() {
        let backend = NullBackend::new();
        let size = backend.screen_size();
        let mut srv = Server::new(Box::new(backend)).unwrap();
        srv.register_client();
        srv.register_client();
        let s = Arc::new(Mutex::new(srv));
        window(&s, 0x200, ROOT, 0, 0, 10, 10, 0);
        let w = 0x200u32.to_le_bytes();
        // Client 1: screen + CRTC + output changes; client 2 nothing
        assert!(randr(&s, 4, &le(&[&w, &7u16.to_le_bytes(), &[0; 2]])).is_empty());
        // Client 1 also selects StructureNotify on the root
        s.lock()
            .unwrap()
            .set_client_event_mask(Window::new(ROOT), 1, 0x20000);

        *size.lock().unwrap() = (1280, 800);
        s.lock()
            .unwrap()
            .process_backend_event(BackendEvent::ScreenChanged {
                width: 1280,
                height: 800,
                width_mm: 338,
                height_mm: 211,
            });
        let ev = events_for(&s, 1);
        let kinds: Vec<(u8, u8)> = ev.iter().map(|e| (e[0], e[1])).collect();
        assert_eq!(
            kinds,
            vec![
                (22, 0),
                (RANDR_EVENT_BASE, 1),
                (RANDR_EVENT_BASE + 1, 0),
                (RANDR_EVENT_BASE + 1, 1)
            ]
        );
        // ConfigureNotify of the root
        assert_eq!(
            (r32(&ev[0], 4), r16(&ev[0], 20), r16(&ev[0], 22)),
            (ROOT, 1280, 800)
        );
        // RRScreenChangeNotify
        let sc = &ev[1];
        assert_eq!((r32(sc, 12), r32(sc, 16)), (ROOT, 0x200));
        assert_eq!((r16(sc, 24), r16(sc, 26), r16(sc, 28)), (1280, 800, 338));
        // CrtcChange
        assert_eq!(
            (r32(&ev[2], 12), r16(&ev[2], 28), r16(&ev[2], 30)),
            (randr::CRTC, 1280, 800)
        );
        // OutputChange
        assert_eq!(r32(&ev[3], 16), randr::OUTPUT);
        assert!(events_for(&s, 2).is_empty());
        // The new configuration is reported, with a new config time
        let r = randr(&s, 25, &ROOT.to_le_bytes());
        assert_eq!((r16(&r, 44), r16(&r, 46)), (1280, 800));
        assert_eq!(r32(&r, 12), r32(sc, 8));
        let g = s
            .lock()
            .unwrap()
            .get_window_info(Window::new(ROOT))
            .unwrap()
            .width;
        assert_eq!(g, 1280);
        // No change: no events
        s.lock()
            .unwrap()
            .process_backend_event(BackendEvent::ScreenChanged {
                width: 1280,
                height: 800,
                width_mm: 338,
                height_mm: 211,
            });
        assert!(events_for(&s, 1).is_empty());
        // Deselect; a destroyed window loses its selection
        assert!(randr(&s, 4, &le(&[&w, &0u16.to_le_bytes(), &[0; 2]])).is_empty());
        assert!(s.lock().unwrap().ext.randr.selections.is_empty());
    }

    #[test]
    fn composite_border_clip_region() {
        let s = server();
        window(&s, 0x200, ROOT, 5, 5, 30, 20, 0);
        let data = le(&[&0x300u32.to_le_bytes(), &0x200u32.to_le_bytes()]);
        assert!(req(&s, COMPOSITE_MAJOR, 5, 1, &data).is_empty());
        let r = req(&s, XFIXES_MAJOR, 19, 1, &0x300u32.to_le_bytes());
        assert_eq!((r16(&r, 12), r16(&r, 14)), (30, 20));
        assert_eq!(req(&s, COMPOSITE_MAJOR, 5, 1, &data)[1], 14);
        // XFIXES 6 client disconnect mode
        let r = req(&s, XFIXES_MAJOR, 34, 1, &[]);
        assert_eq!((r[0], r32(&r, 8)), (1, 0));
    }
}
