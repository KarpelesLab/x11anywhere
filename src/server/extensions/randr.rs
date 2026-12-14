//! RANDR extension (version 1.6): one screen driven by the backend.
//!
//! The server exposes a single CRTC driving a single output ("default")
//! with one mode matching the backend's screen size, and one provider.
//! Every request of RANDR 1.0 - 1.6 is answered: queries describe that
//! configuration (consistent with the core connection setup), requests that
//! would change it succeed only when they keep the current configuration
//! and otherwise report `Failed` / `BadValue` / `BadMatch` as the protocol
//! prescribes. Output and provider properties, user modes, panning, CRTC
//! transforms, gamma ramps and user-defined monitors are stored so that
//! clients read back what they set. Leases are not supported (CreateLease
//! fails with BadMatch).
//!
//! RRScreenChangeNotify and RRNotify (CrtcChange, OutputChange,
//! OutputProperty) events are sent to the clients that selected them with
//! RRSelectInput; screen size changes come from the backend
//! (`BackendEvent::ScreenChanged`, see `screen_changed`).

use super::wire::{err, error, r16, r32, r8, ri16, Buf};
use super::{atom, queue_to, window_geometry, RANDR_ERROR_BASE, RANDR_EVENT_BASE, RANDR_MAJOR};
use crate::protocol::Atom;
use crate::server::Server;
use std::collections::{BTreeMap, HashMap};

/// The single CRTC
pub const CRTC: u32 = 0x50;
/// The single output
pub const OUTPUT: u32 = 0x60;
/// The mode matching the current screen size
pub const MODE: u32 = 0x70;
/// The single provider
pub const PROVIDER: u32 = 0x80;
/// First id handed out by CreateMode
const FIRST_USER_MODE: u32 = 0x0010_0000;

/// Name of the output (and of its automatic monitor)
const OUTPUT_NAME: &str = "default";
/// Refresh rate reported for the current mode
const REFRESH: u32 = 60;

// Errors (relative to the extension's first error)
const BAD_OUTPUT: u8 = 0;
const BAD_CRTC: u8 = 1;
const BAD_MODE: u8 = 2;
const BAD_PROVIDER: u8 = 3;
const BAD_LEASE: u8 = 4;

// SetConfig status
const STATUS_SUCCESS: u8 = 0;
const STATUS_INVALID_CONFIG_TIME: u8 = 1;
const STATUS_FAILED: u8 = 3;

// RRSelectInput mask bits
const SCREEN_CHANGE_MASK: u16 = 1;
const CRTC_CHANGE_MASK: u16 = 2;
const OUTPUT_CHANGE_MASK: u16 = 4;
const OUTPUT_PROPERTY_MASK: u16 = 8;
const PROVIDER_PROPERTY_MASK: u16 = 32;
const ALL_MASKS: u16 = 0xff;

// RRNotify sub-codes
const NOTIFY_CRTC_CHANGE: u8 = 0;
const NOTIFY_OUTPUT_CHANGE: u8 = 1;
const NOTIFY_OUTPUT_PROPERTY: u8 = 2;
const NOTIFY_PROVIDER_PROPERTY: u8 = 4;

const ROTATE_0: u16 = 1;

/// An output or provider property
#[derive(Debug, Clone, Default)]
struct Property {
    type_: u32,
    format: u8,
    data: Vec<u8>,
    pending: bool,
    range: bool,
    immutable: bool,
    valid: Vec<i32>,
}

/// Mode timings (the wire ModeInfo without id and name length)
#[derive(Debug, Clone, PartialEq, Eq)]
struct ModeInfo {
    width: u16,
    height: u16,
    dot_clock: u32,
    hsync_start: u16,
    hsync_end: u16,
    htotal: u16,
    hskew: u16,
    vsync_start: u16,
    vsync_end: u16,
    vtotal: u16,
    flags: u32,
    name: Vec<u8>,
}

impl ModeInfo {
    /// Timings of a `width` x `height` mode at 60 Hz (CVT-like blanking)
    fn for_size(width: u16, height: u16) -> Self {
        let htotal = width.saturating_add(160);
        let vtotal = height.saturating_add(30);
        ModeInfo {
            width,
            height,
            dot_clock: htotal as u32 * vtotal as u32 * REFRESH,
            hsync_start: width.saturating_add(48),
            hsync_end: width.saturating_add(80),
            htotal,
            hskew: 0,
            vsync_start: height.saturating_add(3),
            vsync_end: height.saturating_add(8),
            vtotal,
            flags: 0,
            name: format!("{}x{}", width, height).into_bytes(),
        }
    }

    fn parse(d: &[u8]) -> (u32, Self, usize) {
        let name_len = r16(d, 26) as usize;
        let mode = ModeInfo {
            width: r16(d, 4),
            height: r16(d, 6),
            dot_clock: r32(d, 8),
            hsync_start: r16(d, 12),
            hsync_end: r16(d, 14),
            htotal: r16(d, 16),
            hskew: r16(d, 18),
            vsync_start: r16(d, 20),
            vsync_end: r16(d, 22),
            vtotal: r16(d, 24),
            flags: r32(d, 28),
            name: Vec::new(),
        };
        (r32(d, 0), mode, name_len)
    }

