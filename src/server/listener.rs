//! Server listener and connection handling
use std::error::Error;
use std::io::{ErrorKind, Read, Write};
use std::net::{TcpListener, TcpStream};
#[cfg(unix)]
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use super::Server;
use crate::protocol::setup::{SetupRequest, SetupResponse};

/// Trait for streams that can set read timeouts
trait TimeoutStream: Read + Write {
    fn set_read_timeout(&self, dur: Option<Duration>) -> std::io::Result<()>;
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

/// Start TCP listener for X11 connections
pub fn start_tcp_listener(
    display: u16,
    server: Arc<Mutex<Server>>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    let addr = format!("0.0.0.0:{}", 6000 + display);
    let listener = TcpListener::bind(&addr)?;
    log::info!("Listening on {}", addr);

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

    Ok(())
}

/// Start Unix socket listener for X11 connections
#[cfg(unix)]
pub fn start_unix_listener(
    display: u16,
    server: Arc<Mutex<Server>>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    let socket_dir = std::path::Path::new("/tmp/.X11-unix");
    if !socket_dir.exists() {
        std::fs::create_dir_all(socket_dir)?;
    }

    let socket_path = format!("/tmp/.X11-unix/X{}", display);

    // Remove existing socket file if present
    let _ = std::fs::remove_file(&socket_path);

    let listener = UnixListener::bind(&socket_path)?;
    log::info!("Unix socket listening on {}", socket_path);

    for stream in listener.incoming() {
        match stream {
            Ok(stream) => {
                let server = Arc::clone(&server);
                thread::spawn(move || {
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

    Ok(())
}

fn handle_client<S: TimeoutStream>(
    mut stream: S,
    server: Arc<Mutex<Server>>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    log::info!("New client connection");

    // Read connection setup
    let setup_request = SetupRequest::parse(&mut stream)?;
    log::debug!("Setup request: {:?}", setup_request);

    // Send setup response
    let setup_response = {
        let server = server.lock().unwrap();
        create_setup_response(&server)
    };

    send_setup_response(&mut stream, &setup_response)?;
    log::info!("Client connected successfully");

    // Register client
    let client_id = {
        let mut server = server.lock().unwrap();
        server.register_client()
    };

    // Sequence number counter - starts at 0, increments with each request
    // Note: The first request after connection has sequence 1
    let mut sequence_number: u16 = 0;

    // Set read timeout for event polling
    // 10ms allows responsive event delivery while still processing requests quickly
    stream.set_read_timeout(Some(Duration::from_millis(10)))?;

    // Helper function to send pending events to the client
    // The sequence_number is the client's current request sequence - events use this
    fn send_pending_events<W: Write>(
        stream: &mut W,
        server: &Arc<Mutex<Server>>,
        client_sequence: u16,
    ) -> std::io::Result<()> {
        // Poll for new events and send any pending events
        let events_by_window = {
            let mut server = server.lock().unwrap();
            server.poll_and_queue_events();
            server.take_all_pending_events()
        };

        // Flatten events from all windows and send them
        // Patch the sequence number in each event (bytes 2-3) to match the client's sequence
        for (_window, events) in events_by_window {
            for mut event_data in events {
                // X11 events are 32 bytes, sequence number is at bytes 2-3 (little-endian)
                if event_data.len() >= 4 {
                    let seq_bytes = client_sequence.to_le_bytes();
                    event_data[2] = seq_bytes[0];
                    event_data[3] = seq_bytes[1];
                }
                stream.write_all(&event_data)?;
            }
        }
        Ok(())
    }

    // Handle requests in a loop
    loop {
        // First, poll and send any pending events to this client
        if let Err(e) = send_pending_events(&mut stream, &server, sequence_number) {
            log::warn!("Client {} event send error: {}", client_id, e);
            break;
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

        // Increment sequence number for each request received
        sequence_number = sequence_number.wrapping_add(1);

        let opcode = header[0];
        let length = u16::from_le_bytes([header[2], header[3]]) as usize * 4;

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

        // Handle X11 protocol requests - wrap in closure to handle errors gracefully
        let handle_result: Result<(), Box<dyn Error + Send + Sync>> = (|| {
            match opcode {
                1 => {
                    handle_create_window(&mut stream, &header, &request_data, &server)?;
                    // Track window for cleanup on disconnect
                    if request_data.len() >= 4 {
                        let wid = u32::from_le_bytes([
                            request_data[0],
                            request_data[1],
                            request_data[2],
                            request_data[3],
                        ]);
                        log::debug!("Tracking window 0x{:08x} for client {}", wid, client_id);
                        let mut server = server.lock().unwrap();
                        server.track_window(client_id, wid);
                    }
                }
                2 => handle_change_window_attributes(&mut stream, &header, &request_data, &server)?,
                3 => handle_get_window_attributes(&mut stream, &header, &request_data, &server)?,
                4 => handle_destroy_window(&mut stream, &header, &request_data, &server)?,
                5 => handle_destroy_subwindows(&mut stream, &header, &request_data, &server)?,
                6 => handle_change_save_set(&mut stream, &header, &request_data, &server)?,
                7 => handle_reparent_window(&mut stream, &header, &request_data, &server)?,
                8 => handle_map_window(&mut stream, &header, &request_data, &server)?,
                9 => handle_map_subwindows(&mut stream, &header, &request_data, &server)?,
                10 => handle_unmap_window(&mut stream, &header, &request_data, &server)?,
                11 => handle_unmap_subwindows(&mut stream, &header, &request_data, &server)?,
                12 => handle_configure_window(&mut stream, &header, &request_data, &server)?,
                13 => handle_circulate_window(&mut stream, &header, &request_data, &server)?,
                14 => handle_get_geometry(&mut stream, &header, &request_data, &server)?,
                15 => handle_query_tree(&mut stream, &header, &request_data, &server)?,
                16 => handle_intern_atom(&mut stream, &header, &request_data, &server)?,
                17 => handle_get_atom_name(&mut stream, &header, &request_data, &server)?,
                18 => handle_change_property(&mut stream, &header, &request_data, &server)?,
                19 => handle_delete_property(&mut stream, &header, &request_data, &server)?,
                20 => handle_get_property(&mut stream, &header, &request_data, &server)?,
                21 => handle_list_properties(&mut stream, &header, &request_data, &server)?,
                22 => handle_set_selection_owner(&mut stream, &header, &request_data, &server)?,
                23 => handle_get_selection_owner(&mut stream, &header, &request_data, &server)?,
                24 => handle_convert_selection(&mut stream, &header, &request_data, &server)?,
                25 => handle_send_event(&mut stream, &header, &request_data, &server)?,
                26 => handle_grab_pointer(&mut stream, &header, &request_data, &server)?,
                27 => handle_ungrab_pointer(&mut stream, &header, &request_data, &server)?,
                28 => handle_grab_server(&mut stream, &header, &request_data, &server)?,
                29 => handle_ungrab_server(&mut stream, &header, &request_data, &server)?,
                30 => {
                    handle_change_active_pointer_grab(&mut stream, &header, &request_data, &server)?
                }
                31 => handle_grab_button(&mut stream, &header, &request_data, &server)?,
                32 => handle_ungrab_button(&mut stream, &header, &request_data, &server)?,
                33 => handle_grab_keyboard(&mut stream, &header, &request_data, &server)?,
                34 => handle_ungrab_keyboard(&mut stream, &header, &request_data, &server)?,
                35 => handle_allow_events(&mut stream, &header, &request_data, &server)?,
                36 => handle_grab_key(&mut stream, &header, &request_data, &server)?,
                37 => handle_ungrab_key(&mut stream, &header, &request_data, &server)?,
                38 => handle_query_pointer(&mut stream, &header, &request_data, &server)?,
                39 => handle_get_motion_events(&mut stream, &header, &request_data, &server)?,
                40 => handle_translate_coordinates(&mut stream, &header, &request_data, &server)?,
                41 => handle_warp_pointer(&mut stream, &header, &request_data, &server)?,
                42 => handle_set_input_focus(&mut stream, &header, &request_data, &server)?,
                43 => handle_get_input_focus(&mut stream, &header, &request_data, &server)?,
                44 => handle_query_keymap(&mut stream, &header, &request_data, &server)?,
                45 => {
                    handle_open_font(&mut stream, &header, &request_data, &server)?;
                    // Track font for cleanup on disconnect
                    if request_data.len() >= 4 {
                        let fid = u32::from_le_bytes([
                            request_data[0],
                            request_data[1],
                            request_data[2],
                            request_data[3],
                        ]);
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
                78 => handle_create_colormap(&mut stream, &header, &request_data, &server)?,
                79 => handle_free_colormap(&mut stream, &header, &request_data, &server)?,
                80 => handle_copy_colormap_and_free(&mut stream, &header, &request_data, &server)?,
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
                112 => handle_set_close_down_mode(&mut stream, &header, &request_data, &server)?,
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
                    super::extensions::handle_extension_request(
                        &mut stream,
                        &header,
                        &request_data,
                        opcode,
                        &server,
                    )?;
                }
                _ => {
                    log::debug!("Unhandled opcode: {}", opcode);
                }
            }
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

    // Cleanup client resources
    {
        let mut server = server.lock().unwrap();
        let cleanup_requests = server.handle_client_disconnect(client_id);
        log::info!(
            "Client {} disconnected, {} cleanup requests to process",
            client_id,
            cleanup_requests.len()
        );

        // Process cleanup requests to actually destroy windows/resources
        for request in cleanup_requests {
            match request {
                crate::resources::CleanupRequest::DestroyWindow(window) => {
                    log::debug!("Cleanup: destroying window 0x{:x}", window.id().0);
                    if let Err(e) = server.destroy_window(window) {
                        log::warn!("Failed to cleanup window 0x{:x}: {}", window.id().0, e);
                    }
                }
                crate::resources::CleanupRequest::FreePixmap(pixmap) => {
                    log::debug!("Cleanup: freeing pixmap 0x{:x}", pixmap.id().0);
                    if let Err(e) = server.free_pixmap(pixmap.id().0) {
                        log::warn!("Failed to cleanup pixmap 0x{:x}: {}", pixmap.id().0, e);
                    }
                }
                crate::resources::CleanupRequest::FreeGC(gc) => {
                    log::debug!("Cleanup: freeing GC 0x{:x}", gc.id().0);
                    // GC cleanup is internal, no backend call needed
                }
                crate::resources::CleanupRequest::CloseFont(font) => {
                    log::debug!("Cleanup: closing font 0x{:x}", font);
                    server.close_font(font);
                }
                crate::resources::CleanupRequest::FreeCursor(cursor) => {
                    log::debug!("Cleanup: freeing cursor 0x{:x}", cursor);
                    // Cursor cleanup is internal
                }
                crate::resources::CleanupRequest::FreeColormap(colormap) => {
                    log::debug!("Cleanup: freeing colormap 0x{:x}", colormap.id().0);
                    // Colormap cleanup is internal
                }
            }
        }
    }

    Ok(())
}

fn create_setup_response(server: &Server) -> SetupResponse {
    use crate::protocol::*;

    // Get screen info from the backend
    let screen_info = server.get_screen_info();

    SetupResponse::Success(SetupSuccess {
        protocol_major_version: 11,
        protocol_minor_version: 0,
        release_number: 1,
        resource_id_base: 0x02000000,
        resource_id_mask: 0x001FFFFF,
        motion_buffer_size: 256,
        maximum_request_length: 65535,
        image_byte_order: ByteOrder::LSBFirst,
        bitmap_format_bit_order: ByteOrder::LSBFirst,
        bitmap_format_scanline_unit: 32,
        bitmap_format_scanline_pad: 32,
        min_keycode: 8,
        max_keycode: 255,
        vendor: "X11Anywhere".to_string(),
        pixmap_formats: vec![Format {
            depth: 24,
            bits_per_pixel: 32,
            scanline_pad: 32,
        }],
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
    _stream: &mut S,
    header: &[u8],
    data: &[u8],
    server: &Arc<Mutex<Server>>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    use crate::protocol::WindowClass;

    // Parse CreateWindow request
    // Format: depth(1), wid(4), parent(4), x(2), y(2), width(2), height(2), border_width(2), class(2), visual(4), value-mask(4), value-list(...)
    if data.len() < 24 {
        log::warn!("CreateWindow request too short");
        return Ok(());
    }

    let _depth = header[1];
    let wid = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
    let parent = u32::from_le_bytes([data[4], data[5], data[6], data[7]]);
    let x = i16::from_le_bytes([data[8], data[9]]);
    let y = i16::from_le_bytes([data[10], data[11]]);
    let width = u16::from_le_bytes([data[12], data[13]]);
    let height = u16::from_le_bytes([data[14], data[15]]);
    let border_width = u16::from_le_bytes([data[16], data[17]]);
    let class = u16::from_le_bytes([data[18], data[19]]);
    let visual = u32::from_le_bytes([data[20], data[21], data[22], data[23]]);
    let value_mask = u32::from_le_bytes([data[24], data[25], data[26], data[27]]);

    log::debug!(
        "CreateWindow: wid=0x{:x}, parent=0x{:x}, {}x{} at ({},{})",
        wid,
        parent,
        width,
        height,
        x,
        y
    );

    // Parse value list - must iterate through all bits in order
    // CreateWindow value-mask bits:
    // 0: background-pixmap, 1: background-pixel, 2: border-pixmap, 3: border-pixel,
    // 4: bit-gravity, 5: win-gravity, 6: backing-store, 7: backing-planes,
    // 8: backing-pixel, 9: override-redirect, 10: save-under, 11: event-mask,
    // 12: do-not-propagate-mask, 13: colormap, 14: cursor
    let mut background_pixel = None;
    let mut event_mask = 0u32;
    let mut offset = 28;

    // Helper to read u32 and advance offset
    let read_u32 = |off: &mut usize| -> Option<u32> {
        if *off + 4 <= data.len() {
            let val =
                u32::from_le_bytes([data[*off], data[*off + 1], data[*off + 2], data[*off + 3]]);
            *off += 4;
            Some(val)
        } else {
            None
        }
    };

    // Bit 0: background-pixmap
    if value_mask & 0x00000001 != 0 {
        read_u32(&mut offset); // Skip
    }
    // Bit 1: background-pixel
    if value_mask & 0x00000002 != 0 {
        background_pixel = read_u32(&mut offset);
    }
    // Bit 2: border-pixmap
    if value_mask & 0x00000004 != 0 {
        read_u32(&mut offset); // Skip
    }
    // Bit 3: border-pixel
    if value_mask & 0x00000008 != 0 {
        read_u32(&mut offset); // Skip
    }
    // Bit 4: bit-gravity
    if value_mask & 0x00000010 != 0 {
        read_u32(&mut offset); // Skip
    }
    // Bit 5: win-gravity
    if value_mask & 0x00000020 != 0 {
        read_u32(&mut offset); // Skip
    }
    // Bit 6: backing-store
    if value_mask & 0x00000040 != 0 {
        read_u32(&mut offset); // Skip
    }
    // Bit 7: backing-planes
    if value_mask & 0x00000080 != 0 {
        read_u32(&mut offset); // Skip
    }
    // Bit 8: backing-pixel
    if value_mask & 0x00000100 != 0 {
        read_u32(&mut offset); // Skip
    }
    // Bit 9: override-redirect
    if value_mask & 0x00000200 != 0 {
        read_u32(&mut offset); // Skip
    }
    // Bit 10: save-under
    if value_mask & 0x00000400 != 0 {
        read_u32(&mut offset); // Skip
    }
    // Bit 11: event-mask
    if value_mask & 0x00000800 != 0 {
        event_mask = read_u32(&mut offset).unwrap_or(0);
    }

    log::debug!(
        "CreateWindow value_mask=0x{:x}, event_mask=0x{:x}",
        value_mask,
        event_mask
    );

    let window_class = match class {
        0 => WindowClass::CopyFromParent,
        1 => WindowClass::InputOutput,
        2 => WindowClass::InputOnly,
        _ => WindowClass::InputOutput,
    };

    let mut server = server.lock().unwrap();
    server.create_window(
        crate::protocol::Window::new(wid),
        crate::protocol::Window::new(parent),
        x,
        y,
        width,
        height,
        border_width,
        window_class,
        crate::protocol::VisualID::new(visual),
        background_pixel,
        event_mask,
    )?;

    Ok(())
}

fn handle_map_window<S: Write>(
    stream: &mut S,
    header: &[u8],
    data: &[u8],
    server: &Arc<Mutex<Server>>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    // Parse MapWindow request: window(4)
    if data.len() < 4 {
        log::warn!("MapWindow request too short");
        return Ok(());
    }

    let window_id = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
    let sequence = u16::from_le_bytes([header[2], header[3]]);
    log::debug!("MapWindow: window=0x{:x}, seq={}", window_id, sequence);

    let window = crate::protocol::Window::new(window_id);

    // Get window info before mapping (need dimensions for Expose event)
    let (width, height, event_mask) = {
        let server = server.lock().unwrap();
        if let Some(info) = server.get_window_info(window) {
            (info.width, info.height, info.event_mask)
        } else {
            // Default to reasonable size if not found
            (100, 100, 0)
        }
    };

    // Map the window
    {
        let mut server = server.lock().unwrap();
        server.map_window(window)?;
    }

    // Send Expose event if client requested ExposureMask (0x8000 = bit 15)
    const EXPOSURE_MASK: u32 = 0x8000;
    if event_mask & EXPOSURE_MASK != 0 {
        let encoder =
            crate::protocol::encoder::ProtocolEncoder::new(crate::protocol::ByteOrder::LSBFirst);
        let expose_event = encoder.encode_expose_event(
            sequence, // Use current sequence number
            window, 0,      // x - expose entire window
            0,      // y
            width,  // width
            height, // height
            0,      // count - no more Expose events following
        );
        stream.write_all(&expose_event)?;
        log::debug!(
            "Sent Expose event for window 0x{:x} ({}x{})",
            window_id,
            width,
            height
        );
    }

    Ok(())
}

fn handle_map_subwindows<S: Write>(
    stream: &mut S,
    header: &[u8],
    data: &[u8],
    server: &Arc<Mutex<Server>>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    // Parse MapSubwindows request: window(4)
    if data.len() < 4 {
        log::warn!("MapSubwindows request too short");
        return Ok(());
    }

    let parent_id = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
    let sequence = u16::from_le_bytes([header[2], header[3]]);
    log::debug!("MapSubwindows: parent=0x{:x}, seq={}", parent_id, sequence);

    let parent = crate::protocol::Window::new(parent_id);

    // Get all children and their info
    let children_info: Vec<(crate::protocol::Window, u16, u16, u32)> = {
        let server = server.lock().unwrap();
        server
            .get_children(parent)
            .iter()
            .filter_map(|&child| {
                server
                    .get_window_info(child)
                    .map(|info| (child, info.width, info.height, info.event_mask))
            })
            .collect()
    };

    // Map each child window and send Expose events if needed
    for (child, width, height, event_mask) in children_info {
        // Map the child window
        {
            let mut server = server.lock().unwrap();
            server.map_window(child)?;
        }

        // Send Expose event if child requested ExposureMask (0x8000 = bit 15)
        const EXPOSURE_MASK: u32 = 0x8000;
        if event_mask & EXPOSURE_MASK != 0 {
            let encoder = crate::protocol::encoder::ProtocolEncoder::new(
                crate::protocol::ByteOrder::LSBFirst,
            );
            let expose_event = encoder.encode_expose_event(
                sequence, child, 0,      // x - expose entire window
                0,      // y
                width,  // width
                height, // height
                0,      // count - no more Expose events following
            );
            stream.write_all(&expose_event)?;
            log::debug!(
                "Sent Expose event for child window 0x{:x} ({}x{})",
                child.id().get(),
                width,
                height
            );
        }
    }

    Ok(())
}

fn handle_unmap_window<S: Write>(
    _stream: &mut S,
    _header: &[u8],
    data: &[u8],
    server: &Arc<Mutex<Server>>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    // Parse UnmapWindow request: window(4)
    if data.len() < 4 {
        log::warn!("UnmapWindow request too short");
        return Ok(());
    }

    let window = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
    log::debug!("UnmapWindow: window=0x{:x}", window);

    let mut server = server.lock().unwrap();
    server.unmap_window(crate::protocol::Window::new(window))?;

    Ok(())
}

fn handle_destroy_window<S: Write>(
    _stream: &mut S,
    _header: &[u8],
    data: &[u8],
    server: &Arc<Mutex<Server>>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    // Parse DestroyWindow request: window(4)
    if data.len() < 4 {
        log::warn!("DestroyWindow request too short");
        return Ok(());
    }

    let window = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
    log::debug!("DestroyWindow: window=0x{:x}", window);

    let mut server = server.lock().unwrap();
    server.destroy_window(crate::protocol::Window::new(window))?;

    Ok(())
}

fn handle_reparent_window<S: Write>(
    _stream: &mut S,
    _header: &[u8],
    data: &[u8],
    server: &Arc<Mutex<Server>>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    // Parse ReparentWindow request: window(4), parent(4), x(2), y(2)
    if data.len() < 12 {
        log::warn!("ReparentWindow request too short");
        return Ok(());
    }

    let window = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
    let parent = u32::from_le_bytes([data[4], data[5], data[6], data[7]]);
    let x = i16::from_le_bytes([data[8], data[9]]);
    let y = i16::from_le_bytes([data[10], data[11]]);

    log::debug!(
        "ReparentWindow: window=0x{:x}, parent=0x{:x}, x={}, y={}",
        window,
        parent,
        x,
        y
    );

    let mut server = server.lock().unwrap();
    server.reparent_window(
        crate::protocol::Window::new(window),
        crate::protocol::Window::new(parent),
        x,
        y,
    )?;

    Ok(())
}

fn handle_destroy_subwindows<S: Write>(
    _stream: &mut S,
    _header: &[u8],
    data: &[u8],
    server: &Arc<Mutex<Server>>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    // Parse DestroySubwindows request: window(4)
    if data.len() < 4 {
        log::warn!("DestroySubwindows request too short");
        return Ok(());
    }

    let window = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
    log::debug!("DestroySubwindows: window=0x{:x}", window);

    // Find all child windows
    let children: Vec<_> = {
        let server_guard = server.lock().unwrap();
        let parent = crate::protocol::Window::new(window);
        server_guard
            .window_info
            .iter()
            .filter(|(_, info)| info.parent == parent)
            .map(|(w, _)| *w)
            .collect()
    };

    // Destroy each child
    for child in children {
        let mut server_guard = server.lock().unwrap();
        let _ = server_guard.destroy_window(child);
    }

    Ok(())
}

fn handle_unmap_subwindows<S: Write>(
    _stream: &mut S,
    _header: &[u8],
    data: &[u8],
    server: &Arc<Mutex<Server>>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    // Parse UnmapSubwindows request: window(4)
    if data.len() < 4 {
        log::warn!("UnmapSubwindows request too short");
        return Ok(());
    }

    let window = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
    log::debug!("UnmapSubwindows: window=0x{:x}", window);

    // Find all child windows
    let children: Vec<_> = {
        let server_guard = server.lock().unwrap();
        let parent = crate::protocol::Window::new(window);
        server_guard
            .window_info
            .iter()
            .filter(|(_, info)| info.parent == parent)
            .map(|(w, _)| *w)
            .collect()
    };

    // Unmap each child
    for child in children {
        let mut server_guard = server.lock().unwrap();
        let _ = server_guard.unmap_window(child);
    }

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
    _stream: &mut S,
    header: &[u8],
    data: &[u8],
    _server: &Arc<Mutex<Server>>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    // Parse CirculateWindow request: direction(1 in header), window(4)
    if data.len() < 4 {
        log::warn!("CirculateWindow request too short");
        return Ok(());
    }

    let direction = header[1]; // 0=RaiseLowest, 1=LowerHighest
    let window = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);

    log::debug!(
        "CirculateWindow: direction={} ({}), window=0x{:x}",
        direction,
        if direction == 0 {
            "RaiseLowest"
        } else {
            "LowerHighest"
        },
        window
    );

    // Circulate changes the stacking order of children
    // This is primarily used by window managers. For this implementation,
    // we acknowledge the request but don't modify stacking order.
    Ok(())
}

fn handle_configure_window<S: Write>(
    _stream: &mut S,
    header: &[u8],
    data: &[u8],
    server: &Arc<Mutex<Server>>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    // Parse ConfigureWindow request: window(4), value-mask(2), pad(2), values(...)
    if data.len() < 4 {
        log::warn!("ConfigureWindow request too short");
        return Ok(());
    }

    let window = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
    let _unused = header[1]; // mask is sometimes in header but we use data

    // ConfigureWindow has mask in data
    let value_mask = if data.len() >= 6 {
        u16::from_le_bytes([data[4], data[5]])
    } else {
        0
    };

    log::debug!(
        "ConfigureWindow: window=0x{:x}, mask=0x{:x}",
        window,
        value_mask
    );

    // Parse values based on mask
    let mut offset = 8; // Skip window(4), mask(2), pad(2)
    let mut x: Option<i16> = None;
    let mut y: Option<i16> = None;
    let mut width: Option<u16> = None;
    let mut height: Option<u16> = None;

    // Bit 0: x
    if value_mask & 0x0001 != 0 && offset + 4 <= data.len() {
        x = Some(i16::from_le_bytes([data[offset], data[offset + 1]]));
        offset += 4; // Values are padded to 4 bytes
    }
    // Bit 1: y
    if value_mask & 0x0002 != 0 && offset + 4 <= data.len() {
        y = Some(i16::from_le_bytes([data[offset], data[offset + 1]]));
        offset += 4;
    }
    // Bit 2: width
    if value_mask & 0x0004 != 0 && offset + 4 <= data.len() {
        width = Some(u16::from_le_bytes([data[offset], data[offset + 1]]));
        offset += 4;
    }
    // Bit 3: height
    if value_mask & 0x0008 != 0 && offset + 4 <= data.len() {
        height = Some(u16::from_le_bytes([data[offset], data[offset + 1]]));
        // offset += 4;
    }

    let mut server = server.lock().unwrap();
    server.configure_window(crate::protocol::Window::new(window), x, y, width, height)?;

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
    _stream: &mut S,
    _header: &[u8],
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
    _stream: &mut S,
    _header: &[u8],
    data: &[u8],
    server: &Arc<Mutex<Server>>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    // Parse OpenFont request: fid(4), name_length(2), pad(2), name
    if data.len() < 4 {
        log::warn!("OpenFont request too short");
        return Ok(());
    }

    let font_id = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
    let name_length = u16::from_le_bytes([data[4], data[5]]) as usize;
    let name_end = (8 + name_length).min(data.len());
    let font_name = String::from_utf8_lossy(&data[8..name_end]).to_string();

    log::debug!("OpenFont: id=0x{:x}, name={:?}", font_id, font_name);

    // Store the font reference in the server
    let mut server = server.lock().unwrap();
    server.open_font(font_id, &font_name);

    Ok(())
}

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
    // Parse QueryFont request: font(4)
    if data.len() < 4 {
        log::warn!("QueryFont request too short");
        return Ok(());
    }

    let font_id = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
    log::debug!("QueryFont: font=0x{:x}", font_id);

    // Get the sequence number from header
    let sequence = u16::from_le_bytes([header[2], header[3]]);

    let server = server.lock().unwrap();

    // Get font info
    let (ascent, descent, char_width) = if let Some(font_info) = server.query_font(font_id) {
        (font_info.ascent, font_info.descent, font_info.char_width)
    } else {
        // Return default values if font not found
        log::warn!("QueryFont: font 0x{:x} not found, using defaults", font_id);
        (12, 4, 8)
    };

    // Encode and send reply
    let encoder =
        crate::protocol::encoder::ProtocolEncoder::new(crate::protocol::ByteOrder::LSBFirst);
    let reply =
        encoder.encode_query_font_reply(sequence, ascent, descent, char_width, ascent + descent);

    stream.write_all(&reply)?;

    Ok(())
}

fn handle_query_text_extents<S: Write>(
    stream: &mut S,
    header: &[u8],
    data: &[u8],
    _server: &Arc<Mutex<Server>>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    // Parse QueryTextExtents request: font(4), string(n)
    // Note: header[1] contains odd_length flag
    if data.len() < 4 {
        log::warn!("QueryTextExtents request too short");
        return Ok(());
    }

    let font_or_gc = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
    let string_bytes = &data[4..];
    // String is CHAR2B (2 bytes per character)
    let string_len = string_bytes.len() / 2;

    log::debug!(
        "QueryTextExtents: font=0x{:x}, string_len={}",
        font_or_gc,
        string_len
    );

    // Get the sequence number from header
    let sequence = u16::from_le_bytes([header[2], header[3]]);

    // Return approximate text metrics (assuming 8-pixel wide monospace font)
    let char_width = 8i16;
    let ascent = 10i16;
    let descent = 3i16;
    let overall_width = (string_len as i32) * (char_width as i32);

    // Reply: reply(1), draw_direction(1), sequence(2), length(4),
    //        font_ascent(2), font_descent(2), overall_ascent(2), overall_descent(2),
    //        overall_width(4), overall_left(4), overall_right(4)
    let mut reply = vec![0u8; 32];
    reply[0] = 1; // Reply
    reply[1] = 0; // draw_direction = LeftToRight
    reply[2..4].copy_from_slice(&sequence.to_le_bytes());
    reply[4..8].copy_from_slice(&0u32.to_le_bytes()); // length = 0
    reply[8..10].copy_from_slice(&ascent.to_le_bytes()); // font_ascent
    reply[10..12].copy_from_slice(&descent.to_le_bytes()); // font_descent
    reply[12..14].copy_from_slice(&ascent.to_le_bytes()); // overall_ascent
    reply[14..16].copy_from_slice(&descent.to_le_bytes()); // overall_descent
    reply[16..20].copy_from_slice(&overall_width.to_le_bytes()); // overall_width
    reply[20..24].copy_from_slice(&0i32.to_le_bytes()); // overall_left
    reply[24..28].copy_from_slice(&overall_width.to_le_bytes()); // overall_right

    stream.write_all(&reply)?;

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

    let server = server.lock().unwrap();
    let font_names = server.list_fonts(&pattern, max_names);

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

    // Get the sequence number from header
    let sequence = u16::from_le_bytes([header[2], header[3]]);

    // Get matching fonts
    let font_names = {
        let server = server.lock().unwrap();
        server.list_fonts(&pattern, max_names)
    };

    log::debug!("ListFontsWithInfo: found {} fonts", font_names.len());

    let encoder =
        crate::protocol::encoder::ProtocolEncoder::new(crate::protocol::ByteOrder::LSBFirst);

    // Send a reply for each matching font
    for (idx, font_name) in font_names.iter().enumerate() {
        let replies_remaining = font_names.len() - idx - 1;
        let reply = encoder.encode_list_fonts_with_info_reply(
            sequence,
            font_name,
            replies_remaining as u32,
        );
        stream.write_all(&reply)?;
    }

    // Send final reply with name-len=0 to indicate end of list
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
    let name_end = (8 + name_length).min(data.len());
    let name = String::from_utf8_lossy(&data[8..name_end]).to_string();

    log::debug!("AllocNamedColor: name={:?}", name);

    // Get the sequence number from header
    let sequence = u16::from_le_bytes([header[2], header[3]]);

    let server = server.lock().unwrap();

    // Look up the named color
    let (pixel, exact_red, exact_green, exact_blue, visual_red, visual_green, visual_blue) =
        if let Some(color_info) = server.lookup_named_color(&name) {
            color_info
        } else {
            // Return black for unknown color names
            log::warn!("AllocNamedColor: unknown color '{}'", name);
            (0, 0, 0, 0, 0, 0, 0)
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
    _stream: &mut S,
    _header: &[u8],
    data: &[u8],
    server: &Arc<Mutex<Server>>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    // Parse ChangeWindowAttributes request
    // Format: window(4), value-mask(4), value-list(...)
    if data.len() < 8 {
        log::warn!("ChangeWindowAttributes request too short");
        return Ok(());
    }

    let window_id = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
    let value_mask = u32::from_le_bytes([data[4], data[5], data[6], data[7]]);

    log::debug!(
        "ChangeWindowAttributes: window=0x{:x}, value_mask=0x{:x}",
        window_id,
        value_mask
    );

    // Parse value list - values appear in bit order
    // Window attribute bits:
    // 0: background-pixmap, 1: background-pixel, 2: border-pixmap, 3: border-pixel,
    // 4: bit-gravity, 5: win-gravity, 6: backing-store, 7: backing-planes,
    // 8: backing-pixel, 9: override-redirect, 10: save-under, 11: event-mask,
    // 12: do-not-propagate-mask, 13: colormap, 14: cursor
    let mut event_mask = None;
    let mut cursor = None;
    let mut offset = 8;

    // Helper to read u32 and advance offset
    let read_u32 = |data: &[u8], off: &mut usize| -> Option<u32> {
        if *off + 4 <= data.len() {
            let val =
                u32::from_le_bytes([data[*off], data[*off + 1], data[*off + 2], data[*off + 3]]);
            *off += 4;
            Some(val)
        } else {
            None
        }
    };

    // Bit 0: background-pixmap
    if value_mask & 0x00000001 != 0 {
        read_u32(data, &mut offset); // Skip
    }
    // Bit 1: background-pixel
    if value_mask & 0x00000002 != 0 {
        read_u32(data, &mut offset); // Skip (could be used for background)
    }
    // Bit 2: border-pixmap
    if value_mask & 0x00000004 != 0 {
        read_u32(data, &mut offset); // Skip
    }
    // Bit 3: border-pixel
    if value_mask & 0x00000008 != 0 {
        read_u32(data, &mut offset); // Skip
    }
    // Bit 4: bit-gravity
    if value_mask & 0x00000010 != 0 {
        read_u32(data, &mut offset); // Skip
    }
    // Bit 5: win-gravity
    if value_mask & 0x00000020 != 0 {
        read_u32(data, &mut offset); // Skip
    }
    // Bit 6: backing-store
    if value_mask & 0x00000040 != 0 {
        read_u32(data, &mut offset); // Skip
    }
    // Bit 7: backing-planes
    if value_mask & 0x00000080 != 0 {
        read_u32(data, &mut offset); // Skip
    }
    // Bit 8: backing-pixel
    if value_mask & 0x00000100 != 0 {
        read_u32(data, &mut offset); // Skip
    }
    // Bit 9: override-redirect
    if value_mask & 0x00000200 != 0 {
        read_u32(data, &mut offset); // Skip
    }
    // Bit 10: save-under
    if value_mask & 0x00000400 != 0 {
        read_u32(data, &mut offset); // Skip
    }
    // Bit 11: event-mask
    if value_mask & 0x00000800 != 0 {
        event_mask = read_u32(data, &mut offset);
    }
    // Bit 12: do-not-propagate-mask
    if value_mask & 0x00001000 != 0 {
        read_u32(data, &mut offset); // Skip
    }
    // Bit 13: colormap
    if value_mask & 0x00002000 != 0 {
        read_u32(data, &mut offset); // Skip
    }
    // Bit 14: cursor
    if value_mask & 0x00004000 != 0 {
        cursor = read_u32(data, &mut offset);
    }

    let window = crate::protocol::Window::new(window_id);

    // Apply the changes
    {
        let mut server = server.lock().unwrap();
        server.change_window_attributes(window, event_mask, cursor)?;
    }

    Ok(())
}

fn handle_get_window_attributes<S: Write>(
    stream: &mut S,
    header: &[u8],
    data: &[u8],
    server: &Arc<Mutex<Server>>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    // Parse GetWindowAttributes request: window(4)
    if data.len() < 4 {
        log::warn!("GetWindowAttributes request too short");
        return Ok(());
    }

    let window_id = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
    log::debug!("GetWindowAttributes: window=0x{:x}", window_id);

    // Get the sequence number from header
    let sequence = u16::from_le_bytes([header[2], header[3]]);

    let _server = server.lock().unwrap();

    // Return default attributes for the window
    let encoder =
        crate::protocol::encoder::ProtocolEncoder::new(crate::protocol::ByteOrder::LSBFirst);
    let reply = encoder.encode_get_window_attributes_reply(
        sequence,
        crate::protocol::types::VisualID::new(0x21), // Default visual
        crate::protocol::types::WindowClass::InputOutput,
        0, // bit_gravity: Forget
        crate::protocol::types::BackingStore::NotUseful,
        0xFFFFFFFF, // backing_planes
        0,          // backing_pixel
        false,      // save_under
        true,       // map_is_installed
        crate::protocol::types::MapState::Viewable,
        false,                                       // override_redirect
        crate::protocol::types::Colormap::new(0x20), // Default colormap
        0xFFFFFFFF,                                  // all_event_masks
        0xFFFFFFFF,                                  // your_event_mask
        0,                                           // do_not_propagate_mask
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
    // Parse GetGeometry request: drawable(4)
    if data.len() < 4 {
        log::warn!("GetGeometry request too short");
        return Ok(());
    }

    let drawable_id = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);

    // Get the sequence number from header
    let sequence = u16::from_le_bytes([header[2], header[3]]);

    let server = server.lock().unwrap();

    // Get window dimensions from window_info, or pixmap dimensions from pixmap_info
    let window = crate::protocol::types::Window::new(drawable_id);
    let (x, y, width, height) = if let Some(info) = server.get_window_info(window) {
        // Return actual window geometry
        log::info!(
            "GetGeometry: drawable=0x{:x} -> found in window_info: {}x{} at ({},{})",
            drawable_id,
            info.width,
            info.height,
            info.x,
            info.y
        );
        (info.x, info.y, info.width, info.height)
    } else if let Some(pixmap_info) = server.get_pixmap_info(drawable_id) {
        // Pixmap - return its dimensions (position is always 0,0)
        log::info!(
            "GetGeometry: drawable=0x{:x} -> found in pixmap_info: {}x{}",
            drawable_id,
            pixmap_info.width,
            pixmap_info.height
        );
        (0i16, 0i16, pixmap_info.width, pixmap_info.height)
    } else if drawable_id == server.root_window().id().get() {
        // Root window - return screen dimensions
        let screen_info = server.get_screen_info();
        log::info!(
            "GetGeometry: drawable=0x{:x} -> root window: {}x{}",
            drawable_id,
            screen_info.width,
            screen_info.height
        );
        (0i16, 0i16, screen_info.width, screen_info.height)
    } else {
        // Unknown drawable - this shouldn't happen
        log::warn!(
            "GetGeometry: drawable=0x{:x} -> NOT FOUND in window_info or pixmap_info",
            drawable_id
        );
        // Return 1x1 as a safe fallback - client should handle this
        (0i16, 0i16, 1u16, 1u16)
    };

    let encoder =
        crate::protocol::encoder::ProtocolEncoder::new(crate::protocol::ByteOrder::LSBFirst);
    let reply = encoder.encode_get_geometry_reply(
        sequence,
        24, // depth (24-bit TrueColor)
        server.root_window(),
        x,
        y,
        width,
        height,
        0, // border_width
    );

    stream.write_all(&reply)?;

    Ok(())
}

fn handle_query_tree<S: Write>(
    stream: &mut S,
    header: &[u8],
    data: &[u8],
    server: &Arc<Mutex<Server>>,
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
        root
    };

    // Get actual children of this window
    let children = server.get_children(window);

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
    _stream: &mut S,
    header: &[u8],
    data: &[u8],
    server: &Arc<Mutex<Server>>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    // Parse ImageText8 request: drawable(4), gc(4), x(2), y(2), string(n)
    if data.len() < 12 {
        log::warn!("ImageText8 request too short");
        return Ok(());
    }

    let string_len = header[1] as usize;
    let drawable = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
    let gc = u32::from_le_bytes([data[4], data[5], data[6], data[7]]);
    let x = i16::from_le_bytes([data[8], data[9]]);
    let y = i16::from_le_bytes([data[10], data[11]]);

    let text_end = (12 + string_len).min(data.len());
    let text = String::from_utf8_lossy(&data[12..text_end]).to_string();

    log::debug!(
        "ImageText8: drawable=0x{:x}, gc=0x{:x}, ({},{}), text={:?}",
        drawable,
        gc,
        x,
        y,
        text
    );

    let mut server = server.lock().unwrap();
    let resolved_drawable = server.resolve_drawable(drawable);
    server.draw_text(
        resolved_drawable,
        crate::protocol::GContext::new(gc),
        x,
        y,
        &text,
    )?;

    Ok(())
}

fn handle_image_text16<S: Write>(
    _stream: &mut S,
    header: &[u8],
    data: &[u8],
    server: &Arc<Mutex<Server>>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    // Parse ImageText16 request: drawable(4), gc(4), x(2), y(2), chars(n*2)
    if data.len() < 12 {
        log::warn!("ImageText16 request too short");
        return Ok(());
    }

    let string_len = header[1] as usize;
    let drawable = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
    let gc = u32::from_le_bytes([data[4], data[5], data[6], data[7]]);
    let x = i16::from_le_bytes([data[8], data[9]]);
    let y = i16::from_le_bytes([data[10], data[11]]);

    // Parse 16-bit characters (CHAR2B format: byte1=high, byte2=low)
    let char_data = &data[12..];
    let mut text = String::new();
    for i in (0..string_len * 2).step_by(2) {
        if i + 1 < char_data.len() {
            let high = char_data[i] as u16;
            let low = char_data[i + 1] as u16;
            let codepoint = (high << 8) | low;
            if let Some(ch) = char::from_u32(codepoint as u32) {
                text.push(ch);
            }
        }
    }

    log::debug!(
        "ImageText16: drawable=0x{:x}, gc=0x{:x}, ({},{}), text={:?}",
        drawable,
        gc,
        x,
        y,
        text
    );

    let mut server = server.lock().unwrap();
    let resolved_drawable = server.resolve_drawable(drawable);
    server.draw_text(
        resolved_drawable,
        crate::protocol::GContext::new(gc),
        x,
        y,
        &text,
    )?;

    Ok(())
}

fn handle_poly_text8<S: Write>(
    _stream: &mut S,
    _header: &[u8],
    data: &[u8],
    server: &Arc<Mutex<Server>>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    // Parse PolyText8 request: drawable(4), gc(4), x(2), y(2), items(...)
    if data.len() < 12 {
        log::warn!("PolyText8 request too short");
        return Ok(());
    }

    let drawable = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
    let gc = u32::from_le_bytes([data[4], data[5], data[6], data[7]]);
    let mut x = i16::from_le_bytes([data[8], data[9]]);
    let y = i16::from_le_bytes([data[10], data[11]]);

    // Parse text items (each item: len(1), delta(1), string(len))
    // If len=255, it's a font-shift item (4 bytes total: 255, font(3))
    let mut offset = 12;
    let mut server = server.lock().unwrap();
    let resolved_drawable = server.resolve_drawable(drawable);

    while offset < data.len() {
        let len = data[offset] as usize;
        if len == 0 {
            break; // End of items
        }
        if len == 255 {
            // Font-shift item - skip for now
            offset += 4;
            continue;
        }
        if offset + 2 + len > data.len() {
            break;
        }

        let delta = data[offset + 1] as i16;
        x += delta;

        let text = String::from_utf8_lossy(&data[offset + 2..offset + 2 + len]).to_string();

        log::debug!(
            "PolyText8 item: drawable=0x{:x}, gc=0x{:x}, ({},{}), text={:?}",
            drawable,
            gc,
            x,
            y,
            text
        );

        server.draw_text(
            resolved_drawable,
            crate::protocol::GContext::new(gc),
            x,
            y,
            &text,
        )?;

        // Advance x by approximate text width (crude estimate)
        x += (len * 8) as i16;
        offset += 2 + len;
    }

    Ok(())
}

fn handle_poly_text16<S: Write>(
    _stream: &mut S,
    _header: &[u8],
    data: &[u8],
    server: &Arc<Mutex<Server>>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    // Parse PolyText16 request: drawable(4), gc(4), x(2), y(2), items(...)
    if data.len() < 12 {
        log::warn!("PolyText16 request too short");
        return Ok(());
    }

    let drawable = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
    let gc = u32::from_le_bytes([data[4], data[5], data[6], data[7]]);
    let mut x = i16::from_le_bytes([data[8], data[9]]);
    let y = i16::from_le_bytes([data[10], data[11]]);

    // Parse text items (each item: len(1), delta(1), chars(len*2))
    let mut offset = 12;
    let mut server = server.lock().unwrap();
    let resolved_drawable = server.resolve_drawable(drawable);

    while offset < data.len() {
        let len = data[offset] as usize;
        if len == 0 {
            break; // End of items
        }
        if len == 255 {
            // Font-shift item - skip for now
            offset += 4;
            continue;
        }
        if offset + 2 + len * 2 > data.len() {
            break;
        }

        let delta = data[offset + 1] as i16;
        x += delta;

        // Parse 16-bit characters
        let char_data = &data[offset + 2..offset + 2 + len * 2];
        let mut text = String::new();
        for i in (0..len * 2).step_by(2) {
            if i + 1 < char_data.len() {
                let high = char_data[i] as u16;
                let low = char_data[i + 1] as u16;
                let codepoint = (high << 8) | low;
                if let Some(ch) = char::from_u32(codepoint as u32) {
                    text.push(ch);
                }
            }
        }

        log::debug!(
            "PolyText16 item: drawable=0x{:x}, gc=0x{:x}, ({},{}), text={:?}",
            drawable,
            gc,
            x,
            y,
            text
        );

        server.draw_text(
            resolved_drawable,
            crate::protocol::GContext::new(gc),
            x,
            y,
            &text,
        )?;

        // Advance x by approximate text width
        x += (len * 8) as i16;
        offset += 2 + len * 2;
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
    _stream: &mut S,
    header: &[u8],
    data: &[u8],
    server: &Arc<Mutex<Server>>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    // Parse ChangeProperty request: mode(1 in header), window(4), property(4), type(4), format(1), pad(3), data_length(4), data(n)
    if data.len() < 20 {
        log::warn!("ChangeProperty request too short");
        return Ok(());
    }

    let mode = header[1];
    let window = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
    let property = u32::from_le_bytes([data[4], data[5], data[6], data[7]]);
    let type_ = u32::from_le_bytes([data[8], data[9], data[10], data[11]]);
    let format = data[12];
    let data_length = u32::from_le_bytes([data[16], data[17], data[18], data[19]]) as usize;

    // Calculate actual byte length based on format
    let byte_length = match format {
        8 => data_length,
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
    server.change_property(
        crate::protocol::Window::new(window),
        crate::protocol::Atom::new(property),
        crate::protocol::Atom::new(type_),
        format,
        mode,
        prop_data,
    );

    // No reply for ChangeProperty
    Ok(())
}

fn handle_delete_property<S: Write>(
    _stream: &mut S,
    _header: &[u8],
    data: &[u8],
    server: &Arc<Mutex<Server>>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    // Parse DeleteProperty request: window(4), property(4)
    if data.len() < 8 {
        log::warn!("DeleteProperty request too short");
        return Ok(());
    }

    let window = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
    let property = u32::from_le_bytes([data[4], data[5], data[6], data[7]]);

    log::debug!(
        "DeleteProperty: window=0x{:x}, property=0x{:x}",
        window,
        property
    );

    let mut server = server.lock().unwrap();
    server.delete_property(
        crate::protocol::Window::new(window),
        crate::protocol::Atom::new(property),
    );

    // No reply for DeleteProperty
    Ok(())
}

fn handle_get_property<S: Write>(
    stream: &mut S,
    header: &[u8],
    data: &[u8],
    server: &Arc<Mutex<Server>>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    // Parse GetProperty request: delete(1 in header), window(4), property(4), type(4), long_offset(4), long_length(4)
    if data.len() < 20 {
        log::warn!("GetProperty request too short");
        return Ok(());
    }

    let delete = header[1] != 0;
    let window = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
    let property = u32::from_le_bytes([data[4], data[5], data[6], data[7]]);
    let type_ = u32::from_le_bytes([data[8], data[9], data[10], data[11]]);
    let long_offset = u32::from_le_bytes([data[12], data[13], data[14], data[15]]);
    let long_length = u32::from_le_bytes([data[16], data[17], data[18], data[19]]);

    log::debug!(
        "GetProperty: window=0x{:x}, property=0x{:x}, type=0x{:x}, delete={}",
        window,
        property,
        type_,
        delete
    );

    // Get the sequence number from header
    let sequence = u16::from_le_bytes([header[2], header[3]]);

    let server = server.lock().unwrap();

    // Get property value
    let (format, prop_type, value) = if let Some(prop) = server.get_property(
        crate::protocol::Window::new(window),
        crate::protocol::Atom::new(property),
        if type_ == 0 {
            None
        } else {
            Some(crate::protocol::Atom::new(type_))
        },
        long_offset,
        long_length,
        delete,
    ) {
        (prop.format, prop.type_, prop.data.clone())
    } else {
        (0, crate::protocol::Atom::new(0), Vec::new())
    };

    // Encode and send reply
    let encoder =
        crate::protocol::encoder::ProtocolEncoder::new(crate::protocol::ByteOrder::LSBFirst);
    let reply = encoder.encode_get_property_reply(sequence, format, prop_type, 0, &value);

    stream.write_all(&reply)?;

    Ok(())
}

fn handle_list_properties<S: Write>(
    stream: &mut S,
    header: &[u8],
    data: &[u8],
    server: &Arc<Mutex<Server>>,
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
    let properties = server.list_properties(crate::protocol::Window::new(window));

    // Encode reply: reply(1), pad(1), sequence(2), length(4), num_atoms(2), pad(22), atoms(n*4)
    let num_atoms = properties.len() as u16;
    let reply_length = (num_atoms as u32 + 5) / 2; // 4-byte units after header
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
    _stream: &mut S,
    _header: &[u8],
    data: &[u8],
    server: &Arc<Mutex<Server>>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    // Parse SetSelectionOwner request: owner(4), selection(4), time(4)
    if data.len() < 12 {
        log::warn!("SetSelectionOwner request too short");
        return Ok(());
    }

    let owner = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
    let selection = u32::from_le_bytes([data[4], data[5], data[6], data[7]]);
    let time = u32::from_le_bytes([data[8], data[9], data[10], data[11]]);

    log::debug!(
        "SetSelectionOwner: owner=0x{:x}, selection=0x{:x}, time={}",
        owner,
        selection,
        time
    );

    let mut server = server.lock().unwrap();
    server.set_selection_owner(
        crate::protocol::Atom::new(selection),
        crate::protocol::Window::new(owner),
        time,
    );

    // No reply for SetSelectionOwner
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
    _stream: &mut S,
    _header: &[u8],
    data: &[u8],
    _server: &Arc<Mutex<Server>>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    // Parse ConvertSelection request: requestor(4), selection(4), target(4), property(4), time(4)
    if data.len() < 20 {
        log::warn!("ConvertSelection request too short");
        return Ok(());
    }

    let requestor = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
    let selection = u32::from_le_bytes([data[4], data[5], data[6], data[7]]);
    let target = u32::from_le_bytes([data[8], data[9], data[10], data[11]]);
    let property = u32::from_le_bytes([data[12], data[13], data[14], data[15]]);
    let time = u32::from_le_bytes([data[16], data[17], data[18], data[19]]);

    log::debug!(
        "ConvertSelection: requestor=0x{:x}, selection=0x{:x}, target=0x{:x}, property=0x{:x}, time={}",
        requestor,
        selection,
        target,
        property,
        time
    );

    // ConvertSelection has no reply - the selection owner should send a SelectionNotify event
    // For now, we just log the request without sending events
    // A full implementation would notify the selection owner and have it respond

    Ok(())
}

fn handle_send_event<S: Write>(
    _stream: &mut S,
    header: &[u8],
    data: &[u8],
    _server: &Arc<Mutex<Server>>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    // Parse SendEvent request: propagate(1 in header), destination(4), event-mask(4), event(32)
    if data.len() < 40 {
        log::warn!("SendEvent request too short");
        return Ok(());
    }

    let propagate = header[1] != 0;
    let destination = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
    let event_mask = u32::from_le_bytes([data[4], data[5], data[6], data[7]]);
    let event_code = data[8];

    log::debug!(
        "SendEvent: propagate={}, destination=0x{:x}, event_mask=0x{:x}, event_code={}",
        propagate,
        destination,
        event_mask,
        event_code
    );

    // For now, we just acknowledge the request without actually sending the event
    // A full implementation would forward the event to the destination window's client
    // This is commonly used for clipboard/selection protocols (SelectionNotify, etc.)

    Ok(())
}

fn handle_set_input_focus<S: Write>(
    _stream: &mut S,
    header: &[u8],
    data: &[u8],
    server: &Arc<Mutex<Server>>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    // Parse SetInputFocus request: revert_to(1 in header), focus(4), time(4)
    if data.len() < 8 {
        log::warn!("SetInputFocus request too short");
        return Ok(());
    }

    let revert_to = header[1];
    let focus = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
    let time = u32::from_le_bytes([data[4], data[5], data[6], data[7]]);

    log::debug!(
        "SetInputFocus: focus=0x{:x}, revert_to={}, time={}",
        focus,
        revert_to,
        time
    );

    let mut server = server.lock().unwrap();
    // Handle special focus values:
    // 0 = None (discard keyboard events)
    // 1 = PointerRoot (focus follows pointer)
    let focus_window = match focus {
        0 => crate::protocol::Window::NONE,
        1 => crate::protocol::Window::new(1), // PointerRoot → use root
        _ => crate::protocol::Window::new(focus),
    };
    server.set_input_focus(focus_window, revert_to);

    // No reply for SetInputFocus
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

    let _exposures = header[1] != 0;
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
        _exposures
    );

    let mut server = server.lock().unwrap();
    server.clear_area(crate::protocol::Window::new(window), x, y, width, height)?;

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
) -> Result<(), Box<dyn Error + Send + Sync>> {
    // Parse QueryPointer request: window(4)
    if data.len() < 4 {
        log::warn!("QueryPointer request too short");
        return Ok(());
    }

    let window = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
    log::debug!("QueryPointer: window=0x{:x}", window);

    // Get the sequence number from header
    let sequence = u16::from_le_bytes([header[2], header[3]]);

    let server = server.lock().unwrap();
    let root = server.root_window();
    let (pointer_x, pointer_y, pointer_window) = server.get_pointer_position();

    // Compute window-local coordinates
    let win = crate::protocol::Window::new(window);
    let (win_x, win_y) = if win == root {
        (pointer_x, pointer_y)
    } else {
        // Translate root coords to window-local coords
        let (_, _, child) = server.translate_coordinates(root, win, pointer_x, pointer_y);
        let _ = child;
        let (dx, dy, _) = server.translate_coordinates(root, win, pointer_x, pointer_y);
        (dx, dy)
    };

    // Find child of queried window that contains the pointer
    let child = if pointer_window == win {
        crate::protocol::Window::NONE
    } else {
        // Check if pointer_window is a child of the queried window
        server
            .get_children(win)
            .into_iter()
            .find(|&c| c == pointer_window)
            .unwrap_or(crate::protocol::Window::NONE)
    };

    let encoder =
        crate::protocol::encoder::ProtocolEncoder::new(crate::protocol::ByteOrder::LSBFirst);
    let reply = encoder.encode_query_pointer_reply(
        sequence, true,      // same_screen
        root,      // root
        child,     // child
        pointer_x, // root_x
        pointer_y, // root_y
        win_x,     // win_x
        win_y,     // win_y
        0,         // mask (no buttons pressed)
    );

    stream.write_all(&reply)?;

    Ok(())
}

fn handle_get_motion_events<S: Write>(
    stream: &mut S,
    header: &[u8],
    data: &[u8],
    _server: &Arc<Mutex<Server>>,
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
    // Parse TranslateCoordinates request: src_window(4), dst_window(4), src_x(2), src_y(2)
    if data.len() < 12 {
        log::warn!("TranslateCoordinates request too short");
        return Ok(());
    }

    let src_window = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
    let dst_window = u32::from_le_bytes([data[4], data[5], data[6], data[7]]);
    let src_x = i16::from_le_bytes([data[8], data[9]]);
    let src_y = i16::from_le_bytes([data[10], data[11]]);

    log::debug!(
        "TranslateCoordinates: src=0x{:x}, dst=0x{:x}, ({},{})",
        src_window,
        dst_window,
        src_x,
        src_y
    );

    // Get the sequence number from header
    let sequence = u16::from_le_bytes([header[2], header[3]]);

    let server = server.lock().unwrap();

    let src_win = crate::protocol::Window::new(src_window);
    let dst_win = crate::protocol::Window::new(dst_window);
    let (dst_x, dst_y, child) = server.translate_coordinates(src_win, dst_win, src_x, src_y);

    let encoder =
        crate::protocol::encoder::ProtocolEncoder::new(crate::protocol::ByteOrder::LSBFirst);
    let reply = encoder.encode_translate_coordinates_reply(
        sequence, true,  // same_screen
        child, // child
        dst_x, // dst_x
        dst_y, // dst_y
    );

    stream.write_all(&reply)?;

    Ok(())
}

fn handle_query_keymap<S: Write>(
    stream: &mut S,
    header: &[u8],
    _data: &[u8],
    _server: &Arc<Mutex<Server>>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    log::debug!("QueryKeymap");

    // Get the sequence number from header
    let sequence = u16::from_le_bytes([header[2], header[3]]);

    // Return empty keymap (no keys pressed)
    let keys = [0u8; 32];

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
    _server: &Arc<Mutex<Server>>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    // Parse GrabPointer request
    if data.len() < 20 {
        log::warn!("GrabPointer request too short");
        return Ok(());
    }

    let owner_events = header[1] != 0;
    let grab_window = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
    let event_mask = u16::from_le_bytes([data[4], data[5]]);

    log::debug!(
        "GrabPointer: window=0x{:x}, owner_events={}, event_mask=0x{:x}",
        grab_window,
        owner_events,
        event_mask
    );

    // Get the sequence number from header
    let sequence = u16::from_le_bytes([header[2], header[3]]);

    // Return Success (0)
    let encoder =
        crate::protocol::encoder::ProtocolEncoder::new(crate::protocol::ByteOrder::LSBFirst);
    let reply = encoder.encode_grab_pointer_reply(sequence, 0); // Success

    stream.write_all(&reply)?;

    Ok(())
}

fn handle_ungrab_pointer<S: Write>(
    _stream: &mut S,
    _header: &[u8],
    data: &[u8],
    _server: &Arc<Mutex<Server>>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    // Parse UngrabPointer request: time(4)
    let time = if data.len() >= 4 {
        u32::from_le_bytes([data[0], data[1], data[2], data[3]])
    } else {
        0
    };

    log::debug!("UngrabPointer: time={}", time);

    // No reply for UngrabPointer
    Ok(())
}

fn handle_grab_button<S: Write>(
    _stream: &mut S,
    _header: &[u8],
    data: &[u8],
    _server: &Arc<Mutex<Server>>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    if data.len() < 20 {
        log::warn!("GrabButton request too short");
        return Ok(());
    }

    let grab_window = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
    let button = data[10];

    log::debug!("GrabButton: window=0x{:x}, button={}", grab_window, button);

    // No reply for GrabButton
    Ok(())
}

fn handle_ungrab_button<S: Write>(
    _stream: &mut S,
    header: &[u8],
    data: &[u8],
    _server: &Arc<Mutex<Server>>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    let button = header[1];
    let grab_window = if data.len() >= 4 {
        u32::from_le_bytes([data[0], data[1], data[2], data[3]])
    } else {
        0
    };

    log::debug!(
        "UngrabButton: button={}, window=0x{:x}",
        button,
        grab_window
    );

    // No reply for UngrabButton
    Ok(())
}

fn handle_grab_keyboard<S: Write>(
    stream: &mut S,
    header: &[u8],
    data: &[u8],
    _server: &Arc<Mutex<Server>>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    // Parse GrabKeyboard request
    if data.len() < 12 {
        log::warn!("GrabKeyboard request too short");
        return Ok(());
    }

    let owner_events = header[1] != 0;
    let grab_window = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);

    log::debug!(
        "GrabKeyboard: window=0x{:x}, owner_events={}",
        grab_window,
        owner_events
    );

    // Get the sequence number from header
    let sequence = u16::from_le_bytes([header[2], header[3]]);

    // Return Success (0)
    let encoder =
        crate::protocol::encoder::ProtocolEncoder::new(crate::protocol::ByteOrder::LSBFirst);
    let reply = encoder.encode_grab_keyboard_reply(sequence, 0); // Success

    stream.write_all(&reply)?;

    Ok(())
}

fn handle_ungrab_keyboard<S: Write>(
    _stream: &mut S,
    _header: &[u8],
    data: &[u8],
    _server: &Arc<Mutex<Server>>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    // Parse UngrabKeyboard request: time(4)
    let time = if data.len() >= 4 {
        u32::from_le_bytes([data[0], data[1], data[2], data[3]])
    } else {
        0
    };

    log::debug!("UngrabKeyboard: time={}", time);

    // No reply for UngrabKeyboard
    Ok(())
}

fn handle_allow_events<S: Write>(
    _stream: &mut S,
    header: &[u8],
    data: &[u8],
    _server: &Arc<Mutex<Server>>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    // Parse AllowEvents request: mode(1 in header), time(4)
    let mode = header[1];
    let time = if data.len() >= 4 {
        u32::from_le_bytes([data[0], data[1], data[2], data[3]])
    } else {
        0
    };

    let mode_str = match mode {
        0 => "AsyncPointer",
        1 => "SyncPointer",
        2 => "ReplayPointer",
        3 => "AsyncKeyboard",
        4 => "SyncKeyboard",
        5 => "ReplayKeyboard",
        6 => "AsyncBoth",
        7 => "SyncBoth",
        _ => "Unknown",
    };

    log::debug!("AllowEvents: mode={} ({}), time={}", mode, mode_str, time);

    // No reply for AllowEvents
    // This releases frozen events from grab operations
    Ok(())
}

fn handle_grab_key<S: Write>(
    _stream: &mut S,
    header: &[u8],
    data: &[u8],
    _server: &Arc<Mutex<Server>>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    // Parse GrabKey request: owner_events(1 in header), grab_window(4), modifiers(2), key(1), pointer_mode(1), keyboard_mode(1)
    if data.len() < 8 {
        log::warn!("GrabKey request too short");
        return Ok(());
    }

    let owner_events = header[1] != 0;
    let grab_window = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
    let modifiers = u16::from_le_bytes([data[4], data[5]]);
    let key = data[6];
    let pointer_mode = data[7];
    let keyboard_mode = if data.len() > 8 { data[8] } else { 0 };

    log::debug!(
        "GrabKey: owner_events={}, grab_window=0x{:x}, modifiers=0x{:x}, key={}, pointer_mode={}, keyboard_mode={}",
        owner_events,
        grab_window,
        modifiers,
        key,
        pointer_mode,
        keyboard_mode
    );

    // No reply for GrabKey
    // A full implementation would register this key grab
    Ok(())
}

fn handle_ungrab_key<S: Write>(
    _stream: &mut S,
    _header: &[u8],
    data: &[u8],
    _server: &Arc<Mutex<Server>>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    // Parse UngrabKey request: key(1 in header), grab_window(4), modifiers(2)
    if data.len() < 6 {
        log::warn!("UngrabKey request too short");
        return Ok(());
    }

    let grab_window = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
    let modifiers = u16::from_le_bytes([data[4], data[5]]);

    log::debug!(
        "UngrabKey: grab_window=0x{:x}, modifiers=0x{:x}",
        grab_window,
        modifiers
    );

    // No reply for UngrabKey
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
    _server: &Arc<Mutex<Server>>,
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

    // For TrueColor, colormap creation is essentially a no-op
    // No reply for CreateColormap
    Ok(())
}

fn handle_free_colormap<S: Write>(
    _stream: &mut S,
    _header: &[u8],
    data: &[u8],
    _server: &Arc<Mutex<Server>>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    // Parse FreeColormap request: cmap(4)
    if data.len() < 4 {
        log::warn!("FreeColormap request too short");
        return Ok(());
    }

    let cmap = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
    log::debug!("FreeColormap: cmap=0x{:x}", cmap);

    // For TrueColor, this is a no-op
    // No reply for FreeColormap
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
    _stream: &mut S,
    header: &[u8],
    data: &[u8],
    _server: &Arc<Mutex<Server>>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    // Parse ChangeKeyboardMapping request: keycode_count(1 in header), first_keycode(1), keysyms_per_keycode(1)
    if data.len() < 2 {
        log::warn!("ChangeKeyboardMapping request too short");
        return Ok(());
    }

    let keycode_count = header[1];
    let first_keycode = data[0];
    let keysyms_per_keycode = data[1];

    log::debug!(
        "ChangeKeyboardMapping: keycode_count={}, first_keycode={}, keysyms_per_keycode={}",
        keycode_count,
        first_keycode,
        keysyms_per_keycode
    );

    // No reply for ChangeKeyboardMapping
    // This would normally update the keyboard mapping table
    Ok(())
}

/// Map macOS keycode (after +8 offset) to X11 keysym
/// macOS keycodes are not sequential - this provides the correct mapping
fn macos_keycode_to_keysym(keycode: u8) -> u32 {
    // macOS keycode + 8 = our keycode, so subtract 8 to get macOS keycode
    let mac_keycode = keycode.saturating_sub(8);

    // macOS virtual key codes to X11 keysyms
    // Reference: Carbon/HIToolbox/Events.h (kVK_* constants)
    match mac_keycode {
        // Letters (QWERTY layout)
        0 => 0x61,  // kVK_ANSI_A -> 'a'
        1 => 0x73,  // kVK_ANSI_S -> 's'
        2 => 0x64,  // kVK_ANSI_D -> 'd'
        3 => 0x66,  // kVK_ANSI_F -> 'f'
        4 => 0x68,  // kVK_ANSI_H -> 'h'
        5 => 0x67,  // kVK_ANSI_G -> 'g'
        6 => 0x7a,  // kVK_ANSI_Z -> 'z'
        7 => 0x78,  // kVK_ANSI_X -> 'x'
        8 => 0x63,  // kVK_ANSI_C -> 'c'
        9 => 0x76,  // kVK_ANSI_V -> 'v'
        11 => 0x62, // kVK_ANSI_B -> 'b'
        12 => 0x71, // kVK_ANSI_Q -> 'q'
        13 => 0x77, // kVK_ANSI_W -> 'w'
        14 => 0x65, // kVK_ANSI_E -> 'e'
        15 => 0x72, // kVK_ANSI_R -> 'r'
        16 => 0x79, // kVK_ANSI_Y -> 'y'
        17 => 0x74, // kVK_ANSI_T -> 't'
        18 => 0x31, // kVK_ANSI_1 -> '1'
        19 => 0x32, // kVK_ANSI_2 -> '2'
        20 => 0x33, // kVK_ANSI_3 -> '3'
        21 => 0x34, // kVK_ANSI_4 -> '4'
        22 => 0x36, // kVK_ANSI_6 -> '6'
        23 => 0x35, // kVK_ANSI_5 -> '5'
        24 => 0x3d, // kVK_ANSI_Equal -> '='
        25 => 0x39, // kVK_ANSI_9 -> '9'
        26 => 0x37, // kVK_ANSI_7 -> '7'
        27 => 0x2d, // kVK_ANSI_Minus -> '-'
        28 => 0x38, // kVK_ANSI_8 -> '8'
        29 => 0x30, // kVK_ANSI_0 -> '0'
        30 => 0x5d, // kVK_ANSI_RightBracket -> ']'
        31 => 0x6f, // kVK_ANSI_O -> 'o'
        32 => 0x75, // kVK_ANSI_U -> 'u'
        33 => 0x5b, // kVK_ANSI_LeftBracket -> '['
        34 => 0x69, // kVK_ANSI_I -> 'i'
        35 => 0x70, // kVK_ANSI_P -> 'p'
        37 => 0x6c, // kVK_ANSI_L -> 'l'
        38 => 0x6a, // kVK_ANSI_J -> 'j'
        39 => 0x27, // kVK_ANSI_Quote -> '''
        40 => 0x6b, // kVK_ANSI_K -> 'k'
        41 => 0x3b, // kVK_ANSI_Semicolon -> ';'
        42 => 0x5c, // kVK_ANSI_Backslash -> '\'
        43 => 0x2c, // kVK_ANSI_Comma -> ','
        44 => 0x2f, // kVK_ANSI_Slash -> '/'
        45 => 0x6e, // kVK_ANSI_N -> 'n'
        46 => 0x6d, // kVK_ANSI_M -> 'm'
        47 => 0x2e, // kVK_ANSI_Period -> '.'
        50 => 0x60, // kVK_ANSI_Grave -> '`'

        // Special keys
        36 => 0xff0d, // kVK_Return -> XK_Return
        48 => 0xff09, // kVK_Tab -> XK_Tab
        49 => 0x20,   // kVK_Space -> ' '
        51 => 0xff08, // kVK_Delete (backspace) -> XK_BackSpace
        53 => 0xff1b, // kVK_Escape -> XK_Escape

        // Arrow keys
        123 => 0xff51, // kVK_LeftArrow -> XK_Left
        124 => 0xff53, // kVK_RightArrow -> XK_Right
        125 => 0xff54, // kVK_DownArrow -> XK_Down
        126 => 0xff52, // kVK_UpArrow -> XK_Up

        // Function keys
        122 => 0xffbe, // kVK_F1 -> XK_F1
        120 => 0xffbf, // kVK_F2 -> XK_F2
        99 => 0xffc0,  // kVK_F3 -> XK_F3
        118 => 0xffc1, // kVK_F4 -> XK_F4
        96 => 0xffc2,  // kVK_F5 -> XK_F5
        97 => 0xffc3,  // kVK_F6 -> XK_F6
        98 => 0xffc4,  // kVK_F7 -> XK_F7
        100 => 0xffc5, // kVK_F8 -> XK_F8
        101 => 0xffc6, // kVK_F9 -> XK_F9
        109 => 0xffc7, // kVK_F10 -> XK_F10
        103 => 0xffc8, // kVK_F11 -> XK_F11
        111 => 0xffc9, // kVK_F12 -> XK_F12

        // Modifier keys
        56 => 0xffe1, // kVK_Shift -> XK_Shift_L
        60 => 0xffe2, // kVK_RightShift -> XK_Shift_R
        58 => 0xffe9, // kVK_Option -> XK_Alt_L
        61 => 0xffea, // kVK_RightOption -> XK_Alt_R
        59 => 0xffe3, // kVK_Control -> XK_Control_L
        62 => 0xffe4, // kVK_RightControl -> XK_Control_R
        55 => 0xffeb, // kVK_Command -> XK_Super_L
        54 => 0xffec, // kVK_RightCommand -> XK_Super_R
        57 => 0xffe5, // kVK_CapsLock -> XK_Caps_Lock

        // Keypad
        65 => 0xffae, // kVK_ANSI_KeypadDecimal -> XK_KP_Decimal
        67 => 0xffaa, // kVK_ANSI_KeypadMultiply -> XK_KP_Multiply
        69 => 0xffab, // kVK_ANSI_KeypadPlus -> XK_KP_Add
        71 => 0xff7f, // kVK_ANSI_KeypadClear -> XK_Num_Lock
        75 => 0xffaf, // kVK_ANSI_KeypadDivide -> XK_KP_Divide
        76 => 0xff8d, // kVK_ANSI_KeypadEnter -> XK_KP_Enter
        78 => 0xffad, // kVK_ANSI_KeypadMinus -> XK_KP_Subtract
        81 => 0xffbd, // kVK_ANSI_KeypadEquals -> XK_KP_Equal
        82 => 0xffb0, // kVK_ANSI_Keypad0 -> XK_KP_0
        83 => 0xffb1, // kVK_ANSI_Keypad1 -> XK_KP_1
        84 => 0xffb2, // kVK_ANSI_Keypad2 -> XK_KP_2
        85 => 0xffb3, // kVK_ANSI_Keypad3 -> XK_KP_3
        86 => 0xffb4, // kVK_ANSI_Keypad4 -> XK_KP_4
        87 => 0xffb5, // kVK_ANSI_Keypad5 -> XK_KP_5
        88 => 0xffb6, // kVK_ANSI_Keypad6 -> XK_KP_6
        89 => 0xffb7, // kVK_ANSI_Keypad7 -> XK_KP_7
        91 => 0xffb8, // kVK_ANSI_Keypad8 -> XK_KP_8
        92 => 0xffb9, // kVK_ANSI_Keypad9 -> XK_KP_9

        // Navigation keys
        115 => 0xff50, // kVK_Home -> XK_Home
        116 => 0xff55, // kVK_PageUp -> XK_Page_Up
        117 => 0xffff, // kVK_ForwardDelete -> XK_Delete
        119 => 0xff57, // kVK_End -> XK_End
        121 => 0xff56, // kVK_PageDown -> XK_Page_Down

        // Unknown key
        _ => 0, // NoSymbol
    }
}

fn handle_get_keyboard_mapping<S: Write>(
    stream: &mut S,
    header: &[u8],
    data: &[u8],
    _server: &Arc<Mutex<Server>>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    // Parse GetKeyboardMapping request: first_keycode(1), count(1)
    if data.len() < 2 {
        log::warn!("GetKeyboardMapping request too short");
        return Ok(());
    }

    let first_keycode = data[0];
    let count = data[1];

    log::debug!(
        "GetKeyboardMapping: first_keycode={}, count={}",
        first_keycode,
        count
    );

    // Get the sequence number from header
    let sequence = u16::from_le_bytes([header[2], header[3]]);

    // Return keyboard mapping with 2 keysyms per keycode (normal + shifted)
    let keysyms_per_keycode = 2u8;
    let n_keysyms = (count as usize) * (keysyms_per_keycode as usize);
    let reply_length = n_keysyms; // in 4-byte units (each keysym is 4 bytes)

    // Reply header: reply(1), keysyms_per_keycode(1), sequence(2), length(4)
    let mut reply = vec![0u8; 32 + n_keysyms * 4];
    reply[0] = 1; // Reply
    reply[1] = keysyms_per_keycode;
    reply[2..4].copy_from_slice(&sequence.to_le_bytes());
    reply[4..8].copy_from_slice(&(reply_length as u32).to_le_bytes());

    // Fill in keysyms using macOS keycode mapping
    for i in 0..count as usize {
        let keycode = (first_keycode as usize + i) as u8;
        let keysym = macos_keycode_to_keysym(keycode);

        // Calculate shifted keysym for letters and some symbols
        let shifted_keysym = match keysym {
            // Lowercase letters -> uppercase
            0x61..=0x7a => keysym - 0x20, // 'a'-'z' -> 'A'-'Z'
            // Number row shifted symbols
            0x31 => 0x21, // '1' -> '!'
            0x32 => 0x40, // '2' -> '@'
            0x33 => 0x23, // '3' -> '#'
            0x34 => 0x24, // '4' -> '$'
            0x35 => 0x25, // '5' -> '%'
            0x36 => 0x5e, // '6' -> '^'
            0x37 => 0x26, // '7' -> '&'
            0x38 => 0x2a, // '8' -> '*'
            0x39 => 0x28, // '9' -> '('
            0x30 => 0x29, // '0' -> ')'
            0x2d => 0x5f, // '-' -> '_'
            0x3d => 0x2b, // '=' -> '+'
            0x5b => 0x7b, // '[' -> '{'
            0x5d => 0x7d, // ']' -> '}'
            0x5c => 0x7c, // '\' -> '|'
            0x3b => 0x3a, // ';' -> ':'
            0x27 => 0x22, // ''' -> '"'
            0x60 => 0x7e, // '`' -> '~'
            0x2c => 0x3c, // ',' -> '<'
            0x2e => 0x3e, // '.' -> '>'
            0x2f => 0x3f, // '/' -> '?'
            // For other keys, shifted is the same
            _ => keysym,
        };

        let offset = 32 + i * 8; // 2 keysyms * 4 bytes each
        reply[offset..offset + 4].copy_from_slice(&keysym.to_le_bytes());
        reply[offset + 4..offset + 8].copy_from_slice(&shifted_keysym.to_le_bytes());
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
    _server: &Arc<Mutex<Server>>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    if data.len() < 10 {
        log::warn!("ChangeActivePointerGrab request too short");
        return Ok(());
    }
    let cursor = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
    let time = u32::from_le_bytes([data[4], data[5], data[6], data[7]]);
    let event_mask = u16::from_le_bytes([data[8], data[9]]);
    log::debug!(
        "ChangeActivePointerGrab: cursor=0x{:x}, time={}, event_mask=0x{:x}",
        cursor,
        time,
        event_mask
    );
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
    _stream: &mut S,
    _header: &[u8],
    data: &[u8],
    _server: &Arc<Mutex<Server>>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    if data.len() < 24 {
        log::warn!("CopyPlane request too short");
        return Ok(());
    }
    let src = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
    let dst = u32::from_le_bytes([data[4], data[5], data[6], data[7]]);
    let gc = u32::from_le_bytes([data[8], data[9], data[10], data[11]]);
    let bit_plane = u32::from_le_bytes([data[20], data[21], data[22], data[23]]);
    log::debug!(
        "CopyPlane: src=0x{:x}, dst=0x{:x}, gc=0x{:x}, bit_plane=0x{:x}",
        src,
        dst,
        gc,
        bit_plane
    );
    Ok(())
}

fn handle_copy_colormap_and_free<S: Write>(
    _stream: &mut S,
    _header: &[u8],
    data: &[u8],
    _server: &Arc<Mutex<Server>>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    if data.len() < 8 {
        return Ok(());
    }
    let mid = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
    let src = u32::from_le_bytes([data[4], data[5], data[6], data[7]]);
    log::debug!("CopyColormapAndFree: mid=0x{:x}, src=0x{:x}", mid, src);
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
    _server: &Arc<Mutex<Server>>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    if data.len() < 8 {
        return Ok(());
    }
    let name_len = u16::from_le_bytes([data[4], data[5]]) as usize;
    let name = if data.len() >= 8 + name_len {
        String::from_utf8_lossy(&data[8..8 + name_len]).to_lowercase()
    } else {
        return Ok(());
    };
    log::debug!("LookupColor: name={}", name);
    let sequence = u16::from_le_bytes([header[2], header[3]]);
    let (r, g, b): (u16, u16, u16) = match name.as_str() {
        "black" => (0, 0, 0),
        "white" => (65535, 65535, 65535),
        "red" => (65535, 0, 0),
        "green" => (0, 65535, 0),
        "blue" => (0, 0, 65535),
        "yellow" => (65535, 65535, 0),
        "cyan" | "aqua" => (0, 65535, 65535),
        "magenta" | "fuchsia" => (65535, 0, 65535),
        "gray" | "grey" => (32896, 32896, 32896),
        _ => {
            let mut error = vec![0u8; 32];
            error[0] = 0;
            error[1] = 15;
            error[2..4].copy_from_slice(&sequence.to_le_bytes());
            stream.write_all(&error)?;
            return Ok(());
        }
    };
    let mut reply = vec![0u8; 32];
    reply[0] = 1;
    reply[2..4].copy_from_slice(&sequence.to_le_bytes());
    reply[8..10].copy_from_slice(&r.to_le_bytes());
    reply[10..12].copy_from_slice(&g.to_le_bytes());
    reply[12..14].copy_from_slice(&b.to_le_bytes());
    reply[14..16].copy_from_slice(&r.to_le_bytes());
    reply[16..18].copy_from_slice(&g.to_le_bytes());
    reply[18..20].copy_from_slice(&b.to_le_bytes());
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
    _stream: &mut S,
    header: &[u8],
    _data: &[u8],
    _server: &Arc<Mutex<Server>>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    let mode = header[1];
    log::debug!("SetCloseDownMode: mode={}", mode);
    Ok(())
}

fn handle_kill_client<S: Write>(
    _stream: &mut S,
    _header: &[u8],
    data: &[u8],
    _server: &Arc<Mutex<Server>>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    if data.len() < 4 {
        return Ok(());
    }
    let resource = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
    log::debug!("KillClient: resource=0x{:x}", resource);
    Ok(())
}

fn handle_rotate_properties<S: Write>(
    _stream: &mut S,
    _header: &[u8],
    data: &[u8],
    _server: &Arc<Mutex<Server>>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    if data.len() < 8 {
        return Ok(());
    }
    let window = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
    let n_props = u16::from_le_bytes([data[4], data[5]]);
    let delta = i16::from_le_bytes([data[6], data[7]]);
    log::debug!(
        "RotateProperties: window=0x{:x}, n={}, delta={}",
        window,
        n_props,
        delta
    );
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
    _data: &[u8],
    _server: &Arc<Mutex<Server>>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    let keycodes_per_mod = header[1];
    log::debug!(
        "SetModifierMapping: keycodes_per_modifier={}",
        keycodes_per_mod
    );
    let sequence = u16::from_le_bytes([header[2], header[3]]);
    let mut reply = vec![0u8; 32];
    reply[0] = 1;
    reply[1] = 0;
    reply[2..4].copy_from_slice(&sequence.to_le_bytes());
    stream.write_all(&reply)?;
    Ok(())
}

fn handle_get_modifier_mapping<S: Write>(
    stream: &mut S,
    header: &[u8],
    _data: &[u8],
    _server: &Arc<Mutex<Server>>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    log::debug!("GetModifierMapping");
    let sequence = u16::from_le_bytes([header[2], header[3]]);
    let mut reply = vec![0u8; 48];
    reply[0] = 1;
    reply[1] = 2;
    reply[2..4].copy_from_slice(&sequence.to_le_bytes());
    reply[4..8].copy_from_slice(&4u32.to_le_bytes());
    reply[32] = 50;
    reply[33] = 62;
    reply[34] = 66;
    reply[35] = 0;
    reply[36] = 37;
    reply[37] = 105;
    reply[38] = 64;
    reply[39] = 108;
    reply[40] = 77;
    reply[41] = 0;
    reply[42] = 0;
    reply[43] = 0;
    reply[44] = 133;
    reply[45] = 134;
    reply[46] = 0;
    reply[47] = 0;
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
