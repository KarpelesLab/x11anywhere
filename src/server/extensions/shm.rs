//! MIT-SHM extension (version 1.2).
//!
//! Segments are System V shared memory attached with `shmat` (Attach) or
//! file descriptors passed over the Unix socket and mapped with `mmap`
//! (AttachFd, CreateSegment). Image data is copied between the segment and
//! the backend for PutImage and GetImage.
//!
//! Shared pixmaps (ShmCreatePixmap) are supported although the backend owns
//! pixmap storage: the server keeps the pixmap and its segment in sync.
//! Before a request reads or draws with a shared pixmap, changed segment
//! contents are uploaded to the backend pixmap; after a request draws into
//! one, the pixmap is read back into the segment. A shadow copy of the last
//! synchronized contents avoids redundant uploads. Unavailable on non-Unix
//! systems.

use super::damage;
use super::region::Rect;
use super::wire::{err, error, r16, r32, r8, ri16, Buf};
use super::{drawable_geometry, queue_to, SHM_ERROR_BASE, SHM_EVENT_BASE, SHM_MAJOR};
use crate::protocol::GContext;
use crate::server::Server;
use std::collections::HashMap;
#[cfg(unix)]
use std::collections::VecDeque;
#[cfg(unix)]
use std::os::fd::OwnedFd;
use std::sync::Arc;

/// How a segment is mapped into the server
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mapping {
    /// System V segment (shmat / shmdt)
    SysV,
    /// mmap of a passed file descriptor (munmap)
    Mmap,
}

/// An attached segment. Unmapped when the last reference (the segment id
/// or a shared pixmap using it) is dropped.
#[derive(Debug)]
pub struct Segment {
    addr: usize,
    pub size: usize,
    pub read_only: bool,
    pub client: u32,
    mapping: Mapping,
}

impl Segment {
    /// Copy `len` bytes at `offset` out of the segment.
    fn read(&self, offset: usize, len: usize) -> Option<Vec<u8>> {
        if offset.checked_add(len)? > self.size {
            return None;
        }
        let mut v = vec![0u8; len];
        // SAFETY: the range is within the mapping of `size` bytes, which
        // stays mapped while `self` is alive.
        unsafe {
            std::ptr::copy_nonoverlapping((self.addr + offset) as *const u8, v.as_mut_ptr(), len)
        };
        Some(v)
    }

    /// Does the segment hold exactly `data` at `offset`?
    fn equals(&self, offset: usize, data: &[u8]) -> bool {
        if offset.checked_add(data.len()).is_none_or(|e| e > self.size) {
            return false;
        }
        // SAFETY: bounds checked above; the mapping outlives `self`.
        let mem =
            unsafe { std::slice::from_raw_parts((self.addr + offset) as *const u8, data.len()) };
        mem == data
    }

    /// Copy `data` into the segment at `offset`.
    fn write(&self, offset: usize, data: &[u8]) -> bool {
        if self.read_only || offset.checked_add(data.len()).is_none_or(|e| e > self.size) {
            return false;
        }
        // SAFETY: bounds checked above, mapping is writable (not read-only).
        unsafe {
            std::ptr::copy_nonoverlapping(
                data.as_ptr(),
                (self.addr + offset) as *mut u8,
                data.len(),
            )
        };
        true
    }
}

impl Drop for Segment {
    fn drop(&mut self) {
        match self.mapping {
            Mapping::SysV => sys::detach(self.addr),
            Mapping::Mmap => sys::unmap(self.addr, self.size),
        }
    }
}

/// A pixmap created with ShmCreatePixmap: its contents live in a segment
#[derive(Debug)]
pub struct ShmPixmap {
    seg: Arc<Segment>,
    offset: usize,
    width: u16,
    height: u16,
    depth: u8,
    client: u32,
    /// Contents last exchanged between the segment and the backend pixmap
    shadow: Vec<u8>,
}

