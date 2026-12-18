//! Wayland backend
//!
//! Translates X11 operations to a Wayland compositor using xdg-shell.
//!
//! Wayland has no drawing API, so every window and pixmap is backed by a
//! software framebuffer ([`Canvas`]) and all drawing is done by the software
//! rasterizer in [`super::softraster`]. Top-level X11 windows (children of the
//! root) become `xdg_toplevel` surfaces (override-redirect ones `xdg_popup`s of
//! the focused surface); child windows are composited into
//! their top-level ancestor's buffer when the frame is presented.
//!
//! Presentation is throttled with `wl_surface.frame` callbacks: drawing only
//! marks the top-level dirty, and the composited buffer is committed from
//! `flush()` / `poll_events()` once the compositor is ready for a new frame.
//!
//! The protocol is spoken by the pure-Rust `wayland-backend` implementation,
//! so no system libwayland is needed at build or run time.

use super::softraster::{
    clip_copy, draw_frame, draw_frame_tiled, mask_composited_child, Canvas, Clip, Pen, RasterGc,
    SpanBuf, Stroke, WindowShapes,
};
use super::*;
use crate::protocol::*;
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::File;
use std::os::fd::AsFd;
use std::os::unix::fs::{FileExt, OpenOptionsExt};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc as StdArc;
use std::time::{Duration, Instant};

use wayland_client::globals::{registry_queue_init, GlobalListContents};
use wayland_client::protocol::{
    wl_buffer, wl_callback, wl_compositor, wl_keyboard, wl_output, wl_pointer, wl_region,
    wl_registry, wl_seat, wl_shm, wl_shm_pool, wl_surface,
};
use wayland_client::{delegate_noop, Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum};
use wayland_cursor::CursorTheme;
use wayland_protocols::wp::pointer_constraints::zv1::client::{
    zwp_locked_pointer_v1, zwp_pointer_constraints_v1,
};
use wayland_protocols::wp::relative_pointer::zv1::client::{
    zwp_relative_pointer_manager_v1, zwp_relative_pointer_v1,
};
use wayland_protocols::xdg::decoration::zv1::client::{
    zxdg_decoration_manager_v1, zxdg_toplevel_decoration_v1,
};
use wayland_protocols::xdg::shell::client::{
    xdg_popup, xdg_positioner, xdg_surface, xdg_toplevel, xdg_wm_base,
};

#[path = "wayland_clipboard.rs"]
mod clipboard;
#[path = "wayland_keymap.rs"]
mod keymap;

/// Visual ID reported for the (single) TrueColor visual.
const VISUAL_ID: u32 = 0x21;
/// Maximum number of shm buffers kept per top-level window.
const MAX_BUFFERS: usize = 3;
/// Stop waiting for a frame callback after this long (e.g. hidden surface).
const FRAME_TIMEOUT: Duration = Duration::from_millis(250);
/// Scroll distance (in wl_fixed surface units) for one wheel "click".
const SCROLL_STEP: f64 = 10.0;
/// Give up a pointer warp whose lock the compositor did not activate
const WARP_TIMEOUT: Duration = Duration::from_millis(250);

/// A pointer warp in progress: Wayland clients cannot move the pointer,
/// the only sanctioned way is to lock it (zwp_pointer_constraints_v1),
/// set the cursor position hint and unlock, upon which the compositor may
/// warp the pointer to the hint
struct PendingWarp {
    lock: zwp_locked_pointer_v1::ZwpLockedPointerV1,
    /// Shell surface (window id) the pointer is locked to
    surface: usize,
    /// Surface-local position to warp to
    hint: (f64, f64),
    started: Instant,
}

/// Surface-local position of root (`x`, `y`) on a shell surface whose
/// interior is at root `origin` with size `size`; None outside it (the
/// cursor position hint only applies on the locked surface)
fn warp_hint(origin: (i32, i32), size: (i32, i32), x: i32, y: i32) -> Option<(f64, f64)> {
    let (lx, ly) = (x - origin.0, y - origin.1);
    (lx >= 0 && ly >= 0 && lx < size.0 && ly < size.1).then_some((lx as f64, ly as f64))
}

// X11 modifier/button state masks
const BUTTON1_MASK: u16 = 0x100;

static SHM_COUNTER: AtomicU64 = AtomicU64::new(0);

/// xdg-shell role of a mapped top-level X11 window.
enum ShellRole {
    Toplevel(xdg_toplevel::XdgToplevel),
    /// Override-redirect window shown as a popup of another shell surface.
    Popup {
        popup: xdg_popup::XdgPopup,
        parent: usize,
    },
}

/// Wayland objects backing a mapped top-level window.
struct ShellSurface {
    surface: wl_surface::WlSurface,
    xdg_surface: xdg_surface::XdgSurface,
    role: ShellRole,
    configured: bool,
    pending_size: Option<(i32, i32)>,
    frame_pending: Option<Instant>,
    buffers: Vec<ShmBuffer>,
    /// Server-side decoration request (xdg-decoration), toplevels only
    decoration: Option<zxdg_toplevel_decoration_v1::ZxdgToplevelDecorationV1>,
}

impl ShellSurface {
    fn popup_parent(&self) -> Option<usize> {
        match self.role {
            ShellRole::Popup { parent, .. } => Some(parent),
            ShellRole::Toplevel(_) => None,
        }
    }
}

impl Drop for ShellSurface {
    fn drop(&mut self) {
        self.buffers.clear();
        // The decoration object must go before its toplevel
        if let Some(d) = self.decoration.take() {
            d.destroy();
        }
        match &self.role {
            ShellRole::Toplevel(t) => t.destroy(),
            ShellRole::Popup { popup, .. } => popup.destroy(),
        }
        self.xdg_surface.destroy();
        self.surface.destroy();
    }
}

/// A wl_buffer backed by its own shm file.
struct ShmBuffer {
    file: File,
    pool: wl_shm_pool::WlShmPool,
    buffer: wl_buffer::WlBuffer,
    width: i32,
    height: i32,
    format: wl_shm::Format,
    busy: StdArc<AtomicBool>,
}

impl ShmBuffer {
    /// Write 32-bit pixels (native wl_shm little-endian layout).
    fn write_pixels(&self, pixels: &[u32]) -> std::io::Result<()> {
        let mut bytes = Vec::with_capacity(pixels.len() * 4);
        for p in pixels {
            bytes.extend_from_slice(&p.to_le_bytes());
        }
        self.file.write_all_at(&bytes, 0)
    }
}

impl Drop for ShmBuffer {
    fn drop(&mut self) {
        self.buffer.destroy();
        self.pool.destroy();
    }
}

/// An X11 window as seen by this backend.
struct Win {
    parent: Option<usize>,
    /// Children in stacking order, bottom first.
    children: Vec<usize>,
    x: i32,
    y: i32,
    border_width: i32,
    /// Border pixel (None: not set, drawn black)
    border_pixel: Option<u32>,
    /// Border tile copied from a border pixmap (replaces the pixel)
    border_tile: Option<Canvas>,
    canvas: Canvas,
    background: Background,
    mapped: bool,
    input_only: bool,
    title: String,
    cursor: BackendCursor,
    /// Override-redirect (menus, tooltips): mapped as an xdg_popup.
    override_redirect: bool,
    /// SHAPE regions: masks the composited pixels (top-levels become
    /// transparent outside them) and pointer hit-testing
    shapes: WindowShapes,
    shell: Option<ShellSurface>,
}

/// Window background (CWBackPixel / CWBackPixmap)
#[derive(Debug, Clone, Default)]
enum Background {
    #[default]
    None,
    ParentRelative,
    Pixel(u32),
    /// Copy of the background pixmap, tiled from the window origin
    Tile(Canvas),
}

/// A background resolved through ParentRelative: what to paint, and the
/// tile origin in the window's coordinates
enum BackgroundFill {
    Pixel(u32),
    Tile(Canvas, i32, i32),
}

/// Image of an X11 cursor.
enum CursorImage {
    /// A cursor from the Xcursor theme (X cursor font name).
    Named(&'static str),
    /// A cursor built from source / mask bitmaps (CreateCursor).
    Bitmap(BitmapCursor),
}

/// A two-colour bitmap cursor.
#[derive(Debug, Clone)]
struct BitmapCursor {
    width: i32,
    height: i32,
    /// Source bits (row-major): true = foreground, false = background.
    source: Vec<bool>,
    /// Mask bits: only pixels with a set mask bit are visible.
    mask: Vec<bool>,
    x_hot: i32,
    y_hot: i32,
    foreground: u32,
    background: u32,
}

impl BitmapCursor {
    /// Premultiplied ARGB pixels (fully transparent where the mask is clear).
    fn argb(&self) -> Vec<u32> {
        self.source
            .iter()
            .zip(&self.mask)
            .map(|(&src, &visible)| match (visible, src) {
                (false, _) => 0,
                (true, true) => 0xff00_0000 | self.foreground,
                (true, false) => 0xff00_0000 | self.background,
            })
            .collect()
    }
}

struct KeyRepeat {
    key: u32,
    window: usize,
    next: Instant,
    time: u32,
    started: Instant,
}

/// State shared with the Wayland event dispatchers.
pub struct WlState {
    conn: Option<Connection>,
    qh: Option<QueueHandle<WlState>>,
    compositor: Option<wl_compositor::WlCompositor>,
    compositor_version: u32,
    shm: Option<wl_shm::WlShm>,
    wm_base: Option<xdg_wm_base::XdgWmBase>,
    seat: Option<wl_seat::WlSeat>,
    pointer: Option<wl_pointer::WlPointer>,
    keyboard: Option<wl_keyboard::WlKeyboard>,
    /// zwp_pointer_constraints_v1, for pointer warps (if offered)
    constraints: Option<zwp_pointer_constraints_v1::ZwpPointerConstraintsV1>,
    /// zwp_relative_pointer_manager_v1, for XI2 raw motion (if offered)
    relative_manager: Option<zwp_relative_pointer_manager_v1::ZwpRelativePointerManagerV1>,
    relative_pointer: Option<zwp_relative_pointer_v1::ZwpRelativePointerV1>,
    warp: Option<PendingWarp>,
    /// zxdg_decoration_manager_v1, for server-side frames (if offered)
    decoration_manager: Option<zxdg_decoration_manager_v1::ZxdgDecorationManagerV1>,

    windows: HashMap<usize, Win>,
    pixmaps: HashMap<usize, Canvas>,
    next_id: usize,
    events: VecDeque<BackendEvent>,
    dirty: HashSet<usize>,

    // Screen information (from the first wl_output)
    screen_size: Option<(i32, i32)>,
    screen_mm: Option<(i32, i32)>,

    /// Most recently mapped xdg_toplevel (fallback popup parent).
    active_toplevel: Option<usize>,

    // Pointer state
    pointer_toplevel: Option<usize>,
    pointer_pos: (f64, f64),
    pointer_win: Option<usize>,
    pointer_serial: u32,
    buttons: u16,
    grab_win: Option<usize>,
    scroll_acc: [f64; 2],

    // Keyboard state
    /// Core modifiers and group (bits 13-14) of the keyboard
    mods: u16,
    kbd_focus: Option<usize>,
    repeat_rate: i32,
    repeat_delay: i32,
    repeat: Option<KeyRepeat>,
    last_time: u32,
    /// X layout built from the compositor's keymap (wl_keyboard.keymap)
    layout: Option<KeyboardLayout>,
    /// Layout the server has: read by `keyboard_layout` at startup, then
    /// the last one sent as `BackendEvent::KeyboardLayoutChanged`
    layout_reported: Option<KeyboardLayout>,

    // Cursors
    cursors: HashMap<usize, CursorImage>,
    /// Cursors freed by the client while still used by a window (X11 keeps
    /// them alive until no window references them).
    freed_cursors: HashSet<usize>,
    next_cursor: usize,
    /// Bumped whenever a cursor image changes (RecolorCursor).
    cursor_generation: u64,
    cursor_theme: Option<CursorTheme>,
    cursor_theme_failed: bool,
    cursor_surface: Option<wl_surface::WlSurface>,
    /// Buffer of the current bitmap cursor (kept alive while attached).
    cursor_buffer: Option<ShmBuffer>,
    /// Cursor currently shown: (cursor id or None for the default, generation).
    current_cursor: Option<(Option<usize>, u64)>,
    /// Pointer hidden (XFIXES HideCursor)
    cursor_hidden: bool,

    /// Selections bridged with the X11 CLIPBOARD/PRIMARY (wayland_clipboard.rs)
    clipboard: clipboard::WlClipboard,
}

impl WlState {
    fn new() -> Self {
        WlState {
            conn: None,
            qh: None,
            compositor: None,
            compositor_version: 1,
            shm: None,
            wm_base: None,
            seat: None,
            pointer: None,
            keyboard: None,
            constraints: None,
            relative_manager: None,
            decoration_manager: None,
            relative_pointer: None,
            warp: None,
            windows: HashMap::new(),
            pixmaps: HashMap::new(),
            next_id: 1,
            events: VecDeque::new(),
            dirty: HashSet::new(),
            screen_size: None,
            screen_mm: None,
            active_toplevel: None,
            pointer_toplevel: None,
            pointer_pos: (0.0, 0.0),
            pointer_win: None,
            pointer_serial: 0,
            buttons: 0,
            grab_win: None,
            scroll_acc: [0.0; 2],
            mods: 0,
            kbd_focus: None,
            repeat_rate: 25,
            repeat_delay: 600,
            repeat: None,
            last_time: 0,
            layout: None,
            layout_reported: None,
            cursors: HashMap::new(),
            freed_cursors: HashSet::new(),
            next_cursor: 1,
            cursor_generation: 0,
            cursor_theme: None,
            cursor_theme_failed: false,
            cursor_surface: None,
            cursor_buffer: None,
            current_cursor: None,
            cursor_hidden: false,
            clipboard: clipboard::WlClipboard::default(),
        }
    }

