//! Backend trait definition
//!
//! This module defines the trait that all display backends must implement.
//! Backends translate X11 operations to native window system operations.

use super::fontmetrics::{CharInfo, FontDescription, FontMetrics};
use super::keymap::KeyboardLayout;
use crate::protocol::*;
use std::error::Error;

/// Result type for backend operations
pub type BackendResult<T> = Result<T, Box<dyn Error + Send + Sync>>;

/// Backend-specific window handle
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct BackendWindow(pub usize);

impl BackendWindow {
    /// The root window, for backends showing it natively (`show_root`):
    /// input events on the native root surface are reported with this
    /// window, in root coordinates
    pub const ROOT: BackendWindow = BackendWindow(usize::MAX);
}

/// Backend-specific cursor handle
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct BackendCursor(pub usize);

impl BackendCursor {
    /// No cursor (use parent's cursor)
    pub const NONE: BackendCursor = BackendCursor(0);
}

/// Kind of a SHAPE extension region
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ShapeKind {
    /// Bounding region: the window (including its border) is only drawn
    /// and only exists inside it
    Bounding,
    /// Clip region: the interior is only drawn inside it (the border is
    /// not affected)
    Clip,
    /// Input region: the window only receives pointer input inside it
    Input,
}

/// Standard X11 cursor shapes (from cursor font glyph indices)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u16)]
pub enum StandardCursor {
    XCursor = 0,
    Arrow = 2,
    BasedArrowDown = 4,
    BasedArrowUp = 6,
    Boat = 8,
    Bogosity = 10,
    BottomLeftCorner = 12,
    BottomRightCorner = 14,
    BottomSide = 16,
    BottomTee = 18,
    BoxSpiral = 20,
    CenterPtr = 22,
    Circle = 24,
    Clock = 26,
    CoffeeMug = 28,
    Cross = 30,
    CrossReverse = 32,
    Crosshair = 34,
    DiamondCross = 36,
    Dot = 38,
    Dotbox = 40,
    DoubleArrow = 42,
    DraftLarge = 44,
    DraftSmall = 46,
    DrapedBox = 48,
    Exchange = 50,
    Fleur = 52,
    Gobbler = 54,
    Gumby = 56,
    Hand1 = 58,
    Hand2 = 60,
    Heart = 62,
    Icon = 64,
    IronCross = 66,
    LeftPtr = 68,
    LeftSide = 70,
    LeftTee = 72,
    Leftbutton = 74,
    LlAngle = 76,
    LrAngle = 78,
    Man = 80,
    Middlebutton = 82,
    Mouse = 84,
    Pencil = 86,
    Pirate = 88,
    Plus = 90,
    QuestionArrow = 92,
    RightPtr = 94,
    RightSide = 96,
    RightTee = 98,
    Rightbutton = 100,
    RtlLogo = 102,
    Sailboat = 104,
    SbDownArrow = 106,
    SbHDoubleArrow = 108,
    SbLeftArrow = 110,
    SbRightArrow = 112,
    SbUpArrow = 114,
    SbVDoubleArrow = 116,
    Shuttle = 118,
    Sizing = 120,
    Spider = 122,
    Spraycan = 124,
    Star = 126,
    Target = 128,
    Tcross = 130,
    TopLeftArrow = 132,
    TopLeftCorner = 134,
    TopRightCorner = 136,
    TopSide = 138,
    TopTee = 140,
    Trek = 142,
    UlAngle = 144,
    Umbrella = 146,
    UrAngle = 148,
    Watch = 150,
    Xterm = 152,
}

impl StandardCursor {
    /// Convert a glyph index from the cursor font to a StandardCursor
    pub fn from_glyph(glyph: u16) -> Option<StandardCursor> {
        match glyph {
            0 => Some(StandardCursor::XCursor),
            2 => Some(StandardCursor::Arrow),
            34 => Some(StandardCursor::Crosshair),
            52 => Some(StandardCursor::Fleur),
            58 => Some(StandardCursor::Hand1),
            60 => Some(StandardCursor::Hand2),
            68 => Some(StandardCursor::LeftPtr),
            150 => Some(StandardCursor::Watch),
            152 => Some(StandardCursor::Xterm),
            // Add more as needed
            _ => None,
        }
    }
}

/// Backend-specific drawable handle
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BackendDrawable {
    Window(BackendWindow),
    Pixmap(usize),
}

/// X11 GC value-mask bits (see the CreateGC request in the X11 protocol spec)
pub mod gc_mask {
    pub const FUNCTION: u32 = 1 << 0;
    pub const PLANE_MASK: u32 = 1 << 1;
    pub const FOREGROUND: u32 = 1 << 2;
    pub const BACKGROUND: u32 = 1 << 3;
    pub const LINE_WIDTH: u32 = 1 << 4;
    pub const LINE_STYLE: u32 = 1 << 5;
    pub const CAP_STYLE: u32 = 1 << 6;
    pub const JOIN_STYLE: u32 = 1 << 7;
    pub const FILL_STYLE: u32 = 1 << 8;
    pub const FILL_RULE: u32 = 1 << 9;
    pub const TILE: u32 = 1 << 10;
    pub const STIPPLE: u32 = 1 << 11;
    pub const TILE_STIPPLE_X_ORIGIN: u32 = 1 << 12;
    pub const TILE_STIPPLE_Y_ORIGIN: u32 = 1 << 13;
    pub const FONT: u32 = 1 << 14;
    pub const SUBWINDOW_MODE: u32 = 1 << 15;
    pub const GRAPHICS_EXPOSURES: u32 = 1 << 16;
    pub const CLIP_X_ORIGIN: u32 = 1 << 17;
    pub const CLIP_Y_ORIGIN: u32 = 1 << 18;
    pub const CLIP_MASK: u32 = 1 << 19;
    pub const DASH_OFFSET: u32 = 1 << 20;
    pub const DASHES: u32 = 1 << 21;
    pub const ARC_MODE: u32 = 1 << 22;
    /// All defined GC value bits
    pub const ALL: u32 = (1 << 23) - 1;
}

/// Backend-specific graphics context
///
/// This is the complete X11 GC state. Pixmap-valued attributes (tile, stipple,
/// clip mask) hold *backend* pixmap handles (as returned by
/// [`Backend::create_pixmap`]), already resolved by the server.
///
/// Clipping: `clip_rectangles` and `clip_mask` are mutually exclusive (X11 has a
/// single clip-mask attribute that is either None, a bitmap, or a rectangle
/// list). Both are relative to (`clip_x_origin`, `clip_y_origin`), which is
/// itself relative to the drawable origin. `clip_rectangles == Some(vec![])`
/// means "clip everything" (nothing is drawn).
#[derive(Debug, Clone, PartialEq)]
pub struct BackendGC {
    pub function: GCFunction,
    pub plane_mask: u32,
    pub foreground: u32,
    pub background: u32,
    pub line_width: u16,
    pub line_style: LineStyle,
    pub cap_style: CapStyle,
    pub join_style: JoinStyle,
    pub fill_style: FillStyle,
    pub fill_rule: FillRule,
    /// Tile pixmap (backend pixmap handle) used when fill_style is Tiled
    pub tile: Option<usize>,
    /// Stipple bitmap (backend pixmap handle, depth 1) for Stippled/OpaqueStippled
    pub stipple: Option<usize>,
    pub ts_x_origin: i16,
    pub ts_y_origin: i16,
    /// X11 font ID (server-side font resource), if one was set on the GC
    pub font: Option<u32>,
    /// 0 = ClipByChildren, 1 = IncludeInferiors
    pub subwindow_mode: u8,
    pub graphics_exposures: bool,
    pub clip_x_origin: i16,
    pub clip_y_origin: i16,
    /// Clip bitmap (backend pixmap handle, depth 1); None = no bitmap clip
    pub clip_mask: Option<usize>,
    /// Clip rectangles set via SetClipRectangles; None = no rectangle clip
    pub clip_rectangles: Option<Vec<Rectangle>>,
    /// Ordering hint from SetClipRectangles (0=UnSorted .. 3=YXBanded)
    pub clip_ordering: u8,
    pub dash_offset: u16,
    /// Dash list (lengths in pixels, alternating on/off). Never empty, no zeros.
    pub dashes: Vec<u8>,
    pub arc_mode: ArcMode,
}

