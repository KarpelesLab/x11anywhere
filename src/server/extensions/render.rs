//! RENDER extension (version 0.11).
//!
//! All compositing is done in software ([`soft`], [`raster`]) on
//! premultiplied ARGB buffers:
//!
//! - depth-32 and depth-8 pixmaps have a server-side *shadow* image which is
//!   authoritative for RENDER (backends may not keep alpha). Every RENDER
//!   write is mirrored to the backend pixmap with `put_image`, so core
//!   requests (CopyArea, GetImage) see the colours. Core drawing into such a
//!   pixmap updates the shadow (PutImage, CopyArea between shadowed
//!   pixmaps) or invalidates it, in which case it is fetched again from the
//!   backend on next use (see [`observe_core_drawing`]).
//! - windows and pixmaps of other depths are read with the backend's
//!   `get_image` and written back with `put_image`.
//!
//! Glyph sets, gradients and solid fills live entirely server-side.

mod raster;
mod soft;

use super::region::{Rect, Region};
use super::wire::{err, error, pad4, r16, r32, r8, ri16, Buf};
use super::{damage, RENDER_MAJOR};
use crate::backend::{BackendCursor, BackendDrawable, BackendGC, CursorColor, StandardCursor};
use crate::protocol::{Drawable, Window};
use crate::server::Server;
use raster::{fixed, Coverage, Line, Trap};
use soft::{
    Content, Filter, Format, Gradient, GradientShape, Image, Mask, Repeat, Source, Stop, Transform,
};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

/// First RENDER error code (must match `Server::init_extensions`).
pub const RENDER_ERROR_BASE: u8 = 142;
const BAD_PICT_FORMAT: u8 = RENDER_ERROR_BASE;
const BAD_PICTURE: u8 = RENDER_ERROR_BASE + 1;
const BAD_PICT_OP: u8 = RENDER_ERROR_BASE + 2;
const BAD_GLYPH_SET: u8 = RENDER_ERROR_BASE + 3;
const BAD_GLYPH: u8 = RENDER_ERROR_BASE + 4;
const BAD_NAME: u8 = 15;
const BAD_CURSOR: u8 = 6;

/// PictFormat ids announced by QueryPictFormats.
const FORMATS: [(u32, Format); 4] = [
    (1, Format::Argb32),
    (2, Format::Rgb24),
    (3, Format::A8),
    (4, Format::A1),
];

fn format_from_id(id: u32) -> Option<Format> {
    FORMATS.iter().find(|f| f.0 == id).map(|f| f.1)
}

fn format_for_depth(depth: u8) -> Option<Format> {
    FORMATS.iter().find(|f| f.1.depth() == depth).map(|f| f.1)
}

type ReqResult = Result<(), (u8, u32)>;

/// Where a drawable picture's pixels live.
#[derive(Clone, Debug, PartialEq)]
enum Target {
    Window(u32),
    /// Backend pixmap handle (kept alive while pictures use it)
    Pixmap {
        backend: usize,
        width: u16,
        height: u16,
    },
}

#[derive(Clone, Debug)]
enum Kind {
    Drawable {
        target: Target,
        drawable: u32,
        format: Format,
    },
    Solid(u32),
    Gradient(Gradient),
}

#[derive(Clone, Debug)]
struct Picture {
    owner: u32,
    kind: Kind,
    repeat: Repeat,
    alpha_map: u32,
    alpha_origin: (i16, i16),
    clip_origin: (i32, i32),
    /// Clip region relative to `clip_origin` (None: unclipped)
    clip: Option<Region>,
    subwindow_mode: u8,
    /// 0 = Sharp, 1 = Smooth
    poly_edge: u8,
    poly_mode: u8,
    component_alpha: bool,
    transform: Option<Transform>,
    filter: Filter,
}

impl Picture {
    fn new(owner: u32, kind: Kind) -> Self {
        Picture {
            owner,
            kind,
            repeat: Repeat::None,
            alpha_map: 0,
            alpha_origin: (0, 0),
            clip_origin: (0, 0),
            clip: None,
            subwindow_mode: 0,
            poly_edge: 1,
            poly_mode: 0,
            component_alpha: false,
            transform: None,
            filter: Filter::Nearest,
        }
    }

    fn backend_pixmap(&self) -> Option<usize> {
        match &self.kind {
            Kind::Drawable {
                target: Target::Pixmap { backend, .. },
                ..
            } => Some(*backend),
            _ => None,
        }
    }
}

#[derive(Debug)]
struct Glyph {
    width: u16,
    height: u16,
    x: i16,
    y: i16,
    x_off: i16,
    y_off: i16,
    img: Image,
}

#[derive(Debug)]
struct GlyphSet {
    format: Format,
    refs: u32,
    glyphs: HashMap<u32, Arc<Glyph>>,
}

/// ARGB cursor image kept for CreateAnimCursor
#[derive(Debug, Clone)]
struct CursorImage {
    owner: u32,
    img: Image,
    x_hot: u16,
    y_hot: u16,
}

/// Server-side RENDER state.
#[derive(Debug, Default)]
pub struct RenderState {
    pictures: HashMap<u32, Picture>,
    /// GlyphSet id -> (glyph set key, owner)
    glyphset_ids: HashMap<u32, (u32, u32)>,
    glyphsets: HashMap<u32, GlyphSet>,
    next_glyphset_key: u32,
    /// Contents of depth-32 / depth-8 backend pixmaps
    shadows: HashMap<usize, Image>,
    /// Backend pixmaps whose X id was freed but which pictures still use
    orphans: HashSet<usize>,
    cursor_images: HashMap<u32, CursorImage>,
}

impl RenderState {
    fn pixmap_in_use(&self, backend: usize) -> bool {
        self.pictures
            .values()
            .any(|p| p.backend_pixmap() == Some(backend))
    }
}

// ---------------------------------------------------------------------------
// Hooks called by the rest of the server

/// A pixmap's X id is being freed: returns true when the backend pixmap must
/// stay alive because pictures still use it (it is freed with the last one).
pub(crate) fn keep_pixmap(server: &mut Server, backend: usize) -> bool {
    if server.render.pixmap_in_use(backend) {
        server.render.orphans.insert(backend);
        true
    } else {
        server.render.shadows.remove(&backend);
        false
    }
}

/// Release the RENDER resources of a client whose resources are destroyed.
pub(crate) fn client_gone(server: &mut Server, client: u32) {
    let pics: Vec<u32> = server
        .render
        .pictures
        .iter()
        .filter(|(_, p)| p.owner == client)
        .map(|(&id, _)| id)
        .collect();
    for id in pics {
        free_picture(server, id);
    }
    let sets: Vec<u32> = server
        .render
        .glyphset_ids
        .iter()
        .filter(|(_, v)| v.1 == client)
        .map(|(&id, _)| id)
        .collect();
    for id in sets {
        let _ = free_glyphset(server, id);
    }
    server.render.cursor_images.retain(|_, c| c.owner != client);
}

/// Hook for core drawing requests (opcodes 61..=77), called after the request
/// was executed: keeps the shadows of depth-32 / depth-8 pixmaps in sync.
pub(crate) fn observe_core_drawing(server: &mut Server, header: &[u8], data: &[u8]) {
    let opcode = header[0];
    if !(61..=77).contains(&opcode) || opcode == 73 {
        return;
    }
    let dst = if opcode == 62 || opcode == 63 {
        r32(data, 4)
    } else {
        r32(data, 0)
    };
    let Some(&backend) = server.pixmaps.get(&dst) else {
        return;
    };
    let Some(info) = server.pixmap_info.get(&dst).cloned() else {
        return;
    };
    let format = match info.depth {
        32 => Format::Argb32,
        8 => Format::A8,
        _ => return,
    };
    let has_shadow = server.render.shadows.contains_key(&backend);
    match opcode {
        72 if header[1] == 2 => {
            // PutImage ZPixmap: decode the client data into the shadow
            let (w, h) = (r16(data, 8), r16(data, 10));
            let (x, y) = (ri16(data, 12) as i32, ri16(data, 14) as i32);
            let depth = r8(data, 17);
            let whole = x == 0 && y == 0 && w == info.width && h == info.height;
            if !has_shadow && !whole {
                return;
            }
            let Some(pixels) = crate::backend::ximage::decode_image(
                w,
                h,
                depth,
                2,
                data.get(20..).unwrap_or(&[]),
                0,
                0,
            ) else {
                server.render.shadows.remove(&backend);
                return;
            };
            let mut img = Image::new(w as i32, h as i32);
            for (d, p) in img.data.iter_mut().zip(pixels) {
                *d = decode_pixel(format, depth, p);
            }
            let shadow = server
                .render
                .shadows
                .entry(backend)
                .or_insert_with(|| Image::new(info.width as i32, info.height as i32));
            shadow.blit(&img, x, y);
        }
        62 if has_shadow => {
            // CopyArea between shadowed pixmaps of the same depth
            let src = r32(data, 0);
            let src_shadow = server
                .pixmaps
                .get(&src)
                .filter(|_| server.pixmap_info.get(&src).map(|i| i.depth) == Some(info.depth))
                .and_then(|b| server.render.shadows.get(b));
            match src_shadow {
                Some(s) => {
                    let part = s.sub(
                        ri16(data, 12) as i32,
                        ri16(data, 14) as i32,
                        r16(data, 20) as i32,
                        r16(data, 22) as i32,
                    );
                    if let Some(d) = server.render.shadows.get_mut(&backend) {
                        d.blit(&part, ri16(data, 16) as i32, ri16(data, 18) as i32);
                    }
                }
                None => {
                    server.render.shadows.remove(&backend);
                }
            }
        }
        _ => {
            server.render.shadows.remove(&backend);
        }
    }
}

