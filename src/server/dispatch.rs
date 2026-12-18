//! Core-protocol state transitions and event delivery
//!
//! This module implements the X11 semantics that involve more than one
//! client or more than one window:
//!
//! - per-client event selection and delivery (event masks, propagation,
//!   do-not-propagate, SubstructureNotify on parents, redirection),
//! - window lifecycle events (CreateNotify, MapNotify, UnmapNotify,
//!   DestroyNotify, ConfigureNotify, ReparentNotify, Expose on map),
//! - pointer tracking and crossing (Enter/Leave) events,
//! - input focus and FocusIn/FocusOut generation,
//! - active, passive and implicit grabs,
//! - selections (SelectionClear / SelectionRequest / SelectionNotify),
//! - PropertyNotify, SendEvent and RotateProperties.
//!
//! Events are queued per client in `Server::client_events` as 32-byte
//! little-endian wire events. The listener flushes each client's queue and
//! patches in that client's current sequence number.

use super::{PropertyValue, SelectionInfo, Server, WindowInfo};
use crate::backend::{BackendEvent, BackendWindow};
use crate::protocol::*;
use std::error::Error;

/// ID of the root window. It must not collide with the special values 0
/// (None / PointerWindow) and 1 (PointerRoot / InputFocus).
pub const ROOT_WINDOW_ID: u32 = 0x100;

/// The PointerRoot focus value (also InputFocus for SendEvent)
pub const POINTER_ROOT: Window = Window(XID(1));

/// PropertyNotify state: NewValue
pub const PROPERTY_NEW_VALUE: u8 = 0;
/// PropertyNotify state: Deleted
pub const PROPERTY_DELETED: u8 = 1;

/// AnyModifier for passive grabs
pub const ANY_MODIFIER: u16 = 0x8000;

const BUTTON_STATE_MASK: u16 = 0x1F00;
const MODIFIER_STATE_MASK: u16 = 0x00FF;
/// XKB group in a core state (bits 13-14)
const GROUP_STATE_MASK: u16 = 0x6000;

/// Core event masks (SETofEVENT)
pub mod event_mask {
    pub const KEY_PRESS: u32 = 1 << 0;
    pub const KEY_RELEASE: u32 = 1 << 1;
    pub const BUTTON_PRESS: u32 = 1 << 2;
    pub const BUTTON_RELEASE: u32 = 1 << 3;
    pub const ENTER_WINDOW: u32 = 1 << 4;
    pub const LEAVE_WINDOW: u32 = 1 << 5;
    pub const POINTER_MOTION: u32 = 1 << 6;
    pub const POINTER_MOTION_HINT: u32 = 1 << 7;
    pub const BUTTON1_MOTION: u32 = 1 << 8;
    pub const BUTTON_MOTION: u32 = 1 << 13;
    pub const EXPOSURE: u32 = 1 << 15;
    pub const STRUCTURE_NOTIFY: u32 = 1 << 17;
    pub const RESIZE_REDIRECT: u32 = 1 << 18;
    pub const SUBSTRUCTURE_NOTIFY: u32 = 1 << 19;
    pub const SUBSTRUCTURE_REDIRECT: u32 = 1 << 20;
    pub const FOCUS_CHANGE: u32 = 1 << 21;
    pub const PROPERTY_CHANGE: u32 = 1 << 22;
    pub const OWNER_GRAB_BUTTON: u32 = 1 << 24;

    /// Event types only one client at a time may select on a window
    pub const EXCLUSIVE: u32 = BUTTON_PRESS | RESIZE_REDIRECT | SUBSTRUCTURE_REDIRECT;
}

/// Core event codes
pub mod event_code {
    pub const KEY_PRESS: u8 = 2;
    pub const KEY_RELEASE: u8 = 3;
    pub const BUTTON_PRESS: u8 = 4;
    pub const BUTTON_RELEASE: u8 = 5;
    pub const MOTION_NOTIFY: u8 = 6;
    pub const ENTER_NOTIFY: u8 = 7;
    pub const LEAVE_NOTIFY: u8 = 8;
    pub const FOCUS_IN: u8 = 9;
    pub const FOCUS_OUT: u8 = 10;
    pub const KEYMAP_NOTIFY: u8 = 11;
    pub const EXPOSE: u8 = 12;
    pub const CREATE_NOTIFY: u8 = 16;
    pub const DESTROY_NOTIFY: u8 = 17;
    pub const UNMAP_NOTIFY: u8 = 18;
    pub const MAP_NOTIFY: u8 = 19;
    pub const MAP_REQUEST: u8 = 20;
    pub const REPARENT_NOTIFY: u8 = 21;
    pub const CONFIGURE_NOTIFY: u8 = 22;
    pub const CONFIGURE_REQUEST: u8 = 23;
    pub const GRAVITY_NOTIFY: u8 = 24;
    pub const CIRCULATE_NOTIFY: u8 = 26;
    pub const CIRCULATE_REQUEST: u8 = 27;
    pub const PROPERTY_NOTIFY: u8 = 28;
    pub const SELECTION_CLEAR: u8 = 29;
    pub const SELECTION_REQUEST: u8 = 30;
    pub const SELECTION_NOTIFY: u8 = 31;
    pub const CLIENT_MESSAGE: u8 = 33;
    pub const GENERIC_EVENT: u8 = 35;
}

/// Core error codes used by this module
pub mod error_code {
    pub const BAD_REQUEST: u8 = 1;
    pub const BAD_VALUE: u8 = 2;
    pub const BAD_WINDOW: u8 = 3;
    pub const BAD_MATCH: u8 = 8;
    pub const BAD_ACCESS: u8 = 10;
    pub const BAD_ALLOC: u8 = 11;
    pub const BAD_NAME: u8 = 15;
    pub const BAD_LENGTH: u8 = 16;
}

/// Events requested from the backend for every window: keys, buttons,
/// crossing, motion, exposure, structure and focus changes
pub const BACKEND_EVENT_MASK: u32 = event_mask::KEY_PRESS
    | event_mask::KEY_RELEASE
    | event_mask::BUTTON_PRESS
    | event_mask::BUTTON_RELEASE
    | event_mask::ENTER_WINDOW
    | event_mask::LEAVE_WINDOW
    | event_mask::POINTER_MOTION
    | event_mask::EXPOSURE
    | event_mask::STRUCTURE_NOTIFY
    | event_mask::FOCUS_CHANGE;

/// Reply status of GrabPointer / GrabKeyboard
pub mod grab_status {
    pub const SUCCESS: u8 = 0;
    pub const ALREADY_GRABBED: u8 = 1;
    pub const INVALID_TIME: u8 = 2;
    pub const NOT_VIEWABLE: u8 = 3;
    pub const FROZEN: u8 = 4;
}

/// pointer-mode / keyboard-mode of grab requests
pub const GRAB_MODE_SYNC: u8 = 0;
pub const GRAB_MODE_ASYNC: u8 = 1;

/// Crossing / focus event mode values
pub mod crossing_mode {
    pub const NORMAL: u8 = 0;
    pub const GRAB: u8 = 1;
    pub const UNGRAB: u8 = 2;
    pub const WHILE_GRABBED: u8 = 3;
}

/// Crossing / focus event detail values
mod detail {
    pub const ANCESTOR: u8 = 0;
    pub const VIRTUAL: u8 = 1;
    pub const INFERIOR: u8 = 2;
    pub const NONLINEAR: u8 = 3;
    pub const NONLINEAR_VIRTUAL: u8 = 4;
    pub const POINTER_ROOT: u8 = 6;
    pub const NONE: u8 = 7;
}

/// How an active grab was established
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GrabKind {
    /// GrabPointer / GrabKeyboard
    Active,
    /// Activated passive grab (GrabButton / GrabKey)
    Passive,
    /// Automatic grab started by a ButtonPress delivered normally
    Implicit,
}

/// An active pointer or keyboard grab
#[derive(Debug, Clone)]
pub struct ActiveGrab {
    pub client: u32,
    pub window: Window,
    pub owner_events: bool,
    pub event_mask: u32,
    pub confine_to: Window,
    pub cursor: u32,
    pub time: u32,
    pub kind: GrabKind,
    /// Button or keycode that activated a passive/implicit grab
    pub detail: u8,
    /// Set for grabs established through XInput 2 (XIGrabDevice, XI2
    /// passive grabs, implicit grabs of XI2 ButtonPress selections): events
    /// are reported as XI2 events according to this mask instead of core
    /// events according to `event_mask`
    pub xi2: Option<Xi2GrabMask>,
}

/// The XI2 side of a grab: device and XI2 event mask
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Xi2GrabMask {
    pub deviceid: u16,
    /// XI2 event mask bytes (bit n = XI2 event type n)
    pub mask: Vec<u8>,
}

impl Xi2GrabMask {
    pub fn has(&self, evtype: u16) -> bool {
        self.mask
            .get(evtype as usize / 8)
            .is_some_and(|b| b & (1 << (evtype % 8)) != 0)
    }
}

/// A passive grab registered with GrabButton or GrabKey
#[derive(Debug, Clone)]
pub struct PassiveGrab {
    pub client: u32,
    pub window: Window,
    /// Button or keycode (0 = AnyButton / AnyKey)
    pub detail: u8,
    /// Modifier mask (0x8000 = AnyModifier)
    pub modifiers: u16,
    pub owner_events: bool,
    pub event_mask: u32,
    /// 0 = Synchronous, 1 = Asynchronous
    pub pointer_mode: u8,
    /// 0 = Synchronous, 1 = Asynchronous
    pub keyboard_mode: u8,
    pub confine_to: Window,
    pub cursor: u32,
    /// XI2 passive grab (XIPassiveGrabDevice). Core and XI2 passive grabs
    /// do not conflict with each other.
    pub xi2: Option<Xi2GrabMask>,
}

impl PassiveGrab {
    /// Does this grab trigger for the given button/key and state?
    pub fn matches(&self, detail: u8, state: u16) -> bool {
        (self.detail == 0 || self.detail == detail)
            && (self.modifiers == ANY_MODIFIER || self.modifiers == state & MODIFIER_STATE_MASK)
    }

    /// Do two grabs on the same window overlap (conflict)?
    pub fn overlaps(&self, window: Window, detail: u8, modifiers: u16) -> bool {
        self.window == window
            && (self.detail == 0 || detail == 0 || self.detail == detail)
            && (self.modifiers == ANY_MODIFIER
                || modifiers == ANY_MODIFIER
                || self.modifiers == modifiers)
    }
}

/// A key, button or motion input event in root coordinates
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeviceInput {
    pub code: u8,
    /// Keycode or button (0 for motion)
    pub detail: u8,
    pub time: u32,
    pub root_x: i16,
    pub root_y: i16,
    /// Key/button state before the event
    pub state: u16,
}

/// The core input devices (for freezing)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputDevice {
    Pointer,
    Keyboard,
}

impl InputDevice {
    pub fn other(self) -> InputDevice {
        match self {
            InputDevice::Pointer => InputDevice::Keyboard,
            InputDevice::Keyboard => InputDevice::Pointer,
        }
    }
}

/// Synchronous-grab state of a device (Xorg's `sync.state`)
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FreezeState {
    /// The device is not grabbed
    #[default]
    NotGrabbed,
    /// Grabbed, events processed normally
    Thawed,
    /// AllowEvents(Sync*): freeze after the next reported event
    FreezeNextEvent,
    /// AllowEvents(SyncBoth): freeze both devices after the next event
    FreezeBothNextEvent,
    /// Frozen by a synchronous grab, no triggering event
    FrozenNoEvent,
    /// Frozen after reporting an event (which Replay* can replay)
    FrozenWithEvent,
}

impl FreezeState {
    pub fn is_frozen(self) -> bool {
        matches!(
            self,
            FreezeState::FrozenNoEvent | FreezeState::FrozenWithEvent
        )
    }
}

/// Freeze bookkeeping of one device
#[derive(Debug, Clone, Default)]
pub struct DeviceSync {
    pub state: FreezeState,
    /// Client whose grab of the *other* device froze this device
    /// (pointer-mode / keyboard-mode Synchronous of that grab)
    pub other: Option<u32>,
    /// The event reported when the device froze (for Replay*)
    pub event: Option<DeviceInput>,
}

impl DeviceSync {
    pub fn frozen(&self) -> bool {
        self.other.is_some() || self.state.is_frozen()
    }
}

/// Where a device event came from
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum InputOrigin {
    /// A backend (native) input event; the state comes with the event
    #[default]
    Backend,
    /// XTEST FakeInput / pointer warps: state and position are taken from
    /// the server when the event is processed (after earlier queued events)
    Xtest,
}

/// An input event held back while its device is frozen. The event is
/// processed as a whole when the device thaws: XKB state update, XI2 raw
/// events, core and XI2 delivery all happen together, in arrival order.
#[derive(Debug, Clone, Copy)]
pub struct QueuedInput {
    pub device: InputDevice,
    /// Window the backend reported the event for (pointer events)
    pub base: Window,
    pub input: DeviceInput,
    pub origin: InputOrigin,
}

/// Synchronous grab state of both devices and the frozen-event queue
#[derive(Debug, Default)]
pub struct SyncState {
    pub pointer: DeviceSync,
    pub keyboard: DeviceSync,
    pub queue: std::collections::VecDeque<QueuedInput>,
    /// Set while queued events are replayed (prevents re-entrant replay)
    replaying: bool,
}

/// AllowEvents actions
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AllowAction {
    Thaw,
    FreezeNext,
    ThawBoth,
    FreezeBoth,
    Replay,
}

/// Parameters shared by the Enter/Leave events of one pointer transition
#[derive(Debug, Clone, Copy)]
struct Crossing {
    rx: i16,
    ry: i16,
    time: u32,
    state: u16,
    mode: u8,
}

/// Window attributes from a CreateWindow / ChangeWindowAttributes value list
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WindowAttributes {
    /// background-pixmap (0 = None, 1 = ParentRelative)
    pub background_pixmap: Option<u32>,
    pub background_pixel: Option<u32>,
    pub border_pixel: Option<u32>,
    /// border-pixmap (0 = CopyFromParent)
    pub border_pixmap: Option<u32>,
    pub bit_gravity: Option<u8>,
    pub win_gravity: Option<u8>,
    pub backing_store: Option<u8>,
    pub override_redirect: Option<bool>,
    pub save_under: Option<bool>,
    pub event_mask: Option<u32>,
    pub do_not_propagate_mask: Option<u32>,
    pub colormap: Option<u32>,
    pub cursor: Option<u32>,
}

impl WindowAttributes {
    /// Parse a little-endian window attribute value list
    pub fn parse(value_mask: u32, values: &[u8]) -> Self {
        let mut attrs = WindowAttributes::default();
        let mut offset = 0;
        for bit in 0..15 {
            if value_mask & (1 << bit) == 0 {
                continue;
            }
            if offset + 4 > values.len() {
                break;
            }
            let v = u32::from_le_bytes([
                values[offset],
                values[offset + 1],
                values[offset + 2],
                values[offset + 3],
            ]);
            offset += 4;
            match bit {
                0 => attrs.background_pixmap = Some(v),
                1 => attrs.background_pixel = Some(v),
                2 => attrs.border_pixmap = Some(v),
                3 => attrs.border_pixel = Some(v),
                4 => attrs.bit_gravity = Some(v as u8),
                5 => attrs.win_gravity = Some(v as u8),
                6 => attrs.backing_store = Some(v as u8),
                9 => attrs.override_redirect = Some(v & 0xFF != 0),
                10 => attrs.save_under = Some(v & 0xFF != 0),
                11 => attrs.event_mask = Some(v),
                12 => attrs.do_not_propagate_mask = Some(v),
                13 => attrs.colormap = Some(v),
                14 => attrs.cursor = Some(v),
                _ => {} // backing-planes/pixel
            }
        }
        attrs
    }
}

/// Changes from a ConfigureWindow value list
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct WindowChanges {
    pub x: Option<i16>,
    pub y: Option<i16>,
    pub width: Option<u16>,
    pub height: Option<u16>,
    pub border_width: Option<u16>,
    pub sibling: Option<Window>,
    /// 0=Above, 1=Below, 2=TopIf, 3=BottomIf, 4=Opposite
    pub stack_mode: Option<u8>,
}

impl WindowChanges {
    /// Parse a little-endian ConfigureWindow value list
    pub fn parse(value_mask: u16, values: &[u8]) -> Self {
        let mut changes = WindowChanges::default();
        let mut offset = 0;
        for bit in 0..7 {
            if value_mask & (1 << bit) == 0 {
                continue;
            }
            if offset + 4 > values.len() {
                break;
            }
            let v = u32::from_le_bytes([
                values[offset],
                values[offset + 1],
                values[offset + 2],
                values[offset + 3],
            ]);
            offset += 4;
            match bit {
                0 => changes.x = Some(v as i16),
                1 => changes.y = Some(v as i16),
                2 => changes.width = Some(v as u16),
                3 => changes.height = Some(v as u16),
                4 => changes.border_width = Some(v as u16),
                5 => changes.sibling = Some(Window::new(v)),
                _ => changes.stack_mode = Some(v as u8),
            }
        }
        changes
    }

    /// The ConfigureWindow value-mask corresponding to the set fields
    pub fn value_mask(&self) -> u16 {
        let mut mask = 0;
        if self.x.is_some() {
            mask |= 0x01;
        }
        if self.y.is_some() {
            mask |= 0x02;
        }
        if self.width.is_some() {
            mask |= 0x04;
        }
        if self.height.is_some() {
            mask |= 0x08;
        }
        if self.border_width.is_some() {
            mask |= 0x10;
        }
        if self.sibling.is_some() {
            mask |= 0x20;
        }
        if self.stack_mode.is_some() {
            mask |= 0x40;
        }
        mask
    }
}

/// Result of a GetProperty request
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PropertyReply {
    pub format: u8,
    pub type_: Atom,
    pub bytes_after: u32,
    pub data: Vec<u8>,
}

// ---------------------------------------------------------------------------
// Event encoding (little-endian wire format, sequence filled in at send time)
// ---------------------------------------------------------------------------

/// A 32-byte wire event
pub type EventBytes = [u8; 32];

fn put_u16(buf: &mut EventBytes, offset: usize, v: u16) {
    buf[offset..offset + 2].copy_from_slice(&v.to_le_bytes());
}

fn put_i16(buf: &mut EventBytes, offset: usize, v: i16) {
    buf[offset..offset + 2].copy_from_slice(&v.to_le_bytes());
}

fn put_u32(buf: &mut EventBytes, offset: usize, v: u32) {
    buf[offset..offset + 4].copy_from_slice(&v.to_le_bytes());
}

fn win(w: Window) -> u32 {
    w.id().get()
}

/// Encode a KeyPress/KeyRelease/ButtonPress/ButtonRelease/MotionNotify event
#[allow(clippy::too_many_arguments)]
pub fn encode_device_event(
    code: u8,
    detail: u8,
    time: u32,
    root: Window,
    event: Window,
    child: Window,
    root_x: i16,
    root_y: i16,
    event_x: i16,
    event_y: i16,
    state: u16,
) -> EventBytes {
    let mut b = [0u8; 32];
    b[0] = code;
    b[1] = detail;
    put_u32(&mut b, 4, time);
    put_u32(&mut b, 8, win(root));
    put_u32(&mut b, 12, win(event));
    put_u32(&mut b, 16, win(child));
    put_i16(&mut b, 20, root_x);
    put_i16(&mut b, 22, root_y);
    put_i16(&mut b, 24, event_x);
    put_i16(&mut b, 26, event_y);
    put_u16(&mut b, 28, state);
    b[30] = 1; // same-screen
    b
}

/// Encode an EnterNotify/LeaveNotify event
#[allow(clippy::too_many_arguments)]
pub fn encode_crossing_event(
    code: u8,
    detail: u8,
    time: u32,
    root: Window,
    event: Window,
    child: Window,
    root_x: i16,
    root_y: i16,
    event_x: i16,
    event_y: i16,
    state: u16,
    mode: u8,
    same_screen_focus: u8,
) -> EventBytes {
    let mut b = encode_device_event(
        code, detail, time, root, event, child, root_x, root_y, event_x, event_y, state,
    );
    b[30] = mode;
    b[31] = same_screen_focus;
    b
}

/// Encode a FocusIn/FocusOut event
pub fn encode_focus_event(code: u8, detail: u8, event: Window, mode: u8) -> EventBytes {
    let mut b = [0u8; 32];
    b[0] = code;
    b[1] = detail;
    put_u32(&mut b, 4, win(event));
    b[8] = mode;
    b
}

/// Encode an Expose event
pub fn encode_expose_event(
    window: Window,
    x: u16,
    y: u16,
    width: u16,
    height: u16,
    count: u16,
) -> EventBytes {
    let mut b = [0u8; 32];
    b[0] = event_code::EXPOSE;
    put_u32(&mut b, 4, win(window));
    put_u16(&mut b, 8, x);
    put_u16(&mut b, 10, y);
    put_u16(&mut b, 12, width);
    put_u16(&mut b, 14, height);
    put_u16(&mut b, 16, count);
    b
}

/// Encode a CreateNotify event
#[allow(clippy::too_many_arguments)]
pub fn encode_create_notify(
    parent: Window,
    window: Window,
    x: i16,
    y: i16,
    width: u16,
    height: u16,
    border_width: u16,
    override_redirect: bool,
) -> EventBytes {
    let mut b = [0u8; 32];
    b[0] = event_code::CREATE_NOTIFY;
    put_u32(&mut b, 4, win(parent));
    put_u32(&mut b, 8, win(window));
    put_i16(&mut b, 12, x);
    put_i16(&mut b, 14, y);
    put_u16(&mut b, 16, width);
    put_u16(&mut b, 18, height);
    put_u16(&mut b, 20, border_width);
    b[22] = override_redirect as u8;
    b
}

/// Encode a DestroyNotify event
pub fn encode_destroy_notify(event: Window, window: Window) -> EventBytes {
    let mut b = [0u8; 32];
    b[0] = event_code::DESTROY_NOTIFY;
    put_u32(&mut b, 4, win(event));
    put_u32(&mut b, 8, win(window));
    b
}

/// Encode an UnmapNotify event
pub fn encode_unmap_notify(event: Window, window: Window, from_configure: bool) -> EventBytes {
    let mut b = [0u8; 32];
    b[0] = event_code::UNMAP_NOTIFY;
    put_u32(&mut b, 4, win(event));
    put_u32(&mut b, 8, win(window));
    b[12] = from_configure as u8;
    b
}

/// Encode a GravityNotify event (`x`, `y`: the window's new position in
/// its parent)
pub fn encode_gravity_notify(event: Window, window: Window, x: i16, y: i16) -> EventBytes {
    let mut b = [0u8; 32];
    b[0] = event_code::GRAVITY_NOTIFY;
    put_u32(&mut b, 4, win(event));
    put_u32(&mut b, 8, win(window));
    put_i16(&mut b, 12, x);
    put_i16(&mut b, 14, y);
    b
}

/// Offset applied by a gravity when a window's interior is resized from
/// `old` to `new` (width, height): where its old contents go in it
/// (bit-gravity), or how much its children move (win-gravity). `fixed` is
/// the offset that keeps them in place on the screen (Static gravity): the
/// old interior origin minus the new one. None for gravity 0 (Forget for
/// bit-gravity, Unmap for win-gravity).
pub(crate) fn gravity_offset(
    gravity: u8,
    old: (u16, u16),
    new: (u16, u16),
    fixed: (i32, i32),
) -> Option<(i32, i32)> {
    let (dw, dh) = (new.0 as i32 - old.0 as i32, new.1 as i32 - old.1 as i32);
    if gravity == 10 {
        return Some(fixed);
    }
    let x = match gravity {
        0 => return None,
        1 | 4 | 7 => 0,
        2 | 5 | 8 => dw / 2,
        _ => dw,
    };
    let y = match gravity {
        1..=3 => 0,
        4..=6 => dh / 2,
        _ => dh,
    };
    Some((x, y))
}

/// Static-gravity offset of a window configured from `old` to `new`: the
/// old interior origin minus the new one (parent coordinates)
pub(crate) fn static_offset(old: &WindowInfo, new: &WindowInfo) -> (i32, i32) {
    let (obw, nbw) = (old.border_width as i32, new.border_width as i32);
    (
        (old.x as i32 + obw) - (new.x as i32 + nbw),
        (old.y as i32 + obw) - (new.y as i32 + nbw),
    )
}

/// Encode a MapNotify event
pub fn encode_map_notify(event: Window, window: Window, override_redirect: bool) -> EventBytes {
    let mut b = [0u8; 32];
    b[0] = event_code::MAP_NOTIFY;
    put_u32(&mut b, 4, win(event));
    put_u32(&mut b, 8, win(window));
    b[12] = override_redirect as u8;
    b
}

/// Encode a MapRequest event
pub fn encode_map_request(parent: Window, window: Window) -> EventBytes {
    let mut b = [0u8; 32];
    b[0] = event_code::MAP_REQUEST;
    put_u32(&mut b, 4, win(parent));
    put_u32(&mut b, 8, win(window));
    b
}

/// Encode a ReparentNotify event
pub fn encode_reparent_notify(
    event: Window,
    window: Window,
    parent: Window,
    x: i16,
    y: i16,
    override_redirect: bool,
) -> EventBytes {
    let mut b = [0u8; 32];
    b[0] = event_code::REPARENT_NOTIFY;
    put_u32(&mut b, 4, win(event));
    put_u32(&mut b, 8, win(window));
    put_u32(&mut b, 12, win(parent));
    put_i16(&mut b, 16, x);
    put_i16(&mut b, 18, y);
    b[20] = override_redirect as u8;
    b
}

/// Encode a ConfigureNotify event
#[allow(clippy::too_many_arguments)]
pub fn encode_configure_notify(
    event: Window,
    window: Window,
    above_sibling: Window,
    x: i16,
    y: i16,
    width: u16,
    height: u16,
    border_width: u16,
    override_redirect: bool,
) -> EventBytes {
    let mut b = [0u8; 32];
    b[0] = event_code::CONFIGURE_NOTIFY;
    put_u32(&mut b, 4, win(event));
    put_u32(&mut b, 8, win(window));
    put_u32(&mut b, 12, win(above_sibling));
    put_i16(&mut b, 16, x);
    put_i16(&mut b, 18, y);
    put_u16(&mut b, 20, width);
    put_u16(&mut b, 22, height);
    put_u16(&mut b, 24, border_width);
    b[26] = override_redirect as u8;
    b
}

