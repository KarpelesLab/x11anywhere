//! Core X11 server implementation
//!
//! This module contains the main server logic, including window management,
//! resource tracking, event dispatching, and client session management.

// Allow dead code for now - skeleton implementation not yet integrated
#![allow(dead_code)]

mod border;
mod client;
pub mod clipboard;
pub mod dispatch;
pub mod extensions;
mod inferiors;
mod keyboard;
pub mod listener;
mod root;
pub mod text;
pub mod warp;

use crate::backend::region::{Area, Rect};
use crate::backend::{
    Backend, BackendCursor, BackendGC, BackendWindow, CursorColor, StandardCursor,
};
use crate::backend::{CharInfo, FontMetrics};
use crate::protocol::*;
use crate::resources::ResourceTracker;
use crate::security::SecurityPolicy;
use std::collections::HashMap;
use std::error::Error;

/// Extension information
#[derive(Debug, Clone)]
pub struct ExtensionInfo {
    pub major_opcode: u8,
    pub first_event: u8,
    pub first_error: u8,
}

/// Property value stored on a window
#[derive(Debug, Clone)]
pub struct PropertyValue {
    /// The type of the property (an atom)
    pub type_: Atom,
    /// The format (8, 16, or 32 bits per element)
    pub format: u8,
    /// The raw data
    pub data: Vec<u8>,
}

/// Selection ownership info
#[derive(Debug, Clone)]
pub struct SelectionInfo {
    /// The window that owns this selection
    pub owner: Window,
    /// Timestamp when ownership was acquired (last-change time)
    pub time: u32,
    /// Client that owns the selection (0 = none / server)
    pub client: u32,
}

/// An open font
#[derive(Debug, Clone)]
pub struct FontInfo {
    /// Font name as opened
    pub name: String,
    /// Metrics of the font the backend renders it with (QueryFont data),
    /// computed on first use ([`Server::font_metrics`]): OpenFont does not
    /// need them, and measuring a native font can take a while
    pub metrics: Option<std::sync::Arc<FontMetrics>>,
}

/// Window metadata for event dispatching and geometry queries
#[derive(Debug, Clone)]
pub struct WindowInfo {
    /// Window width in pixels
    pub width: u16,
    /// Window height in pixels
    pub height: u16,
    /// Window x position
    pub x: i16,
    /// Window y position
    pub y: i16,
    /// Border width
    pub border_width: u16,
    /// Union of all clients' event masks on this window (all-event-masks)
    pub event_mask: u32,
    /// Parent window
    pub parent: Window,
    /// Client that created the window (0 = server, e.g. the root window)
    pub owner: u32,
    /// Window class (InputOutput / InputOnly)
    pub class: WindowClass,
    /// Whether the window is mapped (it is viewable only if all ancestors are mapped too)
    pub mapped: bool,
    /// override-redirect attribute
    pub override_redirect: bool,
    /// do-not-propagate-mask attribute
    pub do_not_propagate_mask: u32,
    /// Per-client event selections: client id -> event mask
    pub client_masks: HashMap<u32, u32>,
    /// bit-gravity attribute
    pub bit_gravity: u8,
    /// win-gravity attribute
    pub win_gravity: u8,
    /// backing-store attribute (0=NotUseful, 1=WhenMapped, 2=Always)
    pub backing_store: u8,
    /// save-under attribute
    pub save_under: bool,
    /// Colormap attribute
    pub colormap: u32,
    /// border-pixel attribute (None until set)
    pub border_pixel: Option<u32>,
    /// border-pixmap attribute: the pixmap the border tile was copied from
    /// (None = pixel border)
    pub border_pixmap: Option<u32>,
    /// background-pixel / background-pixmap attribute
    pub background: border::BackgroundAttr,
}

impl WindowInfo {
    /// Create window metadata with X11 default attributes
    pub fn new(parent: Window, x: i16, y: i16, width: u16, height: u16, border_width: u16) -> Self {
        WindowInfo {
            width,
            height,
            x,
            y,
            border_width,
            event_mask: 0,
            parent,
            owner: 0,
            class: WindowClass::InputOutput,
            mapped: false,
            override_redirect: false,
            do_not_propagate_mask: 0,
            client_masks: HashMap::new(),
            bit_gravity: 0,
            win_gravity: 1,
            backing_store: 0,
            save_under: false,
            colormap: 0x20,
            border_pixel: None,
            border_pixmap: None,
            background: border::BackgroundAttr::None,
        }
    }

    /// Recompute the all-event-masks union from the per-client selections
    pub fn recompute_event_mask(&mut self) {
        self.event_mask = self.client_masks.values().fold(0, |acc, m| acc | m);
    }
}

/// Pixmap metadata for geometry queries
#[derive(Debug, Clone)]
pub struct PixmapInfo {
    /// Pixmap width in pixels
    pub width: u16,
    /// Pixmap height in pixels
    pub height: u16,
    /// Pixmap depth
    pub depth: u8,
}

/// Metrics used when the backend knows no font at all: an 8x16 cell
/// monospace font (the built-in software font's cell)
fn fallback_font_metrics() -> FontMetrics {
    let mut m = FontMetrics::uniform(0, 255, CharInfo::new(0, 8, 8, 12, 4), 12, 4);
    m.properties = crate::backend::fontmetrics::FontDescription {
        foundry: "misc",
        family: "fixed",
        weight: "medium",
        slant: "r",
        pixel_size: 16,
        resolution: 75,
        spacing: 'c',
        average_width: 8,
        registry: "iso8859",
        encoding: "1",
    }
    .properties(12, 4);
    m
}

/// `v + d`, saturated to the i16 range
fn shift(v: i16, d: i32) -> i16 {
    (v as i32 + d).clamp(i16::MIN as i32, i16::MAX as i32) as i16
}

/// Where a drawing request lands (see `Server::draw_target`)
struct DrawTarget {
    drawable: crate::backend::BackendDrawable,
    /// Offset added to the request coordinates
    dx: i32,
    dy: i32,
    /// GC to draw with instead of the request's (redirected windows)
    gc: Option<BackendGC>,
}

impl DrawTarget {
    fn x(&self, x: i16) -> i16 {
        shift(x, self.dx)
    }

    fn y(&self, y: i16) -> i16 {
        shift(y, self.dy)
    }

    fn points<'a>(&self, points: &'a [Point]) -> std::borrow::Cow<'a, [Point]> {
        if self.dx == 0 && self.dy == 0 {
            return std::borrow::Cow::Borrowed(points);
        }
        points
            .iter()
            .map(|p| Point::new(self.x(p.x), self.y(p.y)))
            .collect()
    }

    fn rectangles<'a>(&self, rects: &'a [Rectangle]) -> std::borrow::Cow<'a, [Rectangle]> {
        if self.dx == 0 && self.dy == 0 {
            return std::borrow::Cow::Borrowed(rects);
        }
        rects
            .iter()
            .map(|r| Rectangle {
                x: self.x(r.x),
                y: self.y(r.y),
                ..*r
            })
            .collect()
    }

    fn arcs<'a>(&self, arcs: &'a [Arc]) -> std::borrow::Cow<'a, [Arc]> {
        if self.dx == 0 && self.dy == 0 {
            return std::borrow::Cow::Borrowed(arcs);
        }
        arcs.iter()
            .map(|a| Arc {
                x: self.x(a.x),
                y: self.y(a.y),
                ..*a
            })
            .collect()
    }
}

/// The main X11 server
pub struct Server {
    /// The display backend
    backend: Box<dyn Backend>,

    /// Window mapping: X11 Window ID -> Backend Window
    windows: HashMap<Window, BackendWindow>,

    /// Reverse window mapping: Backend Window -> X11 Window ID (for event routing)
    backend_to_x11: HashMap<BackendWindow, Window>,

    /// Window metadata: X11 Window ID -> WindowInfo
    window_info: HashMap<Window, WindowInfo>,

    /// GC mapping: X11 GContext ID -> Backend GC
    gcs: HashMap<GContext, BackendGC>,

    /// GC depth: the depth of the drawable each GC was created for
    gc_depths: HashMap<GContext, u8>,

    /// Pixmap mapping: X11 Pixmap ID -> Backend pixmap ID
    pixmaps: HashMap<u32, usize>,

    /// Pixmap dimensions: X11 Pixmap ID -> PixmapInfo
    pixmap_info: HashMap<u32, PixmapInfo>,

    /// RENDER pictures, glyph sets and alpha-pixmap contents
    render: extensions::render::RenderState,

    /// Root window
    root_window: Window,

    /// Root backend window
    root_backend_window: Option<BackendWindow>,

    /// Contents of the root window (see `root.rs`)
    root: root::RootBacking,

    /// Next resource ID to allocate
    next_resource_id: u32,

    /// Atom name -> ID mapping
    atom_names: HashMap<String, Atom>,

    /// Atom ID -> name mapping (reverse lookup)
    atom_ids: HashMap<Atom, String>,

    /// Next atom ID to allocate (predefined atoms use 1-68)
    next_atom_id: u32,

    /// Extension name -> info mapping
    extensions: HashMap<String, ExtensionInfo>,

    /// Open fonts and the font metrics cache
    fonts: text::FontRegistry,

    /// Window properties: Window -> (Property Atom -> PropertyValue)
    properties: HashMap<Window, HashMap<Atom, PropertyValue>>,

    /// Selection ownership: Selection Atom -> SelectionInfo
    selections: HashMap<Atom, SelectionInfo>,

    /// Resource tracker for all clients
    resource_tracker: ResourceTracker,

    /// Security policy
    security_policy: SecurityPolicy,

    /// Currently focused window
    focused_window: Window,

    /// Focus revert-to mode (0=None, 1=PointerRoot, 2=Parent)
    focus_revert_to: u8,

    /// Cursor mapping: X11 cursor ID -> BackendCursor
    cursors: HashMap<u32, BackendCursor>,

    /// Last known pointer X position
    last_pointer_x: i16,

    /// Last known pointer Y position
    last_pointer_y: i16,

    /// Last known window the pointer is in
    last_pointer_window: Window,

    /// Root position of the last native pointer warp, until the next
    /// backend motion (its echo is ignored)
    pending_warp: Option<(i16, i16)>,

    /// Stacking order of children per parent (bottom-most first)
    children: HashMap<Window, Vec<Window>>,

    /// Per-client queues of encoded 32-byte events awaiting delivery
    client_events: HashMap<u32, Vec<Vec<u8>>>,

    /// Currently connected clients
    live_clients: std::collections::HashSet<u32>,

