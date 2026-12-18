//! Windows Backend - Using Win32 APIs
//!
//! This backend provides X11 protocol support on Windows using native
//! Win32 APIs and GDI for drawing. It translates X11 window operations
//! and drawing commands to their Windows equivalents.

use super::textfallback::{
    face_may_have_supplementary, fallback_eligible, split_runs, FALLBACK_FACES,
};
use super::xlfd::{parse_font_name, FontRequest, FontTable, GenericFamily};
use super::*;
use crate::protocol::*;
use std::collections::HashMap;
use std::ffi::OsStr;
use std::iter::once;
use std::mem;
use std::os::windows::ffi::OsStrExt;
use std::ptr;
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Controls::WM_MOUSELEAVE;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, TrackMouseEvent, TME_LEAVE, TRACKMOUSEEVENT, VK_LBUTTON, VK_MBUTTON,
    VK_RBUTTON, VK_XBUTTON1, VK_XBUTTON2,
};
use windows_sys::Win32::UI::WindowsAndMessaging::*;

#[path = "windows_clipboard.rs"]
mod clipboard;

const WINDOW_CLASS_NAME: &str = "X11AnywhereWindow";

/// X11 borders of child windows, (hwnd, width, 0xRRGGBB): read by
/// `wnd_proc`, which keeps the border in the non-client area
static BORDERS: std::sync::Mutex<Vec<(HWND, i32, u32)>> = std::sync::Mutex::new(Vec::new());

/// Border tiles (border pixmaps), (hwnd, bitmap): `wnd_proc` fills the
/// border of a window with an entry in `BORDERS` with this pattern instead
/// of the pixel. The bitmaps are owned by the window data.
static BORDER_TILES: std::sync::Mutex<Vec<(HWND, HBITMAP)>> = std::sync::Mutex::new(Vec::new());

/// Border tile bitmap of a window, if any
fn border_tile_of(hwnd: HWND) -> Option<HBITMAP> {
    BORDER_TILES
        .lock()
        .unwrap()
        .iter()
        .find(|t| t.0 == hwnd)
        .map(|t| t.1)
}

/// Set (or remove, with 0) the border tile `wnd_proc` uses for a window
fn set_border_tile_entry(hwnd: HWND, tile: HBITMAP) {
    let mut tiles = BORDER_TILES.lock().unwrap();
    tiles.retain(|t| t.0 != hwnd);
    if tile != 0 {
        tiles.push((hwnd, tile));
    }
}

/// Copy a `width` x `height` bitmap out of `src_dc`
unsafe fn copy_bitmap_from_dc(src_dc: HDC, width: i32, height: i32) -> HBITMAP {
    let dc = CreateCompatibleDC(src_dc);
    let bitmap = CreateCompatibleBitmap(src_dc, width, height);
    if dc == 0 || bitmap == 0 {
        if dc != 0 {
            DeleteDC(dc);
        }
        if bitmap != 0 {
            DeleteObject(bitmap);
        }
        return 0;
    }
    let old = SelectObject(dc, bitmap);
    BitBlt(dc, 0, 0, width, height, src_dc, 0, 0, SRCCOPY);
    SelectObject(dc, old);
    DeleteDC(dc);
    bitmap
}

/// Copy a bitmap that is not selected into any DC
unsafe fn copy_bitmap(src: HBITMAP) -> HBITMAP {
    let mut bm: BITMAP = mem::zeroed();
    if GetObjectW(
        src,
        mem::size_of::<BITMAP>() as i32,
        &mut bm as *mut BITMAP as *mut _,
    ) == 0
    {
        return 0;
    }
    let screen = GetDC(0);
    let src_dc = CreateCompatibleDC(screen);
    ReleaseDC(0, screen);
    if src_dc == 0 {
        return 0;
    }
    let old = SelectObject(src_dc, src);
    let copy = copy_bitmap_from_dc(src_dc, bm.bmWidth, bm.bmHeight);
    SelectObject(src_dc, old);
    DeleteDC(src_dc);
    copy
}

/// A window with a SHAPE input region, as `wnd_proc` sees it
struct InputShapeEntry {
    hwnd: HWND,
    /// Bounding and input regions (client coordinates)
    shapes: super::softraster::WindowShapes,
    /// Top-level (layered, may let clicks through to other applications;
    /// see backend::clickthrough) rather than child window
    toplevel: bool,
    /// WS_EX_TRANSPARENT is set: clicks go through the window
    through: bool,
}

/// SHAPE input regions: `wnd_proc` answers WM_NCHITTEST with
/// HTTRANSPARENT outside them and makes top-levels click-through (the
/// bounding shape is the window region, which Windows hit-tests itself)
static INPUT_SHAPES: std::sync::Mutex<Vec<InputShapeEntry>> = std::sync::Mutex::new(Vec::new());

/// Timer polling the pointer while a top-level lets clicks through (a
/// fallback: the low-level mouse hook normally switches it back first)
const CLICK_THROUGH_TIMER: usize = 0x5348;

/// Whether a client-area point of a window is outside its input shape
fn outside_input_shape(hwnd: HWND, x: i32, y: i32) -> bool {
    INPUT_SHAPES
        .lock()
        .unwrap()
        .iter()
        .find(|e| e.hwnd == hwnd)
        .is_some_and(|e| !super::softraster::region_contains(e.shapes.input.as_deref(), x, y))
}

/// Set (or remove, when the window has no input shape) the input shape
/// entry `wnd_proc` uses for a window, and make a top-level layered while
/// it has one (click-through needs WS_EX_LAYERED; see
/// backend::clickthrough). Starts with clicks not going through.
unsafe fn set_input_shape_entry(
    hwnd: HWND,
    shapes: &super::softraster::WindowShapes,
    toplevel: bool,
) {
    let shaped = shapes.input.is_some();
    {
        let mut entries = INPUT_SHAPES.lock().unwrap();
        entries.retain(|e| e.hwnd != hwnd);
        if shaped {
            entries.push(InputShapeEntry {
                hwnd,
                shapes: shapes.clone(),
                toplevel,
                through: false,
            });
        }
    }
    KillTimer(hwnd, CLICK_THROUGH_TIMER);
    sync_click_through_hook();
    let ex = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
    let layered = shaped && toplevel;
    let new = if layered {
        (ex | WS_EX_LAYERED) & !WS_EX_TRANSPARENT
    } else {
        ex & !(WS_EX_LAYERED | WS_EX_TRANSPARENT)
    };
    if new != ex {
        SetWindowLongW(hwnd, GWL_EXSTYLE, new as i32);
        if layered {
            // Opaque: a layered window without attributes is not drawn
            SetLayeredWindowAttributes(hwnd, 0, 255, LWA_ALPHA);
        } else {
            RedrawWindow(
                hwnd,
                ptr::null(),
                0,
                RDW_ERASE | RDW_INVALIDATE | RDW_FRAME | RDW_ALLCHILDREN,
            );
        }
    }
}

/// Whether a mouse button is held
unsafe fn mouse_buttons_down() -> bool {
    [VK_LBUTTON, VK_RBUTTON, VK_MBUTTON, VK_XBUTTON1, VK_XBUTTON2]
        .iter()
        .any(|&vk| (GetAsyncKeyState(vk as i32) as u16) & 0x8000 != 0)
}

/// Update the click-through state of an input-shaped top-level for the
/// pointer at `screen` (screen coordinates): set or clear
/// WS_EX_TRANSPARENT; the fallback polling timer runs while it is set.
/// Runs on the window's thread.
unsafe fn update_click_through(hwnd: HWND, screen: POINT) {
    use super::clickthrough::{classify, decide, POLL_MS};
    let mut pt = screen;
    ScreenToClient(hwnd, &mut pt);
    let mut client: RECT = mem::zeroed();
    GetClientRect(hwnd, &mut client);
    let buttons = mouse_buttons_down();
    let (change, through) = {
        let mut entries = INPUT_SHAPES.lock().unwrap();
        let Some(e) = entries.iter_mut().find(|e| e.hwnd == hwnd && e.toplevel) else {
            KillTimer(hwnd, CLICK_THROUGH_TIMER);
            return;
        };
        let pointer = classify(&e.shapes, client.right, client.bottom, pt.x, pt.y);
        let change = decide(e.through, pointer, buttons);
        if let Some(through) = change {
            e.through = through;
        }
        (change, e.through)
    };
    // The mouse hook may have switched it off already
    if !through {
        KillTimer(hwnd, CLICK_THROUGH_TIMER);
    }
    // Styles are changed with the lock released (it sends messages)
    let Some(through) = change else {
        return;
    };
    set_transparent(hwnd, through);
    if through {
        SetTimer(hwnd, CLICK_THROUGH_TIMER, POLL_MS, None);
    }
    sync_click_through_hook();
}

/// Set or clear WS_EX_TRANSPARENT (from any thread: the style change is
/// synchronous, the window's thread handles WM_STYLECHANGING/ED)
unsafe fn set_transparent(hwnd: HWND, on: bool) {
    let ex = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
    let new = if on {
        ex | WS_EX_TRANSPARENT
    } else {
        ex & !WS_EX_TRANSPARENT
    };
    if new != ex {
        SetWindowLongW(hwnd, GWL_EXSTYLE, new as i32);
    }
}

/// Message posted to the click-through hook thread's message window:
/// install or remove the low-level mouse hook to match INPUT_SHAPES
const WM_CLICK_THROUGH_HOOK: u32 = WM_APP + 0x53;

/// Message-only window of the click-through hook thread (0 = not started)
static HOOK_WINDOW: std::sync::OnceLock<HWND> = std::sync::OnceLock::new();

