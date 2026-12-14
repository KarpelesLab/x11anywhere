//! Display ownership: the lock file, the listening sockets, and their
//! removal when the server exits
//!
//! Like Xorg, the server claims display `:n` with the lock file
//! `/tmp/.X<n>-lock` holding its PID (10 characters, right-aligned, and a
//! newline), and listens on `/tmp/.X11-unix/X<n>` (plus, on Linux, the
//! abstract socket `@/tmp/.X11-unix/X<n>` that libxcb tries first). A lock
//! or socket left behind by a dead server is reused; a display held by a
//! live process is refused. Every file the server creates is removed on
//! exit: normal exit (`process::exit` included, through `atexit`), SIGINT,
//! SIGTERM and SIGHUP on Unix, console Ctrl-C / close on Windows.

use std::io;
use std::net::TcpListener;
use std::path::PathBuf;
use std::sync::Mutex;

#[cfg(unix)]
use std::os::unix::net::UnixListener;
#[cfg(unix)]
use std::path::Path;

/// Files to remove when the server exits
static CLEANUP_FILES: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

/// Remove `path` when the server exits
pub fn remove_on_exit(path: PathBuf) {
    if let Ok(mut files) = CLEANUP_FILES.lock() {
        files.push(path);
    }
}

/// Stop removing `path` on exit (it was removed or handed over)
pub fn forget_on_exit(path: &std::path::Path) {
    if let Ok(mut files) = CLEANUP_FILES.lock() {
        files.retain(|p| p != path);
    }
}