impl Default for BackendGC {
    fn default() -> Self {
        BackendGC {
            function: GCFunction::Copy,
            plane_mask: 0xffff_ffff,
            foreground: 0,
            background: 0xffffff,
            line_width: 0,
            line_style: LineStyle::Solid,
            cap_style: CapStyle::Butt,
            join_style: JoinStyle::Miter,
            fill_style: FillStyle::Solid,
            fill_rule: FillRule::EvenOdd,
            tile: None,
            stipple: None,
            ts_x_origin: 0,
            ts_y_origin: 0,
            font: None,
            subwindow_mode: 0,
            graphics_exposures: true,
            clip_x_origin: 0,
            clip_y_origin: 0,
            clip_mask: None,
            clip_rectangles: None,
            clip_ordering: 0,
            dash_offset: 0,
            dashes: vec![4, 4],
            arc_mode: ArcMode::PieSlice,
        }
    }
}

/// Error returned when a GC value is out of range (maps to X11 BadValue)
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GCValueError {
    pub bit: u32,
    pub value: u32,
}

impl std::fmt::Display for GCValueError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "invalid GC value {} for attribute bit 0x{:x}",
            self.value, self.bit
        )
    }
}

impl Error for GCValueError {}

impl BackendGC {
    /// Apply one X11 GC value (one bit of a CreateGC/ChangeGC value-mask).
    ///
    /// `bit` must be a single `gc_mask::*` bit. `value` is the raw 32-bit
    /// value from the request's value list. `resolve_pixmap` maps an X11
    /// pixmap ID to a backend pixmap handle (for tile/stipple/clip-mask);
    /// if it returns None the attribute is reset to None.
    pub fn apply_value(
        &mut self,
        bit: u32,
        value: u32,
        resolve_pixmap: &dyn Fn(u32) -> Option<usize>,
    ) -> Result<(), GCValueError> {
        let err = || GCValueError { bit, value };
        match bit {
            gc_mask::FUNCTION => self.function = gc_function_from_u32(value).ok_or_else(err)?,
            gc_mask::PLANE_MASK => self.plane_mask = value,
            gc_mask::FOREGROUND => self.foreground = value,
            gc_mask::BACKGROUND => self.background = value,
            gc_mask::LINE_WIDTH => self.line_width = value as u16,
            gc_mask::LINE_STYLE => {
                self.line_style = match value {
                    0 => LineStyle::Solid,
                    1 => LineStyle::OnOffDash,
                    2 => LineStyle::DoubleDash,
                    _ => return Err(err()),
                }
            }
            gc_mask::CAP_STYLE => {
                self.cap_style = match value {
                    0 => CapStyle::NotLast,
                    1 => CapStyle::Butt,
                    2 => CapStyle::Round,
                    3 => CapStyle::Projecting,
                    _ => return Err(err()),
                }
            }
            gc_mask::JOIN_STYLE => {
                self.join_style = match value {
                    0 => JoinStyle::Miter,
                    1 => JoinStyle::Round,
                    2 => JoinStyle::Bevel,
                    _ => return Err(err()),
                }
            }
            gc_mask::FILL_STYLE => {
                self.fill_style = match value {
                    0 => FillStyle::Solid,
                    1 => FillStyle::Tiled,
                    2 => FillStyle::Stippled,
                    3 => FillStyle::OpaqueStippled,
                    _ => return Err(err()),
                }
            }
            gc_mask::FILL_RULE => {
                self.fill_rule = match value {
                    0 => FillRule::EvenOdd,
                    1 => FillRule::Winding,
                    _ => return Err(err()),
                }
            }
            gc_mask::TILE => self.tile = resolve_pixmap(value),
            gc_mask::STIPPLE => self.stipple = resolve_pixmap(value),
            gc_mask::TILE_STIPPLE_X_ORIGIN => self.ts_x_origin = value as i16,
            gc_mask::TILE_STIPPLE_Y_ORIGIN => self.ts_y_origin = value as i16,
            gc_mask::FONT => self.font = if value == 0 { None } else { Some(value) },
            gc_mask::SUBWINDOW_MODE => {
                if value > 1 {
                    return Err(err());
                }
                self.subwindow_mode = value as u8;
            }
            gc_mask::GRAPHICS_EXPOSURES => {
                if value > 1 {
                    return Err(err());
                }
                self.graphics_exposures = value != 0;
            }
            gc_mask::CLIP_X_ORIGIN => self.clip_x_origin = value as i16,
            gc_mask::CLIP_Y_ORIGIN => self.clip_y_origin = value as i16,
            gc_mask::CLIP_MASK => {
                // Setting clip-mask (pixmap or None) replaces any rectangle list
                self.clip_rectangles = None;
                self.clip_mask = if value == 0 {
                    None
                } else {
                    resolve_pixmap(value)
                };
            }
            gc_mask::DASH_OFFSET => self.dash_offset = value as u16,
            gc_mask::DASHES => {
                let d = value as u8;
                if d == 0 {
                    return Err(err());
                }
                self.dashes = vec![d, d];
            }
            gc_mask::ARC_MODE => {
                self.arc_mode = match value {
                    0 => ArcMode::Chord,
                    1 => ArcMode::PieSlice,
                    _ => return Err(err()),
                }
            }
            _ => return Err(err()),
        }
        Ok(())
    }

    /// Apply a list of `(bit, value)` pairs (as produced by
    /// [`parse_gc_value_list`]). Stops at the first invalid value.
    pub fn apply_values(
        &mut self,
        values: &[(u32, u32)],
        resolve_pixmap: &dyn Fn(u32) -> Option<usize>,
    ) -> Result<(), GCValueError> {
        for &(bit, value) in values {
            self.apply_value(bit, value, resolve_pixmap)?;
        }
        Ok(())
    }

    /// Copy the attributes selected by `mask` (gc_mask bits) from `src` (CopyGC)
    pub fn copy_from(&mut self, src: &BackendGC, mask: u32) {
        if mask & gc_mask::FUNCTION != 0 {
            self.function = src.function;
        }
        if mask & gc_mask::PLANE_MASK != 0 {
            self.plane_mask = src.plane_mask;
        }
        if mask & gc_mask::FOREGROUND != 0 {
            self.foreground = src.foreground;
        }
        if mask & gc_mask::BACKGROUND != 0 {
            self.background = src.background;
        }
        if mask & gc_mask::LINE_WIDTH != 0 {
            self.line_width = src.line_width;
        }
        if mask & gc_mask::LINE_STYLE != 0 {
            self.line_style = src.line_style;
        }
        if mask & gc_mask::CAP_STYLE != 0 {
            self.cap_style = src.cap_style;
        }
        if mask & gc_mask::JOIN_STYLE != 0 {
            self.join_style = src.join_style;
        }
        if mask & gc_mask::FILL_STYLE != 0 {
            self.fill_style = src.fill_style;
        }
        if mask & gc_mask::FILL_RULE != 0 {
            self.fill_rule = src.fill_rule;
        }
        if mask & gc_mask::TILE != 0 {
            self.tile = src.tile;
        }
        if mask & gc_mask::STIPPLE != 0 {
            self.stipple = src.stipple;
        }
        if mask & gc_mask::TILE_STIPPLE_X_ORIGIN != 0 {
            self.ts_x_origin = src.ts_x_origin;
        }
        if mask & gc_mask::TILE_STIPPLE_Y_ORIGIN != 0 {
            self.ts_y_origin = src.ts_y_origin;
        }
        if mask & gc_mask::FONT != 0 {
            self.font = src.font;
        }
        if mask & gc_mask::SUBWINDOW_MODE != 0 {
            self.subwindow_mode = src.subwindow_mode;
        }
        if mask & gc_mask::GRAPHICS_EXPOSURES != 0 {
            self.graphics_exposures = src.graphics_exposures;
        }
        if mask & gc_mask::CLIP_X_ORIGIN != 0 {
            self.clip_x_origin = src.clip_x_origin;
        }
        if mask & gc_mask::CLIP_Y_ORIGIN != 0 {
            self.clip_y_origin = src.clip_y_origin;
        }
        if mask & gc_mask::CLIP_MASK != 0 {
            self.clip_mask = src.clip_mask;
            self.clip_rectangles = src.clip_rectangles.clone();
            self.clip_ordering = src.clip_ordering;
        }
        if mask & gc_mask::DASH_OFFSET != 0 {
            self.dash_offset = src.dash_offset;
        }
        if mask & gc_mask::DASHES != 0 {
            self.dashes = src.dashes.clone();
        }
        if mask & gc_mask::ARC_MODE != 0 {
            self.arc_mode = src.arc_mode;
        }
    }

