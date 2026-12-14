//! COMPOSITE extension (version 0.4): off-screen rendering of redirected
//! windows.
//!
//! Redirection is tracked per window (RedirectWindow) and per parent
//! (RedirectSubwindows), Automatic or Manual, with the X.Org access rules:
//! only one client may redirect a window manually, and unredirecting what
//! was not redirected is BadValue.
//!
//! Every viewable redirected window R owns a *backing pixmap*, a backend
//! pixmap of R's outer size (border included). Everything drawn into R and
//! into its inferiors (core drawing, PutImage/GetImage, CopyArea, ClearArea
//! and backgrounds, borders, RENDER) is retargeted there by the drawable
//! resolver of the server ([`target`]): the coordinates are offset to the
//! window's position in the pixmap and the drawing is clipped to the
//! window's visible part, computed by `backend::region` over the server's
//! window tree rooted at R. A redirected window inside another one gets its
//! own pixmap (the nearest redirected ancestor-or-self wins).
//!
//! Native windows of a redirected hierarchy are not shown
//! (`Backend::set_window_redirected`): with Manual redirection, R and its
//! inferiors are hidden and the compositing manager draws the contents
//! (NameWindowPixmap returns the backing pixmap itself) wherever it wants.
//! With Automatic redirection, R's native window stays visible (its
//! inferiors are hidden) and after each request batch ([`flush`]) the
//! server copies the dirty backing pixmap into it — or, for a window inside
//! another redirected hierarchy, into the outer backing pixmap at the
//! window's position.
//!
//! The pixmap is allocated when R becomes viewable and redirected (the
//! hierarchy's backgrounds and borders are painted and, for a redirection
//! request, Expose is sent), reallocated when R is resized (the old
//! contents are kept following R's bit gravity) and released when R is
//! unmapped or unredirected (the native windows are shown again and get
//! Expose). Named pixmaps share the backing pixmap and keep it alive after
//! it is released.
//!
//! GetOverlayWindow returns a real InputOutput window: a mapped,
//! override-redirect, screen-sized child of the root without background,
//! destroyed once every client released it.

use super::wire::{err, error, r32, r8, Buf};
use super::COMPOSITE_MAJOR;
use crate::backend::region::{self, Area, ClipNode, ClipTree, Rect};
use crate::backend::{BackendDrawable, BackendGC};
use crate::protocol::{FillStyle, Rectangle, Window, WindowClass};
use crate::server::dispatch::{encode_expose_event, event_mask};
use crate::server::{Server, WindowInfo};
use std::cell::Cell;
use std::collections::{BTreeSet, HashMap, HashSet};

const AUTOMATIC: u8 = 0;
const MANUAL: u8 = 1;

/// Off-screen storage of a redirected window
#[derive(Debug)]
struct Backing {
    /// Backend pixmap (depth 24, outer size)
    pixmap: usize,
    width: u16,
    height: u16,
    border: u16,
    manual: bool,
    /// Drawn since the last automatic composite
    dirty: Cell<bool>,
}

/// background-pixmap / background-pixel attribute of a window
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Background {
    None,
    ParentRelative,
    Pixel(u32),
    /// Tile from this pixmap (X id)
    Pixmap(u32),
}

#[derive(Debug, Default)]
pub struct CompositeState {
    /// (window, subwindows?) -> clients and their update mode
    redirects: HashMap<(u32, bool), Vec<(u32, u8)>>,
    /// Named pixmap -> (window, backend pixmap shared with the backing)
    named: HashMap<u32, (u32, usize)>,
    /// Redirected viewable window -> its backing pixmap
    backings: HashMap<u32, Backing>,
    /// Windows whose native window was hidden because of a redirection
    hidden: HashSet<u32>,
    /// Background attribute of every window that set one
    backgrounds: HashMap<u32, Background>,
    /// Overlay window and the clients holding it
    overlay: Option<u32>,
    overlay_clients: BTreeSet<u32>,
}

impl CompositeState {
    /// Whether a window is redirected, by itself or by its parent
    pub fn redirected(&self, window: u32, parent: Option<u32>) -> bool {
        self.redirects.contains_key(&(window, false))
            || parent.is_some_and(|p| self.redirects.contains_key(&(p, true)))
    }

    pub fn pixmap_freed(&mut self, pixmap: u32) {
        self.named.remove(&pixmap);
    }

    /// Whether `pixmap` is a named window pixmap
    pub fn is_named(&self, pixmap: u32) -> bool {
        self.named.contains_key(&pixmap)
    }

    /// The overlay window, if one exists
    pub fn overlay(&self) -> Option<u32> {
        self.overlay
    }
}

/// Where drawing into a window of a redirected hierarchy lands
#[derive(Debug, Clone)]
pub(crate) struct Retarget {
    /// Backing pixmap (backend id)
    pub pixmap: usize,
    /// Position of the window's interior origin in the pixmap
    pub dx: i32,
    pub dy: i32,
    /// Visible part of the window, in pixmap coordinates
    pub clip: Vec<Rect>,
}

/// The server's window tree below a redirected window, as seen by
/// `backend::region` (ids are X window ids; `root` has no parent)
struct Tree<'a> {
    server: &'a Server,
    root: u32,
}

impl ClipTree for Tree<'_> {
    fn clip_node(&self, id: usize) -> Option<ClipNode> {
        let w = Window::new(id as u32);
        let info = self.server.window_info.get(&w)?;
        let parent = (id as u32 != self.root).then(|| info.parent.id().get() as usize);
        let stack = self
            .server
            .children
            .get(&info.parent)
            .and_then(|v| v.iter().position(|c| *c == w))
            .unwrap_or(0) as i64;
        Some(ClipNode {
            parent,
            x: info.x as i32,
            y: info.y as i32,
            width: info.width as i32,
            height: info.height as i32,
            border_width: info.border_width as i32,
            mapped: info.mapped,
            input_only: info.class == WindowClass::InputOnly,
            stack,
        })
    }

    fn clip_children(&self, id: usize) -> Vec<usize> {
        self.server
            .children
            .get(&Window::new(id as u32))
            .map(|v| v.iter().map(|c| c.id().get() as usize).collect())
            .unwrap_or_default()
    }
}

/// Redirection mode of a window (Some(true) = Manual), by itself or by
/// its parent; None when it is not redirected
fn redirect_mode(server: &Server, window: u32) -> Option<bool> {
    let st = &server.ext.composite;
    if st.redirects.is_empty() {
        return None;
    }
    let info = server.window_info.get(&Window::new(window))?;
    // Never redirected: InputOnly windows and the overlay window
    if info.class == WindowClass::InputOnly || st.overlay == Some(window) {
        return None;
    }
    let parent = info.parent.id().get();
    let mut mode = None;
    for list in [
        st.redirects.get(&(window, false)),
        st.redirects.get(&(parent, true)),
    ]
    .into_iter()
    .flatten()
    {
        let manual = list.iter().any(|(_, u)| *u == MANUAL);
        mode = Some(mode.unwrap_or(false) || manual);
    }
    mode
}

/// Whether the native window of `window` must be hidden: the window is
/// redirected manually or one of its ancestors is redirected
pub fn hidden(server: &Server, window: Window) -> bool {
    if server.ext.composite.redirects.is_empty() {
        return false;
    }
    let w = window.id().get();
    if redirect_mode(server, w) == Some(true) {
        return true;
    }
    let root = server.root_window();
    let mut cur = window;
    for _ in 0..4096 {
        let Some(parent) = server.window_info.get(&cur).map(|i| i.parent) else {
            return false;
        };
        if parent == root || parent == Window::NONE {
            return false;
        }
        if redirect_mode(server, parent.id().get()).is_some() {
            return true;
        }
        cur = parent;
    }
    false
}

/// Whether `window` owns a backing pixmap
pub(crate) fn has_backing(server: &Server, window: Window) -> bool {
    server
        .ext
        .composite
        .backings
        .contains_key(&window.id().get())
}

/// Whether `window` is drawn into a backing pixmap (it or an ancestor is
/// redirected and viewable)
pub(crate) fn in_redirected_hierarchy(server: &Server, window: Window) -> bool {
    backing_root(server, window.id().get()).is_some()
}

/// Nearest ancestor-or-self of `window` owning a backing pixmap
fn backing_root(server: &Server, window: u32) -> Option<u32> {
    let st = &server.ext.composite;
    if st.backings.is_empty() {
        return None;
    }
    let mut cur = Window::new(window);
    for _ in 0..4096 {
        if st.backings.contains_key(&cur.id().get()) {
            return Some(cur.id().get());
        }
        cur = server.window_info.get(&cur)?.parent;
    }
    None
}

/// Where drawing into `window` lands, if it belongs to a redirected
/// hierarchy: the backing pixmap, the offset of the window's interior and
/// its visible part (`area` of the window). `write` marks the pixmap as
/// drawn (automatic redirection copies it back).
pub(crate) fn target(server: &Server, window: u32, area: Area, write: bool) -> Option<Retarget> {
    let root = backing_root(server, window)?;
    let t = target_in(server, root, window, area)?;
    if write {
        server.ext.composite.backings[&root].dirty.set(true);
    }
    Some(t)
}

/// `target` in the backing pixmap of `root` (an ancestor-or-self of
/// `window` owning one)
fn target_in(server: &Server, root: u32, window: u32, area: Area) -> Option<Retarget> {
    let b = server.ext.composite.backings.get(&root)?;
    let tree = Tree { server, root };
    let (ox, oy) = region::interior_origin(&tree, window as usize)?;
    let bw = b.border as i32;
    let clip = region::visible_region(&tree, window as usize, area)
        .into_iter()
        .map(|r| r.translate(bw, bw))
        .collect();
    Some(Retarget {
        pixmap: b.pixmap,
        dx: ox + bw,
        dy: oy + bw,
        clip,
    })
}

