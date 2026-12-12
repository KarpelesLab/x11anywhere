//! Coverage rasterization of RENDER trapezoids and triangles.
//!
//! Shapes are rasterized into 8-bit coverage buffers. Antialiased coverage
//! samples `SUB_ROWS` rows per pixel and integrates the exact horizontal
//! span coverage on each of them; aliased coverage samples pixel centres.
//! The coverage of separate shapes is added (saturating), like RENDER's
//! PictOpAdd into the mask.

/// Sub-scanlines per pixel row for antialiased rasterization.
const SUB_ROWS: usize = 15;

/// Convert a 16.16 fixed-point value.
#[inline]
pub fn fixed(v: i32) -> f64 {
    v as f64 / 65536.0
}

/// A line through two points.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Line {
    pub x1: f64,
    pub y1: f64,
    pub x2: f64,
    pub y2: f64,
}

impl Line {
    pub fn new(x1: f64, y1: f64, x2: f64, y2: f64) -> Self {
        Line { x1, y1, x2, y2 }
    }

    #[inline]
    fn x_at(&self, y: f64) -> f64 {
        if self.y2 == self.y1 {
            return self.x1;
        }
        self.x1 + (y - self.y1) * (self.x2 - self.x1) / (self.y2 - self.y1)
    }
}

/// A trapezoid: the area between `left` and `right` from `top` to `bottom`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Trap {
    pub top: f64,
    pub bottom: f64,
    pub left: Line,
    pub right: Line,
}

impl Trap {
    /// Whether the trapezoid is drawable (RENDER ignores degenerate ones).
    pub fn is_valid(&self) -> bool {
        self.top < self.bottom
            && self.left.y1 != self.left.y2
            && self.right.y1 != self.right.y2
            && self.top.is_finite()
            && self.bottom.is_finite()
    }

    /// Integer pixel bounds (x1, y1, x2, y2), x2/y2 exclusive.
    pub fn bounds(&self) -> (i32, i32, i32, i32) {
        let xs = [
            self.left.x_at(self.top),
            self.left.x_at(self.bottom),
            self.right.x_at(self.top),
            self.right.x_at(self.bottom),
        ];
        let x1 = xs.iter().cloned().fold(f64::INFINITY, f64::min);
        let x2 = xs.iter().cloned().fold(f64::NEG_INFINITY, f64::max);
        let clamp = |v: f64| v.clamp(-1e6, 1e6) as i32;
        (
            clamp(x1.floor()),
            clamp(self.top.floor()),
            clamp(x2.ceil()),
            clamp(self.bottom.ceil()),
        )
    }
}

/// Bounds of several shapes (None when empty).
pub fn union_bounds(
    bounds: impl IntoIterator<Item = (i32, i32, i32, i32)>,
) -> Option<(i32, i32, i32, i32)> {
    bounds.into_iter().fold(None, |acc, b| {
        if b.0 >= b.2 || b.1 >= b.3 {
            return acc;
        }
        Some(match acc {
            None => b,
            Some(a) => (a.0.min(b.0), a.1.min(b.1), a.2.max(b.2), a.3.max(b.3)),
        })
    })
}

/// An 8-bit coverage buffer covering (`x`, `y`, `width`, `height`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Coverage {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
    pub data: Vec<u8>,
}

impl Coverage {
    pub fn new(x: i32, y: i32, width: i32, height: i32) -> Self {
        let (w, h) = (width.max(0), height.max(0));
        Coverage {
            x,
            y,
            width: w,
            height: h,
            data: vec![0; (w as usize) * (h as usize)],
        }
    }

    pub fn get(&self, x: i32, y: i32) -> u8 {
        let (i, j) = (x - self.x, y - self.y);
        if i < 0 || j < 0 || i >= self.width || j >= self.height {
            0
        } else {
            self.data[(j * self.width + i) as usize]
        }
    }

    /// Add the coverage of one trapezoid.
    pub fn add_trap(&mut self, t: &Trap, antialias: bool) {
        if !t.is_valid() || self.width == 0 {
            return;
        }
        let (_, by1, _, by2) = t.bounds();
        let y_start = by1.max(self.y);
        let y_end = by2.min(self.y + self.height);
        let mut acc = vec![0f64; self.width as usize];
        for py in y_start..y_end {
            acc.iter_mut().for_each(|v| *v = 0.0);
            let mut touched = false;
            if antialias {
                for s in 0..SUB_ROWS {
                    let y = py as f64 + (s as f64 + 0.5) / SUB_ROWS as f64;
                    if y < t.top || y >= t.bottom {
                        continue;
                    }
                    let (xl, xr) = (t.left.x_at(y), t.right.x_at(y));
                    if xr > xl {
                        self.add_span(&mut acc, xl, xr);
                        touched = true;
                    }
                }
            } else {
                let y = py as f64 + 0.5;
                if y >= t.top && y < t.bottom {
                    let (xl, xr) = (t.left.x_at(y), t.right.x_at(y));
                    for (i, a) in acc.iter_mut().enumerate() {
                        let cx = (self.x + i as i32) as f64 + 0.5;
                        if cx >= xl && cx < xr {
                            *a = 1.0;
                            touched = true;
                        }
                    }
                }
            }
            if !touched {
                continue;
            }
            let row = ((py - self.y) * self.width) as usize;
            let samples = if antialias { SUB_ROWS as f64 } else { 1.0 };
            for (i, a) in acc.iter().enumerate() {
                if *a > 0.0 {
                    let v = ((a / samples).min(1.0) * 255.0 + 0.5) as u32;
                    let d = &mut self.data[row + i];
                    *d = (*d as u32 + v).min(255) as u8;
                }
            }
        }
    }

