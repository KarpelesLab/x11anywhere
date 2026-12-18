//! X11 font metrics (QueryFont data) shared by the server and the backends
//!
//! [`FontMetrics`] holds everything a QueryFont reply carries: overall
//! bounds, character range, default character, font properties and the
//! per-character [`CharInfo`] array. The server answers QueryFont,
//! QueryTextExtents and ListFontsWithInfo from it and advances PolyText
//! items by it, so client layout matches what the backend renders.

/// Metrics of one character (X11 CHARINFO)
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CharInfo {
    pub left_side_bearing: i16,
    pub right_side_bearing: i16,
    pub character_width: i16,
    pub ascent: i16,
    pub descent: i16,
    pub attributes: u16,
}

impl CharInfo {
    pub const fn new(lsb: i16, rsb: i16, width: i16, ascent: i16, descent: i16) -> Self {
        CharInfo {
            left_side_bearing: lsb,
            right_side_bearing: rsb,
            character_width: width,
            ascent,
            descent,
            attributes: 0,
        }
    }

    /// X11 marks characters missing from a font with all-zero metrics
    pub fn exists(&self) -> bool {
        self.left_side_bearing != 0
            || self.right_side_bearing != 0
            || self.character_width != 0
            || self.ascent != 0
            || self.descent != 0
    }

    /// Little-endian wire encoding (12 bytes)
    pub fn encode(&self) -> [u8; 12] {
        let mut b = [0u8; 12];
        b[0..2].copy_from_slice(&self.left_side_bearing.to_le_bytes());
        b[2..4].copy_from_slice(&self.right_side_bearing.to_le_bytes());
        b[4..6].copy_from_slice(&self.character_width.to_le_bytes());
        b[6..8].copy_from_slice(&self.ascent.to_le_bytes());
        b[8..10].copy_from_slice(&self.descent.to_le_bytes());
        b[10..12].copy_from_slice(&self.attributes.to_le_bytes());
        b
    }

    /// Decode a little-endian CHARINFO (`bytes` must hold at least 12 bytes)
    pub fn decode(bytes: &[u8]) -> Self {
        let i = |o: usize| i16::from_le_bytes([bytes[o], bytes[o + 1]]);
        CharInfo {
            left_side_bearing: i(0),
            right_side_bearing: i(2),
            character_width: i(4),
            ascent: i(6),
            descent: i(8),
            attributes: u16::from_le_bytes([bytes[10], bytes[11]]),
        }
    }
}

/// Value of a font property
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FontPropValue {
    /// An atom, given by name (interned by the server when replying)
    Atom(String),
    /// A 32-bit integer (CARD32 or INT32)
    Card(u32),
}

/// A font property (name atom + value)
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FontProp {
    pub name: String,
    pub value: FontPropValue,
}

impl FontProp {
    pub fn atom(name: &str, value: &str) -> Self {
        FontProp {
            name: name.to_string(),
            value: FontPropValue::Atom(value.to_string()),
        }
    }

    pub fn card(name: &str, value: u32) -> Self {
        FontProp {
            name: name.to_string(),
            value: FontPropValue::Card(value),
        }
    }
}

/// Font properties whose values are atoms (string-valued XLFD and
/// X Logical Font Description properties); all others are integers
pub fn is_atom_property(name: &str) -> bool {
    matches!(
        name,
        "FOUNDRY"
            | "FAMILY_NAME"
            | "WEIGHT_NAME"
            | "SLANT"
            | "SETWIDTH_NAME"
            | "ADD_STYLE_NAME"
            | "SPACING"
            | "CHARSET_REGISTRY"
            | "CHARSET_ENCODING"
            | "FONT"
            | "FONT_NAME"
            | "FACE_NAME"
            | "FULL_NAME"
            | "COPYRIGHT"
            | "NOTICE"
            | "FONT_TYPE"
            | "FONT_VERSION"
            | "RASTERIZER_NAME"
            | "RASTERIZER_VERSION"
            | "CHARSET_COLLECTIONS"
            | "CLASSIFICATION"
            | "DEVICE_FONT_NAME"
            | "FONTNAME_REGISTRY"
            | "_ADOBE_POSTSCRIPT_FONTNAME"
    )
}