/// A region as core clip rectangles
pub(crate) fn to_rectangles(region: &[Rect]) -> Vec<Rectangle> {
    let c16 = |v: i32| v.clamp(i16::MIN as i32, i16::MAX as i32) as i16;
    let cu16 = |v: i32| v.clamp(0, u16::MAX as i32) as u16;
    region
        .iter()
        .filter(|r| !r.is_empty())
        .map(|r| Rectangle {
            x: c16(r.x),
            y: c16(r.y),
            width: cu16(r.w),
            height: cu16(r.h),
        })
        .collect()
}

/// How an area of a backing pixmap is painted
#[derive(Debug, Clone, Copy)]
enum Fill {
    Pixel(u32),
    /// Backend pixmap tiled with its origin at (x, y)
    Tile(usize, i32, i32),
}

fn fill(server: &mut Server, pixmap: usize, rects: &[Rect], how: Fill) {
    let rects = to_rectangles(rects);
    if rects.is_empty() {
        return;
    }
    let mut gc = BackendGC::default();
    match how {
        Fill::Pixel(p) => gc.foreground = p,
        Fill::Tile(tile, x, y) => {
            gc.fill_style = FillStyle::Tiled;
            gc.tile = Some(tile);
            gc.ts_x_origin = x as i16;
            gc.ts_y_origin = y as i16;
        }
    }
    if let Err(e) = server
        .backend
        .fill_rectangles(BackendDrawable::Pixmap(pixmap), &gc, &rects)
    {
        log::debug!("COMPOSITE: cannot paint a backing pixmap: {}", e);
    }
}

/// The background of `window` as painted in a backing pixmap (None: the
/// window has no background)
fn background_fill(server: &Server, window: u32) -> Option<Fill> {
    let mut cur = window;
    for _ in 0..4096 {
        let bg = server
            .ext
            .composite
            .backgrounds
            .get(&cur)
            .copied()
            .unwrap_or(Background::None);
        match bg {
            Background::None => return None,
            Background::Pixel(p) => return Some(Fill::Pixel(p)),
            Background::Pixmap(xid) => {
                let tile = server.pixmaps.get(&xid).copied()?;
                let t = target(server, cur, Area::IncludeInferiors, false)?;
                return Some(Fill::Tile(tile, t.dx, t.dy));
            }
            Background::ParentRelative => {
                cur = server.window_info.get(&Window::new(cur))?.parent.id().get();
            }
        }
    }
    None
}

/// Paint the background of `window` over its visible part (within
/// `within`, in window coordinates, if given); returns the painted region
/// in window coordinates
fn paint_background(server: &mut Server, window: u32, within: Option<Rect>) -> Vec<Rect> {
    let Some(t) = target(server, window, Area::ClipByChildren, true) else {
        return Vec::new();
    };
    let clip = match within {
        Some(r) => region::intersect(&t.clip, &r.translate(t.dx, t.dy)),
        None => t.clip,
    };
    if let Some(how) = background_fill(server, window) {
        fill(server, t.pixmap, &clip, how);
    }
    clip.into_iter()
        .map(|r| r.translate(-t.dx, -t.dy))
        .collect()
}

/// Paint the border of `window` (in the backing pixmap it belongs to)
fn paint_border(server: &mut Server, window: u32) {
    let Some(info) = server.window_info.get(&Window::new(window)) else {
        return;
    };
    let (w, h, bw) = (
        info.width as i32,
        info.height as i32,
        info.border_width as i32,
    );
    if bw == 0 || info.class == WindowClass::InputOnly {
        return;
    }
    let how = info
        .border_pixmap
        .and_then(|p| server.pixmaps.get(&p))
        .copied();
    let pixel = info.border_pixel.unwrap_or(0);
    let Some(t) = target(server, window, Area::Border, true) else {
        return;
    };
    let rects = if server.ext.composite.backings.contains_key(&window) {
        let outer = Rect::new(0, 0, w + 2 * bw, h + 2 * bw);
        region::subtract(&[outer], &Rect::new(bw, bw, w, h))
    } else {
        t.clip
    };
    let how = match how {
        Some(tile) => Fill::Tile(tile, t.dx, t.dy),
        None => Fill::Pixel(pixel),
    };
    fill(server, t.pixmap, &rects, how);
}

/// `window` and its inferiors, parents first
fn preorder(server: &Server, window: u32) -> Vec<u32> {
    let mut out = Vec::new();
    let mut stack = vec![Window::new(window)];
    while let Some(w) = stack.pop() {
        out.push(w.id().get());
        if let Some(children) = server.children.get(&w) {
            stack.extend(children.iter().rev());
        }
        if out.len() > 1 << 20 {
            break;
        }
    }
    out
}

/// Paint the borders and backgrounds of `window` and its inferiors in the
/// backing pixmaps they belong to
fn paint_subtree(server: &mut Server, window: u32) {
    for w in preorder(server, window) {
        if backing_root(server, w).is_none() {
            continue;
        }
        paint_border(server, w);
        paint_background(server, w, None);
    }
}

/// Send Expose for the visible part of every window in the subtree
fn expose_subtree(server: &mut Server, window: u32) {
    for w in preorder(server, window) {
        if !server.is_viewable(Window::new(w)) {
            continue;
        }
        let Some(info) = server.window_info.get(&Window::new(w)) else {
            continue;
        };
        if info.class == WindowClass::InputOnly {
            continue;
        }
        let ev = encode_expose_event(Window::new(w), 0, 0, info.width, info.height, 0);
        server.deliver_to_selectors(Window::new(w), event_mask::EXPOSURE, ev);
    }
}

/// An area of `window` (window coordinates) lost its contents in the
/// backing pixmap: repaint the backgrounds of `window` and its inferiors
/// there and send Expose to the inferiors (the caller exposes `window`)
fn expose_area(server: &mut Server, window: u32, area: Rect) {
    let Some(root) = backing_root(server, window) else {
        return;
    };
    let Some(base) = target_in(server, root, window, Area::IncludeInferiors) else {
        return;
    };
    let px_area = area.translate(base.dx, base.dy);
    for w in preorder(server, window) {
        if backing_root(server, w) != Some(root) {
            continue;
        }
        let Some(t) = target_in(server, root, w, Area::ClipByChildren) else {
            continue;
        };
        let local = px_area.translate(-t.dx, -t.dy);
        let painted = paint_background(server, w, Some(local));
        if w == window || painted.is_empty() {
            continue;
        }
        let n = painted.len();
        for (i, r) in painted.into_iter().enumerate() {
            let ev = encode_expose_event(
                Window::new(w),
                r.x.max(0) as u16,
                r.y.max(0) as u16,
                r.w as u16,
                r.h as u16,
                (n - 1 - i) as u16,
            );
            server.deliver_to_selectors(Window::new(w), event_mask::EXPOSURE, ev);
        }
    }
}

/// ClearArea of a window in a redirected hierarchy: paint its background
/// in the backing pixmap (width/height 0 extend to the window's edge).
/// Returns false for windows drawn natively.
pub(crate) fn clear_area(
    server: &mut Server,
    window: Window,
    x: i16,
    y: i16,
    width: u16,
    height: u16,
) -> bool {
    let w = window.id().get();
    let Some(info) = server.window_info.get(&window) else {
        return false;
    };
    if backing_root(server, w).is_none() {
        return false;
    }
    let (x, y) = (x as i32, y as i32);
    let width = match width {
        0 => info.width as i32 - x,
        n => n as i32,
    };
    let height = match height {
        0 => info.height as i32 - y,
        n => n as i32,
    };
    paint_background(server, w, Some(Rect::new(x, y, width, height)));
    true
}

/// Free a backend pixmap that was a backing pixmap, unless named pixmaps
/// or RENDER pictures still use it
fn release_pixmap(server: &mut Server, pixmap: usize) {
    if server
        .ext
        .composite
        .named
        .values()
        .any(|(_, p)| *p == pixmap)
    {
        return;
    }
    if super::render::keep_pixmap(server, pixmap) {
        return;
    }
    if let Err(e) = server.backend.free_pixmap(pixmap) {
        log::debug!("COMPOSITE: cannot free a backing pixmap: {}", e);
    }
}

/// A pixmap X id is being freed (FreePixmap or client cleanup): returns
/// true when its backend pixmap must stay alive because it is the backing
/// pixmap of a window or another named pixmap shares it
pub(crate) fn keep_pixmap(server: &mut Server, pixmap: u32, backend: usize) -> bool {
    let st = &mut server.ext.composite;
    if st.named.remove(&pixmap).is_none() {
        return false;
    }
    st.backings.values().any(|b| b.pixmap == backend)
        || st.named.values().any(|(_, p)| *p == backend)
}

