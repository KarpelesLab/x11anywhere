//! Backend implementations
//!
//! This module contains the backend trait and implementations for different
//! display systems (X11, Wayland, macOS, Windows).

// Allow dead code for now - these are skeleton implementations not yet integrated
#![allow(dead_code)]

mod r#trait;
pub use r#trait::*;

// Keyboard layout shared by the server and the backends
pub mod keymap;
// KeyboardMapping is only named by backends that forward an upstream keymap
#[allow(unused_imports)]
pub use keymap::{KeyboardLayout, KeyboardMapping, ModifierMapping};

// Null backend (always available for testing)
pub mod null;

// Backend implementations (feature-gated)

#[cfg(all(feature = "backend-x11", target_family = "unix"))]
pub mod x11;

// Software rasterizer used by backends without a native drawing API
pub mod softraster;

// X11 font metrics (QueryFont data) shared by the server and backends
pub mod fontmetrics;
pub use fontmetrics::{CharInfo, FontMetrics, FontPropValue};

// X11 font name (XLFD/alias) parsing for backends with native fonts
pub mod xlfd;

// X11 PutImage data decoding for backends with 32-bit native images
pub mod ximage;

// Clip regions of child windows drawn into their top-level's buffer
pub mod region;

// Font fallback runs for native text (Windows GDI)
#[cfg(any(all(feature = "backend-windows", target_os = "windows"), test))]
pub mod textfallback;

// Click-through outside the input shape of native top-levels (Windows)
#[cfg(any(all(feature = "backend-windows", target_os = "windows"), test))]
pub mod clickthrough;

#[cfg(all(feature = "backend-wayland", unix, not(target_os = "macos")))]
pub mod wayland;

#[cfg(all(feature = "backend-macos", target_os = "macos"))]
pub mod macos;

#[cfg(all(feature = "backend-windows", target_os = "windows"))]
pub mod windows;

/// Get available backend names (features enabled + platform compatible)
pub fn available_backends() -> Vec<&'static str> {
    vec![
        // X11 backend is available on Unix systems when feature is enabled
        #[cfg(all(feature = "backend-x11", target_family = "unix"))]
        "x11",
        // Wayland backend is available on Unix (except macOS) when feature is enabled
        #[cfg(all(feature = "backend-wayland", unix, not(target_os = "macos")))]
        "wayland",
        // macOS backend is available on macOS when feature is enabled
        #[cfg(all(feature = "backend-macos", target_os = "macos"))]
        "macos",
        // Windows backend is available on Windows when feature is enabled
        #[cfg(all(feature = "backend-windows", target_os = "windows"))]
        "windows",
    ]
}
