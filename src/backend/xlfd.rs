//! Mapping of X11 font names to native font requests
//!
//! X clients open core fonts by XLFD name
//! (`-foundry-family-weight-slant-setwidth-addstyle-pixels-points-resx-resy-spacing-avgwidth-registry-encoding`)
//! or by alias (`fixed`, `9x15bold`, `variable`, ...). Backends that render
//! text with native fonts (Windows GDI, macOS Core Text) use
//! [`parse_font_name`] to turn such a name into a [`FontRequest`]: a family
//! to try first, a generic fallback class, weight, slant and pixel size.

/// Generic family class, used when the requested family is an X core bitmap
/// family (or is missing on the host)
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum GenericFamily {
    Monospace,
    SansSerif,
    Serif,
}

impl GenericFamily {
    /// Stable integer code (0 = monospace, 1 = sans-serif, 2 = serif), used
    /// across FFI boundaries
    pub fn code(self) -> i32 {
        match self {
            GenericFamily::Monospace => 0,
            GenericFamily::SansSerif => 1,
            GenericFamily::Serif => 2,
        }
    }
}

/// Native font wanted for an X11 font name
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct FontRequest {
    /// Specific family to try first (lowercase, as written in the name).
    /// `None` for X core families (fixed, helvetica, ...) that have no
    /// native counterpart: use a face of [`Self::generic`] instead.
    pub family: Option<String>,
    /// Fallback class when `family` is `None` or not installed
    pub generic: GenericFamily,
    /// CSS-style weight: 100 (thin) .. 400 (regular) .. 700 (bold) .. 900
    pub weight: u16,
    /// Italic or oblique slant
    pub italic: bool,
    /// Em size in pixels
    pub pixel_size: u16,
    /// Character cell width in pixels for character cell / monospace
    /// fonts naming one (XLFD average width / 10, the `W` of `WxH`
    /// aliases): the native face is scaled horizontally so every cell is
    /// this wide. `None`: the face's natural width.
    pub char_width: Option<u16>,
}

impl FontRequest {
    /// Whether the weight calls for a bold face
    pub fn is_bold(&self) -> bool {
        self.weight >= 600
    }
}

/// Pixel size used when a name does not specify one (that of `fixed`, 6x13)
pub const DEFAULT_PIXEL_SIZE: u16 = 13;

/// Cell width of `fixed` (6x13)
pub const FIXED_CHAR_WIDTH: u16 = 6;

/// Largest pixel size honoured (guards against absurd requests)
const MAX_PIXEL_SIZE: u16 = 512;

/// Resolution assumed when a name gives a point size without a resolution
const DEFAULT_DPI: u32 = 75;

impl Default for FontRequest {
    /// The `fixed` font
    fn default() -> Self {
        FontRequest {
            family: None,
            generic: GenericFamily::Monospace,
            weight: 400,
            italic: false,
            pixel_size: DEFAULT_PIXEL_SIZE,
            char_width: None,
        }
    }
}

impl FontRequest {
    /// The `fixed` font: 6x13 character cells
    pub fn fixed() -> Self {
        FontRequest {
            char_width: Some(FIXED_CHAR_WIDTH),
            ..FontRequest::default()
        }
    }
}

/// Map an XLFD weight name to a CSS weight (`None` for wildcards/unknown)
pub fn weight_value(name: &str) -> Option<u16> {
    let w = match name.to_ascii_lowercase().replace([' ', '-'], "").as_str() {
        "thin" | "hairline" => 100,
        "extralight" | "ultralight" => 200,
        "light" => 300,
        "book" | "regular" | "normal" | "medium" | "roman" => 400,
        "demi" | "demibold" | "semibold" => 600,
        "bold" => 700,
        "extrabold" | "ultrabold" | "heavy" => 800,
        "black" | "ultrablack" => 900,
        _ => return None,
    };
    Some(w)
}

/// Whether an XLFD slant field asks for a slanted face
fn is_slanted(slant: &str) -> bool {
    matches!(slant.to_ascii_lowercase().as_str(), "i" | "o" | "ri" | "ro")
}

/// X core / generic family names: these are bitmap fonts of the X
/// distribution (or fontconfig generic names) with no native counterpart, so
/// they map to a generic class instead of a specific family
fn core_family(family: &str) -> Option<GenericFamily> {
    let g = match family {
        "fixed" | "misc" | "clean" | "terminal" | "courier" | "courier 10 pitch"
        | "lucidatypewriter" | "typewriter" | "console" | "nil" | "mono" | "monospace"
        | "monospaced" | "cursor" => GenericFamily::Monospace,
        "helvetica" | "lucida" | "lucida sans" | "sans" | "sans-serif" | "sans serif"
        | "sansserif" | "open look glyph" | "variable" => GenericFamily::SansSerif,
        "times"
        | "new century schoolbook"
        | "charter"
        | "bitstream charter"
        | "utopia"
        | "lucidabright"
        | "lucida bright"
        | "serif" => GenericFamily::Serif,
        _ => return None,
    };
    Some(g)
}

