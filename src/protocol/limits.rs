//! Minimum request sizes.
//!
//! The dispatcher validates the length of every request against these
//! tables before calling a handler: requests shorter than the fixed part of
//! their wire format are answered with `BadLength`, and opcodes / minor
//! opcodes that do not exist are answered with `BadRequest`. Handlers can
//! then read the fixed fields without bounds checks failing silently.
//!
//! Sizes are the number of bytes after the 4-byte request header (the
//! `data` slice the handlers receive), rounded up to a multiple of 4.
//! They were derived from the xcb-proto protocol descriptions (fixed fields
//! before the first variable-length list).

/// Minimum body length of a core request, or `None` for opcodes that are
/// not core requests (0, 120..=126, 128) — those must get `BadRequest`.
pub fn core_request_min_len(opcode: u8) -> Option<usize> {
    let n = match opcode {
        1 => 28,
        2 => 8,
        3..=6 => 4,
        7 => 12,
        8..=11 => 4,
        12 => 8,
        13..=17 => 4,
        18 => 20,
        19 => 8,
        20 => 20,
        21 => 4,
        22 => 12,
        23 => 4,
        24 => 20,
        25 => 40,
        26 => 20,
        27 => 4,
        28 => 20,
        29 => 8,
        30..=31 => 12,
        32 => 4,
        33 => 12,
        34 => 8,
        35 => 4,
        36..=37 => 0,
        38 => 4,
        39..=40 => 12,
        41 => 20,
        42 => 8,
        43..=44 => 0,
        45 => 8,
        46..=51 => 4,
        52 => 0,
        53 => 12,
        54 => 4,
        55 => 12,
        56 => 8,
        57 => 12,
        58..=59 => 8,
        60 => 4,
        61 => 12,
        62 => 24,
        63 => 28,
        64..=68 => 8,
        69 => 12,
        70..=71 => 8,
        72 => 20,
        73 => 16,
        74..=78 => 12,
        79 => 4,
        80 => 8,
        81..=83 => 4,
        84 => 12,
        85..=86 => 8,
        87 => 12,
        88 => 8,
        89 => 4,
        90 => 12,
        91 => 4,
        92 => 8,
        93..=94 => 28,
        95 => 4,
        96 => 16,
        97 => 8,
        98 => 4,
        99 => 0,
        100..=102 => 4,
        103..=104 => 0,
        105 => 8,
        106 => 0,
        107 => 8,
        108 => 0,
        109 => 4,
        110..=112 => 0,
        113 => 4,
        114 => 8,
        115..=119 => 0,
        127 => 0,
        _ => return None,
    };
    Some(n)
}

/// Extensions with a minimum-length table (see `ext_request_min_len`)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ext {
    Shape,
    Shm,
    XInput,
    XTest,
    BigRequests,
    Sync,
    Xkb,
    XFixes,
    RandR,
    Composite,
    Damage,
}

