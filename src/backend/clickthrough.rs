//! Click-through outside the SHAPE input region of native top-level windows
//!
//! A native window can only refuse a click for the benefit of other
//! applications if the system never routes the click to it. On Windows,
//! answering WM_NCHITTEST with HTTRANSPARENT only forwards the click to
//! other windows of the same thread, so input-shaped top-levels are made
//! layered (WS_EX_LAYERED, opaque: it only changes how the window is
//! composed) and get WS_EX_TRANSPARENT — which makes a layered window
//! invisible to hit-testing, system-wide — while the pointer is over the
//! client area outside the input shape:
//!
//! * the switch on happens immediately, from the WM_NCHITTEST of a point
//!   outside the input shape (the system then retries the hit-test on the
//!   windows below);
//! * once transparent the window gets no pointer messages at all, so a
//!   low-frequency timer (`POLL_MS`), running only while transparent, polls
//!   the pointer and switches back as soon as it is inside the input shape
//!   or off the client area (the native title bar and the frame must stay
//!   usable). A click within one poll interval of entering the input shape
//!   may still go to the window below;
//! * nothing changes while a mouse button is held: the window that got the
//!   press keeps the implicit grab, as in X11.
//!
//! The bounding shape needs none of this: it is the window region
//! (SetWindowRgn), which the system hit-tests itself. Child windows keep
//! answering HTTRANSPARENT: clicks outside their input shape go to their
//! parent or lower siblings, which are ours.
//!
//! This module holds the host-independent decisions.

use super::softraster::WindowShapes;

/// Poll interval of the pointer while a window lets clicks through (ms)
pub const POLL_MS: u32 = 50;

/// Where the pointer is relative to an input-shaped top-level window
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pointer {
    /// Not over the client area (frame, title bar, elsewhere)
    OffClient,
    /// Over the client area, inside the bounding and input shapes
    InsideInput,
    /// Over the client area, outside the bounding or input shape
    OutsideInput,
}

/// Classify a pointer position (client coordinates = X11 interior
/// coordinates) for a client area of `width` x `height`
pub fn classify(shapes: &WindowShapes, width: i32, height: i32, x: i32, y: i32) -> Pointer {
    if x < 0 || y < 0 || x >= width || y >= height {
        Pointer::OffClient
    } else if shapes.accepts_input(x, y) {
        Pointer::InsideInput
    } else {
        Pointer::OutsideInput
    }
}

/// New click-through state for a window currently letting clicks through
/// (`through`) or not, given the pointer and whether a mouse button is
/// held; None = no change
pub fn decide(through: bool, pointer: Pointer, buttons_down: bool) -> Option<bool> {
    if buttons_down {
        return None;
    }
    let want = pointer == Pointer::OutsideInput;
    (want != through).then_some(want)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::ShapeKind;
    use crate::protocol::Rectangle;

    fn shapes() -> WindowShapes {
        let mut s = WindowShapes::default();
        s.set(ShapeKind::Input, Some(&[Rectangle::new(10, 10, 20, 20)]));
        s.set(ShapeKind::Bounding, Some(&[Rectangle::new(0, 0, 25, 100)]));
        s
    }

    #[test]
    fn classify_points() {
        let s = shapes();
        assert_eq!(classify(&s, 100, 100, 15, 15), Pointer::InsideInput);
        assert_eq!(classify(&s, 100, 100, 5, 5), Pointer::OutsideInput);
        // Inside the input shape but outside the bounding shape
        assert_eq!(classify(&s, 100, 100, 27, 15), Pointer::OutsideInput);
        assert_eq!(classify(&s, 100, 100, -1, 15), Pointer::OffClient);
        assert_eq!(classify(&s, 100, 100, 15, 100), Pointer::OffClient);
        // Unshaped: everything in the client area takes input
        let none = WindowShapes::default();
        assert_eq!(classify(&none, 100, 100, 99, 0), Pointer::InsideInput);
    }

    #[test]
    fn state_machine() {
        use Pointer::*;
        // Off: switch on outside the input shape only
        assert_eq!(decide(false, OutsideInput, false), Some(true));
        assert_eq!(decide(false, InsideInput, false), None);
        assert_eq!(decide(false, OffClient, false), None);
        // On: switch off inside the shape or off the client area
        assert_eq!(decide(true, OutsideInput, false), None);
        assert_eq!(decide(true, InsideInput, false), Some(false));
        assert_eq!(decide(true, OffClient, false), Some(false));
        // Held buttons freeze the state
        assert_eq!(decide(false, OutsideInput, true), None);
        assert_eq!(decide(true, InsideInput, true), None);
    }
}