/// Remove every file registered with [`remove_on_exit`]. Safe to call more
/// than once and from any thread; never blocks (a cleanup already running
/// elsewhere wins).
pub fn cleanup() {
    let files = match CLEANUP_FILES.try_lock() {
        Ok(mut files) => std::mem::take(&mut *files),
        Err(_) => return,
    };
    for path in files {
        match std::fs::remove_file(&path) {
            Ok(()) => log::info!("Removed {}", path.display()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => log::warn!("Cannot remove {}: {}", path.display(), e),
        }
    }
}

/// Where a display's lock file and Unix socket live
#[derive(Debug, Clone)]
pub struct DisplayPaths {
    pub display: u16,
    /// `/tmp/.X<n>-lock`
    pub lock: PathBuf,
    /// `/tmp/.X11-unix`
    pub socket_dir: PathBuf,
    /// `/tmp/.X11-unix/X<n>`
    pub socket: PathBuf,
}

impl DisplayPaths {
    /// The standard locations for display `:display`
    pub fn for_display(display: u16) -> Self {
        Self::under(std::path::Path::new("/tmp"), display)
    }

    /// The standard layout below `base` instead of `/tmp`
    pub fn under(base: &std::path::Path, display: u16) -> Self {
        let socket_dir = base.join(".X11-unix");
        DisplayPaths {
            display,
            lock: base.join(format!(".X{}-lock", display)),
            socket: socket_dir.join(format!("X{}", display)),
            socket_dir,
        }
    }
}

/// Contents of a lock file: the PID right-aligned in 10 characters, then a
/// newline (the Xorg format)
pub fn lock_contents(pid: u32) -> String {
    format!("{:>10}\n", pid)
}

/// PID recorded in a lock file (None if unreadable)
pub fn parse_lock(contents: &str) -> Option<i32> {
    contents.trim().parse().ok().filter(|&pid: &i32| pid > 0)
}

/// Whether process `pid` exists (a process we may not signal exists too)
#[cfg(unix)]
pub fn process_alive(pid: i32) -> bool {
    if pid <= 0 {
        return false;
    }
    // SAFETY: signal 0 only checks that the process exists
    if unsafe { libc::kill(pid, 0) } == 0 {
        return true;
    }
    io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

/// Why the display cannot be claimed
#[derive(Debug)]
pub enum ClaimError {
    /// A live process holds the display
    InUse(String),
    /// Some other failure (permissions, ...)
    Io(String),
}

impl std::fmt::Display for ClaimError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ClaimError::InUse(msg) | ClaimError::Io(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for ClaimError {}

/// Create the lock file of a display, replacing a stale one (its PID is
/// dead or unreadable). The file is written under a temporary name and
/// hard-linked into place, so no other server can ever read a partial
/// lock. The lock is removed on exit.
#[cfg(unix)]
pub fn acquire_lock(paths: &DisplayPaths) -> Result<(), ClaimError> {
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;

    let pid = std::process::id();
    let dir = paths.lock.parent().unwrap_or(Path::new("/tmp"));
    let tmp = dir.join(format!(".tX{}-lock", paths.display));
    let io_err = |what: &str, e: io::Error| {
        ClaimError::Io(format!("Cannot {} {}: {}", what, paths.lock.display(), e))
    };

    let _ = std::fs::remove_file(&tmp);
    {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)
            .map_err(|e| io_err("create the temporary file for", e))?;
        let written = file
            .write_all(lock_contents(pid).as_bytes())
            .and_then(|_| file.set_permissions(std::fs::Permissions::from_mode(0o444)));
        if let Err(e) = written {
            let _ = std::fs::remove_file(&tmp);
            return Err(io_err("write", e));
        }
    }

    let result = (|| {
        // A few attempts: a stale lock is removed, then linked again
        for _ in 0..3 {
            match std::fs::hard_link(&tmp, &paths.lock) {
                Ok(()) => return Ok(()),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(io_err("create", e)),
            }
            let contents = std::fs::read_to_string(&paths.lock).unwrap_or_default();
            match parse_lock(&contents) {
                Some(other) if other as u32 != pid && process_alive(other) => {
                    return Err(ClaimError::InUse(format!(
                        "Server is already active for display {} \
                         (process {} holds {}).\n\
                         If this server is no longer running, remove {} and start again.",
                        paths.display,
                        other,
                        paths.lock.display(),
                        paths.lock.display()
                    )));
                }
                stale => {
                    log::info!(
                        "Removing stale lock {} (process {:?} is gone)",
                        paths.lock.display(),
                        stale
                    );
                    match std::fs::remove_file(&paths.lock) {
                        Ok(()) => {}
                        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                        Err(e) => return Err(io_err("remove the stale lock", e)),
                    }
                }
            }
        }
        Err(ClaimError::Io(format!(
            "Cannot create {}: it keeps reappearing",
            paths.lock.display()
        )))
    })();
    let _ = std::fs::remove_file(&tmp);
    result?;
    remove_on_exit(paths.lock.clone());
    log::info!("Created lock file {}", paths.lock.display());
    Ok(())
}

/// Create the socket directory (world-writable and sticky, like Xorg)
#[cfg(unix)]
fn ensure_socket_dir(dir: &Path) -> Result<(), ClaimError> {
    use std::os::unix::fs::PermissionsExt;
    if dir.is_dir() {
        return Ok(());
    }
    std::fs::create_dir_all(dir)
        .map_err(|e| ClaimError::Io(format!("Cannot create {}: {}", dir.display(), e)))?;
    let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o1777));
    Ok(())
}

/// Listen on the Unix socket of a display. A socket file nobody accepts
/// on is stale and replaced; one a live server accepts on is refused. The
/// socket file is removed on exit.
#[cfg(unix)]
pub fn bind_unix_socket(paths: &DisplayPaths) -> Result<UnixListener, ClaimError> {
    ensure_socket_dir(&paths.socket_dir)?;
    if std::fs::symlink_metadata(&paths.socket).is_ok() {
        if std::os::unix::net::UnixStream::connect(&paths.socket).is_ok() {
            return Err(ClaimError::InUse(format!(
                "Server is already active for display {}: another process accepts \
                 connections on {}",
                paths.display,
                paths.socket.display()
            )));
        }
        log::info!("Removing stale socket {}", paths.socket.display());
        std::fs::remove_file(&paths.socket).map_err(|e| {
            ClaimError::Io(format!(
                "Cannot remove stale socket {}: {}",
                paths.socket.display(),
                e
            ))
        })?;
    }
    let listener = UnixListener::bind(&paths.socket).map_err(|e| {
        ClaimError::Io(format!(
            "Cannot listen on {}: {}",
            paths.socket.display(),
            e
        ))
    })?;
    remove_on_exit(paths.socket.clone());
    // Access control is the X protocol's job (like Xorg's sockets)
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&paths.socket, std::fs::Permissions::from_mode(0o777));
    }
    log::info!("Unix socket listening on {}", paths.socket.display());
    Ok(listener)
}

