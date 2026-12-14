//! Null Backend - Minimal backend for testing
//!
//! This backend accepts all commands but doesn't perform any actual rendering.
//! It's useful for testing the protocol implementation without requiring a
//! real display system.

use super::*;
use crate::protocol::*;

pub struct NullBackend {
    next_window_id: usize,
    next_pixmap_id: usize,
    next_cursor_id: usize,
    /// Optional record of window-hierarchy/decoration calls, for tests
    log: Option<std::sync::Arc<std::sync::Mutex<Vec<String>>>>,
    /// Keyboard layout reported by `keyboard_layout` (None = default)
    layout: Option<KeyboardLayout>,
    /// Simulated native clipboard (None = clipboard not supported)
    clipboard: Option<NullClipboard>,
    /// Screen size (width, height) reported by `get_screen_info`, shared
    /// so tests can simulate a screen size change
    screen_size: std::sync::Arc<std::sync::Mutex<(u16, u16)>>,
    /// Event mask of every window created, for tests
    event_masks: std::sync::Arc<std::sync::Mutex<Vec<u32>>>,
    /// Pixels written by 32bpp ZPixmap PutImage, read back by GetImage
    /// (everything else reads as 0); only kept for tests that enable it
    pixels: Option<std::collections::HashMap<(BackendDrawable, i32, i32), u32>>,
    /// Native windows currently mapped, for tests
    mapped: std::sync::Arc<std::sync::Mutex<std::collections::HashSet<usize>>>,
    /// Size of every pixmap, for tiled fills in the pixel store
    pixmap_sizes: std::collections::HashMap<usize, (u16, u16)>,
}

/// State of the simulated native clipboard of the null backend
#[derive(Debug, Default)]
pub struct NullClipboardState {
    /// Current native clipboard contents
    pub texts: std::collections::HashMap<ClipboardSelection, String>,
    /// Changes made by "native applications", reported by `poll_events`
    pub pending: Vec<ClipboardSelection>,
    /// Every `clipboard_set_text` call made by the server
    pub set_calls: Vec<(ClipboardSelection, String)>,
    /// Simulate a clipboard with promises (`clipboard_offer` accepted)
    pub lazy: bool,
    /// Selections currently offered lazily by the server
    pub offers: Vec<ClipboardSelection>,
    /// Native pastes of offered selections, reported by `poll_events`
    pub requests: Vec<ClipboardSelection>,
    /// Every `clipboard_provide` call made by the server
    pub provided: Vec<(ClipboardSelection, Option<String>)>,
    /// Every `clipboard_withdraw` call made by the server
    pub withdrawn: Vec<ClipboardSelection>,
}

/// Shared handle to the simulated native clipboard, for tests
#[derive(Debug, Clone, Default)]
pub struct NullClipboard(pub std::sync::Arc<std::sync::Mutex<NullClipboardState>>);

impl NullClipboard {
    /// A native application copies `text`: the backend reports a
    /// `ClipboardChanged` event at the next poll
    pub fn native_copy(&self, selection: ClipboardSelection, text: &str) {
        let mut state = self.0.lock().unwrap();
        state.texts.insert(selection, text.to_string());
        state.pending.push(selection);
    }

    /// Current native clipboard text
    pub fn text(&self, selection: ClipboardSelection) -> Option<String> {
        self.0.lock().unwrap().texts.get(&selection).cloned()
    }

    /// Texts the server pushed to the native clipboard
    pub fn set_calls(&self) -> Vec<(ClipboardSelection, String)> {
        self.0.lock().unwrap().set_calls.clone()
    }

    /// A native application pastes `selection`: if the server offered it
    /// lazily, the backend reports a `ClipboardRequest` at the next poll
    pub fn native_paste(&self, selection: ClipboardSelection) {
        let mut state = self.0.lock().unwrap();
        if state.offers.contains(&selection) {
            state.requests.push(selection);
        }
    }

    /// Answers the server gave to native pastes
    pub fn provided(&self) -> Vec<(ClipboardSelection, Option<String>)> {
        self.0.lock().unwrap().provided.clone()
    }
}

