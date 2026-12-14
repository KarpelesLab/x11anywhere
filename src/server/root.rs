//! The root window as a drawable.
//!
//! No backend has a native surface for the root window: native desktops
//! show their own background, and top-level X windows are native windows
//! of their own. The server therefore keeps the root's contents in a
//! *root backing*: a backend pixmap of the screen size, created at startup
//! (reallocated when the screen is resized, keeping its contents), painted
//! with the root background.
//!
//! Everything drawn into the root lands there through the server's
//! drawable resolver (`Server::get_backend_drawable`): core drawing,
//! PutImage, CopyArea/CopyPlane (source and destination), ClearArea and the
//! root background (xsetroot), Image/PolyText and RENDER pictures on the
//! root. As on any window, drawing with a ClipByChildren GC (the default)
//! and painting the background leave the parts covered by the mapped
//! top-level windows alone (their outer rectangles within their bounding
//! shapes; windows hidden by a manual COMPOSITE redirection do not cover
//! the root). When a top-level window is unmapped, moved or resized, the
//! root area it uncovered is painted with the background and exposed.
//!
//! Reading the root reads the screen: GetImage on the root, and CopyArea
//! from the root with a GC in IncludeInferiors mode, return the root
//! backing with the visible top-level windows composited over it in
//! stacking order (see `inferiors.rs`).
//!
//! The root backing is not shown natively by default: the native desktop
//! keeps its own background. The X11 backend shows it with `-show-root`
//! (an upstream desktop window behind all others whose background is the
//! root backing, refreshed after each request batch that drew on the
//! root, see `Backend::show_root`).

use super::extensions::composite::Retarget;
use super::Server;
use crate::backend::region::{self, Rect};
use crate::backend::{BackendDrawable, BackendGC};
use crate::protocol::{FillStyle, Window, WindowClass};

/// Background of the root window
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum RootBackground {
    /// The default background (background None / ParentRelative): black
    #[default]
    Default,
    Pixel(u32),
    /// Copy of the background pixmap (backend pixmap, owned), its size
    Tile(usize, u16, u16),
}

/// Server-side contents of the root window
#[derive(Debug, Default)]
pub(crate) struct RootBacking {
    /// Backend pixmap of the screen size (None if it could not be created)
    pub pixmap: Option<usize>,
    pub width: u16,
    pub height: u16,
    pub background: RootBackground,
    /// Drawn since the last `update_root_mirror` (it may have been)
    pub dirty: std::cell::Cell<bool>,
}

impl Server {
    /// Create the root backing (at startup) and paint the default
    /// background
    pub(crate) fn init_root_backing(&mut self) {
        let si = self.get_screen_info();
        match self
            .backend
            .create_pixmap(si.width.max(1), si.height.max(1), si.root_depth)
        {
            Ok(p) => {
                self.root.pixmap = Some(p);
                self.root.width = si.width.max(1);
                self.root.height = si.height.max(1);
                self.paint_root_background(0, 0, si.width, si.height);
            }
            Err(e) => log::warn!("Cannot create the root window contents: {}", e),
        }
    }

    /// The backend drawable holding the root window contents
    pub(crate) fn root_drawable(&self) -> Option<BackendDrawable> {
        self.root.dirty.set(true);
        self.root.pixmap.map(BackendDrawable::Pixmap)
    }

    /// The part of the root not covered by its visible children (mapped
    /// InputOutput top-level windows, within their bounding shapes; windows
    /// hidden by a manual COMPOSITE redirection do not cover it), in root
    /// coordinates, limited to the screen. None: no child is on the screen.
    fn root_clip(&self) -> Option<Vec<Rect>> {
        let screen = Rect::new(0, 0, self.root.width as i32, self.root.height as i32);
        let covered: Vec<Rect> = self
            .visible_children(self.root_window)
            .into_iter()
            .flat_map(|l| region::intersect(&l.bounding, &screen))
            .collect();
        if covered.is_empty() {
            return None;
        }
        Some(region::subtract_region(&[screen], &covered))
    }

    /// Where drawing on the root with a ClipByChildren GC lands: the root
    /// backing, clipped to the part of the root no top-level window covers.
    /// None: no window covers the root (draw without that clip).
    pub(crate) fn root_draw_target(&self) -> Option<Retarget> {
        let clip = self.root_clip()?;
        let pixmap = self.root.pixmap?;
        self.root.dirty.set(true);
        Some(Retarget {
            pixmap,
            dx: 0,
            dy: 0,
            clip,
        })
    }

