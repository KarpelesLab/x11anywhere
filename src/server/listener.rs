//! Server listener and connection handling
use std::error::Error;
use std::io::{ErrorKind, Read, Write};
use std::net::{TcpListener, TcpStream};
#[cfg(unix)]
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use super::dispatch::{error_code, PassiveGrab, WindowAttributes, WindowChanges};
use super::Server;
use crate::protocol::setup::{SetupRequest, SetupResponse};

mod validate;

/// Trait for streams that can set read timeouts
trait TimeoutStream: Read + Write {
    fn set_read_timeout(&self, dur: Option<Duration>) -> std::io::Result<()>;

    /// Descriptors received (SCM_RIGHTS) since the last call
    #[cfg(unix)]
    fn take_fds(&mut self) -> Vec<std::os::fd::OwnedFd> {
        Vec::new()
    }

    /// Write `data`, passing `fds` along with it where the transport can
    #[cfg(unix)]
    fn write_with_fds(
        &mut self,
        data: &[u8],
        fds: Vec<std::os::fd::OwnedFd>,
    ) -> std::io::Result<()> {
        if !fds.is_empty() {
            log::warn!(
                "Dropping {} descriptors: transport cannot pass them",
                fds.len()
            );
        }
        self.write_all(data)
    }
}

impl TimeoutStream for TcpStream {
    fn set_read_timeout(&self, dur: Option<Duration>) -> std::io::Result<()> {
        TcpStream::set_read_timeout(self, dur)
    }
}

#[cfg(unix)]
impl TimeoutStream for UnixStream {
    fn set_read_timeout(&self, dur: Option<Duration>) -> std::io::Result<()> {
        UnixStream::set_read_timeout(self, dur)
    }
}

/// Unix client socket that also receives passed file descriptors
#[cfg(unix)]
struct FdUnixStream {
    inner: UnixStream,
    fds: Vec<std::os::fd::OwnedFd>,
}

#[cfg(unix)]
impl Read for FdUnixStream {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        super::extensions::fdpass::recv_with_fds(&self.inner, buf, &mut self.fds)
    }
}

#[cfg(unix)]
impl Write for FdUnixStream {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.inner.write(buf)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

#[cfg(unix)]
impl TimeoutStream for FdUnixStream {
    fn set_read_timeout(&self, dur: Option<Duration>) -> std::io::Result<()> {
        self.inner.set_read_timeout(dur)
    }
    fn take_fds(&mut self) -> Vec<std::os::fd::OwnedFd> {
        std::mem::take(&mut self.fds)
    }
    fn write_with_fds(
        &mut self,
        data: &[u8],
        fds: Vec<std::os::fd::OwnedFd>,
    ) -> std::io::Result<()> {
        super::extensions::fdpass::send_with_fds(&self.inner, data, &fds)
    }
}

/// Most bytes read ahead from a blocked client before reading stops (the
/// client then only gets back-pressure, and a hang-up is noticed once it
/// is released)
const READ_AHEAD_LIMIT: usize = 1 << 20;

/// Read timeout while the client is blocked (SYNC Await): how often the
/// blocked state is re-checked
const BLOCKED_POLL: Duration = Duration::from_millis(2);

/// Read timeout between requests: how often queued events are flushed
const IDLE_POLL: Duration = Duration::from_millis(10);

/// Client stream that can read ahead while the client is blocked (SYNC
/// Await), so a hang-up is noticed without waiting for the release. Bytes
/// read ahead are returned first by later reads.
struct ReadAhead<S> {
    inner: S,
    pending: Vec<u8>,
    pos: usize,
}

/// Outcome of a read-ahead attempt on a blocked client
#[derive(Debug, PartialEq, Eq)]
enum ReadAheadState {
    /// Still connected (data may or may not have arrived)
    Alive,
    /// End of stream or socket error: the client is gone
    Gone,
}

impl<S: TimeoutStream> ReadAhead<S> {
    fn new(inner: S) -> Self {
        ReadAhead {
            inner,
            pending: Vec::new(),
            pos: 0,
        }
    }

    /// Wait (up to the read timeout) for bytes from a blocked client and
    /// keep them for later, reporting whether the client hung up
    fn read_ahead(&mut self) -> ReadAheadState {
        if self.pending.len() - self.pos >= READ_AHEAD_LIMIT {
            thread::sleep(BLOCKED_POLL);
            return ReadAheadState::Alive;
        }
        let mut chunk = [0u8; 4096];
        match self.inner.read(&mut chunk) {
            Ok(0) => ReadAheadState::Gone,
            Ok(n) => {
                if self.pos == self.pending.len() {
                    self.pending.clear();
                    self.pos = 0;
                }
                self.pending.extend_from_slice(&chunk[..n]);
                ReadAheadState::Alive
            }
            Err(e)
                if matches!(
                    e.kind(),
                    ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted
                ) =>
            {
                ReadAheadState::Alive
            }
            Err(_) => ReadAheadState::Gone,
        }
    }
}

impl<S: Read> Read for ReadAhead<S> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.pos < self.pending.len() {
            let n = buf.len().min(self.pending.len() - self.pos);
            buf[..n].copy_from_slice(&self.pending[self.pos..self.pos + n]);
            self.pos += n;
            if self.pos == self.pending.len() {
                self.pending = Vec::new();
                self.pos = 0;
            }
            return Ok(n);
        }
        self.inner.read(buf)
    }
}

impl<S: Write> Write for ReadAhead<S> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.inner.write(buf)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

impl<S: TimeoutStream> TimeoutStream for ReadAhead<S> {
    fn set_read_timeout(&self, dur: Option<Duration>) -> std::io::Result<()> {
        self.inner.set_read_timeout(dur)
    }
    #[cfg(unix)]
    fn take_fds(&mut self) -> Vec<std::os::fd::OwnedFd> {
        self.inner.take_fds()
    }
    #[cfg(unix)]
    fn write_with_fds(
        &mut self,
        data: &[u8],
        fds: Vec<std::os::fd::OwnedFd>,
    ) -> std::io::Result<()> {
        self.inner.write_with_fds(data, fds)
    }
}

/// Accept X11 clients on a bound TCP listener (one thread per client)
pub fn serve_tcp(listener: TcpListener, server: Arc<Mutex<Server>>) {
    for stream in listener.incoming() {
        match stream {
            Ok(stream) => {
                let server = Arc::clone(&server);
                thread::spawn(move || {
                    if let Err(e) = handle_client(stream, server) {
                        log::error!("Client error: {}", e);
                    }
                });
            }
            Err(e) => {
                log::error!("Connection failed: {}", e);
            }
        }
    }
}

/// Accept X11 clients on a bound Unix socket listener (one thread per
/// client)
#[cfg(unix)]
pub fn serve_unix(listener: UnixListener, server: Arc<Mutex<Server>>) {
    for stream in listener.incoming() {
        match stream {
            Ok(stream) => {
                let server = Arc::clone(&server);
                thread::spawn(move || {
                    let stream = FdUnixStream {
                        inner: stream,
                        fds: Vec::new(),
                    };
                    if let Err(e) = handle_client(stream, server) {
                        log::error!("Unix client error: {}", e);
                    }
                });
            }
            Err(e) => {
                log::error!("Unix connection failed: {}", e);
            }
        }
    }
}

fn handle_client<S: TimeoutStream>(
    mut stream: S,
    server: Arc<Mutex<Server>>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    log::info!("New client connection");

    // Read connection setup
    let setup_request = SetupRequest::parse(&mut stream)?;
    log::debug!("Setup request: {:?}", setup_request);

    // Register the client and send the setup response with its own
    // resource-ID range
    let (client_id, setup_response) = {
        let mut server = server.lock().unwrap();
        let client_id = server.register_client();
        (client_id, create_setup_response(&server, client_id))
    };

    if let Err(e) = send_setup_response(&mut stream, &setup_response) {
        server.lock().unwrap().disconnect_client(client_id);
        return Err(e);
    }
    log::info!("Client {} connected successfully", client_id);

    // Sequence number counter - starts at 0, increments with each request
    // Note: The first request after connection has sequence 1
    let mut sequence_number: u16 = 0;

    // Set read timeout for event polling
    // 10ms allows responsive event delivery while still processing requests quickly
    if let Err(e) = stream.set_read_timeout(Some(IDLE_POLL)) {
        server.lock().unwrap().disconnect_client(client_id);
        return Err(e.into());
    }
    let mut stream = ReadAhead::new(stream);
    let mut was_blocked = false;

    // Helper function to send this client's queued events.
    // Returns Ok(false) if the client was killed (KillClient) and must be disconnected.
    fn send_pending_events<W: Write>(
        stream: &mut W,
        server: &Arc<Mutex<Server>>,
        client_id: u32,
        client_sequence: u16,
    ) -> std::io::Result<bool> {
        let events = {
            let mut server = server.lock().unwrap();
            if server.is_client_killed(client_id) {
                return Ok(false);
            }
            server.poll_and_queue_events();
            server.take_client_events(client_id)
        };

        // Patch the sequence number (bytes 2-3) to the client's last request
        for mut event_data in events {
            if event_data.len() >= 4 {
                event_data[2..4].copy_from_slice(&client_sequence.to_le_bytes());
            }
            stream.write_all(&event_data)?;
        }
        Ok(true)
    }

    // Handle requests in a loop
    loop {
        // First, poll and send any pending events to this client
        match send_pending_events(&mut stream, &server, client_id, sequence_number) {
            Ok(true) => {}
            Ok(false) => {
                log::info!("Client {} killed by KillClient", client_id);
                break;
            }
            Err(e) => {
                log::warn!("Client {} event send error: {}", client_id, e);
                break;
            }
        }

        // A client blocked by SYNC Await/AwaitFence has no more requests
        // processed until another client (or a system counter) releases
        // it. Its socket is still read (into a buffer replayed afterwards)
        // so a hang-up is noticed, and KillClient is checked above.
        let blocked = server.lock().unwrap().client_blocked(client_id);
        if blocked != was_blocked {
            was_blocked = blocked;
            let timeout = if blocked { BLOCKED_POLL } else { IDLE_POLL };
            if stream.set_read_timeout(Some(timeout)).is_err() {
                break;
            }
        }
        if blocked {
            if stream.read_ahead() == ReadAheadState::Gone {
                log::info!("Client {} disconnected while blocked", client_id);
                break;
            }
            continue;
        }

        // Read request header (4 bytes minimum)
        let mut header = [0u8; 4];
        match stream.read_exact(&mut header) {
            Ok(_) => {}
            Err(e) if e.kind() == ErrorKind::WouldBlock || e.kind() == ErrorKind::TimedOut => {
                // Timeout - no client request, loop back to check for events
                continue;
            }
            Err(_) => {
                log::info!("Client {} disconnected", client_id);
                break;
            }
        }

        // Deliver events queued (e.g. by other clients) while we were blocked
        // in read, so they precede any reply to this request
        if let Err(e) = send_pending_events(&mut stream, &server, client_id, sequence_number) {
            log::warn!("Client {} event send error: {}", client_id, e);
            break;
        }

        // Increment sequence number for each request received
        sequence_number = sequence_number.wrapping_add(1);

        let opcode = header[0];
        let mut length = u16::from_le_bytes([header[2], header[3]]) as usize * 4;
        // BIG-REQUESTS: a zero length is followed by a 32-bit length
        // (counting the 8-byte header); the data starts after it
        if length == 0 {
            let mut ext = [0u8; 4];
            if stream.read_exact(&mut ext).is_err() {
                log::info!("Client {} disconnected", client_id);
                break;
            }
            length = (u32::from_le_bytes(ext) as usize * 4).saturating_sub(4);
            // Beyond the maximum announced by BigReqEnable
            if length > 0x100000 * 4 {
                log::warn!("Client {} sent an oversized request", client_id);
                break;
            }
        }

        log::debug!(
            "Received opcode {} (length {}, seq {})",
            opcode,
            length,
            sequence_number
        );

        // Store the sequence number in header[2-3] so handlers can access it
        // (handlers currently incorrectly read these bytes as sequence number,
        // but they actually contain length - we fix this by overwriting with correct value)
        let seq_bytes = sequence_number.to_le_bytes();
        header[2] = seq_bytes[0];
        header[3] = seq_bytes[1];

        // Read rest of request
        let mut request_data = vec![0u8; length.saturating_sub(4)];
        if !request_data.is_empty() {
            match stream.read_exact(&mut request_data) {
                Ok(_) => {}
                Err(e) => {
                    log::warn!(
                        "Client {} read error (opcode {}, expected {} bytes): {}",
                        client_id,
                        opcode,
                        request_data.len(),
                        e
                    );
                    break;
                }
            }
        }

        // Descriptors passed with the request bytes (MIT-SHM AttachFd)
        #[cfg(unix)]
        {
            let fds = stream.take_fds();
            if !fds.is_empty() {
                server.lock().unwrap().received_fds(client_id, fds);
            }
        }

        // Core requests: unknown opcodes get BadRequest, requests shorter
        // than their fixed part get BadLength (extension requests are
        // checked by the extension dispatcher)
        if let Some(code) = core_request_check(opcode, request_data.len()) {
            if send_x_error(&mut stream, code, sequence_number, 0, opcode).is_err() {
                break;
            }
            continue;
        }

        // Security policy pre-check (e.g. GetImage on other clients' windows)
        let denied = server
            .lock()
            .unwrap()
            .check_request_policy(client_id, opcode, &request_data);
        if let Some(code) = denied {
            if send_x_error(&mut stream, code, sequence_number, 0, opcode).is_err() {
                break;
            }
            continue;
        }

        // New resource ids of extension create requests
        if opcode >= 128 {
            let checked = validate::check_extension_request(
                &server.lock().unwrap(),
                client_id,
                opcode,
                header[1],
                &request_data,
            );
            if let Err(e) = checked {
                let seq = sequence_number;
                let error = crate::server::extensions::wire::error(
                    e.code,
                    seq,
                    e.value,
                    header[1] as u16,
                    opcode,
                );
                if stream.write_all(&error).is_err() {
                    break;
                }
                continue;
            }
        }

        // Resource lookups and argument checks of core requests
        if opcode < 128 {
            let checked = validate::check_core_request(
                &server.lock().unwrap(),
                client_id,
                opcode,
                header[1],
                &request_data,
            );
            if let Err(e) = checked {
                if send_x_error(&mut stream, e.code, sequence_number, e.value, opcode).is_err() {
                    break;
                }
                continue;
            }
            // Graphics on a window the backend has no surface for (the
            // root window) have nothing to draw on: a no-op, not an error
            if validate::draws_on_unbacked_window(&server.lock().unwrap(), opcode, &request_data) {
                log::debug!("Opcode {} on a window without a surface ignored", opcode);
                continue;
            }
        }

        // Handle X11 protocol requests - wrap in closure to handle errors gracefully
        let handle_result: Result<(), Box<dyn Error + Send + Sync>> = (|| {
            if opcode < 128 {
                super::extensions::before_core_request(&server, client_id, &header, &request_data);
            }
            match opcode {
                1 => handle_create_window(&mut stream, &header, &request_data, &server, client_id)?,
                2 => handle_change_window_attributes(
                    &mut stream,
                    &header,
                    &request_data,
                    &server,
                    client_id,
                )?,
                3 => handle_get_window_attributes(
                    &mut stream,
                    &header,
                    &request_data,
                    &server,
                    client_id,
                )?,
                4 => handle_destroy_window(&mut stream, &header, &request_data, &server)?,
                5 => handle_destroy_subwindows(&mut stream, &header, &request_data, &server)?,
                6 => handle_change_save_set(&mut stream, &header, &request_data, &server)?,
                7 => {
                    handle_reparent_window(&mut stream, &header, &request_data, &server, client_id)?
                }
                8 => handle_map_window(&mut stream, &header, &request_data, &server, client_id)?,
                9 => {
                    handle_map_subwindows(&mut stream, &header, &request_data, &server, client_id)?
                }
                10 => handle_unmap_window(&mut stream, &header, &request_data, &server)?,
                11 => handle_unmap_subwindows(&mut stream, &header, &request_data, &server)?,
                12 => handle_configure_window(
                    &mut stream,
                    &header,
                    &request_data,
                    &server,
                    client_id,
                )?,
                13 => handle_circulate_window(
                    &mut stream,
                    &header,
                    &request_data,
                    &server,
                    client_id,
                )?,
                14 => handle_get_geometry(&mut stream, &header, &request_data, &server)?,
                15 => handle_query_tree(&mut stream, &header, &request_data, &server, client_id)?,
                16 => handle_intern_atom(&mut stream, &header, &request_data, &server)?,
                17 => handle_get_atom_name(&mut stream, &header, &request_data, &server)?,
                18 => handle_change_property(&mut stream, &header, &request_data, &server)?,
                19 => handle_delete_property(&mut stream, &header, &request_data, &server)?,
                20 => handle_get_property(&mut stream, &header, &request_data, &server, client_id)?,
                21 => {
                    handle_list_properties(&mut stream, &header, &request_data, &server, client_id)?
                }
                22 => handle_set_selection_owner(
                    &mut stream,
                    &header,
                    &request_data,
                    &server,
                    client_id,
                )?,
                23 => handle_get_selection_owner(&mut stream, &header, &request_data, &server)?,
                24 => handle_convert_selection(
                    &mut stream,
                    &header,
                    &request_data,
                    &server,
                    client_id,
                )?,
                25 => handle_send_event(&mut stream, &header, &request_data, &server, client_id)?,
                26 => handle_grab_pointer(&mut stream, &header, &request_data, &server, client_id)?,
                27 => {
                    handle_ungrab_pointer(&mut stream, &header, &request_data, &server, client_id)?
                }
                28 => handle_grab_button(&mut stream, &header, &request_data, &server, client_id)?,
                29 => {
                    handle_ungrab_button(&mut stream, &header, &request_data, &server, client_id)?
                }
                30 => handle_change_active_pointer_grab(
                    &mut stream,
                    &header,
                    &request_data,
                    &server,
                    client_id,
                )?,
                31 => {
                    handle_grab_keyboard(&mut stream, &header, &request_data, &server, client_id)?
                }
                32 => {
                    handle_ungrab_keyboard(&mut stream, &header, &request_data, &server, client_id)?
                }
                33 => handle_grab_key(&mut stream, &header, &request_data, &server, client_id)?,
                34 => handle_ungrab_key(&mut stream, &header, &request_data, &server, client_id)?,
                35 => handle_allow_events(&mut stream, &header, &request_data, &server, client_id)?,
                36 => handle_grab_server(&mut stream, &header, &request_data, &server)?,
                37 => handle_ungrab_server(&mut stream, &header, &request_data, &server)?,
                38 => {
                    handle_query_pointer(&mut stream, &header, &request_data, &server, client_id)?
                }
                39 => handle_get_motion_events(&mut stream, &header, &request_data, &server)?,
                40 => handle_translate_coordinates(&mut stream, &header, &request_data, &server)?,
                41 => handle_warp_pointer(&mut stream, &header, &request_data, &server)?,
                42 => handle_set_input_focus(&mut stream, &header, &request_data, &server)?,
                43 => handle_get_input_focus(&mut stream, &header, &request_data, &server)?,
                44 => handle_query_keymap(&mut stream, &header, &request_data, &server)?,
                45 => {
                    // Track the font for cleanup on disconnect
                    if let Some(fid) =
                        handle_open_font(&mut stream, &header, &request_data, &server)?
                    {
                        let mut server = server.lock().unwrap();
                        server.track_font(client_id, fid);
                    }
                }
                46 => handle_close_font(&mut stream, &header, &request_data, &server)?,
                47 => handle_query_font(&mut stream, &header, &request_data, &server)?,
                48 => handle_query_text_extents(&mut stream, &header, &request_data, &server)?,
                49 => handle_list_fonts(&mut stream, &header, &request_data, &server)?,
                50 => handle_list_fonts_with_info(&mut stream, &header, &request_data, &server)?,
                51 => handle_set_font_path(&mut stream, &header, &request_data, &server)?,
                52 => handle_get_font_path(&mut stream, &header, &request_data, &server)?,
                53 => {
                    handle_create_pixmap(&mut stream, &header, &request_data, &server)?;
                    // Track pixmap for cleanup on disconnect
                    if request_data.len() >= 4 {
                        let pid = u32::from_le_bytes([
                            request_data[0],
                            request_data[1],
                            request_data[2],
                            request_data[3],
                        ]);
                        let mut server = server.lock().unwrap();
                        server.track_pixmap(client_id, pid);
                    }
                }
                54 => handle_free_pixmap(&mut stream, &header, &request_data, &server)?,
                55 => {
                    handle_create_gc(&mut stream, &header, &request_data, &server)?;
                    // Track GC for cleanup on disconnect
                    if request_data.len() >= 4 {
                        let cid = u32::from_le_bytes([
                            request_data[0],
                            request_data[1],
                            request_data[2],
                            request_data[3],
                        ]);
                        let mut server = server.lock().unwrap();
                        server.track_gc(client_id, cid);
                    }
                }
                56 => handle_change_gc(&mut stream, &header, &request_data, &server)?,
                57 => handle_copy_gc(&mut stream, &header, &request_data, &server)?,
                58 => handle_set_dashes(&mut stream, &header, &request_data, &server)?,
                59 => handle_set_clip_rectangles(&mut stream, &header, &request_data, &server)?,
                60 => handle_free_gc(&mut stream, &header, &request_data, &server)?,
                61 => handle_clear_area(&mut stream, &header, &request_data, &server)?,
                62 => handle_copy_area(&mut stream, &header, &request_data, &server)?,
                63 => handle_copy_plane(&mut stream, &header, &request_data, &server)?,
                73 => handle_get_image(&mut stream, &header, &request_data, &server)?,
                78 => {
                    handle_create_colormap(&mut stream, &header, &request_data, &server, client_id)?
                }
                79 => handle_free_colormap(&mut stream, &header, &request_data, &server)?,
                80 => handle_copy_colormap_and_free(
                    &mut stream,
                    &header,
                    &request_data,
                    &server,
                    client_id,
                )?,
                81 => handle_install_colormap(&mut stream, &header, &request_data, &server)?,
                82 => handle_uninstall_colormap(&mut stream, &header, &request_data, &server)?,
                83 => {
                    handle_list_installed_colormaps(&mut stream, &header, &request_data, &server)?
                }
                84 => handle_alloc_color(&mut stream, &header, &request_data, &server)?,
                85 => handle_alloc_named_color(&mut stream, &header, &request_data, &server)?,
                86 => handle_alloc_color_cells(&mut stream, &header, &request_data, &server)?,
                87 => handle_alloc_color_planes(&mut stream, &header, &request_data, &server)?,
                88 => handle_free_colors(&mut stream, &header, &request_data, &server)?,
                89 => handle_store_colors(&mut stream, &header, &request_data, &server)?,
                90 => handle_store_named_color(&mut stream, &header, &request_data, &server)?,
                91 => handle_query_colors(&mut stream, &header, &request_data, &server)?,
                92 => handle_lookup_color(&mut stream, &header, &request_data, &server)?,
                93 => {
                    handle_create_cursor(&mut stream, &header, &request_data, &server)?;
                    // Track cursor for cleanup on disconnect
                    if request_data.len() >= 4 {
                        let cid = u32::from_le_bytes([
                            request_data[0],
                            request_data[1],
                            request_data[2],
                            request_data[3],
                        ]);
                        let mut server = server.lock().unwrap();
                        server.track_cursor(client_id, cid);
                    }
                }
                94 => {
                    handle_create_glyph_cursor(&mut stream, &header, &request_data, &server)?;
                    // Track cursor for cleanup on disconnect
                    if request_data.len() >= 4 {
                        let cid = u32::from_le_bytes([
                            request_data[0],
                            request_data[1],
                            request_data[2],
                            request_data[3],
                        ]);
                        let mut server = server.lock().unwrap();
                        server.track_cursor(client_id, cid);
                    }
                }
                95 => handle_free_cursor(&mut stream, &header, &request_data, &server)?,
                96 => handle_recolor_cursor(&mut stream, &header, &request_data, &server)?,
                97 => handle_query_best_size(&mut stream, &header, &request_data, &server)?,
                98 => handle_query_extension(&mut stream, &header, &request_data, &server)?,
                99 => handle_list_extensions(&mut stream, &header, &request_data, &server)?,
                104 => handle_bell(&mut stream, &header, &request_data, &server)?,
                100 => {
                    handle_change_keyboard_mapping(&mut stream, &header, &request_data, &server)?
                }
                101 => handle_get_keyboard_mapping(&mut stream, &header, &request_data, &server)?,
                102 => {
                    handle_change_keyboard_control(&mut stream, &header, &request_data, &server)?
                }
                103 => handle_get_keyboard_control(&mut stream, &header, &request_data, &server)?,
                105 => handle_change_pointer_control(&mut stream, &header, &request_data, &server)?,
                106 => handle_get_pointer_control(&mut stream, &header, &request_data, &server)?,
                107 => handle_set_screen_saver(&mut stream, &header, &request_data, &server)?,
                108 => handle_get_screen_saver(&mut stream, &header, &request_data, &server)?,
                109 => handle_change_hosts(&mut stream, &header, &request_data, &server)?,
                110 => handle_list_hosts(&mut stream, &header, &request_data, &server)?,
                111 => handle_set_access_control(&mut stream, &header, &request_data, &server)?,
                112 => handle_set_close_down_mode(
                    &mut stream,
                    &header,
                    &request_data,
                    &server,
                    client_id,
                )?,
                113 => handle_kill_client(&mut stream, &header, &request_data, &server)?,
                114 => handle_rotate_properties(&mut stream, &header, &request_data, &server)?,
                115 => handle_force_screen_saver(&mut stream, &header, &request_data, &server)?,
                116 => handle_set_pointer_mapping(&mut stream, &header, &request_data, &server)?,
                117 => handle_get_pointer_mapping(&mut stream, &header, &request_data, &server)?,
                118 => handle_set_modifier_mapping(&mut stream, &header, &request_data, &server)?,
                119 => handle_get_modifier_mapping(&mut stream, &header, &request_data, &server)?,
                127 => handle_no_operation(&mut stream, &header, &request_data, &server)?,
                64 => handle_poly_point(&mut stream, &header, &request_data, &server)?,
                65 => handle_poly_line(&mut stream, &header, &request_data, &server)?,
                66 => handle_poly_segment(&mut stream, &header, &request_data, &server)?,
                67 => handle_poly_rectangle(&mut stream, &header, &request_data, &server)?,
                68 => handle_poly_arc(&mut stream, &header, &request_data, &server)?,
                69 => handle_fill_poly(&mut stream, &header, &request_data, &server)?,
                70 => handle_poly_fill_rectangle(&mut stream, &header, &request_data, &server)?,
                71 => handle_poly_fill_arc(&mut stream, &header, &request_data, &server)?,
                72 => handle_put_image(&mut stream, &header, &request_data, &server)?,
                74 => handle_poly_text8(&mut stream, &header, &request_data, &server)?,
                75 => handle_poly_text16(&mut stream, &header, &request_data, &server)?,
                76 => handle_image_text8(&mut stream, &header, &request_data, &server)?,
                77 => handle_image_text16(&mut stream, &header, &request_data, &server)?,
                // Extension opcodes (129+)
                129..=255 => {
                    // Replies may carry descriptors (MIT-SHM CreateSegment)
                    let mut reply = Vec::new();
                    super::extensions::handle_extension_request(
                        &mut reply,
                        &header,
                        &request_data,
                        opcode,
                        client_id,
                        &server,
                    )?;
                    #[cfg(unix)]
                    {
                        let fds = server.lock().unwrap().take_outgoing_fds(client_id);
                        stream.write_with_fds(&reply, fds)?;
                    }
                    #[cfg(not(unix))]
                    stream.write_all(&reply)?;
                }
                _ => {
                    log::debug!("Unhandled opcode: {}", opcode);
                    send_x_error(
                        &mut stream,
                        error_code::BAD_REQUEST,
                        sequence_number,
                        0,
                        opcode,
                    )?;
                }
            }
            super::extensions::observe_core_request(&server, client_id, &header, &request_data);
            Ok(())
        })();

        // If handler returned an error, log it and disconnect the client
        if let Err(e) = handle_result {
            log::warn!(
                "Client {} handler error (opcode {}): {}",
                client_id,
                opcode,
                e
            );
            break;
        }
    }

    // Release the client's state and (unless retained) its resources
    server.lock().unwrap().disconnect_client(client_id);
    log::info!("Client {} disconnected", client_id);

    Ok(())
}

fn create_setup_response(server: &Server, client_id: u32) -> SetupResponse {
    use crate::protocol::*;

    // Get screen info from the backend
    let screen_info = server.get_screen_info();

    SetupResponse::Success(SetupSuccess {
        protocol_major_version: 11,
        protocol_minor_version: 0,
        release_number: 1,
        resource_id_base: Server::resource_id_base_for(client_id),
        resource_id_mask: Server::RESOURCE_ID_MASK,
        motion_buffer_size: 256,
        maximum_request_length: 65535,
        image_byte_order: ByteOrder::LSBFirst,
        bitmap_format_bit_order: ByteOrder::LSBFirst,
        bitmap_format_scanline_unit: 32,
        bitmap_format_scanline_pad: 32,
        min_keycode: server.keyboard_layout().min_keycode(),
        max_keycode: server.keyboard_layout().max_keycode(),
        vendor: "X11Anywhere".to_string(),
        pixmap_formats: validate::pixmap_formats(screen_info.root_depth)
            .into_iter()
            .map(|(depth, bits_per_pixel)| Format {
                depth,
                bits_per_pixel,
                scanline_pad: 32,
            })
            .collect(),
        roots: vec![Screen {
            root: server.root_window(),
            default_colormap: Colormap::new(0x20),
            white_pixel: screen_info.white_pixel,
            black_pixel: screen_info.black_pixel,
            current_input_masks: 0,
            width_in_pixels: screen_info.width,
            height_in_pixels: screen_info.height,
            width_in_millimeters: screen_info.width_mm,
            height_in_millimeters: screen_info.height_mm,
            min_installed_maps: 1,
            max_installed_maps: 1,
            root_visual: screen_info.root_visual,
            backing_stores: 0,
            save_unders: false,
            root_depth: screen_info.root_depth,
            allowed_depths: vec![Depth {
                depth: screen_info.root_depth,
                visuals: vec![VisualType {
                    visual_id: screen_info.root_visual,
                    class: 4, // TrueColor
                    bits_per_rgb_value: 8,
                    colormap_entries: 256,
                    red_mask: 0xFF0000,
                    green_mask: 0x00FF00,
                    blue_mask: 0x0000FF,
                }],
            }],
        }],
    })
}

