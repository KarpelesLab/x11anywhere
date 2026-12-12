//! Security and isolation
//!
//! This module provides security features to protect the host system and
//! isolate X11 clients from each other.

// Allow dead code for now - skeleton implementation not yet integrated
#![allow(dead_code)]

/// Security policy configuration
#[derive(Debug, Clone)]
pub struct SecurityPolicy {
    /// Isolate window trees - clients can only see their own windows.
    ///
    /// When enabled, for windows created by *other* clients (the root and
    /// server-owned windows stay accessible):
    /// - QueryTree / GetWindowAttributes fail with BadWindow, GetGeometry
    ///   with BadDrawable, and QueryTree omits them from children lists;
    /// - GetProperty / ListProperties report no properties;
    /// - ChangeWindowAttributes, Destroy(Sub)Window(s), ReparentWindow
    ///   (window or new parent), Map/Unmap(Sub)Window(s), ConfigureWindow,
    ///   CirculateWindow, Change/Delete/RotateProperties fail with
    ///   BadAccess, as does KillClient on another client's resource;
    /// - SendEvent to them is silently dropped.
    ///
    /// Selection transfers keep working: once a client sends a
    /// ConvertSelection, the selection owner may access the requestor
    /// window (store the data, select PropertyNotify, send
    /// SelectionNotify) until that window is destroyed.
    pub window_isolation: bool,

    /// Allow access to global selections (clipboard)
    pub allow_global_selections: bool,

    /// Bridge the CLIPBOARD (and PRIMARY, where the backend has an
    /// equivalent) selections with the native clipboard of the backend, so
    /// copy/paste works between X clients and native applications.
    pub clipboard_bridge: bool,

    /// Allow synthetic events (SendEvent from external clients)
    pub allow_synthetic_events: bool,

    /// Allow keyboard grabs
    pub allow_keyboard_grabs: bool,

    /// Allow pointer grabs
    pub allow_pointer_grabs: bool,

    /// Allow screen capture operations (GetImage on non-owned windows)
    pub allow_screen_capture: bool,

    /// Maximum windows per client (0 = unlimited)
    pub max_windows_per_client: usize,

    /// Maximum pixmaps per client (0 = unlimited)
    pub max_pixmaps_per_client: usize,
}

impl Default for SecurityPolicy {
    fn default() -> Self {
        SecurityPolicy {
            window_isolation: true,
            allow_global_selections: false,
            clipboard_bridge: true,
            allow_synthetic_events: false, // Block SendEvent from external clients
            allow_keyboard_grabs: false,
            allow_pointer_grabs: true,  // Allow for modal dialogs
            allow_screen_capture: true, // Allow GetImage
            max_windows_per_client: 1000,
            max_pixmaps_per_client: 1000,
        }
    }
}

impl SecurityPolicy {
    /// Create a permissive policy (for testing) - allows everything
    pub fn permissive() -> Self {
        SecurityPolicy {
            window_isolation: false,
            allow_global_selections: true,
            clipboard_bridge: true,
            allow_synthetic_events: true, // Allow SendEvent
            allow_keyboard_grabs: true,
            allow_pointer_grabs: true,
            allow_screen_capture: true,
            max_windows_per_client: 0,
            max_pixmaps_per_client: 0,
        }
    }

    /// Create a strict policy (maximum security) - strictly limit to owned windows
    pub fn strict() -> Self {
        SecurityPolicy {
            window_isolation: true,
            allow_global_selections: false,
            clipboard_bridge: false, // No data exchange with the host clipboard
            allow_synthetic_events: false, // Block SendEvent
            allow_keyboard_grabs: false,
            allow_pointer_grabs: false,
            allow_screen_capture: false, // Block GetImage on non-owned windows
            max_windows_per_client: 100,
            max_pixmaps_per_client: 100,
        }
    }
}
