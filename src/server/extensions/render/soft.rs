//! Software compositing for the RENDER extension.
//!
//! Pixels are premultiplied a8r8g8b8 values held in `u32`
//! (`alpha << 24 | red << 16 | green << 8 | blue`). Images of every picture
//! format use this representation: an a8 pixel is `alpha << 24`, an x8r8g8b8
//! pixel always has alpha 0xff (see [`Format::normalize`]).
//!
//! [`composite`] implements the RENDER Composite operation for every PictOp
//! (Porter-Duff, disjoint, conjoint and the PDF blend modes) with an optional
//! (component-alpha) mask. Sources ([`Source`]) are solid colours, images
//! with repeat modes, projective transforms and nearest / bilinear /
//! convolution filtering, and linear / radial / conical gradients.

use std::f64::consts::PI;

/// `a * b / 255`, correctly rounded for 8-bit values.
#[inline]
pub fn mul8(a: u32, b: u32) -> u32 {
    let t = a * b + 128;
    ((t >> 8) + t) >> 8
}

/// `a * 255 / b` rounded, saturated to 255 (`b` must be non-zero).
#[inline]
fn div8(a: u32, b: u32) -> u32 {
    ((a * 255 + b / 2) / b).min(255)
}

/// Channels (a, r, g, b) of a pixel.
#[inline]
pub fn channels(p: u32) -> [u32; 4] {
    [p >> 24, (p >> 16) & 0xff, (p >> 8) & 0xff, p & 0xff]
}

/// Pixel from channels (a, r, g, b), each 0..=255.
#[inline]
pub fn pack(c: [u32; 4]) -> u32 {
    (c[0] << 24) | (c[1] << 16) | (c[2] << 8) | c[3]
}

/// Premultiply a non-premultiplied 8-bit a8r8g8b8 pixel.
pub fn premultiply(p: u32) -> u32 {
    let c = channels(p);
    pack([c[0], mul8(c[1], c[0]), mul8(c[2], c[0]), mul8(c[3], c[0])])
}

/// Picture formats supported by the server.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    /// a8r8g8b8, depth 32
    Argb32,
    /// x8r8g8b8, depth 24
    Rgb24,
    /// a8, depth 8
    A8,
    /// a1, depth 1
    A1,
}

impl Format {
    pub fn depth(self) -> u8 {
        match self {
            Format::Argb32 => 32,
            Format::Rgb24 => 24,
            Format::A8 => 8,
            Format::A1 => 1,
        }
    }

    pub fn has_rgb(self) -> bool {
        matches!(self, Format::Argb32 | Format::Rgb24)
    }

    /// Reduce a premultiplied pixel to what the format can hold.
    #[inline]
    pub fn normalize(self, p: u32) -> u32 {
        match self {
            Format::Argb32 => p,
            Format::Rgb24 => p | 0xff00_0000,
            Format::A8 => p & 0xff00_0000,
            Format::A1 => {
                if p >> 24 >= 0x80 {
                    0xff00_0000
                } else {
                    0
                }
            }
        }
    }
}

/// A rectangular buffer of premultiplied a8r8g8b8 pixels.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Image {
    pub width: i32,
    pub height: i32,
    pub data: Vec<u32>,
}

impl Image {
    pub fn new(width: i32, height: i32) -> Self {
        let (w, h) = (width.max(0), height.max(0));
        Image {
            width: w,
            height: h,
            data: vec![0; (w as usize) * (h as usize)],
        }
    }

    #[inline]
    pub fn get(&self, x: i32, y: i32) -> u32 {
        if x < 0 || y < 0 || x >= self.width || y >= self.height {
            0
        } else {
            self.data[(y * self.width + x) as usize]
        }
    }

    #[inline]
    pub fn set(&mut self, x: i32, y: i32, p: u32) {
        if x >= 0 && y >= 0 && x < self.width && y < self.height {
            self.data[(y * self.width + x) as usize] = p;
        }
    }

    /// Copy of the `w`x`h` area at (`x`, `y`); pixels outside read as 0.
    pub fn sub(&self, x: i32, y: i32, w: i32, h: i32) -> Image {
        let mut out = Image::new(w, h);
        for j in 0..out.height {
            for i in 0..out.width {
                out.data[(j * out.width + i) as usize] = self.get(x + i, y + j);
            }
        }
        out
    }

    /// Copy `src` into this image with its origin at (`x`, `y`).
    pub fn blit(&mut self, src: &Image, x: i32, y: i32) {
        for j in 0..src.height {
            for i in 0..src.width {
                self.set(x + i, y + j, src.data[(j * src.width + i) as usize]);
            }
        }
    }
}

/// Picture repeat attribute.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Repeat {
    #[default]
    None,
    Normal,
    Pad,
    Reflect,
}

impl Repeat {
    pub fn from_u32(v: u32) -> Option<Repeat> {
        Some(match v {
            0 => Repeat::None,
            1 => Repeat::Normal,
            2 => Repeat::Pad,
            3 => Repeat::Reflect,
            _ => return None,
        })
    }