/// Guess the generic class of a specific family from its name and the
/// XLFD spacing field (`m`/`c` = monospace)
fn guess_generic(family: &str, spacing: Option<&str>) -> GenericFamily {
    if matches!(spacing, Some("m" | "c")) {
        return GenericFamily::Monospace;
    }
    let monospace_hints = [
        "mono",
        "courier",
        "consol",
        "menlo",
        "monaco",
        "code",
        "typewriter",
        "terminal",
        "fixed",
    ];
    if monospace_hints.iter().any(|h| family.contains(h)) {
        return GenericFamily::Monospace;
    }
    let serif_hints = [
        "times",
        "roman",
        "georgia",
        "garamond",
        "palatino",
        "book",
        "baskerville",
        "cambria",
    ];
    if (family.contains("serif") && !family.contains("sans"))
        || serif_hints.iter().any(|h| family.contains(h))
    {
        return GenericFamily::Serif;
    }
    if spacing == Some("p") {
        GenericFamily::SansSerif
    } else if family.is_empty() {
        GenericFamily::Monospace
    } else {
        GenericFamily::SansSerif
    }
}

/// Parse an unsigned number field (`None` for `*`, `0` or garbage)
fn number(field: Option<&str>) -> Option<u32> {
    let field = field?;
    // Matrix form "[13 0 0 13]": the first element is the size
    let field = field.trim_start_matches('[').split([' ', '~']).next()?;
    field.parse::<u32>().ok().filter(|&n| n > 0)
}

fn clamp_size(px: u32) -> u16 {
    px.clamp(1, MAX_PIXEL_SIZE as u32) as u16
}

/// Cell width in pixels for an XLFD average width in decipixels
fn cell_width(average_width: u32) -> u16 {
    clamp_size((average_width + 5) / 10)
}

/// Parse `WxH[suffix]` aliases such as `6x13`, `9x15bold`, `7x13B`, `6x13O`
fn parse_cell_alias(name: &str) -> Option<FontRequest> {
    let (w, rest) = name.split_once('x')?;
    if w.is_empty() || !w.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let width: u32 = w.parse().ok()?;
    let digits = rest.bytes().take_while(|b| b.is_ascii_digit()).count();
    if digits == 0 {
        return None;
    }
    let height: u32 = rest[..digits].parse().ok()?;
    let suffix = &rest[digits..];
    let (weight, italic) = match suffix {
        "bold" | "b" => (700, false),
        "o" | "i" | "oblique" | "italic" => (400, true),
        "bo" | "boldoblique" | "bolditalic" => (700, true),
        // ja, ko, rk, ... (other charsets) and plain cells
        _ => (400, false),
    };
    Some(FontRequest {
        family: None,
        generic: GenericFamily::Monospace,
        weight,
        italic,
        pixel_size: clamp_size(height),
        char_width: Some(clamp_size(width)),
    })
}

/// Turn an X11 font name (XLFD, XLFD pattern or alias) into a native font
/// request. Never fails: unknown names map to something sensible (`fixed`).
pub fn parse_font_name(name: &str) -> FontRequest {
    let lower = name.trim().to_ascii_lowercase();

    match lower.as_str() {
        "" | "*" => return FontRequest::default(),
        "fixed" => return FontRequest::fixed(),
        "variable" => {
            return FontRequest {
                generic: GenericFamily::SansSerif,
                weight: 700,
                ..FontRequest::default()
            }
        }
        // Glyph fonts (cursor shapes, OPEN LOOK glyphs): no textual
        // equivalent, render their code points with the default face
        "cursor" | "olcursor" | "olglyph-10" | "olglyph-12" | "olglyph-14" | "olglyph-19"
        | "decw$cursor" => {
            return FontRequest {
                pixel_size: 16,
                ..FontRequest::default()
            }
        }
        _ => {}
    }
    if let Some(req) = parse_cell_alias(&lower) {
        return req;
    }

    // XLFD or XLFD pattern; in "*-family-..." the wildcard stands for the
    // leading '-' and the foundry
    let xlfd = match lower.strip_prefix("*-") {
        Some(rest) => Some(format!("*-{rest}")),
        None => lower.strip_prefix('-').map(str::to_string),
    }
    .filter(|rest| rest.contains('-'));
    let Some(xlfd) = xlfd else {
        // Plain family name ("Monospace", "DejaVu Sans Mono", ...)
        let generic = core_family(&lower);
        return FontRequest {
            family: if generic.is_some() {
                None
            } else {
                Some(lower.clone())
            },
            generic: generic.unwrap_or_else(|| guess_generic(&lower, None)),
            ..FontRequest::default()
        };
    };

    // Fields are positional from the start; a '*' spanning several fields
    // in a pattern simply leaves the later ones unknown.
    let fields: Vec<&str> = xlfd.split('-').collect();
    let field = |i: usize| -> Option<&str> {
        fields
            .get(i)
            .copied()
            .filter(|f| !f.is_empty() && !f.contains(['*', '?']))
    };
    let foundry = field(0);
    let spacing = field(10);
    let family = field(1).map(str::to_string);

    let (family, generic) = match family.as_deref() {
        Some(f) => match core_family(f) {
            Some(g) => (None, g),
            None => (family.clone(), guess_generic(f, spacing)),
        },
        None if foundry == Some("misc") => (None, GenericFamily::Monospace),
        None => (None, guess_generic("", spacing)),
    };
    // The spacing field picks the class of face whatever the family says
    let generic = match spacing {
        Some("m" | "c") => GenericFamily::Monospace,
        Some("p") if generic == GenericFamily::Monospace => GenericFamily::SansSerif,
        _ => generic,
    };

    let weight = field(2).and_then(weight_value).unwrap_or(400);
    let italic = field(3).is_some_and(is_slanted);
    let pixel_size = match number(field(6)) {
        Some(px) => clamp_size(px),
        None => match number(field(7)) {
            Some(decipoints) => {
                let dpi = number(field(9)).unwrap_or(DEFAULT_DPI);
                clamp_size((decipoints * dpi + 360) / 720)
            }
            None => DEFAULT_PIXEL_SIZE,
        },
    };

    // Character cells as wide as the average width says (monospace and
    // character cell fonts only: proportional ones keep their widths)
    let char_width = if generic == GenericFamily::Monospace {
        number(field(11)).map(cell_width)
    } else {
        None
    };

    FontRequest {
        family,
        generic,
        weight,
        italic,
        pixel_size,
        char_width,
    }
}