/// Allocate the backing pixmaps of redirected viewable windows and release
/// those of windows that are no longer both; returns the windows that got
/// a new backing pixmap (their hierarchy is painted, not exposed)
fn sync_backings(server: &mut Server) -> Vec<u32> {
    let st = &server.ext.composite;
    if st.redirects.is_empty() && st.backings.is_empty() {
        return Vec::new();
    }
    let mut wanted: BTreeSet<u32> = BTreeSet::new();
    for &(w, sub) in st.redirects.keys() {
        if sub {
            if let Some(children) = server.children.get(&Window::new(w)) {
                wanted.extend(children.iter().map(|c| c.id().get()));
            }
        } else {
            wanted.insert(w);
        }
    }
    let wanted: Vec<(u32, bool)> = wanted
        .into_iter()
        .filter(|&w| server.is_viewable(Window::new(w)))
        .filter_map(|w| redirect_mode(server, w).map(|m| (w, m)))
        .collect();
    let keep: HashSet<u32> = wanted.iter().map(|(w, _)| *w).collect();
    let gone: Vec<u32> = server
        .ext
        .composite
        .backings
        .keys()
        .copied()
        .filter(|w| !keep.contains(w))
        .collect();
    for w in gone {
        if let Some(b) = server.ext.composite.backings.remove(&w) {
            release_pixmap(server, b.pixmap);
        }
    }
    let mut created = Vec::new();
    for (w, manual) in wanted {
        if let Some(b) = server.ext.composite.backings.get_mut(&w) {
            b.manual = manual;
            continue;
        }
        let Some(info) = server.window_info.get(&Window::new(w)) else {
            continue;
        };
        let bw = info.border_width;
        let (ow, oh) = (info.width + 2 * bw, info.height + 2 * bw);
        let pixmap = match server.backend.create_pixmap(ow.max(1), oh.max(1), 24) {
            Ok(p) => p,
            Err(e) => {
                log::warn!("COMPOSITE: cannot allocate a backing pixmap: {}", e);
                continue;
            }
        };
        server.ext.composite.backings.insert(
            w,
            Backing {
                pixmap,
                width: ow,
                height: oh,
                border: bw,
                manual,
                dirty: Cell::new(true),
            },
        );
        created.push(w);
    }
    // Outer hierarchies first, so inner ones are painted last
    created.sort_by_key(|&w| depth(server, w));
    for &w in &created {
        paint_subtree(server, w);
    }
    created
}

fn depth(server: &Server, window: u32) -> usize {
    let mut d = 0;
    let mut cur = Window::new(window);
    while let Some(info) = server.window_info.get(&cur) {
        if d > 4096 || info.parent == Window::NONE {
            break;
        }
        d += 1;
        cur = info.parent;
    }
    d
}

/// Hide or show the native windows of `window`'s mapped hierarchy as the
/// redirections now require
fn update_native(server: &mut Server, window: u32) {
    for w in preorder(server, window) {
        let mapped = server
            .window_info
            .get(&Window::new(w))
            .is_some_and(|i| i.mapped);
        let Some(&native) = server.windows.get(&Window::new(w)) else {
            continue;
        };
        let hide = mapped && hidden(server, Window::new(w));
        let was = server.ext.composite.hidden.contains(&w);
        if hide == was {
            continue;
        }
        if hide {
            server.ext.composite.hidden.insert(w);
        } else {
            server.ext.composite.hidden.remove(&w);
            if !mapped {
                continue;
            }
        }
        if let Err(e) = server.backend.set_window_redirected(native, hide) {
            log::debug!("COMPOSITE: set_window_redirected failed: {}", e);
        }
    }
}

/// Window from which pointer input reported on native window `base` is
/// hit-tested: input on the overlay window goes through it to the
/// (natively hidden) redirected windows below when its input shape lets
/// it, so it is hit-tested from the root
pub(crate) fn input_base(server: &Server, base: Window) -> Window {
    if server.ext.composite.overlay == Some(base.id().get()) {
        server.root_window()
    } else {
        base
    }
}

/// MapWindow: whether the native window must stay hidden (the caller then
/// does not map it natively)
pub fn map_hidden(server: &mut Server, window: Window) -> bool {
    let hide = hidden(server, window);
    if hide {
        server.ext.composite.hidden.insert(window.id().get());
    }
    hide
}

/// A window was mapped (before its Expose events are sent): allocate the
/// backing pixmaps of newly viewable redirected windows, hide the native
/// windows of redirected hierarchies and paint what became visible
pub fn window_mapped(server: &mut Server, window: Window) {
    let st = &server.ext.composite;
    if st.redirects.is_empty() && st.backings.is_empty() {
        return;
    }
    let w = window.id().get();
    sync_backings(server);
    update_native(server, w);
    if server.is_viewable(window) && backing_root(server, w).is_some() {
        paint_subtree(server, w);
    }
}

/// A window was unmapped; `rect` is its former outer rectangle in its
/// parent's coordinates (x, y, width, height)
pub fn window_unmapped(server: &mut Server, parent: Window, rect: (i32, i32, i32, i32)) {
    let st = &server.ext.composite;
    if st.redirects.is_empty() && st.backings.is_empty() {
        return;
    }
    sync_backings(server);
    let p = parent.id().get();
    if server.is_viewable(parent) && backing_root(server, p).is_some() {
        expose_area(server, p, Rect::new(rect.0, rect.1, rect.2, rect.3));
    }
}

/// A window was configured (`old` = its state before; `moved` = the
/// children its resize moved or unmapped by win-gravity, with their
/// previous state):
/// reallocate its backing pixmap if it has one and was resized (keeping
/// the contents by bit-gravity and the children's contents), and
/// repaint/expose what moved inside a redirected hierarchy
pub fn window_configured(
    server: &mut Server,
    window: Window,
    old: &WindowInfo,
    restacked: bool,
    gravitated: &[(Window, WindowInfo)],
) {
    let st = &server.ext.composite;
    if st.backings.is_empty() {
        return;
    }
    let w = window.id().get();
    let Some(new) = server.window_info.get(&window).cloned() else {
        return;
    };
    let moved = new.x != old.x || new.y != old.y;
    let resized =
        new.width != old.width || new.height != old.height || new.border_width != old.border_width;
    if !(moved || resized || restacked) {
        return;
    }
    let own = server.ext.composite.backings.contains_key(&w);
    if own && resized {
        resize_backing(server, w, old, &new, gravitated);
    }
    if own {
        if let Some(b) = server.ext.composite.backings.get(&w) {
            b.dirty.set(true);
        }
    }
    let parent = new.parent.id().get();
    if !server.is_viewable(window) || backing_root(server, parent).is_none() {
        return;
    }
    // Inside a redirected hierarchy: the old area is exposed, the window
    // is painted at its new place
    let bw2 = 2 * old.border_width as i32;
    let old_rect = Rect::new(
        old.x as i32,
        old.y as i32,
        old.width as i32 + bw2,
        old.height as i32 + bw2,
    );
    // Moved or resized (not restacked) in its parent's backing pixmap: the
    // window keeps what it showed, like the owner of a backing pixmap
    if !own && !restacked && keep_contents(server, w, old, &new, gravitated) {
        let new_rect = Rect::new(
            new.x as i32,
            new.y as i32,
            new.width as i32 + 2 * new.border_width as i32,
            new.height as i32 + 2 * new.border_width as i32,
        );
        let left = region::subtract(&[old_rect], &new_rect);
        for r in &left {
            expose_area(server, parent, *r);
        }
        expose_own(server, parent, &left);
        return;
    }
    expose_area(server, parent, old_rect);
    expose_own(server, parent, &[old_rect]);
    if !own {
        paint_subtree(server, w);
        expose_subtree(server, w);
    }
}

/// Former outer rectangles (parent coordinates) of the children a resize
/// unmapped (win-gravity Unmap): in `gravitated`, mapped before and not now.
/// Their area in the parent is not kept: it is repainted and exposed.
fn unmapped_children(server: &Server, gravitated: &[(Window, WindowInfo)]) -> Vec<Rect> {
    gravitated
        .iter()
        .filter(|(c, before)| before.mapped && server.window_info.get(c).is_some_and(|i| !i.mapped))
        .map(|(_, b)| {
            let b2 = 2 * b.border_width as i32;
            Rect::new(
                b.x as i32,
                b.y as i32,
                b.width as i32 + b2,
                b.height as i32 + b2,
            )
        })
        .collect()
}

/// Send Expose to `window` (in a redirected hierarchy) for the visible
/// part of `area` (window coordinates)
fn expose_own(server: &mut Server, window: u32, area: &[Rect]) {
    if !server.is_viewable(Window::new(window)) {
        return;
    }
    let Some(t) = target(server, window, Area::ClipByChildren, false) else {
        return;
    };
    let visible: Vec<Rect> = t.clip.iter().map(|r| r.translate(-t.dx, -t.dy)).collect();
    let exposed = region::intersect_regions(&visible, area);
    let n = exposed.len();
    for (i, r) in exposed.into_iter().enumerate() {
        let ev = encode_expose_event(
            Window::new(window),
            r.x.max(0) as u16,
            r.y.max(0) as u16,
            r.w as u16,
            r.h as u16,
            (n - 1 - i) as u16,
        );
        server.deliver_to_selectors(Window::new(window), event_mask::EXPOSURE, ev);
    }
}

/// Position and size fields of a window (x, y, width, height, border)
type Geometry = (i16, i16, u16, u16, u16);

fn set_geometry(server: &mut Server, window: Window, g: Geometry) -> Option<Geometry> {
    let i = server.window_info.get_mut(&window)?;
    let before = (i.x, i.y, i.width, i.height, i.border_width);
    (i.x, i.y, i.width, i.height, i.border_width) = g;
    Some(before)
}

/// Where a window shows in a backing pixmap: its border and its interior
/// with the inferiors (pixmap coordinates), and its interior origin
fn outer_target(server: &Server, root: u32, window: u32) -> (Vec<Rect>, (i32, i32)) {
    let mut clip = Vec::new();
    let mut origin = (0, 0);
    for area in [Area::Border, Area::IncludeInferiors] {
        if let Some(t) = target_in(server, root, window, area) {
            clip.extend(t.clip);
            origin = (t.dx, t.dy);
        }
    }
    (clip, origin)
}