impl NullBackend {
    pub fn new() -> Self {
        Self {
            next_window_id: 1,
            next_pixmap_id: 1,
            next_cursor_id: 1,
            log: None,
            layout: None,
            clipboard: None,
            screen_size: std::sync::Arc::new(std::sync::Mutex::new((1920, 1080))),
            event_masks: Default::default(),
            pixels: None,
            mapped: Default::default(),
            pixmap_sizes: Default::default(),
        }
    }

    /// Handle to the set of natively mapped windows
    pub fn mapped_windows(
        &self,
    ) -> std::sync::Arc<std::sync::Mutex<std::collections::HashSet<usize>>> {
        std::sync::Arc::clone(&self.mapped)
    }

    /// Event masks the windows were created with (in creation order)
    pub fn window_event_masks(&self) -> std::sync::Arc<std::sync::Mutex<Vec<u32>>> {
        std::sync::Arc::clone(&self.event_masks)
    }

    /// Handle to the simulated screen size (width, height)
    pub fn screen_size(&self) -> std::sync::Arc<std::sync::Mutex<(u16, u16)>> {
        std::sync::Arc::clone(&self.screen_size)
    }

    /// Simulate a native clipboard (CLIPBOARD and PRIMARY) through `clipboard`
    pub fn with_clipboard(mut self, clipboard: NullClipboard) -> Self {
        self.clipboard = Some(clipboard);
        self
    }

    /// Keep the pixels written by PutImage, solid or tiled Copy
    /// FillRectangle and CopyArea (honouring clip rectangles) so that GetImage returns them
    pub fn with_pixel_store(mut self) -> Self {
        self.pixels = Some(Default::default());
        self
    }

    /// Record reparent / border / cursor-visibility, text and font metric
    /// query calls into `log`
    pub fn with_log(mut self, log: std::sync::Arc<std::sync::Mutex<Vec<String>>>) -> Self {
        self.log = Some(log);
        self
    }

    /// Report a custom keyboard layout (as an upstream-forwarding backend would)
    pub fn with_layout(mut self, layout: KeyboardLayout) -> Self {
        self.layout = Some(layout);
        self
    }

    /// Whether the GC's clip rectangles (if any) contain (x, y)
    fn clipped_in(gc: &BackendGC, x: i32, y: i32) -> bool {
        let Some(rects) = &gc.clip_rectangles else {
            return true;
        };
        let (cx, cy) = (x - gc.clip_x_origin as i32, y - gc.clip_y_origin as i32);
        rects.iter().any(|r| {
            cx >= r.x as i32
                && cy >= r.y as i32
                && cx < r.x as i32 + r.width as i32
                && cy < r.y as i32 + r.height as i32
        })
    }

    fn record(&self, entry: String) {
        if let Some(log) = &self.log {
            log.lock().unwrap().push(entry);
        }
    }
}

impl Backend for NullBackend {
    fn init(&mut self) -> BackendResult<()> {
        Ok(())
    }

    fn get_screen_info(&self) -> BackendResult<ScreenInfo> {
        let (width, height) = *self.screen_size.lock().unwrap();
        Ok(ScreenInfo {
            width,
            height,
            // 96 dpi
            width_mm: (width as u32 * 254 / 960) as u16,
            height_mm: (height as u32 * 254 / 960) as u16,
            root_visual: VisualID::new(0x21),
            root_depth: 24,
            white_pixel: 0xFFFFFF,
            black_pixel: 0x000000,
        })
    }

    fn get_visuals(&self) -> BackendResult<Vec<VisualInfo>> {
        Ok(vec![VisualInfo {
            visual_id: VisualID::new(0x21),
            class: 4, // TrueColor
            bits_per_rgb: 8,
            colormap_entries: 256,
            red_mask: 0xFF0000,
            green_mask: 0x00FF00,
            blue_mask: 0x0000FF,
        }])
    }

    fn create_window(&mut self, params: WindowParams) -> BackendResult<BackendWindow> {
        self.event_masks.lock().unwrap().push(params.event_mask);
        let id = self.next_window_id;
        self.next_window_id += 1;
        Ok(BackendWindow(id))
    }