impl ShmPixmap {
    /// Size of the pixmap image (ZPixmap, 32-bit scanline pad)
    fn len(&self) -> usize {
        stride(self.width as usize, bits_per_pixel(self.depth)) * self.height as usize
    }
}

#[derive(Debug, Default)]
pub struct ShmState {
    segs: HashMap<u32, Arc<Segment>>,
    /// Shared pixmaps by pixmap id
    pixmaps: HashMap<u32, ShmPixmap>,
    /// Descriptors received from each client, oldest first
    #[cfg(unix)]
    received_fds: HashMap<u32, VecDeque<OwnedFd>>,
    /// Descriptors to send to each client with its next reply
    #[cfg(unix)]
    outgoing_fds: HashMap<u32, Vec<OwnedFd>>,
}

impl ShmState {
    /// Whether `id` names a segment
    pub(crate) fn id_in_use(&self, id: u32) -> bool {
        self.segs.contains_key(&id)
    }

    pub fn client_gone(&mut self, client: u32) {
        self.segs.retain(|_, s| s.client != client);
        self.pixmaps.retain(|_, p| p.client != client);
        #[cfg(unix)]
        {
            self.received_fds.remove(&client);
            self.outgoing_fds.remove(&client);
        }
    }

    pub fn segs_is_empty(&self) -> bool {
        self.segs.is_empty()
    }

    /// Is `pixmap` a shared (segment-backed) pixmap?
    pub fn is_shared_pixmap(&self, pixmap: u32) -> bool {
        self.pixmaps.contains_key(&pixmap)
    }

    /// Last synchronized contents of a shared pixmap (tests, diagnostics)
    pub fn shared_pixmap_shadow(&self, pixmap: u32) -> Option<&[u8]> {
        self.pixmaps.get(&pixmap).map(|p| p.shadow.as_slice())
    }

    pub fn has_shared_pixmaps(&self) -> bool {
        !self.pixmaps.is_empty()
    }

    /// A pixmap was freed
    pub fn pixmap_freed(&mut self, pixmap: u32) {
        self.pixmaps.remove(&pixmap);
    }

    /// Queue descriptors received from a client
    #[cfg(unix)]
    pub fn push_fds(&mut self, client: u32, fds: Vec<OwnedFd>) {
        self.received_fds.entry(client).or_default().extend(fds);
    }

    /// Descriptors to send with the reply just produced for `client`
    #[cfg(unix)]
    pub fn take_outgoing_fds(&mut self, client: u32) -> Vec<OwnedFd> {
        self.outgoing_fds.remove(&client).unwrap_or_default()
    }

    #[cfg(unix)]
    fn pop_fd(&mut self, client: u32) -> Option<OwnedFd> {
        self.received_fds.get_mut(&client)?.pop_front()
    }
}

#[cfg(unix)]
mod sys {
    use std::os::fd::{AsRawFd, OwnedFd};

    /// Attach a SysV segment. Returns (address, size) or an X error code.
    pub fn attach(shmid: u32, read_only: bool) -> Result<(usize, usize), u8> {
        // SAFETY: plain libc calls; `ds` is a valid out-parameter.
        unsafe {
            let mut ds: libc::shmid_ds = std::mem::zeroed();
            if libc::shmctl(shmid as libc::c_int, libc::IPC_STAT, &mut ds) != 0 {
                return Err(super::err::BAD_ACCESS);
            }
            // Client credentials are not available to the extension, so allow
            // segments that are world-accessible or owned by the server's user
            // (the usual case for local clients).
            let mode = ds.shm_perm.mode as u32;
            let need = if read_only { 0o4 } else { 0o6 };
            let euid = libc::geteuid();
            let owner = ds.shm_perm.uid == euid || ds.shm_perm.cuid == euid;
            let allowed = euid == 0 || mode & need == need || (owner && (mode >> 6) & need == need);
            if !allowed {
                return Err(super::err::BAD_ACCESS);
            }
            let flags = if read_only { libc::SHM_RDONLY } else { 0 };
            let addr = libc::shmat(shmid as libc::c_int, std::ptr::null(), flags);
            if addr as isize == -1 {
                return Err(super::err::BAD_ACCESS);
            }
            Ok((addr as usize, ds.shm_segsz as usize))
        }
    }

