//! Asserting integration tests of backend features, run against a running
//! x11anywhere server over TCP (raw X11 protocol, like visual_test.rs).
//!
//! The server under test is X11ANYWHERE_DISPLAY, falling back to DISPLAY.
//! On Linux the server runs the X11 backend on an upstream X server: the
//! "native" side of the checks is then that upstream server, DISPLAY
//! (X11ANYWHERE_DISPLAY must be set and differ from it).
//!
//! Each feature is a separate test; run them one at a time
//! (`--test-threads=1`): they share the native pointer and clipboard.
//!
//! Native tools used: Linux `xclip` and `xdotool` (on the upstream
//! display), macOS `pbcopy` / `pbpaste`, Windows PowerShell
//! `Get-Clipboard` / `Set-Clipboard`, GetCursorPos and SendInput.

use std::collections::{HashMap, VecDeque};
use std::env;
use std::io::{ErrorKind, Read, Write};
use std::net::TcpStream;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

type R<T> = Result<T, String>;

// Core opcodes
const CREATE_WINDOW: u8 = 1;
const MAP_WINDOW: u8 = 8;
const INTERN_ATOM: u8 = 16;
const CHANGE_PROPERTY: u8 = 18;
const GET_PROPERTY: u8 = 20;
const SET_SELECTION_OWNER: u8 = 22;
const GET_SELECTION_OWNER: u8 = 23;
const CONVERT_SELECTION: u8 = 24;
const SEND_EVENT: u8 = 25;
const QUERY_POINTER: u8 = 38;
const TRANSLATE_COORDINATES: u8 = 40;
const WARP_POINTER: u8 = 41;
const GET_INPUT_FOCUS: u8 = 43;
const OPEN_FONT: u8 = 45;
const QUERY_FONT: u8 = 47;
const LIST_FONTS: u8 = 49;
const CREATE_PIXMAP: u8 = 53;
const CREATE_GC: u8 = 55;
const CHANGE_GC: u8 = 56;
const POLY_FILL_RECTANGLE: u8 = 70;
const GET_IMAGE: u8 = 73;
const IMAGE_TEXT8: u8 = 76;
const QUERY_EXTENSION: u8 = 98;

// Events
const BUTTON_PRESS: u8 = 4;
const EXPOSE: u8 = 12;
const SELECTION_REQUEST: u8 = 30;
const SELECTION_NOTIFY: u8 = 31;

// Event masks
const BUTTON_PRESS_MASK: u32 = 1 << 2;
const EXPOSURE_MASK: u32 = 1 << 15;
const PROPERTY_CHANGE_MASK: u32 = 1 << 22;

// Predefined atoms
const ATOM_ATOM: u32 = 4;
const ATOM_STRING: u32 = 31;

// Error codes
const BAD_NAME: u8 = 15;

fn u16_at(b: &[u8], o: usize) -> u16 {
    u16::from_le_bytes([b[o], b[o + 1]])
}

fn i16_at(b: &[u8], o: usize) -> i16 {
    i16::from_le_bytes([b[o], b[o + 1]])
}

fn u32_at(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]])
}

/// Little-endian request body builder
#[derive(Default)]
struct Body(Vec<u8>);

impl Body {
    fn new() -> Self {
        Body(Vec::new())
    }
    fn u8(mut self, v: u8) -> Self {
        self.0.push(v);
        self
    }
    fn u16(mut self, v: u16) -> Self {
        self.0.extend_from_slice(&v.to_le_bytes());
        self
    }
    fn i16(mut self, v: i16) -> Self {
        self.0.extend_from_slice(&v.to_le_bytes());
        self
    }
    fn u32(mut self, v: u32) -> Self {
        self.0.extend_from_slice(&v.to_le_bytes());
        self
    }
    fn bytes(mut self, v: &[u8]) -> Self {
        self.0.extend_from_slice(v);
        self
    }
    fn pad(mut self) -> Self {
        while !self.0.len().is_multiple_of(4) {
            self.0.push(0);
        }
        self
    }
}

/// An X error received for a request
#[derive(Debug, Clone)]
struct XError {
    code: u8,
    major: u8,
    minor: u16,
    bad: u32,
}

impl std::fmt::Display for XError {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(
            f,
            "X error {} (major {}, minor {}, bad value 0x{:x})",
            self.code, self.major, self.minor, self.bad
        )
    }
}

/// A raw X11 connection to the server under test
struct Conn {
    s: TcpStream,
    buf: Vec<u8>,
    seq: u16,
    root: u32,
    root_visual: u32,
    root_depth: u8,
    screen_width: u16,
    screen_height: u16,
    id_base: u32,
    id_mask: u32,
    next_id: u32,
    events: VecDeque<Vec<u8>>,
    replies: HashMap<u16, Vec<u8>>,
    errors: HashMap<u16, XError>,
}

/// Display number of `display` (":N", "host:N.S")
fn display_number(display: &str) -> u16 {
    let num = display.rsplit(':').next().unwrap_or("0");
    num.split('.').next().unwrap_or("0").parse().unwrap_or(0)
}

/// Display of the server under test
fn server_display() -> String {
    env::var("X11ANYWHERE_DISPLAY")
        .or_else(|_| env::var("DISPLAY"))
        .unwrap_or_else(|_| ":0".to_string())
}

impl Conn {
    fn connect() -> Conn {
        Self::try_connect().unwrap_or_else(|e| panic!("cannot connect to the server: {}", e))
    }

    fn try_connect() -> R<Conn> {
        let display = server_display();
        let addr = format!("127.0.0.1:{}", 6000 + display_number(&display));
        let mut s = TcpStream::connect(&addr).map_err(|e| format!("{}: {}", addr, e))?;
        s.set_nodelay(true).ok();
        let setup = Body::new()
            .u8(b'l')
            .u8(0)
            .u16(11)
            .u16(0)
            .u16(0)
            .u16(0)
            .u16(0);
        s.write_all(&setup.0).map_err(|e| e.to_string())?;
        s.set_read_timeout(Some(Duration::from_secs(30))).ok();
        let mut head = [0u8; 8];
        s.read_exact(&mut head).map_err(|e| e.to_string())?;
        let mut data = vec![0u8; u16_at(&head, 6) as usize * 4];
        s.read_exact(&mut data).map_err(|e| e.to_string())?;
        if head[0] != 1 {
            return Err(format!("connection refused (status {})", head[0]));
        }
        let id_base = u32_at(&data, 4);
        let id_mask = u32_at(&data, 8);
        let vendor_len = u16_at(&data, 16) as usize;
        let num_formats = data[21] as usize;
        let screen = 32 + vendor_len.div_ceil(4) * 4 + num_formats * 8;
        let sc = &data[screen..];
        Ok(Conn {
            s,
            buf: Vec::new(),
            seq: 0,
            root: u32_at(sc, 0),
            root_visual: u32_at(sc, 32),
            root_depth: sc[38],
            screen_width: u16_at(sc, 20),
            screen_height: u16_at(sc, 22),
            id_base,
            id_mask,
            next_id: 1,
            events: VecDeque::new(),
            replies: HashMap::new(),
            errors: HashMap::new(),
        })
    }

    fn new_id(&mut self) -> u32 {
        let id = self.id_base | (self.next_id & self.id_mask);
        self.next_id += 1;
        id
    }

