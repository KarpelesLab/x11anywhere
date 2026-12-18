//! macOS Backend - Using Swift/Cocoa via FFI
//!
//! This backend provides X11 protocol support on macOS using a Swift wrapper
//! around native Cocoa and Core Graphics APIs. The Swift code handles all
//! Cocoa interactions and exposes a C API that Rust calls via FFI.

use super::region::{self, Area, ClipNode, ClipTree, Rect, ShapeRegion};
use super::xlfd::{parse_font_name, FontRequest, FontTable};
use super::*;
use crate::protocol::*;
use std::cell::RefCell;
use std::collections::HashMap;
use std::ffi::{CStr, CString};
use std::os::raw::c_char;

#[path = "macos_clipboard.rs"]
mod clipboard;

// FFI declarations for Swift backend
type BackendHandle = *mut std::ffi::c_void;

extern "C" {
    fn macos_backend_create() -> BackendHandle;
    fn macos_backend_destroy(handle: BackendHandle);
    fn macos_backend_get_screen_info(
        handle: BackendHandle,
        width: *mut i32,
        height: *mut i32,
        width_mm: *mut i32,
        height_mm: *mut i32,
    ) -> i32;

    fn macos_backend_create_window(
        handle: BackendHandle,
        x: i32,
        y: i32,
        width: i32,
        height: i32,
    ) -> i32;
    fn macos_backend_destroy_window(handle: BackendHandle, window_id: i32) -> i32;
    fn macos_backend_map_window(handle: BackendHandle, window_id: i32) -> i32;
    fn macos_backend_unmap_window(handle: BackendHandle, window_id: i32) -> i32;
    fn macos_backend_configure_window(
        handle: BackendHandle,
        window_id: i32,
        x: i32,
        y: i32,
        width: i32,
        height: i32,
    ) -> i32;
    fn macos_backend_raise_window(handle: BackendHandle, window_id: i32) -> i32;
    fn macos_backend_lower_window(handle: BackendHandle, window_id: i32) -> i32;
    fn macos_backend_set_window_title(
        handle: BackendHandle,
        window_id: i32,
        title: *const c_char,
    ) -> i32;

    fn macos_backend_create_pixmap(handle: BackendHandle, width: i32, height: i32) -> i32;
    fn macos_backend_free_pixmap(handle: BackendHandle, pixmap_id: i32) -> i32;

    /// Set the GC used by subsequent drawing calls. `values` holds
    /// `GC_VALUE_COUNT` packed values (layout documented in `set_gc` and in
    /// MacOSBackend.swift), `clip_rects` holds `clip_rect_count` (x, y, w, h)
    /// quadruples in drawable coordinates, `dashes` holds the dash pattern.
    fn macos_backend_set_gc(
        handle: BackendHandle,
        values: *const i32,
        value_count: i32,
        clip_rects: *const i32,
        clip_rect_count: i32,
        dashes: *const u8,
        dash_count: i32,
    ) -> i32;

    fn macos_backend_clear_area(
        handle: BackendHandle,
        window_id: i32,
        x: i32,
        y: i32,
        width: i32,
        height: i32,
    ) -> i32;
    fn macos_backend_draw_rectangle(
        handle: BackendHandle,
        is_window: i32,
        drawable_id: i32,
        x: i32,
        y: i32,
        width: i32,
        height: i32,
    ) -> i32;
    fn macos_backend_fill_rectangle(
        handle: BackendHandle,
        is_window: i32,
        drawable_id: i32,
        x: i32,
        y: i32,
        width: i32,
        height: i32,
    ) -> i32;
    /// `points` holds `point_count` (x, y) pairs; `segments != 0` draws
    /// independent segments from consecutive pairs, otherwise a polyline.
    fn macos_backend_draw_lines(
        handle: BackendHandle,
        is_window: i32,
        drawable_id: i32,
        points: *const i32,
        point_count: i32,
        segments: i32,
    ) -> i32;
    fn macos_backend_draw_points(
        handle: BackendHandle,
        is_window: i32,
        drawable_id: i32,
        points: *const i32,
        point_count: i32,
    ) -> i32;

    fn macos_backend_draw_arc(
        handle: BackendHandle,
        is_window: i32,
        drawable_id: i32,
        x: i32,
        y: i32,
        width: i32,
        height: i32,
        angle1: i32,
        angle2: i32,
    ) -> i32;

    fn macos_backend_fill_arc(
        handle: BackendHandle,
        is_window: i32,
        drawable_id: i32,
        x: i32,
        y: i32,
        width: i32,
        height: i32,
        angle1: i32,
        angle2: i32,
    ) -> i32;

    fn macos_backend_fill_polygon(
        handle: BackendHandle,
        is_window: i32,
        drawable_id: i32,
        points: *const i32,
        point_count: i32,
    ) -> i32;

    /// `data` is 32bpp little-endian BGRX, top row first, `width * 4` bytes per row
    fn macos_backend_put_image(
        handle: BackendHandle,
        is_window: i32,
        drawable_id: i32,
        width: i32,
        height: i32,
        dst_x: i32,
        dst_y: i32,
        data: *const u8,
        data_length: i32,
    ) -> i32;

    fn macos_backend_get_image(
        handle: BackendHandle,
        is_window: i32,
        drawable_id: i32,
        x: i32,
        y: i32,
        width: i32,
        height: i32,
        buffer: *mut u8,
        buffer_size: i32,
    ) -> i32;

    fn macos_backend_copy_area(
        handle: BackendHandle,
        src_is_window: i32,
        src_drawable_id: i32,
        dst_is_window: i32,
        dst_drawable_id: i32,
        src_x: i32,
        src_y: i32,
        width: i32,
        height: i32,
        dst_x: i32,
        dst_y: i32,
    ) -> i32;

    fn macos_backend_flush(handle: BackendHandle) -> i32;

    // Draws `text` with its baseline origin at (x, y). `image` != 0:
    // ImageText (background box font ascent + descent high and text advance
    // wide, then glyphs); 0: PolyText (glyphs only, through the fill style).
    // `font_id` 0 (or unknown) selects the default `fixed` equivalent.
    fn macos_backend_draw_text(
        handle: BackendHandle,
        is_window: i32,
        drawable_id: i32,
        x: i32,
        y: i32,
        text: *const c_char,
        font_id: u32,
        image: i32,
    ) -> i32;

    // Core Text font for X11 font `font_id`: `family` (UTF-8, "" = none)
    // if installed, else a face of `generic` (0 mono, 1 sans, 2 serif);
    // `weight` CSS 100-900, `italic` 0/1, `pixel_size` = ascent + descent,
    // `char_width` > 0: scaled horizontally so "0" advances that many
    // pixels (the cells of character cell fonts), 0 = natural width.
    fn macos_backend_open_font(
        handle: BackendHandle,
        font_id: u32,
        family: *const c_char,
        generic: i32,
        weight: i32,
        italic: i32,
        pixel_size: i32,
        char_width: i32,
    ) -> i32;
    fn macos_backend_close_font(handle: BackendHandle, font_id: u32) -> i32;
    // Per-character metrics (5 ints each: lsb, rsb, advance, ascent,
    // descent) of `count` characters from U+`first` of the font the same
    // arguments as macos_backend_open_font would open, characters it
    // lacks measured in the fallback font draw_text uses for them;
    // characters no font has are all-zero
    fn macos_backend_font_char_metrics(
        handle: BackendHandle,
        family: *const c_char,
        generic: i32,
        weight: i32,
        italic: i32,
        pixel_size: i32,
        char_width: i32,
        first: u32,
        count: i32,
        out: *mut i32,
    ) -> i32;
    // Integer metrics of the font the same arguments would open
    fn macos_backend_font_metrics(
        handle: BackendHandle,
        family: *const c_char,
        generic: i32,
        weight: i32,
        italic: i32,
        pixel_size: i32,
        char_width: i32,
        ascent: *mut i32,
        descent: *mut i32,
        advance: *mut i32,
    ) -> i32;

    fn macos_backend_poll_event(
        handle: BackendHandle,
        event_type: *mut i32,
        window_id: *mut i32,
        x: *mut i32,
        y: *mut i32,
        width: *mut i32,
        height: *mut i32,
        keycode: *mut i32,
        button: *mut i32,
        state: *mut i32,
        time: *mut i32,
    ) -> i32;
    fn macos_backend_wait_for_event(
        handle: BackendHandle,
        event_type: *mut i32,
        window_id: *mut i32,
        x: *mut i32,
        y: *mut i32,
        width: *mut i32,
        height: *mut i32,
        keycode: *mut i32,
        button: *mut i32,
        state: *mut i32,
        time: *mut i32,
    ) -> i32;

    // Cursor operations
    fn macos_backend_create_cursor(handle: BackendHandle, cursor_type: i32) -> i32;
    fn macos_backend_create_pixmap_cursor(
        handle: BackendHandle,
        source_id: i32,
        mask_id: i32,
        foreground: u32,
        background: u32,
        x_hot: i32,
        y_hot: i32,
    ) -> i32;
    fn macos_backend_recolor_cursor(
        handle: BackendHandle,
        cursor_id: i32,
        foreground: u32,
        background: u32,
    ) -> i32;
    fn macos_backend_free_cursor(handle: BackendHandle, cursor_id: i32) -> i32;
    fn macos_backend_set_window_cursor(
        handle: BackendHandle,
        window_id: i32,
        cursor_id: i32,
    ) -> i32;
    // Hide (visible == 0) or show the pointer (NSCursor.hide / unhide)
    fn macos_backend_set_cursor_visible(handle: BackendHandle, visible: i32) -> i32;
    fn macos_backend_warp_pointer(handle: BackendHandle, x: i32, y: i32) -> i32;
    // SHAPE region of a top-level window: kind 0 = bounding, 1 = clip,
    // 2 = input; `rects` holds `count` (x, y, width, height) quadruples
    // relative to the content area; count < 0 removes the shape
    fn macos_backend_set_window_shape(
        handle: BackendHandle,
        window_id: i32,
        kind: i32,
        rects: *const i32,
        count: i32,
    ) -> i32;

    // Font enumeration (CoreText). Returns a malloc'd string to be released
    // with macos_backend_free_string.
    fn macos_backend_list_fonts(handle: BackendHandle) -> *mut c_char;
    fn macos_backend_free_string(ptr: *mut c_char);
}

/// Number of packed values passed to `macos_backend_set_gc`
const GC_VALUE_COUNT: usize = 20;

/// Pixmap data stored per-pixmap
struct PixmapData {
    /// Swift pixmap ID
    swift_id: i32,
    /// X11 depth the pixmap was created with (1 = bitmap)
    depth: u8,
    width: u16,
    height: u16,
}

/// A drawable resolved to its Swift buffer
#[derive(Debug, Clone, Copy)]
struct Target {
    /// 1 for a window buffer, 0 for a pixmap
    is_window: i32,
    /// Swift window or pixmap ID
    id: i32,
    /// Offset of the drawable inside the Swift buffer (child windows share
    /// their top-level window's buffer)
    x_off: i32,
    y_off: i32,
}