    /// Set the dash list (SetDashes). Returns false (BadValue) if the list is
    /// empty or contains a zero element; the GC is left unchanged in that case.
    pub fn set_dashes(&mut self, dash_offset: u16, dashes: &[u8]) -> bool {
        if dashes.is_empty() || dashes.contains(&0) {
            return false;
        }
        self.dash_offset = dash_offset;
        self.dashes = dashes.to_vec();
        true
    }

    /// Set the clip rectangle list (SetClipRectangles). Replaces any clip mask.
    pub fn set_clip_rectangles(
        &mut self,
        x_origin: i16,
        y_origin: i16,
        rectangles: Vec<Rectangle>,
        ordering: u8,
    ) {
        self.clip_x_origin = x_origin;
        self.clip_y_origin = y_origin;
        self.clip_mask = None;
        self.clip_rectangles = Some(rectangles);
        self.clip_ordering = ordering;
    }

    /// Whether any clipping (rectangles or mask) is active
    pub fn has_clip(&self) -> bool {
        self.clip_mask.is_some() || self.clip_rectangles.is_some()
    }

    /// Clip rectangles translated to drawable coordinates (origin applied)
    pub fn clip_rectangles_absolute(&self) -> Option<Vec<Rectangle>> {
        self.clip_rectangles.as_ref().map(|rects| {
            rects
                .iter()
                .map(|r| Rectangle {
                    x: r.x.wrapping_add(self.clip_x_origin),
                    y: r.y.wrapping_add(self.clip_y_origin),
                    width: r.width,
                    height: r.height,
                })
                .collect()
        })
    }

    /// Dash pattern normalised to an even-length on/off list (odd X11 dash
    /// lists repeat, so an odd list is concatenated with itself).
    pub fn dash_pattern(&self) -> Vec<u8> {
        let mut d: Vec<u8> = self.dashes.iter().copied().filter(|&v| v != 0).collect();
        if d.is_empty() {
            d = vec![4, 4];
        }
        if d.len() % 2 == 1 {
            let copy = d.clone();
            d.extend_from_slice(&copy);
        }
        d
    }

    /// Whether this GC needs pixel-level raster ops (anything but plain Copy
    /// with all planes enabled)
    pub fn is_plain_copy(&self) -> bool {
        self.function == GCFunction::Copy && self.plane_mask == 0xffff_ffff
    }
}

/// Convert an X11 GC function code (0..=15) to a [`GCFunction`]
pub fn gc_function_from_u32(value: u32) -> Option<GCFunction> {
    Some(match value {
        0 => GCFunction::Clear,
        1 => GCFunction::And,
        2 => GCFunction::AndReverse,
        3 => GCFunction::Copy,
        4 => GCFunction::AndInverted,
        5 => GCFunction::NoOp,
        6 => GCFunction::Xor,
        7 => GCFunction::Or,
        8 => GCFunction::Nor,
        9 => GCFunction::Equiv,
        10 => GCFunction::Invert,
        11 => GCFunction::OrReverse,
        12 => GCFunction::CopyInverted,
        13 => GCFunction::OrInverted,
        14 => GCFunction::Nand,
        15 => GCFunction::Set,
        _ => return None,
    })
}

/// Apply an X11 GC function to a source and destination pixel value
pub fn apply_gc_function(function: GCFunction, src: u32, dst: u32) -> u32 {
    match function {
        GCFunction::Clear => 0,
        GCFunction::And => src & dst,
        GCFunction::AndReverse => src & !dst,
        GCFunction::Copy => src,
        GCFunction::AndInverted => !src & dst,
        GCFunction::NoOp => dst,
        GCFunction::Xor => src ^ dst,
        GCFunction::Or => src | dst,
        GCFunction::Nor => !(src | dst),
        GCFunction::Equiv => !src ^ dst,
        GCFunction::Invert => !dst,
        GCFunction::OrReverse => src | !dst,
        GCFunction::CopyInverted => !src,
        GCFunction::OrInverted => !src | dst,
        GCFunction::Nand => !(src & dst),
        GCFunction::Set => !0,
    }
}

/// Parse a CreateGC/ChangeGC value list into `(bit, value)` pairs.
///
/// Values appear in the list in increasing bit order, one 32-bit word each,
/// in the given byte order (`little_endian`). Bits beyond the known GC
/// attributes are ignored. Parsing stops early if the list is truncated.
pub fn parse_gc_value_list(value_mask: u32, data: &[u8], little_endian: bool) -> Vec<(u32, u32)> {
    let mut out = Vec::new();
    let mut offset = 0;
    for i in 0..23 {
        let bit = 1u32 << i;
        if value_mask & bit == 0 {
            continue;
        }
        if offset + 4 > data.len() {
            break;
        }
        let bytes = [
            data[offset],
            data[offset + 1],
            data[offset + 2],
            data[offset + 3],
        ];
        let value = if little_endian {
            u32::from_le_bytes(bytes)
        } else {
            u32::from_be_bytes(bytes)
        };
        out.push((bit, value));
        offset += 4;
    }
    out
}

/// A cursor colour (16 bits per channel, as in the X11 protocol)
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CursorColor {
    pub red: u16,
    pub green: u16,
    pub blue: u16,
}

impl CursorColor {
    pub const BLACK: CursorColor = CursorColor {
        red: 0,
        green: 0,
        blue: 0,
    };
    pub const WHITE: CursorColor = CursorColor {
        red: 0xffff,
        green: 0xffff,
        blue: 0xffff,
    };

    /// Convert to 0xRRGGBB (8 bits per channel)
    pub fn to_rgb24(self) -> u32 {
        ((self.red as u32 >> 8) << 16) | ((self.green as u32 >> 8) << 8) | (self.blue as u32 >> 8)
    }
}

/// Background of a window (CWBackPixel / CWBackPixmap), used to paint
/// ClearArea and exposed areas
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum WindowBackground {
    /// No background (the default): ClearArea and exposures leave the
    /// window contents alone
    #[default]
    None,
    /// The parent's background, with the tile origin at the parent's
    /// origin (None if the parent has none)
    ParentRelative,
    /// A solid pixel
    Pixel(u32),
    /// Tiled with a backend pixmap, the tile origin at the window's
    /// origin. The pixmap contents are copied when set (the pixmap may be
    /// freed or changed afterwards).
    Pixmap(usize),
}

/// Window creation parameters
#[derive(Debug, Clone)]
pub struct WindowParams {
    pub parent: Option<BackendWindow>,
    pub x: i16,
    pub y: i16,
    pub width: u16,
    pub height: u16,
    pub border_width: u16,
    pub class: WindowClass,
    pub background_pixel: Option<u32>,
    /// Border pixel (CWBorderPixel); None when unset (border pixmap
    /// CopyFromParent / not specified)
    pub border_pixel: Option<u32>,
    pub event_mask: u32,
    /// Override-redirect window (menus, tooltips): not managed by the
    /// window manager. Backends may map such windows as popups.
    pub override_redirect: bool,
}

/// Window configuration
#[derive(Debug, Clone)]
pub struct WindowConfig {
    pub x: Option<i16>,
    pub y: Option<i16>,
    pub width: Option<u16>,
    pub height: Option<u16>,
    pub border_width: Option<u16>,
    pub stack_mode: Option<StackMode>,
}

/// Screen information
#[derive(Debug, Clone)]
pub struct ScreenInfo {
    pub width: u16,
    pub height: u16,
    pub width_mm: u16,
    pub height_mm: u16,
    pub root_visual: VisualID,
    pub root_depth: u8,
    pub white_pixel: u32,
    pub black_pixel: u32,
}

/// Visual information
#[derive(Debug, Clone)]
pub struct VisualInfo {
    pub visual_id: VisualID,
    pub class: u8,
    pub bits_per_rgb: u8,
    pub colormap_entries: u16,
    pub red_mask: u32,
    pub green_mask: u32,
    pub blue_mask: u32,
}