/// Length / opcode validation of a core request (opcode < 128): the error
/// code to send instead of handling it, if any
fn core_request_check(opcode: u8, body_len: usize) -> Option<u8> {
    if opcode >= 128 {
        return None;
    }
    match crate::protocol::limits::core_request_min_len(opcode) {
        None => Some(error_code::BAD_REQUEST),
        Some(min) if body_len < min => Some(error_code::BAD_LENGTH),
        Some(_) => None,
    }
}

/// Sequence number of the current request (the dispatcher stores it in
/// header bytes 2-3)
fn request_sequence(header: &[u8]) -> u16 {
    u16::from_le_bytes([header[2], header[3]])
}

fn rd_u32(data: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes([
        data[offset],
        data[offset + 1],
        data[offset + 2],
        data[offset + 3],
    ])
}

fn rd_u16(data: &[u8], offset: usize) -> u16 {
    u16::from_le_bytes([data[offset], data[offset + 1]])
}

fn rd_i16(data: &[u8], offset: usize) -> i16 {
    i16::from_le_bytes([data[offset], data[offset + 1]])
}

/// Send a core protocol error to the client
fn send_x_error<S: Write>(
    stream: &mut S,
    code: u8,
    sequence: u16,
    bad_value: u32,
    major_opcode: u8,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    let mut error = [0u8; 32];
    error[1] = code;
    error[2..4].copy_from_slice(&sequence.to_le_bytes());
    error[4..8].copy_from_slice(&bad_value.to_le_bytes());
    error[10] = major_opcode;
    stream.write_all(&error)?;
    Ok(())
}

fn send_setup_response<S: Write>(
    stream: &mut S,
    response: &SetupResponse,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    use crate::protocol::ByteOrder;

    response.encode(stream, ByteOrder::LSBFirst)?;
    stream.flush()?;
    Ok(())
}

// Request handlers with actual implementation
fn handle_create_window<S: Write>(
    stream: &mut S,
    header: &[u8],
    data: &[u8],
    server: &Arc<Mutex<Server>>,
    client_id: u32,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    use crate::protocol::{Window, WindowClass};

    // Format: wid(4), parent(4), x(2), y(2), width(2), height(2),
    // border_width(2), class(2), visual(4), value-mask(4), value-list(...)
    if data.len() < 28 {
        log::warn!("CreateWindow request too short");
        return Ok(());
    }
    let sequence = request_sequence(header);
    let wid = rd_u32(data, 0);
    let parent = rd_u32(data, 4);
    let x = rd_i16(data, 8);
    let y = rd_i16(data, 10);
    let width = rd_u16(data, 12);
    let height = rd_u16(data, 14);
    let border_width = rd_u16(data, 16);
    let class = rd_u16(data, 18);
    let visual = rd_u32(data, 20);
    let value_mask = rd_u32(data, 24);
    let attrs = WindowAttributes::parse(value_mask, &data[28..]);

    log::debug!(
        "CreateWindow: wid=0x{:x}, parent=0x{:x}, {}x{} at ({},{}), attrs={:?}",
        wid,
        parent,
        width,
        height,
        x,
        y,
        attrs
    );

    let window_class = match class {
        0 => WindowClass::CopyFromParent,
        1 => WindowClass::InputOutput,
        2 => WindowClass::InputOnly,
        _ => return send_x_error(stream, error_code::BAD_VALUE, sequence, class as u32, 1),
    };

    let mut server = server.lock().unwrap();
    if !server.window_exists(Window::new(parent)) {
        return send_x_error(stream, error_code::BAD_WINDOW, sequence, parent, 1);
    }
    if server.window_exists(Window::new(wid)) {
        return send_x_error(stream, 14, sequence, wid, 1); // BadIDChoice
    }
    if server.window_limit_reached(client_id) {
        return send_x_error(stream, error_code::BAD_ALLOC, sequence, 0, 1);
    }
    if let Err((code, value)) =
        server.check_new_window_attributes(Window::new(parent), window_class, &attrs)
    {
        return send_x_error(stream, code, sequence, value, 1);
    }
    server.create_window(
        client_id,
        Window::new(wid),
        Window::new(parent),
        x,
        y,
        width,
        height,
        border_width,
        window_class,
        crate::protocol::VisualID::new(visual),
        &attrs,
    )?;
    server.track_window(client_id, wid);

    Ok(())
}

fn handle_map_window<S: Write>(
    stream: &mut S,
    header: &[u8],
    data: &[u8],
    server: &Arc<Mutex<Server>>,
    client_id: u32,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    if data.len() < 4 {
        log::warn!("MapWindow request too short");
        return Ok(());
    }
    let window_id = rd_u32(data, 0);
    let sequence = request_sequence(header);
    log::debug!("MapWindow: window=0x{:x}, seq={}", window_id, sequence);

    let window = crate::protocol::Window::new(window_id);
    let mut server = server.lock().unwrap();
    if !server.window_exists(window) {
        return send_x_error(stream, error_code::BAD_WINDOW, sequence, window_id, 8);
    }
    // MapNotify / Expose events are queued for the selecting clients
    server.map_window(window, client_id)?;
    Ok(())
}

fn handle_map_subwindows<S: Write>(
    stream: &mut S,
    header: &[u8],
    data: &[u8],
    server: &Arc<Mutex<Server>>,
    client_id: u32,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    if data.len() < 4 {
        log::warn!("MapSubwindows request too short");
        return Ok(());
    }
    let parent_id = rd_u32(data, 0);
    let sequence = request_sequence(header);
    log::debug!("MapSubwindows: parent=0x{:x}, seq={}", parent_id, sequence);

    let parent = crate::protocol::Window::new(parent_id);
    let mut server = server.lock().unwrap();
    if !server.window_exists(parent) {
        return send_x_error(stream, error_code::BAD_WINDOW, sequence, parent_id, 9);
    }
    server.map_subwindows(parent, client_id)?;
    Ok(())
}

fn handle_unmap_window<S: Write>(
    stream: &mut S,
    header: &[u8],
    data: &[u8],
    server: &Arc<Mutex<Server>>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    if data.len() < 4 {
        log::warn!("UnmapWindow request too short");
        return Ok(());
    }
    let window = rd_u32(data, 0);
    log::debug!("UnmapWindow: window=0x{:x}", window);

    let mut server = server.lock().unwrap();
    let w = crate::protocol::Window::new(window);
    if !server.window_exists(w) {
        return send_x_error(
            stream,
            error_code::BAD_WINDOW,
            request_sequence(header),
            window,
            10,
        );
    }
    server.unmap_window(w)?;
    Ok(())
}

fn handle_destroy_window<S: Write>(
    stream: &mut S,
    header: &[u8],
    data: &[u8],
    server: &Arc<Mutex<Server>>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    if data.len() < 4 {
        log::warn!("DestroyWindow request too short");
        return Ok(());
    }
    let window = rd_u32(data, 0);
    log::debug!("DestroyWindow: window=0x{:x}", window);

    let mut server = server.lock().unwrap();
    let w = crate::protocol::Window::new(window);
    if !server.window_exists(w) {
        return send_x_error(
            stream,
            error_code::BAD_WINDOW,
            request_sequence(header),
            window,
            4,
        );
    }
    server.destroy_window(w)?;
    Ok(())
}

fn handle_reparent_window<S: Write>(
    stream: &mut S,
    header: &[u8],
    data: &[u8],
    server: &Arc<Mutex<Server>>,
    client_id: u32,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    if data.len() < 12 {
        log::warn!("ReparentWindow request too short");
        return Ok(());
    }
    let window = rd_u32(data, 0);
    let parent = rd_u32(data, 4);
    let x = rd_i16(data, 8);
    let y = rd_i16(data, 10);
    let sequence = request_sequence(header);
    log::debug!(
        "ReparentWindow: window=0x{:x}, parent=0x{:x}, x={}, y={}",
        window,
        parent,
        x,
        y
    );

    let w = crate::protocol::Window::new(window);
    let p = crate::protocol::Window::new(parent);
    let mut server = server.lock().unwrap();
    if !server.window_exists(w) {
        return send_x_error(stream, error_code::BAD_WINDOW, sequence, window, 7);
    }
    if !server.window_exists(p) {
        return send_x_error(stream, error_code::BAD_WINDOW, sequence, parent, 7);
    }
    if w == server.root_window() || p == w || server.is_inferior(w, p) {
        return send_x_error(stream, error_code::BAD_MATCH, sequence, 0, 7);
    }
    server.reparent_window(w, p, x, y, client_id)?;
    Ok(())
}

fn handle_destroy_subwindows<S: Write>(
    stream: &mut S,
    header: &[u8],
    data: &[u8],
    server: &Arc<Mutex<Server>>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    if data.len() < 4 {
        log::warn!("DestroySubwindows request too short");
        return Ok(());
    }
    let window = rd_u32(data, 0);
    log::debug!("DestroySubwindows: window=0x{:x}", window);

    let parent = crate::protocol::Window::new(window);
    let mut server = server.lock().unwrap();
    if !server.window_exists(parent) {
        return send_x_error(
            stream,
            error_code::BAD_WINDOW,
            request_sequence(header),
            window,
            5,
        );
    }
    // Children are destroyed in bottom-to-top stacking order
    for child in server.get_children(parent) {
        server.destroy_window(child)?;
    }
    Ok(())
}

fn handle_unmap_subwindows<S: Write>(
    stream: &mut S,
    header: &[u8],
    data: &[u8],
    server: &Arc<Mutex<Server>>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    if data.len() < 4 {
        log::warn!("UnmapSubwindows request too short");
        return Ok(());
    }
    let window = rd_u32(data, 0);
    log::debug!("UnmapSubwindows: window=0x{:x}", window);

    let parent = crate::protocol::Window::new(window);
    let mut server = server.lock().unwrap();
    if !server.window_exists(parent) {
        return send_x_error(
            stream,
            error_code::BAD_WINDOW,
            request_sequence(header),
            window,
            11,
        );
    }
    server.unmap_subwindows(parent)?;
    Ok(())
}

fn handle_change_save_set<S: Write>(
    _stream: &mut S,
    header: &[u8],
    data: &[u8],
    _server: &Arc<Mutex<Server>>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    // Parse ChangeSaveSet request: mode(1 in header), window(4)
    if data.len() < 4 {
        log::warn!("ChangeSaveSet request too short");
        return Ok(());
    }

    let mode = header[1]; // 0=Insert, 1=Delete
    let window = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);

    log::debug!(
        "ChangeSaveSet: mode={} ({}), window=0x{:x}",
        mode,
        if mode == 0 { "Insert" } else { "Delete" },
        window
    );

    // Save-set is used by window managers to ensure client windows
    // are preserved if the WM crashes. For this implementation,
    // we just acknowledge the request.
    Ok(())
}

fn handle_circulate_window<S: Write>(
    stream: &mut S,
    header: &[u8],
    data: &[u8],
    server: &Arc<Mutex<Server>>,
    client_id: u32,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    // direction(header[1]: 0=RaiseLowest, 1=LowerHighest), window(4)
    if data.len() < 4 {
        log::warn!("CirculateWindow request too short");
        return Ok(());
    }
    let direction = header[1];
    let window = rd_u32(data, 0);
    let sequence = request_sequence(header);
    log::debug!(
        "CirculateWindow: direction={}, window=0x{:x}",
        direction,
        window
    );
    if direction > 1 {
        return send_x_error(
            stream,
            error_code::BAD_VALUE,
            sequence,
            direction as u32,
            13,
        );
    }
    let w = crate::protocol::Window::new(window);
    let mut server = server.lock().unwrap();
    if !server.window_exists(w) {
        return send_x_error(stream, error_code::BAD_WINDOW, sequence, window, 13);
    }
    server.circulate_window(w, direction, client_id)?;
    Ok(())
}

fn handle_configure_window<S: Write>(
    stream: &mut S,
    header: &[u8],
    data: &[u8],
    server: &Arc<Mutex<Server>>,
    client_id: u32,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    // Format: window(4), value-mask(2), pad(2), values(...)
    if data.len() < 8 {
        log::warn!("ConfigureWindow request too short");
        return Ok(());
    }
    let window = rd_u32(data, 0);
    let value_mask = rd_u16(data, 4);
    let changes = WindowChanges::parse(value_mask, &data[8..]);
    let sequence = request_sequence(header);
    log::debug!(
        "ConfigureWindow: window=0x{:x}, mask=0x{:x}, changes={:?}",
        window,
        value_mask,
        changes
    );

    let w = crate::protocol::Window::new(window);
    let mut server = server.lock().unwrap();
    if !server.window_exists(w) {
        return send_x_error(stream, error_code::BAD_WINDOW, sequence, window, 12);
    }
    if let Some(sibling) = changes.sibling {
        if !server.window_exists(sibling) {
            return send_x_error(
                stream,
                error_code::BAD_WINDOW,
                sequence,
                sibling.id().get(),
                12,
            );
        }
        if changes.stack_mode.is_none()
            || sibling == w
            || server.parent_of(sibling) != server.parent_of(w)
        {
            return send_x_error(stream, error_code::BAD_MATCH, sequence, 0, 12);
        }
    }
    if changes.width == Some(0) || changes.height == Some(0) {
        return send_x_error(stream, error_code::BAD_VALUE, sequence, 0, 12);
    }
    server.configure_window(w, &changes, client_id)?;
    Ok(())
}

fn handle_create_gc<S: Write>(
    _stream: &mut S,
    _header: &[u8],
    data: &[u8],
    server: &Arc<Mutex<Server>>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    // Parse CreateGC request: cid(4), drawable(4), value-mask(4), value-list(...)
    if data.len() < 12 {
        log::warn!("CreateGC request too short");
        return Ok(());
    }

    let cid = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
    let drawable = u32::from_le_bytes([data[4], data[5], data[6], data[7]]);
    let value_mask = u32::from_le_bytes([data[8], data[9], data[10], data[11]]);
    let values = crate::backend::parse_gc_value_list(value_mask, &data[12..], true);

    log::debug!(
        "CreateGC: cid=0x{:x}, drawable=0x{:x}, mask=0x{:x}, values={:?}",
        cid,
        drawable,
        value_mask,
        values
    );

    let mut server = server.lock().unwrap();
    // Resolve the drawable - could be a window or pixmap
    let resolved_drawable = server.resolve_drawable(drawable);
    server.create_gc(
        crate::protocol::GContext::new(cid),
        resolved_drawable,
        &values,
    )?;

    Ok(())
}

fn handle_change_gc<S: Write>(
    _stream: &mut S,
    _header: &[u8],
    data: &[u8],
    server: &Arc<Mutex<Server>>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    // Parse ChangeGC request: gc(4), value-mask(4), value-list(...)
    if data.len() < 8 {
        log::warn!("ChangeGC request too short");
        return Ok(());
    }

    let gc = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
    let value_mask = u32::from_le_bytes([data[4], data[5], data[6], data[7]]);
    let values = crate::backend::parse_gc_value_list(value_mask, &data[8..], true);

    log::debug!(
        "ChangeGC: gc=0x{:x}, mask=0x{:x}, values={:?}",
        gc,
        value_mask,
        values
    );

    let mut server = server.lock().unwrap();
    server.change_gc(crate::protocol::GContext::new(gc), &values)?;

    Ok(())
}

fn handle_copy_gc<S: Write>(
    _stream: &mut S,
    _header: &[u8],
    data: &[u8],
    server: &Arc<Mutex<Server>>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    // Parse CopyGC request: src_gc(4), dst_gc(4), value_mask(4)
    if data.len() < 12 {
        log::warn!("CopyGC request too short");
        return Ok(());
    }

    let src_gc = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
    let dst_gc = u32::from_le_bytes([data[4], data[5], data[6], data[7]]);
    let value_mask = u32::from_le_bytes([data[8], data[9], data[10], data[11]]);

    log::debug!(
        "CopyGC: src_gc=0x{:x}, dst_gc=0x{:x}, value_mask=0x{:x}",
        src_gc,
        dst_gc,
        value_mask
    );

    let mut server = server.lock().unwrap();
    server.copy_gc(
        crate::protocol::GContext::new(src_gc),
        crate::protocol::GContext::new(dst_gc),
        value_mask,
    )?;

    Ok(())
}

fn handle_poly_fill_rectangle<S: Write>(
    _stream: &mut S,
    _header: &[u8],
    data: &[u8],
    server: &Arc<Mutex<Server>>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    // Parse PolyFillRectangle request: drawable(4), gc(4), rectangles(...)
    if data.len() < 8 {
        log::warn!("PolyFillRectangle request too short");
        return Ok(());
    }

    let drawable = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
    let gc = u32::from_le_bytes([data[4], data[5], data[6], data[7]]);

    // Parse rectangles (each is 8 bytes: x, y, width, height)
    let mut rectangles = Vec::new();
    let mut offset = 8;
    while offset + 8 <= data.len() {
        let x = i16::from_le_bytes([data[offset], data[offset + 1]]);
        let y = i16::from_le_bytes([data[offset + 2], data[offset + 3]]);
        let width = u16::from_le_bytes([data[offset + 4], data[offset + 5]]);
        let height = u16::from_le_bytes([data[offset + 6], data[offset + 7]]);
        rectangles.push(crate::protocol::Rectangle {
            x,
            y,
            width,
            height,
        });
        offset += 8;
    }

    log::debug!(
        "PolyFillRectangle: drawable=0x{:x}, gc=0x{:x}, {} rectangles",
        drawable,
        gc,
        rectangles.len()
    );

    let mut server = server.lock().unwrap();
    // Resolve the drawable - could be a window or pixmap
    let resolved_drawable = server.resolve_drawable(drawable);
    server.fill_rectangles(
        resolved_drawable,
        crate::protocol::GContext::new(gc),
        &rectangles,
    )?;

    Ok(())
}

fn handle_poly_point<S: Write>(
    _stream: &mut S,
    header: &[u8],
    data: &[u8],
    server: &Arc<Mutex<Server>>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    // Parse PolyPoint request: drawable(4), gc(4), points(...)
    if data.len() < 8 {
        log::warn!("PolyPoint request too short");
        return Ok(());
    }

    let coordinate_mode = header[1]; // 0=Origin, 1=Previous
    let drawable = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
    let gc = u32::from_le_bytes([data[4], data[5], data[6], data[7]]);

    // Parse points (each is 4 bytes: x, y)
    let mut points = Vec::new();
    let mut offset = 8;
    let mut prev_x = 0i16;
    let mut prev_y = 0i16;
    while offset + 4 <= data.len() {
        let mut x = i16::from_le_bytes([data[offset], data[offset + 1]]);
        let mut y = i16::from_le_bytes([data[offset + 2], data[offset + 3]]);
        if coordinate_mode == 1 && !points.is_empty() {
            x += prev_x;
            y += prev_y;
        }
        points.push(crate::protocol::Point { x, y });
        prev_x = x;
        prev_y = y;
        offset += 4;
    }

    log::debug!(
        "PolyPoint: drawable=0x{:x}, gc=0x{:x}, {} points",
        drawable,
        gc,
        points.len()
    );

    let mut server = server.lock().unwrap();
    let resolved_drawable = server.resolve_drawable(drawable);
    server.draw_points(
        resolved_drawable,
        crate::protocol::GContext::new(gc),
        &points,
    )?;

    Ok(())
}

fn handle_poly_line<S: Write>(
    _stream: &mut S,
    header: &[u8],
    data: &[u8],
    server: &Arc<Mutex<Server>>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    // Parse PolyLine request: drawable(4), gc(4), points(...)
    if data.len() < 8 {
        log::warn!("PolyLine request too short");
        return Ok(());
    }

    let coordinate_mode = header[1]; // 0=Origin, 1=Previous
    let drawable = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
    let gc = u32::from_le_bytes([data[4], data[5], data[6], data[7]]);

    // Parse points (each is 4 bytes: x, y)
    let mut points = Vec::new();
    let mut offset = 8;
    let mut prev_x = 0i16;
    let mut prev_y = 0i16;
    while offset + 4 <= data.len() {
        let mut x = i16::from_le_bytes([data[offset], data[offset + 1]]);
        let mut y = i16::from_le_bytes([data[offset + 2], data[offset + 3]]);
        if coordinate_mode == 1 && !points.is_empty() {
            x += prev_x;
            y += prev_y;
        }
        points.push(crate::protocol::Point { x, y });
        prev_x = x;
        prev_y = y;
        offset += 4;
    }

    log::debug!(
        "PolyLine: drawable=0x{:x}, gc=0x{:x}, {} points",
        drawable,
        gc,
        points.len()
    );

    let mut server = server.lock().unwrap();
    let resolved_drawable = server.resolve_drawable(drawable);
    server.draw_lines(
        resolved_drawable,
        crate::protocol::GContext::new(gc),
        &points,
    )?;

    Ok(())
}

fn handle_poly_segment<S: Write>(
    _stream: &mut S,
    _header: &[u8],
    data: &[u8],
    server: &Arc<Mutex<Server>>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    // Parse PolySegment request: drawable(4), gc(4), segments(...)
    if data.len() < 8 {
        log::warn!("PolySegment request too short");
        return Ok(());
    }

    let drawable = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
    let gc = u32::from_le_bytes([data[4], data[5], data[6], data[7]]);

    // Parse segments (each is 8 bytes: x1, y1, x2, y2)
    let mut segments = Vec::new();
    let mut offset = 8;
    while offset + 8 <= data.len() {
        let x1 = i16::from_le_bytes([data[offset], data[offset + 1]]);
        let y1 = i16::from_le_bytes([data[offset + 2], data[offset + 3]]);
        let x2 = i16::from_le_bytes([data[offset + 4], data[offset + 5]]);
        let y2 = i16::from_le_bytes([data[offset + 6], data[offset + 7]]);
        segments.push((x1, y1, x2, y2));
        offset += 8;
    }

    log::debug!(
        "PolySegment: drawable=0x{:x}, gc=0x{:x}, {} segments",
        drawable,
        gc,
        segments.len()
    );

    let mut server = server.lock().unwrap();
    let resolved_drawable = server.resolve_drawable(drawable);
    server.draw_segments(
        resolved_drawable,
        crate::protocol::GContext::new(gc),
        &segments,
    )?;

    Ok(())
}

fn handle_poly_rectangle<S: Write>(
    _stream: &mut S,
    _header: &[u8],
    data: &[u8],
    server: &Arc<Mutex<Server>>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    // Parse PolyRectangle request: drawable(4), gc(4), rectangles(...)
    if data.len() < 8 {
        log::warn!("PolyRectangle request too short");
        return Ok(());
    }

    let drawable = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
    let gc = u32::from_le_bytes([data[4], data[5], data[6], data[7]]);

    // Parse rectangles (each is 8 bytes: x, y, width, height)
    let mut rectangles = Vec::new();
    let mut offset = 8;
    while offset + 8 <= data.len() {
        let x = i16::from_le_bytes([data[offset], data[offset + 1]]);
        let y = i16::from_le_bytes([data[offset + 2], data[offset + 3]]);
        let width = u16::from_le_bytes([data[offset + 4], data[offset + 5]]);
        let height = u16::from_le_bytes([data[offset + 6], data[offset + 7]]);
        rectangles.push(crate::protocol::Rectangle {
            x,
            y,
            width,
            height,
        });
        offset += 8;
    }

    log::debug!(
        "PolyRectangle: drawable=0x{:x}, gc=0x{:x}, {} rectangles",
        drawable,
        gc,
        rectangles.len()
    );

    let mut server = server.lock().unwrap();
    let resolved_drawable = server.resolve_drawable(drawable);
    server.draw_rectangles(
        resolved_drawable,
        crate::protocol::GContext::new(gc),
        &rectangles,
    )?;

    Ok(())
}

fn handle_poly_arc<S: Write>(
    _stream: &mut S,
    _header: &[u8],
    data: &[u8],
    server: &Arc<Mutex<Server>>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    // Parse PolyArc request: drawable(4), gc(4), arcs(...)
    if data.len() < 8 {
        log::warn!("PolyArc request too short");
        return Ok(());
    }

    let drawable = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
    let gc = u32::from_le_bytes([data[4], data[5], data[6], data[7]]);

    // Parse arcs (each is 12 bytes: x, y, width, height, angle1, angle2)
    let mut arcs = Vec::new();
    let mut offset = 8;
    while offset + 12 <= data.len() {
        let x = i16::from_le_bytes([data[offset], data[offset + 1]]);
        let y = i16::from_le_bytes([data[offset + 2], data[offset + 3]]);
        let width = u16::from_le_bytes([data[offset + 4], data[offset + 5]]);
        let height = u16::from_le_bytes([data[offset + 6], data[offset + 7]]);
        let angle1 = i16::from_le_bytes([data[offset + 8], data[offset + 9]]);
        let angle2 = i16::from_le_bytes([data[offset + 10], data[offset + 11]]);
        arcs.push(crate::protocol::Arc {
            x,
            y,
            width,
            height,
            angle1,
            angle2,
        });
        offset += 12;
    }

    log::debug!(
        "PolyArc: drawable=0x{:x}, gc=0x{:x}, {} arcs",
        drawable,
        gc,
        arcs.len()
    );

    let mut server = server.lock().unwrap();
    let resolved_drawable = server.resolve_drawable(drawable);
    server.draw_arcs(resolved_drawable, crate::protocol::GContext::new(gc), &arcs)?;

    Ok(())
}

fn handle_fill_poly<S: Write>(
    _stream: &mut S,
    header: &[u8],
    data: &[u8],
    server: &Arc<Mutex<Server>>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    // Parse FillPoly request: drawable(4), gc(4), shape(1), coordinate-mode(1), pad(2), points(...)
    if data.len() < 12 {
        log::warn!("FillPoly request too short");
        return Ok(());
    }

    let drawable = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
    let gc = u32::from_le_bytes([data[4], data[5], data[6], data[7]]);
    let _shape = data[8]; // 0=Complex, 1=Nonconvex, 2=Convex
    let coordinate_mode = data[9]; // 0=Origin, 1=Previous

    // Parse points (each is 4 bytes: x, y)
    let mut points = Vec::new();
    let mut offset = 12;
    let mut prev_x = 0i16;
    let mut prev_y = 0i16;
    while offset + 4 <= data.len() {
        let mut x = i16::from_le_bytes([data[offset], data[offset + 1]]);
        let mut y = i16::from_le_bytes([data[offset + 2], data[offset + 3]]);
        if coordinate_mode == 1 && !points.is_empty() {
            x += prev_x;
            y += prev_y;
        }
        points.push(crate::protocol::Point { x, y });
        prev_x = x;
        prev_y = y;
        offset += 4;
    }

    log::debug!(
        "FillPoly: drawable=0x{:x}, gc=0x{:x}, {} points",
        drawable,
        gc,
        points.len()
    );

    let _ = header; // suppress unused warning

    let mut server = server.lock().unwrap();
    let resolved_drawable = server.resolve_drawable(drawable);
    server.fill_polygon(
        resolved_drawable,
        crate::protocol::GContext::new(gc),
        &points,
    )?;

    Ok(())
}

fn handle_poly_fill_arc<S: Write>(
    _stream: &mut S,
    _header: &[u8],
    data: &[u8],
    server: &Arc<Mutex<Server>>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    // Parse PolyFillArc request: drawable(4), gc(4), arcs(...)
    if data.len() < 8 {
        log::warn!("PolyFillArc request too short");
        return Ok(());
    }

    let drawable = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
    let gc = u32::from_le_bytes([data[4], data[5], data[6], data[7]]);

    // Parse arcs (each is 12 bytes: x, y, width, height, angle1, angle2)
    let mut arcs = Vec::new();
    let mut offset = 8;
    while offset + 12 <= data.len() {
        let x = i16::from_le_bytes([data[offset], data[offset + 1]]);
        let y = i16::from_le_bytes([data[offset + 2], data[offset + 3]]);
        let width = u16::from_le_bytes([data[offset + 4], data[offset + 5]]);
        let height = u16::from_le_bytes([data[offset + 6], data[offset + 7]]);
        let angle1 = i16::from_le_bytes([data[offset + 8], data[offset + 9]]);
        let angle2 = i16::from_le_bytes([data[offset + 10], data[offset + 11]]);
        arcs.push(crate::protocol::Arc {
            x,
            y,
            width,
            height,
            angle1,
            angle2,
        });
        offset += 12;
    }

    log::debug!(
        "PolyFillArc: drawable=0x{:x}, gc=0x{:x}, {} arcs",
        drawable,
        gc,
        arcs.len()
    );

    let mut server = server.lock().unwrap();
    let resolved_drawable = server.resolve_drawable(drawable);
    server.fill_arcs(resolved_drawable, crate::protocol::GContext::new(gc), &arcs)?;

    Ok(())
}