/// A window that does not own the backing pixmap it is drawn into was
/// moved or resized (`old`: its state before, `gravitated`: its children
/// moved by win-gravity, with their state before; the window tree already
/// has the new state). Keep what it showed: its own contents where its
/// bit-gravity puts them (none with Forget on a resize), each child's
/// contents (inferiors included) where it moved. Only what was not kept is
/// repainted, and exposed for the inferiors and for the window itself
/// within the area of its old contents (ConfigureWindow exposes the
/// rest). The caller exposes the parent area the window left. False: the
/// contents could not be kept (the caller repaints everything).
fn keep_contents(
    server: &mut Server,
    window: u32,
    old: &WindowInfo,
    new: &WindowInfo,
    gravitated: &[(Window, WindowInfo)],
) -> bool {
    let Some(root) = backing_root(server, window) else {
        return false;
    };
    let Some(pixmap) = server.ext.composite.backings.get(&root).map(|b| b.pixmap) else {
        return false;
    };
    let resized = (old.width, old.height) != (new.width, new.height);
    let wid = Window::new(window);
    let children: Vec<u32> = server
        .children
        .get(&wid)
        .map(|v| v.iter().map(|c| c.id().get()).collect())
        .unwrap_or_default();

    // The regions before the change: put the old geometry back for a while
    let new_geometry = (new.x, new.y, new.width, new.height, new.border_width);
    set_geometry(
        server,
        wid,
        (old.x, old.y, old.width, old.height, old.border_width),
    );
    let mut moved_back = Vec::new();
    for (c, before) in gravitated {
        if let Some(i) = server.window_info.get_mut(c) {
            moved_back.push((*c, i.x, i.y));
            (i.x, i.y) = (before.x, before.y);
        }
    }
    let own_before = target_in(server, root, window, Area::ClipByChildren);
    let all_before = target_in(server, root, window, Area::IncludeInferiors);
    let children_before: Vec<(Vec<Rect>, (i32, i32))> = children
        .iter()
        .map(|&c| outer_target(server, root, c))
        .collect();
    for (c, x, y) in moved_back {
        if let Some(i) = server.window_info.get_mut(&c) {
            (i.x, i.y) = (x, y);
        }
    }
    set_geometry(server, wid, new_geometry);
    let (Some(mut own_before), Some(all_before)) = (own_before, all_before) else {
        return false;
    };
    // What children unmapped by the resize showed is not the window's own
    let gone: Vec<Rect> = unmapped_children(server, gravitated)
        .iter()
        .map(|r| r.translate(own_before.dx, own_before.dy))
        .collect();
    own_before.clip = region::subtract_region(&own_before.clip, &gone);

    // Snapshot of the old contents (bounding box of the visible interior)
    let Some(bbox) = all_before.clip.iter().copied().reduce(|a, b| {
        let (x0, y0) = (a.x.min(b.x), a.y.min(b.y));
        let (x1, y1) = (a.right().max(b.right()), a.bottom().max(b.bottom()));
        Rect::new(x0, y0, x1 - x0, y1 - y0)
    }) else {
        return false;
    };
    let snap = match server
        .backend
        .create_pixmap(bbox.w as u16, bbox.h as u16, 24)
    {
        Ok(p) => p,
        Err(e) => {
            log::debug!("COMPOSITE: cannot keep the contents of a window: {}", e);
            return false;
        }
    };
    let c16 = |v: i32| v.clamp(i16::MIN as i32, i16::MAX as i32) as i16;
    if let Err(e) = server.backend.copy_area(
        BackendDrawable::Pixmap(pixmap),
        BackendDrawable::Pixmap(snap),
        &BackendGC::default(),
        c16(bbox.x),
        c16(bbox.y),
        bbox.w as u16,
        bbox.h as u16,
        0,
        0,
    ) {
        log::debug!("COMPOSITE: cannot keep the contents of a window: {}", e);
        let _ = server.backend.free_pixmap(snap);
        return false;
    }
    // Copy `region` (old pixmap coordinates) moved by `shift`, within
    // `visible` (new pixmap coordinates); returns what was copied
    let copy = |server: &mut Server, region: &[Rect], shift: (i32, i32), visible: &[Rect]| {
        let moved: Vec<Rect> = region
            .iter()
            .map(|r| r.translate(shift.0, shift.1))
            .collect();
        let dst = region::intersect_regions(&moved, visible);
        if dst.is_empty() {
            return dst;
        }
        let gc = BackendGC {
            clip_rectangles: Some(to_rectangles(&dst)),
            ..Default::default()
        };
        if let Err(e) = server.backend.copy_area(
            BackendDrawable::Pixmap(snap),
            BackendDrawable::Pixmap(pixmap),
            &gc,
            0,
            0,
            bbox.w as u16,
            bbox.h as u16,
            c16(bbox.x + shift.0),
            c16(bbox.y + shift.1),
        ) {
            log::debug!("COMPOSITE: cannot keep the contents of a window: {}", e);
        }
        dst
    };

    let Some(own_now) = target_in(server, root, window, Area::ClipByChildren) else {
        let _ = server.backend.free_pixmap(snap);
        return false;
    };
    let moved = (own_now.dx - own_before.dx, own_now.dy - own_before.dy);
    let gravity = if resized {
        crate::server::dispatch::gravity_offset(
            new.bit_gravity,
            (old.width, old.height),
            (new.width, new.height),
            crate::server::dispatch::static_offset(old, new),
        )
    } else {
        Some((0, 0))
    };
    let mut kept = Vec::new();
    if let Some((gx, gy)) = gravity {
        let shift = (moved.0 + gx, moved.1 + gy);
        kept.extend(copy(server, &own_before.clip, shift, &own_now.clip));
    }
    for (&c, (before, origin_before)) in children.iter().zip(children_before) {
        if before.is_empty() {
            continue;
        }
        let (now, origin_now) = outer_target(server, root, c);
        let shift = (
            origin_now.0 - origin_before.0,
            origin_now.1 - origin_before.1,
        );
        kept.extend(copy(server, &before, shift, &now));
    }
    let _ = server.backend.free_pixmap(snap);

    // Repaint what was not kept; expose it
    paint_border(server, window);
    let old_contents = match gravity {
        Some((gx, gy)) if resized => Some(Rect::new(gx, gy, old.width as i32, old.height as i32)),
        Some(_) => Some(Rect::new(0, 0, new.width as i32, new.height as i32)),
        None => None,
    };
    for u in preorder(server, window) {
        if backing_root(server, u) != Some(root) {
            continue;
        }
        if u != window {
            let border = target_in(server, root, u, Area::Border)
                .map(|t| region::subtract_region(&t.clip, &kept))
                .unwrap_or_default();
            if !border.is_empty() {
                paint_border(server, u);
            }
        }
        let Some(t) = target_in(server, root, u, Area::ClipByChildren) else {
            continue;
        };
        let lost = region::subtract_region(&t.clip, &kept);
        if lost.is_empty() {
            continue;
        }
        if let Some(how) = background_fill(server, u) {
            fill(server, t.pixmap, &lost, how);
        }
        let mut exposed: Vec<Rect> = lost.iter().map(|r| r.translate(-t.dx, -t.dy)).collect();
        if u == window {
            exposed = match old_contents {
                Some(area) => region::intersect(&exposed, &area),
                None => Vec::new(),
            };
        }
        let n = exposed.len();
        for (i, r) in exposed.into_iter().enumerate() {
            let ev = encode_expose_event(
                Window::new(u),
                r.x.max(0) as u16,
                r.y.max(0) as u16,
                r.w as u16,
                r.h as u16,
                (n - 1 - i) as u16,
            );
            server.deliver_to_selectors(Window::new(u), event_mask::EXPOSURE, ev);
        }
    }
    if let Some(b) = server.ext.composite.backings.get(&root) {
        b.dirty.set(true);
    }
    true
}