    /// The backend drawable drawn into and read from for an X window: the
    /// root backing for the root, else the native window
    pub(crate) fn window_drawable(&self, window: Window) -> Option<BackendDrawable> {
        if window == self.root_window {
            return self.root_drawable();
        }
        self.windows
            .get(&window)
            .map(|bw| BackendDrawable::Window(*bw))
    }

    /// Background attributes of CreateWindow / ChangeWindowAttributes for
    /// the root. None and ParentRelative restore the default background; a
    /// background pixmap is copied (it may be freed afterwards). The root is
    /// not repainted (clients clear it, as xsetroot does).
    pub(crate) fn set_root_background(&mut self, pixel: Option<u32>, pixmap: Option<u32>) {
        let background = match (pixel, pixmap) {
            (Some(p), _) => RootBackground::Pixel(p),
            (None, Some(0 | 1)) => RootBackground::Default,
            (None, Some(id)) => {
                let Some(tile) = self.copy_tile(id) else {
                    return;
                };
                tile
            }
            (None, None) => return,
        };
        if let RootBackground::Tile(old, _, _) = self.root.background {
            if let Err(e) = self.backend.free_pixmap(old) {
                log::debug!("Cannot free the old root background: {}", e);
            }
        }
        self.root.background = background;
    }

    /// Copy pixmap `id` into a new backend pixmap (root background tile)
    fn copy_tile(&mut self, id: u32) -> Option<RootBackground> {
        let src = *self.pixmaps.get(&id)?;
        let info = self.pixmap_info.get(&id)?;
        let (w, h, depth) = (info.width.max(1), info.height.max(1), info.depth);
        let tile = self
            .backend
            .create_pixmap(w, h, depth)
            .map_err(|e| log::warn!("Cannot copy the root background pixmap: {}", e))
            .ok()?;
        let gc = BackendGC::default();
        if let Err(e) = self.backend.copy_area(
            BackendDrawable::Pixmap(src),
            BackendDrawable::Pixmap(tile),
            &gc,
            0,
            0,
            w,
            h,
            0,
            0,
        ) {
            log::warn!("Cannot copy the root background pixmap: {}", e);
        }
        Some(RootBackground::Tile(tile, w, h))
    }

    /// Paint the root background over an area of the root backing
    pub(crate) fn paint_root_background(&mut self, x: i16, y: i16, width: u16, height: u16) {
        let Some(pixmap) = self.root.pixmap else {
            return;
        };
        let mut gc = BackendGC::default();
        match self.root.background {
            RootBackground::Default => {
                gc.foreground = self.get_screen_info().black_pixel;
            }
            RootBackground::Pixel(p) => gc.foreground = p,
            RootBackground::Tile(tile, _, _) => {
                gc.fill_style = FillStyle::Tiled;
                gc.tile = Some(tile);
            }
        }
        // Not over the windows on the root (ClipByChildren)
        let area = Rect::new(x as i32, y as i32, width as i32, height as i32);
        let rects = match self.root_clip() {
            Some(clip) => region::intersect(&clip, &area),
            None => vec![area],
        };
        let rects = super::extensions::composite::to_rectangles(&rects);
        if rects.is_empty() {
            return;
        }
        self.root.dirty.set(true);
        if let Err(e) = self
            .backend
            .fill_rectangles(BackendDrawable::Pixmap(pixmap), &gc, &rects)
        {
            log::debug!("Cannot paint the root background: {}", e);
        }
    }

    /// An area of the root (root coordinates) was uncovered: paint the
    /// root background there (where no window covers it) and send Expose
    /// to the root's Exposure selectors
    pub(crate) fn root_exposed(&mut self, area: Rect) {
        let screen = Rect::new(0, 0, self.root.width as i32, self.root.height as i32);
        let Some(area) = area.intersect(&screen) else {
            return;
        };
        let exposed = match self.root_clip() {
            Some(clip) => region::intersect(&clip, &area),
            None => vec![area],
        };
        if exposed.is_empty() {
            return;
        }
        for r in &exposed {
            self.paint_root_background(r.x as i16, r.y as i16, r.w as u16, r.h as u16);
        }
        let root = self.root_window;
        let n = exposed.len();
        for (i, r) in exposed.into_iter().enumerate() {
            let event = super::dispatch::encode_expose_event(
                root,
                r.x as u16,
                r.y as u16,
                r.w as u16,
                r.h as u16,
                (n - 1 - i) as u16,
            );
            self.deliver_to_selectors(root, super::dispatch::event_mask::EXPOSURE, event);
        }
    }

