#!/usr/bin/env python3
"""CI helper: map a top-level window and an override-redirect (popup)
window filled with magenta on DISPLAY, print 'mapped', then keep them until
killed."""
import time

from Xlib import X, display

d = display.Display()
s = d.screen()
root = s.root
top = root.create_window(
    0, 0, 400, 300, 0, s.root_depth, background_pixel=0xFFFFFF, event_mask=X.ExposureMask
)
top.set_wm_name("popup-test")
top.map()
d.sync()
time.sleep(1.5)
pop = root.create_window(
    100, 100, 160, 120, 0, s.root_depth, background_pixel=0xFF00FF, override_redirect=1
)
pop.map()
d.sync()
gc = pop.create_gc(foreground=0xFF00FF)
pop.fill_rectangle(gc, 0, 0, 160, 120)
d.sync()
print("mapped", flush=True)
while True:
    time.sleep(1)
    d.sync()