impl Target {
    /// Flatten points to (x, y) pairs in buffer coordinates
    fn flatten(&self, points: impl Iterator<Item = (i16, i16)>) -> Vec<i32> {
        points
            .flat_map(|(x, y)| [x as i32 + self.x_off, y as i32 + self.y_off])
            .collect()
    }
}

/// Pixel value stored in a depth-1 pixmap for an X11 bit value: bitmaps are
/// kept as black (0) / white (1) so any non-zero pixel reads as a 1 bit.
fn bit_pixel(value: u32) -> u32 {
    if value & 1 != 0 {
        0x00ff_ffff
    } else {
        0
    }
}

/// Pack a GC into the value array understood by `macos_backend_set_gc`
/// (layout documented in MacOSBackend.swift, `kX11GCValueCount`).
///
/// `depth1` normalises colours and plane mask for drawing on a bitmap;
/// (`x_off`, `y_off`) translate drawable-relative origins to buffer
/// coordinates; `pixmap_id` maps a backend pixmap handle to a Swift ID (0 = none).
fn pack_gc(
    gc: &BackendGC,
    depth1: bool,
    x_off: i32,
    y_off: i32,
    pixmap_id: impl Fn(Option<usize>) -> i32,
) -> [i32; GC_VALUE_COUNT] {
    let (foreground, background, plane_mask) = if depth1 {
        (
            bit_pixel(gc.foreground),
            bit_pixel(gc.background),
            if gc.plane_mask & 1 != 0 { u32::MAX } else { 0 },
        )
    } else {
        (
            gc.foreground & 0x00ff_ffff,
            gc.background & 0x00ff_ffff,
            gc.plane_mask,
        )
    };
    [
        gc.function as i32,
        plane_mask as i32,
        foreground as i32,
        background as i32,
        gc.line_width as i32,
        gc.line_style as i32,
        gc.cap_style as i32,
        gc.join_style as i32,
        gc.fill_style as i32,
        gc.fill_rule as i32,
        gc.arc_mode as i32,
        pixmap_id(gc.tile),
        pixmap_id(gc.stipple),
        gc.ts_x_origin as i32 + x_off,
        gc.ts_y_origin as i32 + y_off,
        gc.clip_x_origin as i32 + x_off,
        gc.clip_y_origin as i32 + y_off,
        pixmap_id(gc.clip_mask),
        gc.clip_rectangles.is_some() as i32,
        gc.dash_offset as i32,
    ]
}

/// Convert X11 PutImage data to 32bpp little-endian BGRX (top row first,
/// `width * 4` bytes per row), the only layout the Swift side accepts.
///
/// Decoding (every format and depth, server-announced layout) is done by
/// [`super::ximage::decode_image`]. Pixel values are used as-is (TrueColor
/// 0xRRGGBB). For a depth-1 target only the low bit of each pixel is kept
/// (stored as black/white).
#[allow(clippy::too_many_arguments)]
fn image_to_bgrx(
    width: u16,
    height: u16,
    depth: u8,
    format: u8,
    data: &[u8],
    foreground: u32,
    background: u32,
    depth1_target: bool,
) -> Option<Vec<u8>> {
    let pixels =
        super::ximage::decode_image(width, height, depth, format, data, foreground, background)?;
    let mut out = Vec::with_capacity(pixels.len() * 4);
    for p in pixels {
        let p = if depth1_target {
            bit_pixel(p)
        } else {
            p & 0x00ff_ffff
        };
        out.extend_from_slice(&[p as u8, (p >> 8) as u8, (p >> 16) as u8, 0xff]);
    }
    Some(out)
}

/// Family of a font request as a C string for the Swift side ("" = none)
fn font_family_cstring(req: &FontRequest) -> CString {
    CString::new(req.family.clone().unwrap_or_default().replace('\0', "")).unwrap_or_default()
}

/// Map a CoreText weight trait (-1.0..1.0, scaled by 1000) to an XLFD weight
fn weight_name(weight_milli: i32) -> &'static str {
    match weight_milli {
        i32::MIN..=-500 => "thin",
        -499..=-250 => "light",
        -249..=249 => "medium",
        250..=349 => "demibold",
        350..=499 => "bold",
        _ => "black",
    }
}

/// Parse one line of `macos_backend_list_fonts` output:
/// `family \t weight*1000 \t italic \t monospace \t char_width \t ascent \t descent`
fn parse_font_line(line: &str) -> Option<BackendFontInfo> {
    let fields: Vec<&str> = line.split('\t').collect();
    if fields.len() != 7 || fields[0].is_empty() {
        return None;
    }
    let weight_milli: i32 = fields[1].parse().ok()?;
    let italic = fields[2] == "1";
    let monospace = fields[3] == "1";
    let char_width: u16 = fields[4].parse().ok()?;
    let ascent: i16 = fields[5].parse().ok()?;
    let descent: i16 = fields[6].parse().ok()?;
    let mut info = BackendFontInfo {
        xlfd_name: String::new(),
        family: fields[0].to_string(),
        weight: weight_name(weight_milli).to_string(),
        slant: if italic { "i" } else { "r" }.to_string(),
        pixel_size: 12,
        point_size: 120,
        char_width: if monospace { char_width } else { 0 },
        ascent,
        descent,
        registry: "iso10646".to_string(),
        encoding: "1".to_string(),
    };
    info.xlfd_name = info.generate_xlfd();
    Some(info)
}

/// Window data stored per-window
struct WindowData {
    /// Swift window ID (for top-level windows) or parent's swift_id (for child windows)
    swift_id: i32,
    width: u16,
    height: u16,
    x: i16,
    y: i16,
    cursor_id: i32,
    /// If this is a child window, stores the parent's backend window ID
    /// Child windows don't create their own NSWindow, they share the parent's
    parent_backend_id: Option<usize>,
    /// X11 border width and pixel; child window borders are painted into
    /// the shared buffer around the window (top-levels use the NSWindow frame)
    border_width: u16,
    border_pixel: u32,
    /// Copy of the border pixmap tiling the border (backend pixmap handle,
    /// owned by the window); replaces the pixel
    border_tile: Option<usize>,
    /// Background (CWBackPixel / CWBackPixmap)
    background: MacBackground,
    /// InputOnly windows neither draw nor obscure their siblings
    input_only: bool,
    /// Stacking position among siblings (higher = above)
    stack: i64,
    /// Whether the window is mapped
    mapped: bool,
}

/// SHAPE bounding and clip regions of a window (interior-relative,
/// disjoint rectangles; None = not shaped). Kept for every window: child
/// windows are masked by `backend::region`, top-levels natively (Swift),
/// and the regions stay valid when a window is reparented.
#[derive(Debug, Default, PartialEq)]
struct ShapeMasks {
    bounding: Option<Vec<Rect>>,
    clip: Option<Vec<Rect>>,
}

/// Window background
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MacBackground {
    None,
    ParentRelative,
    Pixel(u32),
    /// Copy of the background pixmap (backend pixmap handle, owned by the
    /// window), tiled from the window origin
    Tile(usize),
}

impl MacBackground {
    fn from_pixel(pixel: Option<u32>) -> Self {
        pixel.map_or(MacBackground::None, |p| {
            MacBackground::Pixel(p & 0x00ff_ffff)
        })
    }
}

/// The child windows sharing a top-level buffer, as a clip tree
struct ClipView<'a> {
    windows: &'a HashMap<usize, WindowData>,
    shapes: &'a HashMap<usize, ShapeMasks>,
}

impl ClipTree for ClipView<'_> {
    fn clip_shape(&self, id: usize, kind: ShapeRegion) -> Option<&[Rect]> {
        let s = self.shapes.get(&id)?;
        match kind {
            ShapeRegion::Bounding => s.bounding.as_deref(),
            ShapeRegion::Clip => s.clip.as_deref(),
        }
    }

    fn clip_node(&self, id: usize) -> Option<ClipNode> {
        let d = self.windows.get(&id)?;
        Some(ClipNode {
            parent: d.parent_backend_id,
            x: d.x as i32,
            y: d.y as i32,
            width: d.width as i32,
            height: d.height as i32,
            border_width: d.border_width as i32,
            mapped: d.mapped,
            input_only: d.input_only,
            stack: d.stack,
        })
    }

    fn clip_children(&self, id: usize) -> Vec<usize> {
        self.windows
            .iter()
            .filter(|(_, d)| d.parent_backend_id == Some(id))
            .map(|(&k, _)| k)
            .collect()
    }
}

pub struct MacOSBackend {
    /// Swift backend handle
    handle: BackendHandle,

    /// Whether the backend has been initialized
    initialized: bool,

    /// Screen dimensions
    screen_width: u16,
    screen_height: u16,

    /// Screen physical dimensions in millimeters
    screen_width_mm: u16,
    screen_height_mm: u16,

    /// Window handle mapping (backend window ID -> WindowData)
    windows: HashMap<usize, WindowData>,

    /// Pixmap handle mapping (pixmap ID -> Swift pixmap ID and depth)
    pixmaps: HashMap<usize, PixmapData>,

    /// Cursor handle mapping (cursor ID -> Swift cursor ID)
    cursors: HashMap<usize, i32>,

    /// X11 font ids opened on the Swift side (value = the id itself)
    fonts: FontTable<u32>,

    /// Per-character metrics of the Core Text fonts measured so far
    measured: crate::backend::fontmetrics::MeasuredFonts<FontRequest>,

    /// Next resource ID to allocate
    next_resource_id: usize,

    /// Event queue for polled events
    event_queue: Vec<BackendEvent>,

    /// NSPasteboard bridge state (see macos_clipboard.rs)
    clipboard: clipboard::MacClipboard,

    /// Debug mode flag
    debug: bool,

    /// Pointer hidden via set_cursor_visible(false)
    cursor_hidden: bool,

    /// Stacking counter for child windows (raise: +, lower: -)
    stack_seq: i64,

    /// SHAPE bounding/clip regions per window (see ShapeMasks)
    shapes: HashMap<usize, ShapeMasks>,

    /// Clip regions of windows (see backend::region), cleared whenever the
    /// window tree changes
    clip_cache: RefCell<HashMap<(usize, u8), Vec<Rect>>>,
}

impl MacOSBackend {
    /// Create a new macOS backend instance
    pub fn new() -> Self {
        Self {
            handle: std::ptr::null_mut(),
            initialized: false,
            screen_width: 1920,
            screen_height: 1080,
            screen_width_mm: 508,
            screen_height_mm: 285,
            windows: HashMap::new(),
            pixmaps: HashMap::new(),
            cursors: HashMap::new(),
            fonts: FontTable::default(),
            measured: Default::default(),
            next_resource_id: 1,
            event_queue: Vec::new(),
            clipboard: clipboard::MacClipboard::default(),
            debug: false,
            cursor_hidden: false,
            stack_seq: 0,
            shapes: HashMap::new(),
            clip_cache: RefCell::new(HashMap::new()),
        }
    }

