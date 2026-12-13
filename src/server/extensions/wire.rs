//! Small helpers for reading requests and building replies/events/errors.
//!
//! All multi-byte values are little-endian: the server only accepts
//! LSBFirst clients (see the connection setup in `listener.rs`).

/// X11 core error codes used by the extension handlers.
pub mod err {
    pub const BAD_REQUEST: u8 = 1;
    pub const BAD_VALUE: u8 = 2;
    pub const BAD_WINDOW: u8 = 3;
    pub const BAD_PIXMAP: u8 = 4;
    pub const BAD_ATOM: u8 = 5;
    pub const BAD_MATCH: u8 = 8;
    pub const BAD_DRAWABLE: u8 = 9;
    pub const BAD_ACCESS: u8 = 10;
    pub const BAD_ALLOC: u8 = 11;
    pub const BAD_ID_CHOICE: u8 = 14;
    pub const BAD_NAME: u8 = 15;
    pub const BAD_LENGTH: u8 = 16;
    pub const BAD_IMPLEMENTATION: u8 = 17;
}

#[inline]
pub fn r8(d: &[u8], off: usize) -> u8 {
    d.get(off).copied().unwrap_or(0)
}

#[inline]
pub fn r16(d: &[u8], off: usize) -> u16 {
    match d.get(off..off + 2) {
        Some(b) => u16::from_le_bytes([b[0], b[1]]),
        None => 0,
    }
}

#[inline]
pub fn ri16(d: &[u8], off: usize) -> i16 {
    r16(d, off) as i16
}

#[inline]
pub fn r32(d: &[u8], off: usize) -> u32 {
    match d.get(off..off + 4) {
        Some(b) => u32::from_le_bytes([b[0], b[1], b[2], b[3]]),
        None => 0,
    }
}

/// Round `n` up to a multiple of 4.
#[inline]
pub fn pad4(n: usize) -> usize {
    (n + 3) & !3
}

/// Encode a 32-byte X error.
pub fn error(code: u8, sequence: u16, bad_value: u32, minor: u16, major: u8) -> Vec<u8> {
    let mut b = vec![0u8; 32];
    b[0] = 0;
    b[1] = code;
    b[2..4].copy_from_slice(&sequence.to_le_bytes());
    b[4..8].copy_from_slice(&bad_value.to_le_bytes());
    b[8..10].copy_from_slice(&minor.to_le_bytes());
    b[10] = major;
    b
}

/// Growable little-endian buffer used to build replies and events.
#[derive(Debug, Default, Clone)]
pub struct Buf {
    pub b: Vec<u8>,
}

impl Buf {
    /// Start a reply: the 8-byte reply header is written with a zero length,
    /// which `finish_reply` fills in. `data1` is the byte at offset 1.
    pub fn reply(data1: u8, sequence: u16) -> Self {
        let mut b = Vec::with_capacity(64);
        b.push(1);
        b.push(data1);
        b.extend_from_slice(&sequence.to_le_bytes());
        b.extend_from_slice(&[0, 0, 0, 0]);
        Buf { b }
    }

    pub fn new() -> Self {
        Buf { b: Vec::new() }
    }

    pub fn len(&self) -> usize {
        self.b.len()
    }

    pub fn u8(&mut self, v: u8) -> &mut Self {
        self.b.push(v);
        self
    }
    pub fn u16(&mut self, v: u16) -> &mut Self {
        self.b.extend_from_slice(&v.to_le_bytes());
        self
    }
    pub fn i16(&mut self, v: i16) -> &mut Self {
        self.b.extend_from_slice(&v.to_le_bytes());
        self
    }
    pub fn u32(&mut self, v: u32) -> &mut Self {
        self.b.extend_from_slice(&v.to_le_bytes());
        self
    }
    pub fn i32(&mut self, v: i32) -> &mut Self {
        self.b.extend_from_slice(&v.to_le_bytes());
        self
    }
    pub fn bytes(&mut self, v: &[u8]) -> &mut Self {
        self.b.extend_from_slice(v);
        self
    }
    pub fn zeros(&mut self, n: usize) -> &mut Self {
        self.b.resize(self.b.len() + n, 0);
        self
    }
    /// Pad with zero bytes up to a multiple of 4.
    pub fn align4(&mut self) -> &mut Self {
        let l = pad4(self.b.len());
        self.b.resize(l, 0);
        self
    }
    /// Pad with zero bytes up to absolute length `n` (no-op if longer).
    pub fn pad_to(&mut self, n: usize) -> &mut Self {
        if self.b.len() < n {
            self.b.resize(n, 0);
        }
        self
    }

    /// Finish a reply: pad to at least 32 bytes and a multiple of 4, and
    /// store the length field (4-byte units beyond the first 32 bytes).
    pub fn finish_reply(mut self) -> Vec<u8> {
        self.pad_to(32);
        self.align4();
        let len = ((self.b.len() - 32) / 4) as u32;
        self.b[4..8].copy_from_slice(&len.to_le_bytes());
        self.b
    }

    /// Finish a fixed 32-byte event.
    pub fn finish_event(mut self) -> Vec<u8> {
        self.pad_to(32);
        self.b.truncate(32);
        self.b
    }

    /// Finish an XGE GenericEvent: pad to at least 32 bytes and a multiple
    /// of 4 and store the length field at offset 4.
    pub fn finish_generic_event(self) -> Vec<u8> {
        self.finish_reply()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reply_length_and_padding() {
        let mut b = Buf::reply(7, 0x1234);
        b.zeros(24).u8(1).u8(2).u8(3);
        let r = b.finish_reply();
        assert_eq!(r.len(), 36);
        assert_eq!(r[0], 1);
        assert_eq!(r[1], 7);
        assert_eq!(&r[2..4], &[0x34, 0x12]);
        assert_eq!(r32(&r, 4), 1);
        let short = Buf::reply(0, 1).finish_reply();
        assert_eq!(short.len(), 32);
        assert_eq!(r32(&short, 4), 0);
    }

    #[test]
    fn error_layout() {
        let e = error(err::BAD_VALUE, 5, 0xdeadbeef, 3, 130);
        assert_eq!(e.len(), 32);
        assert_eq!(e[0], 0);
        assert_eq!(e[1], 2);
        assert_eq!(r16(&e, 2), 5);
        assert_eq!(r32(&e, 4), 0xdeadbeef);
        assert_eq!(r16(&e, 8), 3);
        assert_eq!(e[10], 130);
    }

    #[test]
    fn readers_are_bounds_safe() {
        let d = [1u8, 2, 3];
        assert_eq!(r32(&d, 0), 0);
        assert_eq!(r16(&d, 1), 0x0302);
        assert_eq!(r8(&d, 10), 0);
    }
}