fn resize_backing(
    server: &mut Server,
    window: u32,
    old: &WindowInfo,
    new: &WindowInfo,
    moved: &[(Window, WindowInfo)],
) {
    let bw = new.border_width;
    let (ow, oh) = (new.width + 2 * bw, new.height + 2 * bw);
    let pixmap = match server.backend.create_pixmap(ow.max(1), oh.max(1), 24) {
        Ok(p) => p,
        Err(e) => {
            log::warn!("COMPOSITE: cannot reallocate a backing pixmap: {}", e);
            return;
        }
    };
    let Some(b) = server.ext.composite.backings.get_mut(&window) else {
        return;
    };
    let old_pixmap = std::mem::replace(&mut b.pixmap, pixmap);
    let old_bw = std::mem::replace(&mut b.border, bw) as i32;
    b.width = ow;
    b.height = oh;
    let bw = bw as i32;
    paint_subtree(server, window);

    // Mapped children: outer rectangle before (in the old pixmap) and now
    // (in the new one), bottom-most first
    let children: Vec<(u32, Rect, Rect)> = server
        .children
        .get(&Window::new(window))
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|c| {
            let info = server.window_info.get(&c)?;
            if !info.mapped || info.class == WindowClass::InputOnly {
                return None;
            }
            let before = moved.iter().find(|(m, _)| *m == c).map_or(info, |(_, i)| i);
            let size = |i: &WindowInfo| {
                let b2 = 2 * i.border_width as i32;
                (i.width as i32 + b2, i.height as i32 + b2)
            };
            let (w0, h0) = size(before);
            let (w1, h1) = size(info);
            Some((
                c.id().get(),
                Rect::new(before.x as i32 + old_bw, before.y as i32 + old_bw, w0, h0),
                Rect::new(info.x as i32 + bw, info.y as i32 + bw, w1, h1),
            ))
        })
        .collect();

    let copy = |server: &mut Server, clip: &[Rect], src: Rect, dst: (i32, i32)| {
        if clip.is_empty() || src.is_empty() {
            return;
        }
        let gc = BackendGC {
            clip_rectangles: Some(to_rectangles(clip)),
            ..Default::default()
        };
        let c16 = |v: i32| v.clamp(i16::MIN as i32, i16::MAX as i32) as i16;
        if let Err(e) = server.backend.copy_area(
            BackendDrawable::Pixmap(old_pixmap),
            BackendDrawable::Pixmap(pixmap),
            &gc,
            c16(src.x),
            c16(src.y),
            src.w as u16,
            src.h as u16,
            c16(dst.0),
            c16(dst.1),
        ) {
            log::debug!("COMPOSITE: cannot keep the contents on resize: {}", e);
        }
    };

    // The window's own contents follow its bit gravity (Forget: the
    // window is exposed by ConfigureWindow): only what was the window's
    // own (not its children's) lands where the window is visible now
    let offset = crate::server::dispatch::gravity_offset(
        new.bit_gravity,
        (old.width, old.height),
        (new.width, new.height),
        crate::server::dispatch::static_offset(old, new),
    );
    if let Some((x, y)) = offset {
        let interior = Rect::new(old_bw, old_bw, old.width as i32, old.height as i32);
        // Children unmapped by the resize do not leave their pixels
        let gone = unmapped_children(server, moved);
        let own: Vec<Rect> = children
            .iter()
            .map(|(_, before, _)| *before)
            .chain(gone.iter().map(|r| r.translate(old_bw, old_bw)))
            .collect();
        let (dx, dy) = (bw + x - old_bw, bw + y - old_bw);
        let src: Vec<Rect> = region::subtract_region(&[interior], &own)
            .into_iter()
            .map(|r| r.translate(dx, dy))
            .collect();
        let visible = target_in(server, window, window, Area::ClipByChildren)
            .map(|t| t.clip)
            .unwrap_or_default();
        let clip = region::intersect_regions(&src, &visible);
        copy(server, &clip, interior, (bw + x, bw + y));
        // Their area (repainted with the background) is exposed
        let lost: Vec<Rect> = gone.iter().map(|r| r.translate(x, y)).collect();
        expose_own(server, window, &lost);
    }
    // The children keep their contents where their win gravity put them
    for (c, before, now) in children {
        let mut clip = Vec::new();
        for area in [Area::Border, Area::IncludeInferiors] {
            if let Some(t) = target_in(server, window, c, area) {
                clip.extend(t.clip);
            }
        }
        copy(server, &clip, before, (now.x, now.y));
    }
    release_pixmap(server, old_pixmap);
}

/// After each request batch: copy the drawn backing pixmaps of
/// automatically redirected windows back (into the native window, or into
/// the enclosing backing pixmap), innermost first
pub fn flush(server: &mut Server) {
    if server.ext.composite.backings.is_empty() {
        return;
    }
    let mut copied = false;
    for _ in 0..64 {
        let mut dirty: Vec<u32> = server
            .ext
            .composite
            .backings
            .iter()
            .filter(|(_, b)| !b.manual && b.dirty.get())
            .map(|(w, _)| *w)
            .collect();
        if dirty.is_empty() {
            break;
        }
        dirty.sort_by_key(|&w| std::cmp::Reverse(depth(server, w)));
        for w in dirty {
            composite_back(server, w);
            copied = true;
        }
    }
    if copied {
        let _ = server.backend.flush();
    }
}

/// Copy the backing pixmap of automatically redirected `window` back
fn composite_back(server: &mut Server, window: u32) {
    let Some(b) = server.ext.composite.backings.get(&window) else {
        return;
    };
    b.dirty.set(false);
    let (pixmap, ow, oh, bw) = (b.pixmap, b.width, b.height, b.border as i32);
    let Some(info) = server.window_info.get(&Window::new(window)) else {
        return;
    };
    let (w, h, parent) = (info.width, info.height, info.parent.id().get());
    let src = BackendDrawable::Pixmap(pixmap);
    let result = match backing_root(server, parent) {
        Some(outer) => {
            let Some(inner) = target_in(server, outer, window, Area::IncludeInferiors) else {
                return;
            };
            let border = target_in(server, outer, window, Area::Border)
                .map(|t| t.clip)
                .unwrap_or_default();
            let mut clip = inner.clip;
            clip.extend(border);
            if clip.is_empty() {
                return;
            }
            let gc = BackendGC {
                clip_rectangles: Some(to_rectangles(&clip)),
                ..Default::default()
            };
            let dst = server.ext.composite.backings[&outer].pixmap;
            server.ext.composite.backings[&outer].dirty.set(true);
            server.backend.copy_area(
                src,
                BackendDrawable::Pixmap(dst),
                &gc,
                0,
                0,
                ow,
                oh,
                (inner.dx - bw) as i16,
                (inner.dy - bw) as i16,
            )
        }
        None => {
            let Some(&native) = server.windows.get(&Window::new(window)) else {
                return;
            };
            server.backend.copy_area(
                src,
                BackendDrawable::Window(native),
                &BackendGC::default(),
                bw as i16,
                bw as i16,
                w,
                h,
                0,
                0,
            )
        }
    };
    if let Err(e) = result {
        log::debug!("COMPOSITE: automatic composite failed: {}", e);
    }
}

/// CreateWindow (`created`) / ChangeWindowAttributes: track the
/// background attribute and repaint a changed border inside a redirected
/// hierarchy. `values` is the value list of `mask`.
pub fn window_attributes(
    server: &mut Server,
    window: u32,
    created: bool,
    mask: u32,
    values: &[u8],
) {
    let value = |bit: u32| -> Option<u32> {
        if mask & (1 << bit) == 0 {
            return None;
        }
        let idx = (mask & ((1 << bit) - 1)).count_ones() as usize;
        Some(r32(values, idx * 4))
    };
    if !server.window_info.contains_key(&Window::new(window)) {
        return;
    }
    let st = &mut server.ext.composite;
    if created {
        // State left by a destroyed window with the same id
        st.backgrounds.remove(&window);
        st.hidden.remove(&window);
    }
    if let Some(p) = value(1) {
        st.backgrounds.insert(window, Background::Pixel(p));
    } else if let Some(p) = value(0) {
        let bg = match p {
            0 => Background::None,
            1 => Background::ParentRelative,
            p => Background::Pixmap(p),
        };
        st.backgrounds.insert(window, bg);
    }
    if mask & 0xc != 0 && backing_root(server, window).is_some() {
        paint_border(server, window);
    }
}

/// Drop the state of destroyed windows
pub fn retain_windows(server: &mut Server) {
    let root = server.root_window().id().get();
    let alive: HashSet<u32> = server.window_info.keys().map(|w| w.id().get()).collect();
    let ok = |w: &u32| *w == root || alive.contains(w);
    let st = &mut server.ext.composite;
    st.redirects.retain(|(w, _), _| ok(w));
    st.hidden.retain(ok);
    st.backgrounds.retain(|w, _| ok(w));
    for (w, _) in st.named.values_mut() {
        if !ok(w) {
            *w = 0;
        }
    }
    if st.overlay.is_some_and(|o| !ok(&o)) {
        st.overlay = None;
        st.overlay_clients.clear();
    }
    sync_backings(server);
}

/// Release the redirections and the overlay hold of a disconnected client
pub fn client_gone(server: &mut Server, client: u32) {
    let st = &mut server.ext.composite;
    let mut touched = Vec::new();
    for (key, v) in st.redirects.iter_mut() {
        let before = v.len();
        v.retain(|(c, _)| *c != client);
        if v.len() != before {
            touched.push(*key);
        }
    }
    st.redirects.retain(|_, v| !v.is_empty());
    redirection_changed(server, &touched);
    release_overlay(server, client);
}

/// The redirections of these (window, subwindows?) changed: update the
/// backing pixmaps and native windows, and expose what changed
fn redirection_changed(server: &mut Server, keys: &[(u32, bool)]) {
    if keys.is_empty() {
        return;
    }
    let mut affected = Vec::new();
    for &(w, sub) in keys {
        if sub {
            if let Some(children) = server.children.get(&Window::new(w)) {
                affected.extend(children.iter().map(|c| c.id().get()));
            }
        } else {
            affected.push(w);
        }
    }
    let before: HashMap<u32, bool> = affected
        .iter()
        .map(|&w| (w, server.ext.composite.backings.contains_key(&w)))
        .collect();
    // Newly redirected windows start with what their native windows show
    // (read before these are hidden)
    let mut kept = HashSet::new();
    for w in sync_backings(server) {
        kept.extend(copy_native_contents(server, w));
    }
    for &w in &affected {
        update_native(server, w);
        let now = server.ext.composite.backings.contains_key(&w);
        if before.get(&w) != Some(&now) {
            for x in preorder(server, w) {
                if !kept.contains(&x) {
                    expose_window(server, x);
                }
            }
        }
    }
}

/// Send Expose for the whole of a viewable InputOutput window
fn expose_window(server: &mut Server, window: u32) {
    let w = Window::new(window);
    if !server.is_viewable(w) {
        return;
    }
    let Some(info) = server.window_info.get(&w) else {
        return;
    };
    if info.class == WindowClass::InputOnly {
        return;
    }
    let ev = encode_expose_event(w, 0, 0, info.width, info.height, 0);
    server.deliver_to_selectors(w, event_mask::EXPOSURE, ev);
}

