//! Display-independent software rasterizer
//!
//! Backends whose native display system has no drawing API (e.g. Wayland)
//! keep a software framebuffer per window / pixmap and draw into it with the
//! primitives in this module.  Every primitive is rasterized into a list of
//! horizontal spans first ([`SpanBuf`]); the spans are then normalized (sorted
//! and merged) and painted onto a [`Canvas`] exactly once with the GC raster
//! function.  Painting each pixel only once keeps non-idempotent functions such
//! as `Xor` correct when shapes overlap themselves (wide polylines, joins...).
//!
//! Coordinate conventions follow the X11 protocol:
//! - area primitives (rectangles, polygons, filled arcs) include a pixel when
//!   its center `(x + 0.5, y + 0.5)` lies inside the shape;
//! - thin lines (width 0/1) use Bresenham and include both end points
//!   (unless the cap style is `NotLast`);
//! - wide lines are stroked around the path through the pixel centers.

use super::fontmetrics::{CharInfo, FontDescription, FontMetrics};
use crate::protocol::{Arc, ArcMode, CapStyle, FillStyle, GCFunction, JoinStyle, LineStyle};

/// A horizontal run of pixels: `(y, x_start, x_end)` with `x_end` exclusive.
pub type Span = (i32, i32, i32);

/// Apply an X11 raster operation to a source and destination value.
pub fn apply_function(function: GCFunction, src: u32, dst: u32) -> u32 {
    match function {
        GCFunction::Clear => 0,
        GCFunction::And => src & dst,
        GCFunction::AndReverse => src & !dst,
        GCFunction::Copy => src,
        GCFunction::AndInverted => !src & dst,
        GCFunction::NoOp => dst,
        GCFunction::Xor => src ^ dst,
        GCFunction::Or => src | dst,
        GCFunction::Nor => !(src | dst),
        GCFunction::Equiv => !src ^ dst,
        GCFunction::Invert => !dst,
        GCFunction::OrReverse => src | !dst,
        GCFunction::CopyInverted => !src,
        GCFunction::OrInverted => !src | dst,
        GCFunction::Nand => !(src & dst),
        GCFunction::Set => 0xffff_ffff,
    }
}

/// Clip region of a [`RasterGc`].
#[derive(Debug, Clone, Default)]
pub enum Clip<'a> {
    /// No clipping.
    #[default]
    None,
    /// Union of rectangles `(x, y, width, height)` in drawable coordinates.
    /// An empty list clips everything away.
    Rects(Vec<(i32, i32, i32, i32)>),
    /// Bitmap clip: only pixels where `mask` (placed with its origin at
    /// `(x, y)`) is nonzero are drawn; pixels outside the mask are clipped.
    Mask { mask: &'a Canvas, x: i32, y: i32 },
}

impl Clip<'_> {
    /// Whether the pixel at drawable coordinates `(x, y)` may be drawn.
    pub fn allows(&self, x: i32, y: i32) -> bool {
        match self {
            Clip::None => true,
            Clip::Rects(rects) => rects
                .iter()
                .any(|&(rx, ry, rw, rh)| x >= rx && y >= ry && x < rx + rw && y < ry + rh),
            Clip::Mask { mask, x: ox, y: oy } => {
                mask.get_pixel(x - ox, y - oy).is_some_and(|v| v != 0)
            }
        }
    }
}

/// The GC state used by the rasterizer, with tile / stipple / clip-mask
/// pixmaps already resolved to canvases.
#[derive(Debug, Clone)]
pub struct RasterGc<'a> {
    pub function: GCFunction,
    pub plane_mask: u32,
    pub foreground: u32,
    pub background: u32,
    pub fill_style: FillStyle,
    pub tile: Option<&'a Canvas>,
    pub stipple: Option<&'a Canvas>,
    /// Tile / stipple origin.
    pub ts_origin: (i32, i32),
    pub clip: Clip<'a>,
}

impl Default for RasterGc<'_> {
    fn default() -> Self {
        RasterGc {
            function: GCFunction::Copy,
            plane_mask: !0,
            foreground: 0,
            background: 0xff_ffff,
            fill_style: FillStyle::Solid,
            tile: None,
            stipple: None,
            ts_origin: (0, 0),
            clip: Clip::None,
        }
    }
}

impl RasterGc<'_> {
    /// A GC with the given raster function and every other value default.
    pub fn with_function(function: GCFunction) -> Self {
        RasterGc {
            function,
            ..Default::default()
        }
    }

    /// Whether the stipple bit for drawable pixel `(x, y)` is set.
    fn stipple_bit(stipple: &Canvas, x: i32, y: i32, origin: (i32, i32)) -> bool {
        let sx = (x - origin.0).rem_euclid(stipple.width());
        let sy = (y - origin.1).rem_euclid(stipple.height());
        stipple.get_pixel(sx, sy).is_some_and(|v| v != 0)
    }

    /// Source pixel for drawable pixel `(x, y)` according to the fill style,
    /// or `None` if the pixel is not touched (stipple bit clear in
    /// `Stippled` mode). `odd` selects the odd-dash colours of `DoubleDash`
    /// lines.
    pub fn source(&self, x: i32, y: i32, odd: bool) -> Option<u32> {
        let fg = if odd {
            self.background
        } else {
            self.foreground
        };
        match (self.fill_style, self.tile, self.stipple) {
            (FillStyle::Tiled, Some(tile), _) => {
                let tx = (x - self.ts_origin.0).rem_euclid(tile.width());
                let ty = (y - self.ts_origin.1).rem_euclid(tile.height());
                tile.get_pixel(tx, ty)
            }
            (FillStyle::Stippled, _, Some(st)) => {
                Self::stipple_bit(st, x, y, self.ts_origin).then_some(fg)
            }
            (FillStyle::OpaqueStippled, _, Some(st)) => {
                // Odd dashes of DoubleDash lines are drawn like even ones.
                Some(if Self::stipple_bit(st, x, y, self.ts_origin) {
                    self.foreground
                } else {
                    self.background
                })
            }
            _ => Some(fg),
        }
    }
}

/// A software framebuffer.
///
/// Pixels are stored as `u32`. For depth 24 the layout is `0xAARRGGBB` where
/// the alpha byte is `0xff` for every pixel that has been painted and `0` for
/// pixels never touched (used by compositors to let a parent show through a
/// child window without background).  For other depths the value is simply
/// masked to the depth.
#[derive(Debug, Clone)]
pub struct Canvas {
    width: i32,
    height: i32,
    depth: u8,
    data: Vec<u32>,
}

impl Canvas {
    /// Create a canvas with every pixel set to 0 (unpainted).
    pub fn new(width: u16, height: u16, depth: u8) -> Self {
        let width = width.max(1) as i32;
        let height = height.max(1) as i32;
        Canvas {
            width,
            height,
            depth,
            data: vec![0; (width * height) as usize],
        }
    }

    /// Create a canvas filled with `pixel`.
    pub fn filled(width: u16, height: u16, depth: u8, pixel: u32) -> Self {
        let mut canvas = Canvas::new(width, height, depth);
        let value = canvas.store(pixel);
        canvas.data.fill(value);
        canvas
    }

    pub fn width(&self) -> i32 {
        self.width
    }

    pub fn height(&self) -> i32 {
        self.height
    }

    pub fn depth(&self) -> u8 {
        self.depth
    }

    /// Raw pixel storage (row-major, `width * height` entries).
    pub fn data(&self) -> &[u32] {
        &self.data
    }

    /// Mask of the bits meaningful for this canvas depth.
    pub fn value_mask(&self) -> u32 {
        match self.depth {
            1 => 0x1,
            4 => 0xf,
            8 => 0xff,
            15 => 0x7fff,
            16 => 0xffff,
            24 => 0xff_ffff,
            _ => 0xffff_ffff,
        }
    }

    /// Convert a pixel value to its stored representation.
    fn store(&self, value: u32) -> u32 {
        if self.depth == 24 {
            (value & 0xff_ffff) | 0xff00_0000
        } else {
            value & self.value_mask()
        }
    }

    /// Get the pixel value at (x, y) without the internal alpha marker.
    pub fn get_pixel(&self, x: i32, y: i32) -> Option<u32> {
        if x < 0 || y < 0 || x >= self.width || y >= self.height {
            return None;
        }
        Some(self.data[(y * self.width + x) as usize] & self.value_mask())
    }

    /// Whether the pixel at (x, y) has ever been painted (depth 24 only;
    /// always true for other depths).
    pub fn is_painted(&self, x: i32, y: i32) -> bool {
        if x < 0 || y < 0 || x >= self.width || y >= self.height {
            return false;
        }
        self.depth != 24 || self.data[(y * self.width + x) as usize] & 0xff00_0000 != 0
    }

    /// Combine `src` into the pixel at `idx` with raster `function`; only
    /// the bits set in `plane_mask` are modified.
    #[inline]
    fn combine(&mut self, idx: usize, function: GCFunction, src: u32, plane_mask: u32) {
        let mask = self.value_mask();
        let dst = self.data[idx] & mask;
        let value = apply_function(function, src & mask, dst);
        let value = (dst & !plane_mask) | (value & plane_mask);
        self.data[idx] = self.store(value);
    }

    /// Paint spans using the full GC state of `gc`: clip region, fill style
    /// (solid / tiled / stippled / opaque-stippled), raster function and
    /// plane mask. `odd` selects the colours used for the odd dashes of a
    /// `DoubleDash` line (background instead of foreground).
    pub fn paint_gc(&mut self, spans: &mut SpanBuf, gc: &RasterGc, odd: bool) {
        if let Clip::Rects(rects) = &gc.clip {
            spans.clip_to_rects(rects);
        }
        let mask = self.value_mask();
        let mask_clip = matches!(gc.clip, Clip::Mask { .. });
        if gc.fill_style == FillStyle::Solid && gc.plane_mask & mask == mask && !mask_clip {
            let pixel = if odd { gc.background } else { gc.foreground };
            self.paint(spans, gc.function, pixel);
            return;
        }
        spans.normalize();
        for &(y, x0, x1) in &spans.spans {
            if y < 0 || y >= self.height {
                continue;
            }
            let row = (y * self.width) as usize;
            for x in x0.max(0)..x1.min(self.width) {
                if mask_clip && !gc.clip.allows(x, y) {
                    continue;
                }
                if let Some(src) = gc.source(x, y, odd) {
                    self.combine(row + x as usize, gc.function, src, gc.plane_mask);
                }
            }
        }
    }

    /// Paint a stroke (see [`Stroke`]): for `DoubleDash` lines the odd
    /// dashes are painted first, then the even dashes.
    pub fn paint_stroke(&mut self, stroke: &mut Stroke, gc: &RasterGc, style: LineStyle) {
        if style == LineStyle::DoubleDash {
            self.paint_gc(&mut stroke.off, gc, true);
        }
        self.paint_gc(&mut stroke.on, gc, false);
    }

    /// Paint all spans of `spans` with `pixel` using raster `function`.
    pub fn paint(&mut self, spans: &mut SpanBuf, function: GCFunction, pixel: u32) {
        spans.normalize();
        for &(y, x0, x1) in &spans.spans {
            if y < 0 || y >= self.height {
                continue;
            }
            let x0 = x0.max(0);
            let x1 = x1.min(self.width);
            let row = (y * self.width) as usize;
            if function == GCFunction::Copy {
                let value = self.store(pixel);
                if x1 > x0 {
                    self.data[row + x0 as usize..row + x1 as usize].fill(value);
                }
            } else {
                for x in x0..x1 {
                    self.combine(row + x as usize, function, pixel, !0);
                }
            }
        }
    }