/// Encode a ConfigureRequest event
#[allow(clippy::too_many_arguments)]
pub fn encode_configure_request(
    stack_mode: u8,
    parent: Window,
    window: Window,
    sibling: Window,
    x: i16,
    y: i16,
    width: u16,
    height: u16,
    border_width: u16,
    value_mask: u16,
) -> EventBytes {
    let mut b = [0u8; 32];
    b[0] = event_code::CONFIGURE_REQUEST;
    b[1] = stack_mode;
    put_u32(&mut b, 4, win(parent));
    put_u32(&mut b, 8, win(window));
    put_u32(&mut b, 12, win(sibling));
    put_i16(&mut b, 16, x);
    put_i16(&mut b, 18, y);
    put_u16(&mut b, 20, width);
    put_u16(&mut b, 22, height);
    put_u16(&mut b, 24, border_width);
    put_u16(&mut b, 26, value_mask);
    b
}

/// Encode a PropertyNotify event
/// Encode a CirculateNotify (request = false) or CirculateRequest (true).
/// `event` is the event window (CirculateNotify) or the parent
/// (CirculateRequest); place 0 = PlaceOnTop, 1 = PlaceOnBottom.
pub fn encode_circulate_event(
    request: bool,
    event: Window,
    window: Window,
    place: u8,
) -> EventBytes {
    let mut b = [0u8; 32];
    b[0] = if request {
        event_code::CIRCULATE_REQUEST
    } else {
        event_code::CIRCULATE_NOTIFY
    };
    put_u32(&mut b, 4, win(event));
    put_u32(&mut b, 8, win(window));
    b[16] = place;
    b
}

pub fn encode_property_notify(window: Window, atom: Atom, time: u32, state: u8) -> EventBytes {
    let mut b = [0u8; 32];
    b[0] = event_code::PROPERTY_NOTIFY;
    put_u32(&mut b, 4, win(window));
    put_u32(&mut b, 8, atom.get());
    put_u32(&mut b, 12, time);
    b[16] = state;
    b
}

/// Encode a SelectionClear event
pub fn encode_selection_clear(time: u32, owner: Window, selection: Atom) -> EventBytes {
    let mut b = [0u8; 32];
    b[0] = event_code::SELECTION_CLEAR;
    put_u32(&mut b, 4, time);
    put_u32(&mut b, 8, win(owner));
    put_u32(&mut b, 12, selection.get());
    b
}

/// Encode a SelectionRequest event
pub fn encode_selection_request(
    time: u32,
    owner: Window,
    requestor: Window,
    selection: Atom,
    target: Atom,
    property: Atom,
) -> EventBytes {
    let mut b = [0u8; 32];
    b[0] = event_code::SELECTION_REQUEST;
    put_u32(&mut b, 4, time);
    put_u32(&mut b, 8, win(owner));
    put_u32(&mut b, 12, win(requestor));
    put_u32(&mut b, 16, selection.get());
    put_u32(&mut b, 20, target.get());
    put_u32(&mut b, 24, property.get());
    b
}

/// Encode a SelectionNotify event
pub fn encode_selection_notify(
    time: u32,
    requestor: Window,
    selection: Atom,
    target: Atom,
    property: Atom,
) -> EventBytes {
    let mut b = [0u8; 32];
    b[0] = event_code::SELECTION_NOTIFY;
    put_u32(&mut b, 4, time);
    put_u32(&mut b, 8, win(requestor));
    put_u32(&mut b, 12, selection.get());
    put_u32(&mut b, 16, target.get());
    put_u32(&mut b, 20, property.get());
    b
}

/// State bit for a pointer button (Button1Mask = 0x100 ...)
fn button_bit(button: u8) -> u16 {
    if (1..=5).contains(&button) {
        0x80 << button
    } else {
        0
    }
}

/// Event mask that selects a MotionNotify generated with the given state
fn motion_mask(state: u16) -> u32 {
    let mut mask = event_mask::POINTER_MOTION;
    if state & BUTTON_STATE_MASK != 0 {
        mask |= event_mask::BUTTON_MOTION;
        for i in 0..5 {
            if state & (0x100 << i) != 0 {
                mask |= event_mask::BUTTON1_MOTION << i;
            }
        }
    }
    mask
}

fn clamp_i16(v: i32) -> i16 {
    v.clamp(i16::MIN as i32, i16::MAX as i32) as i16
}

/// The XI2 event type (= core event code) of a core device event mask
fn xi2_type_for_mask(mask: u32) -> u16 {
    let code = if mask & event_mask::KEY_PRESS != 0 {
        event_code::KEY_PRESS
    } else if mask & event_mask::KEY_RELEASE != 0 {
        event_code::KEY_RELEASE
    } else if mask & event_mask::BUTTON_PRESS != 0 {
        event_code::BUTTON_PRESS
    } else if mask & event_mask::BUTTON_RELEASE != 0 {
        event_code::BUTTON_RELEASE
    } else {
        event_code::MOTION_NOTIFY
    };
    code as u16
}

fn is_input_event(code: u8) -> bool {
    (event_code::KEY_PRESS..=event_code::KEYMAP_NOTIFY).contains(&code)
}

impl Server {
    // -----------------------------------------------------------------------
    // Time
    // -----------------------------------------------------------------------

    /// Current server time in milliseconds.
    ///
    /// This is the maximum of the server's own clock and the latest backend
    /// event timestamp, so it never goes backwards relative to timestamps
    /// that clients have seen in events.
    pub fn server_time(&mut self) -> u32 {
        let now = self.start_instant.elapsed().as_millis() as u32;
        if now > self.last_time {
            self.last_time = now;
        }
        self.last_time
    }

    fn note_time(&mut self, time: u32) {
        if time > self.last_time {
            self.last_time = time;
        }
    }

    // -----------------------------------------------------------------------
    // Event queues
    // -----------------------------------------------------------------------

    /// Queue an event for a client. Events for disconnected clients are dropped.
    pub(crate) fn queue_event(&mut self, client: u32, event: EventBytes) {
        if !self.live_clients.contains(&client) {
            return;
        }
        self.client_events
            .entry(client)
            .or_default()
            .push(event.to_vec());
    }

    /// Take all events queued for a client
    pub fn take_client_events(&mut self, client: u32) -> Vec<Vec<u8>> {
        self.client_events.remove(&client).unwrap_or_default()
    }

    /// Clients that selected any of `mask` on `window` (sorted)
    pub(crate) fn selecting_clients(&self, window: Window, mask: u32) -> Vec<u32> {
        let mut clients: Vec<u32> = self
            .window_info
            .get(&window)
            .map(|info| {
                info.client_masks
                    .iter()
                    .filter(|(_, &m)| m & mask != 0)
                    .map(|(&c, _)| c)
                    .collect()
            })
            .unwrap_or_default();
        clients.sort_unstable();
        clients
    }

    /// XI2 takes precedence over core events: a client that selected the
    /// XI2 event type `xi_type` on `window` does not receive the equivalent
    /// core event on that window. XI2 event types 2..=10 (KeyPress ..
    /// FocusOut) equal the core event codes.
    fn xi2_takes_precedence(&self, window: Window, client: u32, xi_type: u16) -> bool {
        super::extensions::xi2_selected(self, window, client, xi_type)
    }

    /// Clients that selected `mask` on `window` and receive the core event
    /// with code `code` there (XI2 precedence applied)
    fn core_selectors(&self, window: Window, mask: u32, code: u16) -> Vec<u32> {
        let mut clients = self.selecting_clients(window, mask);
        clients.retain(|&c| !self.xi2_takes_precedence(window, c, code));
        clients
    }

    fn client_mask(&self, window: Window, client: u32) -> u32 {
        self.window_info
            .get(&window)
            .and_then(|info| info.client_masks.get(&client).copied())
            .unwrap_or(0)
    }

    /// Deliver an event to every client that selected any of `mask` on `window`.
    /// Returns true if at least one client received it.
    ///
    /// This is the generic helper for extension events as well.
    pub(crate) fn deliver_to_selectors(
        &mut self,
        window: Window,
        mask: u32,
        event: EventBytes,
    ) -> bool {
        let clients = self.selecting_clients(window, mask);
        for &client in &clients {
            self.queue_event(client, event);
        }
        !clients.is_empty()
    }

    /// Deliver a structure event: StructureNotify on the window itself and
    /// SubstructureNotify on its parent. `build` receives the event window.
    fn notify_structure(&mut self, window: Window, build: impl Fn(Window) -> EventBytes) {
        self.deliver_to_selectors(window, event_mask::STRUCTURE_NOTIFY, build(window));
        if let Some(parent) = self.parent_of(window) {
            self.deliver_to_selectors(parent, event_mask::SUBSTRUCTURE_NOTIFY, build(parent));
        }
    }

    // -----------------------------------------------------------------------
    // Window tree helpers
    // -----------------------------------------------------------------------

    /// Does the window exist (including the root)?
    pub fn window_exists(&self, window: Window) -> bool {
        self.window_info.contains_key(&window)
    }

    /// Parent of a window (None for the root or unknown windows)
    pub fn parent_of(&self, window: Window) -> Option<Window> {
        if window == self.root_window {
            return None;
        }
        self.window_info
            .get(&window)
            .map(|info| info.parent)
            .filter(|p| *p != Window::NONE)
    }

    /// Is `window` a strict inferior (descendant) of `ancestor`?
    pub fn is_inferior(&self, ancestor: Window, window: Window) -> bool {
        let mut current = window;
        let mut guard = 0;
        while let Some(parent) = self.parent_of(current) {
            if parent == ancestor {
                return true;
            }
            current = parent;
            guard += 1;
            if guard > 4096 {
                break;
            }
        }
        false
    }

    /// Ancestors of a window, closest first (parent ... root)
    fn ancestors_of(&self, window: Window) -> Vec<Window> {
        let mut result = Vec::new();
        let mut current = window;
        while let Some(parent) = self.parent_of(current) {
            result.push(parent);
            current = parent;
            if result.len() > 4096 {
                break;
            }
        }
        result
    }

    /// Is the window viewable (it and all its ancestors are mapped)?
    pub fn is_viewable(&self, window: Window) -> bool {
        let mut current = window;
        for _ in 0..4096 {
            let Some(info) = self.window_info.get(&current) else {
                return false;
            };
            if !info.mapped {
                return false;
            }
            if current == self.root_window {
                return true;
            }
            current = info.parent;
        }
        false
    }

    /// Map state of a window as reported by GetWindowAttributes
    pub fn map_state(&self, window: Window) -> MapState {
        match self.window_info.get(&window) {
            Some(info) if info.mapped => {
                if self.is_viewable(window) {
                    MapState::Viewable
                } else {
                    MapState::Unviewable
                }
            }
            _ => MapState::Unmapped,
        }
    }

    /// Absolute (root) coordinates of the window's origin (inside its border)
    pub fn window_origin(&self, window: Window) -> (i32, i32) {
        let mut x = 0i32;
        let mut y = 0i32;
        let mut current = window;
        for _ in 0..4096 {
            if current == self.root_window {
                break;
            }
            let Some(info) = self.window_info.get(&current) else {
                break;
            };
            x += info.x as i32 + info.border_width as i32;
            y += info.y as i32 + info.border_width as i32;
            current = info.parent;
        }
        (x, y)
    }

    /// Children of a window in stacking order (bottom-most first)
    pub fn get_children(&self, parent: Window) -> Vec<Window> {
        self.children.get(&parent).cloned().unwrap_or_default()
    }

    /// Topmost mapped child of `parent` whose outer rectangle contains the
    /// point (x, y) given in `parent`'s coordinate space
    fn child_containing(&self, parent: Window, x: i32, y: i32) -> Option<Window> {
        let children = self.children.get(&parent)?;
        children.iter().rev().copied().find(|child| {
            self.window_info.get(child).is_some_and(|info| {
                let w = info.width as i32 + 2 * info.border_width as i32;
                let h = info.height as i32 + 2 * info.border_width as i32;
                let bw = info.border_width as i32;
                info.mapped
                    && x >= info.x as i32
                    && y >= info.y as i32
                    && x < info.x as i32 + w
                    && y < info.y as i32 + h
                    && self.ext.shape_contains_input(
                        child.id().get(),
                        x - info.x as i32 - bw,
                        y - info.y as i32 - bw,
                    )
            })
        })
    }

    /// Deepest viewable window at a root position, starting the descent at
    /// `start` (which is returned if no mapped child contains the point)
    pub fn deepest_window_at(&self, start: Window, root_x: i32, root_y: i32) -> Window {
        let mut current = start;
        for _ in 0..4096 {
            let (ox, oy) = self.window_origin(current);
            match self.child_containing(current, root_x - ox, root_y - oy) {
                Some(child) => current = child,
                None => break,
            }
        }
        current
    }

    /// The child of `ancestor` on the path to `window` (None if `window` is
    /// `ancestor` or not one of its inferiors)
    fn child_toward(&self, ancestor: Window, window: Window) -> Window {
        let mut current = window;
        while let Some(parent) = self.parent_of(current) {
            if parent == ancestor {
                return current;
            }
            current = parent;
        }
        Window::NONE
    }

    /// Windows strictly between `upper` and its inferior `lower`, top-down
    fn path_between(&self, upper: Window, lower: Window) -> Vec<Window> {
        let mut path: Vec<Window> = self
            .ancestors_of(lower)
            .into_iter()
            .take_while(|w| *w != upper)
            .collect();
        path.reverse();
        path
    }

    /// Closest common ancestor of two windows
    fn common_ancestor(&self, a: Window, b: Window) -> Window {
        let mut a_chain = vec![a];
        a_chain.extend(self.ancestors_of(a));
        let mut current = b;
        loop {
            if a_chain.contains(&current) {
                return current;
            }
            match self.parent_of(current) {
                Some(p) => current = p,
                None => return self.root_window,
            }
        }
    }

    fn subtree_preorder(&self, window: Window) -> Vec<Window> {
        let mut result = Vec::new();
        let mut stack = vec![window];
        while let Some(w) = stack.pop() {
            result.push(w);
            if let Some(children) = self.children.get(&w) {
                stack.extend(children.iter().rev().copied());
            }
        }
        result
    }

    fn subtree_postorder(&self, window: Window) -> Vec<Window> {
        let mut result = self.subtree_preorder(window);
        result.reverse();
        result
    }

    /// Translate coordinates from one window's coordinate space to another.
    ///
    /// Returns (dst_x, dst_y, child) where child is the mapped child of
    /// dst_window containing the point, or Window::NONE.
    pub fn translate_coordinates(
        &self,
        src_window: Window,
        dst_window: Window,
        src_x: i16,
        src_y: i16,
    ) -> (i16, i16, Window) {
        let (sx, sy) = self.window_origin(src_window);
        let (dx, dy) = self.window_origin(dst_window);
        let dst_x = src_x as i32 + sx - dx;
        let dst_y = src_y as i32 + sy - dy;
        let child = self
            .child_containing(dst_window, dst_x, dst_y)
            .unwrap_or(Window::NONE);
        (clamp_i16(dst_x), clamp_i16(dst_y), child)
    }

    /// Client that created a window (0 for server-owned windows)
    pub fn window_owner(&self, window: Window) -> u32 {
        self.window_info.get(&window).map(|i| i.owner).unwrap_or(0)
    }

    // -----------------------------------------------------------------------
    // Window lifecycle
    // -----------------------------------------------------------------------

    /// Create a window on behalf of `client`
    #[allow(clippy::too_many_arguments)]
    pub fn create_window(
        &mut self,
        client: u32,
        window: Window,
        parent: Window,
        x: i16,
        y: i16,
        width: u16,
        height: u16,
        border_width: u16,
        class: WindowClass,
        _visual: VisualID,
        attrs: &WindowAttributes,
    ) -> Result<(), Box<dyn Error + Send + Sync>> {
        let class = match class {
            WindowClass::CopyFromParent => self
                .window_info
                .get(&parent)
                .map(|i| i.class)
                .unwrap_or(WindowClass::InputOutput),
            other => other,
        };

        let parent_backend = if parent == self.root_window {
            self.root_backend_window
        } else {
            self.windows.get(&parent).copied()
        };

        // The server delivers core and XI2 events itself from the clients'
        // selections (which change over time: ChangeWindowAttributes,
        // XISelectEvents), so the backend reports every input event
        let event_mask = BACKEND_EVENT_MASK;
        let params = crate::backend::WindowParams {
            parent: parent_backend,
            x,
            y,
            width,
            height,
            border_width,
            class,
            background_pixel: attrs.background_pixel,
            border_pixel: self.initial_border_pixel(parent, attrs),
            event_mask,
            override_redirect: attrs.override_redirect.unwrap_or(false),
        };

        let params_border_pixel = params.border_pixel;
        let backend_window = self.backend.create_window(params)?;
        log::info!(
            "Created window 0x{:08x} -> backend {:?}",
            window.id().0,
            backend_window
        );
        self.windows.insert(window, backend_window);
        self.backend_to_x11.insert(backend_window, window);

        let mut info = WindowInfo::new(parent, x, y, width, height, border_width);
        info.owner = client;
        info.class = class;
        info.border_pixel = params_border_pixel;
        self.window_info.insert(window, info);
        self.children.entry(parent).or_default().push(window);
        self.apply_window_attributes(window, client, attrs)?;
        self.inherit_border_pixmap(window, attrs)?;

        let override_redirect = attrs.override_redirect.unwrap_or(false);
        self.deliver_to_selectors(
            parent,
            event_mask::SUBSTRUCTURE_NOTIFY,
            encode_create_notify(
                parent,
                window,
                x,
                y,
                width,
                height,
                border_width,
                override_redirect,
            ),
        );
        Ok(())
    }

    /// Check whether `client` may select `mask` on `window`: ButtonPress,
    /// SubstructureRedirect and ResizeRedirect can be selected by only one
    /// client at a time.
    pub fn check_event_mask_access(&self, window: Window, client: u32, mask: u32) -> bool {
        let Some(info) = self.window_info.get(&window) else {
            return true;
        };
        !info
            .client_masks
            .iter()
            .any(|(&c, &m)| c != client && m & mask & event_mask::EXCLUSIVE != 0)
    }

    /// Set the event mask a client selected on a window
    pub fn set_client_event_mask(&mut self, window: Window, client: u32, mask: u32) {
        if let Some(info) = self.window_info.get_mut(&window) {
            if mask == 0 {
                info.client_masks.remove(&client);
            } else {
                info.client_masks.insert(client, mask);
            }
            info.recompute_event_mask();
            log::debug!(
                "Window 0x{:x}: client {} event_mask=0x{:x} (all=0x{:x})",
                window.id().get(),
                client,
                mask,
                info.event_mask
            );
        }
    }

    /// Apply window attributes (ChangeWindowAttributes / CreateWindow)
    pub fn apply_window_attributes(
        &mut self,
        window: Window,
        client: u32,
        attrs: &WindowAttributes,
    ) -> Result<(), Box<dyn Error + Send + Sync>> {
        if let Some(info) = self.window_info.get_mut(&window) {
            if let Some(v) = attrs.bit_gravity {
                info.bit_gravity = v;
            }
            if let Some(v) = attrs.win_gravity {
                info.win_gravity = v;
            }
            if let Some(v) = attrs.backing_store {
                info.backing_store = v;
            }
            if let Some(v) = attrs.override_redirect {
                info.override_redirect = v;
            }
            if let Some(v) = attrs.save_under {
                info.save_under = v;
            }
            if let Some(v) = attrs.do_not_propagate_mask {
                info.do_not_propagate_mask = v;
            }
            if let Some(v) = attrs.colormap {
                info.colormap = if v == 0 { 0x20 } else { v };
            }
        } else {
            return Ok(());
        }
        if let Some(pixel) = attrs.border_pixel {
            let border = self.window_info.get_mut(&window).and_then(|info| {
                (info.border_pixel != Some(pixel)).then(|| {
                    info.border_pixel = Some(pixel);
                    info.border_pixmap = None;
                    info.border_width
                })
            });
            if let (Some(width), Some(&bw)) = (border, self.windows.get(&window)) {
                self.backend.set_window_border(bw, width, Some(pixel))?;
            }
        }
        if let (Some(pixmap), None) = (attrs.border_pixmap, attrs.border_pixel) {
            self.set_border_pixmap(window, pixmap)?;
        }
        self.apply_window_background(window, attrs)?;
        if let Some(mask) = attrs.event_mask {
            self.set_client_event_mask(window, client, mask);
        }
        if let Some(cursor) = attrs.cursor {
            self.set_window_cursor(window, cursor)?;
        }
        Ok(())
    }

    /// Client holding SubstructureRedirect on `parent`, other than `requester`
    fn redirect_client(&self, parent: Window, requester: u32) -> Option<u32> {
        self.window_info
            .get(&parent)?
            .client_masks
            .iter()
            .find(|(&c, &m)| c != requester && m & event_mask::SUBSTRUCTURE_REDIRECT != 0)
            .map(|(&c, _)| c)
    }

    /// Send Expose for every viewable InputOutput window in the subtree
    fn expose_subtree(&mut self, window: Window) {
        for w in self.subtree_preorder(window) {
            if !self.is_viewable(w) {
                continue;
            }
            let Some(info) = self.window_info.get(&w) else {
                continue;
            };
            if info.class == WindowClass::InputOnly {
                continue;
            }
            let event = encode_expose_event(w, 0, 0, info.width, info.height, 0);
            self.deliver_to_selectors(w, event_mask::EXPOSURE, event);
        }
    }

    /// Map a window (MapWindow on behalf of `client`).
    ///
    /// If another client selected SubstructureRedirect on the parent and the
    /// window is not override-redirect, a MapRequest is sent to that client
    /// instead. Otherwise the window is mapped, MapNotify is generated and
    /// Expose is sent for every window that became viewable.
    pub fn map_window(
        &mut self,
        window: Window,
        client: u32,
    ) -> Result<(), Box<dyn Error + Send + Sync>> {
        let Some(info) = self.window_info.get(&window) else {
            return Ok(());
        };
        if window == self.root_window || info.mapped {
            return Ok(());
        }
        let parent = info.parent;
        let override_redirect = info.override_redirect;

        if !override_redirect {
            if let Some(wm) = self.redirect_client(parent, client) {
                self.queue_event(wm, encode_map_request(parent, window));
                return Ok(());
            }
        }

        if let Some(&backend_window) = self.windows.get(&window) {
            // COMPOSITE: redirected windows are rendered off-screen
            if !super::extensions::composite::map_hidden(self, window) {
                self.backend.map_window(backend_window)?;
            }
        }
        if let Some(info) = self.window_info.get_mut(&window) {
            info.mapped = true;
        }
        super::extensions::composite::window_mapped(self, window);
        super::extensions::window_shape_reapply(self, window);
        self.notify_structure(window, |ev| {
            encode_map_notify(ev, window, override_redirect)
        });
        if self.is_viewable(window) {
            self.expose_subtree(window);
        }
        Ok(())
    }

    /// Map all unmapped children of a window (MapSubwindows), top-most first
    pub fn map_subwindows(
        &mut self,
        window: Window,
        client: u32,
    ) -> Result<(), Box<dyn Error + Send + Sync>> {
        for child in self.get_children(window).into_iter().rev() {
            self.map_window(child, client)?;
        }
        Ok(())
    }

    /// Unmap a window, generating UnmapNotify and exposing the parent area
    pub fn unmap_window(&mut self, window: Window) -> Result<(), Box<dyn Error + Send + Sync>> {
        self.unmap_window_from(window, false)
    }

    /// `unmap_window`; `from_configure` is set for a window unmapped by
    /// its parent's resize (win-gravity Unmap)
    fn unmap_window_from(
        &mut self,
        window: Window,
        from_configure: bool,
    ) -> Result<(), Box<dyn Error + Send + Sync>> {
        let Some(info) = self.window_info.get(&window) else {
            return Ok(());
        };
        if window == self.root_window || !info.mapped {
            return Ok(());
        }
        let old_info = info.clone();
        let was_viewable = self.is_viewable(window);

        if let Some(&backend_window) = self.windows.get(&window) {
            self.backend.unmap_window(backend_window)?;
        }
        let (parent, x, y, w, h) = match self.window_info.get_mut(&window) {
            Some(info) => {
                info.mapped = false;
                let bw2 = 2 * info.border_width as i32;
                (
                    info.parent,
                    info.x as i32,
                    info.y as i32,
                    info.width as i32 + bw2,
                    info.height as i32 + bw2,
                )
            }
            None => return Ok(()),
        };
        self.notify_structure(window, |ev| encode_unmap_notify(ev, window, from_configure));
        super::extensions::composite::window_unmapped(self, parent, (x, y, w, h));
        self.top_level_changed(window, &old_info);

        if was_viewable {
            // Expose the region of the parent that the window covered
            if parent != self.root_window && self.is_viewable(parent) {
                if let Some(pinfo) = self.window_info.get(&parent) {
                    if pinfo.class != WindowClass::InputOnly {
                        let x0 = x.max(0);
                        let y0 = y.max(0);
                        let x1 = (x + w).min(pinfo.width as i32);
                        let y1 = (y + h).min(pinfo.height as i32);
                        if x1 > x0 && y1 > y0 {
                            let event = encode_expose_event(
                                parent,
                                x0 as u16,
                                y0 as u16,
                                (x1 - x0) as u16,
                                (y1 - y0) as u16,
                                0,
                            );
                            self.deliver_to_selectors(parent, event_mask::EXPOSURE, event);
                        }
                    }
                }
            }
            self.subtree_became_unviewable(window);
        }
        Ok(())
    }

    /// Unmap all mapped children of a window (UnmapSubwindows), bottom-most first
    pub fn unmap_subwindows(&mut self, window: Window) -> Result<(), Box<dyn Error + Send + Sync>> {
        for child in self.get_children(window) {
            self.unmap_window(child)?;
        }
        Ok(())
    }

    /// Focus reverts and grabs are released when their window becomes unviewable
    fn subtree_became_unviewable(&mut self, window: Window) {
        let in_subtree = |s: &Server, w: Window| w == window || s.is_inferior(window, w);

        let focus = self.focused_window;
        if focus != Window::NONE && focus != POINTER_ROOT && in_subtree(self, focus) {
            self.revert_focus();
        }
        let pointer = self.last_pointer_window;
        if in_subtree(self, pointer) {
            self.last_pointer_window = self.parent_of(window).unwrap_or(self.root_window);
        }
        if let Some(grab_window) = self.pointer_grab.as_ref().map(|g| g.window) {
            if in_subtree(self, grab_window) {
                self.deactivate_pointer_grab();
            }
        }
        if let Some(grab_window) = self.keyboard_grab.as_ref().map(|g| g.window) {
            if in_subtree(self, grab_window) {
                self.deactivate_keyboard_grab();
            }
        }
    }