    /// Map an image coordinate into `0..size` (None: transparent).
    #[inline]
    fn coord(self, v: i32, size: i32) -> Option<i32> {
        if size <= 0 {
            return None;
        }
        match self {
            Repeat::None => (0..size).contains(&v).then_some(v),
            Repeat::Normal => Some(v.rem_euclid(size)),
            Repeat::Pad => Some(v.clamp(0, size - 1)),
            Repeat::Reflect => {
                let m = v.rem_euclid(2 * size);
                Some(if m < size { m } else { 2 * size - 1 - m })
            }
        }
    }

    /// Map a gradient parameter into `0..=1` (None: transparent).
    fn param(self, t: f64) -> Option<f64> {
        if !t.is_finite() {
            return None;
        }
        match self {
            Repeat::None => (0.0..=1.0).contains(&t).then_some(t),
            Repeat::Normal => Some(t - t.floor()),
            Repeat::Pad => Some(t.clamp(0.0, 1.0)),
            Repeat::Reflect => {
                let m = t.rem_euclid(2.0);
                Some(if m > 1.0 { 2.0 - m } else { m })
            }
        }
    }
}

/// Picture filter.
#[derive(Clone, Debug, Default, PartialEq)]
pub enum Filter {
    #[default]
    Nearest,
    Bilinear,
    /// Kernel of `width` x `height` weights, row-major
    Convolution {
        width: i32,
        height: i32,
        kernel: Vec<f64>,
    },
}

/// A projective transform (picture space -> source space).
#[derive(Clone, Debug, PartialEq)]
pub struct Transform {
    pub m: [[f64; 3]; 3],
}

impl Transform {
    pub fn identity() -> Self {
        Transform {
            m: [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]],
        }
    }

    pub fn is_identity(&self) -> bool {
        *self == Transform::identity()
    }

    /// Transform a point (None when it maps to infinity).
    #[inline]
    pub fn apply(&self, x: f64, y: f64) -> Option<(f64, f64)> {
        let m = &self.m;
        let u = m[0][0] * x + m[0][1] * y + m[0][2];
        let v = m[1][0] * x + m[1][1] * y + m[1][2];
        let w = m[2][0] * x + m[2][1] * y + m[2][2];
        if w == 0.0 {
            return None;
        }
        Some((u / w, v / w))
    }
}

/// A gradient colour stop; `color` is non-premultiplied (a, r, g, b) in 0..=1.
#[derive(Clone, Debug, PartialEq)]
pub struct Stop {
    pub offset: f64,
    pub color: [f64; 4],
}

#[derive(Clone, Debug, PartialEq)]
pub enum GradientShape {
    Linear {
        p1: (f64, f64),
        p2: (f64, f64),
    },
    /// Two circles (x, y, radius)
    Radial {
        c1: (f64, f64, f64),
        c2: (f64, f64, f64),
    },
    /// Centre and start angle in radians
    Conical {
        center: (f64, f64),
        angle: f64,
    },
}

#[derive(Clone, Debug, PartialEq)]
pub struct Gradient {
    pub shape: GradientShape,
    pub stops: Vec<Stop>,
}

impl Gradient {
    /// Gradient parameter at a point (None: undefined, transparent).
    pub fn param(&self, x: f64, y: f64) -> Option<f64> {
        match self.shape {
            GradientShape::Linear { p1, p2 } => {
                let (dx, dy) = (p2.0 - p1.0, p2.1 - p1.1);
                let l = dx * dx + dy * dy;
                if l == 0.0 {
                    return None;
                }
                Some(((x - p1.0) * dx + (y - p1.1) * dy) / l)
            }
            GradientShape::Radial { c1, c2 } => {
                // Largest t with |p - c(t)| = r(t) and r(t) >= 0, where
                // c(t) = c1 + t (c2 - c1), r(t) = r1 + t (r2 - r1).
                let (cdx, cdy, dr) = (c2.0 - c1.0, c2.1 - c1.1, c2.2 - c1.2);
                let (pdx, pdy) = (x - c1.0, y - c1.1);
                let a = cdx * cdx + cdy * cdy - dr * dr;
                let b = pdx * cdx + pdy * cdy + c1.2 * dr;
                let c = pdx * pdx + pdy * pdy - c1.2 * c1.2;
                let ok = |t: f64| c1.2 + t * dr >= 0.0;
                if a.abs() < 1e-12 {
                    if b == 0.0 {
                        return None;
                    }
                    let t = c / (2.0 * b);
                    return ok(t).then_some(t);
                }
                let disc = b * b - a * c;
                if disc < 0.0 {
                    return None;
                }
                let sq = disc.sqrt();
                let (t1, t2) = ((b + sq) / a, (b - sq) / a);
                let (hi, lo) = if t1 > t2 { (t1, t2) } else { (t2, t1) };
                if ok(hi) {
                    Some(hi)
                } else if ok(lo) {
                    Some(lo)
                } else {
                    None
                }
            }
            GradientShape::Conical { center, angle } => {
                let mut t = (y - center.1).atan2(x - center.0) + angle;
                t = t.rem_euclid(2.0 * PI);
                Some(1.0 - t / (2.0 * PI))
            }
        }
    }

