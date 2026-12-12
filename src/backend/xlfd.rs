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
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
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
#[derive(Debug, Clone, PartialEq, Eq)]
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
}

impl FontRequest {
    /// Whether the weight calls for a bold face
    pub fn is_bold(&self) -> bool {
        self.weight >= 600
    }
}

/// Pixel size used when a name does not specify one (that of `fixed`, 6x13)
pub const DEFAULT_PIXEL_SIZE: u16 = 13;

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

/// Parse `WxH[suffix]` aliases such as `6x13`, `9x15bold`, `7x13B`, `6x13O`
fn parse_cell_alias(name: &str) -> Option<FontRequest> {
    let (w, rest) = name.split_once('x')?;
    if w.is_empty() || !w.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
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
    })
}

/// Turn an X11 font name (XLFD, XLFD pattern or alias) into a native font
/// request. Never fails: unknown names map to something sensible (`fixed`).
pub fn parse_font_name(name: &str) -> FontRequest {
    let lower = name.trim().to_ascii_lowercase();

    match lower.as_str() {
        "" | "fixed" | "*" => return FontRequest::default(),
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

    FontRequest {
        family,
        generic,
        weight,
        italic,
        pixel_size,
    }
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
        assert_eq!(parse_font_name("fixed"), FontRequest::default());
        assert_eq!(parse_font_name("FIXED"), FontRequest::default());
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
        assert_eq!(r, FontRequest::default());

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