    /// Clients that were killed via KillClient and must disconnect
    killed_clients: std::collections::HashSet<u32>,

    /// Close-down mode per client (0=Destroy, 1=RetainPermanent, 2=RetainTemporary)
    close_down_modes: HashMap<u32, u8>,

    /// Disconnected clients whose resources were retained: client id -> close-down mode
    retained_clients: HashMap<u32, u8>,

    /// Active pointer grab (explicit, passive or implicit)
    pointer_grab: Option<dispatch::ActiveGrab>,

    /// Active keyboard grab (explicit or passive)
    keyboard_grab: Option<dispatch::ActiveGrab>,

    /// Passive button grabs (GrabButton)
    button_grabs: Vec<dispatch::PassiveGrab>,

    /// Passive key grabs (GrabKey)
    key_grabs: Vec<dispatch::PassiveGrab>,

    /// Last known pointer button/modifier state (SETofKEYBUTMASK)
    pointer_state: u16,

    /// Focus saved when a native top-level lost focus, restored when it regains it
    focus_saved: HashMap<Window, Window>,

    /// Server start instant (for server timestamps)
    start_instant: std::time::Instant,

    /// Most recent timestamp seen (backend events or server clock)
    last_time: u32,
    /// State of the extensions implemented in `extensions`
    ext: extensions::ExtState,

    /// Keyboard layout (core keyboard + modifier mapping), from the backend
    keyboard: crate::backend::KeyboardLayout,

    /// Logical key state (QueryKeymap bit vector)
    keys_down: [u8; 32],

    /// Synchronous-grab freeze state and queued device events
    sync: dispatch::SyncState,

    /// Window that received the last PointerMotionHint MotionNotify
    motion_hint_window: Window,

    /// Cursor visibility last pushed to the backend (XFIXES Hide/ShowCursor)
    cursor_visible: bool,

    /// (client, window) pairs where window isolation is lifted: the
    /// requestor windows of selection conversions sent to that client
    isolation_grants: std::collections::HashSet<(u32, Window)>,

    /// Native clipboard bridge state
    clipboard: clipboard::ClipboardBridge,
}

impl Server {
    /// Create a new server with the given backend
    pub fn new(mut backend: Box<dyn Backend>) -> Result<Self, Box<dyn Error + Send + Sync>> {
        // Initialize backend
        backend.init()?;
        let keyboard = backend.keyboard_layout().unwrap_or_default();

        // Create root window. The ID must not collide with the special values
        // PointerRoot/InputFocus (1) and PointerWindow/None (0).
        let root_window = Window::new(dispatch::ROOT_WINDOW_ID);

        let mut server = Server {
            backend,
            windows: HashMap::new(),
            backend_to_x11: HashMap::new(),
            window_info: HashMap::new(),
            gcs: HashMap::new(),
            gc_depths: HashMap::new(),
            pixmaps: HashMap::new(),
            pixmap_info: HashMap::new(),
            render: Default::default(),
            root_window,
            root_backend_window: None,
            root: root::RootBacking::default(),
            next_resource_id: 0x200, // Start after reserved IDs
            atom_names: HashMap::new(),
            atom_ids: HashMap::new(),
            next_atom_id: 69, // Predefined atoms use 1-68
            extensions: HashMap::new(),
            fonts: text::FontRegistry::default(),
            properties: HashMap::new(),
            selections: HashMap::new(),
            resource_tracker: ResourceTracker::new(),
            security_policy: SecurityPolicy::default(),
            focused_window: dispatch::POINTER_ROOT,
            focus_revert_to: 1, // PointerRoot
            cursors: HashMap::new(),
            last_pointer_x: 0,
            last_pointer_y: 0,
            last_pointer_window: root_window,
            pending_warp: None,
            children: HashMap::new(),
            client_events: HashMap::new(),
            live_clients: std::collections::HashSet::new(),
            killed_clients: std::collections::HashSet::new(),
            close_down_modes: HashMap::new(),
            retained_clients: HashMap::new(),
            pointer_grab: None,
            keyboard_grab: None,
            button_grabs: Vec::new(),
            key_grabs: Vec::new(),
            pointer_state: 0,
            focus_saved: HashMap::new(),
            start_instant: std::time::Instant::now(),
            last_time: 0,
            ext: extensions::ExtState::default(),
            keyboard,
            keys_down: [0; 32],
            sync: dispatch::SyncState::default(),
            motion_hint_window: Window::NONE,
            cursor_visible: true,
            isolation_grants: std::collections::HashSet::new(),
            clipboard: clipboard::ClipboardBridge::default(),
        };
        server.keyboard_changed();

        // Root window metadata: always mapped, covers the whole screen
        let screen = server.get_screen_info();
        let mut root_info = WindowInfo::new(Window::NONE, 0, 0, screen.width, screen.height, 0);
        root_info.mapped = true;
        server.window_info.insert(root_window, root_info);
        server.init_root_backing();

        // Register predefined atoms
        server.init_predefined_atoms();

        // Register common extensions
        server.init_extensions();
        extensions::init(&mut server);

        Ok(server)
    }

    /// Initialize predefined atoms (from X11 protocol spec)
    fn init_predefined_atoms(&mut self) {
        // Most commonly used predefined atoms
        let predefined = vec![
            (1, "PRIMARY"),
            (2, "SECONDARY"),
            (3, "ARC"),
            (4, "ATOM"),
            (5, "BITMAP"),
            (6, "CARDINAL"),
            (7, "COLORMAP"),
            (8, "CURSOR"),
            (9, "CUT_BUFFER0"),
            (10, "CUT_BUFFER1"),
            (11, "CUT_BUFFER2"),
            (12, "CUT_BUFFER3"),
            (13, "CUT_BUFFER4"),
            (14, "CUT_BUFFER5"),
            (15, "CUT_BUFFER6"),
            (16, "CUT_BUFFER7"),
            (17, "DRAWABLE"),
            (18, "FONT"),
            (19, "INTEGER"),
            (20, "PIXMAP"),
            (21, "POINT"),
            (22, "RECTANGLE"),
            (23, "RESOURCE_MANAGER"),
            (24, "RGB_COLOR_MAP"),
            (25, "RGB_BEST_MAP"),
            (26, "RGB_BLUE_MAP"),
            (27, "RGB_DEFAULT_MAP"),
            (28, "RGB_GRAY_MAP"),
            (29, "RGB_GREEN_MAP"),
            (30, "RGB_RED_MAP"),
            (31, "STRING"),
            (32, "VISUALID"),
            (33, "WINDOW"),
            (34, "WM_COMMAND"),
            (35, "WM_HINTS"),
            (36, "WM_CLIENT_MACHINE"),
            (37, "WM_ICON_NAME"),
            (38, "WM_ICON_SIZE"),
            (39, "WM_NAME"),
            (40, "WM_NORMAL_HINTS"),
            (41, "WM_SIZE_HINTS"),
            (42, "WM_ZOOM_HINTS"),
            (43, "MIN_SPACE"),
            (44, "NORM_SPACE"),
            (45, "MAX_SPACE"),
            (46, "END_SPACE"),
            (47, "SUPERSCRIPT_X"),
            (48, "SUPERSCRIPT_Y"),
            (49, "SUBSCRIPT_X"),
            (50, "SUBSCRIPT_Y"),
            (51, "UNDERLINE_POSITION"),
            (52, "UNDERLINE_THICKNESS"),
            (53, "STRIKEOUT_ASCENT"),
            (54, "STRIKEOUT_DESCENT"),
            (55, "ITALIC_ANGLE"),
            (56, "X_HEIGHT"),
            (57, "QUAD_WIDTH"),
            (58, "WEIGHT"),
            (59, "POINT_SIZE"),
            (60, "RESOLUTION"),
            (61, "COPYRIGHT"),
            (62, "NOTICE"),
            (63, "FONT_NAME"),
            (64, "FAMILY_NAME"),
            (65, "FULL_NAME"),
            (66, "CAP_HEIGHT"),
            (67, "WM_CLASS"),
            (68, "WM_TRANSIENT_FOR"),
        ];

        for (id, name) in predefined {
            let atom = Atom::new(id);
            self.atom_names.insert(name.to_string(), atom);
            self.atom_ids.insert(atom, name.to_string());
        }
    }

    /// Get the root window
    pub fn root_window(&self) -> Window {
        self.root_window
    }

    /// Get screen info from the backend
    pub fn get_screen_info(&self) -> crate::backend::ScreenInfo {
        self.backend
            .get_screen_info()
            .unwrap_or(crate::backend::ScreenInfo {
                width: 1920,
                height: 1080,
                width_mm: 508,
                height_mm: 285,
                root_visual: VisualID::new(0x21),
                root_depth: 24,
                white_pixel: 0xffffff,
                black_pixel: 0x000000,
            })
    }

    /// Allocate a new resource ID
    pub fn allocate_id(&mut self) -> u32 {
        let id = self.next_resource_id;
        self.next_resource_id += 1;
        id
    }

    /// Intern an atom (register a name)
    /// Returns existing atom if already registered, or creates a new one
    pub fn intern_atom(&mut self, name: &str, only_if_exists: bool) -> Option<Atom> {
        // Check if atom already exists
        if let Some(&atom) = self.atom_names.get(name) {
            return Some(atom);
        }

        // If only_if_exists is true, return None (atom 0)
        if only_if_exists {
            return None;
        }

        // Allocate new atom
        let atom_id = self.next_atom_id;
        self.next_atom_id += 1;
        let atom = Atom::new(atom_id);

        // Register in both directions
        self.atom_names.insert(name.to_string(), atom);
        self.atom_ids.insert(atom, name.to_string());

        Some(atom)
    }

    /// Get atom name by ID
    pub fn get_atom_name(&self, atom: Atom) -> Option<&str> {
        self.atom_ids.get(&atom).map(|s| s.as_str())
    }

