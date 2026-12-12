//! Simple rectangle-list regions (used by SHAPE, XFIXES and DAMAGE).
//!
//! A `Region` is always kept in canonical "YX-banded" form: rectangles are
//! sorted by y then x, rectangles in the same band share the same y extent,
//! rectangles never overlap and horizontally-adjacent rectangles in a band
//! are merged. Vertically-adjacent bands with identical x spans are merged.

/// A rectangle with exclusive bottom-right corner.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rect {
    pub x1: i32,
    pub y1: i32,
    pub x2: i32,
    pub y2: i32,
}

impl Rect {
    pub fn new(x: i32, y: i32, w: i32, h: i32) -> Self {
        Rect {
            x1: x,
            y1: y,
            x2: x + w.max(0),
            y2: y + h.max(0),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.x2 <= self.x1 || self.y2 <= self.y1
    }

    pub fn width(&self) -> i32 {
        self.x2 - self.x1
    }

    pub fn height(&self) -> i32 {
        self.y2 - self.y1
    }

    pub fn intersect(&self, o: &Rect) -> Rect {
        Rect {
            x1: self.x1.max(o.x1),
            y1: self.y1.max(o.y1),
            x2: self.x2.min(o.x2),
            y2: self.y2.min(o.y2),
        }
    }

    /// Wire form (x, y, width, height) clamped to the X11 INT16/CARD16 ranges.
    pub fn to_wire(self) -> (i16, i16, u16, u16) {
        let c16 = |v: i32| v.clamp(i16::MIN as i32, i16::MAX as i32) as i16;
        let cu = |v: i32| v.clamp(0, u16::MAX as i32) as u16;
        (
            c16(self.x1),
            c16(self.y1),
            cu(self.width()),
            cu(self.height()),
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Op {
    Union,
    Intersect,
    /// a − b
    Subtract,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Region {
    rects: Vec<Rect>,
}

impl Region {
    pub fn empty() -> Self {
        Region { rects: Vec::new() }
    }

    pub fn from_rect(r: Rect) -> Self {
        if r.is_empty() {
            Region::empty()
        } else {
            Region { rects: vec![r] }
        }
    }

    /// Build a canonical region from an arbitrary (possibly overlapping) list.
    pub fn from_rects<I: IntoIterator<Item = Rect>>(rects: I) -> Self {
        let raw = Region {
            rects: rects.into_iter().filter(|r| !r.is_empty()).collect(),
        };
        combine(&raw, &Region::empty(), Op::Union)
    }

    pub fn rects(&self) -> &[Rect] {
        &self.rects
    }

    pub fn is_empty(&self) -> bool {
        self.rects.is_empty()
    }

    pub fn extents(&self) -> Rect {
        if self.rects.is_empty() {
            return Rect::new(0, 0, 0, 0);
        }
        let mut e = self.rects[0];
        for r in &self.rects[1..] {
            e.x1 = e.x1.min(r.x1);
            e.y1 = e.y1.min(r.y1);
            e.x2 = e.x2.max(r.x2);
            e.y2 = e.y2.max(r.y2);
        }
        e
    }

    pub fn translate(&mut self, dx: i32, dy: i32) {
        for r in &mut self.rects {
            r.x1 += dx;
            r.x2 += dx;
            r.y1 += dy;
            r.y2 += dy;
        }
    }

    pub fn translated(&self, dx: i32, dy: i32) -> Region {
        let mut r = self.clone();
        r.translate(dx, dy);
        r
    }

    pub fn union(&self, o: &Region) -> Region {
        combine(self, o, Op::Union)
    }

    pub fn intersect(&self, o: &Region) -> Region {
        combine(self, o, Op::Intersect)
    }

    pub fn subtract(&self, o: &Region) -> Region {
        combine(self, o, Op::Subtract)
    }

    pub fn contains_point(&self, x: i32, y: i32) -> bool {
        self.rects
            .iter()
            .any(|r| x >= r.x1 && x < r.x2 && y >= r.y1 && y < r.y2)
    }
}

/// Merged x-intervals covered by `rects` within the band [y1, y2).
fn intervals_at(rects: &[Rect], y1: i32, y2: i32) -> Vec<(i32, i32)> {
    let mut iv: Vec<(i32, i32)> = rects
        .iter()
        .filter(|r| r.y1 <= y1 && r.y2 >= y2)
        .map(|r| (r.x1, r.x2))
        .collect();
    iv.sort_unstable();
    let mut out: Vec<(i32, i32)> = Vec::with_capacity(iv.len());
    for (a, b) in iv {
        if let Some(last) = out.last_mut() {
            if a <= last.1 {
                last.1 = last.1.max(b);
                continue;
            }
        }
        out.push((a, b));
    }
    out
}

fn covered(iv: &[(i32, i32)], x: i32) -> bool {
    iv.iter().any(|&(a, b)| x >= a && x < b)
}

/// (index of first rect in output, y2, x-spans) of the last emitted band.
type Band = (usize, i32, Vec<(i32, i32)>);

/// Combine two regions with a set operation, producing a canonical region.
pub fn combine(a: &Region, b: &Region, op: Op) -> Region {
    let mut ys: Vec<i32> = a
        .rects
        .iter()
        .chain(b.rects.iter())
        .flat_map(|r| [r.y1, r.y2])
        .collect();
    ys.sort_unstable();
    ys.dedup();

    let mut out: Vec<Rect> = Vec::new();
    // Start index (into `out`) and x-spans of the previous emitted band.
    let mut prev: Option<Band> = None;

    for w in ys.windows(2) {
        let (y1, y2) = (w[0], w[1]);
        let ia = intervals_at(&a.rects, y1, y2);
        let ib = intervals_at(&b.rects, y1, y2);
        let mut xs: Vec<i32> = ia
            .iter()
            .chain(ib.iter())
            .flat_map(|&(p, q)| [p, q])
            .collect();
        xs.sort_unstable();
        xs.dedup();
        let mut spans: Vec<(i32, i32)> = Vec::new();
        for xw in xs.windows(2) {
            let x = xw[0];
            let in_a = covered(&ia, x);
            let in_b = covered(&ib, x);
            let keep = match op {
                Op::Union => in_a || in_b,
                Op::Intersect => in_a && in_b,
                Op::Subtract => in_a && !in_b,
            };
            if keep {
                match spans.last_mut() {
                    Some(last) if last.1 == x => last.1 = xw[1],
                    _ => spans.push((x, xw[1])),
                }
            }
        }
        if spans.is_empty() {
            prev = None;
            continue;
        }
        // Coalesce with the previous band when contiguous and identical.
        if let Some((start, prev_y2, ref prev_spans)) = prev {
            if prev_y2 == y1 && *prev_spans == spans {
                for r in &mut out[start..] {
                    r.y2 = y2;
                }
                prev = Some((start, y2, spans));
                continue;
            }
        }
        let start = out.len();
        for &(x1, x2) in &spans {
            out.push(Rect { x1, y1, x2, y2 });
        }
        prev = Some((start, y2, spans));
    }
    Region { rects: out }
}

/// Convert a 1-bit-per-pixel bitmap (LSBFirst bit order, rows padded to
/// `stride` bytes) into a region of its set pixels.
pub fn region_from_bitmap(data: &[u8], width: usize, height: usize, stride: usize) -> Region {
    let mut rects = Vec::new();
    for y in 0..height {
        let start = y * stride;
        if start >= data.len() {
            break;
        }
        let row = &data[start..(start + stride).min(data.len())];
        let mut x = 0;
        while x < width {
            let bit = |x: usize| row.get(x / 8).is_some_and(|b| b & (1 << (x % 8)) != 0);
            if bit(x) {
                let start = x;
                while x < width && bit(x) {
                    x += 1;
                }
                rects.push(Rect::new(start as i32, y as i32, (x - start) as i32, 1));
            } else {
                x += 1;
            }
        }
    }
    Region::from_rects(rects)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn union_of_overlapping_is_banded() {
        let r = Region::from_rects([Rect::new(0, 0, 10, 10), Rect::new(5, 5, 10, 10)]);
        assert_eq!(
            r.rects(),
            &[
                Rect::new(0, 0, 10, 5),
                Rect::new(0, 5, 15, 5),
                Rect::new(5, 10, 10, 5)
            ]
        );
        assert_eq!(r.extents(), Rect::new(0, 0, 15, 15));
    }

    #[test]
    fn subtract_makes_hole() {
        let a = Region::from_rect(Rect::new(0, 0, 10, 10));
        let b = Region::from_rect(Rect::new(3, 3, 4, 4));
        let d = a.subtract(&b);
        assert_eq!(d.rects().len(), 4);
        assert!(!d.contains_point(4, 4));
        assert!(d.contains_point(0, 0));
        assert!(d.contains_point(9, 5));
        assert_eq!(d.union(&b), a);
        assert!(d.intersect(&b).is_empty());
    }

    #[test]
    fn coalesces_vertical_bands() {
        let r = Region::from_rects([Rect::new(0, 0, 4, 2), Rect::new(0, 2, 4, 2)]);
        assert_eq!(r.rects(), &[Rect::new(0, 0, 4, 4)]);
    }

    #[test]
    fn bitmap_conversion() {
        // 4x2 bitmap: row0 = 0b0110, row1 = 0b0110 -> one 2x2 rect at x=1
        let data = [0b0110u8, 0, 0, 0, 0b0110, 0, 0, 0];
        let r = region_from_bitmap(&data, 4, 2, 4);
        assert_eq!(r.rects(), &[Rect::new(1, 0, 2, 2)]);
    }
}
