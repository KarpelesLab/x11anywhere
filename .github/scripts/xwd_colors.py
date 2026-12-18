#!/usr/bin/env python3
"""Count the distinct pixel values of an XWD dump (as written by `xwd`).

Usage: xwd_colors.py [--png OUT.png] FILE.xwd [MIN_COLORS] [MIN_MINORITY_PIXELS]

Exits 0 when the image holds at least MIN_COLORS (default 2) distinct
pixel values and at least MIN_MINORITY_PIXELS (default 20) pixels differ
from the most common value, i.e. the window has real content rather than
a uniform fill. Exits 1 otherwise, 2 on a malformed file. With --png, a
TrueColor dump is also saved as a PNG for the CI artifacts. Standard
library only, so it runs on any runner's stock Python 3.
"""

import struct
import sys
import zlib
from collections import Counter

# The XWD header is 25 CARD32 fields, always written most significant
# byte first; the window name follows up to header_size
FIELDS = (
    "header_size file_version pixmap_format pixmap_depth pixmap_width "
    "pixmap_height xoffset byte_order bitmap_unit bitmap_bit_order "
    "bitmap_pad bits_per_pixel bytes_per_line visual_class red_mask "
    "green_mask blue_mask bits_per_rgb colormap_entries ncolors "
    "window_width window_height window_x window_y window_bdrwidth"
).split()
XWD_COLOR_SIZE = 12  # pixel CARD32, r/g/b CARD16, flags, pad
Z_PIXMAP = 2


def mask_shift(mask):
    shift = 0
    while mask and not mask & 1:
        mask >>= 1
        shift += 1
    return shift, mask


def write_png(path, width, height, rows, h):
    """Save TrueColor pixel rows (lists of ints) as an 8-bit RGB PNG"""
    channels = [mask_shift(h[m]) for m in ("red_mask", "green_mask", "blue_mask")]
    raw = bytearray()
    for row in rows:
        raw.append(0)  # filter: none
        for pixel in row:
            for shift, mask in channels:
                raw.append(((pixel >> shift) & mask) * 255 // mask)

    def chunk(kind, body):
        return (struct.pack(">I", len(body)) + kind + body
                + struct.pack(">I", zlib.crc32(kind + body) & 0xFFFFFFFF))

    with open(path, "wb") as f:
        f.write(b"\x89PNG\r\n\x1a\n")
        f.write(chunk(b"IHDR", struct.pack(">IIBBBBB", width, height, 8, 2, 0, 0, 0)))
        f.write(chunk(b"IDAT", zlib.compress(bytes(raw), 6)))
        f.write(chunk(b"IEND", b""))


def main():
    args = sys.argv[1:]
    png = None
    if len(args) >= 2 and args[0] == "--png":
        png = args[1]
        args = args[2:]
    if not args:
        print(__doc__.strip(), file=sys.stderr)
        return 2
    min_colors = int(args[1]) if len(args) > 1 else 2
    min_minority = int(args[2]) if len(args) > 2 else 20

    with open(args[0], "rb") as f:
        data = f.read()
    if len(data) < 100:
        print(f"xwd file too short ({len(data)} bytes)")
        return 2
    h = dict(zip(FIELDS, struct.unpack(">25I", data[:100])))
    if h["file_version"] != 7:
        print(f"unsupported xwd version {h['file_version']}")
        return 2
    if h["pixmap_format"] != Z_PIXMAP:
        print(f"unsupported pixmap format {h['pixmap_format']}")
        return 2
    bpp = h["bits_per_pixel"]
    if bpp % 8:
        print(f"unsupported bits per pixel {bpp}")
        return 2

    width, height = h["pixmap_width"], h["pixmap_height"]
    stride = h["bytes_per_line"]
    start = h["header_size"] + h["ncolors"] * XWD_COLOR_SIZE
    need = start + stride * height
    if width == 0 or height == 0 or len(data) < need:
        print(f"xwd image truncated: {width}x{height}, "
              f"{len(data)} bytes, expected {need}")
        return 2

    bytes_pp = bpp // 8
    row_len = width * bytes_pp
    depth_mask = (1 << h["pixmap_depth"]) - 1 if h["pixmap_depth"] < 32 else 0xFFFFFFFF
    order = "little" if h["byte_order"] == 0 else "big"
    counts = Counter()
    rows = []
    for y in range(height):
        row = data[start + y * stride:start + y * stride + row_len]
        if bytes_pp == 1:
            pixels = list(row)
        else:
            pixels = [int.from_bytes(row[x:x + bytes_pp], order) & depth_mask
                      for x in range(0, row_len, bytes_pp)]
        counts.update(pixels)
        rows.append(pixels)

    TRUE_COLOR = 4
    if png and h["visual_class"] == TRUE_COLOR and all(
            h[m] for m in ("red_mask", "green_mask", "blue_mask")):
        write_png(png, width, height, rows, h)

    total = width * height
    (top_pixel, top_count), = counts.most_common(1)
    minority = total - top_count
    print(f"{width}x{height} depth {h['pixmap_depth']}: {len(counts)} distinct "
          f"pixel values; most common 0x{top_pixel:x} covers "
          f"{100.0 * top_count / total:.1f}%, {minority} other pixels")
    if len(counts) < min_colors or minority < min_minority:
        print(f"FAIL: expected at least {min_colors} colors and "
              f"{min_minority} pixels off the dominant color (window is blank)")
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