/// X11 font name pattern matching: case-insensitive, `*` matches any
/// sequence of characters, `?` any single character
pub fn font_pattern_matches(pattern: &str, name: &str) -> bool {
    let p: Vec<char> = pattern.to_lowercase().chars().collect();
    let n: Vec<char> = name.to_lowercase().chars().collect();
    // Iterative wildcard match with single-star backtracking
    let (mut pi, mut ni) = (0, 0);
    let mut star: Option<(usize, usize)> = None;
    while ni < n.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == n[ni]) {
            pi += 1;
            ni += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star = Some((pi, ni));
            pi += 1;
        } else if let Some((sp, sn)) = star {
            pi = sp + 1;
            ni = sn + 1;
            star = Some((sp, sn + 1));
        } else {
            return false;
        }
    }
    p[pi..].iter().all(|&c| c == '*')
}

/// Whether `name` contains pattern wildcards
pub fn has_wildcards(name: &str) -> bool {
    name.contains(['*', '?'])
}

/// Character cell aliases of the X distribution's misc-fixed fonts:
/// (width, height, point size in decipoints, resolution, setwidth, has a
/// bold variant). The first is `fixed`.
const CELL_FONTS: &[(u16, u16, u16, u16, &str, bool)] = &[
    (6, 13, 120, 75, "semicondensed", true),
    (5, 7, 70, 75, "normal", false),
    (5, 8, 80, 75, "normal", false),
    (6, 9, 90, 75, "normal", false),
    (6, 10, 100, 75, "normal", false),
    (6, 12, 120, 75, "semicondensed", false),
    (7, 13, 120, 75, "normal", true),
    (7, 14, 130, 75, "normal", true),
    (8, 13, 120, 75, "normal", true),
    (8, 16, 120, 100, "normal", false),
    (9, 15, 140, 75, "normal", true),
    (9, 18, 120, 100, "normal", true),
    (10, 20, 200, 75, "normal", false),
    (12, 24, 170, 100, "normal", false),
];

/// Core X families offered at the classic 75 and 100 dpi bitmap sizes and
/// as scalable fonts: (foundry, family, spacing, oblique slant letter)
const CORE_FAMILIES: &[(&str, &str, char, &str)] = &[
    ("adobe", "courier", 'm', "o"),
    ("adobe", "helvetica", 'p', "o"),
    ("adobe", "times", 'p', "i"),
    ("b&h", "lucida", 'p', "i"),
    ("b&h", "lucidatypewriter", 'm', "r"),
];

/// Point sizes (decipoints) of the classic bitmap fonts with their pixel
/// sizes at 75 and 100 dpi (as in the X distribution's font names)
const CORE_SIZES: &[(u16, u32, u32)] = &[
    (80, 8, 11),
    (100, 10, 14),
    (120, 12, 17),
    (140, 14, 20),
    (180, 18, 25),
    (240, 24, 34),
];

/// Average width (decipixels) written in a listed name. Proportional
/// fonts: an estimate from the pixel size (the real value is in the
/// QueryFont reply). Monospace fonts: whole pixels of 0.6 em, the cell
/// width opening the name gives (see [`parse_font_name`]).
fn estimated_average_width(pixel_size: u32, spacing: char) -> u32 {
    if spacing == 'p' {
        pixel_size * 55 / 10
    } else {
        ((pixel_size * 6 + 5) / 10).max(1) * 10
    }
}