    /// Send a request; returns its sequence number
    fn send(&mut self, opcode: u8, data: u8, body: Body) -> u16 {
        let body = body.pad();
        let mut req = vec![opcode, data];
        req.extend_from_slice(&((body.0.len() / 4 + 1) as u16).to_le_bytes());
        req.extend_from_slice(&body.0);
        self.s.write_all(&req).expect("write to the server");
        self.seq = self.seq.wrapping_add(1);
        self.seq
    }

    /// Read what the server sent within `timeout` and sort it
    fn pump(&mut self, timeout: Duration) -> R<()> {
        self.s
            .set_read_timeout(Some(timeout.max(Duration::from_millis(1))))
            .ok();
        let mut tmp = vec![0u8; 1 << 16];
        match self.s.read(&mut tmp) {
            Ok(0) => return Err("server closed the connection".into()),
            Ok(n) => self.buf.extend_from_slice(&tmp[..n]),
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
            Err(e) => return Err(format!("read error: {}", e)),
        }
        while self.buf.len() >= 32 {
            let kind = self.buf[0] & 0x7f;
            let total = if kind == 1 || kind == 35 {
                32 + u32_at(&self.buf, 4) as usize * 4
            } else {
                32
            };
            if self.buf.len() < total {
                break;
            }
            let pkt: Vec<u8> = self.buf.drain(..total).collect();
            let seq = u16_at(&pkt, 2);
            match pkt[0] {
                0 => {
                    let err = XError {
                        code: pkt[1],
                        bad: u32_at(&pkt, 4),
                        minor: u16_at(&pkt, 8),
                        major: pkt[10],
                    };
                    self.errors.insert(seq, err);
                }
                1 => {
                    self.replies.insert(seq, pkt);
                }
                _ => self.events.push_back(pkt),
            }
        }
        Ok(())
    }

    /// Wait for the reply of request `seq`
    fn reply(&mut self, seq: u16) -> Result<Vec<u8>, String> {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            if let Some(r) = self.replies.remove(&seq) {
                return Ok(r);
            }
            if let Some(e) = self.errors.remove(&seq) {
                return Err(e.to_string());
            }
            if Instant::now() > deadline {
                return Err(format!("no reply to request {} within 60 s", seq));
            }
            self.pump(Duration::from_millis(100))?;
        }
    }

    /// Send a request expecting a reply and wait for it (panics on errors)
    fn call(&mut self, opcode: u8, data: u8, body: Body, what: &str) -> Vec<u8> {
        let seq = self.send(opcode, data, body);
        self.reply(seq)
            .unwrap_or_else(|e| panic!("{} failed: {}", what, e))
    }

    /// Round trip: every earlier request has been processed
    fn sync(&mut self) {
        let seq = self.send(GET_INPUT_FOCUS, 0, Body::new());
        self.reply(seq).expect("GetInputFocus round trip");
    }

    /// Error produced by request `seq` (after a round trip)
    fn error_of(&mut self, seq: u16) -> Option<XError> {
        self.sync();
        self.errors.remove(&seq)
    }

    /// Send a request without reply and assert it produced no error
    fn checked(&mut self, opcode: u8, data: u8, body: Body, what: &str) {
        let seq = self.send(opcode, data, body);
        if let Some(e) = self.error_of(seq) {
            panic!("{} failed: {}", what, e);
        }
    }

    /// Assert that no request produced an error so far
    fn assert_no_errors(&mut self, what: &str) {
        self.sync();
        assert!(
            self.errors.is_empty(),
            "{}: unexpected X errors {:?}",
            what,
            self.errors
        );
    }

    /// Wait for an event matching `pred` (other events stay queued)
    fn wait_event(&mut self, timeout: Duration, pred: impl Fn(&[u8]) -> bool) -> Option<Vec<u8>> {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(i) = self.events.iter().position(|e| pred(e)) {
                return self.events.remove(i);
            }
            let now = Instant::now();
            if now >= deadline {
                return None;
            }
            self.pump((deadline - now).min(Duration::from_millis(50)))
                .expect("connection");
        }
    }

    fn intern_atom(&mut self, name: &str) -> u32 {
        let body = Body::new()
            .u16(name.len() as u16)
            .u16(0)
            .bytes(name.as_bytes());
        let r = self.call(INTERN_ATOM, 0, body, "InternAtom");
        u32_at(&r, 8)
    }

    /// Create a top-level InputOutput window with a background pixel and
    /// an event mask
    fn create_window(&mut self, x: i16, y: i16, w: u16, h: u16, bg: u32, mask: u32) -> u32 {
        let id = self.new_id();
        let body = Body::new()
            .u32(id)
            .u32(self.root)
            .i16(x)
            .i16(y)
            .u16(w)
            .u16(h)
            .u16(0) // border width
            .u16(1) // InputOutput
            .u32(0) // CopyFromParent visual
            .u32(0x2 | 0x800) // BackPixel | EventMask
            .u32(bg)
            .u32(mask);
        self.checked(CREATE_WINDOW, 0, body, "CreateWindow");
        id
    }

    /// Set WM_NAME (the native title)
    fn set_title(&mut self, window: u32, title: &str) {
        let body = Body::new()
            .u32(window)
            .u32(39) // WM_NAME
            .u32(ATOM_STRING)
            .u8(8)
            .bytes(&[0, 0, 0])
            .u32(title.len() as u32)
            .bytes(title.as_bytes());
        self.checked(CHANGE_PROPERTY, 0, body, "ChangeProperty(WM_NAME)");
    }

    /// Map a window and wait for its first Expose (when selected)
    fn map_and_wait(&mut self, window: u32) {
        self.checked(MAP_WINDOW, 0, Body::new().u32(window), "MapWindow");
        let exposed = self.wait_event(Duration::from_secs(10), |e| {
            e[0] & 0x7f == EXPOSE && u32_at(e, 4) == window
        });
        if exposed.is_none() {
            println!("  (no Expose for window 0x{:x} within 10 s)", window);
        }
        // Let native compositors present the window
        std::thread::sleep(Duration::from_millis(300));
    }

    fn create_gc(&mut self, drawable: u32) -> u32 {
        let id = self.new_id();
        let body = Body::new().u32(id).u32(drawable).u32(0);
        self.checked(CREATE_GC, 0, body, "CreateGC");
        id
    }

    /// ChangeGC with (mask bit, value) pairs in increasing bit order
    fn change_gc(&mut self, gc: u32, values: &[(u32, u32)]) {
        let mask = values.iter().fold(0, |m, (bit, _)| m | bit);
        let mut body = Body::new().u32(gc).u32(mask);
        for (_, v) in values {
            body = body.u32(*v);
        }
        self.checked(CHANGE_GC, 0, body, "ChangeGC");
    }

    /// Fill (x, y, width, height) of `drawable` with `color`
    fn fill_rect(&mut self, drawable: u32, gc: u32, color: u32, rect: (i16, i16, u16, u16)) {
        let (x, y, w, h) = rect;
        self.change_gc(gc, &[(0x4, color)]);
        let body = Body::new()
            .u32(drawable)
            .u32(gc)
            .i16(x)
            .i16(y)
            .u16(w)
            .u16(h);
        self.checked(POLY_FILL_RECTANGLE, 0, body, "PolyFillRectangle");
    }

    fn create_pixmap(&mut self, w: u16, h: u16) -> u32 {
        let id = self.new_id();
        let body = Body::new().u32(id).u32(self.root).u16(w).u16(h);
        self.checked(CREATE_PIXMAP, self.root_depth, body, "CreatePixmap");
        id
    }

    /// GetImage (ZPixmap) as 0xRRGGBB values, row by row
    fn get_image(&mut self, drawable: u32, x: i16, y: i16, w: u16, h: u16) -> Vec<u32> {
        let body = Body::new()
            .u32(drawable)
            .i16(x)
            .i16(y)
            .u16(w)
            .u16(h)
            .u32(0xFFFF_FFFF);
        let r = self.call(GET_IMAGE, 2, body, "GetImage");
        let depth = r[1];
        let data = &r[32..];
        let n = w as usize * h as usize;
        assert!(
            depth == 24 || depth == 32,
            "GetImage: unexpected depth {}",
            depth
        );
        assert!(
            data.len() >= n * 4,
            "GetImage: {} bytes of data for {}x{} pixels",
            data.len(),
            w,
            h
        );
        (0..n).map(|i| u32_at(data, i * 4) & 0xFF_FFFF).collect()
    }

    fn translate_to_root(&mut self, window: u32) -> (i16, i16) {
        let body = Body::new().u32(window).u32(self.root).i16(0).i16(0);
        let r = self.call(TRANSLATE_COORDINATES, 0, body, "TranslateCoordinates");
        (i16_at(&r, 12), i16_at(&r, 14))
    }

    /// WarpPointer to (x, y) of `window`
    fn warp(&mut self, window: u32, x: i16, y: i16) {
        let body = Body::new()
            .u32(0)
            .u32(window)
            .i16(0)
            .i16(0)
            .u16(0)
            .u16(0)
            .i16(x)
            .i16(y);
        self.checked(WARP_POINTER, 0, body, "WarpPointer");
    }

    /// QueryPointer on `window`: (root x, root y, win x, win y)
    fn query_pointer(&mut self, window: u32) -> (i16, i16, i16, i16) {
        let r = self.call(QUERY_POINTER, 0, Body::new().u32(window), "QueryPointer");
        assert_eq!(r[1], 1, "QueryPointer: pointer not on the screen");
        (
            i16_at(&r, 16),
            i16_at(&r, 18),
            i16_at(&r, 20),
            i16_at(&r, 22),
        )
    }

    /// Major opcode of an extension (None if absent)
    fn extension(&mut self, name: &str) -> Option<u8> {
        let body = Body::new()
            .u16(name.len() as u16)
            .u16(0)
            .bytes(name.as_bytes());
        let r = self.call(QUERY_EXTENSION, 0, body, "QueryExtension");
        (r[8] != 0).then_some(r[9])
    }

    fn drain_events(&mut self) {
        let _ = self.pump(Duration::from_millis(50));
        self.events.clear();
    }
}

