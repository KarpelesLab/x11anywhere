//! Clipboard bridge of the Windows backend (CF_UNICODETEXT).
//!
//! A dedicated thread owns a message-only window registered with
//! AddClipboardFormatListener; WM_CLIPBOARDUPDATE raises a flag that
//! `poll_events` turns into `BackendEvent::ClipboardChanged`. The same
//! window owns the clipboard when the server sets text, so updates caused
//! by the bridge itself (clipboard owner = our window) are not reported.
//! Windows has no PRIMARY selection.
//!
//! Lazy offers use delayed rendering: `SetClipboardData(CF_UNICODETEXT,
//! NULL)`. When an application asks for the text, WM_RENDERFORMAT reaches
//! the clipboard thread, which raises a flag turned into
//! `BackendEvent::ClipboardRequest` by `poll_events` and waits (bounded)
//! for `provide_text` from the server before calling SetClipboardData.

use std::iter::once;
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::{Condvar, Mutex, OnceLock};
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

/// Our delayed-rendering offer is on the clipboard
static LAZY: AtomicBool = AtomicBool::new(false);

/// WM_RENDERFORMAT waits for the text (reported by `poll_events`)
static RENDER_REQUESTED: AtomicBool = AtomicBool::new(false);

/// How long WM_RENDERFORMAT waits for the X owner's text
const RENDER_TIMEOUT: Duration = Duration::from_secs(5);

/// Shorter wait for WM_RENDERALLFORMATS (sent while the process exits)
const RENDER_ALL_TIMEOUT: Duration = Duration::from_secs(1);

/// Hand-over of the provided text to the clipboard thread
#[derive(Default)]
struct RenderSlot {
    /// The clipboard thread waits in WM_RENDERFORMAT
    waiting: bool,
    /// Answer from the server (Some(None) = no text)
    answer: Option<Option<String>>,
    /// Text provided for the current offer
    cached: Option<String>,
}

static RENDER: Mutex<Option<RenderSlot>> = Mutex::new(None);
static RENDER_CV: Condvar = Condvar::new();

fn with_slot<T>(f: impl FnOnce(&mut RenderSlot) -> T) -> T {
    let mut guard = RENDER.lock().unwrap();
    f(guard.get_or_insert_with(RenderSlot::default))
}

/// Wait (bounded) for the text of the current lazy offer
fn wait_for_text(timeout: Duration) -> Option<String> {
    let mut guard = RENDER.lock().unwrap();
    let slot = guard.get_or_insert_with(RenderSlot::default);
    if let Some(text) = &slot.cached {
        return Some(text.clone());
    }
    slot.waiting = true;
    slot.answer = None;
    RENDER_REQUESTED.store(true, Ordering::SeqCst);
    let (mut guard, _) = RENDER_CV
        .wait_timeout_while(guard, timeout, |g| {
            g.as_ref().is_some_and(|s| s.answer.is_none())
        })
        .unwrap();
    let slot = guard.get_or_insert_with(RenderSlot::default);
    slot.waiting = false;
    RENDER_REQUESTED.store(false, Ordering::SeqCst);
    let answer = slot.answer.take().flatten();
    if answer.is_none() {
        log::warn!("No text from the X selection owner for a delayed clipboard render");
    }
    answer
}

/// SetClipboardData(CF_UNICODETEXT) of `text` (LF -> CRLF) on the open
/// clipboard (or inside WM_RENDERFORMAT)
unsafe fn put_text(text: &str) -> Result<(), String> {
    let wide: Vec<u16> = text
        .replace("\r\n", "\n")
        .replace('\n', "\r\n")
        .encode_utf16()
        .chain(once(0))
        .collect();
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
    Ok(())
}