    fn encode(&self, id: u32, b: &mut Buf) {
        b.u32(id)
            .u16(self.width)
            .u16(self.height)
            .u32(self.dot_clock)
            .u16(self.hsync_start)
            .u16(self.hsync_end)
            .u16(self.htotal)
            .u16(self.hskew)
            .u16(self.vsync_start)
            .u16(self.vsync_end)
            .u16(self.vtotal)
            .u16(self.name.len() as u16)
            .u32(self.flags);
    }
}

/// A monitor defined with SetMonitor
#[derive(Debug, Clone)]
struct Monitor {
    name: u32,
    primary: bool,
    x: i16,
    y: i16,
    width: u16,
    height: u16,
    width_mm: u32,
    height_mm: u32,
    outputs: Vec<u32>,
}

/// CRTC transform: 3x3 FIXED matrix, filter name and parameters
#[derive(Debug, Clone, PartialEq, Eq)]
struct Transform {
    matrix: [u32; 9],
    filter: Vec<u8>,
    params: Vec<u32>,
}

impl Default for Transform {
    fn default() -> Self {
        let one = 0x10000;
        Transform {
            matrix: [one, 0, 0, 0, one, 0, 0, 0, one],
            filter: Vec::new(),
            params: Vec::new(),
        }
    }
}

#[derive(Debug, Default)]
pub struct RandrState {
    /// Window -> client -> RRSelectInput mask
    pub(super) selections: HashMap<u32, HashMap<u32, u16>>,
    /// Primary output (None until a client sets one; the single output is
    /// reported as primary meanwhile)
    primary: Option<u32>,
    output_props: BTreeMap<u32, Property>,
    provider_props: BTreeMap<u32, Property>,
    /// Modes created with CreateMode
    user_modes: BTreeMap<u32, ModeInfo>,
    /// User modes added to the output with AddOutputMode
    output_modes: Vec<u32>,
    next_mode: u32,
    monitors: Vec<Monitor>,
    /// Panning area (left, top, width, height, track x4, border x4)
    panning: [u16; 12],
    transform: Transform,
    /// Gamma ramps (red, green, blue); None = identity
    gamma: Option<Vec<u16>>,
    /// Time of the last configuration change (0 = server start)
    config_time: u32,
    /// Time of the last change made with a RANDR request
    set_time: u32,
    /// Screen size last reported to clients (w, h, mm w, mm h)
    last_screen: Option<(u16, u16, u16, u16)>,
}

impl RandrState {
    /// Whether `id` names a mode created with CreateMode (no lease is
    /// ever created)
    pub(crate) fn id_in_use(&self, id: u32) -> bool {
        self.user_modes.contains_key(&id)
    }

    pub fn client_gone(&mut self, client: u32) {
        for sel in self.selections.values_mut() {
            sel.remove(&client);
        }
        self.selections.retain(|_, s| !s.is_empty());
    }

    pub fn retain_windows<F: Fn(u32) -> bool>(&mut self, alive: F) {
        self.selections.retain(|w, _| alive(*w));
    }
}

/// Current screen size: (width, height, width mm, height mm)
fn screen(server: &Server) -> (u16, u16, u16, u16) {
    let si = server.get_screen_info();
    (si.width, si.height, si.width_mm, si.height_mm)
}

fn current_mode(server: &Server) -> ModeInfo {
    let (w, h, _, _) = screen(server);
    ModeInfo::for_size(w, h)
}

fn root(server: &Server) -> u32 {
    server.root_window().id().get()
}

/// Modes of the output: the current mode, then user modes added to it
fn output_mode_ids(server: &Server) -> Vec<u32> {
    let mut ids = vec![MODE];
    ids.extend(server.ext.randr.output_modes.iter().copied());
    ids
}

fn mode_info(server: &Server, id: u32) -> Option<ModeInfo> {
    if id == MODE {
        Some(current_mode(server))
    } else {
        server.ext.randr.user_modes.get(&id).cloned()
    }
}

fn primary_output(server: &Server) -> u32 {
    server.ext.randr.primary.unwrap_or(OUTPUT)
}