/// Listen on the Linux abstract socket `@<socket path>` (tried first by
/// libxcb). It disappears with the process: nothing to clean up.
#[cfg(any(target_os = "linux", target_os = "android"))]
pub fn bind_abstract_socket(paths: &DisplayPaths) -> Result<UnixListener, ClaimError> {
    #[cfg(target_os = "android")]
    use std::os::android::net::SocketAddrExt;
    #[cfg(target_os = "linux")]
    use std::os::linux::net::SocketAddrExt;
    use std::os::unix::ffi::OsStrExt;

    let name = paths.socket.as_os_str().as_bytes();
    let addr = std::os::unix::net::SocketAddr::from_abstract_name(name)
        .map_err(|e| ClaimError::Io(format!("Invalid abstract socket name: {}", e)))?;
    UnixListener::bind_addr(&addr)
        .map_err(|e| {
            if e.kind() == io::ErrorKind::AddrInUse {
                ClaimError::InUse(format!(
                    "Server is already active for display {}: the abstract socket @{} \
                     is in use",
                    paths.display,
                    paths.socket.display()
                ))
            } else {
                ClaimError::Io(format!(
                    "Cannot listen on @{}: {}",
                    paths.socket.display(),
                    e
                ))
            }
        })
        .inspect(|_| log::info!("Abstract socket listening on @{}", paths.socket.display()))
}

/// Listen on TCP port 6000 + display on every interface
pub fn bind_tcp(display: u16) -> Result<TcpListener, ClaimError> {
    let port = 6000u32 + display as u32;
    if port > u16::MAX as u32 {
        return Err(ClaimError::Io(format!(
            "Display {} has no TCP port (6000 + display exceeds 65535)",
            display
        )));
    }
    let addr = format!("0.0.0.0:{}", port);
    let listener = TcpListener::bind(&addr).map_err(|e| {
        if e.kind() == io::ErrorKind::AddrInUse {
            ClaimError::InUse(format!(
                "Server is already active for display {}: TCP port {} is in use",
                display, port
            ))
        } else {
            ClaimError::Io(format!("Cannot listen on {}: {}", addr, e))
        }
    })?;
    log::info!("Listening on {}", addr);
    Ok(listener)
}

/// Listening sockets of a claimed display
pub struct DisplayListeners {
    pub tcp: Option<TcpListener>,
    #[cfg(unix)]
    pub unix: Vec<UnixListener>,
}

/// Claim display `:display`: lock file (Unix) and the requested listeners.
/// On failure everything created so far is removed again.
pub fn claim_display(
    display: u16,
    listen_tcp: bool,
    listen_unix: bool,
) -> Result<DisplayListeners, ClaimError> {
    let result = claim_display_inner(display, listen_tcp, listen_unix);
    if result.is_err() {
        cleanup();
    }
    result
}