    /// Destroy a window and all its inferiors.
    ///
    /// The window is unmapped first if needed, DestroyNotify is generated for
    /// all inferiors before the window itself, and all state referring to the
    /// destroyed windows (properties, selections, grabs, event selections) is
    /// discarded.
    pub fn destroy_window(&mut self, window: Window) -> Result<(), Box<dyn Error + Send + Sync>> {
        if window == self.root_window || !self.window_info.contains_key(&window) {
            return Ok(());
        }
        let mapped = self
            .window_info
            .get(&window)
            .map(|i| i.mapped)
            .unwrap_or(false);
        if mapped {
            self.unmap_window(window)?;
        }
        let doomed = self.subtree_postorder(window);
        for &w in &doomed {
            self.notify_structure(w, |ev| encode_destroy_notify(ev, w));
        }
        for &w in &doomed {
            self.forget_window(w);
        }
        Ok(())
    }

    /// Remove all server state for a window (backend window included)
    fn forget_window(&mut self, window: Window) {
        if let Some(backend_window) = self.windows.remove(&window) {
            log::info!(
                "Destroying window 0x{:08x} -> backend {:?}",
                window.id().0,
                backend_window
            );
            if let Err(e) = self.backend.destroy_window(backend_window) {
                log::warn!(
                    "Backend failed to destroy window 0x{:x}: {}",
                    window.id().0,
                    e
                );
            }
            self.backend_to_x11.remove(&backend_window);
        }
        if let Some(info) = self.window_info.remove(&window) {
            if let Some(siblings) = self.children.get_mut(&info.parent) {
                siblings.retain(|w| *w != window);
            }
        }
        self.children.remove(&window);
        self.properties.remove(&window);
        super::extensions::window_destroyed(self, window);
        for selection in self.selections.values_mut() {
            if selection.owner == window {
                selection.owner = Window::NONE;
                selection.client = 0;
            }
        }
        self.button_grabs.retain(|g| g.window != window);
        self.key_grabs.retain(|g| g.window != window);
        if self
            .pointer_grab
            .as_ref()
            .is_some_and(|g| g.window == window)
        {
            self.deactivate_pointer_grab();
        }
        if self
            .keyboard_grab
            .as_ref()
            .is_some_and(|g| g.window == window)
        {
            self.deactivate_keyboard_grab();
        }
        self.focus_saved.remove(&window);
        self.focus_saved.retain(|_, w| *w != window);
        self.isolation_grants.retain(|(_, w)| *w != window);
        if self.focused_window == window {
            self.focused_window = Window::NONE;
        }
        if self.last_pointer_window == window {
            self.last_pointer_window = self.root_window;
        }
    }

    /// Reparent a window. The caller validates the request (BadMatch etc.).
    pub fn reparent_window(
        &mut self,
        window: Window,
        parent: Window,
        x: i16,
        y: i16,
        client: u32,
    ) -> Result<(), Box<dyn Error + Send + Sync>> {
        let Some(info) = self.window_info.get(&window) else {
            return Ok(());
        };
        let old_parent = info.parent;
        let was_mapped = info.mapped;
        let override_redirect = info.override_redirect;

        if was_mapped {
            self.unmap_window(window)?;
        }
        if let Some(siblings) = self.children.get_mut(&old_parent) {
            siblings.retain(|w| *w != window);
        }
        self.children.entry(parent).or_default().push(window);
        if let Some(info) = self.window_info.get_mut(&window) {
            info.parent = parent;
            info.x = x;
            info.y = y;
        }
        if let Some(&backend_window) = self.windows.get(&window) {
            let parent_backend = if parent == self.root_window {
                self.root_backend_window
            } else {
                self.windows.get(&parent).copied()
            };
            self.backend
                .reparent_window(backend_window, parent_backend, x, y)?;
        }
        super::extensions::window_shape_reapply(self, window);
        log::debug!(
            "Reparented window 0x{:x} to parent 0x{:x} at ({}, {})",
            window.id().get(),
            parent.id().get(),
            x,
            y
        );

        let build = |ev| encode_reparent_notify(ev, window, parent, x, y, override_redirect);
        self.deliver_to_selectors(window, event_mask::STRUCTURE_NOTIFY, build(window));
        self.deliver_to_selectors(
            old_parent,
            event_mask::SUBSTRUCTURE_NOTIFY,
            build(old_parent),
        );
        if parent != old_parent {
            self.deliver_to_selectors(parent, event_mask::SUBSTRUCTURE_NOTIFY, build(parent));
        }

        if was_mapped {
            self.map_window(window, client)?;
        }
        Ok(())
    }

    /// Do two mapped sibling windows overlap (outer rectangles)?
    fn siblings_overlap(&self, a: Window, b: Window) -> bool {
        let rect = |w: Window| {
            self.window_info.get(&w).filter(|i| i.mapped).map(|i| {
                let bw2 = 2 * i.border_width as i32;
                (
                    i.x as i32,
                    i.y as i32,
                    i.x as i32 + i.width as i32 + bw2,
                    i.y as i32 + i.height as i32 + bw2,
                )
            })
        };
        match (rect(a), rect(b)) {
            (Some(ra), Some(rb)) => ra.0 < rb.2 && rb.0 < ra.2 && ra.1 < rb.3 && rb.1 < ra.3,
            _ => false,
        }
    }

    /// CirculateWindow on behalf of `client`. direction 0 = RaiseLowest
    /// (raise the lowest mapped child occluded by a sibling), 1 =
    /// LowerHighest (lower the highest mapped child occluding a sibling).
    ///
    /// Redirected as CirculateRequest if another client holds
    /// SubstructureRedirect on the window; otherwise the child is
    /// restacked, CirculateNotify is generated and the newly visible
    /// windows are exposed.
    pub fn circulate_window(
        &mut self,
        window: Window,
        direction: u8,
        client: u32,
    ) -> Result<(), Box<dyn Error + Send + Sync>> {
        let children = self.get_children(window);
        let mapped: Vec<Window> = children
            .iter()
            .copied()
            .filter(|c| self.window_info.get(c).is_some_and(|i| i.mapped))
            .collect();
        let target = if direction == 0 {
            mapped.iter().enumerate().find_map(|(i, &c)| {
                mapped[i + 1..]
                    .iter()
                    .any(|&above| self.siblings_overlap(c, above))
                    .then_some(c)
            })
        } else {
            mapped.iter().enumerate().rev().find_map(|(i, &c)| {
                mapped[..i]
                    .iter()
                    .any(|&below| self.siblings_overlap(c, below))
                    .then_some(c)
            })
        };
        let Some(target) = target else {
            return Ok(());
        };
        let place = if direction == 0 { 0 } else { 1 }; // PlaceOnTop / PlaceOnBottom

        if let Some(wm) = self.redirect_client(window, client) {
            self.queue_event(wm, encode_circulate_event(true, window, target, place));
            return Ok(());
        }

        // Windows whose visible area grows: the raised window, or the
        // siblings the lowered window used to cover
        let exposed: Vec<Window> = if direction == 0 {
            vec![target]
        } else {
            mapped
                .iter()
                .copied()
                .filter(|&w| w != target && self.siblings_overlap(w, target))
                .collect()
        };
        if let Some(siblings) = self.children.get_mut(&window) {
            siblings.retain(|w| *w != target);
            if direction == 0 {
                siblings.push(target);
            } else {
                siblings.insert(0, target);
            }
        }
        if let Some(&backend_window) = self.windows.get(&target) {
            if direction == 0 {
                self.backend.raise_window(backend_window)?;
            } else {
                self.backend.lower_window(backend_window)?;
            }
        }
        self.notify_structure(target, |ev| {
            encode_circulate_event(false, ev, target, place)
        });
        // Inside a redirected hierarchy COMPOSITE repaints the backing
        // pixmap and exposes what changed
        if super::extensions::composite::in_redirected_hierarchy(self, window) {
            if let Some(info) = self.window_info.get(&target).cloned() {
                super::extensions::composite::window_configured(self, target, &info, true, &[]);
            }
            return Ok(());
        }
        for w in exposed {
            let Some(info) = self.window_info.get(&w) else {
                continue;
            };
            if info.class == WindowClass::InputOnly || !self.is_viewable(w) {
                continue;
            }
            let event = encode_expose_event(w, 0, 0, info.width, info.height, 0);
            self.deliver_to_selectors(w, event_mask::EXPOSURE, event);
        }
        Ok(())
    }

    /// The sibling directly below a window in stacking order (or None)
    fn sibling_below(&self, window: Window) -> Window {
        let Some(parent) = self.parent_of(window) else {
            return Window::NONE;
        };
        let Some(siblings) = self.children.get(&parent) else {
            return Window::NONE;
        };
        match siblings.iter().position(|w| *w == window) {
            Some(i) if i > 0 => siblings[i - 1],
            _ => Window::NONE,
        }
    }

    fn restack(&mut self, window: Window, sibling: Option<Window>, stack_mode: u8) {
        let Some(parent) = self.parent_of(window) else {
            return;
        };
        let Some(siblings) = self.children.get_mut(&parent) else {
            return;
        };
        siblings.retain(|w| *w != window);
        let sibling_index = sibling.and_then(|s| siblings.iter().position(|w| *w == s));
        match (stack_mode, sibling_index) {
            (0, Some(i)) => siblings.insert(i + 1, window),
            (1, Some(i)) => siblings.insert(i, window),
            (1, None) | (3, _) => siblings.insert(0, window),
            _ => siblings.push(window),
        }
    }

    /// Configure a window (ConfigureWindow on behalf of `client`).
    ///
    /// Redirected to a ConfigureRequest if another client holds
    /// SubstructureRedirect on the parent. Otherwise geometry and stacking
    /// are updated and ConfigureNotify is generated. A resize then applies
    /// the gravities: the children move by their win-gravity (GravityNotify,
    /// or unmapped with Unmap gravity), the contents follow the bit-gravity
    /// and Expose is sent for what they do not cover (the whole window with
    /// Forget).
    pub fn configure_window(
        &mut self,
        window: Window,
        changes: &WindowChanges,
        client: u32,
    ) -> Result<(), Box<dyn Error + Send + Sync>> {
        let Some(info) = self.window_info.get(&window).cloned() else {
            return Ok(());
        };
        if window == self.root_window {
            return Ok(());
        }

        if !info.override_redirect {
            if let Some(wm) = self.redirect_client(info.parent, client) {
                let event = encode_configure_request(
                    changes.stack_mode.unwrap_or(0),
                    info.parent,
                    window,
                    changes.sibling.unwrap_or(Window::NONE),
                    changes.x.unwrap_or(info.x),
                    changes.y.unwrap_or(info.y),
                    changes.width.unwrap_or(info.width),
                    changes.height.unwrap_or(info.height),
                    changes.border_width.unwrap_or(info.border_width),
                    changes.value_mask(),
                );
                self.queue_event(wm, event);
                return Ok(());
            }
        }

        let mut updated = info.clone();
        updated.x = changes.x.unwrap_or(info.x);
        updated.y = changes.y.unwrap_or(info.y);
        updated.width = changes.width.unwrap_or(info.width);
        updated.height = changes.height.unwrap_or(info.height);
        updated.border_width = changes.border_width.unwrap_or(info.border_width);
        let resized = updated.width != info.width || updated.height != info.height;
        let old_size = (info.width, info.height);
        let new_size = (updated.width, updated.height);
        // Where the old contents go (None: Forget, everything is exposed)
        let contents = if resized {
            gravity_offset(
                info.bit_gravity,
                old_size,
                new_size,
                static_offset(&info, &updated),
            )
        } else {
            Some((0, 0))
        };
        // Contents drawn natively are shifted in the native window (a
        // redirected hierarchy is handled by COMPOSITE)
        let shift = contents.filter(|&o| {
            o != (0, 0)
                && info.class != WindowClass::InputOnly
                && self.is_viewable(window)
                && !super::extensions::composite::in_redirected_hierarchy(self, window)
        });

        if let Some(&backend_window) = self.windows.get(&window) {
            let config = crate::backend::WindowConfig {
                x: changes.x,
                y: changes.y,
                width: changes.width,
                height: changes.height,
                border_width: changes.border_width,
                stack_mode: None,
            };
            // Shifts towards the origin are done while the old contents
            // are still there, the others once the window has grown
            if let Some((dx, dy)) = shift {
                self.shift_native_contents(backend_window, old_size, (dx.min(0), dy.min(0)));
            }
            if changes.x.is_some()
                || changes.y.is_some()
                || changes.width.is_some()
                || changes.height.is_some()
                || changes.border_width.is_some()
            {
                self.backend.configure_window(backend_window, config)?;
            }
            if let Some((dx, dy)) = shift {
                self.shift_native_contents(backend_window, new_size, (dx.max(0), dy.max(0)));
            }
            if let Some(width) = changes.border_width.filter(|w| *w != info.border_width) {
                self.backend
                    .set_window_border(backend_window, width, info.border_pixel)?;
            }
            match changes.stack_mode {
                Some(0) | Some(2) | Some(4) => self.backend.raise_window(backend_window)?,
                Some(1) | Some(3) => self.backend.lower_window(backend_window)?,
                _ => {}
            }
        }

        match self.window_info.get_mut(&window) {
            Some(entry) => {
                entry.x = updated.x;
                entry.y = updated.y;
                entry.width = updated.width;
                entry.height = updated.height;
                entry.border_width = updated.border_width;
            }
            None => return Ok(()),
        }
        if let Some(mode) = changes.stack_mode {
            self.restack(window, changes.sibling, mode);
        }

        let above = self.sibling_below(window);
        self.notify_structure(window, |ev| {
            encode_configure_notify(
                ev,
                window,
                above,
                updated.x,
                updated.y,
                updated.width,
                updated.height,
                updated.border_width,
                updated.override_redirect,
            )
        });

        let moved = if resized {
            self.gravitate_children(window, &info, &updated)?
        } else {
            Vec::new()
        };
        super::extensions::composite::window_configured(
            self,
            window,
            &info,
            changes.stack_mode.is_some(),
            &moved,
        );
        self.top_level_changed(window, &info);

        if resized && updated.class != WindowClass::InputOnly && self.is_viewable(window) {
            let all = crate::backend::region::Rect::new(
                0,
                0,
                updated.width as i32,
                updated.height as i32,
            );
            let exposed = match contents {
                None => vec![all],
                Some((dx, dy)) => crate::backend::region::subtract(
                    &[all],
                    &crate::backend::region::Rect::new(
                        dx,
                        dy,
                        info.width as i32,
                        info.height as i32,
                    ),
                ),
            };
            let n = exposed.len();
            for (i, r) in exposed.into_iter().enumerate() {
                let event = encode_expose_event(
                    window,
                    r.x as u16,
                    r.y as u16,
                    r.w as u16,
                    r.h as u16,
                    (n - 1 - i) as u16,
                );
                self.deliver_to_selectors(window, event_mask::EXPOSURE, event);
            }
        }
        Ok(())
    }

    /// Move the contents of a native window of size `size` by `offset`
    /// (bit-gravity on resize)
    fn shift_native_contents(
        &mut self,
        window: BackendWindow,
        size: (u16, u16),
        offset: (i32, i32),
    ) {
        if offset == (0, 0) {
            return;
        }
        let c16 = |v: i32| v.clamp(i16::MIN as i32, i16::MAX as i32) as i16;
        let drawable = crate::backend::BackendDrawable::Window(window);
        if let Err(e) = self.backend.copy_area(
            drawable,
            drawable,
            &crate::backend::BackendGC::default(),
            0,
            0,
            size.0,
            size.1,
            c16(offset.0),
            c16(offset.1),
        ) {
            log::debug!("Cannot keep the contents of a resized window: {}", e);
        }
    }

    /// `window` was resized from `old` to `new`: move its children by
    /// their win-gravity (GravityNotify) and unmap those with Unmap
    /// gravity (UnmapNotify from-configure). Returns the moved and the
    /// unmapped children with their previous state.
    fn gravitate_children(
        &mut self,
        window: Window,
        old: &WindowInfo,
        new: &WindowInfo,
    ) -> Result<Vec<(Window, WindowInfo)>, Box<dyn Error + Send + Sync>> {
        let old_size = (old.width, old.height);
        let new_size = (new.width, new.height);
        let fixed = static_offset(old, new);
        let mut moved = Vec::new();
        for child in self.get_children(window) {
            let Some(info) = self.window_info.get(&child).cloned() else {
                continue;
            };
            let Some((dx, dy)) = gravity_offset(info.win_gravity, old_size, new_size, fixed) else {
                self.unmap_window_from(child, true)?;
                if info.mapped {
                    // COMPOSITE: its old area in the parent is not kept
                    moved.push((child, info));
                }
                continue;
            };
            if (dx, dy) == (0, 0) {
                continue;
            }
            let c16 = |v: i32| v.clamp(i16::MIN as i32, i16::MAX as i32) as i16;
            let (x, y) = (c16(info.x as i32 + dx), c16(info.y as i32 + dy));
            if let Some(entry) = self.window_info.get_mut(&child) {
                entry.x = x;
                entry.y = y;
            }
            if let Some(&backend_window) = self.windows.get(&child) {
                let config = crate::backend::WindowConfig {
                    x: Some(x),
                    y: Some(y),
                    width: None,
                    height: None,
                    border_width: None,
                    stack_mode: None,
                };
                self.backend.configure_window(backend_window, config)?;
            }
            self.notify_structure(child, |ev| encode_gravity_notify(ev, child, x, y));
            moved.push((child, info));
        }
        Ok(moved)
    }

    // -----------------------------------------------------------------------
    // Properties
    // -----------------------------------------------------------------------

    /// Send PropertyNotify to clients selecting PropertyChangeMask
    pub(crate) fn send_property_notify(&mut self, window: Window, atom: Atom, state: u8) {
        let time = self.server_time();
        let event = encode_property_notify(window, atom, time, state);
        self.deliver_to_selectors(window, event_mask::PROPERTY_CHANGE, event);
        self.clipboard_property_notify(window, atom, state);
    }

    /// GetProperty with full X11 semantics (type matching, offsets,
    /// bytes-after, delete + PropertyNotify)
    pub fn get_property_request(
        &mut self,
        window: Window,
        property: Atom,
        req_type: Atom,
        long_offset: u32,
        long_length: u32,
        delete: bool,
    ) -> Result<PropertyReply, u8> {
        if !self.window_exists(window) {
            return Err(error_code::BAD_WINDOW);
        }
        let Some(prop) = self.properties.get(&window).and_then(|p| p.get(&property)) else {
            return Ok(PropertyReply {
                format: 0,
                type_: Atom::NONE,
                bytes_after: 0,
                data: Vec::new(),
            });
        };
        if req_type != Atom::NONE && req_type != prop.type_ {
            return Ok(PropertyReply {
                format: prop.format,
                type_: prop.type_,
                bytes_after: prop.data.len() as u32,
                data: Vec::new(),
            });
        }
        let n = prop.data.len() as u64;
        let start = 4 * long_offset as u64;
        if start > n {
            return Err(error_code::BAD_VALUE);
        }
        let len = (n - start).min(4 * long_length as u64);
        let bytes_after = n - (start + len);
        let reply = PropertyReply {
            format: prop.format,
            type_: prop.type_,
            bytes_after: bytes_after as u32,
            data: prop.data[start as usize..(start + len) as usize].to_vec(),
        };
        if delete && bytes_after == 0 {
            self.delete_property(window, property);
        }
        Ok(reply)
    }

    /// RotateProperties: rotate the values of the listed properties by `delta`
    pub fn rotate_properties(
        &mut self,
        window: Window,
        atoms: &[Atom],
        delta: i16,
    ) -> Result<(), u8> {
        if !self.window_exists(window) {
            return Err(error_code::BAD_WINDOW);
        }
        let n = atoms.len();
        if n == 0 {
            return Ok(());
        }
        for (i, a) in atoms.iter().enumerate() {
            if atoms[..i].contains(a) {
                return Err(error_code::BAD_MATCH);
            }
        }
        let props = self.properties.entry(window).or_default();
        let mut values: Vec<PropertyValue> = Vec::with_capacity(n);
        for atom in atoms {
            match props.get(atom) {
                Some(v) => values.push(v.clone()),
                None => return Err(error_code::BAD_MATCH),
            }
        }
        let shift = (delta as i64).rem_euclid(n as i64) as usize;
        if shift == 0 {
            return Ok(());
        }
        for (i, value) in values.into_iter().enumerate() {
            props.insert(atoms[(i + shift) % n], value);
        }
        for &atom in atoms {
            self.send_property_notify(window, atom, PROPERTY_NEW_VALUE);
        }
        Ok(())
    }

    // -----------------------------------------------------------------------
    // Selections
    // -----------------------------------------------------------------------

    /// SetSelectionOwner on behalf of `client`
    pub fn set_selection_owner(
        &mut self,
        client: u32,
        owner: Window,
        selection: Atom,
        time: u32,
    ) -> Result<(), u8> {
        if owner != Window::NONE && !self.window_exists(owner) {
            return Err(error_code::BAD_WINDOW);
        }
        let now = self.server_time();
        let time = if time == 0 { now } else { time };
        let previous = self.selections.get(&selection).cloned();
        if let Some(prev) = &previous {
            if time < prev.time {
                // Request is older than the last ownership change: ignored
                return Ok(());
            }
        }
        let new_client = if owner == Window::NONE { 0 } else { client };
        if let Some(prev) = previous {
            if prev.owner != Window::NONE && prev.client != 0 && prev.client != new_client {
                self.queue_event(
                    prev.client,
                    encode_selection_clear(time, prev.owner, selection),
                );
            }
        }
        self.selections.insert(
            selection,
            SelectionInfo {
                owner,
                time,
                client: new_client,
            },
        );
        super::extensions::selection_owner_changed(self, selection);
        self.clipboard_owner_changed(selection);
        Ok(())
    }

    /// ConvertSelection on behalf of `client`: SelectionRequest to the owner,
    /// or SelectionNotify with property None if there is no owner.
    pub fn convert_selection(
        &mut self,
        client: u32,
        requestor: Window,
        selection: Atom,
        target: Atom,
        property: Atom,
        time: u32,
    ) -> Result<(), u8> {
        if !self.window_exists(requestor) {
            return Err(error_code::BAD_WINDOW);
        }
        if self.clipboard_convert(client, requestor, selection, target, property, time) {
            return Ok(());
        }
        let owner = self
            .selections
            .get(&selection)
            .filter(|s| s.owner != Window::NONE && self.live_clients.contains(&s.client))
            .cloned();
        match owner {
            Some(owner) => {
                let event = encode_selection_request(
                    time,
                    owner.owner,
                    requestor,
                    selection,
                    target,
                    property,
                );
                self.queue_event(owner.client, event);
                // Window isolation: the owner may store the converted data
                // on the requestor window and notify it
                if owner.client != client {
                    self.isolation_grants.insert((owner.client, requestor));
                }
            }
            None => {
                let event = encode_selection_notify(time, requestor, selection, target, Atom::NONE);
                self.queue_event(client, event);
            }
        }
        Ok(())
    }

    // -----------------------------------------------------------------------
    // SendEvent
    // -----------------------------------------------------------------------

    /// SendEvent on behalf of `client`.
    ///
    /// destination 0 = PointerWindow, 1 = InputFocus. The synthetic bit is set
    /// on the delivered event. When the security policy forbids synthetic
    /// events, input events (key/button/motion/crossing/focus) aimed at
    /// windows of other clients are silently dropped.
    pub fn send_event(
        &mut self,
        client: u32,
        propagate: bool,
        destination: u32,
        event_mask: u32,
        mut event: EventBytes,
    ) -> Result<(), u8> {
        let code = event[0] & 0x7F;
        if code < 2 || code == event_code::GENERIC_EVENT {
            return Err(error_code::BAD_VALUE);
        }

        let focus = self.focused_window;
        let focus_is_window =
            focus != Window::NONE && focus != POINTER_ROOT && self.window_exists(focus);
        let mut input_focus = false;
        let dest = match destination {
            0 => self.last_pointer_window,
            1 => {
                if focus == Window::NONE {
                    return Ok(());
                }
                input_focus = true;
                let pointer = self.last_pointer_window;
                if !focus_is_window || pointer == focus || self.is_inferior(focus, pointer) {
                    pointer
                } else {
                    focus
                }
            }
            w => {
                let w = Window::new(w);
                if !self.window_exists(w) {
                    return Err(error_code::BAD_WINDOW);
                }
                w
            }
        };

        if self.clipboard_send_event(dest, &event) {
            return Ok(());
        }
        if self.isolated_from(client, dest) {
            log::info!(
                "SendEvent: window isolation dropped event {} from client {} to window 0x{:x}",
                code,
                client,
                dest.id().get()
            );
            return Ok(());
        }
        if !self.security_policy.allow_synthetic_events
            && is_input_event(code)
            && self.window_owner(dest) != client
        {
            log::info!(
                "SendEvent: blocked synthetic input event {} from client {} to window 0x{:x}",
                code,
                client,
                dest.id().get()
            );
            return Ok(());
        }

        event[0] |= 0x80;

        if event_mask == 0 {
            let owner = self.window_owner(dest);
            if owner != 0 {
                self.queue_event(owner, event);
            }
            return Ok(());
        }
        if !propagate {
            self.deliver_to_selectors(dest, event_mask, event);
            return Ok(());
        }

        let mut w = dest;
        loop {
            let clients = self.selecting_clients(w, event_mask);
            if !clients.is_empty() {
                if input_focus && focus_is_window && self.is_inferior(w, focus) {
                    return Ok(());
                }
                for c in clients {
                    self.queue_event(c, event);
                }
                return Ok(());
            }
            let dnp = self
                .window_info
                .get(&w)
                .map(|i| i.do_not_propagate_mask)
                .unwrap_or(0);
            if dnp & event_mask != 0 {
                return Ok(());
            }
            match self.parent_of(w) {
                Some(p) => w = p,
                None => return Ok(()),
            }
        }
    }

    // -----------------------------------------------------------------------
    // Input focus
    // -----------------------------------------------------------------------

    /// Set the input focus (SetInputFocus), generating FocusIn/FocusOut.
    /// `focus` may be Window::NONE or POINTER_ROOT.
    pub fn set_input_focus(&mut self, focus: Window, revert_to: u8) {
        log::debug!(
            "Setting input focus to 0x{:x}, revert_to={}",
            focus.id().get(),
            revert_to
        );
        let mode = if self.keyboard_grab.is_some() {
            crossing_mode::WHILE_GRABBED
        } else {
            crossing_mode::NORMAL
        };
        self.focus_revert_to = revert_to;
        self.change_focus(focus, mode);
    }