/// Font information from the system
#[derive(Debug, Clone)]
pub struct BackendFontInfo {
    /// X11-style XLFD font name (e.g., "-misc-fixed-medium-r-normal--13-120-75-75-c-80-iso8859-1")
    pub xlfd_name: String,
    /// Font family name (e.g., "Arial", "Helvetica")
    pub family: String,
    /// Font weight (e.g., "medium", "bold")
    pub weight: String,
    /// Font slant (e.g., "r" for roman/regular, "i" for italic, "o" for oblique)
    pub slant: String,
    /// Pixel size (0 if scalable)
    pub pixel_size: u16,
    /// Point size in decipoints (e.g., 120 = 12pt)
    pub point_size: u16,
    /// Character width for monospace, 0 for proportional
    pub char_width: u16,
    /// Font ascent in pixels
    pub ascent: i16,
    /// Font descent in pixels
    pub descent: i16,
    /// Character set registry (e.g., "iso8859")
    pub registry: String,
    /// Character set encoding (e.g., "1")
    pub encoding: String,
}

impl BackendFontInfo {
    /// Generate XLFD name from font properties
    pub fn generate_xlfd(&self) -> String {
        format!(
            "-*-{}-{}-{}-normal--{}-{}-75-75-{}-{}-{}-{}",
            self.family.to_lowercase().replace(' ', "-"),
            self.weight.to_lowercase(),
            self.slant.to_lowercase(),
            self.pixel_size,
            self.point_size,
            if self.char_width > 0 { "m" } else { "p" },
            self.char_width,
            self.registry.to_lowercase(),
            self.encoding.to_lowercase()
        )
    }
}

/// A native clipboard bridged to an X11 selection
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ClipboardSelection {
    /// The CLIPBOARD selection (explicit copy/paste)
    Clipboard,
    /// The PRIMARY selection (select / middle-click paste), where the
    /// native system has an equivalent
    Primary,
}

impl ClipboardSelection {
    /// Both selections, in bridging order
    pub const ALL: [ClipboardSelection; 2] =
        [ClipboardSelection::Clipboard, ClipboardSelection::Primary];

    /// The X11 selection atom name
    pub fn atom_name(self) -> &'static str {
        match self {
            ClipboardSelection::Clipboard => "CLIPBOARD",
            ClipboardSelection::Primary => "PRIMARY",
        }
    }
}

/// Backend events
#[derive(Debug, Clone)]
pub enum BackendEvent {
    /// Window needs to be redrawn
    Expose {
        window: BackendWindow,
        x: u16,
        y: u16,
        width: u16,
        height: u16,
    },
    /// Window was resized by native window manager
    Configure {
        window: BackendWindow,
        x: i16,
        y: i16,
        width: u16,
        height: u16,
    },
    /// Key press
    KeyPress {
        window: BackendWindow,
        keycode: u8,
        state: u16,
        time: u32,
        x: i16,
        y: i16,
    },
    /// Key release
    KeyRelease {
        window: BackendWindow,
        keycode: u8,
        state: u16,
        time: u32,
        x: i16,
        y: i16,
    },
    /// Button press
    ButtonPress {
        window: BackendWindow,
        button: u8,
        state: u16,
        time: u32,
        x: i16,
        y: i16,
    },
    /// Button release
    ButtonRelease {
        window: BackendWindow,
        button: u8,
        state: u16,
        time: u32,
        x: i16,
        y: i16,
    },
    /// Mouse motion
    MotionNotify {
        window: BackendWindow,
        state: u16,
        time: u32,
        x: i16,
        y: i16,
    },
    /// Window gained keyboard focus
    FocusIn { window: BackendWindow },
    /// Window lost keyboard focus
    FocusOut { window: BackendWindow },
    /// Window destroyed by user/WM
    DestroyNotify { window: BackendWindow },
    /// Window was mapped (shown)
    MapNotify { window: BackendWindow },
    /// Window was unmapped (hidden)
    UnmapNotify { window: BackendWindow },
    /// Pointer entered window
    EnterNotify {
        window: BackendWindow,
        x: i16,
        y: i16,
        time: u32,
    },
    /// Pointer left window
    LeaveNotify {
        window: BackendWindow,
        x: i16,
        y: i16,
        time: u32,
    },
    /// The native clipboard changed because of another (native)
    /// application. Backends do not report changes caused by their own
    /// `clipboard_set_text`.
    ClipboardChanged { selection: ClipboardSelection },
    /// A native application asks for the data of a selection the backend
    /// offered lazily (`clipboard_offer`); answered by `clipboard_provide`
    ClipboardRequest { selection: ClipboardSelection },
    /// Relative motion of the native pointer device, for XI2 raw events
    /// (Wayland zwp_relative_pointer): accelerated and unaccelerated
    /// deltas. Backends that send it make the server stop deriving raw
    /// motion from their absolute pointer positions.
    RawMotion {
        dx: f64,
        dy: f64,
        dx_unaccel: f64,
        dy_unaccel: f64,
        time: u32,
    },
    /// The screen (root window) changed size. Backends report this after
    /// `get_screen_info` returns the new values.
    ScreenChanged {
        width: u16,
        height: u16,
        width_mm: u16,
        height_mm: u16,
    },
    /// The native keyboard layout changed after startup (e.g. a new
    /// Wayland keymap): the new layout, in the keycode scheme of the
    /// backend's key events (see `Backend::keyboard_layout`). The server
    /// replaces its mapping and sends MappingNotify.
    KeyboardLayoutChanged { layout: KeyboardLayout },
}

/// The main backend trait
///
/// All display backends must implement this trait. The trait is designed to be
/// minimal and close to X11 operations, allowing backends to be efficient while
/// still providing the necessary functionality.
pub trait Backend: Send {
    /// Initialize the backend
    fn init(&mut self) -> BackendResult<()>;

    /// Get screen information
    fn get_screen_info(&self) -> BackendResult<ScreenInfo>;

    /// Get available visuals
    fn get_visuals(&self) -> BackendResult<Vec<VisualInfo>>;

    // Window operations

    /// Create a new window
    fn create_window(&mut self, params: WindowParams) -> BackendResult<BackendWindow>;

    /// Destroy a window
    fn destroy_window(&mut self, window: BackendWindow) -> BackendResult<()>;

    /// Map (show) a window
    fn map_window(&mut self, window: BackendWindow) -> BackendResult<()>;

    /// Unmap (hide) a window
    fn unmap_window(&mut self, window: BackendWindow) -> BackendResult<()>;

    /// Configure window geometry and stacking
    fn configure_window(
        &mut self,
        window: BackendWindow,
        config: WindowConfig,
    ) -> BackendResult<()>;

    /// Raise window to top
    fn raise_window(&mut self, window: BackendWindow) -> BackendResult<()>;

    /// Lower window to bottom
    fn lower_window(&mut self, window: BackendWindow) -> BackendResult<()>;

    /// Set window title
    fn set_window_title(&mut self, window: BackendWindow, title: &str) -> BackendResult<()>;

    // Drawing operations

    /// Clear an area of a window: paint it with the window background
    /// (see `set_window_background`; nothing for background None). A zero
    /// width / height extends to the window's right / bottom edge.
    fn clear_area(
        &mut self,
        window: BackendWindow,
        x: i16,
        y: i16,
        width: u16,
        height: u16,
    ) -> BackendResult<()>;

    /// Draw a rectangle outline
    fn draw_rectangle(
        &mut self,
        drawable: BackendDrawable,
        gc: &BackendGC,
        x: i16,
        y: i16,
        width: u16,
        height: u16,
    ) -> BackendResult<()>;

    /// Draw filled rectangle
    fn fill_rectangle(
        &mut self,
        drawable: BackendDrawable,
        gc: &BackendGC,
        x: i16,
        y: i16,
        width: u16,
        height: u16,
    ) -> BackendResult<()>;

    /// Draw multiple rectangles
    fn draw_rectangles(
        &mut self,
        drawable: BackendDrawable,
        gc: &BackendGC,
        rectangles: &[Rectangle],
    ) -> BackendResult<()> {
        // Default implementation: draw one by one
        for rect in rectangles {
            self.draw_rectangle(drawable, gc, rect.x, rect.y, rect.width, rect.height)?;
        }
        Ok(())
    }

