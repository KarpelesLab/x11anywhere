//! X11Anywhere - Main entry point
//!
//! A portable X11 server with modular backend support

use std::env;
use std::process;

// Internal modules
mod backend;
mod connection;
mod protocol;
mod resources;
mod security;
mod server;

use security::SecurityPolicy;

/// Server version
const VERSION: &str = env!("CARGO_PKG_VERSION");

fn print_usage() {
    println!("X11Anywhere v{}", VERSION);
    println!("A portable X11 server implementation");
    println!();
    println!("Usage: x11anywhere [OPTIONS]");
    println!();
    println!("Options:");
    println!("  -display <n>          Display number (default: 1)");
    println!("  -backend <type>       Backend type (x11, wayland, macos, windows)");
    println!("  -tcp                  Listen on TCP (port 6000 + display)");
    println!("  -unix                 Listen on Unix socket (default on Unix)");
    println!("  -security <level>     Security level: permissive, default, strict");
    println!("  -show-root            Show the root window contents behind the windows");
    println!("                        (X11 backend: an upstream desktop window)");
    println!("  -list-backends        List available backends");
    println!("  -h, --help            Show this help message");
    println!();
    println!("Examples:");
    println!("  x11anywhere -display 1 -backend x11");
    println!("  x11anywhere -display 2 -backend wayland -tcp");
    println!();
}

fn list_backends() {
    println!("Available backends on this platform:");
    let backends = backend::available_backends();
    if backends.is_empty() {
        println!("  (none available)");
        println!();
        println!(
            "Note: Backends are enabled by default but may not be available on this platform."
        );
    } else {
        for backend in backends {
            println!("  - {}", backend);
        }
        println!();
        println!("These backends are enabled by default for your platform.");
    }
    println!();
    println!("To build with specific backends only:");
    println!("  cargo build --no-default-features --features backend-x11");
    println!("  cargo build --no-default-features --features backend-wayland");
    println!();
    println!("Platform defaults:");
    println!("  - Linux/BSD: X11 + Wayland");
    println!("  - macOS: macOS native");
    println!("  - Windows: Windows native");
}

#[derive(Debug)]
struct Config {
    display: u16,
    backend_type: Option<String>,
    listen_tcp: bool,
    listen_unix: bool,
    security: SecurityPolicy,
    /// Show the root window contents natively (X11 backend)
    show_root: bool,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            display: 1,
            backend_type: None,
            #[cfg(unix)]
            listen_tcp: false,
            #[cfg(not(unix))]
            listen_tcp: true,
            #[cfg(unix)]
            listen_unix: true,
            #[cfg(not(unix))]
            listen_unix: false,
            security: SecurityPolicy::default(),
            show_root: false,
        }
    }
}

fn parse_args() -> Result<Config, String> {
    let mut config = Config::default();
    let args: Vec<String> = env::args().collect();
    let mut i = 1;

    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                print_usage();
                process::exit(0);
            }
            "-list-backends" => {
                list_backends();
                process::exit(0);
            }
            "-display" => {
                i += 1;
                if i >= args.len() {
                    return Err("Missing value for -display".to_string());
                }
                config.display = args[i]
                    .parse()
                    .map_err(|_| "Invalid display number".to_string())?;
            }
            "-backend" => {
                i += 1;
                if i >= args.len() {
                    return Err("Missing value for -backend".to_string());
                }
                config.backend_type = Some(args[i].clone());
            }
            "-tcp" => {
                config.listen_tcp = true;
            }
            "-unix" => {
                config.listen_unix = true;
            }
            "-show-root" => {
                config.show_root = true;
            }
            "-security" => {
                i += 1;
                if i >= args.len() {
                    return Err("Missing value for -security".to_string());
                }
                config.security = match args[i].as_str() {
                    "permissive" => SecurityPolicy::permissive(),
                    "default" => SecurityPolicy::default(),
                    "strict" => SecurityPolicy::strict(),
                    _ => return Err(format!("Invalid security level: {}", args[i])),
                };
            }
            arg => {
                return Err(format!("Unknown option: {}", arg));
            }
        }
        i += 1;
    }

    Ok(config)
}

fn auto_detect_backend() -> Option<String> {
    // Try to auto-detect the best backend for this platform
    let available = backend::available_backends();

    if available.is_empty() {
        return None;
    }

    // Platform-specific preferences
    #[cfg(target_os = "linux")]
    {
        // Check the actual session type to determine the best backend
        let session_type = std::env::var("XDG_SESSION_TYPE").unwrap_or_default();
        let wayland_display = std::env::var("WAYLAND_DISPLAY").ok();

        // If running under Wayland, prefer wayland backend
        if (session_type == "wayland" || wayland_display.is_some())
            && available.contains(&"wayland")
        {
            return Some("wayland".to_string());
        }

        // If running under X11 or unknown, prefer x11 backend
        if available.contains(&"x11") {
            return Some("x11".to_string());
        }

        // Fall back to wayland if x11 not available
        if available.contains(&"wayland") {
            return Some("wayland".to_string());
        }
    }

    #[cfg(target_os = "macos")]
    {
        if available.contains(&"macos") {
            return Some("macos".to_string());
        }
    }

    #[cfg(target_os = "windows")]
    {
        if available.contains(&"windows") {
            return Some("windows".to_string());
        }
    }

    // Fall back to first available
    available.first().map(|s| s.to_string())
}