// ---------------------------------------------------------------------------
// Pixel transfer between the backend and software images

/// Convert a raw pixel value read from a drawable of `depth` to the
/// premultiplied representation of `format`.
fn decode_pixel(format: Format, depth: u8, p: u32) -> u32 {
    match format {
        Format::Argb32 if depth == 32 => p,
        Format::Argb32 | Format::Rgb24 => p | 0xff00_0000,
        Format::A8 => (p & 0xff) << 24,
        Format::A1 => {
            if p != 0 {
                0xff00_0000
            } else {
                0
            }
        }
    }
}

fn backend_drawable(server: &Server, target: &Target) -> Option<BackendDrawable> {
    match target {
        Target::Window(w) => server
            .windows
            .get(&Window::new(*w))
            .map(|bw| BackendDrawable::Window(*bw)),
        Target::Pixmap { backend, .. } => Some(BackendDrawable::Pixmap(*backend)),
    }
}

/// Read `area` of a drawable through the backend.
fn backend_read(server: &mut Server, target: &Target, format: Format, area: Rect) -> Option<Image> {
    let drawable = backend_drawable(server, target)?;
    let (w, h) = (area.width(), area.height());
    let mut img = Image::new(w, h);
    if w <= 0 || h <= 0 {
        return Some(img);
    }
    let (depth, _visual, data) = server
        .backend
        .get_image(
            drawable,
            area.x1 as i16,
            area.y1 as i16,
            w as u16,
            h as u16,
            0xffff_ffff,
            2,
        )
        .map_err(|e| log::debug!("RENDER: get_image failed: {}", e))
        .ok()?;
    let pixels = crate::backend::ximage::decode_image(w as u16, h as u16, depth, 2, &data, 0, 0)?;
    for (d, p) in img.data.iter_mut().zip(pixels) {
        *d = decode_pixel(format, depth, p);
    }
    Some(img)
}

/// Contents of a shadowed pixmap, fetched from the backend if needed.
fn shadow(server: &mut Server, backend: usize, format: Format, w: u16, h: u16) -> &mut Image {
    if !server.render.shadows.contains_key(&backend) {
        let target = Target::Pixmap {
            backend,
            width: w,
            height: h,
        };
        let img = backend_read(server, &target, format, Rect::new(0, 0, w as i32, h as i32))
            .unwrap_or_else(|| Image::new(w as i32, h as i32));
        server.render.shadows.insert(backend, img);
    }
    server.render.shadows.get_mut(&backend).unwrap()
}

fn has_shadow(format: Format, target: &Target) -> bool {
    matches!(target, Target::Pixmap { .. }) && matches!(format, Format::Argb32 | Format::A8)
}

/// Read `area` (inside the drawable) of a drawable picture.
fn read_target(server: &mut Server, target: &Target, format: Format, area: Rect) -> Option<Image> {
    if let (
        true,
        Target::Pixmap {
            backend,
            width,
            height,
        },
    ) = (has_shadow(format, target), target)
    {
        let s = shadow(server, *backend, format, *width, *height);
        return Some(s.sub(area.x1, area.y1, area.width(), area.height()));
    }
    backend_read(server, target, format, area)
}

/// Write `img` at (x, y) of a drawable picture.
fn write_target(server: &mut Server, target: &Target, format: Format, x: i32, y: i32, img: &Image) {
    if let (
        true,
        Target::Pixmap {
            backend,
            width,
            height,
        },
    ) = (has_shadow(format, target), target)
    {
        shadow(server, *backend, format, *width, *height).blit(img, x, y);
    }
    let Some(drawable) = backend_drawable(server, target) else {
        return;
    };
    put_pixels(server, drawable, format, x, y, img);
}

/// Encode rows of an image in the ZPixmap layout of `format`'s depth.
fn encode_rows(format: Format, img: &Image, y0: i32, rows: i32) -> (usize, Vec<u8>) {
    let w = img.width as usize;
    let stride = match format {
        Format::Argb32 | Format::Rgb24 => w * 4,
        Format::A8 => pad4(w),
        Format::A1 => pad4(w.div_ceil(8)),
    };
    let mut out = vec![0u8; stride * rows as usize];
    for j in 0..rows as usize {
        let row = &img.data[(y0 as usize + j) * w..(y0 as usize + j + 1) * w];
        let o = &mut out[j * stride..(j + 1) * stride];
        for (i, &p) in row.iter().enumerate() {
            match format {
                Format::Argb32 => o[i * 4..i * 4 + 4].copy_from_slice(&p.to_le_bytes()),
                Format::Rgb24 => {
                    o[i * 4..i * 4 + 4].copy_from_slice(&(p & 0xff_ffff).to_le_bytes())
                }
                Format::A8 => o[i] = (p >> 24) as u8,
                Format::A1 => {
                    if p >> 24 >= 0x80 {
                        o[i / 8] |= 1 << (i % 8);
                    }
                }
            }
        }
    }
    (stride, out)
}

/// put_image an image in strips small enough for a core request.
fn put_pixels(
    server: &mut Server,
    drawable: BackendDrawable,
    format: Format,
    x: i32,
    y: i32,
    img: &Image,
) {
    if img.width <= 0 || img.height <= 0 {
        return;
    }
    let gc = BackendGC::default();
    let stride = encode_rows(format, img, 0, 0).0.max(1);
    let max_rows = ((200_000 / stride) as i32).max(1);
    let mut row = 0;
    while row < img.height {
        let rows = max_rows.min(img.height - row);
        let (_, bytes) = encode_rows(format, img, row, rows);
        if let Err(e) = server.backend.put_image(
            drawable,
            &gc,
            img.width as u16,
            rows as u16,
            x as i16,
            (y + row) as i16,
            format.depth(),
            2,
            &bytes,
        ) {
            log::debug!("RENDER: put_image failed: {}", e);
            return;
        }
        row += rows;
    }
}

/// Size of a drawable picture's drawable (None if it vanished).
fn target_size(server: &Server, target: &Target) -> Option<(i32, i32)> {
    match target {
        Target::Window(w) => server
            .window_info
            .get(&Window::new(*w))
            .map(|i| (i.width as i32, i.height as i32)),
        Target::Pixmap { width, height, .. } => Some((*width as i32, *height as i32)),
    }
}

/// Part of a drawable that can be read and written.
fn target_bounds(server: &Server, target: &Target) -> Option<Rect> {
    match target {
        Target::Window(w) => {
            let (x, y, w, h) = server.drawable_source_rect(Drawable::Window(Window::new(*w)))?;
            Some(Rect::new(x, y, w, h))
        }
        _ => {
            let (w, h) = target_size(server, target)?;
            Some(Rect::new(0, 0, w, h))
        }
    }
}

/// Part of a window that is on the screen (GetImage fails outside it).
fn on_screen(server: &Server, target: &Target) -> Option<Rect> {
    let Target::Window(w) = target else {
        return None;
    };
    let (ax, ay) = super::window_abs_origin(server, *w);
    let si = server.get_screen_info();
    Some(Rect::new(-ax, -ay, si.width as i32, si.height as i32))
}

// ---------------------------------------------------------------------------
// Sources and destinations

/// A source or mask picture with the pixels it needs.
struct Prepared {
    pic: Picture,
    img: Option<Image>,
    format: Format,
    origin: (i32, i32),
    size: (i32, i32),
}

impl Prepared {
    fn solid(p: u32) -> Self {
        Prepared {
            pic: Picture::new(0, Kind::Solid(p)),
            img: None,
            format: Format::Argb32,
            origin: (0, 0),
            size: (0, 0),
        }
    }

    fn source(&self) -> Source<'_> {
        let content = match &self.pic.kind {
            Kind::Solid(p) => Content::Solid(*p),
            Kind::Gradient(g) => Content::Gradient(g),
            Kind::Drawable { .. } => match &self.img {
                Some(img) => Content::Image {
                    img,
                    format: self.format,
                    origin: self.origin,
                    size: self.size,
                },
                None => Content::Solid(0),
            },
        };
        Source {
            content,
            repeat: self.pic.repeat,
            transform: self.pic.transform.as_ref(),
            filter: &self.pic.filter,
        }
    }

    /// Whether the picture is an opaque solid colour.
    fn is_opaque_solid(&self) -> bool {
        matches!(self.pic.kind, Kind::Solid(p) if p >> 24 == 0xff)
    }
}

