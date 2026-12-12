//! File descriptor passing over the client's Unix socket (SCM_RIGHTS),
//! used by MIT-SHM 1.2 (ShmAttachFd / ShmCreateSegment).
//!
//! The listener reads Unix clients through `recv_with_fds`, which collects
//! received descriptors in arrival order; they are handed to the server
//! (`Server::shm_received_fds`) and consumed by the requests that take a
//! descriptor, like Xorg's per-client fd queue. Replies that carry a
//! descriptor are written with `send_with_fds`.

use std::io::{self, IoSlice, IoSliceMut};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::net::UnixStream;

use nix::sys::socket::{recvmsg, sendmsg, ControlMessage, ControlMessageOwned, MsgFlags};

/// Most descriptors accepted with one read
const MAX_FDS: usize = 16;

fn to_io(e: nix::Error) -> io::Error {
    io::Error::from_raw_os_error(e as i32)
}

/// Read from a Unix stream like `Read::read`, appending any descriptors
/// that came with the data to `fds`.
pub fn recv_with_fds(
    sock: &UnixStream,
    buf: &mut [u8],
    fds: &mut Vec<OwnedFd>,
) -> io::Result<usize> {
    let mut cmsg = nix::cmsg_space!([RawFd; MAX_FDS]);
    let mut iov = [IoSliceMut::new(buf)];
    let msg = loop {
        match recvmsg::<()>(
            sock.as_raw_fd(),
            &mut iov,
            Some(&mut cmsg),
            MsgFlags::empty(),
        ) {
            Ok(msg) => break msg,
            Err(nix::Error::EINTR) => continue,
            Err(e) => return Err(to_io(e)),
        }
    };
    let n = msg.bytes;
    if let Ok(cmsgs) = msg.cmsgs() {
        for c in cmsgs {
            if let ControlMessageOwned::ScmRights(received) = c {
                for fd in received {
                    // SAFETY: SCM_RIGHTS installed a new descriptor in this
                    // process that nothing else owns.
                    fds.push(unsafe { OwnedFd::from_raw_fd(fd) });
                }
            }
        }
    }
    Ok(n)
}

/// Write all of `data`, passing `fds` with the first byte.
pub fn send_with_fds(sock: &UnixStream, data: &[u8], fds: &[OwnedFd]) -> io::Result<()> {
    if fds.is_empty() {
        return io::Write::write_all(&mut &*sock, data);
    }
    let raw: Vec<RawFd> = fds.iter().map(|f| f.as_raw_fd()).collect();
    let cmsg = [ControlMessage::ScmRights(&raw)];
    let sent = loop {
        match sendmsg::<()>(
            sock.as_raw_fd(),
            &[IoSlice::new(data)],
            &cmsg,
            MsgFlags::empty(),
            None,
        ) {
            Ok(n) => break n,
            Err(nix::Error::EINTR) => continue,
            Err(e) => return Err(to_io(e)),
        }
    };
    io::Write::write_all(&mut &*sock, &data[sent..])
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Seek, SeekFrom, Write};

    #[test]
    fn fds_travel_with_the_data() {
        let (a, b) = UnixStream::pair().unwrap();
        let mut file = std::fs::File::from(fd_with(b"hello"));
        let fd = OwnedFd::from(file.try_clone().unwrap());
        send_with_fds(&a, &[1, 2, 3, 4], &[fd]).unwrap();
        let mut fds = Vec::new();
        let mut buf = [0u8; 4];
        assert_eq!(recv_with_fds(&b, &mut buf, &mut fds).unwrap(), 4);
        assert_eq!(buf, [1, 2, 3, 4]);
        assert_eq!(fds.len(), 1);
        // The received descriptor refers to the same open file
        let mut got = std::fs::File::from(fds.pop().unwrap());
        got.seek(SeekFrom::Start(0)).unwrap();
        let mut s = String::new();
        got.read_to_string(&mut s).unwrap();
        assert_eq!(s, "hello");
        file.write_all(b"!").unwrap();
        // Plain data without descriptors
        send_with_fds(&a, &[5], &[]).unwrap();
        assert_eq!(recv_with_fds(&b, &mut buf, &mut fds).unwrap(), 1);
        assert!(fds.is_empty());
    }

    /// An unlinked temporary file holding `data`
    fn fd_with(data: &[u8]) -> OwnedFd {
        let path = std::env::temp_dir().join(format!(
            "x11anywhere-fdpass-test-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let mut f = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&path)
            .unwrap();
        std::fs::remove_file(&path).unwrap();
        f.write_all(data).unwrap();
        f.into()
    }
}