    /// Map StandardCursor to macOS cursor type ID
    fn standard_cursor_to_macos_type(cursor: StandardCursor) -> i32 {
        match cursor {
            StandardCursor::LeftPtr | StandardCursor::Arrow | StandardCursor::TopLeftArrow => 0, // arrow
            StandardCursor::Xterm => 1, // IBeam
            StandardCursor::Crosshair | StandardCursor::Cross | StandardCursor::Tcross => 2, // crosshair
            StandardCursor::Hand1 | StandardCursor::Hand2 => 3, // pointingHand
            StandardCursor::Fleur => 4,                         // closedHand (move)
            StandardCursor::SbHDoubleArrow | StandardCursor::DoubleArrow => 5, // resizeLeftRight
            StandardCursor::SbVDoubleArrow => 6,                // resizeUpDown
            StandardCursor::Watch | StandardCursor::Clock => 7, // operationNotAllowed (closest to busy)
            StandardCursor::XCursor | StandardCursor::Pirate => 8, // operationNotAllowed
            _ => 0,                                             // Default to arrow
        }
    }

    /// Enable or disable debug mode
    #[allow(dead_code)]
    pub fn with_debug(mut self, debug: bool) -> Self {
        self.debug = debug;
        self
    }

    /// Resolve a drawable to its Swift buffer. Child windows share their
    /// top-level window's buffer and are drawn at their offset inside it.
    fn target(&self, drawable: BackendDrawable) -> BackendResult<Target> {
        match drawable {
            BackendDrawable::Window(w) => {
                let data = self.windows.get(&w.0).ok_or("Window not found")?;
                let (x_off, y_off) = self.interior_offset(w.0);
                Ok(Target {
                    is_window: 1,
                    id: data.swift_id,
                    x_off,
                    y_off,
                })
            }
            BackendDrawable::Pixmap(p) => {
                let data = self.pixmaps.get(&p).ok_or("Pixmap not found")?;
                Ok(Target {
                    is_window: 0,
                    id: data.swift_id,
                    x_off: 0,
                    y_off: 0,
                })
            }
        }
    }

    /// Origin of a window's interior in its top-level window's buffer: the
    /// sum of (x + border width) over the window and its ancestors below
    /// the top-level
    fn interior_offset(&self, mut id: usize) -> (i32, i32) {
        let (mut x, mut y) = (0, 0);
        for _ in 0..4096 {
            let Some(data) = self.windows.get(&id) else {
                break;
            };
            let Some(parent) = data.parent_backend_id else {
                break;
            };
            x += data.x as i32 + data.border_width as i32;
            y += data.y as i32 + data.border_width as i32;
            id = parent;
        }
        (x, y)
    }

    /// Set the Swift window of a window and all its descendants (they draw
    /// into their top-level window's buffer)
    fn retarget_subtree(&mut self, id: usize, swift_id: i32) {
        let mut stack = vec![id];
        while let Some(cur) = stack.pop() {
            if let Some(data) = self.windows.get_mut(&cur) {
                data.swift_id = swift_id;
            }
            stack.extend(
                self.windows
                    .iter()
                    .filter(|(_, d)| d.parent_backend_id == Some(cur))
                    .map(|(&k, _)| k),
            );
        }
    }

    /// The window tree changed: drop the cached clip regions
    fn invalidate_clip(&self) {
        self.clip_cache.borrow_mut().clear();
    }

    /// Visible region of a window in its top-level buffer (cached)
    fn region(&self, id: usize, what: Area) -> Vec<Rect> {
        let key = (id, what as u8);
        if let Some(r) = self.clip_cache.borrow().get(&key) {
            return r.clone();
        }
        let view = ClipView {
            windows: &self.windows,
            shapes: &self.shapes,
        };
        let r = region::visible_region(&view, id, what);
        self.clip_cache.borrow_mut().insert(key, r.clone());
        r
    }

    /// Window clip for drawing into `drawable` with `gc` (None = no
    /// clipping needed: a pixmap, or a top-level without mapped children)
    fn drawable_clip(&self, drawable: BackendDrawable, gc: &BackendGC) -> Option<Vec<Rect>> {
        let BackendDrawable::Window(w) = drawable else {
            return None;
        };
        let data = self.windows.get(&w.0)?;
        let what = if gc.subwindow_mode == 1 {
            Area::IncludeInferiors
        } else {
            Area::ClipByChildren
        };
        let region = self.region(w.0, what);
        let whole = [Rect::new(0, 0, data.width as i32, data.height as i32)];
        if data.parent_backend_id.is_none() && region == whole {
            return None;
        }
        Some(region)
    }

    /// Next stacking position: on top of (or, with `below`, under) every
    /// sibling
    fn next_stack(&mut self, below: bool) -> i64 {
        self.stack_seq += 1;
        if below {
            -self.stack_seq
        } else {
            self.stack_seq
        }
    }

    /// Paint the X11 border of a mapped child window into its parent,
    /// clipped to the visible part of the border; tiled when the border
    /// comes from a border pixmap
    fn draw_border(&mut self, id: usize) -> BackendResult<()> {
        let Some(data) = self.windows.get(&id) else {
            return Ok(());
        };
        let Some(parent) = data.parent_backend_id else {
            return Ok(());
        };
        if !data.mapped || data.border_width == 0 {
            return Ok(());
        }
        let region = self.region(id, Area::Border);
        if region.is_empty() {
            return Ok(());
        }
        let bw = data.border_width;
        let mut gc = BackendGC {
            foreground: data.border_pixel,
            ..Default::default()
        };
        if let Some(tile) = data.border_tile {
            // The tile origin is the window's interior origin
            gc.fill_style = FillStyle::Tiled;
            gc.tile = Some(tile);
            gc.ts_x_origin = data.x.saturating_add(bw as i16);
            gc.ts_y_origin = data.y.saturating_add(bw as i16);
        }
        let outer = (
            data.x as i32,
            data.y as i32,
            data.width as i32 + 2 * bw as i32,
            data.height as i32 + 2 * bw as i32,
        );
        let t = self.set_gc_clipped(
            BackendDrawable::Window(BackendWindow(parent)),
            &gc,
            Some(region),
        )?;
        unsafe {
            macos_backend_fill_rectangle(
                self.handle,
                t.is_window,
                t.id,
                outer.0 + t.x_off,
                outer.1 + t.y_off,
                outer.2,
                outer.3,
            );
        }
        Ok(())
    }

    /// Fill `rect` (window coordinates) of a window with its background,
    /// clipped like any drawing (ClipByChildren). ParentRelative uses the
    /// parent's background, tiled from the parent's origin. Background None
    /// paints white when `none_white` (exposures of a shared buffer, whose
    /// old contents are gone) and nothing otherwise (ClearArea).
    fn paint_background(&mut self, id: usize, rect: Rect, none_white: bool) -> BackendResult<()> {
        let Some(data) = self.windows.get(&id) else {
            return Ok(());
        };
        if data.input_only || rect.is_empty() {
            return Ok(());
        }
        let mut gc = BackendGC::default();
        let (mut cur, mut ox, mut oy) = (data, 0i32, 0i32);
        loop {
            match cur.background {
                MacBackground::Pixel(p) => {
                    gc.foreground = p;
                    break;
                }
                MacBackground::Tile(tile) => {
                    gc.fill_style = FillStyle::Tiled;
                    gc.tile = Some(tile);
                    gc.ts_x_origin = ox.clamp(i16::MIN as i32, i16::MAX as i32) as i16;
                    gc.ts_y_origin = oy.clamp(i16::MIN as i32, i16::MAX as i32) as i16;
                    break;
                }
                MacBackground::ParentRelative => {
                    let parent = cur.parent_backend_id.and_then(|p| self.windows.get(&p));
                    match parent {
                        Some(parent) => {
                            // The parent's tile origin, in this window's
                            // coordinates
                            ox -= cur.x as i32 + cur.border_width as i32;
                            oy -= cur.y as i32 + cur.border_width as i32;
                            cur = parent;
                        }
                        None if none_white => {
                            gc.foreground = 0x00ff_ffff;
                            break;
                        }
                        None => return Ok(()),
                    }
                }
                MacBackground::None if none_white => {
                    gc.foreground = 0x00ff_ffff;
                    break;
                }
                MacBackground::None => return Ok(()),
            }
        }
        let t = self.set_gc(BackendDrawable::Window(BackendWindow(id)), &gc)?;
        unsafe {
            macos_backend_fill_rectangle(
                self.handle,
                t.is_window,
                t.id,
                rect.x + t.x_off,
                rect.y + t.y_off,
                rect.w,
                rect.h,
            );
        }
        Ok(())
    }

    /// Repaint `rect` (interior coordinates of window `id`) after the
    /// windows covering it changed: the window's background, then the
    /// borders and backgrounds of its mapped children overlapping it, each
    /// of which gets an Expose for the overlap (and `id` too if
    /// `expose_self`). Contents of a shared buffer cannot be recovered, so
    /// the clients redraw them.
    fn repaint_area(&mut self, id: usize, rect: Rect, expose_self: bool) -> BackendResult<()> {
        let Some(data) = self.windows.get(&id) else {
            return Ok(());
        };
        let interior = Rect::new(0, 0, data.width as i32, data.height as i32);
        let Some(rect) = rect.intersect(&interior) else {
            return Ok(());
        };
        self.paint_background(id, rect, true)?;
        if expose_self {
            self.event_queue.push(BackendEvent::Expose {
                window: BackendWindow(id),
                x: rect.x as u16,
                y: rect.y as u16,
                width: rect.w as u16,
                height: rect.h as u16,
            });
        }
        let children: Vec<(usize, Rect, i32)> = self
            .windows
            .iter()
            .filter(|(_, d)| d.parent_backend_id == Some(id) && d.mapped && !d.input_only)
            .map(|(&c, d)| {
                let bw = d.border_width as i32;
                let outer = Rect::new(
                    d.x as i32,
                    d.y as i32,
                    d.width as i32 + 2 * bw,
                    d.height as i32 + 2 * bw,
                );
                (c, outer, bw)
            })
            .collect();
        for (child, outer, bw) in children {
            let Some(overlap) = outer.intersect(&rect) else {
                continue;
            };
            self.draw_border(child)?;
            let inner = overlap.translate(-(outer.x + bw), -(outer.y + bw));
            self.repaint_area(child, inner, true)?;
        }
        Ok(())
    }

    /// Paint a window that became viewable: background (if it has one),
    /// border, and the same for its mapped descendants. Top-levels get
    /// their background too (their border is the NSWindow frame); with
    /// background None their buffer keeps what it holds.
    fn paint_mapped_subtree(&mut self, id: usize) -> BackendResult<()> {
        let Some(data) = self.windows.get(&id) else {
            return Ok(());
        };
        if data.background != MacBackground::None {
            let rect = Rect::new(0, 0, data.width as i32, data.height as i32);
            self.paint_background(id, rect, false)?;
        }
        self.draw_border(id)?;
        let children: Vec<usize> = self
            .windows
            .iter()
            .filter(|(_, d)| d.parent_backend_id == Some(id) && d.mapped)
            .map(|(&c, _)| c)
            .collect();
        for child in children {
            self.paint_mapped_subtree(child)?;
        }
        Ok(())
    }