/// The fonts every backend that renders text with native fonts (Windows,
/// macOS, Wayland, null) offers, in ListFonts order. `fixed` comes first,
/// so a pattern such as `*` opens it.
///
/// - the standard aliases (`fixed`, `variable`, `cursor`, `6x13`,
///   `9x15bold`, ...) and the misc-fixed XLFD names behind them;
/// - the classic core families (courier, helvetica, times, lucida) at
///   the 75/100 dpi bitmap sizes;
/// - the same families as scalable fonts (pixel, point and average width
///   fields `0`), which patterns with a concrete size resolve against
///   (see [`match_font_catalogue`]).
///
/// Backends map all of them to native fonts with [`parse_font_name`].
pub fn builtin_font_names() -> Vec<String> {
    let mut names: Vec<String> = vec!["fixed".into(), "variable".into(), "cursor".into()];
    for &(w, h, _, _, _, bold) in CELL_FONTS {
        names.push(format!("{w}x{h}"));
        if bold {
            names.push(format!("{w}x{h}bold"));
        }
    }
    for registry in ["iso8859-1", "iso10646-1"] {
        for &(w, h, pt, res, setwidth, bold) in CELL_FONTS {
            let weights: &[&str] = if bold {
                &["medium", "bold"]
            } else {
                &["medium"]
            };
            for weight in weights {
                names.push(format!(
                    "-misc-fixed-{weight}-r-{setwidth}--{h}-{pt}-{res}-{res}-c-{}-{registry}",
                    w * 10
                ));
            }
        }
    }
    for &(foundry, family, spacing, oblique) in CORE_FAMILIES {
        for res in [75u32, 100] {
            for &(pt, px75, px100) in CORE_SIZES {
                let px = if res == 75 { px75 } else { px100 };
                for weight in ["medium", "bold"] {
                    for slant in ["r", oblique] {
                        names.push(format!(
                            "-{foundry}-{family}-{weight}-{slant}-normal--{px}-{pt}-{res}-{res}-{spacing}-{}-iso8859-1",
                            estimated_average_width(px, spacing)
                        ));
                    }
                }
            }
        }
    }
    for &(foundry, family, spacing, oblique) in CORE_FAMILIES {
        for registry in ["iso8859-1", "iso10646-1"] {
            for weight in ["medium", "bold"] {
                for slant in ["r", oblique] {
                    names.push(scalable_xlfd(
                        foundry, family, weight, slant, spacing, registry,
                    ));
                }
            }
        }
    }
    dedup_names(names)
}

/// Remove case-insensitive duplicates, keeping the first occurrence
pub fn dedup_names(names: Vec<String>) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    names
        .into_iter()
        .filter(|n| seen.insert(n.to_ascii_lowercase()))
        .collect()
}

fn scalable_xlfd(
    foundry: &str,
    family: &str,
    weight: &str,
    slant: &str,
    spacing: char,
    registry: &str,
) -> String {
    format!("-{foundry}-{family}-{weight}-{slant}-normal--0-0-0-0-{spacing}-0-{registry}")
}

/// Make a string usable as one XLFD field (no '-', no wildcards)
fn xlfd_field(s: &str) -> String {
    s.trim()
        .chars()
        .map(|c| match c {
            '-' | '*' | '?' | '"' | ',' => ' ',
            c => c,
        })
        .collect::<String>()
        .to_ascii_lowercase()
}

/// Scalable XLFD names for a native font reported by
/// [`crate::backend::Backend::list_system_fonts`]: one per registry the
/// backends draw (8-bit text is Latin-1, 16-bit text UCS-2, both mapped to
/// Unicode, so `iso8859-1` and `iso10646-1` are both honest), whatever
/// charset the native font was enumerated under.
pub fn native_font_names(info: &crate::backend::BackendFontInfo) -> Vec<String> {
    let family = xlfd_field(&info.family);
    if family.is_empty() {
        return Vec::new();
    }
    let foundry = info
        .xlfd_name
        .strip_prefix('-')
        .and_then(|rest| rest.split('-').next())
        .map(xlfd_field)
        .filter(|f| !f.trim().is_empty())
        .unwrap_or_else(|| "misc".to_string());
    let weight = Some(xlfd_field(&info.weight))
        .filter(|w| !w.is_empty())
        .unwrap_or_else(|| "medium".into());
    let slant = Some(xlfd_field(&info.slant))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "r".into());
    let spacing = if info.char_width > 0 { 'm' } else { 'p' };
    ["iso8859-1", "iso10646-1"]
        .iter()
        .map(|registry| scalable_xlfd(&foundry, &family, &weight, &slant, spacing, registry))
        // ListFonts replies carry name lengths in one byte
        .filter(|n| n.len() <= 255)
        .collect()
}

/// XLFD fields of a font name or pattern (foundry first), if it is one:
/// `-f-...` or `*-f-...` (the wildcard standing for the leading '-' and
/// the foundry). A pattern with fewer than 14 fields whose last field is
/// `*` is padded with `*` fields, the trailing wildcard spanning the rest.
fn xlfd_fields(name: &str) -> Option<Vec<&str>> {
    let mut fields: Vec<&str> = if let Some(rest) = name.strip_prefix('-') {
        rest.split('-').collect()
    } else if name.starts_with("*-") {
        name.split('-').collect()
    } else {
        return None;
    };
    if fields.len() < 14 && fields.last() == Some(&"*") {
        fields.resize(14, "*");
    }
    (fields.len() == 14).then_some(fields)
}

