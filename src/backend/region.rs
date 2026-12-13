//! Clip regions of windows drawn into a shared top-level buffer
//!
//! Backends without native child windows (macOS) draw child windows into
//! their top-level window's buffer. Drawing into a window must then be
//! clipped like the composition done by the Wayland backend: to the
//! window's interior intersected with every ancestor's interior, minus the
//! mapped siblings stacked above the window or above one of its ancestors,
//! and (ClipByChildren, the default subwindow mode) minus the window's
//! mapped InputOutput children including their borders. A window that is
//! not viewable relative to its top-level (it or an ancestor below the
//! top-level is unmapped) gets an empty region.
//!
//! Regions are lists of disjoint rectangles in the top-level buffer's
//! coordinates (origin at the top-level interior's upper-left corner).

#![cfg_attr(not(target_os = "macos"), allow(dead_code))]

/// A rectangle (x, y, width, height); empty when width or height <= 0
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl Rect {
    pub const fn new(x: i32, y: i32, w: i32, h: i32) -> Self {
        Rect { x, y, w, h }
    }

    pub fn is_empty(&self) -> bool {
        self.w <= 0 || self.h <= 0
    }

    pub fn right(&self) -> i32 {
        self.x + self.w
    }

    pub fn bottom(&self) -> i32 {
        self.y + self.h
    }

    pub fn intersect(&self, other: &Rect) -> Option<Rect> {
        let x0 = self.x.max(other.x);
        let y0 = self.y.max(other.y);
        let x1 = self.right().min(other.right());
        let y1 = self.bottom().min(other.bottom());
        (x0 < x1 && y0 < y1).then(|| Rect::new(x0, y0, x1 - x0, y1 - y0))
    }

    pub fn translate(&self, dx: i32, dy: i32) -> Rect {
        Rect::new(self.x + dx, self.y + dy, self.w, self.h)
    }
}

/// Intersection of a region with a rectangle
pub fn intersect(region: &[Rect], r: &Rect) -> Vec<Rect> {
    region.iter().filter_map(|a| a.intersect(r)).collect()
}

/// Intersection of two regions (`b` may overlap itself, the result then
/// does too; callers pass disjoint lists)
pub fn intersect_regions(a: &[Rect], b: &[Rect]) -> Vec<Rect> {
    a.iter()
        .flat_map(|ra| b.iter().filter_map(move |rb| ra.intersect(rb)))
        .collect()
}

/// A region minus a rectangle (each rectangle split in up to 4 pieces)
pub fn subtract(region: &[Rect], r: &Rect) -> Vec<Rect> {
    let mut out = Vec::with_capacity(region.len() + 4);
    for a in region {
        let Some(cut) = a.intersect(r) else {
            out.push(*a);
            continue;
        };
        // Band above, band below, then left and right of the cut
        if cut.y > a.y {
            out.push(Rect::new(a.x, a.y, a.w, cut.y - a.y));
        }
        if cut.bottom() < a.bottom() {
            out.push(Rect::new(a.x, cut.bottom(), a.w, a.bottom() - cut.bottom()));
        }
        if cut.x > a.x {
            out.push(Rect::new(a.x, cut.y, cut.x - a.x, cut.h));
        }
        if cut.right() < a.right() {
            out.push(Rect::new(
                cut.right(),
                cut.y,
                a.right() - cut.right(),
                cut.h,
            ));
        }
    }
    out
}

/// Total area of a region of disjoint rectangles
pub fn area(region: &[Rect]) -> i64 {
    region.iter().map(|r| r.w as i64 * r.h as i64).sum()
}

/// Geometry and state of one window of the tree
#[derive(Debug, Clone, Copy)]
pub struct ClipNode {
    /// Parent window (None = top-level window owning the buffer)
    pub parent: Option<usize>,
    /// Outer (border) corner relative to the parent's interior
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
    pub border_width: i32,
    pub mapped: bool,
    /// InputOnly windows neither draw nor obscure
    pub input_only: bool,
    /// Stacking position among siblings (higher = above)
    pub stack: i64,
}

/// A window tree as seen by `visible_region`
pub trait ClipTree {
    fn clip_node(&self, id: usize) -> Option<ClipNode>;
    fn clip_children(&self, id: usize) -> Vec<usize>;
}