    /// Draw multiple filled rectangles
    fn fill_rectangles(
        &mut self,
        drawable: BackendDrawable,
        gc: &BackendGC,
        rectangles: &[Rectangle],
    ) -> BackendResult<()> {
        // Default implementation: draw one by one
        for rect in rectangles {
            self.fill_rectangle(drawable, gc, rect.x, rect.y, rect.width, rect.height)?;
        }
        Ok(())
    }

    /// Draw a line
    fn draw_line(
        &mut self,
        drawable: BackendDrawable,
        gc: &BackendGC,
        x1: i16,
        y1: i16,
        x2: i16,
        y2: i16,
    ) -> BackendResult<()>;

    /// Draw multiple connected lines
    fn draw_lines(
        &mut self,
        drawable: BackendDrawable,
        gc: &BackendGC,
        points: &[Point],
    ) -> BackendResult<()> {
        // Default implementation: draw segments
        for i in 0..points.len().saturating_sub(1) {
            self.draw_line(
                drawable,
                gc,
                points[i].x,
                points[i].y,
                points[i + 1].x,
                points[i + 1].y,
            )?;
        }
        Ok(())
    }

    /// Draw line segments (each segment is independent: x1, y1, x2, y2)
    fn draw_segments(
        &mut self,
        drawable: BackendDrawable,
        gc: &BackendGC,
        segments: &[(i16, i16, i16, i16)],
    ) -> BackendResult<()> {
        // Default implementation: draw each segment
        for &(x1, y1, x2, y2) in segments {
            self.draw_line(drawable, gc, x1, y1, x2, y2)?;
        }
        Ok(())
    }

    /// Draw points
    fn draw_points(
        &mut self,
        drawable: BackendDrawable,
        gc: &BackendGC,
        points: &[Point],
    ) -> BackendResult<()>;

    /// Draw text with X11 ImageText semantics: the box from the baseline
    /// origin `(x, y)` up by the font ascent, down by its descent and as
    /// wide as the text advance is filled with the GC background, then the
    /// glyphs are drawn in the foreground with the GC font. The server
    /// passes a GC with function Copy and fill style Solid (ImageText
    /// ignores both); plane mask and clip apply.
    fn draw_text(
        &mut self,
        drawable: BackendDrawable,
        gc: &BackendGC,
        x: i16,
        y: i16,
        text: &str,
    ) -> BackendResult<()>;

    /// Draw text with X11 PolyText semantics: only the glyph foreground is
    /// drawn (baseline origin `(x, y)`, GC font), through the GC function,
    /// plane mask, fill style and clip; the background is left untouched.
    ///
    /// The default falls back to [`Backend::draw_text`] (which also fills
    /// the background box).
    fn draw_poly_text(
        &mut self,
        drawable: BackendDrawable,
        gc: &BackendGC,
        x: i16,
        y: i16,
        text: &str,
    ) -> BackendResult<()> {
        self.draw_text(drawable, gc, x, y, text)
    }

    /// Draw arcs (elliptical arcs)
    fn draw_arcs(
        &mut self,
        drawable: BackendDrawable,
        gc: &BackendGC,
        arcs: &[Arc],
    ) -> BackendResult<()>;

    /// Fill arcs (pie slices)
    fn fill_arcs(
        &mut self,
        drawable: BackendDrawable,
        gc: &BackendGC,
        arcs: &[Arc],
    ) -> BackendResult<()>;

    /// Fill polygon
    fn fill_polygon(
        &mut self,
        drawable: BackendDrawable,
        gc: &BackendGC,
        points: &[Point],
    ) -> BackendResult<()>;