pub fn handle(
    server: &mut Server,
    client: u32,
    minor: u8,
    seq: u16,
    data: &[u8],
    out: &mut Vec<u8>,
) {
    let bad = |code: u8, val: u32| error(code, seq, val, minor as u16, RANDR_MAJOR);
    let bad_rr = |code: u8, val: u32| bad(RANDR_ERROR_BASE + code, val);
    macro_rules! window {
        ($off:expr) => {{
            let w = r32(data, $off);
            if window_geometry(server, w).is_none() {
                return out.extend(bad(err::BAD_WINDOW, w));
            }
            w
        }};
    }
    macro_rules! output {
        ($off:expr) => {{
            let o = r32(data, $off);
            if o != OUTPUT {
                return out.extend(bad_rr(BAD_OUTPUT, o));
            }
        }};
    }
    macro_rules! crtc {
        ($off:expr) => {{
            let c = r32(data, $off);
            if c != CRTC {
                return out.extend(bad_rr(BAD_CRTC, c));
            }
        }};
    }
    macro_rules! provider {
        ($off:expr) => {{
            let p = r32(data, $off);
            if p != PROVIDER {
                return out.extend(bad_rr(BAD_PROVIDER, p));
            }
        }};
    }
    let config_time = server.ext.randr.config_time;
    match minor {
        0 => {
            // QueryVersion: the lower of the client's and ours (1.6)
            let (major, minor_v) = (r32(data, 0), r32(data, 4));
            let (rmaj, rmin) = if major > 1 || (major == 1 && minor_v >= 6) {
                (1, 6)
            } else {
                (1, minor_v)
            };
            let mut b = Buf::reply(0, seq);
            b.u32(rmaj).u32(rmin);
            out.extend(b.finish_reply());
        }
        2 => {
            // SetScreenConfig (1.0): only the current size/rotation/rate
            window!(0);
            let (cfg, size_id, rotation, rate) =
                (r32(data, 8), r16(data, 12), r16(data, 14), r16(data, 16));
            if size_id != 0 {
                return out.extend(bad(err::BAD_VALUE, size_id as u32));
            }
            if rotation != ROTATE_0 {
                return out.extend(bad(err::BAD_VALUE, rotation as u32));
            }
            if rate != 0 && rate as u32 != REFRESH {
                return out.extend(bad(err::BAD_VALUE, rate as u32));
            }
            let status = if cfg != config_time {
                STATUS_INVALID_CONFIG_TIME
            } else {
                STATUS_SUCCESS
            };
            let mut b = Buf::reply(status, seq);
            b.u32(server.ext.randr.set_time)
                .u32(config_time)
                .u32(root(server))
                .u16(0); // subpixel order: unknown
            out.extend(b.finish_reply());
        }
        4 => {
            // SelectInput
            let w = window!(0);
            let mask = r16(data, 4);
            if mask & !ALL_MASKS != 0 {
                return out.extend(bad(err::BAD_VALUE, mask as u32));
            }
            let sel = &mut server.ext.randr.selections;
            if mask == 0 {
                if let Some(s) = sel.get_mut(&w) {
                    s.remove(&client);
                }
                sel.retain(|_, s| !s.is_empty());
            } else {
                sel.entry(w).or_default().insert(client, mask);
            }
        }
        5 => {
            // GetScreenInfo (1.0): one size with one rate
            window!(0);
            let (w, h, mw, mh) = screen(server);
            let mut b = Buf::reply(ROTATE_0 as u8, seq);
            b.u32(root(server))
                .u32(server.ext.randr.set_time)
                .u32(config_time)
                .u16(1) // nSizes
                .u16(0) // sizeID
                .u16(ROTATE_0)
                .u16(REFRESH as u16)
                .u16(2) // nInfo: sizes + rates
                .u16(0);
            b.u16(w).u16(h).u16(mw).u16(mh);
            b.u16(1).u16(REFRESH as u16);
            out.extend(b.finish_reply());
        }
        6 => {
            // GetScreenSizeRange: the screen size is set by the backend
            window!(0);
            let (w, h, _, _) = screen(server);
            let mut b = Buf::reply(0, seq);
            b.u16(w).u16(h).u16(w).u16(h);
            out.extend(b.finish_reply());
        }
        7 => {
            // SetScreenSize: only the current size is in range
            window!(0);
            let (w, h) = (r16(data, 4), r16(data, 6));
            let (cw, ch, _, _) = screen(server);
            if w != cw {
                return out.extend(bad(err::BAD_VALUE, w as u32));
            }
            if h != ch {
                out.extend(bad(err::BAD_VALUE, h as u32))
            }
        }
        8 | 25 => {
            // GetScreenResources / GetScreenResourcesCurrent
            window!(0);
            out.extend(encode_screen_resources(server, seq));
        }
        9 => {
            // GetOutputInfo
            output!(0);
            let (_, _, mw, mh) = screen(server);
            let modes = output_mode_ids(server);
            let mut b = Buf::reply(STATUS_SUCCESS, seq);
            b.u32(server.ext.randr.set_time)
                .u32(CRTC)
                .u32(mw as u32)
                .u32(mh as u32)
                .u8(0) // Connected
                .u8(0) // SubPixelUnknown
                .u16(1) // crtcs
                .u16(modes.len() as u16)
                .u16(1) // preferred
                .u16(0) // clones
                .u16(OUTPUT_NAME.len() as u16);
            b.u32(CRTC);
            for m in modes {
                b.u32(m);
            }
            b.bytes(OUTPUT_NAME.as_bytes());
            out.extend(b.finish_reply());
        }
        10 => {
            output!(0);
            out.extend(list_properties(&server.ext.randr.output_props, seq));
        }
        11 => {
            output!(0);
            out.extend(query_property(
                &server.ext.randr.output_props,
                data,
                seq,
                &bad,
            ));
        }
        12 => {
            output!(0);
            out.extend(configure_property(
                &mut server.ext.randr.output_props,
                data,
                &bad,
            ));
        }
        13 => {
            output!(0);
            let r = change_property(&mut server.ext.randr.output_props, data, &bad);
            finish_property_change(server, r, false, r32(data, 4), out);
        }
        14 => {
            output!(0);
            let r = delete_property(&mut server.ext.randr.output_props, r32(data, 4), &bad);
            finish_property_change(server, r, false, r32(data, 4), out);
        }
        15 => {
            output!(0);
            let (reply, deleted) =
                get_property(&mut server.ext.randr.output_props, data, seq, &bad);
            out.extend(reply);
            if deleted {
                notify_property(server, false, r32(data, 4), true);
            }
        }
        16 => {
            // CreateMode
            window!(0);
            let (_, mut mode, name_len) = ModeInfo::parse(&data[4..]);
            let Some(name) = data.get(36..36 + name_len) else {
                return out.extend(bad(err::BAD_LENGTH, 0));
            };
            if name_len == 0 {
                return out.extend(bad(err::BAD_VALUE, 0));
            }
            mode.name = name.to_vec();
            let st = &mut server.ext.randr;
            let existing = st
                .user_modes
                .iter()
                .find(|(_, m)| **m == mode)
                .map(|(id, _)| *id);
            let id = match existing {
                Some(id) => id,
                None => {
                    let id = FIRST_USER_MODE + st.next_mode;
                    st.next_mode += 1;
                    st.user_modes.insert(id, mode);
                    id
                }
            };
            let mut b = Buf::reply(0, seq);
            b.u32(id);
            out.extend(b.finish_reply());
        }
        17 => {
            // DestroyMode
            let id = r32(data, 0);
            let st = &mut server.ext.randr;
            if id == MODE || st.output_modes.contains(&id) {
                return out.extend(bad(err::BAD_ACCESS, id));
            }
            if st.user_modes.remove(&id).is_none() {
                out.extend(bad_rr(BAD_MODE, id))
            }
        }
        18 | 19 => {
            // AddOutputMode / DeleteOutputMode
            output!(0);
            let id = r32(data, 4);
            if id != MODE && !server.ext.randr.user_modes.contains_key(&id) {
                return out.extend(bad_rr(BAD_MODE, id));
            }
            let st = &mut server.ext.randr;
            if minor == 18 {
                if id != MODE && !st.output_modes.contains(&id) {
                    st.output_modes.push(id);
                }
            } else if id == MODE {
                // The current mode is in use by the CRTC
                out.extend(bad(err::BAD_ACCESS, id))
            } else if let Some(i) = st.output_modes.iter().position(|m| *m == id) {
                st.output_modes.remove(i);
            } else {
                out.extend(bad(err::BAD_MATCH, id))
            }
        }
        20 => {
            // GetCrtcInfo
            crtc!(0);
            let (w, h, _, _) = screen(server);
            let mut b = Buf::reply(STATUS_SUCCESS, seq);
            b.u32(server.ext.randr.set_time)
                .i16(0)
                .i16(0)
                .u16(w)
                .u16(h)
                .u32(MODE)
                .u16(ROTATE_0)
                .u16(ROTATE_0) // supported rotations
                .u16(1)
                .u16(1);
            b.u32(OUTPUT).u32(OUTPUT);
            out.extend(b.finish_reply());
        }
        21 => {
            // SetCrtcConfig: only the current configuration can be set
            crtc!(0);
            let (cfg, x, y, mode, rotation) = (
                r32(data, 8),
                ri16(data, 12),
                ri16(data, 14),
                r32(data, 16),
                r16(data, 20),
            );
            let outputs: Vec<u32> = data[24..]
                .as_chunks::<4>()
                .0
                .iter()
                .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]))
                .collect();
            if let Some(o) = outputs.iter().find(|o| **o != OUTPUT) {
                return out.extend(bad_rr(BAD_OUTPUT, *o));
            }
            if mode != 0 && mode_info(server, mode).is_none() {
                return out.extend(bad_rr(BAD_MODE, mode));
            }
            // Exactly one rotation bit, reflections allowed by the protocol
            if (rotation & 0xf).count_ones() != 1 || rotation & !0x3f != 0 {
                return out.extend(bad(err::BAD_VALUE, rotation as u32));
            }
            if (mode == 0) != outputs.is_empty() {
                return out.extend(bad(err::BAD_MATCH, mode));
            }
            let status = if cfg != config_time {
                STATUS_INVALID_CONFIG_TIME
            } else if mode == MODE && x == 0 && y == 0 && rotation == ROTATE_0 {
                STATUS_SUCCESS
            } else {
                STATUS_FAILED
            };
            if status == STATUS_SUCCESS {
                server.ext.randr.set_time = server.server_time();
            }
            let mut b = Buf::reply(status, seq);
            b.u32(server.ext.randr.set_time);
            out.extend(b.finish_reply());
        }
        22 => {
            // GetCrtcGammaSize
            crtc!(0);
            let mut b = Buf::reply(0, seq);
            b.u16(256);
            out.extend(b.finish_reply());
        }
        23 => {
            // GetCrtcGamma
            crtc!(0);
            let mut b = Buf::reply(0, seq);
            b.u16(256).zeros(22);
            match &server.ext.randr.gamma {
                Some(ramps) => {
                    for v in ramps {
                        b.u16(*v);
                    }
                }
                None => {
                    for _ in 0..3 {
                        for i in 0..256u16 {
                            b.u16((i << 8) | i);
                        }
                    }
                }
            }
            out.extend(b.finish_reply());
        }
        24 => {
            // SetCrtcGamma
            crtc!(0);
            let size = r16(data, 4) as usize;
            if size != 256 {
                return out.extend(bad(err::BAD_VALUE, size as u32));
            }
            let Some(ramps) = data.get(8..8 + 3 * 2 * size) else {
                return out.extend(bad(err::BAD_LENGTH, 0));
            };
            server.ext.randr.gamma = Some(
                ramps
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|c| u16::from_le_bytes([c[0], c[1]]))
                    .collect(),
            );
        }
        26 => {
            // SetCrtcTransform: stored and reported (not applied)
            crtc!(0);
            let mut matrix = [0u32; 9];
            for (i, m) in matrix.iter_mut().enumerate() {
                *m = r32(data, 4 + 4 * i);
            }
            let filter_len = r16(data, 40) as usize;
            let Some(filter) = data.get(44..44 + filter_len) else {
                return out.extend(bad(err::BAD_LENGTH, 0));
            };
            let params_off = 44 + filter_len.div_ceil(4) * 4;
            let params = data
                .get(params_off..)
                .unwrap_or(&[])
                .as_chunks::<4>()
                .0
                .iter()
                .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]))
                .collect();
            let filter = filter.to_vec();
            if !filter.is_empty()
                && !matches!(
                    &filter[..],
                    b"nearest" | b"bilinear" | b"fast" | b"good" | b"best"
                )
            {
                return out.extend(bad(err::BAD_MATCH, 0));
            }
            server.ext.randr.transform = Transform {
                matrix,
                filter,
                params,
            };
        }
        27 => {
            // GetCrtcTransform: pending and current are the stored transform
            crtc!(0);
            let t = server.ext.randr.transform.clone();
            let mut b = Buf::reply(0, seq);
            for m in t.matrix {
                b.u32(m);
            }
            b.u8(1).zeros(3);
            for m in t.matrix {
                b.u32(m);
            }
            b.zeros(4);
            b.u16(t.filter.len() as u16)
                .u16(t.params.len() as u16)
                .u16(t.filter.len() as u16)
                .u16(t.params.len() as u16);
            for _ in 0..2 {
                b.bytes(&t.filter).align4();
                for p in &t.params {
                    b.u32(*p);
                }
            }
            out.extend(b.finish_reply());
        }
        28 => {
            // GetPanning
            crtc!(0);
            let p = server.ext.randr.panning;
            let mut b = Buf::reply(STATUS_SUCCESS, seq);
            b.u32(server.ext.randr.set_time);
            for v in p {
                b.u16(v);
            }
            out.extend(b.finish_reply());
        }
        29 => {
            // SetPanning: disabling it, or panning exactly the CRTC area
            crtc!(0);
            let mut p = [0u16; 12];
            for (i, v) in p.iter_mut().enumerate() {
                *v = r16(data, 8 + 2 * i);
            }
            let (w, h, _, _) = screen(server);
            let (left, top, pw, ph) = (p[0], p[1], p[2], p[3]);
            let status = if (pw == 0 && ph == 0) || (left == 0 && top == 0 && pw == w && ph == h) {
                server.ext.randr.panning = if pw == 0 { [0; 12] } else { p };
                STATUS_SUCCESS
            } else {
                STATUS_FAILED
            };
            let mut b = Buf::reply(status, seq);
            b.u32(server.ext.randr.set_time);
            out.extend(b.finish_reply());
        }
        30 => {
            // SetOutputPrimary
            window!(0);
            let o = r32(data, 4);
            if o != 0 && o != OUTPUT {
                return out.extend(bad_rr(BAD_OUTPUT, o));
            }
            server.ext.randr.primary = Some(o);
        }
        31 => {
            // GetOutputPrimary
            window!(0);
            let mut b = Buf::reply(0, seq);
            b.u32(primary_output(server));
            out.extend(b.finish_reply());
        }
        32 => {
            // GetProviders
            window!(0);
            let mut b = Buf::reply(0, seq);
            b.u32(server.ext.randr.set_time).u16(1).zeros(18);
            b.u32(PROVIDER);
            out.extend(b.finish_reply());
        }
        33 => {
            // GetProviderInfo: no offload / output-source capabilities
            provider!(0);
            let name = b"X11Anywhere";
            let mut b = Buf::reply(STATUS_SUCCESS, seq);
            b.u32(server.ext.randr.set_time)
                .u32(0) // capabilities
                .u16(1)
                .u16(1)
                .u16(0)
                .u16(name.len() as u16)
                .zeros(8);
            b.u32(CRTC).u32(OUTPUT).bytes(name);
            out.extend(b.finish_reply());
        }
        34 | 35 => {
            // SetProviderOffloadSink / SetProviderOutputSource
            provider!(0);
            let other = r32(data, 4);
            if other != 0 && other != PROVIDER {
                return out.extend(bad_rr(BAD_PROVIDER, other));
            }
            // The provider has neither capability
            if other != 0 {
                out.extend(bad(err::BAD_VALUE, other))
            }
        }
        36 => {
            provider!(0);
            out.extend(list_properties(&server.ext.randr.provider_props, seq));
        }
        37 => {
            provider!(0);
            out.extend(query_property(
                &server.ext.randr.provider_props,
                data,
                seq,
                &bad,
            ));
        }
        38 => {
            provider!(0);
            out.extend(configure_property(
                &mut server.ext.randr.provider_props,
                data,
                &bad,
            ));
        }
        39 => {
            provider!(0);
            let r = change_property(&mut server.ext.randr.provider_props, data, &bad);
            finish_property_change(server, r, true, r32(data, 4), out);
        }
        40 => {
            provider!(0);
            let r = delete_property(&mut server.ext.randr.provider_props, r32(data, 4), &bad);
            finish_property_change(server, r, true, r32(data, 4), out);
        }
        41 => {
            provider!(0);
            let (reply, deleted) =
                get_property(&mut server.ext.randr.provider_props, data, seq, &bad);
            out.extend(reply);
            if deleted {
                notify_property(server, true, r32(data, 4), true);
            }
        }
        42 => {
            // GetMonitors
            window!(0);
            out.extend(encode_monitors(server, seq));
        }
        43 => {
            // SetMonitor
            window!(0);
            let m = &data[4..];
            let name = r32(m, 0);
            if server.get_atom_name(Atom(name)).is_none() {
                return out.extend(bad(err::BAD_ATOM, name));
            }
            let n = r16(m, 6) as usize;
            let Some(list) = m.get(24..24 + 4 * n) else {
                return out.extend(bad(err::BAD_LENGTH, 0));
            };
            let outputs: Vec<u32> = list
                .as_chunks::<4>()
                .0
                .iter()
                .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]))
                .collect();
            if let Some(o) = outputs.iter().find(|o| **o != OUTPUT) {
                return out.extend(bad_rr(BAD_OUTPUT, *o));
            }
            let monitor = Monitor {
                name,
                primary: r8(m, 4) != 0,
                x: ri16(m, 8),
                y: ri16(m, 10),
                width: r16(m, 12),
                height: r16(m, 14),
                width_mm: r32(m, 16),
                height_mm: r32(m, 20),
                outputs,
            };
            let st = &mut server.ext.randr;
            if monitor.primary {
                for other in &mut st.monitors {
                    other.primary = false;
                }
            }
            st.monitors.retain(|o| o.name != name);
            st.monitors.push(monitor);
            screen_config_changed(server, false);
        }
        44 => {
            // DeleteMonitor
            window!(0);
            let name = r32(data, 4);
            let st = &mut server.ext.randr;
            let before = st.monitors.len();
            st.monitors.retain(|m| m.name != name);
            if st.monitors.len() == before {
                return out.extend(bad(err::BAD_VALUE, name));
            }
            screen_config_changed(server, false);
        }
        45 => {
            // CreateLease: the CRTC and output are not leasable
            if server.resource_id_in_use(r32(data, 4)) {
                return out.extend(bad(err::BAD_ID_CHOICE, r32(data, 4)));
            }
            window!(0);
            out.extend(bad(err::BAD_MATCH, r32(data, 4)));
        }
        46 => {
            // FreeLease: no lease ever exists
            out.extend(bad_rr(BAD_LEASE, r32(data, 0)));
        }
        _ => out.extend(bad(err::BAD_REQUEST, 0)),
    }
}