    fn alloc_id(&mut self) -> usize {
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    /// Top-level ancestor of a window (the window itself if it has no parent).
    fn root_of(&self, mut id: usize) -> usize {
        while let Some(p) = self.windows.get(&id).and_then(|w| w.parent) {
            if !self.windows.contains_key(&p) {
                break;
            }
            id = p;
        }
        id
    }

    fn mark_dirty(&mut self, id: usize) {
        let root = self.root_of(id);
        self.dirty.insert(root);
    }

    /// The background painted in window `id`, following ParentRelative
    /// up the tree (None: no background, or an InputOnly window)
    fn background_fill(&self, id: usize) -> Option<BackgroundFill> {
        let (mut cur, mut ox, mut oy) = (id, 0, 0);
        if self.windows.get(&id)?.input_only {
            return None;
        }
        loop {
            let win = self.windows.get(&cur)?;
            match &win.background {
                Background::None => return None,
                Background::Pixel(p) => return Some(BackgroundFill::Pixel(*p)),
                Background::Tile(tile) => return Some(BackgroundFill::Tile(tile.clone(), ox, oy)),
                Background::ParentRelative => {
                    // The parent's tile origin, in this window's coordinates
                    ox -= win.x + win.border_width;
                    oy -= win.y + win.border_width;
                    cur = win.parent?;
                }
            }
        }
    }

    /// Paint a rectangle of window `id` with its background
    fn paint_background(&mut self, id: usize, x: i32, y: i32, w: i32, h: i32) {
        let Some(fill) = self.background_fill(id) else {
            return;
        };
        let Some(win) = self.windows.get_mut(&id) else {
            return;
        };
        match fill {
            BackgroundFill::Pixel(p) => win.canvas.fill_rect(x, y, w, h, GCFunction::Copy, p),
            BackgroundFill::Tile(tile, ox, oy) => win.canvas.tile_rect(x, y, w, h, &tile, (ox, oy)),
        }
        self.mark_dirty(id);
    }

    /// Resize the canvas of window `id`, keeping its contents and painting
    /// the new area with the background
    fn resize_canvas(&mut self, id: usize, w: u16, h: u16) {
        let Some(win) = self.windows.get_mut(&id) else {
            return;
        };
        let (old_w, old_h) = (win.canvas.width(), win.canvas.height());
        win.canvas = win.canvas.resized(w, h, None);
        let (w, h) = (w as i32, h as i32);
        if w > old_w {
            self.paint_background(id, old_w, 0, w - old_w, h);
        }
        if h > old_h {
            self.paint_background(id, 0, old_h, old_w.min(w), h - old_h);
        }
    }

    fn is_ancestor_or_self(&self, ancestor: usize, mut id: usize) -> bool {
        loop {
            if id == ancestor {
                return true;
            }
            match self.windows.get(&id).and_then(|w| w.parent) {
                Some(p) => id = p,
                None => return false,
            }
        }
    }

    /// Origin of a window's content area relative to its top-level surface.
    fn surface_origin(&self, mut id: usize) -> (i32, i32) {
        let (mut x, mut y) = (0, 0);
        while let Some(w) = self.windows.get(&id) {
            match w.parent {
                Some(p) if self.windows.contains_key(&p) => {
                    x += w.x + w.border_width;
                    y += w.y + w.border_width;
                    id = p;
                }
                _ => break,
            }
        }
        (x, y)
    }

    /// Whether the window and all its ancestors are mapped.
    fn is_viewable(&self, mut id: usize) -> bool {
        loop {
            match self.windows.get(&id) {
                Some(w) if w.mapped => match w.parent {
                    Some(p) if self.windows.contains_key(&p) => id = p,
                    _ => return w.shell.is_some(),
                },
                _ => return false,
            }
        }
    }

    /// Deepest mapped window under a surface-local point of a top-level.
    ///
    /// Child windows have no surfaces of their own, so only the
    /// top-level's surface has a Wayland input region (bounding ∩ input,
    /// `apply_input_region`); children are hit-tested here exactly like the
    /// server's `deepest_window_at` does: a child is hit inside its outer
    /// rectangle (the border belongs to the window) when the point is also
    /// inside its bounding and input shapes (interior-relative, so negative
    /// in the border). The server descends again from the window reported
    /// here, so this must never pick a window deeper than the server would
    /// (e.g. a lower sibling under a higher sibling's border): it uses the
    /// same rules. Clip shapes do not affect input.
    fn hit_test(&self, top: usize, x: i32, y: i32) -> usize {
        let mut cur = top;
        let (mut lx, mut ly) = (x, y);
        'outer: loop {
            let Some(w) = self.windows.get(&cur) else {
                return top;
            };
            for &c in w.children.iter().rev() {
                let Some(cw) = self.windows.get(&c) else {
                    continue;
                };
                if !cw.mapped {
                    continue;
                }
                let bw = cw.border_width;
                let cx = cw.x + bw;
                let cy = cw.y + bw;
                if lx >= cw.x
                    && ly >= cw.y
                    && lx < cx + cw.canvas.width() + bw
                    && ly < cy + cw.canvas.height() + bw
                    && cw.shapes.accepts_input(lx - cx, ly - cy)
                {
                    cur = c;
                    lx -= cx;
                    ly -= cy;
                    continue 'outer;
                }
            }
            return cur;
        }
    }

    fn pointer_local(&self, id: usize) -> (i16, i16) {
        let (ox, oy) = self.surface_origin(id);
        let x = self.pointer_pos.0.floor() as i32 - ox;
        let y = self.pointer_pos.1.floor() as i32 - oy;
        (clamp_i16(x), clamp_i16(y))
    }

    fn state_mask(&self) -> u16 {
        self.mods | self.buttons
    }

    /// Recompute the window under the pointer and emit crossing events.
    fn update_pointer_window(&mut self) {
        let Some(top) = self.pointer_toplevel else {
            return;
        };
        if !self.windows.contains_key(&top) {
            self.pointer_toplevel = None;
            self.pointer_win = None;
            return;
        }
        let px = self.pointer_pos.0.floor() as i32;
        let py = self.pointer_pos.1.floor() as i32;
        let target = self.hit_test(top, px, py);
        if self.pointer_win == Some(target) {
            return;
        }
        let time = self.last_time;
        if let Some(old) = self.pointer_win.take() {
            if self.windows.contains_key(&old) {
                let (x, y) = self.pointer_local(old);
                self.events.push_back(BackendEvent::LeaveNotify {
                    window: BackendWindow(old),
                    x,
                    y,
                    time,
                });
            }
        }
        let (x, y) = self.pointer_local(target);
        self.events.push_back(BackendEvent::EnterNotify {
            window: BackendWindow(target),
            x,
            y,
            time,
        });
        self.pointer_win = Some(target);
        self.update_cursor(false);
    }

    /// Window receiving pointer events (implicit grab while buttons are down).
    fn pointer_target(&self) -> Option<usize> {
        self.grab_win.or(self.pointer_win)
    }

    /// Warp the pointer to root (`x`, `y`): lock it to the shell surface
    /// it is on (the lock only activates there) and, once locked, set the
    /// cursor position hint and unlock (`finish_warp`). Without pointer
    /// constraints, or for a point outside that surface, nothing happens.
    fn start_warp(&mut self, x: i32, y: i32) {
        let (Some(constraints), Some(pointer), Some(qh)) =
            (&self.constraints, &self.pointer, &self.qh)
        else {
            return;
        };
        let Some(top) = self.pointer_toplevel else {
            return;
        };
        let Some(win) = self.windows.get(&top) else {
            return;
        };
        let Some(shell) = &win.shell else {
            return;
        };
        let origin = (win.x + win.border_width, win.y + win.border_width);
        let size = (win.canvas.width(), win.canvas.height());
        let Some(hint) = warp_hint(origin, size, x, y) else {
            return;
        };
        // A lock already pending on this surface takes the new position
        if let Some(w) = &mut self.warp {
            if w.surface == top {
                w.hint = hint;
                return;
            }
        }
        let surface = shell.surface.clone();
        let lock = constraints.lock_pointer(
            &surface,
            pointer,
            None,
            zwp_pointer_constraints_v1::Lifetime::Oneshot,
            qh,
            (),
        );
        // A lock pending on another surface is dropped
        self.cancel_warp();
        log::debug!(
            "Wayland: warp to ({}, {}): locking the pointer for a position hint",
            x,
            y
        );
        self.warp = Some(PendingWarp {
            lock,
            surface: top,
            hint,
            started: Instant::now(),
        });
    }

    /// The pointer lock of a warp is active: set the hint and unlock
    fn finish_warp(&mut self) {
        let Some(w) = self.warp.take() else {
            return;
        };
        w.lock.set_cursor_position_hint(w.hint.0, w.hint.1);
        log::debug!(
            "Wayland: pointer locked, warp hint ({}, {}) set, unlocking",
            w.hint.0,
            w.hint.1
        );
        if let Some(shell) = self.windows.get(&w.surface).and_then(|w| w.shell.as_ref()) {
            // The hint is double-buffered surface state
            shell.surface.commit();
        }
        w.lock.destroy();
        if self.pointer_toplevel == Some(w.surface) {
            self.pointer_pos = w.hint;
        }
    }

    /// Drop a pending warp (lock not activated, surface or pointer gone)
    fn cancel_warp(&mut self) {
        if let Some(w) = self.warp.take() {
            w.lock.destroy();
        }
    }

    /// Give up a warp the compositor did not lock for in time
    fn expire_warp(&mut self) {
        if self
            .warp
            .as_ref()
            .is_some_and(|w| w.started.elapsed() > WARP_TIMEOUT)
        {
            log::debug!("Wayland: the compositor did not lock the pointer, warp dropped");
            self.cancel_warp();
        }
    }

    /// Window receiving key events: the window under the pointer if it is
    /// inside the focused top-level, otherwise the focused top-level.
    fn key_target(&self) -> Option<usize> {
        let focus = self.kbd_focus?;
        if let Some(pw) = self.pointer_win {
            if self.windows.contains_key(&pw) && self.root_of(pw) == focus {
                return Some(pw);
            }
        }
        Some(focus)
    }

    fn emit_button(&mut self, button: u8, pressed: bool, time: u32) {
        let Some(target) = self.pointer_target() else {
            return;
        };
        let (x, y) = self.pointer_local(target);
        let state = self.state_mask();
        let window = BackendWindow(target);
        self.events.push_back(if pressed {
            BackendEvent::ButtonPress {
                window,
                button,
                state,
                time,
                x,
                y,
            }
        } else {
            BackendEvent::ButtonRelease {
                window,
                button,
                state,
                time,
                x,
                y,
            }
        });
    }

    fn emit_key(&mut self, window: usize, key: u32, pressed: bool, time: u32) {
        let keycode = key + 8;
        if keycode > 255 || !self.windows.contains_key(&window) {
            return;
        }
        let (x, y) = if self.pointer_win.map(|p| self.root_of(p)) == Some(self.root_of(window)) {
            self.pointer_local(window)
        } else {
            (0, 0)
        };
        let state = self.state_mask();
        let window = BackendWindow(window);
        let keycode = keycode as u8;
        self.events.push_back(if pressed {
            BackendEvent::KeyPress {
                window,
                keycode,
                state,
                time,
                x,
                y,
            }
        } else {
            BackendEvent::KeyRelease {
                window,
                keycode,
                state,
                time,
                x,
                y,
            }
        });
    }

    /// Generate auto-repeat key events (X11 style: release + press pairs).
    fn tick_repeat(&mut self) {
        let now = Instant::now();
        let mut generated = 0;
        while let Some(r) = &mut self.repeat {
            if now < r.next || generated >= 8 {
                break;
            }
            let interval = Duration::from_millis(1000 / self.repeat_rate.max(1) as u64);
            // Timestamp of the repeat's scheduled time (repeats generated
            // late, in one poll, keep their spacing)
            let time = r
                .time
                .wrapping_add(r.next.duration_since(r.started).as_millis() as u32);
            r.next += interval;
            let (key, window) = (r.key, r.window);
            self.emit_key(window, key, false, time);
            self.emit_key(window, key, true, time);
            generated += 1;
        }
    }

    // ---- Cursors ----

    /// Cursor of a window, inherited from its ancestors (None = default).
    fn effective_cursor(&self, mut id: usize) -> Option<usize> {
        while let Some(w) = self.windows.get(&id) {
            if w.cursor != BackendCursor::NONE && self.cursors.contains_key(&w.cursor.0) {
                return Some(w.cursor.0);
            }
            match w.parent {
                Some(p) => id = p,
                None => break,
            }
        }
        None
    }

    /// Drop freed cursors that are no longer used by any window.
    fn collect_cursors(&mut self) {
        if self.freed_cursors.is_empty() {
            return;
        }
        let used: HashSet<usize> = self.windows.values().map(|w| w.cursor.0).collect();
        let cursors = &mut self.cursors;
        self.freed_cursors.retain(|c| {
            if used.contains(c) {
                return true;
            }
            cursors.remove(c);
            false
        });
    }

    /// Set the pointer image for the window under the pointer.
    fn update_cursor(&mut self, force: bool) {
        let Some(win) = self.pointer_win else {
            return;
        };
        if self.cursor_hidden {
            // A null surface hides the pointer over our surfaces
            if force || self.current_cursor.is_some() {
                if let Some(pointer) = &self.pointer {
                    pointer.set_cursor(self.pointer_serial, None, 0, 0);
                }
                self.current_cursor = None;
            }
            return;
        }
        let cursor = self.effective_cursor(win);
        let key = (cursor, self.cursor_generation);
        if !force && self.current_cursor == Some(key) {
            return;
        }
        let (Some(pointer), Some(shm), Some(compositor), Some(qh)) = (
            self.pointer.clone(),
            self.shm.clone(),
            self.compositor.clone(),
            self.qh.clone(),
        ) else {
            return;
        };
        let surface = self
            .cursor_surface
            .get_or_insert_with(|| compositor.create_surface(&qh, usize::MAX))
            .clone();
        let name = match cursor.and_then(|c| self.cursors.get(&c)) {
            Some(CursorImage::Bitmap(bc)) => {
                let buffer =
                    match create_buffer(&shm, &qh, bc.width, bc.height, wl_shm::Format::Argb8888) {
                        Ok(b) => b,
                        Err(e) => {
                            log::error!("Wayland: failed to create cursor buffer: {}", e);
                            return;
                        }
                    };
                if let Err(e) = buffer.write_pixels(&bc.argb()) {
                    log::error!("Wayland: failed to write cursor buffer: {}", e);
                    return;
                }
                surface.attach(Some(&buffer.buffer), 0, 0);
                surface.damage(0, 0, bc.width, bc.height);
                surface.commit();
                pointer.set_cursor(self.pointer_serial, Some(&surface), bc.x_hot, bc.y_hot);
                log::debug!(
                    "Wayland: cursor surface attached: {}x{} bitmap, hotspot ({}, {})",
                    bc.width,
                    bc.height,
                    bc.x_hot,
                    bc.y_hot
                );
                // The previous buffer is no longer attached and can go.
                self.cursor_buffer = Some(buffer);
                self.current_cursor = Some(key);
                return;
            }
            Some(CursorImage::Named(name)) => *name,
            None => "left_ptr",
        };
        if self.cursor_theme.is_none() && !self.cursor_theme_failed {
            let Some(conn) = self.conn.clone() else {
                return;
            };
            let size = std::env::var("XCURSOR_SIZE")
                .ok()
                .and_then(|s| s.parse().ok())
                .unwrap_or(24);
            match CursorTheme::load(&conn, shm, size) {
                Ok(theme) => self.cursor_theme = Some(theme),
                Err(e) => {
                    log::warn!("Wayland: failed to load cursor theme: {}", e);
                    self.cursor_theme_failed = true;
                }
            }
        }
        let Some(theme) = self.cursor_theme.as_mut() else {
            return;
        };
        let css = css_cursor_name(name).unwrap_or("default");
        let Some(found) = [name, css, "left_ptr", "default"]
            .into_iter()
            .find(|n| theme.get_cursor(n).is_some())
        else {
            log::warn!("Wayland: cursor theme has no '{}' cursor", name);
            return;
        };
        let Some(image) = theme.get_cursor(found) else {
            return;
        };
        let image = &image[0];
        let (hx, hy) = image.hotspot();
        let (w, h) = image.dimensions();
        surface.attach(Some(image), 0, 0);
        surface.damage(0, 0, w as i32, h as i32);
        surface.commit();
        pointer.set_cursor(self.pointer_serial, Some(&surface), hx as i32, hy as i32);
        log::debug!(
            "Wayland: cursor surface attached: theme cursor '{}' ({}x{})",
            found,
            w,
            h
        );
        self.cursor_buffer = None;
        self.current_cursor = Some(key);
    }

    // ---- Presentation ----

    /// Composite a top-level window and its mapped children into XRGB pixels,
    /// or premultiplied ARGB pixels (transparent outside the shape) when
    /// the top-level has a bounding or clip shape (the bool is then true).
    fn compose(&self, id: usize) -> Option<(i32, i32, Vec<u32>, bool)> {
        let win = self.windows.get(&id)?;
        let w = win.canvas.width();
        let h = win.canvas.height();
        let mut out: Vec<u32> = win.canvas.data().iter().map(|p| p & 0xff_ffff).collect();
        for &c in &win.children {
            self.compose_child(c, 0, 0, (0, 0, w, h), &mut out, w);
        }
        let shaped = win.shapes.masks_drawing();
        if shaped {
            for y in 0..h {
                let visible = win.shapes.visible_row(y, 0, w);
                let row = &mut out[(y * w) as usize..((y + 1) * w) as usize];
                for (p, v) in row.iter_mut().zip(visible) {
                    *p = if v { *p | 0xff00_0000 } else { 0 };
                }
            }
        }
        Some((w, h, out, shaped))
    }

