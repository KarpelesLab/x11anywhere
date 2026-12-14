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
use crate::protocol::{Drawable, Window, WindowClass};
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
    /// Whether `id` names a picture or a glyph set
    pub(crate) fn id_in_use(&self, id: u32) -> bool {
        self.pictures.contains_key(&id) || self.glyphset_ids.contains_key(&id)
    }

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
    if !matches!(info.depth, 32 | 8) {
        return;
    }
    let has_shadow = server.render.shadows.contains_key(&backend);
    match opcode {
        72 if header[1] == 2 => {
            // PutImage ZPixmap: decode the client data into the shadow
            let rect = (
                ri16(data, 12) as i32,
                ri16(data, 14) as i32,
                r16(data, 8),
                r16(data, 10),
            );
            shadow_put(
                server,
                dst,
                rect,
                r8(data, 17),
                data.get(20..).unwrap_or(&[]),
            );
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
    // MIT-SHM wrote the pixmap back to its segment before this hook ran,
    // with the shadow as it was before the request: write it again.
    sync_out(server, dst);
}

/// Format of the shadow of a pixmap of `depth` (None: not shadowed).
fn shadow_format(depth: u8) -> Option<Format> {
    match depth {
        32 => Some(Format::Argb32),
        8 => Some(Format::A8),
        _ => None,
    }
}

/// ZPixmap data of `depth` was put at `rect` (x, y, width, height) of a
/// pixmap: decode it into the pixmap's shadow. Without a shadow, one is
/// created only when the whole pixmap is covered.
fn shadow_put(
    server: &mut Server,
    pixmap: u32,
    rect: (i32, i32, u16, u16),
    depth: u8,
    data: &[u8],
) {
    let Some(&backend) = server.pixmaps.get(&pixmap) else {
        return;
    };
    let Some(info) = server.pixmap_info.get(&pixmap).cloned() else {
        return;
    };
    let Some(format) = shadow_format(info.depth) else {
        return;
    };
    let (x, y, w, h) = rect;
    let whole = x == 0 && y == 0 && w == info.width && h == info.height;
    if !server.render.shadows.contains_key(&backend) && !whole {
        return;
    }
    let Some(pixels) = crate::backend::ximage::decode_image(w, h, depth, 2, data, 0, 0) else {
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

/// MIT-SHM hook: ShmPutImage (request `data`) put the sub-image `image`
/// into a drawable. Keeps the shadow of a depth-32 / depth-8 pixmap up to
/// date.
pub(crate) fn shm_put_image(server: &mut Server, data: &[u8], image: &[u8]) {
    let drawable = r32(data, 0);
    let rect = (
        ri16(data, 20) as i32,
        ri16(data, 22) as i32,
        r16(data, 16),
        r16(data, 18),
    );
    let (depth, format) = (r8(data, 24), r8(data, 25));
    if format == 2 {
        shadow_put(server, drawable, rect, depth, image);
    } else if let Some(backend) = server.pixmaps.get(&drawable) {
        // XY formats: read the pixmap back from the backend when needed
        server.render.shadows.remove(backend);
    }
}

/// MIT-SHM hook: the segment contents of a shared pixmap (ZPixmap, whole
/// pixmap) were uploaded to the backend.
pub(crate) fn shm_uploaded(server: &mut Server, pixmap: u32, data: &[u8]) {
    let Some(info) = server.pixmap_info.get(&pixmap).cloned() else {
        return;
    };
    shadow_put(
        server,
        pixmap,
        (0, 0, info.width, info.height),
        info.depth,
        data,
    );
}

/// MIT-SHM hook: a shared pixmap is being written back to its segment;
/// `pixels` (ZPixmap) were read from the backend, which may not keep alpha.
/// Returns the contents of the pixmap's shadow instead when it has one.
pub(crate) fn shm_readback(server: &Server, pixmap: u32, pixels: Vec<u8>) -> Vec<u8> {
    let shadow = server
        .pixmaps
        .get(&pixmap)
        .and_then(|b| server.render.shadows.get(b));
    let format = server
        .pixmap_info
        .get(&pixmap)
        .and_then(|i| shadow_format(i.depth));
    match (shadow, format) {
        (Some(img), Some(format)) => {
            let (_, bytes) = encode_rows(format, img, 0, img.height);
            if bytes.len() == pixels.len() {
                bytes
            } else {
                pixels
            }
        }
        _ => pixels,
    }
}

/// XFIXES SetPictureClipRegion (`data`: picture, x origin, y origin,
/// region): sets a picture's clip from an XFIXES region (None: unclipped).
pub(crate) fn xfixes_set_picture_clip_region(
    server: &mut Server,
    seq: u16,
    data: &[u8],
    out: &mut Vec<u8>,
) {
    const MINOR: u16 = 22;
    if data.len() < 12 {
        return out.extend(error(err::BAD_LENGTH, seq, 0, MINOR, super::XFIXES_MAJOR));
    }
    let (id, region) = (r32(data, 0), r32(data, 8));
    let origin = (ri16(data, 4) as i32, ri16(data, 6) as i32);
    if !server.render.pictures.contains_key(&id) {
        return out.extend(error(BAD_PICTURE, seq, id, MINOR, super::XFIXES_MAJOR));
    }
    let clip = match region {
        0 => None,
        r => match super::xfixes::region(server, r) {
            Some(r) => Some(r.clone()),
            None => {
                return out.extend(error(
                    super::XFIXES_ERROR_BASE,
                    seq,
                    r,
                    MINOR,
                    super::XFIXES_MAJOR,
                ))
            }
        },
    };
    if let Some(pic) = server.render.pictures.get_mut(&id) {
        pic.clip_origin = origin;
        pic.clip = clip;
    }
}

/// XFIXES CreateRegionFromPicture: the client clip of a drawable picture,
/// relative to its clip origin (None: unclipped). BadPicture for unknown
/// and source-only pictures.
pub(crate) fn picture_clip(server: &Server, id: u32) -> Result<Option<Region>, u8> {
    match server.render.pictures.get(&id) {
        Some(pic) if matches!(pic.kind, Kind::Drawable { .. }) => Ok(pic.clip.clone()),
        _ => Err(BAD_PICTURE),
    }
}

/// ARGB image of a cursor made by CreateCursor / CreateAnimCursor (XFIXES
/// GetCursorImage)
pub(crate) fn cursor_argb(server: &Server, cursor: u32) -> Option<super::xfixes::CursorImage> {
    let c = server.render.cursor_images.get(&cursor)?;
    Some(super::xfixes::CursorImage {
        width: c.img.width as u16,
        height: c.img.height as u16,
        xhot: c.x_hot,
        yhot: c.y_hot,
        pixels: c.img.data.clone(),
    })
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
        // (the root window has server-side contents)
        Target::Window(w) => server.window_drawable(Window::new(*w)),
        Target::Pixmap { backend, .. } => Some(BackendDrawable::Pixmap(*backend)),
    }
}

/// Read `area` of a drawable through the backend. `inferiors`: a window
/// is read with its visible inferiors (subwindow-mode IncludeInferiors;
/// the root: the screen), else its own contents.
fn backend_read(
    server: &mut Server,
    target: &Target,
    format: Format,
    area: Rect,
    inferiors: bool,
) -> Option<Image> {
    let (w, h) = (area.width(), area.height());
    let mut img = Image::new(w, h);
    if w <= 0 || h <= 0 {
        return Some(img);
    }
    let image = match target {
        Target::Window(window) if inferiors => server.read_with_inferiors(
            Window::new(*window),
            area.x1 as i16,
            area.y1 as i16,
            w as u16,
            h as u16,
        ),
        _ => {
            // COMPOSITE: redirected windows are read from their backing
            // pixmap
            let redirected = match target {
                Target::Window(w) => super::composite::target(
                    server,
                    *w,
                    crate::backend::region::Area::IncludeInferiors,
                    false,
                ),
                Target::Pixmap { .. } => None,
            };
            let (drawable, ox, oy) = match redirected {
                Some(t) => (BackendDrawable::Pixmap(t.pixmap), t.dx, t.dy),
                None => (backend_drawable(server, target)?, 0, 0),
            };
            server.backend.get_image(
                drawable,
                (area.x1 + ox) as i16,
                (area.y1 + oy) as i16,
                w as u16,
                h as u16,
                0xffff_ffff,
                2,
            )
        }
    };
    let (depth, _visual, data) = image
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
        let img = backend_read(
            server,
            &target,
            format,
            Rect::new(0, 0, w as i32, h as i32),
            false,
        )
        .unwrap_or_else(|| Image::new(w as i32, h as i32));
        server.render.shadows.insert(backend, img);
    }
    server.render.shadows.get_mut(&backend).unwrap()
}

fn has_shadow(format: Format, target: &Target) -> bool {
    matches!(target, Target::Pixmap { .. }) && matches!(format, Format::Argb32 | Format::A8)
}

/// Read `area` (inside the drawable) of a drawable picture (`inferiors`:
/// see `backend_read`).
fn read_target(
    server: &mut Server,
    target: &Target,
    format: Format,
    area: Rect,
    inferiors: bool,
) -> Option<Image> {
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
    backend_read(server, target, format, area, inferiors)
}

/// Write `img` at (x, y) of a drawable picture. `inferiors`: a window is
/// drawn through its inferiors, borders included (subwindow-mode
/// IncludeInferiors), where the backend draws them natively.
fn write_target(
    server: &mut Server,
    target: &Target,
    format: Format,
    (x, y): (i32, i32),
    img: &Image,
    inferiors: bool,
) {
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
    put_pixels(server, drawable, format, x, y, img, inferiors);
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
/// `inferiors`: drawn with subwindow-mode IncludeInferiors (backends
/// sharing a surface between a window and its children, X11 and macOS,
/// then draw over the children and their borders)
fn put_pixels(
    server: &mut Server,
    drawable: BackendDrawable,
    format: Format,
    x: i32,
    y: i32,
    img: &Image,
    inferiors: bool,
) {
    if img.width <= 0 || img.height <= 0 {
        return;
    }
    let mut gc = BackendGC {
        subwindow_mode: inferiors as u8,
        ..Default::default()
    };
    // COMPOSITE: windows of redirected hierarchies are drawn into their
    // backing pixmap, clipped to their visible part
    let (mut drawable, mut x, mut y) = (drawable, x, y);
    let window = match drawable {
        BackendDrawable::Window(bw) => server.backend_to_x11.get(&bw).copied(),
        BackendDrawable::Pixmap(_) => None,
    };
    if let Some(t) = window.and_then(|w| {
        super::composite::target(
            server,
            w.id().get(),
            crate::backend::region::Area::IncludeInferiors,
            true,
        )
    }) {
        if t.clip.is_empty() {
            return;
        }
        gc.clip_rectangles = Some(super::composite::to_rectangles(&t.clip));
        drawable = BackendDrawable::Pixmap(t.pixmap);
        x += t.dx;
        y += t.dy;
    }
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
    let Kind::Drawable {
        target,
        format,
        drawable,
    } = pic.kind.clone()
    else {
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
    let mut img = if area.is_empty() {
        Image::new(0, 0)
    } else {
        sync_in(server, drawable);
        let inferiors = pic.subwindow_mode == 1;
        read_target(server, &target, format, area, inferiors).unwrap_or_else(|| Image::new(0, 0))
    };
    let mut format = format;
    if let Some(am) = alpha_map_of(server, &pic) {
        let (alpha, alpha_at) = read_alpha_map(server, &am, area);
        merge_alpha(
            &mut img,
            format,
            (area.x1, area.y1),
            &alpha,
            am.format,
            alpha_at,
        );
        format = with_alpha(format);
    }
    Ok(Prepared {
        pic,
        img: Some(img),
        format,
        origin: (area.x1, area.y1),
        size,
    })
}

// ---------------------------------------------------------------------------
// Alpha maps, source clips, subwindow mode

/// Upload the segment of an MIT-SHM shared pixmap before RENDER reads it.
fn sync_in(server: &mut Server, drawable: u32) {
    if server.ext.shm.is_shared_pixmap(drawable) {
        super::shm::sync_in(server, drawable);
    }
}

/// Write an MIT-SHM shared pixmap back to its segment after RENDER drew it.
fn sync_out(server: &mut Server, drawable: u32) {
    if server.ext.shm.is_shared_pixmap(drawable) {
        super::shm::sync_out(server, drawable);
    }
}

/// The alpha map of a picture (CPAlphaMap), resolved.
#[derive(Clone, Debug)]
struct AlphaMap {
    drawable: u32,
    target: Target,
    format: Format,
    /// Picture coordinates of the alpha map's (0, 0)
    origin: (i32, i32),
}

fn alpha_map_of(server: &Server, pic: &Picture) -> Option<AlphaMap> {
    if pic.alpha_map == 0 {
        return None;
    }
    let Kind::Drawable {
        target,
        drawable,
        format,
    } = &server.render.pictures.get(&pic.alpha_map)?.kind
    else {
        return None;
    };
    Some(AlphaMap {
        drawable: *drawable,
        target: target.clone(),
        format: *format,
        origin: (pic.alpha_origin.0 as i32, pic.alpha_origin.1 as i32),
    })
}

/// Area of the alpha map covering `area` (picture coordinates), in alpha
/// map coordinates.
fn alpha_map_area(server: &Server, am: &AlphaMap, area: Rect) -> Rect {
    let (w, h) = target_size(server, &am.target).unwrap_or((0, 0));
    Rect::new(
        area.x1 - am.origin.0,
        area.y1 - am.origin.1,
        area.width(),
        area.height(),
    )
    .intersect(&Rect::new(0, 0, w, h))
}

/// Read the part of an alpha map covering `area` (picture coordinates).
/// Returns the pixels and the picture coordinates of their top-left.
fn read_alpha_map(server: &mut Server, am: &AlphaMap, area: Rect) -> (Image, (i32, i32)) {
    let r = alpha_map_area(server, am, area);
    let at = (r.x1 + am.origin.0, r.y1 + am.origin.1);
    if r.is_empty() {
        return (Image::new(0, 0), at);
    }
    sync_in(server, am.drawable);
    let img = read_target(server, &am.target, am.format, r, false)
        .unwrap_or_else(|| Image::new(r.width(), r.height()));
    (img, at)
}

/// Format able to hold the colour of `format` plus an alpha channel.
fn with_alpha(format: Format) -> Format {
    if format.has_rgb() {
        Format::Argb32
    } else {
        Format::A8
    }
}

/// Replace the alpha channel of `img` (pixels of a `format` picture, top-
/// left at picture coordinates `at`) with the alpha of `alpha` (pixels of a
/// `alpha_format` alpha map, top-left at picture coordinates `alpha_at`).
/// Pixels outside the alpha map get alpha 0. Like pixman, the colour
/// channels are kept as they are.
fn merge_alpha(
    img: &mut Image,
    format: Format,
    at: (i32, i32),
    alpha: &Image,
    alpha_format: Format,
    alpha_at: (i32, i32),
) {
    for y in 0..img.height {
        for x in 0..img.width {
            let a = alpha_format.normalize(alpha.get(x + at.0 - alpha_at.0, y + at.1 - alpha_at.1));
            let i = (y * img.width + x) as usize;
            img.data[i] = (format.normalize(img.data[i]) & 0x00ff_ffff) | (a & 0xff00_0000);
        }
    }
}

/// Client clip of a drawable source or mask picture, moved to destination
/// coordinates (destination = picture + `offset`). Like the X.Org server
/// (pixman "source clipping"), pixels whose source or mask position is
/// outside that clip are not drawn.
fn source_clip(server: &Server, id: u32, offset: (i32, i32)) -> Option<Region> {
    let pic = server.render.pictures.get(&id)?;
    if !matches!(pic.kind, Kind::Drawable { .. }) {
        return None;
    }
    let clip = pic.clip.as_ref()?;
    Some(clip.translated(pic.clip_origin.0 + offset.0, pic.clip_origin.1 + offset.1))
}

/// Intersection of optional clip regions (None: unclipped).
fn intersect_clips(a: Option<Region>, b: Option<Region>) -> Option<Region> {
    match (a, b) {
        (Some(a), Some(b)) => Some(a.intersect(&b)),
        (a, None) => a,
        (None, b) => b,
    }
}

/// Mapped InputOutput children of a window with their outer rectangle
/// (border included) in the window's coordinates.
fn mapped_children(server: &Server, window: u32) -> Vec<(u32, Rect)> {
    server
        .get_children(Window::new(window))
        .into_iter()
        .filter_map(|c| {
            let i = server.window_info.get(&c)?;
            if !i.mapped || i.class == WindowClass::InputOnly {
                return None;
            }
            let bw = i.border_width as i32;
            Some((
                c.id().get(),
                Rect::new(
                    i.x as i32,
                    i.y as i32,
                    i.width as i32 + 2 * bw,
                    i.height as i32 + 2 * bw,
                ),
            ))
        })
        .collect()
}

/// Mapped InputOutput descendants of a window with the position of their
/// interior in the window's coordinates and their interior size.
fn mapped_descendants(server: &Server, window: u32) -> Vec<(u32, Rect)> {
    let mut out = Vec::new();
    let mut stack = vec![(window, 0i32, 0i32)];
    while let Some((w, ox, oy)) = stack.pop() {
        for (c, outer) in mapped_children(server, w) {
            let Some(i) = server.window_info.get(&Window::new(c)) else {
                continue;
            };
            let bw = i.border_width as i32;
            let (x, y) = (ox + outer.x1 + bw, oy + outer.y1 + bw);
            out.push((c, Rect::new(x, y, i.width as i32, i.height as i32)));
            if out.len() < 4096 {
                stack.push((c, x, y));
            }
        }
    }
    out
}

/// A destination area read into memory.
struct DstBuf {
    drawable: u32,
    target: Target,
    /// Storage format of the drawable
    format: Format,
    /// Format the compositing runs in (with alpha when there is an alpha map)
    comp: Format,
    area: Rect,
    img: Image,
    clip: Option<Vec<bool>>,
    /// Part of `area` that may be drawn (None: all of it)
    clip_region: Option<Region>,
    alpha_map: Option<AlphaMap>,
    /// IncludeInferiors window picture: drawing also goes to the mapped
    /// descendants
    inferiors: bool,
}

/// Open the part `want` (destination coordinates) of a destination picture.
/// `read`: whether existing pixels may survive the operation (otherwise
/// every pixel of `want` is overwritten). `extra_clip` (destination
/// coordinates) restricts the drawing further (source and mask clips).
/// Ok(None): nothing to draw.
fn begin_dst(
    server: &mut Server,
    dst: u32,
    want: Rect,
    read: bool,
    extra_clip: Option<Region>,
) -> Result<Option<DstBuf>, (u8, u32)> {
    let pic = server
        .render
        .pictures
        .get(&dst)
        .cloned()
        .ok_or((BAD_PICTURE, dst))?;
    let Kind::Drawable {
        target,
        drawable,
        format,
    } = pic.kind.clone()
    else {
        return Err((err::BAD_MATCH, dst));
    };
    let mut clip = pic
        .clip
        .as_ref()
        .map(|r| r.translated(pic.clip_origin.0, pic.clip_origin.1));
    clip = intersect_clips(clip, extra_clip);
    let Some(bounds) = target_bounds(server, &target) else {
        return Ok(None);
    };
    // Subwindow mode: ClipByChildren (0) leaves mapped children alone;
    // IncludeInferiors (1) draws through them.
    let inferiors = matches!(target, Target::Window(_)) && pic.subwindow_mode == 1;
    if let (Target::Window(w), false) = (&target, inferiors) {
        let children = mapped_children(server, *w);
        if !children.is_empty() {
            let kids = Region::from_rects(children.into_iter().map(|c| c.1));
            clip = Some(
                clip.unwrap_or_else(|| Region::from_rect(bounds))
                    .subtract(&kids),
            );
        }
    }
    let mut area = want.intersect(&bounds);
    if let Some(c) = &clip {
        area = area.intersect(&c.extents());
    }
    if area.is_empty() {
        return Ok(None);
    }
    let partial = |c: &Option<Region>, area: Rect| {
        c.as_ref()
            .is_some_and(|c| c.intersect(&Region::from_rect(area)) != Region::from_rect(area))
    };
    let read = read || partial(&clip, area);
    let img = if read {
        sync_in(server, drawable);
        match read_target(server, &target, format, area, inferiors) {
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
                match read_target(server, &target, format, area, inferiors) {
                    Some(img) => img,
                    None => return Ok(None),
                }
            }
        }
    } else {
        Image::new(area.width(), area.height())
    };
    let alpha_map = alpha_map_of(server, &pic);
    let mut img = img;
    let mut comp = format;
    if let Some(am) = &alpha_map {
        if read {
            let (alpha, alpha_at) = read_alpha_map(server, am, area);
            merge_alpha(
                &mut img,
                format,
                (area.x1, area.y1),
                &alpha,
                am.format,
                alpha_at,
            );
        }
        comp = with_alpha(format);
    }
    let clip_region = clip
        .map(|c| c.intersect(&Region::from_rect(area)))
        .filter(|c| *c != Region::from_rect(area));
    let clip = clip_region.as_ref().map(|r| {
        let w = area.width();
        let mut v = vec![false; (w * area.height()) as usize];
        for rect in r.rects() {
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
        comp,
        area,
        img,
        clip,
        clip_region,
        alpha_map,
        inferiors,
    }))
}

/// Rectangles to write back: the clip rectangles when there are few of
/// them, otherwise the whole area (pixels outside the clip hold what was
/// read, so rewriting them is harmless).
fn write_rects(area: Rect, clip: Option<&Region>) -> Vec<Rect> {
    match clip {
        Some(c) if c.rects().len() <= 32 => c.rects().to_vec(),
        _ => vec![area],
    }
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
            self.comp,
            (
                r.x1 - self.area.x1,
                r.y1 - self.area.y1,
                r.width(),
                r.height(),
            ),
            self.clip.as_deref(),
        );
    }

    /// Part of the buffer covering `r` (destination coordinates).
    fn part(&self, r: Rect) -> Image {
        self.img.sub(
            r.x1 - self.area.x1,
            r.y1 - self.area.y1,
            r.width(),
            r.height(),
        )
    }

    /// Write the result back and report damage.
    fn finish(self, server: &mut Server) {
        let rects = write_rects(self.area, self.clip_region.as_ref());
        if rects.len() == 1 && rects[0] == self.area {
            write_target(
                server,
                &self.target,
                self.format,
                (self.area.x1, self.area.y1),
                &self.img,
                self.inferiors,
            );
        } else {
            for r in &rects {
                write_target(
                    server,
                    &self.target,
                    self.format,
                    (r.x1, r.y1),
                    &self.part(*r),
                    self.inferiors,
                );
            }
        }
        let drawn = self
            .clip_region
            .clone()
            .unwrap_or_else(|| Region::from_rect(self.area));
        // Alpha map: receives the result too (only its alpha matters for
        // an a8 map)
        if let Some(am) = &self.alpha_map {
            let mut damaged = Vec::new();
            for r in &rects {
                let ar = alpha_map_area(server, am, *r);
                if ar.is_empty() {
                    continue;
                }
                let mut part = self.part(Rect::new(
                    ar.x1 + am.origin.0,
                    ar.y1 + am.origin.1,
                    ar.width(),
                    ar.height(),
                ));
                for p in part.data.iter_mut() {
                    *p = am.format.normalize(*p);
                }
                write_target(server, &am.target, am.format, (ar.x1, ar.y1), &part, false);
                damaged.push(ar);
            }
            let alpha_drawn = drawn
                .translated(-am.origin.0, -am.origin.1)
                .intersect(&Region::from_rects(damaged));
            damage::add_damage(server, am.drawable, &alpha_drawn);
            sync_out(server, am.drawable);
        }
        // IncludeInferiors: draw into the mapped descendants as well
        if let (true, Target::Window(w)) = (self.inferiors, &self.target) {
            for (child, r) in mapped_descendants(server, *w) {
                // Windows hidden by a manual COMPOSITE redirection are not
                // on the screen: drawing does not go through them
                if super::composite::hidden(server, Window::new(child)) {
                    continue;
                }
                let depth = server
                    .drawable_geometry(Drawable::Window(Window::new(child)))
                    .map(|g| g.2);
                let Some(&bw) = server.windows.get(&Window::new(child)) else {
                    continue;
                };
                if depth != Some(self.format.depth()) {
                    continue;
                }
                for wr in &rects {
                    let x = wr.intersect(&r);
                    if x.is_empty() {
                        continue;
                    }
                    let part = self.part(x);
                    put_pixels(
                        server,
                        BackendDrawable::Window(bw),
                        self.format,
                        x.x1 - r.x1,
                        x.y1 - r.y1,
                        &part,
                        false,
                    );
                }
                let child_drawn = drawn
                    .intersect(&Region::from_rect(r))
                    .translated(-r.x1, -r.y1);
                damage::add_damage(server, child, &child_drawn);
            }
        }
        if let Err(e) = server.backend.flush() {
            log::debug!("RENDER: flush failed: {}", e);
        }
        damage::add_damage(server, self.drawable, &drawn);
        sync_out(server, self.drawable);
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
    // Requests creating a picture, glyph set or cursor: its id first
    let creates = matches!(minor, 4 | 17 | 18 | 27 | 31 | 33..=36);
    if creates && server.resource_id_in_use(r32(data, 0)) {
        let id = r32(data, 0);
        return out.extend(error(
            err::BAD_ID_CHOICE,
            seq,
            id,
            minor as u16,
            RENDER_MAJOR,
        ));
    }
    let res = match minor {
        0 => {
            out.extend(encode_query_version(seq));
            Ok(())
        }
        1 => {
            out.extend(encode_query_pict_formats(server, seq));
            Ok(())
        }
        2 => query_pict_index_values(data),
        // QueryDithers, Scale, ColorTrapezoids, ColorTriangles, Transform and
        // AddGlyphsFromPicture are listed by the 0.11 opcode table but have
        // no defined semantics (the X.Org server rejects them the same way)
        3 | 9 | 14 | 15 | 16 | 21 => Err((err::BAD_IMPLEMENTATION, 0)),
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

/// QueryPictIndexValues: every announced format is a direct one, so the
/// request always fails (BadMatch for a direct format, as for X.Org).
/// Indexed formats only exist for PseudoColor/StaticColor/GrayScale
/// visuals, and the connection setup advertises a single TrueColor one.
fn query_pict_index_values(data: &[u8]) -> ReqResult {
    if data.len() < 4 {
        return Err((err::BAD_LENGTH, 0));
    }
    let id = r32(data, 0);
    match format_from_id(id) {
        Some(_) => Err((err::BAD_MATCH, id)),
        None => Err((BAD_PICT_FORMAT, id)),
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
                // The alpha map must be a pixmap picture (as for X.Org)
                match server.render.pictures.get(&v) {
                    _ if v == 0 => {}
                    None => return Err((BAD_PICTURE, v)),
                    Some(am) if v == id || am.backend_pixmap().is_none() => {
                        return Err((err::BAD_MATCH, v))
                    }
                    Some(_) => {}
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
    sync_in(server, pixmap);
    let img = backend_read(
        server,
        &target,
        Format::A1,
        Rect::new(0, 0, info.width as i32, info.height as i32),
        false,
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
    let clip = intersect_clips(
        source_clip(server, src_id, (dst_at.0 - src_at.0, dst_at.1 - src_at.1)),
        source_clip(
            server,
            mask_id,
            (dst_at.0 - mask_at.0, dst_at.1 - mask_at.1),
        ),
    );
    let Some(mut buf) = begin_dst(server, dst_id, rect, read, clip)? else {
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
    let Some(mut buf) = begin_dst(server, dst, bounds, read, None)? else {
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
    let clip = source_clip(server, src_id, (dst_ref.0 - src_xy.0, dst_ref.1 - src_xy.1));
    let Some(mut buf) = begin_dst(server, dst_id, bounds, true, clip)? else {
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
    let Some(mut buf) = begin_dst(server, id, bounds, true, None)? else {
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
    let clip = source_clip(server, src_id, (dst_ref.0 - src_xy.0, dst_ref.1 - src_xy.1));
    let Some(mut buf) = begin_dst(server, dst_id, extents, true, clip)? else {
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
    let Kind::Drawable {
        target,
        format,
        drawable,
    } = pic.kind
    else {
        return Err((err::BAD_MATCH, id));
    };
    let (w, h) = target_size(server, &target).ok_or((BAD_PICTURE, id))?;
    sync_in(server, drawable);
    let inferiors = pic.subwindow_mode == 1;
    Ok(
        read_target(server, &target, format, Rect::new(0, 0, w, h), inferiors)
            .unwrap_or_else(|| Image::new(w, h)),
    )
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
    super::xfixes::cursor_created(server, cid);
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
    super::xfixes::cursor_created(server, cid);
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

    // -----------------------------------------------------------------
    // Server-level tests (null backend)

    fn server() -> Server {
        Server::new(Box::new(crate::backend::null::NullBackend::new())).unwrap()
    }

    fn req(server: &mut Server, minor: u8, data: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        handle(server, 1, minor, 1, data, &mut out);
        out
    }

    fn le(parts: &[&[u8]]) -> Vec<u8> {
        parts.concat()
    }

    fn color(a: u16, r: u16, g: u16, b: u16) -> Vec<u8> {
        le(&[
            &r.to_le_bytes(),
            &g.to_le_bytes(),
            &b.to_le_bytes(),
            &a.to_le_bytes(),
        ])
    }

    fn rect(x: i16, y: i16, w: u16, h: u16) -> Vec<u8> {
        le(&[
            &x.to_le_bytes(),
            &y.to_le_bytes(),
            &w.to_le_bytes(),
            &h.to_le_bytes(),
        ])
    }

    /// Pixmap `pixmap` of `depth` with a picture `pic` of the matching format
    fn pixmap_picture(server: &mut Server, pixmap: u32, pic: u32, w: u16, h: u16, depth: u8) {
        server.create_pixmap(pixmap, w, h, depth).unwrap();
        let fmt = FORMATS.iter().find(|f| f.1.depth() == depth).unwrap().0;
        let data = le(&[
            &pic.to_le_bytes(),
            &drawable_bytes(pixmap),
            &fmt.to_le_bytes(),
            &0u32.to_le_bytes(),
        ]);
        assert!(req(server, 4, &data).is_empty());
    }

    fn drawable_bytes(d: u32) -> [u8; 4] {
        d.to_le_bytes()
    }

    fn fill(server: &mut Server, op: u8, pic: u32, c: &[u8], r: &[u8]) -> Vec<u8> {
        req(server, 26, &le(&[&[op, 0, 0, 0], &pic.to_le_bytes(), c, r]))
    }

    #[allow(clippy::too_many_arguments)]
    fn composite(
        server: &mut Server,
        op: u8,
        src: u32,
        mask: u32,
        dst: u32,
        src_at: (i16, i16),
        dst_at: (i16, i16),
        size: (u16, u16),
    ) -> Vec<u8> {
        req(
            server,
            8,
            &le(&[
                &[op, 0, 0, 0],
                &src.to_le_bytes(),
                &mask.to_le_bytes(),
                &dst.to_le_bytes(),
                &rect(src_at.0, src_at.1, 0, 0)[..4],
                &[0, 0, 0, 0],
                &rect(dst_at.0, dst_at.1, size.0, size.1),
            ]),
        )
    }

    fn shadow_of(server: &Server, pixmap: u32) -> Vec<u32> {
        let b = server.pixmaps[&pixmap];
        server.render.shadows[&b].data.clone()
    }

    #[test]
    fn merge_alpha_replaces_alpha() {
        let mut img = Image::new(3, 1);
        img.data = vec![0xffff_0000, 0x0000_ff00, 0x8000_0080];
        let mut alpha = Image::new(2, 1);
        alpha.data = vec![0x4000_0000, 0xff12_3456];
        // Picture pixels 0..3 at x = 5; alpha map pixels at x = 6..8
        merge_alpha(&mut img, Format::Rgb24, (5, 0), &alpha, Format::A8, (6, 0));
        assert_eq!(img.data, vec![0x00ff_0000, 0x4000_ff00, 0xff00_0080]);
        assert_eq!(with_alpha(Format::Rgb24), Format::Argb32);
        assert_eq!(with_alpha(Format::A1), Format::A8);
    }

    #[test]
    fn alpha_map_write_and_read() {
        let mut s = server();
        pixmap_picture(&mut s, 0x10, 0x2f, 4, 1, 32);
        pixmap_picture(&mut s, 0x11, 0x21, 4, 1, 8);
        pixmap_picture(&mut s, 0x12, 0x22, 4, 1, 32);
        // A window picture or the picture itself is not a valid alpha map
        let bad = le(&[
            &0x2fu32.to_le_bytes(),
            &2u32.to_le_bytes(),
            &0x2fu32.to_le_bytes(),
        ]);
        assert_eq!(req(&mut s, 5, &bad)[1], err::BAD_MATCH);
        let bad = le(&[
            &0x2fu32.to_le_bytes(),
            &2u32.to_le_bytes(),
            &0x99u32.to_le_bytes(),
        ]);
        assert_eq!(req(&mut s, 5, &bad)[1], BAD_PICTURE);
        // Clear the alpha map, then attach it at alpha origin (1, 0)
        assert!(fill(&mut s, 1, 0x21, &color(0, 0, 0, 0), &rect(0, 0, 4, 1)).is_empty());
        let set = le(&[
            &0x2fu32.to_le_bytes(),
            &0b1110u32.to_le_bytes(),
            &0x21u32.to_le_bytes(),
            &1u32.to_le_bytes(),
            &0u32.to_le_bytes(),
        ]);
        assert!(req(&mut s, 5, &set).is_empty());
        // Writing: the alpha goes to the alpha map (dst x -> map x - 1)
        assert!(fill(
            &mut s,
            1,
            0x2f,
            &color(0xffff, 0xffff, 0, 0),
            &rect(0, 0, 4, 1)
        )
        .is_empty());
        assert_eq!(
            shadow_of(&s, 0x11),
            vec![0xff00_0000, 0xff00_0000, 0xff00_0000, 0]
        );
        // Change one alpha map pixel to 0x80
        assert!(fill(&mut s, 1, 0x21, &color(0x8080, 0, 0, 0), &rect(1, 0, 1, 1)).is_empty());
        // Reading: alpha from the map, 0 outside it, colour kept
        assert!(composite(&mut s, 1, 0x2f, 0, 0x22, (0, 0), (0, 0), (4, 1)).is_empty());
        assert_eq!(
            shadow_of(&s, 0x12),
            vec![0x00ff_0000, 0xffff_0000, 0x80ff_0000, 0xffff_0000]
        );
    }

    #[test]
    fn source_clip_limits_drawing() {
        let mut s = server();
        pixmap_picture(&mut s, 0x10, 0x2f, 4, 1, 32);
        pixmap_picture(&mut s, 0x11, 0x21, 4, 1, 32);
        let green = color(0xffff, 0, 0xffff, 0);
        let black = color(0xffff, 0, 0, 0);
        assert!(fill(&mut s, 1, 0x2f, &green, &rect(0, 0, 4, 1)).is_empty());
        // Source clip: x in [1, 3)
        let clip = le(&[&0x2fu32.to_le_bytes(), &[0, 0, 0, 0], &rect(1, 0, 2, 1)]);
        assert!(req(&mut s, 6, &clip).is_empty());
        assert!(fill(&mut s, 1, 0x21, &black, &rect(0, 0, 4, 1)).is_empty());
        assert!(composite(&mut s, 1, 0x2f, 0, 0x21, (0, 0), (0, 0), (4, 1)).is_empty());
        let (k, g) = (0xff00_0000, 0xff00_ff00);
        assert_eq!(shadow_of(&s, 0x11), vec![k, g, g, k]);
        // Source offset by one: destination x = source x - 1
        assert!(fill(&mut s, 1, 0x21, &black, &rect(0, 0, 4, 1)).is_empty());
        assert!(composite(&mut s, 1, 0x2f, 0, 0x21, (1, 0), (0, 0), (3, 1)).is_empty());
        assert_eq!(shadow_of(&s, 0x11), vec![g, g, k, k]);
        // The mask clip applies the same way
        assert!(fill(&mut s, 1, 0x21, &black, &rect(0, 0, 4, 1)).is_empty());
        pixmap_picture(&mut s, 0x12, 0x22, 4, 1, 32);
        assert!(fill(&mut s, 1, 0x22, &green, &rect(0, 0, 4, 1)).is_empty());
        assert!(composite(&mut s, 3, 0x22, 0x2f, 0x21, (0, 0), (0, 0), (4, 1)).is_empty());
        assert_eq!(shadow_of(&s, 0x11), vec![k, g, g, k]);
    }

    #[test]
    fn subwindow_mode_clips_children() {
        use crate::protocol::VisualID;
        use crate::server::dispatch::WindowAttributes;
        let mut s = server();
        let root = s.root_window();
        let attrs = WindowAttributes::default();
        let (parent, child) = (Window::new(0x300), Window::new(0x301));
        s.create_window(
            1,
            parent,
            root,
            0,
            0,
            10,
            4,
            0,
            WindowClass::InputOutput,
            VisualID::new(0x21),
            &attrs,
        )
        .unwrap();
        s.create_window(
            1,
            child,
            parent,
            2,
            1,
            3,
            2,
            1,
            WindowClass::InputOutput,
            VisualID::new(0x21),
            &attrs,
        )
        .unwrap();
        s.map_window(parent, 1).unwrap();
        s.map_window(child, 1).unwrap();
        let data = le(&[
            &0x2fu32.to_le_bytes(),
            &0x300u32.to_le_bytes(),
            &2u32.to_le_bytes(),
            &0u32.to_le_bytes(),
        ]);
        assert!(req(&mut s, 4, &data).is_empty());
        let mut out = Vec::new();
        let dmg = |id: u32, d: u32| le(&[&id.to_le_bytes(), &d.to_le_bytes(), &[0, 0, 0, 0]]);
        damage::handle(&mut s, 1, 1, 1, &dmg(0x400, 0x300), &mut out);
        damage::handle(&mut s, 1, 1, 1, &dmg(0x401, 0x301), &mut out);
        assert!(out.is_empty());
        let red = color(0xffff, 0xffff, 0, 0);
        // ClipByChildren: the child's outer area (2,1)-(7,5) is left alone
        assert!(fill(&mut s, 1, 0x2f, &red, &rect(0, 0, 10, 4)).is_empty());
        let full = Region::from_rect(Rect::new(0, 0, 10, 4));
        let kids = Region::from_rect(Rect::new(2, 1, 5, 4));
        assert_eq!(s.ext.damage.objs[&0x400].region, full.subtract(&kids));
        assert!(s.ext.damage.objs[&0x401].region.is_empty());
        // IncludeInferiors: drawn through the child (interior at (3, 2))
        s.ext.damage.objs.get_mut(&0x400).unwrap().region = Region::empty();
        let mode = le(&[
            &0x2fu32.to_le_bytes(),
            &0x100u32.to_le_bytes(),
            &1u32.to_le_bytes(),
        ]);
        assert!(req(&mut s, 5, &mode).is_empty());
        assert!(fill(&mut s, 1, 0x2f, &red, &rect(0, 0, 10, 4)).is_empty());
        assert!(s.ext.damage.objs[&0x400].region.contains_point(4, 2));
        assert_eq!(
            s.ext.damage.objs[&0x401].region.extents(),
            Rect::new(0, 0, 3, 2)
        );
    }

    #[test]
    fn include_inferiors_sources_read_the_children() {
        use crate::protocol::{GContext, Rectangle, VisualID};
        use crate::server::dispatch::WindowAttributes;
        let mut s = Server::new(Box::new(
            crate::backend::null::NullBackend::new().with_pixel_store(),
        ))
        .unwrap();
        s.register_client();
        let root = s.root_window();
        let attrs = WindowAttributes::default();
        let (parent, child) = (Window::new(0x300), Window::new(0x301));
        for (w, p, x, y, wd, ht) in [(parent, root, 0, 0, 10, 6), (child, parent, 2, 1, 4, 3)] {
            s.create_window(
                1,
                w,
                p,
                x,
                y,
                wd,
                ht,
                0,
                WindowClass::InputOutput,
                VisualID::new(0x21),
                &attrs,
            )
            .unwrap();
            s.map_window(w, 1).unwrap();
            let gc = GContext::new(0x500);
            let color = if w == parent { 0x00_00ff } else { 0xff_0000 };
            let d = Drawable::Window(w);
            s.create_gc(gc, d, &[(1 << 2, color)]).unwrap();
            let r = Rectangle::new(0, 0, wd, ht);
            s.fill_rectangles(d, gc, &[r]).unwrap();
            s.free_gc(gc);
        }
        let target = Target::Window(0x300);
        let area = Rect::new(0, 0, 10, 6);
        let own = read_target(&mut s, &target, Format::Rgb24, area, false).unwrap();
        let all = read_target(&mut s, &target, Format::Rgb24, area, true).unwrap();
        let px = |img: &Image, x: i32, y: i32| img.data[(y * img.width + x) as usize] & 0xff_ffff;
        assert_eq!(px(&own, 3, 2), 0x00_00ff);
        assert_eq!(px(&all, 3, 2), 0xff_0000);
        assert_eq!(px(&all, 0, 0), 0x00_00ff);
    }

    /// Parent 0x300 (12x8) with a child 0x301 (4x3 at (2, 1), border 1,
    /// pixel 0x80_8080) and a child 0x302 (2x2 at (8, 2), border 1 tiled
    /// with a 1x1 pixmap of 0x12_3456); each interior filled with a colour.
    /// Picture 0x2f on the parent, subwindow-mode IncludeInferiors.
    fn bordered_family(
        log: Option<std::sync::Arc<std::sync::Mutex<Vec<String>>>>,
        redirect: bool,
    ) -> Server {
        use crate::protocol::{GContext, Pixmap, Rectangle, VisualID};
        use crate::server::dispatch::WindowAttributes;
        let mut backend = crate::backend::null::NullBackend::new().with_pixel_store();
        if let Some(log) = log {
            backend = backend.with_log(log);
        }
        let mut s = Server::new(Box::new(backend)).unwrap();
        s.register_client();
        let root = s.root_window();
        s.create_pixmap(0x600, 1, 1, 24).unwrap();
        let tile = Drawable::Pixmap(Pixmap::new(0x600));
        let gc = GContext::new(0x500);
        s.create_gc(gc, tile, &[(1 << 2, 0x12_3456)]).unwrap();
        s.fill_rectangles(tile, gc, &[Rectangle::new(0, 0, 1, 1)])
            .unwrap();
        s.free_gc(gc);
        let (parent, a, b) = (Window::new(0x300), Window::new(0x301), Window::new(0x302));
        let family = [
            (
                parent,
                root,
                (0, 0, 12, 8, 0),
                0x00_00ff,
                WindowAttributes::default(),
            ),
            (
                a,
                parent,
                (2, 1, 4, 3, 1),
                0xff_0000,
                WindowAttributes {
                    border_pixel: Some(0x80_8080),
                    ..Default::default()
                },
            ),
            (
                b,
                parent,
                (8, 2, 2, 2, 1),
                0x00_ff00,
                WindowAttributes {
                    border_pixmap: Some(0x600),
                    ..Default::default()
                },
            ),
        ];
        for (w, p, (x, y, wd, ht, bw), colour, attrs) in family {
            s.create_window(
                1,
                w,
                p,
                x,
                y,
                wd,
                ht,
                bw,
                WindowClass::InputOutput,
                VisualID::new(0x21),
                &attrs,
            )
            .unwrap();
            s.map_window(w, 1).unwrap();
            let d = Drawable::Window(w);
            s.create_gc(gc, d, &[(1 << 2, colour)]).unwrap();
            s.fill_rectangles(d, gc, &[Rectangle::new(0, 0, wd, ht)])
                .unwrap();
            s.free_gc(gc);
        }
        if redirect {
            // COMPOSITE RedirectWindow (Manual) of the parent
            let mut out = Vec::new();
            let data = le(&[&0x300u32.to_le_bytes(), &[1, 0, 0, 0]]);
            super::super::composite::handle(&mut s, 1, 1, 1, &data, &mut out);
            assert!(out.is_empty());
        }
        let data = le(&[
            &0x2fu32.to_le_bytes(),
            &0x300u32.to_le_bytes(),
            &2u32.to_le_bytes(),
            &0x100u32.to_le_bytes(),
            &1u32.to_le_bytes(),
        ]);
        assert!(req(&mut s, 4, &data).is_empty());
        s
    }

    #[test]
    fn include_inferiors_reads_show_the_borders() {
        for redirect in [false, true] {
            let mut s = bordered_family(None, redirect);
            let target = Target::Window(0x300);
            let area = Rect::new(0, 0, 12, 8);
            let img = read_target(&mut s, &target, Format::Rgb24, area, true).unwrap();
            let px = |x: i32, y: i32| img.data[(y * img.width + x) as usize] & 0xff_ffff;
            assert_eq!(px(0, 0), 0x00_00ff, "redirect {redirect}");
            assert_eq!(px(2, 1), 0x80_8080, "border pixel, redirect {redirect}");
            assert_eq!(px(7, 4), 0x80_8080, "border pixel, redirect {redirect}");
            assert_eq!(px(3, 2), 0xff_0000, "redirect {redirect}");
            assert_eq!(px(8, 2), 0x12_3456, "border tile, redirect {redirect}");
            assert_eq!(px(11, 5), 0x12_3456, "border tile, redirect {redirect}");
            assert_eq!(px(9, 3), 0x00_ff00, "redirect {redirect}");
        }
    }

    #[test]
    fn include_inferiors_drawing_goes_through_the_borders() {
        // Native windows: the parent is drawn with subwindow-mode
        // IncludeInferiors (backends sharing a surface draw over the
        // children's borders), the children's interiors directly
        let log = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut s = bordered_family(Some(log.clone()), false);
        log.lock().unwrap().clear();
        let red = color(0xffff, 0xffff, 0, 0);
        assert!(fill(&mut s, 1, 0x2f, &red, &rect(0, 0, 12, 8)).is_empty());
        let parent = s.windows[&Window::new(0x300)];
        let through = format!("put_image_inferiors {:?}", BackendDrawable::Window(parent));
        assert!(log.lock().unwrap().contains(&through));
        // A redirected hierarchy: drawn over the borders in the backing
        // pixmap
        let mut s = bordered_family(None, true);
        assert!(fill(&mut s, 1, 0x2f, &red, &rect(0, 0, 12, 8)).is_empty());
        let target = Target::Window(0x300);
        let img =
            read_target(&mut s, &target, Format::Rgb24, Rect::new(0, 0, 12, 8), true).unwrap();
        assert!(img.data.iter().all(|p| p & 0xff_ffff == 0xff_0000));
    }

    #[test]
    fn deprecated_requests_are_rejected_explicitly() {
        let mut s = server();
        for minor in [3u8, 9, 14, 15, 16, 21] {
            let out = req(&mut s, minor, &[0; 32]);
            assert_eq!(
                (out[0], out[1]),
                (0, err::BAD_IMPLEMENTATION),
                "minor {minor}"
            );
            assert_eq!((r16(&out, 8), out[10]), (minor as u16, RENDER_MAJOR));
        }
        // QueryPictIndexValues: every format is direct
        for (id, _) in FORMATS {
            assert_eq!(req(&mut s, 2, &id.to_le_bytes())[1], err::BAD_MATCH);
        }
        assert_eq!(req(&mut s, 2, &77u32.to_le_bytes())[1], BAD_PICT_FORMAT);
        assert_eq!(req(&mut s, 2, &[])[1], err::BAD_LENGTH);
        // QueryPictFormats announces direct formats only
        let r = encode_query_pict_formats(&s, 1);
        for i in 0..FORMATS.len() {
            assert_eq!(r[32 + i * 28 + 4], 1);
        }
    }

    #[test]
    fn xfixes_region_becomes_picture_clip() {
        let mut s = server();
        pixmap_picture(&mut s, 0x10, 0x2f, 4, 1, 32);
        // XFIXES CreateRegion 0x500 = (1,0) 2x1
        let mut out = Vec::new();
        let create = le(&[&0x500u32.to_le_bytes(), &rect(1, 0, 2, 1)]);
        super::super::xfixes::handle(&mut s, 1, 5, 1, &create, &mut out);
        assert!(out.is_empty());
        let set =
            |pic: u32, region: u32| le(&[&pic.to_le_bytes(), &[2, 0, 0, 0], &region.to_le_bytes()]);
        xfixes_set_picture_clip_region(&mut s, 1, &set(0x2f, 0x500), &mut out);
        assert!(out.is_empty());
        let pic = &s.render.pictures[&0x2f];
        assert_eq!(pic.clip_origin, (2, 0));
        assert_eq!(pic.clip, Some(Region::from_rect(Rect::new(1, 0, 2, 1))));
        // Drawing is clipped to (3,0)-(5,1)
        assert!(fill(
            &mut s,
            1,
            0x2f,
            &color(0xffff, 0, 0, 0xffff),
            &rect(0, 0, 4, 1)
        )
        .is_empty());
        assert_eq!(shadow_of(&s, 0x10)[3], 0xff00_00ff);
        assert_eq!(shadow_of(&s, 0x10)[2], 0xff00_0000);
        // CreateRegionFromPicture: the clip, relative to the clip origin
        let from_pic = |region: u32, pic: u32| le(&[&region.to_le_bytes(), &pic.to_le_bytes()]);
        super::super::xfixes::handle(&mut s, 1, 9, 1, &from_pic(0x502, 0x2f), &mut out);
        assert!(out.is_empty());
        assert_eq!(
            super::super::xfixes::region(&s, 0x502),
            Some(&Region::from_rect(Rect::new(1, 0, 2, 1)))
        );
        super::super::xfixes::handle(&mut s, 1, 9, 1, &from_pic(0x503, 0x99), &mut out);
        assert_eq!((out[1], out[10]), (BAD_PICTURE, super::super::XFIXES_MAJOR));
        out.clear();
        // Errors: BadRegion, BadPicture (with the XFIXES opcodes)
        xfixes_set_picture_clip_region(&mut s, 1, &set(0x2f, 0x501), &mut out);
        assert_eq!(
            (out[1], out[10]),
            (super::super::XFIXES_ERROR_BASE, super::super::XFIXES_MAJOR)
        );
        out.clear();
        xfixes_set_picture_clip_region(&mut s, 1, &set(0x99, 0x500), &mut out);
        assert_eq!(out[1], BAD_PICTURE);
        // None removes the clip
        out.clear();
        xfixes_set_picture_clip_region(&mut s, 1, &set(0x2f, 0), &mut out);
        assert!(out.is_empty());
        assert!(s.render.pictures[&0x2f].clip.is_none());
        // Unclipped: an empty region
        super::super::xfixes::handle(&mut s, 1, 9, 1, &from_pic(0x504, 0x2f), &mut out);
        assert!(out.is_empty());
        assert!(super::super::xfixes::region(&s, 0x504).unwrap().is_empty());
    }

    #[test]
    fn shm_hooks_keep_the_shadow() {
        let mut s = server();
        pixmap_picture(&mut s, 0x10, 0x2f, 2, 1, 32);
        // A segment upload (whole pixmap, ZPixmap) creates the shadow
        let pixels = le(&[&0x8011_2233u32.to_le_bytes(), &0xff44_5566u32.to_le_bytes()]);
        shm_uploaded(&mut s, 0x10, &pixels);
        assert_eq!(shadow_of(&s, 0x10), vec![0x8011_2233, 0xff44_5566]);
        // ShmPutImage of one pixel at (1, 0)
        let mut put = vec![0u8; 40];
        put[0..4].copy_from_slice(&0x10u32.to_le_bytes());
        put[16..18].copy_from_slice(&1u16.to_le_bytes());
        put[18..20].copy_from_slice(&1u16.to_le_bytes());
        put[20..22].copy_from_slice(&1i16.to_le_bytes());
        put[24] = 32;
        put[25] = 2;
        shm_put_image(&mut s, &put, &0x4000_0040u32.to_le_bytes());
        assert_eq!(shadow_of(&s, 0x10), vec![0x8011_2233, 0x4000_0040]);
        // Read back: the shadow (with alpha) replaces the backend pixels
        let back = shm_readback(&s, 0x10, vec![0; 8]);
        assert_eq!(
            back,
            le(&[&0x8011_2233u32.to_le_bytes(), &0x4000_0040u32.to_le_bytes()])
        );
        // Mismatched sizes leave the backend pixels alone
        assert_eq!(shm_readback(&s, 0x10, vec![1; 4]), vec![1; 4]);
        // XY formats invalidate the shadow
        put[25] = 1;
        shm_put_image(&mut s, &put, &[0; 4]);
        assert!(!s.render.shadows.contains_key(&s.pixmaps[&0x10]));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn render_drawing_syncs_shm_pixmaps() {
        use std::os::unix::fs::FileExt;
        let mut s = server();
        let shm = |s: &mut Server, minor: u8, data: &[u8]| {
            let mut out = Vec::new();
            super::super::shm::handle(s, 1, minor, 1, data, &mut out);
            out
        };
        // CreateSegment 0x500 (16 bytes), ShmCreatePixmap 0x10: 2x1 depth 32
        let cs = le(&[&0x500u32.to_le_bytes(), &16u32.to_le_bytes(), &[0, 0, 0, 0]]);
        assert_eq!(shm(&mut s, 7, &cs)[0], 1);
        let fd = s.take_outgoing_fds(1).pop().unwrap();
        let file = std::fs::File::from(fd);
        let seg = le(&[&0x4000_0040u32.to_le_bytes(), &0x8080_0000u32.to_le_bytes()]);
        file.write_all_at(&seg, 0).unwrap();
        let root = s.root_window().id().get();
        let cp = le(&[
            &0x10u32.to_le_bytes(),
            &root.to_le_bytes(),
            &[2, 0, 1, 0, 32, 0, 0, 0],
            &0x500u32.to_le_bytes(),
            &0u32.to_le_bytes(),
        ]);
        assert!(shm(&mut s, 5, &cp).is_empty());
        // The segment contents (with alpha) are RENDER's view of the pixmap
        assert_eq!(shadow_of(&s, 0x10), vec![0x4000_0040, 0x8080_0000]);
        let data = le(&[
            &0x2fu32.to_le_bytes(),
            &0x10u32.to_le_bytes(),
            &1u32.to_le_bytes(),
            &0u32.to_le_bytes(),
        ]);
        assert!(req(&mut s, 4, &data).is_empty());
        // The client changes the segment: RENDER reads the new contents
        file.write_all_at(&0x2000_0020u32.to_le_bytes(), 0).unwrap();
        assert!(fill(&mut s, 12, 0x2f, &color(0, 0, 0, 0), &rect(1, 0, 1, 1)).is_empty());
        assert_eq!(shadow_of(&s, 0x10)[0], 0x2000_0020);
        // RENDER drawing is written back to the segment, alpha included
        // (the null backend itself keeps nothing)
        assert!(fill(
            &mut s,
            1,
            0x2f,
            &color(0x4040, 0, 0x4040, 0),
            &rect(1, 0, 1, 1)
        )
        .is_empty());
        let mut back = vec![0u8; 8];
        file.read_exact_at(&mut back, 0).unwrap();
        assert_eq!(
            back,
            le(&[&0x2000_0020u32.to_le_bytes(), &0x4000_4000u32.to_le_bytes()])
        );
    }

    #[test]
    fn all_drawing_reports_damage() {
        let mut s = server();
        pixmap_picture(&mut s, 0x10, 0x2f, 8, 8, 32);
        pixmap_picture(&mut s, 0x11, 0x21, 8, 8, 32);
        let mut out = Vec::new();
        let create = le(&[
            &0x400u32.to_le_bytes(),
            &0x10u32.to_le_bytes(),
            &[0, 0, 0, 0],
        ]);
        damage::handle(&mut s, 1, 1, 1, &create, &mut out);
        assert!(out.is_empty());
        let take = |s: &mut Server| {
            std::mem::replace(
                &mut s.ext.damage.objs.get_mut(&0x400).unwrap().region,
                Region::empty(),
            )
        };
        assert!(fill(
            &mut s,
            3,
            0x2f,
            &color(0x8000, 0x8000, 0, 0),
            &rect(1, 1, 2, 2)
        )
        .is_empty());
        assert_eq!(take(&mut s).extents(), Rect::new(1, 1, 2, 2));
        assert!(composite(&mut s, 3, 0x21, 0, 0x2f, (0, 0), (4, 4), (3, 3)).is_empty());
        assert_eq!(take(&mut s).extents(), Rect::new(4, 4, 3, 3));
        // Triangles: one triangle (0,0) (4,0) (0,4), no mask format
        let fx = |v: i32| (v << 16).to_le_bytes();
        let tri = le(&[
            &[3, 0, 0, 0],
            &0x21u32.to_le_bytes(),
            &0x2fu32.to_le_bytes(),
            &0u32.to_le_bytes(),
            &[0, 0, 0, 0],
            &fx(0),
            &fx(0),
            &fx(4),
            &fx(0),
            &fx(0),
            &fx(4),
        ]);
        assert!(req(&mut s, 11, &tri).is_empty());
        assert!(!take(&mut s).is_empty());
        // AddTraps
        let traps = le(&[
            &0x2fu32.to_le_bytes(),
            &[0, 0, 0, 0],
            &fx(0),
            &fx(2),
            &fx(0),
            &fx(0),
            &fx(2),
            &fx(2),
        ]);
        assert!(req(&mut s, 32, &traps).is_empty());
        assert!(!take(&mut s).is_empty());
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
