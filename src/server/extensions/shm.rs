//! MIT-SHM extension (version 1.1) using System V shared memory.
//!
//! Segments are attached with `shmat` (read-only when requested) and image
//! data is copied between the segment and the backend for PutImage,
//! GetImage and CreatePixmap. Shared pixmaps are not advertised because the
//! backend owns pixmap storage: ShmCreatePixmap initializes the pixmap from
//! the segment contents at creation time. Unavailable on non-Unix systems.

use super::damage;
use super::region::Rect;
use super::wire::{err, error, r16, r32, r8, ri16, Buf};
use super::{drawable_geometry, queue_to, SHM_ERROR_BASE, SHM_EVENT_BASE, SHM_MAJOR};
use crate::protocol::GContext;
use crate::server::Server;
use std::collections::HashMap;

/// An attached segment. Detached (shmdt) when dropped.
#[derive(Debug)]
pub struct Segment {
    addr: usize,
    pub size: usize,
    pub read_only: bool,
    pub client: u32,
}

impl Segment {
    /// Copy `len` bytes at `offset` out of the segment.
    fn read(&self, offset: usize, len: usize) -> Option<Vec<u8>> {
        if offset.checked_add(len)? > self.size {
            return None;
        }
        let mut v = vec![0u8; len];
        // SAFETY: the range is within the attached mapping of `size` bytes;
        // the segment stays attached while `self` is alive.
        unsafe {
            std::ptr::copy_nonoverlapping((self.addr + offset) as *const u8, v.as_mut_ptr(), len)
        };
        Some(v)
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
        sys::detach(self.addr);
    }
}

#[derive(Debug, Default)]
pub struct ShmState {
    segs: HashMap<u32, Segment>,
}

impl ShmState {
    pub fn client_gone(&mut self, client: u32) {
        self.segs.retain(|_, s| s.client != client);
    }

    pub fn segs_is_empty(&self) -> bool {
        self.segs.is_empty()
    }
}

#[cfg(unix)]
mod sys {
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
    pub fn ids() -> (u16, u16) {
        (0, 0)
    }
}

pub fn encode_query_version(seq: u16) -> Vec<u8> {
    let (uid, gid) = sys::ids();
    let mut b = Buf::reply(0, seq); // sharedPixmaps = False
    b.u16(1).u16(1).u16(uid).u16(gid).u8(0);
    b.finish_reply()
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
            if server.ext.shm.segs.contains_key(&id) {
                return out.extend(bad(err::BAD_ID_CHOICE, id));
            }
            match sys::attach(shmid, ro) {
                Ok((addr, size)) => {
                    server.ext.shm.segs.insert(
                        id,
                        Segment {
                            addr,
                            size,
                            read_only: ro,
                            client,
                        },
                    );
                }
                Err(code) => out.extend(bad(code, shmid)),
            }
        }
        2 => {
            let id = r32(data, 0);
            if server.ext.shm.segs.remove(&id).is_none() {
                out.extend(bad_seg(id));
            }
        }
        3 => put_image(server, client, minor, seq, data, out),
        4 => get_image(server, minor, seq, data, out),
        5 => {
            // CreatePixmap: pid, drawable, width, height, depth, shmseg, offset
            let (pid, drawable) = (r32(data, 0), r32(data, 4));
            let (w, h, depth) = (r16(data, 8), r16(data, 10), r8(data, 12));
            let (seg_id, offset) = (r32(data, 16), r32(data, 20) as usize);
            if drawable_geometry(server, drawable).is_none() {
                return out.extend(bad(err::BAD_DRAWABLE, drawable));
            }
            if w == 0 || h == 0 || depth == 0 || depth > 32 {
                return out.extend(bad(err::BAD_VALUE, 0));
            }
            let Some(seg) = server.ext.shm.segs.get(&seg_id) else {
                return out.extend(bad_seg(seg_id));
            };
            let bpp = bits_per_pixel(depth);
            let len = stride(w as usize, bpp) * h as usize;
            let Some(pixels) = seg.read(offset, len) else {
                return out.extend(bad(err::BAD_VALUE, offset as u32));
            };
            if let Err(e) = server.create_pixmap(pid, w, h, depth) {
                log::warn!("MIT-SHM: CreatePixmap failed: {}", e);
                return out.extend(bad(err::BAD_ALLOC, pid));
            }
            server.track_pixmap(client, pid);
            if let Some(&backend_id) = server.pixmaps.get(&pid) {
                let gc = crate::backend::BackendGC::default();
                let target = crate::backend::BackendDrawable::Pixmap(backend_id);
                if let Err(e) = server
                    .backend
                    .put_image(target, &gc, w, h, 0, 0, depth, 2, &pixels)
                {
                    log::warn!("MIT-SHM: CreatePixmap upload failed: {}", e);
                }
            }
        }
        _ => out.extend(bad(err::BAD_REQUEST, 0)),
    }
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
        assert_eq!(r[1], 0); // no shared pixmaps
        assert_eq!((r16(&r, 8), r16(&r, 10)), (1, 1));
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
        };
        assert!(!ro.write(0, &[1]));
        std::mem::forget(ro); // `seg` owns the mapping
    }
}