// ---------------------------------------------------------------------
// Native helpers
// ---------------------------------------------------------------------

/// Upstream X display of the X11 backend (Linux): DISPLAY, which must not
/// be the server under test
#[cfg(not(any(target_os = "macos", target_os = "windows")))]
fn upstream_display() -> String {
    let upstream = env::var("DISPLAY").expect("DISPLAY (upstream X server) must be set");
    let server = server_display();
    assert_ne!(
        display_number(&upstream),
        display_number(&server),
        "set X11ANYWHERE_DISPLAY to the server under test and DISPLAY to the upstream X server"
    );
    upstream
}

/// Run a command, returning stdout (fails on a non-zero exit)
fn run(cmd: &mut Command) -> R<String> {
    let out = cmd
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("cannot run {:?}: {}", cmd, e))?;
    if !out.status.success() {
        return Err(format!(
            "{:?} failed ({}): {}",
            cmd,
            out.status,
            String::from_utf8_lossy(&out.stderr)
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Read the native clipboard as text
fn native_clipboard_get() -> R<String> {
    #[cfg(target_os = "macos")]
    {
        run(Command::new("pbpaste").env("LANG", "en_US.UTF-8"))
    }
    #[cfg(target_os = "windows")]
    {
        let out = run(Command::new("powershell").args([
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            "[Console]::OutputEncoding = [Text.Encoding]::UTF8; \
             [Console]::Out.Write((Get-Clipboard -Raw))",
        ]))?;
        Ok(out)
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        run(Command::new("xclip")
            .args(["-o", "-selection", "clipboard"])
            .env("DISPLAY", upstream_display()))
    }
}

/// Set the native clipboard to `text`
fn native_clipboard_set(text: &str) -> R<()> {
    #[cfg(target_os = "windows")]
    {
        run(Command::new("powershell")
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                "Set-Clipboard -Value $env:X11A_CLIPBOARD_TEXT",
            ])
            .env("X11A_CLIPBOARD_TEXT", text))
        .map(|_| ())
    }
    #[cfg(not(target_os = "windows"))]
    {
        #[cfg(target_os = "macos")]
        let mut cmd = {
            let mut c = Command::new("pbcopy");
            c.env("LANG", "en_US.UTF-8");
            c
        };
        #[cfg(not(target_os = "macos"))]
        let mut cmd = {
            // xclip forks a child serving the selection; it must not keep
            // our pipes open
            let mut c = Command::new("xclip");
            c.args(["-i", "-selection", "clipboard"])
                .env("DISPLAY", upstream_display());
            c
        };
        let mut child = cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("cannot run {:?}: {}", cmd, e))?;
        child
            .stdin
            .take()
            .unwrap()
            .write_all(text.as_bytes())
            .map_err(|e| e.to_string())?;
        let status = child.wait().map_err(|e| e.to_string())?;
        if !status.success() {
            return Err(format!("{:?} failed: {}", cmd, status));
        }
        Ok(())
    }
}

/// Native pointer position (None: not available on this platform)
fn native_pointer() -> R<(f64, f64)> {
    #[cfg(target_os = "windows")]
    {
        use windows_sys::Win32::Foundation::POINT;
        use windows_sys::Win32::UI::WindowsAndMessaging::GetCursorPos;
        let mut pt = POINT { x: 0, y: 0 };
        if unsafe { GetCursorPos(&mut pt) } == 0 {
            return Err("GetCursorPos failed".into());
        }
        Ok((pt.x as f64, pt.y as f64))
    }
    #[cfg(target_os = "macos")]
    {
        use std::ffi::c_void;
        #[repr(C)]
        struct CGPoint {
            x: f64,
            y: f64,
        }
        #[link(name = "CoreGraphics", kind = "framework")]
        extern "C" {
            fn CGEventCreate(source: *const c_void) -> *mut c_void;
            fn CGEventGetLocation(event: *mut c_void) -> CGPoint;
        }
        #[link(name = "CoreFoundation", kind = "framework")]
        extern "C" {
            fn CFRelease(cf: *const c_void);
        }
        unsafe {
            let event = CGEventCreate(std::ptr::null());
            if event.is_null() {
                return Err("CGEventCreate failed".into());
            }
            let p = CGEventGetLocation(event);
            CFRelease(event);
            Ok((p.x, p.y))
        }
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        let out = run(Command::new("xdotool")
            .args(["getmouselocation", "--shell"])
            .env("DISPLAY", upstream_display()))?;
        let get = |key: &str| -> R<f64> {
            out.lines()
                .find_map(|l| l.strip_prefix(key))
                .and_then(|v| v.trim().parse().ok())
                .ok_or_else(|| format!("no {} in xdotool output {:?}", key, out))
        };
        Ok((get("X=")?, get("Y=")?))
    }
}

