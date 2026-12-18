#!/usr/bin/env python3
"""CI helper: custom cursors and pointer warps on DISPLAY.

Maps a top-level window and prints 'mapped', then waits for lines on stdin:

    bitmap   CreateCursor from 16x16 bitmaps + DefineCursor
    glyph    CreateGlyphCursor (cursor font, hand2) + DefineCursor
    warp X Y WarpPointer to window-relative (X, Y), then QueryPointer:
             prints 'pointer ROOT_X ROOT_Y WIN_X WIN_Y'
    query    QueryPointer only
    quit

Every command prints 'ok <command>' once the server processed it. X errors
are printed and make the script exit with status 1 at 'quit'.
"""
import sys

from Xlib import X, Xcursorfont, display

errors = []


def on_error(err, *_):
    errors.append(err)
    print(f"X error: {err}", flush=True)


d = display.Display()
d.set_error_handler(on_error)
s = d.screen()
root = s.root
win = root.create_window(
    0, 0, 400, 300, 0, s.root_depth, background_pixel=0xFFFFFF, event_mask=X.ExposureMask
)
win.set_wm_name("cursor-test")
win.map()
d.sync()
print("mapped", flush=True)


def bitmap_cursor():
    # A 16x16 arrow-ish pattern: source = diagonal band, mask = triangle
    src = win.create_pixmap(16, 16, 1)
    mask = win.create_pixmap(16, 16, 1)
    clear = src.create_gc(foreground=0, background=0)
    ink = src.create_gc(foreground=1, background=0)
    for p in (src, mask):
        p.fill_rectangle(clear, 0, 0, 16, 16)
    for y in range(16):
        mask.fill_rectangle(ink, 0, y, y + 1, 1)
        src.fill_rectangle(ink, max(0, y - 3), y, 3, 1)
    cursor = src.create_cursor(mask, (0, 0, 0), (0xFFFF, 0xFFFF, 0xFFFF), 1, 1)
    win.change_attributes(cursor=cursor)
    src.free()
    mask.free()


def glyph_cursor():
    font = d.open_font("cursor")
    cursor = font.create_glyph_cursor(
        font, Xcursorfont.hand2, Xcursorfont.hand2 + 1, (0, 0, 0), (0xFFFF, 0xFFFF, 0xFFFF)
    )
    win.change_attributes(cursor=cursor)
    font.close()


def query():
    q = win.query_pointer()
    print(f"pointer {q.root_x} {q.root_y} {q.win_x} {q.win_y}", flush=True)


for line in sys.stdin:
    cmd = line.split()
    if not cmd:
        continue
    if cmd[0] == "quit":
        break
    if cmd[0] == "bitmap":
        bitmap_cursor()
    elif cmd[0] == "glyph":
        glyph_cursor()
    elif cmd[0] == "warp":
        win.warp_pointer(int(cmd[1]), int(cmd[2]))
        d.sync()
        query()
    elif cmd[0] == "query":
        query()
    d.sync()
    print(f"ok {cmd[0]}", flush=True)

d.sync()
sys.exit(1 if errors else 0)