    /// Change a property on a window
    ///
    /// mode: 0=Replace, 1=Prepend, 2=Append. Generates PropertyNotify(NewValue)
    /// to clients selecting PropertyChangeMask on the window.
    /// Returns Err(X11 error code) on failure (BadMatch for a type/format mismatch
    /// on Prepend/Append, BadValue for a bad mode/format, BadWindow).
    pub fn change_property(
        &mut self,
        window: Window,
        property: Atom,
        type_: Atom,
        format: u8,
        mode: u8,
        data: Vec<u8>,
    ) -> Result<(), u8> {
        if !self.window_info.contains_key(&window) {
            return Err(dispatch::error_code::BAD_WINDOW);
        }
        if !matches!(format, 8 | 16 | 32) || mode > 2 {
            return Err(dispatch::error_code::BAD_VALUE);
        }
        let window_props = self.properties.entry(window).or_default();

        match (mode, window_props.get_mut(&property)) {
            (1, Some(existing)) | (2, Some(existing)) => {
                if existing.type_ != type_ || existing.format != format {
                    return Err(dispatch::error_code::BAD_MATCH);
                }
                if mode == 1 {
                    let mut new_data = data;
                    new_data.extend_from_slice(&existing.data);
                    existing.data = new_data;
                } else {
                    existing.data.extend_from_slice(&data);
                }
            }
            _ => {
                window_props.insert(
                    property,
                    PropertyValue {
                        type_,
                        format,
                        data,
                    },
                );
            }
        }

        self.send_property_notify(window, property, dispatch::PROPERTY_NEW_VALUE);
        self.sync_window_title(window, property);
        Ok(())
    }

    /// Pass the window's title to the backend when WM_NAME or _NET_WM_NAME
    /// changes. _NET_WM_NAME (UTF-8) takes precedence over WM_NAME, which is
    /// Latin-1 unless typed UTF8_STRING.
    fn sync_window_title(&mut self, window: Window, property: Atom) {
        const WM_NAME: u32 = 39;
        const STRING: u32 = 31;
        let net_wm_name = self.intern_atom("_NET_WM_NAME", true).map(|a| a.0);
        if property.0 != WM_NAME && Some(property.0) != net_wm_name {
            return;
        }
        let Some(&backend_window) = self.windows.get(&window) else {
            return;
        };
        let props = self.properties.get(&window);
        let get = |id: u32| {
            props
                .and_then(|p| p.get(&Atom(id)))
                .filter(|v| v.format == 8)
        };
        let title = if let Some(v) = net_wm_name.and_then(get) {
            String::from_utf8_lossy(&v.data).into_owned()
        } else if let Some(v) = get(WM_NAME) {
            if v.type_.0 == STRING {
                v.data.iter().map(|&b| b as char).collect()
            } else {
                String::from_utf8_lossy(&v.data).into_owned()
            }
        } else {
            String::new()
        };
        let title: String = title.chars().filter(|&c| c != '\0').collect();
        if let Err(e) = self.backend.set_window_title(backend_window, &title) {
            log::debug!("set_window_title failed: {}", e);
        }
    }

    /// Get a property from a window (no side effects)
    ///
    /// Returns None if the property doesn't exist
    pub fn get_property(
        &self,
        window: Window,
        property: Atom,
        _type_: Option<Atom>,
        _long_offset: u32,
        _long_length: u32,
        _delete: bool,
    ) -> Option<&PropertyValue> {
        self.properties.get(&window)?.get(&property)
    }

    /// Delete a property from a window
    ///
    /// Generates PropertyNotify(Deleted) if the property existed.
    pub fn delete_property(&mut self, window: Window, property: Atom) {
        let existed = self
            .properties
            .get_mut(&window)
            .map(|props| props.remove(&property).is_some())
            .unwrap_or(false);
        if existed {
            self.send_property_notify(window, property, dispatch::PROPERTY_DELETED);
            self.sync_window_title(window, property);
        }
    }

    /// List all properties on a window
    pub fn list_properties(&self, window: Window) -> Vec<Atom> {
        self.properties
            .get(&window)
            .map(|props| props.keys().copied().collect())
            .unwrap_or_default()
    }

    /// Get the current owner of a selection
    ///
    /// Returns Window(0) if no owner is set.
    pub fn get_selection_owner(&self, selection: Atom) -> Window {
        self.selections
            .get(&selection)
            .map(|s| s.owner)
            .unwrap_or(Window::new(0))
    }

    /// Initialize common X11 extensions
    fn init_extensions(&mut self) {
        // SHAPE extension (non-rectangular windows)
        self.extensions.insert(
            "SHAPE".to_string(),
            ExtensionInfo {
                major_opcode: 129,
                first_event: 64, // ShapeNotify
                first_error: 0,
            },
        );

        // MIT-SHM extension (shared memory, SysV IPC: Unix only)
        #[cfg(unix)]
        self.extensions.insert(
            "MIT-SHM".to_string(),
            ExtensionInfo {
                major_opcode: 130,
                first_event: 65, // ShmCompletion
                first_error: 128,
            },
        );

        // XInputExtension (XI 2.3; XI 1.x uses 17 events and 5 errors)
        self.extensions.insert(
            "XInputExtension".to_string(),
            ExtensionInfo {
                major_opcode: extensions::XI_MAJOR,
                first_event: extensions::XI_EVENT_BASE,
                first_error: extensions::XI_ERROR_BASE,
            },
        );

        // XTEST extension (synthetic input)
        self.extensions.insert(
            "XTEST".to_string(),
            ExtensionInfo {
                major_opcode: extensions::XTEST_MAJOR,
                first_event: 0,
                first_error: 0,
            },
        );

        // BIG-REQUESTS extension (allows requests larger than 256KB)
        self.extensions.insert(
            "BIG-REQUESTS".to_string(),
            ExtensionInfo {
                major_opcode: 133,
                first_event: 0,
                first_error: 0,
            },
        );

        // SYNC extension (synchronization primitives)
        self.extensions.insert(
            "SYNC".to_string(),
            ExtensionInfo {
                major_opcode: 134,
                first_event: 83,  // CounterNotify, AlarmNotify
                first_error: 129, // 128 is MIT-SHM's BadShmSeg
            },
        );

        // XKEYBOARD extension (advanced keyboard input)
        self.extensions.insert(
            "XKEYBOARD".to_string(),
            ExtensionInfo {
                major_opcode: 135,
                first_event: 85,
                first_error: 137,
            },
        );

        // XFIXES extension (misc fixes and features)
        self.extensions.insert(
            "XFIXES".to_string(),
            ExtensionInfo {
                major_opcode: 138,
                first_event: 87, // SelectionNotify, CursorNotify
                first_error: 140,
            },
        );

        // RENDER extension (anti-aliased rendering)
        self.extensions.insert(
            "RENDER".to_string(),
            ExtensionInfo {
                major_opcode: 139,
                first_event: 0, // No events
                first_error: 142,
            },
        );

        // RANDR extension (screen configuration)
        self.extensions.insert(
            "RANDR".to_string(),
            ExtensionInfo {
                major_opcode: 140,
                first_event: 89, // RRScreenChangeNotify, etc.
                first_error: 147,
            },
        );

        // COMPOSITE extension (off-screen rendering)
        self.extensions.insert(
            "Composite".to_string(),
            ExtensionInfo {
                major_opcode: 142,
                first_event: 0, // No events
                first_error: 0, // No errors
            },
        );

        // DAMAGE extension (damage tracking)
        self.extensions.insert(
            "DAMAGE".to_string(),
            ExtensionInfo {
                major_opcode: 143,
                first_event: 91, // DamageNotify
                first_error: 152,
            },
        );
    }

    /// Query extension by name
    pub fn query_extension(&self, name: &str) -> Option<ExtensionInfo> {
        self.extensions.get(name).cloned()
    }

    /// List all registered extensions
    pub fn list_extensions(&self) -> Vec<String> {
        self.extensions.keys().cloned().collect()
    }

    /// Register a new client and return its ID
    pub fn register_client(&mut self) -> u32 {
        let client_id = self.resource_tracker.register_client();
        self.live_clients.insert(client_id);
        self.close_down_modes.remove(&client_id);
        self.killed_clients.remove(&client_id);
        client_id
    }

    /// Unregister a client and generate cleanup requests
    pub fn unregister_client(&mut self, client_id: u32) -> Vec<crate::resources::CleanupRequest> {
        self.resource_tracker.unregister_client(client_id)
    }

    /// Resource ID base handed to a client in the connection setup.
    ///
    /// Each client gets a distinct 21-bit range so XIDs of different clients
    /// never collide. Client 1 gets 0x02000000 (historical value).
    pub fn resource_id_base_for(client_id: u32) -> u32 {
        ((client_id + 15) & 0xFF) << 21
    }

    /// Mask for client-chosen resource IDs (see `resource_id_base_for`)
    pub const RESOURCE_ID_MASK: u32 = 0x001F_FFFF;

    /// Whether the client was killed by KillClient and must be disconnected
    pub fn is_client_killed(&self, client_id: u32) -> bool {
        self.killed_clients.contains(&client_id)
    }

    /// Record the close-down mode of a client (SetCloseDownMode)
    pub fn set_close_down_mode(&mut self, client_id: u32, mode: u8) {
        self.close_down_modes.insert(client_id, mode);
    }

    /// Get the close-down mode of a client (0=Destroy by default)
    pub fn close_down_mode(&self, client_id: u32) -> u8 {
        self.close_down_modes.get(&client_id).copied().unwrap_or(0)
    }

    /// Handle a client connection closing.
    ///
    /// Releases selections, grabs and event selections of the client. Its
    /// resources are destroyed unless the close-down mode is RetainPermanent
    /// or RetainTemporary (and the client was not killed), in which case they
    /// are kept until a KillClient request targets them.
    pub fn disconnect_client(&mut self, client_id: u32) {
        self.ext.client_disconnected(client_id);
        extensions::client_gone(self, client_id);
        self.sync_cursor_visibility();
        self.isolation_grants.retain(|(c, _)| *c != client_id);
        self.release_client_state(client_id);
        let mode = self.close_down_modes.remove(&client_id).unwrap_or(0);
        let killed = self.killed_clients.remove(&client_id);
        if mode != 0 && !killed {
            log::info!(
                "Client {} disconnected with close-down mode {}, retaining resources",
                client_id,
                mode
            );
            self.retained_clients.insert(client_id, mode);
        } else {
            self.cleanup_client_resources(client_id);
        }
    }