    fn change_focus(&mut self, new: Window, mode: u8) {
        let old = self.focused_window;
        self.focused_window = new;
        if old != new {
            self.focus_events(old, new, mode);
        }
    }

    fn send_focus(&mut self, code: u8, detail: u8, window: Window, mode: u8) {
        let event = encode_focus_event(code, detail, window, mode);
        for client in self.core_selectors(window, event_mask::FOCUS_CHANGE, code as u16) {
            self.queue_event(client, event);
        }
    }

    /// Generate FocusOut/FocusIn events for a focus change (X11 protocol
    /// section "Input Focus Events"; Pointer details are not generated).
    fn focus_events(&mut self, old: Window, new: Window, mode: u8) {
        use event_code::{FOCUS_IN, FOCUS_OUT};
        let root = self.root_window;
        let is_real =
            |s: &Server, w: Window| w != Window::NONE && w != POINTER_ROOT && s.window_exists(w);
        let special_detail = |w: Window| {
            if w == POINTER_ROOT {
                detail::POINTER_ROOT
            } else {
                detail::NONE
            }
        };
        let old_real = is_real(self, old);
        let new_real = is_real(self, new);

        match (old_real, new_real) {
            (true, true) => {
                if self.is_inferior(old, new) {
                    self.send_focus(FOCUS_OUT, detail::INFERIOR, old, mode);
                    for w in self.path_between(old, new) {
                        self.send_focus(FOCUS_IN, detail::VIRTUAL, w, mode);
                    }
                    self.send_focus(FOCUS_IN, detail::ANCESTOR, new, mode);
                } else if self.is_inferior(new, old) {
                    self.send_focus(FOCUS_OUT, detail::ANCESTOR, old, mode);
                    let mut path = self.path_between(new, old);
                    path.reverse();
                    for w in path {
                        self.send_focus(FOCUS_OUT, detail::VIRTUAL, w, mode);
                    }
                    self.send_focus(FOCUS_IN, detail::INFERIOR, new, mode);
                } else {
                    let common = self.common_ancestor(old, new);
                    self.send_focus(FOCUS_OUT, detail::NONLINEAR, old, mode);
                    let mut up = self.path_between(common, old);
                    up.reverse();
                    for w in up {
                        self.send_focus(FOCUS_OUT, detail::NONLINEAR_VIRTUAL, w, mode);
                    }
                    for w in self.path_between(common, new) {
                        self.send_focus(FOCUS_IN, detail::NONLINEAR_VIRTUAL, w, mode);
                    }
                    self.send_focus(FOCUS_IN, detail::NONLINEAR, new, mode);
                }
            }
            (true, false) => {
                self.send_focus(FOCUS_OUT, detail::NONLINEAR, old, mode);
                for w in self.ancestors_of(old) {
                    self.send_focus(FOCUS_OUT, detail::NONLINEAR_VIRTUAL, w, mode);
                }
                self.send_focus(FOCUS_IN, special_detail(new), root, mode);
            }
            (false, true) => {
                self.send_focus(FOCUS_OUT, special_detail(old), root, mode);
                let mut down = self.ancestors_of(new);
                down.reverse();
                for w in down {
                    self.send_focus(FOCUS_IN, detail::NONLINEAR_VIRTUAL, w, mode);
                }
                self.send_focus(FOCUS_IN, detail::NONLINEAR, new, mode);
            }
            (false, false) => {
                self.send_focus(FOCUS_OUT, special_detail(old), root, mode);
                self.send_focus(FOCUS_IN, special_detail(new), root, mode);
            }
        }
    }

    /// The focus window became unviewable: revert according to revert-to
    fn revert_focus(&mut self) {
        match self.focus_revert_to {
            2 => {
                // Parent: closest viewable ancestor; revert-to becomes None
                let mut target = self.root_window;
                for w in self.ancestors_of(self.focused_window) {
                    if self.is_viewable(w) {
                        target = w;
                        break;
                    }
                }
                self.focus_revert_to = 0;
                self.change_focus(target, 0);
            }
            1 => self.change_focus(POINTER_ROOT, 0),
            _ => self.change_focus(Window::NONE, 0),
        }
    }

    /// The native top-level `top` gained keyboard focus
    fn native_focus_in(&mut self, top: Window) {
        let focus = self.focused_window;
        if focus != Window::NONE
            && focus != POINTER_ROOT
            && (focus == top || self.is_inferior(top, focus))
        {
            return;
        }
        let target = self
            .focus_saved
            .remove(&top)
            .filter(|w| (*w == top || self.is_inferior(top, *w)) && self.is_viewable(*w))
            .unwrap_or(top);
        self.focus_revert_to = 1;
        self.change_focus(target, 0);
    }

    /// The native top-level `top` lost keyboard focus
    fn native_focus_out(&mut self, top: Window) {
        let focus = self.focused_window;
        if focus != Window::NONE
            && focus != POINTER_ROOT
            && (focus == top || self.is_inferior(top, focus))
        {
            self.focus_saved.insert(top, focus);
            self.change_focus(POINTER_ROOT, 0);
        }
    }

    // -----------------------------------------------------------------------
    // Device event delivery
    // -----------------------------------------------------------------------

    /// Find the window an event propagates to from `source`: the first
    /// window (walking up) on which a client selected `mask`. Propagation
    /// stops at do-not-propagate masks and after `stop_at`. With
    /// `only_client`, other clients' selections are ignored.
    pub(crate) fn find_propagation_target(
        &self,
        source: Window,
        mask: u32,
        stop_at: Option<Window>,
        only_client: Option<u32>,
    ) -> Option<(Window, Vec<u32>)> {
        let code = xi2_type_for_mask(mask);
        let mut w = source;
        for _ in 0..4096 {
            let info = self.window_info.get(&w)?;
            let clients: Vec<u32> = self
                .core_selectors(w, mask, code)
                .into_iter()
                .filter(|c| only_client.is_none_or(|only| only == *c))
                .collect();
            if !clients.is_empty() {
                return Some((w, clients));
            }
            if info.do_not_propagate_mask & mask != 0 || Some(w) == stop_at {
                return None;
            }
            w = self.parent_of(w)?;
        }
        None
    }

    fn build_device_event(
        &self,
        input: &DeviceInput,
        event_window: Window,
        source: Window,
        recipient_mask: u32,
    ) -> EventBytes {
        let (ox, oy) = self.window_origin(event_window);
        let detail = if input.code == event_code::MOTION_NOTIFY
            && recipient_mask & event_mask::POINTER_MOTION_HINT != 0
        {
            1
        } else {
            input.detail
        };
        encode_device_event(
            input.code,
            detail,
            input.time,
            self.root_window,
            event_window,
            self.child_toward(event_window, source),
            input.root_x,
            input.root_y,
            clamp_i16(input.root_x as i32 - ox),
            clamp_i16(input.root_y as i32 - oy),
            input.state,
        )
    }

    /// Does the motion event for a client with `mask` carry the Hint detail?
    fn is_hint(input: &DeviceInput, mask: u32) -> bool {
        input.code == event_code::MOTION_NOTIFY && mask & event_mask::POINTER_MOTION_HINT != 0
    }

    /// PointerMotionHint throttling: after a hinted MotionNotify was sent for
    /// a window, further motion events for that window are suppressed until
    /// the key/button state changes, the pointer leaves the window, or a
    /// client issues QueryPointer / GetMotionEvents.
    fn motion_hint_suppressed(&self, input: &DeviceInput, window: Window, mask: u32) -> bool {
        Self::is_hint(input, mask) && self.motion_hint_window == window
    }

    /// Re-arm PointerMotionHint (QueryPointer / GetMotionEvents)
    pub fn reset_motion_hint(&mut self) {
        self.motion_hint_window = Window::NONE;
    }

    /// Normal (ungrabbed) delivery with propagation
    fn deliver_device_normally(
        &mut self,
        input: &DeviceInput,
        source: Window,
        mask: u32,
        stop_at: Option<Window>,
    ) -> Option<(Window, Vec<u32>)> {
        let (w, clients) = self.find_propagation_target(source, mask, stop_at, None)?;
        let mut hinted = false;
        for &c in &clients {
            let client_mask = self.client_mask(w, c);
            if self.motion_hint_suppressed(input, w, client_mask) {
                continue;
            }
            hinted |= Self::is_hint(input, client_mask);
            let event = self.build_device_event(input, w, source, client_mask);
            self.queue_event(c, event);
        }
        if hinted {
            self.motion_hint_window = w;
        }
        Some((w, clients))
    }

    /// Delivery while a grab is active. Returns true if the event was
    /// reported to the grabbing client.
    fn deliver_grabbed(
        &mut self,
        grab: &ActiveGrab,
        input: &DeviceInput,
        source: Window,
        mask: u32,
    ) -> bool {
        if grab.xi2.is_some() {
            return super::extensions::xi2_deliver_grabbed(self, grab, input, source);
        }
        if grab.owner_events {
            if let Some((w, _)) =
                self.find_propagation_target(source, mask, None, Some(grab.client))
            {
                let client_mask = self.client_mask(w, grab.client);
                return self.deliver_to_grab_client(grab.client, input, w, source, client_mask);
            }
        }
        if grab.event_mask & mask != 0 {
            return self.deliver_to_grab_client(
                grab.client,
                input,
                grab.window,
                source,
                grab.event_mask,
            );
        }
        false
    }

    fn deliver_to_grab_client(
        &mut self,
        client: u32,
        input: &DeviceInput,
        window: Window,
        source: Window,
        mask: u32,
    ) -> bool {
        if self.motion_hint_suppressed(input, window, mask) {
            return true;
        }
        if Self::is_hint(input, mask) {
            self.motion_hint_window = window;
        }
        let event = self.build_device_event(input, window, source, mask);
        self.queue_event(client, event);
        true
    }

    /// Find the outermost passive grab matching on the path root..=source
    fn find_passive_grab(
        &self,
        grabs: &[PassiveGrab],
        source: Window,
        detail: u8,
        state: u16,
        below: Option<Window>,
    ) -> Option<PassiveGrab> {
        let mut path = self.ancestors_of(source);
        path.reverse();
        path.push(source);
        if let Some(below) = below {
            let i = path.iter().position(|w| *w == below)?;
            path.drain(..=i);
        }
        for w in path {
            if let Some(grab) = grabs.iter().find(|g| {
                g.window == w
                    && g.matches(detail, state)
                    && (g.confine_to == Window::NONE || self.is_viewable(g.confine_to))
            }) {
                return Some(grab.clone());
            }
        }
        None
    }

    fn activate_passive_grab(grab: &PassiveGrab, input: &DeviceInput) -> ActiveGrab {
        ActiveGrab {
            client: grab.client,
            window: grab.window,
            owner_events: grab.owner_events,
            event_mask: grab.event_mask,
            confine_to: grab.confine_to,
            cursor: grab.cursor,
            time: input.time,
            kind: GrabKind::Passive,
            detail: input.detail,
            xi2: grab.xi2.clone(),
        }
    }

    // -----------------------------------------------------------------------
    // Grab activation and synchronous (frozen) event processing
    // -----------------------------------------------------------------------

    fn device_sync(&self, device: InputDevice) -> &DeviceSync {
        match device {
            InputDevice::Pointer => &self.sync.pointer,
            InputDevice::Keyboard => &self.sync.keyboard,
        }
    }

    fn device_sync_mut(&mut self, device: InputDevice) -> &mut DeviceSync {
        match device {
            InputDevice::Pointer => &mut self.sync.pointer,
            InputDevice::Keyboard => &mut self.sync.keyboard,
        }
    }

    fn device_grab(&self, device: InputDevice) -> Option<&ActiveGrab> {
        match device {
            InputDevice::Pointer => self.pointer_grab.as_ref(),
            InputDevice::Keyboard => self.keyboard_grab.as_ref(),
        }
    }

    /// Is event processing for the device frozen?
    pub fn device_frozen(&self, device: InputDevice) -> bool {
        self.device_sync(device).frozen()
    }

    /// The freeze state of a device (for tests and diagnostics)
    pub fn freeze_state(&self, device: InputDevice) -> FreezeState {
        self.device_sync(device).state
    }

    /// Set the device freeze states for a newly activated grab (Xorg's
    /// CheckGrabForSyncs): `this_mode` applies to the grabbed device,
    /// `other_mode` to the other device. 0 = Synchronous, 1 = Asynchronous.
    fn check_grab_for_syncs(
        &mut self,
        device: InputDevice,
        client: u32,
        this_mode: u8,
        other_mode: u8,
    ) {
        {
            let this = self.device_sync_mut(device);
            if this_mode == GRAB_MODE_SYNC {
                this.state = FreezeState::FrozenNoEvent;
                this.event = None;
            } else {
                this.state = FreezeState::Thawed;
                if this.other == Some(client) {
                    this.other = None;
                }
            }
        }
        let other = self.device_sync_mut(device.other());
        if other_mode == GRAB_MODE_SYNC {
            other.other = Some(client);
        } else if other.other == Some(client) {
            other.other = None;
        }
        self.compute_freezes();
    }

    /// Replay queued events of devices that are no longer frozen, in
    /// arrival order (Xorg's ComputeFreezes / PlayReleasedEvents)
    fn compute_freezes(&mut self) {
        if self.sync.replaying {
            return;
        }
        self.sync.replaying = true;
        while let Some(pos) = self
            .sync
            .queue
            .iter()
            .position(|q| !self.device_frozen(q.device))
        {
            let Some(queued) = self.sync.queue.remove(pos) else {
                break;
            };
            match queued.device {
                InputDevice::Pointer => {
                    self.process_pointer_input(queued.base, queued.input, queued.origin)
                }
                InputDevice::Keyboard => self.process_key_input(queued.input, queued.origin),
            }
        }
        self.sync.replaying = false;
    }

    /// Queue an event of a frozen device. Consecutive motion is compressed.
    fn enqueue_frozen(&mut self, queued: QueuedInput) {
        if queued.input.code == event_code::MOTION_NOTIFY {
            if let Some(last) = self.sync.queue.back_mut() {
                if last.device == queued.device && last.input.code == event_code::MOTION_NOTIFY {
                    *last = queued;
                    return;
                }
            }
        }
        self.sync.queue.push_back(queued);
    }

    /// After an event was reported through a grab: a device in
    /// FreezeNextEvent / FreezeBothNextEvent (AllowEvents Sync*) freezes
    /// again, unless the event releases the grab. Motion does not freeze.
    fn after_grabbed_delivery(
        &mut self,
        device: InputDevice,
        grab: &ActiveGrab,
        input: &DeviceInput,
        delivered: bool,
        deactivating: bool,
    ) {
        if !delivered || deactivating || input.code == event_code::MOTION_NOTIFY {
            return;
        }
        match self.device_sync(device).state {
            FreezeState::FreezeBothNextEvent => {
                let other_grab_client = self.device_grab(device.other()).map(|g| g.client);
                let other = self.device_sync_mut(device.other());
                if other.state == FreezeState::FreezeBothNextEvent
                    && other_grab_client == Some(grab.client)
                {
                    other.state = FreezeState::FrozenNoEvent;
                } else {
                    other.other = Some(grab.client);
                }
            }
            FreezeState::FreezeNextEvent => {}
            _ => return,
        }
        let this = self.device_sync_mut(device);
        this.state = FreezeState::FrozenWithEvent;
        this.event = Some(*input);
    }

    /// A passive grab activated in synchronous mode keeps its triggering
    /// event for AllowEvents(Replay*)
    fn remember_freezing_event(&mut self, device: InputDevice, input: &DeviceInput) {
        let sync = self.device_sync_mut(device);
        if sync.state == FreezeState::FrozenNoEvent {
            sync.state = FreezeState::FrozenWithEvent;
            sync.event = Some(*input);
        }
    }

    fn crossing_now(&mut self, mode: u8) -> Crossing {
        Crossing {
            rx: self.last_pointer_x,
            ry: self.last_pointer_y,
            time: self.server_time(),
            state: self.pointer_state,
            mode,
        }
    }

    /// Activate a pointer grab. Enter/Leave events with mode Grab are
    /// generated as if the pointer moved to the grab window.
    fn activate_pointer_grab(&mut self, grab: ActiveGrab, pointer_mode: u8, keyboard_mode: u8) {
        let old = self
            .pointer_grab
            .take()
            .map(|g| g.window)
            .unwrap_or(self.last_pointer_window);
        if old != grab.window && self.window_exists(old) && self.window_exists(grab.window) {
            let c = self.crossing_now(crossing_mode::GRAB);
            self.crossing_events(old, grab.window, c);
        }
        self.motion_hint_window = Window::NONE;
        let client = grab.client;
        self.pointer_grab = Some(grab);
        self.check_grab_for_syncs(InputDevice::Pointer, client, pointer_mode, keyboard_mode);
    }

    /// Release the pointer grab. Enter/Leave events with mode Ungrab are
    /// generated as if the pointer moved from the grab window to its
    /// current window; frozen devices thaw as far as the grab froze them.
    fn deactivate_pointer_grab(&mut self) {
        let Some(grab) = self.pointer_grab.take() else {
            return;
        };
        self.motion_hint_window = Window::NONE;
        self.sync.pointer.state = FreezeState::NotGrabbed;
        self.sync.pointer.event = None;
        self.sync.keyboard.other = None;
        let pointer = self.last_pointer_window;
        if grab.window != pointer && self.window_exists(grab.window) && self.window_exists(pointer)
        {
            let c = self.crossing_now(crossing_mode::UNGRAB);
            self.crossing_events(grab.window, pointer, c);
        }
        self.compute_freezes();
    }

    /// Activate a keyboard grab, generating FocusOut/FocusIn with mode Grab
    fn activate_keyboard_grab(&mut self, grab: ActiveGrab, keyboard_mode: u8, pointer_mode: u8) {
        let old = match self.keyboard_grab.take() {
            Some(g) => g.window,
            None => self.focused_window,
        };
        if old != grab.window {
            self.focus_events(old, grab.window, crossing_mode::GRAB);
        }
        let client = grab.client;
        self.keyboard_grab = Some(grab);
        self.check_grab_for_syncs(InputDevice::Keyboard, client, keyboard_mode, pointer_mode);
    }

    /// Release the keyboard grab, generating focus events with mode Ungrab
    fn deactivate_keyboard_grab(&mut self) {
        let Some(grab) = self.keyboard_grab.take() else {
            return;
        };
        self.sync.keyboard.state = FreezeState::NotGrabbed;
        self.sync.keyboard.event = None;
        self.sync.pointer.other = None;
        let focus = self.focused_window;
        if grab.window != focus && self.window_exists(grab.window) {
            self.focus_events(grab.window, focus, crossing_mode::UNGRAB);
        }
        self.compute_freezes();
    }

    // -----------------------------------------------------------------------
    // Pointer tracking and crossing events
    // -----------------------------------------------------------------------

    /// Update the pointer position and generate crossing events.
    /// `base` is the window the backend reported the position in.
    fn update_pointer_window(
        &mut self,
        base: Window,
        root_x: i16,
        root_y: i16,
        time: u32,
        state: u16,
    ) {
        self.last_pointer_x = root_x;
        self.last_pointer_y = root_y;
        let new = self.deepest_window_at(base, root_x as i32, root_y as i32);
        let old = self.last_pointer_window;
        if new != old {
            self.last_pointer_window = new;
            self.motion_hint_window = Window::NONE;
            if self.window_exists(old) {
                let c = Crossing {
                    rx: root_x,
                    ry: root_y,
                    time,
                    state,
                    mode: crossing_mode::NORMAL,
                };
                self.crossing_events(old, new, c);
            }
        }
    }

    fn send_crossing(&mut self, code: u8, detail: u8, window: Window, c: Crossing) {
        let mask = if code == event_code::ENTER_NOTIFY {
            event_mask::ENTER_WINDOW
        } else {
            event_mask::LEAVE_WINDOW
        };
        let pointer = self.last_pointer_window;
        let child = self.child_toward(window, pointer);
        let (ox, oy) = self.window_origin(window);
        let focus = self.focused_window;
        let has_focus = focus == window || self.is_inferior(window, focus);
        let event = encode_crossing_event(
            code,
            detail,
            c.time,
            self.root_window,
            window,
            child,
            c.rx,
            c.ry,
            clamp_i16(c.rx as i32 - ox),
            clamp_i16(c.ry as i32 - oy),
            c.state,
            c.mode,
            1 | if has_focus { 2 } else { 0 },
        );
        if let Some(grab) = self.pointer_grab.clone() {
            let selected = grab.owner_events && self.client_mask(window, grab.client) & mask != 0;
            if selected || (window == grab.window && grab.event_mask & mask != 0) {
                self.queue_event(grab.client, event);
            }
        } else {
            for client in self.core_selectors(window, mask, code as u16) {
                self.queue_event(client, event);
            }
        }
    }

    /// Generate Enter/Leave events for the pointer moving from `old` to `new`
    fn crossing_events(&mut self, old: Window, new: Window, c: Crossing) {
        use event_code::{ENTER_NOTIFY, LEAVE_NOTIFY};
        if self.is_inferior(old, new) {
            self.send_crossing(LEAVE_NOTIFY, detail::INFERIOR, old, c);
            for w in self.path_between(old, new) {
                self.send_crossing(ENTER_NOTIFY, detail::VIRTUAL, w, c);
            }
            self.send_crossing(ENTER_NOTIFY, detail::ANCESTOR, new, c);
        } else if self.is_inferior(new, old) {
            self.send_crossing(LEAVE_NOTIFY, detail::ANCESTOR, old, c);
            let mut path = self.path_between(new, old);
            path.reverse();
            for w in path {
                self.send_crossing(LEAVE_NOTIFY, detail::VIRTUAL, w, c);
            }
            self.send_crossing(ENTER_NOTIFY, detail::INFERIOR, new, c);
        } else {
            let common = self.common_ancestor(old, new);
            self.send_crossing(LEAVE_NOTIFY, detail::NONLINEAR, old, c);
            let mut up = self.path_between(common, old);
            up.reverse();
            for w in up {
                self.send_crossing(LEAVE_NOTIFY, detail::NONLINEAR_VIRTUAL, w, c);
            }
            for w in self.path_between(common, new) {
                self.send_crossing(ENTER_NOTIFY, detail::NONLINEAR_VIRTUAL, w, c);
            }
            self.send_crossing(ENTER_NOTIFY, detail::NONLINEAR, new, c);
        }
    }

    // -----------------------------------------------------------------------
    // Device input processing
    // -----------------------------------------------------------------------

    /// Process a pointer button/motion event. `base` is the window the
    /// backend reported the event for. Events of a frozen pointer are
    /// queued until AllowEvents or the end of the grab thaws it.
    pub(crate) fn handle_pointer_input(&mut self, base: Window, input: DeviceInput) {
        self.handle_pointer_input_from(base, input, InputOrigin::Backend);
    }

    /// `handle_pointer_input` for an event of the given origin
    pub(crate) fn handle_pointer_input_from(
        &mut self,
        base: Window,
        input: DeviceInput,
        origin: InputOrigin,
    ) {
        self.note_time(input.time);
        if self.device_frozen(InputDevice::Pointer) {
            self.enqueue_frozen(QueuedInput {
                device: InputDevice::Pointer,
                base,
                input,
                origin,
            });
            return;
        }
        self.process_pointer_input(base, input, origin);
    }

    /// Process one pointer event: XI2 raw event, core and XI2 delivery
    /// (grabs, propagation), then the XKB state update
    fn process_pointer_input(&mut self, base: Window, mut input: DeviceInput, origin: InputOrigin) {
        if origin == InputOrigin::Xtest {
            input.state = super::extensions::xtest_input_state(self);
            if input.code != event_code::MOTION_NOTIFY {
                input.root_x = self.last_pointer_x;
                input.root_y = self.last_pointer_y;
            }
        }
        let wanted = (input.root_x, input.root_y);
        let base = super::extensions::constrain_pointer(self, base, &mut input);
        // The native pointer follows warps, XTEST motion and barriers
        if input.code == event_code::MOTION_NOTIFY
            && (origin == InputOrigin::Xtest || (input.root_x, input.root_y) != wanted)
        {
            self.warp_native_pointer(input.root_x, input.root_y);
        }
        super::extensions::before_device_event(self, &input, origin);
        self.deliver_pointer_input(base, &input);
        super::extensions::after_device_event(self, &input, origin);
    }

    fn deliver_pointer_input(&mut self, base: Window, input: &DeviceInput) {
        let input = *input;
        self.update_pointer_window(base, input.root_x, input.root_y, input.time, input.state);
        let source = self.last_pointer_window;
        match input.code {
            event_code::BUTTON_PRESS => {
                self.motion_hint_window = Window::NONE;
                self.pointer_state = input.state | button_bit(input.detail);
                self.deliver_button_press(&input, source, None);
            }
            event_code::BUTTON_RELEASE => {
                self.motion_hint_window = Window::NONE;
                let released = button_bit(input.detail);
                let remaining = input.state & BUTTON_STATE_MASK & !released;
                self.pointer_state = input.state & !released;
                let mask = event_mask::BUTTON_RELEASE;
                let release_grab = remaining == 0
                    && self
                        .pointer_grab
                        .as_ref()
                        .is_some_and(|g| g.kind != GrabKind::Active);
                if let Some(grab) = self.pointer_grab.clone() {
                    let delivered = self.deliver_grabbed(&grab, &input, source, mask);
                    self.after_grabbed_delivery(
                        InputDevice::Pointer,
                        &grab,
                        &input,
                        delivered,
                        release_grab,
                    );
                } else {
                    self.deliver_device_normally(&input, source, mask, None);
                    super::extensions::xi2_deliver_normally(self, &input, source, None);
                }
                if release_grab {
                    self.deactivate_pointer_grab();
                }
            }
            _ => {
                self.pointer_state = input.state;
                let mask = motion_mask(input.state);
                if let Some(grab) = self.pointer_grab.clone() {
                    self.deliver_grabbed(&grab, &input, source, mask);
                } else {
                    self.deliver_device_normally(&input, source, mask, None);
                    super::extensions::xi2_deliver_normally(self, &input, source, None);
                }
            }
        }
    }