/// Overall extents of a string (QueryTextExtents reply values)
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TextExtents {
    pub width: i32,
    pub left: i32,
    pub right: i32,
    pub ascent: i16,
    pub descent: i16,
}

/// Complete metrics of an X11 font (the contents of a QueryFont reply)
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FontMetrics {
    pub min_bounds: CharInfo,
    pub max_bounds: CharInfo,
    pub min_char_or_byte2: u16,
    pub max_char_or_byte2: u16,
    pub default_char: u16,
    /// 0 = LeftToRight, 1 = RightToLeft
    pub draw_direction: u8,
    pub min_byte1: u8,
    pub max_byte1: u8,
    pub all_chars_exist: bool,
    pub font_ascent: i16,
    pub font_descent: i16,
    pub properties: Vec<FontProp>,
    /// One entry per character of the range, row-major for matrix fonts.
    /// Empty when every character has the `max_bounds` metrics.
    pub char_infos: Vec<CharInfo>,
}

impl FontMetrics {
    /// A font in which characters `first..=last` (linear indexing) all have
    /// the same metrics
    pub fn uniform(
        first: u16,
        last: u16,
        info: CharInfo,
        font_ascent: i16,
        font_descent: i16,
    ) -> Self {
        FontMetrics {
            min_bounds: info,
            max_bounds: info,
            min_char_or_byte2: first,
            max_char_or_byte2: last.max(first),
            default_char: 0,
            draw_direction: 0,
            min_byte1: 0,
            max_byte1: 0,
            all_chars_exist: true,
            font_ascent,
            font_descent,
            properties: Vec::new(),
            char_infos: Vec::new(),
        }
    }

    /// A font from per-character metrics. With `min_byte1 == max_byte1 ==
    /// 0` the range `min_char..=max_char` is linear (16-bit indices);
    /// otherwise it is the byte2 range of each row `min_byte1..=max_byte1`.
    /// `char_infos` must hold one entry per character of the range. The
    /// bounds and all-chars-exist flag are computed from it.
    #[allow(clippy::too_many_arguments)]
    pub fn from_char_infos(
        (min_byte1, max_byte1): (u8, u8),
        (min_char, max_char): (u16, u16),
        default_char: u16,
        font_ascent: i16,
        font_descent: i16,
        properties: Vec<FontProp>,
        char_infos: Vec<CharInfo>,
    ) -> Self {
        let mut m = FontMetrics {
            min_bounds: CharInfo::default(),
            max_bounds: CharInfo::default(),
            min_char_or_byte2: min_char,
            max_char_or_byte2: max_char,
            default_char,
            draw_direction: 0,
            min_byte1,
            max_byte1,
            all_chars_exist: true,
            font_ascent,
            font_descent,
            properties,
            char_infos,
        };
        m.compute_bounds();
        m
    }

    /// Recompute `min_bounds`, `max_bounds` and `all_chars_exist` from the
    /// existing characters of `char_infos`
    pub fn compute_bounds(&mut self) {
        let mut existing = self.char_infos.iter().filter(|c| c.exists());
        let Some(first) = existing.next() else {
            self.all_chars_exist = self.char_infos.is_empty();
            return;
        };
        let (mut lo, mut hi) = (*first, *first);
        for c in existing {
            lo.left_side_bearing = lo.left_side_bearing.min(c.left_side_bearing);
            lo.right_side_bearing = lo.right_side_bearing.min(c.right_side_bearing);
            lo.character_width = lo.character_width.min(c.character_width);
            lo.ascent = lo.ascent.min(c.ascent);
            lo.descent = lo.descent.min(c.descent);
            hi.left_side_bearing = hi.left_side_bearing.max(c.left_side_bearing);
            hi.right_side_bearing = hi.right_side_bearing.max(c.right_side_bearing);
            hi.character_width = hi.character_width.max(c.character_width);
            hi.ascent = hi.ascent.max(c.ascent);
            hi.descent = hi.descent.max(c.descent);
        }
        lo.attributes = 0;
        hi.attributes = 0;
        self.min_bounds = lo;
        self.max_bounds = hi;
        self.all_chars_exist = self.char_infos.iter().all(|c| c.exists());
    }