    /// Destroy every resource created by a client
    pub fn cleanup_client_resources(&mut self, client_id: u32) {
        extensions::render::client_gone(self, client_id);
        let cleanup_requests = self.unregister_client(client_id);
        log::info!(
            "Client {}: {} cleanup requests to process",
            client_id,
            cleanup_requests.len()
        );
        for request in cleanup_requests {
            match request {
                crate::resources::CleanupRequest::DestroyWindow(window) => {
                    if let Err(e) = self.destroy_window(window) {
                        log::warn!("Failed to cleanup window 0x{:x}: {}", window.id().0, e);
                    }
                }
                crate::resources::CleanupRequest::FreePixmap(pixmap) => {
                    if let Err(e) = self.free_pixmap(pixmap.id().0) {
                        log::warn!("Failed to cleanup pixmap 0x{:x}: {}", pixmap.id().0, e);
                    }
                }
                crate::resources::CleanupRequest::FreeGC(gc) => {
                    self.gcs.remove(&gc);
                    self.gc_depths.remove(&gc);
                }
                crate::resources::CleanupRequest::CloseFont(font) => {
                    self.close_font(font);
                }
                crate::resources::CleanupRequest::FreeCursor(cursor) => {
                    if let Err(e) = self.free_cursor(cursor) {
                        log::warn!("Failed to cleanup cursor 0x{:x}: {}", cursor, e);
                    }
                }
                crate::resources::CleanupRequest::FreeColormap(_) => {
                    // TrueColor colormaps have no server-side state
                }
            }
        }
    }

    /// KillClient: forcibly close the client owning `resource`.
    ///
    /// resource 0 (AllTemporary) destroys the resources of all clients that
    /// disconnected in RetainTemporary mode. Returns Err(BadValue) if no
    /// client owns the resource.
    pub fn kill_client(&mut self, resource: u32) -> Result<(), u8> {
        if resource == 0 {
            let temporary: Vec<u32> = self
                .retained_clients
                .iter()
                .filter(|(_, &mode)| mode == 2)
                .map(|(&c, _)| c)
                .collect();
            for client in temporary {
                self.retained_clients.remove(&client);
                self.cleanup_client_resources(client);
            }
            return Ok(());
        }

        let owner = self.resource_owner(resource);
        match owner {
            Some(client) if self.retained_clients.remove(&client).is_some() => {
                self.cleanup_client_resources(client);
                Ok(())
            }
            Some(client) if self.live_clients.contains(&client) => {
                log::info!(
                    "KillClient: resource 0x{:x} -> disconnecting client {}",
                    resource,
                    client
                );
                self.killed_clients.insert(client);
                Ok(())
            }
            _ => Err(dispatch::error_code::BAD_VALUE),
        }
    }

    /// Find the client owning a resource ID
    pub fn resource_owner(&self, resource: u32) -> Option<u32> {
        if let Some(info) = self.window_info.get(&Window::new(resource)) {
            if info.owner != 0 {
                return Some(info.owner);
            }
        }
        if let Some(client) = self.resource_tracker.owner_of(resource) {
            return Some(client);
        }
        // Fall back to the client's resource-ID range
        let index = (resource >> 21) & 0xFF;
        if index >= 16 {
            let client = index - 15;
            if self.live_clients.contains(&client) || self.retained_clients.contains_key(&client) {
                return Some(client);
            }
        }
        None
    }

    /// Track a request for resource management
    pub fn track_request(&mut self, client_id: u32, request: &Request) {
        self.resource_tracker.track_request(client_id, request);
    }

    /// Track a window creation for cleanup when client disconnects
    pub fn track_window(&mut self, client_id: u32, window_id: u32) {
        self.resource_tracker.track_window(client_id, window_id);
    }

    /// Track a GC creation for cleanup when client disconnects
    pub fn track_gc(&mut self, client_id: u32, gc_id: u32) {
        self.resource_tracker.track_gc(client_id, gc_id);
    }

    /// Track a pixmap creation for cleanup when client disconnects
    pub fn track_pixmap(&mut self, client_id: u32, pixmap_id: u32) {
        self.resource_tracker.track_pixmap(client_id, pixmap_id);
    }

    /// Track a font opening for cleanup when client disconnects
    pub fn track_font(&mut self, client_id: u32, font_id: u32) {
        self.resource_tracker.track_font(client_id, font_id);
    }

    /// Track a cursor creation for cleanup when client disconnects
    pub fn track_cursor(&mut self, client_id: u32, cursor_id: u32) {
        self.resource_tracker.track_cursor(client_id, cursor_id);
    }

    /// Get the security policy
    pub fn security_policy(&self) -> &SecurityPolicy {
        &self.security_policy
    }

    /// Set a new security policy
    pub fn set_security_policy(&mut self, policy: SecurityPolicy) {
        self.security_policy = policy;
    }

    /// Apply security policy checks and resource limits to a parsed request,
    /// then record it for resource tracking.
    ///
    /// The wire-level dispatcher (`listener.rs`) executes requests itself and
    /// enforces the same policy through `check_request_policy` (pre-dispatch
    /// errors) and inside the grab / SendEvent handlers; this entry point
    /// serves callers that work with parsed `Request` values.
    pub fn handle_request(
        &mut self,
        client_id: u32,
        request: &Request,
    ) -> Result<(), Box<dyn Error + Send + Sync>> {
        self.check_security_policy(client_id, request)?;
        if matches!(request, Request::CreateWindow(_) | Request::CreatePixmap(_)) {
            self.check_resource_limits(client_id)?;
        }
        self.resource_tracker.track_request(client_id, request);
        Ok(())
    }

    /// Check if a parsed request violates the security policy
    fn check_security_policy(
        &self,
        client_id: u32,
        request: &Request,
    ) -> Result<(), Box<dyn Error + Send + Sync>> {
        match request {
            Request::GetImage(req)
                if self.screen_capture_denied(client_id, req.drawable.id().get()) =>
            {
                Err(format!(
                    "Client {} denied screen capture of drawable 0x{:x}",
                    client_id,
                    req.drawable.id().get()
                )
                .into())
            }
            _ => Ok(()),
        }
    }

    /// Has the client reached the window limit of the security policy?
    pub fn window_limit_reached(&self, client_id: u32) -> bool {
        let max = self.security_policy.max_windows_per_client;
        max > 0 && self.resource_tracker.get_resource_counts(client_id).windows >= max
    }

    /// Check if client has exceeded resource limits
    fn check_resource_limits(&self, client_id: u32) -> Result<(), Box<dyn Error + Send + Sync>> {
        let counts = self.resource_tracker.get_resource_counts(client_id);

        // Check window limit
        if self.security_policy.max_windows_per_client > 0
            && counts.windows >= self.security_policy.max_windows_per_client
        {
            return Err(format!(
                "Client {} exceeded maximum windows limit ({})",
                client_id, self.security_policy.max_windows_per_client
            )
            .into());
        }

        // Check pixmap limit
        if self.security_policy.max_pixmaps_per_client > 0
            && counts.pixmaps >= self.security_policy.max_pixmaps_per_client
        {
            return Err(format!(
                "Client {} exceeded maximum pixmaps limit ({})",
                client_id, self.security_policy.max_pixmaps_per_client
            )
            .into());
        }

        Ok(())
    }

    /// Get window info (dimensions, event_mask, etc.)
    pub fn get_window_info(&self, window: Window) -> Option<&WindowInfo> {
        self.window_info.get(&window)
    }

    /// Get the current input focus
    pub fn get_input_focus(&self) -> (Window, u8) {
        (self.focused_window, self.focus_revert_to)
    }

    /// Clear an area of a window (ClearArea): paint it with the window
    /// background (the backend leaves it alone for background None) and,
    /// with `exposures`, send Expose for it. A zero width / height extends
    /// the area to the window's right / bottom edge.
    pub fn clear_area(
        &mut self,
        window: Window,
        x: i16,
        y: i16,
        width: u16,
        height: u16,
        exposures: bool,
    ) -> Result<(), Box<dyn Error + Send + Sync>> {
        let Some(info) = self.window_info.get(&window) else {
            return Ok(());
        };
        let (ww, wh) = (info.width as i32, info.height as i32);
        let (x0, y0) = (x as i32, y as i32);
        let x1 = if width == 0 { ww } else { x0 + width as i32 };
        let y1 = if height == 0 { wh } else { y0 + height as i32 };
        // Limit to the window interior
        let (cx0, cy0) = (x0.max(0), y0.max(0));
        let (cx1, cy1) = (x1.min(ww), y1.min(wh));
        if cx1 <= cx0 || cy1 <= cy0 {
            return Ok(());
        }
        let (w, h) = ((cx1 - cx0) as u16, (cy1 - cy0) as u16);
        if window == self.root_window {
            self.paint_root_background(cx0 as i16, cy0 as i16, w, h);
            self.backend.flush()?;
        } else if !extensions::composite::clear_area(self, window, cx0 as i16, cy0 as i16, w, h) {
            // (redirected windows are cleared in their backing pixmap)
            if let Some(&backend_window) = self.windows.get(&window) {
                self.backend
                    .clear_area(backend_window, cx0 as i16, cy0 as i16, w, h)?;
                self.backend.flush()?;
            }
        }
        if exposures && self.is_viewable(window) {
            let event = dispatch::encode_expose_event(window, cx0 as u16, cy0 as u16, w, h, 0);
            self.deliver_to_selectors(window, dispatch::event_mask::EXPOSURE, event);
        }
        Ok(())
    }

    /// Free a graphics context
    pub fn free_gc(&mut self, gc: GContext) {
        self.gc_depths.remove(&gc);
        if self.gcs.remove(&gc).is_some() {
            log::debug!("Freed GC 0x{:x}", gc.id().get());
        } else {
            log::warn!("FreeGC: GC 0x{:x} not found", gc.id().get());
        }
    }

    /// Create a cursor from a standard cursor shape and store it
    pub fn create_cursor_from_standard(
        &mut self,
        cursor_id: u32,
        shape: StandardCursor,
    ) -> Result<(), Box<dyn Error + Send + Sync>> {
        let backend_cursor = self.backend.create_standard_cursor(shape)?;
        self.cursors.insert(cursor_id, backend_cursor);
        log::debug!(
            "Created cursor 0x{:x} -> backend {:?}",
            cursor_id,
            backend_cursor
        );
        Ok(())
    }

    /// Create a cursor from a cursor-font glyph with explicit colours
    pub fn create_glyph_cursor(
        &mut self,
        cursor_id: u32,
        shape: StandardCursor,
        foreground: CursorColor,
        background: CursorColor,
    ) -> Result<(), Box<dyn Error + Send + Sync>> {
        let backend_cursor = self
            .backend
            .create_glyph_cursor(shape, foreground, background)?;
        self.cursors.insert(cursor_id, backend_cursor);
        log::debug!(
            "Created glyph cursor 0x{:x} -> backend {:?}",
            cursor_id,
            backend_cursor
        );
        Ok(())
    }