/// Native description of the window under the pointer (diagnostics)
fn native_window_under_pointer() -> String {
    #[cfg(target_os = "windows")]
    {
        use windows_sys::Win32::Foundation::POINT;
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            GetAncestor, GetClassNameW, GetCursorPos, GetWindowTextW, WindowFromPoint, GA_ROOT,
        };
        unsafe {
            let mut pt = POINT { x: 0, y: 0 };
            GetCursorPos(&mut pt);
            let hwnd = WindowFromPoint(pt);
            let top = GetAncestor(hwnd, GA_ROOT);
            let mut title = [0u16; 256];
            let n = GetWindowTextW(top, title.as_mut_ptr(), 256).max(0) as usize;
            let mut class = [0u16; 256];
            let m = GetClassNameW(top, class.as_mut_ptr(), 256).max(0) as usize;
            format!(
                "hwnd {:?} (top-level {:?}, class {:?}, title {:?}) at ({}, {})",
                hwnd,
                top,
                String::from_utf16_lossy(&class[..m]),
                String::from_utf16_lossy(&title[..n]),
                pt.x,
                pt.y
            )
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        String::from("n/a")
    }
}

/// Put the native top-level window titled `title` above every other
/// window (the Windows runner can show a console over our windows, and a
/// background process cannot take the foreground). No-op elsewhere.
fn native_raise(title: &str) {
    #[cfg(target_os = "windows")]
    {
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            FindWindowW, SetWindowPos, HWND_TOPMOST, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE,
        };
        let wide: Vec<u16> = title.encode_utf16().chain(std::iter::once(0)).collect();
        unsafe {
            let hwnd = FindWindowW(std::ptr::null(), wide.as_ptr());
            assert!(hwnd != 0, "no native window titled {:?}", title);
            SetWindowPos(
                hwnd,
                HWND_TOPMOST,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
            );
        }
    }
    #[cfg(not(target_os = "windows"))]
    let _ = title;
}

/// Click button 1 natively at the current pointer position. Err: native
/// input injection unavailable on this platform (reason)
fn native_click() -> R<()> {
    #[cfg(target_os = "windows")]
    {
        use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
            SendInput, INPUT, INPUT_0, INPUT_MOUSE, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP,
            MOUSEINPUT,
        };
        let input = |flags| INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dx: 0,
                    dy: 0,
                    mouseData: 0,
                    dwFlags: flags,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        };
        let inputs = [input(MOUSEEVENTF_LEFTDOWN), input(MOUSEEVENTF_LEFTUP)];
        let sent = unsafe {
            SendInput(
                inputs.len() as u32,
                inputs.as_ptr(),
                std::mem::size_of::<INPUT>() as i32,
            )
        };
        if sent != inputs.len() as u32 {
            return Err(format!("SendInput injected {} of 2 events", sent));
        }
        Ok(())
    }
    #[cfg(target_os = "macos")]
    {
        // Posting synthetic clicks (CGEventPost) needs the Accessibility
        // permission, which the CI runner's terminal does not have (and
        // which cannot be granted non-interactively): without it the
        // events are silently dropped
        Err("CGEventPost needs the Accessibility permission".into())
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        run(Command::new("xdotool")
            .args(["click", "1"])
            .env("DISPLAY", upstream_display()))
        .map(|_| ())
    }
}

// ---------------------------------------------------------------------
// 1. Clipboard bridge
// ---------------------------------------------------------------------

/// Answer a SelectionRequest for the text `text` as an X owner would
fn answer_selection_request(c: &mut Conn, ev: &[u8], text: &str, atoms: &ClipAtoms) {
    let time = u32_at(ev, 4);
    let requestor = u32_at(ev, 12);
    let selection = u32_at(ev, 16);
    let target = u32_at(ev, 20);
    let mut property = u32_at(ev, 24);
    if property == 0 {
        property = target;
    }
    println!(
        "  SelectionRequest: requestor 0x{:x}, target {}, property {}",
        requestor, target, property
    );
    let (type_, format, data): (u32, u8, Vec<u8>) = if target == atoms.targets {
        let list = [atoms.targets, atoms.utf8, ATOM_STRING, atoms.text];
        (
            ATOM_ATOM,
            32,
            list.iter().flat_map(|a| a.to_le_bytes()).collect(),
        )
    } else if target == atoms.utf8 || target == atoms.text || target == atoms.text_plain_utf8 {
        (atoms.utf8, 8, text.as_bytes().to_vec())
    } else if target == ATOM_STRING {
        let latin1 = text
            .chars()
            .map(|c| if (c as u32) < 256 { c as u8 } else { b'?' })
            .collect();
        (ATOM_STRING, 8, latin1)
    } else {
        (0, 0, Vec::new())
    };
    if type_ != 0 {
        let units = data.len() / (format as usize / 8);
        let body = Body::new()
            .u32(requestor)
            .u32(property)
            .u32(type_)
            .u8(format)
            .bytes(&[0, 0, 0])
            .u32(units as u32)
            .bytes(&data);
        c.send(CHANGE_PROPERTY, 0, body);
    } else {
        property = 0;
    }
    let event = Body::new()
        .u8(SELECTION_NOTIFY)
        .u8(0)
        .u16(0)
        .u32(time)
        .u32(requestor)
        .u32(selection)
        .u32(target)
        .u32(property)
        .bytes(&[0; 8]);
    let body = Body::new().u32(requestor).u32(0).bytes(&event.0);
    c.send(SEND_EVENT, 0, body);
}

struct ClipAtoms {
    clipboard: u32,
    targets: u32,
    utf8: u32,
    text: u32,
    text_plain_utf8: u32,
}

/// ConvertSelection(CLIPBOARD, UTF8_STRING) into a property of `window`:
/// Ok(None) if the owner refused
fn convert_clipboard(c: &mut Conn, window: u32, atoms: &ClipAtoms, prop: u32) -> R<Option<String>> {
    let body = Body::new()
        .u32(window)
        .u32(atoms.clipboard)
        .u32(atoms.utf8)
        .u32(prop)
        .u32(0);
    c.send(CONVERT_SELECTION, 0, body);
    // The conversion races with the bridge taking the selection over: it
    // can still reach us as the owner, answer (with nothing) then
    let deadline = Instant::now() + Duration::from_secs(15);
    let ev = loop {
        let ev = c
            .wait_event(deadline.saturating_duration_since(Instant::now()), |e| {
                (e[0] & 0x7f == SELECTION_NOTIFY && u32_at(e, 8) == window)
                    || e[0] & 0x7f == SELECTION_REQUEST
            })
            .ok_or("no SelectionNotify within 15 s")?;
        if ev[0] & 0x7f == SELECTION_REQUEST {
            answer_selection_request(c, &ev, "", atoms);
        } else {
            break ev;
        }
    };
    if u32_at(&ev, 20) == 0 {
        return Ok(None);
    }
    let body = Body::new()
        .u32(window)
        .u32(prop)
        .u32(0) // AnyPropertyType
        .u32(0)
        .u32(1 << 20);
    let r = c.call(GET_PROPERTY, 1, body, "GetProperty");
    let type_ = u32_at(&r, 8);
    let len = u32_at(&r, 16) as usize;
    let data = &r[32..32 + len];
    if type_ == atoms.utf8 {
        Ok(Some(String::from_utf8_lossy(data).into_owned()))
    } else if type_ == ATOM_STRING {
        Ok(Some(data.iter().map(|&b| b as char).collect()))
    } else {
        Err(format!("selection data of unexpected type {}", type_))
    }
}