    /// Copy area from one drawable to another
    #[allow(clippy::too_many_arguments)]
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
    ) -> BackendResult<()>;

    /// Copy one bit plane of `src` to `dst` (CopyPlane)
    ///
    /// `plane` has exactly one bit set. Source pixels whose `plane` bit is 1
    /// are drawn in the GC foreground, 0 bits in the GC background, combined
    /// with the destination through the GC function, plane mask and clip.
    /// The server has already clipped the source rectangle to the source
    /// drawable's bounds.
    ///
    /// Default implementation: read the source with `get_image` (ZPixmap),
    /// extract the plane into an XYBitmap and write it with `put_image`,
    /// which applies foreground/background exactly as CopyPlane requires.
    #[allow(clippy::too_many_arguments)]
    fn copy_plane(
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
        plane: u32,
    ) -> BackendResult<()> {
        if width == 0 || height == 0 {
            return Ok(());
        }
        let (depth, _visual, data) =
            self.get_image(src, src_x, src_y, width, height, 0xffff_ffff, 2)?;
        let bitmap = plane_to_bitmap(width, height, depth, &data, plane)
            .ok_or("CopyPlane: unsupported source image layout")?;
        self.put_image(dst, gc, width, height, dst_x, dst_y, 1, 0, &bitmap)
    }

    // Pixmap operations

    /// Create a pixmap (off-screen drawable)
    fn create_pixmap(&mut self, width: u16, height: u16, depth: u8) -> BackendResult<usize>;

    /// Free a pixmap
    fn free_pixmap(&mut self, pixmap: usize) -> BackendResult<()>;

    // Image operations

    /// Put image data to a drawable
    ///
    /// # Arguments
    /// * `drawable` - Target window or pixmap
    /// * `gc` - Graphics context (for clipping, etc.)
    /// * `width` - Image width in pixels
    /// * `height` - Image height in pixels
    /// * `dst_x` - Destination X coordinate
    /// * `dst_y` - Destination Y coordinate
    /// * `depth` - Bits per pixel (1, 8, 16, 24, 32)
    /// * `format` - Image format (0=Bitmap, 1=XYPixmap, 2=ZPixmap)
    /// * `data` - Raw image data
    #[allow(clippy::too_many_arguments)]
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
    ) -> BackendResult<()>;

    /// Get image data from a drawable
    ///
    /// # Arguments
    /// * `drawable` - Source window or pixmap
    /// * `x` - Source X coordinate
    /// * `y` - Source Y coordinate
    /// * `width` - Image width in pixels
    /// * `height` - Image height in pixels
    /// * `plane_mask` - Plane mask (usually 0xFFFFFFFF for all planes)
    /// * `format` - Desired image format (typically 2=ZPixmap)
    ///
    /// # Returns
    /// Returns (depth, visual_id, image_data) tuple
    #[allow(clippy::too_many_arguments)]
    fn get_image(
        &mut self,
        drawable: BackendDrawable,
        x: i16,
        y: i16,
        width: u16,
        height: u16,
        plane_mask: u32,
        format: u8,
    ) -> BackendResult<(u8, u32, Vec<u8>)>;

    // Cursor operations

    /// Create a standard cursor from a glyph index in the cursor font
    ///
    /// Returns a backend cursor handle that can be used with set_window_cursor.
    /// The glyph index corresponds to the X11 cursor font character.
    fn create_standard_cursor(
        &mut self,
        cursor_shape: StandardCursor,
    ) -> BackendResult<BackendCursor> {
        // Default implementation: return NONE (no cursor change)
        let _ = cursor_shape;
        Ok(BackendCursor::NONE)
    }

    /// Create a cursor from a cursor-font glyph with explicit colours
    /// (CreateGlyphCursor).
    ///
    /// Default implementation: create the standard cursor, then recolour it
    /// if the colours differ from the default black-on-white.
    fn create_glyph_cursor(
        &mut self,
        cursor_shape: StandardCursor,
        foreground: CursorColor,
        background: CursorColor,
    ) -> BackendResult<BackendCursor> {
        let cursor = self.create_standard_cursor(cursor_shape)?;
        if cursor != BackendCursor::NONE
            && (foreground != CursorColor::BLACK || background != CursorColor::WHITE)
        {
            self.recolor_cursor(cursor, foreground, background)?;
        }
        Ok(cursor)
    }

    /// Create a cursor from a source bitmap and an optional mask bitmap
    /// (CreateCursor).
    ///
    /// `source` and `mask` are backend pixmap handles (depth 1). Source bits
    /// set to 1 are drawn in `foreground`, 0 bits in `background`; only
    /// pixels whose mask bit is 1 are visible (all pixels if `mask` is None).
    /// (`x_hot`, `y_hot`) is the hotspot relative to the source origin.
    ///
    /// Default implementation: fall back to the standard left-pointer cursor
    /// so clients still get a usable cursor on backends without bitmap
    /// cursor support.
    #[allow(clippy::too_many_arguments)]
    fn create_pixmap_cursor(
        &mut self,
        source: usize,
        mask: Option<usize>,
        foreground: CursorColor,
        background: CursorColor,
        x_hot: u16,
        y_hot: u16,
    ) -> BackendResult<BackendCursor> {
        let _ = (source, mask, foreground, background, x_hot, y_hot);
        self.create_standard_cursor(StandardCursor::LeftPtr)
    }

    /// Change the colours of an existing cursor (RecolorCursor)
    ///
    /// Default implementation: no-op (cursor keeps its colours).
    fn recolor_cursor(
        &mut self,
        cursor: BackendCursor,
        foreground: CursorColor,
        background: CursorColor,
    ) -> BackendResult<()> {
        let _ = (cursor, foreground, background);
        Ok(())
    }

    /// Free a cursor
    fn free_cursor(&mut self, _cursor: BackendCursor) -> BackendResult<()> {
        // Default implementation: no-op (most backends use system cursors)
        Ok(())
    }

    /// Set the cursor for a window
    ///
    /// If cursor is BackendCursor::NONE, the window uses its parent's cursor.
    fn set_window_cursor(
        &mut self,
        window: BackendWindow,
        cursor: BackendCursor,
    ) -> BackendResult<()> {
        // Default implementation: no-op
        let _ = (window, cursor);
        Ok(())
    }

    // Event handling

    /// Poll for events from the backend
    /// This should not block - return empty vec if no events
    fn poll_events(&mut self) -> BackendResult<Vec<BackendEvent>>;

    /// Flush any pending operations to the display
    fn flush(&mut self) -> BackendResult<()>;

    /// Wait for events (blocking)
    fn wait_for_event(&mut self) -> BackendResult<BackendEvent>;

    // Font operations

    /// List available system fonts
    /// Returns fonts that can be used for text rendering
    fn list_system_fonts(&mut self) -> BackendResult<Vec<BackendFontInfo>> {
        // Default implementation returns empty list
        // Backends should override this to enumerate actual system fonts
        Ok(Vec::new())
    }

    /// Query font metrics for a specific font by name
    /// Returns detailed font metrics if the font is available
    fn query_font_metrics(&mut self, _font_name: &str) -> BackendResult<Option<BackendFontInfo>> {
        // Default implementation returns None
        // Backends can override to query real font metrics from the system
        Ok(None)
    }

    /// Names of the fonts matching X11 pattern `pattern` (at most
    /// `max_names`), for backends with their own font catalogue whose
    /// names can be opened as is. `None` (the default) makes the server
    /// match its built-in font names, which every backend maps to a
    /// native font.
    fn list_font_names(
        &mut self,
        _pattern: &str,
        _max_names: u16,
    ) -> BackendResult<Option<Vec<String>>> {
        Ok(None)
    }

    /// Fonts matching `pattern` with their font info (bounds, properties;
    /// per-character metrics may be left out), for backends with their own
    /// font catalogue. `None` (the default) makes the server list names
    /// with [`Backend::list_font_names`] / its built-in names and use
    /// [`Backend::query_font`] for each.
    fn list_fonts_with_info(
        &mut self,
        _pattern: &str,
        _max_names: u16,
    ) -> BackendResult<Option<Vec<(String, FontMetrics)>>> {
        Ok(None)
    }

    /// Complete X11 metrics (QueryFont data: per-character metrics, bounds,
    /// properties) of the font `font_name` renders with on this backend,
    /// or `None` if the backend has no such font.
    ///
    /// The default builds uniform metrics (every character as wide as
    /// `char_width`) from [`Backend::query_font_metrics`].
    fn query_font(&mut self, font_name: &str) -> BackendResult<Option<FontMetrics>> {
        let Some(info) = self.query_font_metrics(font_name)? else {
            return Ok(None);
        };
        // Proportional fonts without a reported width: about half the height
        let width = if info.char_width > 0 {
            info.char_width as i16
        } else {
            ((info.ascent.max(0) + info.descent.max(0)) / 2).max(1)
        };
        let mut metrics = FontMetrics::uniform(
            0,
            255,
            CharInfo::new(0, width, width, info.ascent, info.descent),
            info.ascent,
            info.descent,
        );
        let description = FontDescription {
            foundry: "misc",
            family: &info.family,
            weight: &info.weight,
            slant: &info.slant,
            pixel_size: (info.ascent.max(0) + info.descent.max(0)) as u32,
            resolution: 75,
            spacing: if info.char_width > 0 { 'm' } else { 'p' },
            average_width: width as u32,
            registry: &info.registry,
            encoding: &info.encoding,
        };
        metrics.properties = description.properties(info.ascent, info.descent);
        Ok(Some(metrics))
    }

    /// Font info of `font_name` for ListFontsWithInfo (bounds, ranges,
    /// properties; the per-character metrics are not sent), for listing
    /// many fonts. Backends whose [`Backend::query_font`] is expensive may
    /// answer from fewer characters (bounds then approximate). The
    /// default is `query_font`.
    fn query_font_info(&mut self, font_name: &str) -> BackendResult<Option<FontMetrics>> {
        self.query_font(font_name)
    }

    /// Called when a client opens font `font_id` (its X11 XID) by `name`.
    /// [`BackendGC::font`] holds these ids, so backends that render text
    /// with real fonts can open a native counterpart here.
    fn open_font(&mut self, _font_id: u32, _name: &str) -> BackendResult<()> {
        Ok(())
    }

    /// Called when font `font_id` (previously passed to `open_font`) is closed
    fn close_font(&mut self, _font_id: u32) -> BackendResult<()> {
        Ok(())
    }

    // Keyboard

    /// The keyboard layout matching the keycodes this backend reports in
    /// key events. None selects the default evdev (+8) US layout, which
    /// every backend that does not forward an upstream keymap must use
    /// (see `backend::keymap`).
    fn keyboard_layout(&mut self) -> Option<KeyboardLayout> {
        None
    }

    // Window hierarchy and decoration

    /// Move `window` under `new_parent` at (x, y) in the parent's
    /// coordinate space (ReparentWindow). `new_parent` None means the root.
    fn reparent_window(
        &mut self,
        window: BackendWindow,
        new_parent: Option<BackendWindow>,
        x: i16,
        y: i16,
    ) -> BackendResult<()> {
        let _ = (window, new_parent, x, y);
        Ok(())
    }

    /// Set the border width and border pixel of a window
    fn set_window_border(
        &mut self,
        window: BackendWindow,
        width: u16,
        pixel: Option<u32>,
    ) -> BackendResult<()> {
        let _ = (window, width, pixel);
        Ok(())
    }

    /// Set the background of `window` (ChangeWindowAttributes /
    /// CreateWindow CWBackPixel, CWBackPixmap). Nothing is repainted:
    /// the background is used by later `clear_area` calls and exposures.
    /// Backends that keep window contents themselves may fill an unmapped
    /// window with it (its contents are undefined until it is mapped).
    fn set_window_background(
        &mut self,
        window: BackendWindow,
        background: WindowBackground,
    ) -> BackendResult<()> {
        let _ = (window, background);
        Ok(())
    }

    /// Tile the border of `window` with `pixmap` (CWBorderPixmap). The
    /// pixmap contents are copied now (the pixmap may be freed or changed
    /// afterwards), and the tile origin is the window's interior origin.
    /// The border keeps this tile across `set_window_border` calls with
    /// `pixel` None; a border pixel replaces it.
    fn set_window_border_pixmap(
        &mut self,
        window: BackendWindow,
        pixmap: usize,
    ) -> BackendResult<()> {
        let _ = (window, pixmap);
        Ok(())
    }

    /// Give `window` the border tile of `parent` (CWBorderPixmap
    /// CopyFromParent when the parent has a pixmap border; pixel borders
    /// are copied by the server through `set_window_border`).
    fn copy_window_border_pixmap(
        &mut self,
        window: BackendWindow,
        parent: BackendWindow,
    ) -> BackendResult<()> {
        let _ = (window, parent);
        Ok(())
    }

    /// Shape a native window (SHAPE extension). `rects` are relative to the
    /// window's interior origin (a bounding shape may extend into the border,
    /// i.e. have negative coordinates); None removes the shape of that kind.
    /// The server calls this whenever a shape changes, and again for every
    /// shaped kind after the window is mapped or reparented (backends that
    /// re-create native windows can rely on that).
    fn set_window_shape(
        &mut self,
        window: BackendWindow,
        kind: ShapeKind,
        rects: Option<&[Rectangle]>,
    ) -> BackendResult<()> {
        let _ = (window, kind, rects);
        Ok(())
    }

    /// COMPOSITE redirection: `redirected` = the server now renders the
    /// window's contents off-screen (into a backing pixmap), so the native
    /// window must not be shown; false = show the window natively again
    /// (only called for windows the server considers mapped). The default
    /// unmaps / maps the native window.
    fn set_window_redirected(
        &mut self,
        window: BackendWindow,
        redirected: bool,
    ) -> BackendResult<()> {
        if redirected {
            self.unmap_window(window)
        } else {
            self.map_window(window)
        }
    }

    /// Whether `get_image` of a native window already returns what its
    /// mapped child windows show over it (children drawn into a shared
    /// buffer, or a native server reading the screen). When false (the
    /// default) the server composes the children itself for reads with
    /// IncludeInferiors semantics (GetImage of a window, CopyArea with an
    /// IncludeInferiors GC, RENDER pictures).
    fn window_images_include_inferiors(&self) -> bool {
        false
    }

    /// Show the root window contents natively: `pixmap` (a backend pixmap
    /// of `width` x `height`) holds them and was drawn since the last
    /// call. Called after request batches that changed the root contents.
    /// The default does nothing (the native desktop keeps its own
    /// background). Backends showing it may report pointer and keyboard
    /// input on it with `BackendWindow::ROOT`.
    fn show_root(&mut self, pixmap: usize, width: u16, height: u16) -> BackendResult<()> {
        let _ = (pixmap, width, height);
        Ok(())
    }

    /// Show or hide the pointer cursor (XFIXES HideCursor / ShowCursor)
    fn set_cursor_visible(&mut self, visible: bool) -> BackendResult<()> {
        let _ = visible;
        Ok(())
    }

    /// Move the native pointer to (`x`, `y`) in root (screen) coordinates
    /// (WarpPointer, XTEST motion, XIWarpPointer, pointer barriers). The
    /// server has already updated its own pointer position and sent the
    /// resulting events; the backend should not report the warp back as
    /// motion if it can tell it apart (the server ignores one backend
    /// motion to exactly this position). The default does nothing: the
    /// native pointer cannot be moved (Wayland).
    fn warp_pointer(&mut self, x: i16, y: i16) -> BackendResult<()> {
        let _ = (x, y);
        Ok(())
    }

    // Native clipboard

    /// Whether this backend bridges `selection` with a native clipboard.
    /// The server only bridges supported selections.
    fn clipboard_supported(&self, selection: ClipboardSelection) -> bool {
        let _ = selection;
        false
    }

    /// Put text on the native clipboard (an X client owns the selection).
    /// Must not produce a `BackendEvent::ClipboardChanged`.
    fn clipboard_set_text(
        &mut self,
        selection: ClipboardSelection,
        text: &str,
    ) -> BackendResult<()> {
        let _ = (selection, text);
        Ok(())
    }

    /// Read the text currently on the native clipboard (None = empty or
    /// not text)
    fn clipboard_get_text(
        &mut self,
        selection: ClipboardSelection,
    ) -> BackendResult<Option<String>> {
        let _ = selection;
        Ok(None)
    }

    /// Lazily offer `selection` on the native clipboard on behalf of the
    /// X owner (a promise, no data yet). When a native application wants
    /// the data the backend reports `BackendEvent::ClipboardRequest` and
    /// the server answers with `clipboard_provide`. Like
    /// `clipboard_set_text`, the offer must not produce a
    /// `ClipboardChanged`. Returns false when the backend has no promise
    /// mechanism: the server then pushes the text eagerly.
    fn clipboard_offer(&mut self, selection: ClipboardSelection) -> BackendResult<bool> {
        let _ = selection;
        Ok(false)
    }

    /// Answer the pending `ClipboardRequest`s of `selection` (None = the
    /// X owner could not provide text). The text also answers later
    /// requests for the same offer.
    fn clipboard_provide(
        &mut self,
        selection: ClipboardSelection,
        text: Option<&str>,
    ) -> BackendResult<()> {
        let _ = (selection, text);
        Ok(())
    }

    /// Withdraw a lazy offer that can no longer be fulfilled (its X owner
    /// went away before the data was fetched). Leaves the native clipboard
    /// alone if another application owns it by now.
    fn clipboard_withdraw(&mut self, selection: ClipboardSelection) -> BackendResult<()> {
        let _ = selection;
        Ok(())
    }
}