    /// Premultiplied colour at parameter `t` (already mapped into 0..=1).
    pub fn color_at(&self, t: f64) -> u32 {
        let stops = &self.stops;
        let Some(first) = stops.first() else {
            return 0;
        };
        let c = match stops.iter().position(|s| s.offset > t) {
            None => stops[stops.len() - 1].color,
            Some(0) => first.color,
            Some(i) => {
                let (a, b) = (&stops[i - 1], &stops[i]);
                let span = b.offset - a.offset;
                let f = if span > 0.0 {
                    (t - a.offset) / span
                } else {
                    1.0
                };
                let mut c = [0.0; 4];
                for k in 0..4 {
                    c[k] = a.color[k] + (b.color[k] - a.color[k]) * f;
                }
                c
            }
        };
        let alpha = c[0].clamp(0.0, 1.0);
        let q = |v: f64| (v * 255.0 + 0.5).clamp(0.0, 255.0) as u32;
        pack([
            q(alpha),
            q(c[1].clamp(0.0, 1.0) * alpha),
            q(c[2].clamp(0.0, 1.0) * alpha),
            q(c[3].clamp(0.0, 1.0) * alpha),
        ])
    }
}

/// What a source picture produces.
#[derive(Clone, Copy, Debug)]
pub enum Content<'a> {
    Solid(u32),
    /// `img` holds the drawable area starting at `origin`; `size` is the
    /// size of the whole drawable (the repeat period).
    Image {
        img: &'a Image,
        format: Format,
        origin: (i32, i32),
        size: (i32, i32),
    },
    Gradient(&'a Gradient),
}

/// A source (or mask) picture ready for sampling.
#[derive(Clone, Copy, Debug)]
pub struct Source<'a> {
    pub content: Content<'a>,
    pub repeat: Repeat,
    pub transform: Option<&'a Transform>,
    pub filter: &'a Filter,
}

pub static NEAREST: Filter = Filter::Nearest;

impl<'a> Source<'a> {
    pub fn solid(p: u32) -> Source<'static> {
        Source {
            content: Content::Solid(p),
            repeat: Repeat::Normal,
            transform: None,
            filter: &NEAREST,
        }
    }

    pub fn image(img: &'a Image, format: Format) -> Source<'a> {
        Source {
            content: Content::Image {
                img,
                format,
                origin: (0, 0),
                size: (img.width, img.height),
            },
            repeat: Repeat::None,
            transform: None,
            filter: &NEAREST,
        }
    }

    /// Whether the source has colour channels (for component alpha).
    pub fn has_rgb(&self) -> bool {
        match self.content {
            Content::Image { format, .. } => format.has_rgb(),
            _ => true,
        }
    }

    /// Solid colour, if the source is one.
    pub fn as_solid(&self) -> Option<u32> {
        match self.content {
            Content::Solid(p) => Some(p),
            _ => None,
        }
    }

    #[inline]
    fn texel(&self, x: i32, y: i32) -> u32 {
        if let Content::Image {
            img,
            format,
            origin,
            size,
        } = self.content
        {
            match (self.repeat.coord(x, size.0), self.repeat.coord(y, size.1)) {
                (Some(x), Some(y)) => format.normalize(img.get(x - origin.0, y - origin.1)),
                _ => 0,
            }
        } else {
            0
        }
    }

    fn bilinear(&self, u: f64, v: f64) -> u32 {
        let (x0, y0) = (u.floor(), v.floor());
        let (fx, fy) = (u - x0, v - y0);
        let (x0, y0) = (x0 as i32, y0 as i32);
        let p = [
            channels(self.texel(x0, y0)),
            channels(self.texel(x0 + 1, y0)),
            channels(self.texel(x0, y0 + 1)),
            channels(self.texel(x0 + 1, y0 + 1)),
        ];
        let w = [
            (1.0 - fx) * (1.0 - fy),
            fx * (1.0 - fy),
            (1.0 - fx) * fy,
            fx * fy,
        ];
        let mut out = [0u32; 4];
        for (c, o) in out.iter_mut().enumerate() {
            let v: f64 = (0..4).map(|k| p[k][c] as f64 * w[k]).sum();
            *o = (v + 0.5).clamp(0.0, 255.0) as u32;
        }
        pack(out)
    }

    fn convolve(&self, u: f64, v: f64, width: i32, height: i32, kernel: &[f64]) -> u32 {
        let x1 = (u - (width - 1) as f64 / 2.0 - 1e-9).floor() as i32;
        let y1 = (v - (height - 1) as f64 / 2.0 - 1e-9).floor() as i32;
        let mut acc = [0.0f64; 4];
        for j in 0..height {
            for i in 0..width {
                let k = kernel.get((j * width + i) as usize).copied().unwrap_or(0.0);
                if k == 0.0 {
                    continue;
                }
                let c = channels(self.texel(x1 + i, y1 + j));
                for (a, c) in acc.iter_mut().zip(c) {
                    *a += c as f64 * k;
                }
            }
        }
        let c = acc.map(|v| (v + 0.5).clamp(0.0, 255.0) as u32);
        // Keep the result premultiplied
        pack([c[0], c[1].min(c[0]), c[2].min(c[0]), c[3].min(c[0])])
    }

    /// Premultiplied pixel of the source at integer picture coordinates.
    #[inline]
    pub fn fetch(&self, x: i32, y: i32) -> u32 {
        match self.content {
            Content::Solid(p) => p,
            Content::Gradient(g) => {
                let (mut u, mut v) = (x as f64 + 0.5, y as f64 + 0.5);
                if let Some(t) = self.transform {
                    match t.apply(u, v) {
                        Some(p) => (u, v) = p,
                        None => return 0,
                    }
                }
                match g.param(u, v).and_then(|t| self.repeat.param(t)) {
                    Some(t) => g.color_at(t),
                    None => 0,
                }
            }
            Content::Image { .. } => {
                let Some(t) = self.transform else {
                    return self.texel(x, y);
                };
                let Some((u, v)) = t.apply(x as f64 + 0.5, y as f64 + 0.5) else {
                    return 0;
                };
                match self.filter {
                    Filter::Nearest => self.texel(u.floor() as i32, v.floor() as i32),
                    Filter::Bilinear => self.bilinear(u - 0.5, v - 0.5),
                    Filter::Convolution {
                        width,
                        height,
                        kernel,
                    } => self.convolve(u, v, *width, *height, kernel),
                }
            }
        }
    }

    /// Mask value (a, r, g, b factors) at picture coordinates. Without
    /// component alpha (or without colour channels) every factor is the
    /// mask alpha.
    #[inline]
    pub fn fetch_mask(&self, x: i32, y: i32, component_alpha: bool) -> [u32; 4] {
        let p = self.fetch(x, y);
        if component_alpha && self.has_rgb() {
            channels(p)
        } else {
            [p >> 24; 4]
        }
    }
}