fn unique_text(tag: &str) -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .subsec_nanos();
    format!(
        "x11anywhere {} {}-{} h\u{e9}llo \u{2713}",
        tag,
        std::process::id(),
        nanos
    )
}

#[test]
fn clipboard_bridge() {
    let mut c = Conn::connect();
    let atoms = ClipAtoms {
        clipboard: c.intern_atom("CLIPBOARD"),
        targets: c.intern_atom("TARGETS"),
        utf8: c.intern_atom("UTF8_STRING"),
        text: c.intern_atom("TEXT"),
        text_plain_utf8: c.intern_atom("text/plain;charset=utf-8"),
    };
    let prop = c.intern_atom("X11A_TEST_SELECTION");
    let window = c.create_window(20, 20, 100, 60, 0xFFFFFF, PROPERTY_CHANGE_MASK);

    // (a) X client owns CLIPBOARD -> native clipboard
    let text = unique_text("X-to-native");
    println!("(a) X owner -> native clipboard: {:?}", text);
    let body = Body::new().u32(window).u32(atoms.clipboard).u32(0);
    c.checked(SET_SELECTION_OWNER, 0, body, "SetSelectionOwner");
    let r = c.call(
        GET_SELECTION_OWNER,
        0,
        Body::new().u32(atoms.clipboard),
        "GetSelectionOwner",
    );
    assert_eq!(
        u32_at(&r, 8),
        window,
        "GetSelectionOwner after SetSelectionOwner"
    );
    // Give the bridge time to offer the selection natively
    let settle = Instant::now() + Duration::from_millis(1500);
    while Instant::now() < settle {
        if let Some(ev) = c.wait_event(Duration::from_millis(50), |e| {
            e[0] & 0x7f == SELECTION_REQUEST
        }) {
            answer_selection_request(&mut c, &ev, &text, &atoms);
        }
    }
    // Read the native clipboard while serving the conversions it causes
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut last = String::new();
    loop {
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(native_clipboard_get());
        });
        let result = loop {
            if let Ok(r) = rx.try_recv() {
                break Some(r);
            }
            if Instant::now() > deadline {
                break None;
            }
            if let Some(ev) = c.wait_event(Duration::from_millis(50), |e| {
                e[0] & 0x7f == SELECTION_REQUEST
            }) {
                answer_selection_request(&mut c, &ev, &text, &atoms);
            }
        };
        match result {
            None => panic!(
                "(a) reading the native clipboard did not finish within 20 s \
                 (the X owner's text was never delivered); last read {:?}",
                last
            ),
            Some(Ok(got)) if got == text => break,
            Some(Ok(got)) => last = got,
            Some(Err(e)) => last = format!("error: {}", e),
        }
        assert!(
            Instant::now() < deadline,
            "(a) native clipboard holds {:?}, expected the X owner's {:?}",
            last,
            text
        );
        std::thread::sleep(Duration::from_millis(250));
    }
    println!("(a) PASS: the native clipboard holds the X owner's text");

    // (b) native clipboard -> X client ConvertSelection
    let text = unique_text("native-to-X");
    println!("(b) native clipboard -> X: {:?}", text);
    native_clipboard_set(&text)
        .unwrap_or_else(|e| panic!("(b) setting the native clipboard: {}", e));
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        // Any request for our old ownership is refused (we lost it)
        while let Some(ev) = c.wait_event(Duration::ZERO, |e| e[0] & 0x7f == SELECTION_REQUEST) {
            answer_selection_request(&mut c, &ev, "", &atoms);
        }
        let got = convert_clipboard(&mut c, window, &atoms, prop);
        if let Ok(Some(t)) = &got {
            if *t == text {
                break;
            }
        }
        assert!(
            Instant::now() < deadline,
            "(b) ConvertSelection(CLIPBOARD, UTF8_STRING) gives {:?}, expected the native {:?}",
            got,
            text
        );
        std::thread::sleep(Duration::from_millis(300));
    }
    let r = c.call(
        GET_SELECTION_OWNER,
        0,
        Body::new().u32(atoms.clipboard),
        "GetSelectionOwner",
    );
    assert_ne!(
        u32_at(&r, 8),
        window,
        "(b) the X client still owns CLIPBOARD after a native copy"
    );
    println!("(b) PASS: ConvertSelection returns the native clipboard text");
    c.assert_no_errors("clipboard bridge");
}

// ---------------------------------------------------------------------
// 2. WarpPointer / QueryPointer
// ---------------------------------------------------------------------

#[test]
fn warp_pointer() {
    let mut c = Conn::connect();
    let window = c.create_window(150, 120, 240, 160, 0xC0C0C0, EXPOSURE_MASK);
    c.map_and_wait(window);
    let (ox, oy) = c.translate_to_root(window);
    println!("window origin on the root: ({}, {})", ox, oy);

    let mut native = Vec::new();
    for (x, y) in [(20i16, 20i16), (180, 110), (60, 40)] {
        c.warp(window, x, y);
        c.sync();
        // Native motion caused by the warp comes back as events: the
        // position must survive it
        std::thread::sleep(Duration::from_millis(500));
        c.sync();
        let (rx, ry, wx, wy) = c.query_pointer(window);
        println!(
            "warp to ({}, {}): QueryPointer root ({}, {}) window ({}, {})",
            x, y, rx, ry, wx, wy
        );
        assert_eq!(
            (wx, wy),
            (x, y),
            "QueryPointer window position after WarpPointer"
        );
        assert_eq!(
            (rx, ry),
            (ox + x, oy + y),
            "QueryPointer root position after WarpPointer"
        );
        let r = c.call(QUERY_POINTER, 0, Body::new().u32(c.root), "QueryPointer");
        assert_eq!(
            u32_at(&r, 12),
            window,
            "QueryPointer child of the root (reply {:?})",
            &r[..32]
        );
        let p = native_pointer().unwrap_or_else(|e| panic!("native pointer position: {}", e));
        println!("  native pointer: ({}, {})", p.0, p.1);
        native.push(((x, y), p));
    }
    // The native pointer moved by the same amounts (whatever the mapping
    // of root coordinates to native ones, frames included)
    let ((x0, y0), (nx0, ny0)) = native[0];
    for &((x, y), (nx, ny)) in &native[1..] {
        let (dx, dy) = ((x - x0) as f64, (y - y0) as f64);
        assert!(
            ((nx - nx0) - dx).abs() <= 1.0 && ((ny - ny0) - dy).abs() <= 1.0,
            "native pointer moved by ({}, {}), expected ({}, {})",
            nx - nx0,
            ny - ny0,
            dx,
            dy
        );
    }
    println!("PASS: WarpPointer moves the server and native pointers");
    c.assert_no_errors("warp pointer");
}