    /// Composite a child window (and its children), masked by its shapes
    fn compose_child(
        &self,
        id: usize,
        ox: i32,
        oy: i32,
        clip: (i32, i32, i32, i32),
        out: &mut [u32],
        stride: i32,
    ) {
        let Some(win) = self.windows.get(&id) else {
            return;
        };
        if !win.mapped || win.input_only || !win.shapes.masks_drawing() {
            return self.compose_child_unshaped(id, ox, oy, clip, out, stride);
        }
        let (ax, ay) = (ox + win.x + win.border_width, oy + win.y + win.border_width);
        let (cw, ch, bw) = (win.canvas.width(), win.canvas.height(), win.border_width);
        let rows = out.len() as i32 / stride.max(1);
        let area = (
            clip.0.max(ax - bw).max(0),
            clip.1.max(ay - bw).max(0),
            clip.2.min(ax + cw + bw).min(stride),
            clip.3.min(ay + ch + bw).min(rows),
        );
        if area.0 >= area.2 || area.1 >= area.3 {
            return;
        }
        let mut saved = Vec::with_capacity(((area.2 - area.0) * (area.3 - area.1)) as usize);
        for y in area.1..area.3 {
            let row = (y * stride) as usize;
            saved.extend_from_slice(&out[row + area.0 as usize..row + area.2 as usize]);
        }
        self.compose_child_unshaped(id, ox, oy, clip, out, stride);
        // The interior outside the clip shape shows the border
        let border = |x: i32, y: i32| match &win.border_tile {
            Some(t) => {
                t.get_pixel(
                    (x - ax).rem_euclid(t.width()),
                    (y - ay).rem_euclid(t.height()),
                )
                .unwrap_or(0)
                    & 0xff_ffff
            }
            None => win.border_pixel.unwrap_or(0) & 0xff_ffff,
        };
        mask_composited_child(
            out,
            stride,
            area,
            &saved,
            (ax, ay, cw, ch),
            &win.shapes,
            border,
        );
    }

    fn compose_child_unshaped(
        &self,
        id: usize,
        ox: i32,
        oy: i32,
        clip: (i32, i32, i32, i32),
        out: &mut [u32],
        stride: i32,
    ) {
        let Some(win) = self.windows.get(&id) else {
            return;
        };
        if !win.mapped || win.input_only {
            return;
        }
        let ax = ox + win.x + win.border_width;
        let ay = oy + win.y + win.border_width;
        let cw = win.canvas.width();
        let ch = win.canvas.height();
        // X11 borders surround the window, outside its width and height
        if win.border_width > 0 {
            let bw = win.border_width;
            let outer = (ax - bw, ay - bw, cw + 2 * bw, ch + 2 * bw);
            match &win.border_tile {
                Some(tile) => draw_frame_tiled(out, stride, clip, outer, bw, tile),
                None => draw_frame(
                    out,
                    stride,
                    clip,
                    outer,
                    bw,
                    win.border_pixel.unwrap_or(0) & 0xff_ffff,
                ),
            }
        }
        let x0 = clip.0.max(ax);
        let y0 = clip.1.max(ay);
        let x1 = clip.2.min(ax + cw);
        let y1 = clip.3.min(ay + ch);
        if x0 >= x1 || y0 >= y1 {
            return;
        }
        let data = win.canvas.data();
        let check_alpha = win.canvas.depth() == 24;
        for y in y0..y1 {
            let src_row = ((y - ay) * cw) as usize;
            let dst_row = (y * stride) as usize;
            for x in x0..x1 {
                let p = data[src_row + (x - ax) as usize];
                if !check_alpha || p & 0xff00_0000 != 0 {
                    out[dst_row + x as usize] = p & 0xff_ffff;
                }
            }
        }
        for &c in &win.children {
            self.compose_child(c, ax, ay, (x0, y0, x1, y1), out, stride);
        }
    }

    /// Present all dirty top-levels that are ready for a new frame.
    fn present(&mut self) {
        if self.dirty.is_empty() {
            return;
        }
        let dirty: Vec<usize> = self.dirty.iter().copied().collect();
        for id in dirty {
            match self.windows.get(&id) {
                Some(w) if w.mapped && w.shell.is_some() => {}
                _ => {
                    // Not visible: it will be redrawn when mapped.
                    self.dirty.remove(&id);
                    continue;
                }
            }
            if self.present_one(id) {
                self.dirty.remove(&id);
            }
        }
    }

    /// Returns true if the window was presented (or cannot be presented).
    fn present_one(&mut self, id: usize) -> bool {
        let (Some(qh), Some(shm)) = (self.qh.clone(), self.shm.clone()) else {
            return true;
        };
        {
            let Some(tl) = self.windows.get(&id).and_then(|w| w.shell.as_ref()) else {
                return true;
            };
            if !tl.configured {
                return false;
            }
            if let Some(t) = tl.frame_pending {
                if t.elapsed() < FRAME_TIMEOUT {
                    return false;
                }
            }
        }
        let Some((w, h, pixels, shaped)) = self.compose(id) else {
            return true;
        };
        let format = if shaped {
            wl_shm::Format::Argb8888
        } else {
            wl_shm::Format::Xrgb8888
        };
        let compositor_version = self.compositor_version;
        let Some(tl) = self.windows.get_mut(&id).and_then(|w| w.shell.as_mut()) else {
            return true;
        };
        tl.buffers
            .retain(|b| b.width == w && b.height == h && b.format == format);
        let idx = match tl
            .buffers
            .iter()
            .position(|b| !b.busy.load(Ordering::Acquire))
        {
            Some(i) => i,
            None if tl.buffers.len() < MAX_BUFFERS => {
                match create_buffer(&shm, &qh, w, h, format) {
                    Ok(b) => {
                        tl.buffers.push(b);
                        tl.buffers.len() - 1
                    }
                    Err(e) => {
                        log::error!("Wayland: failed to create shm buffer: {}", e);
                        return true;
                    }
                }
            }
            None => return false, // all buffers in use; retry later
        };
        let buf = &tl.buffers[idx];
        if let Err(e) = buf.write_pixels(&pixels) {
            log::error!("Wayland: failed to write shm buffer: {}", e);
            return true;
        }
        buf.busy.store(true, Ordering::Release);
        tl.surface.attach(Some(&buf.buffer), 0, 0);
        if compositor_version >= 4 {
            tl.surface.damage_buffer(0, 0, w, h);
        } else {
            tl.surface.damage(0, 0, w, h);
        }
        tl.surface.frame(&qh, id);
        tl.frame_pending = Some(Instant::now());
        tl.surface.commit();
        true
    }

    // ---- Window management helpers ----

    fn create_toplevel(&mut self, id: usize) -> BackendResult<()> {
        let (Some(compositor), Some(wm_base), Some(qh)) = (
            self.compositor.clone(),
            self.wm_base.clone(),
            self.qh.clone(),
        ) else {
            return Err("Wayland backend not initialized".into());
        };
        let win = self.windows.get_mut(&id).ok_or("Window not found")?;
        if win.shell.is_some() {
            return Ok(());
        }
        let surface = compositor.create_surface(&qh, id);
        let xdg_surface = wm_base.get_xdg_surface(&surface, &qh, id);
        let xdg_toplevel = xdg_surface.get_toplevel(&qh, id);
        xdg_toplevel.set_app_id("x11anywhere".to_string());
        if !win.title.is_empty() {
            xdg_toplevel.set_title(win.title.clone());
        }
        // Ask for a compositor-drawn frame (title bar) where offered; X
        // clients draw no decorations of their own
        let decoration = self.decoration_manager.as_ref().map(|m| {
            let d = m.get_toplevel_decoration(&xdg_toplevel, &qh, ());
            d.set_mode(zxdg_toplevel_decoration_v1::Mode::ServerSide);
            d
        });
        surface.commit();
        win.shell = Some(ShellSurface {
            surface,
            xdg_surface,
            role: ShellRole::Toplevel(xdg_toplevel),
            configured: false,
            pending_size: None,
            frame_pending: None,
            buffers: Vec::new(),
            decoration,
        });
        Ok(())
    }

    /// Shell surface a new popup should be attached to: the surface under
    /// the pointer, else the keyboard focus, else the last mapped toplevel.
    fn popup_parent_for(&self, id: usize) -> Option<usize> {
        [self.pointer_toplevel, self.kbd_focus, self.active_toplevel]
            .into_iter()
            .flatten()
            .find(|&c| c != id && self.windows.get(&c).is_some_and(|w| w.shell.is_some()))
    }

    /// Popup placement relative to the parent surface:
    /// `(x, y, anchor_x, anchor_y)` where the anchor point is clamped inside
    /// the parent and the remainder is applied as positioner offset.
    fn popup_position(&self, id: usize, parent: usize) -> Option<(i32, i32, i32, i32)> {
        let w = self.windows.get(&id)?;
        let p = self.windows.get(&parent)?;
        // Both are top-level X windows: their x/y are root coordinates.
        let x = (w.x + w.border_width) - (p.x + p.border_width);
        let y = (w.y + w.border_width) - (p.y + p.border_width);
        let ax = x.clamp(0, p.canvas.width() - 1);
        let ay = y.clamp(0, p.canvas.height() - 1);
        Some((x, y, ax, ay))
    }

    /// Map an override-redirect top-level window as an xdg_popup of `parent`.
    fn create_popup(&mut self, id: usize, parent: usize) -> BackendResult<()> {
        let (Some(compositor), Some(wm_base), Some(qh)) = (
            self.compositor.clone(),
            self.wm_base.clone(),
            self.qh.clone(),
        ) else {
            return Err("Wayland backend not initialized".into());
        };
        let (x, y, ax, ay) = self
            .popup_position(id, parent)
            .ok_or("Popup window or parent not found")?;
        let parent_xdg = self
            .windows
            .get(&parent)
            .and_then(|p| p.shell.as_ref())
            .map(|s| s.xdg_surface.clone())
            .ok_or("Popup parent has no surface")?;
        let win = self.windows.get_mut(&id).ok_or("Window not found")?;
        if win.shell.is_some() {
            return Ok(());
        }
        let positioner = wm_base.create_positioner(&qh, ());
        positioner.set_size(win.canvas.width(), win.canvas.height());
        positioner.set_anchor_rect(ax, ay, 1, 1);
        positioner.set_anchor(xdg_positioner::Anchor::TopLeft);
        positioner.set_gravity(xdg_positioner::Gravity::BottomRight);
        positioner.set_offset(x - ax, y - ay);
        positioner.set_constraint_adjustment(
            xdg_positioner::ConstraintAdjustment::SlideX
                | xdg_positioner::ConstraintAdjustment::SlideY,
        );
        let surface = compositor.create_surface(&qh, id);
        let xdg_surface = wm_base.get_xdg_surface(&surface, &qh, id);
        let popup = xdg_surface.get_popup(Some(&parent_xdg), &positioner, &qh, id);
        positioner.destroy();
        surface.commit();
        win.shell = Some(ShellSurface {
            surface,
            xdg_surface,
            role: ShellRole::Popup { popup, parent },
            configured: false,
            pending_size: None,
            frame_pending: None,
            buffers: Vec::new(),
            decoration: None,
        });
        Ok(())
    }

    /// Give a mapped top-level window its shell surface: an xdg_popup for
    /// override-redirect windows (when there is a surface to attach it
    /// to), an xdg_toplevel otherwise.
    fn create_shell(&mut self, id: usize) -> BackendResult<()> {
        let override_redirect = self.windows.get(&id).is_some_and(|w| w.override_redirect);
        if override_redirect {
            if let Some(parent) = self.popup_parent_for(id) {
                return self.create_popup(id, parent);
            }
        }
        self.create_toplevel(id)?;
        self.active_toplevel = Some(id);
        Ok(())
    }

    /// Destroy the shell surface of a window, and first (topmost first)
    /// those of the popups attached to it.
    fn drop_shell(&mut self, id: usize) {
        if self.warp.as_ref().is_some_and(|w| w.surface == id) {
            self.cancel_warp();
        }
        let popups: Vec<usize> = self
            .windows
            .iter()
            .filter(|(_, w)| w.shell.as_ref().and_then(|s| s.popup_parent()) == Some(id))
            .map(|(&k, _)| k)
            .collect();
        for p in popups {
            self.drop_shell(p);
        }
        if let Some(w) = self.windows.get_mut(&id) {
            w.shell = None;
        }
        if self.active_toplevel == Some(id) {
            self.active_toplevel = None;
        }
    }

    /// Set the input region of a top-level's surface from its bounding and
    /// input shapes (None: the whole surface)
    fn apply_input_region(&mut self, id: usize) {
        let Some(win) = self.windows.get(&id) else {
            return;
        };
        let Some(shell) = win.shell.as_ref() else {
            return;
        };
        let rects = |r: &Option<super::softraster::ShapeRects>| {
            r.as_ref().map(|r| {
                r.iter()
                    .map(|&(x, y, w, h)| super::region::Rect::new(x, y, w, h))
                    .collect::<Vec<_>>()
            })
        };
        let region = match (rects(&win.shapes.bounding), rects(&win.shapes.input)) {
            (None, None) => None,
            (Some(a), None) | (None, Some(a)) => Some(a),
            (Some(a), Some(b)) => Some(super::region::intersect_regions(&a, &b)),
        };
        match (region, self.compositor.as_ref(), self.qh.as_ref()) {
            (None, _, _) => shell.surface.set_input_region(None),
            (Some(rects), Some(compositor), Some(qh)) => {
                let region = compositor.create_region(qh, ());
                for r in rects {
                    region.add(r.x, r.y, r.w, r.h);
                }
                shell.surface.set_input_region(Some(&region));
                region.destroy();
            }
            _ => {}
        }
        // Applied with the next commit
        self.dirty.insert(id);
    }

    /// Forget input state referring to windows in the subtree of `id`.
    fn forget_input_subtree(&mut self, id: usize) {
        let in_subtree =
            |s: &Self, w: Option<usize>| w.is_some_and(|w| s.is_ancestor_or_self(id, w));
        if in_subtree(self, self.pointer_win) {
            self.pointer_win = None;
        }
        if in_subtree(self, self.grab_win) {
            self.grab_win = None;
            self.buttons = 0;
        }
        if in_subtree(self, self.pointer_toplevel) {
            self.pointer_toplevel = None;
            self.current_cursor = None;
        }
        if in_subtree(self, self.kbd_focus) {
            self.kbd_focus = None;
        }
        if self
            .repeat
            .as_ref()
            .is_some_and(|r| self.is_ancestor_or_self(id, r.window))
        {
            self.repeat = None;
        }
    }

    fn restack(&mut self, id: usize, top: bool) {
        let Some(parent) = self.windows.get(&id).and_then(|w| w.parent) else {
            return;
        };
        if let Some(p) = self.windows.get_mut(&parent) {
            p.children.retain(|&c| c != id);
            if top {
                p.children.push(id);
            } else {
                p.children.insert(0, id);
            }
        }
        self.mark_dirty(id);
    }

    /// Mutable canvas of a drawable; marks windows dirty.
    fn canvas_mut(&mut self, drawable: BackendDrawable) -> BackendResult<&mut Canvas> {
        match drawable {
            BackendDrawable::Window(w) => {
                if !self.windows.contains_key(&w.0) {
                    return Err(format!("Window {} not found", w.0).into());
                }
                self.mark_dirty(w.0);
                Ok(&mut self.windows.get_mut(&w.0).unwrap().canvas)
            }
            BackendDrawable::Pixmap(p) => self
                .pixmaps
                .get_mut(&p)
                .ok_or_else(|| format!("Pixmap {} not found", p).into()),
        }
    }

    fn canvas(&self, drawable: BackendDrawable) -> BackendResult<&Canvas> {
        match drawable {
            BackendDrawable::Window(w) => self
                .windows
                .get(&w.0)
                .map(|w| &w.canvas)
                .ok_or_else(|| format!("Window {} not found", w.0).into()),
            BackendDrawable::Pixmap(p) => self
                .pixmaps
                .get(&p)
                .ok_or_else(|| format!("Pixmap {} not found", p).into()),
        }
    }