fn encode_screen_resources(server: &Server, seq: u16) -> Vec<u8> {
    let mut modes: Vec<(u32, ModeInfo)> = vec![(MODE, current_mode(server))];
    modes.extend(
        server
            .ext
            .randr
            .user_modes
            .iter()
            .map(|(id, m)| (*id, m.clone())),
    );
    let names_len: usize = modes.iter().map(|(_, m)| m.name.len()).sum();
    let mut b = Buf::reply(0, seq);
    b.u32(server.ext.randr.set_time)
        .u32(server.ext.randr.config_time)
        .u16(1)
        .u16(1)
        .u16(modes.len() as u16)
        .u16(names_len as u16)
        .zeros(8);
    b.u32(CRTC).u32(OUTPUT);
    for (id, m) in &modes {
        m.encode(*id, &mut b);
    }
    for (_, m) in &modes {
        b.bytes(&m.name);
    }
    b.finish_reply()
}

fn encode_monitors(server: &mut Server, seq: u16) -> Vec<u8> {
    let (w, h, mw, mh) = screen(server);
    let primary = primary_output(server) == OUTPUT;
    // (monitor, automatic)
    let mut monitors: Vec<(Monitor, bool)> = server
        .ext
        .randr
        .monitors
        .iter()
        .map(|m| (m.clone(), false))
        .collect();
    // The automatic monitor of the output, unless a user monitor covers it
    if !monitors.iter().any(|(m, _)| m.outputs.contains(&OUTPUT)) {
        let any_primary = monitors.iter().any(|(m, _)| m.primary);
        monitors.insert(
            0,
            (
                Monitor {
                    name: atom(server, OUTPUT_NAME),
                    primary: primary && !any_primary,
                    x: 0,
                    y: 0,
                    width: w,
                    height: h,
                    width_mm: mw as u32,
                    height_mm: mh as u32,
                    outputs: vec![OUTPUT],
                },
                true,
            ),
        );
    }
    let n_outputs: usize = monitors.iter().map(|(m, _)| m.outputs.len()).sum();
    let mut b = Buf::reply(0, seq);
    b.u32(server.ext.randr.set_time)
        .u32(monitors.len() as u32)
        .u32(n_outputs as u32)
        .zeros(12);
    for (m, automatic) in &monitors {
        b.u32(m.name)
            .u8(m.primary as u8)
            .u8(*automatic as u8)
            .u16(m.outputs.len() as u16)
            .i16(m.x)
            .i16(m.y)
            .u16(m.width)
            .u16(m.height)
            .u32(m.width_mm)
            .u32(m.height_mm);
        for o in &m.outputs {
            b.u32(*o);
        }
    }
    b.finish_reply()
}