/// Whether `name` is a scalable XLFD font (pixel size, point size and
/// average width all `0`)
fn is_scalable(fields: &[&str]) -> bool {
    fields[6] == "0" && fields[7] == "0" && fields[11] == "0"
}

/// A concrete number field of a pattern (no wildcard, > 0)
fn size_field(field: &str) -> Option<u32> {
    field.parse::<u32>().ok().filter(|&n| n > 0)
}

/// The instance of scalable font `scalable` that pattern `pattern` asks
/// for, if the pattern gives a concrete pixel or point size and matches
/// the instance (how X servers list scaled instances of scalable fonts)
fn scaled_instance(pattern: &str, scalable: &[&str]) -> Option<String> {
    let p = xlfd_fields(pattern)?;
    let pixel = size_field(p[6]);
    let point = size_field(p[7]);
    if pixel.is_none() && point.is_none() {
        return None;
    }
    let res_of = |f: &str, fallback: u32| size_field(f).unwrap_or(fallback);
    let resx = res_of(p[8], res_of(scalable[8], DEFAULT_DPI));
    let resy = res_of(p[9], res_of(scalable[9], resx));
    let pixel = pixel.unwrap_or_else(|| (point.unwrap_or(0) * resy + 360) / 720);
    if pixel == 0 || pixel > MAX_PIXEL_SIZE as u32 {
        return None;
    }
    let point = point.unwrap_or((pixel * 720 + resy / 2) / resy);
    let average = size_field(p[11]).unwrap_or(0);
    let mut fields: Vec<String> = scalable.iter().map(|f| f.to_string()).collect();
    fields[6] = pixel.to_string();
    fields[7] = point.to_string();
    fields[8] = resx.to_string();
    fields[9] = resy.to_string();
    fields[11] = average.to_string();
    let name = format!("-{}", fields.join("-"));
    font_pattern_matches(pattern, &name).then_some(name)
}

/// Names of `catalogue` matching X11 pattern `pattern`, at most
/// `max_names`, in catalogue order. Scalable fonts match as themselves
/// and, for patterns giving a size, as the scaled instance of that size.
pub fn match_font_catalogue(pattern: &str, catalogue: &[String], max_names: u16) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for name in catalogue {
        if out.len() >= max_names as usize {
            break;
        }
        if let Some(fields) = xlfd_fields(name).filter(|f| is_scalable(f)) {
            if let Some(instance) = scaled_instance(pattern, &fields) {
                if !out.iter().any(|n| n.eq_ignore_ascii_case(&instance)) {
                    out.push(instance);
                }
                continue;
            }
        }
        if font_pattern_matches(pattern, name) {
            out.push(name.clone());
        }
    }
    out
}

/// The standard aliases (and their misc-fixed XLFD names) a server must
/// always be able to open, whatever an upstream font catalogue lacks
pub fn standard_font_names() -> Vec<String> {
    builtin_font_names()
        .into_iter()
        .filter(|n| !n.starts_with('-') || n.starts_with("-misc-fixed-"))
        .collect()
}

/// Native fonts of a backend keyed by X11 font id.
///
/// In X11 a GC keeps using its font after the client closes it (only the
/// id is freed), and toolkits often close a font right after setting it in
/// a GC. Closed fonts are therefore kept (up to [`Self::CLOSED_KEPT`], oldest
/// evicted first) and still resolve until their id is opened again. Methods
/// that drop entries return them so the backend can free native handles.
pub struct FontTable<T> {
    open: std::collections::HashMap<u32, T>,
    closed: std::collections::VecDeque<(u32, T)>,
}

impl<T> Default for FontTable<T> {
    fn default() -> Self {
        FontTable {
            open: std::collections::HashMap::new(),
            closed: std::collections::VecDeque::new(),
        }
    }
}

impl<T> FontTable<T> {
    /// Closed fonts kept alive for GCs that still refer to them
    pub const CLOSED_KEPT: usize = 16;

    /// Register `font` as `id`; returns the entries it replaces
    pub fn insert(&mut self, id: u32, font: T) -> Vec<T> {
        let mut dropped: Vec<T> = self.take_closed(id).into_iter().collect();
        dropped.extend(self.open.insert(id, font));
        dropped
    }

    /// Mark `id` closed; returns entries evicted to stay within the limit
    pub fn close(&mut self, id: u32) -> Vec<T> {
        let mut dropped = Vec::new();
        if let Some(font) = self.open.remove(&id) {
            self.closed.push_back((id, font));
            while self.closed.len() > Self::CLOSED_KEPT {
                dropped.extend(self.closed.pop_front().map(|(_, f)| f));
            }
        }
        dropped
    }