// ---------------------------------------------------------------------
// 3. Fonts and text
// ---------------------------------------------------------------------

struct FontInfo {
    ascent: i16,
    descent: i16,
    min_char: u16,
    max_width: i16,
    widths: Vec<i16>,
}

impl FontInfo {
    fn width_of(&self, ch: u8) -> i16 {
        let i = (ch as u16).wrapping_sub(self.min_char) as usize;
        self.widths.get(i).copied().unwrap_or(self.max_width)
    }
}

fn open_font(c: &mut Conn, name: &str) -> Result<u32, XError> {
    let id = c.new_id();
    let body = Body::new()
        .u32(id)
        .u16(name.len() as u16)
        .u16(0)
        .bytes(name.as_bytes());
    let seq = c.send(OPEN_FONT, 0, body);
    match c.error_of(seq) {
        Some(e) => Err(e),
        None => Ok(id),
    }
}

fn query_font(c: &mut Conn, font: u32, name: &str) -> FontInfo {
    let r = c.call(QUERY_FONT, 0, Body::new().u32(font), "QueryFont");
    let n_props = u16_at(&r, 46) as usize;
    let n_chars = u32_at(&r, 56) as usize;
    let chars = 60 + n_props * 8;
    let info = FontInfo {
        ascent: i16_at(&r, 52),
        descent: i16_at(&r, 54),
        min_char: u16_at(&r, 40),
        max_width: i16_at(&r, 24 + 4),
        widths: (0..n_chars)
            .map(|i| i16_at(&r, chars + i * 12 + 4))
            .collect(),
    };
    println!(
        "  {:?}: ascent {} descent {} chars {}..={} ({} char infos) max width {}",
        name,
        info.ascent,
        info.descent,
        info.min_char,
        u16_at(&r, 42),
        n_chars,
        info.max_width
    );
    assert!(info.ascent > 0, "{:?}: font ascent {}", name, info.ascent);
    assert!(
        info.descent > 0,
        "{:?}: font descent {}",
        name,
        info.descent
    );
    assert!(
        info.max_width > 0,
        "{:?}: max width {}",
        name,
        info.max_width
    );
    for ch in b"AZaz09 Hx" {
        assert!(
            info.width_of(*ch) > 0,
            "{:?}: width of {:?} is {}",
            name,
            *ch as char,
            info.width_of(*ch)
        );
    }
    info
}

/// Draw `text` with ImageText8 at (10, 10 + ascent) of `drawable` (cleared
/// to green) in blue on yellow, and check the text box; returns the
/// number of glyph (ink) pixels in it
fn check_image_text(c: &mut Conn, drawable: u32, font: u32, info: &FontInfo, what: &str) -> usize {
    const GREEN: u32 = 0x00FF00;
    const YELLOW: u32 = 0xFFFF00;
    const BLUE: u32 = 0x0000FF;
    let text = b"Hello X11 text";
    let gc = c.create_gc(drawable);
    c.fill_rect(drawable, gc, GREEN, (0, 0, 400, 80));
    // Foreground, Background, Font
    c.change_gc(gc, &[(0x4, BLUE), (0x8, YELLOW), (0x4000, font)]);
    let (x, y) = (10i16, 10 + info.ascent);
    let body = Body::new().u32(drawable).u32(gc).i16(x).i16(y).bytes(text);
    c.checked(IMAGE_TEXT8, text.len() as u8, body, "ImageText8");
    c.sync();
    std::thread::sleep(Duration::from_millis(200));
    let width: i16 = text.iter().map(|&ch| info.width_of(ch)).sum();
    let height = info.ascent + info.descent;
    let pixels = c.get_image(drawable, x, 10, width as u16, height as u16);
    let near = |p: u32, q: u32| {
        let d = |s: u32| ((p >> s) & 0xFF).abs_diff((q >> s) & 0xFF);
        d(16) + d(8) + d(0) < 60
    };
    let total = pixels.len();
    let green = pixels.iter().filter(|&&p| near(p, GREEN)).count();
    let yellow = pixels.iter().filter(|&&p| near(p, YELLOW)).count();
    let ink = total - green - yellow;
    println!(
        "  {}: text box {}x{}: {} background (yellow), {} ink, {} untouched (green)",
        what, width, height, yellow, ink, green
    );
    assert!(
        green * 20 <= total,
        "{}: {} of {} pixels of the ImageText8 box were not painted",
        what,
        green,
        total
    );
    assert!(
        yellow * 4 >= total,
        "{}: only {} of {} pixels of the ImageText8 box have the background color",
        what,
        yellow,
        total
    );
    assert!(
        ink >= 20,
        "{}: only {} glyph pixels in the ImageText8 box",
        what,
        ink
    );
    ink
}

#[test]
fn fonts_and_text() {
    let mut c = Conn::connect();
    let mut fonts = Vec::new();
    for name in [
        "fixed",
        "-misc-fixed-medium-r-normal--13-120-75-75-c-80-iso8859-1",
        "-*-helvetica-medium-r-normal--12-*-*-*-*-*-iso8859-1",
        "-*-courier-bold-r-*-*-14-*-*-*-*-*-*-*",
    ] {
        match open_font(&mut c, name) {
            Ok(id) => fonts.push((id, name)),
            Err(e) => panic!("OpenFont {:?} failed: {}", name, e),
        }
    }
    // A name no font has: BadName, as from any X server (clients then
    // fall back themselves); the connection stays usable
    let missing = "-nosuchfoundry-nosuchfamily-medium-r-normal--13-*-*-*-*-*-iso8859-1";
    match open_font(&mut c, missing) {
        Err(e) if e.code == BAD_NAME => println!("  {:?}: BadName as expected", missing),
        Err(e) => panic!("OpenFont {:?}: expected BadName, got {}", missing, e),
        Ok(_) => panic!("OpenFont {:?} succeeded for a font nobody has", missing),
    }

    let infos: Vec<(u32, &str, FontInfo)> = fonts
        .iter()
        .map(|&(id, name)| (id, name, query_font(&mut c, id, name)))
        .collect();

    let pixmap = c.create_pixmap(400, 80);
    let window = c.create_window(60, 60, 400, 80, 0x00FF00, EXPOSURE_MASK);
    c.map_and_wait(window);
    for (id, name, info) in &infos {
        let _ = check_image_text(&mut c, pixmap, *id, info, &format!("pixmap, {:?}", name));
        let _ = check_image_text(&mut c, window, *id, info, &format!("window, {:?}", name));
    }
    println!("PASS: fonts open, have metrics and draw text");
    c.assert_no_errors("fonts and text");
}

/// ListFonts: at most `max` names matching `pattern`
fn list_fonts(c: &mut Conn, pattern: &str, max: u16) -> Vec<String> {
    let body = Body::new()
        .u16(max)
        .u16(pattern.len() as u16)
        .bytes(pattern.as_bytes());
    let r = c.call(LIST_FONTS, 0, body, "ListFonts");
    let count = u16_at(&r, 8) as usize;
    let mut names = Vec::with_capacity(count);
    let mut at = 32;
    for _ in 0..count {
        let Some(&len) = r.get(at) else { break };
        let end = (at + 1 + len as usize).min(r.len());
        names.push(String::from_utf8_lossy(&r[at + 1..end]).into_owned());
        at = end;
    }
    names
}