/// Look up a source picture and read the part of it covering `need`
/// (source coordinates; the whole drawable when transformed or repeating).
fn prepare(server: &mut Server, id: u32, need: Rect) -> Result<Prepared, (u8, u32)> {
    let pic = server
        .render
        .pictures
        .get(&id)
        .cloned()
        .ok_or((BAD_PICTURE, id))?;
    let Kind::Drawable { target, format, .. } = pic.kind.clone() else {
        return Ok(Prepared {
            pic,
            img: None,
            format: Format::Argb32,
            origin: (0, 0),
            size: (0, 0),
        });
    };
    let size = target_size(server, &target).unwrap_or((0, 0));
    let mut area = Rect::new(0, 0, size.0, size.1);
    if let Some(b) = target_bounds(server, &target) {
        area = area.intersect(&b);
    }
    if pic.transform.is_none() && pic.repeat == Repeat::None {
        area = area.intersect(&need);
    }
    let img = if area.is_empty() {
        Image::new(0, 0)
    } else {
        read_target(server, &target, format, area).unwrap_or_else(|| Image::new(0, 0))
    };
    Ok(Prepared {
        pic,
        img: Some(img),
        format,
        origin: (area.x1, area.y1),
        size,
    })
}

/// A destination area read into memory.
struct DstBuf {
    drawable: u32,
    target: Target,
    format: Format,
    area: Rect,
    img: Image,
    clip: Option<Vec<bool>>,
}

/// Open the part `want` (destination coordinates) of a destination picture.
/// `read`: whether existing pixels may survive the operation (otherwise
/// every pixel of `want` is overwritten). Ok(None): nothing to draw.
fn begin_dst(
    server: &mut Server,
    dst: u32,
    want: Rect,
    read: bool,
) -> Result<Option<DstBuf>, (u8, u32)> {
    let pic = server.render.pictures.get(&dst).ok_or((BAD_PICTURE, dst))?;
    let Kind::Drawable {
        target,
        drawable,
        format,
    } = pic.kind.clone()
    else {
        return Err((err::BAD_MATCH, dst));
    };
    let clip = pic
        .clip
        .as_ref()
        .map(|r| r.translated(pic.clip_origin.0, pic.clip_origin.1));
    let Some(bounds) = target_bounds(server, &target) else {
        return Ok(None);
    };
    let mut area = want.intersect(&bounds);
    if let Some(c) = &clip {
        area = area.intersect(&c.extents());
    }
    if area.is_empty() {
        return Ok(None);
    }
    let clip_mask = clip.and_then(|c| {
        let inside = c.intersect(&Region::from_rect(area));
        if inside == Region::from_rect(area) {
            return None;
        }
        Some(inside)
    });
    let read = read || clip_mask.is_some();
    let img = if read {
        match read_target(server, &target, format, area) {
            Some(img) => img,
            None => {
                // Windows partly off-screen cannot be read: retry on-screen
                let Some(screen) = on_screen(server, &target) else {
                    return Ok(None);
                };
                let a2 = area.intersect(&screen);
                if a2.is_empty() || a2 == area {
                    return Ok(None);
                }
                area = a2;
                match read_target(server, &target, format, area) {
                    Some(img) => img,
                    None => return Ok(None),
                }
            }
        }
    } else {
        Image::new(area.width(), area.height())
    };
    let clip = clip_mask.map(|r| {
        let w = area.width();
        let mut v = vec![false; (w * area.height()) as usize];
        for rect in r.intersect(&Region::from_rect(area)).rects() {
            for y in rect.y1..rect.y2 {
                for x in rect.x1..rect.x2 {
                    v[((y - area.y1) * w + (x - area.x1)) as usize] = true;
                }
            }
        }
        v
    });
    Ok(Some(DstBuf {
        drawable,
        target,
        format,
        area,
        img,
        clip,
    }))
}

impl DstBuf {
    /// Composite onto `rect` (destination coordinates); `src_at` / mask
    /// origin are the source / mask coordinates of `rect`'s top-left.
    fn composite(
        &mut self,
        op: u8,
        src: &Source,
        src_at: (i32, i32),
        mask: Option<(&Source, (i32, i32), bool)>,
        rect: Rect,
    ) {
        let r = rect.intersect(&self.area);
        if r.is_empty() {
            return;
        }
        let (dx, dy) = (r.x1 - rect.x1, r.y1 - rect.y1);
        let mask = mask.map(|(s, at, ca)| Mask {
            source: *s,
            origin: (at.0 + dx, at.1 + dy),
            component_alpha: ca,
        });
        soft::composite(
            op,
            src,
            (src_at.0 + dx, src_at.1 + dy),
            mask.as_ref(),
            &mut self.img,
            self.format,
            (
                r.x1 - self.area.x1,
                r.y1 - self.area.y1,
                r.width(),
                r.height(),
            ),
            self.clip.as_deref(),
        );
    }

    /// Write the result back and report damage.
    fn finish(self, server: &mut Server) {
        write_target(
            server,
            &self.target,
            self.format,
            self.area.x1,
            self.area.y1,
            &self.img,
        );
        if let Err(e) = server.backend.flush() {
            log::debug!("RENDER: flush failed: {}", e);
        }
        damage::add_damage(server, self.drawable, &Region::from_rect(self.area));
    }
}

/// Whether an operator ignores the destination when nothing is masked.
fn overwrites(op: u8) -> bool {
    matches!(op, 0 | 1 | 0x10 | 0x11 | 0x20 | 0x21)
}

fn check_op(op: u8) -> ReqResult {
    if soft::valid_op(op) {
        Ok(())
    } else {
        Err((BAD_PICT_OP, op as u32))
    }
}

// ---------------------------------------------------------------------------
// Request handling

/// Handle a RENDER request (`data` excludes the 4-byte request header).
pub fn handle(
    server: &mut Server,
    client: u32,
    minor: u8,
    seq: u16,
    data: &[u8],
    out: &mut Vec<u8>,
) {
    let res = match minor {
        0 => {
            out.extend(encode_query_version(seq));
            Ok(())
        }
        1 => {
            out.extend(encode_query_pict_formats(server, seq));
            Ok(())
        }
        // QueryPictIndexValues: only direct formats exist
        2 => match format_from_id(r32(data, 0)) {
            Some(_) => Err((err::BAD_MATCH, r32(data, 0))),
            None => Err((BAD_PICT_FORMAT, r32(data, 0))),
        },
        4 => create_picture(server, client, data),
        5 => {
            let id = r32(data, 0);
            change_picture(server, id, r32(data, 4), data.get(8..).unwrap_or(&[]))
        }
        6 => set_clip_rectangles(server, data),
        7 => {
            let id = r32(data, 0);
            if server.render.pictures.contains_key(&id) {
                free_picture(server, id);
                Ok(())
            } else {
                Err((BAD_PICTURE, id))
            }
        }
        8 => composite_request(server, data),
        10 => trapezoids(server, data),
        11..=13 => triangles(server, minor, data),
        17 => create_glyphset(server, client, data),
        18 => reference_glyphset(server, client, data),
        19 => free_glyphset(server, r32(data, 0)),
        20 => add_glyphs(server, data),
        22 => free_glyphs(server, data),
        23..=25 => composite_glyphs(server, minor, data),
        26 => fill_rectangles(server, data),
        27 => create_cursor(server, client, data),
        28 => set_transform(server, data),
        29 => {
            out.extend(encode_query_filters(seq));
            Ok(())
        }
        30 => set_filter(server, data),
        31 => create_anim_cursor(server, client, data),
        32 => add_traps(server, data),
        33..=36 => create_source_picture(server, client, minor, data),
        _ => {
            log::debug!("RENDER: unsupported minor opcode {}", minor);
            Err((err::BAD_REQUEST, 0))
        }
    };
    if let Err((code, value)) = res {
        log::debug!(
            "RENDER: request {} failed with error {} (0x{:x})",
            minor,
            code,
            value
        );
        out.extend(error(code, seq, value, minor as u16, RENDER_MAJOR));
    }
}

fn create_picture(server: &mut Server, client: u32, data: &[u8]) -> ReqResult {
    if data.len() < 16 {
        return Err((err::BAD_LENGTH, 0));
    }
    let (id, drawable, format_id) = (r32(data, 0), r32(data, 4), r32(data, 8));
    let format = format_from_id(format_id).ok_or((BAD_PICT_FORMAT, format_id))?;
    let (target, depth) = if let Some(&backend) = server.pixmaps.get(&drawable) {
        let info = server
            .pixmap_info
            .get(&drawable)
            .cloned()
            .ok_or((err::BAD_DRAWABLE, drawable))?;
        (
            Target::Pixmap {
                backend,
                width: info.width,
                height: info.height,
            },
            info.depth,
        )
    } else if server.window_info.contains_key(&Window::new(drawable)) {
        let depth = server
            .drawable_geometry(Drawable::Window(Window::new(drawable)))
            .map(|g| g.2)
            .unwrap_or(24);
        (Target::Window(drawable), depth)
    } else {
        return Err((err::BAD_DRAWABLE, drawable));
    };
    if depth != format.depth() {
        return Err((err::BAD_MATCH, format_id));
    }
    let pic = Picture::new(
        client,
        Kind::Drawable {
            target,
            drawable,
            format,
        },
    );
    server.render.pictures.insert(id, pic);
    let res = change_picture(server, id, r32(data, 12), &data[16..]);
    if res.is_err() {
        server.render.pictures.remove(&id);
    }
    res
}