fn handle_copy_area<S: Write>(
    stream: &mut S,
    header: &[u8],
    data: &[u8],
    server: &Arc<Mutex<Server>>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    // Parse CopyArea request:
    // src-drawable(4), dst-drawable(4), gc(4), src-x(2), src-y(2), dst-x(2), dst-y(2), width(2), height(2)
    if data.len() < 24 {
        log::warn!("CopyArea request too short");
        return Ok(());
    }

    let src_drawable = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
    let dst_drawable = u32::from_le_bytes([data[4], data[5], data[6], data[7]]);
    let gc = u32::from_le_bytes([data[8], data[9], data[10], data[11]]);
    let src_x = i16::from_le_bytes([data[12], data[13]]);
    let src_y = i16::from_le_bytes([data[14], data[15]]);
    let dst_x = i16::from_le_bytes([data[16], data[17]]);
    let dst_y = i16::from_le_bytes([data[18], data[19]]);
    let width = u16::from_le_bytes([data[20], data[21]]);
    let height = u16::from_le_bytes([data[22], data[23]]);

    log::debug!(
        "CopyArea: src=0x{:x}, dst=0x{:x}, gc=0x{:x}, ({},{}) -> ({},{}), {}x{}",
        src_drawable,
        dst_drawable,
        gc,
        src_x,
        src_y,
        dst_x,
        dst_y,
        width,
        height
    );

    let exposures = {
        let mut server = server.lock().unwrap();
        let resolved_src = server.resolve_drawable(src_drawable);
        let resolved_dst = server.resolve_drawable(dst_drawable);
        server.copy_area(
            resolved_src,
            resolved_dst,
            crate::protocol::GContext::new(gc),
            src_x,
            src_y,
            dst_x,
            dst_y,
            width,
            height,
        )?;
        copy_exposures(
            &server,
            gc,
            resolved_src,
            resolved_dst,
            (src_x, src_y, width, height),
            (dst_x, dst_y),
        )
    };
    if let Some(regions) = exposures {
        send_copy_exposures(stream, request_sequence(header), dst_drawable, 62, &regions)?;
    }

    Ok(())
}

/// GraphicsExposure regions of a CopyArea/CopyPlane: the destination areas
/// whose source was outside the source drawable or clipped by its
/// ancestors. None when the GC has graphics-exposures off (or is invalid).
fn copy_exposures(
    server: &Server,
    gc: u32,
    src: crate::protocol::Drawable,
    dst: crate::protocol::Drawable,
    src_rect: (i16, i16, u16, u16),
    dst_pos: (i16, i16),
) -> Option<Vec<crate::protocol::Rectangle>> {
    if !server
        .get_gc(crate::protocol::GContext::new(gc))?
        .graphics_exposures
    {
        return None;
    }
    let visible = server.drawable_source_rect(src)?;
    let (dw, dh, _) = server.drawable_geometry(dst)?;
    Some(copy_exposure_regions(
        src_rect,
        visible,
        dst_pos,
        (dw as i32, dh as i32),
    ))
}

/// Destination rectangles corresponding to the part of the source
/// rectangle `src` (x, y, width, height) outside `visible` (x, y, width,
/// height, source coordinates), clipped to the destination bounds.
fn copy_exposure_regions(
    src: (i16, i16, u16, u16),
    visible: (i32, i32, i32, i32),
    dst: (i16, i16),
    dst_size: (i32, i32),
) -> Vec<crate::protocol::Rectangle> {
    let (sx0, sy0) = (src.0 as i32, src.1 as i32);
    let (sx1, sy1) = (sx0 + src.2 as i32, sy0 + src.3 as i32);
    let ix0 = sx0.max(visible.0);
    let iy0 = sy0.max(visible.1);
    let ix1 = sx1.min(visible.0 + visible.2);
    let iy1 = sy1.min(visible.1 + visible.3);
    let pieces: Vec<(i32, i32, i32, i32)> = if ix0 >= ix1 || iy0 >= iy1 {
        vec![(sx0, sy0, sx1, sy1)]
    } else {
        vec![
            (sx0, sy0, sx1, iy0),
            (sx0, iy0, ix0, iy1),
            (ix1, iy0, sx1, iy1),
            (sx0, iy1, sx1, sy1),
        ]
    };
    let (ox, oy) = (dst.0 as i32 - sx0, dst.1 as i32 - sy0);
    pieces
        .into_iter()
        .filter_map(|(x0, y0, x1, y1)| {
            let x0 = (x0 + ox).max(0);
            let y0 = (y0 + oy).max(0);
            let x1 = (x1 + ox).min(dst_size.0);
            let y1 = (y1 + oy).min(dst_size.1);
            (x0 < x1 && y0 < y1).then(|| crate::protocol::Rectangle {
                x: x0 as i16,
                y: y0 as i16,
                width: (x1 - x0) as u16,
                height: (y1 - y0) as u16,
            })
        })
        .collect()
}

/// Send GraphicsExposure events for `regions` (or one NoExposure event if
/// there are none) to the client that issued a CopyArea/CopyPlane
fn send_copy_exposures<S: Write>(
    stream: &mut S,
    sequence: u16,
    drawable: u32,
    major_opcode: u8,
    regions: &[crate::protocol::Rectangle],
) -> Result<(), Box<dyn Error + Send + Sync>> {
    if regions.is_empty() {
        let mut ev = [0u8; 32];
        ev[0] = 14; // NoExposure
        ev[2..4].copy_from_slice(&sequence.to_le_bytes());
        ev[4..8].copy_from_slice(&drawable.to_le_bytes());
        // minor-opcode (8..10) is 0 for core requests
        ev[10] = major_opcode;
        stream.write_all(&ev)?;
        return Ok(());
    }
    let n = regions.len();
    for (i, r) in regions.iter().enumerate() {
        let mut ev = [0u8; 32];
        ev[0] = 13; // GraphicsExposure
        ev[2..4].copy_from_slice(&sequence.to_le_bytes());
        ev[4..8].copy_from_slice(&drawable.to_le_bytes());
        ev[8..10].copy_from_slice(&(r.x as u16).to_le_bytes());
        ev[10..12].copy_from_slice(&(r.y as u16).to_le_bytes());
        ev[12..14].copy_from_slice(&r.width.to_le_bytes());
        ev[14..16].copy_from_slice(&r.height.to_le_bytes());
        // minor-opcode (16..18) is 0 for core requests
        ev[18..20].copy_from_slice(&((n - 1 - i) as u16).to_le_bytes());
        ev[20] = major_opcode;
        stream.write_all(&ev)?;
    }
    Ok(())
}

fn handle_get_image<S: Write>(
    stream: &mut S,
    header: &[u8],
    data: &[u8],
    server: &Arc<Mutex<Server>>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    // Parse GetImage request:
    // drawable(4), x(2), y(2), width(2), height(2), plane-mask(4)
    if data.len() < 16 {
        log::warn!("GetImage request too short");
        return Ok(());
    }

    let format = header[1]; // 1=XYPixmap, 2=ZPixmap
    let drawable = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
    let x = i16::from_le_bytes([data[4], data[5]]);
    let y = i16::from_le_bytes([data[6], data[7]]);
    let width = u16::from_le_bytes([data[8], data[9]]);
    let height = u16::from_le_bytes([data[10], data[11]]);
    let plane_mask = u32::from_le_bytes([data[12], data[13], data[14], data[15]]);

    log::debug!(
        "GetImage: drawable=0x{:x}, ({},{}) {}x{}, format={}, plane_mask=0x{:x}",
        drawable,
        x,
        y,
        width,
        height,
        format,
        plane_mask
    );

    let mut server_guard = server.lock().unwrap();
    let resolved_drawable = server_guard.resolve_drawable(drawable);
    let sequence = header[2] as u16 | ((header[3] as u16) << 8);

    // Get image data from the server
    let (depth, visual, image_data) =
        server_guard.get_image(resolved_drawable, x, y, width, height, plane_mask, format)?;

    drop(server_guard);

    // Build GetImage reply
    // Reply format:
    // 1 byte: reply type (1)
    // 1 byte: depth
    // 2 bytes: sequence number
    // 4 bytes: reply length (in 4-byte units, data length / 4)
    // 4 bytes: visual
    // 20 bytes: padding
    // n bytes: data (padded to 4-byte boundary)

    let data_len = image_data.len();
    let padded_len = (data_len + 3) & !3;
    let reply_len = (padded_len / 4) as u32;

    let mut reply = Vec::with_capacity(32 + padded_len);
    reply.push(1); // Reply type
    reply.push(depth);
    reply.extend_from_slice(&sequence.to_le_bytes());
    reply.extend_from_slice(&reply_len.to_le_bytes());
    reply.extend_from_slice(&visual.to_le_bytes());
    reply.extend_from_slice(&[0u8; 20]); // Padding
    reply.extend_from_slice(&image_data);
    // Add padding to 4-byte boundary
    while reply.len() < 32 + padded_len {
        reply.push(0);
    }

    stream.write_all(&reply)?;

    Ok(())
}

fn handle_put_image<S: Write>(
    _stream: &mut S,
    header: &[u8],
    data: &[u8],
    server: &Arc<Mutex<Server>>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    // Parse PutImage request: drawable(4), gc(4), width(2), height(2), dst-x(2), dst-y(2),
    //                         left-pad(1), depth(1), pad(2), data(...)
    if data.len() < 16 {
        log::warn!("PutImage request too short");
        return Ok(());
    }

    let format = header[1]; // 0=Bitmap, 1=XYPixmap, 2=ZPixmap
    let drawable = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
    let gc = u32::from_le_bytes([data[4], data[5], data[6], data[7]]);
    let width = u16::from_le_bytes([data[8], data[9]]);
    let height = u16::from_le_bytes([data[10], data[11]]);
    let dst_x = i16::from_le_bytes([data[12], data[13]]);
    let dst_y = i16::from_le_bytes([data[14], data[15]]);
    let _left_pad = data[16];
    let depth = data[17];
    // data[18..20] is padding
    let image_data = &data[20..];

    log::debug!(
        "PutImage: drawable=0x{:x}, gc=0x{:x}, {}x{} at ({},{}), format={}, depth={}, {} bytes",
        drawable,
        gc,
        width,
        height,
        dst_x,
        dst_y,
        format,
        depth,
        image_data.len()
    );

    let mut server = server.lock().unwrap();
    // Resolve the drawable - could be a window or pixmap
    let resolved_drawable = server.resolve_drawable(drawable);
    server.put_image(
        resolved_drawable,
        crate::protocol::GContext::new(gc),
        width,
        height,
        dst_x,
        dst_y,
        depth,
        format,
        image_data,
    )?;

    Ok(())
}

fn handle_open_font<S: Write>(
    stream: &mut S,
    header: &[u8],
    data: &[u8],
    server: &Arc<Mutex<Server>>,
) -> Result<Option<u32>, Box<dyn Error + Send + Sync>> {
    // Parse OpenFont request: fid(4), name_length(2), pad(2), name
    if data.len() < 8 {
        log::warn!("OpenFont request too short");
        return Ok(None);
    }

    let font_id = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
    let name_length = u16::from_le_bytes([data[4], data[5]]) as usize;
    let name_end = (8 + name_length).min(data.len());
    let font_name = String::from_utf8_lossy(&data[8..name_end]).to_string();
    let sequence = u16::from_le_bytes([header[2], header[3]]);

    log::debug!("OpenFont: id=0x{:x}, name={:?}", font_id, font_name);

    if !server.lock().unwrap().open_font(font_id, &font_name) {
        // No font matches the name: BadName, no font is created
        send_x_error(stream, BAD_NAME, sequence, 0, 45)?;
        return Ok(None);
    }
    Ok(Some(font_id))
}

/// BadName error code
const BAD_NAME: u8 = 15;

fn handle_close_font<S: Write>(
    _stream: &mut S,
    _header: &[u8],
    data: &[u8],
    server: &Arc<Mutex<Server>>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    // Parse CloseFont request: fid(4)
    if data.len() < 4 {
        log::warn!("CloseFont request too short");
        return Ok(());
    }

    let font_id = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
    log::debug!("CloseFont: id=0x{:x}", font_id);

    let mut server = server.lock().unwrap();
    server.close_font(font_id);

    Ok(())
}

fn handle_query_font<S: Write>(
    stream: &mut S,
    header: &[u8],
    data: &[u8],
    server: &Arc<Mutex<Server>>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    // Parse QueryFont request: font(4) (a FONTABLE: font or GC)
    if data.len() < 4 {
        log::warn!("QueryFont request too short");
        return Ok(());
    }

    let font_id = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
    log::debug!("QueryFont: font=0x{:x}", font_id);
    let sequence = u16::from_le_bytes([header[2], header[3]]);

    let mut server = server.lock().unwrap();
    let Some(metrics) = server.query_font(font_id) else {
        return send_x_error(stream, BAD_FONT, sequence, font_id, 47);
    };
    let props = server.font_property_atoms(&metrics);
    drop(server);

    let encoder =
        crate::protocol::encoder::ProtocolEncoder::new(crate::protocol::ByteOrder::LSBFirst);
    stream.write_all(&encoder.encode_query_font_reply(sequence, &metrics, &props))?;
    Ok(())
}

/// BadFont error code
const BAD_FONT: u8 = 7;
/// BadGC error code
const BAD_GC: u8 = 13;

/// QueryTextExtents reply for `codes` in a font with metrics `m`
fn query_text_extents_reply(
    sequence: u16,
    m: &crate::backend::FontMetrics,
    codes: &[u16],
) -> [u8; 32] {
    let ext = m.text_extents(codes);
    // Reply: reply(1), draw_direction(1), sequence(2), length(4),
    //        font_ascent(2), font_descent(2), overall_ascent(2), overall_descent(2),
    //        overall_width(4), overall_left(4), overall_right(4)
    let mut reply = [0u8; 32];
    reply[0] = 1;
    reply[1] = m.draw_direction;
    reply[2..4].copy_from_slice(&sequence.to_le_bytes());
    reply[8..10].copy_from_slice(&m.font_ascent.to_le_bytes());
    reply[10..12].copy_from_slice(&m.font_descent.to_le_bytes());
    reply[12..14].copy_from_slice(&ext.ascent.to_le_bytes());
    reply[14..16].copy_from_slice(&ext.descent.to_le_bytes());
    reply[16..20].copy_from_slice(&ext.width.to_le_bytes());
    reply[20..24].copy_from_slice(&ext.left.to_le_bytes());
    reply[24..28].copy_from_slice(&ext.right.to_le_bytes());
    reply
}

fn handle_query_text_extents<S: Write>(
    stream: &mut S,
    header: &[u8],
    data: &[u8],
    server: &Arc<Mutex<Server>>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    // Parse QueryTextExtents request: odd-length(1) in header[1], font(4),
    // string (CHAR2B, padded)
    if data.len() < 4 {
        log::warn!("QueryTextExtents request too short");
        return Ok(());
    }

    let font_or_gc = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
    let odd = header[1] != 0;
    let mut n = (data.len() - 4) / 2;
    if odd {
        n = n.saturating_sub(1);
    }
    let codes = crate::server::text::codes16(&data[4..4 + n * 2]);
    let sequence = u16::from_le_bytes([header[2], header[3]]);
    log::debug!(
        "QueryTextExtents: font=0x{:x}, {} chars",
        font_or_gc,
        codes.len()
    );

    let metrics = server.lock().unwrap().query_font(font_or_gc);
    let Some(metrics) = metrics else {
        return send_x_error(stream, BAD_FONT, sequence, font_or_gc, 48);
    };
    stream.write_all(&query_text_extents_reply(sequence, &metrics, &codes))?;
    Ok(())
}

fn handle_list_fonts<S: Write>(
    stream: &mut S,
    header: &[u8],
    data: &[u8],
    server: &Arc<Mutex<Server>>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    // Parse ListFonts request: max_names(2), pattern_length(2), pattern(n)
    if data.len() < 4 {
        log::warn!("ListFonts request too short");
        return Ok(());
    }

    let max_names = u16::from_le_bytes([data[0], data[1]]);
    let pattern_length = u16::from_le_bytes([data[2], data[3]]) as usize;
    let pattern_end = (4 + pattern_length).min(data.len());
    let pattern = String::from_utf8_lossy(&data[4..pattern_end]).to_string();

    log::debug!("ListFonts: max_names={}, pattern={:?}", max_names, pattern);

    // Get the sequence number from header
    let sequence = u16::from_le_bytes([header[2], header[3]]);

    let font_names = server.lock().unwrap().list_fonts(&pattern, max_names);

    log::debug!("ListFonts: returning {} fonts", font_names.len());

    // Encode and send reply
    let encoder =
        crate::protocol::encoder::ProtocolEncoder::new(crate::protocol::ByteOrder::LSBFirst);
    let reply = encoder.encode_list_fonts_reply(sequence, &font_names);

    stream.write_all(&reply)?;

    Ok(())
}

fn handle_list_fonts_with_info<S: Write>(
    stream: &mut S,
    header: &[u8],
    data: &[u8],
    server: &Arc<Mutex<Server>>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    // Parse ListFontsWithInfo request: max_names(2), pattern_length(2), pattern(n)
    if data.len() < 4 {
        log::warn!("ListFontsWithInfo request too short");
        return Ok(());
    }

    let max_names = u16::from_le_bytes([data[0], data[1]]);
    let pattern_length = u16::from_le_bytes([data[2], data[3]]) as usize;
    let pattern_end = (4 + pattern_length).min(data.len());
    let pattern = String::from_utf8_lossy(&data[4..pattern_end]).to_string();

    log::debug!(
        "ListFontsWithInfo: max_names={}, pattern={:?}",
        max_names,
        pattern
    );

    let sequence = u16::from_le_bytes([header[2], header[3]]);

    // Matching fonts with the metrics QueryFont would report for them
    let fonts: Vec<_> = {
        let mut server = server.lock().unwrap();
        server
            .list_fonts_with_info(&pattern, max_names)
            .into_iter()
            .map(|(name, metrics)| {
                let props = server.font_property_atoms(&metrics);
                (name, metrics, props)
            })
            .collect()
    };

    log::debug!("ListFontsWithInfo: found {} fonts", fonts.len());

    let encoder =
        crate::protocol::encoder::ProtocolEncoder::new(crate::protocol::ByteOrder::LSBFirst);

    for (idx, (name, metrics, props)) in fonts.iter().enumerate() {
        let replies_remaining = (fonts.len() - idx - 1) as u32;
        let reply = encoder.encode_list_fonts_with_info_reply(
            sequence,
            name,
            metrics,
            props,
            replies_remaining,
        );
        stream.write_all(&reply)?;
    }

    // Final reply with name-len=0 ends the list
    let final_reply = encoder.encode_list_fonts_with_info_final_reply(sequence);
    stream.write_all(&final_reply)?;

    Ok(())
}

fn handle_alloc_color<S: Write>(
    stream: &mut S,
    header: &[u8],
    data: &[u8],
    server: &Arc<Mutex<Server>>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    // Parse AllocColor request: colormap(4), red(2), green(2), blue(2), pad(2)
    if data.len() < 10 {
        log::warn!("AllocColor request too short");
        return Ok(());
    }

    let _colormap = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
    let red = u16::from_le_bytes([data[4], data[5]]);
    let green = u16::from_le_bytes([data[6], data[7]]);
    let blue = u16::from_le_bytes([data[8], data[9]]);

    log::debug!("AllocColor: red={}, green={}, blue={}", red, green, blue);

    // Get the sequence number from header
    let sequence = u16::from_le_bytes([header[2], header[3]]);

    let server = server.lock().unwrap();
    let pixel = server.alloc_color(red, green, blue);

    // Encode and send reply
    let encoder =
        crate::protocol::encoder::ProtocolEncoder::new(crate::protocol::ByteOrder::LSBFirst);
    let reply = encoder.encode_alloc_color_reply(sequence, pixel, red, green, blue);

    stream.write_all(&reply)?;

    Ok(())
}

fn handle_alloc_named_color<S: Write>(
    stream: &mut S,
    header: &[u8],
    data: &[u8],
    server: &Arc<Mutex<Server>>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    // Parse AllocNamedColor request: colormap(4), name_length(2), pad(2), name(n)
    if data.len() < 4 {
        log::warn!("AllocNamedColor request too short");
        return Ok(());
    }

    let _colormap = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
    let name_length = u16::from_le_bytes([data[4], data[5]]) as usize;
    // Get the sequence number from header
    let sequence = u16::from_le_bytes([header[2], header[3]]);
    let Some(name) = data.get(8..8 + name_length) else {
        return send_x_error(stream, error_code::BAD_LENGTH, sequence, 0, 85);
    };
    let name = String::from_utf8_lossy(name).to_string();

    log::debug!("AllocNamedColor: name={:?}", name);

    let server = server.lock().unwrap();

    // Look up the named color
    let (pixel, exact_red, exact_green, exact_blue, visual_red, visual_green, visual_blue) =
        if let Some(color_info) = server.lookup_named_color(&name) {
            color_info
        } else {
            log::debug!("AllocNamedColor: unknown color '{}'", name);
            return send_x_error(stream, error_code::BAD_NAME, sequence, 0, 85);
        };

    // Encode and send reply
    let encoder =
        crate::protocol::encoder::ProtocolEncoder::new(crate::protocol::ByteOrder::LSBFirst);
    let reply = encoder.encode_alloc_named_color_reply(
        sequence,
        pixel,
        exact_red,
        exact_green,
        exact_blue,
        visual_red,
        visual_green,
        visual_blue,
    );

    stream.write_all(&reply)?;

    Ok(())
}

fn handle_query_extension<S: Write>(
    stream: &mut S,
    header: &[u8],
    data: &[u8],
    server: &Arc<Mutex<Server>>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    // Parse QueryExtension request: name_length(2), pad(2), name(n)
    if data.len() < 4 {
        log::warn!("QueryExtension request too short");
        return Ok(());
    }

    let name_length = u16::from_le_bytes([data[0], data[1]]) as usize;
    let name_end = (4 + name_length).min(data.len());
    let name = String::from_utf8_lossy(&data[4..name_end]).to_string();

    log::debug!("QueryExtension: name={:?}", name);

    // Get the sequence number from header
    let sequence = u16::from_le_bytes([header[2], header[3]]);

    let server = server.lock().unwrap();

    // Look up the extension
    let (present, major_opcode, first_event, first_error) =
        if let Some(ext_info) = server.query_extension(&name) {
            (
                true,
                ext_info.major_opcode,
                ext_info.first_event,
                ext_info.first_error,
            )
        } else {
            log::debug!("QueryExtension: extension '{}' not found", name);
            (false, 0, 0, 0)
        };

    // Encode and send reply
    let encoder =
        crate::protocol::encoder::ProtocolEncoder::new(crate::protocol::ByteOrder::LSBFirst);
    let reply = encoder.encode_query_extension_reply(
        sequence,
        present,
        major_opcode,
        first_event,
        first_error,
    );

    stream.write_all(&reply)?;

    Ok(())
}

fn handle_list_extensions<S: Write>(
    stream: &mut S,
    header: &[u8],
    _data: &[u8],
    server: &Arc<Mutex<Server>>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    log::debug!("ListExtensions");

    // Get the sequence number from header
    let sequence = u16::from_le_bytes([header[2], header[3]]);

    let server = server.lock().unwrap();
    let extension_names = server.list_extensions();

    log::debug!(
        "ListExtensions: returning {} extensions",
        extension_names.len()
    );

    // Encode and send reply
    let encoder =
        crate::protocol::encoder::ProtocolEncoder::new(crate::protocol::ByteOrder::LSBFirst);
    let reply = encoder.encode_list_extensions_reply(sequence, &extension_names);

    stream.write_all(&reply)?;

    Ok(())
}

fn handle_change_window_attributes<S: Write>(
    stream: &mut S,
    header: &[u8],
    data: &[u8],
    server: &Arc<Mutex<Server>>,
    client_id: u32,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    // Format: window(4), value-mask(4), value-list(...)
    if data.len() < 8 {
        log::warn!("ChangeWindowAttributes request too short");
        return Ok(());
    }
    let window_id = rd_u32(data, 0);
    let value_mask = rd_u32(data, 4);
    let attrs = WindowAttributes::parse(value_mask, &data[8..]);
    let sequence = request_sequence(header);
    log::debug!(
        "ChangeWindowAttributes: window=0x{:x}, value_mask=0x{:x}, attrs={:?}",
        window_id,
        value_mask,
        attrs
    );

    let window = crate::protocol::Window::new(window_id);
    let mut server = server.lock().unwrap();
    if !server.window_exists(window) {
        return send_x_error(stream, error_code::BAD_WINDOW, sequence, window_id, 2);
    }
    if let Err((code, value)) = server.check_window_attribute_change(window, &attrs) {
        return send_x_error(stream, code, sequence, value, 2);
    }
    if let Some(mask) = attrs.event_mask {
        if !server.check_event_mask_access(window, client_id, mask) {
            return send_x_error(stream, error_code::BAD_ACCESS, sequence, 0, 2);
        }
    }
    server.apply_window_attributes(window, client_id, &attrs)?;
    Ok(())
}

fn handle_get_window_attributes<S: Write>(
    stream: &mut S,
    header: &[u8],
    data: &[u8],
    server: &Arc<Mutex<Server>>,
    client_id: u32,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    use crate::protocol::types::BackingStore;

    if data.len() < 4 {
        log::warn!("GetWindowAttributes request too short");
        return Ok(());
    }
    let window_id = rd_u32(data, 0);
    let sequence = request_sequence(header);
    log::debug!("GetWindowAttributes: window=0x{:x}", window_id);

    let window = crate::protocol::Window::new(window_id);
    let server = server.lock().unwrap();
    let Some(info) = server.get_window_info(window) else {
        return send_x_error(stream, error_code::BAD_WINDOW, sequence, window_id, 3);
    };
    let backing_store = match info.backing_store {
        1 => BackingStore::WhenMapped,
        2 => BackingStore::Always,
        _ => BackingStore::NotUseful,
    };
    let your_event_mask = info.client_masks.get(&client_id).copied().unwrap_or(0);

    let encoder =
        crate::protocol::encoder::ProtocolEncoder::new(crate::protocol::ByteOrder::LSBFirst);
    let reply = encoder.encode_get_window_attributes_reply(
        sequence,
        server.get_screen_info().root_visual,
        info.class,
        info.bit_gravity,
        info.win_gravity,
        backing_store,
        0xFFFFFFFF, // backing_planes
        0,          // backing_pixel
        info.save_under,
        true, // map_is_installed (single TrueColor colormap)
        server.map_state(window),
        info.override_redirect,
        crate::protocol::types::Colormap::new(info.colormap),
        info.event_mask,
        your_event_mask,
        info.do_not_propagate_mask as u16,
    );
    stream.write_all(&reply)?;
    Ok(())
}

fn handle_get_geometry<S: Write>(
    stream: &mut S,
    header: &[u8],
    data: &[u8],
    server: &Arc<Mutex<Server>>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    // GetGeometry: drawable(4)
    if data.len() < 4 {
        log::warn!("GetGeometry request too short");
        return Ok(());
    }
    let drawable_id = rd_u32(data, 0);
    let sequence = request_sequence(header);
    let server = server.lock().unwrap();
    let root_depth = server.get_screen_info().root_depth;

    // (x, y, width, height, border-width, depth); InputOnly windows have
    // depth 0, pixmaps their own depth
    let window = crate::protocol::types::Window::new(drawable_id);
    let geometry = if let Some(info) = server.get_window_info(window) {
        let depth = if info.class == crate::protocol::WindowClass::InputOnly {
            0
        } else {
            root_depth
        };
        (
            info.x,
            info.y,
            info.width,
            info.height,
            info.border_width,
            depth,
        )
    } else if let Some(p) = server.get_pixmap_info(drawable_id) {
        (0, 0, p.width, p.height, 0, p.depth)
    } else {
        return send_x_error(stream, validate::BAD_DRAWABLE, sequence, drawable_id, 14);
    };
    let (x, y, width, height, border_width, depth) = geometry;
    log::debug!(
        "GetGeometry: drawable=0x{:x} -> {}x{}+{}+{} border {} depth {}",
        drawable_id,
        width,
        height,
        x,
        y,
        border_width,
        depth
    );

    let encoder =
        crate::protocol::encoder::ProtocolEncoder::new(crate::protocol::ByteOrder::LSBFirst);
    let reply = encoder.encode_get_geometry_reply(
        sequence,
        depth,
        server.root_window(),
        x,
        y,
        width,
        height,
        border_width,
    );
    stream.write_all(&reply)?;
    Ok(())
}

fn handle_query_tree<S: Write>(
    stream: &mut S,
    header: &[u8],
    data: &[u8],
    server: &Arc<Mutex<Server>>,
    client_id: u32,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    // Parse QueryTree request: window(4)
    if data.len() < 4 {
        log::warn!("QueryTree request too short");
        return Ok(());
    }

    let window_id = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
    log::debug!("QueryTree: window=0x{:x}", window_id);

    // Get the sequence number from header
    let sequence = u16::from_le_bytes([header[2], header[3]]);

    let server = server.lock().unwrap();

    // Get the root window
    let root = server.root_window();
    let window = crate::protocol::Window::new(window_id);

    // Look up actual parent from window info
    let parent = if window == root {
        crate::protocol::types::Window::NONE
    } else if let Some(info) = server.get_window_info(window) {
        info.parent
    } else {
        return send_x_error(stream, error_code::BAD_WINDOW, sequence, window_id, 15);
    };

    // Children in stacking order; window isolation hides other clients' windows
    let mut children = server.get_children(window);
    children.retain(|&c| !server.isolated_from(client_id, c));

    let encoder =
        crate::protocol::encoder::ProtocolEncoder::new(crate::protocol::ByteOrder::LSBFirst);
    let reply = encoder.encode_query_tree_reply(sequence, root, parent, &children);

    stream.write_all(&reply)?;

    Ok(())
}