    fn destroy_window(&mut self, window: BackendWindow) -> BackendResult<()> {
        self.mapped.lock().unwrap().remove(&window.0);
        if let Some(px) = self.pixels.as_mut() {
            px.retain(|(d, _, _), _| *d != BackendDrawable::Window(window));
        }
        Ok(())
    }

    fn map_window(&mut self, window: BackendWindow) -> BackendResult<()> {
        self.mapped.lock().unwrap().insert(window.0);
        Ok(())
    }

    fn unmap_window(&mut self, window: BackendWindow) -> BackendResult<()> {
        self.mapped.lock().unwrap().remove(&window.0);
        Ok(())
    }

    fn configure_window(
        &mut self,
        _window: BackendWindow,
        _config: WindowConfig,
    ) -> BackendResult<()> {
        Ok(())
    }

    fn raise_window(&mut self, _window: BackendWindow) -> BackendResult<()> {
        Ok(())
    }

    fn lower_window(&mut self, _window: BackendWindow) -> BackendResult<()> {
        Ok(())
    }

    fn set_window_title(&mut self, _window: BackendWindow, _title: &str) -> BackendResult<()> {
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
        self.record(format!(
            "clear {} {} {} {} {}",
            window.0, x, y, width, height
        ));
        Ok(())
    }

    fn draw_rectangle(
        &mut self,
        _drawable: BackendDrawable,
        _gc: &BackendGC,
        _x: i16,
        _y: i16,
        _width: u16,
        _height: u16,
    ) -> BackendResult<()> {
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
        let Some(pixels) = self.pixels.as_mut() else {
            return Ok(());
        };
        if gc.function != GCFunction::Copy {
            return Ok(());
        }
        if gc.fill_style == FillStyle::Tiled {
            let Some(tile) = gc.tile else {
                return Ok(());
            };
            let Some(&(tw, th)) = self.pixmap_sizes.get(&tile) else {
                return Ok(());
            };
            let (tw, th) = (tw.max(1) as i32, th.max(1) as i32);
            let mut drawn = Vec::new();
            for py in y as i32..y as i32 + height as i32 {
                for px in x as i32..x as i32 + width as i32 {
                    if Self::clipped_in(gc, px, py) {
                        let tx = (px - gc.ts_x_origin as i32).rem_euclid(tw);
                        let ty = (py - gc.ts_y_origin as i32).rem_euclid(th);
                        let key = (BackendDrawable::Pixmap(tile), tx, ty);
                        drawn.push(((drawable, px, py), pixels.get(&key).copied().unwrap_or(0)));
                    }
                }
            }
            pixels.extend(drawn);
            return Ok(());
        }
        if gc.fill_style != FillStyle::Solid {
            return Ok(());
        }
        if gc.foreground & 0xff_ffff == 0 {
            // Unwritten pixels read as 0: forget the covered ones (cheap
            // for large fills such as the initial root background)
            let (x0, y0) = (x as i32, y as i32);
            let (x1, y1) = (x0 + width as i32, y0 + height as i32);
            pixels.retain(|&(d, px, py), _| {
                d != drawable
                    || px < x0
                    || py < y0
                    || px >= x1
                    || py >= y1
                    || !Self::clipped_in(gc, px, py)
            });
            return Ok(());
        }
        for py in y as i32..y as i32 + height as i32 {
            for px in x as i32..x as i32 + width as i32 {
                if Self::clipped_in(gc, px, py) {
                    pixels.insert((drawable, px, py), gc.foreground & 0xff_ffff);
                }
            }
        }
        Ok(())
    }

    fn draw_line(
        &mut self,
        _drawable: BackendDrawable,
        _gc: &BackendGC,
        _x1: i16,
        _y1: i16,
        _x2: i16,
        _y2: i16,
    ) -> BackendResult<()> {
        Ok(())
    }

    fn draw_points(
        &mut self,
        _drawable: BackendDrawable,
        _gc: &BackendGC,
        _points: &[Point],
    ) -> BackendResult<()> {
        Ok(())
    }