/// Apply a CreatePicture / ChangePicture value list.
fn change_picture(server: &mut Server, id: u32, mask: u32, values: &[u8]) -> ReqResult {
    if !server.render.pictures.contains_key(&id) {
        return Err((BAD_PICTURE, id));
    }
    let mut pic = server.render.pictures[&id].clone();
    let mut idx = 0usize;
    for bit in 0..13 {
        if mask & (1 << bit) == 0 {
            continue;
        }
        if idx * 4 + 4 > values.len() {
            return Err((err::BAD_LENGTH, 0));
        }
        let v = r32(values, idx * 4);
        idx += 1;
        match bit {
            0 => pic.repeat = Repeat::from_u32(v).ok_or((err::BAD_VALUE, v))?,
            1 => {
                if v != 0 && !server.render.pictures.contains_key(&v) {
                    return Err((BAD_PICTURE, v));
                }
                pic.alpha_map = v;
            }
            2 => pic.alpha_origin.0 = v as i16,
            3 => pic.alpha_origin.1 = v as i16,
            4 => pic.clip_origin.0 = v as i16 as i32,
            5 => pic.clip_origin.1 = v as i16 as i32,
            6 => pic.clip = clip_mask_region(server, v)?,
            7 => {}
            8 => pic.subwindow_mode = v as u8,
            9 => pic.poly_edge = v as u8,
            10 => pic.poly_mode = v as u8,
            11 => {}
            12 => pic.component_alpha = v != 0,
            _ => {}
        }
    }
    server.render.pictures.insert(id, pic);
    Ok(())
}

/// Region of the set pixels of a depth-1 clip-mask pixmap (None for None).
fn clip_mask_region(server: &mut Server, pixmap: u32) -> Result<Option<Region>, (u8, u32)> {
    if pixmap == 0 {
        return Ok(None);
    }
    let backend = *server
        .pixmaps
        .get(&pixmap)
        .ok_or((err::BAD_PIXMAP, pixmap))?;
    let info = server
        .pixmap_info
        .get(&pixmap)
        .cloned()
        .ok_or((err::BAD_PIXMAP, pixmap))?;
    if info.depth != 1 {
        return Err((err::BAD_MATCH, pixmap));
    }
    let target = Target::Pixmap {
        backend,
        width: info.width,
        height: info.height,
    };
    let img = backend_read(
        server,
        &target,
        Format::A1,
        Rect::new(0, 0, info.width as i32, info.height as i32),
    )
    .unwrap_or_default();
    Ok(Some(region_of(&img)))
}

/// Region of the non-transparent pixels of an image.
fn region_of(img: &Image) -> Region {
    let mut rects = Vec::new();
    for y in 0..img.height {
        let mut x = 0;
        while x < img.width {
            if img.get(x, y) >> 24 != 0 {
                let start = x;
                while x < img.width && img.get(x, y) >> 24 != 0 {
                    x += 1;
                }
                rects.push(Rect::new(start, y, x - start, 1));
            } else {
                x += 1;
            }
        }
    }
    Region::from_rects(rects)
}

fn set_clip_rectangles(server: &mut Server, data: &[u8]) -> ReqResult {
    let id = r32(data, 0);
    let pic = server
        .render
        .pictures
        .get_mut(&id)
        .ok_or((BAD_PICTURE, id))?;
    pic.clip_origin = (ri16(data, 4) as i32, ri16(data, 6) as i32);
    let rects = (8..data.len().saturating_sub(7)).step_by(8).map(|o| {
        Rect::new(
            ri16(data, o) as i32,
            ri16(data, o + 2) as i32,
            r16(data, o + 4) as i32,
            r16(data, o + 6) as i32,
        )
    });
    pic.clip = Some(Region::from_rects(rects));
    Ok(())
}

fn free_picture(server: &mut Server, id: u32) {
    let Some(pic) = server.render.pictures.remove(&id) else {
        return;
    };
    if let Some(backend) = pic.backend_pixmap() {
        if server.render.orphans.contains(&backend) && !server.render.pixmap_in_use(backend) {
            server.render.orphans.remove(&backend);
            server.render.shadows.remove(&backend);
            if let Err(e) = server.backend.free_pixmap(backend) {
                log::debug!("RENDER: free_pixmap failed: {}", e);
            }
        }
    }
}

fn set_transform(server: &mut Server, data: &[u8]) -> ReqResult {
    let id = r32(data, 0);
    let pic = server
        .render
        .pictures
        .get_mut(&id)
        .ok_or((BAD_PICTURE, id))?;
    let mut m = [[0.0; 3]; 3];
    for (i, row) in m.iter_mut().enumerate() {
        for (j, v) in row.iter_mut().enumerate() {
            *v = fixed(r32(data, 4 + (i * 3 + j) * 4) as i32);
        }
    }
    let t = Transform { m };
    pic.transform = if t.is_identity() { None } else { Some(t) };
    Ok(())
}

fn set_filter(server: &mut Server, data: &[u8]) -> ReqResult {
    let id = r32(data, 0);
    let n = r16(data, 4) as usize;
    let name = data.get(8..8 + n).ok_or((err::BAD_LENGTH, 0))?;
    let name = String::from_utf8_lossy(name).to_ascii_lowercase();
    let params: Vec<f64> = (pad4(8 + n)..data.len().saturating_sub(3))
        .step_by(4)
        .map(|o| fixed(r32(data, o) as i32))
        .collect();
    let filter = match name.as_str() {
        "nearest" | "fast" => Filter::Nearest,
        "bilinear" | "good" | "best" => Filter::Bilinear,
        "convolution" => {
            if params.len() < 2 {
                return Err((err::BAD_MATCH, id));
            }
            let (w, h) = (params[0] as i32, params[1] as i32);
            if w <= 0 || h <= 0 || params.len() < 2 + (w * h) as usize {
                return Err((err::BAD_MATCH, id));
            }
            Filter::Convolution {
                width: w,
                height: h,
                kernel: params[2..2 + (w * h) as usize].to_vec(),
            }
        }
        _ => return Err((BAD_NAME, id)),
    };
    let pic = server
        .render
        .pictures
        .get_mut(&id)
        .ok_or((BAD_PICTURE, id))?;
    pic.filter = filter;
    Ok(())
}

/// Premultiplied pixel from a RENDER COLOR (already premultiplied).
fn color_pixel(data: &[u8], o: usize) -> u32 {
    let c = |i: usize| (r16(data, o + i * 2) >> 8) as u32;
    soft::pack([c(3), c(0), c(1), c(2)])
}

fn create_source_picture(server: &mut Server, client: u32, minor: u8, data: &[u8]) -> ReqResult {
    let id = r32(data, 0);
    let f = |o: usize| fixed(r32(data, o) as i32);
    let pt = |o: usize| (f(o), f(o + 4));
    let kind = match minor {
        33 => Kind::Solid(color_pixel(data, 4)),
        _ => {
            let (shape, stops_at) = match minor {
                34 => (
                    GradientShape::Linear {
                        p1: pt(4),
                        p2: pt(12),
                    },
                    20,
                ),
                35 => {
                    let (c1, c2) = (pt(4), pt(12));
                    (
                        GradientShape::Radial {
                            c1: (c1.0, c1.1, f(20)),
                            c2: (c2.0, c2.1, f(24)),
                        },
                        28,
                    )
                }
                _ => (
                    GradientShape::Conical {
                        center: pt(4),
                        angle: f(12).to_radians(),
                    },
                    16,
                ),
            };
            let n = r32(data, stops_at) as usize;
            let colors_at = stops_at + 4 + n * 4;
            if data.len() < colors_at + n * 8 {
                return Err((err::BAD_LENGTH, 0));
            }
            let mut stops: Vec<Stop> = (0..n)
                .map(|i| {
                    let c = |k: usize| r16(data, colors_at + i * 8 + k * 2) as f64 / 65535.0;
                    Stop {
                        offset: f(stops_at + 4 + i * 4),
                        color: [c(3), c(0), c(1), c(2)],
                    }
                })
                .collect();
            if stops.windows(2).any(|w| w[1].offset < w[0].offset) {
                return Err((err::BAD_VALUE, 0));
            }
            stops.sort_by(|a, b| a.offset.total_cmp(&b.offset));
            Kind::Gradient(Gradient { shape, stops })
        }
    };
    server
        .render
        .pictures
        .insert(id, Picture::new(client, kind));
    Ok(())
}