    /// Number of characters in the font's range
    pub fn range_len(&self) -> usize {
        let cols =
            (self.max_char_or_byte2 as usize + 1).saturating_sub(self.min_char_or_byte2 as usize);
        let rows = (self.max_byte1 as usize + 1).saturating_sub(self.min_byte1 as usize);
        cols * rows.max(1)
    }

    /// Index of `code` in the character range, if it is in range
    fn index_of(&self, code: u16) -> Option<usize> {
        if self.min_byte1 == 0 && self.max_byte1 == 0 {
            if code < self.min_char_or_byte2 || code > self.max_char_or_byte2 {
                return None;
            }
            return Some((code - self.min_char_or_byte2) as usize);
        }
        let (b1, b2) = ((code >> 8) as u8, code & 0xff);
        if b1 < self.min_byte1
            || b1 > self.max_byte1
            || b2 < self.min_char_or_byte2
            || b2 > self.max_char_or_byte2
        {
            return None;
        }
        let cols = (self.max_char_or_byte2 - self.min_char_or_byte2) as usize + 1;
        Some((b1 - self.min_byte1) as usize * cols + (b2 - self.min_char_or_byte2) as usize)
    }

    /// Metrics of character `code` if the font has it
    fn existing_char(&self, code: u16) -> Option<CharInfo> {
        let idx = self.index_of(code)?;
        if self.char_infos.is_empty() {
            return Some(self.max_bounds);
        }
        self.char_infos.get(idx).copied().filter(|c| c.exists())
    }

    /// Metrics used for character `code`: its own, else those of the
    /// default character, else none (nothing drawn, no advance)
    pub fn char_info(&self, code: u16) -> Option<CharInfo> {
        self.existing_char(code)
            .or_else(|| self.existing_char(self.default_char))
    }

    /// Total advance of `codes`
    pub fn text_width(&self, codes: &[u16]) -> i32 {
        codes
            .iter()
            .filter_map(|&c| self.char_info(c))
            .map(|c| c.character_width as i32)
            .sum()
    }

    /// Overall extents of `codes` as QueryTextExtents defines them
    pub fn text_extents(&self, codes: &[u16]) -> TextExtents {
        let mut ext = TextExtents::default();
        let mut first = true;
        let mut x = 0i32;
        for info in codes.iter().filter_map(|&c| self.char_info(c)) {
            let left = x + info.left_side_bearing as i32;
            let right = x + info.right_side_bearing as i32;
            if first {
                ext.left = left;
                ext.right = right;
                ext.ascent = info.ascent;
                ext.descent = info.descent;
                first = false;
            } else {
                ext.left = ext.left.min(left);
                ext.right = ext.right.max(right);
                ext.ascent = ext.ascent.max(info.ascent);
                ext.descent = ext.descent.max(info.descent);
            }
            x += info.character_width as i32;
        }
        ext.width = x;
        ext
    }

    /// Value of integer property `name`
    pub fn card_property(&self, name: &str) -> Option<u32> {
        self.properties.iter().find_map(|p| match &p.value {
            FontPropValue::Card(v) if p.name == name => Some(*v),
            _ => None,
        })
    }

    /// Value of atom property `name`
    pub fn atom_property(&self, name: &str) -> Option<&str> {
        self.properties.iter().find_map(|p| match &p.value {
            FontPropValue::Atom(v) if p.name == name => Some(v.as_str()),
            _ => None,
        })
    }
}

/// Last row (byte1) of the character range declared by fonts measured
/// from native Unicode fonts (Windows GDI, macOS Core Text): such fonts
/// are matrix fonts with rows `0..=last` and columns `0x00..=0xFF`, the
/// codes of a row being U+row00..U+rowFF.
///
/// Why bounded, and why here: X clients read the whole CHARINFO table of
/// the declared range from QueryFont (12 bytes per character; the
/// protocol has no sparse form), so declaring the whole BMP (rows
/// 0x00-0xFF) would make every QueryFont reply 786 KB and make every
/// OpenFont measure 65536 glyphs. Rows 0x00-0x33 (U+0000..U+33FF) hold
/// every alphabetic script, punctuation, currency, letterlike symbols,
/// arrows, maths, technical symbols, box drawing, block elements,
/// geometric shapes, dingbats, braille, CJK punctuation, kana, bopomofo,
/// Hangul compatibility jamo and enclosed CJK: 13312 characters, at most
/// 160 KB of CHARINFOs. Above lie CJK ideographs, Yi, Hangul syllables,
/// surrogates, private use and compatibility forms; the backends still
/// draw them (text is handed over as a string), but X clients measure them
/// with the default character.
///
/// The declared range is honest: it ends at the last row in which the
/// font has a glyph (Latin-only fonts keep small replies), and characters
/// the font lacks are all-zero CHARINFOs (nonexistent).
pub const NATIVE_FONT_LAST_ROW: u8 = 0x33;