    /// Deliver a ButtonPress: activate a passive grab if one matches
    /// (searching below `below` if given), otherwise deliver normally and
    /// start an implicit grab for the receiving client.
    fn deliver_button_press(&mut self, input: &DeviceInput, source: Window, below: Option<Window>) {
        let mask = event_mask::BUTTON_PRESS;
        if self.pointer_grab.is_none() {
            if let Some(pg) =
                self.find_passive_grab(&self.button_grabs, source, input.detail, input.state, below)
            {
                let grab = Self::activate_passive_grab(&pg, input);
                self.activate_pointer_grab(grab, pg.pointer_mode, pg.keyboard_mode);
                self.remember_freezing_event(InputDevice::Pointer, input);
            }
        }
        if let Some(grab) = self.pointer_grab.clone() {
            let delivered = self.deliver_grabbed(&grab, input, source, mask);
            self.after_grabbed_delivery(InputDevice::Pointer, &grab, input, delivered, false);
        } else {
            let core = self.deliver_device_normally(input, source, mask, None);
            let xi2 = super::extensions::xi2_deliver_normally(self, input, source, None);
            // The implicit grab goes to the delivery closest to the source
            // window (XI2 before core on the same window, as in Xorg)
            let grab = match (core, xi2) {
                (Some((cw, _)), Some((xw, client, xi_mask)))
                    if xw == cw || self.is_inferior(cw, xw) =>
                {
                    Some((xw, client, Some(xi_mask)))
                }
                (None, Some((xw, client, xi_mask))) => Some((xw, client, Some(xi_mask))),
                (Some((cw, clients)), _) => Some((cw, clients[0], None)),
                (None, None) => None,
            };
            if let Some((w, client, xi2)) = grab {
                let client_mask = self.client_mask(w, client);
                let grab = ActiveGrab {
                    client,
                    window: w,
                    owner_events: xi2.is_none() && client_mask & event_mask::OWNER_GRAB_BUTTON != 0,
                    event_mask: if xi2.is_none() { client_mask } else { 0 },
                    confine_to: Window::NONE,
                    cursor: 0,
                    time: input.time,
                    kind: GrabKind::Implicit,
                    detail: input.detail,
                    xi2,
                };
                self.activate_pointer_grab(grab, GRAB_MODE_ASYNC, GRAB_MODE_ASYNC);
            }
        }
    }

    /// Source window and propagation limit of keyboard events (None when
    /// the focus is None and events are discarded)
    fn key_source(&self) -> Option<(Window, Option<Window>)> {
        let focus = self.focused_window;
        if focus == Window::NONE {
            return None;
        }
        let pointer = self.last_pointer_window;
        Some(if focus == POINTER_ROOT || !self.window_exists(focus) {
            (pointer, None)
        } else if pointer == focus || self.is_inferior(focus, pointer) {
            (pointer, Some(focus))
        } else {
            (focus, Some(focus))
        })
    }

    /// Process a key event. Events of a frozen keyboard are queued.
    pub(crate) fn handle_key_input(&mut self, input: DeviceInput) {
        self.handle_key_input_from(input, InputOrigin::Backend);
    }

    /// `handle_key_input` for an event of the given origin
    pub(crate) fn handle_key_input_from(&mut self, input: DeviceInput, origin: InputOrigin) {
        self.note_time(input.time);
        if self.device_frozen(InputDevice::Keyboard) {
            self.enqueue_frozen(QueuedInput {
                device: InputDevice::Keyboard,
                base: Window::NONE,
                input,
                origin,
            });
            return;
        }
        self.process_key_input(input, origin);
    }

    /// Process one key event: XI2 raw event, core and XI2 delivery, then
    /// the XKB state update (StateNotify follows the key event, as in Xorg)
    fn process_key_input(&mut self, mut input: DeviceInput, origin: InputOrigin) {
        if origin == InputOrigin::Xtest {
            input.state = super::extensions::xtest_input_state(self);
            input.root_x = self.last_pointer_x;
            input.root_y = self.last_pointer_y;
        }
        super::extensions::before_device_event(self, &input, origin);
        self.pointer_state = (self.pointer_state & BUTTON_STATE_MASK)
            | (input.state & (MODIFIER_STATE_MASK | GROUP_STATE_MASK));
        self.motion_hint_window = Window::NONE;
        self.note_key(input.detail, input.code == event_code::KEY_PRESS);
        self.deliver_key_event(&input, None);
        super::extensions::after_device_event(self, &input, origin);
    }

    /// Deliver a key event: activate a passive key grab if one matches
    /// (searching below `below` if given), then report it through the
    /// keyboard grab or by focus/propagation rules.
    fn deliver_key_event(&mut self, input: &DeviceInput, below: Option<Window>) {
        let Some((source, stop_at)) = self.key_source() else {
            return;
        };
        let mask = if input.code == event_code::KEY_PRESS {
            event_mask::KEY_PRESS
        } else {
            event_mask::KEY_RELEASE
        };

        if input.code == event_code::KEY_PRESS && self.keyboard_grab.is_none() {
            if let Some(pg) =
                self.find_passive_grab(&self.key_grabs, source, input.detail, input.state, below)
            {
                let grab = Self::activate_passive_grab(&pg, input);
                self.activate_keyboard_grab(grab, pg.keyboard_mode, pg.pointer_mode);
                self.remember_freezing_event(InputDevice::Keyboard, input);
            }
        }

        let release_grab = input.code == event_code::KEY_RELEASE
            && self
                .keyboard_grab
                .as_ref()
                .is_some_and(|g| g.kind == GrabKind::Passive && g.detail == input.detail);
        if let Some(grab) = self.keyboard_grab.clone() {
            // Keyboard grabs report all key events
            let report = ActiveGrab {
                event_mask: event_mask::KEY_PRESS | event_mask::KEY_RELEASE,
                ..grab.clone()
            };
            let delivered = self.deliver_grabbed(&report, input, source, mask);
            self.after_grabbed_delivery(
                InputDevice::Keyboard,
                &grab,
                input,
                delivered,
                release_grab,
            );
        } else {
            self.deliver_device_normally(input, source, mask, stop_at);
            super::extensions::xi2_deliver_normally(self, input, source, stop_at);
        }
        if release_grab {
            self.deactivate_keyboard_grab();
        }
    }

    // -----------------------------------------------------------------------
    // Grab requests
    // -----------------------------------------------------------------------

    /// Does the pointer currently sit in a window of `client`?
    fn client_owns_pointer(&self, client: u32) -> bool {
        self.window_owner(self.last_pointer_window) == client
    }

    /// Does `client` currently have the keyboard focus?
    fn client_has_focus(&self, client: u32) -> bool {
        let focus = self.focused_window;
        if focus == Window::NONE {
            false
        } else if focus == POINTER_ROOT {
            self.client_owns_pointer(client)
        } else {
            self.window_owner(focus) == client
        }
    }

    /// Is the device frozen by a grab of a client other than `client`?
    fn frozen_by_other_client(&self, device: InputDevice, client: u32) -> bool {
        let sync = self.device_sync(device);
        sync.other.is_some_and(|c| c != client)
            || (sync.frozen() && self.device_grab(device).is_some_and(|g| g.client != client))
    }

    /// GrabPointer; returns the reply status
    #[allow(clippy::too_many_arguments)]
    pub fn grab_pointer(
        &mut self,
        client: u32,
        window: Window,
        owner_events: bool,
        event_mask: u32,
        pointer_mode: u8,
        keyboard_mode: u8,
        confine_to: Window,
        cursor: u32,
        time: u32,
    ) -> u8 {
        let grab = ActiveGrab {
            client,
            window,
            owner_events,
            event_mask,
            confine_to,
            cursor,
            time,
            kind: GrabKind::Active,
            detail: 0,
            xi2: None,
        };
        self.try_active_grab(InputDevice::Pointer, grab, pointer_mode, keyboard_mode)
    }

    /// Activate an explicit (GrabPointer / GrabKeyboard / XIGrabDevice)
    /// grab of `device` after the protocol checks; returns the reply status.
    /// `grab.time` 0 means CurrentTime. `this_mode` / `other_mode` are the
    /// grabbed and the other device's modes (0 = Synchronous).
    pub(crate) fn try_active_grab(
        &mut self,
        device: InputDevice,
        mut grab: ActiveGrab,
        this_mode: u8,
        other_mode: u8,
    ) -> u8 {
        let client = grab.client;
        if let Some(current) = self.device_grab(device) {
            if current.client != client {
                return grab_status::ALREADY_GRABBED;
            }
        }
        if !self.is_viewable(grab.window)
            || (grab.confine_to != Window::NONE && !self.is_viewable(grab.confine_to))
        {
            return grab_status::NOT_VIEWABLE;
        }
        let allowed = match device {
            InputDevice::Pointer => {
                self.security_policy.allow_pointer_grabs || self.client_owns_pointer(client)
            }
            InputDevice::Keyboard => {
                self.security_policy.allow_keyboard_grabs || self.client_has_focus(client)
            }
        };
        if !allowed {
            log::info!(
                "{:?} grab denied by security policy for client {}",
                device,
                client
            );
            return grab_status::ALREADY_GRABBED;
        }
        if self.frozen_by_other_client(device, client) {
            return grab_status::FROZEN;
        }
        let now = self.server_time();
        let time = if grab.time == 0 { now } else { grab.time };
        if time > now {
            return grab_status::INVALID_TIME;
        }
        if let Some(current) = self.device_grab(device) {
            if time < current.time {
                return grab_status::INVALID_TIME;
            }
        }
        grab.time = time;
        match device {
            InputDevice::Pointer => self.activate_pointer_grab(grab, this_mode, other_mode),
            InputDevice::Keyboard => self.activate_keyboard_grab(grab, this_mode, other_mode),
        }
        grab_status::SUCCESS
    }

    /// UngrabPointer
    pub fn ungrab_pointer(&mut self, client: u32, time: u32) {
        let release = self
            .pointer_grab
            .as_ref()
            .is_some_and(|g| g.client == client && (time == 0 || time >= g.time));
        if release {
            self.deactivate_pointer_grab();
        }
    }

    /// ChangeActivePointerGrab
    pub fn change_active_pointer_grab(
        &mut self,
        client: u32,
        event_mask: u32,
        cursor: u32,
        time: u32,
    ) {
        if let Some(grab) = self.pointer_grab.as_mut() {
            if grab.client == client && (time == 0 || time >= grab.time) {
                grab.event_mask = event_mask;
                grab.cursor = cursor;
            }
        }
    }

    /// GrabKeyboard; returns the reply status
    #[allow(clippy::too_many_arguments)]
    pub fn grab_keyboard(
        &mut self,
        client: u32,
        window: Window,
        owner_events: bool,
        pointer_mode: u8,
        keyboard_mode: u8,
        time: u32,
    ) -> u8 {
        let grab = ActiveGrab {
            client,
            window,
            owner_events,
            event_mask: event_mask::KEY_PRESS | event_mask::KEY_RELEASE,
            confine_to: Window::NONE,
            cursor: 0,
            time,
            kind: GrabKind::Active,
            detail: 0,
            xi2: None,
        };
        self.try_active_grab(InputDevice::Keyboard, grab, keyboard_mode, pointer_mode)
    }

    /// UngrabPointer / UngrabKeyboard / XIUngrabDevice for `device`
    pub(crate) fn ungrab_device(&mut self, device: InputDevice, client: u32, time: u32) {
        match device {
            InputDevice::Pointer => self.ungrab_pointer(client, time),
            InputDevice::Keyboard => self.ungrab_keyboard(client, time),
        }
    }

    /// UngrabKeyboard
    pub fn ungrab_keyboard(&mut self, client: u32, time: u32) {
        let release = self
            .keyboard_grab
            .as_ref()
            .is_some_and(|g| g.client == client && (time == 0 || time >= g.time));
        if release {
            self.deactivate_keyboard_grab();
        }
    }

    fn register_passive_grab(grabs: &mut Vec<PassiveGrab>, grab: PassiveGrab) -> Result<(), u8> {
        // Core and XI2 passive grabs live side by side without conflicts
        let same_kind = |g: &PassiveGrab| g.xi2.is_some() == grab.xi2.is_some();
        if grabs.iter().any(|g| {
            same_kind(g)
                && g.client != grab.client
                && g.overlaps(grab.window, grab.detail, grab.modifiers)
        }) {
            return Err(error_code::BAD_ACCESS);
        }
        grabs.retain(|g| {
            !(same_kind(g)
                && g.client == grab.client
                && g.window == grab.window
                && g.detail == grab.detail
                && g.modifiers == grab.modifiers)
        });
        grabs.push(grab);
        Ok(())
    }

    /// GrabButton
    pub fn grab_button(&mut self, grab: PassiveGrab) -> Result<(), u8> {
        if !self.window_exists(grab.window) {
            return Err(error_code::BAD_WINDOW);
        }
        if !self.security_policy.allow_pointer_grabs
            && self.window_owner(grab.window) != grab.client
        {
            return Err(error_code::BAD_ACCESS);
        }
        Self::register_passive_grab(&mut self.button_grabs, grab)
    }

    /// GrabKey
    pub fn grab_key(&mut self, grab: PassiveGrab) -> Result<(), u8> {
        if !self.window_exists(grab.window) {
            return Err(error_code::BAD_WINDOW);
        }
        if !self.security_policy.allow_keyboard_grabs
            && self.window_owner(grab.window) != grab.client
        {
            return Err(error_code::BAD_ACCESS);
        }
        Self::register_passive_grab(&mut self.key_grabs, grab)
    }

    fn remove_passive_grabs(
        grabs: &mut Vec<PassiveGrab>,
        client: u32,
        window: Window,
        detail: u8,
        modifiers: u16,
        xi2: bool,
    ) {
        grabs.retain(|g| {
            !(g.client == client
                && g.xi2.is_some() == xi2
                && g.window == window
                && (detail == 0 || g.detail == detail)
                && (modifiers == ANY_MODIFIER || g.modifiers == modifiers))
        });
    }

    /// UngrabButton
    pub fn ungrab_button(&mut self, client: u32, window: Window, button: u8, modifiers: u16) {
        Self::remove_passive_grabs(
            &mut self.button_grabs,
            client,
            window,
            button,
            modifiers,
            false,
        );
    }

    /// UngrabKey
    pub fn ungrab_key(&mut self, client: u32, window: Window, key: u8, modifiers: u16) {
        Self::remove_passive_grabs(&mut self.key_grabs, client, window, key, modifiers, false);
    }

    /// XIPassiveUngrabDevice for a button (`key` false) or keycode grab
    pub(crate) fn xi2_passive_ungrab(
        &mut self,
        key: bool,
        client: u32,
        window: Window,
        detail: u8,
        modifiers: u16,
    ) {
        let grabs = if key {
            &mut self.key_grabs
        } else {
            &mut self.button_grabs
        };
        Self::remove_passive_grabs(grabs, client, window, detail, modifiers, true);
    }

    /// AllowEvents (modes 0..=7: AsyncPointer, SyncPointer, ReplayPointer,
    /// AsyncKeyboard, SyncKeyboard, ReplayKeyboard, AsyncBoth, SyncBoth)
    pub fn allow_events(&mut self, client: u32, mode: u8, time: u32) {
        use InputDevice::{Keyboard, Pointer};
        let (device, action) = match mode {
            0 => (Pointer, AllowAction::Thaw),
            1 => (Pointer, AllowAction::FreezeNext),
            2 => (Pointer, AllowAction::Replay),
            3 => (Keyboard, AllowAction::Thaw),
            4 => (Keyboard, AllowAction::FreezeNext),
            5 => (Keyboard, AllowAction::Replay),
            6 => (Keyboard, AllowAction::ThawBoth),
            7 => (Keyboard, AllowAction::FreezeBoth),
            _ => return,
        };
        self.allow_some(client, time, device, action);
    }

    /// Xorg's AllowSome: apply an AllowEvents action for `device`
    fn allow_some(&mut self, client: u32, time: u32, device: InputDevice, action: AllowAction) {
        let other = device.other();
        let this_grab = self.device_grab(device).cloned();
        let this_grabbed = this_grab.as_ref().is_some_and(|g| g.client == client);
        let mut grab_time = this_grab.as_ref().map(|g| g.time).unwrap_or(0);
        let mut this_synced = false;
        let mut others_frozen = true;
        match self.device_grab(other) {
            Some(og) if og.client == client => {
                if !this_grabbed || og.time > grab_time {
                    grab_time = og.time;
                }
                this_synced = self.device_sync(device).other == Some(client);
                if !self.device_sync(other).state.is_frozen() {
                    others_frozen = false;
                }
            }
            _ => {
                if self.device_sync(other).other != Some(client) {
                    others_frozen = false;
                }
            }
        }
        let this_state = self.device_sync(device).state;
        if !((this_grabbed && this_state.is_frozen()) || this_synced) {
            return;
        }
        let now = self.server_time();
        if time != 0 && (time > now || time < grab_time) {
            return;
        }
        match action {
            AllowAction::Thaw => {
                let sync = self.device_sync_mut(device);
                if this_grabbed {
                    sync.state = FreezeState::Thawed;
                }
                if this_synced {
                    sync.other = None;
                }
                self.compute_freezes();
            }
            AllowAction::FreezeNext => {
                if this_grabbed {
                    let sync = self.device_sync_mut(device);
                    sync.state = FreezeState::FreezeNextEvent;
                    if this_synced {
                        sync.other = None;
                    }
                    self.compute_freezes();
                }
            }
            AllowAction::ThawBoth | AllowAction::FreezeBoth => {
                if !others_frozen {
                    return;
                }
                let new_state = if action == AllowAction::ThawBoth {
                    FreezeState::Thawed
                } else {
                    FreezeState::FreezeBothNextEvent
                };
                for d in [InputDevice::Pointer, InputDevice::Keyboard] {
                    let grabbed = self.device_grab(d).is_some_and(|g| g.client == client);
                    let sync = self.device_sync_mut(d);
                    if grabbed {
                        sync.state = new_state;
                    }
                    if sync.other == Some(client) {
                        sync.other = None;
                    }
                }
                self.compute_freezes();
            }
            AllowAction::Replay => {
                if !this_grabbed || this_state != FreezeState::FrozenWithEvent {
                    return;
                }
                let Some(grab) = this_grab else {
                    return;
                };
                if this_synced {
                    self.device_sync_mut(device).other = None;
                }
                let event = self.device_sync_mut(device).event.take();
                // Release the grab without replaying queued events yet: the
                // frozen event goes first
                self.sync.replaying = true;
                match device {
                    InputDevice::Pointer => self.deactivate_pointer_grab(),
                    InputDevice::Keyboard => self.deactivate_keyboard_grab(),
                }
                self.sync.replaying = false;
                if let Some(input) = event {
                    match device {
                        InputDevice::Pointer => {
                            let source = self.last_pointer_window;
                            self.deliver_button_press(&input, source, Some(grab.window));
                        }
                        InputDevice::Keyboard => {
                            self.deliver_key_event(&input, Some(grab.window));
                        }
                    }
                }
                self.compute_freezes();
            }
        }
    }

    /// Current pointer button/modifier state (for QueryPointer)
    pub fn pointer_state(&self) -> u16 {
        self.pointer_state
    }

    /// Window currently containing the pointer
    pub fn pointer_window(&self) -> Window {
        self.last_pointer_window
    }

    // -----------------------------------------------------------------------
    // Client lifecycle
    // -----------------------------------------------------------------------

    /// Drop all per-client state that does not survive a disconnect:
    /// event selections, selections, grabs and queued events.
    pub(crate) fn release_client_state(&mut self, client: u32) {
        for info in self.window_info.values_mut() {
            if info.client_masks.remove(&client).is_some() {
                info.recompute_event_mask();
            }
        }
        super::extensions::client_selections_released(self, client);
        for selection in self.selections.values_mut() {
            if selection.client == client {
                selection.owner = Window::NONE;
                selection.client = 0;
            }
        }
        if self
            .pointer_grab
            .as_ref()
            .is_some_and(|g| g.client == client)
        {
            self.deactivate_pointer_grab();
        }
        if self
            .keyboard_grab
            .as_ref()
            .is_some_and(|g| g.client == client)
        {
            self.deactivate_keyboard_grab();
        }
        for device in [&mut self.sync.pointer, &mut self.sync.keyboard] {
            if device.other == Some(client) {
                device.other = None;
            }
        }
        self.compute_freezes();
        self.button_grabs.retain(|g| g.client != client);
        self.key_grabs.retain(|g| g.client != client);
        self.client_events.remove(&client);
        self.live_clients.remove(&client);
    }

    // -----------------------------------------------------------------------
    // Security policy
    // -----------------------------------------------------------------------

    /// Is `window` hidden from `client` by the window_isolation policy?
    ///
    /// With isolation enabled a client may only see and change its own
    /// windows plus the root and other server-owned windows. Requestor
    /// windows of selection conversions addressed to the client are
    /// exempt, so selection transfers keep working.
    pub fn isolated_from(&self, client: u32, window: Window) -> bool {
        if !self.security_policy.window_isolation {
            return false;
        }
        let owner = self.window_owner(window);
        owner != 0 && owner != client && !self.isolation_grants.contains(&(client, window))
    }

    /// Window-isolation pre-check of a request: requests that would inspect
    /// another client's window tree fail with BadWindow (BadDrawable for
    /// GetGeometry), requests that would change another client's windows
    /// or kill it fail with BadAccess. GetProperty / ListProperties
    /// (empty replies), QueryTree children and SendEvent (dropped) are
    /// filtered in their handlers.
    fn check_isolation(&self, client: u32, opcode: u8, data: &[u8]) -> Option<u8> {
        if !self.security_policy.window_isolation {
            return None;
        }
        let word = |offset: usize| {
            data.get(offset..offset + 4)
                .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
        };
        let foreign = |offset: usize| {
            word(offset).is_some_and(|id| self.isolated_from(client, Window::new(id)))
        };
        let denied = match opcode {
            // GetWindowAttributes, QueryTree
            3 | 15 if foreign(0) => Some(error_code::BAD_WINDOW),
            // GetGeometry
            14 if foreign(0) => Some(9), // BadDrawable
            // ChangeWindowAttributes, DestroyWindow, DestroySubwindows,
            // Map/Unmap(Subwindows), ConfigureWindow, CirculateWindow,
            // ChangeProperty, DeleteProperty, RotateProperties
            2 | 4 | 5 | 8..=13 | 18 | 19 | 114 if foreign(0) => Some(error_code::BAD_ACCESS),
            // ReparentWindow: the window or the new parent
            7 if foreign(0) || foreign(4) => Some(error_code::BAD_ACCESS),
            // KillClient on another client's resource
            113 => word(0)
                .filter(|&r| r != 0)
                .and_then(|r| self.resource_owner(r))
                .filter(|&owner| owner != client)
                .map(|_| error_code::BAD_ACCESS),
            _ => None,
        };
        if denied.is_some() {
            log::info!(
                "Window isolation: denied opcode {} from client {}",
                opcode,
                client
            );
        }
        denied
    }

    /// Would reading the contents of `drawable` be screen capture forbidden
    /// by the policy? (GetImage on a window the client did not create)
    pub fn screen_capture_denied(&self, client: u32, drawable: u32) -> bool {
        if self.security_policy.allow_screen_capture {
            return false;
        }
        match self.window_info.get(&Window::new(drawable)) {
            Some(info) => info.owner != client,
            None => false,
        }
    }

    /// Wire-level security pre-check for a request. Returns the X11 error
    /// code to send if the request must be rejected.
    ///
    /// Grabs and SendEvent are policed inside their handlers since their
    /// failure modes are not errors (grab status / silently dropped event).
    pub fn check_request_policy(&self, client: u32, opcode: u8, data: &[u8]) -> Option<u8> {
        if let Some(code) = self.check_isolation(client, opcode, data) {
            return Some(code);
        }
        match opcode {
            73 if data.len() >= 4 => {
                let drawable = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
                if self.screen_capture_denied(client, drawable) {
                    log::info!(
                        "GetImage on drawable 0x{:x} denied by security policy for client {}",
                        drawable,
                        client
                    );
                    return Some(error_code::BAD_ACCESS);
                }
                None
            }
            _ => None,
        }
    }

    // -----------------------------------------------------------------------
    // Backend events
    // -----------------------------------------------------------------------

    /// Does the window list `protocol` in its WM_PROTOCOLS property?
    fn window_supports_protocol(&self, window: Window, protocol: Atom) -> bool {
        let Some(&wm_protocols) = self.atom_names.get("WM_PROTOCOLS") else {
            return false;
        };
        let Some(prop) = self
            .properties
            .get(&window)
            .and_then(|p| p.get(&wm_protocols))
        else {
            return false;
        };
        prop.format == 32
            && prop
                .data
                .as_chunks::<4>()
                .0
                .iter()
                .any(|c| u32::from_le_bytes(*c) == protocol.get())
    }

    /// The user closed a native top-level window (window-manager close).
    ///
    /// Like an ICCCM window manager: if the client supports WM_DELETE_WINDOW
    /// it receives a WM_PROTOCOLS ClientMessage and decides itself;
    /// otherwise the owning client is killed (or, for windows without a
    /// live owner, the window is destroyed).
    pub fn native_close_request(&mut self, window: Window) {
        // Act on the top-level ancestor (child of root)
        let mut top = window;
        while let Some(parent) = self.parent_of(top) {
            if parent == self.root_window {
                break;
            }
            top = parent;
        }
        if top == self.root_window || !self.window_exists(top) {
            return;
        }
        let owner = self.window_owner(top);
        self.clipboard_owner_may_vanish(owner);
        let delete_atom = self.atom_names.get("WM_DELETE_WINDOW").copied();
        if let Some(delete_atom) = delete_atom {
            if owner != 0 && self.window_supports_protocol(top, delete_atom) {
                let wm_protocols = self.atom_names["WM_PROTOCOLS"];
                let time = self.server_time();
                let mut event = [0u8; 32];
                event[0] = event_code::CLIENT_MESSAGE;
                event[1] = 32;
                put_u32(&mut event, 4, win(top));
                put_u32(&mut event, 8, wm_protocols.get());
                put_u32(&mut event, 12, delete_atom.get());
                put_u32(&mut event, 16, time);
                log::info!(
                    "Native close of window 0x{:x}: sending WM_DELETE_WINDOW to client {}",
                    top.id().get(),
                    owner
                );
                self.queue_event(owner, event);
                return;
            }
        }
        if owner != 0 && self.live_clients.contains(&owner) {
            log::info!(
                "Native close of window 0x{:x}: client {} lacks WM_DELETE_WINDOW, killing it",
                top.id().get(),
                owner
            );
            self.killed_clients.insert(owner);
        } else if let Err(e) = self.destroy_window(top) {
            log::warn!(
                "Failed to destroy closed window 0x{:x}: {}",
                top.id().get(),
                e
            );
        }
    }

    fn x11_window_for(&self, backend_window: &BackendWindow) -> Option<Window> {
        if *backend_window == BackendWindow::ROOT {
            // Input on the root shown natively (`-show-root`)
            return Some(self.root_window);
        }
        let w = self.backend_to_x11.get(backend_window).copied();
        if w.is_none() {
            log::debug!(
                "Received event for unknown backend window {:?}",
                backend_window
            );
        }
        w
    }