    /// Run `f` on the canvas of `drawable` together with the GC resolved for
    /// the rasterizer (tile, stipple and clip-mask pixmaps looked up).
    /// Windows are marked dirty.
    fn render<R>(
        &mut self,
        drawable: BackendDrawable,
        gc: &BackendGC,
        f: impl FnOnce(&mut Canvas, &RasterGc) -> R,
    ) -> BackendResult<R> {
        match drawable {
            BackendDrawable::Window(w) => {
                if !self.windows.contains_key(&w.0) {
                    return Err(format!("Window {} not found", w.0).into());
                }
                self.mark_dirty(w.0);
                let pixmaps = &self.pixmaps;
                let canvas = &mut self.windows.get_mut(&w.0).unwrap().canvas;
                let rgc = raster_gc(gc, |id| pixmaps.get(&id));
                Ok(f(canvas, &rgc))
            }
            BackendDrawable::Pixmap(p) => {
                let mut canvas = self
                    .pixmaps
                    .remove(&p)
                    .ok_or_else(|| format!("Pixmap {} not found", p))?;
                // The GC may use the destination itself as tile/stipple/clip.
                let copy = [gc.tile, gc.stipple, gc.clip_mask]
                    .contains(&Some(p))
                    .then(|| canvas.clone());
                let result = {
                    let pixmaps = &self.pixmaps;
                    let rgc = raster_gc(gc, |id| {
                        if id == p {
                            copy.as_ref()
                        } else {
                            pixmaps.get(&id)
                        }
                    });
                    f(&mut canvas, &rgc)
                };
                self.pixmaps.insert(p, canvas);
                Ok(result)
            }
        }
    }
}

/// Resolve a [`BackendGC`] for the rasterizer; `lookup` maps backend pixmap
/// handles to canvases.
fn raster_gc<'a>(gc: &BackendGC, lookup: impl Fn(usize) -> Option<&'a Canvas>) -> RasterGc<'a> {
    let clip = if let Some(rects) = gc.clip_rectangles_absolute() {
        Clip::Rects(
            rects
                .iter()
                .map(|r| (r.x as i32, r.y as i32, r.width as i32, r.height as i32))
                .collect(),
        )
    } else if let Some(mask) = gc.clip_mask.and_then(&lookup) {
        Clip::Mask {
            mask,
            x: gc.clip_x_origin as i32,
            y: gc.clip_y_origin as i32,
        }
    } else {
        Clip::None
    };
    RasterGc {
        function: gc.function,
        plane_mask: gc.plane_mask,
        foreground: gc.foreground,
        background: gc.background,
        fill_style: gc.fill_style,
        tile: gc.tile.and_then(&lookup),
        stipple: gc.stipple.and_then(&lookup),
        ts_origin: (gc.ts_x_origin as i32, gc.ts_y_origin as i32),
        clip,
    }
}

/// Decode PutImage data and write it to `canvas` (honouring the GC's
/// function, plane mask and clip).
#[allow(clippy::too_many_arguments)]
fn put_image_data(
    canvas: &mut Canvas,
    gc: &RasterGc,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    depth: u8,
    format: u8,
    data: &[u8],
) -> BackendResult<()> {
    match (format, depth) {
        // XYBitmap: 1 bits use the foreground, 0 bits the background
        (0, _) => {
            canvas.put_bitmap_gc(x, y, w, h, data, 32, gc.foreground, Some(gc.background), gc)
        }
        // Single-plane images carry pixel values directly
        (1, 1) | (2, 1) => canvas.put_bitmap_gc(x, y, w, h, data, 32, 1, Some(0), gc),
        // XYPixmap: one bitmap plane per bit, most significant first
        (1, d) => {
            let stride = (w as usize).div_ceil(32) * 4;
            let plane_size = stride * h as usize;
            let mut pixels = vec![0u32; (w * h) as usize];
            for plane in 0..d as usize {
                let bit = d as usize - 1 - plane;
                let base = plane * plane_size;
                for row in 0..h as usize {
                    for col in 0..w as usize {
                        let idx = base + row * stride + col / 8;
                        if data.get(idx).is_some_and(|b| b & (1 << (col % 8)) != 0) {
                            pixels[row * w as usize + col] |= 1 << bit;
                        }
                    }
                }
            }
            canvas.write_region_gc(x, y, w, h, &pixels, gc);
        }
        // ZPixmap
        (2, d) => {
            let bpp = match d {
                2..=8 => 1,
                9..=16 => 2,
                _ => 4,
            };
            let stride = (w as usize * bpp).div_ceil(4) * 4;
            let mut pixels = Vec::with_capacity((w * h) as usize);
            for row in 0..h as usize {
                for col in 0..w as usize {
                    let off = row * stride + col * bpp;
                    let p = match data.get(off..off + bpp) {
                        Some(b) => b
                            .iter()
                            .rev()
                            .fold(0u32, |acc, &byte| (acc << 8) | byte as u32),
                        None => 0,
                    };
                    pixels.push(p);
                }
            }
            canvas.write_region_gc(x, y, w, h, &pixels, gc);
        }
        _ => return Err(format!("Unknown image format: {}", format).into()),
    }
    Ok(())
}

/// Line attributes of a GC.
fn pen(gc: &BackendGC) -> Pen {
    Pen {
        width: gc.line_width,
        cap: gc.cap_style,
        join: gc.join_style,
        style: gc.line_style,
        dashes: gc.dashes.clone(),
        dash_offset: gc.dash_offset,
    }
}

/// Physical screen size: the output's, unless it is missing or implausible
/// (virtual outputs such as Weston's headless one report 1 mm per pixel),
/// then 96 DPI.
fn screen_mm(w: i32, h: i32, reported: Option<(i32, i32)>) -> (i32, i32) {
    let plausible = |px: i32, mm: i32| {
        // 50..=600 DPI
        mm > 0 && px * 254 >= mm * 500 && px * 254 <= mm * 6000
    };
    match reported {
        Some((mw, mh)) if plausible(w, mw) && plausible(h, mh) => (mw, mh),
        _ => (w * 254 / 960, h * 254 / 960),
    }
}

fn clamp_i16(v: i32) -> i16 {
    v.clamp(i16::MIN as i32, i16::MAX as i32) as i16
}

/// Create an anonymous shm file (unlinked right after creation).
fn create_shm_file(size: u64) -> std::io::Result<File> {
    let dir = std::env::var_os("XDG_RUNTIME_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    loop {
        let n = SHM_COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = dir.join(format!("x11anywhere-wl-{}-{}", std::process::id(), n));
        match std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
        {
            Ok(file) => {
                let _ = std::fs::remove_file(&path);
                file.set_len(size)?;
                return Ok(file);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && n < 1_000_000 => continue,
            Err(e) => return Err(e),
        }
    }
}

fn create_buffer(
    shm: &wl_shm::WlShm,
    qh: &QueueHandle<WlState>,
    width: i32,
    height: i32,
    format: wl_shm::Format,
) -> std::io::Result<ShmBuffer> {
    let stride = width * 4;
    let size = stride * height;
    let file = create_shm_file(size as u64)?;
    let pool = shm.create_pool(file.as_fd(), size, qh, ());
    let busy = StdArc::new(AtomicBool::new(false));
    let buffer = pool.create_buffer(0, width, height, stride, format, qh, busy.clone());
    Ok(ShmBuffer {
        file,
        pool,
        buffer,
        width,
        height,
        format,
        busy,
    })
}

/// X cursor font name for a standard cursor (as found in Xcursor themes).
fn cursor_name(shape: StandardCursor) -> &'static str {
    use StandardCursor::*;
    match shape {
        XCursor => "X_cursor",
        Arrow => "arrow",
        BasedArrowDown => "based_arrow_down",
        BasedArrowUp => "based_arrow_up",
        Boat => "boat",
        Bogosity => "bogosity",
        BottomLeftCorner => "bottom_left_corner",
        BottomRightCorner => "bottom_right_corner",
        BottomSide => "bottom_side",
        BottomTee => "bottom_tee",
        BoxSpiral => "box_spiral",
        CenterPtr => "center_ptr",
        Circle => "circle",
        Clock => "clock",
        CoffeeMug => "coffee_mug",
        Cross => "cross",
        CrossReverse => "cross_reverse",
        Crosshair => "crosshair",
        DiamondCross => "diamond_cross",
        Dot => "dot",
        Dotbox => "dotbox",
        DoubleArrow => "double_arrow",
        DraftLarge => "draft_large",
        DraftSmall => "draft_small",
        DrapedBox => "draped_box",
        Exchange => "exchange",
        Fleur => "fleur",
        Gobbler => "gobbler",
        Gumby => "gumby",
        Hand1 => "hand1",
        Hand2 => "hand2",
        Heart => "heart",
        Icon => "icon",
        IronCross => "iron_cross",
        LeftPtr => "left_ptr",
        LeftSide => "left_side",
        LeftTee => "left_tee",
        Leftbutton => "leftbutton",
        LlAngle => "ll_angle",
        LrAngle => "lr_angle",
        Man => "man",
        Middlebutton => "middlebutton",
        Mouse => "mouse",
        Pencil => "pencil",
        Pirate => "pirate",
        Plus => "plus",
        QuestionArrow => "question_arrow",
        RightPtr => "right_ptr",
        RightSide => "right_side",
        RightTee => "right_tee",
        Rightbutton => "rightbutton",
        RtlLogo => "rtl_logo",
        Sailboat => "sailboat",
        SbDownArrow => "sb_down_arrow",
        SbHDoubleArrow => "sb_h_double_arrow",
        SbLeftArrow => "sb_left_arrow",
        SbRightArrow => "sb_right_arrow",
        SbUpArrow => "sb_up_arrow",
        SbVDoubleArrow => "sb_v_double_arrow",
        Shuttle => "shuttle",
        Sizing => "sizing",
        Spider => "spider",
        Spraycan => "spraycan",
        Star => "star",
        Target => "target",
        Tcross => "tcross",
        TopLeftArrow => "top_left_arrow",
        TopLeftCorner => "top_left_corner",
        TopRightCorner => "top_right_corner",
        TopSide => "top_side",
        TopTee => "top_tee",
        Trek => "trek",
        UlAngle => "ul_angle",
        Umbrella => "umbrella",
        UrAngle => "ur_angle",
        Watch => "watch",
        Xterm => "xterm",
    }
}

/// CSS cursor name (the freedesktop cursor spec) for an X cursor font name,
/// for themes that only ship those (recent Adwaita)
fn css_cursor_name(x_name: &str) -> Option<&'static str> {
    Some(match x_name {
        "hand1" | "hand2" => "pointer",
        "xterm" => "text",
        "watch" => "wait",
        "question_arrow" => "help",
        "fleur" => "move",
        "crosshair" | "tcross" | "cross" => "crosshair",
        "sb_h_double_arrow" => "ew-resize",
        "sb_v_double_arrow" => "ns-resize",
        "top_left_corner" => "nw-resize",
        "top_right_corner" => "ne-resize",
        "bottom_left_corner" => "sw-resize",
        "bottom_right_corner" => "se-resize",
        "top_side" => "n-resize",
        "bottom_side" => "s-resize",
        "left_side" => "w-resize",
        "right_side" => "e-resize",
        "plus" => "cell",
        "X_cursor" | "pirate" => "not-allowed",
        _ => return None,
    })
}

/// Map a Linux evdev button code to an X11 button number.
fn x_button(code: u32) -> Option<u8> {
    match code {
        0x110 => Some(1), // BTN_LEFT
        0x112 => Some(2), // BTN_MIDDLE
        0x111 => Some(3), // BTN_RIGHT
        0x113 => Some(8), // BTN_SIDE
        0x114 => Some(9), // BTN_EXTRA
        0x115 => Some(9), // BTN_FORWARD
        0x116 => Some(8), // BTN_BACK
        _ => None,
    }
}

/// Whether an evdev key should auto-repeat (modifiers and locks do not).
fn key_repeats(key: u32) -> bool {
    !matches!(
        key,
        29 | 42 | 54 | 56 | 58 | 69 | 70 | 97 | 100 | 125 | 126 | 127
    )
}

// ---- Wayland event dispatch ----

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for WlState {
    fn event(
        _: &mut Self,
        _: &wl_registry::WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        // Dynamic global changes are ignored.
    }
}

delegate_noop!(WlState: wl_compositor::WlCompositor);
delegate_noop!(WlState: wl_region::WlRegion);
delegate_noop!(WlState: wl_shm_pool::WlShmPool);
delegate_noop!(WlState: ignore wl_shm::WlShm);

impl Dispatch<wl_buffer::WlBuffer, StdArc<AtomicBool>> for WlState {
    fn event(
        _: &mut Self,
        _: &wl_buffer::WlBuffer,
        event: wl_buffer::Event,
        busy: &StdArc<AtomicBool>,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_buffer::Event::Release = event {
            busy.store(false, Ordering::Release);
        }
    }
}

impl Dispatch<wl_surface::WlSurface, usize> for WlState {
    fn event(
        _: &mut Self,
        _: &wl_surface::WlSurface,
        _: wl_surface::Event,
        _: &usize,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        // Output enter/leave and preferred scale are ignored.
    }
}

impl Dispatch<wl_callback::WlCallback, usize> for WlState {
    fn event(
        state: &mut Self,
        _: &wl_callback::WlCallback,
        event: wl_callback::Event,
        id: &usize,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_callback::Event::Done { .. } = event {
            if let Some(tl) = state.windows.get_mut(id).and_then(|w| w.shell.as_mut()) {
                tl.frame_pending = None;
            }
        }
    }
}

impl Dispatch<xdg_wm_base::XdgWmBase, ()> for WlState {
    fn event(
        _: &mut Self,
        wm_base: &xdg_wm_base::XdgWmBase,
        event: xdg_wm_base::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_wm_base::Event::Ping { serial } = event {
            wm_base.pong(serial);
        }
    }
}

impl Dispatch<xdg_surface::XdgSurface, usize> for WlState {
    fn event(
        state: &mut Self,
        xdg_surface: &xdg_surface::XdgSurface,
        event: xdg_surface::Event,
        id: &usize,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let xdg_surface::Event::Configure { serial } = event else {
            return;
        };
        xdg_surface.ack_configure(serial);
        let id = *id;
        let Some(win) = state.windows.get_mut(&id) else {
            return;
        };
        let Some(tl) = win.shell.as_mut() else {
            return;
        };
        if tl.xdg_surface != *xdg_surface {
            return;
        }
        tl.configured = true;
        if let Some((w, h)) = tl.pending_size.take() {
            let (cw, ch) = (win.canvas.width(), win.canvas.height());
            if w > 0 && h > 0 && (w, h) != (cw, ch) {
                let w = w.min(u16::MAX as i32) as u16;
                let h = h.min(u16::MAX as i32) as u16;
                let (x, y) = (clamp_i16(win.x), clamp_i16(win.y));
                state.resize_canvas(id, w, h);
                let window = BackendWindow(id);
                state.events.push_back(BackendEvent::Configure {
                    window,
                    x,
                    y,
                    width: w,
                    height: h,
                });
                state.events.push_back(BackendEvent::Expose {
                    window,
                    x: 0,
                    y: 0,
                    width: w,
                    height: h,
                });
            }
        }
        state.dirty.insert(id);
    }
}

impl Dispatch<xdg_toplevel::XdgToplevel, usize> for WlState {
    fn event(
        state: &mut Self,
        _: &xdg_toplevel::XdgToplevel,
        event: xdg_toplevel::Event,
        id: &usize,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            xdg_toplevel::Event::Configure { width, height, .. } => {
                if let Some(tl) = state.windows.get_mut(id).and_then(|w| w.shell.as_mut()) {
                    tl.pending_size = Some((width, height));
                }
            }
            xdg_toplevel::Event::Close => {
                state.events.push_back(BackendEvent::DestroyNotify {
                    window: BackendWindow(*id),
                });
            }
            _ => {}
        }
    }
}

delegate_noop!(WlState: ignore xdg_positioner::XdgPositioner);
delegate_noop!(WlState: zxdg_decoration_manager_v1::ZxdgDecorationManagerV1);
// The mode the compositor picks needs no action: client-side means no frame
delegate_noop!(WlState: ignore zxdg_toplevel_decoration_v1::ZxdgToplevelDecorationV1);

impl Dispatch<xdg_popup::XdgPopup, usize> for WlState {
    fn event(
        state: &mut Self,
        popup: &xdg_popup::XdgPopup,
        event: xdg_popup::Event,
        id: &usize,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        // The compositor dismissed the popup: the X11 window stays mapped
        // but has no surface until it is mapped again.
        if let xdg_popup::Event::PopupDone = event {
            let ours = state
                .windows
                .get(id)
                .and_then(|w| w.shell.as_ref())
                .is_some_and(
                    |s| matches!(&s.role, ShellRole::Popup { popup: p, .. } if p == popup),
                );
            if ours {
                state.forget_input_subtree(*id);
                state.drop_shell(*id);
            }
        }
    }
}