/// Interior origin of a window in its top-level buffer, or None if the
/// window is unknown
pub fn interior_origin(tree: &impl ClipTree, mut id: usize) -> Option<(i32, i32)> {
    let (mut x, mut y) = (0, 0);
    for _ in 0..4096 {
        let node = tree.clip_node(id)?;
        let Some(parent) = node.parent else {
            return Some((x, y));
        };
        x += node.x + node.border_width;
        y += node.y + node.border_width;
        id = parent;
    }
    None
}

/// Outer rectangle (border included) of a child window, in buffer
/// coordinates, given its parent's interior origin
fn outer_rect(node: &ClipNode, origin: (i32, i32)) -> Rect {
    Rect::new(
        origin.0 + node.x,
        origin.1 + node.y,
        node.width + 2 * node.border_width,
        node.height + 2 * node.border_width,
    )
}

/// What part of a window a region is computed for
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Area {
    /// The interior, without the mapped children (ClipByChildren)
    ClipByChildren,
    /// The interior including the children (IncludeInferiors)
    IncludeInferiors,
    /// The border only (outside the interior)
    Border,
}

/// Visible region of window `id` in its top-level buffer (see the module
/// documentation)
pub fn visible_region(tree: &impl ClipTree, id: usize, what: Area) -> Vec<Rect> {
    let Some(node) = tree.clip_node(id) else {
        return Vec::new();
    };
    let Some(origin) = interior_origin(tree, id) else {
        return Vec::new();
    };
    let interior = Rect::new(origin.0, origin.1, node.width, node.height);
    let mut region = match (what, node.parent) {
        (Area::Border, None) => return Vec::new(),
        (Area::Border, Some(_)) => {
            let bw = node.border_width;
            let outer = Rect::new(
                origin.0 - bw,
                origin.1 - bw,
                node.width + 2 * bw,
                node.height + 2 * bw,
            );
            subtract(&[outer], &interior)
        }
        _ => vec![interior],
    };

    // Clip by the ancestors and obscure by higher siblings, up the chain
    let mut cur = id;
    let mut cur_node = node;
    while let Some(parent) = cur_node.parent {
        if !cur_node.mapped {
            return Vec::new();
        }
        let Some(parent_node) = tree.clip_node(parent) else {
            return Vec::new();
        };
        let Some(parent_origin) = interior_origin(tree, parent) else {
            return Vec::new();
        };
        let parent_interior = Rect::new(
            parent_origin.0,
            parent_origin.1,
            parent_node.width,
            parent_node.height,
        );
        region = intersect(&region, &parent_interior);
        for sibling in tree.clip_children(parent) {
            if sibling == cur {
                continue;
            }
            let Some(s) = tree.clip_node(sibling) else {
                continue;
            };
            if s.mapped && !s.input_only && s.stack > cur_node.stack {
                region = subtract(&region, &outer_rect(&s, parent_origin));
            }
        }
        if region.is_empty() {
            return region;
        }
        cur = parent;
        cur_node = parent_node;
    }

    if what == Area::ClipByChildren {
        for child in tree.clip_children(id) {
            if let Some(c) = tree.clip_node(child) {
                if c.mapped && !c.input_only {
                    region = subtract(&region, &outer_rect(&c, origin));
                }
            }
        }
    }
    region
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    struct Tree(HashMap<usize, ClipNode>);

    impl ClipTree for Tree {
        fn clip_node(&self, id: usize) -> Option<ClipNode> {
            self.0.get(&id).copied()
        }
        fn clip_children(&self, id: usize) -> Vec<usize> {
            let mut c: Vec<usize> = self
                .0
                .iter()
                .filter(|(_, n)| n.parent == Some(id))
                .map(|(&k, _)| k)
                .collect();
            c.sort();
            c
        }
    }

    fn node(
        parent: Option<usize>,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
        bw: i32,
        stack: i64,
    ) -> ClipNode {
        ClipNode {
            parent,
            x,
            y,
            width: w,
            height: h,
            border_width: bw,
            mapped: true,
            input_only: false,
            stack,
        }
    }

    /// Does the region contain the point exactly once?
    fn covers(region: &[Rect], x: i32, y: i32) -> bool {
        let n = region
            .iter()
            .filter(|r| x >= r.x && x < r.right() && y >= r.y && y < r.bottom())
            .count();
        assert!(n <= 1, "overlapping rectangles at ({}, {})", x, y);
        n == 1
    }

    #[test]
    fn subtract_splits_and_keeps_area() {
        let a = Rect::new(0, 0, 10, 10);
        let r = subtract(&[a], &Rect::new(3, 4, 2, 3));
        assert_eq!(area(&r), 100 - 6);
        assert!(!covers(&r, 3, 4));
        assert!(covers(&r, 2, 4));
        assert!(covers(&r, 5, 6));
        // Disjoint: unchanged; covering: empty
        assert_eq!(subtract(&[a], &Rect::new(20, 0, 5, 5)), vec![a]);
        assert!(subtract(&[a], &Rect::new(-1, -1, 12, 12)).is_empty());
        assert_eq!(
            intersect(&[a], &Rect::new(8, 8, 5, 5)),
            vec![Rect::new(8, 8, 2, 2)]
        );
        assert!(Rect::new(0, 0, 0, 5).is_empty());
    }

    fn tree() -> Tree {
        // Top-level 1 (100x100); child 2 at (10,10) 40x40 border 2;
        // grandchild 3 at (30,30) 20x20 inside 2 (extends past 2's interior);
        // sibling 4 above 2 at (40,40) 20x20, border 1
        let mut t = HashMap::new();
        t.insert(1, node(None, 0, 0, 100, 100, 0, 0));
        t.insert(2, node(Some(1), 10, 10, 40, 40, 2, 1));
        t.insert(3, node(Some(2), 30, 30, 20, 20, 0, 1));
        t.insert(4, node(Some(1), 40, 40, 20, 20, 1, 2));
        Tree(t)
    }

    #[test]
    fn child_clipped_to_ancestors_siblings_and_children() {
        let t = tree();
        assert_eq!(interior_origin(&t, 3), Some((42, 42)));
        let r = visible_region(&t, 3, Area::ClipByChildren);
        // Grandchild interior (42,42)-(62,62) clipped by 2's interior
        // (12,12)-(52,52) and by sibling 4's outer (40,40)-(62,62)
        assert!(r.is_empty(), "{:?}", r);

        let r = visible_region(&t, 2, Area::ClipByChildren);
        assert!(covers(&r, 12, 12));
        assert!(!covers(&r, 11, 11), "border is not interior");
        assert!(!covers(&r, 45, 45), "under sibling 4 and child 3");
        assert!(covers(&r, 39, 39));
        assert_eq!(area(&r), 40 * 40 - 12 * 12);
        // IncludeInferiors keeps the child area not under the sibling
        let r = visible_region(&t, 2, Area::IncludeInferiors);
        assert!(!covers(&r, 45, 45), "sibling still obscures");
        let mut t2 = tree();
        t2.0.get_mut(&4).unwrap().mapped = false;
        let r = visible_region(&t2, 2, Area::IncludeInferiors);
        assert!(covers(&r, 45, 45));
        let r = visible_region(&t2, 2, Area::ClipByChildren);
        assert!(!covers(&r, 45, 45), "mapped child 3 excluded");
        assert!(covers(&r, 41, 41));
        let r = visible_region(&t2, 3, Area::ClipByChildren);
        assert_eq!(area(&r), 10 * 10, "grandchild clipped to its parent");

        // Parent drawing excludes both children with their borders
        let r = visible_region(&t, 1, Area::ClipByChildren);
        assert!(!covers(&r, 10, 10), "border of 2");
        assert!(!covers(&r, 60, 60), "border of 4 at (40..62)");
        assert!(covers(&r, 62, 62));
        assert_eq!(area(&r), 100 * 100 - (44 * 44 + 22 * 22 - 14 * 14));
    }

    #[test]
    fn unmapped_windows_and_borders() {
        let mut t = tree();
        t.0.get_mut(&2).unwrap().mapped = false;
        assert!(visible_region(&t, 3, Area::ClipByChildren).is_empty());
        assert!(visible_region(&t, 2, Area::ClipByChildren).is_empty());
        // The parent is no longer obscured by the unmapped child
        let r = visible_region(&t, 1, Area::ClipByChildren);
        assert!(covers(&r, 20, 20));

        let t = tree();
        let b = visible_region(&t, 2, Area::Border);
        assert_eq!(
            area(&b),
            44 * 44 - 40 * 40 - (2 * 14 + 2 * 12),
            "minus 4's corner"
        );
        assert!(covers(&b, 10, 10));
        assert!(!covers(&b, 12, 12));
        assert!(visible_region(&t, 1, Area::Border).is_empty());
        // Lowering 4 below 2 uncovers 2
        let mut t = tree();
        t.0.get_mut(&4).unwrap().stack = 0;
        let r = visible_region(&t, 2, Area::IncludeInferiors);
        assert_eq!(area(&r), 40 * 40);
    }
}