fn composite_request(server: &mut Server, data: &[u8]) -> ReqResult {
    if data.len() < 32 {
        return Err((err::BAD_LENGTH, 0));
    }
    let op = r8(data, 0);
    check_op(op)?;
    let (src_id, mask_id, dst_id) = (r32(data, 4), r32(data, 8), r32(data, 12));
    let at = |o: usize| (ri16(data, o) as i32, ri16(data, o + 2) as i32);
    let (src_at, mask_at, dst_at) = (at(16), at(20), at(24));
    let (w, h) = (r16(data, 28) as i32, r16(data, 30) as i32);
    let rect = Rect::new(dst_at.0, dst_at.1, w, h);
    let src = prepare(server, src_id, Rect::new(src_at.0, src_at.1, w, h))?;
    let mask = if mask_id != 0 {
        Some(prepare(
            server,
            mask_id,
            Rect::new(mask_at.0, mask_at.1, w, h),
        )?)
    } else {
        None
    };
    let mut op = op;
    if op == soft::OP_OVER && mask.is_none() && src.is_opaque_solid() {
        op = soft::OP_SRC;
    }
    let read = !(overwrites(op) && mask.is_none());
    let Some(mut buf) = begin_dst(server, dst_id, rect, read)? else {
        return Ok(());
    };
    let s = src.source();
    let m = mask.as_ref().map(|m| m.source());
    let ca = mask.as_ref().is_some_and(|m| m.pic.component_alpha);
    buf.composite(op, &s, src_at, m.as_ref().map(|m| (m, mask_at, ca)), rect);
    buf.finish(server);
    Ok(())
}

fn fill_rectangles(server: &mut Server, data: &[u8]) -> ReqResult {
    let op = r8(data, 0);
    check_op(op)?;
    let dst = r32(data, 4);
    let color = color_pixel(data, 8);
    let rects: Vec<Rect> = (16..data.len().saturating_sub(7))
        .step_by(8)
        .map(|o| {
            Rect::new(
                ri16(data, o) as i32,
                ri16(data, o + 2) as i32,
                r16(data, o + 4) as i32,
                r16(data, o + 6) as i32,
            )
        })
        .filter(|r| !r.is_empty())
        .collect();
    if !server.render.pictures.contains_key(&dst) {
        return Err((BAD_PICTURE, dst));
    }
    let Some(b) = raster::union_bounds(rects.iter().map(|r| (r.x1, r.y1, r.x2, r.y2))) else {
        return Ok(());
    };
    let op = if op == soft::OP_OVER && color >> 24 == 0xff {
        soft::OP_SRC
    } else {
        op
    };
    let read = !(overwrites(op) && rects.len() == 1);
    let bounds = Rect {
        x1: b.0,
        y1: b.1,
        x2: b.2,
        y2: b.3,
    };
    let Some(mut buf) = begin_dst(server, dst, bounds, read)? else {
        return Ok(());
    };
    let src = Source::solid(color);
    for r in rects {
        buf.composite(op, &src, (0, 0), None, r);
    }
    buf.finish(server);
    Ok(())
}

/// Composite a list of shapes (as trapezoids) like Trapezoids / Triangles:
/// `shapes` is one list of trapezoids per primitive, (`x_dst`, `y_dst`) the
/// reference point mapped to (`src_x`, `src_y`).
#[allow(clippy::too_many_arguments)]
fn composite_shapes(
    server: &mut Server,
    op: u8,
    src_id: u32,
    dst_id: u32,
    mask_format: u32,
    src_xy: (i32, i32),
    dst_ref: (i32, i32),
    shapes: &[Vec<Trap>],
) -> ReqResult {
    check_op(op)?;
    let mask_fmt = match mask_format {
        0 => None,
        f => Some(format_from_id(f).ok_or((BAD_PICT_FORMAT, f))?),
    };
    let dst_pic = server
        .render
        .pictures
        .get(&dst_id)
        .ok_or((BAD_PICTURE, dst_id))?;
    let antialias = match mask_fmt {
        Some(f) => f != Format::A1,
        None => dst_pic.poly_edge != 0,
    };
    let shape_bounds: Vec<Option<(i32, i32, i32, i32)>> = shapes
        .iter()
        .map(|s| raster::union_bounds(s.iter().filter(|t| t.is_valid()).map(|t| t.bounds())))
        .collect();
    let Some(b) = raster::union_bounds(shape_bounds.iter().flatten().copied()) else {
        if !server.render.pictures.contains_key(&src_id) {
            return Err((BAD_PICTURE, src_id));
        }
        return Ok(());
    };
    let bounds = Rect {
        x1: b.0,
        y1: b.1,
        x2: b.2,
        y2: b.3,
    };
    let src_at = |r: &Rect| (src_xy.0 + r.x1 - dst_ref.0, src_xy.1 + r.y1 - dst_ref.1);
    let src = prepare(
        server,
        src_id,
        Rect::new(
            src_at(&bounds).0,
            src_at(&bounds).1,
            bounds.width(),
            bounds.height(),
        ),
    )?;
    let Some(mut buf) = begin_dst(server, dst_id, bounds, true)? else {
        return Ok(());
    };
    let s = src.source();
    let coverage_image = |cov: &Coverage| {
        let mut img = Image::new(cov.width, cov.height);
        for (d, &c) in img.data.iter_mut().zip(&cov.data) {
            *d = (c as u32) << 24;
        }
        img
    };
    let buf_area = buf.area;
    let mask_area = |r: Rect| r.intersect(&buf_area);
    if mask_fmt.is_some() {
        let area = mask_area(bounds);
        if area.is_empty() {
            return Ok(());
        }
        let mut cov = Coverage::new(area.x1, area.y1, area.width(), area.height());
        for t in shapes.iter().flatten() {
            cov.add_trap(t, antialias);
        }
        let img = coverage_image(&cov);
        let m = Source::image(&img, Format::A8);
        buf.composite(op, &s, src_at(&area), Some((&m, (0, 0), false)), area);
    } else {
        for (shape, sb) in shapes.iter().zip(&shape_bounds) {
            let Some(sb) = sb else { continue };
            let area = mask_area(Rect {
                x1: sb.0,
                y1: sb.1,
                x2: sb.2,
                y2: sb.3,
            });
            if area.is_empty() {
                continue;
            }
            let mut cov = Coverage::new(area.x1, area.y1, area.width(), area.height());
            for t in shape {
                cov.add_trap(t, antialias);
            }
            let img = coverage_image(&cov);
            let m = Source::image(&img, Format::A8);
            buf.composite(op, &s, src_at(&area), Some((&m, (0, 0), false)), area);
        }
    }
    buf.finish(server);
    Ok(())
}

fn parse_trap(data: &[u8], o: usize) -> Trap {
    let f = |i: usize| fixed(r32(data, o + i * 4) as i32);
    Trap {
        top: f(0),
        bottom: f(1),
        left: Line::new(f(2), f(3), f(4), f(5)),
        right: Line::new(f(6), f(7), f(8), f(9)),
    }
}

fn trapezoids(server: &mut Server, data: &[u8]) -> ReqResult {
    if data.len() < 20 {
        return Err((err::BAD_LENGTH, 0));
    }
    let traps: Vec<Vec<Trap>> = (20..data.len().saturating_sub(39))
        .step_by(40)
        .map(|o| vec![parse_trap(data, o)])
        .collect();
    // Reference point: the first trapezoid's left.p1
    let dst_ref = ((r32(data, 28) as i32) >> 16, (r32(data, 32) as i32) >> 16);
    composite_shapes(
        server,
        r8(data, 0),
        r32(data, 4),
        r32(data, 8),
        r32(data, 12),
        (ri16(data, 16) as i32, ri16(data, 18) as i32),
        dst_ref,
        &traps,
    )
}

fn triangles(server: &mut Server, minor: u8, data: &[u8]) -> ReqResult {
    if data.len() < 20 {
        return Err((err::BAD_LENGTH, 0));
    }
    let pts: Vec<(f64, f64)> = (20..data.len().saturating_sub(7))
        .step_by(8)
        .map(|o| (fixed(r32(data, o) as i32), fixed(r32(data, o + 4) as i32)))
        .collect();
    let tris: Vec<[(f64, f64); 3]> = match minor {
        11 => pts.as_chunks::<3>().0.to_vec(),
        12 => pts.windows(3).map(|c| [c[0], c[1], c[2]]).collect(),
        _ => (1..pts.len().saturating_sub(1))
            .map(|i| [pts[0], pts[i], pts[i + 1]])
            .collect(),
    };
    let shapes: Vec<Vec<Trap>> = tris.into_iter().map(raster::triangle_traps).collect();
    let dst_ref = ((r32(data, 20) as i32) >> 16, (r32(data, 24) as i32) >> 16);
    composite_shapes(
        server,
        r8(data, 0),
        r32(data, 4),
        r32(data, 8),
        r32(data, 12),
        (ri16(data, 16) as i32, ri16(data, 18) as i32),
        dst_ref,
        &shapes,
    )
}

