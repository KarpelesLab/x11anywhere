//! Clipboard bridge of the macOS backend: NSPasteboard.general as the
//! CLIPBOARD selection (macOS has no PRIMARY selection).
//!
//! Changes by other applications are detected by polling the pasteboard
//! changeCount from `poll_events`; the count after our own writes is
//! remembered so they are not reported back.

use super::{BackendEvent, BackendResult, ClipboardSelection, MacOSBackend};
use std::ffi::{CStr, CString};
use std::os::raw::c_char;
use std::time::{Duration, Instant};

extern "C" {
    fn macos_backend_clipboard_change_count() -> i64;
    fn macos_backend_clipboard_set_text(text: *const c_char) -> i64;
    fn macos_backend_clipboard_get_text() -> *mut c_char;
    fn macos_backend_free_string(ptr: *mut c_char);
}

/// changeCount polling interval
const POLL_INTERVAL: Duration = Duration::from_millis(250);

/// Pasteboard state of the macOS backend
#[derive(Debug, Default)]
pub(super) struct MacClipboard {
    /// Last changeCount seen or produced by us (None = clipboard unused)
    change_count: Option<i64>,
    last_poll: Option<Instant>,
}

impl MacOSBackend {
    pub(super) fn clip_set_text(&mut self, text: &str) -> BackendResult<()> {
        let text = CString::new(text.replace('\0', "")).map_err(|e| e.to_string())?;
        let count = unsafe { macos_backend_clipboard_set_text(text.as_ptr()) };
        if count < 0 {
            return Err("NSPasteboard setString failed".into());
        }
        self.clipboard.change_count = Some(count);
        Ok(())
    }

    pub(super) fn clip_get_text(&mut self) -> BackendResult<Option<String>> {
        if self.clipboard.change_count.is_none() {
            self.clipboard.change_count = Some(unsafe { macos_backend_clipboard_change_count() });
        }
        let raw = unsafe { macos_backend_clipboard_get_text() };
        if raw.is_null() {
            return Ok(None);
        }
        let text = unsafe { CStr::from_ptr(raw) }
            .to_string_lossy()
            .into_owned();
        unsafe { macos_backend_free_string(raw) };
        Ok(Some(text))
    }

    /// Report pasteboard changes made by other applications
    pub(super) fn clip_poll(&mut self, events: &mut Vec<BackendEvent>) {
        let Some(known) = self.clipboard.change_count else {
            return;
        };
        let now = Instant::now();
        if self
            .clipboard
            .last_poll
            .is_some_and(|t| now.duration_since(t) < POLL_INTERVAL)
        {
            return;
        }
        self.clipboard.last_poll = Some(now);
        let count = unsafe { macos_backend_clipboard_change_count() };
        if count != known {
            self.clipboard.change_count = Some(count);
            events.push(BackendEvent::ClipboardChanged {
                selection: ClipboardSelection::Clipboard,
            });
        }
    }
}