    fn to_root(&self, window: Window, x: i16, y: i16) -> (i16, i16) {
        let (ox, oy) = self.window_origin(window);
        (clamp_i16(ox + x as i32), clamp_i16(oy + y as i32))
    }

    /// Poll backend events and queue the resulting X11 events
    pub fn poll_and_queue_events(&mut self) {
        let events = match self.backend.poll_events() {
            Ok(events) => events,
            Err(e) => {
                log::warn!("Failed to poll backend events: {:?}", e);
                return;
            }
        };
        for event in events {
            self.process_backend_event(event.clone());
            super::extensions::on_backend_event(self, &event);
        }
        self.clipboard_tick();
        super::extensions::tick(self);
        self.update_root_mirror();
    }

    /// Translate one backend event into X11 events for the clients
    pub fn process_backend_event(&mut self, event: BackendEvent) {
        match event {
            BackendEvent::KeyPress {
                window,
                keycode,
                state,
                time,
                ..
            }
            | BackendEvent::KeyRelease {
                window,
                keycode,
                state,
                time,
                ..
            } => {
                let code = if matches!(event, BackendEvent::KeyPress { .. }) {
                    event_code::KEY_PRESS
                } else {
                    event_code::KEY_RELEASE
                };
                if self.x11_window_for(&window).is_none() {
                    return;
                }
                self.handle_key_input(DeviceInput {
                    code,
                    detail: keycode,
                    time,
                    root_x: self.last_pointer_x,
                    root_y: self.last_pointer_y,
                    state,
                });
            }
            BackendEvent::ButtonPress {
                window,
                button,
                state,
                time,
                x,
                y,
            }
            | BackendEvent::ButtonRelease {
                window,
                button,
                state,
                time,
                x,
                y,
            } => {
                let code = if matches!(event, BackendEvent::ButtonPress { .. }) {
                    event_code::BUTTON_PRESS
                } else {
                    event_code::BUTTON_RELEASE
                };
                let Some(w) = self.x11_window_for(&window) else {
                    return;
                };
                let (root_x, root_y) = self.to_root(w, x, y);
                self.handle_pointer_input(
                    w,
                    DeviceInput {
                        code,
                        detail: button,
                        time,
                        root_x,
                        root_y,
                        state,
                    },
                );
            }
            BackendEvent::MotionNotify {
                window,
                state,
                time,
                x,
                y,
            } => {
                let Some(w) = self.x11_window_for(&window) else {
                    return;
                };
                let (root_x, root_y) = self.to_root(w, x, y);
                if !self.accept_backend_motion(root_x, root_y) {
                    return; // the native echo of a pointer warp
                }
                self.handle_pointer_input(
                    w,
                    DeviceInput {
                        code: event_code::MOTION_NOTIFY,
                        detail: 0,
                        time,
                        root_x,
                        root_y,
                        state,
                    },
                );
            }
            BackendEvent::EnterNotify { window, x, y, time } => {
                let Some(w) = self.x11_window_for(&window) else {
                    return;
                };
                if self.device_frozen(InputDevice::Pointer) {
                    return; // the next (queued) motion updates the pointer window
                }
                self.note_time(time);
                let (root_x, root_y) = self.to_root(w, x, y);
                let state = self.pointer_state;
                self.update_pointer_window(w, root_x, root_y, time, state);
            }
            BackendEvent::LeaveNotify { window, x, y, time } => {
                let Some(w) = self.x11_window_for(&window) else {
                    return;
                };
                if w == self.root_window {
                    // The pointer left the native root for a window, which
                    // reports its own EnterNotify
                    return;
                }
                if self.device_frozen(InputDevice::Pointer) {
                    return;
                }
                self.note_time(time);
                // A leave towards an inferior keeps the pointer inside
                if let Some(info) = self.window_info.get(&w) {
                    if x >= 0
                        && y >= 0
                        && (x as i32) < info.width as i32
                        && (y as i32) < info.height as i32
                    {
                        return;
                    }
                }
                let (root_x, root_y) = self.to_root(w, x, y);
                let state = self.pointer_state;
                let root = self.root_window;
                self.last_pointer_x = root_x;
                self.last_pointer_y = root_y;
                let old = self.last_pointer_window;
                if old != root {
                    self.last_pointer_window = root;
                    self.motion_hint_window = Window::NONE;
                    if self.window_exists(old) {
                        let c = Crossing {
                            rx: root_x,
                            ry: root_y,
                            time,
                            state,
                            mode: crossing_mode::NORMAL,
                        };
                        self.crossing_events(old, root, c);
                    }
                }
            }
            BackendEvent::FocusIn { window } => {
                if let Some(w) = self.x11_window_for(&window) {
                    self.native_focus_in(w);
                }
            }
            BackendEvent::FocusOut { window } => {
                if let Some(w) = self.x11_window_for(&window) {
                    self.native_focus_out(w);
                }
            }
            BackendEvent::Expose {
                window,
                x,
                y,
                width,
                height,
            } => {
                let Some(w) = self.x11_window_for(&window) else {
                    return;
                };
                let event = encode_expose_event(w, x, y, width, height, 0);
                self.deliver_to_selectors(w, event_mask::EXPOSURE, event);
            }
            BackendEvent::Configure {
                window,
                x,
                y,
                width,
                height,
            } => {
                let Some(w) = self.x11_window_for(&window) else {
                    return;
                };
                let (old, updated) = match self.window_info.get_mut(&w) {
                    Some(info)
                        if info.x != x
                            || info.y != y
                            || info.width != width
                            || info.height != height =>
                    {
                        let old = info.clone();
                        info.x = x;
                        info.y = y;
                        info.width = width;
                        info.height = height;
                        (old, info.clone())
                    }
                    _ => return, // unchanged (e.g. echo of our own ConfigureWindow)
                };
                let above = self.sibling_below(w);
                self.notify_structure(w, |ev| {
                    encode_configure_notify(
                        ev,
                        w,
                        above,
                        updated.x,
                        updated.y,
                        updated.width,
                        updated.height,
                        updated.border_width,
                        updated.override_redirect,
                    )
                });
                // Resized natively (the backend keeps or exposes the
                // contents): the children still follow their win-gravity
                let moved = if old.width != width || old.height != height {
                    match self.gravitate_children(w, &old, &updated) {
                        Ok(moved) => moved,
                        Err(e) => {
                            log::debug!("Window gravity failed: {}", e);
                            Vec::new()
                        }
                    }
                } else {
                    Vec::new()
                };
                super::extensions::composite::window_configured(self, w, &old, false, &moved);
                self.top_level_changed(w, &old);
            }
            BackendEvent::DestroyNotify { window } => {
                if let Some(w) = self.x11_window_for(&window) {
                    self.native_close_request(w);
                }
            }
            BackendEvent::MapNotify { .. } | BackendEvent::UnmapNotify { .. } => {
                // Structure events are generated from the requests themselves
            }
            BackendEvent::RawMotion { .. } => {
                // XI2 raw motion only (extensions::on_backend_event)
            }
            BackendEvent::ClipboardChanged { selection } => {
                self.clipboard_native_changed(selection);
            }
            BackendEvent::ClipboardRequest { selection } => {
                self.clipboard_native_request(selection);
            }
            BackendEvent::ScreenChanged { width, height, .. } => {
                self.screen_size_changed(width, height);
            }
            BackendEvent::KeyboardLayoutChanged { layout } => {
                self.replace_keyboard_layout(layout);
            }
        }
    }