/// Create the requested backend on Unix-like systems (X11 or Wayland)
#[cfg(all(unix, not(target_os = "macos")))]
fn create_unix_backend(backend_type: &str, show_root: bool) -> Box<dyn backend::Backend> {
    // (only the X11 backend shows the root)
    let _ = show_root;
    #[cfg(feature = "backend-wayland")]
    if backend_type == "wayland" {
        log::info!("Initializing Wayland backend");
        return Box::new(backend::wayland::WaylandBackend::new());
    }

    #[cfg(feature = "backend-x11")]
    if backend_type == "x11" {
        // X11 backend connects to an existing X server as specified by DISPLAY
        let target_display = env::var("DISPLAY").unwrap_or_else(|_| ":0".to_string());
        log::info!(
            "Initializing X11 backend, connecting to display {}",
            target_display
        );
        return Box::new(backend::x11::X11Backend::new(&target_display).with_show_root(show_root));
    }

    log::warn!(
        "Backend '{}' not supported here, using NullBackend",
        backend_type
    );
    Box::new(backend::null::NullBackend::new())
}

fn main() {
    // Initialize logger
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();

    // Parse command line arguments
    let config = match parse_args() {
        Ok(config) => config,
        Err(err) => {
            eprintln!("Error: {}", err);
            eprintln!();
            print_usage();
            process::exit(1);
        }
    };

    // Determine backend
    let backend_type = match config.backend_type {
        Some(ref b) => b.clone(),
        None => match auto_detect_backend() {
            Some(b) => {
                log::info!("Auto-detected backend: {}", b);
                b
            }
            None => {
                eprintln!("Error: No backends available!");
                eprintln!("Please compile with backend features enabled.");
                eprintln!();
                list_backends();
                process::exit(1);
            }
        },
    };

    // Validate backend is available
    let available = backend::available_backends();
    if !available.contains(&backend_type.as_str()) {
        eprintln!("Error: Backend '{}' is not available", backend_type);
        eprintln!();
        list_backends();
        process::exit(1);
    }

    log::info!("X11Anywhere v{}", VERSION);
    log::info!("Display: :{}", config.display);
    log::info!("Backend: {}", backend_type);
    log::info!("TCP listening: {}", config.listen_tcp);
    log::info!("Unix socket listening: {}", config.listen_unix);
    if config.show_root && backend_type != "x11" {
        log::warn!("-show-root is only supported by the X11 backend: ignored");
    }
    log::info!(
        "Security policy: window_isolation={}, global_selections={}",
        config.security.window_isolation,
        config.security.allow_global_selections
    );

    // Claim the display (lock file, sockets) before starting the backend,
    // so a display held by another server is refused right away; the
    // files are removed on exit (including on signals / console events)
    if let Err(e) = connection::display::install_exit_handlers() {
        log::warn!("Cannot install exit handlers: {}", e);
    }
    let listeners = match connection::display::claim_display(
        config.display,
        config.listen_tcp,
        config.listen_unix,
    ) {
        Ok(listeners) => listeners,
        Err(e) => {
            eprintln!("Error: {}", e);
            process::exit(1);
        }
    };

    // Initialize backend based on platform
    let backend: Box<dyn backend::Backend> = {
        #[cfg(all(feature = "backend-windows", target_os = "windows"))]
        {
            log::info!("Initializing Windows backend");
            Box::new(backend::windows::WindowsBackend::new())
        }

        #[cfg(all(feature = "backend-macos", target_os = "macos"))]
        {
            log::info!("Initializing macOS backend");
            Box::new(backend::macos::MacOSBackend::new())
        }

        #[cfg(all(unix, not(target_os = "macos")))]
        {
            create_unix_backend(&backend_type, config.show_root)
        }

        #[cfg(not(any(
            all(feature = "backend-windows", target_os = "windows"),
            all(feature = "backend-macos", target_os = "macos"),
            all(unix, not(target_os = "macos"))
        )))]
        {
            log::warn!("No backend available, using NullBackend");
            Box::new(backend::null::NullBackend::new())
        }
    };

    // Create server
    let server = match server::Server::new(backend) {
        Ok(mut s) => {
            s.set_security_policy(config.security.clone());
            s
        }
        Err(e) => {
            eprintln!("Error: Failed to initialize server: {}", e);
            process::exit(1);
        }
    };

    // Wrap server in Arc<Mutex<>> for thread-safe access
    let server = std::sync::Arc::new(std::sync::Mutex::new(server));

    // Accept clients on every listener in background threads
    if let Some(listener) = listeners.tcp {
        let tcp_server = std::sync::Arc::clone(&server);
        std::thread::spawn(move || server::listener::serve_tcp(listener, tcp_server));
    }

    #[cfg(unix)]
    for listener in listeners.unix {
        let unix_server = std::sync::Arc::clone(&server);
        std::thread::spawn(move || server::listener::serve_unix(listener, unix_server));
    }

    // Keep the main thread alive
    // On macOS, we need to run NSApplication.run() to process events properly
    // On other platforms, this just prevents the main thread from exiting
    #[cfg(target_os = "macos")]
    {
        extern "C" {
            fn macos_backend_run_app();
        }
        log::info!("Running macOS NSApplication event loop on main thread");
        unsafe {
            macos_backend_run_app();
        }
    }

    #[cfg(not(target_os = "macos"))]
    {
        // Keep polling the backend while no client is connected (client
        // threads poll it too), so it can serve native requests such as
        // clipboard pastes from native applications
        loop {
            std::thread::sleep(std::time::Duration::from_millis(50));
            server.lock().unwrap().poll_and_queue_events();
        }
    }
}
