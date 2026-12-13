//! COMPOSITE extension (version 0.4), server-side redirection.
//!
//! Redirection is tracked per window (RedirectWindow) and per parent
//! (RedirectSubwindows), Automatic or Manual, with the X.Org access rules:
//! only one client may redirect a window manually, and unredirecting what
//! was not redirected is BadValue. Redirected windows keep being shown by
//! the backend (native windows are not moved off-screen): automatic
//! redirection therefore looks exactly as specified, and manual
//! redirection additionally keeps showing the window (a compositing
//! manager painting into the overlay window paints over it).
//!
//! NameWindowPixmap creates a real pixmap holding the window's contents
//! (interior read back from the backend with `get_image`, border filled
//! with the border pixel). The pixmap stays linked to the window while
//! both exist, and is refreshed from the window whenever a core or RENDER
//! request reads it, so a compositing manager always sees current
//! contents. GetOverlayWindow returns a real InputOutput window: a mapped,
//! override-redirect, screen-sized child of the root without background,
//! destroyed once every client released it.

use super::wire::{err, error, r32, r8, Buf};
use super::COMPOSITE_MAJOR;
use crate::backend::{BackendDrawable, BackendGC};
use crate::protocol::{Window, WindowClass};
use crate::server::Server;
use std::collections::{BTreeSet, HashMap};

const AUTOMATIC: u8 = 0;
const MANUAL: u8 = 1;

#[derive(Debug, Default)]
pub struct CompositeState {
    /// (window, subwindows?) -> clients and their update mode
    redirects: HashMap<(u32, bool), Vec<(u32, u8)>>,
    /// Named pixmap -> window whose contents it holds
    named: HashMap<u32, u32>,
    /// Overlay window and the clients holding it
    overlay: Option<u32>,
    overlay_clients: BTreeSet<u32>,
}

impl CompositeState {
    /// Whether a window is redirected, by itself or by its parent
    pub fn redirected(&self, window: u32, parent: Option<u32>) -> bool {
        self.redirects.contains_key(&(window, false))
            || parent.is_some_and(|p| self.redirects.contains_key(&(p, true)))
    }

    pub fn pixmap_freed(&mut self, pixmap: u32) {
        self.named.remove(&pixmap);
    }

    pub fn retain_windows<F: Fn(u32) -> bool>(&mut self, alive: F) {
        self.redirects.retain(|(w, _), _| alive(*w));
        self.named.retain(|_, w| alive(*w));
        if self.overlay.is_some_and(|o| !alive(o)) {
            self.overlay = None;
            self.overlay_clients.clear();
        }
    }

    /// Whether `pixmap` is a named window pixmap
    pub fn is_named(&self, pixmap: u32) -> bool {
        self.named.contains_key(&pixmap)
    }
}

/// Release the redirections and the overlay hold of a disconnected client
pub fn client_gone(server: &mut Server, client: u32) {
    let st = &mut server.ext.composite;
    for v in st.redirects.values_mut() {
        v.retain(|(c, _)| *c != client);
    }
    st.redirects.retain(|_, v| !v.is_empty());
    release_overlay(server, client);
}

fn release_overlay(server: &mut Server, client: u32) {
    let st = &mut server.ext.composite;
    if !st.overlay_clients.remove(&client) || !st.overlay_clients.is_empty() {
        return;
    }
    if let Some(overlay) = st.overlay.take() {
        if let Err(e) = server.destroy_window(Window::new(overlay)) {
            log::warn!("COMPOSITE: failed to destroy the overlay window: {}", e);
        }
    }
}

/// Copy the window's current contents (border included) into its named
/// pixmap
pub fn refresh(server: &mut Server, pixmap: u32) {
    let Some(&window) = server.ext.composite.named.get(&pixmap) else {
        return;
    };
    let (Some(info), Some(&native), Some(&dst)) = (
        server.window_info.get(&Window::new(window)),
        server.windows.get(&Window::new(window)),
        server.pixmaps.get(&pixmap),
    ) else {
        return;
    };
    let (w, h, bw) = (info.width, info.height, info.border_width);
    let border = info.border_pixel.unwrap_or(0);
    let (pw, ph) = (w as usize + 2 * bw as usize, h as usize + 2 * bw as usize);
    let image = server
        .backend
        .get_image(BackendDrawable::Window(native), 0, 0, w, h, !0, 2);
    let mut out = vec![0u8; pw * ph * 4];
    for px in out.as_chunks_mut::<4>().0 {
        *px = (border & 0xff_ffff).to_le_bytes();
    }
    match image {
        Ok((_, _, data)) if data.len() >= w as usize * h as usize * 4 => {
            let stride = data.len() / h.max(1) as usize;
            for y in 0..h as usize {
                let src = &data[y * stride..y * stride + w as usize * 4];
                let o = ((y + bw as usize) * pw + bw as usize) * 4;
                out[o..o + w as usize * 4].copy_from_slice(src);
            }
        }
        Ok(_) => {}
        Err(e) => log::debug!("COMPOSITE: cannot read window 0x{:x}: {}", window, e),
    }
    let gc = BackendGC::default();
    if let Err(e) = server.backend.put_image(
        BackendDrawable::Pixmap(dst),
        &gc,
        pw as u16,
        ph as u16,
        0,
        0,
        24,
        2,
        &out,
    ) {
        log::debug!("COMPOSITE: cannot write pixmap 0x{:x}: {}", pixmap, e);
    }
}

