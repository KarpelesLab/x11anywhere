//! Reading windows with their inferiors (IncludeInferiors semantics)
//!
//! GetImage of a window returns what the window shows on the screen,
//! including the contents of its mapped InputOutput inferiors; so do
//! CopyArea/CopyPlane from a window with an IncludeInferiors GC and RENDER
//! pictures on a window with subwindow-mode IncludeInferiors.
//!
//! Backends whose native windows are separate surfaces (Windows, Wayland,
//! the null backend) only return a window's own contents, so the server
//! composes the inferiors itself: the window's contents, then each visible
//! child (bottom-most first) — its border (pixel or tile) and its interior
//! read the same way, recursively — clipped to the child's bounding and
//! clip shapes and to the window. Backends reading the screen or a shared
//! buffer (`Backend::window_images_include_inferiors`: X11, macOS) are read
//! directly, as are windows of a COMPOSITE-redirected hierarchy (drawn
//! together into one backing pixmap). The root window is always composed:
//! its contents live in a server-side pixmap (see `root.rs`).
//!
//! A window without visible children in the area read is read directly
//! (one backend `get_image`).

use super::Server;
use crate::backend::region::{self, Rect};
use crate::backend::{BackendDrawable, BackendGC};
use crate::protocol::{FillStyle, Rectangle, Window, WindowClass};
use std::error::Error;

type Result<T> = std::result::Result<T, Box<dyn Error + Send + Sync>>;

/// A visible child as composed over its parent (parent coordinates)
#[derive(Debug, Clone)]
pub(crate) struct Layer {
    pub window: Window,
    /// Origin of the child's interior
    pub origin: (i32, i32),
    /// Where the child is drawn, border included: its outer rectangle
    /// within its bounding shape
    pub bounding: Vec<Rect>,
    /// Where its interior (and so its inferiors) shows: the interior
    /// within the clip and bounding shapes
    pub inside: Vec<Rect>,
}

/// Depth of every InputOutput window
const DEPTH: u8 = 24;