    /// A top-level window was unmapped, moved or resized (`old`: its
    /// previous state): expose the part of the root it no longer covers
    pub(crate) fn top_level_changed(&mut self, window: Window, old: &super::WindowInfo) {
        if old.parent != self.root_window || !old.mapped || old.class == WindowClass::InputOnly {
            return;
        }
        let outer = |i: &super::WindowInfo| {
            let bw2 = 2 * i.border_width as i32;
            Rect::new(
                i.x as i32,
                i.y as i32,
                i.width as i32 + bw2,
                i.height as i32 + bw2,
            )
        };
        let before = outer(old);
        let uncovered = match self.window_info.get(&window) {
            Some(now) if now.mapped && now.parent == self.root_window => {
                region::subtract(&[before], &outer(now))
            }
            _ => vec![before],
        };
        for r in uncovered {
            self.root_exposed(r);
        }
    }

    /// After a request batch: show the root contents natively if they may
    /// have changed (`Backend::show_root`; only the X11 backend with
    /// `-show-root` does)
    pub(crate) fn update_root_mirror(&mut self) {
        if !self.root.dirty.replace(false) {
            return;
        }
        let Some(pixmap) = self.root.pixmap else {
            return;
        };
        if let Err(e) = self
            .backend
            .show_root(pixmap, self.root.width, self.root.height)
        {
            log::debug!("Cannot show the root window contents: {}", e);
        }
    }