/// Number of characters of rows `0..=NATIVE_FONT_LAST_ROW`
pub const NATIVE_FONT_CHARS: usize = (NATIVE_FONT_LAST_ROW as usize + 1) * 256;

/// Metrics of a native Unicode font from the per-character metrics of
/// U+0000 onwards (`infos`, whole rows of 256, at most
/// [`NATIVE_FONT_CHARS`]; missing characters all-zero): a matrix font of
/// rows `0..=last`, `last` being the last row with an existing character
/// (row 0 at least). `default_char` is used if the font has it, else the
/// space, else none (0).
pub fn native_unicode_font(
    mut infos: Vec<CharInfo>,
    default_char: u16,
    font_ascent: i16,
    font_descent: i16,
    properties: Vec<FontProp>,
) -> FontMetrics {
    infos.truncate(NATIVE_FONT_CHARS);
    let last_row = infos
        .iter()
        .rposition(|c| c.exists())
        .map_or(0, |i| i / 256);
    infos.resize((last_row + 1) * 256, CharInfo::default());
    let exists = |code: u16| infos.get(code as usize).is_some_and(|c| c.exists());
    let default_char = [default_char, u16::from(b' ')]
        .into_iter()
        .find(|&c| exists(c))
        .unwrap_or(0);
    FontMetrics::from_char_infos(
        (0, last_row as u8),
        (0, 255),
        default_char,
        font_ascent,
        font_descent,
        properties,
        infos,
    )
}

/// Makes a native font whose printable ASCII is monospaced a character
/// cell font, as X monospaced fonts are: characters wider than the ASCII
/// cell (from fallback fonts: CJK, multi-em dashes, ...) become
/// nonexistent. X terminals size their cells from the font's max_bounds
/// width, so a single wide fallback glyph would otherwise make e.g. an
/// 80-column xterm several times too wide. Such characters are measured
/// with the default character by clients; the backends still draw them.
/// `infos` are the characters from U+0000 (at least through U+007E).
/// Returns whether the font is monospaced.
pub fn monospace_cells(infos: &mut [CharInfo]) -> bool {
    let Some(ascii) = infos.get(0x20..0x7f) else {
        return false;
    };
    let cell = ascii[0].character_width;
    if cell <= 0 || ascii.iter().any(|c| c.character_width != cell) {
        return false;
    }
    for c in infos.iter_mut() {
        if c.character_width > cell {
            *c = CharInfo::default();
        }
    }
    true
}

/// Metrics of native fonts measured by a backend, by what they were
/// measured for (`K`, e.g. the font request X11 names map to: many names
/// map to the same native font) and the last row measured. Measuring a
/// native font takes thousands of glyph lookups; each font is measured
/// once.
#[derive(Debug)]
pub struct MeasuredFonts<K> {
    fonts: std::collections::HashMap<(K, u8), FontMetrics>,
}

impl<K> Default for MeasuredFonts<K> {
    fn default() -> Self {
        MeasuredFonts {
            fonts: std::collections::HashMap::new(),
        }
    }
}

impl<K: std::hash::Hash + Eq + Clone> MeasuredFonts<K> {
    /// Metrics of `key` measured up to row `last_row` (or beyond), from
    /// the cache or `measure` (whose `None` is not cached: the font may
    /// become available)
    pub fn get_or_measure<E>(
        &mut self,
        key: &K,
        last_row: u8,
        measure: impl FnOnce() -> Result<Option<FontMetrics>, E>,
    ) -> Result<Option<FontMetrics>, E> {
        for row in [NATIVE_FONT_LAST_ROW, last_row] {
            if row >= last_row {
                if let Some(m) = self.fonts.get(&(key.clone(), row)) {
                    return Ok(Some(m.clone()));
                }
            }
        }
        let measured = measure()?;
        if let Some(m) = &measured {
            self.fonts.insert((key.clone(), last_row), m.clone());
        }
        Ok(measured)
    }
}