thread_local! {
    /// The hook is running on this thread (SetWindowLongW waits for the
    /// window's thread, during which the hook may be called again)
    static IN_MOUSE_HOOK: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Whether some top-level lets clicks through
fn any_click_through() -> bool {
    INPUT_SHAPES.lock().unwrap().iter().any(|e| e.through)
}

/// Have the low-level mouse hook installed while some top-level lets
/// clicks through, and removed otherwise (backend::clickthrough). The
/// hook lives on a dedicated thread, started on first use, whose only
/// job is to pump its messages: hooks are called through the message
/// loop of the installing thread, and the backend's threads poll theirs
/// only now and then, which would delay every mouse input system-wide.
unsafe fn sync_click_through_hook() {
    if !any_click_through() && HOOK_WINDOW.get().is_none() {
        return;
    }
    let hwnd = *HOOK_WINDOW.get_or_init(|| {
        let (tx, rx) = std::sync::mpsc::channel();
        let spawned = std::thread::Builder::new()
            .name("click-through-hook".into())
            .spawn(move || click_through_hook_thread(tx));
        if spawned.is_err() {
            return 0;
        }
        rx.recv().unwrap_or(0)
    });
    if hwnd != 0 {
        PostMessageW(hwnd, WM_CLICK_THROUGH_HOOK, 0, 0);
    }
}

unsafe fn click_through_hook_thread(ready: std::sync::mpsc::Sender<HWND>) {
    use super::clickthrough::{HookAction, HookControl};
    let class: Vec<u16> = OsStr::new("STATIC").encode_wide().chain(once(0)).collect();
    let hwnd = CreateWindowExW(
        0,
        class.as_ptr(),
        ptr::null(),
        0,
        0,
        0,
        0,
        0,
        HWND_MESSAGE,
        0,
        GetModuleHandleW(ptr::null()),
        ptr::null(),
    );
    let _ = ready.send(hwnd);
    if hwnd == 0 {
        log::warn!("click-through: no hook thread window, falling back to polling");
        return;
    }
    let mut control = HookControl::default();
    let mut hook: HHOOK = 0;
    let mut msg: MSG = mem::zeroed();
    while GetMessageW(&mut msg, 0, 0, 0) > 0 {
        if msg.hwnd == hwnd && msg.message == WM_CLICK_THROUGH_HOOK {
            // The system silently removes a hook that timed out too
            // often: reinstall it when it is wanted again
            match control.update(any_click_through()) {
                Some(HookAction::Install) => {
                    hook = SetWindowsHookExW(
                        WH_MOUSE_LL,
                        Some(click_through_mouse_hook),
                        GetModuleHandleW(ptr::null()),
                        0,
                    );
                    if hook == 0 {
                        log::warn!("click-through: SetWindowsHookExW failed, polling only");
                        control.lost();
                    }
                }
                Some(HookAction::Remove) => {
                    if hook != 0 && UnhookWindowsHookEx(hook) == 0 {
                        log::debug!("click-through: the mouse hook was already gone");
                    }
                    hook = 0;
                }
                None => {}
            }
            continue;
        }
        TranslateMessage(&msg);
        DispatchMessageW(&msg);
    }
}

/// WH_MOUSE_LL hook, called before the system hit-tests the input: the
/// pointer moved or a button was pressed inside the input shape (or off
/// the client area) of a top-level letting clicks through, so make it
/// opaque to the pointer again before the input is routed
unsafe extern "system" fn click_through_mouse_hook(
    code: i32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    use super::clickthrough::{classify, decide_in_hook, HookInput};
    if code == HC_ACTION as i32 && !IN_MOUSE_HOOK.with(|f| f.replace(true)) {
        let input = match wparam as u32 {
            WM_MOUSEMOVE => HookInput::Move,
            WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN | WM_XBUTTONDOWN | WM_MOUSEWHEEL
            | WM_MOUSEHWHEEL => HookInput::Press,
            _ => HookInput::Other,
        };
        if input != HookInput::Other {
            let info = &*(lparam as *const MSLLHOOKSTRUCT);
            let buttons = mouse_buttons_down();
            let released: Vec<HWND> = {
                let mut entries = INPUT_SHAPES.lock().unwrap();
                entries
                    .iter_mut()
                    .filter(|e| e.toplevel && e.through)
                    .filter_map(|e| {
                        let mut pt = info.pt;
                        ScreenToClient(e.hwnd, &mut pt);
                        let mut client: RECT = mem::zeroed();
                        GetClientRect(e.hwnd, &mut client);
                        let pointer = classify(&e.shapes, client.right, client.bottom, pt.x, pt.y);
                        decide_in_hook(e.through, pointer, input, buttons)?;
                        e.through = false;
                        Some(e.hwnd)
                    })
                    .collect()
            };
            // Synchronously, with the lock released: the input is routed
            // once the hook returns
            for &hwnd in &released {
                set_transparent(hwnd, false);
            }
            if !released.is_empty() {
                sync_click_through_hook();
            }
        }
        IN_MOUSE_HOOK.with(|f| f.set(false));
    }
    CallNextHookEx(0, code, wparam, lparam)
}

/// GDI region (union of rectangles, offset by (dx, dy)); the caller owns it
unsafe fn rects_to_region(rects: &[(i32, i32, i32, i32)], dx: i32, dy: i32) -> HRGN {
    let region = CreateRectRgn(0, 0, 0, 0);
    for &(x, y, w, h) in rects {
        let r = CreateRectRgn(x + dx, y + dy, x + dx + w, y + dy + h);
        CombineRgn(region, region, r, RGN_OR);
        DeleteObject(r);
    }
    region
}

/// Pointer hidden (XFIXES HideCursor): `wnd_proc` sets a null cursor
static CURSOR_HIDDEN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Border (width, pixel) of a window drawn by `wnd_proc`, if any
fn border_of(hwnd: HWND) -> Option<(i32, u32)> {
    BORDERS
        .lock()
        .unwrap()
        .iter()
        .find(|b| b.0 == hwnd)
        .map(|b| (b.1, b.2))
        .filter(|b| b.0 > 0)
}

/// Set (or remove, with None) the border `wnd_proc` draws for a window
fn set_border_entry(hwnd: HWND, border: Option<(i32, u32)>) {
    let mut borders = BORDERS.lock().unwrap();
    borders.retain(|b| b.0 != hwnd);
    if let Some((width, pixel)) = border {
        borders.push((hwnd, width, pixel));
    }
}

/// Client (interior) rectangle of a child window whose window rectangle is
/// `outer` and whose X11 border is `border` pixels wide
fn inset_rect(outer: RECT, border: i32) -> RECT {
    let left = outer.left + border;
    let top = outer.top + border;
    RECT {
        left,
        top,
        right: (outer.right - border).max(left),
        bottom: (outer.bottom - border).max(top),
    }
}

/// Convert Rust string to wide string for Windows APIs
fn to_wide_string(s: &str) -> Vec<u16> {
    OsStr::new(s).encode_wide().chain(once(0)).collect()
}

/// RGB color helper
fn rgb(r: u8, g: u8, b: u8) -> COLORREF {
    (r as u32) | ((g as u32) << 8) | ((b as u32) << 16)
}

/// Extract RGB components from u32 color (0xRRGGBB)
fn color_to_rgb(color: u32) -> (u8, u8, u8) {
    let r = ((color >> 16) & 0xff) as u8;
    let g = ((color >> 8) & 0xff) as u8;
    let b = (color & 0xff) as u8;
    (r, g, b)
}

/// GDI binary raster operation (SetROP2) for an X11 GC function.
///
/// R2_* codes are 1 + the 4-bit truth table of the operation evaluated with
/// pen = 0b1100 and destination = 0b1010.
fn rop2_for(function: GCFunction) -> R2_MODE {
    (apply_gc_function(function, 0b1100, 0b1010) & 0xf) as R2_MODE + 1
}

/// Full ternary raster-op code for a ROP3 index (truth table byte)
fn rop3_code(index: u8) -> ROP_CODE {
    // The low word is the GDI "operation code"; include the documented values
    // for the operations we generate.
    let low: u32 = match index {
        0x00 => 0x0042,
        0x05 => 0x00a9,
        0x0a => 0x0329,
        0x0f => 0x0001,
        0x11 => 0x00a6,
        0x22 => 0x0326,
        0x33 => 0x0008,
        0x44 => 0x0328,
        0x50 => 0x0325,
        0x55 => 0x0009,
        0x5a => 0x0049,
        0x5f => 0x00e9,
        0x66 => 0x0046,
        0x77 => 0x00e6,
        0x88 => 0x00c6,
        0x99 => 0x0066,
        0xa0 => 0x00c9,
        0xa5 => 0x0065,
        0xaa => 0x0029,
        0xaf => 0x0229,
        0xbb => 0x0226,
        0xcc => 0x0020,
        0xdd => 0x0228,
        0xee => 0x0086,
        0xf0 => 0x0021,
        0xf5 => 0x0225,
        0xfa => 0x0089,
        0xff => 0x0062,
        _ => 0,
    };
    ((index as u32) << 16) | low
}

/// BitBlt raster op (source S=0xCC, destination D=0xAA) for an X11 GC function
fn blt_rop_for(function: GCFunction) -> ROP_CODE {
    rop3_code((apply_gc_function(function, 0xcc, 0xaa) & 0xff) as u8)
}

/// PatBlt raster op (pattern P=0xF0, destination D=0xAA) for an X11 GC function
fn pat_rop_for(function: GCFunction) -> ROP_CODE {
    rop3_code((apply_gc_function(function, 0xf0, 0xaa) & 0xff) as u8)
}

/// Planes of a 24-bit TrueColor pixel
const PIXEL_PLANES: u32 = 0x00ff_ffff;

/// Combine a source pixel into a destination pixel with an X11 GC function,
/// changing only the planes selected by `plane_mask`
fn combine_pixel(function: GCFunction, plane_mask: u32, src: u32, dst: u32) -> u32 {
    let value = apply_gc_function(function, src, dst);
    ((value & plane_mask) | (dst & !plane_mask)) & PIXEL_PLANES
}

/// Apply `src` to `dst` pixel by pixel with the GC function and plane mask,
/// only where `coverage` is set (everywhere when None)
fn composite_pixels(
    function: GCFunction,
    plane_mask: u32,
    src: &[u32],
    dst: &mut [u32],
    coverage: Option<&[bool]>,
) {
    for (i, (d, &s)) in dst.iter_mut().zip(src).enumerate() {
        if coverage.is_none_or(|c| c.get(i).copied().unwrap_or(false)) {
            *d = combine_pixel(function, plane_mask, s, *d);
        }
    }
}

/// Merge the pixels a GDI operation produced (`after`) into the pixels from
/// before it ran: only planes in `plane_mask` change, and only where
/// `covered(i)` holds (e.g. stipple 1 bits).
fn merge_planes(
    before: &mut [u32],
    after: &[u32],
    plane_mask: u32,
    covered: impl Fn(usize) -> bool,
) {
    for (i, (b, &a)) in before.iter_mut().zip(after).enumerate() {
        if covered(i) {
            *b = ((a & plane_mask) | (*b & !plane_mask)) & PIXEL_PLANES;
        }
    }
}

/// Stipple bit for drawable pixel (x, y): the `w` x `h` stipple is tiled
/// from the tile/stipple origin (`ox`, `oy`)
fn stipple_bit(bits: &[bool], w: i32, h: i32, ox: i32, oy: i32, x: i32, y: i32) -> bool {
    if w <= 0 || h <= 0 {
        return true;
    }
    let sx = (x - ox).rem_euclid(w);
    let sy = (y - oy).rem_euclid(h);
    bits.get((sy * w + sx) as usize).copied().unwrap_or(false)
}

/// How a pen/brush drawing operation is carried out for a GC
#[derive(Debug, Clone, PartialEq)]
enum PenPlan {
    /// Nothing can change (NoOp function or no writable planes)
    Skip,
    /// Draw directly with GDI raster ops using this (possibly rewritten) GC
    Direct(BackendGC),
    /// Draw with this GC, then merge the result into the original pixels
    /// through the plane mask and, if `stippled`, only on stipple 1 bits
    Snapshot { gc: BackendGC, stippled: bool },
}

/// Whether a Stippled fill with `function` is exact in a single pattern-
/// brush pass (0 bits contribute a zero source) or GXcopy's mask passes
fn stipple_single_pass_exact(function: GCFunction) -> bool {
    matches!(
        function,
        GCFunction::Copy
            | GCFunction::Xor
            | GCFunction::Or
            | GCFunction::AndInverted
            | GCFunction::NoOp
    )
}

/// Fold a partial plane mask into the GC function and colours where that is
/// exact, so GDI raster ops can be used directly. Tiles cannot be rewritten
/// (only functions ignoring the source qualify then).
fn fold_plane_mask(gc: &BackendGC) -> Option<BackendGC> {
    let pm = gc.plane_mask & PIXEL_PLANES;
    let mut g = gc.clone();
    g.plane_mask = !0;
    let ignores_source = matches!(
        gc.function,
        GCFunction::Invert | GCFunction::Clear | GCFunction::Set
    );
    if gc.fill_style == FillStyle::Tiled && !ignores_source {
        return None;
    }
    let set_source = |g: &mut BackendGC, function: GCFunction, colour: u32| {
        g.function = function;
        g.foreground = colour;
        g.background = colour;
        if g.fill_style != FillStyle::Stippled {
            g.fill_style = FillStyle::Solid;
        }
    };
    match gc.function {
        // d ^ (s & pm), d | (s & pm)
        GCFunction::Xor | GCFunction::Or => {
            g.foreground &= pm;
            g.background &= pm;
        }
        // d & (s | !pm)
        GCFunction::And => {
            g.foreground = (g.foreground | !pm) & PIXEL_PLANES;
            g.background = (g.background | !pm) & PIXEL_PLANES;
        }
        GCFunction::Invert => set_source(&mut g, GCFunction::Xor, pm),
        GCFunction::Clear => set_source(&mut g, GCFunction::And, !pm & PIXEL_PLANES),
        GCFunction::Set => set_source(&mut g, GCFunction::Or, pm),
        _ => return None,
    }
    Some(g)
}

/// Decide how to draw a pen (`fill == false`) or brush (`fill == true`)
/// operation so that the GC function, plane mask and Stippled fills are
/// exact.
fn plan_pen_op(gc: &BackendGC, fill: bool) -> PenPlan {
    let pm = gc.plane_mask & PIXEL_PLANES;
    if pm == 0 || gc.function == GCFunction::NoOp {
        return PenPlan::Skip;
    }
    let stippled = fill && gc.fill_style == FillStyle::Stippled;
    let exact = |g: &BackendGC| !stippled || stipple_single_pass_exact(g.function);
    let direct = if pm == PIXEL_PLANES {
        Some(gc.clone())
    } else {
        fold_plane_mask(gc)
    };
    match direct {
        Some(g) if exact(&g) => PenPlan::Direct(g),
        _ => {
            let mut g = gc.clone();
            g.plane_mask = !0;
            if stippled {
                // Paint solid; the stipple is applied by the merge
                g.fill_style = FillStyle::Solid;
            }
            PenPlan::Snapshot { gc: g, stippled }
        }
    }
}

/// Intersect rectangle (x, y, w, h) with (0, 0, bw, bh)
fn clip_rect(x: i32, y: i32, w: i32, h: i32, bw: i32, bh: i32) -> Option<(i32, i32, i32, i32)> {
    let x0 = x.max(0);
    let y0 = y.max(0);
    let x1 = (x + w).min(bw);
    let y1 = (y + h).min(bh);
    (x1 > x0 && y1 > y0).then_some((x0, y0, x1 - x0, y1 - y0))
}

/// Clip a CopyArea to the source and destination bounds. Returns
/// (src_x, src_y, dst_x, dst_y, width, height); areas outside the source are
/// not copied (X11 leaves the destination untouched there).
#[allow(clippy::too_many_arguments)]
fn clip_copy_area(
    src_x: i32,
    src_y: i32,
    width: i32,
    height: i32,
    dst_x: i32,
    dst_y: i32,
    src_size: (i32, i32),
    dst_size: (i32, i32),
) -> Option<(i32, i32, i32, i32, i32, i32)> {
    let (sx, sy, w, h) = clip_rect(src_x, src_y, width, height, src_size.0, src_size.1)?;
    let (dx, dy) = (dst_x + sx - src_x, dst_y + sy - src_y);
    let (dx2, dy2, w2, h2) = clip_rect(dx, dy, w, h, dst_size.0, dst_size.1)?;
    Some((sx + dx2 - dx, sy + dy2 - dy, dx2, dy2, w2, h2))
}

/// Bounding box (x, y, width, height) of (x0, y0, x1, y1) boxes (x1/y1
/// exclusive); None if there are no non-empty boxes
fn bounding_box(boxes: impl Iterator<Item = (i32, i32, i32, i32)>) -> Option<(i32, i32, i32, i32)> {
    let mut acc: Option<(i32, i32, i32, i32)> = None;
    for (x0, y0, x1, y1) in boxes {
        if x1 <= x0 || y1 <= y0 {
            continue;
        }
        acc = Some(match acc {
            None => (x0, y0, x1, y1),
            Some((a, b, c, d)) => (a.min(x0), b.min(y0), c.max(x1), d.max(y1)),
        });
    }
    acc.map(|(x0, y0, x1, y1)| (x0, y0, x1 - x0, y1 - y0))
}

/// Copy the `w` x `h` sub-rectangle at (`x`, `y`) out of a row-major image
/// with `stride` pixels per row
fn sub_rect<T: Copy>(data: &[T], stride: i32, x: i32, y: i32, w: i32, h: i32) -> Vec<T> {
    let mut out = Vec::with_capacity((w * h).max(0) as usize);
    for row in y..y + h {
        let start = (row * stride + x) as usize;
        out.extend_from_slice(&data[start..start + w as usize]);
    }
    out
}

/// Build a PS_USERSTYLE dash array from the GC dash list and dash offset.
///
/// GDI style arrays always start with an "on" segment, so the X11 dash offset
/// is applied by rotating the pattern and inserting zero-length segments to
/// keep the on/off parity.
fn dash_style(gc: &BackendGC) -> Vec<u32> {
    let pat: Vec<u32> = gc.dash_pattern().iter().map(|&d| d as u32).collect();
    let total: u32 = pat.iter().sum();
    let mut off = gc.dash_offset as u32 % total;
    if off == 0 {
        return pat;
    }
    let mut i = 0;
    while off >= pat[i] {
        off -= pat[i];
        i += 1;
    }
    let n = pat.len();
    let mut out = Vec::with_capacity(n + 2);
    if i % 2 == 1 {
        // Starting inside an "off" segment: begin with an empty dash
        out.push(0);
    }
    out.push(pat[i] - off);
    for k in 1..n {
        out.push(pat[(i + k) % n]);
    }
    if off > 0 {
        out.push(off);
    }
    if out.len() % 2 == 1 {
        out.push(0);
    }
    out
}

/// Saved bit pattern of a bitmap cursor, kept so RecolorCursor can rebuild it
struct BitmapCursor {
    width: i32,
    height: i32,
    /// Source bits (true = foreground)
    source: Vec<bool>,
    /// Mask bits (true = visible)
    mask: Vec<bool>,
    x_hot: u32,
    y_hot: u32,
}

/// Window data stored per-window
struct WindowData {
    hwnd: HWND,
    hdc: HDC,
    /// Backing store memory DC (all drawing goes here)
    mem_dc: HDC,
    /// Backing store bitmap
    mem_bitmap: HBITMAP,
    /// Previous bitmap to restore on cleanup
    old_bitmap: isize,
    width: u16,
    height: u16,
    /// Whether the mouse is currently inside this window
    mouse_inside: bool,
    /// Current cursor for this window
    cursor: HCURSOR,
    /// Parent window (None = top-level)
    parent: Option<usize>,
    /// X11 position: outer (border) corner, relative to the parent's
    /// interior for child windows, screen coordinates for top-levels
    x: i32,
    y: i32,
    /// X11 border width and pixel (drawn for child windows only; top-level
    /// windows get the native frame)
    border_width: u16,
    border_pixel: u32,
    /// Copy of the border pixmap tiling the border (0 = pixel border)
    border_tile: HBITMAP,
    /// Background painted by ClearArea, resizes and new windows
    background: WinBackground,
    /// SHAPE regions (bounding and clip become the window region)
    shapes: super::softraster::WindowShapes,
}

/// Window background (CWBackPixel / CWBackPixmap)
#[derive(Clone, Copy, PartialEq, Eq)]
enum WinBackground {
    None,
    ParentRelative,
    Pixel(u32),
    /// Copy of the background pixmap (owned), tiled from the window origin
    Tile(HBITMAP),
}

/// Text drawn with one font (font fallback)
struct TextRun {
    font: HFONT,
    text: Vec<u16>,
}

pub struct WindowsBackend {
    /// Whether the backend has been initialized
    initialized: bool,

    /// Module handle for window class
    hinstance: HINSTANCE,

    /// Screen dimensions
    screen_width: u16,
    screen_height: u16,

    /// Screen physical dimensions in millimeters
    screen_width_mm: u16,
    screen_height_mm: u16,

    /// Window handle mapping (Backend window ID -> WindowData)
    windows: HashMap<usize, WindowData>,

    /// Pixmap handle mapping (X11 pixmap ID -> (HDC, HBITMAP))
    pixmaps: HashMap<usize, (HDC, HBITMAP)>,

    /// Cursor handle mapping (Backend cursor ID -> HCURSOR)
    cursors: HashMap<usize, HCURSOR>,

    /// Bitmap cursors created by CreateCursor (Backend cursor ID -> bits),
    /// kept so they can be rebuilt by RecolorCursor
    bitmap_cursors: HashMap<usize, BitmapCursor>,

    /// Bitmap cursors freed by the client while windows still use them;
    /// destroyed once no window refers to them any more
    orphan_cursors: Vec<HCURSOR>,

    /// GDI fonts opened by clients (X11 font id -> HFONT)
    fonts: FontTable<HFONT>,

    /// Per-character metrics of the GDI fonts measured so far
    measured: crate::backend::fontmetrics::MeasuredFonts<FontRequest>,

    /// Font for GCs without a (known) font: the `fixed` equivalent,
    /// created on first use (0 = not yet)
    default_font: HFONT,

    /// Fallback fonts by (index in `FALLBACK_FACES`, height, weight,
    /// italic); 0 = the face is not installed
    fallback_fonts: HashMap<(usize, i32, i32, u8), HFONT>,

    /// Next resource ID to allocate
    next_resource_id: usize,

    /// Event queue
    event_queue: Vec<BackendEvent>,

    /// Debug mode flag
    debug: bool,

    /// Pointer hidden via set_cursor_visible(false)
    cursor_hidden: bool,
}

impl WindowsBackend {
    /// Create a new Windows backend instance
    pub fn new() -> Self {
        Self {
            initialized: false,
            hinstance: 0,
            screen_width: 1920,
            screen_height: 1080,
            screen_width_mm: 508,
            screen_height_mm: 285,
            windows: HashMap::new(),
            pixmaps: HashMap::new(),
            cursors: HashMap::new(),
            bitmap_cursors: HashMap::new(),
            orphan_cursors: Vec::new(),
            fonts: FontTable::default(),
            measured: Default::default(),
            default_font: 0,
            fallback_fonts: HashMap::new(),
            next_resource_id: 1,
            event_queue: Vec::new(),
            debug: false,
            cursor_hidden: false,
        }
    }

    /// Map StandardCursor to Windows system cursor ID
    fn standard_cursor_to_idc(cursor: StandardCursor) -> *const u16 {
        match cursor {
            StandardCursor::LeftPtr | StandardCursor::Arrow | StandardCursor::TopLeftArrow => {
                IDC_ARROW
            }
            StandardCursor::Xterm => IDC_IBEAM,
            StandardCursor::Watch | StandardCursor::Clock => IDC_WAIT,
            StandardCursor::Crosshair | StandardCursor::Cross | StandardCursor::Tcross => IDC_CROSS,
            StandardCursor::Fleur => IDC_SIZEALL,
            StandardCursor::Hand1 | StandardCursor::Hand2 => IDC_HAND,
            StandardCursor::SbHDoubleArrow | StandardCursor::DoubleArrow => IDC_SIZEWE,
            StandardCursor::SbVDoubleArrow => IDC_SIZENS,
            StandardCursor::TopLeftCorner | StandardCursor::BottomRightCorner => IDC_SIZENWSE,
            StandardCursor::TopRightCorner | StandardCursor::BottomLeftCorner => IDC_SIZENESW,
            StandardCursor::TopSide | StandardCursor::BottomSide => IDC_SIZENS,
            StandardCursor::LeftSide | StandardCursor::RightSide => IDC_SIZEWE,
            StandardCursor::QuestionArrow => IDC_HELP,
            StandardCursor::XCursor | StandardCursor::Pirate => IDC_NO,
            _ => IDC_ARROW, // Default to arrow for unmapped cursors
        }
    }

    /// Enable or disable debug mode
    #[allow(dead_code)]
    pub fn with_debug(mut self, debug: bool) -> Self {
        self.debug = debug;
        self
    }

    /// Apply a window's bounding and clip shapes as its window region:
    /// bounding ∩ (clip ∪ X11 border) for child windows (the border is
    /// their non-client area), bounding ∩ clip below the native title bar
    /// for top-level windows (the title bar stays usable)
    unsafe fn apply_window_region(&self, window: BackendWindow) -> BackendResult<()> {
        let data = self.get_window_data(window)?;
        let hwnd = data.hwnd;
        let shapes = &data.shapes;
        if !shapes.masks_drawing() {
            SetWindowRgn(hwnd, 0, 1);
            return Ok(());
        }
        // Interior (client) origin within the window rectangle
        let mut wr: RECT = mem::zeroed();
        GetWindowRect(hwnd, &mut wr);
        let mut origin = POINT { x: 0, y: 0 };
        ClientToScreen(hwnd, &mut origin);
        let (dx, dy) = (origin.x - wr.left, origin.y - wr.top);
        const ALL: (i32, i32, i32, i32) = (-0x4000, -0x4000, 0x8000, 0x8000);
        let region = rects_to_region(shapes.bounding.as_deref().unwrap_or(&[ALL]), dx, dy);
        if let Some(clip) = shapes.clip.as_deref() {
            let visible = rects_to_region(clip, dx, dy);
            if data.parent.is_some() {
                // The border (window minus interior) is not clipped
                let bw = data.border_width as i32;
                let outer = CreateRectRgn(0, 0, wr.right - wr.left, wr.bottom - wr.top);
                let inner = CreateRectRgn(bw, bw, bw + data.width as i32, bw + data.height as i32);
                CombineRgn(outer, outer, inner, RGN_DIFF);
                CombineRgn(visible, visible, outer, RGN_OR);
                DeleteObject(outer);
                DeleteObject(inner);
            }
            CombineRgn(region, region, visible, RGN_AND);
            DeleteObject(visible);
        }
        if data.parent.is_none() && dy > 0 {
            // Keep the native frame's title bar
            let caption = CreateRectRgn(0, 0, 0x8000, dy);
            CombineRgn(region, region, caption, RGN_OR);
            DeleteObject(caption);
        }
        // The system owns the region from now on
        if SetWindowRgn(hwnd, region, 1) == 0 {
            DeleteObject(region);
            return Err("SetWindowRgn failed".into());
        }
        Ok(())
    }

    /// Window procedure for handling messages
    unsafe extern "system" fn wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        match msg {
            WM_CLOSE => {
                // Don't destroy - let X11 client decide
                0
            }
            WM_DESTROY => {
                PostQuitMessage(0);
                0
            }
            WM_PAINT => {
                let mut ps: PAINTSTRUCT = mem::zeroed();
                let paint_dc = BeginPaint(hwnd, &mut ps);
                // Blit from backing store (mem_dc stored in GWLP_USERDATA)
                let mem_dc = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as HDC;
                if mem_dc != 0 {
                    let rc = ps.rcPaint;
                    BitBlt(
                        paint_dc,
                        rc.left,
                        rc.top,
                        rc.right - rc.left,
                        rc.bottom - rc.top,
                        mem_dc,
                        rc.left,
                        rc.top,
                        SRCCOPY,
                    );
                }
                EndPaint(hwnd, &ps);
                0
            }
            // Child windows keep their X11 border in the non-client area
            WM_NCCALCSIZE => match border_of(hwnd) {
                Some((bw, _)) if lparam != 0 => {
                    // For wparam TRUE, NCCALCSIZE_PARAMS starts with rgrc[0]
                    let rect = lparam as *mut RECT;
                    *rect = inset_rect(*rect, bw);
                    0
                }
                _ => DefWindowProcW(hwnd, msg, wparam, lparam),
            },
            WM_NCPAINT => match border_of(hwnd) {
                Some((bw, pixel)) => {
                    let dc = GetWindowDC(hwnd);
                    if dc != 0 {
                        let mut wr: RECT = mem::zeroed();
                        GetWindowRect(hwnd, &mut wr);
                        let full = RECT {
                            left: 0,
                            top: 0,
                            right: wr.right - wr.left,
                            bottom: wr.bottom - wr.top,
                        };
                        let inner = inset_rect(full, bw);
                        ExcludeClipRect(dc, inner.left, inner.top, inner.right, inner.bottom);
                        let brush = match border_tile_of(hwnd) {
                            Some(tile) => {
                                // The tile origin is the interior origin
                                SetBrushOrgEx(dc, bw, bw, ptr::null_mut());
                                CreatePatternBrush(tile)
                            }
                            None => {
                                let (r, g, b) = color_to_rgb(pixel);
                                CreateSolidBrush(rgb(r, g, b))
                            }
                        };
                        FillRect(dc, &full, brush);
                        DeleteObject(brush);
                        ReleaseDC(hwnd, dc);
                    }
                    0
                }
                None => DefWindowProcW(hwnd, msg, wparam, lparam),
            },
            // SHAPE input region: let the pointer through outside it
            WM_NCHITTEST => {
                let hit = DefWindowProcW(hwnd, msg, wparam, lparam);
                if hit == HTCLIENT as LRESULT {
                    let mut pt = POINT {
                        x: (lparam & 0xffff) as i16 as i32,
                        y: ((lparam >> 16) & 0xffff) as i16 as i32,
                    };
                    ScreenToClient(hwnd, &mut pt);
                    if outside_input_shape(hwnd, pt.x, pt.y) {
                        // Top-levels: let the next clicks reach other
                        // applications (backend::clickthrough). Decided on
                        // the pointer position: hit-tests may also come
                        // from WindowFromPoint calls for other points.
                        let mut cursor = POINT { x: 0, y: 0 };
                        GetCursorPos(&mut cursor);
                        update_click_through(hwnd, cursor);
                        return HTTRANSPARENT as LRESULT;
                    }
                }
                hit
            }
            // Pointer poll while clicks go through an input-shaped top-level
            WM_TIMER if wparam == CLICK_THROUGH_TIMER => {
                let mut pt = POINT { x: 0, y: 0 };
                GetCursorPos(&mut pt);
                update_click_through(hwnd, pt);
                0
            }
            WM_SETCURSOR
                if CURSOR_HIDDEN.load(std::sync::atomic::Ordering::Relaxed)
                    && (lparam & 0xffff) as u32 == HTCLIENT =>
            {
                SetCursor(0);
                1
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }

    /// Register window class
    unsafe fn register_window_class(&self) -> Result<(), String> {
        let class_name = to_wide_string(WINDOW_CLASS_NAME);

        let wc = WNDCLASSW {
            style: CS_HREDRAW | CS_VREDRAW | CS_OWNDC,
            lpfnWndProc: Some(Self::wnd_proc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: self.hinstance,
            hIcon: LoadIconW(0, IDI_APPLICATION),
            hCursor: LoadCursorW(0, IDC_ARROW),
            hbrBackground: GetStockObject(WHITE_BRUSH) as HBRUSH,
            lpszMenuName: ptr::null(),
            lpszClassName: class_name.as_ptr(),
        };

        if RegisterClassW(&wc) == 0 {
            return Err("Failed to register window class".to_string());
        }

        Ok(())
    }

    /// Get actual HWND for a backend window
    fn get_hwnd(&self, window: BackendWindow) -> Result<HWND, String> {
        self.windows
            .get(&window.0)
            .map(|w| w.hwnd)
            .ok_or_else(|| format!("Invalid window ID: {}", window.0))
    }

    /// Get window data
    fn get_window_data(&self, window: BackendWindow) -> Result<&WindowData, String> {
        self.windows
            .get(&window.0)
            .ok_or_else(|| format!("Invalid window ID: {}", window.0))
    }

    /// Get device context for drawable (returns backing store DC for windows)
    fn get_dc(&self, drawable: BackendDrawable) -> Result<HDC, String> {
        match drawable {
            BackendDrawable::Window(win) => {
                let data = self.get_window_data(win)?;
                Ok(data.mem_dc)
            }
            BackendDrawable::Pixmap(id) => self
                .pixmaps
                .get(&id)
                .map(|(hdc, _)| *hdc)
                .ok_or_else(|| format!("Invalid pixmap ID: {}", id)),
        }
    }

    /// Create a pen for line drawing in `color` honouring line width,
    /// cap/join style and (if `dashed`) the GC dash pattern
    unsafe fn create_line_pen(gc: &BackendGC, color: u32, dashed: bool) -> HPEN {
        let (r, g, b) = color_to_rgb(color);
        let cref = rgb(r, g, b);
        let cap = match gc.cap_style {
            CapStyle::Round => PS_ENDCAP_ROUND,
            CapStyle::Projecting => PS_ENDCAP_SQUARE,
            CapStyle::NotLast | CapStyle::Butt => PS_ENDCAP_FLAT,
        };
        let join = match gc.join_style {
            JoinStyle::Miter => PS_JOIN_MITER,
            JoinStyle::Round => PS_JOIN_ROUND,
            JoinStyle::Bevel => PS_JOIN_BEVEL,
        };
        let width = gc.line_width.max(1) as u32;
        let lb = LOGBRUSH {
            lbStyle: BS_SOLID,
            lbColor: cref,
            lbHatch: 0,
        };
        if dashed {
            let style = dash_style(gc);
            ExtCreatePen(
                (PS_GEOMETRIC | PS_USERSTYLE | cap | join) as u32,
                width,
                &lb,
                style.len() as u32,
                style.as_ptr(),
            )
        } else if gc.line_width <= 1 {
            CreatePen(PS_SOLID, gc.line_width as i32, cref)
        } else {
            ExtCreatePen(
                (PS_GEOMETRIC | PS_SOLID | cap | join) as u32,
                width,
                &lb,
                0,
                ptr::null(),
            )
        }
    }

    /// Pens to stroke with, in order. DoubleDash strokes a solid background
    /// line first, then the foreground dashes on top.
    unsafe fn line_pens(gc: &BackendGC) -> Vec<HPEN> {
        match gc.line_style {
            LineStyle::Solid => vec![Self::create_line_pen(gc, gc.foreground, false)],
            LineStyle::OnOffDash => vec![Self::create_line_pen(gc, gc.foreground, true)],
            LineStyle::DoubleDash => vec![
                Self::create_line_pen(gc, gc.background, false),
                Self::create_line_pen(gc, gc.foreground, true),
            ],
        }
    }

    /// Stroke with each line pen in turn, then delete the pens
    unsafe fn stroke_with_pens(hdc: HDC, gc: &BackendGC, mut draw: impl FnMut()) {
        let old_brush = SelectObject(hdc, GetStockObject(NULL_BRUSH));
        for pen in Self::line_pens(gc) {
            let old_pen = SelectObject(hdc, pen);
            draw();
            SelectObject(hdc, old_pen);
            DeleteObject(pen);
        }
        SelectObject(hdc, old_brush);
    }

    /// Replace the border tile of a window (taking ownership of `tile`)
    /// and repaint the border of child windows
    unsafe fn set_border_tile(
        &mut self,
        window: BackendWindow,
        tile: HBITMAP,
    ) -> BackendResult<()> {
        let hwnd = self.get_hwnd(window)?;
        let data = self.windows.get_mut(&window.0).ok_or("Window not found")?;
        if data.border_tile != 0 {
            DeleteObject(data.border_tile);
        }
        data.border_tile = tile;
        set_border_tile_entry(hwnd, tile);
        if data.parent.is_some() && data.border_width > 0 {
            RedrawWindow(hwnd, ptr::null(), 0, RDW_FRAME | RDW_INVALIDATE);
        }
        Ok(())
    }

    /// Paint a rectangle (interior coordinates) of a window's backing
    /// store with its background, following ParentRelative up the tree.
    /// Background None leaves it alone; returns whether it painted.
    unsafe fn paint_background(&self, id: usize, x: i32, y: i32, w: i32, h: i32) -> bool {
        let Some(data) = self.windows.get(&id) else {
            return false;
        };
        if w <= 0 || h <= 0 {
            return false;
        }
        let (mut cur, mut ox, mut oy) = (data, 0i32, 0i32);
        let brush = loop {
            match cur.background {
                WinBackground::None => return false,
                WinBackground::Pixel(pixel) => {
                    let (r, g, b) = color_to_rgb(pixel);
                    break CreateSolidBrush(rgb(r, g, b));
                }
                WinBackground::Tile(tile) => {
                    let mut bm: BITMAP = mem::zeroed();
                    GetObjectW(
                        tile,
                        mem::size_of::<BITMAP>() as i32,
                        &mut bm as *mut BITMAP as *mut _,
                    );
                    let (tw, th) = (bm.bmWidth.max(1), bm.bmHeight.max(1));
                    SetBrushOrgEx(
                        data.mem_dc,
                        ox.rem_euclid(tw),
                        oy.rem_euclid(th),
                        ptr::null_mut(),
                    );
                    break CreatePatternBrush(tile);
                }
                WinBackground::ParentRelative => {
                    // The parent's tile origin, in this window's coordinates
                    let Some(parent) = cur.parent.and_then(|p| self.windows.get(&p)) else {
                        return false;
                    };
                    ox -= cur.x + cur.border_width as i32;
                    oy -= cur.y + cur.border_width as i32;
                    cur = parent;
                }
            }
        };
        if brush == 0 {
            return false;
        }
        let rect = RECT {
            left: x,
            top: y,
            right: x + w,
            bottom: y + h,
        };
        FillRect(data.mem_dc, &rect, brush);
        DeleteObject(brush);
        true
    }

    /// Paint the area a window's backing store gained when it grew from
    /// `old` to `new` (width, height) with its background
    unsafe fn paint_grown_area(&self, id: usize, old: (u16, u16), new: (u16, u16)) {
        let (ow, oh) = (old.0 as i32, old.1 as i32);
        let (nw, nh) = (new.0 as i32, new.1 as i32);
        if nw > ow {
            self.paint_background(id, ow, 0, nw - ow, nh);
        }
        if nh > oh {
            self.paint_background(id, 0, oh, ow.min(nw), nh - oh);
        }
    }

    /// Get size of a pixmap's bitmap
    unsafe fn pixmap_size(&self, id: usize) -> Option<(i32, i32)> {
        let &(_, hbm) = self.pixmaps.get(&id)?;
        let mut bm: BITMAP = mem::zeroed();
        if GetObjectW(
            hbm,
            mem::size_of::<BITMAP>() as i32,
            &mut bm as *mut BITMAP as *mut _,
        ) == 0
        {
            return None;
        }
        Some((bm.bmWidth, bm.bmHeight))
    }

    /// Read a pixmap's pixels as 0x00RRGGBB values (top-down, row-major)
    unsafe fn read_pixmap(&self, id: usize) -> Option<(i32, i32, Vec<u32>)> {
        let (w, h) = self.pixmap_size(id)?;
        if w <= 0 || h <= 0 {
            return None;
        }
        let &(src_dc, _) = self.pixmaps.get(&id)?;
        let tmp_dc = CreateCompatibleDC(src_dc);
        let tmp_bm = CreateCompatibleBitmap(src_dc, w, h);
        let old = SelectObject(tmp_dc, tmp_bm);
        BitBlt(tmp_dc, 0, 0, w, h, src_dc, 0, 0, SRCCOPY);
        SelectObject(tmp_dc, old);
        let mut bmi: BITMAPINFO = mem::zeroed();
        bmi.bmiHeader.biSize = mem::size_of::<BITMAPINFOHEADER>() as u32;
        bmi.bmiHeader.biWidth = w;
        bmi.bmiHeader.biHeight = -h;
        bmi.bmiHeader.biPlanes = 1;
        bmi.bmiHeader.biBitCount = 32;
        bmi.bmiHeader.biCompression = BI_RGB;
        let mut pixels = vec![0u32; (w * h) as usize];
        let lines = GetDIBits(
            tmp_dc,
            tmp_bm,
            0,
            h as u32,
            pixels.as_mut_ptr() as *mut _,
            &mut bmi,
            DIB_RGB_COLORS,
        );
        DeleteObject(tmp_bm);
        DeleteDC(tmp_dc);
        if lines == 0 {
            return None;
        }
        for p in pixels.iter_mut() {
            *p &= 0x00ff_ffff;
        }
        Some((w, h, pixels))
    }

    /// Read a depth-1 pixmap as bits (any non-zero pixel is a 1 bit)
    unsafe fn read_bitmap_bits(&self, id: usize) -> Option<(i32, i32, Vec<bool>)> {
        let (w, h, pixels) = self.read_pixmap(id)?;
        Some((w, h, pixels.into_iter().map(|p| p != 0).collect()))
    }

    /// Create a zero-filled 32bpp top-down DIB section; returns the bitmap
    /// and a pointer to its `w * h` pixels
    unsafe fn create_dib_section(w: i32, h: i32) -> Option<(HBITMAP, *mut u32)> {
        if w <= 0 || h <= 0 {
            return None;
        }
        let mut bmi: BITMAPINFO = mem::zeroed();
        bmi.bmiHeader.biSize = mem::size_of::<BITMAPINFOHEADER>() as u32;
        bmi.bmiHeader.biWidth = w;
        bmi.bmiHeader.biHeight = -h;
        bmi.bmiHeader.biPlanes = 1;
        bmi.bmiHeader.biBitCount = 32;
        bmi.bmiHeader.biCompression = BI_RGB;
        let mut bits: *mut core::ffi::c_void = ptr::null_mut();
        let hbm = CreateDIBSection(0, &bmi, DIB_RGB_COLORS, &mut bits, 0, 0);
        if hbm == 0 || bits.is_null() {
            if hbm != 0 {
                DeleteObject(hbm);
            }
            return None;
        }
        ptr::write_bytes(bits as *mut u32, 0, (w * h) as usize);
        Some((hbm, bits as *mut u32))
    }

    /// Create a 32bpp top-down DIB section filled with `pixels` (0xAARRGGBB)
    unsafe fn create_dib(w: i32, h: i32, pixels: &[u32]) -> HBITMAP {
        match Self::create_dib_section(w, h) {
            Some((hbm, bits)) => {
                let n = pixels.len().min((w * h) as usize);
                ptr::copy_nonoverlapping(pixels.as_ptr(), bits, n);
                hbm
            }
            None => 0,
        }
    }

    /// Size of the bitmap selected into a memory DC (window backing store or
    /// pixmap)
    unsafe fn dc_bitmap_size(hdc: HDC) -> Option<(i32, i32)> {
        let hbm = GetCurrentObject(hdc, OBJ_BITMAP as u32);
        if hbm == 0 {
            return None;
        }
        let mut bm: BITMAP = mem::zeroed();
        if GetObjectW(
            hbm,
            mem::size_of::<BITMAP>() as i32,
            &mut bm as *mut BITMAP as *mut _,
        ) == 0
        {
            return None;
        }
        Some((bm.bmWidth, bm.bmHeight))
    }

    /// Read the `w` x `h` pixels at (`x`, `y`) of a DC as 0x00RRGGBB values
    unsafe fn read_dc_rect(hdc: HDC, x: i32, y: i32, w: i32, h: i32) -> Option<Vec<u32>> {
        let (dib, bits) = Self::create_dib_section(w, h)?;
        let tmp = CreateCompatibleDC(hdc);
        let old = SelectObject(tmp, dib);
        BitBlt(tmp, 0, 0, w, h, hdc, x, y, SRCCOPY);
        GdiFlush();
        let pixels = std::slice::from_raw_parts(bits, (w * h) as usize)
            .iter()
            .map(|p| p & PIXEL_PLANES)
            .collect();
        SelectObject(tmp, old);
        DeleteDC(tmp);
        DeleteObject(dib);
        Some(pixels)
    }

    /// Write 0x00RRGGBB pixels to the `w` x `h` area at (`x`, `y`) of a DC
    /// (BitBlt, so the DC's clip region applies)
    unsafe fn write_dc_rect(hdc: HDC, x: i32, y: i32, w: i32, h: i32, pixels: &[u32]) {
        let dib = Self::create_dib(w, h, pixels);
        if dib == 0 {
            return;
        }
        let tmp = CreateCompatibleDC(hdc);
        let old = SelectObject(tmp, dib);
        BitBlt(hdc, x, y, w, h, tmp, 0, 0, SRCCOPY);
        SelectObject(tmp, old);
        DeleteDC(tmp);
        DeleteObject(dib);
    }

    /// Run a GDI operation on the (`x`, `y`, `w`, `h`) area of `hdc` and keep
    /// its effect only in the planes of `plane_mask` and where
    /// `covered(x, y)` holds; everything else keeps its previous value.
    unsafe fn with_pixel_merge(
        hdc: HDC,
        (x, y, w, h): (i32, i32, i32, i32),
        plane_mask: u32,
        covered: impl Fn(i32, i32) -> bool,
        op: impl FnOnce(),
    ) -> BackendResult<()> {
        let mut before = Self::read_dc_rect(hdc, x, y, w, h).ok_or("Failed to read pixels")?;
        op();
        let after = Self::read_dc_rect(hdc, x, y, w, h).ok_or("Failed to read pixels")?;
        merge_planes(&mut before, &after, plane_mask, |i| {
            covered(x + i as i32 % w, y + i as i32 / w)
        });
        Self::write_dc_rect(hdc, x, y, w, h, &before);
        Ok(())
    }

    /// Run a pen (`fill == false`) or brush (`fill == true`) drawing
    /// operation with exact GC function, plane mask and Stippled semantics.
    /// `draw` is called with the DC prepared by [`Self::begin_op`] and the GC
    /// to draw with (which may differ from `gc`, see [`plan_pen_op`]).
    /// `bbox` bounds the pixels the operation can touch (None = anywhere).
    unsafe fn run_gc_op(
        &self,
        drawable: BackendDrawable,
        gc: &BackendGC,
        fill: bool,
        bbox: Option<(i32, i32, i32, i32)>,
        mut draw: impl FnMut(&Self, HDC, &BackendGC),
    ) -> BackendResult<()> {
        let hdc = self.get_dc(drawable)?;
        match plan_pen_op(gc, fill) {
            PenPlan::Skip => {}
            PenPlan::Direct(g) => {
                let saved = self.begin_op(hdc, &g);
                draw(self, hdc, &g);
                Self::end_op(hdc, saved);
            }
            PenPlan::Snapshot { gc: g, stippled } => {
                let Some((bw, bh)) = Self::dc_bitmap_size(hdc) else {
                    return Ok(());
                };
                let (x, y, w, h) = bbox.unwrap_or((0, 0, bw, bh));
                let Some(rect) = clip_rect(x, y, w, h, bw, bh) else {
                    return Ok(());
                };
                let stipple = if stippled {
                    gc.stipple.and_then(|s| self.read_bitmap_bits(s))
                } else {
                    None
                };
                let (ox, oy) = (gc.ts_x_origin as i32, gc.ts_y_origin as i32);
                Self::with_pixel_merge(
                    hdc,
                    rect,
                    gc.plane_mask & PIXEL_PLANES,
                    |px, py| match &stipple {
                        Some((sw, sh, bits)) => stipple_bit(bits, *sw, *sh, ox, oy, px, py),
                        None => true,
                    },
                    || {
                        let saved = self.begin_op(hdc, &g);
                        draw(self, hdc, &g);
                        Self::end_op(hdc, saved);
                    },
                )?;
            }
        }
        Ok(())
    }

    /// Apply `src` pixels (`w` x `h` at `x`, `y`) to a DC with the GC
    /// function, plane mask and clip, only where `coverage` is set
    unsafe fn composite(
        &self,
        hdc: HDC,
        gc: &BackendGC,
        (x, y, w, h): (i32, i32, i32, i32),
        src: &[u32],
        coverage: Option<&[bool]>,
    ) {
        let Some((bw, bh)) = Self::dc_bitmap_size(hdc) else {
            return;
        };
        let Some((cx, cy, cw, ch)) = clip_rect(x, y, w, h, bw, bh) else {
            return;
        };
        let src = sub_rect(src, w, cx - x, cy - y, cw, ch);
        let coverage = coverage.map(|c| sub_rect(c, w, cx - x, cy - y, cw, ch));
        let Some(mut dst) = Self::read_dc_rect(hdc, cx, cy, cw, ch) else {
            return;
        };
        composite_pixels(
            gc.function,
            gc.plane_mask,
            &src,
            &mut dst,
            coverage.as_deref(),
        );
        let saved = self.begin_op(hdc, gc);
        Self::write_dc_rect(hdc, cx, cy, cw, ch, &dst);
        Self::end_op(hdc, saved);
    }

    /// Text with a raster op or plane mask: render the glyph coverage of
    /// `font` (baseline at `x`, `y`) into a scratch bitmap, then composite
    /// the foreground through it
    unsafe fn draw_text_composite(
        &self,
        hdc: HDC,
        gc: &BackendGC,
        (x, y): (i32, i32),
        runs: &[TextRun],
    ) {
        let tmp = CreateCompatibleDC(hdc);
        let size = match Self::runs_extent(tmp, runs) {
            Some(size) if size.cx > 0 && size.cy > 0 => size,
            _ => {
                DeleteDC(tmp);
                return;
            }
        };
        // Room for the glyphs plus overhangs around the baseline origin
        // (rx, ry)
        let margin = size.cy / 2 + 2;
        let (rx, ry) = (size.cy + margin, size.cy + margin);
        let (w, h) = (size.cx + 2 * rx, 2 * ry);
        let Some((dib, bits)) = Self::create_dib_section(w, h) else {
            DeleteDC(tmp);
            return;
        };
        let old_bm = SelectObject(tmp, dib);
        SetTextAlign(tmp, TA_BASELINE | TA_LEFT | TA_NOUPDATECP);
        SetTextColor(tmp, rgb(255, 255, 255));
        SetBkMode(tmp, TRANSPARENT as i32);
        Self::draw_runs(tmp, rx, ry, runs);
        GdiFlush();
        let coverage: Vec<bool> = std::slice::from_raw_parts(bits, (w * h) as usize)
            .iter()
            .map(|&p| {
                let (r, g, b) = color_to_rgb(p);
                r.max(g).max(b) >= 0x80
            })
            .collect();
        SelectObject(tmp, old_bm);
        DeleteDC(tmp);
        DeleteObject(dib);

        let (ox, oy) = (x - rx, y - ry);
        let (src, coverage) = self.text_fill_source(gc, (ox, oy, w, h), coverage);
        self.composite(hdc, gc, (ox, oy, w, h), &src, Some(&coverage));
    }

    /// Source pixels for glyph coverage `coverage` (`w` x `h` at `ox`,
    /// `oy` in the drawable) under the GC fill style: Solid -> foreground,
    /// Tiled -> the tile, OpaqueStippled -> foreground/background by the
    /// stipple, Stippled -> foreground with the coverage limited to the
    /// stipple's 1 bits
    unsafe fn text_fill_source(
        &self,
        gc: &BackendGC,
        (ox, oy, w, _h): (i32, i32, i32, i32),
        mut coverage: Vec<bool>,
    ) -> (Vec<u32>, Vec<bool>) {
        let fg = gc.foreground & PIXEL_PLANES;
        let bg = gc.background & PIXEL_PLANES;
        let n = coverage.len();
        let (tsx, tsy) = (gc.ts_x_origin as i32, gc.ts_y_origin as i32);
        let at = |i: usize| (ox + i as i32 % w.max(1), oy + i as i32 / w.max(1));
        let src = match gc.fill_style {
            FillStyle::Solid => vec![fg; n],
            FillStyle::Tiled => match gc.tile.and_then(|t| self.read_pixmap(t)) {
                Some((tw, th, px)) if tw > 0 && th > 0 => (0..n)
                    .map(|i| {
                        let (x, y) = at(i);
                        let (sx, sy) = ((x - tsx).rem_euclid(tw), (y - tsy).rem_euclid(th));
                        px.get((sy * tw + sx) as usize).copied().unwrap_or(fg) & PIXEL_PLANES
                    })
                    .collect(),
                _ => vec![fg; n],
            },
            FillStyle::Stippled | FillStyle::OpaqueStippled => {
                match gc.stipple.and_then(|t| self.read_bitmap_bits(t)) {
                    Some((sw, sh, bits)) => {
                        let opaque = gc.fill_style == FillStyle::OpaqueStippled;
                        (0..n)
                            .map(|i| {
                                let (x, y) = at(i);
                                let bit = stipple_bit(&bits, sw, sh, tsx, tsy, x, y);
                                if opaque {
                                    if bit {
                                        fg
                                    } else {
                                        bg
                                    }
                                } else {
                                    if !bit {
                                        coverage[i] = false;
                                    }
                                    fg
                                }
                            })
                            .collect()
                    }
                    None => vec![fg; n],
                }
            }
        };
        (src, coverage)
    }

    /// X11 per-character metrics of the font selected into `hdc` for the
    /// BMP characters `codes` (ascending, no surrogates): advance from the
    /// ABC widths (what TextOutW advances by), ink box from the glyph
    /// metrics; glyphs the font lacks are all-zero (nonexistent). Glyph
    /// lookup and advances take one GDI call each for all of `codes`; only
    /// the ink boxes of the glyphs the font has are asked one by one.
    unsafe fn char_metrics(hdc: HDC, tm: &TEXTMETRICW, codes: &[u16]) -> Vec<CharInfo> {
        let n = codes.len();
        let (Some(&first), Some(&last)) = (codes.first(), codes.last()) else {
            return Vec::new();
        };
        let (first, last) = (first as u32, last as u32);
        let mut glyphs = vec![0u16; n];
        let have_glyphs = GetGlyphIndicesW(
            hdc,
            codes.as_ptr(),
            n as i32,
            glyphs.as_mut_ptr(),
            GGI_MARK_NONEXISTING_GLYPHS,
        ) != GDI_ERROR as u32;
        // Advances over the span of `codes` (cheap: no per-glyph calls)
        let span = (last - first) as usize + 1;
        let mut abc = vec![
            ABC {
                abcA: 0,
                abcB: 0,
                abcC: 0
            };
            span
        ];
        let have_abc = GetCharABCWidthsW(hdc, first, last, abc.as_mut_ptr()) != 0;
        let mut widths = vec![tm.tmAveCharWidth; span];
        if !have_abc {
            GetCharWidth32W(hdc, first, last, widths.as_mut_ptr());
        }
        let one = FIXED { fract: 0, value: 1 };
        let zero = FIXED { fract: 0, value: 0 };
        let identity = MAT2 {
            eM11: one,
            eM12: zero,
            eM21: zero,
            eM22: one,
        };
        let clamp = |v: i32| v.clamp(i16::MIN as i32, i16::MAX as i32) as i16;
        codes
            .iter()
            .zip(glyphs)
            .map(|(&code, glyph)| {
                if have_glyphs && glyph == 0xffff {
                    return CharInfo::default();
                }
                let code = code as u32;
                let k = (code - first) as usize;
                let width = if have_abc {
                    abc[k].abcA + abc[k].abcB as i32 + abc[k].abcC
                } else {
                    widths[k]
                };
                if char::from_u32(code).is_none_or(|ch| ch.is_whitespace() || ch.is_control()) {
                    return CharInfo::new(0, 0, clamp(width), 0, 0);
                }
                let mut gm: GLYPHMETRICS = mem::zeroed();
                let r = GetGlyphOutlineW(
                    hdc,
                    code,
                    GGO_METRICS,
                    &mut gm,
                    0,
                    ptr::null_mut(),
                    &identity,
                );
                if r == GDI_ERROR as u32 {
                    return CharInfo::new(
                        0,
                        clamp(width),
                        clamp(width),
                        clamp(tm.tmAscent),
                        clamp(tm.tmDescent),
                    );
                }
                let lsb = gm.gmptGlyphOrigin.x;
                let ascent = gm.gmptGlyphOrigin.y;
                CharInfo::new(
                    clamp(lsb),
                    clamp(lsb + gm.gmBlackBoxX as i32),
                    clamp(width),
                    clamp(ascent),
                    clamp(gm.gmBlackBoxY as i32 - ascent),
                )
            })
            .collect()
    }

    /// Rows (byte1) of the BMP in which the font selected into `hdc` has
    /// glyphs, from its Unicode ranges (cheap: no per-glyph calls). If GDI
    /// cannot tell, rows 0x00-0x04 (Latin, Greek, Cyrillic) are assumed.
    unsafe fn covered_rows(hdc: HDC) -> [bool; 256] {
        let mut rows = [false; 256];
        let size = GetFontUnicodeRanges(hdc, ptr::null_mut()) as usize;
        if size >= mem::size_of::<GLYPHSET>() {
            // u32 storage keeps the GLYPHSET header aligned
            let mut buf = vec![0u32; size.div_ceil(4)];
            let set = buf.as_mut_ptr() as *mut GLYPHSET;
            if GetFontUnicodeRanges(hdc, set) != 0 {
                let count = (*set).cRanges as usize;
                let ranges = ptr::addr_of!((*set).ranges) as *const WCRANGE;
                let available =
                    (size - mem::offset_of!(GLYPHSET, ranges)) / mem::size_of::<WCRANGE>();
                for i in 0..count.min(available) {
                    let r = *ranges.add(i);
                    if r.cGlyphs == 0 {
                        continue;
                    }
                    let low = r.wcLow as u32;
                    let high = (low + r.cGlyphs as u32 - 1).min(0xffff);
                    for row in (low >> 8)..=(high >> 8) {
                        rows[row as usize] = true;
                    }
                }
                return rows;
            }
        }
        rows[..=4].fill(true);
        rows
    }

    /// [`Self::measure_font`], measuring each GDI font once: X11 names
    /// mapping to the same font request share its metrics
    fn measured_font(
        &mut self,
        font_name: &str,
        last_row: u8,
    ) -> BackendResult<Option<FontMetrics>> {
        let req = parse_font_name(font_name);
        let mut measured = std::mem::take(&mut self.measured);
        let result =
            measured.get_or_measure(&req, last_row, || self.measure_font(font_name, last_row));
        self.measured = measured;
        result
    }

    /// Per-character metrics of the GDI font `font_name` maps to (what
    /// draw_text renders) as a matrix font of BMP rows (see
    /// `NATIVE_FONT_LAST_ROW` for the declared range). Only rows the font
    /// has glyphs in are measured; the others are nonexistent.
    /// Measuring stops after row `last_row`.
    fn measure_font(
        &mut self,
        font_name: &str,
        last_row: u8,
    ) -> BackendResult<Option<FontMetrics>> {
        use crate::backend::fontmetrics::{native_unicode_font, NATIVE_FONT_LAST_ROW};
        let last_row = last_row.min(NATIVE_FONT_LAST_ROW) as u32;
        let req = parse_font_name(font_name);
        unsafe {
            let font = Self::create_font(&req);
            if font == 0 {
                return Ok(None);
            }
            let screen = GetDC(0);
            if screen == 0 {
                DeleteObject(font);
                return Ok(None);
            }
            let face = Self::realized_face(screen, font);
            // Fallback fonts (what draw_text uses for characters the font
            // lacks) with their metrics and the rows they cover
            let fallbacks: Vec<(HFONT, TEXTMETRICW, [bool; 256])> = self
                .fallback_fonts_for(font)
                .into_iter()
                .filter_map(|(f, _)| {
                    let old = SelectObject(screen, f);
                    let mut ftm: TEXTMETRICW = mem::zeroed();
                    let ok = GetTextMetricsW(screen, &mut ftm) != 0;
                    let rows = Self::covered_rows(screen);
                    SelectObject(screen, old);
                    ok.then_some((f, ftm, rows))
                })
                .collect();
            let old = SelectObject(screen, font);
            let mut tm: TEXTMETRICW = mem::zeroed();
            let ok = GetTextMetricsW(screen, &mut tm) != 0;
            let mut infos = Vec::new();
            if ok {
                // The rows the font has glyphs in (row 0 always: control
                // characters and the space), measured at once
                let covered = Self::covered_rows(screen);
                let codes: Vec<u16> = (0..=last_row)
                    .filter(|&row| row == 0 || covered[row as usize])
                    .flat_map(|row| (row << 8)..=((row << 8) | 0xff))
                    .map(|c| c as u16)
                    .collect();
                infos = vec![CharInfo::default(); (last_row as usize + 1) * 256];
                for (&c, info) in codes.iter().zip(Self::char_metrics(screen, &tm, &codes)) {
                    infos[c as usize] = info;
                }
                // Characters it lacks: from the first fallback font having
                // them, each fallback measuring the remaining ones at once
                let mut holes: Vec<u16> = (0..infos.len())
                    .filter(|&i| !infos[i].exists() && fallback_eligible(i as u32))
                    .map(|i| i as u16)
                    .collect();
                for (f, ftm, rows) in &fallbacks {
                    if holes.is_empty() {
                        break;
                    }
                    let wanted: Vec<u16> = holes
                        .iter()
                        .copied()
                        .filter(|&c| rows[(c >> 8) as usize])
                        .collect();
                    if wanted.is_empty() {
                        continue;
                    }
                    SelectObject(screen, *f);
                    let more = Self::char_metrics(screen, ftm, &wanted);
                    SelectObject(screen, font);
                    for (&c, info) in wanted.iter().zip(more) {
                        if info.exists() {
                            infos[c as usize] = info;
                        }
                    }
                    holes.retain(|&c| !infos[c as usize].exists());
                }
            }
            SelectObject(screen, old);
            ReleaseDC(0, screen);
            DeleteObject(font);
            if !ok {
                return Ok(None);
            }
            let (ascent, descent) = (tm.tmAscent as i16, tm.tmDescent as i16);
            // (TMPF_FIXED_PITCH set means variable pitch)
            let monospace = tm.tmPitchAndFamily & TMPF_FIXED_PITCH == 0
                && crate::backend::fontmetrics::monospace_cells(&mut infos);
            let props = crate::backend::fontmetrics::FontDescription {
                foundry: "microsoft",
                family: &face,
                weight: if req.is_bold() { "bold" } else { "medium" },
                slant: if req.italic { "i" } else { "r" },
                pixel_size: req.pixel_size as u32,
                resolution: 96,
                spacing: if monospace { 'm' } else { 'p' },
                average_width: tm.tmAveCharWidth.max(1) as u32,
                registry: "iso10646",
                encoding: "1",
            }
            .properties(ascent, descent);
            Ok(Some(native_unicode_font(
                infos,
                tm.tmDefaultChar,
                ascent,
                descent,
                props,
            )))
        }
    }

    /// Installed faces tried for a generic family, best first
    fn generic_faces(generic: GenericFamily) -> &'static [&'static str] {
        match generic {
            GenericFamily::Monospace => &["Consolas", "Courier New", "Lucida Console"],
            GenericFamily::SansSerif => &["Arial", "Segoe UI", "Tahoma"],
            GenericFamily::Serif => &["Times New Roman", "Georgia"],
        }
    }

    /// Name of the face GDI actually realised for `font`
    unsafe fn realized_face(hdc: HDC, font: HFONT) -> String {
        let old = SelectObject(hdc, font);
        let mut buf = [0u16; 64];
        let n = GetTextFaceW(hdc, buf.len() as i32, buf.as_mut_ptr());
        SelectObject(hdc, old);
        let n = (n.max(0) as usize).min(buf.len());
        String::from_utf16_lossy(&buf[..n])
            .trim_end_matches('\0')
            .to_string()
    }

    /// Create a GDI font for an X11 font request: the requested family if it
    /// is installed, else the first installed face of its generic class.
    ///
    /// The height is the cell height (ascent + descent), like the pixel
    /// size of X bitmap fonts; a request naming a cell width scales the
    /// face horizontally to it (for a monospace face, every advance), and
    /// glyphs are not antialiased so the direct
    /// and the raster-op (coverage compositing) text paths render alike.
    unsafe fn create_font(req: &FontRequest) -> HFONT {
        let pitch_family = match req.generic {
            GenericFamily::Monospace => FIXED_PITCH | FF_MODERN,
            GenericFamily::SansSerif => VARIABLE_PITCH | FF_SWISS,
            GenericFamily::Serif => VARIABLE_PITCH | FF_ROMAN,
        };
        let mut faces: Vec<&str> = Vec::new();
        if let Some(family) = &req.family {
            faces.push(family);
        }
        faces.extend_from_slice(Self::generic_faces(req.generic));

        let screen = GetDC(0);
        let mut chosen: HFONT = 0;
        for (i, face) in faces.iter().enumerate() {
            let wide = to_wide_string(face);
            let font = CreateFontW(
                req.pixel_size as i32,
                // Average character width: the cell width of character
                // cell fonts (0: the face's natural width)
                req.char_width.map_or(0, i32::from),
                0,
                0,
                req.weight as i32,
                req.italic as u32,
                0,
                0,
                DEFAULT_CHARSET as u32,
                OUT_TT_PRECIS as u32,
                CLIP_DEFAULT_PRECIS as u32,
                NONANTIALIASED_QUALITY as u32,
                pitch_family as u32,
                wide.as_ptr(),
            );
            if font == 0 {
                continue;
            }
            // GDI substitutes missing faces silently: keep this one only if
            // it is the face asked for (or the last resort)
            let last = i + 1 == faces.len();
            if last || screen == 0 || Self::realized_face(screen, font).eq_ignore_ascii_case(face) {
                chosen = font;
                break;
            }
            DeleteObject(font);
        }
        if screen != 0 {
            ReleaseDC(0, screen);
        }
        chosen
    }

    /// Glyph indices of `text` in `font` (0xffff: missing), None if GDI
    /// cannot tell
    unsafe fn glyph_indices(hdc: HDC, font: HFONT, text: &[u16]) -> Option<Vec<u16>> {
        let old = if font != 0 {
            SelectObject(hdc, font)
        } else {
            0
        };
        let mut glyphs = vec![0u16; text.len()];
        let r = GetGlyphIndicesW(
            hdc,
            text.as_ptr(),
            text.len() as i32,
            glyphs.as_mut_ptr(),
            GGI_MARK_NONEXISTING_GLYPHS,
        );
        if old != 0 {
            SelectObject(hdc, old);
        }
        (r != GDI_ERROR as u32).then_some(glyphs)
    }

    /// The character drawn for characters no font has: the font's
    /// default character if it has it, else the space (as the metrics)
    unsafe fn replacement_char(hdc: HDC, font: HFONT) -> u16 {
        let old = if font != 0 {
            SelectObject(hdc, font)
        } else {
            0
        };
        let mut tm: TEXTMETRICW = mem::zeroed();
        let default = (GetTextMetricsW(hdc, &mut tm) != 0).then_some(tm.tmDefaultChar);
        if old != 0 {
            SelectObject(hdc, old);
        }
        match default {
            Some(c) if Self::glyph_indices(hdc, font, &[c]).is_some_and(|g| g[0] != 0xffff) => c,
            _ => b' ' as u16,
        }
    }

    /// Create a font of face `face` with the size, weight and slant of
    /// `lf`; 0 if the face is not installed (GDI would substitute another)
    unsafe fn create_face_font(face: &str, lf: &LOGFONTW) -> HFONT {
        let wide = to_wide_string(face);
        let font = CreateFontW(
            lf.lfHeight,
            0,
            0,
            0,
            lf.lfWeight,
            lf.lfItalic as u32,
            0,
            0,
            DEFAULT_CHARSET as u32,
            OUT_TT_PRECIS as u32,
            CLIP_DEFAULT_PRECIS as u32,
            NONANTIALIASED_QUALITY as u32,
            DEFAULT_PITCH as u32,
            wide.as_ptr(),
        );
        if font == 0 {
            return 0;
        }
        let screen = GetDC(0);
        let installed = screen != 0 && Self::realized_face(screen, font).eq_ignore_ascii_case(face);
        if screen != 0 {
            ReleaseDC(0, screen);
        }
        if !installed {
            DeleteObject(font);
            return 0;
        }
        font
    }

    /// Installed fallback fonts (with their face names) matching `font`'s
    /// size, weight and slant, in `FALLBACK_FACES` order
    unsafe fn fallback_fonts_for(&mut self, font: HFONT) -> Vec<(HFONT, &'static str)> {
        let mut lf: LOGFONTW = mem::zeroed();
        let size = mem::size_of::<LOGFONTW>() as i32;
        if font == 0 || GetObjectW(font, size, &mut lf as *mut LOGFONTW as *mut _) != size {
            lf.lfHeight = FontRequest::default().pixel_size as i32;
            lf.lfWeight = FW_NORMAL as i32;
        }
        let mut out = Vec::new();
        for (i, face) in FALLBACK_FACES.iter().enumerate() {
            let key = (i, lf.lfHeight, lf.lfWeight, lf.lfItalic);
            let f = *self
                .fallback_fonts
                .entry(key)
                .or_insert_with(|| Self::create_face_font(face, &lf));
            if f != 0 {
                out.push((f, *face));
            }
        }
        out
    }

    /// Split `text` into runs drawn with `font` or, for characters it
    /// lacks, the first fallback font that has them; characters no font
    /// has become the replacement character in `font`
    unsafe fn text_runs(&mut self, hdc: HDC, font: HFONT, text: &[u16]) -> Vec<TextRun> {
        let whole = || {
            vec![TextRun {
                font,
                text: text.to_vec(),
            }]
        };
        let primary = Self::glyph_indices(hdc, font, text);
        match &primary {
            None => return whole(),
            Some(g) if !g.contains(&0xffff) => return whole(),
            Some(_) => {}
        }
        let fallbacks = self.fallback_fonts_for(font);
        let mut glyphs: Vec<Option<Option<Vec<u16>>>> = vec![None; fallbacks.len() + 1];
        glyphs[0] = Some(primary);
        let runs = split_runs(text, fallbacks.len() + 1, |f, unit, code| {
            if code > 0xffff {
                return f > 0 && face_may_have_supplementary(fallbacks[f - 1].1, code);
            }
            glyphs[f]
                .get_or_insert_with(|| Self::glyph_indices(hdc, fallbacks[f - 1].0, text))
                .as_ref()
                .is_some_and(|g| g.get(unit).is_some_and(|&x| x != 0xffff))
        });
        let mut replacement = None;
        runs.into_iter()
            .map(|r| match r.font {
                Some(f) => TextRun {
                    font: if f == 0 { font } else { fallbacks[f - 1].0 },
                    text: text[r.units].to_vec(),
                },
                None => {
                    let c = *replacement.get_or_insert_with(|| Self::replacement_char(hdc, font));
                    TextRun {
                        font,
                        text: vec![c; r.chars],
                    }
                }
            })
            .collect()
    }

    /// Extent of text runs: total advance, tallest cell
    unsafe fn runs_extent(hdc: HDC, runs: &[TextRun]) -> Option<SIZE> {
        let mut total = SIZE { cx: 0, cy: 0 };
        for run in runs {
            let old = if run.font != 0 {
                SelectObject(hdc, run.font)
            } else {
                0
            };
            let mut size: SIZE = mem::zeroed();
            let ok =
                GetTextExtentPoint32W(hdc, run.text.as_ptr(), run.text.len() as i32, &mut size)
                    != 0;
            if old != 0 {
                SelectObject(hdc, old);
            }
            if !ok {
                return None;
            }
            total.cx += size.cx;
            total.cy = total.cy.max(size.cy);
        }
        Some(total)
    }

    /// Draw text runs one after the other from the origin `x`, `y` (with
    /// the DC's text alignment, colour and background mode)
    unsafe fn draw_runs(hdc: HDC, x: i32, y: i32, runs: &[TextRun]) {
        let mut x = x;
        for run in runs {
            let old = if run.font != 0 {
                SelectObject(hdc, run.font)
            } else {
                0
            };
            let n = run.text.len() as i32;
            TextOutW(hdc, x, y, run.text.as_ptr(), n);
            let mut size: SIZE = mem::zeroed();
            if GetTextExtentPoint32W(hdc, run.text.as_ptr(), n, &mut size) != 0 {
                x += size.cx;
            }
            if old != 0 {
                SelectObject(hdc, old);
            }
        }
    }

    /// Font to draw `gc`'s text with: its font if open (or recently
    /// closed), else the `fixed` equivalent
    unsafe fn text_font(&mut self, gc: &BackendGC) -> HFONT {
        if let Some(&font) = gc.font.and_then(|id| self.fonts.get(id)) {
            return font;
        }
        if self.default_font == 0 {
            self.default_font = Self::create_font(&FontRequest::fixed());
        }
        self.default_font
    }

    /// Create a pattern brush from 0x00RRGGBB pixels
    unsafe fn pattern_brush(w: i32, h: i32, pixels: &[u32]) -> HBRUSH {
        let dib = Self::create_dib(w, h, pixels);
        if dib == 0 {
            return 0;
        }
        let brush = CreatePatternBrush(dib);
        DeleteObject(dib);
        brush
    }

    /// Brushes (with the GC function to apply each with) implementing the
    /// GC fill style. Solid -> fg; Tiled -> tile pattern; OpaqueStippled ->
    /// fg/bg pattern; Stippled -> mask-then-paint passes so 0 bits leave the
    /// destination untouched for GXcopy; other functions are applied to the
    /// 1 bits with 0 bits contributing a zero source, which is exact for the
    /// functions accepted by [`stipple_single_pass_exact`] ([`plan_pen_op`]
    /// routes the others through a stipple-masked merge).
    unsafe fn fill_brushes(&self, gc: &BackendGC) -> Vec<(HBRUSH, GCFunction)> {
        let solid = |color: u32| {
            let (r, g, b) = color_to_rgb(color);
            CreateSolidBrush(rgb(r, g, b))
        };
        match gc.fill_style {
            FillStyle::Solid => vec![(solid(gc.foreground), gc.function)],
            FillStyle::Tiled => match gc.tile.and_then(|t| self.read_pixmap(t)) {
                Some((w, h, px)) => vec![(Self::pattern_brush(w, h, &px), gc.function)],
                None => vec![(solid(gc.foreground), gc.function)],
            },
            FillStyle::OpaqueStippled | FillStyle::Stippled => {
                let Some((w, h, bits)) = gc.stipple.and_then(|s| self.read_bitmap_bits(s)) else {
                    return vec![(solid(gc.foreground), gc.function)];
                };
                let fg = gc.foreground & 0x00ff_ffff;
                let bg = gc.background & 0x00ff_ffff;
                if gc.fill_style == FillStyle::OpaqueStippled {
                    let px: Vec<u32> = bits.iter().map(|&b| if b { fg } else { bg }).collect();
                    return vec![(Self::pattern_brush(w, h, &px), gc.function)];
                }
                let paint: Vec<u32> = bits.iter().map(|&b| if b { fg } else { 0 }).collect();
                if gc.function == GCFunction::Copy {
                    let mask: Vec<u32> = bits
                        .iter()
                        .map(|&b| if b { 0 } else { 0x00ff_ffff })
                        .collect();
                    vec![
                        (Self::pattern_brush(w, h, &mask), GCFunction::And),
                        (Self::pattern_brush(w, h, &paint), GCFunction::Or),
                    ]
                } else {
                    vec![(Self::pattern_brush(w, h, &paint), gc.function)]
                }
            }
        }
    }

    /// Fill a shape with the GC fill style: `draw` is called once per brush
    /// pass with the brush selected, no pen, and the pass's raster op set.
    unsafe fn fill_with_brushes(&self, hdc: HDC, gc: &BackendGC, mut draw: impl FnMut()) {
        let old_pen = SelectObject(hdc, GetStockObject(NULL_PEN));
        for (brush, function) in self.fill_brushes(gc) {
            if brush == 0 {
                continue;
            }
            let old_brush = SelectObject(hdc, brush);
            SetROP2(hdc, rop2_for(function));
            draw();
            SelectObject(hdc, old_brush);
            DeleteObject(brush);
        }
        SelectObject(hdc, old_pen);
    }

    /// Build a GDI region from the GC clip (rectangles or clip-mask bitmap),
    /// in drawable coordinates. Returns None when there is no clipping.
    unsafe fn clip_region(&self, gc: &BackendGC) -> Option<HRGN> {
        if let Some(rects) = gc.clip_rectangles_absolute() {
            let rgn = CreateRectRgn(0, 0, 0, 0);
            for r in rects {
                let x = r.x as i32;
                let y = r.y as i32;
                let part = CreateRectRgn(x, y, x + r.width as i32, y + r.height as i32);
                CombineRgn(rgn, rgn, part, RGN_OR);
                DeleteObject(part);
            }
            return Some(rgn);
        }
        let mask = gc.clip_mask?;
        let Some((w, h, bits)) = self.read_bitmap_bits(mask) else {
            log::warn!("Clip mask pixmap {} not found; drawing unclipped", mask);
            return None;
        };
        let ox = gc.clip_x_origin as i32;
        let oy = gc.clip_y_origin as i32;
        let rgn = CreateRectRgn(0, 0, 0, 0);
        for y in 0..h {
            let row = &bits[(y * w) as usize..((y + 1) * w) as usize];
            let mut x = 0;
            while x < w {
                if !row[x as usize] {
                    x += 1;
                    continue;
                }
                let start = x;
                while x < w && row[x as usize] {
                    x += 1;
                }
                let part = CreateRectRgn(ox + start, oy + y, ox + x, oy + y + 1);
                CombineRgn(rgn, rgn, part, RGN_OR);
                DeleteObject(part);
            }
        }
        Some(rgn)
    }

    /// Prepare a DC for a drawing operation with `gc`: save the DC state and
    /// install the clip region, raster op, fill rule and tile/stipple origin.
    /// Returns the SaveDC token to pass to [`Self::end_op`].
    unsafe fn begin_op(&self, hdc: HDC, gc: &BackendGC) -> i32 {
        let saved = SaveDC(hdc);
        if let Some(rgn) = self.clip_region(gc) {
            SelectClipRgn(hdc, rgn);
            DeleteObject(rgn);
        }
        SetROP2(hdc, rop2_for(gc.function));
        SetPolyFillMode(
            hdc,
            if gc.fill_rule == FillRule::Winding {
                WINDING
            } else {
                ALTERNATE
            },
        );
        SetBrushOrgEx(
            hdc,
            gc.ts_x_origin as i32,
            gc.ts_y_origin as i32,
            ptr::null_mut(),
        );
        saved
    }

    /// Restore DC state saved by [`Self::begin_op`]
    unsafe fn end_op(hdc: HDC, saved: i32) {
        RestoreDC(hdc, saved);
    }

    /// Compute the GDI bounding box and radial start/end points for an X11 arc
    fn arc_geometry(arc: &crate::protocol::Arc) -> [i32; 8] {
        let left = arc.x as i32;
        let top = arc.y as i32;
        let right = left + arc.width as i32;
        let bottom = top + arc.height as i32;
        // X11 angles are 1/64 degree, 0 = 3 o'clock, positive = counterclockwise
        let a1 = arc.angle1 as f64;
        let mut a2 = arc.angle1 as f64 + arc.angle2 as f64;
        let mut start = a1;
        if arc.angle2 < 0 {
            // GDI draws counterclockwise: swap endpoints for clockwise arcs
            start = a2;
            a2 = a1;
        }
        let to_rad = |a: f64| a * std::f64::consts::PI / (180.0 * 64.0);
        let cx = (left + right) as f64 / 2.0;
        let cy = (top + bottom) as f64 / 2.0;
        let rx = (right - left) as f64 / 2.0;
        let ry = (bottom - top) as f64 / 2.0;
        let (s, e) = (to_rad(start), to_rad(a2));
        [
            left,
            top,
            right,
            bottom,
            (cx + rx * s.cos()).round() as i32,
            (cy - ry * s.sin()).round() as i32,
            (cx + rx * e.cos()).round() as i32,
            (cy - ry * e.sin()).round() as i32,
        ]
    }

    /// Build an HCURSOR from bitmap cursor bits and colours
    unsafe fn build_bitmap_cursor(
        cursor: &BitmapCursor,
        fg: CursorColor,
        bg: CursorColor,
    ) -> HCURSOR {
        let BitmapCursor {
            width,
            height,
            ref source,
            ref mask,
            x_hot,
            y_hot,
        } = *cursor;
        let fg = 0xff00_0000 | fg.to_rgb24();
        let bg = 0xff00_0000 | bg.to_rgb24();
        let color: Vec<u32> = source
            .iter()
            .zip(mask)
            .map(|(&s, &m)| match (m, s) {
                (false, _) => 0,
                (true, true) => fg,
                (true, false) => bg,
            })
            .collect();
        let hbm_color = Self::create_dib(width, height, &color);

        // Monochrome AND mask: 1 = transparent; rows are WORD aligned, MSB first
        let row_bytes = (width as usize).div_ceil(16) * 2;
        let mut and_bits = vec![0u8; row_bytes * height as usize];
        for y in 0..height as usize {
            for x in 0..width as usize {
                if !mask[y * width as usize + x] {
                    and_bits[y * row_bytes + x / 8] |= 0x80 >> (x % 8);
                }
            }
        }
        let hbm_mask = CreateBitmap(width, height, 1, 1, and_bits.as_ptr() as *const _);

        let info = ICONINFO {
            fIcon: 0,
            xHotspot: x_hot,
            yHotspot: y_hot,
            hbmMask: hbm_mask,
            hbmColor: hbm_color,
        };
        let hcursor = CreateIconIndirect(&info);
        DeleteObject(hbm_mask);
        DeleteObject(hbm_color);
        hcursor
    }

    /// Destroy freed bitmap cursors that no window uses any more
    fn reap_orphan_cursors(&mut self) {
        let windows = &self.windows;
        self.orphan_cursors.retain(|&h| {
            let in_use = windows.values().any(|w| w.cursor == h);
            if !in_use {
                unsafe {
                    DestroyCursor(h);
                }
            }
            in_use
        });
    }

    /// Resize a window's backing store bitmap, keeping its contents (new
    /// areas are white, like a fresh window)
    unsafe fn resize_backing_store(&mut self, window: BackendWindow, width: u16, height: u16) {
        let Some(data) = self.windows.get_mut(&window.0) else {
            return;
        };
        if (data.width, data.height) == (width, height) {
            return;
        }
        let new_bitmap = CreateCompatibleBitmap(data.hdc, width as i32, height as i32);
        if new_bitmap == 0 {
            return;
        }
        let tmp_dc = CreateCompatibleDC(data.hdc);
        if tmp_dc == 0 {
            DeleteObject(new_bitmap);
            return;
        }
        let tmp_old = SelectObject(tmp_dc, new_bitmap);
        let all = RECT {
            left: 0,
            top: 0,
            right: width as i32,
            bottom: height as i32,
        };
        FillRect(tmp_dc, &all, GetStockObject(WHITE_BRUSH) as HBRUSH);
        BitBlt(
            tmp_dc,
            0,
            0,
            (data.width.min(width)) as i32,
            (data.height.min(height)) as i32,
            data.mem_dc,
            0,
            0,
            SRCCOPY,
        );
        SelectObject(tmp_dc, tmp_old);
        DeleteDC(tmp_dc);
        // Swap the new bitmap into the window's memory DC
        SelectObject(data.mem_dc, new_bitmap);
        DeleteObject(data.mem_bitmap);
        data.mem_bitmap = new_bitmap;
        let old = (data.width, data.height);
        data.width = width;
        data.height = height;
        self.paint_grown_area(window.0, old, (width, height));
    }

    /// Point every window using `old` at `new` (after a cursor is rebuilt)
    unsafe fn replace_window_cursor(&mut self, old: HCURSOR, new: HCURSOR) {
        for data in self.windows.values_mut() {
            if data.cursor == old {
                data.cursor = new;
                if data.mouse_inside {
                    SetCursor(new);
                }
            }
        }
    }
}

impl Backend for WindowsBackend {
    fn init(&mut self) -> BackendResult<()> {
        unsafe {
            // Get module handle
            self.hinstance = GetModuleHandleW(ptr::null());
            if self.hinstance == 0 {
                return Err("Failed to get module handle".into());
            }

            // Get actual screen dimensions
            self.screen_width = GetSystemMetrics(SM_CXSCREEN) as u16;
            self.screen_height = GetSystemMetrics(SM_CYSCREEN) as u16;

            // Get physical dimensions in mm (approximate using DPI)
            let hdc = GetDC(0);
            if hdc != 0 {
                let dpi_x = GetDeviceCaps(hdc, LOGPIXELSX as i32);
                let dpi_y = GetDeviceCaps(hdc, LOGPIXELSY as i32);
                // Convert pixels to mm (25.4mm per inch)
                self.screen_width_mm = ((self.screen_width as f32 * 25.4) / dpi_x as f32) as u16;
                self.screen_height_mm = ((self.screen_height as f32 * 25.4) / dpi_y as f32) as u16;
                ReleaseDC(0, hdc);
            }

            // Register window class
            self.register_window_class()?;

            self.initialized = true;
            Ok(())
        }
    }

    fn get_screen_info(&self) -> BackendResult<ScreenInfo> {
        if !self.initialized {
            return Err("Backend not initialized".into());
        }

        Ok(ScreenInfo {
            width: self.screen_width,
            height: self.screen_height,
            width_mm: self.screen_width_mm,
            height_mm: self.screen_height_mm,
            root_visual: VisualID::new(0x21),
            root_depth: 24,
            white_pixel: 0xffffff,
            black_pixel: 0x000000,
        })
    }

    fn get_visuals(&self) -> BackendResult<Vec<VisualInfo>> {
        if !self.initialized {
            return Err("Backend not initialized".into());
        }

        // Return a basic TrueColor visual
        Ok(vec![VisualInfo {
            visual_id: VisualID::new(0x21),
            class: 4, // TrueColor
            bits_per_rgb: 8,
            colormap_entries: 256,
            red_mask: 0xff0000,
            green_mask: 0x00ff00,
            blue_mask: 0x0000ff,
        }])
    }

    fn create_window(&mut self, params: WindowParams) -> BackendResult<BackendWindow> {
        unsafe {
            let class_name = to_wide_string(WINDOW_CLASS_NAME);
            let window_name = to_wide_string("X11 Window");

            // Subwindows are native child windows (outer size includes the
            // X11 border); windows of the root are top-level windows
            let parent = params
                .parent
                .map(|p| p.0)
                .filter(|p| self.windows.contains_key(p));
            let parent_hwnd = parent.map(|p| self.windows[&p].hwnd).unwrap_or(0);
            let bw = params.border_width as i32;
            let border_pixel = params.border_pixel.unwrap_or(0) & 0xff_ffff;
            let (style, ex_style, window_width, window_height) = if parent.is_some() {
                (
                    WS_CHILD | WS_CLIPSIBLINGS | WS_CLIPCHILDREN,
                    0,
                    params.width as i32 + 2 * bw,
                    params.height as i32 + 2 * bw,
                )
            } else {
                // X11 window dimensions are for the client area, but
                // CreateWindowExW uses the total size including the frame
                let style = WS_OVERLAPPEDWINDOW | WS_CLIPCHILDREN;
                let ex_style = WS_EX_APPWINDOW;
                let mut rect = RECT {
                    left: 0,
                    top: 0,
                    right: params.width as i32,
                    bottom: params.height as i32,
                };
                AdjustWindowRectEx(&mut rect, style, 0, ex_style);
                (
                    style,
                    ex_style,
                    rect.right - rect.left,
                    rect.bottom - rect.top,
                )
            };

            // Create the window
            let hwnd = CreateWindowExW(
                ex_style,
                class_name.as_ptr(),
                window_name.as_ptr(),
                style,
                params.x as i32,
                params.y as i32,
                window_width,
                window_height,
                parent_hwnd,
                0,
                self.hinstance,
                ptr::null(),
            );

            if hwnd == 0 {
                return Err("Failed to create window".into());
            }
            if parent.is_some() && bw > 0 {
                // Recompute the client area now that the border is known
                set_border_entry(hwnd, Some((bw, border_pixel)));
                SetWindowPos(
                    hwnd,
                    0,
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED,
                );
            }

            // Get device context for drawing
            let hdc = GetDC(hwnd);
            if hdc == 0 {
                DestroyWindow(hwnd);
                return Err("Failed to get device context".into());
            }

            // Create backing store (off-screen memory DC + bitmap)
            let mem_dc = CreateCompatibleDC(hdc);
            let mem_bitmap = CreateCompatibleBitmap(hdc, params.width as i32, params.height as i32);
            if mem_dc == 0 || mem_bitmap == 0 {
                if mem_dc != 0 {
                    DeleteDC(mem_dc);
                }
                if mem_bitmap != 0 {
                    DeleteObject(mem_bitmap as isize);
                }
                ReleaseDC(hwnd, hdc);
                DestroyWindow(hwnd);
                return Err("Failed to create backing store".into());
            }
            let old_bitmap = SelectObject(mem_dc, mem_bitmap as isize);

            // Fill backing store with the background pixel (white without)
            let bg_rect = RECT {
                left: 0,
                top: 0,
                right: params.width as i32,
                bottom: params.height as i32,
            };
            let (r, g, b) = color_to_rgb(params.background_pixel.unwrap_or(0xff_ffff));
            let bg_brush = CreateSolidBrush(rgb(r, g, b));
            FillRect(mem_dc, &bg_rect, bg_brush);
            DeleteObject(bg_brush);

            // Store mem_dc in GWLP_USERDATA so wnd_proc can access it for WM_PAINT
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, mem_dc as isize);

            let id = self.next_resource_id;
            self.next_resource_id += 1;

            // Load default arrow cursor
            let default_cursor = LoadCursorW(0, IDC_ARROW);

            self.windows.insert(
                id,
                WindowData {
                    hwnd,
                    hdc,
                    mem_dc,
                    mem_bitmap,
                    old_bitmap,
                    width: params.width,
                    height: params.height,
                    mouse_inside: false,
                    cursor: default_cursor,
                    parent,
                    x: params.x as i32,
                    y: params.y as i32,
                    border_width: params.border_width,
                    border_pixel,
                    border_tile: 0,
                    background: params
                        .background_pixel
                        .map_or(WinBackground::None, WinBackground::Pixel),
                    shapes: Default::default(),
                },
            );

            Ok(BackendWindow(id))
        }
    }

    fn destroy_window(&mut self, window: BackendWindow) -> BackendResult<()> {
        unsafe {
            if let Some(data) = self.windows.remove(&window.0) {
                // Clean up backing store
                SelectObject(data.mem_dc, data.old_bitmap);
                DeleteObject(data.mem_bitmap);
                DeleteDC(data.mem_dc);
                // Clear GWLP_USERDATA before destroying
                SetWindowLongPtrW(data.hwnd, GWLP_USERDATA, 0);
                set_border_entry(data.hwnd, None);
                set_border_tile_entry(data.hwnd, 0);
                set_input_shape_entry(data.hwnd, &Default::default(), false);
                if data.border_tile != 0 {
                    DeleteObject(data.border_tile);
                }
                if let WinBackground::Tile(tile) = data.background {
                    DeleteObject(tile);
                }
                ReleaseDC(data.hwnd, data.hdc);
                DestroyWindow(data.hwnd);
            }
            self.reap_orphan_cursors();
            Ok(())
        }
    }

    fn map_window(&mut self, window: BackendWindow) -> BackendResult<()> {
        unsafe {
            let hwnd = self.get_hwnd(window)?;
            ShowWindow(hwnd, SW_SHOW);
            UpdateWindow(hwnd);
            // Generate MapNotify event
            self.event_queue.push(BackendEvent::MapNotify { window });
            Ok(())
        }
    }

    fn unmap_window(&mut self, window: BackendWindow) -> BackendResult<()> {
        unsafe {
            let hwnd = self.get_hwnd(window)?;
            ShowWindow(hwnd, SW_HIDE);
            // Generate UnmapNotify event
            self.event_queue.push(BackendEvent::UnmapNotify { window });
            Ok(())
        }
    }

    fn configure_window(
        &mut self,
        window: BackendWindow,
        config: WindowConfig,
    ) -> BackendResult<()> {
        unsafe {
            let hwnd = self.get_hwnd(window)?;
            let data = self.get_window_data(window)?;
            let is_child = data.parent.is_some();
            let new_client_width = config.width.filter(|&w| w > 0).unwrap_or(data.width);
            let new_client_height = config.height.filter(|&h| h > 0).unwrap_or(data.height);
            let bw = config.border_width.unwrap_or(data.border_width) as i32;

            let (x, y, width, height) = if is_child {
                // Child windows: X11 coordinates are parent-relative and the
                // window rectangle includes the border
                let x = config.x.map_or(data.x, |v| v as i32);
                let y = config.y.map_or(data.y, |v| v as i32);
                set_border_entry(hwnd, Some((bw, data.border_pixel)));
                (
                    x,
                    y,
                    new_client_width as i32 + 2 * bw,
                    new_client_height as i32 + 2 * bw,
                )
            } else {
                let mut window_rect: RECT = mem::zeroed();
                GetWindowRect(hwnd, &mut window_rect);
                let x = config.x.map_or(window_rect.left, |v| v as i32);
                let y = config.y.map_or(window_rect.top, |v| v as i32);
                // Adjust for the window frame to get the total window size
                let style = GetWindowLongW(hwnd, GWL_STYLE) as u32;
                let ex_style = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
                let mut adjust_rect = RECT {
                    left: 0,
                    top: 0,
                    right: new_client_width as i32,
                    bottom: new_client_height as i32,
                };
                AdjustWindowRectEx(&mut adjust_rect, style, 0, ex_style);
                (
                    x,
                    y,
                    adjust_rect.right - adjust_rect.left,
                    adjust_rect.bottom - adjust_rect.top,
                )
            };

            let flags = SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED;
            SetWindowPos(hwnd, 0, x, y, width, height, flags);

            self.resize_backing_store(window, new_client_width, new_client_height);
            if let Some(data) = self.windows.get_mut(&window.0) {
                if config.x.is_some() || is_child {
                    data.x = x;
                }
                if config.y.is_some() || is_child {
                    data.y = y;
                }
                data.border_width = bw as u16;
            }
            // The region of a clip-shaped child depends on its size
            if self
                .windows
                .get(&window.0)
                .is_some_and(|d| d.shapes.clip.is_some())
            {
                self.apply_window_region(window)?;
            }

            Ok(())
        }
    }

    fn raise_window(&mut self, window: BackendWindow) -> BackendResult<()> {
        unsafe {
            let hwnd = self.get_hwnd(window)?;
            SetWindowPos(hwnd, HWND_TOP, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE);
            Ok(())
        }
    }

    fn lower_window(&mut self, window: BackendWindow) -> BackendResult<()> {
        unsafe {
            let hwnd = self.get_hwnd(window)?;
            SetWindowPos(hwnd, HWND_BOTTOM, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE);
            Ok(())
        }
    }

    fn set_window_title(&mut self, window: BackendWindow, title: &str) -> BackendResult<()> {
        unsafe {
            let hwnd = self.get_hwnd(window)?;
            let title_wide = to_wide_string(title);
            SetWindowTextW(hwnd, title_wide.as_ptr());
            Ok(())
        }
    }

    fn clear_area(
        &mut self,
        window: BackendWindow,
        x: i16,
        y: i16,
        width: u16,
        height: u16,
    ) -> BackendResult<()> {
        unsafe {
            let data = self.get_window_data(window)?;
            let w = if width == 0 {
                data.width as i32 - x as i32
            } else {
                width as i32
            };
            let h = if height == 0 {
                data.height as i32 - y as i32
            } else {
                height as i32
            };
            self.paint_background(window.0, x as i32, y as i32, w, h);
            Ok(())
        }
    }

    fn draw_rectangle(
        &mut self,
        drawable: BackendDrawable,
        gc: &BackendGC,
        x: i16,
        y: i16,
        width: u16,
        height: u16,
    ) -> BackendResult<()> {
        unsafe {
            self.run_gc_op(drawable, gc, false, None, |_, hdc, gc| {
                // X11 rectangle outlines cover width+1 x height+1 pixels
                Self::stroke_with_pens(hdc, gc, || {
                    Rectangle(
                        hdc,
                        x as i32,
                        y as i32,
                        x as i32 + width as i32 + 1,
                        y as i32 + height as i32 + 1,
                    );
                });
            })
        }
    }

    fn fill_rectangle(
        &mut self,
        drawable: BackendDrawable,
        gc: &BackendGC,
        x: i16,
        y: i16,
        width: u16,
        height: u16,
    ) -> BackendResult<()> {
        self.fill_rectangles(
            drawable,
            gc,
            &[crate::protocol::Rectangle {
                x,
                y,
                width,
                height,
            }],
        )
    }

    fn fill_rectangles(
        &mut self,
        drawable: BackendDrawable,
        gc: &BackendGC,
        rectangles: &[crate::protocol::Rectangle],
    ) -> BackendResult<()> {
        let bbox = bounding_box(rectangles.iter().map(|r| {
            (
                r.x as i32,
                r.y as i32,
                r.x as i32 + r.width as i32,
                r.y as i32 + r.height as i32,
            )
        }));
        if bbox.is_none() {
            return Ok(());
        }
        unsafe {
            self.run_gc_op(drawable, gc, true, bbox, |this, hdc, gc| {
                // PatBlt honours the raster op (FillRect always copies)
                for (brush, function) in this.fill_brushes(gc) {
                    if brush == 0 {
                        continue;
                    }
                    let old_brush = SelectObject(hdc, brush);
                    let rop = pat_rop_for(function);
                    for r in rectangles {
                        PatBlt(
                            hdc,
                            r.x as i32,
                            r.y as i32,
                            r.width as i32,
                            r.height as i32,
                            rop,
                        );
                    }
                    SelectObject(hdc, old_brush);
                    DeleteObject(brush);
                }
            })
        }
    }

    fn draw_line(
        &mut self,
        drawable: BackendDrawable,
        gc: &BackendGC,
        x1: i16,
        y1: i16,
        x2: i16,
        y2: i16,
    ) -> BackendResult<()> {
        self.draw_segments(drawable, gc, &[(x1, y1, x2, y2)])
    }

    fn draw_lines(
        &mut self,
        drawable: BackendDrawable,
        gc: &BackendGC,
        points: &[Point],
    ) -> BackendResult<()> {
        if points.len() < 2 {
            return Ok(());
        }
        let win_points: Vec<POINT> = points
            .iter()
            .map(|p| POINT {
                x: p.x as i32,
                y: p.y as i32,
            })
            .collect();
        unsafe {
            self.run_gc_op(drawable, gc, false, None, |_, hdc, gc| {
                // Polyline keeps joins and continues the dash pattern across vertices
                Self::stroke_with_pens(hdc, gc, || {
                    Polyline(hdc, win_points.as_ptr(), win_points.len() as i32);
                });
            })
        }
    }

    fn draw_segments(
        &mut self,
        drawable: BackendDrawable,
        gc: &BackendGC,
        segments: &[(i16, i16, i16, i16)],
    ) -> BackendResult<()> {
        unsafe {
            self.run_gc_op(drawable, gc, false, None, |_, hdc, gc| {
                Self::stroke_with_pens(hdc, gc, || {
                    for &(x1, y1, x2, y2) in segments {
                        MoveToEx(hdc, x1 as i32, y1 as i32, ptr::null_mut());
                        LineTo(hdc, x2 as i32, y2 as i32);
                    }
                });
            })
        }
    }

    fn draw_points(
        &mut self,
        drawable: BackendDrawable,
        gc: &BackendGC,
        points: &[Point],
    ) -> BackendResult<()> {
        let bbox = bounding_box(
            points
                .iter()
                .map(|p| (p.x as i32, p.y as i32, p.x as i32 + 1, p.y as i32 + 1)),
        );
        if bbox.is_none() {
            return Ok(());
        }
        unsafe {
            self.run_gc_op(drawable, gc, false, bbox, |_, hdc, gc| {
                let (r, g, b) = color_to_rgb(gc.foreground);
                let color = rgb(r, g, b);
                if gc.function == GCFunction::Copy {
                    // SetPixel honours the clip region
                    for point in points {
                        SetPixel(hdc, point.x as i32, point.y as i32, color);
                    }
                } else {
                    // Raster ops need PatBlt with a solid brush
                    let brush = CreateSolidBrush(color);
                    let old_brush = SelectObject(hdc, brush);
                    let rop = pat_rop_for(gc.function);
                    for point in points {
                        PatBlt(hdc, point.x as i32, point.y as i32, 1, 1, rop);
                    }
                    SelectObject(hdc, old_brush);
                    DeleteObject(brush);
                }
            })
        }
    }

    /// Text is drawn with X11 ImageText semantics (the trait does not
    /// distinguish PolyText): the box from the baseline origin up by the font
    /// ascent, down by its descent and as wide as the text is filled with the
    /// GC background, then the glyphs are drawn in the foreground with the
    /// GC font. Both go through the GC function, plane mask and clip.
    fn draw_text(
        &mut self,
        drawable: BackendDrawable,
        gc: &BackendGC,
        x: i16,
        y: i16,
        text: &str,
    ) -> BackendResult<()> {
        unsafe {
            let hdc = self.get_dc(drawable)?;
            let text_wide: Vec<u16> = text.encode_utf16().collect();
            if text_wide.is_empty()
                || gc.function == GCFunction::NoOp
                || gc.plane_mask & PIXEL_PLANES == 0
            {
                return Ok(());
            }
            let font = self.text_font(gc);
            let runs = self.text_runs(hdc, font, &text_wide);
            let (x, y) = (x as i32, y as i32);

            // Background box from the font metrics and the text extent
            let old_font = if font != 0 {
                SelectObject(hdc, font)
            } else {
                0
            };
            let mut tm: TEXTMETRICW = mem::zeroed();
            let have_tm = GetTextMetricsW(hdc, &mut tm) != 0;
            if old_font != 0 {
                SelectObject(hdc, old_font);
            }
            let bg_box = match Self::runs_extent(hdc, &runs) {
                Some(size) if have_tm => (x, y - tm.tmAscent, size.cx, tm.tmAscent + tm.tmDescent),
                _ => (x, y, 0, 0),
            };

            if gc.function != GCFunction::Copy || gc.plane_mask & PIXEL_PLANES != PIXEL_PLANES {
                // TextOut and FillRect ignore raster ops: composite instead
                let (_, _, bw, bh) = bg_box;
                if bw > 0 && bh > 0 {
                    let bg = vec![gc.background & PIXEL_PLANES; (bw * bh) as usize];
                    self.composite(hdc, gc, bg_box, &bg, None);
                }
                self.draw_text_composite(hdc, gc, (x, y), &runs);
                return Ok(());
            }

            let saved = self.begin_op(hdc, gc);
            let (bx, by, bw, bh) = bg_box;
            if bw > 0 && bh > 0 {
                let (r, g, b) = color_to_rgb(gc.background);
                let brush = CreateSolidBrush(rgb(r, g, b));
                let rect = RECT {
                    left: bx,
                    top: by,
                    right: bx + bw,
                    bottom: by + bh,
                };
                FillRect(hdc, &rect, brush);
                DeleteObject(brush);
            }
            SetTextAlign(hdc, TA_BASELINE | TA_LEFT | TA_NOUPDATECP);
            let (r, g, b) = color_to_rgb(gc.foreground);
            SetTextColor(hdc, rgb(r, g, b));
            SetBkMode(hdc, TRANSPARENT as i32);
            Self::draw_runs(hdc, x, y, &runs);
            // RestoreDC also restores the font and text alignment
            Self::end_op(hdc, saved);
            Ok(())
        }
    }

    /// PolyText: only the glyphs, in the GC fill (foreground, tile or
    /// stipple) through the GC function, plane mask and clip
    fn draw_poly_text(
        &mut self,
        drawable: BackendDrawable,
        gc: &BackendGC,
        x: i16,
        y: i16,
        text: &str,
    ) -> BackendResult<()> {
        unsafe {
            let hdc = self.get_dc(drawable)?;
            let text_wide: Vec<u16> = text.encode_utf16().collect();
            if text_wide.is_empty()
                || gc.function == GCFunction::NoOp
                || gc.plane_mask & PIXEL_PLANES == 0
            {
                return Ok(());
            }
            let font = self.text_font(gc);
            let runs = self.text_runs(hdc, font, &text_wide);
            let (x, y) = (x as i32, y as i32);
            if gc.function != GCFunction::Copy
                || gc.plane_mask & PIXEL_PLANES != PIXEL_PLANES
                || gc.fill_style != FillStyle::Solid
            {
                self.draw_text_composite(hdc, gc, (x, y), &runs);
                return Ok(());
            }
            let saved = self.begin_op(hdc, gc);
            SetTextAlign(hdc, TA_BASELINE | TA_LEFT | TA_NOUPDATECP);
            let (r, g, b) = color_to_rgb(gc.foreground);
            SetTextColor(hdc, rgb(r, g, b));
            SetBkMode(hdc, TRANSPARENT as i32);
            Self::draw_runs(hdc, x, y, &runs);
            Self::end_op(hdc, saved);
            Ok(())
        }
    }

    fn draw_arcs(
        &mut self,
        drawable: BackendDrawable,
        gc: &BackendGC,
        arcs: &[crate::protocol::Arc],
    ) -> BackendResult<()> {
        unsafe {
            self.run_gc_op(drawable, gc, false, None, |_, hdc, gc| {
                Self::stroke_with_pens(hdc, gc, || {
                    for arc in arcs {
                        let [l, t, r, b, sx, sy, ex, ey] = Self::arc_geometry(arc);
                        windows_sys::Win32::Graphics::Gdi::Arc(hdc, l, t, r, b, sx, sy, ex, ey);
                    }
                });
            })
        }
    }

    fn fill_arcs(
        &mut self,
        drawable: BackendDrawable,
        gc: &BackendGC,
        arcs: &[crate::protocol::Arc],
    ) -> BackendResult<()> {
        let bbox = bounding_box(arcs.iter().map(|a| {
            (
                a.x as i32,
                a.y as i32,
                a.x as i32 + a.width as i32 + 1,
                a.y as i32 + a.height as i32 + 1,
            )
        }));
        if bbox.is_none() {
            return Ok(());
        }
        unsafe {
            self.run_gc_op(drawable, gc, true, bbox, |this, hdc, gc| {
                this.fill_with_brushes(hdc, gc, || {
                    for arc in arcs {
                        let [l, t, r, b, sx, sy, ex, ey] = Self::arc_geometry(arc);
                        // NULL_PEN excludes the right/bottom edge: extend by one
                        if gc.arc_mode == ArcMode::Chord {
                            Chord(hdc, l, t, r + 1, b + 1, sx, sy, ex, ey);
                        } else {
                            Pie(hdc, l, t, r + 1, b + 1, sx, sy, ex, ey);
                        }
                    }
                });
            })
        }
    }

    fn fill_polygon(
        &mut self,
        drawable: BackendDrawable,
        gc: &BackendGC,
        points: &[crate::protocol::Point],
    ) -> BackendResult<()> {
        // Convert points to Windows POINT structure
        let win_points: Vec<POINT> = points
            .iter()
            .map(|p| POINT {
                x: p.x as i32,
                y: p.y as i32,
            })
            .collect();
        let bbox = bounding_box(win_points.iter().map(|p| (p.x, p.y, p.x + 1, p.y + 1)));
        if bbox.is_none() {
            return Ok(());
        }
        unsafe {
            self.run_gc_op(drawable, gc, true, bbox, |this, hdc, gc| {
                this.fill_with_brushes(hdc, gc, || {
                    Polygon(hdc, win_points.as_ptr(), win_points.len() as i32);
                });
            })
        }
    }

    fn copy_area(
        &mut self,
        src: BackendDrawable,
        dst: BackendDrawable,
        gc: &BackendGC,
        src_x: i16,
        src_y: i16,
        width: u16,
        height: u16,
        dst_x: i16,
        dst_y: i16,
    ) -> BackendResult<()> {
        unsafe {
            let src_hdc = self.get_dc(src)?;
            let dst_hdc = self.get_dc(dst)?;
            let plane_mask = gc.plane_mask & PIXEL_PLANES;
            if plane_mask == 0 || gc.function == GCFunction::NoOp {
                return Ok(());
            }
            let (Some(src_size), Some(dst_size)) =
                (Self::dc_bitmap_size(src_hdc), Self::dc_bitmap_size(dst_hdc))
            else {
                return Err("CopyArea: drawable has no bitmap".into());
            };
            // Only copy what exists in the source, so raster ops such as
            // GXxor never combine undefined pixels into the destination
            let Some((sx, sy, dx, dy, w, h)) = clip_copy_area(
                src_x as i32,
                src_y as i32,
                width as i32,
                height as i32,
                dst_x as i32,
                dst_y as i32,
                src_size,
                dst_size,
            ) else {
                return Ok(());
            };
            let rop = blt_rop_for(gc.function);
            let blit = || {
                let saved = self.begin_op(dst_hdc, gc);
                BitBlt(dst_hdc, dx, dy, w, h, src_hdc, sx, sy, rop);
                Self::end_op(dst_hdc, saved);
            };
            if plane_mask == PIXEL_PLANES {
                blit();
            } else {
                // Partial plane mask: blit, then keep only the masked planes.
                // The snapshot is taken first so overlapping copies within
                // one drawable read the original source.
                Self::with_pixel_merge(dst_hdc, (dx, dy, w, h), plane_mask, |_, _| true, blit)?;
            }
            Ok(())
        }
    }

    fn create_pixmap(&mut self, width: u16, height: u16, _depth: u8) -> BackendResult<usize> {
        unsafe {
            // Create a memory DC compatible with the screen
            let screen_dc = GetDC(0);
            let mem_dc = CreateCompatibleDC(screen_dc);
            let bitmap = CreateCompatibleBitmap(screen_dc, width as i32, height as i32);
            ReleaseDC(0, screen_dc);

            if mem_dc == 0 || bitmap == 0 {
                if mem_dc != 0 {
                    DeleteDC(mem_dc);
                }
                return Err("Failed to create pixmap".into());
            }

            // Select bitmap into DC
            SelectObject(mem_dc, bitmap as isize);

            let id = self.next_resource_id;
            self.next_resource_id += 1;
            self.pixmaps.insert(id, (mem_dc, bitmap));

            Ok(id)
        }
    }

    fn free_pixmap(&mut self, pixmap: usize) -> BackendResult<()> {
        unsafe {
            if let Some((hdc, hbitmap)) = self.pixmaps.remove(&pixmap) {
                DeleteObject(hbitmap);
                DeleteDC(hdc);
            }
            Ok(())
        }
    }

    fn put_image(
        &mut self,
        drawable: BackendDrawable,
        gc: &BackendGC,
        width: u16,
        height: u16,
        dst_x: i16,
        dst_y: i16,
        depth: u8,
        format: u8,
        data: &[u8],
    ) -> BackendResult<()> {
        unsafe {
            let hdc = self.get_dc(drawable)?;

            let plane_mask = gc.plane_mask & PIXEL_PLANES;
            if plane_mask == 0 || gc.function == GCFunction::NoOp || width == 0 || height == 0 {
                return Ok(());
            }

            // Decode every format (XYBitmap with GC fg/bg, XYPixmap, ZPixmap
            // at the announced 32 bpp for depth 24) to 0x00RRGGBB pixels,
            // which in memory are exactly a top-down 32bpp BI_RGB DIB (BGRX)
            let pixels: Vec<u32> = super::ximage::decode_image(
                width,
                height,
                depth,
                format,
                data,
                gc.foreground,
                gc.background,
            )
            .ok_or_else(|| {
                format!(
                    "Unsupported or truncated image (format {}, depth {}, {} bytes)",
                    format,
                    depth,
                    data.len()
                )
            })?
            .into_iter()
            .map(|p| p & PIXEL_PLANES)
            .collect();
            let (w, h) = (width as i32, height as i32);

            if gc.function == GCFunction::Copy && plane_mask == PIXEL_PLANES {
                let mut bmi: BITMAPINFO = mem::zeroed();
                bmi.bmiHeader.biSize = mem::size_of::<BITMAPINFOHEADER>() as u32;
                bmi.bmiHeader.biWidth = w;
                bmi.bmiHeader.biHeight = -h; // Negative for top-down bitmap
                bmi.bmiHeader.biPlanes = 1;
                bmi.bmiHeader.biBitCount = 32;
                bmi.bmiHeader.biCompression = BI_RGB;
                // Clip region applies to SetDIBitsToDevice
                let saved = self.begin_op(hdc, gc);
                SetDIBitsToDevice(
                    hdc,
                    dst_x as i32,
                    dst_y as i32,
                    width as u32,
                    height as u32,
                    0,
                    0,
                    0,
                    height as u32,
                    pixels.as_ptr() as *const _,
                    &bmi as *const _,
                    DIB_RGB_COLORS,
                );
                Self::end_op(hdc, saved);
                return Ok(());
            }

            // SetDIBitsToDevice ignores raster ops: composite the pixels
            self.composite(hdc, gc, (dst_x as i32, dst_y as i32, w, h), &pixels, None);
            Ok(())
        }
    }

    fn get_image(
        &mut self,
        drawable: BackendDrawable,
        x: i16,
        y: i16,
        width: u16,
        height: u16,
        _plane_mask: u32,
        format: u8,
    ) -> BackendResult<(u8, u32, Vec<u8>)> {
        unsafe {
            let hdc = self.get_dc(drawable)?;
            let depth = 24u8;
            let visual = 0x21u32; // TrueColor visual

            match format {
                2 => {
                    // ZPixmap format - return 32bpp RGBA data
                    let mut bmi = BITMAPINFO {
                        bmiHeader: BITMAPINFOHEADER {
                            biSize: mem::size_of::<BITMAPINFOHEADER>() as u32,
                            biWidth: width as i32,
                            biHeight: -(height as i32), // Negative for top-down
                            biPlanes: 1,
                            biBitCount: 32, // Always return 32bpp
                            biCompression: BI_RGB,
                            biSizeImage: 0,
                            biXPelsPerMeter: 0,
                            biYPelsPerMeter: 0,
                            biClrUsed: 0,
                            biClrImportant: 0,
                        },
                        bmiColors: [RGBQUAD {
                            rgbBlue: 0,
                            rgbGreen: 0,
                            rgbRed: 0,
                            rgbReserved: 0,
                        }],
                    };

                    // Allocate buffer for pixel data (4 bytes per pixel for 32bpp)
                    let buffer_size = (width as usize) * (height as usize) * 4;
                    let mut buffer = vec![0u8; buffer_size];

                    // Create a compatible bitmap to read from
                    let hbitmap = CreateCompatibleBitmap(hdc, width as i32, height as i32);
                    let mem_dc = CreateCompatibleDC(hdc);
                    let old_bitmap = SelectObject(mem_dc, hbitmap);

                    // Copy the area from source DC to memory DC
                    BitBlt(
                        mem_dc,
                        0,
                        0,
                        width as i32,
                        height as i32,
                        hdc,
                        x as i32,
                        y as i32,
                        SRCCOPY,
                    );

                    // Read the pixels from the bitmap
                    let result = GetDIBits(
                        mem_dc,
                        hbitmap,
                        0,
                        height as u32,
                        buffer.as_mut_ptr() as *mut _,
                        &mut bmi as *mut _,
                        DIB_RGB_COLORS,
                    );

                    // Cleanup
                    SelectObject(mem_dc, old_bitmap);
                    DeleteObject(hbitmap);
                    DeleteDC(mem_dc);

                    if result == 0 {
                        return Err("GetDIBits failed".into());
                    }

                    Ok((depth, visual, buffer))
                }
                0 | 1 => {
                    // Bitmap or XYPixmap formats
                    Err(format!("Image format {} not yet implemented", format).into())
                }
                _ => Err(format!("Unknown image format: {}", format).into()),
            }
        }
    }

    fn poll_events(&mut self) -> BackendResult<Vec<BackendEvent>> {
        unsafe {
            let mut msg: MSG = mem::zeroed();

            // Process all available messages without blocking
            while PeekMessageW(&mut msg, 0, 0, 0, PM_REMOVE) != 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);

                // Convert Windows messages to Backend events
                match msg.message {
                    WM_PAINT => {
                        // Find which window this is for
                        if let Some((id, _)) =
                            self.windows.iter().find(|(_, data)| data.hwnd == msg.hwnd)
                        {
                            self.event_queue.push(BackendEvent::Expose {
                                window: BackendWindow(*id),
                                x: 0,
                                y: 0,
                                width: 0,
                                height: 0,
                            });
                        }
                    }
                    WM_SIZE => {
                        if let Some((id, data)) = self
                            .windows
                            .iter_mut()
                            .find(|(_, data)| data.hwnd == msg.hwnd)
                        {
                            let width = (msg.lParam & 0xffff) as u16;
                            let height = ((msg.lParam >> 16) & 0xffff) as u16;

                            if width > 0 && height > 0 {
                                // Resize backing store
                                let new_bitmap =
                                    CreateCompatibleBitmap(data.hdc, width as i32, height as i32);
                                if new_bitmap != 0 {
                                    let new_dc = CreateCompatibleDC(data.hdc);
                                    if new_dc != 0 {
                                        let new_old = SelectObject(new_dc, new_bitmap as isize);
                                        // Fill with white then copy old content
                                        let bg_rect = RECT {
                                            left: 0,
                                            top: 0,
                                            right: width as i32,
                                            bottom: height as i32,
                                        };
                                        FillRect(
                                            new_dc,
                                            &bg_rect,
                                            GetStockObject(WHITE_BRUSH) as HBRUSH,
                                        );
                                        BitBlt(
                                            new_dc,
                                            0,
                                            0,
                                            data.width as i32,
                                            data.height as i32,
                                            data.mem_dc,
                                            0,
                                            0,
                                            SRCCOPY,
                                        );
                                        // Clean up old backing store
                                        SelectObject(data.mem_dc, data.old_bitmap);
                                        DeleteObject(data.mem_bitmap);
                                        DeleteDC(data.mem_dc);
                                        // Update to new backing store
                                        data.mem_dc = new_dc;
                                        data.mem_bitmap = new_bitmap;
                                        data.old_bitmap = new_old;
                                        // Update GWLP_USERDATA
                                        SetWindowLongPtrW(
                                            data.hwnd,
                                            GWLP_USERDATA,
                                            new_dc as isize,
                                        );
                                    } else {
                                        DeleteObject(new_bitmap as isize);
                                    }
                                }
                            }

                            let old = (data.width, data.height);
                            data.width = width;
                            data.height = height;
                            let id = *id;
                            self.paint_grown_area(id, old, (width, height));

                            self.event_queue.push(BackendEvent::Configure {
                                window: BackendWindow(id),
                                x: 0,
                                y: 0,
                                width,
                                height,
                            });
                        }
                    }
                    WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN => {
                        if let Some((id, _)) =
                            self.windows.iter().find(|(_, data)| data.hwnd == msg.hwnd)
                        {
                            let button = match msg.message {
                                WM_LBUTTONDOWN => 1,
                                WM_RBUTTONDOWN => 3,
                                WM_MBUTTONDOWN => 2,
                                _ => 1,
                            };
                            let x = (msg.lParam & 0xffff) as i16;
                            let y = ((msg.lParam >> 16) & 0xffff) as i16;

                            self.event_queue.push(BackendEvent::ButtonPress {
                                window: BackendWindow(*id),
                                button,
                                state: 0,
                                time: msg.time,
                                x,
                                y,
                            });
                        }
                    }
                    WM_LBUTTONUP | WM_RBUTTONUP | WM_MBUTTONUP => {
                        if let Some((id, _)) =
                            self.windows.iter().find(|(_, data)| data.hwnd == msg.hwnd)
                        {
                            let button = match msg.message {
                                WM_LBUTTONUP => 1,
                                WM_RBUTTONUP => 3,
                                WM_MBUTTONUP => 2,
                                _ => 1,
                            };
                            let x = (msg.lParam & 0xffff) as i16;
                            let y = ((msg.lParam >> 16) & 0xffff) as i16;

                            self.event_queue.push(BackendEvent::ButtonRelease {
                                window: BackendWindow(*id),
                                button,
                                state: 0,
                                time: msg.time,
                                x,
                                y,
                            });
                        }
                    }
                    WM_MOUSEMOVE => {
                        if let Some((id, data)) = self
                            .windows
                            .iter_mut()
                            .find(|(_, data)| data.hwnd == msg.hwnd)
                        {
                            let x = (msg.lParam & 0xffff) as i16;
                            let y = ((msg.lParam >> 16) & 0xffff) as i16;
                            let window = BackendWindow(*id);

                            // Check if mouse just entered
                            if !data.mouse_inside {
                                data.mouse_inside = true;

                                // Track mouse leave events
                                let mut tme: TRACKMOUSEEVENT = mem::zeroed();
                                tme.cbSize = mem::size_of::<TRACKMOUSEEVENT>() as u32;
                                tme.dwFlags = TME_LEAVE;
                                tme.hwndTrack = msg.hwnd;
                                TrackMouseEvent(&mut tme);

                                self.event_queue.push(BackendEvent::EnterNotify {
                                    window,
                                    x,
                                    y,
                                    time: msg.time,
                                });
                            }

                            self.event_queue.push(BackendEvent::MotionNotify {
                                window,
                                state: 0,
                                time: msg.time,
                                x,
                                y,
                            });
                        }
                    }
                    WM_MOUSELEAVE => {
                        if let Some((id, data)) = self
                            .windows
                            .iter_mut()
                            .find(|(_, data)| data.hwnd == msg.hwnd)
                        {
                            if data.mouse_inside {
                                data.mouse_inside = false;
                                self.event_queue.push(BackendEvent::LeaveNotify {
                                    window: BackendWindow(*id),
                                    x: 0,
                                    y: 0,
                                    time: msg.time,
                                });
                            }
                        }
                    }
                    WM_SETCURSOR => {
                        // Set the window's cursor when mouse is in client area
                        if (msg.lParam & 0xffff) as u32 == HTCLIENT {
                            if let Some((_, data)) =
                                self.windows.iter().find(|(_, data)| data.hwnd == msg.hwnd)
                            {
                                SetCursor(data.cursor);
                            }
                        }
                    }
                    WM_KEYDOWN => {
                        if let Some((id, _)) =
                            self.windows.iter().find(|(_, data)| data.hwnd == msg.hwnd)
                        {
                            self.event_queue.push(BackendEvent::KeyPress {
                                window: BackendWindow(*id),
                                keycode: super::keymap::windows_keycode(msg.wParam, msg.lParam),
                                state: 0,
                                time: msg.time,
                                x: 0,
                                y: 0,
                            });
                        }
                    }
                    WM_KEYUP => {
                        if let Some((id, _)) =
                            self.windows.iter().find(|(_, data)| data.hwnd == msg.hwnd)
                        {
                            self.event_queue.push(BackendEvent::KeyRelease {
                                window: BackendWindow(*id),
                                keycode: super::keymap::windows_keycode(msg.wParam, msg.lParam),
                                state: 0,
                                time: msg.time,
                                x: 0,
                                y: 0,
                            });
                        }
                    }
                    WM_SETFOCUS => {
                        if let Some((id, _)) =
                            self.windows.iter().find(|(_, data)| data.hwnd == msg.hwnd)
                        {
                            self.event_queue.push(BackendEvent::FocusIn {
                                window: BackendWindow(*id),
                            });
                        }
                    }
                    WM_KILLFOCUS => {
                        if let Some((id, _)) =
                            self.windows.iter().find(|(_, data)| data.hwnd == msg.hwnd)
                        {
                            self.event_queue.push(BackendEvent::FocusOut {
                                window: BackendWindow(*id),
                            });
                        }
                    }
                    _ => {}
                }
            }

            if clipboard::take_clipboard_changed() {
                self.event_queue.push(BackendEvent::ClipboardChanged {
                    selection: ClipboardSelection::Clipboard,
                });
            }
            if clipboard::take_render_request() {
                self.event_queue.push(BackendEvent::ClipboardRequest {
                    selection: ClipboardSelection::Clipboard,
                });
            }

            // Return accumulated events
            Ok(std::mem::take(&mut self.event_queue))
        }
    }

    fn create_standard_cursor(
        &mut self,
        cursor_shape: StandardCursor,
    ) -> BackendResult<BackendCursor> {
        unsafe {
            let idc = Self::standard_cursor_to_idc(cursor_shape);
            let hcursor = LoadCursorW(0, idc);
            if hcursor == 0 {
                return Err("Failed to load cursor".into());
            }

            let id = self.next_resource_id;
            self.next_resource_id += 1;
            self.cursors.insert(id, hcursor);
            Ok(BackendCursor(id))
        }
    }

    fn create_pixmap_cursor(
        &mut self,
        source: usize,
        mask: Option<usize>,
        foreground: CursorColor,
        background: CursorColor,
        x_hot: u16,
        y_hot: u16,
    ) -> BackendResult<BackendCursor> {
        unsafe {
            let (width, height, source_bits) = self
                .read_bitmap_bits(source)
                .ok_or("CreateCursor: source pixmap not found")?;
            let mask_bits = match mask {
                Some(m) => {
                    let (mw, mh, bits) = self
                        .read_bitmap_bits(m)
                        .ok_or("CreateCursor: mask pixmap not found")?;
                    if (mw, mh) != (width, height) {
                        return Err("CreateCursor: source and mask sizes differ".into());
                    }
                    bits
                }
                None => vec![true; source_bits.len()],
            };
            let cursor = BitmapCursor {
                width,
                height,
                source: source_bits,
                mask: mask_bits,
                x_hot: x_hot as u32,
                y_hot: y_hot as u32,
            };
            let hcursor = Self::build_bitmap_cursor(&cursor, foreground, background);
            if hcursor == 0 {
                return Err("CreateIconIndirect failed".into());
            }

            let id = self.next_resource_id;
            self.next_resource_id += 1;
            self.cursors.insert(id, hcursor);
            self.bitmap_cursors.insert(id, cursor);
            Ok(BackendCursor(id))
        }
    }

    fn recolor_cursor(
        &mut self,
        cursor: BackendCursor,
        foreground: CursorColor,
        background: CursorColor,
    ) -> BackendResult<()> {
        // System (glyph) cursors have fixed colours; only bitmap cursors can
        // be recoloured
        let Some(bc) = self.bitmap_cursors.get(&cursor.0) else {
            return Ok(());
        };
        unsafe {
            let new = Self::build_bitmap_cursor(bc, foreground, background);
            if new == 0 {
                return Err("CreateIconIndirect failed".into());
            }
            if let Some(old) = self.cursors.insert(cursor.0, new) {
                self.replace_window_cursor(old, new);
                DestroyCursor(old);
            }
        }
        Ok(())
    }

    fn free_cursor(&mut self, cursor: BackendCursor) -> BackendResult<()> {
        // System cursors don't need to be freed, just remove from our map
        let hcursor = self.cursors.remove(&cursor.0);
        if self.bitmap_cursors.remove(&cursor.0).is_some() {
            if let Some(h) = hcursor {
                // X11 lets a cursor be freed while windows still use it; keep
                // the HCURSOR alive until the last such window drops it.
                self.orphan_cursors.push(h);
                self.reap_orphan_cursors();
            }
        }
        Ok(())
    }

    fn set_window_cursor(
        &mut self,
        window: BackendWindow,
        cursor: BackendCursor,
    ) -> BackendResult<()> {
        unsafe {
            let hcursor = if cursor == BackendCursor::NONE {
                // Use default arrow cursor
                LoadCursorW(0, IDC_ARROW)
            } else {
                match self.cursors.get(&cursor.0) {
                    Some(&c) => c,
                    None => return Err("Invalid cursor handle".into()),
                }
            };

            if let Some(window_data) = self.windows.get_mut(&window.0) {
                window_data.cursor = hcursor;
                // Set the cursor immediately if the mouse is in the window
                if window_data.mouse_inside {
                    SetCursor(hcursor);
                }
            }
            self.reap_orphan_cursors();
            Ok(())
        }
    }

    fn reparent_window(
        &mut self,
        window: BackendWindow,
        new_parent: Option<BackendWindow>,
        x: i16,
        y: i16,
    ) -> BackendResult<()> {
        unsafe {
            let hwnd = self.get_hwnd(window)?;
            let parent = match new_parent {
                Some(p) => Some((p.0, self.get_hwnd(p)?)),
                None => None,
            };
            let data = self.get_window_data(window)?;
            let (w, h) = (data.width as i32, data.height as i32);
            let bw = data.border_width as i32;
            let pixel = data.border_pixel;
            let (x, y) = (x as i32, y as i32);
            let style = GetWindowLongW(hwnd, GWL_STYLE) as u32;
            let flags = SWP_NOACTIVATE | SWP_FRAMECHANGED;
            match parent {
                Some((_, parent_hwnd)) => {
                    // Become a child: WS_CHILD must be set before SetParent
                    let style = (style & !(WS_OVERLAPPEDWINDOW | WS_POPUP))
                        | WS_CHILD
                        | WS_CLIPSIBLINGS
                        | WS_CLIPCHILDREN;
                    SetWindowLongW(hwnd, GWL_STYLE, style as i32);
                    SetWindowLongW(hwnd, GWL_EXSTYLE, 0);
                    SetParent(hwnd, parent_hwnd);
                    set_border_entry(hwnd, Some((bw, pixel)));
                    SetWindowPos(hwnd, HWND_TOP, x, y, w + 2 * bw, h + 2 * bw, flags);
                }
                None => {
                    // Become a top-level window with a native frame: WS_CHILD
                    // is cleared after SetParent
                    SetParent(hwnd, 0);
                    set_border_entry(hwnd, None);
                    let style = (style & !(WS_CHILD | WS_POPUP | WS_CLIPSIBLINGS))
                        | WS_OVERLAPPEDWINDOW
                        | WS_CLIPCHILDREN;
                    SetWindowLongW(hwnd, GWL_STYLE, style as i32);
                    SetWindowLongW(hwnd, GWL_EXSTYLE, WS_EX_APPWINDOW as i32);
                    let mut rect = RECT {
                        left: 0,
                        top: 0,
                        right: w,
                        bottom: h,
                    };
                    AdjustWindowRectEx(&mut rect, style, 0, WS_EX_APPWINDOW);
                    SetWindowPos(
                        hwnd,
                        HWND_TOP,
                        x,
                        y,
                        rect.right - rect.left,
                        rect.bottom - rect.top,
                        flags,
                    );
                }
            }
            if let Some(data) = self.windows.get_mut(&window.0) {
                data.parent = parent.map(|p| p.0);
                data.x = x;
                data.y = y;
            }
            Ok(())
        }
    }

    fn set_window_shape(
        &mut self,
        window: BackendWindow,
        kind: ShapeKind,
        rects: Option<&[Rectangle]>,
    ) -> BackendResult<()> {
        let data = self.windows.get_mut(&window.0).ok_or("Window not found")?;
        data.shapes.set(kind, rects);
        let hwnd = data.hwnd;
        unsafe {
            // The click-through entry needs the bounding and input shapes;
            // re-applied after reparenting (which resets the extended style)
            if kind != ShapeKind::Clip {
                set_input_shape_entry(hwnd, &data.shapes, data.parent.is_none());
            }
            match kind {
                ShapeKind::Input => Ok(()),
                _ => self.apply_window_region(window),
            }
        }
    }

    fn set_window_border(
        &mut self,
        window: BackendWindow,
        width: u16,
        pixel: Option<u32>,
    ) -> BackendResult<()> {
        unsafe {
            let hwnd = self.get_hwnd(window)?;
            let data = self.windows.get_mut(&window.0).ok_or("Window not found")?;
            data.border_width = width;
            if let Some(p) = pixel {
                data.border_pixel = p & 0xff_ffff;
                if data.border_tile != 0 {
                    set_border_tile_entry(hwnd, 0);
                    DeleteObject(data.border_tile);
                    data.border_tile = 0;
                }
            }
            if data.parent.is_none() {
                // Top-level windows keep the native frame
                return Ok(());
            }
            let bw = width as i32;
            set_border_entry(hwnd, Some((bw, data.border_pixel)));
            SetWindowPos(
                hwnd,
                0,
                data.x,
                data.y,
                data.width as i32 + 2 * bw,
                data.height as i32 + 2 * bw,
                SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED,
            );
            RedrawWindow(hwnd, ptr::null(), 0, RDW_FRAME | RDW_INVALIDATE);
            Ok(())
        }
    }

    fn set_window_background(
        &mut self,
        window: BackendWindow,
        background: WindowBackground,
    ) -> BackendResult<()> {
        unsafe {
            let background = match background {
                WindowBackground::None => WinBackground::None,
                WindowBackground::ParentRelative => WinBackground::ParentRelative,
                WindowBackground::Pixel(p) => WinBackground::Pixel(p & 0xff_ffff),
                WindowBackground::Pixmap(pixmap) => {
                    let (w, h) = self.pixmap_size(pixmap).ok_or("Pixmap not found")?;
                    let &(src_dc, _) = self.pixmaps.get(&pixmap).ok_or("Pixmap not found")?;
                    let tile = copy_bitmap_from_dc(src_dc, w, h);
                    if tile == 0 {
                        return Err("Failed to copy the background pixmap".into());
                    }
                    WinBackground::Tile(tile)
                }
            };
            let data = self.windows.get_mut(&window.0).ok_or("Window not found")?;
            let old = std::mem::replace(&mut data.background, background);
            if let WinBackground::Tile(tile) = old {
                DeleteObject(tile);
            }
            let (hwnd, w, h) = (data.hwnd, data.width, data.height);
            if IsWindowVisible(hwnd) == 0 {
                // Contents of an unmapped window are undefined: show the
                // new background when it gets mapped
                self.paint_background(window.0, 0, 0, w as i32, h as i32);
            }
            Ok(())
        }
    }

    fn set_window_border_pixmap(
        &mut self,
        window: BackendWindow,
        pixmap: usize,
    ) -> BackendResult<()> {
        unsafe {
            let (w, h) = self.pixmap_size(pixmap).ok_or("Pixmap not found")?;
            let &(src_dc, _) = self.pixmaps.get(&pixmap).ok_or("Pixmap not found")?;
            let tile = copy_bitmap_from_dc(src_dc, w, h);
            if tile == 0 {
                return Err("Failed to copy the border pixmap".into());
            }
            self.set_border_tile(window, tile)
        }
    }

    fn copy_window_border_pixmap(
        &mut self,
        window: BackendWindow,
        parent: BackendWindow,
    ) -> BackendResult<()> {
        unsafe {
            let (parent_tile, parent_pixel) = {
                let p = self.get_window_data(parent)?;
                (p.border_tile, p.border_pixel)
            };
            if parent_tile == 0 {
                let width = self.get_window_data(window)?.border_width;
                return self.set_window_border(window, width, Some(parent_pixel));
            }
            let tile = copy_bitmap(parent_tile);
            if tile == 0 {
                return Err("Failed to copy the parent's border tile".into());
            }
            self.set_border_tile(window, tile)
        }
    }

    fn warp_pointer(&mut self, x: i16, y: i16) -> BackendResult<()> {
        // Top-level windows have a native frame: their X position is the
        // frame's, their interior the client area. A point inside a visible
        // top-level's interior is converted through its client area (the
        // top-most such window wins); elsewhere root coordinates are
        // screen coordinates.
        let (x, y) = (x as i32, y as i32);
        let mut target = None;
        unsafe {
            for data in self.windows.values() {
                if data.parent.is_some() || IsWindowVisible(data.hwnd) == 0 {
                    continue;
                }
                let bw = data.border_width as i32;
                let (cx, cy) = (x - data.x - bw, y - data.y - bw);
                if cx < 0 || cy < 0 || cx >= data.width as i32 || cy >= data.height as i32 {
                    continue;
                }
                let mut pt = POINT { x: cx, y: cy };
                ClientToScreen(data.hwnd, &mut pt);
                let top = WindowFromPoint(pt) == data.hwnd;
                if target.is_none() || top {
                    target = Some(pt);
                }
                if top {
                    break;
                }
            }
            let pt = target.unwrap_or(POINT { x, y });
            if SetCursorPos(pt.x, pt.y) == 0 {
                return Err("SetCursorPos failed".into());
            }
        }
        Ok(())
    }

    fn set_cursor_visible(&mut self, visible: bool) -> BackendResult<()> {
        if self.cursor_hidden != visible {
            return Ok(());
        }
        self.cursor_hidden = !visible;
        CURSOR_HIDDEN.store(!visible, std::sync::atomic::Ordering::Relaxed);
        unsafe {
            // ShowCursor keeps a display count: one call per state change
            ShowCursor(visible as i32);
            if !visible && self.windows.values().any(|d| d.mouse_inside) {
                SetCursor(0);
            } else if visible {
                if let Some(d) = self.windows.values().find(|d| d.mouse_inside) {
                    SetCursor(d.cursor);
                }
            }
        }
        Ok(())
    }

    fn flush(&mut self) -> BackendResult<()> {
        unsafe {
            // Flush GDI queue to ensure all drawing operations are complete
            GdiFlush();
            // Blit backing store to window for all windows
            for data in self.windows.values() {
                BitBlt(
                    data.hdc,
                    0,
                    0,
                    data.width as i32,
                    data.height as i32,
                    data.mem_dc,
                    0,
                    0,
                    SRCCOPY,
                );
            }
            Ok(())
        }
    }

    fn wait_for_event(&mut self) -> BackendResult<BackendEvent> {
        unsafe {
            loop {
                // First check if we have queued events
                if let Some(event) = self.event_queue.pop() {
                    return Ok(event);
                }

                // Wait for a message (blocking)
                let mut msg: MSG = mem::zeroed();
                let ret = GetMessageW(&mut msg, 0, 0, 0);

                if ret == 0 || ret == -1 {
                    return Err("GetMessage failed or received WM_QUIT".into());
                }

                TranslateMessage(&msg);
                DispatchMessageW(&msg);

                // Process the message and add to queue
                match msg.message {
                    WM_PAINT => {
                        if let Some((id, _)) =
                            self.windows.iter().find(|(_, data)| data.hwnd == msg.hwnd)
                        {
                            return Ok(BackendEvent::Expose {
                                window: BackendWindow(*id),
                                x: 0,
                                y: 0,
                                width: 0,
                                height: 0,
                            });
                        }
                    }
                    WM_SIZE => {
                        if let Some((id, data)) = self
                            .windows
                            .iter_mut()
                            .find(|(_, data)| data.hwnd == msg.hwnd)
                        {
                            let width = (msg.lParam & 0xffff) as u16;
                            let height = ((msg.lParam >> 16) & 0xffff) as u16;

                            if width > 0 && height > 0 {
                                // Resize backing store
                                let new_bitmap =
                                    CreateCompatibleBitmap(data.hdc, width as i32, height as i32);
                                if new_bitmap != 0 {
                                    let new_dc = CreateCompatibleDC(data.hdc);
                                    if new_dc != 0 {
                                        let new_old = SelectObject(new_dc, new_bitmap as isize);
                                        let bg_rect = RECT {
                                            left: 0,
                                            top: 0,
                                            right: width as i32,
                                            bottom: height as i32,
                                        };
                                        FillRect(
                                            new_dc,
                                            &bg_rect,
                                            GetStockObject(WHITE_BRUSH) as HBRUSH,
                                        );
                                        BitBlt(
                                            new_dc,
                                            0,
                                            0,
                                            data.width as i32,
                                            data.height as i32,
                                            data.mem_dc,
                                            0,
                                            0,
                                            SRCCOPY,
                                        );
                                        SelectObject(data.mem_dc, data.old_bitmap);
                                        DeleteObject(data.mem_bitmap);
                                        DeleteDC(data.mem_dc);
                                        data.mem_dc = new_dc;
                                        data.mem_bitmap = new_bitmap;
                                        data.old_bitmap = new_old;
                                        SetWindowLongPtrW(
                                            data.hwnd,
                                            GWLP_USERDATA,
                                            new_dc as isize,
                                        );
                                    } else {
                                        DeleteObject(new_bitmap as isize);
                                    }
                                }
                            }

                            let old = (data.width, data.height);
                            data.width = width;
                            data.height = height;
                            let id = *id;
                            self.paint_grown_area(id, old, (width, height));

                            return Ok(BackendEvent::Configure {
                                window: BackendWindow(id),
                                x: 0,
                                y: 0,
                                width,
                                height,
                            });
                        }
                    }
                    WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN => {
                        if let Some((id, _)) =
                            self.windows.iter().find(|(_, data)| data.hwnd == msg.hwnd)
                        {
                            let button = match msg.message {
                                WM_LBUTTONDOWN => 1,
                                WM_RBUTTONDOWN => 3,
                                WM_MBUTTONDOWN => 2,
                                _ => 1,
                            };
                            let x = (msg.lParam & 0xffff) as i16;
                            let y = ((msg.lParam >> 16) & 0xffff) as i16;

                            return Ok(BackendEvent::ButtonPress {
                                window: BackendWindow(*id),
                                button,
                                state: 0,
                                time: msg.time,
                                x,
                                y,
                            });
                        }
                    }
                    WM_LBUTTONUP | WM_RBUTTONUP | WM_MBUTTONUP => {
                        if let Some((id, _)) =
                            self.windows.iter().find(|(_, data)| data.hwnd == msg.hwnd)
                        {
                            let button = match msg.message {
                                WM_LBUTTONUP => 1,
                                WM_RBUTTONUP => 3,
                                WM_MBUTTONUP => 2,
                                _ => 1,
                            };
                            let x = (msg.lParam & 0xffff) as i16;
                            let y = ((msg.lParam >> 16) & 0xffff) as i16;

                            return Ok(BackendEvent::ButtonRelease {
                                window: BackendWindow(*id),
                                button,
                                state: 0,
                                time: msg.time,
                                x,
                                y,
                            });
                        }
                    }
                    WM_MOUSEMOVE => {
                        if let Some((id, _)) =
                            self.windows.iter().find(|(_, data)| data.hwnd == msg.hwnd)
                        {
                            let x = (msg.lParam & 0xffff) as i16;
                            let y = ((msg.lParam >> 16) & 0xffff) as i16;

                            return Ok(BackendEvent::MotionNotify {
                                window: BackendWindow(*id),
                                state: 0,
                                time: msg.time,
                                x,
                                y,
                            });
                        }
                    }
                    WM_KEYDOWN => {
                        if let Some((id, _)) =
                            self.windows.iter().find(|(_, data)| data.hwnd == msg.hwnd)
                        {
                            return Ok(BackendEvent::KeyPress {
                                window: BackendWindow(*id),
                                keycode: super::keymap::windows_keycode(msg.wParam, msg.lParam),
                                state: 0,
                                time: msg.time,
                                x: 0,
                                y: 0,
                            });
                        }
                    }
                    WM_KEYUP => {
                        if let Some((id, _)) =
                            self.windows.iter().find(|(_, data)| data.hwnd == msg.hwnd)
                        {
                            return Ok(BackendEvent::KeyRelease {
                                window: BackendWindow(*id),
                                keycode: super::keymap::windows_keycode(msg.wParam, msg.lParam),
                                state: 0,
                                time: msg.time,
                                x: 0,
                                y: 0,
                            });
                        }
                    }
                    WM_SETFOCUS => {
                        if let Some((id, _)) =
                            self.windows.iter().find(|(_, data)| data.hwnd == msg.hwnd)
                        {
                            return Ok(BackendEvent::FocusIn {
                                window: BackendWindow(*id),
                            });
                        }
                    }
                    WM_KILLFOCUS => {
                        if let Some((id, _)) =
                            self.windows.iter().find(|(_, data)| data.hwnd == msg.hwnd)
                        {
                            return Ok(BackendEvent::FocusOut {
                                window: BackendWindow(*id),
                            });
                        }
                    }
                    WM_SETCURSOR => {
                        // Set the window's cursor when mouse is in client area
                        if (msg.lParam & 0xffff) as u32 == HTCLIENT {
                            if let Some((_, data)) =
                                self.windows.iter().find(|(_, data)| data.hwnd == msg.hwnd)
                            {
                                SetCursor(data.cursor);
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
    }

    fn open_font(&mut self, font_id: u32, name: &str) -> BackendResult<()> {
        let req = parse_font_name(name);
        unsafe {
            let font = Self::create_font(&req);
            if font == 0 {
                return Err(format!("CreateFontW failed for {:?}", name).into());
            }
            for old in self.fonts.insert(font_id, font) {
                DeleteObject(old);
            }
        }
        Ok(())
    }

    fn close_font(&mut self, font_id: u32) -> BackendResult<()> {
        // Kept for GCs still using it; only evicted fonts are deleted
        for old in self.fonts.close(font_id) {
            unsafe {
                DeleteObject(old);
            }
        }
        Ok(())
    }

    /// Metrics of the GDI font `font_name` maps to, so QueryFont matches
    /// what draw_text renders
    fn query_font_metrics(&mut self, font_name: &str) -> BackendResult<Option<BackendFontInfo>> {
        let req = parse_font_name(font_name);
        unsafe {
            let font = Self::create_font(&req);
            if font == 0 {
                return Ok(None);
            }
            let screen = GetDC(0);
            if screen == 0 {
                DeleteObject(font);
                return Ok(None);
            }
            let face = Self::realized_face(screen, font);
            let old = SelectObject(screen, font);
            let mut tm: TEXTMETRICW = mem::zeroed();
            let ok = GetTextMetricsW(screen, &mut tm) != 0;
            SelectObject(screen, old);
            ReleaseDC(0, screen);
            DeleteObject(font);
            if !ok {
                return Ok(None);
            }
            Ok(Some(BackendFontInfo {
                xlfd_name: font_name.to_string(),
                family: face,
                weight: if req.is_bold() { "bold" } else { "medium" }.to_string(),
                slant: if req.italic { "i" } else { "r" }.to_string(),
                pixel_size: req.pixel_size,
                point_size: ((req.pixel_size as u32 * 720) / 96) as u16,
                char_width: tm.tmAveCharWidth.max(1) as u16,
                ascent: tm.tmAscent as i16,
                descent: tm.tmDescent as i16,
                registry: "iso10646".to_string(),
                encoding: "1".to_string(),
            }))
        }
    }

    fn clipboard_supported(&self, selection: ClipboardSelection) -> bool {
        selection == ClipboardSelection::Clipboard
    }

    fn clipboard_set_text(
        &mut self,
        selection: ClipboardSelection,
        text: &str,
    ) -> BackendResult<()> {
        if selection != ClipboardSelection::Clipboard {
            return Ok(());
        }
        clipboard::set_clipboard_text(text).map_err(|e| e.into())
    }

    fn clipboard_get_text(
        &mut self,
        selection: ClipboardSelection,
    ) -> BackendResult<Option<String>> {
        if selection != ClipboardSelection::Clipboard {
            return Ok(None);
        }
        clipboard::get_clipboard_text().map_err(|e| e.into())
    }

    fn clipboard_offer(&mut self, selection: ClipboardSelection) -> BackendResult<bool> {
        if selection != ClipboardSelection::Clipboard {
            return Ok(false);
        }
        clipboard::offer_clipboard_text()?;
        Ok(true)
    }

    fn clipboard_provide(
        &mut self,
        selection: ClipboardSelection,
        text: Option<&str>,
    ) -> BackendResult<()> {
        if selection == ClipboardSelection::Clipboard {
            clipboard::provide_text(text);
        }
        Ok(())
    }

    fn clipboard_withdraw(&mut self, selection: ClipboardSelection) -> BackendResult<()> {
        if selection != ClipboardSelection::Clipboard {
            return Ok(());
        }
        clipboard::withdraw_offer().map_err(|e| e.into())
    }

    fn query_font(&mut self, font_name: &str) -> BackendResult<Option<FontMetrics>> {
        self.measured_font(font_name, crate::backend::fontmetrics::NATIVE_FONT_LAST_ROW)
    }

    /// Font info for ListFontsWithInfo: only row 0 (Latin-1) is
    /// measured (unless the font was measured completely before), which
    /// keeps listing many fonts fast; the bounds may thus miss characters
    /// of other rows
    fn query_font_info(&mut self, font_name: &str) -> BackendResult<Option<FontMetrics>> {
        self.measured_font(font_name, 0)
    }

    fn list_system_fonts(&mut self) -> BackendResult<Vec<BackendFontInfo>> {
        let mut fonts: Vec<BackendFontInfo> = Vec::new();

        unsafe {
            let hdc = GetDC(0);
            if hdc == 0 {
                return Ok(fonts);
            }

            // Set up LOGFONTW for enumeration - use DEFAULT_CHARSET to get all fonts
            let mut lf: LOGFONTW = mem::zeroed();
            lf.lfCharSet = DEFAULT_CHARSET;

            // Callback data structure
            struct CallbackData {
                fonts: Vec<BackendFontInfo>,
                hdc: HDC,
            }

            let mut callback_data = CallbackData {
                fonts: Vec::new(),
                hdc,
            };

            // Font enumeration callback
            unsafe extern "system" fn enum_font_callback(
                lpelfe: *const LOGFONTW,
                lpntme: *const TEXTMETRICW,
                font_type: u32,
                lparam: LPARAM,
            ) -> i32 {
                let data = &mut *(lparam as *mut CallbackData);
                let lf = &*lpelfe;
                let tm = &*lpntme;

                // Skip raster fonts (we want TrueType/OpenType)
                if font_type & TRUETYPE_FONTTYPE == 0 {
                    return 1; // Continue enumeration
                }

                // Get font family name from LOGFONTW
                let family_name: String = lf
                    .lfFaceName
                    .iter()
                    .take_while(|&&c| c != 0)
                    .map(|&c| char::from_u32(c as u32).unwrap_or('?'))
                    .collect();

                // Skip fonts starting with @ (vertical fonts)
                if family_name.starts_with('@') {
                    return 1;
                }

                // Determine weight string
                let weight = match lf.lfWeight {
                    w if w <= 100 => "thin",
                    w if w <= 200 => "extralight",
                    w if w <= 300 => "light",
                    w if w <= 400 => "medium",
                    w if w <= 500 => "medium",
                    w if w <= 600 => "demibold",
                    w if w <= 700 => "bold",
                    w if w <= 800 => "extrabold",
                    _ => "black",
                };

                // Determine slant
                let slant = if lf.lfItalic != 0 { "i" } else { "r" };

                // Calculate pixel size from height (can be negative for character height)
                let pixel_size = if lf.lfHeight < 0 {
                    (-lf.lfHeight) as u16
                } else {
                    lf.lfHeight as u16
                };

                // Point size in decipoints (pixel * 720 / 96 for 96 DPI)
                let point_size = if pixel_size > 0 {
                    ((pixel_size as u32 * 720) / 96) as u16
                } else {
                    120 // Default 12pt
                };

                // Character width (0 for proportional, actual width for fixed-pitch)
                let char_width = if lf.lfPitchAndFamily & FIXED_PITCH != 0 {
                    tm.tmAveCharWidth as u16
                } else {
                    0
                };

                // Determine charset registry/encoding
                let (registry, encoding) = match lf.lfCharSet {
                    ANSI_CHARSET => ("iso8859", "1"),
                    SYMBOL_CHARSET => ("adobe", "fontspecific"),
                    SHIFTJIS_CHARSET => ("jisx0208.1983", "0"),
                    HANGEUL_CHARSET => ("ksc5601.1987", "0"),
                    GB2312_CHARSET => ("gb2312.1980", "0"),
                    CHINESEBIG5_CHARSET => ("big5", "0"),
                    GREEK_CHARSET => ("iso8859", "7"),
                    TURKISH_CHARSET => ("iso8859", "9"),
                    HEBREW_CHARSET => ("iso8859", "8"),
                    ARABIC_CHARSET => ("iso8859", "6"),
                    BALTIC_CHARSET => ("iso8859", "13"),
                    RUSSIAN_CHARSET => ("koi8", "r"),
                    THAI_CHARSET => ("tis620.2533", "0"),
                    EASTEUROPE_CHARSET => ("iso8859", "2"),
                    _ => ("iso10646", "1"), // Unicode fallback
                };

                let font_info = BackendFontInfo {
                    xlfd_name: String::new(), // Will be generated
                    family: family_name.clone(),
                    weight: weight.to_string(),
                    slant: slant.to_string(),
                    pixel_size,
                    point_size,
                    char_width,
                    ascent: tm.tmAscent as i16,
                    descent: tm.tmDescent as i16,
                    registry: registry.to_string(),
                    encoding: encoding.to_string(),
                };

                // Generate XLFD name
                let mut font_with_xlfd = font_info;
                font_with_xlfd.xlfd_name = font_with_xlfd.generate_xlfd();

                data.fonts.push(font_with_xlfd);

                1 // Continue enumeration
            }

            // Enumerate fonts
            EnumFontFamiliesExW(
                hdc,
                &lf,
                Some(enum_font_callback),
                &mut callback_data as *mut CallbackData as LPARAM,
                0,
            );

            ReleaseDC(0, hdc);

            fonts = callback_data.fonts;
        }

        log::debug!("Windows backend: enumerated {} fonts", fonts.len());
        Ok(fonts)
    }
}

#[cfg(test)]
mod gc_tests {
    use super::*;

    #[test]
    fn raster_op_codes() {
        assert_eq!(rop2_for(GCFunction::Copy), R2_COPYPEN);
        assert_eq!(rop2_for(GCFunction::Xor), R2_XORPEN);
        assert_eq!(rop2_for(GCFunction::Invert), R2_NOT);
        assert_eq!(rop2_for(GCFunction::Clear), R2_BLACK);
        assert_eq!(rop2_for(GCFunction::Set), R2_WHITE);
        assert_eq!(blt_rop_for(GCFunction::Copy), SRCCOPY);
        assert_eq!(blt_rop_for(GCFunction::Xor), SRCINVERT);
        assert_eq!(blt_rop_for(GCFunction::And), SRCAND);
        assert_eq!(blt_rop_for(GCFunction::Or), SRCPAINT);
        assert_eq!(blt_rop_for(GCFunction::CopyInverted), NOTSRCCOPY);
        assert_eq!(pat_rop_for(GCFunction::Copy), PATCOPY);
        assert_eq!(pat_rop_for(GCFunction::Xor), PATINVERT);
        assert_eq!(pat_rop_for(GCFunction::Invert), DSTINVERT);
    }

    /// Expand a GDI style array into a per-pixel on/off sequence
    fn expand(style: &[u32]) -> Vec<bool> {
        let mut v = Vec::new();
        for (i, &len) in style.iter().enumerate() {
            v.extend(std::iter::repeat_n(i % 2 == 0, len as usize));
        }
        v
    }

    #[test]
    fn dash_offset_rotates_pattern() {
        for dashes in [vec![4u8, 4], vec![1, 2, 3, 4], vec![5, 1], vec![3]] {
            let base_gc = BackendGC {
                dashes: dashes.clone(),
                ..Default::default()
            };
            let base = expand(&dash_style(&base_gc));
            let total = base.len();
            for offset in 0..2 * total {
                let gc = BackendGC {
                    dashes: dashes.clone(),
                    dash_offset: offset as u16,
                    ..Default::default()
                };
                let style = dash_style(&gc);
                assert_eq!(style.len() % 2, 0);
                let got = expand(&style);
                assert_eq!(got.len(), total);
                for i in 0..total {
                    assert_eq!(got[i], base[(i + offset) % total]);
                }
            }
        }
    }
}

#[cfg(test)]
mod raster_tests {
    use super::*;

    #[test]
    fn combine_respects_function_and_plane_mask() {
        assert_eq!(
            combine_pixel(GCFunction::Copy, !0, 0x123456, 0xabcdef),
            0x123456
        );
        assert_eq!(
            combine_pixel(GCFunction::Xor, !0, 0xffffff, 0x00ff00),
            0xff00ff
        );
        // Only the green planes may change
        assert_eq!(
            combine_pixel(GCFunction::Copy, 0x00ff00, 0x123456, 0xabcdef),
            0xab34ef
        );
        assert_eq!(
            combine_pixel(GCFunction::Invert, 0x0000ff, 0, 0x102030),
            0x1020cf
        );
        // Results stay within 24 bits
        assert_eq!(combine_pixel(GCFunction::Set, !0, 0, 0), 0xffffff);
    }

    #[test]
    fn composite_only_touches_covered_pixels() {
        let src = [0xff0000, 0xff0000, 0xff0000];
        let mut dst = [0x0000ff, 0x0000ff, 0x0000ff];
        composite_pixels(
            GCFunction::Or,
            !0,
            &src,
            &mut dst,
            Some(&[true, false, true]),
        );
        assert_eq!(dst, [0xff00ff, 0x0000ff, 0xff00ff]);
        composite_pixels(GCFunction::Clear, !0, &src, &mut dst, None);
        assert_eq!(dst, [0, 0, 0]);
    }

    #[test]
    fn merge_keeps_unmasked_planes_and_uncovered_pixels() {
        let mut before = vec![0x111111, 0x222222, 0x333333];
        let after = [0xffffff, 0xffffff, 0xffffff];
        merge_planes(&mut before, &after, 0xff0000, |i| i != 1);
        assert_eq!(before, vec![0xff1111, 0x222222, 0xff3333]);
    }

    #[test]
    fn stipple_tiles_from_origin() {
        // 2x2 checkerboard
        let bits = [true, false, false, true];
        assert!(stipple_bit(&bits, 2, 2, 0, 0, 0, 0));
        assert!(!stipple_bit(&bits, 2, 2, 0, 0, 1, 0));
        assert!(stipple_bit(&bits, 2, 2, 0, 0, 3, 3));
        // Origin shifts the pattern, also for negative coordinates
        assert!(!stipple_bit(&bits, 2, 2, 1, 0, 0, 0));
        assert!(stipple_bit(&bits, 2, 2, 0, 0, -2, -4));
        assert!(!stipple_bit(&bits, 2, 2, 0, 0, -1, 0));
    }

    /// Simulate the GDI pass of a plan (pattern 0 bits contribute zero,
    /// GXcopy stipple = exact) followed by its merge, per pixel
    fn simulate(gc: &BackendGC, stipple_bit: bool, dst: u32) -> u32 {
        match plan_pen_op(gc, true) {
            PenPlan::Skip => dst,
            PenPlan::Direct(g) => {
                let src = match g.fill_style {
                    FillStyle::Stippled if !stipple_bit => {
                        if g.function == GCFunction::Copy {
                            return dst;
                        }
                        0
                    }
                    FillStyle::OpaqueStippled if !stipple_bit => g.background,
                    _ => g.foreground,
                };
                apply_gc_function(g.function, src, dst) & PIXEL_PLANES
            }
            PenPlan::Snapshot { gc: g, stippled } => {
                assert_ne!(g.fill_style, FillStyle::Stippled);
                let src = match g.fill_style {
                    FillStyle::OpaqueStippled if !stipple_bit => g.background,
                    _ => g.foreground,
                };
                let after = apply_gc_function(g.function, src, dst);
                let mut out = [dst];
                merge_planes(&mut out, &[after], gc.plane_mask & PIXEL_PLANES, |_| {
                    !stippled || stipple_bit
                });
                out[0]
            }
        }
    }

    /// Reference X11 semantics for a fill
    fn reference(gc: &BackendGC, stipple_bit: bool, dst: u32) -> u32 {
        let src = match gc.fill_style {
            FillStyle::Stippled if !stipple_bit => return dst,
            FillStyle::OpaqueStippled if !stipple_bit => gc.background,
            _ => gc.foreground,
        };
        combine_pixel(gc.function, gc.plane_mask, src, dst)
    }

    #[test]
    fn plans_are_exact_for_every_function_mask_and_style() {
        let functions: Vec<GCFunction> = (0..16).filter_map(gc_function_from_u32).collect();
        let styles = [
            FillStyle::Solid,
            FillStyle::Stippled,
            FillStyle::OpaqueStippled,
        ];
        for &function in &functions {
            for plane_mask in [!0u32, 0x00ff00ff, 0x0000_0001, 0] {
                for fill_style in styles {
                    let gc = BackendGC {
                        function,
                        plane_mask,
                        fill_style,
                        foreground: 0x5a3c96,
                        background: 0x0f0f0f,
                        ..Default::default()
                    };
                    for bit in [false, true] {
                        for dst in [0u32, 0xffffff, 0x123456, 0xa5a5a5] {
                            assert_eq!(
                                simulate(&gc, bit, dst),
                                reference(&gc, bit, dst),
                                "{:?} pm={:x} {:?} bit={} dst={:x}",
                                function,
                                plane_mask,
                                fill_style,
                                bit,
                                dst
                            );
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn plan_fast_paths() {
        let gc = BackendGC::default();
        assert_eq!(plan_pen_op(&gc, true), PenPlan::Direct(gc.clone()));
        // Rubber-band style XOR with a partial plane mask stays on GDI
        let gc = BackendGC {
            function: GCFunction::Xor,
            plane_mask: 0x00ff00,
            foreground: 0xffffff,
            ..Default::default()
        };
        match plan_pen_op(&gc, false) {
            PenPlan::Direct(g) => {
                assert_eq!(g.function, GCFunction::Xor);
                assert_eq!(g.foreground, 0x00ff00);
            }
            p => panic!("unexpected plan {:?}", p),
        }
        let gc = BackendGC {
            function: GCFunction::Invert,
            plane_mask: 0x0000ff,
            ..Default::default()
        };
        match plan_pen_op(&gc, false) {
            PenPlan::Direct(g) => {
                assert_eq!(g.function, GCFunction::Xor);
                assert_eq!(g.foreground, 0x0000ff);
            }
            p => panic!("unexpected plan {:?}", p),
        }
        // Partial-mask Copy and stippled GXand need the pixel merge
        let gc = BackendGC {
            plane_mask: 0xff,
            ..Default::default()
        };
        assert!(matches!(
            plan_pen_op(&gc, false),
            PenPlan::Snapshot {
                stippled: false,
                ..
            }
        ));
        let gc = BackendGC {
            function: GCFunction::And,
            fill_style: FillStyle::Stippled,
            ..Default::default()
        };
        assert!(matches!(
            plan_pen_op(&gc, true),
            PenPlan::Snapshot { stippled: true, .. }
        ));
        // Lines ignore the fill style
        assert!(matches!(plan_pen_op(&gc, false), PenPlan::Direct(_)));
        // Tiles can't be rewritten for a partial mask
        let gc = BackendGC {
            function: GCFunction::Xor,
            fill_style: FillStyle::Tiled,
            plane_mask: 0xff,
            ..Default::default()
        };
        assert!(matches!(plan_pen_op(&gc, true), PenPlan::Snapshot { .. }));
    }

    #[test]
    fn rect_helpers() {
        assert_eq!(clip_rect(-5, -5, 10, 10, 100, 100), Some((0, 0, 5, 5)));
        assert_eq!(clip_rect(95, 0, 10, 10, 100, 100), Some((95, 0, 5, 10)));
        assert_eq!(clip_rect(100, 0, 10, 10, 100, 100), None);
        assert_eq!(
            bounding_box([(5, 5, 6, 6), (0, 2, 3, 3), (9, 9, 9, 20)].into_iter()),
            Some((0, 2, 6, 4))
        );
        assert_eq!(bounding_box(std::iter::empty()), None);
        let img = [1, 2, 3, 4, 5, 6, 7, 8, 9];
        assert_eq!(sub_rect(&img, 3, 1, 1, 2, 2), vec![5, 6, 8, 9]);
    }

    #[test]
    fn border_inset_clamps() {
        let r = inset_rect(
            RECT {
                left: 10,
                top: 20,
                right: 50,
                bottom: 30,
            },
            3,
        );
        assert_eq!((r.left, r.top, r.right, r.bottom), (13, 23, 47, 27));
        let r = inset_rect(
            RECT {
                left: 0,
                top: 0,
                right: 4,
                bottom: 4,
            },
            3,
        );
        assert_eq!((r.left, r.top, r.right, r.bottom), (3, 3, 3, 3));
        set_border_entry(7, Some((2, 0xff)));
        assert_eq!(border_of(7), Some((2, 0xff)));
        set_border_entry(7, Some((0, 0xff)));
        assert_eq!(border_of(7), None);
        set_border_entry(7, None);
    }

    #[test]
    fn copy_area_is_clipped_to_source_and_destination() {
        // Fully inside
        assert_eq!(
            clip_copy_area(1, 2, 3, 4, 5, 6, (10, 10), (10, 10)),
            Some((1, 2, 5, 6, 3, 4))
        );
        // Source partly off the left/top edge: destination shifts with it
        assert_eq!(
            clip_copy_area(-2, -1, 5, 5, 0, 0, (10, 10), (10, 10)),
            Some((0, 0, 2, 1, 3, 4))
        );
        // Destination partly off the right edge
        assert_eq!(
            clip_copy_area(0, 0, 5, 5, 8, 0, (10, 10), (10, 10)),
            Some((0, 0, 8, 0, 2, 5))
        );
        // Destination off the top-left: source shifts with it
        assert_eq!(
            clip_copy_area(0, 0, 5, 5, -3, -1, (10, 10), (10, 10)),
            Some((3, 1, 0, 0, 2, 4))
        );
        assert_eq!(clip_copy_area(20, 0, 5, 5, 0, 0, (10, 10), (10, 10)), None);
    }
}