impl Server {
    /// Visible children of `window` (bottom-most first): mapped InputOutput
    /// windows that are shown (not hidden by a manual COMPOSITE
    /// redirection), with their shapes
    pub(crate) fn visible_children(&self, window: Window) -> Vec<Layer> {
        let Some(children) = self.children.get(&window) else {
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
                let (w, h) = (info.width as i32, info.height as i32);
                let origin = (info.x as i32 + bw, info.y as i32 + bw);
                let outer = Rect::new(info.x as i32, info.y as i32, w + 2 * bw, h + 2 * bw);
                let interior = Rect::new(origin.0, origin.1, w, h);
                let shape = |clip: bool, default: Rect| -> Vec<Rect> {
                    match self.ext.window_shape(c.id().get(), clip) {
                        Some(rects) => rects
                            .iter()
                            .filter_map(|r| r.translate(origin.0, origin.1).intersect(&default))
                            .collect(),
                        None => vec![default],
                    }
                };
                let bounding = shape(false, outer);
                let inside = region::intersect_regions(&shape(true, interior), &bounding);
                Some(Layer {
                    window: c,
                    origin,
                    bounding,
                    inside,
                })
            })
            .collect()
    }

    /// Size of the readable area of a window: its interior, the screen for
    /// the root
    fn read_bounds(&self, window: Window) -> Option<Rect> {
        if window == self.root_window {
            return Some(Rect::new(
                0,
                0,
                self.root.width as i32,
                self.root.height as i32,
            ));
        }
        let info = self.window_info.get(&window)?;
        Some(Rect::new(0, 0, info.width as i32, info.height as i32))
    }

    /// Whether reading `window` needs the server to compose its inferiors
    fn composes_inferiors(&self, window: Window) -> bool {
        window == self.root_window
            || !(self.backend.window_images_include_inferiors()
                || super::extensions::composite::in_redirected_hierarchy(self, window))
    }

    /// The contents of an area of `window` (window coordinates) with its
    /// visible inferiors over it: a new backend pixmap of the area's size
    /// (the caller frees it). None: no inferior shows in the area, or the
    /// backend reads them natively (read the window as is).
    pub(crate) fn compose_inferiors(
        &mut self,
        window: Window,
        x: i16,
        y: i16,
        width: u16,
        height: u16,
    ) -> Result<Option<usize>> {
        if width == 0 || height == 0 || !self.composes_inferiors(window) {
            return Ok(None);
        }
        let Some(bounds) = self.read_bounds(window) else {
            return Ok(None);
        };
        let Some(area) =
            Rect::new(x as i32, y as i32, width as i32, height as i32).intersect(&bounds)
        else {
            return Ok(None);
        };
        let layers: Vec<Layer> = self
            .visible_children(window)
            .into_iter()
            .filter(|l| !region::intersect(&l.bounding, &area).is_empty())
            .collect();
        if layers.is_empty() {
            return Ok(None);
        }
        let tmp = self.backend.create_pixmap(width, height, DEPTH)?;
        if let Err(e) = self.compose_into(tmp, window, (x as i32, y as i32), area, &layers) {
            let _ = self.backend.free_pixmap(tmp);
            return Err(e);
        }
        Ok(Some(tmp))
    }

    /// Fill `tmp` (holding the area of `window` at `at`) with the window's
    /// own contents in `area`, then the layers over them
    fn compose_into(
        &mut self,
        tmp: usize,
        window: Window,
        at: (i32, i32),
        area: Rect,
        layers: &[Layer],
    ) -> Result<()> {
        let pixmap = BackendDrawable::Pixmap(tmp);
        let gc = BackendGC::default();
        let (ax, ay) = ((area.x - at.0) as i16, (area.y - at.1) as i16);
        if window == self.root_window {
            let root = self.root.pixmap.ok_or("The root window has no contents")?;
            self.backend.copy_area(
                BackendDrawable::Pixmap(root),
                pixmap,
                &gc,
                area.x as i16,
                area.y as i16,
                area.w as u16,
                area.h as u16,
                ax,
                ay,
            )?;
        } else {
            let (_, _, data) =
                self.read_own(window, area.x, area.y, area.w as u16, area.h as u16)?;
            self.backend.put_image(
                pixmap,
                &gc,
                area.w as u16,
                area.h as u16,
                ax,
                ay,
                DEPTH,
                2,
                &data,
            )?;
        }
        for layer in layers {
            let border = region::intersect(
                &region::subtract_region(&layer.bounding, &layer.inside),
                &area,
            );
            if !border.is_empty() {
                self.paint_layer_border(tmp, layer, at, &border);
            }
            for r in region::intersect(&layer.inside, &area) {
                let (ox, oy) = layer.origin;
                let image = self.read_with_inferiors(
                    layer.window,
                    (r.x - ox) as i16,
                    (r.y - oy) as i16,
                    r.w as u16,
                    r.h as u16,
                );
                let data = match image {
                    Ok((_, _, data)) => data,
                    Err(e) => {
                        log::debug!("Cannot read window 0x{:x}: {}", layer.window.id().get(), e);
                        continue;
                    }
                };
                if let Err(e) = self.backend.put_image(
                    pixmap,
                    &gc,
                    r.w as u16,
                    r.h as u16,
                    (r.x - at.0) as i16,
                    (r.y - at.1) as i16,
                    DEPTH,
                    2,
                    &data,
                ) {
                    log::debug!(
                        "Cannot compose window 0x{:x}: {}",
                        layer.window.id().get(),
                        e
                    );
                }
            }
        }
        Ok(())
    }

    /// Paint the border of a layer (its pixel, or its tile with the origin
    /// at the child's interior) over `rects` (parent coordinates) of `tmp`
    fn paint_layer_border(&mut self, tmp: usize, layer: &Layer, at: (i32, i32), rects: &[Rect]) {
        let Some(info) = self.window_info.get(&layer.window) else {
            return;
        };
        let mut gc = BackendGC {
            foreground: info.border_pixel.unwrap_or(0),
            ..Default::default()
        };
        if let Some(&tile) = info.border_pixmap.and_then(|p| self.pixmaps.get(&p)) {
            gc.fill_style = FillStyle::Tiled;
            gc.tile = Some(tile);
            gc.ts_x_origin = (layer.origin.0 - at.0) as i16;
            gc.ts_y_origin = (layer.origin.1 - at.1) as i16;
        }
        let rects: Vec<Rectangle> = super::extensions::composite::to_rectangles(
            &rects
                .iter()
                .map(|r| r.translate(-at.0, -at.1))
                .collect::<Vec<_>>(),
        );
        if let Err(e) = self
            .backend
            .fill_rectangles(BackendDrawable::Pixmap(tmp), &gc, &rects)
        {
            log::debug!("Cannot compose a window border: {}", e);
        }
    }

    /// ZPixmap contents (all planes) of an area of a window, without the
    /// server composing its inferiors: the root backing for the root, else
    /// the native window or its COMPOSITE backing pixmap
    fn read_own(
        &mut self,
        window: Window,
        x: i32,
        y: i32,
        width: u16,
        height: u16,
    ) -> Result<(u8, u32, Vec<u8>)> {
        let (drawable, dx, dy) = self.read_target(crate::protocol::Drawable::Window(window))?;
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

    /// ZPixmap contents (all planes) of an area of a window including its
    /// visible inferiors
    pub(crate) fn read_with_inferiors(
        &mut self,
        window: Window,
        x: i16,
        y: i16,
        width: u16,
        height: u16,
    ) -> Result<(u8, u32, Vec<u8>)> {
        self.get_window_image(window, x, y, width, height, !0, 2)
    }

    /// GetImage of a window: its contents with its visible inferiors (the
    /// screen for the root)
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn get_window_image(
        &mut self,
        window: Window,
        x: i16,
        y: i16,
        width: u16,
        height: u16,
        plane_mask: u32,
        format: u8,
    ) -> Result<(u8, u32, Vec<u8>)> {
        match self.compose_inferiors(window, x, y, width, height)? {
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
                let (drawable, dx, dy) =
                    self.read_target(crate::protocol::Drawable::Window(window))?;
                self.backend.get_image(
                    drawable,
                    super::shift(x, dx),
                    super::shift(y, dy),
                    width,
                    height,
                    plane_mask,
                    format,
                )
            }
        }
    }

    /// Source of a CopyArea/CopyPlane from a window with an
    /// IncludeInferiors GC: a temporary pixmap with the composed contents
    /// of the source area (copy from (0, 0)), to free with
    /// `release_copy_source`. None: copy from the window itself (no
    /// inferior in the area, or a source partly outside the window).
    pub(crate) fn inferiors_source(
        &mut self,
        window: Window,
        x: i16,
        y: i16,
        width: u16,
        height: u16,
    ) -> Result<Option<usize>> {
        let Some(bounds) = self.read_bounds(window) else {
            return Ok(None);
        };
        let (x0, y0) = (x.max(0), y.max(0));
        let x1 = (x as i32 + width as i32).min(bounds.w);
        let y1 = (y as i32 + height as i32).min(bounds.h);
        if x1 <= x0 as i32 || y1 <= y0 as i32 || (x0, y0) != (x, y) {
            // Sources partly outside the window: no composition (rare)
            return Ok(None);
        }
        self.compose_inferiors(window, x, y, (x1 - x as i32) as u16, (y1 - y as i32) as u16)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::null::NullBackend;
    use crate::protocol::{Drawable, GContext, Pixmap, VisualID};
    use crate::server::dispatch::WindowAttributes;

    fn server() -> Server {
        let backend = NullBackend::new().with_pixel_store();
        *backend.screen_size().lock().unwrap() = (64, 48);
        let mut s = Server::new(Box::new(backend)).unwrap();
        s.register_client();
        s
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

    #[allow(clippy::too_many_arguments)]
    fn window(s: &mut Server, id: u32, parent: u32, x: i16, y: i16, w: u16, h: u16, bw: u16) {
        let attrs = WindowAttributes {
            border_pixel: Some(0x80_8080),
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
        s.map_window(Window::new(id), 1).unwrap();
    }

    fn at(data: &[u8], width: usize, x: usize, y: usize) -> u32 {
        let o = (y * width + x) * 4;
        u32::from_le_bytes([data[o], data[o + 1], data[o + 2], data[o + 3]])
    }

    /// Top-level 0x40_0001 (32x24 at (2, 2), no border) with a child
    /// 0x40_0002 (8x8 at (4, 4), border 1) holding a grandchild 0x40_0003
    /// (4x4 at (2, 2)), each filled with its own colour
    fn tree() -> Server {
        let mut s = server();
        let root = s.root_window().id().get();
        window(&mut s, 0x40_0001, root, 2, 2, 32, 24, 0);
        window(&mut s, 0x40_0002, 0x40_0001, 4, 4, 8, 8, 1);
        window(&mut s, 0x40_0003, 0x40_0002, 2, 2, 4, 4, 0);
        let w = |id| Drawable::Window(Window::new(id));
        fill(&mut s, w(0x40_0001), 0x00_00ff, (0, 0, 32, 24));
        fill(&mut s, w(0x40_0002), 0x00_ff00, (0, 0, 8, 8));
        fill(&mut s, w(0x40_0003), 0xff_0000, (0, 0, 4, 4));
        s
    }

    #[test]
    fn get_image_of_a_window_includes_its_inferiors() {
        let mut s = tree();
        let d = Drawable::Window(Window::new(0x40_0001));
        let (depth, _, data) = s.get_image(d, 0, 0, 16, 16, !0, 2).unwrap();
        assert_eq!(depth, 24);
        assert_eq!(at(&data, 16, 1, 1), 0x00_00ff); // the window itself
        assert_eq!(at(&data, 16, 4, 4), 0x80_8080); // child border
        assert_eq!(at(&data, 16, 5, 5), 0x00_ff00); // child interior
        assert_eq!(at(&data, 16, 8, 8), 0xff_0000); // grandchild
        assert_eq!(at(&data, 16, 14, 14), 0x00_00ff);
        // The child alone: itself and the grandchild
        let c = Drawable::Window(Window::new(0x40_0002));
        let (_, _, data) = s.get_image(c, 0, 0, 8, 8, !0, 2).unwrap();
        assert_eq!(at(&data, 8, 0, 0), 0x00_ff00);
        assert_eq!(at(&data, 8, 3, 3), 0xff_0000);
        // The root: everything
        let r = Drawable::Window(s.root_window());
        let (_, _, data) = s.get_image(r, 0, 0, 16, 16, !0, 2).unwrap();
        assert_eq!(at(&data, 16, 0, 0), 0);
        assert_eq!(at(&data, 16, 3, 3), 0x00_00ff);
        assert_eq!(at(&data, 16, 10, 10), 0xff_0000);
        // An unmapped child is not shown
        s.unmap_window(Window::new(0x40_0003)).unwrap();
        let (_, _, data) = s.get_image(d, 0, 0, 16, 16, !0, 2).unwrap();
        assert_eq!(at(&data, 16, 8, 8), 0x00_ff00);
    }

    #[test]
    fn shaped_children_show_inside_their_shape() {
        let mut s = tree();
        // Bounding shape of the child: its left half (interior coordinates)
        crate::server::extensions::set_window_shape_for_tests(
            &mut s,
            0x40_0002,
            false,
            Some(&[Rect::new(-1, -1, 5, 10)]),
        );
        let d = Drawable::Window(Window::new(0x40_0001));
        let (_, _, data) = s.get_image(d, 0, 0, 16, 16, !0, 2).unwrap();
        assert_eq!(at(&data, 16, 6, 6), 0x00_ff00);
        assert_eq!(at(&data, 16, 10, 10), 0x00_00ff); // outside the shape
    }

    #[test]
    fn copy_area_with_include_inferiors_copies_the_children() {
        let mut s = tree();
        let d = Drawable::Window(Window::new(0x40_0001));
        s.create_pixmap(0x60_0000, 8, 8, 24).unwrap();
        let p = Drawable::Pixmap(Pixmap::new(0x60_0000));
        let gc = GContext::new(0x51_0000);
        s.create_gc(gc, d, &[]).unwrap();
        // ClipByChildren: the window's own contents
        s.copy_area(d, p, gc, 6, 6, 0, 0, 4, 4).unwrap();
        let px = |s: &mut Server| s.get_image(p, 1, 1, 1, 1, !0, 2).unwrap().2;
        assert_eq!(at(&px(&mut s), 1, 0, 0), 0x00_00ff);
        // IncludeInferiors: the grandchild
        s.change_gc(gc, &[(1 << 15, 1)]).unwrap();
        s.copy_area(d, p, gc, 6, 6, 0, 0, 4, 4).unwrap();
        assert_eq!(at(&px(&mut s), 1, 0, 0), 0xff_0000);
    }
}