    /// Fill a rectangle (convenience wrapper around [`Canvas::paint`]).
    pub fn fill_rect(&mut self, x: i32, y: i32, w: i32, h: i32, function: GCFunction, pixel: u32) {
        let mut spans = self.span_buf();
        spans.rect(x, y, w, h);
        self.paint(&mut spans, function, pixel);
    }

    /// Fill a rectangle with copies of `tile` (a window background
    /// pixmap), the tile origin at `origin` in canvas coordinates.
    pub fn tile_rect(&mut self, x: i32, y: i32, w: i32, h: i32, tile: &Canvas, origin: (i32, i32)) {
        let (ox, oy) = origin;
        let x0 = x.max(0);
        let y0 = y.max(0);
        let x1 = x.saturating_add(w).min(self.width);
        let y1 = y.saturating_add(h).min(self.height);
        let (tw, th) = (tile.width, tile.height);
        let tile_mask = tile.value_mask();
        for yy in y0..y1 {
            let trow = ((yy - oy).rem_euclid(th) * tw) as usize;
            let row = (yy * self.width) as usize;
            for xx in x0..x1 {
                let tx = (xx - ox).rem_euclid(tw) as usize;
                let value = tile.data[trow + tx] & tile_mask;
                self.data[row + xx as usize] = self.store(value);
            }
        }
    }

    /// Fill a rectangle with the raw stored value 0 ("unpainted").
    pub fn clear_rect(&mut self, x: i32, y: i32, w: i32, h: i32) {
        let x0 = x.max(0);
        let y0 = y.max(0);
        let x1 = (x + w).min(self.width);
        let y1 = (y + h).min(self.height);
        for yy in y0..y1 {
            for xx in x0..x1 {
                self.data[(yy * self.width + xx) as usize] = 0;
            }
        }
    }

    /// Create an empty span buffer clipped to this canvas.
    pub fn span_buf(&self) -> SpanBuf {
        SpanBuf::new(self.width, self.height)
    }

    /// Return a resized copy of this canvas. Existing content is preserved in
    /// the overlapping area; new area is filled with `fill` (or left unpainted).
    pub fn resized(&self, width: u16, height: u16, fill: Option<u32>) -> Canvas {
        let mut out = match fill {
            Some(p) => Canvas::filled(width, height, self.depth, p),
            None => Canvas::new(width, height, self.depth),
        };
        let w = self.width.min(out.width) as usize;
        for y in 0..self.height.min(out.height) {
            let src = (y * self.width) as usize;
            let dst = (y * out.width) as usize;
            out.data[dst..dst + w].copy_from_slice(&self.data[src..src + w]);
        }
        out
    }

    /// Read a region of raw pixels (with value mask applied). Pixels outside
    /// the canvas read as 0.
    pub fn read_region(&self, x: i32, y: i32, w: i32, h: i32) -> Vec<u32> {
        let mut out = Vec::with_capacity((w.max(0) * h.max(0)) as usize);
        for yy in y..y + h {
            for xx in x..x + w {
                out.push(self.get_pixel(xx, yy).unwrap_or(0));
            }
        }
        out
    }

    /// Write a region of pixels using raster `function`, clipped to the canvas.
    pub fn write_region(
        &mut self,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
        pixels: &[u32],
        function: GCFunction,
    ) {
        self.write_region_gc(x, y, w, h, pixels, &RasterGc::with_function(function));
    }

    /// Write a region of pixels honouring the raster function, plane mask
    /// and clip region of `gc` (fill style does not apply, as for X11
    /// CopyArea / PutImage).
    #[allow(clippy::too_many_arguments)]
    pub fn write_region_gc(
        &mut self,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
        pixels: &[u32],
        gc: &RasterGc,
    ) {
        for row in 0..h {
            let dy = y + row;
            if dy < 0 || dy >= self.height {
                continue;
            }
            for col in 0..w {
                let dx = x + col;
                if dx < 0 || dx >= self.width {
                    continue;
                }
                if !gc.clip.allows(dx, dy) {
                    continue;
                }
                if let Some(&p) = pixels.get((row * w + col) as usize) {
                    self.combine(
                        (dy * self.width + dx) as usize,
                        gc.function,
                        p,
                        gc.plane_mask,
                    );
                }
            }
        }
    }

    /// Copy an area of `src` (which may be a clone of `self`) to `self`.
    /// Parts of the source rectangle outside `src` leave the destination
    /// untouched, as in X11 CopyArea.
    #[allow(clippy::too_many_arguments)]
    pub fn copy_from(
        &mut self,
        src: &Canvas,
        src_x: i32,
        src_y: i32,
        w: i32,
        h: i32,
        dst_x: i32,
        dst_y: i32,
        function: GCFunction,
    ) {
        let (sx, sy, w, h, dx, dy) =
            clip_copy(src.width, src.height, src_x, src_y, w, h, dst_x, dst_y);
        if w <= 0 || h <= 0 {
            return;
        }
        let pixels = src.read_region(sx, sy, w, h);
        self.write_region(dx, dy, w, h, &pixels, function);
    }

    /// Copy an area within the same canvas (handles overlap).
    #[allow(clippy::too_many_arguments)]
    pub fn copy_within(
        &mut self,
        src_x: i32,
        src_y: i32,
        w: i32,
        h: i32,
        dst_x: i32,
        dst_y: i32,
        function: GCFunction,
    ) {
        let (sx, sy, w, h, dx, dy) =
            clip_copy(self.width, self.height, src_x, src_y, w, h, dst_x, dst_y);
        if w <= 0 || h <= 0 {
            return;
        }
        let pixels = self.read_region(sx, sy, w, h);
        self.write_region(dx, dy, w, h, &pixels, function);
    }

    /// Put a 1-bit-per-pixel bitmap (LSB first, rows padded to `pad_bits`).
    /// Set bits are painted with `fg`; clear bits with `bg` when given.
    #[allow(clippy::too_many_arguments)]
    pub fn put_bitmap(
        &mut self,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
        data: &[u8],
        pad_bits: usize,
        fg: u32,
        bg: Option<u32>,
        function: GCFunction,
    ) {
        let gc = RasterGc::with_function(function);
        self.put_bitmap_gc(x, y, w, h, data, pad_bits, fg, bg, &gc);
    }

    /// [`Canvas::put_bitmap`] honouring the raster function, plane mask and
    /// clip region of `gc`.
    #[allow(clippy::too_many_arguments)]
    pub fn put_bitmap_gc(
        &mut self,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
        data: &[u8],
        pad_bits: usize,
        fg: u32,
        bg: Option<u32>,
        gc: &RasterGc,
    ) {
        let stride = (w as usize).div_ceil(pad_bits) * pad_bits / 8;
        for row in 0..h {
            let dy = y + row;
            if dy < 0 || dy >= self.height {
                continue;
            }
            for col in 0..w {
                let dx = x + col;
                if dx < 0 || dx >= self.width {
                    continue;
                }
                let byte = match data.get(row as usize * stride + (col as usize >> 3)) {
                    Some(b) => *b,
                    None => continue,
                };
                let set = byte & (1 << (col & 7)) != 0;
                let value = if set { Some(fg) } else { bg };
                if let Some(v) = value {
                    if gc.clip.allows(dx, dy) {
                        self.combine(
                            (dy * self.width + dx) as usize,
                            gc.function,
                            v,
                            gc.plane_mask,
                        );
                    }
                }
            }
        }
    }
}

/// Clip a copy rectangle against the source bounds; returns adjusted
/// `(src_x, src_y, w, h, dst_x, dst_y)`.
#[allow(clippy::too_many_arguments)]
pub fn clip_copy(
    src_w: i32,
    src_h: i32,
    mut sx: i32,
    mut sy: i32,
    mut w: i32,
    mut h: i32,
    mut dx: i32,
    mut dy: i32,
) -> (i32, i32, i32, i32, i32, i32) {
    if sx < 0 {
        w += sx;
        dx -= sx;
        sx = 0;
    }
    if sy < 0 {
        h += sy;
        dy -= sy;
        sy = 0;
    }
    w = w.min(src_w - sx);
    h = h.min(src_h - sy);
    (sx, sy, w, h, dx, dy)
}

/// Paint an X11 window border: the `border`-pixel-wide frame inside the
/// `outer` rectangle (x, y, width, height), into a row-major pixel buffer
/// of `stride` pixels per row, limited to `clip` (x0, y0, x1, y1, exclusive)
/// and to the buffer itself.
pub fn draw_frame(
    out: &mut [u32],
    stride: i32,
    clip: (i32, i32, i32, i32),
    outer: (i32, i32, i32, i32),
    border: i32,
    pixel: u32,
) {
    draw_frame_with(out, stride, clip, outer, border, |_, _| pixel);
}

/// Like [`draw_frame`], with the border tiled by `tile` (a border pixmap,
/// pixel values masked to 24 bits). The tile origin is the window's
/// interior origin, `border` pixels inside the outer corner.
pub fn draw_frame_tiled(
    out: &mut [u32],
    stride: i32,
    clip: (i32, i32, i32, i32),
    outer: (i32, i32, i32, i32),
    border: i32,
    tile: &Canvas,
) {
    let (tw, th) = (tile.width(), tile.height());
    let (ox, oy) = (outer.0 + border, outer.1 + border);
    let data = tile.data();
    draw_frame_with(out, stride, clip, outer, border, |x, y| {
        let tx = (x - ox).rem_euclid(tw);
        let ty = (y - oy).rem_euclid(th);
        data[(ty * tw + tx) as usize] & 0xff_ffff
    });
}

fn draw_frame_with(
    out: &mut [u32],
    stride: i32,
    clip: (i32, i32, i32, i32),
    outer: (i32, i32, i32, i32),
    border: i32,
    pixel: impl Fn(i32, i32) -> u32,
) {
    if border <= 0 || stride <= 0 {
        return;
    }
    let rows = out.len() as i32 / stride;
    let (ox, oy, ow, oh) = outer;
    let x0 = clip.0.max(ox).max(0);
    let y0 = clip.1.max(oy).max(0);
    let x1 = clip.2.min(ox + ow).min(stride);
    let y1 = clip.3.min(oy + oh).min(rows);
    for y in y0..y1 {
        let in_band = y < oy + border || y >= oy + oh - border;
        let row = (y * stride) as usize;
        for x in x0..x1 {
            if in_band || x < ox + border || x >= ox + ow - border {
                out[row + x as usize] = pixel(x, y);
            }
        }
    }
}

/// Rectangles (x, y, width, height) of a SHAPE region
pub type ShapeRects = Vec<(i32, i32, i32, i32)>;

/// SHAPE extension regions of a window, as rectangles (x, y, width,
/// height) relative to the window's interior origin. None = not shaped.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WindowShapes {
    pub bounding: Option<ShapeRects>,
    pub clip: Option<ShapeRects>,
    pub input: Option<ShapeRects>,
}

impl WindowShapes {
    /// Store the region of one kind (`Backend::set_window_shape`)
    pub fn set(&mut self, kind: super::ShapeKind, rects: Option<&[crate::protocol::Rectangle]>) {
        let rects = rects.map(|r| {
            r.iter()
                .map(|r| (r.x as i32, r.y as i32, r.width as i32, r.height as i32))
                .collect()
        });
        match kind {
            super::ShapeKind::Bounding => self.bounding = rects,
            super::ShapeKind::Clip => self.clip = rects,
            super::ShapeKind::Input => self.input = rects,
        }
    }