/// Width of the background box ImageText8 draws for `n` spaces at
/// (10, 10 + ascent) of `drawable` (cleared to green): the run of
/// background pixels from x = 10 along the middle row of the box
fn drawn_box_width(c: &mut Conn, drawable: u32, font: u32, info: &FontInfo, n: usize) -> usize {
    const GREEN: u32 = 0x00FF00;
    const YELLOW: u32 = 0xFFFF00;
    let gc = c.create_gc(drawable);
    c.fill_rect(drawable, gc, GREEN, (0, 0, 400, 80));
    c.change_gc(gc, &[(0x4, 0x0000FF), (0x8, YELLOW), (0x4000, font)]);
    let text = vec![b' '; n];
    let (x, y) = (10i16, 10 + info.ascent);
    let body = Body::new().u32(drawable).u32(gc).i16(x).i16(y).bytes(&text);
    c.checked(IMAGE_TEXT8, text.len() as u8, body, "ImageText8");
    c.sync();
    let row_y = 10 + (info.ascent + info.descent) / 2;
    let row = c.get_image(drawable, 0, row_y, 400, 1);
    row[x as usize..]
        .iter()
        .take_while(|&&p| {
            let d = |s: u32| ((p >> s) & 0xFF).abs_diff((YELLOW >> s) & 0xFF);
            d(16) + d(8) + d(0) < 60
        })
        .count()
}

/// Fields of an XLFD name (foundry first), if it is a full one
fn xlfd_fields(name: &str) -> Option<Vec<&str>> {
    let fields: Vec<&str> = name.strip_prefix('-')?.split('-').collect();
    (fields.len() == 14).then_some(fields)
}

/// Fonts are served as their XLFD names say: character cells as wide as
/// the average width field, the pixel size (ascent + descent) asked for,
/// bold heavier than medium; the name ListFonts gives for a pattern
/// describes the font the pattern opens; QueryFont widths are those drawn.
#[test]
fn font_name_fields() {
    let mut c = Conn::connect();
    let pixmap = c.create_pixmap(400, 80);
    // (name, cell width the font must have)
    let cases: [(&str, Option<i16>); 6] = [
        ("fixed", Some(6)),
        (
            "-misc-fixed-medium-r-normal--13-120-75-75-c-80-iso8859-1",
            Some(8),
        ),
        (
            "-misc-fixed-bold-r-normal--13-120-75-75-c-80-iso8859-1",
            Some(8),
        ),
        (
            "-misc-fixed-medium-r-semicondensed--13-120-75-75-c-60-iso8859-1",
            Some(6),
        ),
        ("-misc-fixed-medium-r-normal--20-*-*-*-*-*-iso8859-1", None),
        ("-*-courier-bold-r-*-*-14-*-*-*-*-*-*-*", None),
    ];
    let mut ink: HashMap<&str, usize> = HashMap::new();
    for (name, cell) in cases {
        let id =
            open_font(&mut c, name).unwrap_or_else(|e| panic!("OpenFont {:?} failed: {}", name, e));
        let info = query_font(&mut c, id, name);
        // The name a pattern opens is its first ListFonts match: its
        // fields must describe the font served
        let listed = list_fonts(&mut c, name, 1);
        println!("  {:?}: listed as {:?}", name, listed);
        let mut want_cell = cell;
        let mut want_pixels = None;
        if let Some(fields) = listed.first().and_then(|n| xlfd_fields(n)) {
            let spacing = fields[10].to_ascii_lowercase();
            let average: i16 = fields[11].parse().unwrap_or(0);
            if (spacing == "c" || spacing == "m") && average > 0 {
                let from_name = (average + 5) / 10;
                if let Some(cell) = cell {
                    assert_eq!(
                        cell, from_name,
                        "{:?}: listed as {:?}, average width {} for a {}-pixel cell",
                        name, listed[0], average, cell
                    );
                }
                want_cell = Some(from_name);
            }
            want_pixels = fields[6].parse::<i16>().ok().filter(|&p| p > 0);
        }
        if let Some(cell) = want_cell {
            for ch in 0x20u8..0x7f {
                assert_eq!(
                    info.width_of(ch),
                    cell,
                    "{:?}: QueryFont width of {:?} is {}, the cells are {} pixels",
                    name,
                    ch as char,
                    info.width_of(ch),
                    cell
                );
            }
            let n = 14;
            let drawn = drawn_box_width(&mut c, pixmap, id, &info, n);
            println!(
                "  {:?}: {} cells drawn {} pixels wide (cell {})",
                name, n, drawn, cell
            );
            assert_eq!(
                drawn,
                n * cell as usize,
                "{:?}: ImageText8 of {} characters drew a {}-pixel box, not {} cells of {} pixels",
                name,
                n,
                drawn,
                n,
                cell
            );
        }
        if let Some(pixels) = want_pixels {
            let height = info.ascent + info.descent;
            assert!(
                (height - pixels).abs() * 4 <= pixels,
                "{:?}: ascent + descent {} for a {}-pixel font",
                name,
                height,
                pixels
            );
        }
        ink.insert(
            name,
            check_image_text(&mut c, pixmap, id, &info, &format!("{:?}", name)),
        );
    }
    // The 20-pixel font: ascent + descent within 25% of 20
    let name = "-misc-fixed-medium-r-normal--20-*-*-*-*-*-iso8859-1";
    let id = open_font(&mut c, name).unwrap();
    let info = query_font(&mut c, id, name);
    let height = info.ascent + info.descent;
    assert!(
        (15..=25).contains(&height),
        "{:?}: ascent + descent is {}",
        name,
        height
    );
    // Bold draws more ink than medium
    let medium = ink["-misc-fixed-medium-r-normal--13-120-75-75-c-80-iso8859-1"];
    let bold = ink["-misc-fixed-bold-r-normal--13-120-75-75-c-80-iso8859-1"];
    println!("  ink pixels: medium {}, bold {}", medium, bold);
    assert!(
        bold > medium,
        "bold font drew {} glyph pixels, medium {}",
        bold,
        medium
    );
    println!("PASS: fonts are served as their names say");
    c.assert_no_errors("font name fields");
}

// ---------------------------------------------------------------------
// 4. SHAPE
// ---------------------------------------------------------------------

const SHAPE_SET: u8 = 0;
const SHAPE_BOUNDING: u8 = 0;
const SHAPE_INPUT: u8 = 2;

fn shape_rectangles(
    c: &mut Conn,
    major: u8,
    window: u32,
    kind: u8,
    rects: &[(i16, i16, u16, u16)],
) {
    let mut body = Body::new()
        .u8(SHAPE_SET)
        .u8(kind)
        .u8(0) // Unsorted
        .u8(0)
        .u32(window)
        .i16(0)
        .i16(0);
    for &(x, y, w, h) in rects {
        body = body.i16(x).i16(y).u16(w).u16(h);
    }
    c.checked(major, 1, body, "ShapeRectangles");
}

fn shape_get_rectangles(
    c: &mut Conn,
    major: u8,
    window: u32,
    kind: u8,
) -> Vec<(i16, i16, u16, u16)> {
    let body = Body::new().u32(window).u8(kind).bytes(&[0, 0, 0]);
    let r = c.call(major, 8, body, "ShapeGetRectangles");
    let n = u32_at(&r, 8) as usize;
    (0..n)
        .map(|i| {
            let o = 32 + i * 8;
            (
                i16_at(&r, o),
                i16_at(&r, o + 2),
                u16_at(&r, o + 4),
                u16_at(&r, o + 6),
            )
        })
        .collect()
}