impl Dispatch<wl_output::WlOutput, ()> for WlState {
    fn event(
        state: &mut Self,
        _: &wl_output::WlOutput,
        event: wl_output::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_output::Event::Geometry {
                physical_width,
                physical_height,
                ..
            } => {
                if state.screen_mm.is_none() && physical_width > 0 && physical_height > 0 {
                    state.screen_mm = Some((physical_width, physical_height));
                }
            }
            wl_output::Event::Mode {
                flags: WEnum::Value(flags),
                width,
                height,
                ..
            } if flags.contains(wl_output::Mode::Current)
                && state.screen_size.is_none()
                && width > 0
                && height > 0 =>
            {
                state.screen_size = Some((width, height));
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_seat::WlSeat, ()> for WlState {
    fn event(
        state: &mut Self,
        seat: &wl_seat::WlSeat,
        event: wl_seat::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_seat::Event::Capabilities {
            capabilities: WEnum::Value(caps),
        } = event
        {
            if caps.contains(wl_seat::Capability::Pointer) {
                if state.pointer.is_none() {
                    let pointer = seat.get_pointer(qh, ());
                    state.relative_pointer = state
                        .relative_manager
                        .as_ref()
                        .map(|m| m.get_relative_pointer(&pointer, qh, ()));
                    state.pointer = Some(pointer);
                }
            } else if let Some(p) = state.pointer.take() {
                if let Some(r) = state.relative_pointer.take() {
                    r.destroy();
                }
                state.cancel_warp();
                if p.version() >= 3 {
                    p.release();
                }
            }
            if caps.contains(wl_seat::Capability::Keyboard) {
                if state.keyboard.is_none() {
                    state.keyboard = Some(seat.get_keyboard(qh, ()));
                }
            } else if let Some(k) = state.keyboard.take() {
                if k.version() >= 3 {
                    k.release();
                }
            }
        }
    }
}

impl Dispatch<wl_pointer::WlPointer, ()> for WlState {
    fn event(
        state: &mut Self,
        _: &wl_pointer::WlPointer,
        event: wl_pointer::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_pointer::Event::Enter {
                serial,
                surface,
                surface_x,
                surface_y,
            } => {
                let Some(&id) = surface.data::<usize>() else {
                    return;
                };
                let is_ours = state
                    .windows
                    .get(&id)
                    .and_then(|w| w.shell.as_ref())
                    .is_some_and(|tl| tl.surface == surface);
                if !is_ours {
                    return;
                }
                state.pointer_serial = serial;
                state.pointer_toplevel = Some(id);
                state.pointer_pos = (surface_x, surface_y);
                state.pointer_win = None;
                state.update_pointer_window();
                state.update_cursor(true);
            }
            wl_pointer::Event::Leave { .. } => {
                if let Some(old) = state.pointer_win.take() {
                    if state.windows.contains_key(&old) {
                        let (x, y) = state.pointer_local(old);
                        state.events.push_back(BackendEvent::LeaveNotify {
                            window: BackendWindow(old),
                            x,
                            y,
                            time: state.last_time,
                        });
                    }
                }
                state.pointer_toplevel = None;
                state.current_cursor = None;
                // The compositor will not send the button releases to us.
                state.buttons = 0;
                state.grab_win = None;
            }
            wl_pointer::Event::Motion {
                time,
                surface_x,
                surface_y,
            } => {
                state.last_time = time;
                state.pointer_pos = (surface_x, surface_y);
                if state.grab_win.is_none() {
                    state.update_pointer_window();
                }
                if let Some(target) = state.pointer_target() {
                    let (x, y) = state.pointer_local(target);
                    state.events.push_back(BackendEvent::MotionNotify {
                        window: BackendWindow(target),
                        state: state.state_mask(),
                        time,
                        x,
                        y,
                    });
                }
            }
            wl_pointer::Event::Button {
                serial,
                time,
                button,
                state: button_state,
            } => {
                state.last_time = time;
                state.pointer_serial = serial;
                let Some(b) = x_button(button) else {
                    return;
                };
                let mask = if b <= 5 { BUTTON1_MASK << (b - 1) } else { 0 };
                let pressed =
                    matches!(button_state, WEnum::Value(wl_pointer::ButtonState::Pressed));
                if pressed {
                    state.emit_button(b, true, time);
                    if state.grab_win.is_none() {
                        state.grab_win = state.pointer_win;
                    }
                    state.buttons |= mask;
                } else {
                    state.emit_button(b, false, time);
                    state.buttons &= !mask;
                    if state.buttons == 0 {
                        state.grab_win = None;
                        state.update_pointer_window();
                    }
                }
            }
            wl_pointer::Event::Axis { time, axis, value } => {
                state.last_time = time;
                let (idx, neg, pos) = match axis {
                    WEnum::Value(wl_pointer::Axis::VerticalScroll) => (0, 4, 5),
                    WEnum::Value(wl_pointer::Axis::HorizontalScroll) => (1, 6, 7),
                    _ => return,
                };
                state.scroll_acc[idx] += value;
                while state.scroll_acc[idx].abs() >= SCROLL_STEP {
                    let button = if state.scroll_acc[idx] > 0.0 {
                        state.scroll_acc[idx] -= SCROLL_STEP;
                        pos
                    } else {
                        state.scroll_acc[idx] += SCROLL_STEP;
                        neg
                    };
                    state.emit_button(button, true, time);
                    state.emit_button(button, false, time);
                }
            }
            _ => {}
        }
    }
}

delegate_noop!(WlState: ignore zwp_pointer_constraints_v1::ZwpPointerConstraintsV1);
delegate_noop!(WlState: ignore zwp_relative_pointer_manager_v1::ZwpRelativePointerManagerV1);

impl Dispatch<zwp_locked_pointer_v1::ZwpLockedPointerV1, ()> for WlState {
    fn event(
        state: &mut Self,
        lock: &zwp_locked_pointer_v1::ZwpLockedPointerV1,
        event: zwp_locked_pointer_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let ours = state.warp.as_ref().is_some_and(|w| &w.lock == lock);
        match event {
            zwp_locked_pointer_v1::Event::Locked if ours => state.finish_warp(),
            zwp_locked_pointer_v1::Event::Unlocked if ours => state.cancel_warp(),
            _ => {}
        }
    }
}

impl Dispatch<zwp_relative_pointer_v1::ZwpRelativePointerV1, ()> for WlState {
    fn event(
        state: &mut Self,
        _: &zwp_relative_pointer_v1::ZwpRelativePointerV1,
        event: zwp_relative_pointer_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let zwp_relative_pointer_v1::Event::RelativeMotion {
            utime_hi,
            utime_lo,
            dx,
            dy,
            dx_unaccel,
            dy_unaccel,
        } = event
        {
            let utime = ((utime_hi as u64) << 32) | utime_lo as u64;
            state.events.push_back(BackendEvent::RawMotion {
                dx,
                dy,
                dx_unaccel,
                dy_unaccel,
                time: (utime / 1000) as u32,
            });
        }
    }
}

impl Dispatch<wl_keyboard::WlKeyboard, ()> for WlState {
    fn event(
        state: &mut Self,
        _: &wl_keyboard::WlKeyboard,
        event: wl_keyboard::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_keyboard::Event::Enter {
                serial, surface, ..
            } => {
                state.clipboard.serial = serial;
                let Some(&id) = surface.data::<usize>() else {
                    return;
                };
                if !state.windows.contains_key(&id) {
                    return;
                }
                state.kbd_focus = Some(id);
                state.events.push_back(BackendEvent::FocusIn {
                    window: BackendWindow(id),
                });
            }
            wl_keyboard::Event::Leave { .. } => {
                state.repeat = None;
                if let Some(id) = state.kbd_focus.take() {
                    if state.windows.contains_key(&id) {
                        state.events.push_back(BackendEvent::FocusOut {
                            window: BackendWindow(id),
                        });
                    }
                }
            }
            wl_keyboard::Event::Key {
                serial,
                time,
                key,
                state: key_state,
            } => {
                state.clipboard.serial = serial;
                state.last_time = time;
                let Some(target) = state.key_target() else {
                    return;
                };
                match key_state {
                    WEnum::Value(wl_keyboard::KeyState::Pressed) => {
                        state.emit_key(target, key, true, time);
                        if state.repeat_rate > 0 && key_repeats(key) {
                            let now = Instant::now();
                            state.repeat = Some(KeyRepeat {
                                key,
                                window: target,
                                next: now + Duration::from_millis(state.repeat_delay.max(0) as u64),
                                time,
                                started: now,
                            });
                        }
                    }
                    WEnum::Value(wl_keyboard::KeyState::Released) => {
                        if state.repeat.as_ref().is_some_and(|r| r.key == key) {
                            state.repeat = None;
                        }
                        state.emit_key(target, key, false, time);
                    }
                    _ => {}
                }
            }
            wl_keyboard::Event::Modifiers {
                mods_depressed,
                mods_latched,
                mods_locked,
                group,
                ..
            } => {
                // With the standard xkb keymap the first 8 xkb modifier bits
                // line up with the X11 core modifiers (Shift, Lock, Control,
                // Mod1..Mod5). The effective group (layout) goes to bits
                // 13-14 of the core state, as X.Org reports it.
                state.mods = ((mods_depressed | mods_latched | mods_locked) & 0xff) as u16
                    | ((group.min(3) as u16) << 13);
            }
            wl_keyboard::Event::Keymap {
                format: WEnum::Value(wl_keyboard::KeymapFormat::XkbV1),
                fd,
                size,
            } => {
                let file = File::from(fd);
                let mut buf = vec![0u8; size as usize];
                let mut read = 0;
                // pread: the descriptor may share its offset with other clients
                while read < buf.len() {
                    match file.read_at(&mut buf[read..], read as u64) {
                        Ok(0) => break,
                        Ok(n) => read += n,
                        Err(e) => {
                            log::warn!("Wayland: cannot read the keymap: {}", e);
                            return;
                        }
                    }
                }
                buf.truncate(read);
                let text = String::from_utf8_lossy(&buf);
                let text = text.trim_end_matches('\0');
                match keymap::layout_from_xkb(text) {
                    Some(layout) => {
                        // After startup (the server has read the layout), a
                        // different keymap replaces the X mapping; the same
                        // keymap sent again (e.g. on a keyboard switch) does
                        // nothing
                        if let Some(reported) = state.layout_reported.as_mut() {
                            if *reported != layout {
                                log::info!(
                                    "Wayland: new compositor keymap ({} bytes), \
                                     updating the X keyboard mapping",
                                    read
                                );
                                *reported = layout.clone();
                                state.events.push_back(BackendEvent::KeyboardLayoutChanged {
                                    layout: layout.clone(),
                                });
                            }
                        }
                        state.layout = Some(layout);
                    }
                    None => log::warn!("Wayland: unsupported keymap ({} bytes)", read),
                }
            }
            wl_keyboard::Event::RepeatInfo { rate, delay } => {
                state.repeat_rate = rate;
                state.repeat_delay = delay;
            }
            _ => {}
        }
    }
}

/// Wayland display backend.
pub struct WaylandBackend {
    queue: Option<EventQueue<WlState>>,
    state: WlState,
}

impl WaylandBackend {
    pub fn new() -> Self {
        WaylandBackend {
            queue: None,
            state: WlState::new(),
        }
    }

    /// Read and dispatch pending Wayland events without blocking, generate
    /// key repeats and present pending frames.
    fn pump(&mut self) -> BackendResult<()> {
        let Some(queue) = self.queue.as_mut() else {
            return Err("Wayland backend not initialized".into());
        };
        let _ = queue.flush();
        if let Some(guard) = queue.prepare_read() {
            match guard.read() {
                Ok(_) => {}
                Err(wayland_client::backend::WaylandError::Io(e))
                    if e.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(e) => return Err(format!("Wayland connection error: {}", e).into()),
            }
        }
        queue
            .dispatch_pending(&mut self.state)
            .map_err(|e| format!("Wayland dispatch error: {}", e))?;
        self.state.tick_repeat();
        self.state.expire_warp();
        self.state.present();
        let _ = queue.flush();
        Ok(())
    }

    /// Fill the spans built by `f` with the GC's fill style, clip,
    /// raster function and plane mask.
    fn draw_spans<F: FnOnce(&mut SpanBuf)>(
        &mut self,
        drawable: BackendDrawable,
        gc: &BackendGC,
        f: F,
    ) -> BackendResult<()> {
        self.state.render(drawable, gc, |canvas, rgc| {
            let mut spans = canvas.span_buf();
            f(&mut spans);
            canvas.paint_gc(&mut spans, rgc, false);
        })
    }

    /// Stroke the shape built by `f` with the GC's line attributes
    /// (including dashes).
    fn draw_stroke<F: FnOnce(&mut Stroke, &Pen)>(
        &mut self,
        drawable: BackendDrawable,
        gc: &BackendGC,
        f: F,
    ) -> BackendResult<()> {
        let pen = pen(gc);
        self.state.render(drawable, gc, |canvas, rgc| {
            let mut stroke = Stroke::new(canvas.width(), canvas.height());
            f(&mut stroke, &pen);
            canvas.paint_stroke(&mut stroke, rgc, pen.style);
        })
    }
}

impl Default for WaylandBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl Backend for WaylandBackend {
    fn init(&mut self) -> BackendResult<()> {
        let conn = Connection::connect_to_env()
            .map_err(|e| format!("Failed to connect to Wayland compositor: {}", e))?;
        let (globals, mut queue) = registry_queue_init::<WlState>(&conn)
            .map_err(|e| format!("Failed to get Wayland globals: {}", e))?;
        let qh = queue.handle();

        let compositor: wl_compositor::WlCompositor = globals
            .bind(&qh, 1..=4, ())
            .map_err(|e| format!("wl_compositor not available: {}", e))?;
        let shm: wl_shm::WlShm = globals
            .bind(&qh, 1..=1, ())
            .map_err(|e| format!("wl_shm not available: {}", e))?;
        let wm_base: xdg_wm_base::XdgWmBase = globals
            .bind(&qh, 1..=2, ())
            .map_err(|e| format!("xdg_wm_base not available: {}", e))?;
        let seat: Option<wl_seat::WlSeat> = globals.bind(&qh, 1..=5, ()).ok();
        // Optional: pointer warps and native relative motion (must be bound
        // before the seat reports its pointer, in the roundtrips below)
        self.state.constraints = globals.bind(&qh, 1..=1, ()).ok();
        self.state.relative_manager = globals.bind(&qh, 1..=1, ()).ok();
        self.state.decoration_manager = globals.bind(&qh, 1..=1, ()).ok();
        for global in globals.contents().clone_list() {
            if global.interface == "wl_output" {
                let _: wl_output::WlOutput =
                    globals
                        .registry()
                        .bind(global.name, global.version.min(2), &qh, ());
            }
        }

        self.state.compositor_version = compositor.version();
        self.state.compositor = Some(compositor);
        self.state.shm = Some(shm);
        self.state.wm_base = Some(wm_base);
        self.state.seat = seat;
        clipboard::bind(&globals, &qh, &mut self.state);
        self.state.conn = Some(conn);
        self.state.qh = Some(qh);

        // Receive output modes and seat capabilities.
        for _ in 0..2 {
            queue
                .roundtrip(&mut self.state)
                .map_err(|e| format!("Wayland roundtrip failed: {}", e))?;
        }
        self.queue = Some(queue);
        log::info!(
            "Wayland backend initialized (screen {:?}, pointer: {}, keyboard: {})",
            self.state.screen_size,
            self.state.pointer.is_some(),
            self.state.keyboard.is_some()
        );
        Ok(())
    }

    /// The compositor's keymap (all groups, four levels), when it sent one
    /// during `init`; else the default evdev US layout. Later keymaps are
    /// reported as `BackendEvent::KeyboardLayoutChanged`.
    fn keyboard_layout(&mut self) -> Option<KeyboardLayout> {
        self.state.layout_reported = Some(self.state.layout.clone().unwrap_or_default());
        self.state.layout.clone()
    }

    fn get_screen_info(&self) -> BackendResult<ScreenInfo> {
        let (w, h) = self.state.screen_size.unwrap_or((1920, 1080));
        let (mw, mh) = screen_mm(w, h, self.state.screen_mm);
        Ok(ScreenInfo {
            width: w.clamp(1, u16::MAX as i32) as u16,
            height: h.clamp(1, u16::MAX as i32) as u16,
            width_mm: mw.clamp(1, u16::MAX as i32) as u16,
            height_mm: mh.clamp(1, u16::MAX as i32) as u16,
            root_visual: VisualID::new(VISUAL_ID),
            root_depth: 24,
            white_pixel: 0xffffff,
            black_pixel: 0x000000,
        })
    }