    /// Outer rectangle of a child window in its parent's interior
    /// coordinates, with the parent, if the window is a mapped child
    fn mapped_child_outer(&self, id: usize) -> Option<(usize, Rect)> {
        let d = self.windows.get(&id)?;
        let parent = d.parent_backend_id?;
        if !d.mapped {
            return None;
        }
        let bw = d.border_width as i32;
        Some((
            parent,
            Rect::new(
                d.x as i32,
                d.y as i32,
                d.width as i32 + 2 * bw,
                d.height as i32 + 2 * bw,
            ),
        ))
    }

    /// Repaint after the bounding or clip shape of a child window changed
    /// (the clip regions were already invalidated). Bounding: the parent
    /// area under the window's outer rectangle is repainted and exposed,
    /// which repaints and exposes the window inside its new shape (and
    /// siblings it uncovered). Clip: the window's border (now covering
    /// interior - clip) and its interior (exposed) are repainted.
    fn repaint_child_shape(&mut self, id: usize, kind: ShapeKind) -> BackendResult<()> {
        let Some((parent, outer)) = self.mapped_child_outer(id) else {
            return Ok(());
        };
        if kind == ShapeKind::Bounding {
            return self.repaint_area(parent, outer, true);
        }
        let Some(d) = self.windows.get(&id) else {
            return Ok(());
        };
        let interior = Rect::new(0, 0, d.width as i32, d.height as i32);
        self.draw_border(id)?;
        self.repaint_area(id, interior, true)
    }

    /// Raise (or lower, with `below`) a window among its siblings
    fn restack_window(&mut self, window: BackendWindow, below: bool) -> BackendResult<()> {
        let Some(data) = self.windows.get(&window.0) else {
            return Ok(());
        };
        if data.parent_backend_id.is_none() {
            unsafe {
                if below {
                    macos_backend_lower_window(self.handle, data.swift_id);
                } else {
                    macos_backend_raise_window(self.handle, data.swift_id);
                }
            }
            return Ok(());
        }
        let stack = self.next_stack(below);
        if let Some(data) = self.windows.get_mut(&window.0) {
            data.stack = stack;
        }
        self.invalidate_clip();
        // The window and its overlapping siblings trade areas
        if let Some((parent, outer)) = self.mapped_child_outer(window.0) {
            self.repaint_area(parent, outer, false)?;
        }
        Ok(())
    }

    /// Copy a pixmap into a new pixmap owned by the backend (border tiles)
    fn copy_pixmap(&mut self, pixmap: usize) -> BackendResult<usize> {
        let (width, height) = self
            .pixmaps
            .get(&pixmap)
            .map(|p| (p.width, p.height))
            .ok_or("Pixmap not found")?;
        let copy = self.create_pixmap(width, height, 24)?;
        let result = self.copy_area(
            BackendDrawable::Pixmap(pixmap),
            BackendDrawable::Pixmap(copy),
            &BackendGC::default(),
            0,
            0,
            width,
            height,
            0,
            0,
        );
        if let Err(e) = result {
            let _ = self.free_pixmap(copy);
            return Err(e);
        }
        Ok(copy)
    }

    /// Replace the border tile of a window (None = pixel border) and
    /// repaint the border
    fn replace_border_tile(&mut self, id: usize, tile: Option<usize>) -> BackendResult<()> {
        let old = match self.windows.get_mut(&id) {
            Some(data) => std::mem::replace(&mut data.border_tile, tile),
            None => tile,
        };
        if let Some(old) = old {
            self.free_pixmap(old)?;
        }
        self.draw_border(id)
    }

    /// Whether a drawable is a depth-1 pixmap (bitmap)
    fn is_depth1(&self, drawable: BackendDrawable) -> bool {
        match drawable {
            BackendDrawable::Pixmap(p) => self.pixmaps.get(&p).is_some_and(|d| d.depth == 1),
            BackendDrawable::Window(_) => false,
        }
    }

    /// Swift pixmap ID for a backend pixmap handle (0 = none/unknown)
    fn swift_pixmap(&self, pixmap: Option<usize>) -> i32 {
        pixmap
            .and_then(|p| self.pixmaps.get(&p))
            .map_or(0, |d| d.swift_id)
    }

    /// Resolve a drawable and send the GC for the next drawing call,
    /// clipped to the drawable's visible region when it is a window
    fn set_gc(&self, drawable: BackendDrawable, gc: &BackendGC) -> BackendResult<Target> {
        self.set_gc_clipped(drawable, gc, self.drawable_clip(drawable, gc))
    }

    /// Like `set_gc` with an explicit window clip (buffer coordinates,
    /// None = unclipped), intersected with the GC clip rectangles
    fn set_gc_clipped(
        &self,
        drawable: BackendDrawable,
        gc: &BackendGC,
        window_clip: Option<Vec<Rect>>,
    ) -> BackendResult<Target> {
        let t = self.target(drawable)?;
        let mut values = pack_gc(gc, self.is_depth1(drawable), t.x_off, t.y_off, |p| {
            self.swift_pixmap(p)
        });
        let gc_rects: Option<Vec<Rect>> = gc.clip_rectangles_absolute().map(|rects| {
            rects
                .iter()
                .map(|r| {
                    Rect::new(
                        r.x as i32 + t.x_off,
                        r.y as i32 + t.y_off,
                        r.width as i32,
                        r.height as i32,
                    )
                })
                .collect()
        });
        let clip = match (gc_rects, window_clip) {
            (None, None) => None,
            (Some(g), None) => Some(g),
            (None, Some(w)) => Some(w),
            (Some(g), Some(w)) => Some(region::intersect_regions(&g, &w)),
        };
        values[18] = clip.is_some() as i32;
        let rects: Vec<i32> = clip
            .unwrap_or_default()
            .iter()
            .flat_map(|r| [r.x, r.y, r.w, r.h])
            .collect();
        let dashes = gc.dash_pattern();
        let result = unsafe {
            macos_backend_set_gc(
                self.handle,
                values.as_ptr(),
                values.len() as i32,
                rects.as_ptr(),
                (rects.len() / 4) as i32,
                dashes.as_ptr(),
                dashes.len() as i32,
            )
        };
        if result != 0 {
            return Err("Failed to set GC".into());
        }
        Ok(t)
    }

    /// Stroke a polyline (`segments == false`) or independent segments
    /// (consecutive point pairs) in one call, so joins and dashes are
    /// continuous along the path
    fn stroke_lines(
        &self,
        drawable: BackendDrawable,
        gc: &BackendGC,
        points: &[(i16, i16)],
        segments: bool,
    ) -> BackendResult<()> {
        if points.len() < 2 {
            return Ok(());
        }
        let t = self.set_gc(drawable, gc)?;
        let coords = t.flatten(points.iter().copied());
        unsafe {
            macos_backend_draw_lines(
                self.handle,
                t.is_window,
                t.id,
                coords.as_ptr(),
                points.len() as i32,
                segments as i32,
            );
        }
        Ok(())
    }
}

// Implement Send for MacOSBackend since Swift handles thread safety
unsafe impl Send for MacOSBackend {}

impl Backend for MacOSBackend {
    fn init(&mut self) -> BackendResult<()> {
        unsafe {
            // Create Swift backend handle
            self.handle = macos_backend_create();
            if self.handle.is_null() {
                return Err("Failed to create macOS backend".into());
            }

            // Get screen info from Swift
            let mut width: i32 = 0;
            let mut height: i32 = 0;
            let mut width_mm: i32 = 0;
            let mut height_mm: i32 = 0;

            let result = macos_backend_get_screen_info(
                self.handle,
                &mut width,
                &mut height,
                &mut width_mm,
                &mut height_mm,
            );

            if result != 0 {
                return Err("Failed to get screen info".into());
            }

            self.screen_width = width as u16;
            self.screen_height = height as u16;
            self.screen_width_mm = width_mm as u16;
            self.screen_height_mm = height_mm as u16;

            self.initialized = true;
            Ok(())
        }
    }

    fn get_screen_info(&self) -> BackendResult<ScreenInfo> {
        if !self.initialized {
            return Err("Backend not initialized".into());
        }

        Ok(ScreenInfo {
            width: self.screen_width,
            height: self.screen_height,
            width_mm: self.screen_width_mm,
            height_mm: self.screen_height_mm,
            root_visual: VisualID::new(0x21),
            root_depth: 24,
            white_pixel: 0xffffff,
            black_pixel: 0x000000,
        })
    }

    fn get_visuals(&self) -> BackendResult<Vec<VisualInfo>> {
        if !self.initialized {
            return Err("Backend not initialized".into());
        }

        Ok(vec![VisualInfo {
            visual_id: VisualID::new(0x21),
            class: 4, // TrueColor
            bits_per_rgb: 8,
            colormap_entries: 256,
            red_mask: 0xff0000,
            green_mask: 0x00ff00,
            blue_mask: 0x0000ff,
        }])
    }

    fn create_window(&mut self, params: WindowParams) -> BackendResult<BackendWindow> {
        // Check if this is a child window (has a parent that's not root)
        // params.parent is None for top-level windows (parent=root)
        // params.parent is Some for child windows
        if let Some(parent_backend) = params.parent {
            // This is a child window - don't create a new NSWindow
            // Instead, share the parent's NSWindow and track the relationship
            let parent_swift_id = if let Some(parent_data) = self.windows.get(&parent_backend.0) {
                parent_data.swift_id
            } else {
                return Err("Parent window not found".into());
            };

            let id = self.next_resource_id;
            self.next_resource_id += 1;
            let stack = self.next_stack(false);

            self.windows.insert(
                id,
                WindowData {
                    swift_id: parent_swift_id, // Use parent's swift_id
                    width: params.width,
                    height: params.height,
                    x: params.x,
                    y: params.y,
                    cursor_id: 0,
                    parent_backend_id: Some(parent_backend.0),
                    border_width: params.border_width,
                    border_pixel: params.border_pixel.unwrap_or(0) & 0xff_ffff,
                    border_tile: None,
                    background: MacBackground::from_pixel(params.background_pixel),
                    input_only: params.class == WindowClass::InputOnly,
                    stack,
                    mapped: false,
                },
            );
            self.invalidate_clip();

            log::debug!(
                "Created child window {} (parent: {}, offset: ({}, {}))",
                id,
                parent_backend.0,
                params.x,
                params.y
            );

            return Ok(BackendWindow(id));
        }

        // Top-level window - create a new NSWindow
        unsafe {
            let swift_id = macos_backend_create_window(
                self.handle,
                params.x as i32,
                params.y as i32,
                params.width as i32,
                params.height as i32,
            );

            if swift_id <= 0 {
                return Err("Failed to create window".into());
            }

            let id = self.next_resource_id;
            self.next_resource_id += 1;

            self.windows.insert(
                id,
                WindowData {
                    swift_id,
                    width: params.width,
                    height: params.height,
                    x: params.x,
                    y: params.y,
                    cursor_id: 0,
                    parent_backend_id: None, // Top-level window
                    border_width: params.border_width,
                    border_pixel: params.border_pixel.unwrap_or(0) & 0xff_ffff,
                    border_tile: None,
                    background: MacBackground::from_pixel(params.background_pixel),
                    input_only: params.class == WindowClass::InputOnly,
                    stack: 0,
                    mapped: false,
                },
            );
            self.invalidate_clip();

            Ok(BackendWindow(id))
        }
    }