fn list_properties(props: &BTreeMap<u32, Property>, seq: u16) -> Vec<u8> {
    let mut b = Buf::reply(0, seq);
    b.u16(props.len() as u16).zeros(22);
    for a in props.keys() {
        b.u32(*a);
    }
    b.finish_reply()
}

fn query_property(
    props: &BTreeMap<u32, Property>,
    data: &[u8],
    seq: u16,
    bad: &dyn Fn(u8, u32) -> Vec<u8>,
) -> Vec<u8> {
    let atom = r32(data, 4);
    let Some(p) = props.get(&atom) else {
        return bad(err::BAD_NAME, atom);
    };
    let mut b = Buf::reply(0, seq);
    b.u8(p.pending as u8)
        .u8(p.range as u8)
        .u8(p.immutable as u8)
        .zeros(21);
    for v in &p.valid {
        b.i32(*v);
    }
    b.finish_reply()
}

fn configure_property(
    props: &mut BTreeMap<u32, Property>,
    data: &[u8],
    bad: &dyn Fn(u8, u32) -> Vec<u8>,
) -> Vec<u8> {
    let atom = r32(data, 4);
    let (pending, range) = (r8(data, 8) != 0, r8(data, 9) != 0);
    let valid: Vec<i32> = data[12..]
        .as_chunks::<4>()
        .0
        .iter()
        .map(|c| i32::from_le_bytes([c[0], c[1], c[2], c[3]]))
        .collect();
    if range && valid.len() != 2 {
        return bad(err::BAD_MATCH, atom);
    }
    let p = props.entry(atom).or_default();
    if p.immutable {
        return bad(err::BAD_ACCESS, atom);
    }
    p.pending = pending;
    p.range = range;
    p.valid = valid;
    Vec::new()
}

