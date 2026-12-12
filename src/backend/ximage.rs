//! Decoding of X11 PutImage data into plain pixel values
//!
//! Shared by backends that hand images to a native API as 32-bit pixels
//! (Windows, macOS). The layout is the one announced in the connection
//! setup: LSB-first image byte order and bitmap bit order, 32-bit scanline
//! unit and pad, and 32 bits per pixel for depth 24 (see
//! `src/server/listener.rs`).

/// Decode PutImage `data` into one `u32` pixel value per pixel (row 0 at the
/// top, `width` pixels per row).
///
/// * XYBitmap (format 0): 1 bits become `foreground`, 0 bits `background`.
/// * XYPixmap (format 1): `depth` bit planes, most significant plane first.
/// * ZPixmap (format 2): depth 1 (bitmap layout), 2-8 (8 bpp), 9-16 (16 bpp)
///   and 17-32 (32 bpp, little-endian, so depth 24 is B, G, R, X in
///   memory). Clients that send tightly packed or 32-bit padded 24 bpp rows
///   instead are accepted too, detected from the data length.
///
/// Pixel values are returned as-is (TrueColor 0xRRGGBB for depth 24).
/// Missing trailing bytes read as zero; `None` means an unknown format or
/// depth-24 data too short for any supported layout.
pub fn decode_image(
    width: u16,
    height: u16,
    depth: u8,
    format: u8,
    data: &[u8],
    foreground: u32,
    background: u32,
) -> Option<Vec<u32>> {
    let (w, h) = (width as usize, height as usize);
    let bitmap_stride = w.div_ceil(32) * 4;
    let plane_size = bitmap_stride * h;
    let bit = |plane: usize, x: usize, y: usize| -> bool {
        let idx = plane * plane_size + y * bitmap_stride + x / 8;
        data.get(idx).is_some_and(|b| (b >> (x % 8)) & 1 != 0)
    };
    let byte = |idx: usize| -> u32 { data.get(idx).copied().unwrap_or(0) as u32 };

    let mut pixels = vec![0u32; w * h];
    match format {
        0 => {
            for y in 0..h {
                for x in 0..w {
                    pixels[y * w + x] = if bit(0, x, y) { foreground } else { background };
                }
            }
        }
        1 => {
            let planes = (depth.max(1) as usize).min(32);
            for y in 0..h {
                for x in 0..w {
                    let mut pixel = 0u32;
                    for p in 0..planes {
                        if bit(p, x, y) {
                            pixel |= 1 << (planes - 1 - p);
                        }
                    }
                    pixels[y * w + x] = pixel;
                }
            }
        }
        2 => match depth {
            1 => {
                for y in 0..h {
                    for x in 0..w {
                        pixels[y * w + x] = bit(0, x, y) as u32;
                    }
                }
            }
            2..=8 => {
                let stride = w.next_multiple_of(4);
                for y in 0..h {
                    for x in 0..w {
                        pixels[y * w + x] = byte(y * stride + x);
                    }
                }
            }
            9..=16 => {
                let stride = (w * 2).next_multiple_of(4);
                for y in 0..h {
                    for x in 0..w {
                        let o = y * stride + x * 2;
                        pixels[y * w + x] = byte(o) | (byte(o + 1) << 8);
                    }
                }
            }
            17..=32 => {
                // Depth 24 is announced as 32 bits per pixel; accept tightly
                // or 32-bit padded 24bpp data from clients that send it.
                let (bpp, stride) = if data.len() >= w * 4 * h {
                    (4, w * 4)
                } else if data.len() >= (w * 3).next_multiple_of(4) * h {
                    (3, (w * 3).next_multiple_of(4))
                } else if data.len() >= w * 3 * h {
                    (3, w * 3)
                } else {
                    return None;
                };
                for y in 0..h {
                    for x in 0..w {
                        let o = y * stride + x * bpp;
                        let mut p = byte(o) | (byte(o + 1) << 8) | (byte(o + 2) << 16);
                        if bpp == 4 && depth > 24 {
                            p |= byte(o + 3) << 24;
                        }
                        pixels[y * w + x] = p;
                    }
                }
            }
            _ => return None,
        },
        _ => return None,
    }
    Some(pixels)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn xy_bitmap_uses_foreground_and_background() {
        // 3x2 bitmap, rows padded to 4 bytes, LSB first: row 0 = 1,0,1; row 1 = 0,1,0
        let data = [0b101, 0, 0, 0, 0b010, 0, 0, 0];
        let px = decode_image(3, 2, 1, 0, &data, 0x123456, 0xabcdef).unwrap();
        assert_eq!(
            px,
            vec![0x123456, 0xabcdef, 0x123456, 0xabcdef, 0x123456, 0xabcdef]
        );
    }

    #[test]
    fn zpixmap_depth24_is_32bpp_bgrx() {
        // Two pixels: B, G, R, X little-endian
        let data = [0x33, 0x22, 0x11, 0xee, 0x66, 0x55, 0x44, 0x00];
        let px = decode_image(2, 1, 24, 2, &data, 0, 0).unwrap();
        assert_eq!(px, vec![0x112233, 0x445566]);
    }

    #[test]
    fn zpixmap_depth24_multi_row_uses_4_bytes_per_pixel() {
        // 3x2 at 32 bpp = 12 bytes per row, no extra padding
        let mut data = Vec::new();
        for i in 0..6u8 {
            data.extend_from_slice(&[i, 0x10 + i, 0x20 + i, 0xff]);
        }
        let px = decode_image(3, 2, 24, 2, &data, 0, 0).unwrap();
        for (i, p) in px.iter().enumerate() {
            let i = i as u32;
            assert_eq!(*p, ((0x20 + i) << 16) | ((0x10 + i) << 8) | i);
        }
    }

    #[test]
    fn zpixmap_depth24_accepts_24bpp_fallbacks() {
        // Tightly packed 24 bpp, 2x1 = 6 bytes (32 bpp would need 8)
        let data = [0x03, 0x02, 0x01, 0x06, 0x05, 0x04];
        let px = decode_image(2, 1, 24, 2, &data, 0, 0).unwrap();
        assert_eq!(px, vec![0x010203, 0x040506]);
        // 24 bpp rows padded to 4 bytes: 5x1 = 16 bytes (32 bpp needs 20)
        let mut data = vec![0u8; 16];
        data[12..15].copy_from_slice(&[0xcc, 0xbb, 0xaa]);
        let px = decode_image(5, 1, 24, 2, &data, 0, 0).unwrap();
        assert_eq!(px[4], 0xaabbcc);
        // Too short for any layout
        assert!(decode_image(4, 4, 24, 2, &[0; 10], 0, 0).is_none());
    }

    #[test]
    fn zpixmap_depth16_and_8() {
        let data = [0x34, 0x12, 0x78, 0x56];
        assert_eq!(
            decode_image(2, 1, 16, 2, &data, 0, 0).unwrap(),
            vec![0x1234, 0x5678]
        );
        // 3 pixels at 8 bpp, rows padded to 4 bytes
        let data = [1, 2, 3, 0, 4, 5, 6, 0];
        assert_eq!(
            decode_image(3, 2, 8, 2, &data, 0, 0).unwrap(),
            vec![1, 2, 3, 4, 5, 6]
        );
    }

    #[test]
    fn xy_pixmap_planes_msb_first() {
        // 1x1, depth 2: plane 0 (MSB) = 1, plane 1 (LSB) = 0 -> pixel 0b10
        let data = [1, 0, 0, 0, 0, 0, 0, 0];
        assert_eq!(decode_image(1, 1, 2, 1, &data, 0, 0).unwrap(), vec![2]);
    }

    #[test]
    fn zpixmap_depth1_and_unknown_format() {
        let data = [0b10, 0, 0, 0];
        assert_eq!(decode_image(2, 1, 1, 2, &data, 0, 0).unwrap(), vec![0, 1]);
        assert!(decode_image(1, 1, 24, 7, &[0; 4], 0, 0).is_none());
    }
}