    /// Whether the bounding or clip region is set (drawing is masked)
    pub fn masks_drawing(&self) -> bool {
        self.bounding.is_some() || self.clip.is_some()
    }

    /// Whether pointer input at (x, y) (interior-relative) reaches the
    /// window: inside both the bounding and the input region
    pub fn accepts_input(&self, x: i32, y: i32) -> bool {
        region_contains(self.bounding.as_deref(), x, y)
            && region_contains(self.input.as_deref(), x, y)
    }

    /// Pixels of row `y` in [x0, x1) inside the visible part of the window
    /// (bounding ∩ clip; for a top-level without a drawn border)
    pub fn visible_row(&self, y: i32, x0: i32, x1: i32) -> Vec<bool> {
        let b = row_coverage(self.bounding.as_deref(), y, x0, x1);
        let c = row_coverage(self.clip.as_deref(), y, x0, x1);
        b.iter().zip(&c).map(|(b, c)| *b && *c).collect()
    }
}

/// Whether a region (None = unbounded) contains a point
pub fn region_contains(rects: Option<&[(i32, i32, i32, i32)]>, x: i32, y: i32) -> bool {
    rects.is_none_or(|rects| {
        rects
            .iter()
            .any(|&(rx, ry, w, h)| x >= rx && y >= ry && x < rx + w && y < ry + h)
    })
}

/// Coverage of row `y`, pixels [x0, x1), by a region (None = all covered)
pub fn row_coverage(rects: Option<&[(i32, i32, i32, i32)]>, y: i32, x0: i32, x1: i32) -> Vec<bool> {
    let n = (x1 - x0).max(0) as usize;
    let Some(rects) = rects else {
        return vec![true; n];
    };
    let mut row = vec![false; n];
    for &(rx, ry, w, h) in rects {
        if y < ry || y >= ry + h {
            continue;
        }
        let (a, b) = (rx.max(x0), (rx + w).min(x1));
        for v in row
            .iter_mut()
            .take((b - x0).max(0) as usize)
            .skip((a - x0).max(0) as usize)
        {
            *v = true;
        }
    }
    row
}

/// Apply a composited child window's shapes to `out` (row-major, `stride`
/// pixels per row) after the window, its border and its children were
/// drawn over `saved` (the previous contents of `area` = (x0, y0, x1, y1)).
/// Outside the bounding region the previous pixels come back; inside it
/// but outside the clip region the interior shows the border (`border`
/// gives the border pixel at an `out` position). `interior` is the
/// window's interior (x, y, width, height) in `out`.
pub fn mask_composited_child(
    out: &mut [u32],
    stride: i32,
    area: (i32, i32, i32, i32),
    saved: &[u32],
    interior: (i32, i32, i32, i32),
    shapes: &WindowShapes,
    border: impl Fn(i32, i32) -> u32,
) {
    let (x0, y0, x1, y1) = area;
    let (origin, size) = ((interior.0, interior.1), (interior.2, interior.3));
    let aw = (x1 - x0).max(0) as usize;
    for y in y0..y1 {
        let ly = y - origin.1;
        let b = row_coverage(shapes.bounding.as_deref(), ly, x0 - origin.0, x1 - origin.0);
        let c = row_coverage(shapes.clip.as_deref(), ly, x0 - origin.0, x1 - origin.0);
        let row = (y * stride) as usize;
        let srow = (y - y0) as usize * aw;
        for x in x0..x1 {
            let i = (x - x0) as usize;
            let lx = x - origin.0;
            if !b[i] {
                out[row + x as usize] = saved[srow + i];
            } else if !c[i] && lx >= 0 && ly >= 0 && lx < size.0 && ly < size.1 {
                out[row + x as usize] = border(x, y);
            }
        }
    }
}

/// A set of horizontal spans, clipped to a `width` x `height` area.
#[derive(Debug, Clone)]
pub struct SpanBuf {
    spans: Vec<Span>,
    width: i32,
    height: i32,
}

impl SpanBuf {
    pub fn new(width: i32, height: i32) -> Self {
        SpanBuf {
            spans: Vec::new(),
            width,
            height,
        }
    }

    /// The spans collected so far (call [`SpanBuf::normalize`] first for a
    /// sorted, non-overlapping list).
    pub fn spans(&self) -> &[Span] {
        &self.spans
    }

    /// Add a span (clipped).
    pub fn push(&mut self, y: i32, x0: i32, x1: i32) {
        if y < 0 || y >= self.height {
            return;
        }
        let x0 = x0.max(0);
        let x1 = x1.min(self.width);
        if x1 > x0 {
            self.spans.push((y, x0, x1));
        }
    }

    /// Sort spans and merge overlapping / adjacent ones.
    pub fn normalize(&mut self) {
        if self.spans.len() < 2 {
            return;
        }
        self.spans.sort_unstable();
        let mut merged: Vec<Span> = Vec::with_capacity(self.spans.len());
        for &(y, x0, x1) in &self.spans {
            if let Some(last) = merged.last_mut() {
                if last.0 == y && x0 <= last.2 {
                    last.2 = last.2.max(x1);
                    continue;
                }
            }
            merged.push((y, x0, x1));
        }
        self.spans = merged;
    }

    /// Intersect the spans with a union of rectangles `(x, y, w, h)`.
    pub fn clip_to_rects(&mut self, rects: &[(i32, i32, i32, i32)]) {
        let mut out = Vec::with_capacity(self.spans.len());
        for &(y, x0, x1) in &self.spans {
            for &(rx, ry, rw, rh) in rects {
                if y >= ry && y < ry + rh {
                    let a = x0.max(rx);
                    let b = x1.min(rx + rw);
                    if b > a {
                        out.push((y, a, b));
                    }
                }
            }
        }
        self.spans = out;
    }

    /// Number of pixels covered (after normalization).
    pub fn pixel_count(&mut self) -> usize {
        self.normalize();
        self.spans.iter().map(|s| (s.2 - s.1) as usize).sum()
    }

    pub fn point(&mut self, x: i32, y: i32) {
        self.push(y, x, x + 1);
    }

    pub fn rect(&mut self, x: i32, y: i32, w: i32, h: i32) {
        if w <= 0 || h <= 0 {
            return;
        }
        for yy in y.max(0)..(y + h).min(self.height) {
            self.push(yy, x, x + w);
        }
    }

    /// Fill one or more closed contours (pixel-center sampling).
    pub fn polygon(&mut self, contours: &[Vec<(f64, f64)>], winding: bool) {
        let mut ymin = f64::INFINITY;
        let mut ymax = f64::NEG_INFINITY;
        for c in contours {
            for &(_, y) in c {
                ymin = ymin.min(y);
                ymax = ymax.max(y);
            }
        }
        if !ymin.is_finite() || !ymax.is_finite() {
            return;
        }
        let row0 = (ymin.floor() as i32).max(0);
        let row1 = (ymax.ceil() as i32).min(self.height - 1);
        let mut crossings: Vec<(f64, i32)> = Vec::new();
        for row in row0..=row1 {
            let sy = row as f64 + 0.5;
            crossings.clear();
            for c in contours {
                let n = c.len();
                if n < 2 {
                    continue;
                }
                for i in 0..n {
                    let (x0, y0) = c[i];
                    let (x1, y1) = c[(i + 1) % n];
                    if y0 == y1 {
                        continue;
                    }
                    let (lo, hi) = if y0 < y1 { (y0, y1) } else { (y1, y0) };
                    if sy < lo || sy >= hi {
                        continue;
                    }
                    let x = x0 + (sy - y0) * (x1 - x0) / (y1 - y0);
                    crossings.push((x, if y1 > y0 { 1 } else { -1 }));
                }
            }
            if crossings.len() < 2 {
                continue;
            }
            crossings.sort_by(|a, b| a.0.total_cmp(&b.0));
            let to_px = |x: f64| (x - 0.5).ceil().clamp(-1e6, 1e6) as i32;
            if winding {
                let mut wind = 0;
                let mut start = 0.0;
                for &(x, dir) in &crossings {
                    let was_inside = wind != 0;
                    wind += dir;
                    if !was_inside && wind != 0 {
                        start = x;
                    } else if was_inside && wind == 0 {
                        self.push(row, to_px(start), to_px(x));
                    }
                }
            } else {
                for pair in crossings.chunks(2) {
                    if pair.len() == 2 {
                        self.push(row, to_px(pair[0].0), to_px(pair[1].0));
                    }
                }
            }
        }
    }

    /// Thin (Bresenham) line, both end points included unless `skip_last`.
    pub fn thin_line(&mut self, x0: i32, y0: i32, x1: i32, y1: i32, skip_last: bool) {
        bresenham(x0, y0, x1, y1, |x, y, last| {
            if !(last && skip_last) {
                self.point(x, y);
            }
        });
    }

    /// Filled ellipse (used for round caps / joins), center and radii in
    /// continuous coordinates.
    fn disc(&mut self, cx: f64, cy: f64, r: f64) {
        let pts = ellipse_points(cx, cy, r, r, 0.0, std::f64::consts::TAU);
        self.polygon(&[pts], false);
    }

    /// Stroke a polyline with the given width, cap and join styles.
    /// Points are integer pixel coordinates.
    pub fn polyline(&mut self, points: &[(i32, i32)], width: u16, cap: CapStyle, join: JoinStyle) {
        if points.is_empty() {
            return;
        }
        if width <= 1 {
            if points.len() == 1 {
                if cap != CapStyle::NotLast {
                    self.point(points[0].0, points[0].1);
                }
                return;
            }
            let n = points.len();
            for i in 0..n - 1 {
                let (a, b) = (points[i], points[i + 1]);
                let skip = i == n - 2 && cap == CapStyle::NotLast;
                self.thin_line(a.0, a.1, b.0, b.1, skip);
            }
            return;
        }
        let pts: Vec<(f64, f64)> = points
            .iter()
            .map(|&(x, y)| (x as f64 + 0.5, y as f64 + 0.5))
            .collect();
        self.wide_polyline(&pts, width as f64, cap, join);
    }

    /// Stroke a polyline given in continuous coordinates (already offset to
    /// pixel centers).
    pub fn wide_polyline(
        &mut self,
        pts: &[(f64, f64)],
        width: f64,
        cap: CapStyle,
        join: JoinStyle,
    ) {
        let hw = width / 2.0;
        // Drop consecutive duplicate points.
        let mut p: Vec<(f64, f64)> = Vec::with_capacity(pts.len());
        for &pt in pts {
            if p.last() != Some(&pt) {
                p.push(pt);
            }
        }
        if p.len() == 1 {
            let (x, y) = p[0];
            match cap {
                CapStyle::Round => self.disc(x, y, hw),
                CapStyle::Projecting => {
                    let sq = vec![
                        (x - hw, y - hw),
                        (x + hw, y - hw),
                        (x + hw, y + hw),
                        (x - hw, y + hw),
                    ];
                    self.polygon(&[sq], false);
                }
                _ => {}
            }
            return;
        }
        let closed = p.len() > 2 && p.first() == p.last();
        let nseg = p.len() - 1;
        for i in 0..nseg {
            let (mut a, mut b) = (p[i], p[i + 1]);
            let (ux, uy) = unit(b.0 - a.0, b.1 - a.1);
            if cap == CapStyle::Projecting && !closed {
                if i == 0 {
                    a = (a.0 - ux * hw, a.1 - uy * hw);
                }
                if i == nseg - 1 {
                    b = (b.0 + ux * hw, b.1 + uy * hw);
                }
            }
            let (nx, ny) = (-uy * hw, ux * hw);
            let quad = vec![
                (a.0 + nx, a.1 + ny),
                (b.0 + nx, b.1 + ny),
                (b.0 - nx, b.1 - ny),
                (a.0 - nx, a.1 - ny),
            ];
            self.polygon(&[quad], false);
        }
        if cap == CapStyle::Round && !closed {
            self.disc(p[0].0, p[0].1, hw);
            self.disc(p[nseg].0, p[nseg].1, hw);
        }
        // Joins
        let mut joins: Vec<usize> = (1..nseg).collect();
        if closed {
            joins.push(0);
        }
        for j in joins {
            let prev = if j == 0 { p[nseg - 1] } else { p[j - 1] };
            let cur = p[j];
            let next = p[j + 1];
            self.join(prev, cur, next, hw, join);
        }
    }