    /// Accumulate the horizontal coverage of [xl, xr) on one sub-row.
    fn add_span(&self, acc: &mut [f64], xl: f64, xr: f64) {
        let x0 = self.x as f64;
        let xl = (xl - x0).max(0.0);
        let xr = (xr - x0).min(self.width as f64);
        if xr <= xl {
            return;
        }
        let first = xl.floor() as usize;
        let last = (xr.ceil() as usize).min(acc.len());
        for (px, a) in acc.iter_mut().enumerate().take(last).skip(first) {
            let p = px as f64;
            let cov = (xr.min(p + 1.0) - xl.max(p)).max(0.0);
            *a += cov;
        }
    }
}

/// Split a triangle into at most two trapezoids.
pub fn triangle_traps(p: [(f64, f64); 3]) -> Vec<Trap> {
    let mut v = p;
    v.sort_by(|a, b| a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal));
    let (top, mid, bot) = (v[0], v[1], v[2]);
    if top.1 >= bot.1 {
        return Vec::new();
    }
    let long = Line::new(top.0, top.1, bot.0, bot.1);
    // Is the long edge left of the middle vertex?
    let long_left = long.x_at(mid.1) < mid.0;
    let mut out = Vec::new();
    let mut push = |short: Line, y1: f64, y2: f64| {
        if y1 >= y2 {
            return;
        }
        let (left, right) = if long_left {
            (long, short)
        } else {
            (short, long)
        };
        out.push(Trap {
            top: y1,
            bottom: y2,
            left,
            right,
        });
    };
    push(Line::new(top.0, top.1, mid.0, mid.1), top.1, mid.1);
    push(Line::new(mid.0, mid.1, bot.0, bot.1), mid.1, bot.1);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect_trap(x1: f64, y1: f64, x2: f64, y2: f64) -> Trap {
        Trap {
            top: y1,
            bottom: y2,
            left: Line::new(x1, y1, x1, y2),
            right: Line::new(x2, y1, x2, y2),
        }
    }

    #[test]
    fn rectangle_coverage_is_exact() {
        let mut c = Coverage::new(0, 0, 4, 4);
        c.add_trap(&rect_trap(1.0, 1.0, 3.0, 3.0), true);
        assert_eq!(c.get(0, 0), 0);
        assert_eq!(c.get(1, 1), 255);
        assert_eq!(c.get(2, 2), 255);
        assert_eq!(c.get(3, 3), 0);
        // Half-pixel edges give half coverage
        let mut c = Coverage::new(0, 0, 4, 1);
        c.add_trap(&rect_trap(0.5, 0.0, 2.5, 1.0), true);
        assert_eq!(c.data, vec![128, 255, 128, 0]);
    }

    #[test]
    fn triangle_coverage() {
        // Right triangle covering the lower-left half of a 4x4 square
        let traps = triangle_traps([(0.0, 0.0), (0.0, 4.0), (4.0, 4.0)]);
        assert_eq!(traps.len(), 1);
        let mut c = Coverage::new(0, 0, 4, 4);
        for t in &traps {
            c.add_trap(t, true);
        }
        // Pixels on the diagonal are about half covered
        for i in 0..4 {
            let v = c.get(i, i) as i32;
            assert!((v - 128).abs() <= 10, "diag {} = {}", i, v);
        }
        assert_eq!(c.get(0, 3), 255);
        assert_eq!(c.get(3, 0), 0);
        // Total area is 8 pixels
        let total: u32 = c.data.iter().map(|&v| v as u32).sum();
        assert!((total as i32 - 8 * 255).abs() < 30, "total {}", total);
    }

    #[test]
    fn general_triangle_splits_in_two() {
        let traps = triangle_traps([(2.0, 0.0), (0.0, 2.0), (4.0, 4.0)]);
        assert_eq!(traps.len(), 2);
        let mut c = Coverage::new(0, 0, 4, 4);
        for t in &traps {
            c.add_trap(t, true);
        }
        // Area of the triangle = |cross| / 2 = |(-2,2)x(2,4)|/2 = 6
        let total: u32 = c.data.iter().map(|&v| v as u32).sum();
        assert!((total as i32 - 6 * 255).abs() < 30, "total {}", total);
    }

    #[test]
    fn aliased_samples_centres_and_adjacent_traps_add() {
        let mut c = Coverage::new(0, 0, 4, 1);
        c.add_trap(&rect_trap(0.4, 0.0, 2.6, 1.0), false);
        assert_eq!(c.data, vec![255, 255, 255, 0]);
        // Two traps sharing an edge at x=1.5 sum to full coverage
        let mut c = Coverage::new(0, 0, 3, 1);
        c.add_trap(&rect_trap(0.0, 0.0, 1.5, 1.0), true);
        c.add_trap(&rect_trap(1.5, 0.0, 3.0, 1.0), true);
        assert_eq!(c.data, vec![255, 255, 255]);
    }

    #[test]
    fn degenerate_and_clipped() {
        let mut c = Coverage::new(10, 10, 2, 2);
        c.add_trap(&rect_trap(0.0, 5.0, 100.0, 5.0), true);
        assert!(c.data.iter().all(|&v| v == 0));
        c.add_trap(&rect_trap(0.0, 0.0, 100.0, 100.0), true);
        assert!(c.data.iter().all(|&v| v == 255));
        assert_eq!(
            union_bounds([(0, 0, 2, 2), (5, 1, 6, 9), (3, 3, 3, 3)]),
            Some((0, 0, 6, 9))
        );
    }
}
