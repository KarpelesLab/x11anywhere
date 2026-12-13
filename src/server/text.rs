//! Text request decoding: PolyText item lists and X11 character codes
//!
//! X11 text is a sequence of character codes in the font's encoding: one
//! byte per character for the 8-bit requests, a big-endian CHAR2B (byte1,
//! byte2) pair for the 16-bit ones. The server keeps them as `u16` codes
//! (byte1 << 8 | byte2) to index the font metrics, and hands backends the
//! equivalent string (code N -> U+N: Latin-1 for 8-bit text, UCS-2 for
//! 16-bit text, which is what ISO 8859-1 / ISO 10646 fonts mean).

use super::FontInfo;
use crate::backend::FontMetrics;
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;

/// How many closed fonts stay usable by GCs that still reference them
const CLOSED_FONTS_KEPT: usize = 64;

/// Open fonts of the server, plus the metrics cache
///
/// X11 keeps a font alive while a GC references it, so recently closed
/// fonts stay resolvable (for GC font lookups only) until evicted.
#[derive(Debug, Default)]
pub struct FontRegistry {
    open: HashMap<u32, FontInfo>,
    closed: VecDeque<(u32, FontInfo)>,
    /// Metrics by lower-cased font name
    cache: HashMap<String, Arc<FontMetrics>>,
    /// Lower-cased names of fonts the backend has no metrics for (they
    /// are drawn and measured with the default font): asked only once
    unknown: HashSet<String>,
    /// Metrics of the font text is drawn with when a GC has none
    pub default: Option<Arc<FontMetrics>>,
    /// Font names ListFonts offers on backends without their own font
    /// catalogue (built once: native font enumeration can be slow)
    pub catalogue: Option<Arc<Vec<String>>>,
}

impl FontRegistry {
    pub fn insert(&mut self, id: u32, font: FontInfo) {
        self.closed.retain(|(c, _)| *c != id);
        self.open.insert(id, font);
    }

    pub fn close(&mut self, id: u32) {
        if let Some(font) = self.open.remove(&id) {
            self.closed.push_back((id, font));
            if self.closed.len() > CLOSED_FONTS_KEPT {
                self.closed.pop_front();
            }
        }
    }

    /// An open font
    pub fn get(&self, id: u32) -> Option<&FontInfo> {
        self.open.get(&id)
    }

    /// An open or recently closed font (what a GC font id refers to)
    pub fn get_for_gc(&self, id: u32) -> Option<&FontInfo> {
        self.open.get(&id).or_else(|| {
            self.closed
                .iter()
                .rev()
                .find(|(c, _)| *c == id)
                .map(|(_, f)| f)
        })
    }

    /// Record the metrics of open (or recently closed) font `id`, once
    /// they have been computed
    pub fn set_metrics(&mut self, id: u32, metrics: Arc<FontMetrics>) {
        let font = match self.open.get_mut(&id) {
            Some(font) => Some(font),
            None => self
                .closed
                .iter_mut()
                .rev()
                .find(|(c, _)| *c == id)
                .map(|(_, f)| f),
        };
        if let Some(font) = font {
            font.metrics = Some(metrics);
        }
    }

    pub fn cached(&self, name: &str) -> Option<Arc<FontMetrics>> {
        self.cache.get(&name.to_ascii_lowercase()).cloned()
    }

    pub fn cache(&mut self, name: &str, metrics: Arc<FontMetrics>) {
        self.cache.insert(name.to_ascii_lowercase(), metrics);
    }

    /// Whether the backend is known to have no metrics for font `name`
    pub fn is_unknown(&self, name: &str) -> bool {
        self.unknown.contains(&name.to_ascii_lowercase())
    }

    /// Remember that the backend has no metrics for font `name`
    pub fn mark_unknown(&mut self, name: &str) {
        self.unknown.insert(name.to_ascii_lowercase());
    }
}

/// One item of a PolyText8/PolyText16 request
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TextItem {
    /// Move the pen by `delta`, then draw `chars`
    Text { delta: i8, chars: Vec<u16> },
    /// Switch the GC font (persists in the GC after the request)
    Font(u32),
}

/// Decode the codes of an 8-bit string
pub fn codes8(bytes: &[u8]) -> Vec<u16> {
    bytes.iter().map(|&b| b as u16).collect()
}

/// Decode the codes of a CHAR2B string (a trailing odd byte is ignored)
pub fn codes16(bytes: &[u8]) -> Vec<u16> {
    let (pairs, _) = bytes.as_chunks::<2>();
    pairs.iter().map(|&p| u16::from_be_bytes(p)).collect()
}

/// The string backends draw for `codes` (code N -> U+N; surrogate codes,
/// which are not characters, become U+FFFD)
pub fn codes_to_string(codes: &[u16]) -> String {
    codes
        .iter()
        .map(|&c| char::from_u32(c as u32).unwrap_or('\u{fffd}'))
        .collect()
}