    fn destroy_window(&mut self, window: BackendWindow) -> BackendResult<()> {
        let uncovered = self.mapped_child_outer(window.0);
        self.shapes.remove(&window.0);
        if let Some(data) = self.windows.remove(&window.0) {
            self.invalidate_clip();
            // Only destroy the NSWindow for top-level windows
            if data.parent_backend_id.is_none() {
                unsafe {
                    macos_backend_destroy_window(self.handle, data.swift_id);
                }
            }
            if let Some(tile) = data.border_tile {
                self.free_pixmap(tile)?;
            }
            if let MacBackground::Tile(tile) = data.background {
                self.free_pixmap(tile)?;
            }
        }
        // A destroyed child must not stay visible in the shared buffer
        if let Some((parent, outer)) = uncovered {
            self.repaint_area(parent, outer, false)?;
        }
        Ok(())
    }

    fn map_window(&mut self, window: BackendWindow) -> BackendResult<()> {
        let Some(data) = self.windows.get_mut(&window.0) else {
            return Ok(());
        };
        data.mapped = true;
        let toplevel = data.parent_backend_id.is_none().then_some(data.swift_id);
        self.invalidate_clip();
        // A window becoming viewable gets its background and border
        // painted (the server sends the Expose events); a top-level before
        // it is shown, so it never appears without its background
        self.paint_mapped_subtree(window.0)?;
        // Only map top-level windows (child windows are rendered via parent)
        if let Some(swift_id) = toplevel {
            unsafe {
                macos_backend_map_window(self.handle, swift_id);
            }
        }
        // Generate MapNotify event for all windows
        self.event_queue.push(BackendEvent::MapNotify { window });
        Ok(())
    }

    fn unmap_window(&mut self, window: BackendWindow) -> BackendResult<()> {
        let uncovered = self.mapped_child_outer(window.0);
        unsafe {
            if let Some(data) = self.windows.get_mut(&window.0) {
                data.mapped = false;
                // Only unmap top-level windows
                if data.parent_backend_id.is_none() {
                    macos_backend_unmap_window(self.handle, data.swift_id);
                }
                // Generate UnmapNotify event for all windows
                self.event_queue.push(BackendEvent::UnmapNotify { window });
            }
        }
        self.invalidate_clip();
        // The child's pixels live in the parent's buffer: repaint the area
        // it covered (the server exposes the parent)
        if let Some((parent, outer)) = uncovered {
            self.repaint_area(parent, outer, false)?;
        }
        Ok(())
    }

    fn configure_window(
        &mut self,
        window: BackendWindow,
        config: WindowConfig,
    ) -> BackendResult<()> {
        let old_outer = self.mapped_child_outer(window.0);
        let mut toplevel_resized = false;
        unsafe {
            if let Some(data) = self.windows.get_mut(&window.0) {
                let x = config.x.unwrap_or(data.x);
                let y = config.y.unwrap_or(data.y);
                let width = config.width.unwrap_or(data.width);
                let height = config.height.unwrap_or(data.height);

                // Check if size changed - we need to generate events
                let size_changed = width != data.width || height != data.height;

                // Only configure the NSWindow for top-level windows
                if data.parent_backend_id.is_none() {
                    toplevel_resized = size_changed && data.mapped;
                    macos_backend_configure_window(
                        self.handle,
                        data.swift_id,
                        x as i32,
                        y as i32,
                        width as i32,
                        height as i32,
                    );
                }

                data.x = x;
                data.y = y;
                data.width = width;
                data.height = height;
                if let Some(bw) = config.border_width {
                    data.border_width = bw;
                }

                // Generate Configure event to notify client of new geometry
                self.event_queue.push(BackendEvent::Configure {
                    window,
                    x,
                    y,
                    width,
                    height,
                });

                // Generate Expose event for the entire window to trigger redraw
                // This is especially important when size changed and buffer was recreated
                if size_changed && data.parent_backend_id.is_none() {
                    self.event_queue.push(BackendEvent::Expose {
                        window,
                        x: 0,
                        y: 0,
                        width,
                        height,
                    });
                }
            }
        }
        self.invalidate_clip();
        // A resized top-level gets a new (white) buffer: paint its
        // background and its mapped children again before the clients
        // redraw on Expose
        if toplevel_resized {
            self.paint_mapped_subtree(window.0)?;
        }
        // A mapped child moved or resized inside the shared buffer: repaint
        // the parent area it left and the area it covers now (the child's
        // contents do not move with it, so it is exposed)
        if let Some((parent, old)) = old_outer {
            let new = self.mapped_child_outer(window.0).map(|(_, r)| r);
            if new != Some(old) {
                self.repaint_area(parent, old, true)?;
                if let Some(new) = new {
                    self.repaint_area(parent, new, false)?;
                }
            }
        }
        self.draw_border(window.0)
    }

    fn raise_window(&mut self, window: BackendWindow) -> BackendResult<()> {
        self.restack_window(window, false)
    }

    fn lower_window(&mut self, window: BackendWindow) -> BackendResult<()> {
        self.restack_window(window, true)
    }

    fn set_window_title(&mut self, window: BackendWindow, title: &str) -> BackendResult<()> {
        unsafe {
            if let Some(data) = self.windows.get(&window.0) {
                // Only set title for top-level windows
                if data.parent_backend_id.is_none() {
                    let c_title = CString::new(title.replace('\0', "")).unwrap_or_default();
                    macos_backend_set_window_title(self.handle, data.swift_id, c_title.as_ptr());
                }
            }
            Ok(())
        }
    }