/// Copy what the native windows of the hierarchy drawn into the backing
/// pixmap of `root` show into it (GetImage of each native window, PutImage
/// into its visible part); returns the windows whose contents were kept.
/// Native windows that are hidden or cannot be read are left out (the
/// caller exposes them).
fn copy_native_contents(server: &mut Server, root: u32) -> Vec<u32> {
    let mut kept = Vec::new();
    for w in preorder(server, root) {
        if backing_root(server, w) != Some(root) || server.ext.composite.hidden.contains(&w) {
            continue;
        }
        let Some(info) = server.window_info.get(&Window::new(w)) else {
            continue;
        };
        if !server.is_viewable(Window::new(w)) || info.class == WindowClass::InputOnly {
            continue;
        }
        let (width, height) = (info.width, info.height);
        let Some(&native) = server.windows.get(&Window::new(w)) else {
            continue;
        };
        let Some(t) = target_in(server, root, w, Area::ClipByChildren) else {
            continue;
        };
        if t.clip.is_empty() || width == 0 || height == 0 {
            kept.push(w);
            continue;
        }
        let image =
            server
                .backend
                .get_image(BackendDrawable::Window(native), 0, 0, width, height, !0, 2);
        let (depth, _, data) = match image {
            Ok(image) => image,
            Err(e) => {
                log::debug!("COMPOSITE: cannot read a redirected window: {}", e);
                continue;
            }
        };
        let gc = BackendGC {
            clip_rectangles: Some(to_rectangles(&t.clip)),
            ..Default::default()
        };
        let c16 = |v: i32| v.clamp(i16::MIN as i32, i16::MAX as i32) as i16;
        match server.backend.put_image(
            BackendDrawable::Pixmap(t.pixmap),
            &gc,
            width,
            height,
            c16(t.dx),
            c16(t.dy),
            depth,
            2,
            &data,
        ) {
            Ok(()) => kept.push(w),
            Err(e) => log::debug!("COMPOSITE: cannot keep a redirected window: {}", e),
        }
    }
    kept
}

fn release_overlay(server: &mut Server, client: u32) {
    let st = &mut server.ext.composite;
    if !st.overlay_clients.remove(&client) || !st.overlay_clients.is_empty() {
        return;
    }
    if let Some(overlay) = st.overlay.take() {
        if let Err(e) = server.destroy_window(Window::new(overlay)) {
            log::warn!("COMPOSITE: failed to destroy the overlay window: {}", e);
        }
    }
}

fn get_overlay(server: &mut Server, client: u32) -> u32 {
    if let Some(o) = server.ext.composite.overlay {
        server.ext.composite.overlay_clients.insert(client);
        return o;
    }
    let id = server.allocate_id();
    // Set first: the overlay is never redirected, even while it is mapped
    server.ext.composite.overlay = Some(id);
    let root = server.root_window();
    let si = server.get_screen_info();
    let attrs = crate::server::dispatch::WindowAttributes {
        override_redirect: Some(true),
        ..Default::default()
    };
    let created = server
        .create_window(
            0,
            Window::new(id),
            root,
            0,
            0,
            si.width,
            si.height,
            0,
            WindowClass::InputOutput,
            si.root_visual,
            &attrs,
        )
        .and_then(|_| server.map_window(Window::new(id), 0));
    if let Err(e) = created {
        log::warn!("COMPOSITE: failed to create the overlay window: {}", e);
    }
    server.ext.composite.overlay_clients.insert(client);
    id
}