fn claim_display_inner(
    display: u16,
    listen_tcp: bool,
    listen_unix: bool,
) -> Result<DisplayListeners, ClaimError> {
    #[cfg(unix)]
    {
        let paths = DisplayPaths::for_display(display);
        acquire_lock(&paths)?;
        let mut unix = Vec::new();
        if listen_unix {
            #[cfg(any(target_os = "linux", target_os = "android"))]
            unix.push(bind_abstract_socket(&paths)?);
            unix.push(bind_unix_socket(&paths)?);
        }
        let tcp = if listen_tcp {
            Some(bind_tcp(display)?)
        } else {
            None
        };
        Ok(DisplayListeners { tcp, unix })
    }
    #[cfg(not(unix))]
    {
        if listen_unix {
            log::warn!("Unix socket listener not available on this platform");
        }
        let tcp = if listen_tcp {
            Some(bind_tcp(display)?)
        } else {
            None
        };
        Ok(DisplayListeners { tcp })
    }
}

#[cfg(unix)]
mod signals {
    use std::sync::atomic::{AtomicI32, Ordering};

    /// Write end of the self-pipe (-1 until installed)
    static PIPE_WRITE: AtomicI32 = AtomicI32::new(-1);

    extern "C" fn on_signal(sig: libc::c_int) {
        let saved = nix::errno::Errno::last_raw();
        let fd = PIPE_WRITE.load(Ordering::Relaxed);
        if fd >= 0 {
            let byte = sig as u8;
            // SAFETY: write(2) is async-signal-safe; the pipe is non-blocking
            unsafe {
                libc::write(fd, &byte as *const u8 as *const libc::c_void, 1);
            }
        }
        nix::errno::Errno::set_raw(saved);
    }

    extern "C" fn at_exit() {
        super::cleanup();
    }

    /// Run [`super::cleanup`] at normal exit, and on SIGINT, SIGTERM and
    /// SIGHUP (then exit). The handler only writes the signal number to a
    /// pipe; a thread reads it and does the work outside signal context.
    pub fn install() -> std::io::Result<()> {
        // SAFETY: plain libc calls with valid arguments
        unsafe {
            libc::atexit(at_exit);
            let mut fds = [0 as libc::c_int; 2];
            if libc::pipe(fds.as_mut_ptr()) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            for &fd in &fds {
                libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
            }
            let flags = libc::fcntl(fds[1], libc::F_GETFL);
            libc::fcntl(fds[1], libc::F_SETFL, flags | libc::O_NONBLOCK);
            PIPE_WRITE.store(fds[1], Ordering::Relaxed);

            let read_fd = fds[0];
            std::thread::Builder::new()
                .name("signals".into())
                .spawn(move || loop {
                    let mut byte = 0u8;
                    let n = libc::read(read_fd, &mut byte as *mut u8 as *mut libc::c_void, 1);
                    if n == 1 {
                        log::info!("Caught signal {}, shutting down", byte);
                        super::cleanup();
                        std::process::exit(0);
                    }
                    if n < 0 && nix::errno::Errno::last_raw() == libc::EINTR {
                        continue;
                    }
                    break;
                })?;

            for sig in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
                let mut action: libc::sigaction = std::mem::zeroed();
                action.sa_sigaction = on_signal as extern "C" fn(libc::c_int) as usize;
                action.sa_flags = libc::SA_RESTART;
                libc::sigemptyset(&mut action.sa_mask);
                if libc::sigaction(sig, &action, std::ptr::null_mut()) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
            }
        }
        Ok(())
    }
}

#[cfg(windows)]
mod signals {
    type HandlerRoutine = unsafe extern "system" fn(ctrl_type: u32) -> i32;

    #[link(name = "kernel32")]
    extern "system" {
        fn SetConsoleCtrlHandler(handler: Option<HandlerRoutine>, add: i32) -> i32;
    }

    /// Ctrl-C, Ctrl-Break, console close, logoff, shutdown: clean up and
    /// exit (the handler runs on its own thread)
    unsafe extern "system" fn on_console_event(ctrl_type: u32) -> i32 {
        log::info!("Console event {}, shutting down", ctrl_type);
        super::cleanup();
        std::process::exit(0)
    }

    pub fn install() -> std::io::Result<()> {
        // SAFETY: registers a handler with the documented signature
        if unsafe { SetConsoleCtrlHandler(Some(on_console_event), 1) } == 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(())
    }
}

