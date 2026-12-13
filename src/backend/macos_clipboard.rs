//! Clipboard bridge of the macOS backend: NSPasteboard.general as the
//! CLIPBOARD selection (macOS has no PRIMARY selection).
//!
//! Changes by other applications are detected by polling the pasteboard
//! changeCount from `poll_events`; the count after our own writes is
//! remembered so they are not reported back.
//!
//! Lazy offers put an NSPasteboardItem with a data provider on the
//! pasteboard (MacOSBackend.swift, X11PasteboardPromises). A paste raises
//! a flag polled here (without the main thread) and reported as
//! `BackendEvent::ClipboardRequest`; the provider waits on the main
//! thread, running its run loop, until `clip_provide` hands over the text.

use super::{BackendEvent, BackendResult, ClipboardSelection, MacOSBackend};
use std::ffi::{CStr, CString};
use std::os::raw::c_char;
use std::time::{Duration, Instant};

extern "C" {
    fn macos_backend_clipboard_change_count() -> i64;
    fn macos_backend_clipboard_set_text(text: *const c_char) -> i64;
    fn macos_backend_clipboard_get_text() -> *mut c_char;
    fn macos_backend_clipboard_offer() -> i64;
    fn macos_backend_clipboard_take_request() -> i32;
    fn macos_backend_clipboard_provide(text: *const c_char);
    fn macos_backend_clipboard_withdraw(change_count: i64) -> i64;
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
    /// changeCount of our lazy offer while it is on the pasteboard
    lazy: Option<i64>,
    /// Text provided for the lazy offer
    lazy_text: Option<String>,
}

impl MacOSBackend {
    pub(super) fn clip_set_text(&mut self, text: &str) -> BackendResult<()> {
        let text = CString::new(text.replace('\0', "")).map_err(|e| e.to_string())?;
        let count = unsafe { macos_backend_clipboard_set_text(text.as_ptr()) };
        if count < 0 {
            return Err("NSPasteboard setString failed".into());
        }
        self.clipboard.change_count = Some(count);
        self.clipboard.lazy = None;
        self.clipboard.lazy_text = None;
        Ok(())
    }

    pub(super) fn clip_offer(&mut self) -> BackendResult<()> {
        let count = unsafe { macos_backend_clipboard_offer() };
        if count < 0 {
            return Err("NSPasteboard promise failed".into());
        }
        self.clipboard.change_count = Some(count);
        self.clipboard.lazy = Some(count);
        self.clipboard.lazy_text = None;
        Ok(())
    }

    pub(super) fn clip_provide(&mut self, text: Option<&str>) -> BackendResult<()> {
        if self.clipboard.lazy.is_some() {
            self.clipboard.lazy_text = text.map(str::to_string);
        }
        let text = text
            .map(|t| CString::new(t.replace('\0', "")))
            .transpose()
            .map_err(|e| e.to_string())?;
        unsafe {
            macos_backend_clipboard_provide(text.as_ref().map_or(std::ptr::null(), |t| t.as_ptr()));
        }
        Ok(())
    }

    pub(super) fn clip_withdraw(&mut self) -> BackendResult<()> {
        let Some(offer) = self.clipboard.lazy.take() else {
            return Ok(());
        };
        self.clipboard.lazy_text = None;
        let count = unsafe { macos_backend_clipboard_withdraw(offer) };
        if count >= 0 {
            self.clipboard.change_count = Some(count);
        }
        Ok(())
    }

    pub(super) fn clip_get_text(&mut self) -> BackendResult<Option<String>> {
        let count = unsafe { macos_backend_clipboard_change_count() };
        if self.clipboard.change_count.is_none() {
            self.clipboard.change_count = Some(count);
        }
        if self.clipboard.lazy == Some(count) {
            // Our own promise: reading it would wait for ourselves
            return Ok(self.clipboard.lazy_text.clone());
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
        if self.clipboard.lazy.is_some() && unsafe { macos_backend_clipboard_take_request() } != 0 {
            events.push(BackendEvent::ClipboardRequest {
                selection: ClipboardSelection::Clipboard,
            });
        }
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
            // Another application owns the pasteboard: our offer is gone
            self.clipboard.lazy = None;
            self.clipboard.lazy_text = None;
            events.push(BackendEvent::ClipboardChanged {
                selection: ClipboardSelection::Clipboard,
            });
        }
    }
}