    fn join(
        &mut self,
        prev: (f64, f64),
        cur: (f64, f64),
        next: (f64, f64),
        hw: f64,
        join: JoinStyle,
    ) {
        if join == JoinStyle::Round {
            self.disc(cur.0, cur.1, hw);
            return;
        }
        let (u1x, u1y) = unit(cur.0 - prev.0, cur.1 - prev.1);
        let (u2x, u2y) = unit(next.0 - cur.0, next.1 - cur.1);
        for side in [1.0, -1.0] {
            let n1 = (-u1y * side, u1x * side);
            let n2 = (-u2y * side, u2x * side);
            let p1 = (cur.0 + n1.0 * hw, cur.1 + n1.1 * hw);
            let p2 = (cur.0 + n2.0 * hw, cur.1 + n2.1 * hw);
            let mut poly = vec![cur, p1];
            if join == JoinStyle::Miter {
                let (mx, my) = unit(n1.0 + n2.0, n1.1 + n2.1);
                let cos_half = mx * n1.0 + my * n1.1;
                // X11 miter limit: 11 degrees (1/sin(5.5deg) ~= 10.43)
                if cos_half > 1.0 / 10.43 {
                    let len = hw / cos_half;
                    poly.push((cur.0 + mx * len, cur.1 + my * len));
                }
            }
            poly.push(p2);
            self.polygon(&[poly], false);
        }
    }

    /// Rectangle outline as drawn by X11 PolyRectangle.
    pub fn rect_outline(&mut self, x: i32, y: i32, w: i32, h: i32, line_width: u16) {
        if line_width <= 1 {
            let (x1, y1) = (x + w, y + h);
            self.thin_line(x, y, x1, y, false);
            self.thin_line(x1, y, x1, y1, false);
            self.thin_line(x1, y1, x, y1, false);
            self.thin_line(x, y1, x, y, false);
            return;
        }
        let hw = line_width as f64 / 2.0;
        let (fx0, fy0) = (x as f64 + 0.5, y as f64 + 0.5);
        let (fx1, fy1) = (fx0 + w as f64, fy0 + h as f64);
        let outer = vec![
            (fx0 - hw, fy0 - hw),
            (fx1 + hw, fy0 - hw),
            (fx1 + hw, fy1 + hw),
            (fx0 - hw, fy1 + hw),
        ];
        let mut contours = vec![outer];
        if fx1 - hw > fx0 + hw && fy1 - hw > fy0 + hw {
            contours.push(vec![
                (fx0 + hw, fy0 + hw),
                (fx1 - hw, fy0 + hw),
                (fx1 - hw, fy1 - hw),
                (fx0 + hw, fy1 - hw),
            ]);
        }
        self.polygon(&contours, false);
    }

    /// Arc outline (X11 PolyArc).
    pub fn arc_outline(&mut self, arc: &Arc, line_width: u16, cap: CapStyle) {
        let (start, extent) = arc_angles(arc);
        let full = extent.abs() >= std::f64::consts::TAU;
        let rx = arc.width as f64 / 2.0;
        let ry = arc.height as f64 / 2.0;
        if line_width <= 1 {
            let cx = arc.x as f64 + rx;
            let cy = arc.y as f64 + ry;
            let pts = ellipse_points(cx, cy, rx, ry, start, extent);
            let ipts: Vec<(i32, i32)> = pts
                .iter()
                .map(|&(x, y)| (x.round() as i32, y.round() as i32))
                .collect();
            self.polyline(&ipts, 0, CapStyle::Butt, JoinStyle::Miter);
            return;
        }
        let cx = arc.x as f64 + rx + 0.5;
        let cy = arc.y as f64 + ry + 0.5;
        let hw = line_width as f64 / 2.0;
        if full {
            let outer = ellipse_points(cx, cy, rx + hw, ry + hw, 0.0, std::f64::consts::TAU);
            let mut contours = vec![outer];
            if rx > hw && ry > hw {
                contours.push(ellipse_points(
                    cx,
                    cy,
                    rx - hw,
                    ry - hw,
                    0.0,
                    std::f64::consts::TAU,
                ));
            }
            self.polygon(&contours, false);
        } else {
            let pts = ellipse_points(cx, cy, rx, ry, start, extent);
            self.wide_polyline(&pts, line_width as f64, cap, JoinStyle::Round);
        }
    }

    /// Filled arc in pie-slice mode (X11 PolyFillArc default).
    pub fn arc_fill(&mut self, arc: &Arc) {
        let (start, extent) = arc_angles(arc);
        let rx = arc.width as f64 / 2.0;
        let ry = arc.height as f64 / 2.0;
        let cx = arc.x as f64 + rx;
        let cy = arc.y as f64 + ry;
        let mut pts = ellipse_points(cx, cy, rx, ry, start, extent);
        if extent.abs() < std::f64::consts::TAU {
            pts.push((cx, cy));
        }
        self.polygon(&[pts], false);
    }

    /// Filled arc in the given arc mode (`Chord` closes the arc with a
    /// straight line between its end points, `PieSlice` through the center).
    pub fn arc_fill_mode(&mut self, arc: &Arc, mode: ArcMode) {
        if mode == ArcMode::PieSlice {
            self.arc_fill(arc);
            return;
        }
        let (start, extent) = arc_angles(arc);
        let rx = arc.width as f64 / 2.0;
        let ry = arc.height as f64 / 2.0;
        let cx = arc.x as f64 + rx;
        let cy = arc.y as f64 + ry;
        let pts = ellipse_points(cx, cy, rx, ry, start, extent);
        self.polygon(&[pts], false);
    }

    /// Draw text with the built-in 5x7 font. `(x, y)` is the origin of the
    /// first character on the baseline; each character advances
    /// [`FONT_ADVANCE`] pixels.
    pub fn text(&mut self, x: i32, y: i32, text: &str) {
        let mut pen = x;
        for ch in text.chars() {
            if let Some(cols) = glyph(ch) {
                for (ci, col) in cols.iter().enumerate() {
                    for row in 0..7 {
                        if col & (1 << row) != 0 {
                            self.point(pen + 1 + ci as i32, y - 7 + row);
                        }
                    }
                }
            }
            pen += FONT_ADVANCE;
        }
    }
}

fn unit(dx: f64, dy: f64) -> (f64, f64) {
    let len = (dx * dx + dy * dy).sqrt();
    if len == 0.0 {
        (1.0, 0.0)
    } else {
        (dx / len, dy / len)
    }
}

/// Walk the pixels of a Bresenham line from `(x0, y0)` to `(x1, y1)`
/// (both included). The callback receives `(x, y, is_last)`.
fn bresenham(x0: i32, y0: i32, x1: i32, y1: i32, mut f: impl FnMut(i32, i32, bool)) {
    let dx = (x1 - x0).abs();
    let dy = -(y1 - y0).abs();
    let sx = if x0 < x1 { 1 } else { -1 };
    let sy = if y0 < y1 { 1 } else { -1 };
    let mut err = dx + dy;
    let (mut x, mut y) = (x0, y0);
    loop {
        let last = x == x1 && y == y1;
        f(x, y, last);
        if last {
            break;
        }
        let e2 = 2 * err;
        if e2 >= dy {
            err += dy;
            x += sx;
        }
        if e2 <= dx {
            err += dx;
            y += sy;
        }
    }
}

/// Line attributes of a GC used for stroking.
#[derive(Debug, Clone)]
pub struct Pen {
    pub width: u16,
    pub cap: CapStyle,
    pub join: JoinStyle,
    pub style: LineStyle,
    /// Dash list (alternating on/off lengths in pixels).
    pub dashes: Vec<u8>,
    pub dash_offset: u16,
}

impl Default for Pen {
    fn default() -> Self {
        Pen {
            width: 0,
            cap: CapStyle::Butt,
            join: JoinStyle::Miter,
            style: LineStyle::Solid,
            dashes: vec![4, 4],
            dash_offset: 0,
        }
    }
}

/// Position within a dash pattern.
#[derive(Debug, Clone)]
pub struct Dasher {
    pattern: Vec<u32>,
    idx: usize,
    left: f64,
}

impl Dasher {
    /// Start a dash pattern at `offset` pixels into it. An odd-length list
    /// repeats (as in X11), zero entries are ignored and an empty list
    /// falls back to `[4, 4]`.
    pub fn new(dashes: &[u8], offset: u16) -> Self {
        let mut pattern: Vec<u32> = dashes
            .iter()
            .filter(|&&d| d != 0)
            .map(|&d| d as u32)
            .collect();
        if pattern.is_empty() {
            pattern = vec![4, 4];
        }
        if pattern.len() % 2 == 1 {
            pattern.extend_from_within(..);
        }
        let total: u32 = pattern.iter().sum();
        let mut off = offset as u32 % total;
        let mut idx = 0;
        while off >= pattern[idx] {
            off -= pattern[idx];
            idx += 1;
        }
        let left = (pattern[idx] - off) as f64;
        Dasher { pattern, idx, left }
    }

    /// Whether the current dash is an even ("on") dash.
    pub fn is_on(&self) -> bool {
        self.idx.is_multiple_of(2)
    }

    fn next_dash(&mut self) {
        self.idx = (self.idx + 1) % self.pattern.len();
        self.left = self.pattern[self.idx] as f64;
    }

    /// Advance by one pixel (thin lines).
    fn step(&mut self) {
        self.left -= 1.0;
        if self.left <= 0.0 {
            self.next_dash();
        }
    }
}

/// A stroked shape split into even ("on") and odd ("off") dashes. Solid
/// lines only use `on`.
#[derive(Debug, Clone)]
pub struct Stroke {
    pub on: SpanBuf,
    pub off: SpanBuf,
}

impl Stroke {
    pub fn new(width: i32, height: i32) -> Self {
        Stroke {
            on: SpanBuf::new(width, height),
            off: SpanBuf::new(width, height),
        }
    }

    /// Stroke a polyline of integer points (PolyLine / PolySegment). The
    /// dash pattern runs continuously along the whole polyline.
    pub fn polyline(&mut self, points: &[(i32, i32)], pen: &Pen) {
        if pen.style == LineStyle::Solid {
            self.on.polyline(points, pen.width, pen.cap, pen.join);
            return;
        }
        if points.is_empty() {
            return;
        }
        let mut dash = Dasher::new(&pen.dashes, pen.dash_offset);
        if pen.width <= 1 {
            self.thin_dashed(points, pen.cap == CapStyle::NotLast, &mut dash);
        } else {
            let pts: Vec<(f64, f64)> = points
                .iter()
                .map(|&(x, y)| (x as f64 + 0.5, y as f64 + 0.5))
                .collect();
            self.wide_dashed(&pts, pen, &mut dash);
        }
    }