    /// The screen changed size: reallocate the root backing, keeping the
    /// old contents at the top-left and painting the background elsewhere
    pub(crate) fn resize_root_backing(&mut self, width: u16, height: u16) {
        let (width, height) = (width.max(1), height.max(1));
        let Some(old) = self.root.pixmap else {
            return self.init_root_backing();
        };
        if (width, height) == (self.root.width, self.root.height) {
            return;
        }
        let depth = self.get_screen_info().root_depth;
        let new = match self.backend.create_pixmap(width, height, depth) {
            Ok(p) => p,
            Err(e) => {
                log::warn!("Cannot resize the root window contents: {}", e);
                return;
            }
        };
        let (ow, oh) = (self.root.width, self.root.height);
        self.root.pixmap = Some(new);
        self.root.width = width;
        self.root.height = height;
        self.paint_root_background(0, 0, width, height);
        let gc = BackendGC::default();
        if let Err(e) = self.backend.copy_area(
            BackendDrawable::Pixmap(old),
            BackendDrawable::Pixmap(new),
            &gc,
            0,
            0,
            ow.min(width),
            oh.min(height),
            0,
            0,
        ) {
            log::debug!("Cannot keep the root window contents: {}", e);
        }
        if let Err(e) = self.backend.free_pixmap(old) {
            log::debug!("Cannot free the old root window contents: {}", e);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::null::NullBackend;
    use crate::protocol::{Drawable, GContext, Pixmap, Rectangle, VisualID};
    use crate::server::dispatch::{event_mask, WindowAttributes};

    const W: u16 = 64;
    const H: u16 = 48;

    fn server() -> Server {
        let backend = NullBackend::new().with_pixel_store();
        *backend.screen_size().lock().unwrap() = (W, H);
        let mut s = Server::new(Box::new(backend)).unwrap();
        s.register_client();
        s
    }

    fn root(s: &Server) -> Drawable {
        Drawable::Window(s.root_window())
    }

    fn pixel(s: &mut Server, d: Drawable, x: i16, y: i16) -> u32 {
        let data = s.get_image(d, x, y, 1, 1, !0, 2).unwrap().2;
        u32::from_le_bytes([data[0], data[1], data[2], data[3]])
    }

    fn fill(s: &mut Server, d: Drawable, color: u32, rect: (i16, i16, u16, u16)) {
        let gc = GContext::new(0x50_0000);
        s.create_gc(gc, d, &[(1 << 2, color)]).unwrap();
        let r = Rectangle {
            x: rect.0,
            y: rect.1,
            width: rect.2,
            height: rect.3,
        };
        s.fill_rectangles(d, gc, &[r]).unwrap();
        s.free_gc(gc);
    }

    fn top_level(s: &mut Server, id: u32, x: i16, y: i16, w: u16, h: u16) {
        let root = s.root_window();
        s.create_window(
            1,
            Window::new(id),
            root,
            x,
            y,
            w,
            h,
            1,
            WindowClass::InputOutput,
            VisualID::new(0x21),
            &WindowAttributes::default(),
        )
        .unwrap();
        s.map_window(Window::new(id), 1).unwrap();
    }

    /// Input on the root shown natively (`-show-root`) reaches the clients
    /// selecting it on the root
    #[test]
    fn input_on_the_native_root_is_delivered_to_the_root() {
        use crate::backend::{BackendEvent, BackendWindow};
        let mut s = server();
        top_level(&mut s, 0x40_0001, 2, 2, 8, 8);
        let root_window = s.root_window();
        let mask =
            event_mask::BUTTON_PRESS | event_mask::BUTTON_RELEASE | event_mask::POINTER_MOTION;
        s.set_client_event_mask(root_window, 1, mask);
        s.take_client_events(1);
        s.process_backend_event(BackendEvent::MotionNotify {
            window: BackendWindow::ROOT,
            state: 0,
            time: 10,
            x: 40,
            y: 30,
        });
        s.process_backend_event(BackendEvent::ButtonPress {
            window: BackendWindow::ROOT,
            button: 1,
            state: 0,
            time: 11,
            x: 40,
            y: 30,
        });
        let r32 = |e: &[u8], o: usize| u32::from_le_bytes([e[o], e[o + 1], e[o + 2], e[o + 3]]);
        let r16 = |e: &[u8], o: usize| i16::from_le_bytes([e[o], e[o + 1]]);
        let ev = s.take_client_events(1);
        let press = ev.iter().find(|e| e[0] & 0x7f == 4).expect("ButtonPress");
        assert_eq!(press[1], 1);
        assert_eq!(r32(press, 12), root_window.id().get()); // event
        assert_eq!(r32(press, 16), 0); // child: None
        assert_eq!((r16(press, 20), r16(press, 22)), (40, 30)); // root x, y
        assert_eq!((r16(press, 24), r16(press, 26)), (40, 30)); // event x, y
        assert!(ev
            .iter()
            .any(|e| e[0] & 0x7f == 6 && r32(e, 12) == root_window.id().get()));
        // Leaving the native root for a window does not take the pointer
        // back to the root
        let top = Window::new(0x40_0001);
        let native = s.windows[&top];
        s.process_backend_event(BackendEvent::EnterNotify {
            window: native,
            x: 1,
            y: 1,
            time: 12,
        });
        assert_eq!(s.last_pointer_window, top);
        s.process_backend_event(BackendEvent::LeaveNotify {
            window: BackendWindow::ROOT,
            x: 4,
            y: 4,
            time: 12,
        });
        assert_eq!(s.last_pointer_window, top);
    }

    #[test]
    fn drawing_on_the_root_lands_in_the_root_backing() {
        let mut s = server();
        let r = root(&s);
        assert!(s.root.pixmap.is_some());
        assert_eq!(pixel(&mut s, r, 5, 5), 0);
        fill(&mut s, r, 0xff_0000, (4, 4, 4, 4));
        assert_eq!(pixel(&mut s, r, 5, 5), 0xff_0000);
        assert_eq!(pixel(&mut s, r, 8, 8), 0);
        // CopyArea root -> root
        let gc = GContext::new(0x51_0000);
        s.create_gc(gc, r, &[]).unwrap();
        s.copy_area(r, r, gc, 4, 4, 20, 20, 4, 4).unwrap();
        assert_eq!(pixel(&mut s, r, 21, 21), 0xff_0000);
        // CopyArea root -> pixmap
        s.create_pixmap(0x60_0000, 8, 8, 24).unwrap();
        let p = Drawable::Pixmap(Pixmap::new(0x60_0000));
        s.copy_area(r, p, gc, 4, 4, 0, 0, 4, 4).unwrap();
        assert_eq!(pixel(&mut s, p, 1, 1), 0xff_0000);
    }

    #[test]
    fn root_background_and_clear_area() {
        let mut s = server();
        let r = root(&s);
        let root_window = s.root_window();
        s.set_client_event_mask(root_window, 1, event_mask::EXPOSURE);
        let attrs = WindowAttributes {
            background_pixel: Some(0x00_ff00),
            ..Default::default()
        };
        s.apply_window_attributes(root_window, 1, &attrs).unwrap();
        // Not repainted until cleared
        assert_eq!(pixel(&mut s, r, 10, 10), 0);
        s.clear_area(root_window, 0, 0, 0, 0, false).unwrap();
        assert_eq!(pixel(&mut s, r, 10, 10), 0x00_ff00);
        assert_eq!(pixel(&mut s, r, W as i16 - 1, H as i16 - 1), 0x00_ff00);
        assert!(s.take_client_events(1).is_empty());
        // Background None restores the default (black)
        let attrs = WindowAttributes {
            background_pixmap: Some(0),
            ..Default::default()
        };
        s.apply_window_attributes(root_window, 1, &attrs).unwrap();
        s.clear_area(root_window, 2, 2, 3, 3, true).unwrap();
        assert_eq!(pixel(&mut s, r, 3, 3), 0);
        assert_eq!(pixel(&mut s, r, 6, 6), 0x00_ff00);
        let events = s.take_client_events(1);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0][0], 12); // Expose
    }