fn add_traps(server: &mut Server, data: &[u8]) -> ReqResult {
    let id = r32(data, 0);
    let (xo, yo) = (ri16(data, 4) as f64, ri16(data, 6) as f64);
    let pic = server.render.pictures.get(&id).ok_or((BAD_PICTURE, id))?;
    let antialias = !matches!(
        pic.kind,
        Kind::Drawable {
            format: Format::A1,
            ..
        }
    );
    let traps: Vec<Trap> = (8..data.len().saturating_sub(23))
        .step_by(24)
        .map(|o| {
            let f = |i: usize| fixed(r32(data, o + i * 4) as i32);
            // top span (l, r, y), bottom span (l, r, y)
            let (tl, tr, ty, bl, br, by) = (f(0), f(1), f(2), f(3), f(4), f(5));
            Trap {
                top: ty + yo,
                bottom: by + yo,
                left: Line::new(tl + xo, ty + yo, bl + xo, by + yo),
                right: Line::new(tr + xo, ty + yo, br + xo, by + yo),
            }
        })
        .filter(|t| t.is_valid())
        .collect();
    let Some(b) = raster::union_bounds(traps.iter().map(|t| t.bounds())) else {
        return Ok(());
    };
    let bounds = Rect {
        x1: b.0,
        y1: b.1,
        x2: b.2,
        y2: b.3,
    };
    let Some(mut buf) = begin_dst(server, id, bounds, true)? else {
        return Ok(());
    };
    let area = buf.area;
    let mut cov = Coverage::new(area.x1, area.y1, area.width(), area.height());
    for t in &traps {
        cov.add_trap(t, antialias);
    }
    let mut img = Image::new(cov.width, cov.height);
    for (d, &c) in img.data.iter_mut().zip(&cov.data) {
        *d = (c as u32) << 24;
    }
    let m = Source::image(&img, Format::A8);
    buf.composite(
        soft::OP_ADD,
        &Source::solid(0xffff_ffff),
        (0, 0),
        Some((&m, (0, 0), false)),
        area,
    );
    buf.finish(server);
    Ok(())
}

// ---------------------------------------------------------------------------
// Glyphs

fn create_glyphset(server: &mut Server, client: u32, data: &[u8]) -> ReqResult {
    let (id, fmt) = (r32(data, 0), r32(data, 4));
    let format = format_from_id(fmt).ok_or((BAD_PICT_FORMAT, fmt))?;
    let key = server.render.next_glyphset_key;
    server.render.next_glyphset_key = key.wrapping_add(1);
    server.render.glyphsets.insert(
        key,
        GlyphSet {
            format,
            refs: 1,
            glyphs: HashMap::new(),
        },
    );
    server.render.glyphset_ids.insert(id, (key, client));
    Ok(())
}

fn reference_glyphset(server: &mut Server, client: u32, data: &[u8]) -> ReqResult {
    let (id, existing) = (r32(data, 0), r32(data, 4));
    let (key, _) = *server
        .render
        .glyphset_ids
        .get(&existing)
        .ok_or((BAD_GLYPH_SET, existing))?;
    if let Some(set) = server.render.glyphsets.get_mut(&key) {
        set.refs += 1;
    }
    server.render.glyphset_ids.insert(id, (key, client));
    Ok(())
}

fn free_glyphset(server: &mut Server, id: u32) -> ReqResult {
    let (key, _) = server
        .render
        .glyphset_ids
        .remove(&id)
        .ok_or((BAD_GLYPH_SET, id))?;
    if let Some(set) = server.render.glyphsets.get_mut(&key) {
        set.refs -= 1;
        if set.refs == 0 {
            server.render.glyphsets.remove(&key);
        }
    }
    Ok(())
}

fn glyphset_mut(server: &mut Server, id: u32) -> Result<&mut GlyphSet, (u8, u32)> {
    let (key, _) = *server
        .render
        .glyphset_ids
        .get(&id)
        .ok_or((BAD_GLYPH_SET, id))?;
    server
        .render
        .glyphsets
        .get_mut(&key)
        .ok_or((BAD_GLYPH_SET, id))
}

/// Decode one glyph image of `format`; returns the image and its byte size.
fn decode_glyph(format: Format, w: usize, h: usize, data: &[u8]) -> (Image, usize) {
    let stride = match format {
        Format::A1 => pad4(w.div_ceil(8)),
        Format::A8 => pad4(w),
        Format::Argb32 | Format::Rgb24 => w * 4,
    };
    let mut img = Image::new(w as i32, h as i32);
    for y in 0..h {
        for x in 0..w {
            let row = y * stride;
            let p = match format {
                Format::A1 => {
                    let b = data.get(row + x / 8).copied().unwrap_or(0);
                    if b & (1 << (x % 8)) != 0 {
                        0xff00_0000
                    } else {
                        0
                    }
                }
                Format::A8 => (data.get(row + x).copied().unwrap_or(0) as u32) << 24,
                _ => format.normalize(r32(data, row + x * 4)),
            };
            img.data[y * w + x] = p;
        }
    }
    (img, stride * h)
}

fn add_glyphs(server: &mut Server, data: &[u8]) -> ReqResult {
    let id = r32(data, 0);
    let n = r32(data, 4) as usize;
    let ids_at = 8;
    let infos_at = ids_at + n * 4;
    let mut img_at = infos_at + n * 12;
    if data.len() < img_at {
        return Err((err::BAD_LENGTH, 0));
    }
    let format = glyphset_mut(server, id)?.format;
    let mut glyphs = Vec::with_capacity(n);
    for i in 0..n {
        let gid = r32(data, ids_at + i * 4);
        let o = infos_at + i * 12;
        let (w, h) = (r16(data, o), r16(data, o + 2));
        let (img, size) = decode_glyph(
            format,
            w as usize,
            h as usize,
            data.get(img_at..).unwrap_or(&[]),
        );
        img_at += size;
        glyphs.push((
            gid,
            Arc::new(Glyph {
                width: w,
                height: h,
                x: ri16(data, o + 4),
                y: ri16(data, o + 6),
                x_off: ri16(data, o + 8),
                y_off: ri16(data, o + 10),
                img,
            }),
        ));
    }
    if img_at > pad4(data.len()) {
        return Err((err::BAD_LENGTH, 0));
    }
    let set = glyphset_mut(server, id)?;
    set.glyphs.extend(glyphs);
    Ok(())
}

fn free_glyphs(server: &mut Server, data: &[u8]) -> ReqResult {
    let id = r32(data, 0);
    let set = glyphset_mut(server, id)?;
    let mut missing = None;
    for o in (4..data.len().saturating_sub(3)).step_by(4) {
        let gid = r32(data, o);
        if set.glyphs.remove(&gid).is_none() {
            missing = Some(gid);
        }
    }
    match missing {
        Some(g) => Err((BAD_GLYPH, g)),
        None => Ok(()),
    }
}

/// Placed glyphs and the reference point of a glyph list
type GlyphLayout = (Vec<Placed>, (i32, i32));

/// A glyph placed in destination coordinates (top-left of its image).
struct Placed {
    x: i32,
    y: i32,
    format: Format,
    glyph: Arc<Glyph>,
}

/// Lay out the GLYPHITEMs of a CompositeGlyphs request. Returns the placed
/// glyphs and the reference point (first element's offset).
fn layout_glyphs(
    state: &RenderState,
    glyphset: u32,
    width: usize,
    items: &[u8],
) -> Result<GlyphLayout, (u8, u32)> {
    let lookup = |id: u32| -> Result<&GlyphSet, (u8, u32)> {
        let (key, _) = state.glyphset_ids.get(&id).ok_or((BAD_GLYPH_SET, id))?;
        state.glyphsets.get(key).ok_or((BAD_GLYPH_SET, id))
    };
    let mut set = lookup(glyphset)?;
    let (mut x, mut y) = (0i32, 0i32);
    let mut reference = None;
    let mut out = Vec::new();
    let mut o = 0usize;
    while o + 8 <= items.len() {
        let len = items[o] as usize;
        if len == 255 {
            set = lookup(r32(items, o + 8))?;
            o += 12;
            continue;
        }
        let (dx, dy) = (ri16(items, o + 4) as i32, ri16(items, o + 6) as i32);
        x += dx;
        y += dy;
        reference.get_or_insert((x, y));
        let glyphs_at = o + 8;
        for i in 0..len {
            let p = glyphs_at + i * width;
            let gid = match width {
                1 => r8(items, p) as u32,
                2 => r16(items, p) as u32,
                _ => r32(items, p),
            };
            let Some(g) = set.glyphs.get(&gid) else {
                continue;
            };
            out.push(Placed {
                x: x - g.x as i32,
                y: y - g.y as i32,
                format: set.format,
                glyph: g.clone(),
            });
            x += g.x_off as i32;
            y += g.y_off as i32;
        }
        o = glyphs_at + pad4(len * width);
    }
    Ok((out, reference.unwrap_or((0, 0))))
}