/// Result of a property change: the error to send, or whether a
/// PropertyNotify (deleted = true/false) must be sent
type PropChange = Result<Option<bool>, Vec<u8>>;

fn change_property(
    props: &mut BTreeMap<u32, Property>,
    data: &[u8],
    bad: &dyn Fn(u8, u32) -> Vec<u8>,
) -> PropChange {
    let (atom, type_, format, mode, n) = (
        r32(data, 4),
        r32(data, 8),
        r8(data, 12),
        r8(data, 13),
        r32(data, 16) as usize,
    );
    if !matches!(format, 8 | 16 | 32) {
        return Err(bad(err::BAD_VALUE, format as u32));
    }
    if mode > 2 {
        return Err(bad(err::BAD_VALUE, mode as u32));
    }
    let bytes = n.saturating_mul(format as usize / 8);
    let Some(value) = data.get(20..20usize.saturating_add(bytes)) else {
        return Err(bad(err::BAD_LENGTH, 0));
    };
    let p = props.entry(atom).or_default();
    if p.immutable {
        return Err(bad(err::BAD_ACCESS, atom));
    }
    if !p.valid.is_empty() && format == 32 {
        let ok = |v: i32| {
            if p.range {
                v >= p.valid[0] && v <= p.valid[1]
            } else {
                p.valid.contains(&v)
            }
        };
        if let Some(v) = value
            .as_chunks::<4>()
            .0
            .iter()
            .map(|c| i32::from_le_bytes([c[0], c[1], c[2], c[3]]))
            .find(|v| !ok(*v))
        {
            return Err(bad(err::BAD_VALUE, v as u32));
        }
    }
    let had_value = p.format != 0;
    if mode != 0 && had_value && (p.type_ != type_ || p.format != format) {
        return Err(bad(err::BAD_MATCH, atom));
    }
    p.type_ = type_;
    p.format = format;
    match mode {
        0 => p.data = value.to_vec(),
        1 => {
            let mut d = value.to_vec();
            d.extend_from_slice(&p.data);
            p.data = d;
        }
        _ => p.data.extend_from_slice(value),
    }
    Ok(Some(false))
}