/// Minimum body length of an extension request, or `None` when the minor
/// opcode does not exist in the extension (`BadRequest`).
pub fn ext_request_min_len(ext: Ext, minor: u8) -> Option<usize> {
    let table: &[(u8, u8)] = match ext {
        Ext::Shape => &[
            (0, 0),
            (1, 12),
            (2, 16),
            (3, 16),
            (4, 12),
            (5, 4),
            (6, 8),
            (7, 4),
            (8, 8),
        ],
        Ext::Shm => &[
            (0, 0),
            (1, 12),
            (2, 4),
            (3, 36),
            (4, 28),
            (5, 24),
            (6, 4),
            (7, 12),
        ],
        Ext::XInput => &[
            (1, 4),
            (2, 0),
            (3, 4),
            (4, 4),
            (5, 4),
            (6, 8),
            (7, 4),
            (8, 8),
            (9, 4),
            (10, 12),
            (11, 4),
            (12, 4),
            (13, 16),
            (14, 8),
            (15, 16),
            (16, 12),
            (17, 16),
            (18, 12),
            (19, 8),
            (20, 4),
            (21, 12),
            (22, 4),
            (23, 8),
            (24, 4),
            (25, 4),
            (26, 4),
            (27, 4),
            (28, 4),
            (29, 4),
            (30, 4),
            (31, 12),
            (32, 4),
            (33, 4),
            (34, 4),
            (35, 4),
            (36, 4),
            (37, 16),
            (38, 8),
            (39, 20),
            (40, 8),
            (41, 32),
            (42, 12),
            (43, 4),
            (44, 8),
            (45, 4),
            (46, 8),
            (47, 4),
            (48, 4),
            (49, 12),
            (50, 4),
            (51, 20),
            (52, 8),
            (53, 8), // 16 with the XI 2.2 touch fields
            (54, 28),
            (55, 16),
            (56, 4),
            (57, 16),
            (58, 8),
            (59, 20),
            (60, 4),
            (61, 4),
        ],
        Ext::XTest => &[(0, 4), (1, 8), (2, 32), (3, 4)],
        Ext::BigRequests => &[(0, 0)],
        Ext::Sync => &[
            (0, 4),
            (1, 0),
            (2, 12),
            (3, 12),
            (4, 12),
            (5, 4),
            (6, 4),
            (7, 0),
            (8, 8),
            (9, 8),
            (10, 4),
            (11, 4),
            (12, 8),
            (13, 4),
            (14, 12),
            (15, 4),
            (16, 4),
            (17, 4),
            (18, 4),
            (19, 0),
        ],
        Ext::Xkb => &[
            (0, 4),
            (1, 12),
            (3, 24),
            (4, 4),
            (5, 12),
            (6, 4),
            (7, 96),
            (8, 24),
            (9, 32),
            (10, 8),
            (11, 12),
            (12, 4),
            (13, 8),
            (14, 8),
            (15, 12),
            (16, 28),
            (17, 8),
            (18, 24),
            (19, 8), // GetGeometry
            (20, 4), // SetGeometry
            (21, 24),
            (22, 4),
            (23, 8),
            (24, 12),
            (25, 8),
            (101, 20),
        ],
        Ext::XFixes => &[
            (0, 8),
            (1, 8),
            (2, 12),
            (3, 8),
            (4, 0),
            (5, 4),
            (6, 8),
            (7, 12),
            (8, 8),
            (9, 8),
            (10, 4),
            (11, 4),
            (12, 8),
            (13, 12),
            (14, 12),
            (15, 12),
            (16, 16),
            (17, 8),
            (18, 8),
            (19, 4),
            (20, 12),
            (21, 16),
            (22, 12),
            (23, 8),
            (24, 4),
            (25, 0),
            (26, 8),
            (27, 8),
            (28, 16),
            (29, 4),
            (30, 4),
            (31, 24),
            (32, 4),
            (33, 4),
            (34, 0),
        ],
        Ext::RandR => &[
            (0, 8),
            (2, 20),
            (4, 8),
            (5, 4),
            (6, 4),
            (7, 16),
            (8, 4),
            (9, 8),
            (10, 4),
            (11, 8),
            (12, 12),
            (13, 20),
            (14, 8),
            (15, 24),
            (16, 36),
            (17, 4),
            (18, 8),
            (19, 8),
            (20, 8),
            (21, 24),
            (22, 4),
            (23, 4),
            (24, 8),
            (25, 4),
            (26, 44),
            (27, 4),
            (28, 4),
            (29, 32),
            (30, 8),
            (31, 4),
            (32, 4),
            (33, 8),
            (34, 12),
            (35, 12),
            (36, 4),
            (37, 8),
            (38, 12),
            (39, 20),
            (40, 8),
            (41, 24),
            (42, 8),
            (43, 28),
            (44, 8),
            (45, 12),
            (46, 8),
        ],
        Ext::Composite => &[
            (0, 8),
            (1, 8),
            (2, 8),
            (3, 8),
            (4, 8),
            (5, 8),
            (6, 8),
            (7, 4),
            (8, 4),
        ],
        Ext::Damage => &[(0, 8), (1, 12), (2, 4), (3, 12), (4, 8)],
    };
    table
        .iter()
        .find(|(m, _)| *m == minor)
        .map(|(_, n)| *n as usize)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn core_table_covers_exactly_the_core_opcodes() {
        for op in 0..=255u8 {
            let is_core = matches!(op, 1..=119 | 127);
            assert_eq!(core_request_min_len(op).is_some(), is_core, "opcode {op}");
        }
        assert_eq!(core_request_min_len(1), Some(28));
        assert_eq!(core_request_min_len(43), Some(0));
    }

    #[test]
    fn sizes_are_word_aligned() {
        for op in 0..=255u8 {
            if let Some(n) = core_request_min_len(op) {
                assert_eq!(n % 4, 0, "core {op}");
            }
        }
        let all = [
            Ext::Shape,
            Ext::Shm,
            Ext::XInput,
            Ext::XTest,
            Ext::BigRequests,
            Ext::Sync,
            Ext::Xkb,
            Ext::XFixes,
            Ext::RandR,
            Ext::Composite,
            Ext::Damage,
        ];
        for ext in all {
            for minor in 0..=255u8 {
                if let Some(n) = ext_request_min_len(ext, minor) {
                    assert_eq!(n % 4, 0, "{ext:?} {minor}");
                }
            }
        }
        assert_eq!(ext_request_min_len(Ext::RandR, 25), Some(4));
        assert_eq!(ext_request_min_len(Ext::RandR, 1), None);
        assert_eq!(ext_request_min_len(Ext::RandR, 47), None);
    }
}