    #[test]
    fn root_background_pixmap_is_copied() {
        let mut s = server();
        let root_window = s.root_window();
        s.create_pixmap(0x60_0000, 4, 4, 24).unwrap();
        let attrs = WindowAttributes {
            background_pixmap: Some(0x60_0000),
            ..Default::default()
        };
        s.apply_window_attributes(root_window, 1, &attrs).unwrap();
        let RootBackground::Tile(tile, 4, 4) = s.root.background else {
            panic!("no tile: {:?}", s.root.background);
        };
        assert_ne!(Some(tile), s.backend_pixmap(0x60_0000));
        // The tile survives the pixmap
        s.free_pixmap(0x60_0000).unwrap();
        s.clear_area(root_window, 0, 0, 0, 0, false).unwrap();
        assert!(matches!(s.root.background, RootBackground::Tile(t, _, _) if t == tile));
    }

    #[test]
    fn get_image_on_the_root_composes_visible_top_levels() {
        let mut s = server();
        let r = root(&s);
        fill(&mut s, r, 0x10_2030, (0, 0, W, H));
        // Window interior at (11, 11), 8x8
        top_level(&mut s, 0x40_0001, 10, 10, 8, 8);
        let w1 = Drawable::Window(Window::new(0x40_0001));
        fill(&mut s, w1, 0x00_00ff, (0, 0, 8, 8));
        // A window above it, overlapping (interior at (15, 15))
        top_level(&mut s, 0x40_0002, 14, 14, 8, 8);
        let w2 = Drawable::Window(Window::new(0x40_0002));
        fill(&mut s, w2, 0xff_ff00, (0, 0, 8, 8));
        // An unmapped window is not visible
        s.create_window(
            1,
            Window::new(0x40_0003),
            s.root_window(),
            30,
            30,
            8,
            8,
            0,
            WindowClass::InputOutput,
            VisualID::new(0x21),
            &WindowAttributes::default(),
        )
        .unwrap();
        fill(
            &mut s,
            Drawable::Window(Window::new(0x40_0003)),
            0xff_ffff,
            (0, 0, 8, 8),
        );

        let (depth, _, data) = s.get_image(r, 8, 8, 32, 32, !0, 2).unwrap();
        assert_eq!(depth, 24);
        let at = |x: usize, y: usize| {
            let o = ((y - 8) * 32 + (x - 8)) * 4;
            u32::from_le_bytes([data[o], data[o + 1], data[o + 2], data[o + 3]])
        };
        assert_eq!(at(8, 8), 0x10_2030);
        assert_eq!(at(12, 12), 0x00_00ff);
        assert_eq!(at(16, 16), 0xff_ff00); // stacked above
        assert_eq!(at(20, 12), 0x10_2030);
        assert_eq!(at(32, 32), 0x10_2030); // unmapped window
                                           // The root backing itself is unchanged
        assert_eq!(s.root.pixmap.map(|_| ()), Some(()));

        // CopyArea from the root: IncludeInferiors copies the screen,
        // ClipByChildren the root contents
        s.create_pixmap(0x60_0000, 4, 4, 24).unwrap();
        let p = Drawable::Pixmap(Pixmap::new(0x60_0000));
        let gc = GContext::new(0x51_0000);
        s.create_gc(gc, r, &[]).unwrap();
        s.copy_area(r, p, gc, 11, 11, 0, 0, 4, 4).unwrap();
        assert_eq!(pixel(&mut s, p, 1, 1), 0x10_2030);
        s.change_gc(gc, &[(1 << 15, 1)]).unwrap();
        s.copy_area(r, p, gc, 11, 11, 0, 0, 4, 4).unwrap();
        assert_eq!(pixel(&mut s, p, 1, 1), 0x00_00ff);
    }