    /// Create a cursor from source/mask bitmaps (CreateCursor)
    #[allow(clippy::too_many_arguments)]
    pub fn create_pixmap_cursor(
        &mut self,
        cursor_id: u32,
        source_pixmap: u32,
        mask_pixmap: u32,
        foreground: CursorColor,
        background: CursorColor,
        x_hot: u16,
        y_hot: u16,
    ) -> Result<(), Box<dyn Error + Send + Sync>> {
        let source =
            self.pixmaps.get(&source_pixmap).copied().ok_or_else(|| {
                format!("CreateCursor: unknown source pixmap 0x{:x}", source_pixmap)
            })?;
        let mask = if mask_pixmap == 0 {
            None
        } else {
            match self.pixmaps.get(&mask_pixmap) {
                Some(&m) => Some(m),
                None => {
                    return Err(
                        format!("CreateCursor: unknown mask pixmap 0x{:x}", mask_pixmap).into(),
                    )
                }
            }
        };
        let backend_cursor = self
            .backend
            .create_pixmap_cursor(source, mask, foreground, background, x_hot, y_hot)?;
        self.cursors.insert(cursor_id, backend_cursor);
        log::debug!(
            "Created pixmap cursor 0x{:x} -> backend {:?}",
            cursor_id,
            backend_cursor
        );
        Ok(())
    }

    /// Change the colours of a cursor (RecolorCursor)
    pub fn recolor_cursor(
        &mut self,
        cursor_id: u32,
        foreground: CursorColor,
        background: CursorColor,
    ) -> Result<(), Box<dyn Error + Send + Sync>> {
        match self.cursors.get(&cursor_id) {
            Some(&backend_cursor) => {
                self.backend
                    .recolor_cursor(backend_cursor, foreground, background)
            }
            None => {
                log::warn!("RecolorCursor: cursor 0x{:x} not found", cursor_id);
                Ok(())
            }
        }
    }

    /// Store a cursor with a given backend cursor handle
    pub fn create_cursor(&mut self, cursor_id: u32, backend_cursor: BackendCursor) {
        self.cursors.insert(cursor_id, backend_cursor);
    }

    /// Free a cursor
    pub fn free_cursor(&mut self, cursor_id: u32) -> Result<(), Box<dyn Error + Send + Sync>> {
        if let Some(backend_cursor) = self.cursors.remove(&cursor_id) {
            self.backend.free_cursor(backend_cursor)?;
            log::debug!("Freed cursor 0x{:x}", cursor_id);
        }
        Ok(())
    }

    /// Set the cursor for a window using a cursor ID from the cursor map
    pub fn set_window_cursor(
        &mut self,
        window: Window,
        cursor_id: u32,
    ) -> Result<(), Box<dyn Error + Send + Sync>> {
        let backend_cursor = if cursor_id == 0 {
            BackendCursor::NONE
        } else if let Some(&cursor) = self.cursors.get(&cursor_id) {
            cursor
        } else {
            log::warn!(
                "set_window_cursor: cursor 0x{:x} not found in cursor map",
                cursor_id
            );
            return Ok(());
        };

        if let Some(&backend_window) = self.windows.get(&window) {
            self.backend
                .set_window_cursor(backend_window, backend_cursor)?;
        }
        Ok(())
    }

    /// Update the tracked pointer position
    pub fn update_pointer_position(&mut self, x: i16, y: i16, window: Window) {
        self.last_pointer_x = x;
        self.last_pointer_y = y;
        self.last_pointer_window = window;
    }

    /// Get the last known pointer position
    pub fn get_pointer_position(&self) -> (i16, i16, Window) {
        (
            self.last_pointer_x,
            self.last_pointer_y,
            self.last_pointer_window,
        )
    }

    /// Map an X11 pixmap ID to its backend pixmap handle
    pub fn backend_pixmap(&self, pixmap_id: u32) -> Option<usize> {
        self.pixmaps.get(&pixmap_id).copied()
    }

    /// Apply parsed `(bit, value)` GC values to a backend GC, resolving
    /// pixmap-valued attributes. Invalid values are logged and skipped (the
    /// remaining values are still applied).
    fn apply_gc_values(
        pixmaps: &HashMap<u32, usize>,
        backend_gc: &mut BackendGC,
        values: &[(u32, u32)],
    ) {
        let resolve = |id: u32| {
            let resolved = pixmaps.get(&id).copied();
            if resolved.is_none() && id != 0 {
                log::warn!("GC references unknown pixmap 0x{:x}", id);
            }
            resolved
        };
        for &(bit, value) in values {
            if let Err(e) = backend_gc.apply_value(bit, value, &resolve) {
                log::warn!("Ignoring GC value: {}", e);
            }
        }
    }

    /// Create a graphics context from a parsed CreateGC value list
    pub fn create_gc(
        &mut self,
        gc: GContext,
        drawable: Drawable,
        values: &[(u32, u32)],
    ) -> Result<(), Box<dyn Error + Send + Sync>> {
        let mut backend_gc = BackendGC::default();
        Self::apply_gc_values(&self.pixmaps, &mut backend_gc, values);
        self.gcs.insert(gc, backend_gc);
        match self.drawable_depth(drawable.id().get()) {
            Some(depth) => self.gc_depths.insert(gc, depth),
            None => self.gc_depths.remove(&gc),
        };
        Ok(())
    }

    /// Change GC attributes from a parsed ChangeGC value list
    pub fn change_gc(
        &mut self,
        gc: GContext,
        values: &[(u32, u32)],
    ) -> Result<(), Box<dyn Error + Send + Sync>> {
        if let Some(backend_gc) = self.gcs.get_mut(&gc) {
            Self::apply_gc_values(&self.pixmaps, backend_gc, values);
        } else {
            log::warn!("ChangeGC: GC 0x{:x} not found", gc.id().get());
        }
        Ok(())
    }

    /// Get a GC's current state
    pub fn get_gc(&self, gc: GContext) -> Option<&BackendGC> {
        self.gcs.get(&gc)
    }

    /// Set the dash list of a GC (SetDashes)
    pub fn set_gc_dashes(
        &mut self,
        gc: GContext,
        dash_offset: u16,
        dashes: &[u8],
    ) -> Result<(), Box<dyn Error + Send + Sync>> {
        match self.gcs.get_mut(&gc) {
            Some(backend_gc) => {
                if !backend_gc.set_dashes(dash_offset, dashes) {
                    log::warn!("SetDashes: invalid dash list {:?}", dashes);
                }
            }
            None => log::warn!("SetDashes: GC 0x{:x} not found", gc.id().get()),
        }
        Ok(())
    }

    /// Set the clip rectangles of a GC (SetClipRectangles)
    pub fn set_gc_clip_rectangles(
        &mut self,
        gc: GContext,
        clip_x_origin: i16,
        clip_y_origin: i16,
        rectangles: Vec<Rectangle>,
        ordering: u8,
    ) -> Result<(), Box<dyn Error + Send + Sync>> {
        match self.gcs.get_mut(&gc) {
            Some(backend_gc) => {
                backend_gc.set_clip_rectangles(clip_x_origin, clip_y_origin, rectangles, ordering)
            }
            None => log::warn!("SetClipRectangles: GC 0x{:x} not found", gc.id().get()),
        }
        Ok(())
    }

    /// Copy GC attributes from one GC to another
    pub fn copy_gc(
        &mut self,
        src_gc: GContext,
        dst_gc: GContext,
        value_mask: u32,
    ) -> Result<(), Box<dyn Error + Send + Sync>> {
        let src_values = if let Some(src) = self.gcs.get(&src_gc) {
            src.clone()
        } else {
            log::warn!("CopyGC: source GC 0x{:x} not found", src_gc.id().get());
            return Ok(());
        };

        if let Some(dst) = self.gcs.get_mut(&dst_gc) {
            dst.copy_from(&src_values, value_mask);
            log::debug!(
                "CopyGC: copied attributes from 0x{:x} to 0x{:x} (mask=0x{:x})",
                src_gc.id().get(),
                dst_gc.id().get(),
                value_mask
            );
        } else {
            log::warn!("CopyGC: destination GC 0x{:x} not found", dst_gc.id().get());
        }
        Ok(())
    }

    /// Where drawing into `drawable` with `gc` lands. Windows of a
    /// COMPOSITE-redirected hierarchy are drawn into their backing pixmap:
    /// the request coordinates are then offset and a GC clipped to the
    /// window's visible part of the pixmap is returned. None: the drawing
    /// is clipped away entirely.
    fn draw_target(
        &mut self,
        drawable: Drawable,
        gc: GContext,
    ) -> Result<Option<DrawTarget>, Box<dyn Error + Send + Sync>> {
        let Some(base) = self.gcs.get(&gc) else {
            return Err("Invalid GC".into());
        };
        if let Drawable::Window(w) = drawable {
            let area = if base.subwindow_mode == 1 {
                Area::IncludeInferiors
            } else {
                Area::ClipByChildren
            };
            if let Some(t) = extensions::composite::target(self, w.id().get(), area, true) {
                let base = base.clone();
                return Ok(self.redirect_gc(&base, &t).map(|g| DrawTarget {
                    drawable: crate::backend::BackendDrawable::Pixmap(t.pixmap),
                    dx: t.dx,
                    dy: t.dy,
                    gc: Some(g),
                }));
            }
            // The root backing: ClipByChildren leaves the top-level
            // windows alone
            if w == self.root_window && base.subwindow_mode == 0 {
                if let Some(t) = self.root_draw_target() {
                    let base = base.clone();
                    return Ok(self.redirect_gc(&base, &t).map(|g| DrawTarget {
                        drawable: crate::backend::BackendDrawable::Pixmap(t.pixmap),
                        dx: 0,
                        dy: 0,
                        gc: Some(g),
                    }));
                }
            }
        }
        Ok(Some(DrawTarget {
            drawable: self.get_backend_drawable(drawable)?,
            dx: 0,
            dy: 0,
            gc: None,
        }))
    }

    /// Where reading from `drawable` (GetImage, copy sources) happens: the
    /// backend drawable and the offset to add to the coordinates
    fn read_target(
        &self,
        drawable: Drawable,
    ) -> Result<(crate::backend::BackendDrawable, i32, i32), Box<dyn Error + Send + Sync>> {
        if let Drawable::Window(w) = drawable {
            let area = Area::IncludeInferiors;
            if let Some(t) = extensions::composite::target(self, w.id().get(), area, false) {
                return Ok((
                    crate::backend::BackendDrawable::Pixmap(t.pixmap),
                    t.dx,
                    t.dy,
                ));
            }
        }
        Ok((self.get_backend_drawable(drawable)?, 0, 0))
    }