fn delete_property(
    props: &mut BTreeMap<u32, Property>,
    atom: u32,
    bad: &dyn Fn(u8, u32) -> Vec<u8>,
) -> PropChange {
    match props.get(&atom) {
        None => Ok(None),
        Some(p) if p.immutable => Err(bad(err::BAD_ACCESS, atom)),
        Some(_) => {
            props.remove(&atom);
            Ok(Some(true))
        }
    }
}

fn finish_property_change(
    server: &mut Server,
    r: PropChange,
    provider: bool,
    atom: u32,
    out: &mut Vec<u8>,
) {
    match r {
        Err(e) => out.extend(e),
        Ok(Some(deleted)) => notify_property(server, provider, atom, deleted),
        Ok(None) => {}
    }
}

/// GetOutputProperty / GetProviderProperty, with core GetProperty
/// semantics. Returns the reply and whether the property was deleted.
fn get_property(
    props: &mut BTreeMap<u32, Property>,
    data: &[u8],
    seq: u16,
    bad: &dyn Fn(u8, u32) -> Vec<u8>,
) -> (Vec<u8>, bool) {
    let (atom, type_, offset, length, delete) = (
        r32(data, 4),
        r32(data, 8),
        r32(data, 12) as usize,
        r32(data, 16) as usize,
        r8(data, 20) != 0,
    );
    let Some(p) = props.get(&atom).filter(|p| p.format != 0) else {
        let mut b = Buf::reply(0, seq);
        b.u32(0).u32(0).u32(0);
        return (b.finish_reply(), false);
    };
    if type_ != 0 && type_ != p.type_ {
        let mut b = Buf::reply(p.format, seq);
        b.u32(p.type_).u32(p.data.len() as u32).u32(0);
        return (b.finish_reply(), false);
    }
    let start = offset.saturating_mul(4);
    if start > p.data.len() {
        return (bad(err::BAD_VALUE, offset as u32), false);
    }
    let n = (p.data.len() - start).min(length.saturating_mul(4));
    let after = p.data.len() - start - n;
    let unit = p.format as usize / 8;
    let mut b = Buf::reply(p.format, seq);
    b.u32(p.type_)
        .u32(after as u32)
        .u32((n / unit) as u32)
        .zeros(12)
        .bytes(&p.data[start..start + n]);
    let deleted = delete && after == 0 && !p.immutable;
    if deleted {
        props.remove(&atom);
    }
    (b.finish_reply(), deleted)
}