    #[test]
    fn drawing_on_the_root_leaves_the_windows_alone() {
        let mut s = server();
        let r = root(&s);
        let root_window = s.root_window();
        // Window outer rectangle (10, 10)-(20, 20)
        top_level(&mut s, 0x40_0001, 10, 10, 8, 8);
        let w1 = Drawable::Window(Window::new(0x40_0001));
        fill(&mut s, w1, 0x00_00ff, (0, 0, 8, 8));
        // ClipByChildren: not under the window (read the root backing)
        fill(&mut s, r, 0xff_0000, (0, 0, W, H));
        let backing = |s: &mut Server, x: i16, y: i16| {
            let d = s.root_drawable().unwrap();
            let data = s.backend.get_image(d, x, y, 1, 1, !0, 2).unwrap().2;
            u32::from_le_bytes([data[0], data[1], data[2], data[3]])
        };
        assert_eq!(backing(&mut s, 5, 5), 0xff_0000);
        assert_eq!(backing(&mut s, 10, 10), 0);
        assert_eq!(backing(&mut s, 15, 15), 0);
        assert_eq!(pixel(&mut s, r, 15, 15), 0x00_00ff);
        assert_eq!(pixel(&mut s, r, 10, 10), 0); // border (pixel 0)
                                                 // The background too (xsetroot)
        let attrs = WindowAttributes {
            background_pixel: Some(0x00_ff00),
            ..Default::default()
        };
        s.apply_window_attributes(root_window, 1, &attrs).unwrap();
        s.clear_area(root_window, 0, 0, 0, 0, false).unwrap();
        assert_eq!(backing(&mut s, 5, 5), 0x00_ff00);
        assert_eq!(backing(&mut s, 15, 15), 0);
        // IncludeInferiors draws under the window
        let gc = GContext::new(0x51_0000);
        s.create_gc(gc, r, &[(1 << 2, 0x12_3456), (1 << 15, 1)])
            .unwrap();
        s.fill_rectangles(r, gc, &[Rectangle::new(14, 14, 2, 2)])
            .unwrap();
        assert_eq!(backing(&mut s, 15, 15), 0x12_3456);
        // Moving the window away uncovers the root: background + Expose
        s.set_client_event_mask(root_window, 1, event_mask::EXPOSURE);
        s.take_client_events(1);
        let changes = crate::server::dispatch::WindowChanges {
            x: Some(30),
            ..Default::default()
        };
        s.configure_window(Window::new(0x40_0001), &changes, 1)
            .unwrap();
        assert_eq!(backing(&mut s, 15, 15), 0x00_ff00);
        let events = s.take_client_events(1);
        assert!(events.iter().any(|e| e[0] == 12));
        // Unmapping it too
        s.fill_rectangles(r, gc, &[Rectangle::new(34, 14, 2, 2)])
            .unwrap();
        assert_eq!(backing(&mut s, 35, 15), 0x12_3456);
        s.unmap_window(Window::new(0x40_0001)).unwrap();
        assert_eq!(backing(&mut s, 35, 15), 0x00_ff00);
    }

    #[test]
    fn root_mirror_is_updated_after_drawing() {
        let mut s = server();
        let r = root(&s);
        s.update_root_mirror();
        assert!(!s.root.dirty.get());
        fill(&mut s, r, 0xff_0000, (0, 0, 4, 4));
        assert!(s.root.dirty.get());
        s.update_root_mirror();
        assert!(!s.root.dirty.get());
    }

    #[test]
    fn screen_resize_keeps_the_root_contents() {
        let mut s = server();
        let r = root(&s);
        fill(&mut s, r, 0xff_0000, (0, 0, 8, 8));
        let old = s.root.pixmap;
        s.resize_root_backing(W * 2, H * 2);
        assert_ne!(s.root.pixmap, old);
        assert_eq!((s.root.width, s.root.height), (W * 2, H * 2));
        assert_eq!(pixel(&mut s, r, 3, 3), 0xff_0000);
        assert_eq!(pixel(&mut s, r, 100, 90), 0);
    }
}