// ---------------------------------------------------------------------------
// Operators

pub const OP_CLEAR: u8 = 0;
pub const OP_SRC: u8 = 1;
pub const OP_OVER: u8 = 3;
pub const OP_ADD: u8 = 12;

/// Whether `op` is a valid PictOp.
pub fn valid_op(op: u8) -> bool {
    matches!(op, 0..=13 | 0x10..=0x1b | 0x20..=0x2b | 0x30..=0x3e)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Family {
    Standard,
    Disjoint,
    Conjoint,
}

/// (Fa, Fb) codes for the 12 Porter-Duff operators:
/// 0 = zero, 1 = "out" part, 2 = "in" part, 3 = one.
const PD: [(u8, u8); 12] = [
    (0, 0), // Clear
    (3, 0), // Src
    (0, 3), // Dst
    (3, 1), // Over
    (1, 3), // OverReverse
    (2, 0), // In
    (0, 2), // InReverse
    (1, 0), // Out
    (0, 1), // OutReverse
    (2, 1), // Atop
    (1, 2), // AtopReverse
    (1, 1), // Xor
];

/// Porter-Duff factor for a side with alpha `own` against alpha `other`.
#[inline]
fn factor(code: u8, family: Family, own: u32, other: u32) -> u32 {
    match code {
        0 => 0,
        3 => 255,
        1 => match family {
            // 1 - other
            Family::Standard => 255 - other,
            // min(1, (1 - other) / own)
            Family::Disjoint => {
                let b = 255 - other;
                if b >= own {
                    255
                } else {
                    div8(b, own)
                }
            }
            // max(1 - other / own, 0)
            Family::Conjoint => {
                if other >= own {
                    0
                } else {
                    255 - div8(other, own)
                }
            }
        },
        _ => match family {
            // other
            Family::Standard => other,
            // max(1 - (1 - other) / own, 0)
            Family::Disjoint => {
                let b = 255 - other;
                if b >= own {
                    0
                } else {
                    255 - div8(b, own)
                }
            }
            // min(1, other / own)
            Family::Conjoint => {
                if other >= own {
                    255
                } else {
                    div8(other, own)
                }
            }
        },
    }
}

/// Combine one premultiplied source pixel (with an optional per-channel
/// mask) with a destination pixel.
#[inline]
pub fn combine(op: u8, s: u32, mask: Option<[u32; 4]>, d: u32) -> u32 {
    let sc0 = channels(s);
    let (sc, sa) = match mask {
        None => (sc0, [sc0[0]; 4]),
        Some(m) => (
            [
                mul8(sc0[0], m[0]),
                mul8(sc0[1], m[1]),
                mul8(sc0[2], m[2]),
                mul8(sc0[3], m[3]),
            ],
            [
                mul8(sc0[0], m[0]),
                mul8(sc0[0], m[1]),
                mul8(sc0[0], m[2]),
                mul8(sc0[0], m[3]),
            ],
        ),
    };
    let dc = channels(d);
    let da = dc[0];
    if op >= 0x30 {
        return blend(op, sc0, sc, sa, dc);
    }
    let (family, fa_code, fb_code) = match op {
        0..=11 => (Family::Standard, PD[op as usize].0, PD[op as usize].1),
        12 => (Family::Standard, 3, 3),
        13 => (Family::Disjoint, 1, 3),
        0x10..=0x1b => (
            Family::Disjoint,
            PD[(op - 0x10) as usize].0,
            PD[(op - 0x10) as usize].1,
        ),
        0x20..=0x2b => (
            Family::Conjoint,
            PD[(op - 0x20) as usize].0,
            PD[(op - 0x20) as usize].1,
        ),
        _ => return d,
    };
    let mut out = [0u32; 4];
    for c in 0..4 {
        let fa = factor(fa_code, family, sa[c], da);
        let fb = factor(fb_code, family, da, sa[c]);
        out[c] = (mul8(sc[c], fa) + mul8(dc[c], fb)).min(255);
    }
    pack(out)
}

fn lum(c: [f64; 3]) -> f64 {
    0.3 * c[0] + 0.59 * c[1] + 0.11 * c[2]
}

fn clip_color(c: [f64; 3]) -> [f64; 3] {
    let l = lum(c);
    let n = c[0].min(c[1]).min(c[2]);
    let x = c[0].max(c[1]).max(c[2]);
    let mut c = c;
    if n < 0.0 && l - n > 0.0 {
        c = c.map(|v| l + (v - l) * l / (l - n));
    }
    if x > 1.0 && x - l > 0.0 {
        c = c.map(|v| l + (v - l) * (1.0 - l) / (x - l));
    }
    c
}

fn set_lum(c: [f64; 3], l: f64) -> [f64; 3] {
    let d = l - lum(c);
    clip_color(c.map(|v| v + d))
}

fn sat(c: [f64; 3]) -> f64 {
    c[0].max(c[1]).max(c[2]) - c[0].min(c[1]).min(c[2])
}

fn set_sat(c: [f64; 3], s: f64) -> [f64; 3] {
    let mx = c[0].max(c[1]).max(c[2]);
    let mn = c[0].min(c[1]).min(c[2]);
    if mx > mn {
        c.map(|v| (v - mn) * s / (mx - mn))
    } else {
        [0.0; 3]
    }
}

/// Separable blend function B(Cb, Cs) on non-premultiplied values.
fn blend_channel(op: u8, cb: f64, cs: f64) -> f64 {
    let hard_light = |cb: f64, cs: f64| {
        if cs <= 0.5 {
            cb * 2.0 * cs
        } else {
            let s = 2.0 * cs - 1.0;
            cb + s - cb * s
        }
    };
    match op {
        0x30 => cb * cs,
        0x31 => cb + cs - cb * cs,
        0x32 => hard_light(cs, cb),
        0x33 => cb.min(cs),
        0x34 => cb.max(cs),
        0x35 => {
            if cb == 0.0 {
                0.0
            } else if cs >= 1.0 {
                1.0
            } else {
                (cb / (1.0 - cs)).min(1.0)
            }
        }
        0x36 => {
            if cb >= 1.0 {
                1.0
            } else if cs <= 0.0 {
                0.0
            } else {
                1.0 - ((1.0 - cb) / cs).min(1.0)
            }
        }
        0x37 => hard_light(cb, cs),
        0x38 => {
            if cs <= 0.5 {
                cb - (1.0 - 2.0 * cs) * cb * (1.0 - cb)
            } else {
                let d = if cb <= 0.25 {
                    ((16.0 * cb - 12.0) * cb + 4.0) * cb
                } else {
                    cb.sqrt()
                };
                cb + (2.0 * cs - 1.0) * (d - cb)
            }
        }
        0x39 => (cb - cs).abs(),
        0x3a => cb + cs - 2.0 * cb * cs,
        _ => cs,
    }
}

/// PDF blend modes (0x30..=0x3e): `s0` is the unmasked source, `sc` / `sa`
/// the masked source channels and per-channel source alphas.
fn blend(op: u8, s0: [u32; 4], sc: [u32; 4], sa: [u32; 4], dc: [u32; 4]) -> u32 {
    let f = |v: u32| v as f64 / 255.0;
    let da = f(dc[0]);
    let s_alpha = f(s0[0]);
    let unpre = |v: u32, a: f64| if a > 0.0 { (f(v) / a).min(1.0) } else { 0.0 };
    let cs = [
        unpre(s0[1], s_alpha),
        unpre(s0[2], s_alpha),
        unpre(s0[3], s_alpha),
    ];
    let cb = [unpre(dc[1], da), unpre(dc[2], da), unpre(dc[3], da)];
    let b: [f64; 3] = match op {
        0x3b => set_lum(set_sat(cs, sat(cb)), lum(cb)),
        0x3c => set_lum(set_sat(cb, sat(cs)), lum(cb)),
        0x3d => set_lum(cs, lum(cb)),
        0x3e => set_lum(cb, lum(cs)),
        _ => [
            blend_channel(op, cb[0], cs[0]),
            blend_channel(op, cb[1], cs[1]),
            blend_channel(op, cb[2], cs[2]),
        ],
    };
    let q = |v: f64| (v * 255.0 + 0.5).clamp(0.0, 255.0) as u32;
    let a_s = f(sa[0]);
    let ra = a_s + da - a_s * da;
    let mut out = [q(ra), 0, 0, 0];
    for c in 1..4 {
        let sac = f(sa[c]);
        let v = (1.0 - sac) * f(dc[c]) + (1.0 - da) * f(sc[c]) + sac * da * b[c - 1];
        out[c] = q(v).min(out[0]);
    }
    pack(out)
}

/// Mask of a composite operation.
#[derive(Clone, Copy, Debug)]
pub struct Mask<'a> {
    pub source: Source<'a>,
    /// Mask coordinates of the first destination pixel
    pub origin: (i32, i32),
    pub component_alpha: bool,
}