fn handle_bell<S: Write>(
    _stream: &mut S,
    header: &[u8],
    _data: &[u8],
    _server: &Arc<Mutex<Server>>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    // Bell request has percent in the data byte of header
    let percent = header[1] as i8;
    log::debug!("Bell: percent={}", percent);

    // Bell is a no-op for now (would need platform-specific audio)
    // Could use platform beep APIs in future:
    // - Windows: MessageBeep or Beep
    // - macOS: NSBeep
    // - Linux: XBell passthrough or console bell

    Ok(())
}

fn handle_image_text8<S: Write>(
    stream: &mut S,
    header: &[u8],
    data: &[u8],
    server: &Arc<Mutex<Server>>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    handle_image_text(stream, header, data, server, false)
}

fn handle_image_text16<S: Write>(
    stream: &mut S,
    header: &[u8],
    data: &[u8],
    server: &Arc<Mutex<Server>>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    handle_image_text(stream, header, data, server, true)
}

/// ImageText8/16: drawable(4), gc(4), x(2), y(2), string; the string
/// length (in characters) is in header[1]
fn handle_image_text<S: Write>(
    stream: &mut S,
    header: &[u8],
    data: &[u8],
    server: &Arc<Mutex<Server>>,
    wide: bool,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    if data.len() < 12 {
        log::warn!("ImageText request too short");
        return Ok(());
    }

    let string_len = header[1] as usize * if wide { 2 } else { 1 };
    let drawable = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
    let gc = u32::from_le_bytes([data[4], data[5], data[6], data[7]]);
    let x = i16::from_le_bytes([data[8], data[9]]);
    let y = i16::from_le_bytes([data[10], data[11]]);
    let bytes = &data[12..(12 + string_len).min(data.len())];
    let codes = if wide {
        crate::server::text::codes16(bytes)
    } else {
        crate::server::text::codes8(bytes)
    };
    let sequence = u16::from_le_bytes([header[2], header[3]]);
    let opcode = if wide { 77 } else { 76 };

    log::debug!(
        "ImageText{}: drawable=0x{:x}, gc=0x{:x}, ({},{}), {} chars",
        if wide { 16 } else { 8 },
        drawable,
        gc,
        x,
        y,
        codes.len()
    );

    let mut server = server.lock().unwrap();
    let gc = crate::protocol::GContext::new(gc);
    if server.get_gc(gc).is_none() {
        return send_x_error(stream, BAD_GC, sequence, gc.id().get(), opcode);
    }
    if codes.is_empty() {
        return Ok(());
    }
    let resolved_drawable = server.resolve_drawable(drawable);
    server.image_text(resolved_drawable, gc, x, y, &codes)
}

fn handle_poly_text8<S: Write>(
    stream: &mut S,
    header: &[u8],
    data: &[u8],
    server: &Arc<Mutex<Server>>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    handle_poly_text(stream, header, data, server, false)
}

fn handle_poly_text16<S: Write>(
    stream: &mut S,
    header: &[u8],
    data: &[u8],
    server: &Arc<Mutex<Server>>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    handle_poly_text(stream, header, data, server, true)
}

/// PolyText8/16: drawable(4), gc(4), x(2), y(2), items (text elements
/// with a delta, and font shifts)
fn handle_poly_text<S: Write>(
    stream: &mut S,
    header: &[u8],
    data: &[u8],
    server: &Arc<Mutex<Server>>,
    wide: bool,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    if data.len() < 12 {
        log::warn!("PolyText request too short");
        return Ok(());
    }

    let drawable = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
    let gc = u32::from_le_bytes([data[4], data[5], data[6], data[7]]);
    let x = i16::from_le_bytes([data[8], data[9]]);
    let y = i16::from_le_bytes([data[10], data[11]]);
    let items = crate::server::text::parse_text_items(&data[12..], wide);
    let sequence = u16::from_le_bytes([header[2], header[3]]);
    let opcode = if wide { 75 } else { 74 };

    log::debug!(
        "PolyText{}: drawable=0x{:x}, gc=0x{:x}, ({},{}), {} items",
        if wide { 16 } else { 8 },
        drawable,
        gc,
        x,
        y,
        items.len()
    );

    let mut server = server.lock().unwrap();
    let gc = crate::protocol::GContext::new(gc);
    if server.get_gc(gc).is_none() {
        return send_x_error(stream, BAD_GC, sequence, gc.id().get(), opcode);
    }
    if items.is_empty() {
        return Ok(());
    }
    let resolved_drawable = server.resolve_drawable(drawable);
    if let Some(font) = server.poly_text(resolved_drawable, gc, x, y, &items)? {
        drop(server);
        return send_x_error(stream, BAD_FONT, sequence, font, opcode);
    }
    Ok(())
}

fn handle_intern_atom<S: Write>(
    stream: &mut S,
    header: &[u8],
    data: &[u8],
    server: &Arc<Mutex<Server>>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    // Parse InternAtom request: only_if_exists(1 in header), name_length(2), pad(2), name(n)
    if data.len() < 4 {
        log::warn!("InternAtom request too short");
        return Ok(());
    }

    let only_if_exists = header[1] != 0;
    let name_length = u16::from_le_bytes([data[0], data[1]]) as usize;
    let name_end = (4 + name_length).min(data.len());
    let name = String::from_utf8_lossy(&data[4..name_end]).to_string();

    log::debug!(
        "InternAtom: name={:?}, only_if_exists={}",
        name,
        only_if_exists
    );

    // Get the sequence number from header
    let sequence = u16::from_le_bytes([header[2], header[3]]);

    let mut server = server.lock().unwrap();
    let atom = server.intern_atom(&name, only_if_exists);

    // Encode and send reply
    let encoder =
        crate::protocol::encoder::ProtocolEncoder::new(crate::protocol::ByteOrder::LSBFirst);
    let reply =
        encoder.encode_intern_atom_reply(sequence, atom.unwrap_or(crate::protocol::Atom::new(0)));

    stream.write_all(&reply)?;

    Ok(())
}

fn handle_get_atom_name<S: Write>(
    stream: &mut S,
    header: &[u8],
    data: &[u8],
    server: &Arc<Mutex<Server>>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    // Parse GetAtomName request: atom(4)
    if data.len() < 4 {
        log::warn!("GetAtomName request too short");
        return Ok(());
    }

    let atom_id = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
    log::debug!("GetAtomName: atom=0x{:x}", atom_id);

    // Get the sequence number from header
    let sequence = u16::from_le_bytes([header[2], header[3]]);

    let server = server.lock().unwrap();
    let name = server
        .get_atom_name(crate::protocol::Atom::new(atom_id))
        .unwrap_or("");

    // Encode and send reply
    let encoder =
        crate::protocol::encoder::ProtocolEncoder::new(crate::protocol::ByteOrder::LSBFirst);
    let reply = encoder.encode_get_atom_name_reply(sequence, name);

    stream.write_all(&reply)?;

    Ok(())
}

fn handle_change_property<S: Write>(
    stream: &mut S,
    header: &[u8],
    data: &[u8],
    server: &Arc<Mutex<Server>>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    // Format: mode(header), window(4), property(4), type(4), format(1), pad(3),
    // data_length(4), data(n)
    if data.len() < 20 {
        log::warn!("ChangeProperty request too short");
        return Ok(());
    }
    let mode = header[1];
    let window = rd_u32(data, 0);
    let property = rd_u32(data, 4);
    let type_ = rd_u32(data, 8);
    let format = data[12];
    let data_length = rd_u32(data, 16) as usize;
    let byte_length = match format {
        16 => data_length * 2,
        32 => data_length * 4,
        _ => data_length,
    };
    let prop_data_end = (20 + byte_length).min(data.len());
    let prop_data = data[20..prop_data_end].to_vec();

    log::debug!(
        "ChangeProperty: window=0x{:x}, property=0x{:x}, type=0x{:x}, format={}, mode={}, {} bytes",
        window,
        property,
        type_,
        format,
        mode,
        prop_data.len()
    );

    let mut server = server.lock().unwrap();
    if let Err(code) = server.change_property(
        crate::protocol::Window::new(window),
        crate::protocol::Atom::new(property),
        crate::protocol::Atom::new(type_),
        format,
        mode,
        prop_data,
    ) {
        let bad = if code == error_code::BAD_WINDOW {
            window
        } else {
            0
        };
        return send_x_error(stream, code, request_sequence(header), bad, 18);
    }
    Ok(())
}

fn handle_delete_property<S: Write>(
    stream: &mut S,
    header: &[u8],
    data: &[u8],
    server: &Arc<Mutex<Server>>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    if data.len() < 8 {
        log::warn!("DeleteProperty request too short");
        return Ok(());
    }
    let window = rd_u32(data, 0);
    let property = rd_u32(data, 4);
    log::debug!(
        "DeleteProperty: window=0x{:x}, property=0x{:x}",
        window,
        property
    );

    let w = crate::protocol::Window::new(window);
    let mut server = server.lock().unwrap();
    if !server.window_exists(w) {
        return send_x_error(
            stream,
            error_code::BAD_WINDOW,
            request_sequence(header),
            window,
            19,
        );
    }
    server.delete_property(w, crate::protocol::Atom::new(property));
    Ok(())
}

fn handle_get_property<S: Write>(
    stream: &mut S,
    header: &[u8],
    data: &[u8],
    server: &Arc<Mutex<Server>>,
    client_id: u32,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    // Format: delete(header), window(4), property(4), type(4), long_offset(4), long_length(4)
    if data.len() < 20 {
        log::warn!("GetProperty request too short");
        return Ok(());
    }
    let delete = header[1] != 0;
    let window = rd_u32(data, 0);
    let property = rd_u32(data, 4);
    let type_ = rd_u32(data, 8);
    let long_offset = rd_u32(data, 12);
    let long_length = rd_u32(data, 16);
    let sequence = request_sequence(header);
    log::debug!(
        "GetProperty: window=0x{:x}, property=0x{:x}, type=0x{:x}, offset={}, length={}, delete={}",
        window,
        property,
        type_,
        long_offset,
        long_length,
        delete
    );

    let mut server = server.lock().unwrap();
    if server.isolated_from(client_id, crate::protocol::Window::new(window)) {
        // Window isolation: other clients' properties read as nonexistent
        let encoder =
            crate::protocol::encoder::ProtocolEncoder::new(crate::protocol::ByteOrder::LSBFirst);
        let bytes =
            encoder.encode_get_property_reply(sequence, 0, crate::protocol::Atom::NONE, 0, &[]);
        stream.write_all(&bytes)?;
        return Ok(());
    }
    match server.get_property_request(
        crate::protocol::Window::new(window),
        crate::protocol::Atom::new(property),
        crate::protocol::Atom::new(type_),
        long_offset,
        long_length,
        delete,
    ) {
        Ok(reply) => {
            let encoder = crate::protocol::encoder::ProtocolEncoder::new(
                crate::protocol::ByteOrder::LSBFirst,
            );
            let bytes = encoder.encode_get_property_reply(
                sequence,
                reply.format,
                reply.type_,
                reply.bytes_after,
                &reply.data,
            );
            stream.write_all(&bytes)?;
            Ok(())
        }
        Err(code) => {
            let bad = if code == error_code::BAD_WINDOW {
                window
            } else {
                long_offset
            };
            send_x_error(stream, code, sequence, bad, 20)
        }
    }
}

fn handle_list_properties<S: Write>(
    stream: &mut S,
    header: &[u8],
    data: &[u8],
    server: &Arc<Mutex<Server>>,
    client_id: u32,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    // Parse ListProperties request: window(4)
    if data.len() < 4 {
        log::warn!("ListProperties request too short");
        return Ok(());
    }

    let window = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
    log::debug!("ListProperties: window=0x{:x}", window);

    // Get the sequence number from header
    let sequence = u16::from_le_bytes([header[2], header[3]]);

    let server = server.lock().unwrap();
    let w = crate::protocol::Window::new(window);
    let properties = if server.isolated_from(client_id, w) {
        Vec::new() // window isolation: other clients' properties are hidden
    } else {
        server.list_properties(w)
    };

    // Encode reply: reply(1), pad(1), sequence(2), length(4), num_atoms(2), pad(22), atoms(n*4)
    let num_atoms = properties.len() as u16;
    let reply_length = num_atoms as u32; // 4-byte units after the 32-byte header
    let mut reply = vec![0u8; 32 + properties.len() * 4];

    reply[0] = 1; // Reply
    reply[2..4].copy_from_slice(&sequence.to_le_bytes());
    reply[4..8].copy_from_slice(&reply_length.to_le_bytes());
    reply[8..10].copy_from_slice(&num_atoms.to_le_bytes());

    for (i, atom) in properties.iter().enumerate() {
        let offset = 32 + i * 4;
        reply[offset..offset + 4].copy_from_slice(&atom.0.to_le_bytes());
    }

    stream.write_all(&reply)?;

    Ok(())
}

fn handle_set_selection_owner<S: Write>(
    stream: &mut S,
    header: &[u8],
    data: &[u8],
    server: &Arc<Mutex<Server>>,
    client_id: u32,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    // Format: owner(4), selection(4), time(4)
    if data.len() < 12 {
        log::warn!("SetSelectionOwner request too short");
        return Ok(());
    }
    let owner = rd_u32(data, 0);
    let selection = rd_u32(data, 4);
    let time = rd_u32(data, 8);
    log::debug!(
        "SetSelectionOwner: owner=0x{:x}, selection=0x{:x}, time={}",
        owner,
        selection,
        time
    );

    let mut server = server.lock().unwrap();
    if let Err(code) = server.set_selection_owner(
        client_id,
        crate::protocol::Window::new(owner),
        crate::protocol::Atom::new(selection),
        time,
    ) {
        return send_x_error(stream, code, request_sequence(header), owner, 22);
    }
    Ok(())
}

fn handle_get_selection_owner<S: Write>(
    stream: &mut S,
    header: &[u8],
    data: &[u8],
    server: &Arc<Mutex<Server>>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    // Parse GetSelectionOwner request: selection(4)
    if data.len() < 4 {
        log::warn!("GetSelectionOwner request too short");
        return Ok(());
    }

    let selection = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
    log::debug!("GetSelectionOwner: selection=0x{:x}", selection);

    // Get the sequence number from header
    let sequence = u16::from_le_bytes([header[2], header[3]]);

    let server = server.lock().unwrap();
    let owner = server.get_selection_owner(crate::protocol::Atom::new(selection));

    // Encode reply: reply(1), pad(1), sequence(2), length(4), owner(4), pad(20)
    let mut reply = vec![0u8; 32];
    reply[0] = 1; // Reply
    reply[2..4].copy_from_slice(&sequence.to_le_bytes());
    reply[4..8].copy_from_slice(&0u32.to_le_bytes()); // length = 0
    reply[8..12].copy_from_slice(&owner.id().get().to_le_bytes());

    stream.write_all(&reply)?;

    Ok(())
}

fn handle_convert_selection<S: Write>(
    stream: &mut S,
    header: &[u8],
    data: &[u8],
    server: &Arc<Mutex<Server>>,
    client_id: u32,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    // Format: requestor(4), selection(4), target(4), property(4), time(4)
    if data.len() < 20 {
        log::warn!("ConvertSelection request too short");
        return Ok(());
    }
    let requestor = rd_u32(data, 0);
    let selection = rd_u32(data, 4);
    let target = rd_u32(data, 8);
    let property = rd_u32(data, 12);
    let time = rd_u32(data, 16);
    log::debug!(
        "ConvertSelection: requestor=0x{:x}, selection=0x{:x}, target=0x{:x}, property=0x{:x}, time={}",
        requestor,
        selection,
        target,
        property,
        time
    );

    // The owner receives SelectionRequest; without an owner the requestor
    // gets SelectionNotify with property None.
    let mut server = server.lock().unwrap();
    if let Err(code) = server.convert_selection(
        client_id,
        crate::protocol::Window::new(requestor),
        crate::protocol::Atom::new(selection),
        crate::protocol::Atom::new(target),
        crate::protocol::Atom::new(property),
        time,
    ) {
        return send_x_error(stream, code, request_sequence(header), requestor, 24);
    }
    Ok(())
}

fn handle_send_event<S: Write>(
    stream: &mut S,
    header: &[u8],
    data: &[u8],
    server: &Arc<Mutex<Server>>,
    client_id: u32,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    // Format: propagate(header), destination(4), event-mask(4), event(32)
    if data.len() < 40 {
        log::warn!("SendEvent request too short");
        return Ok(());
    }
    let propagate = header[1] != 0;
    let destination = rd_u32(data, 0);
    let event_mask = rd_u32(data, 4);
    let mut event = [0u8; 32];
    event.copy_from_slice(&data[8..40]);
    log::debug!(
        "SendEvent: propagate={}, destination=0x{:x}, event_mask=0x{:x}, event_code={}",
        propagate,
        destination,
        event_mask,
        event[0]
    );

    let mut server = server.lock().unwrap();
    if let Err(code) = server.send_event(client_id, propagate, destination, event_mask, event) {
        let bad = if code == error_code::BAD_WINDOW {
            destination
        } else {
            event[0] as u32
        };
        return send_x_error(stream, code, request_sequence(header), bad, 25);
    }
    Ok(())
}

fn handle_set_input_focus<S: Write>(
    stream: &mut S,
    header: &[u8],
    data: &[u8],
    server: &Arc<Mutex<Server>>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    // Format: revert_to(header), focus(4), time(4)
    if data.len() < 8 {
        log::warn!("SetInputFocus request too short");
        return Ok(());
    }
    let revert_to = header[1];
    let focus = rd_u32(data, 0);
    let time = rd_u32(data, 4);
    let sequence = request_sequence(header);
    log::debug!(
        "SetInputFocus: focus=0x{:x}, revert_to={}, time={}",
        focus,
        revert_to,
        time
    );
    if revert_to > 2 {
        return send_x_error(
            stream,
            error_code::BAD_VALUE,
            sequence,
            revert_to as u32,
            42,
        );
    }

    let mut server = server.lock().unwrap();
    // 0 = None, 1 = PointerRoot; anything else must be a viewable window
    let focus_window = crate::protocol::Window::new(focus);
    if focus > 1 {
        if !server.window_exists(focus_window) {
            return send_x_error(stream, error_code::BAD_WINDOW, sequence, focus, 42);
        }
        if !server.is_viewable(focus_window) {
            return send_x_error(stream, error_code::BAD_MATCH, sequence, 0, 42);
        }
    }
    server.set_input_focus(focus_window, revert_to);
    Ok(())
}

fn handle_get_input_focus<S: Write>(
    stream: &mut S,
    header: &[u8],
    _data: &[u8],
    server: &Arc<Mutex<Server>>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    log::debug!("GetInputFocus");

    // Get the sequence number from header
    let sequence = u16::from_le_bytes([header[2], header[3]]);

    let server = server.lock().unwrap();

    let (focus, revert_to) = server.get_input_focus();

    // Encode and send reply
    let encoder =
        crate::protocol::encoder::ProtocolEncoder::new(crate::protocol::ByteOrder::LSBFirst);
    let reply = encoder.encode_get_input_focus_reply(sequence, focus, revert_to);

    stream.write_all(&reply)?;

    Ok(())
}

fn handle_create_pixmap<S: Write>(
    _stream: &mut S,
    header: &[u8],
    data: &[u8],
    server: &Arc<Mutex<Server>>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    // Parse CreatePixmap request: depth(1 in header), pixmap(4), drawable(4), width(2), height(2)
    if data.len() < 12 {
        log::warn!("CreatePixmap request too short");
        return Ok(());
    }

    let depth = header[1];
    let pixmap = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
    let drawable = u32::from_le_bytes([data[4], data[5], data[6], data[7]]);
    let width = u16::from_le_bytes([data[8], data[9]]);
    let height = u16::from_le_bytes([data[10], data[11]]);

    log::debug!(
        "CreatePixmap: pixmap=0x{:x}, drawable=0x{:x}, {}x{}, depth={}",
        pixmap,
        drawable,
        width,
        height,
        depth
    );

    // Create the pixmap in the backend
    let mut server = server.lock().unwrap();
    server.create_pixmap(pixmap, width, height, depth)?;

    // No reply for CreatePixmap
    Ok(())
}

fn handle_free_pixmap<S: Write>(
    _stream: &mut S,
    _header: &[u8],
    data: &[u8],
    server: &Arc<Mutex<Server>>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    // Parse FreePixmap request: pixmap(4)
    if data.len() < 4 {
        log::warn!("FreePixmap request too short");
        return Ok(());
    }

    let pixmap = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
    log::debug!("FreePixmap: pixmap=0x{:x}", pixmap);

    // Free the pixmap in the backend
    let mut server = server.lock().unwrap();
    server.free_pixmap(pixmap)?;

    // No reply for FreePixmap
    Ok(())
}

fn handle_free_gc<S: Write>(
    _stream: &mut S,
    _header: &[u8],
    data: &[u8],
    server: &Arc<Mutex<Server>>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    // Parse FreeGC request: gc(4)
    if data.len() < 4 {
        log::warn!("FreeGC request too short");
        return Ok(());
    }

    let gc = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
    log::debug!("FreeGC: gc=0x{:x}", gc);

    let mut server = server.lock().unwrap();
    server.free_gc(crate::protocol::GContext::new(gc));

    // No reply for FreeGC
    Ok(())
}

fn handle_clear_area<S: Write>(
    _stream: &mut S,
    header: &[u8],
    data: &[u8],
    server: &Arc<Mutex<Server>>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    // Parse ClearArea request: exposures(1 in header), window(4), x(2), y(2), width(2), height(2)
    if data.len() < 12 {
        log::warn!("ClearArea request too short");
        return Ok(());
    }

    let exposures = header[1] != 0;
    let window = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
    let x = i16::from_le_bytes([data[4], data[5]]);
    let y = i16::from_le_bytes([data[6], data[7]]);
    let width = u16::from_le_bytes([data[8], data[9]]);
    let height = u16::from_le_bytes([data[10], data[11]]);

    log::debug!(
        "ClearArea: window=0x{:x}, ({},{}) {}x{}, exposures={}",
        window,
        x,
        y,
        width,
        height,
        exposures
    );

    let mut server = server.lock().unwrap();
    server.clear_area(
        crate::protocol::Window::new(window),
        x,
        y,
        width,
        height,
        exposures,
    )?;

    // No reply for ClearArea
    Ok(())
}

fn handle_grab_server<S: Write>(
    _stream: &mut S,
    _header: &[u8],
    _data: &[u8],
    _server: &Arc<Mutex<Server>>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    log::debug!("GrabServer (no-op)");
    // No reply for GrabServer
    // In a real X server this would prevent other clients from accessing the server
    // We just ignore it for now
    Ok(())
}

fn handle_ungrab_server<S: Write>(
    _stream: &mut S,
    _header: &[u8],
    _data: &[u8],
    _server: &Arc<Mutex<Server>>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    log::debug!("UngrabServer (no-op)");
    // No reply for UngrabServer
    Ok(())
}

fn handle_query_pointer<S: Write>(
    stream: &mut S,
    header: &[u8],
    data: &[u8],
    server: &Arc<Mutex<Server>>,
    client_id: u32,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    if data.len() < 4 {
        log::warn!("QueryPointer request too short");
        return Ok(());
    }
    let window = rd_u32(data, 0);
    let sequence = request_sequence(header);
    log::debug!("QueryPointer: window=0x{:x}", window);

    let mut server = server.lock().unwrap();
    let win = crate::protocol::Window::new(window);
    if !server.window_exists(win) {
        return send_x_error(stream, error_code::BAD_WINDOW, sequence, window, 38);
    }
    server.reset_motion_hint();
    let root = server.root_window();
    let (pointer_x, pointer_y, _) = server.get_pointer_position();
    let (win_x, win_y, mut child) = server.translate_coordinates(root, win, pointer_x, pointer_y);
    // Window isolation: other clients' windows are not reported (as in
    // QueryTree)
    if child != crate::protocol::Window::NONE && server.isolated_from(client_id, child) {
        child = crate::protocol::Window::NONE;
    }

    let encoder =
        crate::protocol::encoder::ProtocolEncoder::new(crate::protocol::ByteOrder::LSBFirst);
    let reply = encoder.encode_query_pointer_reply(
        sequence,
        true,
        root,
        child,
        pointer_x,
        pointer_y,
        win_x,
        win_y,
        server.pointer_state(),
    );
    stream.write_all(&reply)?;
    Ok(())
}

fn handle_get_motion_events<S: Write>(
    stream: &mut S,
    header: &[u8],
    data: &[u8],
    server: &Arc<Mutex<Server>>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    // Parse GetMotionEvents request: window(4), start(4), stop(4)
    if data.len() < 12 {
        log::warn!("GetMotionEvents request too short");
        return Ok(());
    }

    let window = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
    let start = u32::from_le_bytes([data[4], data[5], data[6], data[7]]);
    let stop = u32::from_le_bytes([data[8], data[9], data[10], data[11]]);

    log::debug!(
        "GetMotionEvents: window=0x{:x}, start={}, stop={}",
        window,
        start,
        stop
    );

    // Get the sequence number from header
    let sequence = u16::from_le_bytes([header[2], header[3]]);

    server.lock().unwrap().reset_motion_hint();

    // Return empty list of motion events (motion history not tracked)
    // Reply: reply(1), pad(1), sequence(2), length(4), n_events(4), pad(20)
    let mut reply = vec![0u8; 32];
    reply[0] = 1; // Reply
    reply[2..4].copy_from_slice(&sequence.to_le_bytes());
    reply[4..8].copy_from_slice(&0u32.to_le_bytes()); // length = 0 (no events)
    reply[8..12].copy_from_slice(&0u32.to_le_bytes()); // n_events = 0

    stream.write_all(&reply)?;

    Ok(())
}

fn handle_translate_coordinates<S: Write>(
    stream: &mut S,
    header: &[u8],
    data: &[u8],
    server: &Arc<Mutex<Server>>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    // Format: src_window(4), dst_window(4), src_x(2), src_y(2)
    if data.len() < 12 {
        log::warn!("TranslateCoordinates request too short");
        return Ok(());
    }
    let src_window = rd_u32(data, 0);
    let dst_window = rd_u32(data, 4);
    let src_x = rd_i16(data, 8);
    let src_y = rd_i16(data, 10);
    let sequence = request_sequence(header);
    log::debug!(
        "TranslateCoordinates: src=0x{:x}, dst=0x{:x}, ({},{})",
        src_window,
        dst_window,
        src_x,
        src_y
    );

    let server = server.lock().unwrap();
    let src_win = crate::protocol::Window::new(src_window);
    let dst_win = crate::protocol::Window::new(dst_window);
    for (w, id) in [(src_win, src_window), (dst_win, dst_window)] {
        if !server.window_exists(w) {
            return send_x_error(stream, error_code::BAD_WINDOW, sequence, id, 40);
        }
    }
    let (dst_x, dst_y, child) = server.translate_coordinates(src_win, dst_win, src_x, src_y);

    let encoder =
        crate::protocol::encoder::ProtocolEncoder::new(crate::protocol::ByteOrder::LSBFirst);
    let reply = encoder.encode_translate_coordinates_reply(sequence, true, child, dst_x, dst_y);
    stream.write_all(&reply)?;
    Ok(())
}

fn handle_query_keymap<S: Write>(
    stream: &mut S,
    header: &[u8],
    _data: &[u8],
    server: &Arc<Mutex<Server>>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    log::debug!("QueryKeymap");
    let sequence = request_sequence(header);
    let keys = server.lock().unwrap().query_keymap();

    let encoder =
        crate::protocol::encoder::ProtocolEncoder::new(crate::protocol::ByteOrder::LSBFirst);
    let reply = encoder.encode_query_keymap_reply(sequence, &keys);

    stream.write_all(&reply)?;

    Ok(())
}

fn handle_grab_pointer<S: Write>(
    stream: &mut S,
    header: &[u8],
    data: &[u8],
    server: &Arc<Mutex<Server>>,
    client_id: u32,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    // Format: owner_events(header), grab_window(4), event_mask(2),
    // pointer_mode(1), keyboard_mode(1), confine_to(4), cursor(4), time(4)
    if data.len() < 20 {
        log::warn!("GrabPointer request too short");
        return Ok(());
    }
    let owner_events = header[1] != 0;
    let grab_window = rd_u32(data, 0);
    let event_mask = rd_u16(data, 4) as u32;
    let confine_to = rd_u32(data, 8);
    let cursor = rd_u32(data, 12);
    let time = rd_u32(data, 16);
    let sequence = request_sequence(header);
    log::debug!(
        "GrabPointer: window=0x{:x}, owner_events={}, event_mask=0x{:x}",
        grab_window,
        owner_events,
        event_mask
    );

    let mut server = server.lock().unwrap();
    for id in [grab_window, confine_to] {
        if id != 0 && !server.window_exists(crate::protocol::Window::new(id)) {
            return send_x_error(stream, error_code::BAD_WINDOW, sequence, id, 26);
        }
    }
    let status = server.grab_pointer(
        client_id,
        crate::protocol::Window::new(grab_window),
        owner_events,
        event_mask,
        data[6],
        data[7],
        crate::protocol::Window::new(confine_to),
        cursor,
        time,
    );
    let encoder =
        crate::protocol::encoder::ProtocolEncoder::new(crate::protocol::ByteOrder::LSBFirst);
    stream.write_all(&encoder.encode_grab_pointer_reply(sequence, status))?;
    Ok(())
}