    /// Source of a CopyArea/CopyPlane: the backend drawable and the
    /// position of (`x`, `y`) in it, and a temporary pixmap to release
    /// with `release_copy_source`. A window copied with an IncludeInferiors
    /// GC is read with its inferiors (the root: as the screen).
    #[allow(clippy::type_complexity)]
    fn copy_source(
        &mut self,
        drawable: Drawable,
        gc: GContext,
        x: i16,
        y: i16,
        width: u16,
        height: u16,
    ) -> Result<
        ((crate::backend::BackendDrawable, i16, i16), Option<usize>),
        Box<dyn Error + Send + Sync>,
    > {
        let inferiors = self.gcs.get(&gc).is_some_and(|g| g.subwindow_mode == 1);
        if let (true, Drawable::Window(w)) = (inferiors, drawable) {
            if let Some(temp) = self.inferiors_source(w, x, y, width, height)? {
                return Ok((
                    (crate::backend::BackendDrawable::Pixmap(temp), 0, 0),
                    Some(temp),
                ));
            }
        }
        let (src, dx, dy) = self.read_target(drawable)?;
        Ok(((src, shift(x, dx), shift(y, dy)), None))
    }

    /// Free the temporary pixmap of `copy_source`
    fn release_copy_source(
        &mut self,
        temp: Option<usize>,
    ) -> Result<(), Box<dyn Error + Send + Sync>> {
        if let Some(temp) = temp {
            self.backend.free_pixmap(temp)?;
        }
        Ok(())
    }

    /// `gc` for drawing into a backing pixmap at `t`: clip (rectangles or
    /// mask) intersected with the window's visible part, tile/stipple and
    /// clip origins offset. None: nothing remains visible.
    fn redirect_gc(
        &mut self,
        gc: &BackendGC,
        t: &extensions::composite::Retarget,
    ) -> Option<BackendGC> {
        let (cx, cy) = (
            gc.clip_x_origin as i32 + t.dx,
            gc.clip_y_origin as i32 + t.dy,
        );
        let own: Option<Vec<Rect>> = match (gc.clip_mask, &gc.clip_rectangles) {
            (Some(mask), _) => self
                .mask_region(mask)
                .map(|r| r.into_iter().map(|r| r.translate(cx, cy)).collect()),
            (None, Some(rects)) => Some(
                rects
                    .iter()
                    .map(|r| {
                        Rect::new(
                            r.x as i32 + cx,
                            r.y as i32 + cy,
                            r.width as i32,
                            r.height as i32,
                        )
                    })
                    .collect(),
            ),
            (None, None) => None,
        };
        let clip = match own {
            Some(own) => crate::backend::region::intersect_regions(&own, &t.clip),
            None => t.clip.clone(),
        };
        if clip.is_empty() {
            return None;
        }
        let mut g = gc.clone();
        g.clip_mask = None;
        g.clip_rectangles = Some(extensions::composite::to_rectangles(&clip));
        g.clip_x_origin = 0;
        g.clip_y_origin = 0;
        g.ts_x_origin = shift(g.ts_x_origin, t.dx);
        g.ts_y_origin = shift(g.ts_y_origin, t.dy);
        Some(g)
    }

    /// The set pixels of a clip-mask bitmap (backend pixmap) as rectangles
    /// (None if the bitmap is unknown or cannot be read)
    fn mask_region(&mut self, mask: usize) -> Option<Vec<Rect>> {
        let (w, h) = self
            .pixmaps
            .iter()
            .find(|(_, b)| **b == mask)
            .and_then(|(x, _)| self.pixmap_info.get(x))
            .map(|i| (i.width, i.height))?;
        let (depth, _, data) = self
            .backend
            .get_image(
                crate::backend::BackendDrawable::Pixmap(mask),
                0,
                0,
                w,
                h,
                !0,
                2,
            )
            .ok()?;
        let pixels = crate::backend::ximage::decode_image(w, h, depth, 2, &data, 1, 0)?;
        let mut out = Vec::new();
        for (y, row) in pixels.chunks(w.max(1) as usize).enumerate() {
            let mut x = 0;
            while x < row.len() {
                if row[x] == 0 {
                    x += 1;
                    continue;
                }
                let start = x;
                while x < row.len() && row[x] != 0 {
                    x += 1;
                }
                out.push(Rect::new(start as i32, y as i32, (x - start) as i32, 1));
            }
        }
        Some(out)
    }

    /// Fill rectangles
    pub fn fill_rectangles(
        &mut self,
        drawable: Drawable,
        gc: GContext,
        rectangles: &[Rectangle],
    ) -> Result<(), Box<dyn Error + Send + Sync>> {
        let Some(t) = self.draw_target(drawable, gc)? else {
            return Ok(());
        };
        let rectangles = t.rectangles(rectangles);
        let backend_gc = t.gc.as_ref().unwrap_or(&self.gcs[&gc]);
        self.backend
            .fill_rectangles(t.drawable, backend_gc, &rectangles)?;
        self.backend.flush()?;
        Ok(())
    }

    /// Draw points
    pub fn draw_points(
        &mut self,
        drawable: Drawable,
        gc: GContext,
        points: &[Point],
    ) -> Result<(), Box<dyn Error + Send + Sync>> {
        let Some(t) = self.draw_target(drawable, gc)? else {
            return Ok(());
        };
        let points = t.points(points);
        let backend_gc = t.gc.as_ref().unwrap_or(&self.gcs[&gc]);
        self.backend.draw_points(t.drawable, backend_gc, &points)?;
        self.backend.flush()?;
        Ok(())
    }

    /// Draw connected lines
    pub fn draw_lines(
        &mut self,
        drawable: Drawable,
        gc: GContext,
        points: &[Point],
    ) -> Result<(), Box<dyn Error + Send + Sync>> {
        let Some(t) = self.draw_target(drawable, gc)? else {
            return Ok(());
        };
        let points = t.points(points);
        let backend_gc = t.gc.as_ref().unwrap_or(&self.gcs[&gc]);
        self.backend.draw_lines(t.drawable, backend_gc, &points)?;
        self.backend.flush()?;
        Ok(())
    }

    /// Draw line segments
    pub fn draw_segments(
        &mut self,
        drawable: Drawable,
        gc: GContext,
        segments: &[(i16, i16, i16, i16)],
    ) -> Result<(), Box<dyn Error + Send + Sync>> {
        let Some(t) = self.draw_target(drawable, gc)? else {
            return Ok(());
        };
        let segments: Vec<(i16, i16, i16, i16)> = segments
            .iter()
            .map(|&(x1, y1, x2, y2)| (t.x(x1), t.y(y1), t.x(x2), t.y(y2)))
            .collect();
        let backend_gc = t.gc.as_ref().unwrap_or(&self.gcs[&gc]);
        self.backend
            .draw_segments(t.drawable, backend_gc, &segments)?;
        self.backend.flush()?;
        Ok(())
    }

    /// Draw rectangles (outlines)
    pub fn draw_rectangles(
        &mut self,
        drawable: Drawable,
        gc: GContext,
        rectangles: &[Rectangle],
    ) -> Result<(), Box<dyn Error + Send + Sync>> {
        let Some(t) = self.draw_target(drawable, gc)? else {
            return Ok(());
        };
        let rectangles = t.rectangles(rectangles);
        let backend_gc = t.gc.as_ref().unwrap_or(&self.gcs[&gc]);
        self.backend
            .draw_rectangles(t.drawable, backend_gc, &rectangles)?;
        self.backend.flush()?;
        Ok(())
    }

    /// Draw arcs (outlines)
    pub fn draw_arcs(
        &mut self,
        drawable: Drawable,
        gc: GContext,
        arcs: &[Arc],
    ) -> Result<(), Box<dyn Error + Send + Sync>> {
        let Some(t) = self.draw_target(drawable, gc)? else {
            return Ok(());
        };
        let arcs = t.arcs(arcs);
        let backend_gc = t.gc.as_ref().unwrap_or(&self.gcs[&gc]);
        self.backend.draw_arcs(t.drawable, backend_gc, &arcs)?;
        self.backend.flush()?;
        Ok(())
    }

    /// Fill arcs
    pub fn fill_arcs(
        &mut self,
        drawable: Drawable,
        gc: GContext,
        arcs: &[Arc],
    ) -> Result<(), Box<dyn Error + Send + Sync>> {
        let Some(t) = self.draw_target(drawable, gc)? else {
            return Ok(());
        };
        let arcs = t.arcs(arcs);
        let backend_gc = t.gc.as_ref().unwrap_or(&self.gcs[&gc]);
        self.backend.fill_arcs(t.drawable, backend_gc, &arcs)?;
        self.backend.flush()?;
        Ok(())
    }

    /// Fill polygon
    pub fn fill_polygon(
        &mut self,
        drawable: Drawable,
        gc: GContext,
        points: &[Point],
    ) -> Result<(), Box<dyn Error + Send + Sync>> {
        let Some(t) = self.draw_target(drawable, gc)? else {
            return Ok(());
        };
        let points = t.points(points);
        let backend_gc = t.gc.as_ref().unwrap_or(&self.gcs[&gc]);
        self.backend.fill_polygon(t.drawable, backend_gc, &points)?;
        self.backend.flush()?;
        Ok(())
    }

    /// Put image
    #[allow(clippy::too_many_arguments)]
    pub fn put_image(
        &mut self,
        drawable: Drawable,
        gc: GContext,
        width: u16,
        height: u16,
        dst_x: i16,
        dst_y: i16,
        depth: u8,
        format: u8,
        data: &[u8],
    ) -> Result<(), Box<dyn Error + Send + Sync>> {
        let Some(t) = self.draw_target(drawable, gc)? else {
            return Ok(());
        };
        let backend_gc = t.gc.as_ref().unwrap_or(&self.gcs[&gc]);
        self.backend.put_image(
            t.drawable,
            backend_gc,
            width,
            height,
            t.x(dst_x),
            t.y(dst_y),
            depth,
            format,
            data,
        )?;
        self.backend.flush()?;
        Ok(())
    }