    /// Rectangle outline (PolyRectangle).
    pub fn rect(&mut self, x: i32, y: i32, w: i32, h: i32, pen: &Pen) {
        if pen.style == LineStyle::Solid {
            self.on.rect_outline(x, y, w, h, pen.width);
            return;
        }
        let pts = [(x, y), (x + w, y), (x + w, y + h), (x, y + h), (x, y)];
        let pen = Pen {
            cap: CapStyle::Butt,
            ..pen.clone()
        };
        self.polyline(&pts, &pen);
    }

    /// Arc outline (PolyArc).
    pub fn arc(&mut self, arc: &Arc, pen: &Pen) {
        if pen.style == LineStyle::Solid {
            self.on.arc_outline(arc, pen.width, pen.cap);
            return;
        }
        let (start, extent) = arc_angles(arc);
        let rx = arc.width as f64 / 2.0;
        let ry = arc.height as f64 / 2.0;
        let mut dash = Dasher::new(&pen.dashes, pen.dash_offset);
        if pen.width <= 1 {
            let cx = arc.x as f64 + rx;
            let cy = arc.y as f64 + ry;
            let pts: Vec<(i32, i32)> = ellipse_points(cx, cy, rx, ry, start, extent)
                .iter()
                .map(|&(x, y)| (x.round() as i32, y.round() as i32))
                .collect();
            self.thin_dashed(&pts, false, &mut dash);
        } else {
            let cx = arc.x as f64 + rx + 0.5;
            let cy = arc.y as f64 + ry + 0.5;
            let pts = ellipse_points(cx, cy, rx, ry, start, extent);
            let pen = Pen {
                join: JoinStyle::Round,
                ..pen.clone()
            };
            self.wide_dashed(&pts, &pen, &mut dash);
        }
    }

    /// Thin dashed polyline: the dash pattern advances one step per pixel
    /// and vertices shared by two segments are counted once.
    fn thin_dashed(&mut self, points: &[(i32, i32)], skip_last: bool, dash: &mut Dasher) {
        let n = points.len();
        if n == 1 {
            if !skip_last {
                self.on.point(points[0].0, points[0].1);
            }
            return;
        }
        // A closed path does not draw its start pixel twice.
        let skip_last = skip_last || (n > 2 && points[0] == points[n - 1]);
        for i in 0..n - 1 {
            let (a, b) = (points[i], points[i + 1]);
            let final_segment = i == n - 2;
            // The first pixel of later segments is the shared vertex,
            // already drawn by the previous segment.
            let mut skip_first = i > 0;
            bresenham(a.0, a.1, b.0, b.1, |x, y, last| {
                if std::mem::take(&mut skip_first) {
                    return;
                }
                if !(final_segment && last && skip_last) {
                    if dash.is_on() {
                        self.on.point(x, y);
                    } else {
                        self.off.point(x, y);
                    }
                }
                dash.step();
            });
        }
    }

    /// Wide dashed path in continuous coordinates: the path is cut into
    /// dashes by arc length, each dash is stroked with the pen's cap style
    /// (NotLast acts as Butt) and joins inside a dash are honoured.
    fn wide_dashed(&mut self, pts: &[(f64, f64)], pen: &Pen, dash: &mut Dasher) {
        let cap = if pen.cap == CapStyle::NotLast {
            CapStyle::Butt
        } else {
            pen.cap
        };
        let width = pen.width as f64;
        if pts.len() == 1 {
            self.on.wide_polyline(pts, width, cap, pen.join);
            return;
        }
        let mut piece: Vec<(f64, f64)> = vec![pts[0]];
        for w in pts.windows(2) {
            let (a, b) = (w[0], w[1]);
            let len = ((b.0 - a.0).powi(2) + (b.1 - a.1).powi(2)).sqrt();
            if len == 0.0 {
                continue;
            }
            let mut t = 0.0;
            while len - t > 1e-9 {
                let step = dash.left.min(len - t);
                t += step;
                let f = t / len;
                let p = (a.0 + (b.0 - a.0) * f, a.1 + (b.1 - a.1) * f);
                piece.push(p);
                dash.left -= step;
                if dash.left <= 1e-9 {
                    let target = if dash.is_on() {
                        &mut self.on
                    } else {
                        &mut self.off
                    };
                    target.wide_polyline(&piece, width, cap, pen.join);
                    dash.next_dash();
                    piece.clear();
                    piece.push(p);
                }
            }
        }
        if piece.len() > 1 {
            let target = if dash.is_on() {
                &mut self.on
            } else {
                &mut self.off
            };
            target.wide_polyline(&piece, width, cap, pen.join);
        }
    }
}

/// Convert X11 arc angles (1/64 degree, counter-clockwise from 3 o'clock)
/// to radians `(start, extent)`; extent is clamped to one full turn.
fn arc_angles(arc: &Arc) -> (f64, f64) {
    let start = (arc.angle1 as f64 / 64.0).to_radians();
    let extent = (arc.angle2 as f64 / 64.0)
        .to_radians()
        .clamp(-std::f64::consts::TAU, std::f64::consts::TAU);
    (start, extent)
}

/// Sample points along an elliptical arc (screen coordinates, y down).
pub fn ellipse_points(
    cx: f64,
    cy: f64,
    rx: f64,
    ry: f64,
    start: f64,
    extent: f64,
) -> Vec<(f64, f64)> {
    let r = rx.max(ry).max(1.0);
    let steps = ((r * extent.abs()).ceil() as usize).clamp(8, 4096);
    (0..=steps)
        .map(|i| {
            let t = start + extent * i as f64 / steps as f64;
            (cx + rx * t.cos(), cy - ry * t.sin())
        })
        .collect()
}

/// Horizontal advance of the built-in font.
pub const FONT_ADVANCE: i32 = 8;
/// Ascent of the built-in font cell (matches the server's default metrics).
pub const FONT_ASCENT: i16 = 12;
/// Descent of the built-in font cell.
pub const FONT_DESCENT: i16 = 4;

/// X11 metrics of the built-in font: characters 0..=255, each
/// [`FONT_ADVANCE`] wide in a [`FONT_ASCENT`] + [`FONT_DESCENT`] cell, with
/// the ink extents of its glyph (characters beyond 0x7e draw as '?', which
/// is also the default character for codes past 0xff).
pub fn builtin_font_metrics() -> FontMetrics {
    let infos = (0u32..=255)
        .map(|code| {
            let width = FONT_ADVANCE as i16;
            let Some(cols) = char::from_u32(code).and_then(glyph) else {
                return CharInfo::new(0, 0, width, 0, 0);
            };
            let (mut c0, mut c1, mut r0, mut r1) = (i16::MAX, i16::MIN, i16::MAX, i16::MIN);
            for (ci, col) in cols.iter().enumerate() {
                for row in 0..7i16 {
                    if col & (1 << row) != 0 {
                        c0 = c0.min(ci as i16);
                        c1 = c1.max(ci as i16);
                        r0 = r0.min(row);
                        r1 = r1.max(row);
                    }
                }
            }
            if c0 > c1 {
                return CharInfo::new(0, 0, width, 0, 0); // blank (space)
            }
            // Column ci is drawn at x + 1 + ci, row r at baseline - 7 + r
            CharInfo::new(1 + c0, 2 + c1, width, 7 - r0, r1 - 6)
        })
        .collect();
    let mut m = FontMetrics::from_char_infos(
        (0, 0),
        (0, 255),
        u16::from(b'?'),
        FONT_ASCENT,
        FONT_DESCENT,
        Vec::new(),
        infos,
    );
    m.properties = FontDescription {
        foundry: "misc",
        family: "fixed",
        weight: "medium",
        slant: "r",
        pixel_size: (FONT_ASCENT + FONT_DESCENT) as u32,
        resolution: 75,
        spacing: 'c',
        average_width: FONT_ADVANCE as u32,
        registry: "iso8859",
        encoding: "1",
    }
    .properties(FONT_ASCENT, FONT_DESCENT);
    m
}

/// Column-major 5x7 glyph (bit 0 = top row) for printable ASCII.
fn glyph(ch: char) -> Option<&'static [u8; 5]> {
    let c = ch as u32;
    if (0x20..=0x7e).contains(&c) {
        Some(&FONT_5X7[(c - 0x20) as usize])
    } else if c > 0x7e {
        // Unknown character: show a question mark.
        Some(&FONT_5X7[('?' as u32 - 0x20) as usize])
    } else {
        None
    }
}

