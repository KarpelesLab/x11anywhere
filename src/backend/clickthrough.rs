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
//! * once transparent the window gets no pointer messages at all, so while
//!   any window lets clicks through a low-level mouse hook (WH_MOUSE_LL,
//!   on a dedicated thread so that it is called without delay) watches
//!   every pointer move and button press. It runs before the system
//!   hit-tests the input, and switches WS_EX_TRANSPARENT off synchronously
//!   as soon as the pointer is inside the input shape or off the client
//!   area (the native title bar and the frame must stay usable): a click
//!   right after entering the input shape reaches the window. The hook is
//!   removed when no window lets clicks through, so it costs nothing
//!   otherwise;
//! * a slow timer (`POLL_MS`), running only while transparent, polls the
//!   pointer as a fallback should the hook be unavailable (it failed to
//!   install, or the system removed it after a timeout);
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

/// Fallback poll interval of the pointer while a window lets clicks
/// through (ms); the low-level mouse hook normally reacts first
pub const POLL_MS: u32 = 250;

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

/// A low-level mouse hook event, as far as click-through cares
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HookInput {
    /// Pointer motion
    Move,
    /// Button press or wheel: the input the window must not miss
    Press,
    /// Anything else (button release)
    Other,
}

/// Decision taken in the low-level mouse hook, before the system
/// hit-tests the input, for a window letting clicks through (`through`):
/// Some(false) = stop letting them through, now. The hook only switches
/// click-through off; switching on is decided by WM_NCHITTEST.
/// `buttons_down`: buttons held before this input.
pub fn decide_in_hook(
    through: bool,
    pointer: Pointer,
    input: HookInput,
    buttons_down: bool,
) -> Option<bool> {
    if input == HookInput::Other {
        return None;
    }
    decide(through, pointer, buttons_down).filter(|&t| !t)
}

/// Change to make to the low-level mouse hook
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HookAction {
    Install,
    Remove,
}

/// Lifetime of the low-level mouse hook: installed only while some
/// window lets clicks through
#[derive(Debug, Default)]
pub struct HookControl {
    installed: bool,
}

impl HookControl {
    pub fn installed(&self) -> bool {
        self.installed
    }

    /// The hook change to make now that `any_through` windows let clicks
    /// through; the hook is then considered (un)installed
    pub fn update(&mut self, any_through: bool) -> Option<HookAction> {
        if any_through == self.installed {
            return None;
        }
        self.installed = any_through;
        Some(if any_through {
            HookAction::Install
        } else {
            HookAction::Remove
        })
    }

    /// Installing the hook failed (or the system removed it): the next
    /// update installs it again
    pub fn lost(&mut self) {
        self.installed = false;
    }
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

    #[test]
    fn hook_decisions() {
        use HookInput::*;
        use Pointer::*;
        // Entering the input shape: off at once, on a move or a press
        assert_eq!(decide_in_hook(true, InsideInput, Move, false), Some(false));
        assert_eq!(decide_in_hook(true, InsideInput, Press, false), Some(false));
        assert_eq!(decide_in_hook(true, OffClient, Move, false), Some(false));
        // Still outside: stays through
        assert_eq!(decide_in_hook(true, OutsideInput, Move, false), None);
        assert_eq!(decide_in_hook(true, OutsideInput, Press, false), None);
        // The hook never switches click-through on
        assert_eq!(decide_in_hook(false, OutsideInput, Move, false), None);
        assert_eq!(decide_in_hook(false, InsideInput, Press, false), None);
        // Releases and held buttons change nothing
        assert_eq!(decide_in_hook(true, InsideInput, Other, false), None);
        assert_eq!(decide_in_hook(true, InsideInput, Move, true), None);
    }

    #[test]
    fn hook_lifetime() {
        let mut h = HookControl::default();
        assert_eq!(h.update(false), None);
        assert_eq!(h.update(true), Some(HookAction::Install));
        assert!(h.installed());
        assert_eq!(h.update(true), None);
        assert_eq!(h.update(false), Some(HookAction::Remove));
        assert_eq!(h.update(false), None);
        // A lost hook is installed again on the next update
        assert_eq!(h.update(true), Some(HookAction::Install));
        h.lost();
        assert_eq!(h.update(true), Some(HookAction::Install));
    }
}