fn covers(rects: &[(i16, i16, u16, u16)], x: i32, y: i32) -> bool {
    rects.iter().any(|&(rx, ry, w, h)| {
        let (rx, ry) = (rx as i32, ry as i32);
        x >= rx && y >= ry && x < rx + w as i32 && y < ry + h as i32
    })
}

#[test]
fn shape() {
    let mut c = Conn::connect();
    let major = c.extension("SHAPE").expect("SHAPE extension missing");

    // Bounding shape round trip
    let window = c.create_window(80, 80, 200, 120, 0x808080, EXPOSURE_MASK);
    c.map_and_wait(window);
    let shape = [(0, 0, 50, 50), (60, 0, 40, 30), (20, 70, 100, 20)];
    shape_rectangles(&mut c, major, window, SHAPE_BOUNDING, &shape);
    let r = c.call(major, 5, Body::new().u32(window), "ShapeQueryExtents");
    let extents = (
        i16_at(&r, 12),
        i16_at(&r, 14),
        u16_at(&r, 16),
        u16_at(&r, 18),
    );
    println!("bounding shaped {}, extents {:?}", r[8], extents);
    assert_eq!(r[8], 1, "ShapeQueryExtents: window not bounding-shaped");
    assert_eq!(
        extents,
        (0, 0, 120, 90),
        "ShapeQueryExtents bounding extents"
    );
    let got = shape_get_rectangles(&mut c, major, window, SHAPE_BOUNDING);
    println!("bounding rectangles: {:?}", got);
    for y in -2..100 {
        for x in -2..130 {
            assert_eq!(
                covers(&got, x, y),
                covers(&shape, x, y),
                "ShapeGetRectangles {:?} differs from the shape set {:?} at ({}, {})",
                got,
                shape,
                x,
                y
            );
        }
    }
    // Empty input shape round trip
    shape_rectangles(&mut c, major, window, SHAPE_INPUT, &[]);
    let got = shape_get_rectangles(&mut c, major, window, SHAPE_INPUT);
    assert!(got.is_empty(), "empty input shape reads back as {:?}", got);
    c.assert_no_errors("shape requests");
    println!("PASS: SHAPE bounding / input regions round-trip");

    // Click-through: B (on top of A) lets clicks through once its input
    // shape is empty
    let a = c.create_window(
        300,
        200,
        320,
        240,
        0x4040C0,
        EXPOSURE_MASK | BUTTON_PRESS_MASK,
    );
    c.map_and_wait(a);
    let b = c.create_window(
        360,
        260,
        160,
        100,
        0xC04040,
        EXPOSURE_MASK | BUTTON_PRESS_MASK,
    );
    c.map_and_wait(b);
    let (title_a, title_b) = (
        format!("x11anywhere test A {}", std::process::id()),
        format!("x11anywhere test B {}", std::process::id()),
    );
    c.set_title(a, &title_a);
    c.set_title(b, &title_b);
    c.sync();
    native_raise(&title_a);
    native_raise(&title_b);
    std::thread::sleep(Duration::from_millis(300));
    c.warp(b, 80, 50);
    c.sync();
    std::thread::sleep(Duration::from_millis(500));
    c.drain_events();
    let press_window = |c: &mut Conn| {
        c.wait_event(Duration::from_secs(5), |e| e[0] & 0x7f == BUTTON_PRESS)
            .map(|e| u32_at(&e, 12))
    };
    println!("under the pointer: {}", native_window_under_pointer());
    match native_click() {
        Err(reason) => {
            println!("SKIP click-through injection: {}", reason);
            shape_rectangles(&mut c, major, b, SHAPE_INPUT, &[]);
        }
        Ok(()) => {
            // Control: without an input shape B gets the click
            let got = press_window(&mut c);
            assert_eq!(
                got,
                Some(b),
                "native click on window B (0x{:x}) before shaping: ButtonPress went to {:?} \
                 (A is 0x{:x})",
                b,
                got,
                a
            );
            std::thread::sleep(Duration::from_millis(300));
            shape_rectangles(&mut c, major, b, SHAPE_INPUT, &[]);
            c.sync();
            // Move a little, as a user would before clicking
            c.warp(b, 70, 45);
            c.sync();
            std::thread::sleep(Duration::from_millis(500));
            c.drain_events();
            println!("under the pointer: {}", native_window_under_pointer());
            native_click().expect("second native click");
            let got = press_window(&mut c);
            assert_eq!(
                got,
                Some(a),
                "native click on input-shaped-empty window B (0x{:x}): ButtonPress should go \
                 to A (0x{:x}) below, went to {:?}",
                b,
                a,
                got
            );
            println!("PASS: a click on an empty input shape reaches the window below");
        }
    }
    c.assert_no_errors("shape click-through");
}

// ---------------------------------------------------------------------
// 5. Drawing readback
// ---------------------------------------------------------------------

/// Fill rectangles on `drawable` and read them back exactly
fn check_fill_readback(c: &mut Conn, drawable: u32, what: &str) {
    let gc = c.create_gc(drawable);
    let rects: [(u32, i16, i16, u16, u16); 4] = [
        (0xFF0000, 10, 10, 30, 20),
        (0x00FF00, 50, 10, 25, 25),
        (0x0000FF, 10, 40, 40, 15),
        (0x123456, 60, 45, 20, 10),
    ];
    c.fill_rect(drawable, gc, 0xFFFFFF, (0, 0, 100, 70));
    for &(color, x, y, w, h) in &rects {
        c.fill_rect(drawable, gc, color, (x, y, w, h));
    }
    c.sync();
    std::thread::sleep(Duration::from_millis(200));
    let pixels = c.get_image(drawable, 0, 0, 100, 70);
    let mut bad = Vec::new();
    for y in 0..70i16 {
        for x in 0..100i16 {
            let expected = rects
                .iter()
                .find(|&&(_, rx, ry, w, h)| {
                    x >= rx && y >= ry && x < rx + w as i16 && y < ry + h as i16
                })
                .map_or(0xFFFFFF, |r| r.0);
            let got = pixels[y as usize * 100 + x as usize];
            if got != expected {
                bad.push((x, y, got, expected));
            }
        }
    }
    assert!(
        bad.is_empty(),
        "{}: {} pixels differ, first (x, y, got, expected): {:x?}",
        what,
        bad.len(),
        &bad[..bad.len().min(10)]
    );
    println!("  {}: all 7000 pixels as drawn", what);
}

#[test]
fn drawing_readback() {
    let mut c = Conn::connect();
    println!(
        "screen {}x{}, root 0x{:x}, visual 0x{:x}, depth {}",
        c.screen_width, c.screen_height, c.root, c.root_visual, c.root_depth
    );
    let pixmap = c.create_pixmap(100, 70);
    check_fill_readback(&mut c, pixmap, "pixmap");
    let window = c.create_window(40, 40, 100, 70, 0xFFFFFF, EXPOSURE_MASK);
    c.map_and_wait(window);
    check_fill_readback(&mut c, window, "window");
    println!("PASS: GetImage returns the filled rectangles");
    c.assert_no_errors("drawing readback");
}