fn handle_ungrab_pointer<S: Write>(
    _stream: &mut S,
    _header: &[u8],
    data: &[u8],
    server: &Arc<Mutex<Server>>,
    client_id: u32,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    let time = if data.len() >= 4 { rd_u32(data, 0) } else { 0 };
    log::debug!("UngrabPointer: time={}", time);
    server.lock().unwrap().ungrab_pointer(client_id, time);
    Ok(())
}

fn handle_grab_button<S: Write>(
    stream: &mut S,
    header: &[u8],
    data: &[u8],
    server: &Arc<Mutex<Server>>,
    client_id: u32,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    // Format: owner_events(header), grab_window(4), event_mask(2),
    // pointer_mode(1), keyboard_mode(1), confine_to(4), cursor(4),
    // button(1), pad(1), modifiers(2)
    if data.len() < 20 {
        log::warn!("GrabButton request too short");
        return Ok(());
    }
    let grab = PassiveGrab {
        client: client_id,
        window: crate::protocol::Window::new(rd_u32(data, 0)),
        detail: data[16],
        modifiers: rd_u16(data, 18),
        owner_events: header[1] != 0,
        event_mask: rd_u16(data, 4) as u32,
        pointer_mode: data[6],
        keyboard_mode: data[7],
        confine_to: crate::protocol::Window::new(rd_u32(data, 8)),
        cursor: rd_u32(data, 12),
        xi2: None,
    };
    log::debug!("GrabButton: {:?}", grab);
    let window_id = grab.window.id().get();
    if let Err(code) = server.lock().unwrap().grab_button(grab) {
        return send_x_error(stream, code, request_sequence(header), window_id, 28);
    }
    Ok(())
}

fn handle_ungrab_button<S: Write>(
    _stream: &mut S,
    header: &[u8],
    data: &[u8],
    server: &Arc<Mutex<Server>>,
    client_id: u32,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    // Format: button(header), grab_window(4), modifiers(2)
    if data.len() < 6 {
        return Ok(());
    }
    let button = header[1];
    let grab_window = rd_u32(data, 0);
    let modifiers = rd_u16(data, 4);
    log::debug!(
        "UngrabButton: button={}, window=0x{:x}, modifiers=0x{:x}",
        button,
        grab_window,
        modifiers
    );
    server.lock().unwrap().ungrab_button(
        client_id,
        crate::protocol::Window::new(grab_window),
        button,
        modifiers,
    );
    Ok(())
}

fn handle_grab_keyboard<S: Write>(
    stream: &mut S,
    header: &[u8],
    data: &[u8],
    server: &Arc<Mutex<Server>>,
    client_id: u32,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    // Format: owner_events(header), grab_window(4), time(4), pointer_mode(1), keyboard_mode(1)
    if data.len() < 8 {
        log::warn!("GrabKeyboard request too short");
        return Ok(());
    }
    let owner_events = header[1] != 0;
    let grab_window = rd_u32(data, 0);
    let time = rd_u32(data, 4);
    let sequence = request_sequence(header);
    log::debug!(
        "GrabKeyboard: window=0x{:x}, owner_events={}",
        grab_window,
        owner_events
    );

    let mut server = server.lock().unwrap();
    let window = crate::protocol::Window::new(grab_window);
    if !server.window_exists(window) {
        return send_x_error(stream, error_code::BAD_WINDOW, sequence, grab_window, 31);
    }
    // pointer-mode / keyboard-mode default to Asynchronous if truncated
    let pointer_mode = data.get(8).copied().unwrap_or(1);
    let keyboard_mode = data.get(9).copied().unwrap_or(1);
    let status = server.grab_keyboard(
        client_id,
        window,
        owner_events,
        pointer_mode,
        keyboard_mode,
        time,
    );
    let encoder =
        crate::protocol::encoder::ProtocolEncoder::new(crate::protocol::ByteOrder::LSBFirst);
    stream.write_all(&encoder.encode_grab_keyboard_reply(sequence, status))?;
    Ok(())
}

fn handle_ungrab_keyboard<S: Write>(
    _stream: &mut S,
    _header: &[u8],
    data: &[u8],
    server: &Arc<Mutex<Server>>,
    client_id: u32,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    let time = if data.len() >= 4 { rd_u32(data, 0) } else { 0 };
    log::debug!("UngrabKeyboard: time={}", time);
    server.lock().unwrap().ungrab_keyboard(client_id, time);
    Ok(())
}

fn handle_allow_events<S: Write>(
    stream: &mut S,
    header: &[u8],
    data: &[u8],
    server: &Arc<Mutex<Server>>,
    client_id: u32,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    // Format: mode(header), time(4)
    let mode = header[1];
    let time = if data.len() >= 4 { rd_u32(data, 0) } else { 0 };
    log::debug!("AllowEvents: mode={}, time={}", mode, time);
    if mode > 7 {
        return send_x_error(
            stream,
            error_code::BAD_VALUE,
            request_sequence(header),
            mode as u32,
            35,
        );
    }
    server.lock().unwrap().allow_events(client_id, mode, time);
    Ok(())
}

fn handle_grab_key<S: Write>(
    stream: &mut S,
    header: &[u8],
    data: &[u8],
    server: &Arc<Mutex<Server>>,
    client_id: u32,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    // Format: owner_events(header), grab_window(4), modifiers(2), key(1),
    // pointer_mode(1), keyboard_mode(1)
    if data.len() < 9 {
        log::warn!("GrabKey request too short");
        return Ok(());
    }
    let grab = PassiveGrab {
        client: client_id,
        window: crate::protocol::Window::new(rd_u32(data, 0)),
        detail: data[6],
        modifiers: rd_u16(data, 4),
        owner_events: header[1] != 0,
        event_mask: 0,
        pointer_mode: data[7],
        keyboard_mode: data[8],
        confine_to: crate::protocol::Window::NONE,
        cursor: 0,
        xi2: None,
    };
    log::debug!("GrabKey: {:?}", grab);
    let window_id = grab.window.id().get();
    if let Err(code) = server.lock().unwrap().grab_key(grab) {
        return send_x_error(stream, code, request_sequence(header), window_id, 33);
    }
    Ok(())
}

fn handle_ungrab_key<S: Write>(
    _stream: &mut S,
    header: &[u8],
    data: &[u8],
    server: &Arc<Mutex<Server>>,
    client_id: u32,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    // Format: key(header), grab_window(4), modifiers(2)
    if data.len() < 6 {
        log::warn!("UngrabKey request too short");
        return Ok(());
    }
    let key = header[1];
    let grab_window = rd_u32(data, 0);
    let modifiers = rd_u16(data, 4);
    log::debug!(
        "UngrabKey: key={}, grab_window=0x{:x}, modifiers=0x{:x}",
        key,
        grab_window,
        modifiers
    );
    server.lock().unwrap().ungrab_key(
        client_id,
        crate::protocol::Window::new(grab_window),
        key,
        modifiers,
    );
    Ok(())
}

fn handle_warp_pointer<S: Write>(
    _stream: &mut S,
    _header: &[u8],
    data: &[u8],
    _server: &Arc<Mutex<Server>>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    // Parse WarpPointer request
    if data.len() < 20 {
        log::warn!("WarpPointer request too short");
        return Ok(());
    }

    let src_window = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
    let dst_window = u32::from_le_bytes([data[4], data[5], data[6], data[7]]);
    let dst_x = i16::from_le_bytes([data[16], data[17]]);
    let dst_y = i16::from_le_bytes([data[18], data[19]]);

    log::debug!(
        "WarpPointer: src=0x{:x}, dst=0x{:x}, ({},{})",
        src_window,
        dst_window,
        dst_x,
        dst_y
    );

    // TODO: Actually warp pointer using backend
    // No reply for WarpPointer
    Ok(())
}

fn handle_create_colormap<S: Write>(
    _stream: &mut S,
    header: &[u8],
    data: &[u8],
    server: &Arc<Mutex<Server>>,
    client_id: u32,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    // Parse CreateColormap request: alloc(1 in header), mid(4), window(4), visual(4)
    if data.len() < 12 {
        log::warn!("CreateColormap request too short");
        return Ok(());
    }

    let alloc = header[1];
    let mid = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
    let window = u32::from_le_bytes([data[4], data[5], data[6], data[7]]);
    let visual = u32::from_le_bytes([data[8], data[9], data[10], data[11]]);

    log::debug!(
        "CreateColormap: mid=0x{:x}, window=0x{:x}, visual=0x{:x}, alloc={}",
        mid,
        window,
        visual,
        alloc
    );

    // TrueColor colormaps have no cells to manage: only the ID is recorded
    // (for BadColor checks and cleanup). No reply for CreateColormap.
    server
        .lock()
        .unwrap()
        .resource_tracker
        .track_colormap(client_id, mid);
    Ok(())
}

fn handle_free_colormap<S: Write>(
    _stream: &mut S,
    _header: &[u8],
    data: &[u8],
    server: &Arc<Mutex<Server>>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    // Parse FreeColormap request: cmap(4)
    if data.len() < 4 {
        log::warn!("FreeColormap request too short");
        return Ok(());
    }

    let cmap = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
    log::debug!("FreeColormap: cmap=0x{:x}", cmap);

    // The default colormap is never freed. No reply for FreeColormap.
    server
        .lock()
        .unwrap()
        .resource_tracker
        .untrack_colormap(cmap);
    Ok(())
}

fn handle_free_colors<S: Write>(
    _stream: &mut S,
    _header: &[u8],
    data: &[u8],
    _server: &Arc<Mutex<Server>>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    // Parse FreeColors request: cmap(4), plane_mask(4), pixels(n*4)
    if data.len() < 8 {
        log::warn!("FreeColors request too short");
        return Ok(());
    }

    let cmap = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
    let plane_mask = u32::from_le_bytes([data[4], data[5], data[6], data[7]]);

    log::debug!(
        "FreeColors: cmap=0x{:x}, plane_mask=0x{:x}",
        cmap,
        plane_mask
    );

    // For TrueColor, this is a no-op
    // No reply for FreeColors
    Ok(())
}

fn handle_query_colors<S: Write>(
    stream: &mut S,
    header: &[u8],
    data: &[u8],
    _server: &Arc<Mutex<Server>>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    // Parse QueryColors request: cmap(4), pixels(n*4)
    if data.len() < 4 {
        log::warn!("QueryColors request too short");
        return Ok(());
    }

    let cmap = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
    let num_pixels = (data.len() - 4) / 4;
    let sequence = u16::from_le_bytes([header[2], header[3]]);

    log::debug!("QueryColors: cmap=0x{:x}, num_pixels={}", cmap, num_pixels);

    // For TrueColor visual, decode pixel values directly
    // Each pixel is a 32-bit value with RGB packed in it
    // Reply format: 1(reply), pad, seq(2), length(4), nColors(2), pad(22), then colors(n*8)
    let reply_length = (num_pixels * 8 + 24) / 4; // in 4-byte units after header

    let mut reply = vec![0u8; 32 + num_pixels * 8];
    reply[0] = 1; // Reply
    reply[2..4].copy_from_slice(&sequence.to_le_bytes());
    reply[4..8].copy_from_slice(&(reply_length as u32 - 6).to_le_bytes()); // length after first 32 bytes
    reply[8..10].copy_from_slice(&(num_pixels as u16).to_le_bytes());

    // For each pixel, extract RGB and return
    for i in 0..num_pixels {
        let pixel_offset = 4 + i * 4;
        if pixel_offset + 4 <= data.len() {
            let pixel = u32::from_le_bytes([
                data[pixel_offset],
                data[pixel_offset + 1],
                data[pixel_offset + 2],
                data[pixel_offset + 3],
            ]);

            // For TrueColor 24-bit: pixel = 0x00RRGGBB
            // Convert 8-bit to 16-bit by shifting left 8 and OR with original
            let red = ((pixel >> 16) & 0xFF) as u16;
            let green = ((pixel >> 8) & 0xFF) as u16;
            let blue = (pixel & 0xFF) as u16;

            // Scale 8-bit to 16-bit
            let red16 = (red << 8) | red;
            let green16 = (green << 8) | green;
            let blue16 = (blue << 8) | blue;

            // Each color entry is 8 bytes: red(2), green(2), blue(2), pad(2)
            let color_offset = 32 + i * 8;
            reply[color_offset..color_offset + 2].copy_from_slice(&red16.to_le_bytes());
            reply[color_offset + 2..color_offset + 4].copy_from_slice(&green16.to_le_bytes());
            reply[color_offset + 4..color_offset + 6].copy_from_slice(&blue16.to_le_bytes());
            // pad bytes already 0
        }
    }

    stream.write_all(&reply)?;
    Ok(())
}

fn handle_create_cursor<S: Write>(
    _stream: &mut S,
    _header: &[u8],
    data: &[u8],
    server: &Arc<Mutex<Server>>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    // CreateCursor: cid(4), source(4), mask(4), fore RGB(6), back RGB(6), x(2), y(2)
    if data.len() < 28 {
        log::warn!("CreateCursor request too short");
        return Ok(());
    }

    let cid = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
    let source = u32::from_le_bytes([data[4], data[5], data[6], data[7]]);
    let mask = u32::from_le_bytes([data[8], data[9], data[10], data[11]]);
    let (fore, back) = parse_cursor_colors(&data[12..24]);
    let x_hot = u16::from_le_bytes([data[24], data[25]]);
    let y_hot = u16::from_le_bytes([data[26], data[27]]);

    log::debug!(
        "CreateCursor: cid=0x{:x}, source=0x{:x}, mask=0x{:x}, fore={:?}, back={:?}, hot=({},{})",
        cid,
        source,
        mask,
        fore,
        back,
        x_hot,
        y_hot
    );

    let mut server = server.lock().unwrap();
    if let Err(e) = server.create_pixmap_cursor(cid, source, mask, fore, back, x_hot, y_hot) {
        log::warn!(
            "Failed to create pixmap cursor 0x{:x}: {}; using default arrow",
            cid,
            e
        );
        if let Err(e) =
            server.create_cursor_from_standard(cid, crate::backend::StandardCursor::LeftPtr)
        {
            log::warn!("Failed to create fallback cursor 0x{:x}: {:?}", cid, e);
        }
    }

    // No reply for CreateCursor
    Ok(())
}

/// Parse foreground and background cursor colours (6 x CARD16) from 12 bytes
fn parse_cursor_colors(data: &[u8]) -> (crate::backend::CursorColor, crate::backend::CursorColor) {
    let word = |i: usize| u16::from_le_bytes([data[i], data[i + 1]]);
    (
        crate::backend::CursorColor {
            red: word(0),
            green: word(2),
            blue: word(4),
        },
        crate::backend::CursorColor {
            red: word(6),
            green: word(8),
            blue: word(10),
        },
    )
}

fn handle_create_glyph_cursor<S: Write>(
    _stream: &mut S,
    _header: &[u8],
    data: &[u8],
    server: &Arc<Mutex<Server>>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    // CreateGlyphCursor: cid(4), source-font(4), mask-font(4), source-char(2),
    // mask-char(2), fore RGB(6), back RGB(6)
    if data.len() < 28 {
        log::warn!("CreateGlyphCursor request too short");
        return Ok(());
    }

    let cid = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
    let source_font = u32::from_le_bytes([data[4], data[5], data[6], data[7]]);
    let source_char = u16::from_le_bytes([data[12], data[13]]);
    let (fore, back) = parse_cursor_colors(&data[16..28]);

    log::debug!(
        "CreateGlyphCursor: cid=0x{:x}, font=0x{:x}, char={}, fore={:?}, back={:?}",
        cid,
        source_font,
        source_char,
        fore,
        back
    );

    // Map the glyph char to a StandardCursor, defaulting to LeftPtr
    let cursor_shape = crate::backend::StandardCursor::from_glyph(source_char)
        .unwrap_or(crate::backend::StandardCursor::LeftPtr);

    let mut server = server.lock().unwrap();
    if let Err(e) = server.create_glyph_cursor(cid, cursor_shape, fore, back) {
        log::warn!("Failed to create glyph cursor 0x{:x}: {:?}", cid, e);
    }

    // No reply for CreateGlyphCursor
    Ok(())
}

fn handle_free_cursor<S: Write>(
    _stream: &mut S,
    _header: &[u8],
    data: &[u8],
    server: &Arc<Mutex<Server>>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    // Parse FreeCursor request: cursor(4)
    if data.len() < 4 {
        log::warn!("FreeCursor request too short");
        return Ok(());
    }

    let cursor = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
    log::debug!("FreeCursor: cursor=0x{:x}", cursor);

    let mut server = server.lock().unwrap();
    server.free_cursor(cursor)?;

    // No reply for FreeCursor
    Ok(())
}

fn handle_query_best_size<S: Write>(
    stream: &mut S,
    header: &[u8],
    data: &[u8],
    _server: &Arc<Mutex<Server>>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    // Parse QueryBestSize request: class(1 in header), drawable(4), width(2), height(2)
    if data.len() < 8 {
        log::warn!("QueryBestSize request too short");
        return Ok(());
    }

    let class = header[1]; // 0=Cursor, 1=Tile, 2=Stipple
    let _drawable = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
    let width = u16::from_le_bytes([data[4], data[5]]);
    let height = u16::from_le_bytes([data[6], data[7]]);

    let class_str = match class {
        0 => "Cursor",
        1 => "Tile",
        2 => "Stipple",
        _ => "Unknown",
    };

    log::debug!(
        "QueryBestSize: class={} ({}), width={}, height={}",
        class,
        class_str,
        width,
        height
    );

    // Get the sequence number from header
    let sequence = u16::from_le_bytes([header[2], header[3]]);

    // Return the input size as the best size (most servers support arbitrary sizes)
    // Reply: reply(1), pad(1), sequence(2), length(4), width(2), height(2), pad(20)
    let mut reply = vec![0u8; 32];
    reply[0] = 1; // Reply
    reply[2..4].copy_from_slice(&sequence.to_le_bytes());
    reply[4..8].copy_from_slice(&0u32.to_le_bytes()); // length = 0
    reply[8..10].copy_from_slice(&width.to_le_bytes());
    reply[10..12].copy_from_slice(&height.to_le_bytes());

    stream.write_all(&reply)?;

    Ok(())
}

fn handle_change_keyboard_mapping<S: Write>(
    stream: &mut S,
    header: &[u8],
    data: &[u8],
    server: &Arc<Mutex<Server>>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    // keycode-count(header[1]), first-keycode(1), keysyms-per-keycode(1),
    // pad(2), keysyms(count * per * 4)
    if data.len() < 4 {
        log::warn!("ChangeKeyboardMapping request too short");
        return Ok(());
    }
    let count = header[1];
    let first = data[0];
    let per = data[1];
    let syms: Vec<u32> = data[4..]
        .as_chunks::<4>()
        .0
        .iter()
        .map(|c| u32::from_le_bytes(*c))
        .collect();
    log::debug!(
        "ChangeKeyboardMapping: first={}, count={}, per={}",
        first,
        count,
        per
    );
    let result = server
        .lock()
        .unwrap()
        .change_keyboard_mapping(first, count, per, &syms);
    if let Err((code, value)) = result {
        return send_x_error(stream, code, request_sequence(header), value, 100);
    }
    Ok(())
}

pub(crate) fn handle_get_keyboard_mapping<S: Write>(
    stream: &mut S,
    header: &[u8],
    data: &[u8],
    server: &Arc<Mutex<Server>>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    // first-keycode(1), count(1)
    if data.len() < 2 {
        log::warn!("GetKeyboardMapping request too short");
        return Ok(());
    }
    let first_keycode = data[0];
    let count = data[1];
    let sequence = request_sequence(header);
    log::debug!(
        "GetKeyboardMapping: first_keycode={}, count={}",
        first_keycode,
        count
    );

    let result = server
        .lock()
        .unwrap()
        .get_keyboard_mapping(first_keycode, count);
    let (per, keysyms) = match result {
        Ok(v) => v,
        Err(value) => {
            return send_x_error(stream, error_code::BAD_VALUE, sequence, value, 101);
        }
    };
    let mut reply = vec![0u8; 32 + keysyms.len() * 4];
    reply[0] = 1;
    reply[1] = per;
    reply[2..4].copy_from_slice(&sequence.to_le_bytes());
    reply[4..8].copy_from_slice(&(keysyms.len() as u32).to_le_bytes());
    for (i, sym) in keysyms.iter().enumerate() {
        reply[32 + i * 4..36 + i * 4].copy_from_slice(&sym.to_le_bytes());
    }
    stream.write_all(&reply)?;
    Ok(())
}

fn handle_set_pointer_mapping<S: Write>(
    stream: &mut S,
    header: &[u8],
    data: &[u8],
    _server: &Arc<Mutex<Server>>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    // Parse SetPointerMapping request: n_elts(1 in header), map(n)
    let n_elts = header[1];

    log::debug!(
        "SetPointerMapping: n_elts={}, data_len={}",
        n_elts,
        data.len()
    );

    // Get the sequence number from header
    let sequence = u16::from_le_bytes([header[2], header[3]]);

    // Reply: reply(1), status(1), sequence(2), length(4), pad(24)
    let mut reply = vec![0u8; 32];
    reply[0] = 1; // Reply
    reply[1] = 0; // Success (MappingSuccess)
    reply[2..4].copy_from_slice(&sequence.to_le_bytes());
    reply[4..8].copy_from_slice(&0u32.to_le_bytes()); // length = 0

    stream.write_all(&reply)?;

    Ok(())
}

fn handle_get_pointer_mapping<S: Write>(
    stream: &mut S,
    header: &[u8],
    _data: &[u8],
    _server: &Arc<Mutex<Server>>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    log::debug!("GetPointerMapping");

    // Get the sequence number from header
    let sequence = u16::from_le_bytes([header[2], header[3]]);

    // Return default pointer mapping (1:1 for 5 buttons)
    let n_buttons = 5u8;
    let map_length = (n_buttons as usize).div_ceil(4) as u32; // pad to 4-byte boundary

    // Reply: reply(1), n_elts(1), sequence(2), length(4), pad(24), map(n)
    let mut reply = vec![0u8; 32 + (map_length as usize) * 4];
    reply[0] = 1; // Reply
    reply[1] = n_buttons;
    reply[2..4].copy_from_slice(&sequence.to_le_bytes());
    reply[4..8].copy_from_slice(&map_length.to_le_bytes());

    // Default mapping: button 1->1, 2->2, 3->3, 4->4, 5->5
    for i in 0..n_buttons as usize {
        reply[32 + i] = (i + 1) as u8;
    }

    stream.write_all(&reply)?;

    Ok(())
}

fn handle_no_operation<S: Write>(
    _stream: &mut S,
    _header: &[u8],
    _data: &[u8],
    _server: &Arc<Mutex<Server>>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    log::debug!("NoOperation");
    // NoOperation - does nothing, no reply
    Ok(())
}

fn handle_set_screen_saver<S: Write>(
    _stream: &mut S,
    _header: &[u8],
    data: &[u8],
    _server: &Arc<Mutex<Server>>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    // Parse SetScreenSaver request: timeout(2), interval(2), prefer_blanking(1), allow_exposures(1)
    if data.len() < 6 {
        log::warn!("SetScreenSaver request too short");
        return Ok(());
    }

    let timeout = i16::from_le_bytes([data[0], data[1]]);
    let interval = i16::from_le_bytes([data[2], data[3]]);
    let prefer_blanking = data[4];
    let allow_exposures = data[5];

    log::debug!(
        "SetScreenSaver: timeout={}, interval={}, prefer_blanking={}, allow_exposures={}",
        timeout,
        interval,
        prefer_blanking,
        allow_exposures
    );

    // TODO: Could integrate with system screen saver settings
    // No reply for SetScreenSaver
    Ok(())
}

fn handle_get_screen_saver<S: Write>(
    stream: &mut S,
    header: &[u8],
    _data: &[u8],
    _server: &Arc<Mutex<Server>>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    log::debug!("GetScreenSaver");

    // Get the sequence number from header
    let sequence = u16::from_le_bytes([header[2], header[3]]);

    // Return default values (screen saver disabled)
    let encoder =
        crate::protocol::encoder::ProtocolEncoder::new(crate::protocol::ByteOrder::LSBFirst);
    let reply = encoder.encode_get_screen_saver_reply(
        sequence, 0, // timeout (disabled)
        0, // interval
        0, // prefer_blanking (No)
        0, // allow_exposures (No)
    );

    stream.write_all(&reply)?;

    Ok(())
}

fn handle_change_active_pointer_grab<S: Write>(
    _stream: &mut S,
    _header: &[u8],
    data: &[u8],
    server: &Arc<Mutex<Server>>,
    client_id: u32,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    // Format: cursor(4), time(4), event_mask(2)
    if data.len() < 10 {
        log::warn!("ChangeActivePointerGrab request too short");
        return Ok(());
    }
    let cursor = rd_u32(data, 0);
    let time = rd_u32(data, 4);
    let event_mask = rd_u16(data, 8) as u32;
    log::debug!(
        "ChangeActivePointerGrab: cursor=0x{:x}, time={}, event_mask=0x{:x}",
        cursor,
        time,
        event_mask
    );
    server
        .lock()
        .unwrap()
        .change_active_pointer_grab(client_id, event_mask, cursor, time);
    Ok(())
}

fn handle_set_font_path<S: Write>(
    _stream: &mut S,
    _header: &[u8],
    data: &[u8],
    _server: &Arc<Mutex<Server>>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    if data.len() < 4 {
        log::warn!("SetFontPath request too short");
        return Ok(());
    }
    let n_paths = u16::from_le_bytes([data[0], data[1]]);
    log::debug!("SetFontPath: n_paths={}", n_paths);
    Ok(())
}

fn handle_get_font_path<S: Write>(
    stream: &mut S,
    header: &[u8],
    _data: &[u8],
    _server: &Arc<Mutex<Server>>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    log::debug!("GetFontPath");
    let sequence = u16::from_le_bytes([header[2], header[3]]);
    let mut reply = vec![0u8; 32];
    reply[0] = 1;
    reply[2..4].copy_from_slice(&sequence.to_le_bytes());
    stream.write_all(&reply)?;
    Ok(())
}

fn handle_set_dashes<S: Write>(
    _stream: &mut S,
    _header: &[u8],
    data: &[u8],
    server: &Arc<Mutex<Server>>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    // SetDashes: gc(4), dash-offset(2), n(2), dashes(n bytes, padded)
    let Some((gc, dash_offset, dashes)) = parse_set_dashes(data) else {
        log::warn!("SetDashes request malformed");
        return Ok(());
    };
    log::debug!(
        "SetDashes: gc=0x{:x}, dash_offset={}, dashes={:?}",
        gc,
        dash_offset,
        dashes
    );
    let mut server = server.lock().unwrap();
    server.set_gc_dashes(crate::protocol::GContext::new(gc), dash_offset, dashes)?;
    Ok(())
}

/// Parse a SetDashes request body into (gc, dash_offset, dashes)
fn parse_set_dashes(data: &[u8]) -> Option<(u32, u16, &[u8])> {
    if data.len() < 8 {
        return None;
    }
    let gc = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
    let dash_offset = u16::from_le_bytes([data[4], data[5]]);
    let n_dashes = u16::from_le_bytes([data[6], data[7]]) as usize;
    let dashes = data.get(8..8 + n_dashes)?;
    Some((gc, dash_offset, dashes))
}

fn handle_set_clip_rectangles<S: Write>(
    _stream: &mut S,
    header: &[u8],
    data: &[u8],
    server: &Arc<Mutex<Server>>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    // SetClipRectangles: ordering in header[1]; gc(4), clip-x(2), clip-y(2), rects(8 each)
    let ordering = header[1];
    let Some((gc, clip_x, clip_y, rects)) = parse_set_clip_rectangles(data) else {
        log::warn!("SetClipRectangles request too short");
        return Ok(());
    };
    if ordering > 3 {
        log::warn!("SetClipRectangles: invalid ordering {}", ordering);
        return Ok(());
    }
    log::debug!(
        "SetClipRectangles: ordering={}, gc=0x{:x}, origin=({},{}), rects={:?}",
        ordering,
        gc,
        clip_x,
        clip_y,
        rects
    );
    let mut server = server.lock().unwrap();
    server.set_gc_clip_rectangles(
        crate::protocol::GContext::new(gc),
        clip_x,
        clip_y,
        rects,
        ordering,
    )?;
    Ok(())
}

/// Parse a SetClipRectangles request body into (gc, clip_x, clip_y, rectangles)
fn parse_set_clip_rectangles(
    data: &[u8],
) -> Option<(u32, i16, i16, Vec<crate::protocol::Rectangle>)> {
    if data.len() < 8 {
        return None;
    }
    let gc = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
    let clip_x = i16::from_le_bytes([data[4], data[5]]);
    let clip_y = i16::from_le_bytes([data[6], data[7]]);
    let (chunks, _) = data[8..].as_chunks::<8>();
    let rects = chunks
        .iter()
        .map(|c| crate::protocol::Rectangle {
            x: i16::from_le_bytes([c[0], c[1]]),
            y: i16::from_le_bytes([c[2], c[3]]),
            width: u16::from_le_bytes([c[4], c[5]]),
            height: u16::from_le_bytes([c[6], c[7]]),
        })
        .collect();
    Some((gc, clip_x, clip_y, rects))
}