/// Description of a natively rendered font, from which the standard XLFD
/// font properties are generated
#[derive(Debug, Clone)]
pub struct FontDescription<'a> {
    pub foundry: &'a str,
    pub family: &'a str,
    pub weight: &'a str,
    pub slant: &'a str,
    pub pixel_size: u32,
    /// Resolution (dots per inch) the point size is computed for
    pub resolution: u32,
    /// 'm' (monospace), 'c' (character cell) or 'p' (proportional)
    pub spacing: char,
    /// Average character width in pixels
    pub average_width: u32,
    pub registry: &'a str,
    pub encoding: &'a str,
}

impl FontDescription<'_> {
    /// Full XLFD name of the font
    pub fn xlfd(&self) -> String {
        let point_size = self.point_size();
        format!(
            "-{}-{}-{}-{}-normal--{}-{}-{}-{}-{}-{}-{}-{}",
            xlfd_field(self.foundry),
            xlfd_field(self.family),
            xlfd_field(self.weight),
            self.slant.to_ascii_lowercase(),
            self.pixel_size,
            point_size,
            self.resolution,
            self.resolution,
            self.spacing,
            self.average_width * 10,
            xlfd_field(self.registry),
            xlfd_field(self.encoding),
        )
    }

    /// Point size in decipoints
    pub fn point_size(&self) -> u32 {
        (self.pixel_size * 720 + self.resolution / 2) / self.resolution.max(1)
    }

    /// The standard properties of an XLFD font (FONT, FAMILY_NAME,
    /// WEIGHT_NAME, PIXEL_SIZE, ...) plus FONT_ASCENT / FONT_DESCENT
    pub fn properties(&self, font_ascent: i16, font_descent: i16) -> Vec<FontProp> {
        vec![
            FontProp::atom("FONT", &self.xlfd()),
            FontProp::atom("FOUNDRY", &xlfd_field(self.foundry)),
            FontProp::atom("FAMILY_NAME", self.family),
            FontProp::atom("WEIGHT_NAME", &capitalized(self.weight)),
            FontProp::atom("SLANT", &self.slant.to_ascii_uppercase()),
            FontProp::atom("SETWIDTH_NAME", "Normal"),
            FontProp::atom("ADD_STYLE_NAME", ""),
            FontProp::card("PIXEL_SIZE", self.pixel_size),
            FontProp::card("POINT_SIZE", self.point_size()),
            FontProp::card("RESOLUTION_X", self.resolution),
            FontProp::card("RESOLUTION_Y", self.resolution),
            FontProp::atom("SPACING", &self.spacing.to_ascii_uppercase().to_string()),
            FontProp::card("AVERAGE_WIDTH", self.average_width * 10),
            FontProp::atom("CHARSET_REGISTRY", &self.registry.to_ascii_uppercase()),
            FontProp::atom("CHARSET_ENCODING", self.encoding),
            FontProp::card("FONT_ASCENT", font_ascent.max(0) as u32),
            FontProp::card("FONT_DESCENT", font_descent.max(0) as u32),
            FontProp::card(
                "WEIGHT",
                if self.weight.eq_ignore_ascii_case("bold") {
                    20
                } else {
                    10
                },
            ),
            FontProp::card("QUAD_WIDTH", self.average_width),
        ]
    }
}

/// An XLFD field: lower case, no '-' (which separates fields)
fn xlfd_field(s: &str) -> String {
    let s = s.trim().to_ascii_lowercase().replace('-', " ");
    if s.is_empty() {
        "misc".to_string()
    } else {
        s
    }
}