    /// The backend's screen changed size: resize the root window (with
    /// ConfigureNotify to its StructureNotify selectors) and send the
    /// RANDR notifications. `get_screen_info` already reports the new size.
    fn screen_size_changed(&mut self, width: u16, height: u16) {
        let root = self.root_window;
        let resized = match self.window_info.get_mut(&root) {
            Some(info) if info.width != width || info.height != height => {
                info.width = width;
                info.height = height;
                true
            }
            _ => false,
        };
        if resized {
            self.resize_root_backing(width, height);
            self.notify_structure(root, |ev| {
                encode_configure_notify(ev, root, Window::NONE, 0, 0, width, height, 0, false)
            });
        }
        super::extensions::screen_changed(self);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::null::NullBackend;

    const C1: u32 = 1;
    const C2: u32 = 2;

    fn server() -> Server {
        let mut s = Server::new(Box::new(NullBackend::new())).unwrap();
        assert_eq!(s.register_client(), C1);
        assert_eq!(s.register_client(), C2);
        s
    }

    fn w(id: u32) -> Window {
        Window::new(id)
    }

    #[allow(clippy::too_many_arguments)]
    fn create(
        s: &mut Server,
        client: u32,
        id: u32,
        parent: Window,
        x: i16,
        y: i16,
        wd: u16,
        ht: u16,
    ) {
        s.create_window(
            client,
            w(id),
            parent,
            x,
            y,
            wd,
            ht,
            0,
            WindowClass::InputOutput,
            VisualID::new(0x21),
            &WindowAttributes::default(),
        )
        .unwrap();
    }

    fn select(s: &mut Server, client: u32, window: Window, mask: u32) {
        s.set_client_event_mask(window, client, mask);
    }

    fn codes(events: &[Vec<u8>]) -> Vec<u8> {
        events.iter().map(|e| e[0]).collect()
    }

    fn u32_at(e: &[u8], off: usize) -> u32 {
        u32::from_le_bytes([e[off], e[off + 1], e[off + 2], e[off + 3]])
    }

    fn i16_at(e: &[u8], off: usize) -> i16 {
        i16::from_le_bytes([e[off], e[off + 1]])
    }

    #[test]
    fn root_is_not_a_special_value() {
        let s = server();
        assert_ne!(s.root_window(), POINTER_ROOT);
        assert_ne!(s.root_window(), Window::NONE);
        assert!(s.is_viewable(s.root_window()));
    }

    #[test]
    fn map_generates_map_notify_and_expose_for_viewable_subtree() {
        let mut s = server();
        let root = s.root_window();
        create(&mut s, C1, 0x10, root, 10, 10, 100, 100);
        create(&mut s, C1, 0x11, w(0x10), 5, 5, 20, 20);
        select(
            &mut s,
            C1,
            w(0x10),
            event_mask::EXPOSURE | event_mask::STRUCTURE_NOTIFY,
        );
        select(&mut s, C1, w(0x11), event_mask::EXPOSURE);
        select(&mut s, C2, root, event_mask::SUBSTRUCTURE_NOTIFY);

        // Mapping the child of an unmapped parent: no Expose yet
        s.map_window(w(0x11), C1).unwrap();
        assert!(s.take_client_events(C1).is_empty());
        assert_eq!(s.map_state(w(0x11)), MapState::Unviewable);

        s.map_window(w(0x10), C1).unwrap();
        let ev = s.take_client_events(C1);
        assert_eq!(
            codes(&ev),
            vec![
                event_code::MAP_NOTIFY,
                event_code::EXPOSE,
                event_code::EXPOSE
            ]
        );
        assert_eq!(u32_at(&ev[1], 4), 0x10);
        assert_eq!(u32_at(&ev[2], 4), 0x11);
        assert_eq!(s.map_state(w(0x11)), MapState::Viewable);

        // The other client sees MapNotify via SubstructureNotify on root
        let ev2 = s.take_client_events(C2);
        assert_eq!(codes(&ev2), vec![event_code::MAP_NOTIFY]);
        assert_eq!(u32_at(&ev2[0], 4), root.id().get());
        assert_eq!(u32_at(&ev2[0], 8), 0x10);
    }

    #[test]
    fn create_notify_sent_to_parent_substructure_selectors() {
        let mut s = server();
        let root = s.root_window();
        select(&mut s, C2, root, event_mask::SUBSTRUCTURE_NOTIFY);
        create(&mut s, C1, 0x10, root, 1, 2, 3, 4);
        let ev = s.take_client_events(C2);
        assert_eq!(codes(&ev), vec![event_code::CREATE_NOTIFY]);
        assert_eq!(u32_at(&ev[0], 8), 0x10);
    }

    #[test]
    fn map_request_redirected_to_window_manager() {
        let mut s = server();
        let root = s.root_window();
        select(&mut s, C2, root, event_mask::SUBSTRUCTURE_REDIRECT);
        create(&mut s, C1, 0x10, root, 0, 0, 10, 10);
        s.map_window(w(0x10), C1).unwrap();
        assert!(!s.get_window_info(w(0x10)).unwrap().mapped);
        let ev = s.take_client_events(C2);
        assert_eq!(codes(&ev), vec![event_code::MAP_REQUEST]);
        // The WM itself maps without redirection
        s.map_window(w(0x10), C2).unwrap();
        assert!(s.get_window_info(w(0x10)).unwrap().mapped);
        // SubstructureRedirect is exclusive
        assert!(!s.check_event_mask_access(root, C1, event_mask::SUBSTRUCTURE_REDIRECT));
        assert!(s.check_event_mask_access(root, C2, event_mask::SUBSTRUCTURE_REDIRECT));
    }

    #[test]
    fn destroy_notifies_inferiors_first_and_cleans_state() {
        let mut s = server();
        let root = s.root_window();
        create(&mut s, C1, 0x10, root, 0, 0, 100, 100);
        create(&mut s, C1, 0x11, w(0x10), 0, 0, 10, 10);
        select(
            &mut s,
            C1,
            w(0x10),
            event_mask::STRUCTURE_NOTIFY | event_mask::SUBSTRUCTURE_NOTIFY,
        );
        s.set_selection_owner(C1, w(0x11), Atom::PRIMARY, 0)
            .unwrap();
        s.change_property(w(0x11), Atom::new(39), Atom::STRING, 8, 0, b"x".to_vec())
            .unwrap();
        s.destroy_window(w(0x10)).unwrap();
        let ev = s.take_client_events(C1);
        assert_eq!(
            codes(&ev),
            vec![event_code::DESTROY_NOTIFY, event_code::DESTROY_NOTIFY]
        );
        assert_eq!(u32_at(&ev[0], 8), 0x11); // inferior first (via SubstructureNotify)
        assert_eq!(u32_at(&ev[1], 8), 0x10);
        assert!(!s.window_exists(w(0x11)));
        assert_eq!(s.get_selection_owner(Atom::PRIMARY), Window::NONE);
        assert!(s.list_properties(w(0x11)).is_empty());
        assert!(s.get_children(root).is_empty());
    }

    #[test]
    fn configure_notify_and_stacking() {
        let mut s = server();
        let root = s.root_window();
        create(&mut s, C1, 0x10, root, 0, 0, 100, 100);
        create(&mut s, C1, 0x11, root, 0, 0, 100, 100);
        select(&mut s, C1, w(0x10), event_mask::STRUCTURE_NOTIFY);
        assert_eq!(s.get_children(root), vec![w(0x10), w(0x11)]);
        let changes = WindowChanges {
            x: Some(7),
            width: Some(50),
            stack_mode: Some(0),
            ..Default::default()
        };
        s.configure_window(w(0x10), &changes, C1).unwrap();
        assert_eq!(s.get_children(root), vec![w(0x11), w(0x10)]);
        let ev = s.take_client_events(C1);
        assert_eq!(codes(&ev), vec![event_code::CONFIGURE_NOTIFY]);
        assert_eq!(u32_at(&ev[0], 12), 0x11); // above-sibling
        assert_eq!(i16_at(&ev[0], 16), 7);
        assert_eq!(i16_at(&ev[0], 20), 50);
    }

    #[test]
    fn coordinate_translation_uses_window_tree() {
        let mut s = server();
        let root = s.root_window();
        create(&mut s, C1, 0x10, root, 100, 50, 200, 200);
        create(&mut s, C1, 0x11, w(0x10), 10, 20, 50, 50);
        s.map_window(w(0x10), C1).unwrap();
        s.map_window(w(0x11), C1).unwrap();
        assert_eq!(s.window_origin(w(0x11)), (110, 70));
        let (x, y, child) = s.translate_coordinates(w(0x11), root, 5, 5);
        assert_eq!((x, y), (115, 75));
        assert_eq!(child, w(0x10));
        let (x, y, child) = s.translate_coordinates(root, w(0x10), 115, 75);
        assert_eq!((x, y, child), (15, 25, w(0x11)));
        assert_eq!(s.deepest_window_at(root, 115, 75), w(0x11));
        assert_eq!(s.deepest_window_at(root, 290, 60), w(0x10));
    }

    #[test]
    fn property_notify_and_get_property_semantics() {
        let mut s = server();
        let root = s.root_window();
        create(&mut s, C1, 0x10, root, 0, 0, 10, 10);
        select(&mut s, C2, w(0x10), event_mask::PROPERTY_CHANGE);
        let prop = Atom::new(39);
        s.change_property(w(0x10), prop, Atom::STRING, 8, 0, b"hello world!".to_vec())
            .unwrap();
        // Append with a different format is a BadMatch
        assert_eq!(
            s.change_property(w(0x10), prop, Atom::STRING, 16, 2, vec![0, 0]),
            Err(error_code::BAD_MATCH)
        );
        let ev = s.take_client_events(C2);
        assert_eq!(codes(&ev), vec![event_code::PROPERTY_NOTIFY]);
        assert_eq!(ev[0][16], PROPERTY_NEW_VALUE);

        // Partial read: offset 1 (4 bytes), length 1 long
        let r = s
            .get_property_request(w(0x10), prop, Atom::NONE, 1, 1, true)
            .unwrap();
        assert_eq!(r.data, b"o wo");
        assert_eq!(r.bytes_after, 4);
        // Not deleted since bytes remain
        assert!(s.take_client_events(C2).is_empty());
        // Type mismatch returns the actual type and no data
        let r = s
            .get_property_request(w(0x10), prop, Atom::new(4), 0, 100, true)
            .unwrap();
        assert_eq!(
            (r.type_, r.bytes_after, r.data.len()),
            (Atom::STRING, 12, 0)
        );
        // Offset past the end is a BadValue
        assert_eq!(
            s.get_property_request(w(0x10), prop, Atom::NONE, 4, 1, false),
            Err(error_code::BAD_VALUE)
        );
        // Full read with delete
        let r = s
            .get_property_request(w(0x10), prop, Atom::STRING, 0, 100, true)
            .unwrap();
        assert_eq!(r.data, b"hello world!");
        let ev = s.take_client_events(C2);
        assert_eq!(codes(&ev), vec![event_code::PROPERTY_NOTIFY]);
        assert_eq!(ev[0][16], PROPERTY_DELETED);
        assert!(s.list_properties(w(0x10)).is_empty());
    }

    #[test]
    fn rotate_properties_rotates_values() {
        let mut s = server();
        let root = s.root_window();
        create(&mut s, C1, 0x10, root, 0, 0, 10, 10);
        let atoms = [Atom::new(9), Atom::new(10), Atom::new(11)];
        for (i, a) in atoms.iter().enumerate() {
            s.change_property(w(0x10), *a, Atom::STRING, 8, 0, vec![b'a' + i as u8])
                .unwrap();
        }
        select(&mut s, C1, w(0x10), event_mask::PROPERTY_CHANGE);
        s.rotate_properties(w(0x10), &atoms, 1).unwrap();
        let get = |s: &Server, a: Atom| {
            s.get_property(w(0x10), a, None, 0, 0, false)
                .unwrap()
                .data
                .clone()
        };
        assert_eq!(get(&s, atoms[0]), b"c");
        assert_eq!(get(&s, atoms[1]), b"a");
        assert_eq!(get(&s, atoms[2]), b"b");
        assert_eq!(s.take_client_events(C1).len(), 3);
        assert_eq!(
            s.rotate_properties(w(0x10), &[Atom::new(9), Atom::new(50)], 1),
            Err(error_code::BAD_MATCH)
        );
        assert_eq!(
            s.rotate_properties(w(0x10), &[Atom::new(9), Atom::new(9)], 1),
            Err(error_code::BAD_MATCH)
        );
    }

    #[test]
    fn selection_ownership_transitions() {
        let mut s = server();
        let root = s.root_window();
        create(&mut s, C1, 0x10, root, 0, 0, 10, 10);
        create(&mut s, C2, 0x20, root, 0, 0, 10, 10);
        let sel = Atom::PRIMARY;

        // No owner: ConvertSelection replies SelectionNotify(property=None)
        s.convert_selection(C2, w(0x20), sel, Atom::STRING, Atom::new(100), 5)
            .unwrap();
        let ev = s.take_client_events(C2);
        assert_eq!(codes(&ev), vec![event_code::SELECTION_NOTIFY]);
        assert_eq!(u32_at(&ev[0], 20), 0);

        s.set_selection_owner(C1, w(0x10), sel, 1000).unwrap();
        assert_eq!(s.get_selection_owner(sel), w(0x10));

        // ConvertSelection is forwarded to the owner as SelectionRequest
        s.convert_selection(C2, w(0x20), sel, Atom::STRING, Atom::new(100), 1001)
            .unwrap();
        let ev = s.take_client_events(C1);
        assert_eq!(codes(&ev), vec![event_code::SELECTION_REQUEST]);
        assert_eq!(u32_at(&ev[0], 8), 0x10);
        assert_eq!(u32_at(&ev[0], 12), 0x20);
        assert_eq!(u32_at(&ev[0], 24), 100);

        // Older timestamps are ignored
        s.set_selection_owner(C2, w(0x20), sel, 999).unwrap();
        assert_eq!(s.get_selection_owner(sel), w(0x10));

        // New owner: the previous owner gets SelectionClear
        s.set_selection_owner(C2, w(0x20), sel, 2000).unwrap();
        let ev = s.take_client_events(C1);
        assert_eq!(codes(&ev), vec![event_code::SELECTION_CLEAR]);
        assert_eq!(u32_at(&ev[0], 8), 0x10);
        assert_eq!(s.get_selection_owner(sel), w(0x20));

        // Owner disconnect reverts the selection to None
        s.disconnect_client(C2);
        assert_eq!(s.get_selection_owner(sel), Window::NONE);
    }

    #[test]
    fn send_event_delivery_rules() {
        let mut s = server();
        s.set_security_policy(crate::security::SecurityPolicy::permissive());
        let root = s.root_window();
        create(&mut s, C1, 0x10, root, 0, 0, 10, 10);
        create(&mut s, C1, 0x11, w(0x10), 0, 0, 5, 5);
        let mut msg = [0u8; 32];
        msg[0] = event_code::CLIENT_MESSAGE;

        // Empty mask: goes to the window's creator, with the synthetic bit
        s.send_event(C2, false, 0x11, 0, msg).unwrap();
        let ev = s.take_client_events(C1);
        assert_eq!(codes(&ev), vec![event_code::CLIENT_MESSAGE | 0x80]);

        // Root has no creator: nothing delivered for an empty mask
        s.send_event(C1, false, root.id().get(), 0, msg).unwrap();
        assert!(s.take_client_events(C1).is_empty());

        // Mask without propagate: only selectors of the destination
        select(&mut s, C2, w(0x10), event_mask::STRUCTURE_NOTIFY);
        s.send_event(C1, false, 0x11, event_mask::STRUCTURE_NOTIFY, msg)
            .unwrap();
        assert!(s.take_client_events(C2).is_empty());

        // With propagate: goes up to the first window with a selector
        s.send_event(C1, true, 0x11, event_mask::STRUCTURE_NOTIFY, msg)
            .unwrap();
        assert_eq!(s.take_client_events(C2).len(), 1);

        // do-not-propagate stops propagation
        s.apply_window_attributes(
            w(0x11),
            C1,
            &WindowAttributes {
                do_not_propagate_mask: Some(event_mask::STRUCTURE_NOTIFY),
                ..Default::default()
            },
        )
        .unwrap();
        s.send_event(C1, true, 0x11, event_mask::STRUCTURE_NOTIFY, msg)
            .unwrap();
        assert!(s.take_client_events(C2).is_empty());

        // Bad window / bad event code
        assert_eq!(
            s.send_event(C1, false, 0x999, 0, msg),
            Err(error_code::BAD_WINDOW)
        );
        let mut bad = msg;
        bad[0] = 0;
        assert_eq!(
            s.send_event(C1, false, 0x11, 0, bad),
            Err(error_code::BAD_VALUE)
        );
    }

    #[test]
    fn send_event_policy_blocks_cross_client_input() {
        let mut s = server();
        s.set_security_policy(crate::security::SecurityPolicy {
            window_isolation: false,
            ..Default::default()
        });
        let root = s.root_window();
        create(&mut s, C1, 0x10, root, 0, 0, 10, 10);
        let mut key = [0u8; 32];
        key[0] = event_code::KEY_PRESS;
        s.send_event(C2, false, 0x10, 0, key).unwrap();
        assert!(s.take_client_events(C1).is_empty());
        // Non-input events (e.g. SelectionNotify) are still allowed
        let mut notify = [0u8; 32];
        notify[0] = event_code::SELECTION_NOTIFY;
        s.send_event(C2, false, 0x10, 0, notify).unwrap();
        assert_eq!(s.take_client_events(C1).len(), 1);
        // A client may send input events to its own windows
        s.send_event(C1, false, 0x10, 0, key).unwrap();
        assert_eq!(s.take_client_events(C1).len(), 1);
    }

    #[test]
    fn focus_change_generates_focus_events() {
        let mut s = server();
        let root = s.root_window();
        create(&mut s, C1, 0x10, root, 0, 0, 100, 100);
        create(&mut s, C1, 0x11, w(0x10), 0, 0, 10, 10);
        create(&mut s, C1, 0x20, root, 0, 0, 100, 100);
        for id in [0x10, 0x11, 0x20] {
            s.map_window(w(id), C1).unwrap();
            select(&mut s, C1, w(id), event_mask::FOCUS_CHANGE);
        }
        s.take_client_events(C1);

        s.set_input_focus(w(0x11), 2);
        let ev = s.take_client_events(C1);
        // FocusOut(root, PointerRoot), FocusIn(0x10, NonlinearVirtual), FocusIn(0x11, Nonlinear)
        assert_eq!(codes(&ev), vec![event_code::FOCUS_IN, event_code::FOCUS_IN]);
        assert_eq!(
            (u32_at(&ev[0], 4), ev[0][1]),
            (0x10, detail::NONLINEAR_VIRTUAL)
        );
        assert_eq!((u32_at(&ev[1], 4), ev[1][1]), (0x11, detail::NONLINEAR));

        s.set_input_focus(w(0x20), 2);
        let ev = s.take_client_events(C1);
        assert_eq!(
            codes(&ev),
            vec![
                event_code::FOCUS_OUT,
                event_code::FOCUS_OUT,
                event_code::FOCUS_IN
            ]
        );
        assert_eq!(u32_at(&ev[0], 4), 0x11);
        assert_eq!(u32_at(&ev[1], 4), 0x10);

        // Unmapping the focus window reverts to its parent (revert-to Parent)
        s.unmap_window(w(0x20)).unwrap();
        assert_eq!(s.get_input_focus().0, root);
        assert_eq!(s.get_input_focus().1, 0);
    }

    fn press(s: &mut Server, base: Window, code: u8, button: u8, x: i16, y: i16, state: u16) {
        s.handle_pointer_input(
            base,
            DeviceInput {
                code,
                detail: button,
                time: 10,
                root_x: x,
                root_y: y,
                state,
            },
        );
    }

    #[test]
    fn button_events_propagate_and_start_implicit_grab() {
        let mut s = server();
        let root = s.root_window();
        create(&mut s, C1, 0x10, root, 0, 0, 100, 100);
        create(&mut s, C1, 0x11, w(0x10), 10, 10, 20, 20);
        s.map_window(w(0x10), C1).unwrap();
        s.map_window(w(0x11), C1).unwrap();
        select(
            &mut s,
            C1,
            w(0x10),
            event_mask::BUTTON_PRESS | event_mask::BUTTON_RELEASE,
        );
        s.take_client_events(C1);

        // Press inside the child propagates to the parent, child field set
        press(&mut s, w(0x10), event_code::BUTTON_PRESS, 1, 15, 15, 0);
        let ev = s.take_client_events(C1);
        assert_eq!(codes(&ev), vec![event_code::BUTTON_PRESS]);
        assert_eq!(u32_at(&ev[0], 12), 0x10);
        assert_eq!(u32_at(&ev[0], 16), 0x11);
        assert_eq!((i16_at(&ev[0], 24), i16_at(&ev[0], 26)), (15, 15));
        assert!(s
            .pointer_grab
            .as_ref()
            .is_some_and(|g| g.kind == GrabKind::Implicit));

        // Release outside every window still goes to the grab window
        press(&mut s, root, event_code::BUTTON_RELEASE, 1, 500, 500, 0x100);
        let ev = s.take_client_events(C1);
        assert_eq!(codes(&ev), vec![event_code::BUTTON_RELEASE]);
        assert_eq!(u32_at(&ev[0], 12), 0x10);
        assert!(s.pointer_grab.is_none());
    }

    #[test]
    fn passive_button_grab_activates_on_matching_press() {
        let mut s = server();
        let root = s.root_window();
        create(&mut s, C1, 0x10, root, 0, 0, 100, 100);
        s.map_window(w(0x10), C1).unwrap();
        select(&mut s, C1, w(0x10), event_mask::BUTTON_PRESS);
        s.set_security_policy(crate::security::SecurityPolicy::permissive());
        let grab = PassiveGrab {
            client: C2,
            window: root,
            detail: 1,
            modifiers: 0x4, // Control
            owner_events: false,
            event_mask: event_mask::BUTTON_PRESS | event_mask::BUTTON_RELEASE,
            pointer_mode: 1,
            keyboard_mode: 1,
            confine_to: Window::NONE,
            cursor: 0,
            xi2: None,
        };
        s.grab_button(grab.clone()).unwrap();
        // A conflicting grab from another client is a BadAccess
        assert_eq!(
            s.grab_button(PassiveGrab {
                client: C1,
                ..grab.clone()
            }),
            Err(error_code::BAD_ACCESS)
        );

        // Without Control: normal delivery to C1
        press(&mut s, w(0x10), event_code::BUTTON_PRESS, 1, 5, 5, 0);
        assert_eq!(s.take_client_events(C1).len(), 1);
        assert!(s.take_client_events(C2).is_empty());
        press(&mut s, w(0x10), event_code::BUTTON_RELEASE, 1, 5, 5, 0x100);
        s.take_client_events(C1);

        // With Control: the grab activates and C2 gets the event on root
        press(&mut s, w(0x10), event_code::BUTTON_PRESS, 1, 5, 5, 0x4);
        assert!(s.take_client_events(C1).is_empty());
        let ev = s.take_client_events(C2);
        assert_eq!(codes(&ev), vec![event_code::BUTTON_PRESS]);
        assert_eq!(u32_at(&ev[0], 12), root.id().get());
        press(&mut s, w(0x10), event_code::BUTTON_RELEASE, 1, 5, 5, 0x104);
        assert_eq!(s.take_client_events(C2).len(), 1);
        assert!(s.pointer_grab.is_none());

        s.ungrab_button(C2, root, 0, ANY_MODIFIER);
        assert!(s.button_grabs.is_empty());
    }

    #[test]
    fn active_pointer_grab_redirects_motion() {
        let mut s = server();
        let root = s.root_window();
        create(&mut s, C1, 0x10, root, 0, 0, 100, 100);
        create(&mut s, C2, 0x20, root, 200, 0, 100, 100);
        s.map_window(w(0x10), C1).unwrap();
        s.map_window(w(0x20), C2).unwrap();
        select(&mut s, C1, w(0x10), event_mask::POINTER_MOTION);
        select(&mut s, C2, w(0x20), event_mask::POINTER_MOTION);
        s.take_client_events(C1);
        s.take_client_events(C2);

        let status = s.grab_pointer(
            C2,
            w(0x20),
            false,
            event_mask::POINTER_MOTION,
            1,
            1,
            Window::NONE,
            0,
            0,
        );
        assert_eq!(status, grab_status::SUCCESS);
        assert_eq!(
            s.grab_pointer(C1, w(0x10), false, 0, 1, 1, Window::NONE, 0, 0),
            grab_status::ALREADY_GRABBED
        );
        press(&mut s, w(0x10), event_code::MOTION_NOTIFY, 0, 50, 50, 0);
        assert!(s.take_client_events(C1).is_empty());
        let ev = s.take_client_events(C2);
        assert_eq!(codes(&ev), vec![event_code::MOTION_NOTIFY]);
        assert_eq!(u32_at(&ev[0], 12), 0x20);
        assert_eq!(i16_at(&ev[0], 24), -150);

        s.ungrab_pointer(C2, 0);
        press(&mut s, w(0x10), event_code::MOTION_NOTIFY, 0, 51, 50, 0);
        assert_eq!(s.take_client_events(C1).len(), 1);
    }

    #[test]
    fn key_events_follow_focus_and_passive_key_grabs() {
        let mut s = server();
        s.set_security_policy(crate::security::SecurityPolicy::permissive());
        let root = s.root_window();
        create(&mut s, C1, 0x10, root, 0, 0, 100, 100);
        s.map_window(w(0x10), C1).unwrap();
        select(
            &mut s,
            C1,
            w(0x10),
            event_mask::KEY_PRESS | event_mask::KEY_RELEASE,
        );
        s.set_input_focus(w(0x10), 1);
        s.take_client_events(C1);
        let key = |code, state| DeviceInput {
            code,
            detail: 38,
            time: 1,
            root_x: 500,
            root_y: 500,
            state,
        };
        s.handle_key_input(key(event_code::KEY_PRESS, 0));
        let ev = s.take_client_events(C1);
        assert_eq!(codes(&ev), vec![event_code::KEY_PRESS]);
        assert_eq!(u32_at(&ev[0], 12), 0x10);
        s.handle_key_input(key(event_code::KEY_RELEASE, 0));
        s.take_client_events(C1);

        s.grab_key(PassiveGrab {
            client: C2,
            window: root,
            detail: 38,
            modifiers: 0x8,
            owner_events: false,
            event_mask: 0,
            pointer_mode: 1,
            keyboard_mode: 1,
            confine_to: Window::NONE,
            cursor: 0,
            xi2: None,
        })
        .unwrap();
        s.handle_key_input(key(event_code::KEY_PRESS, 0x8));
        s.handle_key_input(key(event_code::KEY_RELEASE, 0x8));
        assert!(s.take_client_events(C1).is_empty());
        assert_eq!(
            codes(&s.take_client_events(C2)),
            vec![event_code::KEY_PRESS, event_code::KEY_RELEASE]
        );
        assert!(s.keyboard_grab.is_none());

        // Focus None discards keyboard events
        s.set_input_focus(Window::NONE, 0);
        s.take_client_events(C1);
        s.handle_key_input(key(event_code::KEY_PRESS, 0));
        assert!(s.take_client_events(C1).is_empty());
    }

    #[test]
    fn keyboard_grab_policy_requires_focus() {
        let mut s = server();
        let root = s.root_window();
        create(&mut s, C1, 0x10, root, 0, 0, 100, 100);
        create(&mut s, C2, 0x20, root, 0, 0, 100, 100);
        s.map_window(w(0x10), C1).unwrap();
        s.map_window(w(0x20), C2).unwrap();
        s.set_input_focus(w(0x10), 1);
        // Default policy: only the client holding the focus may grab
        assert_eq!(
            s.grab_keyboard(C2, w(0x20), false, 1, 1, 0),
            grab_status::ALREADY_GRABBED
        );
        assert_eq!(
            s.grab_keyboard(C1, w(0x10), false, 1, 1, 0),
            grab_status::SUCCESS
        );
        s.ungrab_keyboard(C1, 0);
        assert!(s.keyboard_grab.is_none());
        // Passive key grabs on other clients' windows are refused
        let grab = PassiveGrab {
            client: C2,
            window: root,
            detail: 0,
            modifiers: ANY_MODIFIER,
            owner_events: false,
            event_mask: 0,
            pointer_mode: 1,
            keyboard_mode: 1,
            confine_to: Window::NONE,
            cursor: 0,
            xi2: None,
        };
        assert_eq!(s.grab_key(grab), Err(error_code::BAD_ACCESS));
    }

    #[test]
    fn crossing_events_between_siblings() {
        let mut s = server();
        let root = s.root_window();
        create(&mut s, C1, 0x10, root, 0, 0, 100, 100);
        create(&mut s, C1, 0x11, w(0x10), 0, 0, 50, 100);
        create(&mut s, C1, 0x12, w(0x10), 50, 0, 50, 100);
        for id in [0x10, 0x11, 0x12] {
            s.map_window(w(id), C1).unwrap();
            select(
                &mut s,
                C1,
                w(id),
                event_mask::ENTER_WINDOW | event_mask::LEAVE_WINDOW,
            );
        }
        press(&mut s, w(0x10), event_code::MOTION_NOTIFY, 0, 10, 10, 0);
        let ev = s.take_client_events(C1);
        // root -> 0x11: Enter(0x10, Virtual) + Enter(0x11, Ancestor); root has no selector
        assert_eq!(
            codes(&ev),
            vec![event_code::ENTER_NOTIFY, event_code::ENTER_NOTIFY]
        );
        assert_eq!((u32_at(&ev[0], 12), ev[0][1]), (0x10, detail::VIRTUAL));
        assert_eq!((u32_at(&ev[1], 12), ev[1][1]), (0x11, detail::ANCESTOR));

        press(&mut s, w(0x10), event_code::MOTION_NOTIFY, 0, 60, 10, 0);
        let ev = s.take_client_events(C1);
        assert_eq!(
            codes(&ev),
            vec![event_code::LEAVE_NOTIFY, event_code::ENTER_NOTIFY]
        );
        assert_eq!((u32_at(&ev[0], 12), ev[0][1]), (0x11, detail::NONLINEAR));
        assert_eq!((u32_at(&ev[1], 12), ev[1][1]), (0x12, detail::NONLINEAR));
        assert_eq!(s.pointer_window(), w(0x12));
    }

    #[test]
    fn kill_client_and_close_down_mode() {
        let mut s = server();
        let root = s.root_window();
        create(&mut s, C1, 0x0200_0001, root, 0, 0, 10, 10);
        s.track_window(C1, 0x0200_0001);
        // Unknown resource
        assert_eq!(s.kill_client(0x0500_0000), Err(error_code::BAD_VALUE));
        // Live client: marked for disconnect
        s.kill_client(0x0200_0001).unwrap();
        assert!(s.is_client_killed(C1));
        s.disconnect_client(C1);
        assert!(!s.window_exists(w(0x0200_0001)));

        // RetainPermanent keeps resources after disconnect until KillClient
        let c3 = s.register_client();
        create(&mut s, c3, 0x0200_0002, root, 0, 0, 10, 10);
        s.track_window(c3, 0x0200_0002);
        s.set_close_down_mode(c3, 1);
        s.disconnect_client(c3);
        assert!(s.window_exists(w(0x0200_0002)));
        s.kill_client(0x0200_0002).unwrap();
        assert!(!s.window_exists(w(0x0200_0002)));

        // RetainTemporary resources are freed by KillClient(AllTemporary)
        let c4 = s.register_client();
        create(&mut s, c4, 0x0200_0003, root, 0, 0, 10, 10);
        s.track_window(c4, 0x0200_0003);
        s.set_close_down_mode(c4, 2);
        s.disconnect_client(c4);
        assert!(s.window_exists(w(0x0200_0003)));
        s.kill_client(0).unwrap();
        assert!(!s.window_exists(w(0x0200_0003)));
    }

    #[test]
    fn disconnect_releases_event_selections_and_grabs() {
        let mut s = server();
        let root = s.root_window();
        create(&mut s, C1, 0x10, root, 0, 0, 10, 10);
        s.map_window(w(0x10), C1).unwrap();
        select(&mut s, C2, w(0x10), event_mask::EXPOSURE);
        assert_eq!(
            s.grab_pointer(C2, w(0x10), false, 0, 1, 1, Window::NONE, 0, 0),
            grab_status::SUCCESS
        );
        s.disconnect_client(C2);
        assert_eq!(s.get_window_info(w(0x10)).unwrap().event_mask, 0);
        assert!(s.pointer_grab.is_none());
    }

    #[test]
    fn screen_capture_policy() {
        let mut s = server();
        let root = s.root_window();
        create(&mut s, C1, 0x10, root, 0, 0, 10, 10);
        let data = 0x10u32.to_le_bytes();
        assert_eq!(s.check_request_policy(C2, 73, &data), None);
        s.set_security_policy(crate::security::SecurityPolicy::strict());
        assert_eq!(
            s.check_request_policy(C2, 73, &data),
            Some(error_code::BAD_ACCESS)
        );
        assert_eq!(s.check_request_policy(C1, 73, &data), None);
        let root_data = root.id().get().to_le_bytes();
        assert_eq!(
            s.check_request_policy(C1, 73, &root_data),
            Some(error_code::BAD_ACCESS)
        );
    }

    #[test]
    fn native_close_sends_wm_delete_window_or_kills() {
        let mut s = server();
        let root = s.root_window();
        create(&mut s, C1, 0x10, root, 0, 0, 10, 10);
        create(&mut s, C1, 0x11, w(0x10), 0, 0, 5, 5);
        let wm_protocols = s.intern_atom("WM_PROTOCOLS", false).unwrap();
        let wm_delete = s.intern_atom("WM_DELETE_WINDOW", false).unwrap();
        s.change_property(
            w(0x10),
            wm_protocols,
            Atom::ATOM,
            32,
            0,
            wm_delete.get().to_le_bytes().to_vec(),
        )
        .unwrap();
        // Close reported for a child: acts on the top-level
        s.native_close_request(w(0x11));
        let ev = s.take_client_events(C1);
        assert_eq!(codes(&ev), vec![event_code::CLIENT_MESSAGE]);
        assert_eq!(u32_at(&ev[0], 4), 0x10);
        assert_eq!(u32_at(&ev[0], 8), wm_protocols.get());
        assert_eq!(u32_at(&ev[0], 12), wm_delete.get());
        assert!(!s.is_client_killed(C1));

        // Without WM_DELETE_WINDOW the owning client is killed
        create(&mut s, C2, 0x20, root, 0, 0, 10, 10);
        s.native_close_request(w(0x20));
        assert!(s.is_client_killed(C2));
    }

    #[test]
    fn attribute_and_configure_parsing() {
        // event-mask (bit 11) and override-redirect (bit 9)
        let mut values = Vec::new();
        values.extend_from_slice(&1u32.to_le_bytes());
        values.extend_from_slice(&0x8000u32.to_le_bytes());
        let a = WindowAttributes::parse((1 << 9) | (1 << 11), &values);
        assert_eq!(a.override_redirect, Some(true));
        assert_eq!(a.event_mask, Some(0x8000));

        let mut values = Vec::new();
        values.extend_from_slice(&(-5i32 as u32).to_le_bytes());
        values.extend_from_slice(&300u32.to_le_bytes());
        values.extend_from_slice(&1u32.to_le_bytes());
        let c = WindowChanges::parse(0x01 | 0x04 | 0x40, &values);
        assert_eq!(c.x, Some(-5));
        assert_eq!(c.width, Some(300));
        assert_eq!(c.stack_mode, Some(1));
        assert_eq!(c.value_mask(), 0x45);
    }

    fn key_input(code: u8, detail: u8, state: u16) -> DeviceInput {
        DeviceInput {
            code,
            detail,
            time: 10,
            root_x: 5,
            root_y: 5,
            state,
        }
    }

    /// Two mapped top-levels: 0x10 (C1, 0,0 100x100) with child 0x11 (C1),
    /// and 0x20 (C2) elsewhere. Permissive policy.
    fn grab_setup() -> Server {
        let mut s = server();
        s.set_security_policy(crate::security::SecurityPolicy::permissive());
        let root = s.root_window();
        create(&mut s, C1, 0x10, root, 0, 0, 100, 100);
        create(&mut s, C1, 0x11, w(0x10), 10, 10, 50, 50);
        create(&mut s, C2, 0x20, root, 200, 0, 100, 100);
        for id in [0x10, 0x11, 0x20] {
            s.map_window(w(id), 1).unwrap();
        }
        // Pointer inside 0x11
        press(&mut s, w(0x10), event_code::MOTION_NOTIFY, 0, 20, 20, 0);
        s.take_client_events(C1);
        s.take_client_events(C2);
        s
    }

    #[test]
    fn sync_passive_grab_freezes_until_allow_events() {
        let mut s = grab_setup();
        let all =
            event_mask::BUTTON_PRESS | event_mask::BUTTON_RELEASE | event_mask::POINTER_MOTION;
        select(&mut s, C1, w(0x11), event_mask::BUTTON_PRESS);
        s.grab_button(PassiveGrab {
            client: C2,
            window: w(0x10),
            detail: 1,
            modifiers: ANY_MODIFIER,
            owner_events: false,
            event_mask: all,
            pointer_mode: GRAB_MODE_SYNC,
            keyboard_mode: GRAB_MODE_ASYNC,
            confine_to: Window::NONE,
            cursor: 0,
            xi2: None,
        })
        .unwrap();

        press(&mut s, w(0x10), event_code::BUTTON_PRESS, 1, 20, 20, 0);
        assert_eq!(
            codes(&s.take_client_events(C2)),
            vec![event_code::BUTTON_PRESS]
        );
        assert_eq!(
            s.freeze_state(InputDevice::Pointer),
            FreezeState::FrozenWithEvent
        );
        assert!(s.device_frozen(InputDevice::Pointer));
        assert!(!s.device_frozen(InputDevice::Keyboard));

        // Frozen: motion is queued (and compressed), nothing is delivered
        press(&mut s, w(0x10), event_code::MOTION_NOTIFY, 0, 21, 21, 0x100);
        press(&mut s, w(0x10), event_code::MOTION_NOTIFY, 0, 22, 22, 0x100);
        assert!(s.take_client_events(C2).is_empty());
        assert_eq!(s.sync.queue.len(), 1);
        assert_eq!(s.last_pointer_x, 20);

        // AllowEvents from another client has no effect
        s.allow_events(C1, 0, 0);
        assert!(s.device_frozen(InputDevice::Pointer));

        // SyncPointer: the queued motion is delivered (motion never freezes),
        // the next button event freezes the pointer again
        s.allow_events(C2, 1, 0);
        assert_eq!(
            codes(&s.take_client_events(C2)),
            vec![event_code::MOTION_NOTIFY]
        );
        assert_eq!(s.last_pointer_x, 22);
        assert_eq!(
            s.freeze_state(InputDevice::Pointer),
            FreezeState::FreezeNextEvent
        );
        press(&mut s, w(0x10), event_code::BUTTON_PRESS, 2, 22, 22, 0x100);
        assert_eq!(
            codes(&s.take_client_events(C2)),
            vec![event_code::BUTTON_PRESS]
        );
        assert_eq!(
            s.freeze_state(InputDevice::Pointer),
            FreezeState::FrozenWithEvent
        );

        // AsyncPointer thaws; releasing all buttons ends the passive grab
        press(
            &mut s,
            w(0x10),
            event_code::BUTTON_RELEASE,
            2,
            22,
            22,
            0x300,
        );
        assert!(s.take_client_events(C2).is_empty());
        s.allow_events(C2, 0, 0);
        assert_eq!(
            codes(&s.take_client_events(C2)),
            vec![event_code::BUTTON_RELEASE]
        );
        press(
            &mut s,
            w(0x10),
            event_code::BUTTON_RELEASE,
            1,
            22,
            22,
            0x100,
        );
        assert!(s.pointer_grab.is_none());
        assert_eq!(
            s.freeze_state(InputDevice::Pointer),
            FreezeState::NotGrabbed
        );
        assert!(s.sync.queue.is_empty());
    }

    #[test]
    fn replay_pointer_delivers_to_the_next_client() {
        let mut s = grab_setup();
        select(&mut s, C1, w(0x11), event_mask::BUTTON_PRESS);
        s.grab_button(PassiveGrab {
            client: C2,
            window: w(0x10),
            detail: 0,
            modifiers: ANY_MODIFIER,
            owner_events: false,
            event_mask: event_mask::BUTTON_PRESS,
            pointer_mode: GRAB_MODE_SYNC,
            keyboard_mode: GRAB_MODE_ASYNC,
            confine_to: Window::NONE,
            cursor: 0,
            xi2: None,
        })
        .unwrap();
        press(&mut s, w(0x10), event_code::BUTTON_PRESS, 1, 20, 20, 0);
        assert_eq!(s.take_client_events(C2).len(), 1);
        assert!(s.take_client_events(C1).is_empty());
        // Motion while frozen waits behind the replayed press
        press(&mut s, w(0x10), event_code::MOTION_NOTIFY, 0, 25, 25, 0x100);

        s.allow_events(C2, 2, 0); // ReplayPointer
        let ev = s.take_client_events(C1);
        assert_eq!(codes(&ev), vec![event_code::BUTTON_PRESS]);
        assert_eq!(u32_at(&ev[0], 12), 0x11);
        // C1 now holds the implicit grab, the queued motion was processed
        let grab = s.pointer_grab.clone().unwrap();
        assert_eq!((grab.client, grab.kind), (C1, GrabKind::Implicit));
        assert!(!s.device_frozen(InputDevice::Pointer));
        assert_eq!(s.last_pointer_x, 25);
        // Replay is only valid when frozen with an event
        s.allow_events(C2, 2, 0);
        assert_eq!(s.pointer_grab.unwrap().client, C1);
    }

    #[test]
    fn sync_keyboard_grab_freezes_keys_and_pointer() {
        let mut s = grab_setup();
        select(&mut s, C1, w(0x11), event_mask::POINTER_MOTION);
        s.set_input_focus(w(0x10), 1);
        // Keyboard sync, pointer sync: both devices freeze
        assert_eq!(
            s.grab_keyboard(C2, w(0x20), false, GRAB_MODE_SYNC, GRAB_MODE_SYNC, 0),
            grab_status::SUCCESS
        );
        assert_eq!(
            s.freeze_state(InputDevice::Keyboard),
            FreezeState::FrozenNoEvent
        );
        assert!(s.device_frozen(InputDevice::Pointer));
        // Another client cannot grab the frozen pointer
        assert_eq!(
            s.grab_pointer(C1, w(0x10), false, 0, 1, 1, Window::NONE, 0, 0),
            grab_status::FROZEN
        );
        s.take_client_events(C2);
        s.handle_key_input(key_input(event_code::KEY_PRESS, 38, 0));
        press(&mut s, w(0x10), event_code::MOTION_NOTIFY, 0, 30, 30, 0);
        assert!(s.take_client_events(C2).is_empty());
        assert!(s.take_client_events(C1).is_empty());
        assert!(!s.key_is_down(38));

        // SyncKeyboard: the queued press is processed, then the keyboard
        // freezes again; the pointer stays frozen
        s.allow_events(C2, 4, 0);
        assert_eq!(
            codes(&s.take_client_events(C2)),
            vec![event_code::KEY_PRESS]
        );
        assert!(s.key_is_down(38));
        assert_eq!(
            s.freeze_state(InputDevice::Keyboard),
            FreezeState::FrozenWithEvent
        );
        assert!(s.device_frozen(InputDevice::Pointer));
        assert!(s.take_client_events(C1).is_empty());

        // AsyncKeyboard thaws only the keyboard
        s.allow_events(C2, 3, 0);
        s.handle_key_input(key_input(event_code::KEY_RELEASE, 38, 0));
        assert_eq!(
            codes(&s.take_client_events(C2)),
            vec![event_code::KEY_RELEASE]
        );
        assert_eq!(s.freeze_state(InputDevice::Keyboard), FreezeState::Thawed);
        // AsyncBoth needs both devices frozen by the client: no effect
        s.allow_events(C2, 6, 0);
        assert!(s.device_frozen(InputDevice::Pointer));
        // AsyncPointer releases the pointer frozen by the keyboard grab
        s.allow_events(C2, 0, 0);
        assert!(!s.device_frozen(InputDevice::Pointer));
        assert_eq!(
            codes(&s.take_client_events(C1)),
            vec![event_code::MOTION_NOTIFY]
        );

        // SyncBoth then a key event freezes both devices
        s.grab_keyboard(C2, w(0x20), false, GRAB_MODE_SYNC, GRAB_MODE_SYNC, 0);
        s.allow_events(C2, 7, 0);
        assert!(!s.device_frozen(InputDevice::Pointer));
        assert!(!s.device_frozen(InputDevice::Keyboard));
        s.handle_key_input(key_input(event_code::KEY_PRESS, 39, 0));
        assert!(s.device_frozen(InputDevice::Keyboard));
        assert!(s.device_frozen(InputDevice::Pointer));
        // AsyncBoth: both frozen by C2, both thaw and queued motion flows
        press(&mut s, w(0x10), event_code::MOTION_NOTIFY, 0, 31, 31, 0);
        s.take_client_events(C1);
        s.allow_events(C2, 6, 0);
        assert!(!s.device_frozen(InputDevice::Keyboard));
        assert!(!s.device_frozen(InputDevice::Pointer));
        assert_eq!(
            codes(&s.take_client_events(C1)),
            vec![event_code::MOTION_NOTIFY]
        );

        // Ungrabbing thaws everything and replays queued events
        s.grab_keyboard(C2, w(0x20), false, GRAB_MODE_SYNC, GRAB_MODE_SYNC, 0);
        press(&mut s, w(0x10), event_code::MOTION_NOTIFY, 0, 32, 32, 0);
        assert!(s.take_client_events(C1).is_empty());
        s.ungrab_keyboard(C2, 0);
        assert!(!s.device_frozen(InputDevice::Pointer));
        assert!(!s.device_frozen(InputDevice::Keyboard));
        assert_eq!(
            codes(&s.take_client_events(C1)),
            vec![event_code::MOTION_NOTIFY]
        );
    }

    #[test]
    fn replay_keyboard_reaches_focus_client() {
        let mut s = grab_setup();
        select(&mut s, C1, w(0x10), event_mask::KEY_PRESS);
        s.set_input_focus(w(0x10), 1);
        s.grab_key(PassiveGrab {
            client: C2,
            window: s.root_window(),
            detail: 38,
            modifiers: ANY_MODIFIER,
            owner_events: false,
            event_mask: 0,
            pointer_mode: GRAB_MODE_ASYNC,
            keyboard_mode: GRAB_MODE_SYNC,
            confine_to: Window::NONE,
            cursor: 0,
            xi2: None,
        })
        .unwrap();
        s.take_client_events(C1);
        s.take_client_events(C2);
        s.handle_key_input(key_input(event_code::KEY_PRESS, 38, 0));
        assert!(s
            .take_client_events(C1)
            .iter()
            .all(|e| e[0] != event_code::KEY_PRESS));
        assert_eq!(
            codes(&s.take_client_events(C2)),
            vec![event_code::KEY_PRESS]
        );
        assert_eq!(
            s.freeze_state(InputDevice::Keyboard),
            FreezeState::FrozenWithEvent
        );
        s.allow_events(C2, 5, 0); // ReplayKeyboard
        assert!(s.keyboard_grab.is_none());
        let ev = s.take_client_events(C1);
        assert!(ev
            .iter()
            .any(|e| e[0] == event_code::KEY_PRESS && u32_at(e, 12) == 0x10));
    }

    #[test]
    fn grab_activation_generates_grab_and_ungrab_crossings() {
        let mut s = grab_setup();
        let crossing = event_mask::ENTER_WINDOW | event_mask::LEAVE_WINDOW;
        select(&mut s, C1, w(0x11), crossing);
        select(&mut s, C2, w(0x20), crossing);
        assert_eq!(
            s.grab_pointer(C2, w(0x20), false, crossing, 1, 1, Window::NONE, 0, 0),
            grab_status::SUCCESS
        );
        // Leave(Grab) on the pointer window, Enter(Grab) on the grab window
        let ev = s.take_client_events(C1);
        assert_eq!(codes(&ev), vec![event_code::LEAVE_NOTIFY]);
        assert_eq!(
            (ev[0][1], ev[0][30]),
            (detail::NONLINEAR, crossing_mode::GRAB)
        );
        let ev = s.take_client_events(C2);
        assert_eq!(codes(&ev), vec![event_code::ENTER_NOTIFY]);
        assert_eq!(ev[0][30], crossing_mode::GRAB);
        s.ungrab_pointer(C2, 0);
        let ev = s.take_client_events(C2);
        assert_eq!(codes(&ev), vec![event_code::LEAVE_NOTIFY]);
        assert_eq!(ev[0][30], crossing_mode::UNGRAB);
        let ev = s.take_client_events(C1);
        assert_eq!(codes(&ev), vec![event_code::ENTER_NOTIFY]);
        assert_eq!(ev[0][30], crossing_mode::UNGRAB);

        // Passive key grab activation: FocusOut/FocusIn with mode Grab
        select(&mut s, C1, w(0x10), event_mask::FOCUS_CHANGE);
        select(&mut s, C2, w(0x20), event_mask::FOCUS_CHANGE);
        s.set_input_focus(w(0x10), 1);
        s.take_client_events(C1);
        s.grab_key(PassiveGrab {
            client: C2,
            window: w(0x20),
            detail: 0,
            modifiers: ANY_MODIFIER,
            owner_events: false,
            event_mask: 0,
            pointer_mode: 1,
            keyboard_mode: 1,
            confine_to: Window::NONE,
            cursor: 0,
            xi2: None,
        })
        .unwrap();
        // Focus inside 0x20 so its passive grab is on the key path
        s.set_input_focus(w(0x20), 1);
        s.take_client_events(C1);
        s.take_client_events(C2);
        s.handle_key_input(key_input(event_code::KEY_PRESS, 38, 0));
        assert!(s.keyboard_grab.is_some());
        s.handle_key_input(key_input(event_code::KEY_RELEASE, 38, 0));
        assert!(s.keyboard_grab.is_none());
        // Grab and focus window coincide: no focus events
        assert!(s
            .take_client_events(C2)
            .iter()
            .all(|e| e[0] != event_code::FOCUS_IN && e[0] != event_code::FOCUS_OUT));

        // Active grab on another window: FocusOut(Grab) then FocusIn(Grab)
        s.set_input_focus(w(0x10), 1);
        s.take_client_events(C1);
        s.take_client_events(C2);
        s.grab_keyboard(C2, w(0x20), false, 1, 1, 0);
        let ev = s.take_client_events(C1);
        assert_eq!(codes(&ev), vec![event_code::FOCUS_OUT]);
        assert_eq!(ev[0][8], crossing_mode::GRAB);
        let ev = s.take_client_events(C2);
        assert_eq!(codes(&ev), vec![event_code::FOCUS_IN]);
        assert_eq!(ev[0][8], crossing_mode::GRAB);
        s.ungrab_keyboard(C2, 0);
        assert_eq!(s.take_client_events(C2)[0][8], crossing_mode::UNGRAB);
        assert_eq!(s.take_client_events(C1)[0][8], crossing_mode::UNGRAB);
    }

    #[test]
    fn pointer_motion_hint_throttles_motion() {
        let mut s = grab_setup();
        select(
            &mut s,
            C1,
            w(0x11),
            event_mask::POINTER_MOTION | event_mask::POINTER_MOTION_HINT,
        );
        press(&mut s, w(0x10), event_code::MOTION_NOTIFY, 0, 21, 21, 0);
        press(&mut s, w(0x10), event_code::MOTION_NOTIFY, 0, 22, 22, 0);
        let ev = s.take_client_events(C1);
        assert_eq!(codes(&ev), vec![event_code::MOTION_NOTIFY]);
        assert_eq!(ev[0][1], 1); // NotifyHint
                                 // QueryPointer re-arms the hint
        s.reset_motion_hint();
        press(&mut s, w(0x10), event_code::MOTION_NOTIFY, 0, 23, 23, 0);
        press(&mut s, w(0x10), event_code::MOTION_NOTIFY, 0, 24, 24, 0);
        assert_eq!(s.take_client_events(C1).len(), 1);
        // A key state change re-arms it too
        s.handle_key_input(key_input(event_code::KEY_PRESS, 38, 0));
        press(&mut s, w(0x10), event_code::MOTION_NOTIFY, 0, 25, 25, 0);
        assert_eq!(
            codes(&s.take_client_events(C1)),
            vec![event_code::MOTION_NOTIFY]
        );
        // Without the hint every motion is reported with detail Normal
        select(&mut s, C1, w(0x11), event_mask::POINTER_MOTION);
        press(&mut s, w(0x10), event_code::MOTION_NOTIFY, 0, 26, 26, 0);
        press(&mut s, w(0x10), event_code::MOTION_NOTIFY, 0, 27, 27, 0);
        let ev = s.take_client_events(C1);
        assert_eq!(ev.len(), 2);
        assert_eq!(ev[1][1], 0);
    }

    #[test]
    fn circulate_window_restacks_and_notifies() {
        let mut s = server();
        s.set_security_policy(crate::security::SecurityPolicy::permissive());
        let root = s.root_window();
        create(&mut s, C1, 0x10, root, 0, 0, 200, 200);
        create(&mut s, C1, 0x11, w(0x10), 0, 0, 50, 50);
        create(&mut s, C1, 0x12, w(0x10), 25, 25, 50, 50);
        create(&mut s, C1, 0x13, w(0x10), 100, 100, 10, 10); // overlaps nothing
        for id in [0x10, 0x11, 0x12, 0x13] {
            s.map_window(w(id), C1).unwrap();
        }
        select(&mut s, C2, w(0x10), event_mask::SUBSTRUCTURE_NOTIFY);
        select(
            &mut s,
            C1,
            w(0x11),
            event_mask::EXPOSURE | event_mask::STRUCTURE_NOTIFY,
        );
        s.take_client_events(C1);

        // RaiseLowest: 0x11 is occluded by 0x12 and goes to the top
        s.circulate_window(w(0x10), 0, C1).unwrap();
        assert_eq!(s.get_children(w(0x10)), vec![w(0x12), w(0x13), w(0x11)]);
        let ev = s.take_client_events(C2);
        assert_eq!(codes(&ev), vec![event_code::CIRCULATE_NOTIFY]);
        assert_eq!(
            (u32_at(&ev[0], 4), u32_at(&ev[0], 8), ev[0][16]),
            (0x10, 0x11, 0)
        );
        let ev = s.take_client_events(C1);
        assert_eq!(
            codes(&ev),
            vec![event_code::CIRCULATE_NOTIFY, event_code::EXPOSE]
        );

        // LowerHighest: 0x11 occludes 0x12 and goes to the bottom
        s.circulate_window(w(0x10), 1, C1).unwrap();
        assert_eq!(s.get_children(w(0x10)), vec![w(0x11), w(0x12), w(0x13)]);
        assert_eq!(s.take_client_events(C2)[0][16], 1);

        // Nothing occluded: no-op
        s.unmap_window(w(0x12)).unwrap();
        s.take_client_events(C2);
        s.circulate_window(w(0x10), 0, C1).unwrap();
        assert!(s.take_client_events(C2).is_empty());
        s.map_window(w(0x12), C1).unwrap();
        s.take_client_events(C2);

        // SubstructureRedirect by another client: CirculateRequest only
        select(&mut s, C2, w(0x10), event_mask::SUBSTRUCTURE_REDIRECT);
        s.circulate_window(w(0x10), 0, C1).unwrap();
        let ev = s.take_client_events(C2);
        assert_eq!(codes(&ev), vec![event_code::CIRCULATE_REQUEST]);
        assert_eq!((u32_at(&ev[0], 4), u32_at(&ev[0], 8)), (0x10, 0x11));
        assert_eq!(s.get_children(w(0x10))[0], w(0x11));
    }

    #[test]
    fn backend_windows_report_all_input_events() {
        let backend = NullBackend::new();
        let masks = backend.window_event_masks();
        let mut s = Server::new(Box::new(backend)).unwrap();
        s.register_client();
        let root = s.root_window();
        // The client selects nothing at creation (e.g. GTK selects XI2
        // events later): the backend must still report input
        create(&mut s, C1, 0x10, root, 0, 0, 100, 100);
        let m = *masks.lock().unwrap().last().unwrap();
        assert_eq!(m, BACKEND_EVENT_MASK);
        for bit in [
            event_mask::BUTTON_PRESS,
            event_mask::KEY_PRESS,
            event_mask::POINTER_MOTION,
            event_mask::STRUCTURE_NOTIFY,
        ] {
            assert_ne!(m & bit, 0);
        }
        assert_eq!(m & event_mask::SUBSTRUCTURE_REDIRECT, 0);
    }

    #[test]
    fn border_and_reparent_reach_the_backend() {
        let log = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut s = Server::new(Box::new(NullBackend::new().with_log(log.clone()))).unwrap();
        s.register_client();
        let root = s.root_window();
        create(&mut s, C1, 0x10, root, 0, 0, 100, 100);
        create(&mut s, C1, 0x11, root, 0, 0, 10, 10);
        let attrs = WindowAttributes::parse(1 << 3, &0xff0000u32.to_le_bytes());
        assert_eq!(attrs.border_pixel, Some(0xff0000));
        s.apply_window_attributes(w(0x11), C1, &attrs).unwrap();
        s.apply_window_attributes(w(0x11), C1, &attrs).unwrap(); // unchanged
        let changes = WindowChanges {
            border_width: Some(3),
            ..Default::default()
        };
        s.configure_window(w(0x11), &changes, C1).unwrap();
        s.reparent_window(w(0x11), w(0x10), 5, 6, C1).unwrap();
        let bw11 = s.windows[&w(0x11)].0;
        let bw10 = s.windows[&w(0x10)].0;
        assert_eq!(
            *log.lock().unwrap(),
            vec![
                format!("border {} 0 Some(16711680)", bw11),
                format!("border {} 3 Some(16711680)", bw11),
                format!("reparent {} Some({}) 5 6", bw11, bw10),
            ]
        );
    }

    #[test]
    fn window_isolation_policy() {
        let mut s = server();
        s.set_security_policy(crate::security::SecurityPolicy::default());
        let root = s.root_window();
        create(&mut s, C1, 0x10, root, 0, 0, 10, 10);
        create(&mut s, C2, 0x20, root, 0, 0, 10, 10);
        let req = |id: u32| id.to_le_bytes().to_vec();
        // Inspecting or changing another client's window is refused
        assert_eq!(
            s.check_request_policy(C2, 15, &req(0x10)),
            Some(error_code::BAD_WINDOW)
        );
        assert_eq!(
            s.check_request_policy(C2, 3, &req(0x10)),
            Some(error_code::BAD_WINDOW)
        );
        assert_eq!(s.check_request_policy(C2, 14, &req(0x10)), Some(9));
        for opcode in [2, 4, 8, 10, 12, 13, 18, 19] {
            assert_eq!(
                s.check_request_policy(C2, opcode, &req(0x10)),
                Some(error_code::BAD_ACCESS),
                "opcode {}",
                opcode
            );
        }
        let mut reparent = req(0x20);
        reparent.extend_from_slice(&req(0x10));
        assert_eq!(
            s.check_request_policy(C2, 7, &reparent),
            Some(error_code::BAD_ACCESS)
        );
        assert_eq!(
            s.check_request_policy(C2, 113, &req(0x10)),
            Some(error_code::BAD_ACCESS)
        );
        // Own windows and the root are fine
        assert_eq!(s.check_request_policy(C2, 15, &req(0x20)), None);
        assert_eq!(s.check_request_policy(C2, 15, &req(root.id().get())), None);
        assert_eq!(s.check_request_policy(C2, 18, &req(root.id().get())), None);
        assert!(s.isolated_from(C2, w(0x10)));
        assert!(!s.isolated_from(C1, w(0x10)));

        // SendEvent into another client's window is dropped
        let mut notify = [0u8; 32];
        notify[0] = event_code::SELECTION_NOTIFY;
        s.send_event(C2, false, 0x10, 0, notify).unwrap();
        assert!(s.take_client_events(C1).is_empty());

        // ...unless C1 asked C2 to convert a selection into that window
        let primary = Atom::new(1);
        s.set_selection_owner(C2, w(0x20), primary, 0).unwrap();
        s.convert_selection(C1, w(0x10), primary, Atom::new(31), Atom::new(1), 0)
            .unwrap();
        assert!(!s.isolated_from(C2, w(0x10)));
        assert_eq!(s.check_request_policy(C2, 18, &req(0x10)), None);
        s.send_event(C2, false, 0x10, 0, notify).unwrap();
        assert_eq!(
            codes(&s.take_client_events(C1)),
            vec![event_code::SELECTION_NOTIFY | 0x80]
        );
        // The grant ends with the window
        s.destroy_window(w(0x10)).unwrap();
        assert!(s.isolation_grants.is_empty());

        // Disabled isolation allows everything
        s.set_security_policy(crate::security::SecurityPolicy::permissive());
        assert_eq!(s.check_request_policy(C1, 15, &req(0x20)), None);
        assert!(!s.isolated_from(C1, w(0x20)));
    }

    /// Parent 0x10 (100x100 at 0,0) with one 10x10 child at (10, 10) per
    /// win-gravity (0x20 + gravity), all mapped, StructureNotify selected
    /// on the children by C1
    fn gravity_family(s: &mut Server) {
        let root = s.root_window();
        create(s, C1, 0x10, root, 0, 0, 100, 100);
        s.map_window(w(0x10), C1).unwrap();
        for g in 0..=10u8 {
            let id = 0x20 + g as u32;
            create(s, C1, id, w(0x10), 10, 10, 10, 10);
            s.window_info.get_mut(&w(id)).unwrap().win_gravity = g;
            s.map_window(w(id), C1).unwrap();
            select(s, C1, w(id), event_mask::STRUCTURE_NOTIFY);
        }
        s.take_client_events(C1);
    }

    fn pos(s: &Server, id: u32) -> (i16, i16) {
        let i = &s.window_info[&w(id)];
        (i.x, i.y)
    }

    #[test]
    fn resize_moves_children_by_win_gravity() {
        let mut s = server();
        gravity_family(&mut s);
        // Grow by (40, 20) and move the parent by (5, 7)
        let changes = WindowChanges {
            x: Some(5),
            y: Some(7),
            width: Some(140),
            height: Some(120),
            ..Default::default()
        };
        s.configure_window(w(0x10), &changes, C1).unwrap();
        let expected = [
            (1, (10, 10)), // NorthWest
            (2, (30, 10)), // North
            (3, (50, 10)), // NorthEast
            (4, (10, 20)), // West
            (5, (30, 20)), // Center
            (6, (50, 20)), // East
            (7, (10, 30)), // SouthWest
            (8, (30, 30)), // South
            (9, (50, 30)), // SouthEast
            (10, (5, 3)),  // Static: same place on the screen
        ];
        for (g, p) in expected {
            assert_eq!(pos(&s, 0x20 + g), p, "gravity {}", g);
        }
        // Unmap gravity
        assert!(!s.window_info[&w(0x20)].mapped);
        let ev = s.take_client_events(C1);
        let unmap: Vec<_> = ev
            .iter()
            .filter(|e| e[0] == event_code::UNMAP_NOTIFY)
            .collect();
        assert_eq!(unmap.len(), 1);
        assert_eq!(u32_at(unmap[0], 8), 0x20);
        assert_eq!(unmap[0][12], 1); // from-configure
                                     // GravityNotify for every moved child (not NorthWest), with the
                                     // new position
        let gravity: Vec<_> = ev
            .iter()
            .filter(|e| e[0] == event_code::GRAVITY_NOTIFY)
            .map(|e| (u32_at(e, 8), i16_at(e, 12), i16_at(e, 14)))
            .collect();
        assert_eq!(gravity.len(), 9);
        for (g, (x, y)) in expected.iter().skip(1) {
            assert!(gravity.contains(&(0x20 + g, *x, *y)), "gravity {}", g);
        }
        // A move without a resize moves no child
        let changes = WindowChanges {
            x: Some(50),
            ..Default::default()
        };
        s.configure_window(w(0x10), &changes, C1).unwrap();
        assert_eq!(pos(&s, 0x2a), (5, 3));
        assert!(codes(&s.take_client_events(C1)).is_empty());
    }

    #[test]
    fn shrink_moves_children_and_selects_on_parent() {
        let mut s = server();
        gravity_family(&mut s);
        select(
            &mut s,
            C2,
            w(0x10),
            event_mask::STRUCTURE_NOTIFY | event_mask::SUBSTRUCTURE_NOTIFY,
        );
        let changes = WindowChanges {
            width: Some(61),
            height: Some(81),
            ..Default::default()
        };
        s.configure_window(w(0x10), &changes, C1).unwrap();
        // dw = -39, dh = -19 (half: -19, -9)
        assert_eq!(pos(&s, 0x25), (-9, 1)); // Center
        assert_eq!(pos(&s, 0x29), (-29, -9)); // SouthEast
        assert_eq!(pos(&s, 0x2a), (10, 10)); // Static, parent not moved
                                             // SubstructureNotify on the parent: ConfigureNotify first, then
                                             // UnmapNotify / GravityNotify for the children
        let ev = s.take_client_events(C2);
        assert_eq!(ev[0][0], event_code::CONFIGURE_NOTIFY);
        assert_eq!(
            ev.iter()
                .filter(|e| e[0] == event_code::GRAVITY_NOTIFY)
                .count(),
            8
        );
        let g = ev
            .iter()
            .find(|e| e[0] == event_code::GRAVITY_NOTIFY && u32_at(e, 8) == 0x29)
            .unwrap();
        assert_eq!(u32_at(g, 4), 0x10); // event window: the parent
    }

    #[test]
    fn native_resize_moves_children_by_win_gravity() {
        let mut s = server();
        gravity_family(&mut s);
        let native = s.windows[&w(0x10)];
        s.process_backend_event(BackendEvent::Configure {
            window: native,
            x: 0,
            y: 0,
            width: 120,
            height: 100,
        });
        assert_eq!(pos(&s, 0x29), (30, 10));
        assert!(!s.window_info[&w(0x20)].mapped);
        let ev = s.take_client_events(C1);
        assert!(ev
            .iter()
            .any(|e| e[0] == event_code::GRAVITY_NOTIFY && u32_at(e, 8) == 0x29));
    }

    /// Expose rectangles (x, y, w, h) queued for C1 on `id`
    fn exposures(s: &mut Server, id: u32) -> Vec<(u16, u16, u16, u16)> {
        s.take_client_events(C1)
            .iter()
            .filter(|e| e[0] == event_code::EXPOSE && u32_at(e, 4) == id)
            .map(|e| {
                let u = |o: usize| u16::from_le_bytes([e[o], e[o + 1]]);
                (u(8), u(10), u(12), u(14))
            })
            .collect()
    }

    fn native_pixel(s: &mut Server, id: u32, x: i16, y: i16) -> u32 {
        let bw = s.windows[&w(id)];
        let d = s
            .backend
            .get_image(
                crate::backend::BackendDrawable::Window(bw),
                x,
                y,
                1,
                1,
                !0,
                2,
            )
            .unwrap()
            .2;
        u32::from_le_bytes([d[0], d[1], d[2], d[3]])
    }

    fn put_pixel(s: &mut Server, id: u32, x: i16, y: i16, p: u32) {
        let gc = GContext::new(0x50_0000);
        s.create_gc(gc, Drawable::Window(w(id)), &[]).unwrap();
        s.put_image(
            Drawable::Window(w(id)),
            gc,
            1,
            1,
            x,
            y,
            24,
            2,
            &p.to_le_bytes(),
        )
        .unwrap();
        s.free_gc(gc);
    }

    fn resize(s: &mut Server, id: u32, width: u16, height: u16) {
        let changes = WindowChanges {
            width: Some(width),
            height: Some(height),
            ..Default::default()
        };
        s.configure_window(w(id), &changes, C1).unwrap();
    }

    #[test]
    fn resize_keeps_contents_by_bit_gravity() {
        let mut s = Server::new(Box::new(NullBackend::new().with_pixel_store())).unwrap();
        assert_eq!(s.register_client(), C1);
        let root = s.root_window();
        create(&mut s, C1, 0x10, root, 0, 0, 4, 3);
        s.map_window(w(0x10), C1).unwrap();
        select(&mut s, C1, w(0x10), event_mask::EXPOSURE);
        s.take_client_events(C1);

        // Forget (the default): everything is exposed, even when shrinking
        resize(&mut s, 0x10, 3, 3);
        assert_eq!(exposures(&mut s, 0x10), vec![(0, 0, 3, 3)]);
        resize(&mut s, 0x10, 4, 3);
        assert_eq!(exposures(&mut s, 0x10), vec![(0, 0, 4, 3)]);

        // NorthWest: the contents stay, only the new strips are exposed
        s.window_info.get_mut(&w(0x10)).unwrap().bit_gravity = 1;
        put_pixel(&mut s, 0x10, 0, 0, 0x11_1111);
        resize(&mut s, 0x10, 6, 4);
        let mut ex = exposures(&mut s, 0x10);
        ex.sort();
        assert_eq!(ex, vec![(0, 3, 6, 1), (4, 0, 2, 3)]);
        assert_eq!(native_pixel(&mut s, 0x10, 0, 0), 0x11_1111);
        resize(&mut s, 0x10, 4, 3);
        assert!(exposures(&mut s, 0x10).is_empty());

        // SouthEast: the contents follow the bottom-right corner
        s.window_info.get_mut(&w(0x10)).unwrap().bit_gravity = 9;
        put_pixel(&mut s, 0x10, 3, 2, 0x22_2222);
        resize(&mut s, 0x10, 6, 5);
        assert_eq!(native_pixel(&mut s, 0x10, 5, 4), 0x22_2222);
        let mut ex = exposures(&mut s, 0x10);
        ex.sort();
        assert_eq!(ex, vec![(0, 0, 6, 2), (0, 2, 2, 3)]);
        resize(&mut s, 0x10, 4, 3);
        assert_eq!(native_pixel(&mut s, 0x10, 3, 2), 0x22_2222);
        assert!(exposures(&mut s, 0x10).is_empty());

        // Center, growing by an odd amount
        s.window_info.get_mut(&w(0x10)).unwrap().bit_gravity = 5;
        put_pixel(&mut s, 0x10, 0, 0, 0x33_3333);
        resize(&mut s, 0x10, 7, 3);
        assert_eq!(native_pixel(&mut s, 0x10, 1, 0), 0x33_3333);
        assert_eq!(exposures(&mut s, 0x10).len(), 2);

        // Static: the contents keep their place on the screen
        s.window_info.get_mut(&w(0x10)).unwrap().bit_gravity = 10;
        put_pixel(&mut s, 0x10, 2, 2, 0x44_4444);
        let changes = WindowChanges {
            x: Some(-2),
            width: Some(9),
            ..Default::default()
        };
        s.configure_window(w(0x10), &changes, C1).unwrap();
        assert_eq!(native_pixel(&mut s, 0x10, 4, 2), 0x44_4444);
    }

    #[test]
    fn gravity_offsets() {
        let f = (3, -4);
        let g = |gravity| gravity_offset(gravity, (10, 10), (15, 21), f);
        assert_eq!(g(0), None);
        assert_eq!(g(1), Some((0, 0)));
        assert_eq!(g(2), Some((2, 0)));
        assert_eq!(g(3), Some((5, 0)));
        assert_eq!(g(4), Some((0, 5)));
        assert_eq!(g(5), Some((2, 5)));
        assert_eq!(g(6), Some((5, 5)));
        assert_eq!(g(7), Some((0, 11)));
        assert_eq!(g(8), Some((2, 11)));
        assert_eq!(g(9), Some((5, 11)));
        assert_eq!(g(10), Some(f));
    }
}