/// Extract bit plane `plane` of a ZPixmap image (as returned by
/// [`Backend::get_image`] with format 2) into an XYBitmap: rows padded to 32
/// bits, LSB-first bit order (the layout announced in the connection setup).
/// Returns None if the image layout is not understood.
pub fn plane_to_bitmap(
    width: u16,
    height: u16,
    depth: u8,
    data: &[u8],
    plane: u32,
) -> Option<Vec<u8>> {
    let pixels = super::ximage::decode_image(width, height, depth, 2, data, 0, 0)?;
    let (w, h) = (width as usize, height as usize);
    let stride = w.div_ceil(32) * 4;
    let mut out = vec![0u8; stride * h];
    for y in 0..h {
        for x in 0..w {
            if pixels[y * w + x] & plane != 0 {
                out[y * stride + x / 8] |= 1 << (x % 8);
            }
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn no_pixmaps(_: u32) -> Option<usize> {
        None
    }

    fn le_words(words: &[u32]) -> Vec<u8> {
        words.iter().flat_map(|w| w.to_le_bytes()).collect()
    }

    #[test]
    fn parse_value_list_in_bit_order() {
        let mask = gc_mask::FUNCTION | gc_mask::FOREGROUND | gc_mask::DASHES;
        let data = le_words(&[6, 0x00ff00, 3]);
        let vals = parse_gc_value_list(mask, &data, true);
        assert_eq!(
            vals,
            vec![
                (gc_mask::FUNCTION, 6),
                (gc_mask::FOREGROUND, 0x00ff00),
                (gc_mask::DASHES, 3)
            ]
        );
    }

    #[test]
    fn parse_value_list_big_endian_and_truncated() {
        let mask = gc_mask::PLANE_MASK | gc_mask::BACKGROUND;
        let mut data: Vec<u8> = 0x1234_5678u32.to_be_bytes().to_vec();
        data.extend_from_slice(&[0, 0]); // truncated second word
        let vals = parse_gc_value_list(mask, &data, false);
        assert_eq!(vals, vec![(gc_mask::PLANE_MASK, 0x1234_5678)]);
    }

    #[test]
    fn parse_ignores_unknown_bits() {
        let mask = (1 << 23) | gc_mask::ARC_MODE;
        let data = le_words(&[0]);
        let vals = parse_gc_value_list(mask, &data, true);
        assert_eq!(vals, vec![(gc_mask::ARC_MODE, 0)]);
    }

    #[test]
    fn apply_all_values() {
        let mut gc = BackendGC::default();
        let pix = |id: u32| match id {
            0x100 => Some(7usize),
            0x200 => Some(8),
            0x300 => Some(9),
            _ => None,
        };
        let vals = vec![
            (gc_mask::FUNCTION, 6),
            (gc_mask::PLANE_MASK, 0xff),
            (gc_mask::FOREGROUND, 0x112233),
            (gc_mask::BACKGROUND, 0x445566),
            (gc_mask::LINE_WIDTH, 3),
            (gc_mask::LINE_STYLE, 2),
            (gc_mask::CAP_STYLE, 3),
            (gc_mask::JOIN_STYLE, 2),
            (gc_mask::FILL_STYLE, 3),
            (gc_mask::FILL_RULE, 1),
            (gc_mask::TILE, 0x100),
            (gc_mask::STIPPLE, 0x200),
            (gc_mask::TILE_STIPPLE_X_ORIGIN, (-5i32) as u32),
            (gc_mask::TILE_STIPPLE_Y_ORIGIN, 6),
            (gc_mask::FONT, 0x42),
            (gc_mask::SUBWINDOW_MODE, 1),
            (gc_mask::GRAPHICS_EXPOSURES, 0),
            (gc_mask::CLIP_X_ORIGIN, 10),
            (gc_mask::CLIP_Y_ORIGIN, (-2i32) as u32),
            (gc_mask::CLIP_MASK, 0x300),
            (gc_mask::DASH_OFFSET, 2),
            (gc_mask::DASHES, 5),
            (gc_mask::ARC_MODE, 0),
        ];
        gc.apply_values(&vals, &pix).unwrap();
        assert_eq!(gc.function, GCFunction::Xor);
        assert_eq!(gc.plane_mask, 0xff);
        assert_eq!(gc.foreground, 0x112233);
        assert_eq!(gc.background, 0x445566);
        assert_eq!(gc.line_width, 3);
        assert_eq!(gc.line_style, LineStyle::DoubleDash);
        assert_eq!(gc.cap_style, CapStyle::Projecting);
        assert_eq!(gc.join_style, JoinStyle::Bevel);
        assert_eq!(gc.fill_style, FillStyle::OpaqueStippled);
        assert_eq!(gc.fill_rule, FillRule::Winding);
        assert_eq!(gc.tile, Some(7));
        assert_eq!(gc.stipple, Some(8));
        assert_eq!((gc.ts_x_origin, gc.ts_y_origin), (-5, 6));
        assert_eq!(gc.font, Some(0x42));
        assert_eq!(gc.subwindow_mode, 1);
        assert!(!gc.graphics_exposures);
        assert_eq!((gc.clip_x_origin, gc.clip_y_origin), (10, -2));
        assert_eq!(gc.clip_mask, Some(9));
        assert_eq!(gc.dash_offset, 2);
        assert_eq!(gc.dashes, vec![5, 5]);
        assert_eq!(gc.arc_mode, ArcMode::Chord);
        assert!(!gc.is_plain_copy());
    }

    #[test]
    fn invalid_values_are_rejected() {
        let mut gc = BackendGC::default();
        assert!(gc.apply_value(gc_mask::FUNCTION, 16, &no_pixmaps).is_err());
        assert!(gc.apply_value(gc_mask::LINE_STYLE, 3, &no_pixmaps).is_err());
        assert!(gc.apply_value(gc_mask::DASHES, 0, &no_pixmaps).is_err());
        assert!(gc.apply_value(gc_mask::ARC_MODE, 2, &no_pixmaps).is_err());
        assert!(gc.apply_value(1 << 23, 0, &no_pixmaps).is_err());
        assert_eq!(gc, BackendGC::default());
    }

    #[test]
    fn clip_mask_and_rectangles_are_exclusive() {
        let mut gc = BackendGC::default();
        assert!(!gc.has_clip());
        gc.set_clip_rectangles(
            5,
            6,
            vec![Rectangle {
                x: 1,
                y: 2,
                width: 3,
                height: 4,
            }],
            3,
        );
        assert!(gc.has_clip());
        assert_eq!(
            gc.clip_rectangles_absolute().unwrap(),
            vec![Rectangle {
                x: 6,
                y: 8,
                width: 3,
                height: 4
            }]
        );
        assert_eq!(gc.clip_ordering, 3);
        // Setting clip-mask None via ChangeGC clears the rectangles
        gc.apply_value(gc_mask::CLIP_MASK, 0, &no_pixmaps).unwrap();
        assert!(!gc.has_clip());
        // Setting a clip mask pixmap, then rectangles, clears the mask
        gc.apply_value(gc_mask::CLIP_MASK, 0x10, &|_| Some(3))
            .unwrap();
        assert_eq!(gc.clip_mask, Some(3));
        gc.set_clip_rectangles(0, 0, vec![], 0);
        assert_eq!(gc.clip_mask, None);
        assert_eq!(gc.clip_rectangles, Some(vec![]));
    }

    #[test]
    fn set_dashes_validation_and_pattern() {
        let mut gc = BackendGC::default();
        assert_eq!(gc.dash_pattern(), vec![4, 4]);
        assert!(!gc.set_dashes(1, &[]));
        assert!(!gc.set_dashes(1, &[3, 0]));
        assert_eq!(gc.dash_offset, 0);
        assert!(gc.set_dashes(7, &[1, 2, 3]));
        assert_eq!(gc.dash_offset, 7);
        assert_eq!(gc.dashes, vec![1, 2, 3]);
        // Odd lists repeat to form an even on/off pattern
        assert_eq!(gc.dash_pattern(), vec![1, 2, 3, 1, 2, 3]);
    }

    #[test]
    fn copy_from_respects_mask() {
        let src = BackendGC {
            function: GCFunction::Xor,
            foreground: 1,
            background: 2,
            line_width: 9,
            dashes: vec![2, 3],
            dash_offset: 4,
            clip_rectangles: Some(vec![]),
            arc_mode: ArcMode::Chord,
            font: Some(5),
            ..Default::default()
        };
        let mut dst = BackendGC::default();
        dst.copy_from(
            &src,
            gc_mask::FUNCTION | gc_mask::DASHES | gc_mask::CLIP_MASK | gc_mask::FONT,
        );
        assert_eq!(dst.function, GCFunction::Xor);
        assert_eq!(dst.dashes, vec![2, 3]);
        assert_eq!(dst.dash_offset, 0);
        assert_eq!(dst.clip_rectangles, Some(vec![]));
        assert_eq!(dst.font, Some(5));
        assert_eq!(dst.foreground, 0);
        assert_eq!(dst.line_width, 0);
        assert_eq!(dst.arc_mode, ArcMode::PieSlice);

        let mut all = BackendGC::default();
        all.copy_from(&src, gc_mask::ALL);
        assert_eq!(all, src);
    }

    #[test]
    fn gc_functions() {
        for v in 0..16 {
            assert_eq!(gc_function_from_u32(v).unwrap() as u32, v);
        }
        assert_eq!(gc_function_from_u32(16), None);
        assert_eq!(apply_gc_function(GCFunction::Xor, 0b1100, 0b1010), 0b0110);
        assert_eq!(apply_gc_function(GCFunction::Invert, 0, 0), !0);
        assert_eq!(apply_gc_function(GCFunction::NoOp, 1, 2), 2);
        assert_eq!(
            apply_gc_function(GCFunction::AndInverted, 0b1100, 0b1010),
            0b0010
        );
    }

    #[test]
    fn plane_to_bitmap_extracts_one_plane() {
        // 3x2 depth-24 ZPixmap (32 bpp BGRX): plane 0x100 = bit 0 of green
        let px: [u32; 6] = [0x000100, 0x000000, 0xffffff, 0x0000ff, 0x00ff00, 0x000101];
        let data: Vec<u8> = px.iter().flat_map(|p| p.to_le_bytes()).collect();
        let bm = plane_to_bitmap(3, 2, 24, &data, 0x100).unwrap();
        // rows padded to 4 bytes, LSB first: row 0 = 1,0,1; row 1 = 0,1,1
        assert_eq!(bm, vec![0b101, 0, 0, 0, 0b110, 0, 0, 0]);
        // depth-1 source in bitmap layout passes through bit 0
        let bm = plane_to_bitmap(9, 1, 1, &[0xa5, 0x01, 0, 0], 1).unwrap();
        assert_eq!(bm, vec![0xa5, 0x01, 0, 0]);
        assert!(plane_to_bitmap(1, 1, 24, &[0; 4], 1).is_some());
        assert!(plane_to_bitmap(2, 2, 24, &[0; 3], 1).is_none());
    }

    #[test]
    fn cursor_color_conversion() {
        assert_eq!(CursorColor::WHITE.to_rgb24(), 0xffffff);
        let c = CursorColor {
            red: 0x1234,
            green: 0xabcd,
            blue: 0x00ff,
        };
        assert_eq!(c.to_rgb24(), 0x12ab00);
    }
}