/// Composite `src` (through `mask`) onto the `area` (x, y, width, height)
/// of `dst`.
///
/// Destination pixel (area.x + i, area.y + j) combines with source pixel
/// (`src_origin.0 + i`, `src_origin.1 + j`) and the matching mask pixel
/// (`mask.origin` + (i, j)). `clip`, when given, has one entry per pixel of
/// `dst`; pixels whose entry is false are left untouched.
#[allow(clippy::too_many_arguments)]
pub fn composite(
    op: u8,
    src: &Source,
    src_origin: (i32, i32),
    mask: Option<&Mask>,
    dst: &mut Image,
    dst_format: Format,
    area: (i32, i32, i32, i32),
    clip: Option<&[bool]>,
) {
    let (ax, ay, aw, ah) = area;
    let x0 = ax.max(0);
    let y0 = ay.max(0);
    let x1 = (ax + aw).min(dst.width);
    let y1 = (ay + ah).min(dst.height);
    let solid = src.as_solid();
    for y in y0..y1 {
        let j = y - ay;
        for x in x0..x1 {
            let i = x - ax;
            let idx = (y * dst.width + x) as usize;
            if clip.is_some_and(|c| !c.get(idx).copied().unwrap_or(false)) {
                continue;
            }
            let m = match mask {
                Some(m) => {
                    let v = m
                        .source
                        .fetch_mask(m.origin.0 + i, m.origin.1 + j, m.component_alpha);
                    if v == [0; 4] && matches!(op, OP_OVER | OP_ADD) {
                        continue;
                    }
                    Some(v)
                }
                None => None,
            };
            let s = match solid {
                Some(p) => p,
                None => src.fetch(src_origin.0 + i, src_origin.1 + j),
            };
            let d = dst_format.normalize(dst.data[idx]);
            dst.data[idx] = dst_format.normalize(combine(op, s, m, d));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RED: u32 = 0xffff_0000;
    const HALF_BLUE: u32 = 0x8000_0080;

    #[test]
    fn mul_and_premultiply() {
        assert_eq!(mul8(255, 255), 255);
        assert_eq!(mul8(255, 0), 0);
        assert_eq!(mul8(128, 255), 128);
        assert_eq!(mul8(128, 128), 64);
        assert_eq!(premultiply(0x80ff_ffff), 0x8080_8080);
    }

    #[test]
    fn porter_duff_basic_ops() {
        // Over: opaque source replaces, half source blends
        assert_eq!(combine(OP_OVER, RED, None, 0xff00_ff00), RED);
        assert_eq!(combine(OP_OVER, HALF_BLUE, None, 0xffff_0000), 0xff7f_0080);
        assert_eq!(combine(OP_OVER, 0, None, 0xff12_3456), 0xff12_3456);
        // Src replaces, Clear clears, Dst keeps
        assert_eq!(combine(OP_SRC, HALF_BLUE, None, RED), HALF_BLUE);
        assert_eq!(combine(OP_CLEAR, HALF_BLUE, None, RED), 0);
        assert_eq!(combine(2, HALF_BLUE, None, RED), RED);
        // In: source scaled by destination alpha
        assert_eq!(combine(5, RED, None, 0x8000_0000), 0x8080_0000);
        // Out: source scaled by 1 - destination alpha
        assert_eq!(combine(7, RED, None, 0xff00_0000), 0);
        assert_eq!(combine(7, RED, None, 0), RED);
        // Atop on opaque destination == Over
        assert_eq!(
            combine(9, HALF_BLUE, None, 0xff00_ff00),
            combine(OP_OVER, HALF_BLUE, None, 0xff00_ff00)
        );
        // Xor of two opaque pixels is transparent
        assert_eq!(combine(11, RED, None, 0xff00_ff00), 0);
        // Add saturates
        assert_eq!(combine(OP_ADD, 0x8080_0000, None, 0xa0a0_0000), 0xffff_0000);
        // OverReverse: destination over source
        assert_eq!(combine(4, RED, None, 0xff00_ff00), 0xff00_ff00);
        assert_eq!(combine(4, RED, None, 0), RED);
    }

    #[test]
    fn saturate_disjoint_conjoint() {
        // Saturate onto half-covered dst only fills the remaining coverage
        let r = combine(13, 0xffff_0000, None, 0x8000_0000);
        assert_eq!(r >> 24, 0xff);
        assert_eq!((r >> 16) & 0xff, 0x7f);
        // Disjoint over with non-overlapping coverage adds
        assert_eq!(combine(0x13, 0x8080_0000, None, 0x7f00_7f00) >> 24, 0xff);
        // Conjoint over with equal coverage keeps the source only
        assert_eq!(combine(0x23, 0x8080_0000, None, 0x8000_8000), 0x8080_0000);
        // Disjoint/conjoint clear and src
        assert_eq!(combine(0x10, RED, None, RED), 0);
        assert_eq!(combine(0x21, HALF_BLUE, None, RED), HALF_BLUE);
    }

    #[test]
    fn mask_and_component_alpha() {
        // Uniform half mask on an opaque source over black
        let r = combine(OP_OVER, RED, Some([128; 4]), 0xff00_0000);
        assert_eq!(r, 0xff80_0000);
        // Component alpha: only the red channel is covered
        let r = combine(OP_OVER, 0xffff_ffff, Some([255, 255, 0, 0]), 0xff00_0000);
        assert_eq!(r, 0xffff_0000);
    }

    #[test]
    fn blend_modes() {
        // Multiply of opaque white with opaque colour keeps the colour
        assert_eq!(combine(0x30, 0xffff_ffff, None, 0xff40_8020), 0xff40_8020);
        // Screen with black keeps the destination
        assert_eq!(combine(0x31, 0xff00_0000, None, 0xff40_8020), 0xff40_8020);
        // Difference of equal colours is black
        assert_eq!(combine(0x39, 0xff40_8020, None, 0xff40_8020), 0xff00_0000);
        // Blending onto a transparent destination is plain source
        assert_eq!(combine(0x30, 0xff40_8020, None, 0), 0xff40_8020);
        // Luminosity of grey source on a colour keeps hue, takes source luma
        let r = channels(combine(0x3e, 0xff80_8080, None, 0xffff_0000));
        assert_eq!(r[0], 255);
        assert!(r[1] > r[2] && r[2] == r[3]);
    }

    #[test]
    fn composite_with_clip_and_formats() {
        let mut dst = Image::new(2, 1);
        dst.data = vec![0x1234_5678, 0x1234_5678];
        let src = Source::solid(0x8080_0000);
        composite(
            OP_SRC,
            &src,
            (0, 0),
            None,
            &mut dst,
            Format::Rgb24,
            (0, 0, 2, 1),
            Some(&[true, false]),
        );
        assert_eq!(dst.data, vec![0xff80_0000, 0x1234_5678]);
        // a8 destination keeps only alpha
        let mut a8 = Image::new(1, 1);
        composite(
            OP_OVER,
            &src,
            (0, 0),
            None,
            &mut a8,
            Format::A8,
            (0, 0, 1, 1),
            None,
        );
        assert_eq!(a8.data[0], 0x8000_0000);
        // a1 thresholds
        assert_eq!(Format::A1.normalize(0x7f00_0000), 0);
        assert_eq!(Format::A1.normalize(0x80ff_ffff), 0xff00_0000);
    }

    #[test]
    fn image_source_repeat_modes() {
        let mut img = Image::new(2, 1);
        img.data = vec![0xff00_0001, 0xff00_0002];
        let mut s = Source::image(&img, Format::Argb32);
        assert_eq!(s.fetch(2, 0), 0);
        s.repeat = Repeat::Normal;
        assert_eq!(s.fetch(2, 0), 0xff00_0001);
        assert_eq!(s.fetch(-1, 0), 0xff00_0002);
        s.repeat = Repeat::Pad;
        assert_eq!(s.fetch(5, 3), 0xff00_0002);
        s.repeat = Repeat::Reflect;
        assert_eq!(s.fetch(2, 0), 0xff00_0002);
        assert_eq!(s.fetch(3, 0), 0xff00_0001);
        // x8r8g8b8 sources are opaque
        let s = Source::image(&img, Format::Rgb24);
        assert_eq!(Format::Rgb24.normalize(0x0000_0001), 0xff00_0001);
        assert_eq!(s.fetch(0, 0), 0xff00_0001);
    }

    #[test]
    fn transforms_and_filters() {
        let mut img = Image::new(2, 2);
        img.data = vec![0xff00_0000, 0xffff_ffff, 0xffff_ffff, 0xff00_0000];
        // Scale by 2 (picture -> source maps x to x / 2)
        let t = Transform {
            m: [[0.5, 0.0, 0.0], [0.0, 0.5, 0.0], [0.0, 0.0, 1.0]],
        };
        let mut s = Source::image(&img, Format::Argb32);
        s.transform = Some(&t);
        assert_eq!(s.fetch(0, 0), 0xff00_0000);
        assert_eq!(s.fetch(1, 1), 0xff00_0000);
        assert_eq!(s.fetch(2, 0), 0xffff_ffff);
        assert_eq!(s.fetch(4, 0), 0);
        // Translation
        let tr = Transform {
            m: [[1.0, 0.0, 1.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]],
        };
        s.transform = Some(&tr);
        assert_eq!(s.fetch(0, 0), 0xffff_ffff);
        // Bilinear halfway between black and white is grey
        let mut img2 = Image::new(2, 1);
        img2.data = vec![0xff00_0000, 0xffff_ffff];
        let half = Transform {
            m: [[1.0, 0.0, 0.5], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]],
        };
        let bil = Filter::Bilinear;
        let mut s2 = Source::image(&img2, Format::Argb32);
        s2.repeat = Repeat::Pad;
        s2.transform = Some(&half);
        s2.filter = &bil;
        assert_eq!(s2.fetch(0, 0), 0xff80_8080);
        // Box convolution of the same pair
        let conv = Filter::Convolution {
            width: 2,
            height: 1,
            kernel: vec![0.5, 0.5],
        };
        let id = Transform::identity();
        s2.transform = Some(&id);
        s2.filter = &conv;
        assert_eq!(s2.fetch(1, 0), 0xff80_8080);
    }

    fn stops() -> Vec<Stop> {
        vec![
            Stop {
                offset: 0.0,
                color: [1.0, 0.0, 0.0, 0.0],
            },
            Stop {
                offset: 1.0,
                color: [1.0, 1.0, 1.0, 1.0],
            },
        ]
    }

    #[test]
    fn gradients() {
        let lin = Gradient {
            shape: GradientShape::Linear {
                p1: (0.0, 0.0),
                p2: (10.0, 0.0),
            },
            stops: stops(),
        };
        let mut s = Source {
            content: Content::Gradient(&lin),
            repeat: Repeat::Pad,
            transform: None,
            filter: &NEAREST,
        };
        // Pixel centre 4.5 -> t = 0.45
        assert_eq!(s.fetch(4, 0), 0xff73_7373);
        assert_eq!(s.fetch(-5, 0), 0xff00_0000);
        assert_eq!(s.fetch(50, 7), 0xffff_ffff);
        s.repeat = Repeat::None;
        assert_eq!(s.fetch(50, 0), 0);
        s.repeat = Repeat::Normal;
        assert_eq!(s.fetch(14, 0), 0xff73_7373);

        let rad = Gradient {
            shape: GradientShape::Radial {
                c1: (0.0, 0.0, 0.0),
                c2: (0.0, 0.0, 10.0),
            },
            stops: stops(),
        };
        // distance 5 from the centre -> t = 0.5
        let t = rad.param(3.0, 4.0).unwrap();
        assert!((t - 0.5).abs() < 1e-9);
        assert_eq!(rad.color_at(0.5), 0xff80_8080);

        let con = Gradient {
            shape: GradientShape::Conical {
                center: (0.0, 0.0),
                angle: 0.0,
            },
            stops: stops(),
        };
        // a quarter turn (atan2 = pi/2) -> t = 0.75
        let t = con.param(0.0, 1.0).unwrap();
        assert!((t - 0.75).abs() < 1e-9);
        // Semi-transparent stops are premultiplied
        let g = Gradient {
            shape: GradientShape::Linear {
                p1: (0.0, 0.0),
                p2: (1.0, 0.0),
            },
            stops: vec![Stop {
                offset: 0.0,
                color: [0.5, 1.0, 0.0, 0.0],
            }],
        };
        assert_eq!(g.color_at(0.3), 0x8080_0000);
    }

    #[test]
    fn composite_with_mask_image() {
        let mut mask = Image::new(2, 1);
        mask.data = vec![0xff00_0000, 0x0000_0000];
        let m = Mask {
            source: Source::image(&mask, Format::A8),
            origin: (0, 0),
            component_alpha: false,
        };
        let mut dst = Image::new(2, 1);
        dst.data = vec![0xff00_0000; 2];
        composite(
            OP_OVER,
            &Source::solid(RED),
            (0, 0),
            Some(&m),
            &mut dst,
            Format::Rgb24,
            (0, 0, 2, 1),
            None,
        );
        assert_eq!(dst.data, vec![RED, 0xff00_0000]);
        // Sub-area with offset source origin
        let mut dst = Image::new(3, 1);
        let mut src_img = Image::new(2, 1);
        src_img.data = vec![0xff00_0001, 0xff00_0002];
        composite(
            OP_SRC,
            &Source::image(&src_img, Format::Argb32),
            (1, 0),
            None,
            &mut dst,
            Format::Argb32,
            (1, 0, 2, 1),
            None,
        );
        assert_eq!(dst.data, vec![0, 0xff00_0002, 0]);
    }
}