    fn draw_text(
        &mut self,
        _drawable: BackendDrawable,
        gc: &BackendGC,
        x: i16,
        y: i16,
        text: &str,
    ) -> BackendResult<()> {
        self.record(format!(
            "image_text {} {} {:?} {:?} {:?}",
            x, y, text, gc.font, gc.function
        ));
        Ok(())
    }

    fn draw_poly_text(
        &mut self,
        _drawable: BackendDrawable,
        gc: &BackendGC,
        x: i16,
        y: i16,
        text: &str,
    ) -> BackendResult<()> {
        self.record(format!(
            "poly_text {} {} {:?} {:?} {:?}",
            x, y, text, gc.font, gc.function
        ));
        Ok(())
    }

    fn draw_arcs(
        &mut self,
        _drawable: BackendDrawable,
        _gc: &BackendGC,
        _arcs: &[Arc],
    ) -> BackendResult<()> {
        Ok(())
    }

    fn fill_arcs(
        &mut self,
        _drawable: BackendDrawable,
        _gc: &BackendGC,
        _arcs: &[Arc],
    ) -> BackendResult<()> {
        Ok(())
    }

    fn fill_polygon(
        &mut self,
        _drawable: BackendDrawable,
        _gc: &BackendGC,
        _points: &[Point],
    ) -> BackendResult<()> {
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
        let Some(pixels) = self.pixels.as_mut() else {
            return Ok(());
        };
        let mut writes = Vec::new();
        for j in 0..height as i32 {
            for i in 0..width as i32 {
                let (dx, dy) = (dst_x as i32 + i, dst_y as i32 + j);
                if Self::clipped_in(gc, dx, dy) {
                    let p = pixels
                        .get(&(src, src_x as i32 + i, src_y as i32 + j))
                        .copied()
                        .unwrap_or(0);
                    writes.push(((dst, dx, dy), p));
                }
            }
        }
        pixels.extend(writes);
        Ok(())
    }

    fn create_pixmap(&mut self, width: u16, height: u16, _depth: u8) -> BackendResult<usize> {
        let id = self.next_pixmap_id;
        self.next_pixmap_id += 1;
        self.pixmap_sizes.insert(id, (width, height));
        Ok(id)
    }

