# X11Anywhere Implementation Status

This document tracks the implementation status of X11 protocol features across different backend platforms.

## Legend

- ✅ **Implemented**: Feature is fully implemented and tested
- 🟡 **Partial**: Feature is partially implemented or has limitations
- ❌ **Not Implemented**: Feature exists as stub/placeholder only
- ⚪ **Not Applicable**: Feature doesn't apply to this backend

## Backends Overview

| Backend | Status | Priority | Notes |
|---------|--------|----------|-------|
| X11 (Linux/BSD) | ✅ Implemented | High | All drawing ops working, visual tests passing |
| Windows | ✅ Implemented | High | Full Win32/GDI implementation complete, **compiles & passes CI** |
| macOS | ✅ Implemented | High | Swift FFI implementation complete for both ARM64 & x86_64, **compiles & passes CI** |
| Wayland | ✅ Implemented | Medium | xdg-shell + wl_shm, software rasterizer; runtime-tested in CI (`.github/workflows/wayland_test.yml`) on headless Weston (visual test via GetImage and the compositor's screenshot, xeyes/xclock/xcalc/xlogo) and headless sway (virtual pointer/keyboard input with a French keymap, AltGr levels, a runtime switch to a German keymap with MappingNotify, a `us,ru` keymap with the group locked to Russian, X-style key auto-repeat, compositor resize, popups, CLIPBOARD and PRIMARY both ways, bitmap and theme cursors, WarpPointer through a pointer lock, close requests). Top-levels ask for server-side decorations (xdg-decoration; sway/KDE draw a title bar, runtime-tested on sway); Weston and GNOME offer none, so top-levels have no title bar there. WM_NAME is not passed to `Backend::set_window_title` by the server yet, so title bars show no title |

---

## Core Protocol Features

### Connection & Setup

| Feature | X11 | Windows | macOS | Wayland | Notes |
|---------|-----|---------|-------|---------|-------|
| Connection establishment | ✅ | ✅ | ✅ | 🟡 | X11 socket connection working; Windows/macOS via init() |
| Display lifecycle | ✅ | 🟡 | 🟡 | ✅ | `src/connection/display.rs`: Unix: lock file `/tmp/.X<n>-lock` (PID, Xorg format) created atomically before the backend starts; stale lock/socket of a dead server reused, a live lock/socket/abstract socket/TCP port refused with a clear error; Linux also listens on the abstract socket `@/tmp/.X11-unix/X<n>`; lock and socket removed at exit, on SIGINT/SIGTERM/SIGHUP (self-pipe) and at `exit()` (atexit). Windows: console Ctrl-C/close handler exits cleanly (not runtime-tested). Runtime-tested on Linux (stale/live lock and socket, cleanup after each signal) |
| Authentication | ✅ | ⚪ | ⚪ | ⚪ | Basic auth implemented; N/A for native backends |
| Screen info | ✅ | ✅ | ✅ | 🟡 | All backends return screen dimensions, visuals |
| Extension querying | ✅ | ⚪ | ⚪ | ⚪ | X11 only; extensions N/A for native backends |

### Window Management

| Feature | X11 | Windows | macOS | Wayland | Notes |
|---------|-----|---------|-------|---------|-------|
| CreateWindow | ✅ | ✅ | ✅ | 🟡 | X11: CreateWindow upstream incl. CWBorderPixel; Windows: top-level CreateWindowExW, subwindows as WS_CHILD windows; macOS: NSWindow (subwindows draw into the top-level buffer, clipped like composited windows: interior ∩ ancestors, minus higher mapped siblings and, for ClipByChildren, mapped children; unmapped subwindows draw nothing and unmapping/moving one repaints and exposes what it uncovered — `src/backend/region.rs`, unit-tested; Swift side not compiled here) |
| DestroyWindow | ✅ | ✅ | ✅ | 🟡 | DestroyWindow upstream / on Windows, close on macOS |
| MapWindow (show) | ✅ | ✅ | ✅ | 🟡 | ShowWindow on Windows, makeKeyAndOrderFront on macOS |
| UnmapWindow (hide) | ✅ | ✅ | ✅ | 🟡 | UnmapWindow upstream, ShowWindow(SW_HIDE) on Windows, orderOut on macOS |
| ConfigureWindow | ✅ | ✅ | ✅ | 🟡 | ConfigureWindow upstream (x/y/size/border width), SetWindowPos on Windows (backing store resized), setFrame on macOS; border-width changes also call `Backend::set_window_border`. Resizes apply the gravities server-side (also for resizes reported by the backend): children move by their win-gravity (NorthWest … SouthEast, Static keeps them in place on the screen) with GravityNotify after the ConfigureNotify, Unmap-gravity children are unmapped (UnmapNotify from-configure); the window's contents follow its bit-gravity (shifted in the native window with `copy_area`, only the area they do not cover is exposed; Forget exposes everything). Unit-tested per gravity; runtime-tested on the X11 backend over Xvfb with python-xlib (child positions via GetGeometry and GravityNotify identical to Xvfb) and `xdotool windowsize` on xcalc/xedit. The X11 backend's upstream windows keep bit-gravity Forget, so the upstream server still exposes resized windows entirely |
| ReparentWindow | ✅ | ✅ | ✅ | ✅ | Opcode 7; server-side parent tracking, ReparentNotify; `Backend::reparent_window`: X11 ReparentWindow upstream; Windows SetParent with WS_CHILD ↔ top-level style switch; macOS moves child windows between top-level buffers and creates/destroys NSWindows; Wayland moves windows in the composited tree (child ↔ xdg_toplevel) |
| ChangeWindowAttributes | ✅ | ✅ | ✅ | ✅ | Opcode 2; per-client event masks (exclusive ButtonPress/SubstructureRedirect -> BadAccess), override-redirect, do-not-propagate, gravity, cursor, border-pixel (→ `Backend::set_window_border`), border-pixmap incl. CopyFromParent (→ `Backend::set_window_border_pixmap` / `copy_window_border_pixmap`), background-pixel / background-pixmap incl. None and ParentRelative (→ `Backend::set_window_background`, also from CreateWindow); unknown border/background pixmap → BadPixmap, other depth or border/background on InputOnly → BadMatch |
| Window borders | ✅ | 🟡 | 🟡 | ✅ | `Backend::set_window_border`: X11 border pixel/width upstream; Windows paints child borders in the non-client area (WM_NCCALCSIZE/WM_NCPAINT); macOS paints child borders into the parent buffer on map/configure/change, clipped to their visible part; Wayland composites child borders (outside width/height). Border pixmaps (`src/server/border.rs`): the pixmap contents are copied when set, tiled with the origin at the window interior; new windows and CopyFromParent copy the parent's border pixel or tile (root border = black). X11: CWBorderPixmap upstream (smoke-tested with Xvfb + python-xlib, incl. inherited tiles); Windows: pattern brush in WM_NCPAINT (not runtime-tested); macOS: Tiled GC fill (Swift not compiled here); Wayland: `softraster::draw_frame_tiled` (unit-tested). Top-level windows use the native frame on Windows/macOS/Wayland: the X11 border width of top-level windows is ignored there (not drawn, not part of the native window size) |
| GetWindowAttributes | ✅ | ✅ | ✅ | ✅ | Server-side; real class, map state, override-redirect, all/your event masks, do-not-propagate, gravity |
| GetGeometry | ✅ | ✅ | ✅ | ✅ | Server-side; returns window/pixmap geometry, border width and depth (pixmap depth, 0 for InputOnly); BadDrawable for unknown drawables |
| QueryTree | ✅ | ✅ | ✅ | ✅ | Server-side; returns window hierarchy (other clients' windows hidden under window_isolation); BadWindow for unknown windows |
| RaiseWindow | ✅ | ✅ | ✅ | 🟡 | SetWindowPos(HWND_TOP) on Windows, orderFront on macOS |
| LowerWindow | ✅ | ✅ | ✅ | 🟡 | SetWindowPos(HWND_BOTTOM) on Windows, orderBack on macOS |
| DestroySubwindows | ✅ | ✅ | ✅ | ✅ | Opcode 5; destroys all child windows |
| ChangeSaveSet | ✅ | ✅ | ✅ | ✅ | Opcode 6; parsed/logged (WM save-set) |
| UnmapSubwindows | ✅ | ✅ | ✅ | ✅ | Opcode 11; unmaps all child windows |
| CirculateWindow | ✅ | ✅ | ✅ | ✅ | Opcode 13; RaiseLowest/LowerHighest restack the occluded/occluding mapped child (backend raise/lower), CirculateNotify + Expose; CirculateRequest when another client holds SubstructureRedirect; inside a COMPOSITE-redirected hierarchy the backing pixmap is repainted and exposed |
| SendEvent | ✅ | ✅ | ✅ | ✅ | Opcode 25; delivered with synthetic bit per event-mask/propagate rules, PointerWindow/InputFocus destinations; cross-client input events dropped unless allow_synthetic_events; events to other clients' windows dropped under window_isolation (except selection requestors) |

### Drawing Operations

| Feature | X11 | Windows | macOS | Wayland | Notes |
|---------|-----|---------|-------|---------|-------|
| ClearArea | ✅ | ✅ | ✅ | ✅ | Opcode 61: paints the window background (pixel, tile from the window origin, ParentRelative resolved up the tree; nothing for None), zero width/height extend to the edge, Expose when exposures is set. X11: ClearArea upstream (smoke-tested with Xvfb: pixel, tile, ParentRelative); Wayland: softraster (unit-tested); Windows: GDI pattern/solid brush (not runtime-tested); macOS: tiled GC fill (not runtime-tested). Software backends also paint the background into grown windows and into unmapped windows when it is set |
| PolyPoint | ✅ | ✅ | ✅ | 🟡 | SetPixel on Windows, 1x1 rects on macOS |
| PolyLine | ✅ | ✅ | ✅ | 🟡 | LineTo on Windows, CGContext paths on macOS |
| PolySegment | ✅ | ✅ | ✅ | 🟡 | Multiple LineTo calls |
| PolyRectangle | ✅ | ✅ | ✅ | 🟡 | Rectangle on Windows, stroke_rect on macOS |
| PolyFillRectangle | ✅ | ✅ | ✅ | 🟡 | FillRect on Windows, fill_rect on macOS |
| FillPoly | ✅ | ✅ | ✅ | 🟡 | Polygon on Windows, CGContext paths on macOS |
| PolyArc | ✅ | ✅ | ✅ | 🟡 | Arc/Pie on Windows, CGContext ellipse transforms on macOS |
| PolyFillArc | ✅ | ✅ | ✅ | 🟡 | Pie on Windows, CGContext arcs on macOS |
| CopyArea | ✅ | ✅ | ✅ | 🟡 | BitBlt with the GC's ROP3 on Windows (clipped to source/destination bitmaps; partial plane mask via DIB merge); macOS: source snapshot redrawn through the GC pipeline (function, plane mask, clip) |
| CopyPlane | ✅ | ✅ | ✅ | ✅ | Opcode 63: bit-plane validated (BadValue), source clipped to its drawable; `Backend::copy_plane` default = GetImage + plane extraction + XYBitmap PutImage (foreground/background through GC function, plane mask, clip); X11: CopyPlane upstream. GraphicsExposure/NoExposure as for CopyArea |
| GraphicsExposure / NoExposure | ✅ | ✅ | ✅ | ✅ | Sent to the requesting client after CopyArea/CopyPlane when the GC has graphics-exposures: destination areas whose source lies outside the source drawable or is clipped by its ancestors (window obscuring by siblings is not tracked) |
| ImageText8 | ✅ | ✅ | ✅ | 🟡 | Backend::draw_text with a Copy / Solid GC (ImageText ignores function and fill style; plane mask and clip apply); 8-bit text is Latin-1. X11: ImageText8 upstream with the GC font (opened upstream via Backend::open_font, 'fixed' fallback); Windows: GC font (GDI font from the XLFD via backend::xlfd), ascent+descent x extent background box, baseline-aligned TextOutW (plane mask by compositing box and glyph coverage); macOS: GC font (Core Text font from the XLFD), background box and glyphs at whole-pixel advances (CTFontDrawGlyphs) in one GC pass; Wayland: 8x16 cell box + built-in 5x7 glyphs |
| ImageText16 | ✅ | ✅ | ✅ | 🟡 | CHAR2B codes as UCS-2; X11: sent upstream as ImageText16 when beyond Latin-1 |
| PolyText8 / PolyText16 | ✅ | ✅ | ✅ | 🟡 | Full item list: signed deltas, font-shift items (switch the GC font, persisting after the request; unknown font -> BadFont), pen advanced by the string width from the per-character metrics. Backend::draw_poly_text draws glyphs only (no background) through the GC function, plane mask, fill style and clip. X11: PolyText8/16 upstream; Windows: transparent TextOutW, or glyph coverage composited with the GC function/plane mask/tile/stipple; macOS: glyphs through the Swift renderOp fill-style path; Wayland: software glyph spans |
| PutImage | ✅ | ✅ | ✅ | 🟡 | Windows and macOS share backend::ximage: all formats (XYBitmap with GC fg/bg, XYPixmap, ZPixmap; depth 24 = 32bpp BGRX as announced) decoded in Rust. Windows: SetDIBitsToDevice (32bpp DIB) for Copy, composited for other functions / partial plane mask; macOS: drawn with GC function/plane mask/clip |
| GetImage | ✅ | ✅ | ✅ | 🟡 | GetDIBits on Windows; macOS: reads the bitmap backing buffer through the context CTM. GetImage of a window includes its mapped InputOutput inferiors (`src/server/inferiors.rs`): on backends whose windows are separate surfaces (Windows, Wayland, null) the server composes the window with each visible child (border pixel/tile, interior read recursively) in stacking order, clipped to the children's bounding/clip shapes; X11 and macOS read them natively (`Backend::window_images_include_inferiors`), as do COMPOSITE-redirected hierarchies. Same for CopyArea/CopyPlane from a window with an IncludeInferiors GC and RENDER pictures with subwindow-mode IncludeInferiors (source and destination reads). Windows without visible children in the area are read with one backend `get_image`. Composition unit-tested with the null backend (children, grandchildren, borders, shapes, CopyArea, RENDER); runtime-tested on the X11 backend over Xvfb (`xwd -id` of xcalc shows its buttons, identical to the same area of `xwd -root`), where children are read natively — on Wayland the server-side composition is runtime-tested in CI (`xwd -id` of xcalc on headless Weston shows its buttons); it has not run on a real Windows display |
| Root window drawable | ✅ | ✅ | ✅ | ✅ | `src/server/root.rs`: no backend has a native root surface, so the root's contents live in a server-side backend pixmap of the screen size (created at startup, reallocated keeping its contents on screen resize). Core drawing, PutImage, CopyArea/CopyPlane (source and destination), Image/PolyText, RENDER pictures on the root, ClearArea and the root background (pixel or a copied tile; None/ParentRelative restore the default black background — xsetroot -solid/-mod/-bitmap) all draw there. Drawing with a ClipByChildren GC (the default) and painting the background leave the mapped top-level windows alone (their outer rectangles within their bounding shapes; manually redirected windows do not clip); IncludeInferiors GCs draw under them; RENDER on the root already excluded mapped children. When a top-level window is unmapped, moved or resized (by a client or natively), the root area it uncovered is repainted with the background and Expose is sent to the root. GetImage on the root (and CopyArea/CopyPlane from the root with an IncludeInferiors GC, RENDER IncludeInferiors pictures) returns the screen: the root contents with the visible top-level windows and their inferiors composited over it in stacking order (see GetImage); manually redirected windows are not visible. The root contents are not shown natively by default (the native desktop keeps its own background); the X11 backend shows them with `-show-root`: an upstream `_NET_WM_WINDOW_TYPE_DESKTOP` window kept below the X windows (re-lowered after lower_window) whose background is the root contents pixmap, cleared after each request batch that drew on the root (`Backend::show_root`) and resized with the screen; it selects key, button, motion and crossing events upstream, reported as `BackendWindow::ROOT` and delivered as input on the X root window (xev -root, desktop programs; a LeaveNotify towards an X window is ignored, that window reports its own EnterNotify). Other backends ignore `-show-root`, so a compositing manager painting the root instead of the overlay window renders off-screen there. Unit-tested with the null backend; runtime-tested on the X11 backend over Xvfb (xsetroot -solid/-mod, xwd -root, import -window root, xmag, python-xlib GetImage/CopyArea of the root with a mapped window; `xsetroot -solid red` leaves the root contents under xcalc unpainted (CopyArea ClipByChildren reads black there) and paints it once xcalc is moved away; `-show-root` shows the red background behind xcalc on the upstream Xvfb, following moves and lowers; with `-show-root`, a python-xlib client selecting ButtonPress/KeyPress/EnterWindow on the root gets ButtonPress/Release at the `xdotool click` position on an empty spot (child None), KeyPress from `xdotool key`, and clicks on xclock propagated to the root with child = xclock, the mirror staying at the bottom of the upstream stacking order) |

### Graphics Context (GC)

| Feature | X11 | Windows | macOS | Wayland | Notes |
|---------|-----|---------|-------|---------|-------|
| CreateGC | ✅ | ✅ | ✅ | ✅ | Opcode 55 handler; GC tracked in BackendGC struct |
| ChangeGC | ✅ | ✅ | ✅ | ✅ | Opcode 56 handler; all 23 GC attributes parsed into BackendGC (tile/stipple/clip-mask resolved to backend pixmaps) |
| CopyGC | ✅ | ✅ | ✅ | ✅ | Opcode 57 handler; copies every GC attribute selected by the mask (incl. dashes, clip) |
| SetDashes | ✅ | ✅ | ✅ | ✅ | Opcode 58 stores dash offset/list in BackendGC; X11: SetDashes upstream; Windows: ExtCreatePen PS_USERSTYLE with offset; macOS: CGContext.setLineDash with phase; Wayland: software dashes with offset, continuous along polylines/rectangles/arcs |
| SetClipRectangles | ✅ | ✅ | ✅ | ✅ | Opcode 59 stores rectangles/origin/ordering; X11: SetClipRectangles upstream; Windows: SelectClipRgn per op (clip-mask bitmaps too); macOS: CGContext.clip(to: rects) per op, clip-mask bitmaps applied per pixel; Wayland: clip rectangles and clip-mask bitmaps applied by the rasterizer to every GC op (incl. CopyArea/PutImage) |
| FreeGC | ✅ | ✅ | ✅ | ✅ | Opcode 60 handler; GC cleanup |
| SetForeground | ✅ | ✅ | ✅ | 🟡 | Applied via create_pen/create_brush; CGColor on macOS; X11 via ChangeGC |
| SetBackground | ✅ | ✅ | ✅ | 🟡 | Applied during drawing operations; X11 via ChangeGC |
| SetLineWidth | ✅ | ✅ | ✅ | 🟡 | CreatePen with width on Windows; line_width on macOS; X11 via ChangeGC |
| SetLineStyle | ✅ | ✅ | ✅ | ✅ | X11: forwarded with dashes; Windows: OnOffDash via user-style pens, DoubleDash = background stroke + foreground dashes, cap/join styles honoured; basic on macOS; macOS: same via setLineDash, setLineCap/setLineJoin; Wayland: OnOffDash/DoubleDash for thin and wide lines (caps on every dash) |
| SetFunction | ✅ | ✅ | ✅ | ✅ | X11: function + plane mask forwarded; Windows: SetROP2 for pens/brushes, ROP3 for PatBlt/BitBlt, text/PutImage composited in software; plane mask folded into the colours for Xor/Or/And/Invert/Clear/Set, otherwise read-modify-write through DIB sections; macOS: all 16 functions + plane mask for every op, rendered aliased to a scratch buffer and combined per pixel (exact); Wayland: all 16 functions + plane mask on every op |
| Fill style / tile / stipple | ✅ | ✅ | ✅ | ✅ | X11: forwarded; Windows: pattern brushes for Tiled/Stippled/OpaqueStippled with ts-origin, fill rule, arc mode (Stippled exact for all 16 functions via a stipple-masked pixel merge where needed); macOS: per-pixel tile/stipple lookup with ts-origin, even-odd/winding fill rule, chord/pie arc mode; Wayland: software Tiled/Stippled/OpaqueStippled with ts-origin, chord/pie-slice arc mode |

### Pixmaps (Off-screen Drawables)

| Feature | X11 | Windows | macOS | Wayland | Notes |
|---------|-----|---------|-------|---------|-------|
| CreatePixmap | ✅ | ✅ | ✅ | 🟡 | Opcode 53 handler; CreateCompatibleDC/Bitmap on Windows, CGContext on macOS |
| FreePixmap | ✅ | ✅ | ✅ | 🟡 | Opcode 54 handler; DeleteDC/DeleteObject on Windows; CGContext release on macOS |
| Draw to pixmap | ✅ | ✅ | ✅ | 🟡 | All drawing operations work on pixmaps; X11 via CreatePixmap |
| Copy pixmap to window | ✅ | ✅ | ✅ | 🟡 | BitBlt on Windows; X11 via CopyArea; macOS: CTM-aware pixel copy (window and pixmap buffers have different orientations) |

### Color & Colormaps

| Feature | X11 | Windows | macOS | Wayland | Notes |
|---------|-----|---------|-------|---------|-------|
| CreateColormap | ✅ | ✅ | ✅ | ✅ | Opcode 78 handler; TrueColor: only the id is recorded (BadColor checks, cleanup); BadMatch for other visuals or AllocAll |
| FreeColormap | ✅ | ✅ | ✅ | ✅ | Opcode 79 handler; forgets the id (the default colormap stays) |
| CopyColormapAndFree | ✅ | ✅ | ✅ | ✅ | Opcode 80 handler; records the new id (TrueColor: nothing to move) |
| InstallColormap | ✅ | ✅ | ✅ | ✅ | Opcode 81 handler; TrueColor no-op |
| UninstallColormap | ✅ | ✅ | ✅ | ✅ | Opcode 82 handler; TrueColor no-op |
| ListInstalledColormaps | ✅ | ✅ | ✅ | ✅ | Opcode 83 handler; returns default colormap |
| AllocColor | ✅ | ✅ | ✅ | ✅ | Opcode 84 handler; RGB to pixel (TrueColor) |
| AllocNamedColor | ✅ | ✅ | ✅ | ✅ | Opcode 85 handler; full X color database (`protocol::rgb`, rgb.txt: 676 names, case/spaces ignored); unknown name -> BadName |
| AllocColorCells | ✅ | ✅ | ✅ | ✅ | Opcode 86 handler; returns Alloc error (TrueColor) |
| AllocColorPlanes | ✅ | ✅ | ✅ | ✅ | Opcode 87 handler; returns Alloc error (TrueColor) |
| FreeColors | ✅ | ✅ | ✅ | ✅ | Opcode 88 handler; TrueColor no-op |
| StoreColors | ✅ | ✅ | ✅ | ✅ | Opcode 89 handler; returns Access error (TrueColor) |
| StoreNamedColor | ✅ | ✅ | ✅ | ✅ | Opcode 90 handler; returns Access error (TrueColor) |
| LookupColor | ✅ | ✅ | ✅ | ✅ | Opcode 92 handler; same color database; unknown name -> BadName |

### Fonts

| Feature | X11 | Windows | macOS | Wayland | Notes |
|---------|-----|---------|-------|---------|-------|
| OpenFont | ✅ | ✅ | ✅ | ✅ | Server-side font tracking with FontInfo struct; Backend::open_font/close_font: X11 opens the matching upstream font; Windows (CreateFontW) and macOS (Core Text) map the XLFD/alias (family, weight, slant, pixel size; fixed/misc/WxH -> Consolas/Menlo) via backend::xlfd. A name matching no ListFonts entry is BadName (no font created); wildcard patterns open their first match. Closed fonts stay usable by GCs |
| CloseFont | ✅ | ✅ | ✅ | ✅ | Server-side font tracking |
| QueryFont | ✅ | ✅ | ✅ | ✅ | Full reply from Backend::query_font (backend::fontmetrics::FontMetrics): min/max bounds, per-character CHARINFO array, default char, byte1/char ranges, draw direction, properties (FONT, FAMILY_NAME, WEIGHT_NAME, PIXEL_SIZE, ...; atoms interned). Accepts a font or a GC. X11: the upstream reply passed through (property atoms translated by name); Windows: GetCharABCWidthsW advances + GGO_METRICS ink boxes; macOS: CTFontGetAdvancesForGlyphs / CTFontGetBoundingRectsForGlyphs (fallback fonts included). Windows/macOS fonts are matrix fonts of BMP rows 0x00 up to the last row with a glyph, at most 0x33 (U+33FF; replies <= 160 KB, see fontmetrics::NATIVE_FONT_LAST_ROW; CJK ideographs/Hangul syllables measure as the default char); Windows measures only rows GetFontUnicodeRanges reports; Wayland: ink extents of the built-in 5x7 font. Metrics cached per font name |
| QueryTextExtents | ✅ | ✅ | ✅ | ✅ | Sum of the per-character metrics (default char for missing characters, odd-length flag honoured); font or GC |
| ListFonts | ✅ | ✅ | ✅ | ✅ | X11: upstream ListFonts passthrough (Backend::list_font_names) plus the standard aliases it lacks; others: one catalogue (backend::xlfd) of the standard aliases (fixed, variable, cursor, 6x13, 8x13, 9x15[bold], 10x20, ...) and their misc-fixed XLFDs, courier/helvetica/times/lucida at the 75/100 dpi sizes, those families as scalable fonts (patterns with a size list the scaled instance) and scalable names of the native fonts (Backend::list_system_fonts); X11 wildcard matching (case-insensitive `*`/`?`) |
| ListFontsWithInfo | ✅ | ✅ | ✅ | ✅ | X11: upstream replies passed through (properties translated); others: one reply per catalogue name from Backend::query_font_info (Windows/macOS: bounds of row 0 only, to keep listing fast) |
| SetFontPath | ✅ | ✅ | ✅ | ✅ | Opcode 51 handler; parsed/logged (stub) |
| GetFontPath | ✅ | ✅ | ✅ | ✅ | Opcode 52 handler; returns empty path list |

### Events

| Feature | X11 | Windows | macOS | Wayland | Notes |
|---------|-----|---------|-------|---------|-------|
| Expose | ✅ | ✅ | ✅ | ✅ | Server-generated on map for every window becoming viewable, on resize, and for the parent area on unmap; backend exposes forwarded to Exposure selectors |
| ConfigureNotify | ✅ | ✅ | ✅ | ✅ | Server-generated on ConfigureWindow (StructureNotify + parent SubstructureNotify; ConfigureRequest redirect); native resizes forwarded when geometry changed |
| MapNotify | ✅ | ✅ | ✅ | ✅ | Server-generated on MapWindow (StructureNotify + parent SubstructureNotify); MapRequest when parent has SubstructureRedirect |
| UnmapNotify | ✅ | ✅ | ✅ | 🟡 | Server-generated on UnmapWindow / destroy / reparent |
| DestroyNotify | ✅ | ✅ | ✅ | ✅ | Server-generated for inferiors then the window; native close sends WM_DELETE_WINDOW (or kills the client) |
| KeyPress | ✅ | ✅ | ✅ | ✅ | X11: upstream keycodes; Windows (scan code) / macOS (kVK) / Wayland report evdev+8 keycodes matching the default keymap; Wayland: the core/XKB mapping comes from the compositor's XKB keymap (`wayland_keymap.rs`): every group (up to 4) with up to four levels (base, Shift, AltGr, AltGr+Shift). XKB GetMap reports each key's groups with key types picked like xkbcommon's automatic types (FOUR_LEVEL* with LevelThree = Mod5; explicit types of the keymap such as CTRL+ALT are not reproduced, their extra levels are dropped), GetNames the group names; the core mapping is X.Org's conversion (`XkbGetCoreMap`: group 1 levels 1-2, group 2 levels 1-2, then levels 3-4, one-group keys replicated, e.g. `e E e E EuroSign cent`). The effective group from wl_keyboard.modifiers is in bits 13-14 of the event state and in the XKB state (GetState, StateNotify, XI2 group info). Keysym names come from the complete keysymdef/XF86/vendor table (generated by `.github/scripts/gen_keysyms.py`) plus `Uxxxx` and `0x...`. A keymap sent later (layout switch) becomes `BackendEvent::KeyboardLayoutChanged`: the server replaces the mapping and sends MappingNotify (Keyboard; Modifier if the modifier map changed), or XKB MapNotify to clients that selected it (Xlib turns it into MappingNotify). Key auto-repeat follows wl_keyboard.repeat_info, X style (KeyRelease/KeyPress pairs with equal timestamps). CI (sway): AZERTY a/q/z/A, AltGr+e = EuroSign, AltGr+Shift+e = cent, switch to German mid-session (xev sees MappingNotify, `xmodmap -pke` and typed keys give z on the Y key and AltGr+q = at), held key repeats after 600 ms every 40 ms, `us,ru` keymap: `xmodmap -pke` shows `a A Cyrillic_ef Cyrillic_EF` and XF86AudioPlay, with the group locked to 2 the A key types Cyrillic_ef / Cyrillic_EF (state 0x2000 / 0x2001), back to Latin when unlocked |
| KeyRelease | ✅ | ✅ | ✅ | ✅ | X11: forwarded from upstream; WM_KEYUP on Windows; NSEvent keyUp on macOS |
| ButtonPress | ✅ | ✅ | ✅ | ✅ | X11: forwarded from upstream; WM_LBUTTONDOWN/etc on Windows; NSEvent mouseDown on macOS |
| ButtonRelease | ✅ | ✅ | ✅ | ✅ | X11: forwarded from upstream; WM_LBUTTONUP/etc on Windows; NSEvent mouseUp on macOS |
| MotionNotify | ✅ | ✅ | ✅ | ✅ | X11: forwarded from upstream; WM_MOUSEMOVE on Windows; NSEvent mouseMoved on macOS; PointerMotionHint throttling (one Hint event per window until button/key state change, pointer leaves, QueryPointer/GetMotionEvents) |
| EnterNotify | ✅ | ✅ | ✅ | 🟡 | Server-generated crossing events (Ancestor/Virtual/Inferior/Nonlinear details) from tracked pointer window, incl. subwindows; mode Grab/Ungrab on pointer grab (de)activation |
| LeaveNotify | ✅ | ✅ | ✅ | 🟡 | Server-generated crossing events from tracked pointer window, incl. subwindows; mode Grab/Ungrab on pointer grab (de)activation |
| FocusIn | ✅ | ✅ | ✅ | ✅ | Server-generated from SetInputFocus / native focus changes with X11 detail rules; mode Grab/Ungrab/WhileGrabbed for active and passive keyboard grabs |
| FocusOut | ✅ | ✅ | ✅ | 🟡 | Server-generated from SetInputFocus / native focus changes with X11 detail rules; focus reverts when window becomes unviewable |

### Input

| Feature | X11 | Windows | macOS | Wayland | Notes |
|---------|-----|---------|-------|---------|-------|
| GrabPointer | ✅ | ✅ | ✅ | ✅ | Opcode 26; active grab redirects pointer events (owner_events, event mask); pointer/keyboard modes Synchronous freeze devices; AlreadyGrabbed/NotViewable/InvalidTime/Frozen statuses; Enter/Leave mode Grab/Ungrab |
| UngrabPointer | ✅ | ✅ | ✅ | ✅ | Opcode 27; releases the client's active grab |
| GrabServer | ✅ | ✅ | ✅ | ✅ | Opcode 28 handler; no-op (single client focus) |
| UngrabServer | ✅ | ✅ | ✅ | ✅ | Opcode 29 handler; no-op |
| ChangeActivePointerGrab | ✅ | ✅ | ✅ | ✅ | Opcode 30; updates event mask/cursor of the active grab |
| GrabButton | ✅ | ✅ | ✅ | ✅ | Opcode 28; passive grab stored, activated on matching press (AnyButton/AnyModifier), conflicts -> BadAccess; Synchronous modes freeze with the triggering event kept for ReplayPointer |
| UngrabButton | ✅ | ✅ | ✅ | ✅ | Opcode 29 |
| GrabKeyboard | ✅ | ✅ | ✅ | ✅ | Opcode 31; active keyboard grab with Synchronous/Asynchronous pointer and keyboard modes; FocusIn/Out mode Grab/Ungrab; policy: denied unless allow_keyboard_grabs or client has focus |
| UngrabKeyboard | ✅ | ✅ | ✅ | ✅ | Opcode 32 |
| AllowEvents | ✅ | ✅ | ✅ | ✅ | Opcode 35; full freeze state machine (Xorg semantics): Async/Sync/Replay Pointer and Keyboard, AsyncBoth/SyncBoth; events of frozen devices are queued (motion compressed) and replayed in order on thaw; the XI2, XI2 raw and XKB StateNotify side of each device event is queued and replayed with it |
| GrabKey | ✅ | ✅ | ✅ | ✅ | Opcode 33; passive key grab, activated on matching KeyPress (FocusIn/Out mode Grab), released on key release; Synchronous modes freeze, ReplayKeyboard re-checks grabs below the grab window |
| UngrabKey | ✅ | ✅ | ✅ | ✅ | Opcode 34 |
| QueryPointer | ✅ | ✅ | ✅ | ✅ | Opcode 38; tracked pointer position, child window (None for other clients' windows under window_isolation), button/modifier state; re-arms PointerMotionHint |
| GetMotionEvents | ✅ | ✅ | ✅ | ✅ | Opcode 39 handler; returns empty motion history |
| TranslateCoords | ✅ | ✅ | ✅ | ✅ | Opcode 40; window-tree absolute coordinates, mapped child at point |
| WarpPointer | ✅ | 🟡 | 🟡 | 🟡 | Opcode 41 (`src/server/warp.rs`): source window/rectangle condition (pointer in a visible part of src and inside the rectangle, zero size = to the edge), absolute to dst's origin or relative without dst, kept on the screen and inside an active grab's confine-to window; processed as pointer motion through the core input path (crossing/MotionNotify, XI2, barriers). `Backend::warp_pointer` moves the native pointer (also for XTEST motion, XIWarpPointer and barrier clamping; one backend motion echoing the warp is ignored): X11 WarpPointer upstream (runtime-tested with xdotool/python-xlib over Xvfb), Windows SetCursorPos through the client area of the top-level under the point (not runtime-tested), macOS CGWarpMouseCursorPosition through the Swift FFI (Swift not compiled here), Wayland through zwp_pointer_constraints_v1 when offered (oneshot lock on the shell surface under the pointer, cursor position hint, unlock: the compositor may warp there; points outside that surface and compositors without the protocol stay server-side only). Runtime-tested on sway in CI: QueryPointer reports the warped position right away and after the lock round trip, and sway activates the lock so the hint is set; where the compositor then puts its own cursor is not checked (no compositor-side query) |
| SetInputFocus | ✅ | ✅ | ✅ | ✅ | Opcode 42; None/PointerRoot/window with FocusIn/FocusOut and revert-to handling |
| GetInputFocus | ✅ | ✅ | ✅ | ✅ | Opcode 43; returns current focus and revert-to |
| QueryKeymap | ✅ | ✅ | ✅ | ✅ | Opcode 44; logical key state tracked from processed key events |

### Properties & Atoms

| Feature | X11 | Windows | macOS | Wayland | Notes |
|---------|-----|---------|-------|---------|-------|
| InternAtom | ✅ | ✅ | ✅ | ✅ | String-to-ID mapping (server-side); opcode 16 handler |
| GetAtomName | ✅ | ✅ | ✅ | ✅ | ID-to-string lookup (server-side); opcode 17 handler |
| ChangeProperty | ✅ | ✅ | ✅ | ✅ | Opcode 18; Replace/Prepend/Append with BadMatch checks; PropertyNotify(NewValue) |
| DeleteProperty | ✅ | ✅ | ✅ | ✅ | Opcode 19; PropertyNotify(Deleted) |
| GetProperty | ✅ | ✅ | ✅ | ✅ | Opcode 20; type matching, long-offset/length, bytes-after, delete + PropertyNotify |
| ListProperties | ✅ | ✅ | ✅ | ✅ | Server-side property storage; opcode 21 handler |

### Selections (Clipboard)

| Feature | X11 | Windows | macOS | Wayland | Notes |
|---------|-----|---------|-------|---------|-------|
| SetSelectionOwner | ✅ | ✅ | ✅ | ✅ | Opcode 22; timestamp checks, SelectionClear to previous owner; reverts to None when owner window/client goes away |
| GetSelectionOwner | ✅ | ✅ | ✅ | ✅ | Server-side selection tracking; opcode 23 handler |
| ConvertSelection | ✅ | ✅ | ✅ | ✅ | Opcode 24; SelectionRequest to owner, or SelectionNotify(property=None) without owner; answered by the clipboard bridge when it owns the selection |
| Native clipboard bridge (CLIPBOARD) | ✅ | 🟡 | 🟡 | ✅ | `src/server/clipboard.rs`: a native change makes a hidden server window the owner (SelectionClear to the X owner); it answers TARGETS, TIMESTAMP, UTF8_STRING, STRING, TEXT, text/plain(;charset=utf-8) itself, INCR above ~256 KiB. A new X owner (once no pointer button is held) is offered lazily (`Backend::clipboard_offer`): nothing is converted until a native application pastes (`BackendEvent::ClipboardRequest`), then the selection is converted to UTF8_STRING (fallback STRING, INCR supported) and handed over with `clipboard_provide`; the text is kept for later pastes. Eager fallback: backends without promises get the text pushed right away; a lazily offered owner whose window is closed natively is fetched before WM_DELETE_WINDOW / the kill; once the X owner is gone, fetched text stays on the native clipboard (and is served to X clients by the bridge), unfetched offers are withdrawn. Echoes are ignored. `SecurityPolicy::clipboard_bridge` (on by default, off in strict). X11: hidden upstream window owns the upstream selection (lazily: data requests held until the text arrives, TARGETS answered at once), XFIXES selection notify (GetSelectionOwner polling fallback); smoke-tested with Xvfb + xclip both ways incl. lazy paste, 600 KB INCR, owner exit before/after a paste. Windows: CF_UNICODETEXT + AddClipboardFormatListener on a clipboard thread, delayed rendering (WM_RENDERFORMAT waits up to 5 s for the X owner) (not runtime-tested). macOS: NSPasteboard.general with changeCount polling, promises via NSPasteboardItemDataProvider (the provider waits up to 5 s running the main run loop) (Swift not compiled here, not runtime-tested). Wayland: wl_data_device source/offer via pipe, lazy sources keep the receiving pipes until the text arrives; changes seen only while one of our windows has keyboard focus; setting the selection needs an input serial newer than the current selection (compositors reject it otherwise), as for any Wayland client (runtime-tested on sway with wl-copy/wl-paste and xclip, both directions) |
| Native clipboard bridge (PRIMARY) | ✅ | ⚪ | ⚪ | ✅ | X11 upstream PRIMARY (smoke-tested); Wayland zwp_primary_selection_v1 when the compositor offers it (runtime-tested on sway: wl-copy/wl-paste --primary vs xclip -selection primary, both directions); Windows/macOS have no PRIMARY equivalent, PRIMARY stays X-only |

### Cursors

| Feature | X11 | Windows | macOS | Wayland | Notes |
|---------|-----|---------|-------|---------|-------|
| CreateCursor | ✅ | ✅ | 🟡 | 🟡 | Opcode 93 -> Backend::create_pixmap_cursor; X11: CreateCursor upstream; Windows: CreateIconIndirect from source/mask bitmaps; macOS: NSCursor(image:hotSpot:) built from source/mask bitmaps; Wayland: source/mask rendered into an ARGB wl_shm cursor surface with hotspot (runtime-tested on sway: CreateCursor + DefineCursor attach a 16x16 cursor surface, no X error) |
| CreateGlyphCursor | ✅ | ✅ | ✅ | ✅ | Opcode 94 -> Backend::create_glyph_cursor (with colours); glyphs mapped to standard cursors. Wayland: Xcursor theme image by X cursor-font name, then the CSS name (`pointer` for hand2, ...), then left_ptr (runtime-tested on sway: hand2 from DMZ-White) |
| FreeCursor | ✅ | ✅ | ✅ | ✅ | Opcode 95 handler; no-op for system cursors; Windows: a bitmap cursor freed while windows use it is destroyed when the last window drops it |
| RecolorCursor | ✅ | ✅ | 🟡 | 🟡 | Opcode 96 -> Backend::recolor_cursor; X11: RecolorCursor upstream; Windows: bitmap cursors rebuilt (system cursors keep colours); macOS: bitmap cursors rebuilt (system cursors keep colours); Wayland: bitmap cursors re-rendered (theme cursors keep colours) |
| DefineCursor | ✅ | ✅ | ✅ | 🟡 | X11: ChangeWindowAttributes with CWCursor; SetCursor on Windows; NSCursor.set on macOS |

### Security Policy

| Feature | Status | Notes |
|---------|--------|-------|
| window_isolation | ✅ | Enforced (default and strict policies): other clients' windows are invisible to QueryTree/GetWindowAttributes/GetGeometry (BadWindow/BadDrawable, filtered children), GetProperty/ListProperties return nothing, modifying requests (ChangeWindowAttributes, destroy, reparent, map/unmap, configure, circulate, property changes) and KillClient on their resources fail with BadAccess, SendEvent to them is dropped. Selection owners may access the requestor window of a ConvertSelection. Structure events on shared parents (e.g. root SubstructureNotify) still reveal window IDs |
| allow_synthetic_events | ✅ | Cross-client synthetic input events dropped |
| allow_keyboard_grabs / allow_pointer_grabs | ✅ | Grabs require focus / pointer ownership when disabled |
| allow_screen_capture | ✅ | GetImage on other clients' windows → BadAccess when disabled |
| allow_global_selections | ❌ | Not enforced (pending decision) |
| clipboard_bridge | ✅ | Native clipboard bridge on/off (default and permissive: on; strict: off) |

### Extensions

| Feature | X11 | Windows | macOS | Wayland | Notes |
|---------|-----|---------|-------|---------|-------|
| QueryExtension | ✅ | ✅ | ✅ | ✅ | Returns extension info from server registry |
| ListExtensions | ✅ | ✅ | ✅ | ✅ | Lists all registered extensions |
| Request validation | ✅ | ✅ | ✅ | ✅ | Every request is checked before dispatch (`protocol::limits`, minimum sizes from xcb-proto): unknown core opcodes (0, 120-126) and unknown extension majors/minors get BadRequest, requests shorter than their fixed part get BadLength (RENDER validates its own requests). Core requests then have their arguments checked in X.Org order (`src/server/listener/validate.rs`): every window/drawable/pixmap/GC/font/cursor/colormap/atom they name (BadWindow, BadDrawable, BadPixmap, BadGC, BadFont, BadCursor, BadColor, BadAtom with the bad id), new ids in the client's range and unused (BadIDChoice), enumerations and value lists (BadValue, BadLength), depths and InputOnly windows (BadMatch); GCs keep the depth of the drawable they were created for (BadMatch when drawn with on another depth, for CopyGC across depths, for tiles of another depth and for stipples / clip masks that are not bitmaps); PutImage data must be exactly the image per the announced pixmap formats (one per pixmap depth: 1, 4, 8, 15, 16, 24, 32), BadLength otherwise. Core and extension resources share one id space (`Server::resource_id_in_use`): the create requests of RENDER, XFIXES, DAMAGE, SYNC, MIT-SHM, COMPOSITE and RANDR get BadIDChoice for ids outside the client's range or in use by any resource, and core create requests see extension resources; table-driven socket tests cover every resource-taking request, GC depths, PutImage sizes and extension ids. Unit tests send every unknown minor of every extension, every truncated request and check that each request with a reply always gets a reply or an error |

### Miscellaneous

| Feature | X11 | Windows | macOS | Wayland | Notes |
|---------|-----|---------|-------|---------|-------|
| Bell | ✅ | ✅ | ✅ | ✅ | Opcode 104 handler; no-op |
| QueryBestSize | ✅ | ✅ | ✅ | ✅ | Opcode 97 handler; returns input size as best |
| ChangeKeyboardMapping | ✅ | ✅ | ✅ | ✅ | Opcode 100; updates the server keymap (grows keysyms-per-keycode), BadValue checks, MappingNotify to all clients, XKB keymap rebuilt |
| GetKeyboardMapping | ✅ | ✅ | ✅ | ✅ | Opcode 101; from `Backend::keyboard_layout()` (X11: upstream keymap; Wayland: the compositor's keymap, replaced on `BackendEvent::KeyboardLayoutChanged`; others: evdev+8 US layout); BadValue outside min/max keycode |
| ChangeKeyboardControl | ✅ | ✅ | ✅ | ✅ | Opcode 102 handler; stub |
| GetKeyboardControl | ✅ | ✅ | ✅ | ✅ | Opcode 103 handler; returns default settings |
| ChangePointerControl | ✅ | ✅ | ✅ | ✅ | Opcode 105 handler; stub |
| GetPointerControl | ✅ | ✅ | ✅ | ✅ | Opcode 106 handler; returns default values |
| SetScreenSaver | ✅ | ✅ | ✅ | ✅ | Opcode 107 handler; stub |
| GetScreenSaver | ✅ | ✅ | ✅ | ✅ | Opcode 108 handler; returns disabled |
| ChangeHosts | ✅ | ✅ | ✅ | ✅ | Opcode 109 handler; stub (host access control) |
| ListHosts | ✅ | ✅ | ✅ | ✅ | Opcode 110 handler; returns empty list, access enabled |
| SetAccessControl | ✅ | ✅ | ✅ | ✅ | Opcode 111 handler; stub |
| SetCloseDownMode | ✅ | ✅ | ✅ | ✅ | Opcode 112; RetainPermanent/RetainTemporary keep resources after disconnect |
| KillClient | ✅ | ✅ | ✅ | ✅ | Opcode 113; disconnects owning client or frees retained resources; AllTemporary supported |
| RotateProperties | ✅ | ✅ | ✅ | ✅ | Opcode 114; rotates values, BadMatch on missing/duplicate, PropertyNotify per property |
| ForceScreenSaver | ✅ | ✅ | ✅ | ✅ | Opcode 115 handler; stub (activate/reset) |
| SetPointerMapping | ✅ | ✅ | ✅ | ✅ | Opcode 116 handler; returns success |
| GetPointerMapping | ✅ | ✅ | ✅ | ✅ | Opcode 117 handler; returns 1:1 mapping for 5 buttons |
| SetModifierMapping | ✅ | ✅ | ✅ | ✅ | Opcode 118; updates the modifier map (Busy if an affected key is down, BadValue for invalid keycodes), MappingNotify |
| GetModifierMapping | ✅ | ✅ | ✅ | ✅ | Opcode 119; from the backend keyboard layout (same source as GetKeyboardMapping and XKB) |
| NoOperation | ✅ | ✅ | ✅ | ✅ | Opcode 127 handler; does nothing |
| GetInputFocus | ✅ | ✅ | ✅ | ✅ | Opcode 43; returns current focus and revert-to |
| SetInputFocus | ✅ | ✅ | ✅ | ✅ | Opcode 42; None/PointerRoot/window with FocusIn/FocusOut and revert-to handling |

### X11 Extensions Status

| Extension | Status | Version | Notes |
|-----------|--------|---------|-------|
| BIG-REQUESTS | ✅ Implemented | - | Enable returns max 4MB request size; extended-length requests are read by the listener |
| COMPOSITE | ✅ Implemented | 0.4 | `src/server/extensions/composite.rs`: Redirect/Unredirect Window/Subwindows per client with the X.Org rules (one manual redirector → BadAccess, unredirecting what is not redirected → BadValue, root not redirectable → BadMatch; InputOnly windows and the overlay are never redirected). Off-screen rendering on every backend: each viewable redirected window owns a backing pixmap (outer size, border included); the server's drawable resolver retargets everything drawn into the redirected hierarchy there — core drawing, PutImage/GetImage, CopyArea/CopyPlane (source and destination), ClearArea and window backgrounds (pixel, tile, ParentRelative), borders (pixel or tile), Image/PolyText, RENDER reads and writes (incl. IncludeInferiors) — offset to the window's position and clipped to its visible part (`backend::region` over the server's window tree; GC clip rectangles/masks intersected with it). Native windows are hidden through `Backend::set_window_redirected` (default: unmap/map): Manual hides the window and its inferiors; Automatic keeps the window shown, hides its inferiors and copies the drawn backing pixmap back after each request batch (into the native window, or into the enclosing backing pixmap for nested redirections). NameWindowPixmap names the backing pixmap itself (later drawing shows at once; the name keeps the old pixmap alive after a resize/unredirect; BadMatch for unviewable or unredirected windows). The pixmap is allocated when the window becomes viewable and redirected, reallocated on resize keeping the window's own contents per bit gravity and each child's contents where its win gravity moved it, released on unmap/unredirect; a window becoming redirected starts with what its native windows showed (GetImage of each native window put into the backing pixmap before they are hidden; only windows that cannot be read are exposed), unredirection exposes the affected windows, CirculateWindow repaints the restacked window, unmapping/moving inside a redirected hierarchy repaints and exposes what was uncovered (the parent included). Windows drawn into an ancestor's backing pixmap keep their contents when moved or resized, like the owner: their own contents per bit gravity (Forget repaints), each child's contents where its win gravity moved it; only what was not kept (previously obscured, newly visible) is repainted and exposed. Children unmapped by the resize (win-gravity Unmap) leave nothing in the kept contents: their former area is repainted with the parent's background and exposed (owner of the backing pixmap or not). GetOverlayWindow returns a real mapped, override-redirect, screen-sized InputOutput window without background, destroyed when every client released it (or disconnected); pointer input on it is hit-tested from the root (honouring its input shape, which is not pushed natively) so it reaches the hidden redirected windows. CreateRegionFromBorderClip creates an XFIXES region from the window's bounding shape. Unit-tested with the null backend (manual/automatic redirection, child clipping, NameWindowPixmap, unredirect, bit-gravity and win-gravity resize, contents kept by moved/resized windows inside a backing pixmap, Unmap-gravity children leaving no pixels, CirculateWindow, native contents kept at redirect). Runtime-tested on the X11 backend over Xvfb with python-xlib: manual redirection hides windows and a hand-written overlay compositor (NameWindowPixmap + CopyArea) shows live xclock/xeyes; automatic redirection of the root's subwindows shows xclock/xeyes unchanged; unredirect on disconnect restores them; clicks through an input-shape-less overlay reach the redirected window. No real compositing manager (xcompmgr/picom) was available to test. Drawing on the root works (server-side root contents, see "Root window drawable"), but it is only shown natively by the X11 backend with `-show-root`: elsewhere compositors painting the root instead of the overlay render off-screen. Clients need `-security permissive` to see other clients' windows |
| DAMAGE | ✅ Implemented | 1.1 | Create/Destroy/Subtract/Add with real damage regions; DamageNotify for Raw/Delta/BoundingBox/NonEmpty levels from core drawing (listener hook), ShmPutImage and all RENDER drawing (Composite, FillRectangles, Trapezoids/Triangles/TriStrip/TriFan, AddTraps, CompositeGlyphs: the drawn area after clipping, plus alpha maps and IncludeInferiors descendants); damage on child windows reported to ancestors. Tight bounds: points per pixel, lines per segment widened by line width (miter length for wide miter lines), text per string from font ascent/descent and advance estimate |
| DPMS | ❌ Not Implemented | - | Display Power Management Signaling |
| DRI2 | ❌ Not Implemented | - | Direct Rendering Infrastructure 2 |
| DRI3 | ❌ Not Implemented | - | Direct Rendering Infrastructure 3 |
| GLX | ❌ Not Implemented | - | OpenGL for X11 |
| MIT-SHM | ✅ Implemented (Unix) | 1.2 | SysV Attach (read-only honoured, perms checked)/Detach/PutImage (sub-image, ShmCompletion)/GetImage; shared pixmaps (CreatePixmap): segment uploaded before requests that use the pixmap, drawing read back into the segment after (shadow copy skips unchanged uploads; RENDER alpha shadow kept in sync both ways); AttachFd/CreateSegment with SCM_RIGHTS fd passing on the Unix socket (memfd on Linux). Not registered on non-Unix |
| Present | ❌ Not Implemented | - | Vsynced presentation |
| RANDR | ✅ Implemented | 1.6 | `src/server/extensions/randr.rs`: every request of RANDR 1.0-1.6 (minor 0-46). One CRTC driving one output ("default") with one mode matching the backend screen size, one provider (no offload capabilities). GetScreenInfo/SetScreenConfig (1.0), GetScreenSizeRange (min = max = current), SetScreenSize/SetCrtcConfig/SetPanning succeed only for the current configuration (else BadValue / Failed / InvalidConfigTime), GetScreenResources(Current), Get/SetOutputPrimary, output and provider properties (none by default: no EDID; Configure/Change/Delete/Get/List/Query with range/valid-value checks and property notifications), Create/DestroyMode, Add/DeleteOutputMode, Get/SetCrtcGamma (stored), Get/SetCrtcTransform (stored, not applied), GetMonitors/SetMonitor/DeleteMonitor, CreateLease -> BadMatch, FreeLease -> BadLease. RRSelectInput with RRScreenChangeNotify and RRNotify (CrtcChange, OutputChange, OutputProperty, ProviderProperty); `BackendEvent::ScreenChanged` (X11 backend: upstream root resized) resizes the root window and notifies. Verified with xrandr (query, --verbose, --listmonitors, --listproviders, --auto) and an Xvfb resize |
| Record | ❌ Not Implemented | - | Input recording/playback |
| RENDER | ✅ Implemented | 0.11 | Software compositing for every backend (`src/server/extensions/render*`): pictures with all attributes (repeat None/Normal/Pad/Reflect, clip rectangles and clip masks, component alpha, poly edge), projective transforms with nearest/bilinear/convolution filters; Composite with all PictOps (Porter-Duff, Add, Saturate, Disjoint*, Conjoint*, PDF blend modes) and masks; FillRectangles; Trapezoids/Triangles/TriStrip/TriFan/AddTraps with antialiased (a8) or sharp (a1) coverage; glyph sets (a1/a8/argb32, Reference/Free/AddGlyphs/FreeGlyphs) and CompositeGlyphs8/16/32 with or without mask format; Solid/Linear/Radial/Conical sources; CreateCursor/CreateAnimCursor mapped to two-colour bitmap cursors (first frame only). Formats a8r8g8b8, x8r8g8b8, a8, a1. Depth-32/8 pixmaps have server-side shadow contents (alpha kept even when the backend drops it); windows/other pixmaps are read with get_image and written with put_image. Alpha maps (pixmap pictures; alpha read from and written to the map, as pixman). Source and mask clips (clip rectangles, clip masks, XFIXES SetPictureClipRegion) restrict the composite region like X.Org. Window destinations: ClipByChildren excludes mapped children, IncludeInferiors also writes into mapped descendants of the same depth. MIT-SHM: segment uploads and ShmPutImage update the depth-32/8 shadows, shared pixmaps drawn by RENDER are written back to their segments (alpha from the shadow). Only direct formats exist: QueryPictIndexValues fails with BadMatch; this is complete, as the server advertises a single TrueColor visual (no PseudoColor/StaticColor/GrayScale visual that would need an indexed format). QueryDithers, Scale, ColorTrapezoids, ColorTriangles, Transform and AddGlyphsFromPicture return BadImplementation (as X.Org). IncludeInferiors window pictures read the mapped descendants with their borders (pixel or tile; composed by the server where the backend does not read them natively) and draw through them: the window is written with a subwindow-mode IncludeInferiors GC, so X11 (upstream) and macOS (shared buffers) draw over the children and their borders, as do COMPOSITE backing pixmaps; on Windows/Wayland, whose children are separate native surfaces with natively painted borders, only the children's interiors receive the drawing (borders keep their pixel/tile, consistent with what reads return there). Unit-tested with the null backend (border pixels and tiles in reads, drawing through borders in a backing pixmap); drawing over borders not runtime-tested. X11 backend runtime-tested (xclock -render, xclock -digital, xeyes -render, xfd -fa, an XRender test client: pixel-identical to Xvfb within 1/255); Windows/macOS/Wayland only compiled |
| Resource (XRes) | ❌ Not Implemented | - | Resource usage tracking |
| Screensaver | ❌ Not Implemented | - | Screen saver control |
| SHAPE | ✅ Implemented | 1.1 | All requests; server-side Bounding/Clip/Input regions, per-client ShapeNotify. Pointer hit-testing (core, XI2, XTEST: `deepest_window_at`) honours the bounding and input shapes. `Backend::set_window_shape` is called on every change and after map/reparent: X11 upstream ShapeRectangles/ShapeMask (runtime-tested: xeyes, oclock, `xlogo -shape` shaped on Xvfb); Wayland: composited child windows masked by bounding/clip (border shown outside the clip), shaped top-levels presented as ARGB buffers transparent outside bounding ∩ clip, input region from bounding ∩ input on the top-level surface, child windows (no surfaces) hit-tested by the backend with the server's rules — outer rectangle, bounding ∩ input (unit-tested, not runtime-tested); Windows: bounding ∩ clip as the window region (SetWindowRgn, native title bar kept), input shape via WM_NCHITTEST → HTTRANSPARENT for child windows; input-shaped top-levels are layered and toggle WS_EX_TRANSPARENT (set on hit-test outside the shape; cleared synchronously by a WH_MOUSE_LL hook, installed on its own thread only while a window lets clicks through, on the move or press entering the input shape, before Windows routes it, so a click right after entering the shape is not lost; 250 ms poll as a fallback; frozen while a button is held) so clicks outside the input shape reach other applications (`backend/clickthrough.rs`, decisions unit-tested; Win32 code clippy-checked only, not runtime-tested); macOS: shaped top-level NSWindows become non-opaque with a masked content view and a hitTest honouring bounding/input (Swift not compiled here); macOS child windows (drawn into the top-level buffer) are masked by bounding ∩ clip in `backend/region.rs` (border in bounding − clip, shaped siblings/children obscure only inside their bounding shape, uncovered areas repainted and exposed on shape changes; region math unit-tested, not runtime-tested) and hit-tested by the server |
| SYNC | ✅ Implemented | 3.1 | `src/server/extensions/sync.rs`: counters (Create/Set/Change/Query/Destroy, BadAccess on system counters), SERVERTIME and IDLETIME system counters (ms; advanced on every backend poll, IDLETIME reset by core/XTEST input), Await blocks the client (the listener stops processing its requests but keeps reading ahead from its socket, so a hang-up or KillClient releases it and its resources at once; other clients keep running) until a trigger fires, the counter is destroyed (CounterNotify destroyed) or its owner disconnects; CounterNotify with event thresholds; alarms with Absolute/Relative values, the four test types and delta (X.Org semantics: delta 0 comparisons become Inactive, overflow → Inactive), per-client AlarmNotify selection, Destroyed notification; fences (Create/Trigger/Reset/Destroy/Query, AwaitFence blocks until triggered or destroyed; rendering is synchronous so TriggerFence triggers at once); Set/GetPriority stored. Runtime-tested on the X11 backend with a raw-protocol client (Await released by another client's SetCounter, SERVERTIME advancing) |
| XEvIE | ❌ Not Implemented | - | Event Interception Extension (deprecated) |
| XF86-DRI | ❌ Not Implemented | - | XFree86 Direct Rendering |
| XF86-VidMode | ❌ Not Implemented | - | XFree86 Video Mode |
| XFIXES | ✅ Implemented | 6.0 | All requests handled in `src/server/extensions/xfixes.rs`. Regions are real objects (Create/FromBitmap/FromWindow/FromGC/FromPicture, Set/Copy/Union/Intersect/Subtract/Invert/Translate/Extents/Expand, Fetch, SetWindowShapeRegion, SetGCClipRegion, SetPictureClipRegion); FromGC/FromPicture return the client clip relative to the clip origin (empty when unclipped, BadMatch for GC clip masks). SelectSelectionInput + SelectionNotify (SetSelectionOwner, owner window destroyed, owner client closed). SelectCursorInput + CursorNotify when the cursor shown at the pointer changes (pointer motion/crossing, DefineCursor, grabs, ChangeCursor). Cursor images and names tracked server-side: GetCursorImage(AndName) report the shown cursor (grab cursor, else the window chain) with a per-cursor serial; images from CreateCursor bitmaps, RENDER ARGB cursors, built-in arrow/I-beam/cross shapes for cursor-font glyphs (arrow for other glyphs and the default cursor); Set/GetCursorName, ChangeCursor/ChangeCursorByName (windows and grabs using the old cursor switch, the old id then stands for the new cursor in XFIXES queries). Pointer barriers (Create/DeletePointerBarrier, BadBarrier) clamp backend and XTEST motion (the native pointer is moved to the clamped position through `Backend::warp_pointer` where the backend can). Device lists honoured (non-master devices -> XI BadDevice; a barrier constrains the pointer only if its list is empty or names the master pointer). XI 2.3 BarrierHit/BarrierLeave (event id per hit sequence, dtime, unclamped dx/dy, PointerReleased/DeviceIsGrabbed flags, leave on exiting Xorg's 2-pixel hit box) go to the barrier's creator when it selected them on the barrier window or grabbed the pointer there with an XI2 mask; XIBarrierReleasePointer lets the pointer through for one crossing (unit-tested). Hide/ShowCursor tracked per client and pushed to `Backend::set_cursor_visible`. ChangeSaveSet is accepted without effect; disconnect mode accepted (clients are always terminated). Smoke-tested with Xvfb + python-xlib + xclip/xdotool (selection set-owner/client-close notify, CursorNotify, GetCursorImage) |
| Xinerama | ❌ Not Implemented | - | Multi-monitor logical screen |
| XInputExtension | 🟡 Partial | 2.3 | XI1 GetExtensionVersion/ListInputDevices/OpenDevice; XI2 QueryVersion/QueryDevice (master pointer+keyboard, XTEST slaves)/SelectEvents/GetSelectedEvents/QueryPointer/WarpPointer/Get/SetClientPointer/Get/SetFocus; XI2 key/button/motion/enter/leave/focus events delivered from backend input and XTEST through the core input path (grabs, freezing); XI2 selections take precedence over the equivalent core event for that client and window; implicit XI2 grabs on ButtonPress; raw events (RawKey/Button/Motion) to root selectors regardless of grabs (RawMotion from the backend's native relative motion when it reports it — Wayland zwp_relative_pointer_v1, accelerated and unaccelerated FP3232 deltas, not runtime-tested — otherwise derived from positions); XI 2.3 barrier events and XIBarrierReleasePointer (see XFIXES); XIGrabDevice/XIUngrabDevice/XIAllowEvents and XIPassiveGrabDevice/XIPassiveUngrabDevice (button, keycode) use the core grab machinery (Enter/FocusIn/touch passive grabs reported as failed); XIChangeHierarchy -> BadImplementation; no device properties (empty lists); XI 1.x requests with replies all answer (SetDeviceMode, Get/SetDevice*Mapping, GetDeviceFocus, ChangeDeviceControl, ...; GetDeviceControl -> BadValue, Change{Keyboard,Pointer}Device -> BadDevice) |
| XKB | ✅ Implemented | 1.0 | UseExtension, SelectEvents, GetState, LatchLockState, GetControls, GetMap (all parts, partial ranges), GetCompatMap, GetIndicatorState/Map, GetNamedIndicator, GetNames, PerClientFlags, GetDeviceInfo, ListComponents, GetKbdByName (not loaded), GetGeometry (not found). Keymap and modifier map come from the same backend keyboard layout as the core GetKeyboardMapping/GetModifierMapping (rebuilt on Change*Mapping); key types ONE_LEVEL, TWO_LEVEL, ALPHABETIC, KEYPAD and, for layouts with AltGr levels (Wayland), FOUR_LEVEL, FOUR_LEVEL_ALPHABETIC, FOUR_LEVEL_SEMIALPHABETIC (LevelThree = Mod5); up to 4 groups per key when the backend has XKB groups (Wayland), with group names; the group is mirrored from the backend's event state (held as the locked group: base/latched group are always 0), group-changing actions are not emulated for XTEST input; StateNotify/IndicatorStateNotify on modifier and group changes, MapNotify when the backend layout is replaced. Set* requests are accepted and ignored |
| XPrint | ❌ Not Implemented | - | X Print Service (deprecated) |
| XSELinux | ❌ Not Implemented | - | SELinux security labeling |
| XTEST | ✅ Implemented | 2.2 | GetVersion, CompareCursor, FakeInput (key/button/motion, absolute and relative) injected through the core input path (grabs, focus, propagation, crossing events) plus XI2 delivery, GrabControl |
| Xv | ❌ Not Implemented | - | Video extension |
| XvMC | ❌ Not Implemented | - | Video Motion Compensation |

### Extension Implementation Priority

**High Priority** (commonly required by modern applications):
- [x] RENDER - Software compositing (alpha blending, gradients, transforms, trapezoids, glyphs)
- [x] XFIXES - Cursor visibility, regions, selection/cursor notification, cursor images and names, pointer barriers; HideCursor/ShowCursor reach `Backend::set_cursor_visible` (X11: XFIXES upstream or invisible-cursor fallback; Windows: ShowCursor + null WM_SETCURSOR cursor; macOS: NSCursor.hide/unhide; Wayland: null wl_pointer cursor)
- [x] XInput - XI2 for modern input handling (partial - devices, selections, events, grabs, raw events)
- [x] RANDR - Screen configuration (1.6: all requests, notifications on backend screen size changes)
- [x] SYNC - Counters, alarms, Await, fences

**Medium Priority** (useful for specific use cases):
- [x] MIT-SHM - Shared memory for faster image transfers (Unix)
- [ ] COMPOSITE - Off-screen rendering for compositing WMs (redirection state, NameWindowPixmap and the overlay window are implemented)
- [x] DAMAGE - Efficient damage tracking
- [x] XTest - Input injection for testing/automation
- [ ] Xinerama - Multi-monitor support

**Low Priority** (specialized or deprecated):
- [ ] GLX/DRI2/DRI3/Present - Hardware-accelerated rendering
- [ ] Xv/XvMC - Video playback acceleration
- [ ] DPMS - Power management
- [ ] Screensaver - Screen saver control
- [ ] XF86-VidMode - Legacy video mode switching
- [ ] Record - Input recording
- [ ] XSELinux - SELinux integration
- [ ] XEvIE/XPrint - Deprecated extensions

---

## Platform-Specific Implementation Notes

### X11 Backend (Linux/BSD)
- **Status**: ✅ **Fully implemented** - basic passthrough working via direct X11 protocol
- **Architecture**: Direct protocol translation to underlying X11 server
- **Working Features**:
  - ✅ Window management (CreateWindow, MapWindow, UnmapWindow, DestroyWindow, ConfigureWindow)
  - ✅ GC operations (CreateGC, ChangeGC)
  - ✅ PolyFillRectangle (opcode 70)
  - ✅ PolyRectangle (opcode 67)
  - ✅ PolyLine via PolySegment (opcode 66)
  - ✅ PolyPoint (opcode 64)
  - ✅ PolyArc (opcode 68)
  - ✅ PolyFillArc (opcode 71)
  - ✅ FillPoly (opcode 69)
  - ✅ PutImage (opcode 72)
  - ✅ GetImage (opcode 73)
  - ✅ CopyArea (opcode 62)
  - ✅ CopyPlane (opcode 63) - forwarded upstream
  - ✅ ReparentWindow / ConfigureWindow / UnmapWindow / DestroyWindow, border pixel and width, XFIXES Hide/ShowCursor - forwarded upstream
  - ✅ ImageText8 (opcode 76) - with the GC font (ImageText16 beyond Latin-1)
  - ✅ PolyText8/16 (opcodes 74/75) - sent upstream as PolyText (glyphs only)
  - ✅ OpenFont (opcode 45) - mirrored upstream so text uses the requested font
  - ✅ CloseFont (opcode 46)
  - ✅ ListFonts / ListFontsWithInfo (opcodes 49/50) - upstream replies passed through
  - ✅ QueryFont (opcode 47) - upstream reply passed through (per-character metrics, properties)
  - ✅ RaiseWindow / LowerWindow / SetWindowTitle
  - ✅ Event polling and delivery (Expose, Configure, Key/Button/Motion, Focus, Map/Unmap, etc.): upstream windows select every input event whatever the client selected (the server delivers core/XI2 events from the clients' selections); event and ConfigureNotify fields read at their protocol offsets
  - ✅ Upstream replies/errors matched to their request by sequence number (asynchronous errors cannot desynchronize the connection); PutImage larger than the upstream maximum request length sent in bands of rows
  - ✅ Upstream root resizes (RandR) reported as `BackendEvent::ScreenChanged`
  - ✅ Cursor support (CreateGlyphCursor, FreeCursor, ChangeWindowAttributes for DefineCursor)
- **Limitations**:
  - Some advanced extensions not implemented
  - Limited error handling
- **Next Steps**: Improve extension support, performance optimization

### Windows Backend
- **Status**: ✅ **Fully implemented** (visual tests passing)
- **Architecture**: X11 protocol → Win32 API translation
- **Implemented APIs**:
  - Window management: `CreateWindowExW`, `ShowWindow`, `SetWindowPos`, `DestroyWindow`
  - Drawing: GDI (`Rectangle`, `FillRect`, `TextOutW`, `LineTo`, `SetPixel`, `BitBlt`, `Arc`, `Pie`, `Polygon`)
  - Resources: `CreatePen`, `CreateSolidBrush`, `CreateCompatibleDC/Bitmap`
  - Events: Windows message loop (`PeekMessageW`, `GetMessageW`, `DispatchMessageW`)
  - Supported events: WM_PAINT, WM_SIZE, WM_CLOSE, WM_KEYDOWN, WM_KEYUP, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_RBUTTONDOWN, WM_RBUTTONUP, WM_MBUTTONDOWN, WM_MBUTTONUP, WM_MOUSEMOVE, WM_MOUSELEAVE (for EnterNotify/LeaveNotify via TrackMouseEvent), WM_SETFOCUS, WM_KILLFOCUS
- **Working Features**:
  - ✅ Window creation, mapping, configuration, raising/lowering
  - ✅ Basic drawing: rectangles, lines, points, text
  - ✅ Arc and polygon drawing (Arc, Pie, Polygon GDI functions)
  - ✅ Image operations (SetDIBitsToDevice for PutImage, GetDIBits for GetImage)
  - ✅ Pixmaps (off-screen drawing with compatible DCs)
  - ✅ Enhanced event handling: KeyPress/Release, ButtonPress/Release, MotionNotify, EnterNotify/LeaveNotify, FocusIn/Out
  - ✅ Event polling and blocking wait
  - ✅ GC state tracking (foreground, background, line width/style)
  - ✅ Cursor support: standard system cursors via LoadCursorW, WM_SETCURSOR handling
  - ✅ Custom bitmap cursors (CreateCursor/RecolorCursor via CreateIconIndirect)
  - ✅ GC raster ops (SetROP2/ROP3) on every op incl. text and PutImage, plane mask, dashed lines, clip rectangles/masks, tiled/stippled fills
- **Known Limitations**:
  - Text: GC font mapped from the XLFD; per-character QueryFont metrics cover BMP rows up to U+33FF (CJK ideographs and Hangul syllables measure as the default char). Font fallback: characters the GC font lacks (GetGlyphIndicesW) are drawn (direct and raster-op paths) and measured with the first installed face of a fallback list (Segoe UI, Segoe UI Symbol/Emoji, Cambria Math, Microsoft YaHei, Yu Gothic, MS Gothic, Malgun Gothic, Nirmala UI, ..., Segoe UI Historic); characters outside the BMP go to Emoji/Symbol/Math/Historic/SimSun-ExtB by range; control characters do not fall back; characters no font has draw as the default char (or space), as measured (run splitting in `backend/textfallback.rs`, unit-tested; the GDI side not runtime-tested); glyphs are not antialiased so direct and raster-op paths match. Per-character metrics and PolyText are cross-compiled/clippy-checked only, not runtime-tested on Windows
  - GDI font mapping, text and PutImage changes are cross-compiled/clippy-checked only, not runtime-tested on Windows
  - Partial plane masks and non-trivial stipples fall back to a slower read-modify-write path
- **Next Steps**: Test with real X11 applications

### macOS Backend
- **Status**: ✅ **Fully implemented** with Swift FFI (compiles & passes CI for ARM64 and x86_64)
- **Architecture**: X11 protocol → Swift module → Cocoa/Core Graphics
- **Implementation Approach**:
  - ✅ **Swift C API Module**: Created `swift/Sources/X11AnywhereBackend/MacOSBackend.swift` with native Cocoa/Core Graphics access
  - ✅ **FFI Bridge**: Rust backend (`src/backend/macos.rs`) calls Swift functions via C FFI (`@_cdecl`)
  - ✅ **Thread Safety**: Swift module handles all Cocoa objects on main thread using `DispatchQueue.main.sync`, Rust only holds opaque pointer
  - ✅ **Cross-Compilation**: Build system properly compiles Swift for both ARM64 and x86_64 architectures using target triples
- **Implemented Features**:
  - Window management: `NSWindow`, `NSApplication` with proper lifecycle management
  - Drawing: Core Graphics (`CGContext`) with native APIs (`stroke`, `fill`, `setStrokeColor`, etc.)
  - Arc and polygon drawing: CGContext ellipse transforms, path-based polygon filling
  - Image operations: CGImage for PutImage, CGContext.makeImage for GetImage
  - Resources: CGContext-based bitmap contexts for pixmaps
  - Events: Cocoa event loop with `NSApp.nextEvent`
  - Enhanced event handling: KeyPress/Release, ButtonPress/Release, MotionNotify, EnterNotify/LeaveNotify (via NSTrackingArea), FocusIn/Out, DestroyNotify
  - Supported operations: rectangles, lines, points, arcs, polygons, text, images, clear area, copy area (basic)
  - Full GC state: function + plane mask (exact per-pixel raster ops), dashes (OnOffDash/DoubleDash),
    cap/join styles, clip rectangles and clip-mask bitmaps, Tiled/Stippled/OpaqueStippled fills,
    fill rule, arc mode. The GC is sent once per request via `macos_backend_set_gc`
  - Cursor support: standard system cursors via NSCursor; bitmap cursors (CreateCursor/RecolorCursor)
    via NSCursor(image:hotSpot:)
  - Font enumeration: CoreText (`CTFontCollectionCreateFromAvailableFonts`) via `macos_backend_list_fonts`
- **Build System**:
  - Swift Package Manager integration via `build.rs`
  - Automatic SDK path detection with `xcrun`
  - Runtime library search paths via rpath
  - Proper linkage of Cocoa, Foundation, CoreGraphics, AppKit frameworks
- **Coordinate System**:
  - macOS CGContext uses bottom-left origin; X11 uses top-left
  - ✅ Handled via CTM transform (`translateBy`/`scaleBy`) in X11BackingBuffer context creation
  - All drawing operations use X11 coordinates directly; transform applied at context level
- **Known Limitations**:
  - Child windows share their top-level's buffer: they are clipped (see CreateWindow) but have
    no contents of their own, so whatever another window uncovers is repainted with the
    background and exposed (clients redraw; a window without background is repainted white
    there, while ClearArea leaves it alone)
  - Top-level windows are painted with their background (pixel, tile; nothing for None or
    ParentRelative) before the NSWindow is shown and after a resize recreates their buffer,
    together with their mapped children (Rust side only; Swift unchanged, not runtime-tested)
  - Glyph cursors (CreateGlyphCursor) map to system NSCursors and keep their system colours
  - Text: GC font mapped to Core Text (bold/italic traits only, no intermediate weights); per-character QueryFont metrics cover BMP rows up to U+33FF; glyphs drawn without kerning/ligatures at whole-pixel advances. Characters missing from the font are drawn and measured with the system cascade list (CTFontCopyDefaultCascadeListForLanguages), then CTFontCreateForString (LastResort excluded); characters no font has draw as the space (default char). Font FFI (`macos_backend_open_font`/`close_font`/`font_metrics`/`font_char_metrics`, `draw_text` image flag) and the font fallback not yet compiled/tested on macOS
  - Plain Copy drawing is antialiased by CoreGraphics; non-Copy functions, plane masks, tiles/stipples
    and clip masks are rendered aliased (exact X11 pixels)
- **Next Steps**: Test with real X11 applications

### Wayland Backend
- **Status**: Implemented, unit-tested, runtime-tested in CI on headless Weston and sway (see the table at the top)
- **Architecture**: `src/backend/wayland.rs` (wayland-client 0.31, pure-Rust protocol
  implementation, no libwayland needed) + `src/backend/softraster.rs` (display-independent
  software rasterizer)
  - Top-level X11 windows become `xdg_toplevel` surfaces; child windows are composited
    into their top-level's buffer (unpainted pixels of background-less children show the parent)
  - Every window/pixmap has a software framebuffer; all drawing ops (rectangles, wide lines
    with caps/joins, polygons, arcs, pie slices, trapezoids with alpha, CopyArea, Put/GetImage
    incl. XY formats, text) are rasterized in software with all 16 GC raster functions
  - Full GC state: plane mask, clip rectangles / clip-mask bitmaps, OnOffDash / DoubleDash
    lines (dash offset, pattern continuous along polylines), Tiled / Stippled /
    OpaqueStippled fills with tile-stipple origin, chord / pie-slice arc mode
  - Override-redirect top-level windows are mapped as `xdg_popup`s of the surface under the
    pointer (or the focused / last toplevel), positioned with `xdg_positioner` from their
    root coordinates
  - Frames are presented through `wl_shm` buffers (up to 3 per window), throttled with
    `wl_surface.frame` callbacks
  - Input: `wl_seat` pointer/keyboard → Button/Motion/Enter/Leave/Key/Focus events
    (keycode = evdev + 8, wheel → buttons 4-7, implicit pointer grab, client-side key repeat);
    keymap from wl_keyboard.keymap (all groups, 4 levels), runtime keymap changes → MappingNotify
  - `xdg_toplevel` configure → ConfigureNotify + Expose, close → DestroyNotify
  - Cursors from the Xcursor theme (`wayland-cursor`), standard cursor font names; bitmap
    cursors (CreateCursor / RecolorCursor) rendered into ARGB `wl_shm` cursor buffers
- **Known Limitations**:
  - Built-in 5x7 bitmap font only (8px advance in a 12+4 cell) for every font name; QueryFont reports its per-character ink extents
  - Window borders are drawn for child windows only (top-level borders belong to the compositor)
  - Top-level window positions are compositor-controlled (X11 x/y ignored)
  - Override-redirect: honoured at CreateWindow only (changing it later via
    ChangeWindowAttributes does not re-map the surface); popups take no input grab and are
    re-created (not repositioned) on move
  - Clipboard bridging (wl_data_device, primary selection) only sees native changes while
    one of our windows has keyboard focus (compositor rule)
  - Keymaps: up to four levels per group; levels 5+ (e.g. `CTRL+ALT` XF86Switch_VT_n,
    level-5 layouts) and the keymap's own key types / actions are not reproduced (XKB
    reports synthesized types); a level with several keysyms (`{ a, b }`) is NoSymbol.
    The XKB modifier indices of the keymap are assumed to be the standard ones (Shift..Mod5)
  - WarpPointer moves the compositor's cursor only where zwp_pointer_constraints_v1 grants a
    lock (pointer over a focused top-level of ours) and the compositor honours the position hint

---

## Tested Applications

Real applications run on the X11 backend (Xvfb `:71` upstream, server
`-display 72 -backend x11`, clients on `:72`; screenshots of the upstream
root inspected, input sent both upstream with `xdotool` on `:71` and
through XTEST with `xdotool` on `:72`):

| Application | Toolkit | Result |
|-------------|---------|--------|
| zenity 4 (`--info`, `--entry`) | GTK 4 / libadwaita | ✅ Renders, typing and clicks work, exit status/output correct. Needs `GSK_RENDERER=cairo`: without GLX, GTK 4 tries Vulkan and the NVIDIA Vulkan driver crashes (same segfault on Xvfb started with `-extension GLX`) |
| gedit 49 | GTK 3 | ✅ Renders (client-side decorations), typing, popover menu, unsaved-changes dialog, quit |
| mousepad | GTK 3 | ✅ Renders, typing, menus, unsaved-changes dialog, quit (`dbus-run-session`: it waits ~25 s for an unavailable portal service, unrelated to X) |
| xfce4-terminal | GTK 3 / VTE | ✅ Renders, shell output, typing through XTEST, exits with the shell |
| xcalc, xclock, xlogo, xeyes, oclock | Xaw / Xt | ✅ Render; xeyes follows the pointer; xeyes, oclock and `xlogo -shape` are shaped (SHAPE) and only take the pointer inside their shape. `xclock -digital -render` drawing its text past the right edge under a locale named like `C.UTF8` is an xclock 1.2.1 bug (identical on Xvfb: such a name is not detected as UTF-8, and `clock_to_utf8()` then measures the whole string as the "head", so the text starts at the right edge); `C.UTF-8`/`en_US.UTF-8` render correctly |
| xedit, xmessage | Xaw | ✅ Render (fonts, borders), typing, buttons |
| xev | Xlib | ✅ Key/button/motion/crossing/expose/property events from upstream input and XTEST |
| xprop, xwininfo | Xlib | ✅ With `-security permissive` (the default window isolation hides other clients' windows, by design) |
| xdotool | XTEST | ✅ mousemove/click/key/type, getmouselocation, getdisplaygeometry; search/getwindowname/windowmove/windowsize need `-security permissive` (isolation) |
| xrandr | RANDR | ✅ Query, `--verbose`, `--listmonitors`, `--listproviders`, `--auto` |
| glxgears | GLX | ✅ Fails cleanly: "couldn't get an RGB, Double-buffered visual" (no GLX extension), exit 1 |

## Testing Status

| Backend | Unit Tests | Integration Tests | Visual Tests | Manual Testing | Notes |
|---------|------------|-------------------|--------------|----------------|-------|
| X11 | 🟡 Basic | 🟡 xcalc works | ✅ Passing | ✅ | All drawing ops working; visual tests validate all shapes |
| Windows | ❌ | ❌ | ✅ Passing | ⏳ Pending | All drawing ops working correctly |
| macOS | ❌ | ❌ | ✅ Passing | ⏳ Pending | All drawing ops working correctly |
| Wayland | 🟡 Rasterizer + backend logic | ✅ Weston + sway (CI) | ✅ Passing (GetImage + compositor screenshot) | ⏳ Pending | `wayland_test.yml`: visual test, X apps, input/keymap, popups, clipboard, close requests, decorations on headless compositors |

### Visual Test Coverage
The visual test (`tests/visual_test.rs`) validates the following operations:
- ✅ PolyFillRectangle (opcode 70) - 6 colored rectangles
- ✅ PolyLine (opcode 65) - zigzag pattern
- ✅ PolyRectangle (opcode 67) - rectangle outlines
- ✅ PolyArc (opcode 68) - semicircle outline
- ✅ PolyFillArc (opcode 71) - pie slice
- ✅ FillPoly (opcode 69) - triangle
- ✅ PolyPoint (opcode 64) - dot grid
- ✅ PolySegment (opcode 66) - X shape
- ✅ OpenFont (opcode 45) - font loading
- ✅ ImageText8 (opcode 76) - text rendering

---

## Priority Roadmap

### Phase 1: Core Window Management ✅ **COMPLETED**
- [x] Create backend stubs for Windows and macOS
- [x] **Windows**: Implement window creation, mapping, configuration
- [x] **macOS**: Implement window creation, mapping, configuration
- [x] **Windows**: Implement basic event handling (expose, configure, mouse, keyboard)
- [x] **macOS**: Implement basic event handling (framework in place)

### Phase 2: Basic Drawing ✅ **COMPLETED**
- [x] **Windows**: Implement GDI drawing operations (rectangles, lines, text)
- [x] **macOS**: Implement Core Graphics drawing operations
- [x] **Both**: Implement pixmap support
- [ ] **Both**: Test with simple X11 applications ⏳ **IN PROGRESS**

### Phase 3: Advanced Features ✅ **COMPLETED**
- [x] **Both**: Enhanced event handling (ButtonRelease, MotionNotify, Focus events) ✅
- [x] **Both**: Arc and polygon drawing operations ✅
- [x] **Both**: Image operations (PutImage, GetImage) ✅
- [x] **macOS**: Improve copy_area() with proper CGImage implementation ✅
- [x] **Both**: Cursor support (standard system cursors) ✅
- [x] **Both**: Window property operations (server-side storage) ✅
- [x] **Both**: Selection/clipboard support (server-side tracking) ✅
- [x] **Both**: Advanced font handling (QueryFont, ListFonts) ✅
- [x] **Both**: Advanced color management (AllocColor, AllocNamedColor) ✅

### Phase 4: Optimization & Testing (Current Phase)
- [ ] Performance profiling
- [ ] Comprehensive testing with various X11 applications
- [ ] Bug fixes and edge cases
- [ ] Documentation

### Phase 5: Wayland Support
- [x] Research and design Wayland backend
- [x] Implement basic Wayland support
- [ ] Test on various compositors

---

## Known Limitations

### Cross-Platform Challenges

1. **Window Hierarchy**
   - X11: Flexible parent/child relationships
   - Windows/macOS: More restricted hierarchies
   - **Impact**: May need to virtualize some hierarchy operations

2. **Coordinate Systems**
   - X11: Origin at top-left, Y increases downward
   - macOS: Origin at bottom-left, Y increases upward
   - **Status**: ✅ Handled via CTM transform in X11BackingBuffer context creation

3. **Event Delivery**
   - X11: Server-side event filtering
   - Windows/macOS: OS-controlled event routing
   - **Impact**: Need to emulate X11 event masks

4. **Colormaps**
   - X11: Flexible colormap system
   - Modern systems: TrueColor assumed
   - **Impact**: Simplify to TrueColor only

5. **Window Grabbing**
   - X11: Server-enforced grabs
   - Windows/macOS: Limited grab support
   - **Impact**: May not support all grab scenarios

---

## Contributing

When implementing new features:
1. Update this document with implementation status
2. Add platform-specific notes and limitations
3. Document Win32/Cocoa API mappings
4. Add test cases for verification

## References

- [X11 Protocol Specification](https://www.x.org/releases/current/doc/xproto/x11protocol.html)
- [Win32 API Documentation](https://docs.microsoft.com/en-us/windows/win32/api/)
- [Cocoa Framework Documentation](https://developer.apple.com/documentation/appkit)
- [Wayland Protocol](https://wayland.freedesktop.org/docs/html/)