    pub fn detach(addr: usize) {
        // SAFETY: `addr` was returned by shmat and is detached once.
        unsafe {
            libc::shmdt(addr as *const libc::c_void);
        }
    }

    /// Map a passed descriptor (its whole size, shared). Returns
    /// (address, size) or an X error code (Xorg's ShmAttachFd checks).
    pub fn map_fd(fd: &OwnedFd, read_only: bool) -> Result<(usize, usize), u8> {
        let size = std::fs::File::from(fd.try_clone().map_err(|_| super::err::BAD_MATCH)?)
            .metadata()
            .map(|m| m.len() as usize)
            .map_err(|_| super::err::BAD_MATCH)?;
        if size == 0 {
            return Err(super::err::BAD_MATCH);
        }
        map(fd, size, read_only).ok_or(super::err::BAD_ACCESS)
    }

    fn map(fd: &OwnedFd, size: usize, read_only: bool) -> Option<(usize, usize)> {
        let prot = if read_only {
            libc::PROT_READ
        } else {
            libc::PROT_READ | libc::PROT_WRITE
        };
        // SAFETY: mapping a valid descriptor; the result is checked.
        let addr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                size,
                prot,
                libc::MAP_SHARED,
                fd.as_raw_fd(),
                0,
            )
        };
        (addr != libc::MAP_FAILED).then_some((addr as usize, size))
    }

    pub fn unmap(addr: usize, size: usize) {
        // SAFETY: `addr`/`size` describe a mapping made by `map`, unmapped once.
        unsafe {
            libc::munmap(addr as *mut libc::c_void, size);
        }
    }

    /// Create an anonymous shared memory file of `size` bytes and map it
    /// read-write. Returns the descriptor and (address, size).
    pub fn create_segment(size: usize) -> std::io::Result<(OwnedFd, usize)> {
        let fd = anonymous_file()?;
        std::fs::File::from(fd.try_clone()?).set_len(size as u64)?;
        let (addr, _) = map(&fd, size, false).ok_or_else(std::io::Error::last_os_error)?;
        Ok((fd, addr))
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn anonymous_file() -> std::io::Result<OwnedFd> {
        use std::os::fd::FromRawFd;
        // SAFETY: memfd_create with a static name; the result is checked.
        let fd = unsafe { libc::memfd_create(c"x11anywhere-shm".as_ptr(), libc::MFD_CLOEXEC) };
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: memfd_create returned a new descriptor we own.
        Ok(unsafe { OwnedFd::from_raw_fd(fd) })
    }

    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    fn anonymous_file() -> std::io::Result<OwnedFd> {
        use std::sync::atomic::{AtomicU32, Ordering};
        static COUNTER: AtomicU32 = AtomicU32::new(0);
        let path = std::env::temp_dir().join(format!(
            "x11anywhere-shm-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&path)?;
        std::fs::remove_file(&path)?;
        Ok(file.into())
    }

    pub fn ids() -> (u16, u16) {
        // SAFETY: trivial libc getters.
        unsafe { (libc::geteuid() as u16, libc::getegid() as u16) }
    }
}

#[cfg(not(unix))]
mod sys {
    pub fn attach(_shmid: u32, _read_only: bool) -> Result<(usize, usize), u8> {
        Err(super::err::BAD_IMPLEMENTATION)
    }
    pub fn detach(_addr: usize) {}
    pub fn unmap(_addr: usize, _size: usize) {}
    pub fn ids() -> (u16, u16) {
        (0, 0)
    }
}

pub fn encode_query_version(seq: u16) -> Vec<u8> {
    let (uid, gid) = sys::ids();
    let mut b = Buf::reply(1, seq); // sharedPixmaps = True
    b.u16(1).u16(2).u16(uid).u16(gid).u8(2); // version 1.2, ZPixmap
    b.finish_reply()
}

/// Upload the segment contents of a shared pixmap to the backend pixmap
/// if they changed since the last synchronization.
pub fn sync_in(server: &mut Server, pixmap: u32) {
    let Some(&backend_id) = server.pixmaps.get(&pixmap) else {
        return;
    };
    let Some(sp) = server.ext.shm.pixmaps.get(&pixmap) else {
        return;
    };
    let len = sp.len();
    if sp.shadow.len() == len && sp.seg.equals(sp.offset, &sp.shadow) {
        return;
    }
    let Some(pixels) = sp.seg.read(sp.offset, len) else {
        return;
    };
    let (w, h, depth) = (sp.width, sp.height, sp.depth);
    let gc = crate::backend::BackendGC::default();
    let target = crate::backend::BackendDrawable::Pixmap(backend_id);
    if let Err(e) = server
        .backend
        .put_image(target, &gc, w, h, 0, 0, depth, 2, &pixels)
    {
        log::warn!("MIT-SHM: shared pixmap upload failed: {}", e);
        return;
    }
    super::render::shm_uploaded(server, pixmap, &pixels);
    if let Some(sp) = server.ext.shm.pixmaps.get_mut(&pixmap) {
        sp.shadow = pixels;
    }
}

/// Read a shared pixmap back from the backend into its segment (after it
/// was drawn to).
pub fn sync_out(server: &mut Server, pixmap: u32) {
    let Some(&backend_id) = server.pixmaps.get(&pixmap) else {
        return;
    };
    let Some(sp) = server.ext.shm.pixmaps.get(&pixmap) else {
        return;
    };
    let (w, h, len) = (sp.width, sp.height, sp.len());
    let target = crate::backend::BackendDrawable::Pixmap(backend_id);
    let pixels = match server.backend.get_image(target, 0, 0, w, h, u32::MAX, 2) {
        Ok((_, _, pixels)) if pixels.len() == len => pixels,
        Ok((_, _, pixels)) => {
            log::warn!(
                "MIT-SHM: shared pixmap read back {} bytes, expected {}",
                pixels.len(),
                len
            );
            return;
        }
        Err(e) => {
            log::warn!("MIT-SHM: shared pixmap read back failed: {}", e);
            return;
        }
    };
    let pixels = super::render::shm_readback(server, pixmap, pixels);
    let sp = server.ext.shm.pixmaps.get_mut(&pixmap).unwrap();
    if !sp.seg.read_only {
        sp.seg.write(sp.offset, &pixels);
    }
    sp.shadow = pixels;
}

/// Before a core request: upload every shared pixmap it references (any
/// aligned 32-bit word equal to a shared pixmap id, plus the tile,
/// stipple and clip mask of the GC of drawing requests).
pub fn before_core_request(server: &mut Server, opcode: u8, data: &[u8]) {
    if server.ext.shm.pixmaps.is_empty() {
        return;
    }
    let mut ids: Vec<u32> = data
        .as_chunks::<4>()
        .0
        .iter()
        .map(|w| u32::from_le_bytes(*w))
        .filter(|id| server.ext.shm.pixmaps.contains_key(id))
        .collect();
    let gc_offset = match opcode {
        62 | 63 => Some(8),
        60..=77 => Some(4),
        _ => None,
    };
    if let Some(gc) = gc_offset.and_then(|o| server.gcs.get(&GContext::new(r32(data, o)))) {
        let used: Vec<usize> = [gc.tile, gc.stipple, gc.clip_mask]
            .into_iter()
            .flatten()
            .collect();
        ids.extend(
            server
                .ext
                .shm
                .pixmaps
                .keys()
                .filter(|p| server.pixmaps.get(p).is_some_and(|b| used.contains(b))),
        );
    }
    ids.sort_unstable();
    ids.dedup();
    for id in ids {
        sync_in(server, id);
    }
}

/// After a core request: write back a shared pixmap it drew into.
pub fn after_core_request(server: &mut Server, opcode: u8, data: &[u8]) {
    if server.ext.shm.pixmaps.is_empty() {
        return;
    }
    let target = match opcode {
        62 | 63 => r32(data, 4),
        64..=72 | 74..=77 => r32(data, 0),
        _ => return,
    };
    if server.ext.shm.pixmaps.contains_key(&target) {
        sync_out(server, target);
    }
}

pub fn encode_completion(drawable: u32, minor: u16, shmseg: u32, offset: u32) -> Vec<u8> {
    let mut b = Buf::new();
    b.u8(SHM_EVENT_BASE)
        .u8(0)
        .u16(0)
        .u32(drawable)
        .u16(minor)
        .u8(SHM_MAJOR)
        .u8(0)
        .u32(shmseg)
        .u32(offset);
    b.finish_event()
}

/// Bits per pixel for a ZPixmap of the given depth.
pub fn bits_per_pixel(depth: u8) -> usize {
    match depth {
        1 => 1,
        2..=8 => 8,
        9..=16 => 16,
        _ => 32,
    }
}

/// Bytes per scanline (padded to 32 bits) for `width` pixels at `bpp`.
pub fn stride(width: usize, bpp: usize) -> usize {
    (width * bpp).div_ceil(32) * 4
}

/// Extract a sub-image from a full image laid out as `planes` planes of
/// `total_h` rows of `src_stride` bytes. Output rows are padded to 32 bits.
#[allow(clippy::too_many_arguments)]
pub fn extract(
    img: &[u8],
    bpp: usize,
    planes: usize,
    src_stride: usize,
    total_h: usize,
    sx: usize,
    sy: usize,
    w: usize,
    h: usize,
) -> Vec<u8> {
    let dst_stride = stride(w, bpp);
    let mut out = vec![0u8; dst_stride * h * planes];
    for p in 0..planes {
        for row in 0..h {
            let src_row = p * src_stride * total_h + (sy + row) * src_stride;
            let dst_row = p * dst_stride * h + row * dst_stride;
            if bpp >= 8 {
                let bytes = bpp / 8;
                let s = src_row + sx * bytes;
                out[dst_row..dst_row + w * bytes].copy_from_slice(&img[s..s + w * bytes]);
            } else {
                // 1 bit per pixel, LSBFirst bit order
                for x in 0..w {
                    let sb = sx + x;
                    if img[src_row + sb / 8] & (1 << (sb % 8)) != 0 {
                        out[dst_row + x / 8] |= 1 << (x % 8);
                    }
                }
            }
        }
    }
    out
}

pub fn handle(
    server: &mut Server,
    client: u32,
    minor: u8,
    seq: u16,
    data: &[u8],
    out: &mut Vec<u8>,
) {
    let bad = |code: u8, val: u32| error(code, seq, val, minor as u16, SHM_MAJOR);
    let bad_seg = |id: u32| error(SHM_ERROR_BASE, seq, id, minor as u16, SHM_MAJOR);
    match minor {
        0 => out.extend(encode_query_version(seq)),
        1 => {
            // Attach: shmseg, shmid, readOnly
            let (id, shmid, ro) = (r32(data, 0), r32(data, 4), r8(data, 8) != 0);
            if server.resource_id_in_use(id) {
                return out.extend(bad(err::BAD_ID_CHOICE, id));
            }
            match sys::attach(shmid, ro) {
                Ok((addr, size)) => {
                    let seg = Segment {
                        addr,
                        size,
                        read_only: ro,
                        client,
                        mapping: Mapping::SysV,
                    };
                    server.ext.shm.segs.insert(id, Arc::new(seg));
                }
                Err(code) => out.extend(bad(code, shmid)),
            }
        }
        2 => {
            // Detach: shared pixmaps keep their segment mapped until freed
            let id = r32(data, 0);
            if server.ext.shm.segs.remove(&id).is_none() {
                out.extend(bad_seg(id));
            }
        }
        3 => put_image(server, client, minor, seq, data, out),
        4 => get_image(server, minor, seq, data, out),
        5 => create_pixmap(server, client, minor, seq, data, out),
        #[cfg(unix)]
        6 => {
            // AttachFd: shmseg, readOnly + one passed descriptor
            let (id, ro) = (r32(data, 0), r8(data, 4) != 0);
            let fd = server.ext.shm.pop_fd(client);
            if server.resource_id_in_use(id) {
                return out.extend(bad(err::BAD_ID_CHOICE, id));
            }
            let Some(fd) = fd else {
                return out.extend(bad(err::BAD_MATCH, id));
            };
            match sys::map_fd(&fd, ro) {
                Ok((addr, size)) => {
                    let seg = Segment {
                        addr,
                        size,
                        read_only: ro,
                        client,
                        mapping: Mapping::Mmap,
                    };
                    server.ext.shm.segs.insert(id, Arc::new(seg));
                }
                Err(code) => out.extend(bad(code, id)),
            }
        }
        #[cfg(unix)]
        7 => {
            // CreateSegment: shmseg, size, readOnly. The reply carries the
            // descriptor of a new segment (sent by the listener).
            let (id, size, ro) = (r32(data, 0), r32(data, 4) as usize, r8(data, 8) != 0);
            if server.resource_id_in_use(id) {
                return out.extend(bad(err::BAD_ID_CHOICE, id));
            }
            if size == 0 {
                return out.extend(bad(err::BAD_VALUE, 0));
            }
            match sys::create_segment(size) {
                Ok((fd, addr)) => {
                    let seg = Segment {
                        addr,
                        size,
                        read_only: ro,
                        client,
                        mapping: Mapping::Mmap,
                    };
                    server.ext.shm.segs.insert(id, Arc::new(seg));
                    server
                        .ext
                        .shm
                        .outgoing_fds
                        .entry(client)
                        .or_default()
                        .push(fd);
                    let mut b = Buf::reply(1, seq); // nfd = 1
                    b.zeros(24);
                    out.extend(b.finish_reply());
                }
                Err(e) => {
                    log::warn!("MIT-SHM: CreateSegment of {} bytes failed: {}", size, e);
                    out.extend(bad(err::BAD_ALLOC, id));
                }
            }
        }
        _ => out.extend(bad(err::BAD_REQUEST, 0)),
    }
}

/// ShmCreatePixmap: a pixmap whose contents are kept in sync with the
/// segment (see the module documentation)
fn create_pixmap(
    server: &mut Server,
    client: u32,
    minor: u8,
    seq: u16,
    data: &[u8],
    out: &mut Vec<u8>,
) {
    let bad = |code: u8, val: u32| error(code, seq, val, minor as u16, SHM_MAJOR);
    // pid, drawable, width, height, depth, shmseg, offset
    let (pid, drawable) = (r32(data, 0), r32(data, 4));
    let (w, h, depth) = (r16(data, 8), r16(data, 10), r8(data, 12));
    let (seg_id, offset) = (r32(data, 16), r32(data, 20) as usize);
    if server.resource_id_in_use(pid) {
        return out.extend(bad(err::BAD_ID_CHOICE, pid));
    }
    if drawable_geometry(server, drawable).is_none() {
        return out.extend(bad(err::BAD_DRAWABLE, drawable));
    }
    if w == 0 || h == 0 || depth == 0 || depth > 32 {
        return out.extend(bad(err::BAD_VALUE, 0));
    }
    let Some(seg) = server.ext.shm.segs.get(&seg_id).cloned() else {
        return out.extend(error(SHM_ERROR_BASE, seq, seg_id, minor as u16, SHM_MAJOR));
    };
    let len = stride(w as usize, bits_per_pixel(depth)) * h as usize;
    if offset.checked_add(len).is_none_or(|end| end > seg.size) {
        return out.extend(bad(err::BAD_VALUE, offset as u32));
    }
    if let Err(e) = server.create_pixmap(pid, w, h, depth) {
        log::warn!("MIT-SHM: CreatePixmap failed: {}", e);
        return out.extend(bad(err::BAD_ALLOC, pid));
    }
    server.track_pixmap(client, pid);
    server.ext.shm.pixmaps.insert(
        pid,
        ShmPixmap {
            seg,
            offset,
            width: w,
            height: h,
            depth,
            client,
            shadow: Vec::new(),
        },
    );
    sync_in(server, pid);
}

fn put_image(server: &mut Server, client: u32, minor: u8, seq: u16, d: &[u8], out: &mut Vec<u8>) {
    let bad = |code: u8, val: u32| error(code, seq, val, minor as u16, SHM_MAJOR);
    let (drawable, gc) = (r32(d, 0), r32(d, 4));
    let (tw, th) = (r16(d, 8) as usize, r16(d, 10) as usize);
    let (sx, sy, sw, sh) = (
        r16(d, 12) as usize,
        r16(d, 14) as usize,
        r16(d, 16) as usize,
        r16(d, 18) as usize,
    );
    let (dx, dy) = (ri16(d, 20), ri16(d, 22));
    let (depth, format, send_event) = (r8(d, 24), r8(d, 25), r8(d, 26) != 0);
    let (seg_id, offset) = (r32(d, 28), r32(d, 32));
    let Some(seg) = server.ext.shm.segs.get(&seg_id) else {
        return out.extend(error(SHM_ERROR_BASE, seq, seg_id, minor as u16, SHM_MAJOR));
    };
    if format > 2 || (format == 0 && depth != 1) {
        return out.extend(bad(err::BAD_VALUE, format as u32));
    }
    if sx + sw > tw || sy + sh > th {
        return out.extend(bad(err::BAD_VALUE, (sx + sw) as u32));
    }
    let (bpp, planes) = match format {
        2 => (bits_per_pixel(depth), 1),
        0 => (1, 1),
        _ => (1, depth as usize),
    };
    let src_stride = stride(tw, bpp);
    let total = src_stride * th * planes;
    let Some(img) = seg.read(offset as usize, total) else {
        return out.extend(bad(err::BAD_VALUE, offset));
    };
    if drawable_geometry(server, drawable).is_none() {
        return out.extend(bad(err::BAD_DRAWABLE, drawable));
    }
    if sw > 0 && sh > 0 {
        sync_in(server, drawable);
        let buf = extract(&img, bpp, planes, src_stride, th, sx, sy, sw, sh);
        let target = server.resolve_drawable(drawable);
        if let Err(e) = server.put_image(
            target,
            GContext::new(gc),
            sw as u16,
            sh as u16,
            dx,
            dy,
            depth,
            format,
            &buf,
        ) {
            log::warn!("MIT-SHM: PutImage failed: {}", e);
            return out.extend(bad(err::BAD_MATCH, gc));
        }
        super::render::shm_put_image(server, d, &buf);
        sync_out(server, drawable);
        damage::add_damage_rect(
            server,
            drawable,
            Rect::new(dx as i32, dy as i32, sw as i32, sh as i32),
        );
    }
    if send_event {
        let ev = encode_completion(drawable, minor as u16, seg_id, offset);
        queue_to(server, client, ev);
    }
}

fn get_image(server: &mut Server, minor: u8, seq: u16, d: &[u8], out: &mut Vec<u8>) {
    let bad = |code: u8, val: u32| error(code, seq, val, minor as u16, SHM_MAJOR);
    let drawable = r32(d, 0);
    let (x, y, w, h) = (ri16(d, 4), ri16(d, 6), r16(d, 8), r16(d, 10));
    let (plane_mask, format) = (r32(d, 12), r8(d, 16));
    let (seg_id, offset) = (r32(d, 20), r32(d, 24) as usize);
    if format != 1 && format != 2 {
        return out.extend(bad(err::BAD_VALUE, format as u32));
    }
    let Some(seg) = server.ext.shm.segs.get(&seg_id) else {
        return out.extend(error(SHM_ERROR_BASE, seq, seg_id, minor as u16, SHM_MAJOR));
    };
    if seg.read_only {
        return out.extend(bad(err::BAD_ACCESS, seg_id));
    }
    let Some((_, _, dw, dh)) = drawable_geometry(server, drawable) else {
        return out.extend(bad(err::BAD_DRAWABLE, drawable));
    };
    if x < 0 || y < 0 || x as i32 + w as i32 > dw as i32 || y as i32 + h as i32 > dh as i32 {
        return out.extend(bad(err::BAD_MATCH, drawable));
    }
    sync_in(server, drawable);
    let target = server.resolve_drawable(drawable);
    let (depth, visual, pixels) = match server.get_image(target, x, y, w, h, plane_mask, format) {
        Ok(v) => v,
        Err(e) => {
            log::warn!("MIT-SHM: GetImage failed: {}", e);
            return out.extend(bad(err::BAD_MATCH, drawable));
        }
    };
    let seg = &server.ext.shm.segs[&seg_id];
    if !seg.write(offset, &pixels) {
        return out.extend(bad(err::BAD_VALUE, offset as u32));
    }
    let mut b = Buf::reply(depth, seq);
    b.u32(visual).u32(pixels.len() as u32);
    out.extend(b.finish_reply());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn query_version_and_completion_layout() {
        let r = encode_query_version(4);
        assert_eq!(r.len(), 32);
        assert_eq!(r[1], 1); // shared pixmaps
        assert_eq!((r16(&r, 8), r16(&r, 10)), (1, 2));
        assert_eq!(r[16], 2); // ZPixmap
        let e = encode_completion(0x200, 3, 0x300, 64);
        assert_eq!(e[0], SHM_EVENT_BASE);
        assert_eq!(r32(&e, 4), 0x200);
        assert_eq!(r16(&e, 8), 3);
        assert_eq!(e[10], SHM_MAJOR);
        assert_eq!(r32(&e, 12), 0x300);
        assert_eq!(r32(&e, 16), 64);
    }

    #[test]
    fn extract_zpixmap_and_bitmap() {
        // 3x2 image, 32 bpp
        let img: Vec<u8> = (0..24).collect();
        let sub = extract(&img, 32, 1, 12, 2, 1, 1, 2, 1);
        assert_eq!(sub, (16..24).collect::<Vec<u8>>());
        // 1-bit: row 0b1010_1100, take bits 2..6 -> 0b1011
        let bm = [0b1010_1100u8, 0, 0, 0];
        let sub = extract(&bm, 1, 1, 4, 1, 2, 0, 4, 1);
        assert_eq!(sub, vec![0b1011, 0, 0, 0]);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn attach_read_write_roundtrip() {
        // SAFETY: create a private segment for the test and mark it for removal.
        let id = unsafe { libc::shmget(libc::IPC_PRIVATE, 4096, libc::IPC_CREAT | 0o600) };
        if id < 0 {
            return; // SysV IPC unavailable in this environment
        }
        let (addr, size) = sys::attach(id as u32, false).expect("attach");
        unsafe { libc::shmctl(id, libc::IPC_RMID, std::ptr::null_mut()) };
        assert!(size >= 4096);
        let seg = Segment {
            addr,
            size,
            read_only: false,
            client: 1,
            mapping: Mapping::SysV,
        };
        assert!(seg.write(8, &[1, 2, 3]));
        assert_eq!(seg.read(8, 3).unwrap(), vec![1, 2, 3]);
        assert!(seg.read(size - 1, 2).is_none());
        // Same mapping viewed as read-only: writes must be refused.
        let ro = Segment {
            addr,
            size,
            read_only: true,
            client: 1,
            mapping: Mapping::SysV,
        };
        assert!(!ro.write(0, &[1]));
        std::mem::forget(ro); // `seg` owns the mapping
    }
}