fn composite_glyphs(server: &mut Server, minor: u8, data: &[u8]) -> ReqResult {
    if data.len() < 24 {
        return Err((err::BAD_LENGTH, 0));
    }
    let op = r8(data, 0);
    check_op(op)?;
    let (src_id, dst_id, mask_format, glyphset) =
        (r32(data, 4), r32(data, 8), r32(data, 12), r32(data, 16));
    let src_xy = (ri16(data, 20) as i32, ri16(data, 22) as i32);
    let mask_fmt = match mask_format {
        0 => None,
        f => Some(format_from_id(f).ok_or((BAD_PICT_FORMAT, f))?),
    };
    if !server.render.pictures.contains_key(&dst_id) {
        return Err((BAD_PICTURE, dst_id));
    }
    let width = match minor {
        23 => 1,
        24 => 2,
        _ => 4,
    };
    let (placed, dst_ref) = layout_glyphs(&server.render, glyphset, width, &data[24..])?;
    let rect_of = |p: &Placed| Rect::new(p.x, p.y, p.glyph.width as i32, p.glyph.height as i32);
    let Some(b) = raster::union_bounds(placed.iter().map(|p| {
        let r = rect_of(p);
        (r.x1, r.y1, r.x2, r.y2)
    })) else {
        if !server.render.pictures.contains_key(&src_id) {
            return Err((BAD_PICTURE, src_id));
        }
        return Ok(());
    };
    let extents = Rect {
        x1: b.0,
        y1: b.1,
        x2: b.2,
        y2: b.3,
    };
    let src_at = |r: &Rect| (src_xy.0 + r.x1 - dst_ref.0, src_xy.1 + r.y1 - dst_ref.1);
    let ext_src = src_at(&extents);
    let src = prepare(
        server,
        src_id,
        Rect::new(ext_src.0, ext_src.1, extents.width(), extents.height()),
    )?;
    let Some(mut buf) = begin_dst(server, dst_id, extents, true)? else {
        return Ok(());
    };
    let s = src.source();
    match mask_fmt {
        Some(mf) => {
            // Add every glyph into a temporary mask, then composite once
            let mut mask = Image::new(extents.width(), extents.height());
            for p in &placed {
                let g = Source::image(&p.glyph.img, p.format);
                soft::composite(
                    soft::OP_ADD,
                    &g,
                    (0, 0),
                    None,
                    &mut mask,
                    mf,
                    (
                        p.x - extents.x1,
                        p.y - extents.y1,
                        p.glyph.width as i32,
                        p.glyph.height as i32,
                    ),
                    None,
                );
            }
            let m = Source::image(&mask, mf);
            buf.composite(op, &s, ext_src, Some((&m, (0, 0), mf.has_rgb())), extents);
        }
        None => {
            for p in &placed {
                let r = rect_of(p);
                let g = Source::image(&p.glyph.img, p.format);
                buf.composite(
                    op,
                    &s,
                    src_at(&r),
                    Some((&g, (0, 0), p.format.has_rgb())),
                    r,
                );
            }
        }
    }
    buf.finish(server);
    Ok(())
}

// ---------------------------------------------------------------------------
// Cursors

/// Read the whole contents of a picture as an image.
fn picture_image(server: &mut Server, id: u32) -> Result<Image, (u8, u32)> {
    let pic = server
        .render
        .pictures
        .get(&id)
        .cloned()
        .ok_or((BAD_PICTURE, id))?;
    let Kind::Drawable { target, format, .. } = pic.kind else {
        return Err((err::BAD_MATCH, id));
    };
    let (w, h) = target_size(server, &target).ok_or((BAD_PICTURE, id))?;
    Ok(read_target(server, &target, format, Rect::new(0, 0, w, h))
        .unwrap_or_else(|| Image::new(w, h)))
}

/// Build a backend cursor from an ARGB image. Backends only take two-colour
/// bitmap cursors: the mask is alpha >= 50%, dark pixels use the average
/// dark colour and light pixels the average light colour.
fn backend_argb_cursor(
    server: &mut Server,
    img: &Image,
    x_hot: u16,
    y_hot: u16,
) -> Result<BackendCursor, Box<dyn std::error::Error + Send + Sync>> {
    let (w, h) = (img.width.max(1) as u16, img.height.max(1) as u16);
    let stride = pad4((w as usize).div_ceil(8));
    let mut src_bits = vec![0u8; stride * h as usize];
    let mut mask_bits = vec![0u8; stride * h as usize];
    let mut sums = [[0u64; 4]; 2];
    for y in 0..img.height {
        for x in 0..img.width {
            let c = soft::channels(img.get(x, y));
            if c[0] < 0x80 {
                continue;
            }
            let un = |v: u32| (v * 255 / c[0]).min(255) as u64;
            let (r, g, b) = (un(c[1]), un(c[2]), un(c[3]));
            let dark = (r * 30 + g * 59 + b * 11) / 100 < 128;
            let idx = (y as usize) * stride + x as usize / 8;
            let bit = 1u8 << (x % 8);
            mask_bits[idx] |= bit;
            if dark {
                src_bits[idx] |= bit;
            }
            let s = &mut sums[if dark { 0 } else { 1 }];
            s[0] += r;
            s[1] += g;
            s[2] += b;
            s[3] += 1;
        }
    }
    let avg = |s: [u64; 4], default: CursorColor| {
        if s[3] == 0 {
            return default;
        }
        let c = |v: u64| ((v / s[3]) as u16) * 257;
        CursorColor {
            red: c(s[0]),
            green: c(s[1]),
            blue: c(s[2]),
        }
    };
    let fg = avg(sums[0], CursorColor::BLACK);
    let bg = avg(sums[1], CursorColor::WHITE);
    let src = server.backend.create_pixmap(w, h, 1)?;
    let mask = server.backend.create_pixmap(w, h, 1)?;
    let gc = BackendGC {
        foreground: 1,
        background: 0,
        ..Default::default()
    };
    let result = (|| {
        server.backend.put_image(
            BackendDrawable::Pixmap(src),
            &gc,
            w,
            h,
            0,
            0,
            1,
            0,
            &src_bits,
        )?;
        server.backend.put_image(
            BackendDrawable::Pixmap(mask),
            &gc,
            w,
            h,
            0,
            0,
            1,
            0,
            &mask_bits,
        )?;
        server
            .backend
            .create_pixmap_cursor(src, Some(mask), fg, bg, x_hot, y_hot)
    })();
    let _ = server.backend.free_pixmap(src);
    let _ = server.backend.free_pixmap(mask);
    result
}

fn create_cursor(server: &mut Server, client: u32, data: &[u8]) -> ReqResult {
    let (cid, pid) = (r32(data, 0), r32(data, 4));
    let (x_hot, y_hot) = (r16(data, 8), r16(data, 10));
    let img = picture_image(server, pid)?;
    if x_hot as i32 > img.width || y_hot as i32 > img.height {
        return Err((err::BAD_MATCH, pid));
    }
    let cursor = backend_argb_cursor(server, &img, x_hot, y_hot).map_err(|e| {
        log::warn!("RENDER: CreateCursor failed: {}", e);
        (err::BAD_ALLOC, cid)
    })?;
    server.create_cursor(cid, cursor);
    server.track_cursor(client, cid);
    server.render.cursor_images.insert(
        cid,
        CursorImage {
            owner: client,
            img,
            x_hot,
            y_hot,
        },
    );
    Ok(())
}

fn create_anim_cursor(server: &mut Server, client: u32, data: &[u8]) -> ReqResult {
    let cid = r32(data, 0);
    let first = r32(data, 4);
    if data.len() < 12 {
        return Err((err::BAD_LENGTH, 0));
    }
    // Animation is not supported by the backends: use the first frame
    let cursor = match server.render.cursor_images.get(&first).cloned() {
        Some(c) => {
            let cursor = backend_argb_cursor(server, &c.img, c.x_hot, c.y_hot);
            server
                .render
                .cursor_images
                .insert(cid, CursorImage { owner: client, ..c });
            cursor
        }
        None => {
            if !server.cursors.contains_key(&first) {
                return Err((BAD_CURSOR, first));
            }
            server
                .backend
                .create_standard_cursor(StandardCursor::LeftPtr)
        }
    }
    .map_err(|e| {
        log::warn!("RENDER: CreateAnimCursor failed: {}", e);
        (err::BAD_ALLOC, cid)
    })?;
    server.create_cursor(cid, cursor);
    server.track_cursor(client, cid);
    Ok(())
}

// ---------------------------------------------------------------------------
// Replies

fn encode_query_version(seq: u16) -> Vec<u8> {
    let mut b = Buf::reply(0, seq);
    b.u32(0).u32(11);
    b.finish_reply()
}