static FONT_5X7: [[u8; 5]; 95] = [
    [0x00, 0x00, 0x00, 0x00, 0x00], // ' '
    [0x00, 0x00, 0x5f, 0x00, 0x00], // !
    [0x00, 0x07, 0x00, 0x07, 0x00], // "
    [0x14, 0x7f, 0x14, 0x7f, 0x14], // #
    [0x24, 0x2a, 0x7f, 0x2a, 0x12], // $
    [0x23, 0x13, 0x08, 0x64, 0x62], // %
    [0x36, 0x49, 0x55, 0x22, 0x50], // &
    [0x00, 0x05, 0x03, 0x00, 0x00], // '
    [0x00, 0x1c, 0x22, 0x41, 0x00], // (
    [0x00, 0x41, 0x22, 0x1c, 0x00], // )
    [0x08, 0x2a, 0x1c, 0x2a, 0x08], // *
    [0x08, 0x08, 0x3e, 0x08, 0x08], // +
    [0x00, 0x50, 0x30, 0x00, 0x00], // ,
    [0x08, 0x08, 0x08, 0x08, 0x08], // -
    [0x00, 0x60, 0x60, 0x00, 0x00], // .
    [0x20, 0x10, 0x08, 0x04, 0x02], // /
    [0x3e, 0x51, 0x49, 0x45, 0x3e], // 0
    [0x00, 0x42, 0x7f, 0x40, 0x00], // 1
    [0x42, 0x61, 0x51, 0x49, 0x46], // 2
    [0x21, 0x41, 0x45, 0x4b, 0x31], // 3
    [0x18, 0x14, 0x12, 0x7f, 0x10], // 4
    [0x27, 0x45, 0x45, 0x45, 0x39], // 5
    [0x3c, 0x4a, 0x49, 0x49, 0x30], // 6
    [0x01, 0x71, 0x09, 0x05, 0x03], // 7
    [0x36, 0x49, 0x49, 0x49, 0x36], // 8
    [0x06, 0x49, 0x49, 0x29, 0x1e], // 9
    [0x00, 0x36, 0x36, 0x00, 0x00], // :
    [0x00, 0x56, 0x36, 0x00, 0x00], // ;
    [0x08, 0x14, 0x22, 0x41, 0x00], // <
    [0x14, 0x14, 0x14, 0x14, 0x14], // =
    [0x00, 0x41, 0x22, 0x14, 0x08], // >
    [0x02, 0x01, 0x51, 0x09, 0x06], // ?
    [0x32, 0x49, 0x79, 0x41, 0x3e], // @
    [0x7e, 0x11, 0x11, 0x11, 0x7e], // A
    [0x7f, 0x49, 0x49, 0x49, 0x36], // B
    [0x3e, 0x41, 0x41, 0x41, 0x22], // C
    [0x7f, 0x41, 0x41, 0x22, 0x1c], // D
    [0x7f, 0x49, 0x49, 0x49, 0x41], // E
    [0x7f, 0x09, 0x09, 0x09, 0x01], // F
    [0x3e, 0x41, 0x49, 0x49, 0x7a], // G
    [0x7f, 0x08, 0x08, 0x08, 0x7f], // H
    [0x00, 0x41, 0x7f, 0x41, 0x00], // I
    [0x20, 0x40, 0x41, 0x3f, 0x01], // J
    [0x7f, 0x08, 0x14, 0x22, 0x41], // K
    [0x7f, 0x40, 0x40, 0x40, 0x40], // L
    [0x7f, 0x02, 0x0c, 0x02, 0x7f], // M
    [0x7f, 0x04, 0x08, 0x10, 0x7f], // N
    [0x3e, 0x41, 0x41, 0x41, 0x3e], // O
    [0x7f, 0x09, 0x09, 0x09, 0x06], // P
    [0x3e, 0x41, 0x51, 0x21, 0x5e], // Q
    [0x7f, 0x09, 0x19, 0x29, 0x46], // R
    [0x46, 0x49, 0x49, 0x49, 0x31], // S
    [0x01, 0x01, 0x7f, 0x01, 0x01], // T
    [0x3f, 0x40, 0x40, 0x40, 0x3f], // U
    [0x1f, 0x20, 0x40, 0x20, 0x1f], // V
    [0x3f, 0x40, 0x38, 0x40, 0x3f], // W
    [0x63, 0x14, 0x08, 0x14, 0x63], // X
    [0x07, 0x08, 0x70, 0x08, 0x07], // Y
    [0x61, 0x51, 0x49, 0x45, 0x43], // Z
    [0x00, 0x7f, 0x41, 0x41, 0x00], // [
    [0x02, 0x04, 0x08, 0x10, 0x20], // backslash
    [0x00, 0x41, 0x41, 0x7f, 0x00], // ]
    [0x04, 0x02, 0x01, 0x02, 0x04], // ^
    [0x40, 0x40, 0x40, 0x40, 0x40], // _
    [0x00, 0x01, 0x02, 0x04, 0x00], // `
    [0x20, 0x54, 0x54, 0x54, 0x78], // a
    [0x7f, 0x48, 0x44, 0x44, 0x38], // b
    [0x38, 0x44, 0x44, 0x44, 0x20], // c
    [0x38, 0x44, 0x44, 0x48, 0x7f], // d
    [0x38, 0x54, 0x54, 0x54, 0x18], // e
    [0x08, 0x7e, 0x09, 0x01, 0x02], // f
    [0x0c, 0x52, 0x52, 0x52, 0x3e], // g
    [0x7f, 0x08, 0x04, 0x04, 0x78], // h
    [0x00, 0x44, 0x7d, 0x40, 0x00], // i
    [0x20, 0x40, 0x44, 0x3d, 0x00], // j
    [0x7f, 0x10, 0x28, 0x44, 0x00], // k
    [0x00, 0x41, 0x7f, 0x40, 0x00], // l
    [0x7c, 0x04, 0x18, 0x04, 0x78], // m
    [0x7c, 0x08, 0x04, 0x04, 0x78], // n
    [0x38, 0x44, 0x44, 0x44, 0x38], // o
    [0x7c, 0x14, 0x14, 0x14, 0x08], // p
    [0x08, 0x14, 0x14, 0x18, 0x7c], // q
    [0x7c, 0x08, 0x04, 0x04, 0x08], // r
    [0x48, 0x54, 0x54, 0x54, 0x20], // s
    [0x04, 0x3f, 0x44, 0x40, 0x20], // t
    [0x3c, 0x40, 0x40, 0x20, 0x7c], // u
    [0x1c, 0x20, 0x40, 0x20, 0x1c], // v
    [0x3c, 0x40, 0x30, 0x40, 0x3c], // w
    [0x44, 0x28, 0x10, 0x28, 0x44], // x
    [0x0c, 0x50, 0x50, 0x50, 0x3c], // y
    [0x44, 0x64, 0x54, 0x4c, 0x44], // z
    [0x00, 0x08, 0x36, 0x41, 0x00], // {
    [0x00, 0x00, 0x7f, 0x00, 0x00], // |
    [0x00, 0x41, 0x36, 0x08, 0x00], // }
    [0x08, 0x04, 0x08, 0x10, 0x08], // ~
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn window_shapes_mask_and_input() {
        use crate::protocol::Rectangle;
        let mut sh = WindowShapes::default();
        assert!(!sh.masks_drawing());
        sh.set(
            super::super::ShapeKind::Bounding,
            Some(&[Rectangle::new(-1, -1, 3, 3)]),
        );
        sh.set(
            super::super::ShapeKind::Clip,
            Some(&[Rectangle::new(0, 0, 1, 1)]),
        );
        sh.set(super::super::ShapeKind::Input, Some(&[]));
        assert!(sh.masks_drawing());
        assert!(!sh.accepts_input(0, 0));
        sh.set(super::super::ShapeKind::Input, None);
        assert!(sh.accepts_input(1, 1) && !sh.accepts_input(2, 2));
        assert_eq!(sh.visible_row(0, -1, 2), vec![false, true, false]);
        // A 2x2 child with a 1-pixel border at (1, 1) in a 5x5 buffer:
        // interior origin (2, 2). Bounding covers the border's top-left
        // corner block (-1..2), clip only the interior's first pixel.
        let saved = vec![7u32; 25];
        let mut out = vec![1u32; 25];
        mask_composited_child(
            &mut out,
            5,
            (0, 0, 5, 5),
            &saved,
            (2, 2, 2, 2),
            &sh,
            |_, _| 9,
        );
        let rows: Vec<&[u32]> = out.chunks(5).collect();
        assert_eq!(rows[0], &[7, 7, 7, 7, 7]);
        assert_eq!(rows[1], &[7, 1, 1, 1, 7]);
        assert_eq!(rows[2], &[7, 1, 1, 9, 7]);
        assert_eq!(rows[3], &[7, 1, 9, 9, 7]);
        assert_eq!(rows[4], &[7, 7, 7, 7, 7]);
    }

    const RED: u32 = 0xff0000;
    const WHITE: u32 = 0xffffff;

    #[test]
    fn frame_surrounds_interior_and_is_clipped() {
        // 8x6 buffer, frame (1,1) 6x4 with a 1-pixel border
        let mut buf = vec![0u32; 8 * 6];
        draw_frame(&mut buf, 8, (0, 0, 8, 6), (1, 1, 6, 4), 1, 7);
        let at = |b: &[u32], x: usize, y: usize| b[y * 8 + x];
        assert_eq!(at(&buf, 1, 1), 7);
        assert_eq!(at(&buf, 6, 4), 7);
        assert_eq!(at(&buf, 3, 1), 7);
        assert_eq!(at(&buf, 1, 3), 7);
        assert_eq!(at(&buf, 2, 2), 0, "interior untouched");
        assert_eq!(at(&buf, 5, 3), 0);
        assert_eq!(at(&buf, 0, 0), 0, "outside untouched");
        assert_eq!(at(&buf, 7, 5), 0);
        assert_eq!(buf.iter().filter(|&&p| p == 7).count(), 6 * 4 - 4 * 2);
        // Clip to the left half; frames partly outside the buffer are safe
        let mut buf = vec![0u32; 8 * 6];
        draw_frame(&mut buf, 8, (0, 0, 4, 6), (-2, -2, 20, 20), 3, 9);
        assert_eq!(at(&buf, 0, 5), 9);
        assert_eq!(at(&buf, 3, 0), 9);
        assert_eq!(at(&buf, 3, 5), 0, "interior");
        assert_eq!(at(&buf, 4, 0), 0, "clipped");
    }

    #[test]
    fn tiled_frame_uses_interior_origin() {
        // 2x1 tile: 1 at even x, 2 at odd x (relative to the interior)
        let mut tile = Canvas::new(2, 1, 24);
        tile.fill_rect(0, 0, 1, 1, GCFunction::Copy, 0xff00_0001);
        tile.fill_rect(1, 0, 1, 1, GCFunction::Copy, 2);
        let mut buf = vec![0u32; 8 * 6];
        // Outer (1,1) 6x4, border 1: interior origin (2,2)
        draw_frame_tiled(&mut buf, 8, (0, 0, 8, 6), (1, 1, 6, 4), 1, &tile);
        let at = |x: usize, y: usize| buf[y * 8 + x];
        assert_eq!(at(2, 1), 1, "interior origin column");
        assert_eq!(at(3, 1), 2);
        assert_eq!(at(1, 1), 2, "left of the origin wraps around");
        assert_eq!(at(6, 4), 1);
        assert_eq!(at(3, 3), 0, "interior untouched");
        assert_eq!(at(0, 0), 0, "outside untouched");
        // Clipped like draw_frame
        let mut buf = vec![0u32; 8 * 6];
        draw_frame_tiled(&mut buf, 8, (0, 0, 2, 6), (1, 1, 6, 4), 1, &tile);
        assert_eq!(buf.iter().filter(|&&p| p != 0).count(), 4);
    }

    fn count(c: &Canvas, pixel: u32) -> usize {
        let mut n = 0;
        for y in 0..c.height() {
            for x in 0..c.width() {
                if c.get_pixel(x, y) == Some(pixel) {
                    n += 1;
                }
            }
        }
        n
    }

    #[test]
    fn raster_functions() {
        assert_eq!(apply_function(GCFunction::Copy, 5, 3), 5);
        assert_eq!(apply_function(GCFunction::Xor, 5, 3), 6);
        assert_eq!(apply_function(GCFunction::And, 5, 3), 1);
        assert_eq!(apply_function(GCFunction::Or, 5, 3), 7);
        assert_eq!(apply_function(GCFunction::NoOp, 5, 3), 3);
        assert_eq!(apply_function(GCFunction::Clear, 5, 3), 0);
        assert_eq!(apply_function(GCFunction::Invert, 0, 0) & 0xff, 0xff);
    }

    #[test]
    fn fill_rect_is_exact_and_clipped() {
        let mut c = Canvas::filled(20, 20, 24, WHITE);
        c.fill_rect(2, 3, 4, 5, GCFunction::Copy, RED);
        assert_eq!(count(&c, RED), 20);
        assert_eq!(c.get_pixel(2, 3), Some(RED));
        assert_eq!(c.get_pixel(5, 7), Some(RED));
        assert_eq!(c.get_pixel(6, 7), Some(WHITE));
        assert_eq!(c.get_pixel(5, 8), Some(WHITE));
        // Clipping
        c.fill_rect(-5, -5, 10, 10, GCFunction::Copy, 0x00ff00);
        assert_eq!(count(&c, 0x00ff00), 25);
    }

    #[test]
    fn xor_overlapping_shape_paints_once() {
        let mut c = Canvas::filled(20, 20, 24, 0);
        let mut s = c.span_buf();
        s.rect(0, 0, 10, 10);
        s.rect(5, 5, 10, 10);
        c.paint(&mut s, GCFunction::Xor, WHITE);
        // Union area = 100 + 100 - 25
        assert_eq!(count(&c, WHITE), 175);
    }

    #[test]
    fn thin_line_endpoints() {
        let mut s = SpanBuf::new(100, 100);
        s.thin_line(0, 0, 9, 0, false);
        assert_eq!(s.pixel_count(), 10);
        let mut s = SpanBuf::new(100, 100);
        s.thin_line(0, 0, 9, 9, true);
        assert_eq!(s.pixel_count(), 9);
        let mut s = SpanBuf::new(100, 100);
        s.thin_line(5, 9, 5, 0, false);
        assert_eq!(s.pixel_count(), 10);
    }

    #[test]
    fn wide_horizontal_line_is_centered() {
        let mut c = Canvas::filled(40, 40, 24, WHITE);
        let mut s = c.span_buf();
        s.polyline(&[(10, 10), (20, 10)], 3, CapStyle::Butt, JoinStyle::Miter);
        c.paint(&mut s, GCFunction::Copy, RED);
        // Rows 9, 10, 11; columns 10..20 (butt cap, 10 pixels long)
        assert_eq!(count(&c, RED), 30);
        for y in 9..=11 {
            assert_eq!(c.get_pixel(10, y), Some(RED));
            assert_eq!(c.get_pixel(19, y), Some(RED));
        }
        assert_eq!(c.get_pixel(15, 8), Some(WHITE));
        assert_eq!(c.get_pixel(15, 12), Some(WHITE));
    }

    #[test]
    fn projecting_cap_extends_line() {
        let mut s = SpanBuf::new(40, 40);
        s.polyline(
            &[(10, 10), (20, 10)],
            4,
            CapStyle::Projecting,
            JoinStyle::Miter,
        );
        // 10 + 2*2 = 14 long, 4 wide
        assert_eq!(s.pixel_count(), 56);
    }

    #[test]
    fn polygon_square_fill_rule() {
        let mut s = SpanBuf::new(50, 50);
        let sq = vec![(0.0, 0.0), (4.0, 0.0), (4.0, 4.0), (0.0, 4.0)];
        s.polygon(&[sq], false);
        assert_eq!(s.pixel_count(), 16);
    }

    #[test]
    fn polygon_even_odd_vs_winding() {
        // Two overlapping squares with the same orientation
        let a = vec![(0.0, 0.0), (10.0, 0.0), (10.0, 10.0), (0.0, 10.0)];
        let b = vec![(5.0, 5.0), (15.0, 5.0), (15.0, 15.0), (5.0, 15.0)];
        let mut eo = SpanBuf::new(50, 50);
        eo.polygon(&[a.clone(), b.clone()], false);
        assert_eq!(eo.pixel_count(), 150);
        let mut nz = SpanBuf::new(50, 50);
        nz.polygon(&[a, b], true);
        assert_eq!(nz.pixel_count(), 175);
    }

    #[test]
    fn rect_outline_thin_and_wide() {
        let mut s = SpanBuf::new(50, 50);
        s.rect_outline(1, 1, 9, 9, 0);
        // 10x10 outline perimeter
        assert_eq!(s.pixel_count(), 36);
        let mut s = SpanBuf::new(50, 50);
        s.rect_outline(10, 10, 10, 10, 2);
        // outer 12x12 minus inner 8x8
        assert_eq!(s.pixel_count(), 144 - 64);
    }

    #[test]
    fn filled_circle_area() {
        let mut s = SpanBuf::new(200, 200);
        let arc = Arc {
            x: 0,
            y: 0,
            width: 100,
            height: 100,
            angle1: 0,
            angle2: 360 * 64,
        };
        s.arc_fill(&arc);
        let area = s.pixel_count() as f64;
        let expected = std::f64::consts::PI * 50.0 * 50.0;
        assert!((area - expected).abs() / expected < 0.01, "area {}", area);
        // Bounding box respected
        s.normalize();
        assert!(s
            .spans()
            .iter()
            .all(|&(y, x0, x1)| y < 100 && x0 >= 0 && x1 <= 100));
    }

    #[test]
    fn pie_slice_quarter() {
        let mut s = SpanBuf::new(200, 200);
        let arc = Arc {
            x: 0,
            y: 0,
            width: 100,
            height: 100,
            angle1: 0,
            angle2: 90 * 64,
        };
        s.arc_fill(&arc);
        let area = s.pixel_count() as f64;
        let expected = std::f64::consts::PI * 2500.0 / 4.0;
        assert!((area - expected).abs() / expected < 0.03, "area {}", area);
        // First quadrant is the upper right (y down)
        s.normalize();
        assert!(s.spans().iter().all(|&(y, x0, _)| y < 50 && x0 >= 50));
    }

    #[test]
    fn arc_outline_touches_bounding_box() {
        let mut s = SpanBuf::new(100, 100);
        let arc = Arc {
            x: 10,
            y: 10,
            width: 20,
            height: 20,
            angle1: 0,
            angle2: 360 * 64,
        };
        s.arc_outline(&arc, 0, CapStyle::Butt);
        s.normalize();
        let xs: Vec<i32> = s.spans().iter().map(|s| s.1).collect();
        let xe: Vec<i32> = s.spans().iter().map(|s| s.2).collect();
        assert_eq!(*xs.iter().min().unwrap(), 10);
        assert_eq!(*xe.iter().max().unwrap(), 31);
        let ys: Vec<i32> = s.spans().iter().map(|s| s.0).collect();
        assert_eq!(*ys.iter().min().unwrap(), 10);
        assert_eq!(*ys.iter().max().unwrap(), 30);
    }

    #[test]
    fn copy_within_overlapping() {
        let mut c = Canvas::filled(10, 1, 24, 0);
        for x in 0..10 {
            c.fill_rect(x, 0, 1, 1, GCFunction::Copy, x as u32);
        }
        c.copy_within(0, 0, 5, 1, 2, 0, GCFunction::Copy);
        let row: Vec<u32> = (0..10).map(|x| c.get_pixel(x, 0).unwrap()).collect();
        assert_eq!(row, vec![0, 1, 0, 1, 2, 3, 4, 7, 8, 9]);
    }

    #[test]
    fn copy_from_clips_source() {
        let src = Canvas::filled(4, 4, 24, RED);
        let mut dst = Canvas::filled(10, 10, 24, WHITE);
        dst.copy_from(&src, -2, -2, 8, 8, 0, 0, GCFunction::Copy);
        // Only the 4x4 source area lands at (2,2)
        assert_eq!(count(&dst, RED), 16);
        assert_eq!(dst.get_pixel(2, 2), Some(RED));
        assert_eq!(dst.get_pixel(1, 1), Some(WHITE));
    }

    #[test]
    fn bitmap_lsb_first() {
        let mut c = Canvas::filled(8, 2, 24, WHITE);
        // Row stride padded to 32 bits = 4 bytes
        let data = [0b0000_0101, 0, 0, 0, 0b1000_0000, 0, 0, 0];
        c.put_bitmap(0, 0, 8, 2, &data, 32, RED, None, GCFunction::Copy);
        assert_eq!(c.get_pixel(0, 0), Some(RED));
        assert_eq!(c.get_pixel(1, 0), Some(WHITE));
        assert_eq!(c.get_pixel(2, 0), Some(RED));
        assert_eq!(c.get_pixel(7, 1), Some(RED));
        assert_eq!(count(&c, RED), 3);
    }

    #[test]
    fn resize_preserves_content() {
        let mut c = Canvas::filled(4, 4, 24, RED);
        c = c.resized(6, 2, Some(WHITE));
        assert_eq!(c.width(), 6);
        assert_eq!(c.get_pixel(3, 1), Some(RED));
        assert_eq!(c.get_pixel(4, 1), Some(WHITE));
    }

    #[test]
    fn unpainted_tracking() {
        let mut c = Canvas::new(4, 4, 24);
        assert!(!c.is_painted(0, 0));
        c.fill_rect(0, 0, 1, 1, GCFunction::Copy, 0);
        assert!(c.is_painted(0, 0));
        assert_eq!(c.get_pixel(0, 0), Some(0));
    }

    #[test]
    fn text_draws_above_baseline() {
        let mut s = SpanBuf::new(100, 100);
        s.text(10, 20, "Hi");
        s.normalize();
        assert!(!s.spans().is_empty());
        assert!(s
            .spans()
            .iter()
            .all(|&(y, x0, x1)| (13..20).contains(&y) && x0 >= 10 && x1 <= 10 + 2 * FONT_ADVANCE));
    }

    #[test]
    fn builtin_metrics_match_glyphs() {
        let m = builtin_font_metrics();
        assert_eq!(m.range_len(), 256);
        assert_eq!((m.font_ascent, m.font_descent), (FONT_ASCENT, FONT_DESCENT));
        // Every character advances FONT_ADVANCE, as SpanBuf::text draws
        assert_eq!(m.text_width(&[0x48, 0x69, 0x20, 0x1f5]), 4 * FONT_ADVANCE);
        // 'H' is the full 5x7 cell: columns 1..=5, rows baseline-7..=baseline-1
        assert_eq!(m.char_info(0x48), Some(CharInfo::new(1, 6, 8, 7, 0)));
        // The ink extents agree with the rasterized glyph
        let mut s = SpanBuf::new(100, 100);
        s.text(10, 20, "H");
        s.normalize();
        let top = s.spans().iter().map(|&(y, _, _)| y).min().unwrap();
        assert_eq!(20 - top, 7);
        // Space has no ink; codes past 0xff use the '?' default
        assert_eq!(m.char_info(0x20), Some(CharInfo::new(0, 0, 8, 0, 0)));
        assert_eq!(m.char_info(0x263a), m.char_info(0x3f));
    }

    #[test]
    fn depth1_canvas_masks_values() {
        let mut c = Canvas::new(4, 4, 1);
        c.fill_rect(0, 0, 4, 4, GCFunction::Copy, 0xffff_ffff);
        assert_eq!(c.get_pixel(0, 0), Some(1));
        c.fill_rect(0, 0, 2, 2, GCFunction::Xor, 1);
        assert_eq!(c.get_pixel(0, 0), Some(0));
        assert_eq!(c.get_pixel(3, 3), Some(1));
    }

    fn dashed(style: LineStyle, width: u16, dashes: &[u8], offset: u16) -> Pen {
        Pen {
            width,
            style,
            dashes: dashes.to_vec(),
            dash_offset: offset,
            ..Default::default()
        }
    }

    fn covered(s: &mut SpanBuf, x: i32, y: i32) -> bool {
        s.normalize();
        s.spans()
            .iter()
            .any(|&(sy, x0, x1)| sy == y && x >= x0 && x < x1)
    }

    #[test]
    fn thin_on_off_dash() {
        let mut st = Stroke::new(50, 50);
        st.polyline(
            &[(0, 0), (19, 0)],
            &dashed(LineStyle::OnOffDash, 0, &[4, 4], 0),
        );
        assert_eq!(st.on.pixel_count(), 12);
        assert_eq!(st.off.pixel_count(), 8);
        for x in [0, 3, 8, 11, 16, 19] {
            assert!(covered(&mut st.on, x, 0), "x={}", x);
        }
        for x in [4, 7, 12, 15] {
            assert!(covered(&mut st.off, x, 0), "x={}", x);
        }
    }

    #[test]
    fn dash_offset_shifts_pattern() {
        let mut st = Stroke::new(50, 50);
        st.polyline(
            &[(0, 0), (9, 0)],
            &dashed(LineStyle::OnOffDash, 0, &[4, 4], 2),
        );
        // on: 0-1, off: 2-5, on: 6-9
        assert!(covered(&mut st.on, 1, 0));
        assert!(covered(&mut st.off, 2, 0));
        assert!(covered(&mut st.off, 5, 0));
        assert!(covered(&mut st.on, 6, 0));
        assert_eq!(st.on.pixel_count(), 6);
        // Odd dash lists repeat: [3] behaves as [3, 3]
        let mut st = Stroke::new(50, 50);
        st.polyline(
            &[(0, 0), (11, 0)],
            &dashed(LineStyle::OnOffDash, 0, &[3], 0),
        );
        assert_eq!(st.on.pixel_count(), 6);
        assert!(covered(&mut st.off, 3, 0));
    }

    #[test]
    fn dashes_continue_across_vertices() {
        let mut st = Stroke::new(50, 50);
        st.polyline(
            &[(0, 0), (5, 0), (5, 5)],
            &dashed(LineStyle::OnOffDash, 0, &[3, 3], 0),
        );
        // Pixel sequence: (0..=5, 0) then (5, 1..=5); the vertex counts once.
        assert!(covered(&mut st.on, 2, 0));
        assert!(covered(&mut st.off, 3, 0));
        assert!(covered(&mut st.off, 5, 0));
        assert!(covered(&mut st.on, 5, 1));
        assert!(covered(&mut st.on, 5, 3));
        assert!(covered(&mut st.off, 5, 4));
        assert_eq!(st.on.pixel_count() + st.off.pixel_count(), 11);
    }

    #[test]
    fn tile_rect_uses_tile_origin() {
        let mut tile = Canvas::new(2, 2, 24);
        tile.fill_rect(0, 0, 1, 1, GCFunction::Copy, 0x111111);
        tile.fill_rect(1, 0, 1, 1, GCFunction::Copy, 0x222222);
        tile.fill_rect(0, 1, 1, 1, GCFunction::Copy, 0x333333);
        tile.fill_rect(1, 1, 1, 1, GCFunction::Copy, 0x444444);
        let mut c = Canvas::new(5, 5, 24);
        // Origin at (1, 1): (1, 1) is the tile's (0, 0)
        c.tile_rect(1, 0, 10, 3, &tile, (1, 1));
        assert_eq!(c.get_pixel(1, 1), Some(0x111111));
        assert_eq!(c.get_pixel(2, 1), Some(0x222222));
        assert_eq!(c.get_pixel(2, 2), Some(0x444444));
        assert_eq!(c.get_pixel(3, 2), Some(0x333333));
        assert_eq!(c.get_pixel(1, 0), Some(0x333333));
        assert!(c.is_painted(4, 2));
        assert!(!c.is_painted(0, 0));
        assert!(!c.is_painted(1, 3));
    }

    #[test]
    fn double_dash_paints_background() {
        let mut c = Canvas::filled(30, 3, 24, WHITE);
        let mut st = Stroke::new(30, 3);
        st.polyline(
            &[(0, 1), (19, 1)],
            &dashed(LineStyle::DoubleDash, 0, &[5, 5], 0),
        );
        let gc = RasterGc {
            foreground: RED,
            background: 0x0000ff,
            ..Default::default()
        };
        c.paint_stroke(&mut st.clone(), &gc, LineStyle::DoubleDash);
        assert_eq!(count(&c, RED), 10);
        assert_eq!(count(&c, 0x0000ff), 10);
        assert_eq!(c.get_pixel(5, 1), Some(0x0000ff));
        // OnOffDash leaves the gaps untouched
        let mut c = Canvas::filled(30, 3, 24, WHITE);
        c.paint_stroke(&mut st, &gc, LineStyle::OnOffDash);
        assert_eq!(count(&c, RED), 10);
        assert_eq!(c.get_pixel(5, 1), Some(WHITE));
    }

    #[test]
    fn wide_dashes_split_by_length() {
        let mut st = Stroke::new(50, 50);
        st.polyline(
            &[(0, 10), (20, 10)],
            &dashed(LineStyle::OnOffDash, 3, &[5, 5], 0),
        );
        // Dashes [0,5) and [10,15) on; [5,10) and [15,20) off; 3 rows each.
        assert_eq!(st.on.pixel_count(), 30);
        assert_eq!(st.off.pixel_count(), 30);
        assert!(covered(&mut st.on, 4, 9));
        assert!(covered(&mut st.off, 5, 11));
        assert!(covered(&mut st.on, 10, 10));
    }

    #[test]
    fn dashed_rect_and_arc() {
        let pen = dashed(LineStyle::OnOffDash, 0, &[2, 2], 0);
        let mut st = Stroke::new(50, 50);
        st.rect(0, 0, 10, 10, &pen);
        // 40 perimeter pixels, half of them on
        assert_eq!(st.on.pixel_count() + st.off.pixel_count(), 40);
        assert_eq!(st.on.pixel_count(), 20);
        let mut st = Stroke::new(100, 100);
        let arc = Arc {
            x: 10,
            y: 10,
            width: 40,
            height: 40,
            angle1: 0,
            angle2: 360 * 64,
        };
        st.arc(&arc, &pen);
        let (on, off) = (st.on.pixel_count(), st.off.pixel_count());
        assert!(on > 0 && off > 0);
        assert!((on as i32 - off as i32).abs() <= 4, "on {} off {}", on, off);
        let mut st = Stroke::new(100, 100);
        st.arc(&arc, &dashed(LineStyle::OnOffDash, 4, &[6, 6], 0));
        assert!(st.on.pixel_count() > 0 && st.off.pixel_count() > 0);
    }

    #[test]
    fn clip_rectangles_restrict_painting() {
        let mut c = Canvas::filled(20, 20, 24, WHITE);
        let gc = RasterGc {
            foreground: RED,
            clip: Clip::Rects(vec![(0, 0, 5, 5), (10, 10, 2, 2)]),
            ..Default::default()
        };
        let mut s = c.span_buf();
        s.rect(2, 2, 16, 16);
        c.paint_gc(&mut s, &gc, false);
        // (2..5)x(2..5) = 9 plus the 2x2 rect
        assert_eq!(count(&c, RED), 13);
        // Empty list: nothing drawn
        let gc = RasterGc {
            foreground: RED,
            clip: Clip::Rects(vec![]),
            ..Default::default()
        };
        let mut c = Canvas::filled(20, 20, 24, WHITE);
        let mut s = c.span_buf();
        s.rect(0, 0, 20, 20);
        c.paint_gc(&mut s, &gc, false);
        assert_eq!(count(&c, RED), 0);
    }

    #[test]
    fn clip_mask_restricts_painting() {
        let mut mask = Canvas::new(4, 4, 1);
        mask.fill_rect(0, 0, 2, 4, GCFunction::Copy, 1);
        let gc = RasterGc {
            foreground: RED,
            clip: Clip::Mask {
                mask: &mask,
                x: 10,
                y: 10,
            },
            ..Default::default()
        };
        let mut c = Canvas::filled(20, 20, 24, WHITE);
        let mut s = c.span_buf();
        s.rect(0, 0, 20, 20);
        c.paint_gc(&mut s, &gc, false);
        assert_eq!(count(&c, RED), 8);
        assert_eq!(c.get_pixel(10, 10), Some(RED));
        assert_eq!(c.get_pixel(12, 10), Some(WHITE));
        // Region writes (CopyArea / PutImage) are clipped too
        let mut c = Canvas::filled(20, 20, 24, WHITE);
        c.write_region_gc(9, 9, 3, 3, &[RED; 9], &gc);
        assert_eq!(count(&c, RED), 4);
    }

    #[test]
    fn plane_mask_limits_modified_bits() {
        let mut c = Canvas::filled(4, 4, 24, 0x123456);
        let gc = RasterGc {
            foreground: 0xffffff,
            plane_mask: 0x00ff00,
            ..Default::default()
        };
        let mut s = c.span_buf();
        s.point(1, 1);
        c.paint_gc(&mut s, &gc, false);
        assert_eq!(c.get_pixel(1, 1), Some(0x12ff56));
        assert_eq!(c.get_pixel(0, 0), Some(0x123456));
        let gc = RasterGc {
            function: GCFunction::Xor,
            plane_mask: 0x0000ff,
            ..Default::default()
        };
        c.write_region_gc(0, 0, 1, 1, &[0xffffff], &gc);
        assert_eq!(c.get_pixel(0, 0), Some(0x1234a9));
    }

    #[test]
    fn tiled_fill_uses_origin() {
        let mut tile = Canvas::new(2, 2, 24);
        tile.fill_rect(0, 0, 1, 1, GCFunction::Copy, RED);
        tile.fill_rect(1, 0, 1, 1, GCFunction::Copy, 0x00ff00);
        tile.fill_rect(0, 1, 2, 1, GCFunction::Copy, 0x0000ff);
        let gc = RasterGc {
            fill_style: FillStyle::Tiled,
            tile: Some(&tile),
            ts_origin: (1, 0),
            ..Default::default()
        };
        let mut c = Canvas::filled(6, 6, 24, WHITE);
        let mut s = c.span_buf();
        s.rect(0, 0, 6, 6);
        c.paint_gc(&mut s, &gc, false);
        // Origin (1, 0): pixel (1, 0) is tile (0, 0)
        assert_eq!(c.get_pixel(1, 0), Some(RED));
        assert_eq!(c.get_pixel(0, 0), Some(0x00ff00));
        assert_eq!(c.get_pixel(2, 0), Some(0x00ff00));
        assert_eq!(c.get_pixel(3, 1), Some(0x0000ff));
        assert_eq!(count(&c, RED), 9);
    }

    #[test]
    fn stippled_and_opaque_stippled() {
        let mut stipple = Canvas::new(2, 1, 1);
        stipple.fill_rect(0, 0, 1, 1, GCFunction::Copy, 1);
        let mut gc = RasterGc {
            foreground: RED,
            background: 0x0000ff,
            fill_style: FillStyle::Stippled,
            stipple: Some(&stipple),
            ..Default::default()
        };
        let mut c = Canvas::filled(4, 2, 24, WHITE);
        let mut s = c.span_buf();
        s.rect(0, 0, 4, 2);
        c.paint_gc(&mut s.clone(), &gc, false);
        assert_eq!(count(&c, RED), 4);
        assert_eq!(count(&c, WHITE), 4);
        assert_eq!(c.get_pixel(0, 0), Some(RED));
        assert_eq!(c.get_pixel(1, 0), Some(WHITE));
        gc.fill_style = FillStyle::OpaqueStippled;
        let mut c = Canvas::filled(4, 2, 24, WHITE);
        c.paint_gc(&mut s, &gc, false);
        assert_eq!(count(&c, RED), 4);
        assert_eq!(count(&c, 0x0000ff), 4);
    }

    #[test]
    fn chord_vs_pie_slice() {
        let arc = Arc {
            x: 0,
            y: 0,
            width: 100,
            height: 100,
            angle1: 0,
            angle2: 90 * 64,
        };
        let mut pie = SpanBuf::new(200, 200);
        pie.arc_fill_mode(&arc, ArcMode::PieSlice);
        let mut chord = SpanBuf::new(200, 200);
        chord.arc_fill_mode(&arc, ArcMode::Chord);
        let pie_area = pie.pixel_count() as f64;
        let chord_area = chord.pixel_count() as f64;
        let expected = std::f64::consts::PI * 2500.0 / 4.0 - 1250.0;
        assert!(
            (chord_area - expected).abs() / expected < 0.05,
            "chord {}",
            chord_area
        );
        assert!(pie_area > chord_area + 1000.0);
        // The arc center is outside the chord
        assert!(!covered(&mut chord, 51, 49));
        assert!(covered(&mut pie, 51, 49));
    }
}