    fn get_visuals(&self) -> BackendResult<Vec<VisualInfo>> {
        Ok(vec![VisualInfo {
            visual_id: VisualID::new(VISUAL_ID),
            class: 4, // TrueColor
            bits_per_rgb: 8,
            colormap_entries: 256,
            red_mask: 0xff0000,
            green_mask: 0x00ff00,
            blue_mask: 0x0000ff,
        }])
    }

    fn create_window(&mut self, params: WindowParams) -> BackendResult<BackendWindow> {
        let id = self.state.alloc_id();
        let parent = params
            .parent
            .map(|p| p.0)
            .filter(|p| self.state.windows.contains_key(p));
        let input_only = params.class == WindowClass::InputOnly;
        let canvas = match params.background_pixel {
            Some(bg) if !input_only => Canvas::filled(params.width, params.height, 24, bg),
            _ => Canvas::new(params.width, params.height, 24),
        };
        self.state.windows.insert(
            id,
            Win {
                parent,
                children: Vec::new(),
                x: params.x as i32,
                y: params.y as i32,
                border_width: params.border_width as i32,
                border_pixel: params.border_pixel,
                border_tile: None,
                canvas,
                background: params
                    .background_pixel
                    .map_or(Background::None, Background::Pixel),
                mapped: false,
                input_only,
                title: String::new(),
                cursor: BackendCursor::NONE,
                override_redirect: params.override_redirect,
                shapes: WindowShapes::default(),
                shell: None,
            },
        );
        if let Some(p) = parent {
            if let Some(pw) = self.state.windows.get_mut(&p) {
                pw.children.push(id);
            }
        }
        Ok(BackendWindow(id))
    }

    fn destroy_window(&mut self, window: BackendWindow) -> BackendResult<()> {
        let id = window.0;
        if !self.state.windows.contains_key(&id) {
            return Ok(());
        }
        self.state.forget_input_subtree(id);
        // Popups attached to this window must go before its surface.
        self.state.drop_shell(id);
        let parent = self.state.windows.get(&id).and_then(|w| w.parent);
        if let Some(p) = parent {
            self.state.mark_dirty(p);
            if let Some(pw) = self.state.windows.get_mut(&p) {
                pw.children.retain(|&c| c != id);
            }
        }
        let mut stack = vec![id];
        while let Some(cur) = stack.pop() {
            if let Some(w) = self.state.windows.remove(&cur) {
                stack.extend(w.children.iter().copied());
                // Dropping `w` destroys its Wayland objects, if any.
            }
            self.state.dirty.remove(&cur);
        }
        self.state.collect_cursors();
        Ok(())
    }

    fn map_window(&mut self, window: BackendWindow) -> BackendResult<()> {
        let id = window.0;
        let win = self.state.windows.get_mut(&id).ok_or("Window not found")?;
        win.mapped = true;
        if win.parent.is_none() {
            self.state.create_shell(id)?;
        }
        self.state.mark_dirty(id);
        self.state.update_pointer_window();
        Ok(())
    }

    fn unmap_window(&mut self, window: BackendWindow) -> BackendResult<()> {
        let id = window.0;
        if !self.state.windows.contains_key(&id) {
            return Ok(());
        }
        self.state.forget_input_subtree(id);
        self.state.drop_shell(id);
        self.state.windows.get_mut(&id).unwrap().mapped = false;
        self.state.mark_dirty(id);
        self.state.update_pointer_window();
        Ok(())
    }

    fn configure_window(
        &mut self,
        window: BackendWindow,
        config: WindowConfig,
    ) -> BackendResult<()> {
        let id = window.0;
        let win = self.state.windows.get_mut(&id).ok_or("Window not found")?;
        let old_geometry = (win.x, win.y, win.canvas.width(), win.canvas.height());
        if let Some(x) = config.x {
            win.x = x as i32;
        }
        if let Some(y) = config.y {
            win.y = y as i32;
        }
        if let Some(bw) = config.border_width {
            win.border_width = bw as i32;
        }
        if config.width.is_some() || config.height.is_some() {
            let w = config.width.unwrap_or(win.canvas.width() as u16);
            let h = config.height.unwrap_or(win.canvas.height() as u16);
            if (w as i32, h as i32) != (win.canvas.width(), win.canvas.height()) {
                self.state.resize_canvas(id, w, h);
            }
        }
        // Popups are placed by the positioner: re-create a moved or resized
        // popup at its new geometry (xdg_popup.reposition needs xdg-shell v3).
        let win = &self.state.windows[&id];
        let new_geometry = (win.x, win.y, win.canvas.width(), win.canvas.height());
        if let Some(parent) = win.shell.as_ref().and_then(|s| s.popup_parent()) {
            if new_geometry != old_geometry {
                self.state.drop_shell(id);
                if self
                    .state
                    .windows
                    .get(&parent)
                    .is_some_and(|p| p.shell.is_some())
                {
                    self.state.create_popup(id, parent)?;
                } else {
                    self.state.create_shell(id)?;
                }
            }
        }
        match config.stack_mode {
            Some(StackMode::Above) | Some(StackMode::TopIf) => self.state.restack(id, true),
            Some(StackMode::Below) | Some(StackMode::BottomIf) => self.state.restack(id, false),
            _ => {}
        }
        self.state.mark_dirty(id);
        self.state.update_pointer_window();
        Ok(())
    }

    fn raise_window(&mut self, window: BackendWindow) -> BackendResult<()> {
        self.state.restack(window.0, true);
        Ok(())
    }

    fn lower_window(&mut self, window: BackendWindow) -> BackendResult<()> {
        self.state.restack(window.0, false);
        Ok(())
    }