unsafe extern "system" fn clipboard_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_CLIPBOARDUPDATE => {
            if GetClipboardOwner() != hwnd {
                CLIP_CHANGED.store(true, Ordering::SeqCst);
            }
            0
        }
        // An application asks for our delayed CF_UNICODETEXT: the
        // clipboard is already open on its behalf
        WM_RENDERFORMAT => {
            if wparam as u32 == CF_UNICODETEXT && LAZY.load(Ordering::SeqCst) {
                if let Some(text) = wait_for_text(RENDER_TIMEOUT) {
                    if let Err(e) = put_text(&text) {
                        log::warn!("Delayed clipboard render failed: {}", e);
                    }
                }
            }
            0
        }
        // Our window goes away while owning delayed formats
        WM_RENDERALLFORMATS => {
            if LAZY.load(Ordering::SeqCst) {
                if let Some(_guard) = OpenedClipboard::open(hwnd) {
                    if GetClipboardOwner() == hwnd {
                        if let Some(text) = wait_for_text(RENDER_ALL_TIMEOUT) {
                            let _ = put_text(&text);
                        }
                    }
                }
            }
            0
        }
        // Somebody emptied the clipboard: our offer is gone
        WM_DESTROYCLIPBOARD => {
            LAZY.store(false, Ordering::SeqCst);
            0
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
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
    let _guard = OpenedClipboard::open(hwnd).ok_or("OpenClipboard failed")?;
    unsafe {
        if EmptyClipboard() == 0 {
            return Err("EmptyClipboard failed".into());
        }
        LAZY.store(false, Ordering::SeqCst);
        put_text(text)
    }
}

/// Offer CF_UNICODETEXT with delayed rendering (lazy offer)
pub(super) fn offer_clipboard_text() -> Result<(), String> {
    let hwnd = clipboard_hwnd();
    if hwnd == 0 {
        return Err("clipboard window unavailable".into());
    }
    let _guard = OpenedClipboard::open(hwnd).ok_or("OpenClipboard failed")?;
    unsafe {
        // Emptying sends WM_DESTROYCLIPBOARD to the previous owner (maybe
        // us), which clears LAZY: set it afterwards
        if EmptyClipboard() == 0 {
            return Err("EmptyClipboard failed".into());
        }
        with_slot(|slot| slot.cached = None);
        // NULL data: rendered on WM_RENDERFORMAT
        SetClipboardData(CF_UNICODETEXT, 0);
        LAZY.store(true, Ordering::SeqCst);
    }
    Ok(())
}

/// The text of the lazy offer (None = unavailable): wakes a waiting
/// WM_RENDERFORMAT and answers later renders
pub(super) fn provide_text(text: Option<&str>) {
    with_slot(|slot| {
        if let Some(text) = text {
            slot.cached = Some(text.to_string());
        }
        if slot.waiting {
            slot.answer = Some(text.map(str::to_string));
        }
    });
    RENDER_CV.notify_all();
}

/// Withdraw the lazy offer if it is still on the clipboard
pub(super) fn withdraw_offer() -> Result<(), String> {
    provide_text(None);
    let hwnd = CLIP_HWND.load(Ordering::SeqCst);
    if hwnd == 0 || !LAZY.load(Ordering::SeqCst) {
        return Ok(());
    }
    let _guard = OpenedClipboard::open(hwnd).ok_or("OpenClipboard failed")?;
    unsafe {
        if GetClipboardOwner() == hwnd {
            EmptyClipboard();
        }
    }
    LAZY.store(false, Ordering::SeqCst);
    Ok(())
}

/// A delayed render waits for the text since the last call
pub(super) fn take_render_request() -> bool {
    RENDER_REQUESTED.swap(false, Ordering::SeqCst)
}

/// Read CF_UNICODETEXT from the clipboard (CRLF -> LF)
pub(super) fn get_clipboard_text() -> Result<Option<String>, String> {
    let hwnd = clipboard_hwnd();
    if LAZY.load(Ordering::SeqCst) && unsafe { GetClipboardOwner() } == hwnd {
        // Our own delayed offer: rendering it would wait for ourselves
        return Ok(with_slot(|slot| slot.cached.clone()));
    }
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