/// Before a core request: refresh the named pixmaps it references
pub fn before_core_request(server: &mut Server, data: &[u8]) {
    if server.ext.composite.named.is_empty() {
        return;
    }
    let mut ids: Vec<u32> = data
        .as_chunks::<4>()
        .0
        .iter()
        .map(|w| u32::from_le_bytes(*w))
        .filter(|id| server.ext.composite.is_named(*id))
        .collect();
    ids.sort_unstable();
    ids.dedup();
    for id in ids {
        refresh(server, id);
    }
}

fn get_overlay(server: &mut Server, client: u32) -> u32 {
    if let Some(o) = server.ext.composite.overlay {
        server.ext.composite.overlay_clients.insert(client);
        return o;
    }
    let id = server.allocate_id();
    let root = server.root_window();
    let si = server.get_screen_info();
    let attrs = crate::server::dispatch::WindowAttributes {
        override_redirect: Some(true),
        ..Default::default()
    };
    let created = server
        .create_window(
            0,
            Window::new(id),
            root,
            0,
            0,
            si.width,
            si.height,
            0,
            WindowClass::InputOutput,
            si.root_visual,
            &attrs,
        )
        .and_then(|_| server.map_window(Window::new(id), 0));
    if let Err(e) = created {
        log::warn!("COMPOSITE: failed to create the overlay window: {}", e);
    }
    server.ext.composite.overlay = Some(id);
    server.ext.composite.overlay_clients.insert(client);
    id
}

/// Handle a COMPOSITE request (except CreateRegionFromBorderClip, handled
/// with XFIXES). Replies/errors are appended to `out`.
pub fn handle(
    server: &mut Server,
    client: u32,
    minor: u8,
    seq: u16,
    data: &[u8],
    out: &mut Vec<u8>,
) {
    let bad = |code: u8, val: u32| error(code, seq, val, minor as u16, COMPOSITE_MAJOR);
    let root = server.root_window().id().get();
    let exists = |s: &Server, w: u32| w == root || s.window_info.contains_key(&Window::new(w));
    match minor {
        0 => {
            // QueryVersion
            let mut b = Buf::reply(0, seq);
            b.u32(0).u32(4);
            out.extend(b.finish_reply());
        }
        1..=4 => {
            // Redirect/Unredirect Window/Subwindows: window, update
            let (window, update) = (r32(data, 0), r8(data, 4));
            if !exists(server, window) {
                return out.extend(bad(err::BAD_WINDOW, window));
            }
            if update > MANUAL {
                return out.extend(bad(err::BAD_VALUE, update as u32));
            }
            let sub = minor == 2 || minor == 4;
            if !sub && window == root {
                return out.extend(bad(err::BAD_MATCH, window));
            }
            let list = server
                .ext
                .composite
                .redirects
                .entry((window, sub))
                .or_default();
            if minor <= 2 {
                let manual_taken = list.iter().any(|(c, u)| *u == MANUAL && *c != client);
                if list.iter().any(|(c, _)| *c == client) || (update == MANUAL && manual_taken) {
                    let empty = list.is_empty();
                    if empty {
                        server.ext.composite.redirects.remove(&(window, sub));
                    }
                    return out.extend(bad(err::BAD_ACCESS, window));
                }
                list.push((client, update));
            } else {
                let before = list.len();
                list.retain(|&(c, u)| !(c == client && u == update));
                let removed = list.len() != before;
                if list.is_empty() {
                    server.ext.composite.redirects.remove(&(window, sub));
                }
                if !removed {
                    out.extend(bad(err::BAD_VALUE, window));
                }
            }
        }
        6 => {
            // NameWindowPixmap: window, pixmap
            let (window, pixmap) = (r32(data, 0), r32(data, 4));
            let Some(info) = server.window_info.get(&Window::new(window)) else {
                return out.extend(bad(err::BAD_WINDOW, window));
            };
            let parent = info.parent.id().get();
            let (w, h, bw) = (info.width, info.height, info.border_width);
            if !server.is_viewable(Window::new(window))
                || !server.ext.composite.redirected(window, Some(parent))
            {
                return out.extend(bad(err::BAD_MATCH, window));
            }
            if pixmap == 0 || server.pixmaps.contains_key(&pixmap) {
                return out.extend(bad(err::BAD_ID_CHOICE, pixmap));
            }
            let (pw, ph) = (w + 2 * bw, h + 2 * bw);
            if let Err(e) = server.create_pixmap(pixmap, pw.max(1), ph.max(1), 24) {
                log::warn!("COMPOSITE: NameWindowPixmap failed: {}", e);
                return out.extend(bad(err::BAD_ALLOC, pixmap));
            }
            server.track_pixmap(client, pixmap);
            server.ext.composite.named.insert(pixmap, window);
            refresh(server, pixmap);
        }
        7 => {
            // GetOverlayWindow
            let window = r32(data, 0);
            if !exists(server, window) {
                return out.extend(bad(err::BAD_WINDOW, window));
            }
            let overlay = get_overlay(server, client);
            let mut b = Buf::reply(0, seq);
            b.u32(overlay);
            out.extend(b.finish_reply());
        }
        8 => {
            // ReleaseOverlayWindow
            let window = r32(data, 0);
            if !exists(server, window) {
                return out.extend(bad(err::BAD_WINDOW, window));
            }
            release_overlay(server, client);
        }
        _ => out.extend(bad(err::BAD_REQUEST, 0)),
    }
}