/// Clients that selected `mask` on some window: (window, client)
fn selectors(server: &Server, mask: u16) -> Vec<(u32, u32)> {
    let mut v: Vec<(u32, u32)> = server
        .ext
        .randr
        .selections
        .iter()
        .flat_map(|(w, s)| {
            s.iter()
                .filter(move |(_, m)| **m & mask != 0)
                .map(move |(c, _)| (*w, *c))
        })
        .collect();
    v.sort_unstable();
    v
}

fn notify_property(server: &mut Server, provider: bool, atom: u32, deleted: bool) {
    let (mask, code, id) = if provider {
        (PROVIDER_PROPERTY_MASK, NOTIFY_PROVIDER_PROPERTY, PROVIDER)
    } else {
        (OUTPUT_PROPERTY_MASK, NOTIFY_OUTPUT_PROPERTY, OUTPUT)
    };
    let time = server.server_time();
    for (window, client) in selectors(server, mask) {
        let mut b = Buf::new();
        b.u8(RANDR_EVENT_BASE + 1)
            .u8(code)
            .u16(0)
            .u32(window)
            .u32(id)
            .u32(atom)
            .u32(time)
            .u8(deleted as u8);
        queue_to(server, client, b.finish_event());
    }
}

/// The screen configuration changed (size from the backend, or monitors):
/// bump the configuration time and send RRScreenChangeNotify and RRNotify
/// CrtcChange / OutputChange to the selecting clients.
fn screen_config_changed(server: &mut Server, size_changed: bool) {
    let time = server.server_time();
    server.ext.randr.set_time = time;
    if size_changed {
        server.ext.randr.config_time = time;
    }
    let (w, h, mw, mh) = screen(server);
    let root = root(server);
    let config_time = server.ext.randr.config_time;
    for (window, client) in selectors(server, SCREEN_CHANGE_MASK) {
        let mut b = Buf::new();
        b.u8(RANDR_EVENT_BASE)
            .u8(ROTATE_0 as u8)
            .u16(0)
            .u32(time)
            .u32(config_time)
            .u32(root)
            .u32(window)
            .u16(0) // size id
            .u16(0) // subpixel order
            .u16(w)
            .u16(h)
            .u16(mw)
            .u16(mh);
        queue_to(server, client, b.finish_event());
    }
    for (window, client) in selectors(server, CRTC_CHANGE_MASK) {
        let mut b = Buf::new();
        b.u8(RANDR_EVENT_BASE + 1)
            .u8(NOTIFY_CRTC_CHANGE)
            .u16(0)
            .u32(time)
            .u32(window)
            .u32(CRTC)
            .u32(MODE)
            .u16(ROTATE_0)
            .u16(0)
            .i16(0)
            .i16(0)
            .u16(w)
            .u16(h);
        queue_to(server, client, b.finish_event());
    }
    for (window, client) in selectors(server, OUTPUT_CHANGE_MASK) {
        let mut b = Buf::new();
        b.u8(RANDR_EVENT_BASE + 1)
            .u8(NOTIFY_OUTPUT_CHANGE)
            .u16(0)
            .u32(time)
            .u32(config_time)
            .u32(window)
            .u32(OUTPUT)
            .u32(CRTC)
            .u32(MODE)
            .u16(ROTATE_0)
            .u8(0) // Connected
            .u8(0); // SubPixelUnknown
        queue_to(server, client, b.finish_event());
    }
}

/// Called when the backend reports a new screen size: sends the RANDR
/// notifications if the size differs from the last one clients saw.
pub fn screen_changed(server: &mut Server) {
    let now = screen(server);
    let last = *server.ext.randr.last_screen.get_or_insert(now);
    if last == now {
        return;
    }
    server.ext.randr.last_screen = Some(now);
    // The panning area no longer matches the CRTC
    server.ext.randr.panning = [0; 12];
    screen_config_changed(server, true);
}

/// Remember the screen size clients see at startup
pub fn init(server: &mut Server) {
    let now = screen(server);
    server.ext.randr.last_screen = Some(now);
}
