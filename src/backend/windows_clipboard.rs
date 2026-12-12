//! Clipboard bridge of the Windows backend (CF_UNICODETEXT).
//!
//! A dedicated thread owns a message-only window registered with
//! AddClipboardFormatListener; WM_CLIPBOARDUPDATE raises a flag that
//! `poll_events` turns into `BackendEvent::ClipboardChanged`. The same
//! window owns the clipboard when the server sets text, so updates caused
//! by the bridge itself (clipboard owner = our window) are not reported.
//! Windows has no PRIMARY selection.

use std::iter::once;
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::OnceLock;
use std::time::Duration;
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::System::DataExchange::{
    AddClipboardFormatListener, CloseClipboard, EmptyClipboard, GetClipboardData,
    GetClipboardOwner, OpenClipboard, SetClipboardData,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};
use windows_sys::Win32::UI::WindowsAndMessaging::*;

/// Standard clipboard format for UTF-16 text
const CF_UNICODETEXT: u32 = 13;

/// Message-only window of the clipboard thread (0 = unavailable)
static CLIP_HWND: AtomicIsize = AtomicIsize::new(0);

/// Set by WM_CLIPBOARDUPDATE for changes made by other applications
static CLIP_CHANGED: AtomicBool = AtomicBool::new(false);

static CLIP_THREAD: OnceLock<()> = OnceLock::new();

unsafe extern "system" fn clipboard_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if msg == WM_CLIPBOARDUPDATE {
        if GetClipboardOwner() != hwnd {
            CLIP_CHANGED.store(true, Ordering::SeqCst);
        }
        return 0;
    }
    DefWindowProcW(hwnd, msg, wparam, lparam)
}

/// Body of the clipboard thread: create the listener window, report it and
/// pump its messages forever
fn clipboard_thread(ready: std::sync::mpsc::Sender<HWND>) {
    unsafe {
        let class_name: Vec<u16> = "X11AnywhereClipboard"
            .encode_utf16()
            .chain(once(0))
            .collect();
        let hinstance = GetModuleHandleW(ptr::null());
        let wc = WNDCLASSW {
            style: 0,
            lpfnWndProc: Some(clipboard_wndproc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: hinstance,
            hIcon: 0,
            hCursor: 0,
            hbrBackground: 0,
            lpszMenuName: ptr::null(),
            lpszClassName: class_name.as_ptr(),
        };
        RegisterClassW(&wc);
        let hwnd = CreateWindowExW(
            0,
            class_name.as_ptr(),
            ptr::null(),
            0,
            0,
            0,
            0,
            0,
            HWND_MESSAGE,
            0,
            hinstance,
            ptr::null(),
        );
        if hwnd != 0 && AddClipboardFormatListener(hwnd) == 0 {
            log::warn!("AddClipboardFormatListener failed: clipboard changes not reported");
        }
        let _ = ready.send(hwnd);
        if hwnd == 0 {
            return;
        }
        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&mut msg, 0, 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

/// The listener window, starting the clipboard thread on first use
fn clipboard_hwnd() -> HWND {
    CLIP_THREAD.get_or_init(|| {
        let (tx, rx) = std::sync::mpsc::channel();
        let spawned = std::thread::Builder::new()
            .name("clipboard".into())
            .spawn(move || clipboard_thread(tx));
        if spawned.is_ok() {
            if let Ok(hwnd) = rx.recv_timeout(Duration::from_secs(2)) {
                CLIP_HWND.store(hwnd, Ordering::SeqCst);
            }
        }
    });
    CLIP_HWND.load(Ordering::SeqCst)
}

/// RAII guard of an open clipboard
struct OpenedClipboard;

impl OpenedClipboard {
    /// Open the clipboard for `hwnd`, retrying while another application
    /// holds it
    fn open(hwnd: HWND) -> Option<Self> {
        for _ in 0..20 {
            if unsafe { OpenClipboard(hwnd) } != 0 {
                return Some(OpenedClipboard);
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        None
    }
}

impl Drop for OpenedClipboard {
    fn drop(&mut self) {
        unsafe {
            CloseClipboard();
        }
    }
}

/// Changes made by other applications since the last call
pub(super) fn take_clipboard_changed() -> bool {
    CLIP_HWND.load(Ordering::SeqCst) != 0 && CLIP_CHANGED.swap(false, Ordering::SeqCst)
}

/// Put `text` on the clipboard as CF_UNICODETEXT (LF -> CRLF)
pub(super) fn set_clipboard_text(text: &str) -> Result<(), String> {
    let hwnd = clipboard_hwnd();
    if hwnd == 0 {
        return Err("clipboard window unavailable".into());
    }
    let wide: Vec<u16> = text
        .replace("\r\n", "\n")
        .replace('\n', "\r\n")
        .encode_utf16()
        .chain(once(0))
        .collect();
    let _guard = OpenedClipboard::open(hwnd).ok_or("OpenClipboard failed")?;
    unsafe {
        if EmptyClipboard() == 0 {
            return Err("EmptyClipboard failed".into());
        }
        let bytes = wide.len() * 2;
        let hmem = GlobalAlloc(GMEM_MOVEABLE, bytes);
        if hmem.is_null() {
            return Err("GlobalAlloc failed".into());
        }
        let dst = GlobalLock(hmem) as *mut u16;
        if dst.is_null() {
            GlobalFree(hmem);
            return Err("GlobalLock failed".into());
        }
        ptr::copy_nonoverlapping(wide.as_ptr(), dst, wide.len());
        GlobalUnlock(hmem);
        if SetClipboardData(CF_UNICODETEXT, hmem as HANDLE) == 0 {
            GlobalFree(hmem);
            return Err("SetClipboardData failed".into());
        }
    }
    Ok(())
}

/// Read CF_UNICODETEXT from the clipboard (CRLF -> LF)
pub(super) fn get_clipboard_text() -> Result<Option<String>, String> {
    let hwnd = clipboard_hwnd();
    let _guard = OpenedClipboard::open(hwnd).ok_or("OpenClipboard failed")?;
    unsafe {
        let handle = GetClipboardData(CF_UNICODETEXT);
        if handle == 0 {
            return Ok(None);
        }
        let hmem = handle as HGLOBAL;
        let src = GlobalLock(hmem) as *const u16;
        if src.is_null() {
            return Ok(None);
        }
        let mut len = 0;
        while *src.add(len) != 0 {
            len += 1;
        }
        let text = String::from_utf16_lossy(std::slice::from_raw_parts(src, len));
        GlobalUnlock(hmem);
        Ok(Some(text.replace("\r\n", "\n")))
    }
}