/// Parse the item list of a PolyText request. `wide` selects PolyText16
/// (two bytes per character). Parsing stops at the end of the data or at
/// the padding: fewer bytes than an item needs.
pub fn parse_text_items(items: &[u8], wide: bool) -> Vec<TextItem> {
    let char_size = if wide { 2 } else { 1 };
    let mut out = Vec::new();
    let mut o = 0;
    while o + 2 <= items.len() {
        let len = items[o] as usize;
        if len == 255 {
            // font-shift: 255, then the font XID, most significant byte first
            if o + 5 > items.len() {
                break;
            }
            let font = u32::from_be_bytes([items[o + 1], items[o + 2], items[o + 3], items[o + 4]]);
            out.push(TextItem::Font(font));
            o += 5;
            continue;
        }
        let delta = items[o + 1] as i8;
        let end = o + 2 + len * char_size;
        if end > items.len() {
            break;
        }
        let bytes = &items[o + 2..end];
        let chars = if wide { codes16(bytes) } else { codes8(bytes) };
        out.push(TextItem::Text { delta, chars });
        o = end;
    }
    // Zero-length, zero-delta items are no-ops (the request padding parses
    // as such)
    out.retain(|i| !matches!(i, TextItem::Text { delta: 0, chars } if chars.is_empty()));
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::xlfd::font_pattern_matches;
    use crate::backend::{CharInfo, FontMetrics};

    fn font(name: &str) -> FontInfo {
        FontInfo {
            name: name.to_string(),
            metrics: Some(Arc::new(FontMetrics::uniform(
                0,
                255,
                CharInfo::new(0, 6, 6, 9, 2),
                9,
                2,
            ))),
        }
    }

    #[test]
    fn closed_fonts_stay_usable_by_gcs() {
        let mut reg = FontRegistry::default();
        reg.insert(1, font("a"));
        reg.close(1);
        assert!(reg.get(1).is_none());
        assert_eq!(reg.get_for_gc(1).unwrap().name, "a");
        // Reopening the id replaces the closed font
        reg.insert(1, font("b"));
        assert_eq!(reg.get_for_gc(1).unwrap().name, "b");
        for id in 10..10 + CLOSED_FONTS_KEPT as u32 + 1 {
            reg.insert(id, font("x"));
            reg.close(id);
        }
        assert!(reg.get_for_gc(10).is_none());
        assert!(reg.get_for_gc(11).is_some());
    }

    #[test]
    fn items8_with_font_shift() {
        let data = [
            3, 0xfe, b'a', b'b', b'c', // "abc", delta -2
            255, 0x01, 0x02, 0x03, 0x04, // font 0x01020304
            1, 5, 0xe9, // "é" (Latin-1), delta 5
            0, 0, // padding
        ];
        assert_eq!(
            parse_text_items(&data, false),
            vec![
                TextItem::Text {
                    delta: -2,
                    chars: vec![0x61, 0x62, 0x63]
                },
                TextItem::Font(0x0102_0304),
                TextItem::Text {
                    delta: 5,
                    chars: vec![0xe9]
                },
            ]
        );
    }

    #[test]
    fn items16_and_delta_only() {
        let data = [
            0, 10, // delta-only item
            2, 0, 0x26, 0x3a, 0x00, 0x41, // U+263A, 'A'
            255, 0, 0, 0, // truncated font shift: ignored
        ];
        assert_eq!(
            parse_text_items(&data, true),
            vec![
                TextItem::Text {
                    delta: 10,
                    chars: vec![]
                },
                TextItem::Text {
                    delta: 0,
                    chars: vec![0x263a, 0x41]
                },
            ]
        );
    }

    #[test]
    fn truncated_text_item_stops() {
        assert_eq!(parse_text_items(&[5, 0, b'a', b'b'], false), vec![]);
        assert_eq!(parse_text_items(&[1], false), vec![]);
    }

    #[test]
    fn font_patterns() {
        assert!(font_pattern_matches("fixed", "fixed"));
        assert!(font_pattern_matches("FIXED", "fixed"));
        assert!(!font_pattern_matches(
            "fixed",
            "-misc-fixed-medium-r-normal--13-120-75-75-c-80-iso8859-1"
        ));
        assert!(font_pattern_matches("*", "anything"));
        assert!(font_pattern_matches(
            "-*-fixed-*-iso8859-1",
            "-misc-fixed-bold-r-normal--13-120-75-75-c-80-iso8859-1"
        ));
        assert!(font_pattern_matches("?x1?", "6x13"));
        assert!(!font_pattern_matches("?x1?", "10x20"));
        assert!(font_pattern_matches("*x*", "10x20"));
        assert!(!font_pattern_matches(
            "*-iso10646-1",
            "-misc-fixed-bold-r-normal--13-120-75-75-c-80-iso8859-1"
        ));
    }

    #[test]
    fn code_conversion() {
        assert_eq!(codes16(&[0x00, 0x41, 0xd8, 0x00, 0x01]), vec![0x41, 0xd800]);
        assert_eq!(codes_to_string(&[0x41, 0xe9, 0xd800]), "A\u{e9}\u{fffd}");
        assert_eq!(codes_to_string(&codes8(&[0xe9])), "\u{e9}");
    }
}
