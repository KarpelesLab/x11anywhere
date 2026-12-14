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
//! root. Drawing on the root is not clipped by its children (they are
//! separate native surfaces, painted over it when the screen is read).
//!
//! Reading the root reads the screen: GetImage on the root, and CopyArea
//! from the root with a GC in IncludeInferiors mode, return the root
//! backing with the visible top-level windows composited over it in
//! stacking order (each read from its native window or its COMPOSITE
//! backing pixmap). Windows natively hidden by a manual COMPOSITE
//! redirection are not visible (the compositing manager shows them).
//!
//! The root backing is not shown natively on any backend: the native
//! desktop keeps its own background. A compositing manager drawing into
//! the root (instead of the COMPOSITE overlay window) therefore renders
//! off-screen; its output can be read back but is not displayed.

use super::Server;
use crate::backend::region::Rect;
use crate::backend::{BackendDrawable, BackendGC};
use crate::protocol::{Drawable, FillStyle, Rectangle, Window, WindowClass};
use std::error::Error;

type Result<T> = std::result::Result<T, Box<dyn Error + Send + Sync>>;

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
        self.root.pixmap.map(BackendDrawable::Pixmap)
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
        let rect = Rectangle {
            x,
            y,
            width,
            height,
        };
        if let Err(e) = self
            .backend
            .fill_rectangles(BackendDrawable::Pixmap(pixmap), &gc, &[rect])
        {
            log::debug!("Cannot paint the root background: {}", e);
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

    /// Visible top-level windows (bottom-most first) with the position of
    /// their interior in root coordinates and their size
    fn visible_top_levels(&self) -> Vec<(Window, Rect)> {
        let Some(children) = self.children.get(&self.root_window) else {
            return Vec::new();
        };
        children
            .iter()
            .filter_map(|&c| {
                let info = self.window_info.get(&c)?;
                if !info.mapped
                    || info.class == WindowClass::InputOnly
                    || super::extensions::composite::hidden(self, c)
                {
                    return None;
                }
                let bw = info.border_width as i32;
                Some((
                    c,
                    Rect::new(
                        info.x as i32 + bw,
                        info.y as i32 + bw,
                        info.width as i32,
                        info.height as i32,
                    ),
                ))
            })
            .collect()
    }

    /// The screen contents in an area of the root (root coordinates): a
    /// new backend pixmap of the area's size holding the root backing with
    /// the visible top-level windows over it. The caller frees it. None:
    /// no top-level window covers the area (read the root backing as is).
    fn compose_root(&mut self, x: i16, y: i16, width: u16, height: u16) -> Result<Option<usize>> {
        let Some(root) = self.root.pixmap else {
            return Err("The root window has no contents".into());
        };
        let area = Rect::new(x as i32, y as i32, width as i32, height as i32);
        let screen = Rect::new(0, 0, self.root.width as i32, self.root.height as i32);
        let windows: Vec<(Window, Rect)> = self
            .visible_top_levels()
            .into_iter()
            .filter_map(|(w, r)| {
                let r = r.intersect(&area)?.intersect(&screen)?;
                Some((w, r))
            })
            .filter(|(_, r)| !r.is_empty())
            .collect();
        if windows.is_empty() || width == 0 || height == 0 {
            return Ok(None);
        }
        let depth = self.get_screen_info().root_depth;
        let tmp = self.backend.create_pixmap(width, height, depth)?;
        let gc = BackendGC::default();
        let pixmap = BackendDrawable::Pixmap(tmp);
        self.backend.copy_area(
            BackendDrawable::Pixmap(root),
            pixmap,
            &gc,
            x,
            y,
            width,
            height,
            0,
            0,
        )?;
        for (w, r) in windows {
            let Some(info) = self.window_info.get(&w) else {
                continue;
            };
            let bw = info.border_width as i32;
            let (wx, wy) = (info.x as i32 + bw, info.y as i32 + bw);
            // Read through the server: COMPOSITE automatic redirection
            // keeps the contents in a backing pixmap
            let image = self.read_window(w, r.x - wx, r.y - wy, r.w as u16, r.h as u16);
            let (_, _, data) = match image {
                Ok(i) => i,
                Err(e) => {
                    log::debug!("Cannot read window 0x{:x}: {}", w.id().get(), e);
                    continue;
                }
            };
            if let Err(e) = self.backend.put_image(
                pixmap,
                &gc,
                r.w as u16,
                r.h as u16,
                (r.x - x as i32) as i16,
                (r.y - y as i32) as i16,
                depth,
                2,
                &data,
            ) {
                log::debug!("Cannot compose window 0x{:x}: {}", w.id().get(), e);
            }
        }
        Ok(Some(tmp))
    }

    /// ZPixmap contents of an area of a window (not the root)
    fn read_window(
        &mut self,
        window: Window,
        x: i32,
        y: i32,
        width: u16,
        height: u16,
    ) -> Result<(u8, u32, Vec<u8>)> {
        let (drawable, dx, dy) = self.read_target(Drawable::Window(window))?;
        self.backend.get_image(
            drawable,
            super::shift(x as i16, dx),
            super::shift(y as i16, dy),
            width,
            height,
            !0,
            2,
        )
    }

    /// GetImage on the root: the screen contents (root backing and the
    /// visible top-level windows)
    pub(crate) fn get_root_image(
        &mut self,
        x: i16,
        y: i16,
        width: u16,
        height: u16,
        plane_mask: u32,
        format: u8,
    ) -> Result<(u8, u32, Vec<u8>)> {
        match self.compose_root(x, y, width, height)? {
            Some(tmp) => {
                let image = self.backend.get_image(
                    BackendDrawable::Pixmap(tmp),
                    0,
                    0,
                    width,
                    height,
                    plane_mask,
                    format,
                );
                self.backend.free_pixmap(tmp)?;
                image
            }
            None => {
                let root = self
                    .root_drawable()
                    .ok_or("The root window has no contents")?;
                self.backend
                    .get_image(root, x, y, width, height, plane_mask, format)
            }
        }
    }

    /// Source of a CopyArea/CopyPlane from the root with an
    /// IncludeInferiors GC: a temporary pixmap with the screen contents of
    /// the source area (copy from (0, 0)), to free with
    /// `release_root_source`. None: copy from the root backing.
    pub(crate) fn root_source(
        &mut self,
        x: i16,
        y: i16,
        width: u16,
        height: u16,
    ) -> Result<Option<usize>> {
        // Limit to the screen
        let (x0, y0) = (x.max(0), y.max(0));
        let x1 = (x as i32 + width as i32).min(self.root.width as i32);
        let y1 = (y as i32 + height as i32).min(self.root.height as i32);
        if x1 <= x0 as i32 || y1 <= y0 as i32 || (x0, y0) != (x, y) {
            // Partly off-screen sources: no composition (rare)
            return Ok(None);
        }
        self.compose_root(x, y, (x1 - x as i32) as u16, (y1 - y as i32) as u16)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::null::NullBackend;
    use crate::protocol::{GContext, Pixmap, VisualID};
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