    /// Font for `id`, open or recently closed
    pub fn get(&self, id: u32) -> Option<&T> {
        self.open.get(&id).or_else(|| {
            self.closed
                .iter()
                .rev()
                .find(|(i, _)| *i == id)
                .map(|(_, f)| f)
        })
    }

    /// Remove every entry (for backend teardown)
    pub fn drain(&mut self) -> Vec<T> {
        let mut all: Vec<T> = self.open.drain().map(|(_, f)| f).collect();
        all.extend(self.closed.drain(..).map(|(_, f)| f));
        all
    }

    fn take_closed(&mut self, id: u32) -> Option<T> {
        let pos = self.closed.iter().position(|(i, _)| *i == id)?;
        self.closed.remove(pos).map(|(_, f)| f)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fixed_and_aliases() {
        assert_eq!(parse_font_name("fixed"), FontRequest::fixed());
        assert_eq!(parse_font_name("FIXED"), FontRequest::fixed());
        assert_eq!(parse_font_name("fixed").char_width, Some(6));
        assert_eq!(parse_font_name("fixed").pixel_size, 13);
        let v = parse_font_name("variable");
        assert_eq!(v.generic, GenericFamily::SansSerif);
        assert!(v.is_bold());
        let c = parse_font_name("cursor");
        assert_eq!(c.generic, GenericFamily::Monospace);
        assert_eq!(c.family, None);
    }

    #[test]
    fn cell_aliases() {
        let r = parse_font_name("9x15bold");
        assert_eq!(r.pixel_size, 15);
        assert_eq!(r.weight, 700);
        assert_eq!(r.generic, GenericFamily::Monospace);
        assert_eq!(parse_font_name("6x13").pixel_size, 13);
        assert!(parse_font_name("7x13B").is_bold());
        assert!(parse_font_name("6x13O").italic);
        assert_eq!(parse_font_name("10x20").pixel_size, 20);
        assert!(!parse_font_name("12x24ja").is_bold());
    }

    #[test]
    fn full_xlfd() {
        let r = parse_font_name("-misc-fixed-medium-r-normal--13-120-75-75-c-80-iso8859-1");
        assert_eq!(
            r,
            FontRequest {
                char_width: Some(8),
                ..FontRequest::default()
            }
        );

        let r = parse_font_name("-adobe-helvetica-bold-o-normal--17-120-100-100-p-92-iso8859-1");
        assert_eq!(r.family, None);
        assert_eq!(r.generic, GenericFamily::SansSerif);
        assert_eq!(r.weight, 700);
        assert!(r.italic);
        assert_eq!(r.pixel_size, 17);

        let r = parse_font_name("-adobe-times-medium-i-normal--14-140-75-75-p-74-iso8859-1");
        assert_eq!(r.generic, GenericFamily::Serif);
        assert!(r.italic);
        assert!(!r.is_bold());

        let r = parse_font_name("-*-dejavu sans mono-bold-r-normal--20-*-*-*-m-*-iso10646-1");
        assert_eq!(r.family.as_deref(), Some("dejavu sans mono"));
        assert_eq!(r.generic, GenericFamily::Monospace);
        assert_eq!(r.pixel_size, 20);
        assert!(r.is_bold());

        let r = parse_font_name("-*-Arial-light-r-normal--11-*-*-*-p-*-iso8859-1");
        assert_eq!(r.family.as_deref(), Some("arial"));
        assert_eq!(r.generic, GenericFamily::SansSerif);
        assert_eq!(r.weight, 300);
    }

    #[test]
    fn point_size_and_patterns() {
        // 120 decipoints at 100 dpi = 16.67 px -> 17
        let r = parse_font_name("-*-courier-medium-r-*-*-*-120-100-100-*-*-*-*");
        assert_eq!(r.pixel_size, 17);
        assert_eq!(r.generic, GenericFamily::Monospace);
        // 120 decipoints, no resolution -> 75 dpi = 12.5 -> 13
        assert_eq!(
            parse_font_name("-*-*-*-*-*-*-*-120-*-*-*-*-*-*").pixel_size,
            13
        );
        // Truncated pattern: positional fields still apply
        let r = parse_font_name("-*-helvetica-*-r-*-*-12-*");
        assert_eq!(r.generic, GenericFamily::SansSerif);
        assert_eq!(r.pixel_size, 12);
        assert!(!r.italic);
        // Leading wildcard instead of '-'
        let r = parse_font_name("*-times-bold-r-*-*-18-*");
        assert_eq!(r.generic, GenericFamily::Serif);
        assert_eq!(r.pixel_size, 18);
        assert!(r.is_bold());
        // All wildcards
        assert_eq!(
            parse_font_name("-*-*-*-*-*-*-*-*-*-*-*-*-*-*"),
            FontRequest::default()
        );
        // Matrix pixel size
        assert_eq!(
            parse_font_name("-misc-fixed-medium-r-normal--[13 0 0 13]-*-*-*-c-*-iso10646-1")
                .pixel_size,
            13
        );
        // Absurd size is clamped
        assert_eq!(
            parse_font_name("-*-fixed-*-*-*-*-99999-*-*-*-*-*-*-*").pixel_size,
            512
        );
    }

    #[test]
    fn average_width_and_spacing() {
        // Character cell fonts: the cell is average width / 10 pixels
        let r = parse_font_name("-misc-fixed-medium-r-semicondensed--13-120-75-75-c-60-iso8859-1");
        assert_eq!((r.pixel_size, r.char_width), (13, Some(6)));
        let r = parse_font_name("-misc-fixed-bold-r-normal--15-140-75-75-c-90-iso10646-1");
        assert_eq!((r.pixel_size, r.char_width), (15, Some(9)));
        assert!(r.is_bold());
        // Rounded to whole pixels
        let r = parse_font_name("-adobe-courier-medium-o-normal--14-140-75-75-m-84-iso8859-1");
        assert_eq!(r.char_width, Some(8));
        assert!(r.italic);
        // Wildcard or 0 (scalable) average width: natural width
        let r = parse_font_name("-misc-fixed-medium-r-normal--20-*-*-*-c-*-iso8859-1");
        assert_eq!((r.pixel_size, r.char_width), (20, None));
        let r = parse_font_name("-misc-dejavu sans mono-medium-r-normal--20-0-0-0-m-0-iso10646-1");
        assert_eq!(r.char_width, None);
        // Proportional fonts keep their widths
        let r = parse_font_name("-adobe-helvetica-medium-r-normal--12-120-75-75-p-66-iso8859-1");
        assert_eq!(r.char_width, None);
        // The spacing field picks the class of face
        let r = parse_font_name("-*-helvetica-medium-r-normal--12-*-*-*-m-70-iso8859-1");
        assert_eq!(r.generic, GenericFamily::Monospace);
        assert_eq!(r.char_width, Some(7));
        let r = parse_font_name("-misc-fixed-medium-r-normal--13-*-*-*-p-*-iso8859-1");
        assert_eq!(r.generic, GenericFamily::SansSerif);
        assert_eq!(r.char_width, None);
        // Cell aliases
        assert_eq!(parse_font_name("8x13").char_width, Some(8));
        assert_eq!(parse_font_name("10x20").char_width, Some(10));
        assert_eq!(parse_font_name("9x15bold").char_width, Some(9));
        // Listed monospace names carry whole-pixel average widths, which
        // open at that cell width
        let names = builtin_font_names();
        let m = match_font_catalogue("-*-courier-bold-r-*-*-14-*-*-*-*-*-*-*", &names, 1);
        assert_eq!(
            m,
            vec!["-adobe-courier-bold-r-normal--14-140-75-75-m-80-iso8859-1"]
        );
        assert_eq!(parse_font_name(&m[0]).char_width, Some(8));
        let m = match_font_catalogue("-misc-fixed-medium-r-normal--20-*-iso8859-1", &names, 1);
        assert_eq!(
            m,
            vec!["-misc-fixed-medium-r-normal--20-200-75-75-c-100-iso8859-1"]
        );
        assert_eq!(parse_font_name(&m[0]).char_width, Some(10));
    }

    #[test]
    fn plain_family_names() {
        let r = parse_font_name("Monospace");
        assert_eq!(r.family, None);
        assert_eq!(r.generic, GenericFamily::Monospace);
        let r = parse_font_name("Georgia");
        assert_eq!(r.family.as_deref(), Some("georgia"));
        assert_eq!(r.generic, GenericFamily::Serif);
        let r = parse_font_name("Verdana");
        assert_eq!(r.generic, GenericFamily::SansSerif);
        assert_eq!(r.pixel_size, DEFAULT_PIXEL_SIZE);
    }

    #[test]
    fn weights() {
        assert_eq!(weight_value("demibold"), Some(600));
        assert_eq!(weight_value("Semi Bold"), Some(600));
        assert_eq!(weight_value("black"), Some(900));
        assert_eq!(weight_value("*"), None);
        assert_eq!(GenericFamily::Serif.code(), 2);
    }

    #[test]
    fn builtin_catalogue_offers_standard_aliases() {
        let names = builtin_font_names();
        assert_eq!(names[0], "fixed");
        for alias in [
            "fixed", "cursor", "variable", "6x13", "8x13", "9x15", "9x15bold", "10x20",
        ] {
            assert!(names.iter().any(|n| n == alias), "missing {alias}");
        }
        let fixed = match_font_catalogue("-misc-fixed-*", &names, u16::MAX);
        assert!(fixed
            .iter()
            .any(|n| n.contains("--13-120-75-75-c-60-iso8859-1")));
        assert!(fixed
            .iter()
            .any(|n| n.contains("--15-140-75-75-c-90-iso10646-1")));
        assert!(fixed
            .iter()
            .any(|n| n.contains("--20-200-75-75-c-100-iso8859-1")));
        // Every name is a valid ListFonts entry and maps to a native font
        assert!(names.iter().all(|n| n.len() <= 255 && !has_wildcards(n)));
        assert_eq!(dedup_names(names.clone()).len(), names.len());
        assert_eq!(parse_font_name("9x15").pixel_size, 15);
        // The standard subset excludes the core-family XLFDs
        let std_names = standard_font_names();
        assert!(std_names.iter().any(|n| n == "cursor"));
        assert!(!std_names.iter().any(|n| n.contains("helvetica")));
    }

    #[test]
    fn catalogue_matching_and_scaling() {
        let names = builtin_font_names();
        assert_eq!(match_font_catalogue("*", &names, 1), vec!["fixed"]);
        assert_eq!(match_font_catalogue("FIXED", &names, 10), vec!["fixed"]);
        assert!(match_font_catalogue("nosuchfont", &names, 10).is_empty());
        assert!(match_font_catalogue("-*-nosuchfamily-*", &names, 10).is_empty());
        assert_eq!(match_font_catalogue("*", &names, 5).len(), 5);
        // A classic bitmap size is listed as is
        let m = match_font_catalogue("-*-helvetica-bold-r-normal--12-*", &names, 1);
        assert_eq!(
            m,
            vec!["-adobe-helvetica-bold-r-normal--12-120-75-75-p-66-iso8859-1"]
        );
        // Other sizes come from the scalable font
        let m = match_font_catalogue("-*-helvetica-bold-r-normal--13-*", &names, 10);
        assert_eq!(
            m,
            vec![
                "-adobe-helvetica-bold-r-normal--13-125-75-75-p-0-iso8859-1",
                "-adobe-helvetica-bold-r-normal--13-125-75-75-p-0-iso10646-1",
            ]
        );
        assert_eq!(parse_font_name(&m[0]).pixel_size, 13);
        // Point size + resolution
        let m = match_font_catalogue(
            "-adobe-times-medium-i-normal--*-160-100-100-*-*-iso10646-1",
            &names,
            10,
        );
        assert_eq!(
            m,
            vec!["-adobe-times-medium-i-normal--22-160-100-100-p-0-iso10646-1"]
        );
        // Wildcard sizes list the scalable names themselves
        let m = match_font_catalogue("-*-times-bold-i-*-*-0-*-*-*-*-*-*-*", &names, 10);
        assert!(m.contains(&"-adobe-times-bold-i-normal--0-0-0-0-p-0-iso8859-1".to_string()));
        // Absurd sizes do not scale
        assert!(match_font_catalogue("-*-times-*-*-*-*-9999-*", &names, 10).is_empty());
    }

    #[test]
    fn native_font_catalogue_names() {
        let info = crate::backend::BackendFontInfo {
            xlfd_name: "-*-dejavu-sans-mono-bold-r-normal--12-120-75-75-m-70-iso10646-1".into(),
            family: "DejaVu Sans-Mono".into(),
            weight: "bold".into(),
            slant: "r".into(),
            pixel_size: 12,
            point_size: 120,
            char_width: 7,
            ascent: 9,
            descent: 3,
            registry: "iso10646".into(),
            encoding: "1".into(),
        };
        let names = native_font_names(&info);
        assert_eq!(
            names,
            vec![
                "-misc-dejavu sans mono-bold-r-normal--0-0-0-0-m-0-iso8859-1",
                "-misc-dejavu sans mono-bold-r-normal--0-0-0-0-m-0-iso10646-1",
            ]
        );
        let m = match_font_catalogue("-*-dejavu sans mono-*-*-*-*-20-*", &names, 10);
        assert_eq!(m.len(), 2);
        let r = parse_font_name(&m[0]);
        assert_eq!(r.family.as_deref(), Some("dejavu sans mono"));
        assert_eq!(r.pixel_size, 20);
        assert!(r.is_bold());
    }

    #[test]
    fn font_table_keeps_closed_fonts() {
        let mut t: FontTable<&str> = FontTable::default();
        assert!(t.insert(1, "a").is_empty());
        assert_eq!(t.insert(1, "b"), vec!["a"]);
        assert!(t.close(1).is_empty());
        // Still usable by GCs after close
        assert_eq!(t.get(1), Some(&"b"));
        // Reopening the id frees the closed entry
        assert_eq!(t.insert(1, "c"), vec!["b"]);
        assert_eq!(t.get(1), Some(&"c"));
        assert!(t.close(99).is_empty());
        assert_eq!(t.get(99), None);
    }

    #[test]
    fn font_table_evicts_oldest_closed() {
        let mut t: FontTable<u32> = FontTable::default();
        let n = FontTable::<u32>::CLOSED_KEPT as u32;
        for id in 0..=n {
            t.insert(id, id * 10);
        }
        for id in 0..n {
            assert!(t.close(id).is_empty());
        }
        assert_eq!(t.close(n), vec![0]);
        assert_eq!(t.get(0), None);
        assert_eq!(t.get(1), Some(&10));
        let mut all = t.drain();
        all.sort();
        assert_eq!(all.len(), n as usize);
        assert_eq!(t.get(1), None);
    }
}