/// Handle a COMPOSITE request (except CreateRegionFromBorderClip, handled
/// with XFIXES). Replies/errors are appended to `out`.
pub fn handle(
    server: &mut Server,
    client: u32,
    minor: u8,
    seq: u16,
    data: &[u8],
    out: &mut Vec<u8>,
) {
    let bad = |code: u8, val: u32| error(code, seq, val, minor as u16, COMPOSITE_MAJOR);
    let root = server.root_window().id().get();
    let exists = |s: &Server, w: u32| w == root || s.window_info.contains_key(&Window::new(w));
    match minor {
        0 => {
            // QueryVersion
            let mut b = Buf::reply(0, seq);
            b.u32(0).u32(4);
            out.extend(b.finish_reply());
        }
        1..=4 => {
            // Redirect/Unredirect Window/Subwindows: window, update
            let (window, update) = (r32(data, 0), r8(data, 4));
            if !exists(server, window) {
                return out.extend(bad(err::BAD_WINDOW, window));
            }
            if update > MANUAL {
                return out.extend(bad(err::BAD_VALUE, update as u32));
            }
            let sub = minor == 2 || minor == 4;
            if !sub && window == root {
                return out.extend(bad(err::BAD_MATCH, window));
            }
            let list = server
                .ext
                .composite
                .redirects
                .entry((window, sub))
                .or_default();
            if minor <= 2 {
                let manual_taken = list.iter().any(|(c, u)| *u == MANUAL && *c != client);
                if list.iter().any(|(c, _)| *c == client) || (update == MANUAL && manual_taken) {
                    let empty = list.is_empty();
                    if empty {
                        server.ext.composite.redirects.remove(&(window, sub));
                    }
                    return out.extend(bad(err::BAD_ACCESS, window));
                }
                list.push((client, update));
            } else {
                let before = list.len();
                list.retain(|&(c, u)| !(c == client && u == update));
                let removed = list.len() != before;
                if list.is_empty() {
                    server.ext.composite.redirects.remove(&(window, sub));
                }
                if !removed {
                    return out.extend(bad(err::BAD_VALUE, window));
                }
            }
            redirection_changed(server, &[(window, sub)]);
        }
        6 => {
            // NameWindowPixmap: window, pixmap
            let (window, pixmap) = (r32(data, 0), r32(data, 4));
            if !server.window_info.contains_key(&Window::new(window)) {
                return out.extend(bad(err::BAD_WINDOW, window));
            }
            sync_backings(server);
            let Some(b) = server.ext.composite.backings.get(&window) else {
                return out.extend(bad(err::BAD_MATCH, window));
            };
            let (backend, w, h) = (b.pixmap, b.width, b.height);
            if server.resource_id_in_use(pixmap) {
                return out.extend(bad(err::BAD_ID_CHOICE, pixmap));
            }
            server.pixmaps.insert(pixmap, backend);
            server.pixmap_info.insert(
                pixmap,
                crate::server::PixmapInfo {
                    width: w,
                    height: h,
                    depth: 24,
                },
            );
            server.track_pixmap(client, pixmap);
            server.ext.composite.named.insert(pixmap, (window, backend));
        }
        7 => {
            // GetOverlayWindow
            let window = r32(data, 0);
            if !exists(server, window) {
                return out.extend(bad(err::BAD_WINDOW, window));
            }
            let overlay = get_overlay(server, client);
            let mut b = Buf::reply(0, seq);
            b.u32(overlay);
            out.extend(b.finish_reply());
        }
        8 => {
            // ReleaseOverlayWindow
            let window = r32(data, 0);
            if !exists(server, window) {
                return out.extend(bad(err::BAD_WINDOW, window));
            }
            release_overlay(server, client);
        }
        _ => out.extend(bad(err::BAD_REQUEST, 0)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::null::NullBackend;
    use crate::protocol::{Drawable, GContext, Pixmap, VisualID};
    use crate::server::dispatch::{WindowAttributes, WindowChanges};
    use crate::server::extensions::wire::r16;
    use std::sync::{Arc, Mutex};

    type Mapped = Arc<Mutex<HashSet<usize>>>;

    fn server() -> (Server, Mapped) {
        let backend = NullBackend::new().with_pixel_store();
        let mapped = backend.mapped_windows();
        let mut s = Server::new(Box::new(backend)).unwrap();
        s.register_client();
        (s, mapped)
    }

    /// Create and map a window with a background pixel, selecting Exposure
    #[allow(clippy::too_many_arguments)]
    fn window(s: &mut Server, id: u32, parent: u32, x: i16, y: i16, w: u16, h: u16, bw: u16) {
        let attrs = WindowAttributes {
            border_pixel: Some(0xff_0000),
            ..Default::default()
        };
        s.create_window(
            1,
            Window::new(id),
            Window::new(parent),
            x,
            y,
            w,
            h,
            bw,
            WindowClass::InputOutput,
            VisualID::new(0x21),
            &attrs,
        )
        .unwrap();
        window_attributes(s, id, true, 2, &(0x10_0000 + id).to_le_bytes());
        s.set_client_event_mask(Window::new(id), 1, event_mask::EXPOSURE);
        s.map_window(Window::new(id), 1).unwrap();
        s.take_client_events(1);
    }

    fn request(s: &mut Server, minor: u8, data: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        handle(s, 1, minor, 1, data, &mut out);
        out
    }

    fn redirect(s: &mut Server, minor: u8, window: u32, update: u8) {
        let mut d = window.to_le_bytes().to_vec();
        d.extend([update, 0, 0, 0]);
        assert!(request(s, minor, &d).is_empty());
    }

    fn native(s: &Server, w: u32) -> usize {
        s.windows[&Window::new(w)].0
    }

    /// One pixel of a drawable (through the server, so redirected)
    fn pixel(s: &mut Server, d: Drawable, x: i16, y: i16) -> u32 {
        let data = s.get_image(d, x, y, 1, 1, !0, 2).unwrap().2;
        u32::from_le_bytes([data[0], data[1], data[2], data[3]])
    }

    fn win(w: u32) -> Drawable {
        Drawable::Window(Window::new(w))
    }

    /// One pixel of a native window, read from the backend directly
    fn native_pixel(s: &mut Server, w: u32, x: i16, y: i16) -> u32 {
        let bw = s.windows[&Window::new(w)];
        let data = s
            .backend
            .get_image(BackendDrawable::Window(bw), x, y, 1, 1, !0, 2)
            .unwrap()
            .2;
        u32::from_le_bytes([data[0], data[1], data[2], data[3]])
    }

    fn fill(s: &mut Server, w: u32, color: u32, rect: (i16, i16, u16, u16)) {
        let gc = GContext::new(0x50_0000);
        s.create_gc(gc, win(w), &[(1 << 2, color)]).unwrap();
        let r = Rectangle {
            x: rect.0,
            y: rect.1,
            width: rect.2,
            height: rect.3,
        };
        s.fill_rectangles(win(w), gc, &[r]).unwrap();
        s.free_gc(gc);
    }

    fn exposed(s: &mut Server, w: u32) -> bool {
        s.take_client_events(1)
            .iter()
            .any(|e| e[0] == 12 && r32(e, 4) == w)
    }

    #[test]
    fn manual_redirect_renders_off_screen() {
        let (mut s, mapped) = server();
        window(&mut s, 0x4200, ROOT, 10, 10, 6, 4, 1);
        assert!(mapped.lock().unwrap().contains(&native(&s, 0x4200)));
        fill(&mut s, 0x4200, 0x10_4200, (0, 0, 6, 4));
        fill(&mut s, 0x4200, 0x77_7777, (5, 3, 1, 1));
        redirect(&mut s, 2, ROOT, MANUAL);
        // The native window is hidden, the backing pixmap holds its
        // border and what the native window showed: no Expose
        assert!(!mapped.lock().unwrap().contains(&native(&s, 0x4200)));
        assert!(has_backing(&s, Window::new(0x4200)));
        assert!(!exposed(&mut s, 0x4200));
        assert_eq!(pixel(&mut s, win(0x4200), 0, 0), 0x10_4200);
        assert_eq!(pixel(&mut s, win(0x4200), 5, 3), 0x77_7777);
        // Drawing lands in the pixmap, not in the native window
        fill(&mut s, 0x4200, 0x12_3456, (1, 1, 2, 1));
        assert_eq!(pixel(&mut s, win(0x4200), 2, 1), 0x12_3456);
        assert_eq!(native_pixel(&mut s, 0x4200, 2, 1), 0x10_4200);
        // NameWindowPixmap: the backing pixmap itself, border included
        let mut d = 0x4200u32.to_le_bytes().to_vec();
        d.extend(0x40_0001u32.to_le_bytes());
        assert!(request(&mut s, 6, &d).is_empty());
        let p = Drawable::Pixmap(Pixmap::new(0x40_0001));
        assert_eq!(s.drawable_geometry(p), Some((8, 6, 24)));
        assert_eq!(pixel(&mut s, p, 0, 0), 0xff_0000);
        assert_eq!(pixel(&mut s, p, 1, 1), 0x10_4200);
        assert_eq!(pixel(&mut s, p, 3, 2), 0x12_3456);
        fill(&mut s, 0x4200, 0x65_4321, (0, 0, 1, 1));
        assert_eq!(pixel(&mut s, p, 1, 1), 0x65_4321);
        // A new window under the redirected root stays hidden when mapped
        window(&mut s, 0x4300, ROOT, 0, 0, 2, 2, 0);
        assert!(!mapped.lock().unwrap().contains(&native(&s, 0x4300)));
        assert!(has_backing(&s, Window::new(0x4300)));
        // Freeing the name while the window is redirected keeps the pixmap
        s.free_pixmap(0x40_0001).unwrap();
        assert_eq!(pixel(&mut s, win(0x4200), 0, 0), 0x65_4321);
        // The overlay window is never redirected; pointer input on it is
        // hit-tested from the root
        let o = request(&mut s, 7, &ROOT.to_le_bytes());
        let overlay = r32(&o, 8);
        assert!(mapped.lock().unwrap().contains(&native(&s, overlay)));
        assert!(!has_backing(&s, Window::new(overlay)));
        assert_eq!(input_base(&s, Window::new(overlay)), s.root_window());
        assert_eq!(input_base(&s, Window::new(0x4200)), Window::new(0x4200));
    }

    #[test]
    fn automatic_redirect_copies_back_and_clips_children() {
        let (mut s, mapped) = server();
        window(&mut s, 0x4200, ROOT, 10, 10, 6, 4, 0);
        window(&mut s, 0x4201, 0x4200, 2, 1, 2, 2, 1);
        // What the child shows natively is kept in the backing pixmap
        fill(&mut s, 0x4201, 0x10_4201, (0, 0, 2, 2));
        redirect(&mut s, 1, 0x4200, AUTOMATIC);
        // The window stays shown natively, its child is drawn off-screen
        assert!(mapped.lock().unwrap().contains(&native(&s, 0x4200)));
        assert!(!mapped.lock().unwrap().contains(&native(&s, 0x4201)));
        // Drawing into the parent (ClipByChildren) skips the child
        fill(&mut s, 0x4200, 0x11_1111, (0, 0, 6, 4));
        assert_eq!(pixel(&mut s, win(0x4200), 0, 0), 0x11_1111);
        assert_eq!(pixel(&mut s, win(0x4200), 2, 1), 0xff_0000); // child border
        assert_eq!(pixel(&mut s, win(0x4200), 3, 2), 0x10_4201); // child bg
        fill(&mut s, 0x4201, 0x22_2222, (0, 0, 9, 9));
        assert_eq!(pixel(&mut s, win(0x4200), 3, 2), 0x22_2222);
        assert_eq!(pixel(&mut s, win(0x4201), 0, 0), 0x22_2222);
        assert_eq!(pixel(&mut s, win(0x4200), 1, 3), 0x11_1111);
        // Copied into the native window after the request batch
        assert_eq!(native_pixel(&mut s, 0x4200, 0, 0), 0);
        flush(&mut s);
        assert_eq!(native_pixel(&mut s, 0x4200, 0, 0), 0x11_1111);
        assert_eq!(native_pixel(&mut s, 0x4200, 3, 2), 0x22_2222);
        // Unmapping the child exposes the parent's background
        s.unmap_window(Window::new(0x4201)).unwrap();
        assert_eq!(pixel(&mut s, win(0x4200), 3, 2), 0x10_4200);
    }

    #[test]
    fn unredirect_restores_native_rendering() {
        let (mut s, mapped) = server();
        window(&mut s, 0x4200, ROOT, 10, 10, 4, 4, 0);
        window(&mut s, 0x4201, 0x4200, 0, 0, 2, 2, 0);
        redirect(&mut s, 2, ROOT, MANUAL);
        assert!(!mapped.lock().unwrap().contains(&native(&s, 0x4201)));
        s.take_client_events(1);
        redirect(&mut s, 4, ROOT, MANUAL);
        assert!(!has_backing(&s, Window::new(0x4200)));
        assert!(mapped.lock().unwrap().contains(&native(&s, 0x4200)));
        assert!(mapped.lock().unwrap().contains(&native(&s, 0x4201)));
        let ev = s.take_client_events(1);
        assert!(ev.iter().any(|e| e[0] == 12 && r32(e, 4) == 0x4200));
        assert!(ev.iter().any(|e| e[0] == 12 && r32(e, 4) == 0x4201));
        // Drawing goes to the native window again
        let px = 0x33_3333u32.to_le_bytes();
        let gc = GContext::new(0x50_0001);
        s.create_gc(gc, win(0x4200), &[]).unwrap();
        s.put_image(win(0x4200), gc, 1, 1, 3, 3, 24, 2, &px)
            .unwrap();
        assert_eq!(native_pixel(&mut s, 0x4200, 3, 3), 0x33_3333);
        // NameWindowPixmap of an unredirected window: BadMatch
        let mut d = 0x4200u32.to_le_bytes().to_vec();
        d.extend(0x40_0002u32.to_le_bytes());
        assert_eq!(request(&mut s, 6, &d)[1], err::BAD_MATCH);
    }

    #[test]
    fn resize_keeps_contents_by_bit_gravity() {
        let (mut s, _) = server();
        window(&mut s, 0x4200, ROOT, 10, 10, 4, 3, 0);
        redirect(&mut s, 1, 0x4200, MANUAL);
        fill(&mut s, 0x4200, 0x44_4444, (0, 0, 1, 1));
        fill(&mut s, 0x4200, 0x55_5555, (3, 2, 1, 1));
        // NorthWest gravity
        s.window_info
            .get_mut(&Window::new(0x4200))
            .unwrap()
            .bit_gravity = 1;
        let grow = WindowChanges {
            width: Some(6),
            height: Some(5),
            ..Default::default()
        };
        s.configure_window(Window::new(0x4200), &grow, 1).unwrap();
        assert_eq!(s.ext.composite.backings[&0x4200].width, 6);
        assert_eq!(pixel(&mut s, win(0x4200), 0, 0), 0x44_4444);
        assert_eq!(pixel(&mut s, win(0x4200), 3, 2), 0x55_5555);
        assert_eq!(pixel(&mut s, win(0x4200), 5, 4), 0x10_4200);
        // SouthEast gravity: the contents follow the bottom-right corner
        s.window_info
            .get_mut(&Window::new(0x4200))
            .unwrap()
            .bit_gravity = 9;
        let shrink = WindowChanges {
            width: Some(4),
            height: Some(3),
            ..Default::default()
        };
        s.configure_window(Window::new(0x4200), &shrink, 1).unwrap();
        assert_eq!(pixel(&mut s, win(0x4200), 1, 0), 0x55_5555);
        assert_eq!(pixel(&mut s, win(0x4200), 3, 2), 0x10_4200);
    }

    #[test]
    fn windows_inside_a_backing_keep_their_contents() {
        let (mut s, _) = server();
        window(&mut s, 0x4200, ROOT, 10, 10, 20, 20, 0);
        window(&mut s, 0x4201, 0x4200, 2, 2, 6, 6, 0);
        window(&mut s, 0x4202, 0x4201, 1, 1, 2, 2, 0);
        redirect(&mut s, 1, 0x4200, MANUAL);
        fill(&mut s, 0x4201, 0x44_4444, (0, 0, 6, 6));
        fill(&mut s, 0x4201, 0x55_5555, (5, 5, 1, 1));
        fill(&mut s, 0x4202, 0x66_6666, (0, 0, 2, 2));
        s.take_client_events(1);
        // Moved: everything kept, nothing exposed but the uncovered parent
        let to = WindowChanges {
            x: Some(10),
            y: Some(4),
            ..Default::default()
        };
        s.configure_window(Window::new(0x4201), &to, 1).unwrap();
        assert_eq!(pixel(&mut s, win(0x4201), 0, 0), 0x44_4444);
        assert_eq!(pixel(&mut s, win(0x4201), 5, 5), 0x55_5555);
        assert_eq!(pixel(&mut s, win(0x4202), 0, 0), 0x66_6666);
        let events = s.take_client_events(1);
        let exposed =
            |events: &[Vec<u8>], w: u32| events.iter().any(|e| e[0] == 12 && r32(e, 4) == w);
        assert!(exposed(&events, 0x4200));
        assert!(!exposed(&events, 0x4201));
        assert!(!exposed(&events, 0x4202));
        // The parent area it left shows the parent's background
        assert_eq!(pixel(&mut s, win(0x4200), 3, 3), 0x10_4200);
        // Grown with NorthWest bit gravity: contents kept, the new area
        // painted and exposed
        s.window_info
            .get_mut(&Window::new(0x4201))
            .unwrap()
            .bit_gravity = 1;
        let grow = WindowChanges {
            width: Some(8),
            height: Some(8),
            ..Default::default()
        };
        s.configure_window(Window::new(0x4201), &grow, 1).unwrap();
        assert_eq!(pixel(&mut s, win(0x4201), 0, 0), 0x44_4444);
        assert_eq!(pixel(&mut s, win(0x4201), 5, 5), 0x55_5555);
        assert_eq!(pixel(&mut s, win(0x4202), 1, 1), 0x66_6666);
        assert_eq!(pixel(&mut s, win(0x4201), 7, 7), 0x10_4201);
        let events = s.take_client_events(1);
        assert!(exposed(&events, 0x4201));
        assert!(!exposed(&events, 0x4202));
        // Forget: the window is repainted (and exposed by ConfigureWindow)
        s.window_info
            .get_mut(&Window::new(0x4201))
            .unwrap()
            .bit_gravity = 0;
        let shrink = WindowChanges {
            width: Some(7),
            ..Default::default()
        };
        s.configure_window(Window::new(0x4201), &shrink, 1).unwrap();
        assert_eq!(pixel(&mut s, win(0x4201), 0, 0), 0x10_4201);
        assert_eq!(pixel(&mut s, win(0x4202), 1, 1), 0x66_6666);
    }

    #[test]
    fn resize_keeps_children_contents_by_win_gravity() {
        let (mut s, _) = server();
        window(&mut s, 0x4200, ROOT, 10, 10, 10, 10, 0);
        window(&mut s, 0x4201, 0x4200, 1, 1, 2, 2, 0);
        window(&mut s, 0x4202, 0x4200, 6, 6, 2, 2, 0);
        s.window_info
            .get_mut(&Window::new(0x4201))
            .unwrap()
            .win_gravity = 9;
        redirect(&mut s, 1, 0x4200, MANUAL);
        fill(&mut s, 0x4200, 0x44_4444, (0, 0, 10, 10));
        fill(&mut s, 0x4201, 0x55_5555, (0, 0, 2, 2));
        fill(&mut s, 0x4202, 0x66_6666, (0, 0, 2, 2));
        s.take_client_events(1);
        // NorthWest bit gravity for the parent, SouthEast win gravity for
        // the first child
        s.window_info
            .get_mut(&Window::new(0x4200))
            .unwrap()
            .bit_gravity = 1;
        let grow = WindowChanges {
            width: Some(14),
            height: Some(12),
            ..Default::default()
        };
        s.configure_window(Window::new(0x4200), &grow, 1).unwrap();
        assert_eq!(s.window_info[&Window::new(0x4201)].x, 5);
        assert_eq!(s.window_info[&Window::new(0x4201)].y, 3);
        // Both children keep their contents, the moved one at its new
        // place; its old place shows the parent's contents again
        assert_eq!(pixel(&mut s, win(0x4201), 0, 0), 0x55_5555);
        assert_eq!(pixel(&mut s, win(0x4200), 6, 4), 0x55_5555);
        assert_eq!(pixel(&mut s, win(0x4202), 1, 1), 0x66_6666);
        assert_ne!(pixel(&mut s, win(0x4200), 1, 1), 0x55_5555);
        // The parent's own contents stay, the new strips get its background
        assert_eq!(pixel(&mut s, win(0x4200), 0, 0), 0x44_4444);
        assert_eq!(pixel(&mut s, win(0x4200), 12, 11), 0x10_4200);
        let ev = s.take_client_events(1);
        assert!(!ev.iter().any(|e| e[0] == 12 && r32(e, 4) == 0x4201));
        assert!(!ev.iter().any(|e| e[0] == 12 && r32(e, 4) == 0x4202));
    }

    /// A child unmapped by its parent's resize (Unmap win-gravity) leaves
    /// no pixels in the parent's kept contents, whether the parent owns the
    /// backing pixmap or is drawn into an ancestor's
    #[test]
    fn unmap_gravity_child_leaves_no_pixels() {
        for nested in [false, true] {
            let (mut s, _) = server();
            let p = if nested {
                window(&mut s, 0x4300, ROOT, 0, 0, 30, 30, 0);
                window(&mut s, 0x4200, 0x4300, 2, 2, 10, 10, 0);
                redirect(&mut s, 1, 0x4300, MANUAL);
                0x4200
            } else {
                window(&mut s, 0x4200, ROOT, 10, 10, 10, 10, 0);
                redirect(&mut s, 1, 0x4200, MANUAL);
                0x4200
            };
            window(&mut s, 0x4201, p, 6, 6, 2, 2, 0);
            s.window_info
                .get_mut(&Window::new(0x4201))
                .unwrap()
                .win_gravity = 0;
            fill(&mut s, p, 0x44_4444, (0, 0, 10, 10));
            fill(&mut s, 0x4201, 0x55_5555, (0, 0, 2, 2));
            assert_eq!(pixel(&mut s, win(p), 6, 6), 0x55_5555);
            s.take_client_events(1);
            // SouthEast bit gravity: the old contents move by (-4, -4)
            s.window_info.get_mut(&Window::new(p)).unwrap().bit_gravity = 9;
            let shrink = WindowChanges {
                width: Some(6),
                height: Some(6),
                ..Default::default()
            };
            s.configure_window(Window::new(p), &shrink, 1).unwrap();
            assert!(!s.window_info[&Window::new(0x4201)].mapped);
            // The parent's own contents moved; where the child was shows
            // the parent's background, and is exposed
            assert_eq!(pixel(&mut s, win(p), 1, 1), 0x44_4444, "nested {nested}");
            assert_eq!(pixel(&mut s, win(p), 2, 2), 0x10_4200, "nested {nested}");
            assert_eq!(pixel(&mut s, win(p), 3, 3), 0x10_4200, "nested {nested}");
            let ev = s.take_client_events(1);
            let covers = |e: &Vec<u8>| {
                let (x, y) = (r16(e, 8), r16(e, 10));
                let (w, h) = (r16(e, 12), r16(e, 14));
                e[0] == 12 && r32(e, 4) == p && x <= 2 && y <= 2 && x + w >= 4 && y + h >= 4
            };
            assert!(ev.iter().any(covers), "nested {nested}");
        }
    }

    #[test]
    fn circulate_repaints_inside_redirected_window() {
        let (mut s, _) = server();
        window(&mut s, 0x4200, ROOT, 10, 10, 10, 10, 0);
        window(&mut s, 0x4201, 0x4200, 0, 0, 4, 4, 0);
        window(&mut s, 0x4202, 0x4200, 2, 2, 4, 4, 0);
        redirect(&mut s, 1, 0x4200, MANUAL);
        fill(&mut s, 0x4202, 0x66_6666, (0, 0, 4, 4));
        assert_eq!(pixel(&mut s, win(0x4200), 3, 3), 0x66_6666);
        s.take_client_events(1);
        // RaiseLowest: 0x4201 comes on top and is painted there
        s.circulate_window(Window::new(0x4200), 0, 1).unwrap();
        assert_eq!(pixel(&mut s, win(0x4200), 3, 3), 0x10_4201);
        assert!(exposed(&mut s, 0x4201));
        // LowerHighest: 0x4202's background shows again over the overlap
        s.circulate_window(Window::new(0x4200), 1, 1).unwrap();
        assert_eq!(pixel(&mut s, win(0x4200), 3, 3), 0x10_4202);
        assert!(exposed(&mut s, 0x4202));
    }

    const ROOT: u32 = crate::server::dispatch::ROOT_WINDOW_ID;
}