    fn set_window_title(&mut self, window: BackendWindow, title: &str) -> BackendResult<()> {
        let win = self
            .state
            .windows
            .get_mut(&window.0)
            .ok_or("Window not found")?;
        win.title = title.to_string();
        if let Some(ShellRole::Toplevel(t)) = win.shell.as_ref().map(|s| &s.role) {
            t.set_title(title.to_string());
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
        let id = window.0;
        let win = self.state.windows.get(&id).ok_or("Window not found")?;
        let (x, y) = (x as i32, y as i32);
        let w = if width == 0 {
            win.canvas.width() - x
        } else {
            width as i32
        };
        let h = if height == 0 {
            win.canvas.height() - y
        } else {
            height as i32
        };
        self.state.paint_background(id, x, y, w, h);
        Ok(())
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
        self.draw_stroke(drawable, gc, |s, pen| {
            s.rect(x as i32, y as i32, width as i32, height as i32, pen)
        })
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
        self.draw_spans(drawable, gc, |s| {
            s.rect(x as i32, y as i32, width as i32, height as i32)
        })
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
        self.draw_stroke(drawable, gc, |s, pen| {
            s.polyline(&[(x1 as i32, y1 as i32), (x2 as i32, y2 as i32)], pen)
        })
    }

    fn draw_lines(
        &mut self,
        drawable: BackendDrawable,
        gc: &BackendGC,
        points: &[Point],
    ) -> BackendResult<()> {
        let pts: Vec<(i32, i32)> = points.iter().map(|p| (p.x as i32, p.y as i32)).collect();
        self.draw_stroke(drawable, gc, |s, pen| s.polyline(&pts, pen))
    }

    fn draw_points(
        &mut self,
        drawable: BackendDrawable,
        gc: &BackendGC,
        points: &[Point],
    ) -> BackendResult<()> {
        // PolyPoint always uses the foreground (fill style does not apply).
        self.state.render(drawable, gc, |canvas, rgc| {
            let rgc = RasterGc {
                fill_style: FillStyle::Solid,
                ..rgc.clone()
            };
            let mut spans = canvas.span_buf();
            for p in points {
                spans.point(p.x as i32, p.y as i32);
            }
            canvas.paint_gc(&mut spans, &rgc, false);
        })
    }

    fn draw_text(
        &mut self,
        drawable: BackendDrawable,
        gc: &BackendGC,
        x: i16,
        y: i16,
        text: &str,
    ) -> BackendResult<()> {
        // ImageText: the cell box in the background, then the glyphs (the
        // server passes a Copy / Solid GC)
        let width = text.chars().count() as i32 * softraster::FONT_ADVANCE;
        let bg_gc = BackendGC {
            foreground: gc.background,
            fill_style: crate::protocol::FillStyle::Solid,
            ..gc.clone()
        };
        let ascent = softraster::FONT_ASCENT as i32;
        let height = ascent + softraster::FONT_DESCENT as i32;
        self.draw_spans(drawable, &bg_gc, |s| {
            s.rect(x as i32, y as i32 - ascent, width, height)
        })?;
        self.draw_spans(drawable, gc, |s| s.text(x as i32, y as i32, text))
    }

    fn draw_poly_text(
        &mut self,
        drawable: BackendDrawable,
        gc: &BackendGC,
        x: i16,
        y: i16,
        text: &str,
    ) -> BackendResult<()> {
        // PolyText: glyphs only, through the GC fill style and function
        self.draw_spans(drawable, gc, |s| s.text(x as i32, y as i32, text))
    }

    /// Every font is drawn with the built-in bitmap font
    fn query_font(&mut self, _font_name: &str) -> BackendResult<Option<FontMetrics>> {
        Ok(Some(softraster::builtin_font_metrics()))
    }

    fn draw_arcs(
        &mut self,
        drawable: BackendDrawable,
        gc: &BackendGC,
        arcs: &[Arc],
    ) -> BackendResult<()> {
        for arc in arcs {
            self.draw_stroke(drawable, gc, |s, pen| s.arc(arc, pen))?;
        }
        Ok(())
    }

    fn fill_arcs(
        &mut self,
        drawable: BackendDrawable,
        gc: &BackendGC,
        arcs: &[Arc],
    ) -> BackendResult<()> {
        for arc in arcs {
            self.draw_spans(drawable, gc, |s| s.arc_fill_mode(arc, gc.arc_mode))?;
        }
        Ok(())
    }

    fn fill_polygon(
        &mut self,
        drawable: BackendDrawable,
        gc: &BackendGC,
        points: &[Point],
    ) -> BackendResult<()> {
        let contour: Vec<(f64, f64)> = points.iter().map(|p| (p.x as f64, p.y as f64)).collect();
        let winding = gc.fill_rule == FillRule::Winding;
        self.draw_spans(drawable, gc, |s| s.polygon(&[contour], winding))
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
        let (sx, sy, w, h, dx, dy) = {
            let s = self.state.canvas(src)?;
            clip_copy(
                s.width(),
                s.height(),
                src_x as i32,
                src_y as i32,
                width as i32,
                height as i32,
                dst_x as i32,
                dst_y as i32,
            )
        };
        if w <= 0 || h <= 0 {
            return Ok(());
        }
        let pixels = self.state.canvas(src)?.read_region(sx, sy, w, h);
        self.state.render(dst, gc, |canvas, rgc| {
            canvas.write_region_gc(dx, dy, w, h, &pixels, rgc)
        })
    }

    fn create_pixmap(&mut self, width: u16, height: u16, depth: u8) -> BackendResult<usize> {
        let id = self.state.alloc_id();
        self.state
            .pixmaps
            .insert(id, Canvas::new(width, height, depth));
        Ok(id)
    }

    fn free_pixmap(&mut self, pixmap: usize) -> BackendResult<()> {
        self.state.pixmaps.remove(&pixmap);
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
        let (w, h) = (width as i32, height as i32);
        let (x, y) = (dst_x as i32, dst_y as i32);
        self.state.render(drawable, gc, |canvas, rgc| {
            put_image_data(canvas, rgc, x, y, w, h, depth, format, data)
        })?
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
        let canvas = self.state.canvas(drawable)?;
        let depth = canvas.depth();
        let visual = match drawable {
            BackendDrawable::Window(_) => VISUAL_ID,
            BackendDrawable::Pixmap(_) => 0,
        };
        let (w, h) = (width as usize, height as usize);
        let pixels = canvas.read_region(x as i32, y as i32, w as i32, h as i32);
        let bitmap_stride = w.div_ceil(32) * 4;
        let mut data = Vec::new();
        if format == 2 && depth != 1 {
            for p in pixels {
                data.extend_from_slice(&(p & plane_mask).to_le_bytes());
            }
        } else {
            // XYPixmap (or depth-1 ZPixmap): one bitmap per selected plane,
            // most significant plane first.
            for bit in (0..depth as u32).rev() {
                if format != 2 && plane_mask & (1 << bit) == 0 {
                    continue;
                }
                let mut plane = vec![0u8; bitmap_stride * h];
                for row in 0..h {
                    for col in 0..w {
                        if pixels[row * w + col] & (1 << bit) != 0 {
                            plane[row * bitmap_stride + col / 8] |= 1 << (col % 8);
                        }
                    }
                }
                data.extend_from_slice(&plane);
            }
        }
        Ok((depth, visual, data))
    }

    fn reparent_window(
        &mut self,
        window: BackendWindow,
        new_parent: Option<BackendWindow>,
        x: i16,
        y: i16,
    ) -> BackendResult<()> {
        let id = window.0;
        if !self.state.windows.contains_key(&id) {
            return Err("Window not found".into());
        }
        let new_parent = new_parent
            .map(|p| p.0)
            .filter(|p| self.state.windows.contains_key(p));
        if new_parent.is_some_and(|p| self.state.is_ancestor_or_self(id, p)) {
            return Err("Cannot reparent a window into its own subtree".into());
        }
        let old_parent = self.state.windows[&id].parent;
        // The old location must be redrawn without the window
        self.state.mark_dirty(id);
        if let Some(p) = old_parent {
            if let Some(pw) = self.state.windows.get_mut(&p) {
                pw.children.retain(|&c| c != id);
            }
        }
        // A top-level becoming a child loses its shell surface (child
        // windows are composited into their top-level's buffer); a child
        // becoming a top-level gets one when (re)mapped.
        let was_toplevel = old_parent.is_none();
        if was_toplevel && new_parent.is_some() {
            self.state.forget_input_subtree(id);
            self.state.drop_shell(id);
            self.state.dirty.remove(&id);
        }
        {
            let win = self.state.windows.get_mut(&id).unwrap();
            win.parent = new_parent;
            win.x = x as i32;
            win.y = y as i32;
        }
        match new_parent {
            Some(p) => {
                if let Some(pw) = self.state.windows.get_mut(&p) {
                    pw.children.push(id);
                }
            }
            None => {
                if !was_toplevel {
                    self.state.forget_input_subtree(id);
                }
                if self.state.windows[&id].mapped {
                    self.state.create_shell(id)?;
                }
            }
        }
        self.state.mark_dirty(id);
        self.state.update_pointer_window();
        Ok(())
    }

    fn set_window_border(
        &mut self,
        window: BackendWindow,
        width: u16,
        pixel: Option<u32>,
    ) -> BackendResult<()> {
        let win = self
            .state
            .windows
            .get_mut(&window.0)
            .ok_or("Window not found")?;
        win.border_width = width as i32;
        if pixel.is_some() {
            win.border_pixel = pixel;
            win.border_tile = None;
        }
        self.state.mark_dirty(window.0);
        Ok(())
    }

    fn set_window_background(
        &mut self,
        window: BackendWindow,
        background: WindowBackground,
    ) -> BackendResult<()> {
        let background = match background {
            WindowBackground::None => Background::None,
            WindowBackground::ParentRelative => Background::ParentRelative,
            WindowBackground::Pixel(p) => Background::Pixel(p),
            WindowBackground::Pixmap(pixmap) => Background::Tile(
                self.state
                    .pixmaps
                    .get(&pixmap)
                    .ok_or("Pixmap not found")?
                    .clone(),
            ),
        };
        let id = window.0;
        let win = self.state.windows.get_mut(&id).ok_or("Window not found")?;
        win.background = background;
        if !win.mapped {
            // Contents of an unmapped window are undefined: show the new
            // background when it gets mapped
            let (w, h) = (win.canvas.width(), win.canvas.height());
            self.state.paint_background(id, 0, 0, w, h);
        }
        Ok(())
    }

    fn set_window_border_pixmap(
        &mut self,
        window: BackendWindow,
        pixmap: usize,
    ) -> BackendResult<()> {
        let tile = self
            .state
            .pixmaps
            .get(&pixmap)
            .ok_or("Pixmap not found")?
            .clone();
        let win = self
            .state
            .windows
            .get_mut(&window.0)
            .ok_or("Window not found")?;
        win.border_tile = Some(tile);
        self.state.mark_dirty(window.0);
        Ok(())
    }

    fn copy_window_border_pixmap(
        &mut self,
        window: BackendWindow,
        parent: BackendWindow,
    ) -> BackendResult<()> {
        let (tile, pixel) = self
            .state
            .windows
            .get(&parent.0)
            .map(|p| (p.border_tile.clone(), p.border_pixel))
            .ok_or("Window not found")?;
        let win = self
            .state
            .windows
            .get_mut(&window.0)
            .ok_or("Window not found")?;
        win.border_tile = tile;
        win.border_pixel = pixel;
        self.state.mark_dirty(window.0);
        Ok(())
    }

    fn set_window_shape(
        &mut self,
        window: BackendWindow,
        kind: ShapeKind,
        rects: Option<&[Rectangle]>,
    ) -> BackendResult<()> {
        let id = window.0;
        let win = self.state.windows.get_mut(&id).ok_or("Window not found")?;
        win.shapes.set(kind, rects);
        let toplevel = win.parent.is_none();
        if toplevel && kind != ShapeKind::Clip {
            self.state.apply_input_region(id);
        }
        self.state.mark_dirty(id);
        self.state.update_pointer_window();
        Ok(())
    }

    // warp_pointer: the trait default (no-op). Wayland clients cannot move
    // the pointer (zwp_pointer_constraints only locks/confines it while a
    // surface has focus), so warps and barriers move the X11 pointer only.

    fn set_cursor_visible(&mut self, visible: bool) -> BackendResult<()> {
        if self.state.cursor_hidden != visible {
            return Ok(());
        }
        self.state.cursor_hidden = !visible;
        self.state.current_cursor = None;
        self.state.update_cursor(true);
        Ok(())
    }

    fn create_standard_cursor(
        &mut self,
        cursor_shape: StandardCursor,
    ) -> BackendResult<BackendCursor> {
        let id = self.state.next_cursor;
        self.state.next_cursor += 1;
        self.state
            .cursors
            .insert(id, CursorImage::Named(cursor_name(cursor_shape)));
        Ok(BackendCursor(id))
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
        let bits = |id: usize| {
            self.state.pixmaps.get(&id).map(|c| {
                let pixels = c.read_region(0, 0, c.width(), c.height());
                (
                    c.width(),
                    c.height(),
                    pixels.iter().map(|&p| p != 0).collect(),
                )
            })
        };
        let (width, height, source_bits): (i32, i32, Vec<bool>) =
            bits(source).ok_or("CreateCursor: source pixmap not found")?;
        let mask_bits = match mask {
            Some(m) => {
                let (mw, mh, mb) = bits(m).ok_or("CreateCursor: mask pixmap not found")?;
                if (mw, mh) != (width, height) {
                    return Err("CreateCursor: source and mask sizes differ".into());
                }
                mb
            }
            None => vec![true; source_bits.len()],
        };
        let id = self.state.next_cursor;
        self.state.next_cursor += 1;
        self.state.cursors.insert(
            id,
            CursorImage::Bitmap(BitmapCursor {
                width,
                height,
                source: source_bits,
                mask: mask_bits,
                x_hot: (x_hot as i32).min(width - 1),
                y_hot: (y_hot as i32).min(height - 1),
                foreground: foreground.to_rgb24(),
                background: background.to_rgb24(),
            }),
        );
        Ok(BackendCursor(id))
    }

    fn recolor_cursor(
        &mut self,
        cursor: BackendCursor,
        foreground: CursorColor,
        background: CursorColor,
    ) -> BackendResult<()> {
        // Theme cursors have fixed colours; bitmap cursors are re-rendered.
        if let Some(CursorImage::Bitmap(bc)) = self.state.cursors.get_mut(&cursor.0) {
            bc.foreground = foreground.to_rgb24();
            bc.background = background.to_rgb24();
            self.state.cursor_generation += 1;
            self.state.update_cursor(false);
        }
        Ok(())
    }

    fn free_cursor(&mut self, cursor: BackendCursor) -> BackendResult<()> {
        if self.state.cursors.contains_key(&cursor.0) {
            self.state.freed_cursors.insert(cursor.0);
            self.state.collect_cursors();
        }
        Ok(())
    }

    fn set_window_cursor(
        &mut self,
        window: BackendWindow,
        cursor: BackendCursor,
    ) -> BackendResult<()> {
        if let Some(w) = self.state.windows.get_mut(&window.0) {
            w.cursor = cursor;
        }
        self.state.collect_cursors();
        if self
            .state
            .pointer_win
            .is_some_and(|p| self.state.is_ancestor_or_self(window.0, p))
        {
            self.state.update_cursor(false);
        }
        Ok(())
    }

    fn clipboard_supported(&self, selection: ClipboardSelection) -> bool {
        self.clip_supported(selection)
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
        self.clip_offer(selection)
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

    fn poll_events(&mut self) -> BackendResult<Vec<BackendEvent>> {
        self.pump()?;
        Ok(self.state.events.drain(..).collect())
    }

    /// zwp_locked_pointer_v1 cursor position hint (see `start_warp`);
    /// a no-op without zwp_pointer_constraints_v1
    fn warp_pointer(&mut self, x: i16, y: i16) -> BackendResult<()> {
        self.state.start_warp(x as i32, y as i32);
        if let Some(queue) = &self.queue {
            let _ = queue.flush();
        }
        Ok(())
    }

    fn flush(&mut self) -> BackendResult<()> {
        self.state.present();
        if let Some(queue) = &self.queue {
            let _ = queue.flush();
        }
        Ok(())
    }

    fn wait_for_event(&mut self) -> BackendResult<BackendEvent> {
        loop {
            if let Some(ev) = self.state.events.pop_front() {
                return Ok(ev);
            }
            self.pump()?;
            if let Some(ev) = self.state.events.pop_front() {
                return Ok(ev);
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn implausible_physical_sizes_fall_back_to_96_dpi() {
        assert_eq!(screen_mm(1920, 1080, Some((527, 296))), (527, 296));
        assert_eq!(screen_mm(1280, 1024, Some((1280, 1024))), (338, 270));
        assert_eq!(screen_mm(1280, 1024, None), (338, 270));
        assert_eq!(screen_mm(1280, 1024, Some((0, 0))), (338, 270));
    }

    #[test]
    fn warp_hints() {
        // Surface interior at root (100, 50), 200x100
        assert_eq!(warp_hint((100, 50), (200, 100), 100, 50), Some((0.0, 0.0)));
        assert_eq!(
            warp_hint((100, 50), (200, 100), 299, 149),
            Some((199.0, 99.0))
        );
        // Outside the locked surface the hint would not apply
        assert_eq!(warp_hint((100, 50), (200, 100), 300, 60), None);
        assert_eq!(warp_hint((100, 50), (200, 100), 99, 60), None);
        assert_eq!(warp_hint((100, 50), (200, 100), 150, 150), None);
    }

    #[test]
    fn warp_without_constraints_is_a_no_op() {
        let mut st = WlState::new();
        st.start_warp(10, 10);
        assert!(st.warp.is_none());
        st.expire_warp();
        st.cancel_warp();
    }

    fn backend_with_windows() -> (WaylandBackend, BackendWindow, BackendWindow) {
        let mut b = WaylandBackend::new();
        let top = b
            .create_window(WindowParams {
                parent: None,
                x: 0,
                y: 0,
                width: 100,
                height: 100,
                border_width: 0,
                class: WindowClass::InputOutput,
                background_pixel: Some(0xffffff),
                border_pixel: None,
                event_mask: 0,
                override_redirect: false,
            })
            .unwrap();
        let child = b
            .create_window(WindowParams {
                parent: Some(top),
                x: 10,
                y: 20,
                width: 30,
                height: 30,
                border_width: 1,
                class: WindowClass::InputOutput,
                background_pixel: Some(0xff0000),
                border_pixel: None,
                event_mask: 0,
                override_redirect: false,
            })
            .unwrap();
        (b, top, child)
    }

    #[test]
    fn backgrounds_tile_and_parent_relative() {
        let (mut b, top, child) = backend_with_windows();
        // 2x2 tile: left column red, right column blue
        let tile = b.create_pixmap(2, 2, 24).unwrap();
        let fill = |b: &mut WaylandBackend, x: i16, pixel: u32| {
            let gc = BackendGC {
                foreground: pixel,
                ..Default::default()
            };
            b.fill_rectangle(BackendDrawable::Pixmap(tile), &gc, x, 0, 1, 2)
                .unwrap();
        };
        fill(&mut b, 0, 0xff0000);
        fill(&mut b, 1, 0x0000ff);
        b.set_window_background(top, WindowBackground::Pixmap(tile))
            .unwrap();
        // The tile was copied: later changes of the pixmap do not matter
        fill(&mut b, 0, 0x00ff00);
        b.free_pixmap(tile).unwrap();
        let px = |b: &WaylandBackend, w: BackendWindow, x: i32, y: i32| {
            b.state.windows[&w.0].canvas.get_pixel(x, y)
        };
        // Set while unmapped: the window shows it
        assert_eq!(px(&b, top, 0, 0), Some(0xff0000));
        assert_eq!(px(&b, top, 3, 5), Some(0x0000ff));

        // Mapped: only ClearArea paints it, zero width = to the right edge
        b.state.windows.get_mut(&top.0).unwrap().mapped = true;
        b.state.windows.get_mut(&child.0).unwrap().mapped = true;
        b.set_window_background(top, WindowBackground::Pixel(0x123456))
            .unwrap();
        assert_eq!(px(&b, top, 0, 0), Some(0xff0000));
        b.clear_area(top, 98, 0, 0, 1).unwrap();
        assert_eq!(px(&b, top, 99, 0), Some(0x123456));
        assert_eq!(px(&b, top, 97, 0), Some(0x0000ff));

        // ParentRelative: the parent's tile, from the parent's origin (the
        // child interior starts at (11, 21) in the parent)
        let tile = b.create_pixmap(2, 1, 24).unwrap();
        let gc = BackendGC {
            foreground: 0x00ff00,
            ..Default::default()
        };
        b.fill_rectangle(BackendDrawable::Pixmap(tile), &gc, 0, 0, 1, 1)
            .unwrap();
        b.set_window_background(top, WindowBackground::Pixmap(tile))
            .unwrap();
        b.set_window_background(child, WindowBackground::ParentRelative)
            .unwrap();
        b.clear_area(child, 0, 0, 0, 0).unwrap();
        // Child x 0 = parent x 11 (odd: black), child x 1 = parent x 12
        assert_eq!(px(&b, child, 0, 0), Some(0x000000));
        assert_eq!(px(&b, child, 1, 0), Some(0x00ff00));

        // None: ClearArea leaves the contents alone
        b.set_window_background(child, WindowBackground::None)
            .unwrap();
        b.clear_area(child, 0, 0, 0, 0).unwrap();
        assert_eq!(px(&b, child, 1, 0), Some(0x00ff00));

        // Growing a window paints the new area with its background
        b.set_window_background(child, WindowBackground::Pixel(0x0000ff))
            .unwrap();
        b.configure_window(
            child,
            WindowConfig {
                x: None,
                y: None,
                width: Some(40),
                height: Some(30),
                border_width: None,
                stack_mode: None,
            },
        )
        .unwrap();
        assert_eq!(px(&b, child, 35, 5), Some(0x0000ff));
        assert_eq!(px(&b, child, 1, 0), Some(0x00ff00));
    }

    #[test]
    fn compose_children_into_toplevel() {
        let (mut b, top, child) = backend_with_windows();
        // Unmapped child is not composited
        let (_, _, px, _) = b.state.compose(top.0).unwrap();
        assert_eq!(px[25 * 100 + 15], 0xffffff);
        b.state.windows.get_mut(&child.0).unwrap().mapped = true;
        let (w, h, px, _) = b.state.compose(top.0).unwrap();
        assert_eq!((w, h), (100, 100));
        // Child content starts at (x + border, y + border)
        assert_eq!(px[21 * 100 + 11], 0xff0000);
        assert_eq!(px[50 * 100 + 40], 0xff0000);
        // ... surrounded by its 1-pixel border (black: no border pixel set)
        assert_eq!(px[20 * 100 + 10], 0x000000);
        assert_eq!(px[51 * 100 + 41], 0x000000);
        assert_eq!(px[19 * 100 + 9], 0xffffff);
        assert_eq!(px[52 * 100 + 42], 0xffffff);
    }

    #[test]
    fn shapes_mask_composition_and_hit_testing() {
        let (mut b, top, child) = backend_with_windows();
        b.state.windows.get_mut(&child.0).unwrap().mapped = true;
        // Child interior at (11, 21), 30x30: bounding = its left half
        // (border included), clip = the top 10 rows of that
        let bounding = [Rectangle::new(-1, -1, 16, 32)];
        b.set_window_shape(child, ShapeKind::Bounding, Some(&bounding))
            .unwrap();
        b.set_window_shape(
            child,
            ShapeKind::Clip,
            Some(&[Rectangle::new(0, 0, 15, 10)]),
        )
        .unwrap();
        let (_, _, px, shaped) = b.state.compose(top.0).unwrap();
        assert!(!shaped);
        assert_eq!(px[25 * 100 + 15], 0xff0000); // interior inside both
        assert_eq!(px[25 * 100 + 30], 0xffffff); // outside bounding: parent
        assert_eq!(px[20 * 100 + 30], 0xffffff); // border outside bounding
        assert_eq!(px[20 * 100 + 15], 0x000000); // border inside bounding
        assert_eq!(px[40 * 100 + 15], 0x000000); // outside clip: border
                                                 // Input: the child only takes the pointer inside its shapes
        assert_eq!(b.state.hit_test(top.0, 15, 25), child.0);
        assert_eq!(b.state.hit_test(top.0, 30, 25), top.0);
        // The border is part of the child, inside the bounding shape
        assert_eq!(b.state.hit_test(top.0, 10, 20), child.0);
        assert_eq!(b.state.hit_test(top.0, 41, 51), top.0);
        // Input ∩ bounding: an input shape wider than the bounding one
        // still stops at the bounding shape
        b.set_window_shape(
            child,
            ShapeKind::Input,
            Some(&[Rectangle::new(-1, -1, 32, 5)]),
        )
        .unwrap();
        assert_eq!(b.state.hit_test(top.0, 12, 22), child.0);
        assert_eq!(b.state.hit_test(top.0, 30, 22), top.0);
        assert_eq!(b.state.hit_test(top.0, 12, 30), top.0);
        // The clip shape does not affect input
        assert_eq!(b.state.hit_test(top.0, 10, 20), child.0);
        b.set_window_shape(child, ShapeKind::Input, Some(&[]))
            .unwrap();
        assert_eq!(b.state.hit_test(top.0, 15, 25), top.0);
        assert_eq!(b.state.hit_test(top.0, 10, 20), top.0);
        // A shaped top-level becomes transparent outside its shape
        b.set_window_shape(
            top,
            ShapeKind::Bounding,
            Some(&[Rectangle::new(0, 0, 50, 100)]),
        )
        .unwrap();
        let (_, _, px, shaped) = b.state.compose(top.0).unwrap();
        assert!(shaped);
        assert_eq!(px[5 * 100 + 5], 0xffff_ffff);
        assert_eq!(px[5 * 100 + 60], 0);
        b.set_window_shape(top, ShapeKind::Bounding, None).unwrap();
        b.set_window_shape(child, ShapeKind::Bounding, None)
            .unwrap();
        b.set_window_shape(child, ShapeKind::Clip, None).unwrap();
        let (_, _, px, shaped) = b.state.compose(top.0).unwrap();
        assert!(!shaped);
        assert_eq!(px[25 * 100 + 30], 0xff0000);
    }

    #[test]
    fn hit_test_and_origin() {
        let (mut b, top, child) = backend_with_windows();
        assert_eq!(b.state.hit_test(top.0, 15, 25), top.0);
        b.state.windows.get_mut(&child.0).unwrap().mapped = true;
        assert_eq!(b.state.hit_test(top.0, 15, 25), child.0);
        assert_eq!(b.state.hit_test(top.0, 5, 5), top.0);
        // The 1-pixel border belongs to the child
        assert_eq!(b.state.hit_test(top.0, 10, 20), child.0);
        assert_eq!(b.state.hit_test(top.0, 41, 51), child.0);
        assert_eq!(b.state.hit_test(top.0, 42, 52), top.0);
        assert_eq!(b.state.surface_origin(child.0), (11, 21));
    }

    #[test]
    fn drawing_and_image_roundtrip() {
        let (mut b, top, _) = backend_with_windows();
        let gc = BackendGC {
            foreground: 0x123456,
            ..Default::default()
        };
        let d = BackendDrawable::Window(top);
        b.fill_rectangle(d, &gc, 5, 5, 2, 2).unwrap();
        let (depth, visual, data) = b.get_image(d, 5, 5, 2, 2, !0, 2).unwrap();
        assert_eq!(depth, 24);
        assert_eq!(visual, VISUAL_ID);
        assert_eq!(&data[0..4], &[0x56, 0x34, 0x12, 0x00]);
        assert_eq!(data.len(), 16);

        // Put the image into a pixmap and copy it back somewhere else
        let pix = b.create_pixmap(4, 4, 24).unwrap();
        let pd = BackendDrawable::Pixmap(pix);
        b.put_image(pd, &BackendGC::default(), 2, 2, 1, 1, 24, 2, &data)
            .unwrap();
        b.copy_area(pd, d, &BackendGC::default(), 0, 0, 4, 4, 50, 50)
            .unwrap();
        let (_, _, back) = b.get_image(d, 51, 51, 1, 1, !0, 2).unwrap();
        assert_eq!(back, vec![0x56, 0x34, 0x12, 0x00]);
        assert!(b.state.dirty.contains(&top.0));
    }

    #[test]
    fn child_border_is_composited_outside_the_window() {
        let (mut b, top, child) = backend_with_windows();
        b.state.windows.get_mut(&child.0).unwrap().mapped = true;
        // No border pixel set: black border around the 30x30 child at (11,21)
        let (_, _, px, _) = b.state.compose(top.0).unwrap();
        assert_eq!(px[20 * 100 + 10], 0x000000);
        assert_eq!(px[51 * 100 + 41], 0x000000);
        assert_eq!(px[21 * 100 + 11], 0xff0000);
        assert_eq!(px[19 * 100 + 9], 0xffffff);
        b.set_window_border(child, 3, Some(0x00ff00)).unwrap();
        let (_, _, px, _) = b.state.compose(top.0).unwrap();
        // Content moved to (13, 23); 3-pixel green frame from (10, 20)
        assert_eq!(px[20 * 100 + 10], 0x00ff00);
        assert_eq!(px[22 * 100 + 12], 0x00ff00);
        assert_eq!(px[23 * 100 + 13], 0xff0000);
        assert_eq!(px[55 * 100 + 45], 0x00ff00);
        assert_eq!(px[56 * 100 + 46], 0xffffff);
        // Width only: keeps the pixel
        b.set_window_border(child, 1, None).unwrap();
        let (_, _, px, _) = b.state.compose(top.0).unwrap();
        assert_eq!(px[20 * 100 + 10], 0x00ff00);
        assert_eq!(px[21 * 100 + 11], 0xff0000);
        // Border pixmap: tiled from the interior origin (11, 21)
        let pm = b.create_pixmap(2, 2, 24).unwrap();
        let gc = |fg| BackendGC {
            foreground: fg,
            ..Default::default()
        };
        let pd = BackendDrawable::Pixmap(pm);
        b.fill_rectangle(pd, &gc(0x0000ff), 0, 0, 2, 2).unwrap();
        b.fill_rectangle(pd, &gc(0xffff00), 0, 0, 1, 1).unwrap();
        b.set_window_border_pixmap(child, pm).unwrap();
        b.free_pixmap(pm).unwrap();
        let (_, _, px, _) = b.state.compose(top.0).unwrap();
        assert_eq!(px[51 * 100 + 11], 0xffff00, "(0, 30) from the origin");
        assert_eq!(px[51 * 100 + 12], 0x0000ff);
        assert_eq!(px[20 * 100 + 10], 0x0000ff, "(-1, -1) wraps around");
        assert_eq!(px[21 * 100 + 11], 0xff0000, "interior");
        // Width changes keep the tile, a pixel replaces it
        b.set_window_border(child, 2, None).unwrap();
        let (_, _, px, _) = b.state.compose(top.0).unwrap();
        assert_eq!(px[20 * 100 + 10], 0xffff00, "(-2, -2) from the origin");
        b.set_window_border(child, 2, Some(0x00ff00)).unwrap();
        let (_, _, px, _) = b.state.compose(top.0).unwrap();
        assert_eq!(px[20 * 100 + 10], 0x00ff00);
    }

    #[test]
    fn reparent_moves_windows_between_parents_and_top_level() {
        let (mut b, top, child) = backend_with_windows();
        let other = b
            .create_window(WindowParams {
                parent: None,
                x: 0,
                y: 0,
                width: 50,
                height: 50,
                border_width: 0,
                class: WindowClass::InputOutput,
                background_pixel: Some(0),
                border_pixel: None,
                event_mask: 0,
                override_redirect: false,
            })
            .unwrap();
        // child: top -> other
        b.reparent_window(child, Some(other), 4, 5).unwrap();
        assert!(b.state.windows[&top.0].children.is_empty());
        assert_eq!(b.state.windows[&other.0].children, vec![child.0]);
        let w = &b.state.windows[&child.0];
        assert_eq!((w.parent, w.x, w.y), (Some(other.0), 4, 5));
        assert_eq!(b.state.surface_origin(child.0), (5, 6));
        // child -> top level
        b.reparent_window(child, None, 30, 40).unwrap();
        assert!(b.state.windows[&other.0].children.is_empty());
        assert_eq!(b.state.windows[&child.0].parent, None);
        assert_eq!(b.state.root_of(child.0), child.0);
        // top level `top` under `child`, then a cycle is refused
        b.reparent_window(top, Some(child), 1, 1).unwrap();
        assert_eq!(b.state.windows[&child.0].children, vec![top.0]);
        assert_eq!(b.state.root_of(top.0), child.0);
        assert!(b.reparent_window(child, Some(top), 0, 0).is_err());
        assert_eq!(b.state.windows[&child.0].parent, None);
    }

    #[test]
    fn cursor_visibility_flag() {
        let mut b = WaylandBackend::new();
        b.set_cursor_visible(false).unwrap();
        assert!(b.state.cursor_hidden);
        b.set_cursor_visible(false).unwrap();
        assert!(b.state.cursor_hidden);
        b.set_cursor_visible(true).unwrap();
        assert!(!b.state.cursor_hidden);
    }

    #[test]
    fn default_copy_plane_uses_foreground_and_background() {
        let (mut b, top, _) = backend_with_windows();
        let d = BackendDrawable::Window(top);
        // Source pixmap: left column has bit 0x10 set, right column not
        let pix = b.create_pixmap(2, 2, 24).unwrap();
        let pd = BackendDrawable::Pixmap(pix);
        let solid = |fg| BackendGC {
            foreground: fg,
            ..Default::default()
        };
        b.fill_rectangle(pd, &solid(0x000010), 0, 0, 1, 2).unwrap();
        b.fill_rectangle(pd, &solid(0xffffef), 1, 0, 1, 2).unwrap();
        let gc = BackendGC {
            foreground: 0x0000ff,
            background: 0x00ff00,
            ..Default::default()
        };
        b.copy_plane(pd, d, &gc, 0, 0, 2, 2, 60, 60, 0x10).unwrap();
        assert_eq!(pixel(&mut b, d, 60, 60), 0x0000ff);
        assert_eq!(pixel(&mut b, d, 60, 61), 0x0000ff);
        assert_eq!(pixel(&mut b, d, 61, 60), 0x00ff00);
        assert_eq!(pixel(&mut b, d, 62, 60), 0xffffff, "outside untouched");
        // Depth-1 source, Xor function
        let bm = b.create_pixmap(1, 1, 1).unwrap();
        b.fill_rectangle(BackendDrawable::Pixmap(bm), &solid(1), 0, 0, 1, 1)
            .unwrap();
        let xor = BackendGC {
            function: GCFunction::Xor,
            foreground: 0xffffff,
            background: 0,
            ..Default::default()
        };
        b.copy_plane(BackendDrawable::Pixmap(bm), d, &xor, 0, 0, 1, 1, 60, 60, 1)
            .unwrap();
        assert_eq!(pixel(&mut b, d, 60, 60), 0xffff00);
    }

    #[test]
    fn destroy_removes_subtree() {
        let (mut b, top, child) = backend_with_windows();
        b.destroy_window(top).unwrap();
        assert!(!b.state.windows.contains_key(&top.0));
        assert!(!b.state.windows.contains_key(&child.0));
    }

    #[test]
    fn restack_children() {
        let (mut b, top, child) = backend_with_windows();
        let second = b
            .create_window(WindowParams {
                parent: Some(top),
                x: 0,
                y: 0,
                width: 5,
                height: 5,
                border_width: 0,
                class: WindowClass::InputOutput,
                background_pixel: None,
                border_pixel: None,
                event_mask: 0,
                override_redirect: false,
            })
            .unwrap();
        assert_eq!(b.state.windows[&top.0].children, vec![child.0, second.0]);
        b.raise_window(child).unwrap();
        assert_eq!(b.state.windows[&top.0].children, vec![second.0, child.0]);
        b.lower_window(child).unwrap();
        assert_eq!(b.state.windows[&top.0].children, vec![child.0, second.0]);
    }

    fn pixel(b: &mut WaylandBackend, d: BackendDrawable, x: i16, y: i16) -> u32 {
        let (_, _, data) = b.get_image(d, x, y, 1, 1, !0, 2).unwrap();
        u32::from_le_bytes([data[0], data[1], data[2], data[3]])
    }

    #[test]
    fn gc_clip_tile_and_dashes_are_applied() {
        let (mut b, top, _) = backend_with_windows();
        let d = BackendDrawable::Window(top);
        // Clip rectangles (relative to the clip origin)
        let mut gc = BackendGC {
            foreground: 0xff0000,
            ..Default::default()
        };
        gc.set_clip_rectangles(
            10,
            10,
            vec![Rectangle {
                x: 0,
                y: 0,
                width: 5,
                height: 5,
            }],
            0,
        );
        b.fill_rectangle(d, &gc, 0, 0, 100, 100).unwrap();
        assert_eq!(pixel(&mut b, d, 10, 10), 0xff0000);
        assert_eq!(pixel(&mut b, d, 15, 15), 0xffffff);

        // Tile taken from a pixmap; the pixmap is also tiled onto itself
        let pix = b.create_pixmap(2, 1, 24).unwrap();
        let pd = BackendDrawable::Pixmap(pix);
        let solid = |fg| BackendGC {
            foreground: fg,
            ..Default::default()
        };
        b.fill_rectangle(pd, &solid(0x00ff00), 0, 0, 1, 1).unwrap();
        b.fill_rectangle(pd, &solid(0x0000ff), 1, 0, 1, 1).unwrap();
        let tiled = BackendGC {
            fill_style: FillStyle::Tiled,
            tile: Some(pix),
            ..Default::default()
        };
        b.fill_rectangle(d, &tiled, 40, 40, 4, 1).unwrap();
        assert_eq!(pixel(&mut b, d, 40, 40), 0x00ff00);
        assert_eq!(pixel(&mut b, d, 41, 40), 0x0000ff);
        b.fill_rectangle(pd, &tiled, 0, 0, 2, 1).unwrap();
        assert_eq!(pixel(&mut b, pd, 1, 0), 0x0000ff);

        // DoubleDash line: gaps in the background colour
        let dashed = BackendGC {
            foreground: 0x000000,
            background: 0x00ffff,
            line_style: LineStyle::DoubleDash,
            dashes: vec![2, 2],
            ..Default::default()
        };
        b.draw_line(d, &dashed, 50, 60, 59, 60).unwrap();
        assert_eq!(pixel(&mut b, d, 50, 60), 0x000000);
        assert_eq!(pixel(&mut b, d, 52, 60), 0x00ffff);

        // Chord-mode filled arc leaves the center empty
        let chord = BackendGC {
            arc_mode: ArcMode::Chord,
            ..Default::default()
        };
        let arc = Arc {
            x: 0,
            y: 60,
            width: 40,
            height: 40,
            angle1: 0,
            angle2: 90 * 64,
        };
        b.fill_arcs(d, &chord, &[arc]).unwrap();
        assert_eq!(pixel(&mut b, d, 21, 79), 0xffffff);
        assert_eq!(pixel(&mut b, d, 38, 76), 0x000000);
    }

    #[test]
    fn pixmap_cursor_render_recolor_and_free() {
        let (mut b, top, _) = backend_with_windows();
        let src = b.create_pixmap(2, 2, 1).unwrap();
        let mask = b.create_pixmap(2, 2, 1).unwrap();
        let one = BackendGC {
            foreground: 1,
            ..Default::default()
        };
        // source: top row set; mask: left column set
        b.fill_rectangle(BackendDrawable::Pixmap(src), &one, 0, 0, 2, 1)
            .unwrap();
        b.fill_rectangle(BackendDrawable::Pixmap(mask), &one, 0, 0, 1, 2)
            .unwrap();
        let red = CursorColor {
            red: 0xffff,
            green: 0,
            blue: 0,
        };
        let cursor = b
            .create_pixmap_cursor(src, Some(mask), red, CursorColor::WHITE, 1, 5)
            .unwrap();
        let argb = |b: &WaylandBackend| match &b.state.cursors[&cursor.0] {
            CursorImage::Bitmap(bc) => (bc.argb(), bc.x_hot, bc.y_hot),
            CursorImage::Named(_) => panic!("expected a bitmap cursor"),
        };
        let (px, hx, hy) = argb(&b);
        assert_eq!(px, vec![0xffff_0000, 0, 0xffff_ffff, 0]);
        // Hotspot is clamped into the image
        assert_eq!((hx, hy), (1, 1));

        b.recolor_cursor(cursor, CursorColor::BLACK, red).unwrap();
        assert_eq!(argb(&b).0, vec![0xff00_0000, 0, 0xffff_0000, 0]);

        // Mismatched mask size is rejected
        let big = b.create_pixmap(3, 3, 1).unwrap();
        assert!(b
            .create_pixmap_cursor(src, Some(big), red, red, 0, 0)
            .is_err());

        // A freed cursor survives while a window still uses it
        b.set_window_cursor(top, cursor).unwrap();
        b.free_cursor(cursor).unwrap();
        assert_eq!(b.state.effective_cursor(top.0), Some(cursor.0));
        b.set_window_cursor(top, BackendCursor::NONE).unwrap();
        assert!(!b.state.cursors.contains_key(&cursor.0));
    }

    #[test]
    fn popup_position_relative_to_parent() {
        let (mut b, top, _) = backend_with_windows();
        let params = |x, y| WindowParams {
            parent: None,
            x,
            y,
            width: 20,
            height: 10,
            border_width: 1,
            class: WindowClass::InputOutput,
            background_pixel: None,
            border_pixel: None,
            event_mask: 0,
            override_redirect: true,
        };
        b.configure_window(
            top,
            WindowConfig {
                x: Some(100),
                y: Some(50),
                width: None,
                height: None,
                border_width: None,
                stack_mode: None,
            },
        )
        .unwrap();
        let menu = b.create_window(params(130, 90)).unwrap();
        assert!(b.state.windows[&menu.0].override_redirect);
        // Content origin (131, 91) relative to the parent's content (100, 50)
        assert_eq!(
            b.state.popup_position(menu.0, top.0),
            Some((31, 41, 31, 41))
        );
        // Outside the parent: anchor clamped inside, rest as offset
        let far = b.create_window(params(300, 10)).unwrap();
        assert_eq!(
            b.state.popup_position(far.0, top.0),
            Some((201, -39, 99, 0))
        );
        // Without any mapped surface there is no popup parent
        assert_eq!(b.state.popup_parent_for(menu.0), None);
    }
}