    fn clear_area(
        &mut self,
        window: BackendWindow,
        x: i16,
        y: i16,
        width: u16,
        height: u16,
    ) -> BackendResult<()> {
        // Background fill clipped to the window (not its children)
        let data = self.windows.get(&window.0).ok_or("Window not found")?;
        let w = if width == 0 {
            data.width as i32 - x as i32
        } else {
            width as i32
        };
        let h = if height == 0 {
            data.height as i32 - y as i32
        } else {
            height as i32
        };
        self.paint_background(window.0, Rect::new(x as i32, y as i32, w, h), false)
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
        let t = self.set_gc(drawable, gc)?;
        unsafe {
            macos_backend_draw_rectangle(
                self.handle,
                t.is_window,
                t.id,
                x as i32 + t.x_off,
                y as i32 + t.y_off,
                width as i32,
                height as i32,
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
        let t = self.set_gc(drawable, gc)?;
        unsafe {
            macos_backend_fill_rectangle(
                self.handle,
                t.is_window,
                t.id,
                x as i32 + t.x_off,
                y as i32 + t.y_off,
                width as i32,
                height as i32,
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
        self.stroke_lines(drawable, gc, &[(x1, y1), (x2, y2)], false)
    }

    fn draw_lines(
        &mut self,
        drawable: BackendDrawable,
        gc: &BackendGC,
        points: &[Point],
    ) -> BackendResult<()> {
        let coords: Vec<(i16, i16)> = points.iter().map(|p| (p.x, p.y)).collect();
        self.stroke_lines(drawable, gc, &coords, false)
    }

    fn draw_segments(
        &mut self,
        drawable: BackendDrawable,
        gc: &BackendGC,
        segments: &[(i16, i16, i16, i16)],
    ) -> BackendResult<()> {
        let coords: Vec<(i16, i16)> = segments
            .iter()
            .flat_map(|&(x1, y1, x2, y2)| [(x1, y1), (x2, y2)])
            .collect();
        self.stroke_lines(drawable, gc, &coords, true)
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
        let t = self.set_gc(drawable, gc)?;
        let coords = t.flatten(points.iter().map(|p| (p.x, p.y)));
        unsafe {
            macos_backend_draw_points(
                self.handle,
                t.is_window,
                t.id,
                coords.as_ptr(),
                points.len() as i32,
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
        self.draw_text_with(drawable, gc, (x, y), text, true)
    }

    fn draw_poly_text(
        &mut self,
        drawable: BackendDrawable,
        gc: &BackendGC,
        x: i16,
        y: i16,
        text: &str,
    ) -> BackendResult<()> {
        self.draw_text_with(drawable, gc, (x, y), text, false)
    }

    fn draw_arcs(
        &mut self,
        drawable: BackendDrawable,
        gc: &BackendGC,
        arcs: &[crate::protocol::Arc],
    ) -> BackendResult<()> {
        let t = self.set_gc(drawable, gc)?;
        for arc in arcs {
            unsafe {
                macos_backend_draw_arc(
                    self.handle,
                    t.is_window,
                    t.id,
                    arc.x as i32 + t.x_off,
                    arc.y as i32 + t.y_off,
                    arc.width as i32,
                    arc.height as i32,
                    arc.angle1 as i32,
                    arc.angle2 as i32,
                );
            }
        }
        Ok(())
    }

    fn fill_arcs(
        &mut self,
        drawable: BackendDrawable,
        gc: &BackendGC,
        arcs: &[crate::protocol::Arc],
    ) -> BackendResult<()> {
        let t = self.set_gc(drawable, gc)?;
        for arc in arcs {
            unsafe {
                macos_backend_fill_arc(
                    self.handle,
                    t.is_window,
                    t.id,
                    arc.x as i32 + t.x_off,
                    arc.y as i32 + t.y_off,
                    arc.width as i32,
                    arc.height as i32,
                    arc.angle1 as i32,
                    arc.angle2 as i32,
                );
            }
        }
        Ok(())
    }

    fn fill_polygon(
        &mut self,
        drawable: BackendDrawable,
        gc: &BackendGC,
        points: &[crate::protocol::Point],
    ) -> BackendResult<()> {
        if points.len() < 3 {
            return Ok(());
        }
        let t = self.set_gc(drawable, gc)?;
        let coords = t.flatten(points.iter().map(|p| (p.x, p.y)));
        unsafe {
            macos_backend_fill_polygon(
                self.handle,
                t.is_window,
                t.id,
                coords.as_ptr(),
                points.len() as i32,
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
        let s = self.target(src)?;
        let d = self.set_gc(dst, gc)?;
        let result = unsafe {
            macos_backend_copy_area(
                self.handle,
                s.is_window,
                s.id,
                d.is_window,
                d.id,
                src_x as i32 + s.x_off,
                src_y as i32 + s.y_off,
                width as i32,
                height as i32,
                dst_x as i32 + d.x_off,
                dst_y as i32 + d.y_off,
            )
        };
        if result != 0 {
            Err("Failed to copy area".into())
        } else {
            Ok(())
        }
    }

    fn create_pixmap(&mut self, width: u16, height: u16, depth: u8) -> BackendResult<usize> {
        let swift_id =
            unsafe { macos_backend_create_pixmap(self.handle, width as i32, height as i32) };
        if swift_id <= 0 {
            return Err("Failed to create pixmap".into());
        }

        let id = self.next_resource_id;
        self.next_resource_id += 1;
        self.pixmaps.insert(
            id,
            PixmapData {
                swift_id,
                depth,
                width,
                height,
            },
        );
        Ok(id)
    }

    fn free_pixmap(&mut self, pixmap: usize) -> BackendResult<()> {
        if let Some(data) = self.pixmaps.remove(&pixmap) {
            unsafe {
                macos_backend_free_pixmap(self.handle, data.swift_id);
            }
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
        if width == 0 || height == 0 {
            return Ok(());
        }
        let depth1_target = self.is_depth1(drawable);
        let pixels = image_to_bgrx(
            width,
            height,
            depth,
            format,
            data,
            gc.foreground,
            gc.background,
            depth1_target,
        )
        .ok_or_else(|| {
            format!(
                "Unsupported or truncated image (format {}, depth {}, {} bytes)",
                format,
                depth,
                data.len()
            )
        })?;
        let t = self.set_gc(drawable, gc)?;

        let result = unsafe {
            macos_backend_put_image(
                self.handle,
                t.is_window,
                t.id,
                width as i32,
                height as i32,
                dst_x as i32 + t.x_off,
                dst_y as i32 + t.y_off,
                pixels.as_ptr(),
                pixels.len() as i32,
            )
        };

        if result != 0 {
            Err("Failed to put image".into())
        } else {
            Ok(())
        }
    }

    /// Child windows are drawn into their top-level's buffer: reading a
    /// window reads its children too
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
        _plane_mask: u32,
        _format: u8,
    ) -> BackendResult<(u8, u32, Vec<u8>)> {
        let t = self.target(drawable)?;
        let depth = 24u8;
        let visual = 0x21u32; // TrueColor visual

        // 32bpp little-endian BGRX (ZPixmap, depth 24)
        let buffer_size = (width as usize) * (height as usize) * 4;
        let mut buffer = vec![0u8; buffer_size];

        let result = unsafe {
            macos_backend_get_image(
                self.handle,
                t.is_window,
                t.id,
                x as i32 + t.x_off,
                y as i32 + t.y_off,
                width as i32,
                height as i32,
                buffer.as_mut_ptr(),
                buffer_size as i32,
            )
        };

        if result != 0 {
            Err("Failed to get image".into())
        } else {
            Ok((depth, visual, buffer))
        }
    }

    fn poll_events(&mut self) -> BackendResult<Vec<BackendEvent>> {
        unsafe {
            let mut event_type = 0i32;
            let mut window_id = 0i32;
            let mut x = 0i32;
            let mut y = 0i32;
            let mut width = 0i32;
            let mut height = 0i32;
            let mut keycode = 0i32;
            let mut button = 0i32;
            let mut state = 0i32;
            let mut time = 0i32;

            let has_event = macos_backend_poll_event(
                self.handle,
                &mut event_type,
                &mut window_id,
                &mut x,
                &mut y,
                &mut width,
                &mut height,
                &mut keycode,
                &mut button,
                &mut state,
                &mut time,
            );

            if has_event != 0 {
                if let Some(event) = self.convert_event(
                    event_type, window_id, x, y, width, height, keycode, button, state, time,
                ) {
                    self.event_queue.push(event);
                }
            }

            let mut clipboard_events = Vec::new();
            self.clip_poll(&mut clipboard_events);
            self.event_queue.extend(clipboard_events);

            Ok(std::mem::take(&mut self.event_queue))
        }
    }

    fn create_standard_cursor(
        &mut self,
        cursor_shape: StandardCursor,
    ) -> BackendResult<BackendCursor> {
        unsafe {
            let cursor_type = Self::standard_cursor_to_macos_type(cursor_shape);
            let swift_cursor_id = macos_backend_create_cursor(self.handle, cursor_type);
            if swift_cursor_id <= 0 {
                return Err("Failed to create cursor".into());
            }

            let id = self.next_resource_id;
            self.next_resource_id += 1;
            self.cursors.insert(id, swift_cursor_id);
            Ok(BackendCursor(id))
        }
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
        let source_id = self
            .pixmaps
            .get(&source)
            .ok_or("CreateCursor: source pixmap not found")?
            .swift_id;
        let mask_id = match mask {
            Some(m) => {
                self.pixmaps
                    .get(&m)
                    .ok_or("CreateCursor: mask pixmap not found")?
                    .swift_id
            }
            None => 0,
        };
        let swift_cursor_id = unsafe {
            macos_backend_create_pixmap_cursor(
                self.handle,
                source_id,
                mask_id,
                foreground.to_rgb24(),
                background.to_rgb24(),
                x_hot as i32,
                y_hot as i32,
            )
        };
        if swift_cursor_id <= 0 {
            return Err("Failed to create pixmap cursor".into());
        }

        let id = self.next_resource_id;
        self.next_resource_id += 1;
        self.cursors.insert(id, swift_cursor_id);
        Ok(BackendCursor(id))
    }

    fn recolor_cursor(
        &mut self,
        cursor: BackendCursor,
        foreground: CursorColor,
        background: CursorColor,
    ) -> BackendResult<()> {
        // System (glyph) cursors keep their colours; Swift only rebuilds
        // cursors created from pixmaps
        if let Some(&swift_cursor_id) = self.cursors.get(&cursor.0) {
            let result = unsafe {
                macos_backend_recolor_cursor(
                    self.handle,
                    swift_cursor_id,
                    foreground.to_rgb24(),
                    background.to_rgb24(),
                )
            };
            if result != 0 {
                return Err("Failed to recolor cursor".into());
            }
        }
        Ok(())
    }

    fn free_cursor(&mut self, cursor: BackendCursor) -> BackendResult<()> {
        if let Some(swift_cursor_id) = self.cursors.remove(&cursor.0) {
            unsafe {
                macos_backend_free_cursor(self.handle, swift_cursor_id);
            }
        }
        Ok(())
    }

    fn set_window_cursor(
        &mut self,
        window: BackendWindow,
        cursor: BackendCursor,
    ) -> BackendResult<()> {
        unsafe {
            let swift_cursor_id = if cursor == BackendCursor::NONE {
                0 // Default cursor
            } else {
                match self.cursors.get(&cursor.0) {
                    Some(&id) => id,
                    None => return Err("Invalid cursor handle".into()),
                }
            };

            if let Some(window_data) = self.windows.get_mut(&window.0) {
                window_data.cursor_id = swift_cursor_id;
                macos_backend_set_window_cursor(self.handle, window_data.swift_id, swift_cursor_id);
            }
            Ok(())
        }
    }

    fn reparent_window(
        &mut self,
        window: BackendWindow,
        new_parent: Option<BackendWindow>,
        x: i16,
        y: i16,
    ) -> BackendResult<()> {
        let id = window.0;
        let uncovered = self.mapped_child_outer(id);
        let data = self.windows.get(&id).ok_or("Window not found")?;
        let was_toplevel = data.parent_backend_id.is_none();
        let (old_swift, width, height, mapped, cursor_id) = (
            data.swift_id,
            data.width,
            data.height,
            data.mapped,
            data.cursor_id,
        );
        match new_parent {
            Some(p) => {
                // Become a child view: draw into the new top-level's buffer
                let mut anc = Some(p.0);
                while let Some(a) = anc {
                    if a == id {
                        return Err("Cannot reparent a window into its own subtree".into());
                    }
                    anc = self.windows.get(&a).and_then(|d| d.parent_backend_id);
                }
                let parent_swift = self
                    .windows
                    .get(&p.0)
                    .ok_or("Parent window not found")?
                    .swift_id;
                if was_toplevel {
                    unsafe {
                        macos_backend_destroy_window(self.handle, old_swift);
                    }
                }
                let stack = self.next_stack(false);
                let data = self.windows.get_mut(&id).unwrap();
                data.parent_backend_id = Some(p.0);
                data.x = x;
                data.y = y;
                data.stack = stack;
                self.retarget_subtree(id, parent_swift);
            }
            None if was_toplevel => {
                let data = self.windows.get_mut(&id).unwrap();
                data.x = x;
                data.y = y;
                unsafe {
                    macos_backend_configure_window(
                        self.handle,
                        old_swift,
                        x as i32,
                        y as i32,
                        width as i32,
                        height as i32,
                    );
                }
            }
            None => {
                // Promote to a top-level NSWindow
                let swift_id = unsafe {
                    macos_backend_create_window(
                        self.handle,
                        x as i32,
                        y as i32,
                        width as i32,
                        height as i32,
                    )
                };
                if swift_id <= 0 {
                    return Err("Failed to create window".into());
                }
                let data = self.windows.get_mut(&id).unwrap();
                data.parent_backend_id = None;
                data.x = x;
                data.y = y;
                self.retarget_subtree(id, swift_id);
                unsafe {
                    if cursor_id != 0 {
                        macos_backend_set_window_cursor(self.handle, swift_id, cursor_id);
                    }
                    if mapped {
                        macos_backend_map_window(self.handle, swift_id);
                    }
                }
            }
        }
        self.invalidate_clip();
        // The window left its old place in the old parent's buffer
        if let Some((old_parent, outer)) = uncovered {
            self.repaint_area(old_parent, outer, false)?;
        }
        // Contents now live in a different buffer: ask for a redraw
        self.event_queue.push(BackendEvent::Expose {
            window,
            x: 0,
            y: 0,
            width,
            height,
        });
        self.paint_mapped_subtree(id)
    }

    fn set_window_border(
        &mut self,
        window: BackendWindow,
        width: u16,
        pixel: Option<u32>,
    ) -> BackendResult<()> {
        let old_outer = self.mapped_child_outer(window.0);
        let data = self.windows.get_mut(&window.0).ok_or("Window not found")?;
        data.border_width = width;
        let tile = if let Some(p) = pixel {
            data.border_pixel = p & 0xff_ffff;
            data.border_tile.take()
        } else {
            None
        };
        if let Some(tile) = tile {
            self.free_pixmap(tile)?;
        }
        self.invalidate_clip();
        if let Some((parent, old)) = old_outer {
            if self.mapped_child_outer(window.0).map(|(_, r)| r) != Some(old) {
                // The interior moved inside the shared buffer
                self.repaint_area(parent, old, true)?;
            }
        }
        self.draw_border(window.0)
    }

    fn set_window_background(
        &mut self,
        window: BackendWindow,
        background: WindowBackground,
    ) -> BackendResult<()> {
        if !self.windows.contains_key(&window.0) {
            return Err("Window not found".into());
        }
        let background = match background {
            WindowBackground::None => MacBackground::None,
            WindowBackground::ParentRelative => MacBackground::ParentRelative,
            WindowBackground::Pixel(p) => MacBackground::Pixel(p & 0x00ff_ffff),
            WindowBackground::Pixmap(pixmap) => MacBackground::Tile(self.copy_pixmap(pixmap)?),
        };
        let Some(data) = self.windows.get_mut(&window.0) else {
            return Ok(());
        };
        let old = std::mem::replace(&mut data.background, background);
        let (mapped, w, h) = (data.mapped, data.width as i32, data.height as i32);
        if let MacBackground::Tile(tile) = old {
            self.free_pixmap(tile)?;
        }
        if !mapped {
            // Contents of an unmapped window are undefined: show the new
            // background when it gets mapped
            self.paint_background(window.0, Rect::new(0, 0, w, h), false)?;
        }
        Ok(())
    }

    fn set_window_border_pixmap(
        &mut self,
        window: BackendWindow,
        pixmap: usize,
    ) -> BackendResult<()> {
        if !self.windows.contains_key(&window.0) {
            return Err("Window not found".into());
        }
        let tile = self.copy_pixmap(pixmap)?;
        self.replace_border_tile(window.0, Some(tile))
    }

    fn copy_window_border_pixmap(
        &mut self,
        window: BackendWindow,
        parent: BackendWindow,
    ) -> BackendResult<()> {
        let (parent_tile, parent_pixel) = self
            .windows
            .get(&parent.0)
            .map(|p| (p.border_tile, p.border_pixel))
            .ok_or("Window not found")?;
        match parent_tile {
            Some(tile) => {
                let copy = self.copy_pixmap(tile)?;
                self.replace_border_tile(window.0, Some(copy))
            }
            None => {
                let width = self
                    .windows
                    .get(&window.0)
                    .ok_or("Window not found")?
                    .border_width;
                self.set_window_border(window, width, Some(parent_pixel))
            }
        }
    }

    fn set_window_shape(
        &mut self,
        window: BackendWindow,
        kind: ShapeKind,
        rects: Option<&[Rectangle]>,
    ) -> BackendResult<()> {
        let data = self.windows.get(&window.0).ok_or("Window not found")?;
        let (toplevel, swift_id) = (data.parent_backend_id.is_none(), data.swift_id);
        // Bounding and clip shapes are stored for every window: child
        // windows (drawn into their top-level's buffer) are masked by the
        // clip regions of backend::region; input shapes of child windows
        // only affect pointer hit-testing, which the server does
        if kind != ShapeKind::Input {
            let stored = rects.map(|r| {
                let rects: Vec<Rect> = r
                    .iter()
                    .map(|r| Rect::new(r.x as i32, r.y as i32, r.width as i32, r.height as i32))
                    .collect();
                region::normalize(&rects)
            });
            let masks = self.shapes.entry(window.0).or_default();
            let slot = if kind == ShapeKind::Bounding {
                &mut masks.bounding
            } else {
                &mut masks.clip
            };
            let changed = *slot != stored;
            *slot = stored;
            if *masks == ShapeMasks::default() {
                self.shapes.remove(&window.0);
            }
            if changed {
                self.invalidate_clip();
                if !toplevel {
                    self.repaint_child_shape(window.0, kind)?;
                }
            }
        }
        if !toplevel {
            return Ok(());
        }
        let flat: Vec<i32> = rects
            .unwrap_or(&[])
            .iter()
            .flat_map(|r| [r.x as i32, r.y as i32, r.width as i32, r.height as i32])
            .collect();
        let count = rects.map_or(-1, |r| r.len() as i32);
        let kind = match kind {
            ShapeKind::Bounding => 0,
            ShapeKind::Clip => 1,
            ShapeKind::Input => 2,
        };
        let result = unsafe {
            macos_backend_set_window_shape(self.handle, swift_id, kind, flat.as_ptr(), count)
        };
        if result != 0 {
            return Err("Failed to shape window".into());
        }
        Ok(())
    }

    fn warp_pointer(&mut self, x: i16, y: i16) -> BackendResult<()> {
        // Root coordinates are global display coordinates (top-left origin
        // of the main display), as used by CGWarpMouseCursorPosition
        let result = unsafe { macos_backend_warp_pointer(self.handle, x as i32, y as i32) };
        if result != 0 {
            return Err("Failed to warp the pointer".into());
        }
        Ok(())
    }

    fn set_cursor_visible(&mut self, visible: bool) -> BackendResult<()> {
        if self.cursor_hidden != visible {
            return Ok(());
        }
        self.cursor_hidden = !visible;
        let result = unsafe { macos_backend_set_cursor_visible(self.handle, visible as i32) };
        if result != 0 {
            return Err("Failed to change cursor visibility".into());
        }
        Ok(())
    }

    fn flush(&mut self) -> BackendResult<()> {
        unsafe {
            macos_backend_flush(self.handle);
            Ok(())
        }
    }

    fn wait_for_event(&mut self) -> BackendResult<BackendEvent> {
        unsafe {
            let mut event_type = 0i32;
            let mut window_id = 0i32;
            let mut x = 0i32;
            let mut y = 0i32;
            let mut width = 0i32;
            let mut height = 0i32;
            let mut keycode = 0i32;
            let mut button = 0i32;
            let mut state = 0i32;
            let mut time = 0i32;

            let has_event = macos_backend_wait_for_event(
                self.handle,
                &mut event_type,
                &mut window_id,
                &mut x,
                &mut y,
                &mut width,
                &mut height,
                &mut keycode,
                &mut button,
                &mut state,
                &mut time,
            );

            if has_event != 0 {
                if let Some(event) = self.convert_event(
                    event_type, window_id, x, y, width, height, keycode, button, state, time,
                ) {
                    return Ok(event);
                }
            }

            // If no valid event, return an error
            Err("Failed to get event".into())
        }
    }

    fn open_font(&mut self, font_id: u32, name: &str) -> BackendResult<()> {
        if self.handle.is_null() {
            return Err("Backend not initialized".into());
        }
        let req = parse_font_name(name);
        let family = font_family_cstring(&req);
        let result = unsafe {
            macos_backend_open_font(
                self.handle,
                font_id,
                family.as_ptr(),
                req.generic.code(),
                req.weight as i32,
                req.italic as i32,
                req.pixel_size as i32,
                req.char_width.map_or(0, i32::from),
            )
        };
        if result != 0 {
            return Err(format!("Failed to open font {:?}", name).into());
        }
        // Re-opening an id replaces the Swift font in place: nothing to free
        let _ = self.fonts.insert(font_id, font_id);
        Ok(())
    }

    fn close_font(&mut self, font_id: u32) -> BackendResult<()> {
        // Kept for GCs still using it; only evicted fonts are released
        for evicted in self.fonts.close(font_id) {
            unsafe {
                macos_backend_close_font(self.handle, evicted);
            }
        }
        Ok(())
    }

    /// Metrics of the Core Text font `font_name` maps to, so QueryFont
    /// matches what draw_text renders
    fn query_font_metrics(&mut self, font_name: &str) -> BackendResult<Option<BackendFontInfo>> {
        if self.handle.is_null() {
            return Ok(None);
        }
        let req = parse_font_name(font_name);
        let family = font_family_cstring(&req);
        let (mut ascent, mut descent, mut char_width) = (0i32, 0i32, 0i32);
        let result = unsafe {
            macos_backend_font_metrics(
                self.handle,
                family.as_ptr(),
                req.generic.code(),
                req.weight as i32,
                req.italic as i32,
                req.pixel_size as i32,
                req.char_width.map_or(0, i32::from),
                &mut ascent,
                &mut descent,
                &mut char_width,
            )
        };
        if result != 0 {
            return Ok(None);
        }
        Ok(Some(BackendFontInfo {
            xlfd_name: font_name.to_string(),
            family: req.family.clone().unwrap_or_default(),
            weight: if req.is_bold() { "bold" } else { "medium" }.to_string(),
            slant: if req.italic { "i" } else { "r" }.to_string(),
            pixel_size: req.pixel_size,
            point_size: ((req.pixel_size as u32 * 720) / 72) as u16,
            char_width: char_width.clamp(1, u16::MAX as i32) as u16,
            ascent: ascent.clamp(0, i16::MAX as i32) as i16,
            descent: descent.clamp(0, i16::MAX as i32) as i16,
            registry: "iso10646".to_string(),
            encoding: "1".to_string(),
        }))
    }

    fn clipboard_supported(&self, selection: ClipboardSelection) -> bool {
        selection == ClipboardSelection::Clipboard
    }

    fn clipboard_set_text(
        &mut self,
        selection: ClipboardSelection,
        text: &str,
    ) -> BackendResult<()> {
        if selection != ClipboardSelection::Clipboard {
            return Ok(());
        }
        self.clip_set_text(text)
    }

    fn clipboard_get_text(
        &mut self,
        selection: ClipboardSelection,
    ) -> BackendResult<Option<String>> {
        if selection != ClipboardSelection::Clipboard {
            return Ok(None);
        }
        self.clip_get_text()
    }

    fn clipboard_offer(&mut self, selection: ClipboardSelection) -> BackendResult<bool> {
        if selection != ClipboardSelection::Clipboard {
            return Ok(false);
        }
        self.clip_offer()?;
        Ok(true)
    }

    fn clipboard_provide(
        &mut self,
        selection: ClipboardSelection,
        text: Option<&str>,
    ) -> BackendResult<()> {
        if selection != ClipboardSelection::Clipboard {
            return Ok(());
        }
        self.clip_provide(text)
    }

    fn clipboard_withdraw(&mut self, selection: ClipboardSelection) -> BackendResult<()> {
        if selection != ClipboardSelection::Clipboard {
            return Ok(());
        }
        self.clip_withdraw()
    }

    fn query_font(&mut self, font_name: &str) -> BackendResult<Option<FontMetrics>> {
        self.measured_font(font_name, crate::backend::fontmetrics::NATIVE_FONT_LAST_ROW)
    }

    /// Font info for ListFontsWithInfo: only row 0 (Latin-1) is
    /// measured (unless the font was measured completely before), which
    /// keeps listing many fonts fast; the bounds may thus miss characters
    /// of other rows
    fn query_font_info(&mut self, font_name: &str) -> BackendResult<Option<FontMetrics>> {
        self.measured_font(font_name, 0)
    }

    fn list_system_fonts(&mut self) -> BackendResult<Vec<BackendFontInfo>> {
        if self.handle.is_null() {
            return Err("Backend not initialized".into());
        }
        let raw = unsafe { macos_backend_list_fonts(self.handle) };
        if raw.is_null() {
            return Err("CoreText font enumeration failed".into());
        }
        let text = unsafe { CStr::from_ptr(raw) }
            .to_string_lossy()
            .into_owned();
        unsafe { macos_backend_free_string(raw) };

        let fonts: Vec<BackendFontInfo> = text.lines().filter_map(parse_font_line).collect();
        log::debug!("macOS backend: enumerated {} fonts", fonts.len());
        Ok(fonts)
    }
}

impl MacOSBackend {
    /// [`Self::measure_font`], measuring each Core Text font once: X11
    /// names mapping to the same font request share its metrics
    fn measured_font(
        &mut self,
        font_name: &str,
        last_row: u8,
    ) -> BackendResult<Option<FontMetrics>> {
        let req = parse_font_name(font_name);
        let mut measured = std::mem::take(&mut self.measured);
        let result =
            measured.get_or_measure(&req, last_row, || self.measure_font(font_name, last_row));
        self.measured = measured;
        result
    }

    /// Per-character metrics of the Core Text font `font_name` maps to
    /// and of its fallback fonts (what draw_text renders) as a matrix font
    /// of BMP rows (see `NATIVE_FONT_LAST_ROW` for the declared range).
    /// Characters no font of the cascade has are nonexistent.
    /// Measuring stops after row `last_row`.
    fn measure_font(
        &mut self,
        font_name: &str,
        last_row: u8,
    ) -> BackendResult<Option<FontMetrics>> {
        use crate::backend::fontmetrics::{native_unicode_font, NATIVE_FONT_CHARS};
        let Some(info) = self.query_font_metrics(font_name)? else {
            return Ok(None);
        };
        let req = parse_font_name(font_name);
        let family = font_family_cstring(&req);
        let count = NATIVE_FONT_CHARS.min((last_row as usize + 1) * 256);
        let mut raw = vec![0i32; count * 5];
        // One call: Core Text maps and measures glyphs in batches
        let result = unsafe {
            macos_backend_font_char_metrics(
                self.handle,
                family.as_ptr(),
                req.generic.code(),
                req.weight as i32,
                req.italic as i32,
                req.pixel_size as i32,
                req.char_width.map_or(0, i32::from),
                0,
                count as i32,
                raw.as_mut_ptr(),
            )
        };
        if result != 0 {
            return Ok(None);
        }
        let clamp = |v: i32| v.clamp(i16::MIN as i32, i16::MAX as i32) as i16;
        let mut infos: Vec<CharInfo> = raw
            .chunks(5)
            .map(|c| {
                CharInfo::new(
                    clamp(c[0]),
                    clamp(c[1]),
                    clamp(c[2]),
                    clamp(c[3]),
                    clamp(c[4]),
                )
            })
            .collect();
        let monospace = crate::backend::fontmetrics::monospace_cells(&mut infos);
        let ascii = &infos[0x20..0x7f];
        let average_width = (ascii
            .iter()
            .map(|c| c.character_width.max(0) as u32)
            .sum::<u32>()
            / ascii.len() as u32)
            .max(1);
        let props = crate::backend::fontmetrics::FontDescription {
            foundry: "apple",
            family: &info.family,
            weight: &info.weight,
            slant: &info.slant,
            pixel_size: req.pixel_size as u32,
            resolution: 72,
            spacing: if monospace { 'm' } else { 'p' },
            average_width,
            registry: "iso10646",
            encoding: "1",
        }
        .properties(info.ascent, info.descent);
        Ok(Some(native_unicode_font(
            infos,
            u16::from(b' '),
            info.ascent,
            info.descent,
            props,
        )))
    }

    /// Draw text with ImageText (`image`) or PolyText semantics
    fn draw_text_with(
        &mut self,
        drawable: BackendDrawable,
        gc: &BackendGC,
        (x, y): (i16, i16),
        text: &str,
        image: bool,
    ) -> BackendResult<()> {
        if text.is_empty() {
            return Ok(());
        }
        let t = self.set_gc(drawable, gc)?;
        let text_cstr = CString::new(text.replace('\0', "")).unwrap_or_default();
        // Fonts closed by the client stay usable by GCs (FontTable)
        let font_id = gc
            .font
            .filter(|&id| self.fonts.get(id).is_some())
            .unwrap_or(0);
        unsafe {
            macos_backend_draw_text(
                self.handle,
                t.is_window,
                t.id,
                x as i32 + t.x_off,
                y as i32 + t.y_off,
                text_cstr.as_ptr(),
                font_id,
                image as i32,
            );
        }
        Ok(())
    }

    /// Convert Swift event data to BackendEvent
    #[allow(clippy::too_many_arguments)]
    fn convert_event(
        &self,
        event_type: i32,
        window_id: i32,
        x: i32,
        y: i32,
        _width: i32,
        _height: i32,
        keycode: i32,
        button: i32,
        state: i32,
        time: i32,
    ) -> Option<BackendEvent> {
        // Find the BackendWindow for this Swift window ID
        let window = self
            .windows
            .iter()
            .find(|(_, data)| data.swift_id == window_id && data.parent_backend_id.is_none())
            .map(|(id, _)| BackendWindow(*id))?;

        // Event type mapping from Swift backend:
        // 2 = KeyPress, 3 = KeyRelease, 4 = ButtonPress, 5 = ButtonRelease, 6 = MotionNotify
        // 8 = FocusIn, 9 = FocusOut, 10 = EnterNotify, 11 = LeaveNotify
        match event_type {
            2 => Some(BackendEvent::KeyPress {
                window,
                keycode: super::keymap::macos_keycode(keycode),
                state: state as u16,
                time: time as u32,
                x: x as i16,
                y: y as i16,
            }),
            3 => Some(BackendEvent::KeyRelease {
                window,
                keycode: super::keymap::macos_keycode(keycode),
                state: state as u16,
                time: time as u32,
                x: x as i16,
                y: y as i16,
            }),
            4 => Some(BackendEvent::ButtonPress {
                window,
                button: button as u8,
                state: state as u16,
                time: time as u32,
                x: x as i16,
                y: y as i16,
            }),
            5 => Some(BackendEvent::ButtonRelease {
                window,
                button: button as u8,
                state: state as u16,
                time: time as u32,
                x: x as i16,
                y: y as i16,
            }),
            6 => Some(BackendEvent::MotionNotify {
                window,
                state: state as u16,
                time: time as u32,
                x: x as i16,
                y: y as i16,
            }),
            8 => Some(BackendEvent::FocusIn { window }),
            9 => Some(BackendEvent::FocusOut { window }),
            10 => Some(BackendEvent::EnterNotify {
                window,
                x: x as i16,
                y: y as i16,
                time: time as u32,
            }),
            11 => Some(BackendEvent::LeaveNotify {
                window,
                x: x as i16,
                y: y as i16,
                time: time as u32,
            }),
            _ => None,
        }
    }
}

impl Drop for MacOSBackend {
    fn drop(&mut self) {
        if !self.handle.is_null() {
            unsafe {
                macos_backend_destroy(self.handle);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pixel(out: &[u8], i: usize) -> u32 {
        u32::from_le_bytes([out[i * 4], out[i * 4 + 1], out[i * 4 + 2], out[i * 4 + 3]])
    }

    #[test]
    fn xy_bitmap_uses_foreground_and_background() {
        // 3x2 bitmap, LSB first, 4-byte scanline pad: row0 = 101, row1 = 010
        let data = [0b101, 0, 0, 0, 0b010, 0, 0, 0];
        let out = image_to_bgrx(3, 2, 1, 0, &data, 0x123456, 0xabcdef, false).unwrap();
        let px: Vec<u32> = (0..6).map(|i| pixel(&out, i) & 0xffffff).collect();
        assert_eq!(
            px,
            vec![0x123456, 0xabcdef, 0x123456, 0xabcdef, 0x123456, 0xabcdef]
        );
        assert!((0..6).all(|i| out[i * 4 + 3] == 0xff));
    }

    #[test]
    fn depth1_target_stores_black_and_white() {
        let data = [0b01, 0, 0, 0];
        let out = image_to_bgrx(2, 1, 1, 0, &data, 1, 0, true).unwrap();
        assert_eq!(pixel(&out, 0) & 0xffffff, 0xffffff);
        assert_eq!(pixel(&out, 1) & 0xffffff, 0);
    }

    #[test]
    fn zpixmap_depth24_is_32bpp() {
        // Two BGRX pixels: red, green (pad byte ignored)
        let data = [0x00, 0x00, 0xff, 0x00, 0x00, 0xff, 0x00, 0x7f];
        let out = image_to_bgrx(2, 1, 24, 2, &data, 0, 0, false).unwrap();
        assert_eq!(pixel(&out, 0), 0xffff0000);
        assert_eq!(pixel(&out, 1), 0xff00ff00);
        // Truncated data is rejected
        assert!(image_to_bgrx(2, 2, 24, 2, &data, 0, 0, false).is_none());
    }

    #[test]
    fn xy_pixmap_planes_msb_first() {
        // depth 2, 1x1: plane 0 (MSB) = 1, plane 1 = 0 -> pixel 0b10
        let data = [1, 0, 0, 0, 0, 0, 0, 0];
        let out = image_to_bgrx(1, 1, 2, 1, &data, 0, 0, false).unwrap();
        assert_eq!(pixel(&out, 0) & 0xffffff, 2);
    }

    #[test]
    fn gc_packing() {
        let gc = BackendGC {
            function: GCFunction::Xor,
            foreground: 0xff12_3456,
            line_style: LineStyle::DoubleDash,
            tile: Some(7),
            ts_x_origin: -2,
            clip_x_origin: 3,
            clip_rectangles: Some(vec![]),
            dash_offset: 5,
            ..Default::default()
        };
        let v = pack_gc(&gc, false, 10, 20, |p| if p == Some(7) { 42 } else { 0 });
        assert_eq!(v.len(), GC_VALUE_COUNT);
        assert_eq!(v[0], 6);
        assert_eq!(v[1], -1); // all planes
        assert_eq!(v[2], 0x123456);
        assert_eq!(v[5], 2);
        assert_eq!((v[11], v[12]), (42, 0));
        assert_eq!((v[13], v[14]), (8, 20));
        assert_eq!((v[15], v[16]), (13, 20));
        assert_eq!((v[17], v[18], v[19]), (0, 1, 5));

        let bitmap = pack_gc(
            &BackendGC {
                foreground: 1,
                background: 0,
                plane_mask: 1,
                ..Default::default()
            },
            true,
            0,
            0,
            |_| 0,
        );
        assert_eq!((bitmap[1], bitmap[2], bitmap[3]), (-1, 0xffffff, 0));
    }

    #[test]
    fn font_lines_parse() {
        let f = parse_font_line("Menlo\t0\t0\t1\t7\t10\t3").unwrap();
        assert_eq!(f.family, "Menlo");
        assert_eq!(f.weight, "medium");
        assert_eq!(f.slant, "r");
        assert_eq!(f.char_width, 7);
        assert_eq!((f.ascent, f.descent), (10, 3));
        assert!(f.xlfd_name.starts_with("-*-menlo-medium-r-"));
        let b = parse_font_line("Helvetica Neue\t400\t1\t0\t9\t11\t3").unwrap();
        assert_eq!(
            (b.weight.as_str(), b.slant.as_str(), b.char_width),
            ("bold", "i", 0)
        );
        assert!(parse_font_line("bad line").is_none());
        assert_eq!(weight_name(-600), "thin");
        assert_eq!(weight_name(300), "demibold");
        assert_eq!(weight_name(620), "black");
    }
}