fn encode_query_pict_formats(server: &Server, seq: u16) -> Vec<u8> {
    let si = server.get_screen_info();
    let mut formats = Buf::new();
    for (id, f) in FORMATS {
        // PICTFORMINFO: id, type (1 = direct), depth, pad, DIRECTFORMAT, colormap
        formats.u32(id).u8(1).u8(f.depth()).u16(0);
        let (rgb, alpha) = match f {
            Format::Argb32 => (true, (24, 0xff)),
            Format::Rgb24 => (true, (0, 0)),
            Format::A8 => (false, (0, 0xff)),
            Format::A1 => (false, (0, 1)),
        };
        if rgb {
            formats.u16(16).u16(0xff).u16(8).u16(0xff).u16(0).u16(0xff);
        } else {
            formats.zeros(12);
        }
        formats.u16(alpha.0).u16(alpha.1).u32(0);
    }
    // One screen: the root depth carries the root visual, the other
    // supported depths have no visuals.
    let root_format = format_for_depth(si.root_depth).map(|f| f.depth());
    let mut depths: Vec<u8> = vec![si.root_depth];
    depths.extend([32u8, 24, 8, 1].iter().filter(|&&d| d != si.root_depth));
    let mut screen = Buf::new();
    screen.u32(depths.len() as u32).u32(2);
    let mut num_visuals = 0;
    for d in &depths {
        let visual = *d == si.root_depth && root_format.is_some();
        screen.u8(*d).u8(0).u16(visual as u16).u32(0);
        if visual {
            let fmt = FORMATS
                .iter()
                .find(|f| f.1.depth() == *d)
                .map(|f| f.0)
                .unwrap_or(2);
            screen.u32(si.root_visual.get()).u32(fmt);
            num_visuals += 1;
        }
    }
    let mut b = Buf::reply(0, seq);
    b.u32(FORMATS.len() as u32)
        .u32(1)
        .u32(depths.len() as u32)
        .u32(num_visuals)
        .u32(1)
        .pad_to(32);
    b.bytes(&formats.b).bytes(&screen.b);
    // Subpixel order per screen: unknown
    b.u32(0);
    b.finish_reply()
}

fn encode_query_filters(seq: u16) -> Vec<u8> {
    // Filters with the filter they are an alias of (0xffff: none)
    let names: [(&str, u16); 6] = [
        ("nearest", 0xffff),
        ("bilinear", 0xffff),
        ("convolution", 0xffff),
        ("fast", 0),
        ("good", 1),
        ("best", 1),
    ];
    let mut b = Buf::reply(0, seq);
    b.u32(names.len() as u32).u32(names.len() as u32).pad_to(32);
    for (_, alias) in names {
        b.u16(alias);
    }
    b.align4();
    for (name, _) in names {
        b.u8(name.len() as u8).bytes(name.as_bytes());
    }
    b.finish_reply()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn glyph(w: u16, h: u16, x: i16, y: i16, x_off: i16) -> Arc<Glyph> {
        Arc::new(Glyph {
            width: w,
            height: h,
            x,
            y,
            x_off,
            y_off: 0,
            img: Image::new(w as i32, h as i32),
        })
    }

    fn state_with_glyphs() -> RenderState {
        let mut st = RenderState::default();
        let mut glyphs = HashMap::new();
        glyphs.insert(1, glyph(5, 8, 0, 8, 6));
        glyphs.insert(2, glyph(4, 10, -1, 10, 5));
        st.glyphsets.insert(
            0,
            GlyphSet {
                format: Format::A8,
                refs: 1,
                glyphs,
            },
        );
        st.glyphset_ids.insert(0x100, (0, 1));
        st.glyphsets.insert(
            1,
            GlyphSet {
                format: Format::Argb32,
                refs: 1,
                glyphs: [(1, glyph(3, 3, 0, 0, 3))].into_iter().collect(),
            },
        );
        st.glyphset_ids.insert(0x200, (1, 1));
        st
    }

    #[test]
    fn glyph_layout_positions() {
        let st = state_with_glyphs();
        // elt: len=3, dx=10, dy=20, glyphs 1, 2, 1 (8-bit) + pad
        let mut items = vec![3, 0, 0, 0];
        items.extend(10i16.to_le_bytes());
        items.extend(20i16.to_le_bytes());
        items.extend([1, 2, 1, 0]);
        // glyphset switch to 0x200
        items.extend([255, 0, 0, 0, 0, 0, 0, 0]);
        items.extend(0x200u32.to_le_bytes());
        // elt: len=1, dx=2, dy=-1, glyph 1 (from the ARGB set)
        items.extend([1, 0, 0, 0]);
        items.extend(2i16.to_le_bytes());
        items.extend((-1i16).to_le_bytes());
        items.extend([1, 0, 0, 0]);
        let (placed, reference) = layout_glyphs(&st, 0x100, 1, &items).unwrap();
        assert_eq!(reference, (10, 20));
        let pos: Vec<(i32, i32)> = placed.iter().map(|p| (p.x, p.y)).collect();
        // glyph1 at origin (10,20) -> top-left (10, 12); advance 6
        // glyph2 at (16,20) -> (17, 10); advance 5
        // glyph1 at (21,20) -> (21, 12); advance 6 -> pen (27, 20)
        // ARGB glyph at (29, 19) -> (29, 19)
        assert_eq!(pos, vec![(10, 12), (17, 10), (21, 12), (29, 19)]);
        assert_eq!(placed[3].format, Format::Argb32);
        // Unknown glyph set
        assert_eq!(
            layout_glyphs(&st, 0x999, 1, &items).err(),
            Some((BAD_GLYPH_SET, 0x999))
        );
    }

    #[test]
    fn glyph_decoding() {
        // A1, 3x2: rows padded to 4 bytes, LSB first
        let data = [0b101, 0, 0, 0, 0b010, 0, 0, 0];
        let (img, size) = decode_glyph(Format::A1, 3, 2, &data);
        assert_eq!(size, 8);
        assert_eq!(
            img.data,
            vec![0xff00_0000, 0, 0xff00_0000, 0, 0xff00_0000, 0]
        );
        // A8, 2x1 padded to 4
        let (img, size) = decode_glyph(Format::A8, 2, 1, &[0x10, 0x20, 0, 0]);
        assert_eq!(size, 4);
        assert_eq!(img.data, vec![0x1000_0000, 0x2000_0000]);
    }

    #[test]
    fn glyph_composite_through_mask() {
        // Two A8 glyphs added into an a8 mask, then red Over a black dst
        let mut mask = Image::new(4, 1);
        let mut g = Image::new(2, 1);
        g.data = vec![0xff00_0000, 0x8000_0000];
        let gs = Source::image(&g, Format::A8);
        for x in [0, 1] {
            soft::composite(
                soft::OP_ADD,
                &gs,
                (0, 0),
                None,
                &mut mask,
                Format::A8,
                (x, 0, 2, 1),
                None,
            );
        }
        assert_eq!(mask.data, vec![0xff00_0000, 0xff00_0000, 0x8000_0000, 0]);
        let mut dst = Image::new(4, 1);
        dst.data = vec![0xff00_0000; 4];
        let m = Mask {
            source: Source::image(&mask, Format::A8),
            origin: (0, 0),
            component_alpha: false,
        };
        soft::composite(
            soft::OP_OVER,
            &Source::solid(0xffff_0000),
            (0, 0),
            Some(&m),
            &mut dst,
            Format::Rgb24,
            (0, 0, 4, 1),
            None,
        );
        assert_eq!(
            dst.data,
            vec![0xffff_0000, 0xffff_0000, 0xff80_0000, 0xff00_0000]
        );
    }

    #[test]
    fn row_encoding() {
        let mut img = Image::new(3, 1);
        img.data = vec![0xff11_2233, 0x8000_0000, 0];
        let (stride, bytes) = encode_rows(Format::Rgb24, &img, 0, 1);
        assert_eq!(stride, 12);
        assert_eq!(&bytes[0..4], &[0x33, 0x22, 0x11, 0]);
        let (stride, bytes) = encode_rows(Format::A8, &img, 0, 1);
        assert_eq!(stride, 4);
        assert_eq!(bytes, vec![0xff, 0x80, 0, 0]);
        let (_, bytes) = encode_rows(Format::A1, &img, 0, 1);
        assert_eq!(bytes, vec![0b011, 0, 0, 0]);
        assert_eq!(decode_pixel(Format::Rgb24, 24, 0x112233), 0xff11_2233);
        assert_eq!(decode_pixel(Format::A8, 8, 0x80), 0x8000_0000);
    }

    #[test]
    fn replies_are_well_formed() {
        let r = encode_query_filters(7);
        assert_eq!(r32(&r, 4) as usize * 4 + 32, r.len());
        assert_eq!(r32(&r, 8), 6);
        assert_eq!(r16(&r, 32 + 6), 0);
        let v = encode_query_version(1);
        assert_eq!((r32(&v, 8), r32(&v, 12)), (0, 11));
    }
}