#[cfg(not(any(unix, windows)))]
mod signals {
    pub fn install() -> std::io::Result<()> {
        Ok(())
    }
}

/// Install the exit handlers (signals / console events, and `atexit` on
/// Unix) that remove the display's files. Call before claiming the display.
pub fn install_exit_handlers() -> io::Result<()> {
    signals::install()
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "x11anywhere-display-test-{}-{}",
            std::process::id(),
            name
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// PID of a process that has exited
    /// Held while forking and while a test relies on a dropped listener
    /// being gone: a fork from a parallel test briefly inherits open
    /// sockets, which then still accept connections
    static FORK_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn dead_pid() -> u32 {
        let _fork = FORK_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mut child = std::process::Command::new("true").spawn().unwrap();
        let pid = child.id();
        child.wait().unwrap();
        pid
    }

    #[test]
    fn lock_file_format() {
        assert_eq!(lock_contents(1234), "      1234\n");
        assert_eq!(lock_contents(1234).len(), 11);
        assert_eq!(parse_lock("      1234\n"), Some(1234));
        assert_eq!(parse_lock(""), None);
        assert_eq!(parse_lock("junk"), None);
        assert_eq!(parse_lock("0\n"), None);
    }

    #[test]
    fn lock_is_created_and_stale_lock_reused() {
        let dir = scratch("stale");
        let paths = DisplayPaths::under(&dir, 7);
        std::fs::write(&paths.lock, lock_contents(dead_pid())).unwrap();
        acquire_lock(&paths).unwrap();
        let contents = std::fs::read_to_string(&paths.lock).unwrap();
        assert_eq!(contents, lock_contents(std::process::id()));
        assert!(!dir.join(".tX7-lock").exists());
        forget_on_exit(&paths.lock);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn garbage_lock_is_stale() {
        let dir = scratch("garbage");
        let paths = DisplayPaths::under(&dir, 8);
        std::fs::write(&paths.lock, "not a pid").unwrap();
        acquire_lock(&paths).unwrap();
        forget_on_exit(&paths.lock);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn live_lock_is_refused() {
        let dir = scratch("live");
        let paths = DisplayPaths::under(&dir, 9);
        // PID 1 always exists
        std::fs::write(&paths.lock, lock_contents(1)).unwrap();
        match acquire_lock(&paths) {
            Err(ClaimError::InUse(msg)) => assert!(msg.contains("already active"), "{}", msg),
            other => panic!("expected InUse, got {:?}", other),
        }
        // The live lock is untouched
        assert_eq!(
            std::fs::read_to_string(&paths.lock).unwrap(),
            lock_contents(1)
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn stale_socket_reused_and_live_socket_refused() {
        let _fork = FORK_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = scratch("socket");
        let paths = DisplayPaths::under(&dir, 3);
        // Stale: the file exists but nobody listens
        drop(bind_unix_socket(&paths).unwrap());
        assert!(paths.socket.exists());
        let live = bind_unix_socket(&paths).unwrap();
        // Live: refused, and the socket file stays
        match bind_unix_socket(&paths) {
            Err(ClaimError::InUse(_)) => {}
            other => panic!("expected InUse, got {:?}", other.map(|_| ())),
        }
        assert!(paths.socket.exists());
        drop(live);

        // The socket is removed on exit
        assert!(CLEANUP_FILES.lock().unwrap().contains(&paths.socket));
        forget_on_exit(&paths.socket);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn abstract_socket_in_use_is_refused() {
        let dir = scratch("abstract");
        let paths = DisplayPaths::under(&dir, 4);
        let first = bind_abstract_socket(&paths).unwrap();
        assert!(matches!(
            bind_abstract_socket(&paths),
            Err(ClaimError::InUse(_))
        ));
        drop(first);
        drop(bind_abstract_socket(&paths).unwrap());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