fn handle_copy_plane<S: Write>(
    stream: &mut S,
    header: &[u8],
    data: &[u8],
    server: &Arc<Mutex<Server>>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    // src-drawable(4), dst-drawable(4), gc(4), src-x(2), src-y(2),
    // dst-x(2), dst-y(2), width(2), height(2), bit-plane(4)
    if data.len() < 28 {
        log::warn!("CopyPlane request too short");
        return Ok(());
    }
    let sequence = request_sequence(header);
    let src = rd_u32(data, 0);
    let dst = rd_u32(data, 4);
    let gc = rd_u32(data, 8);
    let src_x = rd_i16(data, 12);
    let src_y = rd_i16(data, 14);
    let dst_x = rd_i16(data, 16);
    let dst_y = rd_i16(data, 18);
    let width = rd_u16(data, 20);
    let height = rd_u16(data, 22);
    let bit_plane = rd_u32(data, 24);
    log::debug!(
        "CopyPlane: src=0x{:x}, dst=0x{:x}, gc=0x{:x}, ({},{}) -> ({},{}), {}x{}, bit_plane=0x{:x}",
        src,
        dst,
        gc,
        src_x,
        src_y,
        dst_x,
        dst_y,
        width,
        height,
        bit_plane
    );

    let exposures = {
        let mut server = server.lock().unwrap();
        let resolved_src = server.resolve_drawable(src);
        let resolved_dst = server.resolve_drawable(dst);
        let Some((sw, sh, depth)) = server.drawable_geometry(resolved_src) else {
            return send_x_error(stream, 9, sequence, src, 63); // BadDrawable
        };
        if server.drawable_geometry(resolved_dst).is_none() {
            return send_x_error(stream, 9, sequence, dst, 63);
        }
        if server.get_gc(crate::protocol::GContext::new(gc)).is_none() {
            return send_x_error(stream, 13, sequence, gc, 63); // BadGC
        }
        if !valid_bit_plane(bit_plane, depth) {
            return send_x_error(stream, error_code::BAD_VALUE, sequence, bit_plane, 63);
        }
        // Only the part of the source inside the source drawable is copied
        let x0 = (src_x as i32).max(0);
        let y0 = (src_y as i32).max(0);
        let x1 = (src_x as i32 + width as i32).min(sw as i32);
        let y1 = (src_y as i32 + height as i32).min(sh as i32);
        if x0 < x1 && y0 < y1 {
            server.copy_plane(
                resolved_src,
                resolved_dst,
                crate::protocol::GContext::new(gc),
                x0 as i16,
                y0 as i16,
                (dst_x as i32 + x0 - src_x as i32) as i16,
                (dst_y as i32 + y0 - src_y as i32) as i16,
                (x1 - x0) as u16,
                (y1 - y0) as u16,
                bit_plane,
            )?;
        }
        copy_exposures(
            &server,
            gc,
            resolved_src,
            resolved_dst,
            (src_x, src_y, width, height),
            (dst_x, dst_y),
        )
    };
    if let Some(regions) = exposures {
        send_copy_exposures(stream, sequence, dst, 63, &regions)?;
    }
    Ok(())
}

/// A CopyPlane bit-plane must have exactly one bit set, below 2^depth
fn valid_bit_plane(plane: u32, depth: u8) -> bool {
    plane.count_ones() == 1 && (depth >= 32 || plane < (1u32 << depth))
}

fn handle_copy_colormap_and_free<S: Write>(
    _stream: &mut S,
    _header: &[u8],
    data: &[u8],
    server: &Arc<Mutex<Server>>,
    client_id: u32,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    if data.len() < 8 {
        return Ok(());
    }
    let mid = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
    let src = u32::from_le_bytes([data[4], data[5], data[6], data[7]]);
    log::debug!("CopyColormapAndFree: mid=0x{:x}, src=0x{:x}", mid, src);
    // A TrueColor colormap has no allocations to move: just a new ID
    server
        .lock()
        .unwrap()
        .resource_tracker
        .track_colormap(client_id, mid);
    Ok(())
}

fn handle_install_colormap<S: Write>(
    _stream: &mut S,
    _header: &[u8],
    data: &[u8],
    _server: &Arc<Mutex<Server>>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    if data.len() < 4 {
        return Ok(());
    }
    let cmap = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
    log::debug!("InstallColormap: cmap=0x{:x}", cmap);
    Ok(())
}

fn handle_uninstall_colormap<S: Write>(
    _stream: &mut S,
    _header: &[u8],
    data: &[u8],
    _server: &Arc<Mutex<Server>>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    if data.len() < 4 {
        return Ok(());
    }
    let cmap = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
    log::debug!("UninstallColormap: cmap=0x{:x}", cmap);
    Ok(())
}

fn handle_list_installed_colormaps<S: Write>(
    stream: &mut S,
    header: &[u8],
    data: &[u8],
    _server: &Arc<Mutex<Server>>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    if data.len() < 4 {
        return Ok(());
    }
    let window = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
    log::debug!("ListInstalledColormaps: window=0x{:x}", window);
    let sequence = u16::from_le_bytes([header[2], header[3]]);
    // Default colormap is always 0x20 (matches connection setup)
    let default_cmap = 0x20u32;
    let mut reply = vec![0u8; 36];
    reply[0] = 1;
    reply[2..4].copy_from_slice(&sequence.to_le_bytes());
    reply[4..8].copy_from_slice(&1u32.to_le_bytes());
    reply[8..10].copy_from_slice(&1u16.to_le_bytes());
    reply[32..36].copy_from_slice(&default_cmap.to_le_bytes());
    stream.write_all(&reply)?;
    Ok(())
}

fn handle_alloc_color_cells<S: Write>(
    stream: &mut S,
    header: &[u8],
    data: &[u8],
    _server: &Arc<Mutex<Server>>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    if data.len() < 8 {
        return Ok(());
    }
    let cmap = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
    log::debug!(
        "AllocColorCells: cmap=0x{:x} (TrueColor - returning Alloc error)",
        cmap
    );
    let sequence = u16::from_le_bytes([header[2], header[3]]);
    let mut error = vec![0u8; 32];
    error[0] = 0;
    error[1] = 11;
    error[2..4].copy_from_slice(&sequence.to_le_bytes());
    stream.write_all(&error)?;
    Ok(())
}

fn handle_alloc_color_planes<S: Write>(
    stream: &mut S,
    header: &[u8],
    data: &[u8],
    _server: &Arc<Mutex<Server>>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    if data.len() < 12 {
        return Ok(());
    }
    let cmap = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
    log::debug!(
        "AllocColorPlanes: cmap=0x{:x} (TrueColor - returning Alloc error)",
        cmap
    );
    let sequence = u16::from_le_bytes([header[2], header[3]]);
    let mut error = vec![0u8; 32];
    error[0] = 0;
    error[1] = 11;
    error[2..4].copy_from_slice(&sequence.to_le_bytes());
    stream.write_all(&error)?;
    Ok(())
}

fn handle_store_colors<S: Write>(
    _stream: &mut S,
    _header: &[u8],
    data: &[u8],
    _server: &Arc<Mutex<Server>>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    if data.len() < 4 {
        return Ok(());
    }
    let cmap = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
    log::debug!("StoreColors: cmap=0x{:x} (TrueColor no-op)", cmap);
    Ok(())
}

fn handle_store_named_color<S: Write>(
    _stream: &mut S,
    _header: &[u8],
    data: &[u8],
    _server: &Arc<Mutex<Server>>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    if data.len() < 10 {
        return Ok(());
    }
    let cmap = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
    log::debug!("StoreNamedColor: cmap=0x{:x} (TrueColor no-op)", cmap);
    Ok(())
}

fn handle_lookup_color<S: Write>(
    stream: &mut S,
    header: &[u8],
    data: &[u8],
    server: &Arc<Mutex<Server>>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    // colormap(4), name-length(2), pad(2), name
    let sequence = request_sequence(header);
    let name_len = rd_u16(data, 4) as usize;
    let Some(name) = data.get(8..8 + name_len) else {
        return send_x_error(stream, error_code::BAD_LENGTH, sequence, 0, 92);
    };
    let name = String::from_utf8_lossy(name).into_owned();
    log::debug!("LookupColor: name={}", name);
    let Some((_, er, eg, eb, vr, vg, vb)) = server.lock().unwrap().lookup_named_color(&name) else {
        return send_x_error(stream, error_code::BAD_NAME, sequence, 0, 92);
    };
    let mut reply = vec![0u8; 32];
    reply[0] = 1;
    reply[2..4].copy_from_slice(&sequence.to_le_bytes());
    for (i, v) in [er, eg, eb, vr, vg, vb].into_iter().enumerate() {
        reply[8 + 2 * i..10 + 2 * i].copy_from_slice(&v.to_le_bytes());
    }
    stream.write_all(&reply)?;
    Ok(())
}

fn handle_recolor_cursor<S: Write>(
    _stream: &mut S,
    _header: &[u8],
    data: &[u8],
    server: &Arc<Mutex<Server>>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    // RecolorCursor: cursor(4), fore RGB(6), back RGB(6)
    if data.len() < 16 {
        log::warn!("RecolorCursor request too short");
        return Ok(());
    }
    let cursor = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
    let (fore, back) = parse_cursor_colors(&data[4..16]);
    log::debug!(
        "RecolorCursor: cursor=0x{:x}, fore={:?}, back={:?}",
        cursor,
        fore,
        back
    );
    let mut server = server.lock().unwrap();
    if let Err(e) = server.recolor_cursor(cursor, fore, back) {
        log::warn!("RecolorCursor 0x{:x} failed: {}", cursor, e);
    }
    Ok(())
}

fn handle_change_keyboard_control<S: Write>(
    _stream: &mut S,
    _header: &[u8],
    data: &[u8],
    _server: &Arc<Mutex<Server>>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    if data.len() < 4 {
        return Ok(());
    }
    let value_mask = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
    log::debug!("ChangeKeyboardControl: value_mask=0x{:x}", value_mask);
    Ok(())
}

fn handle_get_keyboard_control<S: Write>(
    stream: &mut S,
    header: &[u8],
    _data: &[u8],
    _server: &Arc<Mutex<Server>>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    log::debug!("GetKeyboardControl");
    let sequence = u16::from_le_bytes([header[2], header[3]]);
    let mut reply = vec![0u8; 52];
    reply[0] = 1;
    reply[1] = 1;
    reply[2..4].copy_from_slice(&sequence.to_le_bytes());
    reply[4..8].copy_from_slice(&5u32.to_le_bytes());
    reply[12] = 50;
    reply[13] = 50;
    reply[14..16].copy_from_slice(&400u16.to_le_bytes());
    reply[16..18].copy_from_slice(&100u16.to_le_bytes());
    for i in 0..32 {
        reply[20 + i] = 0xFF;
    }
    stream.write_all(&reply)?;
    Ok(())
}

fn handle_change_pointer_control<S: Write>(
    _stream: &mut S,
    _header: &[u8],
    data: &[u8],
    _server: &Arc<Mutex<Server>>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    if data.len() < 8 {
        return Ok(());
    }
    let accel_num = i16::from_le_bytes([data[0], data[1]]);
    let accel_denom = i16::from_le_bytes([data[2], data[3]]);
    let threshold = i16::from_le_bytes([data[4], data[5]]);
    log::debug!(
        "ChangePointerControl: accel={}/{}, threshold={}",
        accel_num,
        accel_denom,
        threshold
    );
    Ok(())
}

fn handle_get_pointer_control<S: Write>(
    stream: &mut S,
    header: &[u8],
    _data: &[u8],
    _server: &Arc<Mutex<Server>>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    log::debug!("GetPointerControl");
    let sequence = u16::from_le_bytes([header[2], header[3]]);
    let mut reply = vec![0u8; 32];
    reply[0] = 1;
    reply[2..4].copy_from_slice(&sequence.to_le_bytes());
    reply[8..10].copy_from_slice(&2u16.to_le_bytes());
    reply[10..12].copy_from_slice(&1u16.to_le_bytes());
    reply[12..14].copy_from_slice(&4u16.to_le_bytes());
    stream.write_all(&reply)?;
    Ok(())
}

fn handle_change_hosts<S: Write>(
    _stream: &mut S,
    header: &[u8],
    data: &[u8],
    _server: &Arc<Mutex<Server>>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    if data.len() < 4 {
        return Ok(());
    }
    let mode = header[1];
    let family = data[0];
    log::debug!("ChangeHosts: mode={}, family={}", mode, family);
    Ok(())
}

fn handle_list_hosts<S: Write>(
    stream: &mut S,
    header: &[u8],
    _data: &[u8],
    _server: &Arc<Mutex<Server>>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    log::debug!("ListHosts");
    let sequence = u16::from_le_bytes([header[2], header[3]]);
    let mut reply = vec![0u8; 32];
    reply[0] = 1;
    reply[1] = 0;
    reply[2..4].copy_from_slice(&sequence.to_le_bytes());
    stream.write_all(&reply)?;
    Ok(())
}

fn handle_set_access_control<S: Write>(
    _stream: &mut S,
    header: &[u8],
    _data: &[u8],
    _server: &Arc<Mutex<Server>>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    let mode = header[1];
    log::debug!("SetAccessControl: mode={}", mode);
    Ok(())
}

fn handle_set_close_down_mode<S: Write>(
    stream: &mut S,
    header: &[u8],
    _data: &[u8],
    server: &Arc<Mutex<Server>>,
    client_id: u32,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    // 0 = Destroy, 1 = RetainPermanent, 2 = RetainTemporary
    let mode = header[1];
    log::debug!("SetCloseDownMode: client={}, mode={}", client_id, mode);
    if mode > 2 {
        return send_x_error(
            stream,
            error_code::BAD_VALUE,
            request_sequence(header),
            mode as u32,
            112,
        );
    }
    server.lock().unwrap().set_close_down_mode(client_id, mode);
    Ok(())
}

fn handle_kill_client<S: Write>(
    stream: &mut S,
    header: &[u8],
    data: &[u8],
    server: &Arc<Mutex<Server>>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    if data.len() < 4 {
        return Ok(());
    }
    let resource = rd_u32(data, 0);
    log::debug!("KillClient: resource=0x{:x}", resource);
    if let Err(code) = server.lock().unwrap().kill_client(resource) {
        return send_x_error(stream, code, request_sequence(header), resource, 113);
    }
    Ok(())
}

fn handle_rotate_properties<S: Write>(
    stream: &mut S,
    header: &[u8],
    data: &[u8],
    server: &Arc<Mutex<Server>>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    // Format: window(4), n_props(2), delta(2), properties(4 * n)
    if data.len() < 8 {
        return Ok(());
    }
    let window = rd_u32(data, 0);
    let n_props = rd_u16(data, 4) as usize;
    let delta = rd_i16(data, 6);
    log::debug!(
        "RotateProperties: window=0x{:x}, n={}, delta={}",
        window,
        n_props,
        delta
    );
    if data.len() < 8 + 4 * n_props {
        return send_x_error(stream, 16, request_sequence(header), 0, 114); // BadLength
    }
    let atoms: Vec<crate::protocol::Atom> = (0..n_props)
        .map(|i| crate::protocol::Atom::new(rd_u32(data, 8 + 4 * i)))
        .collect();
    if let Err(code) = server.lock().unwrap().rotate_properties(
        crate::protocol::Window::new(window),
        &atoms,
        delta,
    ) {
        let bad = if code == error_code::BAD_WINDOW {
            window
        } else {
            0
        };
        return send_x_error(stream, code, request_sequence(header), bad, 114);
    }
    Ok(())
}

fn handle_force_screen_saver<S: Write>(
    _stream: &mut S,
    header: &[u8],
    _data: &[u8],
    _server: &Arc<Mutex<Server>>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    let mode = header[1];
    log::debug!("ForceScreenSaver: mode={}", mode);
    Ok(())
}

fn handle_set_modifier_mapping<S: Write>(
    stream: &mut S,
    header: &[u8],
    data: &[u8],
    server: &Arc<Mutex<Server>>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    let per = header[1];
    let sequence = request_sequence(header);
    log::debug!("SetModifierMapping: keycodes_per_modifier={}", per);
    if data.len() < 8 * per as usize {
        log::warn!("SetModifierMapping request too short");
        return Ok(());
    }
    let result = server.lock().unwrap().set_modifier_mapping(per, data);
    let status = match result {
        Ok(status) => status,
        Err(value) => {
            return send_x_error(stream, error_code::BAD_VALUE, sequence, value, 118);
        }
    };
    let mut reply = vec![0u8; 32];
    reply[0] = 1;
    reply[1] = status;
    reply[2..4].copy_from_slice(&sequence.to_le_bytes());
    stream.write_all(&reply)?;
    Ok(())
}

fn handle_get_modifier_mapping<S: Write>(
    stream: &mut S,
    header: &[u8],
    _data: &[u8],
    server: &Arc<Mutex<Server>>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    log::debug!("GetModifierMapping");
    let sequence = request_sequence(header);
    let (per, keycodes) = server.lock().unwrap().get_modifier_mapping();
    let mut reply = vec![0u8; 32];
    reply[0] = 1;
    reply[1] = per;
    reply[2..4].copy_from_slice(&sequence.to_le_bytes());
    reply[4..8].copy_from_slice(&(2 * per as u32).to_le_bytes());
    reply.extend_from_slice(&keycodes);
    reply.resize(32 + 8 * per as usize, 0);
    stream.write_all(&reply)?;
    Ok(())
}

#[cfg(test)]
mod gc_request_tests {
    use super::*;
    use crate::backend::gc_mask;
    use crate::protocol::{ArcMode, GCFunction, GContext, LineStyle, Rectangle};

    fn test_server() -> Arc<Mutex<Server>> {
        let backend = Box::new(crate::backend::null::NullBackend::new());
        Arc::new(Mutex::new(Server::new(backend).unwrap()))
    }

    fn words(w: &[u32]) -> Vec<u8> {
        w.iter().flat_map(|v| v.to_le_bytes()).collect()
    }

    #[test]
    fn create_change_copy_gc() {
        let server = test_server();
        server
            .lock()
            .unwrap()
            .create_pixmap(0x500, 8, 8, 1)
            .unwrap();
        let tile_backend = server.lock().unwrap().backend_pixmap(0x500);
        let mut out = Vec::new();

        // CreateGC: function=Xor, foreground, line-style=OnOffDash, tile, dashes=6
        let mask = gc_mask::FUNCTION
            | gc_mask::FOREGROUND
            | gc_mask::LINE_STYLE
            | gc_mask::TILE
            | gc_mask::DASHES;
        let mut req = words(&[0x100, 1, mask]);
        req.extend(words(&[6, 0xff0000, 1, 0x500, 6]));
        handle_create_gc(&mut out, &[55, 0, 0, 0], &req, &server).unwrap();
        {
            let s = server.lock().unwrap();
            let gc = s.get_gc(GContext::new(0x100)).unwrap();
            assert_eq!(gc.function, GCFunction::Xor);
            assert_eq!(gc.foreground, 0xff0000);
            assert_eq!(gc.line_style, LineStyle::OnOffDash);
            assert_eq!(gc.tile, tile_backend);
            assert!(gc.tile.is_some());
            assert_eq!(gc.dashes, vec![6, 6]);
        }

        // ChangeGC: plane-mask + arc-mode; an invalid fill-style is skipped
        let mask = gc_mask::PLANE_MASK | gc_mask::FILL_STYLE | gc_mask::ARC_MODE;
        let mut req = words(&[0x100, mask]);
        req.extend(words(&[0x0f, 9, 0]));
        handle_change_gc(&mut out, &[56, 0, 0, 0], &req, &server).unwrap();
        {
            let s = server.lock().unwrap();
            let gc = s.get_gc(GContext::new(0x100)).unwrap();
            assert_eq!(gc.plane_mask, 0x0f);
            assert_eq!(gc.arc_mode, ArcMode::Chord);
            assert_eq!(gc.function, GCFunction::Xor);
        }

        // CopyGC function + plane-mask into a fresh GC
        handle_create_gc(&mut out, &[55, 0, 0, 0], &words(&[0x101, 1, 0]), &server).unwrap();
        let req = words(&[0x100, 0x101, gc_mask::FUNCTION | gc_mask::PLANE_MASK]);
        handle_copy_gc(&mut out, &[57, 0, 0, 0], &req, &server).unwrap();
        let s = server.lock().unwrap();
        let gc = s.get_gc(GContext::new(0x101)).unwrap();
        assert_eq!(gc.function, GCFunction::Xor);
        assert_eq!(gc.plane_mask, 0x0f);
        assert_eq!(gc.foreground, 0);
        assert!(out.is_empty(), "GC requests send no reply");
    }

    #[test]
    fn set_dashes_and_clip_rectangles() {
        let server = test_server();
        let mut out = Vec::new();
        handle_create_gc(&mut out, &[55, 0, 0, 0], &words(&[0x200, 1, 0]), &server).unwrap();

        // SetDashes offset=3, dashes [2,5,1] (+1 pad byte)
        let mut req = 0x200u32.to_le_bytes().to_vec();
        req.extend(3u16.to_le_bytes());
        req.extend(3u16.to_le_bytes());
        req.extend([2, 5, 1, 0]);
        handle_set_dashes(&mut out, &[58, 0, 0, 0], &req, &server).unwrap();

        // SetClipRectangles ordering=YXBanded origin (4,-1), two rects
        let mut req = 0x200u32.to_le_bytes().to_vec();
        req.extend(4i16.to_le_bytes());
        req.extend((-1i16).to_le_bytes());
        for (x, y, w, h) in [(0i16, 0i16, 10u16, 5u16), (20, 1, 3, 3)] {
            req.extend(x.to_le_bytes());
            req.extend(y.to_le_bytes());
            req.extend(w.to_le_bytes());
            req.extend(h.to_le_bytes());
        }
        handle_set_clip_rectangles(&mut out, &[59, 3, 0, 0], &req, &server).unwrap();

        let s = server.lock().unwrap();
        let gc = s.get_gc(GContext::new(0x200)).unwrap();
        assert_eq!(gc.dash_offset, 3);
        assert_eq!(gc.dashes, vec![2, 5, 1]);
        assert_eq!((gc.clip_x_origin, gc.clip_y_origin), (4, -1));
        assert_eq!(gc.clip_ordering, 3);
        assert_eq!(
            gc.clip_rectangles,
            Some(vec![
                Rectangle {
                    x: 0,
                    y: 0,
                    width: 10,
                    height: 5
                },
                Rectangle {
                    x: 20,
                    y: 1,
                    width: 3,
                    height: 3
                }
            ])
        );
    }

    #[test]
    fn malformed_requests_are_ignored() {
        assert!(parse_set_dashes(&[0; 7]).is_none());
        // n=4 but only 2 dash bytes present
        let mut req = vec![0u8; 6];
        req.extend(4u16.to_le_bytes());
        req.extend([1, 2]);
        assert!(parse_set_dashes(&req).is_none());
        assert!(parse_set_clip_rectangles(&[0; 4]).is_none());
        let (_, _, _, rects) = parse_set_clip_rectangles(&[0; 8]).unwrap();
        assert!(rects.is_empty());
    }

    #[test]
    fn cursor_requests() {
        let server = test_server();
        let mut out = Vec::new();
        server
            .lock()
            .unwrap()
            .create_pixmap(0x600, 16, 16, 1)
            .unwrap();
        server
            .lock()
            .unwrap()
            .create_pixmap(0x601, 16, 16, 1)
            .unwrap();

        let mut req = words(&[0x700, 0x600, 0x601]);
        for c in [0xffffu16, 0, 0, 0, 0, 0xffff, 3, 4] {
            req.extend(c.to_le_bytes());
        }
        handle_create_cursor(&mut out, &[93, 0, 0, 0], &req, &server).unwrap();

        // Unknown source pixmap falls back to a standard cursor
        let mut req = words(&[0x701, 0xdead, 0]);
        req.extend([0u8; 16]);
        handle_create_cursor(&mut out, &[93, 0, 0, 0], &req, &server).unwrap();

        let mut req = words(&[0x700]);
        req.extend([0u8; 12]);
        handle_recolor_cursor(&mut out, &[96, 0, 0, 0], &req, &server).unwrap();

        let (fg, bg) = parse_cursor_colors(&[1, 0, 2, 0, 3, 0, 4, 0, 5, 0, 6, 0]);
        assert_eq!((fg.red, fg.green, fg.blue), (1, 2, 3));
        assert_eq!((bg.red, bg.green, bg.blue), (4, 5, 6));

        let mut req = words(&[0x702, 0x10, 0x10]);
        req.extend(68u16.to_le_bytes());
        req.extend(69u16.to_le_bytes());
        req.extend([0u8; 12]);
        handle_create_glyph_cursor(&mut out, &[94, 0, 0, 0], &req, &server).unwrap();

        handle_free_cursor(&mut out, &[95, 0, 0, 0], &words(&[0x700]), &server).unwrap();
        assert!(out.is_empty());
    }
}

/// End-to-end tests of core requests over a real socket pair, with two
/// clients talking to the same server (null backend).
#[cfg(all(test, unix))]
mod core_request_tests {
    use super::*;
    use std::io::Read;

    pub(super) struct TestClient {
        stream: UnixStream,
        pub(super) resource_base: u32,
        pub(super) root: u32,
        /// Sequence number of the last request sent
        seq: u16,
    }

    impl TestClient {
        pub(super) fn connect(server: &Arc<Mutex<Server>>) -> TestClient {
            let (mut ours, theirs) = UnixStream::pair().unwrap();
            let server = Arc::clone(server);
            thread::spawn(move || {
                let _ = handle_client(theirs, server);
            });
            ours.write_all(&[b'l', 0, 11, 0, 0, 0, 0, 0, 0, 0, 0, 0])
                .unwrap();
            let mut head = [0u8; 8];
            ours.read_exact(&mut head).unwrap();
            assert_eq!(head[0], 1, "setup failed");
            let extra = u16::from_le_bytes([head[6], head[7]]) as usize * 4;
            let mut body = vec![0u8; extra];
            ours.read_exact(&mut body).unwrap();
            let resource_base = rd_u32(&body, 4);
            let vendor_len = rd_u16(&body, 16) as usize;
            let formats = body[21] as usize;
            let screen = 32 + vendor_len.div_ceil(4) * 4 + formats * 8;
            let root = rd_u32(&body, screen);
            ours.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            TestClient {
                stream: ours,
                resource_base,
                root,
                seq: 0,
            }
        }

        pub(super) fn request(&mut self, opcode: u8, detail: u8, body: &[u8]) {
            self.seq = self.seq.wrapping_add(1);
            let mut req = vec![opcode, detail, 0, 0];
            req.extend_from_slice(body);
            while req.len() % 4 != 0 {
                req.push(0);
            }
            let len = (req.len() / 4) as u16;
            req[2..4].copy_from_slice(&len.to_le_bytes());
            self.stream.write_all(&req).unwrap();
        }

        /// Read the next 32-byte packet (event, error or reply header)
        pub(super) fn next(&mut self) -> [u8; 32] {
            let mut buf = [0u8; 32];
            self.stream.read_exact(&mut buf).unwrap();
            if buf[0] == 1 {
                // Skip any reply payload
                let extra = rd_u32(&buf, 4) as usize * 4;
                let mut rest = vec![0u8; extra];
                self.stream.read_exact(&mut rest).unwrap();
            }
            buf
        }

        pub(super) fn create_window(&mut self, id: u32, event_mask: u32) {
            let mut body = Vec::new();
            body.extend_from_slice(&id.to_le_bytes());
            body.extend_from_slice(&self.root.to_le_bytes());
            body.extend_from_slice(&[0, 0, 0, 0]); // x, y
            body.extend_from_slice(&100u16.to_le_bytes());
            body.extend_from_slice(&100u16.to_le_bytes());
            body.extend_from_slice(&0u16.to_le_bytes()); // border
            body.extend_from_slice(&1u16.to_le_bytes()); // InputOutput
            body.extend_from_slice(&0u32.to_le_bytes()); // visual
            body.extend_from_slice(&0x800u32.to_le_bytes()); // event-mask
            body.extend_from_slice(&event_mask.to_le_bytes());
            self.request(1, 0, &body);
        }

        /// Round trip (GetInputFocus) so earlier requests are processed
        pub(super) fn sync(&mut self) -> Vec<[u8; 32]> {
            self.request(43, 0, &[]);
            let mut events = Vec::new();
            loop {
                let packet = self.next();
                if packet[0] == 1 {
                    return events;
                }
                events.push(packet);
            }
        }
    }

    pub(super) fn test_server() -> Arc<Mutex<Server>> {
        let backend = Box::new(crate::backend::null::NullBackend::new());
        Arc::new(Mutex::new(Server::new(backend).unwrap()))
    }

    /// Unknown opcodes get BadRequest and truncated core requests get
    /// BadLength (instead of being dropped or crashing the handler)
    #[test]
    fn malformed_core_requests_get_errors() {
        let server = test_server();
        let mut c = TestClient::connect(&server);
        for opcode in 0..=128u8 {
            let expected = match crate::protocol::limits::core_request_min_len(opcode) {
                None => error_code::BAD_REQUEST,
                Some(0) => continue,
                Some(_) => error_code::BAD_LENGTH,
            };
            c.request(opcode, 0, &[]);
            let errors = c.sync();
            assert_eq!(errors.len(), 1, "opcode {opcode}");
            let e = errors[0];
            assert_eq!(
                (e[0], e[1], e[10]),
                (0, expected, opcode),
                "opcode {opcode}"
            );
        }
        // A request one word short of its fixed part
        c.request(1, 0, &[0; 24]);
        assert_eq!(c.sync()[0][1], error_code::BAD_LENGTH);
        // The connection is still usable
        c.create_window(c.resource_base | 1, 0);
        assert!(c.sync().is_empty());
    }