    /// Copy area from one drawable to another
    #[allow(clippy::too_many_arguments)]
    pub fn copy_area(
        &mut self,
        src_drawable: Drawable,
        dst_drawable: Drawable,
        gc: GContext,
        src_x: i16,
        src_y: i16,
        dst_x: i16,
        dst_y: i16,
        width: u16,
        height: u16,
    ) -> Result<(), Box<dyn Error + Send + Sync>> {
        if !self.gcs.contains_key(&gc) {
            return Err("Invalid GC".into());
        }
        let (src, temp) = self.copy_source(src_drawable, gc, src_x, src_y, width, height)?;
        let Some(t) = self.draw_target(dst_drawable, gc)? else {
            return self.release_copy_source(temp);
        };
        let backend_gc = t.gc.as_ref().unwrap_or(&self.gcs[&gc]);
        let result = self.backend.copy_area(
            src.0,
            t.drawable,
            backend_gc,
            src.1,
            src.2,
            width,
            height,
            t.x(dst_x),
            t.y(dst_y),
        );
        self.release_copy_source(temp)?;
        result?;
        self.backend.flush()?;
        Ok(())
    }

    /// Copy one bit plane of a drawable (CopyPlane). The caller validates
    /// `plane` and clips the source rectangle to the source bounds.
    #[allow(clippy::too_many_arguments)]
    pub fn copy_plane(
        &mut self,
        src_drawable: Drawable,
        dst_drawable: Drawable,
        gc: GContext,
        src_x: i16,
        src_y: i16,
        dst_x: i16,
        dst_y: i16,
        width: u16,
        height: u16,
        plane: u32,
    ) -> Result<(), Box<dyn Error + Send + Sync>> {
        if !self.gcs.contains_key(&gc) {
            return Err("Invalid GC".into());
        }
        let (src, temp) = self.copy_source(src_drawable, gc, src_x, src_y, width, height)?;
        let Some(t) = self.draw_target(dst_drawable, gc)? else {
            return self.release_copy_source(temp);
        };
        let backend_gc = t.gc.as_ref().unwrap_or(&self.gcs[&gc]);
        let result = self.backend.copy_plane(
            src.0,
            t.drawable,
            backend_gc,
            src.1,
            src.2,
            width,
            height,
            t.x(dst_x),
            t.y(dst_y),
            plane,
        );
        self.release_copy_source(temp)?;
        result?;
        self.backend.flush()?;
        Ok(())
    }

    /// Width, height and depth of a drawable (None if it does not exist)
    pub fn drawable_geometry(&self, drawable: Drawable) -> Option<(u16, u16, u8)> {
        match drawable {
            Drawable::Window(w) => {
                let info = self.window_info.get(&w)?;
                Some((info.width, info.height, self.get_screen_info().root_depth))
            }
            Drawable::Pixmap(p) => {
                let info = self.pixmap_info.get(&p.id().get())?;
                Some((info.width, info.height, info.depth))
            }
        }
    }

    /// The part of a drawable whose contents are available as a copy
    /// source, as (x, y, width, height) in the drawable's coordinates: the
    /// whole pixmap, or the part of a window not clipped by its ancestors.
    pub fn drawable_source_rect(&self, drawable: Drawable) -> Option<(i32, i32, i32, i32)> {
        let w = match drawable {
            Drawable::Pixmap(_) => {
                let (w, h, _) = self.drawable_geometry(drawable)?;
                return Some((0, 0, w as i32, h as i32));
            }
            Drawable::Window(w) => w,
        };
        let info = self.window_info.get(&w)?;
        let (mut x0, mut y0) = (0i32, 0i32);
        let (mut x1, mut y1) = (info.width as i32, info.height as i32);
        // Origin of `w`'s interior in the coordinates of `cur`'s parent
        let (mut ox, mut oy) = (0i32, 0i32);
        let mut cur = w;
        for _ in 0..4096 {
            // COMPOSITE backing pixmaps hold the whole redirected window
            if cur == self.root_window || extensions::composite::has_backing(self, cur) {
                break;
            }
            let Some(ci) = self.window_info.get(&cur) else {
                break;
            };
            ox += ci.x as i32 + ci.border_width as i32;
            oy += ci.y as i32 + ci.border_width as i32;
            let Some(pi) = self.window_info.get(&ci.parent) else {
                break;
            };
            x0 = x0.max(-ox);
            y0 = y0.max(-oy);
            x1 = x1.min(-ox + pi.width as i32);
            y1 = y1.min(-oy + pi.height as i32);
            cur = ci.parent;
        }
        Some((x0, y0, (x1 - x0).max(0), (y1 - y0).max(0)))
    }

    /// Get image data from a drawable
    #[allow(clippy::too_many_arguments)]
    pub fn get_image(
        &mut self,
        drawable: Drawable,
        x: i16,
        y: i16,
        width: u16,
        height: u16,
        plane_mask: u32,
        format: u8,
    ) -> Result<(u8, u32, Vec<u8>), Box<dyn Error + Send + Sync>> {
        // Windows read with their inferiors (the root: the screen)
        if let Drawable::Window(w) = drawable {
            return self.get_window_image(w, x, y, width, height, plane_mask, format);
        }
        let (backend_drawable, dx, dy) = self.read_target(drawable)?;
        self.backend.get_image(
            backend_drawable,
            shift(x, dx),
            shift(y, dy),
            width,
            height,
            plane_mask,
            format,
        )
    }

    /// ImageText8/16: fill the text box with the GC background, then draw
    /// the glyphs in the foreground. ImageText ignores the GC function and
    /// fill style (Copy, Solid); plane mask and clip apply.
    pub fn image_text(
        &mut self,
        drawable: Drawable,
        gc: GContext,
        x: i16,
        y: i16,
        codes: &[u16],
    ) -> Result<(), Box<dyn Error + Send + Sync>> {
        let Some(t) = self.draw_target(drawable, gc)? else {
            return Ok(());
        };
        let mut backend_gc = t.gc.clone().unwrap_or_else(|| self.gcs[&gc].clone());
        backend_gc.function = GCFunction::Copy;
        backend_gc.fill_style = FillStyle::Solid;
        let text = text::codes_to_string(codes);
        self.backend
            .draw_text(t.drawable, &backend_gc, t.x(x), t.y(y), &text)?;
        self.backend.flush()?;
        Ok(())
    }

    /// PolyText8/16: draw each text item's glyphs (foreground only, through
    /// the GC fill) after moving the pen by its delta, advancing by the
    /// string width in the current font. Font-shift items change the GC
    /// font for the following items and stay in the GC afterwards.
    ///
    /// Returns `Ok(Some(font))` if a font-shift item names an unknown font
    /// (BadFont; the items before it were drawn).
    pub fn poly_text(
        &mut self,
        drawable: Drawable,
        gc: GContext,
        x: i16,
        y: i16,
        items: &[text::TextItem],
    ) -> Result<Option<u32>, Box<dyn Error + Send + Sync>> {
        if !self.gcs.contains_key(&gc) {
            return Err("Invalid GC".into());
        }
        let Some(mut t) = self.draw_target(drawable, gc)? else {
            // Clipped away: font shifts still apply to the GC
            for item in items {
                if let text::TextItem::Font(font) = item {
                    if self.fonts.get(*font).is_none() {
                        return Ok(Some(*font));
                    }
                    if let Some(g) = self.gcs.get_mut(&gc) {
                        g.font = Some(*font);
                    }
                }
            }
            return Ok(None);
        };
        let mut pen = x as i32;
        let mut bad_font = None;
        for item in items {
            match item {
                text::TextItem::Font(font) => {
                    if self.fonts.get(*font).is_none() {
                        bad_font = Some(*font);
                        break;
                    }
                    if let Some(g) = self.gcs.get_mut(&gc) {
                        g.font = Some(*font);
                    }
                    if let Some(g) = t.gc.as_mut() {
                        g.font = Some(*font);
                    }
                }
                text::TextItem::Text { delta, chars } => {
                    pen += *delta as i32;
                    if chars.is_empty() {
                        continue;
                    }
                    let metrics = self.gc_font_metrics(gc);
                    let Ok(px) = i16::try_from(pen) else {
                        break; // the rest is off any drawable
                    };
                    let text = text::codes_to_string(chars);
                    let backend_gc = t.gc.as_ref().unwrap_or(&self.gcs[&gc]);
                    self.backend
                        .draw_poly_text(t.drawable, backend_gc, t.x(px), t.y(y), &text)?;
                    pen += metrics.text_width(chars);
                }
            }
        }
        self.backend.flush()?;
        Ok(bad_font)
    }

    /// Metrics for font `name`, from the cache or the backend
    fn load_font_metrics(&mut self, name: &str) -> Option<std::sync::Arc<FontMetrics>> {
        if let Some(m) = self.fonts.cached(name) {
            return Some(m);
        }
        if self.fonts.is_unknown(name) {
            return None;
        }
        let start = std::time::Instant::now();
        let result = self.backend.query_font(name);
        log::debug!("Measured font {:?} in {:?}", name, start.elapsed());
        match result {
            Ok(Some(m)) => {
                let m = std::sync::Arc::new(m);
                self.fonts.cache(name, m.clone());
                Some(m)
            }
            Ok(None) => {
                self.fonts.mark_unknown(name);
                None
            }
            Err(e) => {
                log::debug!("Backend font query for {:?} failed: {}", name, e);
                None
            }
        }
    }

    /// Metrics of open (or recently closed, still used by a GC) font
    /// `font_id`, computed on first use: those of the backend font it
    /// names, else those of the default font
    pub fn font_metrics(&mut self, font_id: u32) -> Option<std::sync::Arc<FontMetrics>> {
        let info = self.fonts.get_for_gc(font_id)?;
        if let Some(m) = &info.metrics {
            return Some(m.clone());
        }
        let name = info.name.clone();
        let metrics = match self.load_font_metrics(&name) {
            Some(m) => m,
            None => {
                log::debug!(
                    "Font {:?} unknown to the backend; using the default font",
                    name
                );
                self.default_font_metrics()
            }
        };
        self.fonts.set_metrics(font_id, metrics.clone());
        Some(metrics)
    }

    /// Metrics of the font text is drawn with when a GC has no (known)
    /// font: the backend's `fixed`
    pub fn default_font_metrics(&mut self) -> std::sync::Arc<FontMetrics> {
        if let Some(m) = &self.fonts.default {
            return m.clone();
        }
        let m = self
            .load_font_metrics("fixed")
            .unwrap_or_else(|| std::sync::Arc::new(fallback_font_metrics()));
        self.fonts.default = Some(m.clone());
        m
    }

    /// Metrics of the font of `gc` (the default font if it has none)
    pub fn gc_font_metrics(&mut self, gc: GContext) -> std::sync::Arc<FontMetrics> {
        let font = self.gcs.get(&gc).and_then(|g| g.font);
        match font.and_then(|f| self.font_metrics(f)) {
            Some(m) => m,
            None => self.default_font_metrics(),
        }
    }

