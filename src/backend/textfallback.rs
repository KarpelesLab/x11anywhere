//! Font fallback for native text rendering: text is split into runs, each
//! drawn with the first font (the selected one, then the fallback faces)
//! that has a glyph for its characters. Characters no font has form runs
//! without a font, drawn as the default character.
//!
//! Host independent; used by the Windows (GDI) backend, whose TextOutW
//! does not fall back by itself.

use std::ops::Range;

/// Faces tried, in order, for characters the selected font lacks (fonts
/// that are not installed are skipped)
pub const FALLBACK_FACES: &[&str] = &[
    "Segoe UI",
    "Segoe UI Symbol",
    "Segoe UI Emoji",
    "Cambria Math",
    "Microsoft YaHei",
    "Yu Gothic",
    "MS Gothic",
    "Malgun Gothic",
    "Microsoft JhengHei",
    "Nirmala UI",
    "Leelawadee UI",
    "Ebrima",
    "Gadugi",
    "Myanmar Text",
    "Microsoft Himalaya",
    "Mongolian Baiti",
    "Javanese Text",
    "Sylfaen",
    "Segoe UI Historic",
    "SimSun-ExtB",
    "Arial Unicode MS",
];

/// A run of UTF-16 units drawn with one font: `font` 0 is the selected
/// font, `n` > 0 is fallback font n - 1, None: no font has the characters
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Run {
    pub font: Option<usize>,
    pub units: Range<usize>,
    /// Number of characters (surrogate pairs count once)
    pub chars: usize,
}

/// The characters of UTF-16 text: (unit range, code point). Unpaired
/// surrogates are characters of their own.
pub fn utf16_chars(text: &[u16]) -> Vec<(Range<usize>, u32)> {
    let mut out = Vec::with_capacity(text.len());
    let mut i = 0;
    while i < text.len() {
        let u = text[i] as u32;
        if (0xd800..0xdc00).contains(&u) {
            if let Some(&lo) = text.get(i + 1) {
                let lo = lo as u32;
                if (0xdc00..0xe000).contains(&lo) {
                    let c = 0x10000 + ((u - 0xd800) << 10) + (lo - 0xdc00);
                    out.push((i..i + 2, c));
                    i += 2;
                    continue;
                }
            }
        }
        out.push((i..i + 1, u));
        i += 1;
    }
    out
}

/// Split `text` into runs by font. `has(font, unit, code)` tells whether
/// font `font` (0 = selected, 1.. = fallbacks, fewer than `fonts`) has a
/// glyph for the character `code` starting at UTF-16 unit `unit`; it is
/// asked for fallback fonts only when the earlier fonts lack the character.
pub fn split_runs(
    text: &[u16],
    fonts: usize,
    mut has: impl FnMut(usize, usize, u32) -> bool,
) -> Vec<Run> {
    let mut runs: Vec<Run> = Vec::new();
    for (units, code) in utf16_chars(text) {
        let eligible = fallback_eligible(code);
        let font = (0..fonts).find(|&f| (f == 0 || eligible) && has(f, units.start, code));
        match runs.last_mut() {
            Some(r) if r.font == font && r.units.end == units.start => {
                r.units.end = units.end;
                r.chars += 1;
            }
            _ => runs.push(Run {
                font,
                units,
                chars: 1,
            }),
        }
    }
    runs
}

/// Whether a character is looked up in fallback fonts (control
/// characters and unpaired surrogates are not: they stay nonexistent
/// unless the font has them)
pub fn fallback_eligible(code: u32) -> bool {
    !(code < 0x20 || (0x7f..0xa0).contains(&code) || (0xd800..0xe000).contains(&code))
}

/// Whether a fallback face may have a character outside the BMP (GDI's
/// glyph lookup only covers the BMP)
pub fn face_may_have_supplementary(face: &str, code: u32) -> bool {
    match face {
        "Segoe UI Emoji" => (0x1f000..=0x1faff).contains(&code),
        "Segoe UI Symbol" => {
            (0x1f000..=0x1faff).contains(&code) || (0x1d100..=0x1d1ff).contains(&code)
        }
        "Cambria Math" => (0x1d400..=0x1d7ff).contains(&code),
        "SimSun-ExtB" => (0x20000..=0x3ffff).contains(&code),
        "Segoe UI Historic" => (0x10000..=0x1bfff).contains(&code),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().collect()
    }

    #[test]
    fn decodes_surrogates() {
        let t = wide("a\u{1F600}b");
        let c = utf16_chars(&t);
        assert_eq!(c, vec![(0..1, 0x61), (1..3, 0x1f600), (3..4, 0x62)]);
        // Unpaired surrogates stand alone
        let c = utf16_chars(&[0xd800, 0x41, 0xdc00]);
        assert_eq!(c, vec![(0..1, 0xd800), (1..2, 0x41), (2..3, 0xdc00)]);
    }

    #[test]
    fn splits_by_first_font_with_the_glyph() {
        // Font 0: ASCII; font 1: CJK; font 2: everything but U+2603
        let has = |f: usize, _: usize, c: u32| match f {
            0 => c < 0x80,
            1 => (0x4e00..0xa000).contains(&c),
            _ => c != 0x2603,
        };
        let t = wide("ab\u{4e2d}\u{6587}c\u{e9}\u{2603}\u{2603}d");
        let runs = split_runs(&t, 3, has);
        let summary: Vec<_> = runs
            .iter()
            .map(|r| (r.font, r.units.clone(), r.chars))
            .collect();
        assert_eq!(
            summary,
            vec![
                (Some(0), 0..2, 2),
                (Some(1), 2..4, 2),
                (Some(0), 4..5, 1),
                (Some(2), 5..6, 1),
                (None, 6..8, 2),
                (Some(0), 8..9, 1),
            ]
        );
    }

    #[test]
    fn single_run_when_the_font_has_everything() {
        let mut asked = Vec::new();
        let runs = split_runs(&wide("hello"), 4, |f, u, _| {
            asked.push((f, u));
            true
        });
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].units, 0..5);
        // Fallback fonts are not consulted
        assert!(asked.iter().all(|&(f, _)| f == 0));
        assert!(split_runs(&[], 4, |_, _, _| true).is_empty());
    }

    #[test]
    fn surrogate_pairs_stay_whole() {
        let t = wide("x\u{1F600}\u{1F601}");
        let runs = split_runs(&t, 2, |f, _, c| f == 0 && c < 0x80 || f == 1 && c > 0xffff);
        assert_eq!(runs.len(), 2);
        assert_eq!(
            (runs[1].font, runs[1].units.clone(), runs[1].chars),
            (Some(1), 1..5, 2)
        );
    }

    #[test]
    fn control_characters_do_not_fall_back() {
        let runs = split_runs(&wide("a\tb"), 2, |f, _, c| f == 1 || c != 9);
        let fonts: Vec<_> = runs.iter().map(|r| r.font).collect();
        assert_eq!(fonts, vec![Some(0), None, Some(0)]);
        assert!(fallback_eligible(0xa0) && !fallback_eligible(0x85));
    }

    #[test]
    fn supplementary_candidates() {
        assert!(face_may_have_supplementary("Segoe UI Emoji", 0x1f600));
        assert!(!face_may_have_supplementary("Segoe UI Emoji", 0x20000));
        assert!(face_may_have_supplementary("SimSun-ExtB", 0x20000));
        assert!(!face_may_have_supplementary("Segoe UI", 0x1f600));
        for f in FALLBACK_FACES {
            assert!(!face_may_have_supplementary(f, 0x41));
        }
    }
}