    /// QueryTree of a missing window is BadWindow; QueryPointer does not
    /// report another client's window as child under window isolation
    #[test]
    fn query_tree_and_query_pointer_errors_and_isolation() {
        let server = test_server();
        server
            .lock()
            .unwrap()
            .set_security_policy(crate::security::SecurityPolicy::default());
        let mut a = TestClient::connect(&server);
        let mut b = TestClient::connect(&server);
        b.request(15, 0, &0x0u32.to_le_bytes());
        let e = b.sync();
        assert_eq!((e[0][0], e[0][1], e[0][10]), (0, 3, 15));

        let wa = a.resource_base | 1;
        a.create_window(wa, 0);
        a.request(8, 0, &wa.to_le_bytes());
        // WarpPointer to (50, 50) on the root
        let mut warp = vec![0u8; 4];
        warp.extend_from_slice(&a.root.to_le_bytes());
        warp.extend_from_slice(&[0; 8]);
        warp.extend_from_slice(&50i16.to_le_bytes());
        warp.extend_from_slice(&50i16.to_le_bytes());
        a.request(41, 0, &warp);
        a.sync();
        let query = |c: &mut TestClient| {
            let root = c.root;
            c.request(38, 0, &root.to_le_bytes());
            loop {
                let p = c.next();
                if p[0] == 1 {
                    return rd_u32(&p, 12);
                }
            }
        };
        assert_eq!(query(&mut a), wa);
        assert_eq!(query(&mut b), 0);
    }

    /// Named colors come from the full color database; unknown names are
    /// BadName (Xlib then falls back), not black
    #[test]
    fn named_colors() {
        let server = test_server();
        let mut c = TestClient::connect(&server);
        let named = |c: &mut TestClient, opcode: u8, name: &str| {
            let mut body = 0x20u32.to_le_bytes().to_vec();
            body.extend_from_slice(&(name.len() as u16).to_le_bytes());
            body.extend_from_slice(&[0, 0]);
            body.extend_from_slice(name.as_bytes());
            c.request(opcode, 0, &body);
            c.next()
        };
        for opcode in [85u8, 92] {
            let r = named(&mut c, opcode, "Light Slate Gray");
            assert_eq!(r[0], 1, "opcode {opcode}");
            let red_at = if opcode == 85 { 12 } else { 8 };
            assert_eq!(rd_u16(&r, red_at), 119 * 257);
            let e = named(&mut c, opcode, "no-such-color");
            assert_eq!((e[0], e[1], e[10]), (0, error_code::BAD_NAME, opcode));
        }
        let r = named(&mut c, 85, "gray90");
        assert_eq!(rd_u32(&r, 8), 0xe5e5e5);
    }

    #[test]
    fn clients_get_distinct_resource_ranges() {
        let server = test_server();
        let a = TestClient::connect(&server);
        let b = TestClient::connect(&server);
        assert_ne!(a.resource_base, b.resource_base);
        assert_eq!(a.root, b.root);
        assert_eq!(a.root, super::super::dispatch::ROOT_WINDOW_ID);
    }

    #[test]
    fn selection_transfer_between_clients() {
        let server = test_server();
        let mut a = TestClient::connect(&server);
        let mut b = TestClient::connect(&server);
        let wa = a.resource_base | 1;
        let wb = b.resource_base | 1;
        a.create_window(wa, 0);
        b.create_window(wb, 0);
        a.sync();
        b.sync();

        // A owns PRIMARY
        let mut body = Vec::new();
        body.extend_from_slice(&wa.to_le_bytes());
        body.extend_from_slice(&1u32.to_le_bytes());
        body.extend_from_slice(&0u32.to_le_bytes());
        a.request(22, 0, &body);
        a.sync();

        // B asks for it
        let mut body = Vec::new();
        body.extend_from_slice(&wb.to_le_bytes());
        body.extend_from_slice(&1u32.to_le_bytes()); // PRIMARY
        body.extend_from_slice(&31u32.to_le_bytes()); // STRING
        body.extend_from_slice(&39u32.to_le_bytes()); // property
        body.extend_from_slice(&0u32.to_le_bytes());
        b.request(24, 0, &body);
        b.sync();

        // A receives SelectionRequest
        let events = a.sync();
        let request = events
            .iter()
            .find(|e| e[0] == 30)
            .expect("SelectionRequest");
        assert_eq!(rd_u32(request, 8), wa);
        assert_eq!(rd_u32(request, 12), wb);

        // A answers with SendEvent(SelectionNotify) to B's window
        let mut notify = [0u8; 32];
        notify[0] = 31;
        notify[8..12].copy_from_slice(&wb.to_le_bytes());
        notify[12..16].copy_from_slice(&1u32.to_le_bytes());
        notify[16..20].copy_from_slice(&31u32.to_le_bytes());
        notify[20..24].copy_from_slice(&39u32.to_le_bytes());
        let mut body = Vec::new();
        body.extend_from_slice(&wb.to_le_bytes());
        body.extend_from_slice(&0u32.to_le_bytes());
        body.extend_from_slice(&notify);
        a.request(25, 0, &body);
        a.sync();

        let events = b.sync();
        let got = events
            .iter()
            .find(|e| e[0] == 31 | 0x80)
            .expect("synthetic SelectionNotify");
        assert_eq!(rd_u32(got, 8), wb);
        assert_eq!(rd_u32(got, 20), 39);

        // B takes ownership: A gets SelectionClear
        let mut body = Vec::new();
        body.extend_from_slice(&wb.to_le_bytes());
        body.extend_from_slice(&1u32.to_le_bytes());
        body.extend_from_slice(&0u32.to_le_bytes());
        b.request(22, 0, &body);
        b.sync();
        let events = a.sync();
        assert!(events.iter().any(|e| e[0] == 29 && rd_u32(e, 8) == wa));
    }

    /// SYNC Await blocks the client's request stream until another client
    /// sets the counter
    #[test]
    fn sync_await_blocks_until_set_counter() {
        let server = test_server();
        let mut a = TestClient::connect(&server);
        let mut b = TestClient::connect(&server);
        let sync = server.lock().unwrap().query_extension("SYNC").unwrap();
        let counter = a.resource_base | 7;
        let value = |v: u32| [counter.to_le_bytes(), 0u32.to_le_bytes(), v.to_le_bytes()].concat();
        a.request(sync.major_opcode, 2, &value(0)); // CreateCounter
        a.sync();
        // B awaits counter >= 1, then asks for a reply
        let mut cond = Vec::new();
        for w in [counter, 0, 0, 1, 2, 0, 0] {
            cond.extend_from_slice(&w.to_le_bytes());
        }
        b.request(sync.major_opcode, 7, &cond);
        b.request(43, 0, &[]);
        b.stream
            .set_read_timeout(Some(Duration::from_millis(200)))
            .unwrap();
        let mut probe = [0u8; 1];
        assert!(b.stream.read(&mut probe).is_err(), "B was not blocked");
        b.stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        a.request(sync.major_opcode, 3, &value(1)); // SetCounter
        a.sync();
        let notify = b.next();
        assert_eq!(notify[0], sync.first_event);
        assert_eq!(rd_u32(&notify, 4), counter);
        assert_eq!(b.next()[0], 1); // the GetInputFocus reply
    }

    #[test]
    fn property_notify_and_map_events_reach_other_clients() {
        let server = test_server();
        let mut a = TestClient::connect(&server);
        let mut b = TestClient::connect(&server);
        // B watches the root for substructure changes and properties
        let mut body = Vec::new();
        body.extend_from_slice(&b.root.to_le_bytes());
        body.extend_from_slice(&0x800u32.to_le_bytes());
        body.extend_from_slice(&(0x80000u32 | 0x400000).to_le_bytes());
        b.request(2, 0, &body);
        b.sync();

        let wa = a.resource_base | 1;
        a.create_window(wa, 0x8000); // Exposure
        a.request(8, 0, &wa.to_le_bytes()); // MapWindow
        let events = a.sync();
        assert!(events.iter().any(|e| e[0] == 12 && rd_u32(e, 4) == wa));

        // ChangeProperty on root
        let mut body = Vec::new();
        body.extend_from_slice(&b.root.to_le_bytes());
        body.extend_from_slice(&23u32.to_le_bytes()); // RESOURCE_MANAGER
        body.extend_from_slice(&31u32.to_le_bytes()); // STRING
        body.extend_from_slice(&[8, 0, 0, 0]);
        body.extend_from_slice(&2u32.to_le_bytes());
        body.extend_from_slice(b"hi");
        a.request(18, 0, &body);
        a.sync();

        let events = b.sync();
        let codes: Vec<u8> = events.iter().map(|e| e[0]).collect();
        assert!(codes.contains(&16), "CreateNotify missing: {:?}", codes);
        assert!(codes.contains(&19), "MapNotify missing: {:?}", codes);
        assert!(codes.contains(&28), "PropertyNotify missing: {:?}", codes);
    }

    #[test]
    fn grab_keyboard_gets_a_reply_and_errors_are_reported() {
        let server = test_server();
        server
            .lock()
            .unwrap()
            .set_security_policy(crate::security::SecurityPolicy::permissive());
        let mut a = TestClient::connect(&server);
        let wa = a.resource_base | 1;
        a.create_window(wa, 0);
        a.request(8, 0, &wa.to_le_bytes());
        a.sync();
        // GrabKeyboard (opcode 31) must produce a reply
        let mut body = Vec::new();
        body.extend_from_slice(&wa.to_le_bytes());
        body.extend_from_slice(&0u32.to_le_bytes());
        body.extend_from_slice(&[1, 1, 0, 0]);
        a.request(31, 0, &body);
        let reply = a.next();
        assert_eq!((reply[0], reply[1]), (1, 0));

        // MapWindow on a missing window: BadWindow
        a.request(8, 0, &0x0123_4567u32.to_le_bytes());
        let error = a.next();
        assert_eq!((error[0], error[1]), (0, 3));
        assert_eq!(rd_u32(&error, 4), 0x0123_4567);
        assert_eq!(error[10], 8);
    }

    /// Little-endian words, followed by `tail` bytes
    pub(super) fn words(w: &[u32], tail: &[u8]) -> Vec<u8> {
        let mut v: Vec<u8> = w.iter().flat_map(|x| x.to_le_bytes()).collect();
        v.extend_from_slice(tail);
        v
    }

    impl TestClient {
        /// Send a request followed by GetInputFocus; return the errors
        /// produced by the request and whether it sent a reply
        pub(super) fn try_request(
            &mut self,
            opcode: u8,
            detail: u8,
            body: &[u8],
        ) -> (Vec<[u8; 32]>, bool) {
            self.request(opcode, detail, body);
            let seq = self.seq;
            self.request(43, 0, &[]);
            let fence = self.seq;
            let (mut errors, mut replied) = (Vec::new(), false);
            loop {
                let p = self.next();
                let pseq = rd_u16(&p, 2);
                match p[0] {
                    0 if pseq == seq => errors.push(p),
                    1 if pseq == fence => return (errors, replied),
                    1 if pseq == seq => replied = true,
                    _ => {}
                }
            }
        }
    }

    /// (name, opcode, detail, body, expected error code, expected bad value)
    type ErrorCase = (&'static str, u8, u8, Vec<u8>, u8, u32);

    fn sync_client_id(c: &TestClient) -> u32 {
        (c.resource_base >> 21) - 15
    }

    /// Every resource-taking core request, sent with an unknown or illegal
    /// id, gets the right error code, bad value and opcodes back
    #[test]
    fn bogus_resource_ids_get_the_right_errors() {
        let server = test_server();
        server
            .lock()
            .unwrap()
            .set_security_policy(crate::security::SecurityPolicy::permissive());
        let root_visual = server.lock().unwrap().get_screen_info().root_visual.get();
        let mut a = TestClient::connect(&server);
        let base = a.resource_base;
        let root = a.root;
        let (win, pix, bitmap, gc) = (base | 1, base | 2, base | 3, base | 4);
        // A valid window, depth-24 pixmap, bitmap and GC
        a.create_window(win, 0);
        a.request(53, 24, &words(&[pix, win, 16 | 16 << 16], &[]));
        a.request(53, 1, &words(&[bitmap, win, 8 | 8 << 16], &[]));
        a.request(55, 0, &words(&[gc, win, 0], &[]));
        let events = a.sync();
        assert!(
            events.iter().all(|e| e[0] != 0),
            "setup failed: {:?}",
            events
        );

        const BOGUS: u32 = 0x0BAD_0001; // outside the client's range, unused
        const ATOM: u32 = 0x7FFF_FF00; // not an atom
        let fresh = base | 0x100; // legal unused id
        let b = BOGUS;
        let window = |id: u32, mask: u32, values: &[u32]| {
            let mut w = vec![id, root, 0, 100 | 100 << 16, 1 << 16, 0, mask];
            w.extend_from_slice(values);
            words(&w, &[])
        };
        let event = {
            let mut e = [0u8; 32];
            e[0] = 33;
            e
        };
        use super::validate::*;
        use error_code::{BAD_VALUE, BAD_WINDOW};
        #[rustfmt::skip]
        let cases: Vec<ErrorCase> = vec![
            ("CreateWindow wid out of range", 1, 0, window(b, 0, &[]), BAD_ID_CHOICE, b),
            ("CreateWindow wid in use", 1, 0, window(pix, 0, &[]), BAD_ID_CHOICE, pix),
            ("CreateWindow parent", 1, 0, words(&[fresh, b, 0, 100 | 100 << 16, 1 << 16, 0, 0], &[]), BAD_WINDOW, b),
            ("CreateWindow cursor", 1, 0, window(fresh, 0x4000, &[b]), BAD_CURSOR, b),
            ("CreateWindow colormap", 1, 0, window(fresh, 0x2000, &[b]), BAD_COLOR, b),
            ("ChangeWindowAttributes window", 2, 0, words(&[b, 0], &[]), BAD_WINDOW, b),
            ("ChangeWindowAttributes cursor", 2, 0, words(&[win, 0x4000, b], &[]), BAD_CURSOR, b),
            ("GetWindowAttributes", 3, 0, words(&[b], &[]), BAD_WINDOW, b),
            ("DestroyWindow", 4, 0, words(&[b], &[]), BAD_WINDOW, b),
            ("DestroySubwindows", 5, 0, words(&[b], &[]), BAD_WINDOW, b),
            ("ChangeSaveSet", 6, 0, words(&[b], &[]), BAD_WINDOW, b),
            ("ReparentWindow window", 7, 0, words(&[b, root, 0], &[]), BAD_WINDOW, b),
            ("ReparentWindow parent", 7, 0, words(&[win, b, 0], &[]), BAD_WINDOW, b),
            ("MapWindow", 8, 0, words(&[b], &[]), BAD_WINDOW, b),
            ("MapSubwindows", 9, 0, words(&[b], &[]), BAD_WINDOW, b),
            ("UnmapWindow", 10, 0, words(&[b], &[]), BAD_WINDOW, b),
            ("UnmapSubwindows", 11, 0, words(&[b], &[]), BAD_WINDOW, b),
            ("ConfigureWindow window", 12, 0, words(&[b, 0], &[]), BAD_WINDOW, b),
            ("ConfigureWindow sibling", 12, 0, words(&[win, 0x60, b, 0], &[]), BAD_WINDOW, b),
            ("CirculateWindow", 13, 0, words(&[b], &[]), BAD_WINDOW, b),
            ("GetGeometry", 14, 0, words(&[b], &[]), BAD_DRAWABLE, b),
            ("QueryTree", 15, 0, words(&[b], &[]), BAD_WINDOW, b),
            ("GetAtomName", 17, 0, words(&[ATOM], &[]), BAD_ATOM, ATOM),
            ("ChangeProperty window", 18, 0, words(&[b, 1, 31, 8, 0], &[]), BAD_WINDOW, b),
            ("ChangeProperty property", 18, 0, words(&[win, ATOM, 31, 8, 0], &[]), BAD_ATOM, ATOM),
            ("ChangeProperty type", 18, 0, words(&[win, 1, ATOM, 8, 0], &[]), BAD_ATOM, ATOM),
            ("DeleteProperty window", 19, 0, words(&[b, 1], &[]), BAD_WINDOW, b),
            ("DeleteProperty property", 19, 0, words(&[win, ATOM], &[]), BAD_ATOM, ATOM),
            ("GetProperty window", 20, 0, words(&[b, 1, 0, 0, 1], &[]), BAD_WINDOW, b),
            ("GetProperty property", 20, 0, words(&[win, ATOM, 0, 0, 1], &[]), BAD_ATOM, ATOM),
            ("GetProperty type", 20, 0, words(&[win, 1, ATOM, 0, 1], &[]), BAD_ATOM, ATOM),
            ("ListProperties", 21, 0, words(&[b], &[]), BAD_WINDOW, b),
            ("SetSelectionOwner owner", 22, 0, words(&[b, 1, 0], &[]), BAD_WINDOW, b),
            ("SetSelectionOwner selection", 22, 0, words(&[win, ATOM, 0], &[]), BAD_ATOM, ATOM),
            ("GetSelectionOwner", 23, 0, words(&[ATOM], &[]), BAD_ATOM, ATOM),
            ("ConvertSelection requestor", 24, 0, words(&[b, 1, 31, 0, 0], &[]), BAD_WINDOW, b),
            ("ConvertSelection selection", 24, 0, words(&[win, ATOM, 31, 0, 0], &[]), BAD_ATOM, ATOM),
            ("ConvertSelection target", 24, 0, words(&[win, 1, ATOM, 0, 0], &[]), BAD_ATOM, ATOM),
            ("SendEvent", 25, 0, words(&[b, 0], &event), BAD_WINDOW, b),
            ("GrabPointer window", 26, 0, words(&[b, 1 << 16 | 1 << 24, 0, 0, 0], &[]), BAD_WINDOW, b),
            ("GrabPointer confine-to", 26, 0, words(&[win, 1 << 16 | 1 << 24, b, 0, 0], &[]), BAD_WINDOW, b),
            ("GrabPointer cursor", 26, 0, words(&[win, 1 << 16 | 1 << 24, 0, b, 0], &[]), BAD_CURSOR, b),
            ("GrabButton window", 28, 0, words(&[b, 1 << 16 | 1 << 24, 0, 0, 1], &[]), BAD_WINDOW, b),
            ("GrabButton cursor", 28, 0, words(&[win, 1 << 16 | 1 << 24, 0, b, 1], &[]), BAD_CURSOR, b),
            ("UngrabButton", 29, 1, words(&[b, 0], &[]), BAD_WINDOW, b),
            ("ChangeActivePointerGrab", 30, 0, words(&[b, 0, 0], &[]), BAD_CURSOR, b),
            ("GrabKeyboard", 31, 0, words(&[b, 0, 1 | 1 << 8], &[]), BAD_WINDOW, b),
            ("GrabKey", 33, 0, words(&[b, 1 << 24, 1], &[]), BAD_WINDOW, b),
            ("UngrabKey", 34, 0, words(&[b, 0], &[]), BAD_WINDOW, b),
            ("QueryPointer", 38, 0, words(&[b], &[]), BAD_WINDOW, b),
            ("GetMotionEvents", 39, 0, words(&[b, 0, 0], &[]), BAD_WINDOW, b),
            ("TranslateCoordinates src", 40, 0, words(&[b, root, 0], &[]), BAD_WINDOW, b),
            ("TranslateCoordinates dst", 40, 0, words(&[root, b, 0], &[]), BAD_WINDOW, b),
            ("WarpPointer src", 41, 0, words(&[b, 0, 0, 0, 0], &[]), BAD_WINDOW, b),
            ("WarpPointer dst", 41, 0, words(&[0, b, 0, 0, 0], &[]), BAD_WINDOW, b),
            ("SetInputFocus", 42, 0, words(&[b, 0], &[]), BAD_WINDOW, b),
            ("OpenFont fid", 45, 0, words(&[b, 5], b"fixed"), BAD_ID_CHOICE, b),
            ("CloseFont", 46, 0, words(&[b], &[]), BAD_FONT, b),
            ("QueryFont", 47, 0, words(&[b], &[]), BAD_FONT, b),
            ("QueryTextExtents", 48, 0, words(&[b], &[]), BAD_FONT, b),
            ("CreatePixmap pid out of range", 53, 24, words(&[b, win, 1 | 1 << 16], &[]), BAD_ID_CHOICE, b),
            ("CreatePixmap pid in use", 53, 24, words(&[gc, win, 1 | 1 << 16], &[]), BAD_ID_CHOICE, gc),
            ("CreatePixmap drawable", 53, 24, words(&[fresh, b, 1 | 1 << 16], &[]), BAD_DRAWABLE, b),
            ("FreePixmap", 54, 0, words(&[b], &[]), BAD_PIXMAP, b),
            ("CreateGC cid", 55, 0, words(&[b, win, 0], &[]), BAD_ID_CHOICE, b),
            ("CreateGC drawable", 55, 0, words(&[fresh, b, 0], &[]), BAD_DRAWABLE, b),
            ("CreateGC tile", 55, 0, words(&[fresh, win, 1 << 10, b], &[]), BAD_PIXMAP, b),
            ("CreateGC font", 55, 0, words(&[fresh, win, 1 << 14, b], &[]), BAD_FONT, b),
            ("ChangeGC gc", 56, 0, words(&[b, 0], &[]), BAD_GC, b),
            ("ChangeGC clip-mask", 56, 0, words(&[gc, 1 << 19, b], &[]), BAD_PIXMAP, b),
            ("CopyGC src", 57, 0, words(&[b, gc, 0], &[]), BAD_GC, b),
            ("CopyGC dst", 57, 0, words(&[gc, b, 0], &[]), BAD_GC, b),
            ("SetDashes", 58, 0, words(&[b, 1 << 16], &[4]), BAD_GC, b),
            ("SetClipRectangles", 59, 0, words(&[b, 0], &[]), BAD_GC, b),
            ("FreeGC", 60, 0, words(&[b], &[]), BAD_GC, b),
            ("ClearArea", 61, 0, words(&[b, 0, 0], &[]), BAD_WINDOW, b),
            ("CopyArea src", 62, 0, words(&[b, win, gc, 0, 0, 1 | 1 << 16], &[]), BAD_DRAWABLE, b),
            ("CopyArea dst", 62, 0, words(&[win, b, gc, 0, 0, 1 | 1 << 16], &[]), BAD_DRAWABLE, b),
            ("CopyArea gc", 62, 0, words(&[win, pix, b, 0, 0, 1 | 1 << 16], &[]), BAD_GC, b),
            ("CopyPlane src", 63, 0, words(&[b, win, gc, 0, 0, 1 | 1 << 16, 1], &[]), BAD_DRAWABLE, b),
            ("CopyPlane gc", 63, 0, words(&[win, pix, b, 0, 0, 1 | 1 << 16, 1], &[]), BAD_GC, b),
            ("PutImage drawable", 72, 2, words(&[b, gc, 1 | 1 << 16, 0, 24 << 8, 0], &[]), BAD_DRAWABLE, b),
            ("PutImage gc", 72, 2, words(&[pix, b, 1 | 1 << 16, 0, 24 << 8, 0], &[]), BAD_GC, b),
            ("GetImage", 73, 2, words(&[b, 0, 1 | 1 << 16, !0], &[]), BAD_DRAWABLE, b),
            ("CreateColormap mid", 78, 0, words(&[b, win, root_visual], &[]), BAD_ID_CHOICE, b),
            ("CreateColormap window", 78, 0, words(&[fresh, b, root_visual], &[]), BAD_WINDOW, b),
            ("FreeColormap", 79, 0, words(&[b], &[]), BAD_COLOR, b),
            ("CopyColormapAndFree mid", 80, 0, words(&[b, 0x20], &[]), BAD_ID_CHOICE, b),
            ("CopyColormapAndFree src", 80, 0, words(&[fresh, b], &[]), BAD_COLOR, b),
            ("InstallColormap", 81, 0, words(&[b], &[]), BAD_COLOR, b),
            ("UninstallColormap", 82, 0, words(&[b], &[]), BAD_COLOR, b),
            ("ListInstalledColormaps", 83, 0, words(&[b], &[]), BAD_WINDOW, b),
            ("AllocColor", 84, 0, words(&[b, 0, 0], &[]), BAD_COLOR, b),
            ("AllocNamedColor", 85, 0, words(&[b, 3], b"red"), BAD_COLOR, b),
            ("AllocColorCells", 86, 0, words(&[b, 1], &[]), BAD_COLOR, b),
            ("AllocColorPlanes", 87, 0, words(&[b, 1, 0], &[]), BAD_COLOR, b),
            ("FreeColors", 88, 0, words(&[b, 0], &[]), BAD_COLOR, b),
            ("StoreColors", 89, 0, words(&[b], &[]), BAD_COLOR, b),
            ("StoreNamedColor", 90, 7, words(&[b, 0, 3], b"red"), BAD_COLOR, b),
            ("QueryColors", 91, 0, words(&[b], &[]), BAD_COLOR, b),
            ("LookupColor", 92, 0, words(&[b, 3], b"red"), BAD_COLOR, b),
            ("CreateCursor cid", 93, 0, words(&[b, bitmap, 0, 0, 0, 0, 0], &[]), BAD_ID_CHOICE, b),
            ("CreateCursor source", 93, 0, words(&[fresh, b, 0, 0, 0, 0, 0], &[]), BAD_PIXMAP, b),
            ("CreateCursor mask", 93, 0, words(&[fresh, bitmap, b, 0, 0, 0, 0], &[]), BAD_PIXMAP, b),
            ("CreateGlyphCursor cid", 94, 0, words(&[b, b, 0, 0, 0, 0, 0], &[]), BAD_ID_CHOICE, b),
            ("CreateGlyphCursor font", 94, 0, words(&[fresh, b, 0, 0, 0, 0, 0], &[]), BAD_FONT, b),
            ("FreeCursor", 95, 0, words(&[b], &[]), BAD_CURSOR, b),
            ("RecolorCursor", 96, 0, words(&[b, 0, 0, 0], &[]), BAD_CURSOR, b),
            ("QueryBestSize", 97, 0, words(&[b, 1 | 1 << 16], &[]), BAD_DRAWABLE, b),
            ("KillClient", 113, 0, words(&[b], &[]), BAD_VALUE, b),
            ("RotateProperties window", 114, 0, words(&[b, 1 | 1 << 16, 1], &[]), BAD_WINDOW, b),
            ("RotateProperties atom", 114, 0, words(&[win, 1 | 1 << 16, ATOM], &[]), BAD_ATOM, ATOM),
        ];
        let mut cases = cases;
        // Graphics requests: drawable, then GC
        for (name, op) in [
            ("PolyPoint", 64u8),
            ("PolyLine", 65),
            ("PolySegment", 66),
            ("PolyRectangle", 67),
            ("PolyArc", 68),
            ("FillPoly", 69),
            ("PolyFillRectangle", 70),
            ("PolyFillArc", 71),
            ("PolyText8", 74),
            ("PolyText16", 75),
            ("ImageText8", 76),
            ("ImageText16", 77),
        ] {
            cases.push((name, op, 0, words(&[b, gc, 0], &[]), BAD_DRAWABLE, b));
            cases.push((name, op, 0, words(&[win, b, 0], &[]), BAD_GC, b));
        }

        let mut failures = Vec::new();
        for (name, opcode, detail, body, code, value) in &cases {
            let (errors, replied) = a.try_request(*opcode, *detail, body);
            let got: Vec<(u8, u32, u16, u8)> = errors
                .iter()
                .map(|e| (e[1], rd_u32(e, 4), rd_u16(e, 8), e[10]))
                .collect();
            if got != [(*code, *value, 0, *opcode)] || replied {
                failures.push(format!(
                    "{name} (opcode {opcode}): expected error {code} value 0x{value:x}, \
                     got {got:x?} (reply: {replied})"
                ));
            }
        }
        assert!(failures.is_empty(), "\n{}", failures.join("\n"));
        // The valid resources are still usable
        assert!(a.try_request(14, 0, &words(&[pix], &[])).1);
    }

    /// Argument checks beyond resource lookups: depths, enumerations,
    /// InputOnly windows, colormap lifetime, freed ids
    #[test]
    fn core_requests_check_their_arguments() {
        let server = test_server();
        let root_visual = server.lock().unwrap().get_screen_info().root_visual.get();
        let mut a = TestClient::connect(&server);
        let base = a.resource_base;
        let root = a.root;
        let (win, pix, bitmap, gc, input_only) = (base | 1, base | 2, base | 3, base | 4, base | 5);
        a.create_window(win, 0);
        a.request(53, 24, &words(&[pix, win, 16 | 16 << 16], &[]));
        a.request(53, 1, &words(&[bitmap, win, 8 | 8 << 16], &[]));
        a.request(55, 0, &words(&[gc, win, 0], &[]));
        // InputOnly window (class 2, no border)
        a.request(
            1,
            0,
            &words(&[input_only, root, 0, 10 | 10 << 16, 2 << 16, 0, 0], &[]),
        );
        assert!(a.sync().iter().all(|e| e[0] != 0));

        let err = |a: &mut TestClient, op: u8, detail: u8, body: Vec<u8>| {
            let (errors, _) = a.try_request(op, detail, &body);
            errors.first().map(|e| (e[1], rd_u32(e, 4)))
        };
        use super::validate::BAD_COLOR;
        use error_code::{BAD_MATCH, BAD_VALUE};

        // GetGeometry reports pixmap depths and InputOnly depth 0
        for (id, depth) in [(pix, 24), (bitmap, 1), (input_only, 0)] {
            a.request(14, 0, &words(&[id], &[]));
            let reply = a.next();
            assert_eq!((reply[0], reply[1]), (1, depth), "GetGeometry 0x{id:x}");
        }
        // Enumerations and sizes
        assert_eq!(
            err(&mut a, 55, 0, words(&[base | 9, win, 1, 16], &[])),
            Some((BAD_VALUE, 16))
        );
        assert_eq!(
            err(&mut a, 53, 24, words(&[base | 9, win, 0], &[])),
            Some((BAD_VALUE, 0))
        );
        assert_eq!(
            err(&mut a, 53, 7, words(&[base | 9, win, 1 | 1 << 16], &[])),
            Some((BAD_VALUE, 7))
        );
        assert_eq!(err(&mut a, 13, 2, words(&[win], &[])), Some((BAD_VALUE, 2)));
        // InputOnly windows cannot be drawn to or cleared
        assert_eq!(
            err(&mut a, 61, 0, words(&[input_only, 0, 0], &[])),
            Some((BAD_MATCH, 0))
        );
        assert_eq!(
            err(&mut a, 70, 0, words(&[input_only, gc], &[])),
            Some((BAD_MATCH, 0))
        );
        // CopyArea between different depths
        assert_eq!(
            err(
                &mut a,
                62,
                0,
                words(&[pix, bitmap, gc, 0, 0, 1 | 1 << 16], &[])
            ),
            Some((BAD_MATCH, 0))
        );
        // CreateCursor needs a depth-1 source
        assert_eq!(
            err(&mut a, 93, 0, words(&[base | 9, pix, 0, 0, 0, 0, 0], &[])),
            Some((BAD_MATCH, 0))
        );
        // GetImage outside the pixmap
        assert_eq!(
            err(&mut a, 73, 2, words(&[pix, 0, 17 | 1 << 16, !0], &[])),
            Some((BAD_MATCH, 0))
        );
        // Colormaps exist from CreateColormap until FreeColormap
        let cmap = base | 0x20;
        assert_eq!(
            err(&mut a, 78, 0, words(&[cmap, win, root_visual], &[])),
            None
        );
        assert_eq!(err(&mut a, 84, 0, words(&[cmap, 0, 0], &[])), None);
        assert_eq!(err(&mut a, 79, 0, words(&[cmap], &[])), None);
        assert_eq!(
            err(&mut a, 79, 0, words(&[cmap], &[])),
            Some((BAD_COLOR, cmap))
        );
        // A freed id can be reused
        assert_eq!(err(&mut a, 54, 0, words(&[pix], &[])), None);
        assert_eq!(
            err(&mut a, 53, 24, words(&[pix, win, 1 | 1 << 16], &[])),
            None
        );
        // Drawing on the root window (no backend surface) is a no-op, not
        // a reason to drop the client
        let rect = words(&[root, gc, 0, 10 | 10 << 16], &[]);
        assert_eq!(err(&mut a, 67, 0, rect), None);
        // Correct requests still work
        assert_eq!(
            err(
                &mut a,
                62,
                0,
                words(&[win, pix, gc, 0, 0, 1 | 1 << 16], &[])
            ),
            None
        );
    }

    /// Wait until `cond` holds (or fail after `limit`)
    fn wait_for(limit: Duration, what: &str, mut cond: impl FnMut() -> bool) {
        let start = std::time::Instant::now();
        while !cond() {
            assert!(start.elapsed() < limit, "timed out waiting for {what}");
            thread::sleep(Duration::from_millis(5));
        }
    }

    /// A client blocked in SYNC Await that hangs up (or is killed) is
    /// cleaned up at once: the counters and alarms it owns go away
    #[test]
    fn blocked_client_hangup_and_kill_release_its_resources() {
        for kill in [false, true] {
            let server = test_server();
            server
                .lock()
                .unwrap()
                .set_security_policy(crate::security::SecurityPolicy::permissive());
            let sync = server.lock().unwrap().query_extension("SYNC").unwrap();
            let mut a = TestClient::connect(&server);
            let mut b = TestClient::connect(&server);
            let b_id = sync_client_id(&b);
            let (counter, alarm) = (b.resource_base | 7, b.resource_base | 8);
            b.request(sync.major_opcode, 2, &words(&[counter, 0, 0], &[])); // CreateCounter
            b.request(sync.major_opcode, 8, &words(&[alarm, 0], &[])); // CreateAlarm
            assert!(b.sync().iter().all(|e| e[0] != 0));
            // B awaits its own counter >= 1: nobody will release it
            b.request(
                sync.major_opcode,
                7,
                &words(&[counter, 0, 0, 1, 2, 0, 0], &[]),
            );
            wait_for(Duration::from_secs(2), "B to block", || {
                server.lock().unwrap().client_blocked(b_id)
            });

            if kill {
                // KillClient on one of B's resources disconnects it
                let (errors, _) = a.try_request(113, 0, &words(&[counter], &[]));
                assert!(errors.is_empty(), "KillClient failed: {:?}", errors);
                let mut buf = [0u8; 32];
                assert_eq!(b.stream.read(&mut buf).unwrap(), 0, "B not disconnected");
            } else {
                drop(b);
            }
            wait_for(Duration::from_secs(1), "B's cleanup", || {
                !server.lock().unwrap().client_blocked(b_id)
            });
            let (errors, _) = a.try_request(sync.major_opcode, 5, &words(&[counter], &[]));
            assert_eq!(errors.len(), 1, "counter still exists (kill={kill})");
            assert_eq!(
                (errors[0][1], rd_u32(&errors[0], 4)),
                (sync.first_error, counter)
            );
            let (errors, _) = a.try_request(sync.major_opcode, 10, &words(&[alarm], &[]));
            assert_eq!(errors.len(), 1, "alarm still exists (kill={kill})");
            assert_eq!(errors[0][1], sync.first_error + 1);
        }
    }

    /// Requests a blocked client sends are kept and run once it is released
    #[test]
    fn blocked_client_requests_run_after_release() {
        let server = test_server();
        let sync = server.lock().unwrap().query_extension("SYNC").unwrap();
        let mut a = TestClient::connect(&server);
        let mut b = TestClient::connect(&server);
        let b_id = sync_client_id(&b);
        let counter = a.resource_base | 7;
        a.request(sync.major_opcode, 2, &words(&[counter, 0, 0], &[]));
        a.sync();
        b.request(
            sync.major_opcode,
            7,
            &words(&[counter, 0, 0, 1, 2, 0, 0], &[]),
        );
        wait_for(Duration::from_secs(2), "B to block", || {
            server.lock().unwrap().client_blocked(b_id)
        });
        // Requests sent while blocked (read ahead by the server)
        let wb = b.resource_base | 1;
        b.create_window(wb, 0);
        b.request(14, 0, &words(&[wb], &[])); // GetGeometry
        thread::sleep(Duration::from_millis(50));
        assert!(!server
            .lock()
            .unwrap()
            .window_exists(crate::protocol::Window::new(wb)));
        a.request(sync.major_opcode, 3, &words(&[counter, 0, 1], &[])); // SetCounter
        a.sync();
        assert_eq!(b.next()[0], sync.first_event); // CounterNotify
        let reply = b.next();
        assert_eq!((reply[0], rd_u16(&reply, 16)), (1, 100)); // GetGeometry width
    }
}

#[cfg(test)]
mod copy_tests {
    use super::*;
    use crate::protocol::Rectangle;