    fn free_pixmap(&mut self, pixmap: usize) -> BackendResult<()> {
        self.pixmap_sizes.remove(&pixmap);
        if let Some(px) = self.pixels.as_mut() {
            px.retain(|(d, _, _), _| *d != BackendDrawable::Pixmap(pixmap));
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
        if gc.subwindow_mode == 1 {
            // Native windows are separate surfaces here: nothing is drawn
            // through the children, but the request is logged
            self.record(format!("put_image_inferiors {:?}", drawable));
        }
        let (w, h) = (width as usize, height as usize);
        let Some(pixels) = self.pixels.as_mut() else {
            return Ok(());
        };
        if format == 2 && depth >= 24 && data.len() >= w * h * 4 {
            for y in 0..h {
                for x in 0..w {
                    let o = (y * w + x) * 4;
                    let p = u32::from_le_bytes([data[o], data[o + 1], data[o + 2], data[o + 3]]);
                    let key = (drawable, dst_x as i32 + x as i32, dst_y as i32 + y as i32);
                    if Self::clipped_in(gc, key.1, key.2) {
                        pixels.insert(key, p & 0xff_ffff);
                    }
                }
            }
        }
        Ok(())
    }

    fn get_image(
        &mut self,
        drawable: BackendDrawable,
        x0: i16,
        y0: i16,
        width: u16,
        height: u16,
        _plane_mask: u32,
        _format: u8,
    ) -> BackendResult<(u8, u32, Vec<u8>)> {
        // Black unless written by PutImage; depth 24, visual 0x21, 32bpp
        let mut data = Vec::with_capacity(width as usize * height as usize * 4);
        for y in 0..height as i32 {
            for x in 0..width as i32 {
                let key = (drawable, x + x0 as i32, y + y0 as i32);
                let p = self
                    .pixels
                    .as_ref()
                    .and_then(|px| px.get(&key).copied())
                    .unwrap_or(0);
                data.extend_from_slice(&p.to_le_bytes());
            }
        }
        Ok((24, 0x21, data))
    }

    fn poll_events(&mut self) -> BackendResult<Vec<BackendEvent>> {
        let Some(clipboard) = &self.clipboard else {
            return Ok(vec![]);
        };
        let mut state = clipboard.0.lock().unwrap();
        let pending = std::mem::take(&mut state.pending);
        let requests = std::mem::take(&mut state.requests);
        Ok(pending
            .into_iter()
            .map(|selection| BackendEvent::ClipboardChanged { selection })
            .chain(
                requests
                    .into_iter()
                    .map(|selection| BackendEvent::ClipboardRequest { selection }),
            )
            .collect())
    }

    fn flush(&mut self) -> BackendResult<()> {
        Ok(())
    }

    fn wait_for_event(&mut self) -> BackendResult<BackendEvent> {
        // Just sleep to avoid busy-waiting
        std::thread::sleep(std::time::Duration::from_millis(100));
        Err("No events available".into())
    }

    fn create_standard_cursor(
        &mut self,
        _cursor_shape: StandardCursor,
    ) -> BackendResult<BackendCursor> {
        let id = self.next_cursor_id;
        self.next_cursor_id += 1;
        Ok(BackendCursor(id))
    }

    fn create_pixmap_cursor(
        &mut self,
        _source: usize,
        _mask: Option<usize>,
        _foreground: CursorColor,
        _background: CursorColor,
        _x_hot: u16,
        _y_hot: u16,
    ) -> BackendResult<BackendCursor> {
        let id = self.next_cursor_id;
        self.next_cursor_id += 1;
        Ok(BackendCursor(id))
    }

    fn recolor_cursor(
        &mut self,
        _cursor: BackendCursor,
        _foreground: CursorColor,
        _background: CursorColor,
    ) -> BackendResult<()> {
        Ok(())
    }

    fn list_system_fonts(&mut self) -> BackendResult<Vec<BackendFontInfo>> {
        // Return a minimal set of test fonts for the null backend
        Ok(vec![
            BackendFontInfo {
                xlfd_name: "-misc-fixed-medium-r-normal--13-120-75-75-c-80-iso8859-1".to_string(),
                family: "fixed".to_string(),
                weight: "medium".to_string(),
                slant: "r".to_string(),
                pixel_size: 13,
                point_size: 120,
                char_width: 80,
                ascent: 10,
                descent: 3,
                registry: "iso8859".to_string(),
                encoding: "1".to_string(),
            },
            BackendFontInfo {
                xlfd_name: "-misc-fixed-bold-r-normal--13-120-75-75-c-80-iso8859-1".to_string(),
                family: "fixed".to_string(),
                weight: "bold".to_string(),
                slant: "r".to_string(),
                pixel_size: 13,
                point_size: 120,
                char_width: 80,
                ascent: 10,
                descent: 3,
                registry: "iso8859".to_string(),
                encoding: "1".to_string(),
            },
            BackendFontInfo {
                xlfd_name: "-*-helvetica-medium-r-normal--12-120-75-75-p-67-iso8859-1".to_string(),
                family: "helvetica".to_string(),
                weight: "medium".to_string(),
                slant: "r".to_string(),
                pixel_size: 12,
                point_size: 120,
                char_width: 0, // proportional
                ascent: 9,
                descent: 3,
                registry: "iso8859".to_string(),
                encoding: "1".to_string(),
            },
        ])
    }

    /// No metrics (the server uses its built-in fallback font); the
    /// query is recorded so tests can check when fonts get measured
    fn query_font(&mut self, font_name: &str) -> BackendResult<Option<FontMetrics>> {
        self.record(format!("query_font {}", font_name));
        Ok(None)
    }

    fn keyboard_layout(&mut self) -> Option<KeyboardLayout> {
        self.layout.clone()
    }

    fn reparent_window(
        &mut self,
        window: BackendWindow,
        new_parent: Option<BackendWindow>,
        x: i16,
        y: i16,
    ) -> BackendResult<()> {
        self.record(format!(
            "reparent {} {:?} {} {}",
            window.0,
            new_parent.map(|p| p.0),
            x,
            y
        ));
        Ok(())
    }

    fn set_window_border(
        &mut self,
        window: BackendWindow,
        width: u16,
        pixel: Option<u32>,
    ) -> BackendResult<()> {
        self.record(format!("border {} {} {:?}", window.0, width, pixel));
        Ok(())
    }

    fn set_window_background(
        &mut self,
        window: BackendWindow,
        background: WindowBackground,
    ) -> BackendResult<()> {
        self.record(format!("background {} {:?}", window.0, background));
        Ok(())
    }

    fn set_window_border_pixmap(
        &mut self,
        window: BackendWindow,
        pixmap: usize,
    ) -> BackendResult<()> {
        self.record(format!("border_pixmap {} {}", window.0, pixmap));
        Ok(())
    }

    fn copy_window_border_pixmap(
        &mut self,
        window: BackendWindow,
        parent: BackendWindow,
    ) -> BackendResult<()> {
        self.record(format!("border_copy {} {}", window.0, parent.0));
        Ok(())
    }

    fn set_window_shape(
        &mut self,
        window: BackendWindow,
        kind: ShapeKind,
        rects: Option<&[Rectangle]>,
    ) -> BackendResult<()> {
        let rects = rects.map(|r| {
            r.iter()
                .map(|r| format!("{},{},{}x{}", r.x, r.y, r.width, r.height))
                .collect::<Vec<_>>()
                .join(" ")
        });
        self.record(format!("shape {} {:?} {:?}", window.0, kind, rects));
        Ok(())
    }

    fn warp_pointer(&mut self, x: i16, y: i16) -> BackendResult<()> {
        self.record(format!("warp {} {}", x, y));
        Ok(())
    }

    fn set_cursor_visible(&mut self, visible: bool) -> BackendResult<()> {
        self.record(format!("cursor_visible {}", visible));
        Ok(())
    }

    fn clipboard_supported(&self, _selection: ClipboardSelection) -> bool {
        self.clipboard.is_some()
    }

    fn clipboard_set_text(
        &mut self,
        selection: ClipboardSelection,
        text: &str,
    ) -> BackendResult<()> {
        if let Some(clipboard) = &self.clipboard {
            let mut state = clipboard.0.lock().unwrap();
            state.texts.insert(selection, text.to_string());
            state.set_calls.push((selection, text.to_string()));
            state.offers.retain(|&s| s != selection);
        }
        Ok(())
    }

    fn clipboard_offer(&mut self, selection: ClipboardSelection) -> BackendResult<bool> {
        let Some(clipboard) = &self.clipboard else {
            return Ok(false);
        };
        let mut state = clipboard.0.lock().unwrap();
        if !state.lazy {
            return Ok(false);
        }
        state.texts.remove(&selection);
        if !state.offers.contains(&selection) {
            state.offers.push(selection);
        }
        Ok(true)
    }

    fn clipboard_provide(
        &mut self,
        selection: ClipboardSelection,
        text: Option<&str>,
    ) -> BackendResult<()> {
        if let Some(clipboard) = &self.clipboard {
            let mut state = clipboard.0.lock().unwrap();
            state.provided.push((selection, text.map(str::to_string)));
            if let Some(text) = text {
                state.texts.insert(selection, text.to_string());
            }
        }
        Ok(())
    }

    fn clipboard_withdraw(&mut self, selection: ClipboardSelection) -> BackendResult<()> {
        if let Some(clipboard) = &self.clipboard {
            let mut state = clipboard.0.lock().unwrap();
            if state.offers.contains(&selection) {
                state.offers.retain(|&s| s != selection);
                state.texts.remove(&selection);
            }
            state.withdrawn.push(selection);
        }
        Ok(())
    }

    fn clipboard_get_text(
        &mut self,
        selection: ClipboardSelection,
    ) -> BackendResult<Option<String>> {
        Ok(self.clipboard.as_ref().and_then(|c| c.text(selection)))
    }
}