    /// The name font `name` opens as: `name` itself if a font of that
    /// name exists, the first ListFonts match for a pattern with
    /// wildcards, `None` if no font matches (BadName)
    pub fn resolve_font_name(&mut self, name: &str) -> Option<String> {
        if !crate::backend::xlfd::has_wildcards(name) && self.fonts.cached(name).is_some() {
            return Some(name.to_string());
        }
        let first = self.list_fonts(name, 1).into_iter().next()?;
        if crate::backend::xlfd::has_wildcards(name) {
            Some(first)
        } else {
            Some(name.to_string())
        }
    }

    /// Open a font. Returns false, creating nothing, if no font matches
    /// `font_name` (BadName). A pattern opens its first ListFonts match.
    /// Fonts listed but unknown to the backend (an alias missing upstream)
    /// are drawn (and measured) with its default font.
    ///
    /// The font's metrics are not computed here but on first use
    /// (QueryFont, QueryTextExtents, text drawing): measuring a native
    /// font can take a while, and clients that only draw with it (or
    /// query it later) should not stall the server when opening it.
    pub fn open_font(&mut self, font_id: u32, font_name: &str) -> bool {
        let Some(name) = self.resolve_font_name(font_name) else {
            log::debug!("OpenFont: no font matches {:?}", font_name);
            return false;
        };
        log::debug!(
            "Opening font: id=0x{:x}, name={:?} as {:?}",
            font_id,
            font_name,
            name
        );
        let _ = self.backend.open_font(font_id, &name);
        let metrics = self.fonts.cached(&name);
        self.fonts.insert(font_id, FontInfo { name, metrics });
        true
    }

    /// Close a font
    pub fn close_font(&mut self, font_id: u32) {
        log::debug!("Closing font: id=0x{:x}", font_id);
        self.fonts.close(font_id);
        let _ = self.backend.close_font(font_id);
    }

    /// Metrics of a FONTABLE: an open font, or the font of a GC
    pub fn query_font(&mut self, fontable: u32) -> Option<std::sync::Arc<FontMetrics>> {
        if self.fonts.get(fontable).is_some() {
            return self.font_metrics(fontable);
        }
        let gc = GContext::new(fontable);
        if self.gcs.contains_key(&gc) {
            return Some(self.gc_font_metrics(gc));
        }
        None
    }

    /// Use `metrics` for fonts named `name` (tests)
    #[cfg(test)]
    pub fn cache_font_metrics(&mut self, name: &str, metrics: FontMetrics) {
        self.fonts.cache(name, std::sync::Arc::new(metrics));
    }

    /// Whether `font_id` is an open font
    pub fn font_exists(&self, font_id: u32) -> bool {
        self.fonts.get(font_id).is_some()
    }

    /// Font properties of `metrics` as (name atom, value) pairs, interning
    /// the atom names
    pub fn font_property_atoms(&mut self, metrics: &FontMetrics) -> Vec<(u32, u32)> {
        let mut out = Vec::with_capacity(metrics.properties.len());
        for prop in &metrics.properties {
            let Some(name) = self.intern_atom(&prop.name, false) else {
                continue;
            };
            let value = match &prop.value {
                crate::backend::FontPropValue::Card(v) => *v,
                crate::backend::FontPropValue::Atom(a) => match self.intern_atom(a, false) {
                    Some(atom) => atom.0,
                    None => continue,
                },
            };
            out.push((name.0, value));
        }
        out
    }

    /// Fonts matching `pattern` with their metrics (ListFontsWithInfo)
    pub fn list_fonts_with_info(
        &mut self,
        pattern: &str,
        max_names: u16,
    ) -> Vec<(String, std::sync::Arc<FontMetrics>)> {
        if let Ok(Some(fonts)) = self.backend.list_fonts_with_info(pattern, max_names) {
            return fonts
                .into_iter()
                .map(|(name, m)| (name, std::sync::Arc::new(m)))
                .collect();
        }
        let names = self.list_fonts(pattern, max_names);
        names
            .into_iter()
            .map(|name| {
                // Font info only: not cached, as it may lack characters
                let metrics = self
                    .fonts
                    .cached(&name)
                    .or_else(|| match self.backend.query_font_info(&name) {
                        Ok(Some(m)) => Some(std::sync::Arc::new(m)),
                        _ => None,
                    })
                    .unwrap_or_else(|| self.default_font_metrics());
                (name, metrics)
            })
            .collect()
    }

    /// List fonts matching a pattern (X11 syntax: case-insensitive, `*`
    /// matches any sequence, `?` any one character).
    ///
    /// Backends with their own font catalogue (the X11 backend: the
    /// upstream server's fonts) answer, completed with the standard
    /// aliases (`fixed`, `cursor`, `9x15`, ...) the upstream server lacks.
    /// Otherwise the catalogue is the built-in names plus scalable names
    /// for the backend's native fonts ([`Backend::list_system_fonts`]),
    /// all of which every backend maps to a native font.
    pub fn list_fonts(&mut self, pattern: &str, max_names: u16) -> Vec<String> {
        use crate::backend::xlfd;
        if let Ok(Some(mut names)) = self.backend.list_font_names(pattern, max_names) {
            for alias in xlfd::standard_font_names() {
                if names.len() >= max_names as usize {
                    break;
                }
                if xlfd::font_pattern_matches(pattern, &alias)
                    && !names.iter().any(|n| n.eq_ignore_ascii_case(&alias))
                {
                    names.push(alias);
                }
            }
            return names;
        }
        let catalogue = self.font_catalogue();
        xlfd::match_font_catalogue(pattern, &catalogue, max_names)
    }

    /// Font names of backends without their own catalogue (see
    /// [`Self::list_fonts`])
    fn font_catalogue(&mut self) -> std::sync::Arc<Vec<String>> {
        use crate::backend::xlfd;
        if let Some(c) = &self.fonts.catalogue {
            return c.clone();
        }
        let mut names = xlfd::builtin_font_names();
        match self.backend.list_system_fonts() {
            Ok(fonts) => names.extend(fonts.iter().flat_map(xlfd::native_font_names)),
            Err(e) => log::debug!("Native font enumeration failed: {}", e),
        }
        let catalogue = std::sync::Arc::new(xlfd::dedup_names(names));
        self.fonts.catalogue = Some(catalogue.clone());
        catalogue
    }

    /// Convert RGB values (0-65535 range) to a pixel value
    /// For TrueColor, this packs the RGB into 0xRRGGBB format
    pub fn alloc_color(&self, red: u16, green: u16, blue: u16) -> u32 {
        // Convert from 16-bit to 8-bit per component
        let r = (red >> 8) as u32;
        let g = (green >> 8) as u32;
        let b = (blue >> 8) as u32;
        (r << 16) | (g << 8) | b
    }

    /// Look up a named color and return (pixel, exact_r, exact_g, exact_b, visual_r, visual_g, visual_b)
    /// Returns None if the color name is not found
    pub fn lookup_named_color(&self, name: &str) -> Option<(u32, u16, u16, u16, u16, u16, u16)> {
        let (r, g, b) = crate::protocol::rgb::lookup(name)?;
        // 8-bit to 16-bit values
        let (r16, g16, b16) = (r as u16 * 257, g as u16 * 257, b as u16 * 257);
        // Pixel value for TrueColor
        let pixel = ((r as u32) << 16) | ((g as u32) << 8) | (b as u32);
        Some((pixel, r16, g16, b16, r16, g16, b16))
    }

    /// Create a pixmap in the backend and register its ID
    pub fn create_pixmap(
        &mut self,
        pixmap_id: u32,
        width: u16,
        height: u16,
        depth: u8,
    ) -> Result<(), Box<dyn Error + Send + Sync>> {
        let backend_id = self.backend.create_pixmap(width, height, depth)?;
        self.pixmaps.insert(pixmap_id, backend_id);
        self.pixmap_info.insert(
            pixmap_id,
            PixmapInfo {
                width,
                height,
                depth,
            },
        );
        log::debug!(
            "Created pixmap 0x{:x} -> backend {} ({}x{}, depth={})",
            pixmap_id,
            backend_id,
            width,
            height,
            depth
        );
        Ok(())
    }

    /// Free a pixmap from the backend and unregister its ID
    pub fn free_pixmap(&mut self, pixmap_id: u32) -> Result<(), Box<dyn Error + Send + Sync>> {
        if let Some(backend_id) = self.pixmaps.remove(&pixmap_id) {
            self.pixmap_info.remove(&pixmap_id);
            // COMPOSITE backing pixmaps outlive their names
            if extensions::composite::keep_pixmap(self, pixmap_id, backend_id) {
                return Ok(());
            }
            // RENDER pictures keep their pixmap alive
            if extensions::render::keep_pixmap(self, backend_id) {
                return Ok(());
            }
            self.backend.free_pixmap(backend_id)?;
            log::debug!("Freed pixmap 0x{:x} (backend {})", pixmap_id, backend_id);
        }
        Ok(())
    }

    /// Get pixmap info (dimensions)
    pub fn get_pixmap_info(&self, pixmap_id: u32) -> Option<&PixmapInfo> {
        self.pixmap_info.get(&pixmap_id)
    }

    /// Resolve a drawable ID to a Drawable enum
    /// Checks if the ID is a known pixmap, otherwise assumes it's a window
    pub fn resolve_drawable(&self, drawable_id: u32) -> Drawable {
        if self.pixmaps.contains_key(&drawable_id) {
            Drawable::Pixmap(Pixmap::new(drawable_id))
        } else {
            Drawable::Window(Window::new(drawable_id))
        }
    }

    /// Helper to get backend drawable from X11 drawable
    fn get_backend_drawable(
        &self,
        drawable: Drawable,
    ) -> Result<crate::backend::BackendDrawable, Box<dyn Error + Send + Sync>> {
        match drawable {
            // The root window is drawn into its server-side contents
            Drawable::Window(w) => match self.window_drawable(w) {
                Some(d) => Ok(d),
                None => Err("Invalid window".into()),
            },
            Drawable::Pixmap(p) => {
                let pixmap_id = p.id().get();
                match self.pixmaps.get(&pixmap_id) {
                    Some(&backend_id) => Ok(crate::backend::BackendDrawable::Pixmap(backend_id)),
                    None => Err(format!("Pixmap 0x{:x} not found", pixmap_id).into()),
                }
            }
        }
    }
}