    fn test_server() -> Arc<Mutex<Server>> {
        let backend = Box::new(crate::backend::null::NullBackend::new());
        Arc::new(Mutex::new(Server::new(backend).unwrap()))
    }

    fn words(w: &[u32]) -> Vec<u8> {
        w.iter().flat_map(|v| v.to_le_bytes()).collect()
    }

    fn copy_req(src: u32, dst: u32, gc: u32, sx: i16, sy: i16, dx: i16, dy: i16) -> Vec<u8> {
        let mut req = words(&[src, dst, gc]);
        for v in [sx, sy, dx, dy] {
            req.extend(v.to_le_bytes());
        }
        req.extend(10u16.to_le_bytes());
        req.extend(10u16.to_le_bytes());
        req
    }

    fn rect(x: i16, y: i16, width: u16, height: u16) -> Rectangle {
        Rectangle {
            x,
            y,
            width,
            height,
        }
    }

    #[test]
    fn exposure_regions() {
        // Fully inside the source: nothing exposed
        assert!(copy_exposure_regions((0, 0, 10, 10), (0, 0, 20, 20), (5, 5), (50, 50)).is_empty());
        // Source sticks out on the right and bottom by 5 pixels
        let r = copy_exposure_regions((15, 15, 10, 10), (0, 0, 20, 20), (0, 0), (50, 50));
        assert_eq!(r, vec![rect(5, 0, 5, 5), rect(0, 5, 10, 5)]);
        // Source sticks out on the left/top; destination clipped at 0
        let r = copy_exposure_regions((-4, -2, 10, 10), (0, 0, 20, 20), (0, 0), (50, 50));
        assert_eq!(r, vec![rect(0, 0, 10, 2), rect(0, 2, 4, 8)]);
        // Entirely outside: whole destination rectangle, clipped to dst size
        let r = copy_exposure_regions((30, 30, 10, 10), (0, 0, 20, 20), (45, 0), (50, 50));
        assert_eq!(r, vec![rect(45, 0, 5, 10)]);
    }

    #[test]
    fn copy_area_sends_graphics_exposure_or_no_exposure() {
        let server = test_server();
        server
            .lock()
            .unwrap()
            .create_pixmap(0x700, 20, 20, 24)
            .unwrap();
        let mut out = Vec::new();
        handle_create_gc(
            &mut out,
            &[55, 0, 0, 0],
            &words(&[0x710, 0x700, 0]),
            &server,
        )
        .unwrap();

        handle_copy_area(
            &mut out,
            &[62, 0, 7, 0],
            &copy_req(0x700, 0x700, 0x710, 0, 0, 5, 5),
            &server,
        )
        .unwrap();
        assert_eq!(out.len(), 32);
        assert_eq!(out[0], 14, "NoExposure");
        assert_eq!(rd_u16(&out, 2), 7);
        assert_eq!(rd_u32(&out, 4), 0x700);
        assert_eq!(out[10], 62);

        out.clear();
        handle_copy_area(
            &mut out,
            &[62, 0, 8, 0],
            &copy_req(0x700, 0x700, 0x710, 15, 0, 0, 0),
            &server,
        )
        .unwrap();
        assert_eq!(out.len(), 32);
        assert_eq!(out[0], 13, "GraphicsExposure");
        assert_eq!(
            (
                rd_i16(&out, 8),
                rd_i16(&out, 10),
                rd_u16(&out, 12),
                rd_u16(&out, 14)
            ),
            (5, 0, 5, 10)
        );
        assert_eq!(rd_u16(&out, 18), 0, "count");
        assert_eq!(out[20], 62);

        // graphics-exposures off: no events
        out.clear();
        let mask = crate::backend::gc_mask::GRAPHICS_EXPOSURES;
        handle_change_gc(&mut out, &[56, 0, 0, 0], &words(&[0x710, mask, 0]), &server).unwrap();
        handle_copy_area(
            &mut out,
            &[62, 0, 9, 0],
            &copy_req(0x700, 0x700, 0x710, 15, 0, 0, 0),
            &server,
        )
        .unwrap();
        assert!(out.is_empty());
    }

    #[test]
    fn copy_plane_validates_bit_plane() {
        assert!(valid_bit_plane(1, 1));
        assert!(!valid_bit_plane(2, 1));
        assert!(valid_bit_plane(0x80_0000, 24));
        assert!(!valid_bit_plane(0x100_0000, 24));
        assert!(!valid_bit_plane(3, 24));
        assert!(!valid_bit_plane(0, 24));
        assert!(valid_bit_plane(0x8000_0000, 32));

        let server = test_server();
        {
            let mut s = server.lock().unwrap();
            s.create_pixmap(0x800, 16, 16, 1).unwrap();
            s.create_pixmap(0x801, 16, 16, 24).unwrap();
        }
        let mut out = Vec::new();
        handle_create_gc(
            &mut out,
            &[55, 0, 0, 0],
            &words(&[0x810, 0x801, 0]),
            &server,
        )
        .unwrap();

        // plane 2 on a depth-1 source: BadValue
        let mut req = copy_req(0x800, 0x801, 0x810, 0, 0, 0, 0);
        req.extend(2u32.to_le_bytes());
        handle_copy_plane(&mut out, &[63, 0, 3, 0], &req, &server).unwrap();
        assert_eq!((out[0], out[1]), (0, error_code::BAD_VALUE));
        assert_eq!(out[10], 63);

        // plane 1: copied, NoExposure
        out.clear();
        let mut req = copy_req(0x800, 0x801, 0x810, 0, 0, 0, 0);
        req.extend(1u32.to_le_bytes());
        handle_copy_plane(&mut out, &[63, 0, 4, 0], &req, &server).unwrap();
        assert_eq!(out.len(), 32);
        assert_eq!(out[0], 14);
        assert_eq!(out[10], 63);

        // Unknown GC: BadGC
        out.clear();
        let mut req = copy_req(0x800, 0x801, 0x999, 0, 0, 0, 0);
        req.extend(1u32.to_le_bytes());
        handle_copy_plane(&mut out, &[63, 0, 5, 0], &req, &server).unwrap();
        assert_eq!((out[0], out[1]), (0, 13));
    }
}

/// MIT-SHM 1.2 descriptor passing over a real Unix socket pair
#[cfg(all(test, target_os = "linux"))]
mod fd_passing_tests {
    use super::*;
    use crate::server::extensions::fdpass::{recv_with_fds, send_with_fds};
    use std::os::fd::OwnedFd;

    fn request(opcode: u8, minor: u8, body: &[u8]) -> Vec<u8> {
        let mut req = vec![opcode, minor, 0, 0];
        req.extend_from_slice(body);
        let len = (req.len() / 4) as u16;
        req[2..4].copy_from_slice(&len.to_le_bytes());
        req
    }

    /// Read exactly one 32-byte packet, collecting descriptors
    fn packet(sock: &UnixStream, fds: &mut Vec<OwnedFd>) -> [u8; 32] {
        let mut buf = [0u8; 32];
        let mut got = 0;
        while got < 32 {
            let n = recv_with_fds(sock, &mut buf[got..], fds).unwrap();
            assert!(n > 0, "connection closed");
            got += n;
        }
        buf
    }

    #[test]
    fn shm_create_segment_and_attach_fd_over_the_socket() {
        let backend = Box::new(crate::backend::null::NullBackend::new());
        let server = Arc::new(Mutex::new(Server::new(backend).unwrap()));
        let (ours, theirs) = UnixStream::pair().unwrap();
        thread::spawn(move || {
            let stream = FdUnixStream {
                inner: theirs,
                fds: Vec::new(),
            };
            let _ = handle_client(stream, server);
        });
        ours.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        (&ours)
            .write_all(&[b'l', 0, 11, 0, 0, 0, 0, 0, 0, 0, 0, 0])
            .unwrap();
        let mut head = [0u8; 8];
        (&ours).read_exact(&mut head).unwrap();
        assert_eq!(head[0], 1);
        let mut body = vec![0u8; u16::from_le_bytes([head[6], head[7]]) as usize * 4];
        (&ours).read_exact(&mut body).unwrap();
        let base = rd_u32(&body, 4);
        let shm = crate::server::extensions::SHM_MAJOR;

        // CreateSegment: the reply brings a 4096-byte descriptor
        let mut fds = Vec::new();
        let cs = [
            &base.to_le_bytes()[..],
            &4096u32.to_le_bytes(),
            &[0, 0, 0, 0],
        ]
        .concat();
        (&ours).write_all(&request(shm, 7, &cs)).unwrap();
        let reply = packet(&ours, &mut fds);
        assert_eq!((reply[0], reply[1]), (1, 1));
        assert_eq!(fds.len(), 1);
        let file = std::fs::File::from(fds.pop().unwrap());
        assert_eq!(file.metadata().unwrap().len(), 4096);

        // AttachFd of that descriptor under another id, then a round trip:
        // no error comes back
        let seg2 = base + 1;
        let af = [&seg2.to_le_bytes()[..], &[0, 0, 0, 0]].concat();
        let fd = OwnedFd::from(file.try_clone().unwrap());
        send_with_fds(&ours, &request(shm, 6, &af), &[fd]).unwrap();
        (&ours).write_all(&request(43, 0, &[])).unwrap(); // GetInputFocus
        let reply = packet(&ours, &mut fds);
        assert_eq!(reply[0], 1, "AttachFd failed: {:?}", reply);
        // Without a descriptor AttachFd fails with BadMatch
        let af = [&(base + 2).to_le_bytes()[..], &[0, 0, 0, 0]].concat();
        (&ours).write_all(&request(shm, 6, &af)).unwrap();
        let e = packet(&ours, &mut fds);
        assert_eq!((e[0], e[1], e[10]), (0, 8, shm));
    }
}

#[cfg(test)]
mod text_request_tests {
    use super::*;
    use crate::backend::{CharInfo, FontMetrics};
    use crate::protocol::{Drawable, GContext, Pixmap};

    type Log = Arc<Mutex<Vec<String>>>;

    fn test_server() -> (Arc<Mutex<Server>>, Log) {
        let log: Log = Arc::new(Mutex::new(Vec::new()));
        let backend = Box::new(crate::backend::null::NullBackend::new().with_log(log.clone()));
        let server = Arc::new(Mutex::new(Server::new(backend).unwrap()));
        {
            let mut s = server.lock().unwrap();
            // "narrow": 0x41 'A' 5 wide, 0x42 'B' 7 wide; "wide": all 10 wide
            s.cache_font_metrics(
                "narrow",
                FontMetrics::from_char_infos(
                    (0, 0),
                    (0x41, 0x42),
                    0x41,
                    9,
                    2,
                    Vec::new(),
                    vec![CharInfo::new(0, 4, 5, 9, 0), CharInfo::new(-1, 7, 7, 8, 2)],
                ),
            );
            s.cache_font_metrics(
                "wide",
                FontMetrics::uniform(0, 255, CharInfo::new(0, 10, 10, 12, 3), 12, 3),
            );
            s.open_font(0x10, "narrow");
            s.open_font(0x11, "wide");
            s.create_pixmap(0x500, 64, 64, 24).unwrap();
            s.create_gc(
                GContext::new(0x100),
                Drawable::Pixmap(Pixmap::new(0x500)),
                &[],
            )
            .unwrap();
            // GC font = narrow, function = Xor
            s.change_gc(
                GContext::new(0x100),
                &[
                    (crate::backend::gc_mask::FONT, 0x10),
                    (crate::backend::gc_mask::FUNCTION, 6),
                ],
            )
            .unwrap();
        }
        log.lock().unwrap().clear();
        (server, log)
    }

    fn words(w: &[u32]) -> Vec<u8> {
        w.iter().flat_map(|v| v.to_le_bytes()).collect()
    }

    #[test]
    fn poly_text8_items_and_font_shift() {
        let (server, log) = test_server();
        let mut req = words(&[0x500, 0x100]);
        req.extend_from_slice(&10i16.to_le_bytes());
        req.extend_from_slice(&20i16.to_le_bytes());
        // "AB" delta 0; font shift to "wide"; "A" delta -3; delta-only item
        req.extend_from_slice(&[2, 0, b'A', b'B', 255, 0, 0, 0, 0x11, 1, 0xfd, b'A']);
        req.extend_from_slice(&[0, 4]);
        let mut out = Vec::new();
        handle_poly_text8(&mut out, &[74, 0, 1, 0], &req, &server).unwrap();
        assert!(out.is_empty());
        assert_eq!(
            *log.lock().unwrap(),
            vec![
                "poly_text 10 20 \"AB\" Some(16) Xor".to_string(),
                // 10 + 5 + 7 - 3
                "poly_text 19 20 \"A\" Some(17) Xor".to_string(),
            ]
        );
        // The font change persists in the GC
        let s = server.lock().unwrap();
        assert_eq!(s.get_gc(GContext::new(0x100)).unwrap().font, Some(0x11));
    }

    #[test]
    fn poly_text_bad_font_stops() {
        let (server, log) = test_server();
        let mut req = words(&[0x500, 0x100]);
        req.extend_from_slice(&[0, 0, 0, 0]);
        req.extend_from_slice(&[1, 0, 0, 0x41, 255, 0, 0, 0x0b, 0xad, 1, 0, 0, 0x41]);
        let mut out = Vec::new();
        handle_poly_text16(&mut out, &[75, 0, 7, 0], &req, &server).unwrap();
        assert_eq!(log.lock().unwrap().len(), 1);
        assert_eq!(out.len(), 32);
        assert_eq!((out[0], out[1]), (0, BAD_FONT));
        assert_eq!(u32::from_le_bytes([out[4], out[5], out[6], out[7]]), 0xbad);
        assert_eq!(out[10], 75);
    }

    #[test]
    fn image_text_uses_copy_and_latin1() {
        let (server, log) = test_server();
        let mut req = words(&[0x500, 0x100]);
        req.extend_from_slice(&[1, 0, 2, 0]);
        req.extend_from_slice(&[0xe9, b'x', 0, 0]);
        let mut out = Vec::new();
        handle_image_text8(&mut out, &[76, 2, 1, 0], &req, &server).unwrap();
        assert_eq!(
            *log.lock().unwrap(),
            vec!["image_text 1 2 \"\u{e9}x\" Some(16) Copy".to_string()]
        );
        // The GC itself keeps its function
        let s = server.lock().unwrap();
        assert_eq!(
            s.get_gc(GContext::new(0x100)).unwrap().function,
            crate::protocol::GCFunction::Xor
        );
    }

    #[test]
    fn query_text_extents_and_font() {
        let (server, _) = test_server();
        let mut out = Vec::new();
        // "BA" + odd-length padding, queried through the GC
        let mut req = words(&[0x100]);
        req.extend_from_slice(&[0, 0x42, 0, 0x41, 0, 0x43, 0, 0]);
        handle_query_text_extents(&mut out, &[48, 1, 5, 0], &req, &server).unwrap();
        assert_eq!(out.len(), 32);
        let i32_at = |o: usize| i32::from_le_bytes([out[o], out[o + 1], out[o + 2], out[o + 3]]);
        let i16_at = |o: usize| i16::from_le_bytes([out[o], out[o + 1]]);
        // B(7) + A(5) + C->default A(5)
        assert_eq!(i32_at(16), 17);
        assert_eq!(i32_at(20), -1); // B's lsb
        assert_eq!(i32_at(24), 12 + 4); // last A: 12 + rsb 4
        assert_eq!((i16_at(8), i16_at(10)), (9, 2));
        assert_eq!((i16_at(12), i16_at(14)), (9, 2));

        // QueryFont on the font: 2 char infos
        out.clear();
        handle_query_font(&mut out, &[47, 0, 6, 0], &words(&[0x10]), &server).unwrap();
        let len = u32::from_le_bytes([out[4], out[5], out[6], out[7]]) as usize;
        assert_eq!(out.len(), 32 + len * 4);
        assert_eq!(u32::from_le_bytes([out[56], out[57], out[58], out[59]]), 2);

        // Unknown fontable -> BadFont
        out.clear();
        handle_query_font(&mut out, &[47, 0, 7, 0], &words(&[0x999]), &server).unwrap();
        assert_eq!((out[0], out[1]), (0, BAD_FONT));
    }

    fn open_font_request(fid: u32, name: &str) -> Vec<u8> {
        let mut req = fid.to_le_bytes().to_vec();
        req.extend_from_slice(&(name.len() as u16).to_le_bytes());
        req.extend_from_slice(&[0, 0]);
        req.extend_from_slice(name.as_bytes());
        while !req.len().is_multiple_of(4) {
            req.push(0);
        }
        req
    }

    fn list_fonts(server: &Arc<Mutex<Server>>, pattern: &str, max: u16) -> Vec<String> {
        let mut req = max.to_le_bytes().to_vec();
        req.extend_from_slice(&(pattern.len() as u16).to_le_bytes());
        req.extend_from_slice(pattern.as_bytes());
        let mut out = Vec::new();
        handle_list_fonts(&mut out, &[49, 0, 3, 0], &req, server).unwrap();
        assert_eq!(out[0], 1);
        let count = u16::from_le_bytes([out[8], out[9]]) as usize;
        let mut names = Vec::new();
        let mut o = 32;
        for _ in 0..count {
            let len = out[o] as usize;
            names.push(String::from_utf8(out[o + 1..o + 1 + len].to_vec()).unwrap());
            o += 1 + len;
        }
        names
    }

    #[test]
    fn open_font_unknown_name_is_bad_name() {
        let (server, _) = test_server();
        let mut out = Vec::new();
        let opened = handle_open_font(
            &mut out,
            &[45, 0, 9, 0],
            &open_font_request(0x30, "nosuchfont"),
            &server,
        )
        .unwrap();
        assert_eq!(opened, None);
        assert_eq!((out[0], out[1], out[2], out[10]), (0, BAD_NAME, 9, 45));
        // No font was created
        assert!(!server.lock().unwrap().font_exists(0x30));
        out.clear();
        handle_query_font(&mut out, &[47, 0, 10, 0], &words(&[0x30]), &server).unwrap();
        assert_eq!((out[0], out[1]), (0, BAD_FONT));
        // A pattern matching nothing is BadName too
        out.clear();
        let opened = handle_open_font(
            &mut out,
            &[45, 0, 11, 0],
            &open_font_request(0x31, "-*-nosuchfamily-*"),
            &server,
        )
        .unwrap();
        assert_eq!(opened, None);
        assert_eq!(out[1], BAD_NAME);
    }

    #[test]
    fn open_font_standard_aliases_and_patterns() {
        let (server, _) = test_server();
        let names = [
            "fixed",
            "FIXED",
            "cursor",
            "variable",
            "6x13",
            "8x13",
            "9x15",
            "9x15bold",
            "10x20",
            "-misc-fixed-medium-r-semicondensed--13-120-75-75-c-60-iso8859-1",
            "-misc-fixed-bold-r-normal--15-140-75-75-c-90-iso10646-1",
            "-*-*-*-R-*-*-*-120-*-*-*-*-ISO8859-1",
            "-*-helvetica-bold-r-normal--14-*",
            "*-times-medium-i-*-*-*-180-*",
            "-*-courier-medium-r-normal--33-*-*-*-*-*-iso10646-1",
            "*",
        ];
        for (i, name) in names.iter().enumerate() {
            let fid = 0x40 + i as u32;
            let mut out = Vec::new();
            let opened = handle_open_font(
                &mut out,
                &[45, 0, 1, 0],
                &open_font_request(fid, name),
                &server,
            )
            .unwrap();
            assert_eq!(opened, Some(fid), "{name}");
            assert!(out.is_empty(), "{name}");
            assert!(server.lock().unwrap().font_exists(fid));
        }
        // Wildcard patterns open their first ListFonts match
        let s = server.lock().unwrap();
        assert_eq!(s.fonts.get(0x40 + 15).unwrap().name, "fixed");
        assert_eq!(
            s.fonts.get(0x40 + 12).unwrap().name,
            "-adobe-helvetica-bold-r-normal--14-140-75-75-p-77-iso8859-1"
        );
        assert_eq!(
            s.fonts.get(0x40 + 14).unwrap().name,
            "-adobe-courier-medium-r-normal--33-317-75-75-m-0-iso10646-1"
        );
        // Plain names keep the name they were opened with
        assert_eq!(s.fonts.get(0x41).unwrap().name, "FIXED");
    }

    #[test]
    fn font_metrics_are_computed_on_first_query_only() {
        let (server, log) = test_server();
        let queries = |name: &str| {
            let entry = format!("query_font {name}");
            log.lock().unwrap().iter().filter(|e| **e == entry).count()
        };
        let mut out = Vec::new();
        // OpenFont does not measure the font
        handle_open_font(
            &mut out,
            &[45, 0, 1, 0],
            &open_font_request(0x60, "6x13"),
            &server,
        )
        .unwrap();
        assert!(out.is_empty());
        assert!(
            !log.lock()
                .unwrap()
                .iter()
                .any(|e| e.starts_with("query_font")),
            "{:?}",
            log.lock().unwrap()
        );
        // The first QueryFont does, once
        handle_query_font(&mut out, &[47, 0, 2, 0], &words(&[0x60]), &server).unwrap();
        assert_eq!(out[0], 1);
        assert_eq!(queries("6x13"), 1);
        // Later queries, a QueryTextExtents and the same name opened again
        // use the computed metrics
        out.clear();
        handle_query_font(&mut out, &[47, 0, 3, 0], &words(&[0x60]), &server).unwrap();
        assert_eq!(out[0], 1);
        out.clear();
        let mut req = words(&[0x60]);
        req.extend_from_slice(&[0, 0x41, 0, 0x42]);
        handle_query_text_extents(&mut out, &[48, 0, 4, 0], &req, &server).unwrap();
        assert_eq!(out[0], 1);
        handle_open_font(
            &mut out,
            &[45, 0, 5, 0],
            &open_font_request(0x61, "6x13"),
            &server,
        )
        .unwrap();
        out.clear();
        handle_query_font(&mut out, &[47, 0, 6, 0], &words(&[0x61]), &server).unwrap();
        assert_eq!(out[0], 1);
        assert_eq!(queries("6x13"), 1);
        // Unknown to the backend: measured with the default font, which is
        // itself measured once
        assert_eq!(queries("fixed"), 1);
    }

    #[test]
    fn list_fonts_catalogue() {
        let (server, _) = test_server();
        let all = list_fonts(&server, "*", u16::MAX);
        assert_eq!(all[0], "fixed");
        for alias in ["cursor", "variable", "6x13", "8x13", "9x15", "10x20"] {
            assert!(all.iter().any(|n| n == alias), "missing {alias}");
        }
        // Native fonts of the backend are offered as scalable fonts
        assert!(all
            .iter()
            .any(|n| n == "-misc-fixed-bold-r-normal--0-0-0-0-m-0-iso10646-1"));
        assert_eq!(list_fonts(&server, "*", 3).len(), 3);
        assert_eq!(list_fonts(&server, "9x15*", 10), vec!["9x15", "9x15bold"]);
        assert!(list_fonts(&server, "nosuchfont", 10).is_empty());
    }
}