fn capitalized(s: &str) -> String {
    let mut c = s.chars();
    match c.next() {
        Some(f) => f.to_uppercase().collect::<String>() + c.as_str(),
        None => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn monospace_cells_drops_glyphs_wider_than_the_cell() {
        let mut infos = vec![CharInfo::new(0, 6, 6, 10, 3); 0x200];
        infos[0x100] = CharInfo::new(0, 30, 30, 10, 3); // wide fallback glyph
        infos[0x101] = CharInfo::new(-6, 0, 0, 10, 3); // combining mark
        assert!(monospace_cells(&mut infos));
        assert!(!infos[0x100].exists());
        assert!(infos[0x101].exists());
        assert!(infos[0x41].exists());

        let mut proportional = vec![CharInfo::new(0, 6, 6, 10, 3); 0x100];
        proportional[0x69] = CharInfo::new(0, 3, 3, 10, 3);
        proportional[0xff] = CharInfo::new(0, 30, 30, 10, 3);
        assert!(!monospace_cells(&mut proportional));
        assert!(proportional[0xff].exists());
    }

    fn proportional() -> FontMetrics {
        // Characters 0x20..=0x22: ' ' (no ink), '!' (narrow), '"' (wide)
        FontMetrics::from_char_infos(
            (0, 0),
            (0x20, 0x23),
            0x21,
            10,
            3,
            Vec::new(),
            vec![
                CharInfo::new(0, 0, 4, 0, 0),
                CharInfo::new(1, 3, 4, 9, 0),
                CharInfo::new(-1, 8, 7, 10, 2),
                CharInfo::default(), // 0x23 missing
            ],
        )
    }

    #[test]
    fn bounds_from_char_infos() {
        let m = proportional();
        assert_eq!(m.min_bounds, CharInfo::new(-1, 0, 4, 0, 0));
        assert_eq!(m.max_bounds, CharInfo::new(1, 8, 7, 10, 2));
        assert!(!m.all_chars_exist);
        assert_eq!(m.range_len(), 4);
    }

    #[test]
    fn default_char_substitutes_missing() {
        let m = proportional();
        // 0x23 (missing) and 0x41 (out of range) use the default char 0x21
        assert_eq!(m.char_info(0x23), m.char_info(0x21));
        assert_eq!(m.char_info(0x41), m.char_info(0x21));
        assert_eq!(m.text_width(&[0x20, 0x21, 0x22, 0x23]), 4 + 4 + 7 + 4);

        let mut no_default = m.clone();
        no_default.default_char = 0x23;
        assert_eq!(no_default.char_info(0x41), None);
        assert_eq!(no_default.text_width(&[0x41, 0x22]), 7);
    }

    #[test]
    fn extents_sum_widths_and_bearings() {
        let m = proportional();
        // '"' at x=0: left -1, right 8; '!' at x=7: left 8, right 10
        let e = m.text_extents(&[0x22, 0x21]);
        assert_eq!(
            e,
            TextExtents {
                width: 11,
                left: -1,
                right: 10,
                ascent: 10,
                descent: 2
            }
        );
        assert_eq!(m.text_extents(&[]), TextExtents::default());
        // Leading space: bearings start at its origin
        let e = m.text_extents(&[0x20, 0x21]);
        assert_eq!((e.width, e.left, e.right), (8, 0, 7));
    }

    #[test]
    fn matrix_indexing() {
        // Rows 1..=2, columns 0x40..=0x41
        let infos: Vec<CharInfo> = (0..4).map(|i| CharInfo::new(0, 5, 6 + i, 8, 1)).collect();
        let m = FontMetrics::from_char_infos((1, 2), (0x40, 0x41), 0x0140, 8, 1, Vec::new(), infos);
        assert_eq!(m.range_len(), 4);
        assert_eq!(m.char_info(0x0140).unwrap().character_width, 6);
        assert_eq!(m.char_info(0x0141).unwrap().character_width, 7);
        assert_eq!(m.char_info(0x0240).unwrap().character_width, 8);
        assert_eq!(m.char_info(0x0241).unwrap().character_width, 9);
        // Out of range -> default (0x0140)
        assert_eq!(m.char_info(0x0042).unwrap().character_width, 6);
    }

    #[test]
    fn uniform_uses_max_bounds() {
        let m = FontMetrics::uniform(0, 255, CharInfo::new(0, 8, 8, 12, 4), 12, 4);
        assert_eq!(m.text_width(&[0x41, 0x42, 0x43]), 24);
        assert_eq!(m.char_info(0x100), m.char_info(0));
    }

    #[test]
    fn charinfo_round_trip() {
        let c = CharInfo {
            attributes: 7,
            ..CharInfo::new(-2, 9, 8, 11, 3)
        };
        assert_eq!(CharInfo::decode(&c.encode()), c);
    }

    #[test]
    fn description_properties() {
        let d = FontDescription {
            foundry: "",
            family: "Menlo",
            weight: "bold",
            slant: "r",
            pixel_size: 13,
            resolution: 75,
            spacing: 'm',
            average_width: 8,
            registry: "iso10646",
            encoding: "1",
        };
        assert_eq!(
            d.xlfd(),
            "-misc-menlo-bold-r-normal--13-125-75-75-m-80-iso10646-1"
        );
        let props = d.properties(10, 3);
        let m = FontMetrics {
            properties: props,
            ..FontMetrics::uniform(0, 0, CharInfo::default(), 0, 0)
        };
        assert_eq!(m.atom_property("FAMILY_NAME"), Some("Menlo"));
        assert_eq!(m.atom_property("WEIGHT_NAME"), Some("Bold"));
        assert_eq!(m.card_property("PIXEL_SIZE"), Some(13));
        assert_eq!(m.card_property("FONT_DESCENT"), Some(3));
        assert!(is_atom_property("FONT") && !is_atom_property("PIXEL_SIZE"));
    }

    #[test]
    fn measured_fonts_are_measured_once() {
        let mut cache: MeasuredFonts<&str> = MeasuredFonts::default();
        let mut calls = 0;
        let font = FontMetrics::uniform(0, 255, CharInfo::new(0, 6, 7, 9, 2), 9, 2);
        let mut measure = |key, row| {
            cache.get_or_measure::<()>(&key, row, || {
                calls += 1;
                Ok((key != "missing").then(|| font.clone()))
            })
        };
        assert_eq!(
            measure("a", NATIVE_FONT_LAST_ROW).unwrap().as_ref(),
            Some(&font)
        );
        assert!(measure("a", NATIVE_FONT_LAST_ROW).unwrap().is_some());
        // Row 0 only: answered from the complete measurement
        assert!(measure("a", 0).unwrap().is_some());
        // Measured up to row 0 only: the complete metrics are measured
        assert!(measure("b", 0).unwrap().is_some());
        assert!(measure("b", 0).unwrap().is_some());
        assert!(measure("b", NATIVE_FONT_LAST_ROW).unwrap().is_some());
        // Unknown fonts are asked again
        assert!(measure("missing", 0).unwrap().is_none());
        assert!(measure("missing", 0).unwrap().is_none());
        assert_eq!(calls, 5);
    }

    #[test]
    fn native_unicode_font_declares_rows_up_to_the_last_glyph() {
        let glyph = CharInfo::new(0, 6, 7, 9, 2);
        let mut infos = vec![CharInfo::default(); NATIVE_FONT_CHARS + 512];
        for c in [0x20usize, 0x41, 0x3a9, 0x2500] {
            infos[c] = glyph;
        }
        // Beyond the declared rows: ignored
        infos[NATIVE_FONT_CHARS + 3] = glyph;
        let m = native_unicode_font(infos, 0xfffd, 9, 2, Vec::new());
        assert_eq!((m.min_byte1, m.max_byte1), (0, 0x25));
        assert_eq!((m.min_char_or_byte2, m.max_char_or_byte2), (0, 255));
        assert_eq!(m.char_infos.len(), 0x26 * 256);
        assert_eq!(m.range_len(), m.char_infos.len());
        // No U+FFFD: the space is the default character
        assert_eq!(m.default_char, 0x20);
        assert_eq!(m.char_info(0x2500), Some(glyph));
        assert_eq!(m.char_info(0x3a9), Some(glyph));
        // Missing (in range or not) -> default character
        assert_eq!(m.text_width(&[0x2501, 0x4e00, 0x41]), 21);
        assert!(!m.all_chars_exist);

        // Latin-only font: row 0 only; nothing at all: row 0, no default
        let mut latin = vec![CharInfo::default(); 512];
        latin[0x41] = glyph;
        let m = native_unicode_font(latin, 0x41, 9, 2, Vec::new());
        assert_eq!(
            (m.max_byte1, m.default_char, m.char_infos.len()),
            (0, 0x41, 256)
        );
        let m = native_unicode_font(Vec::new(), 0x20, 9, 2, Vec::new());
        assert_eq!(
            (m.max_byte1, m.default_char, m.char_infos.len()),
            (0, 0, 256)
        );
    }
}
