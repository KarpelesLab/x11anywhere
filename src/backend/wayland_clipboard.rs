//! Clipboard bridge of the Wayland backend.
//!
//! CLIPBOARD maps to the wl_data_device selection, PRIMARY to the
//! zwp_primary_selection_v1 selection when the compositor offers it.
//! Setting text creates a data source (served from memory, written to the
//! receiving client's pipe on a helper thread); reading receives the current
//! selection offer through a pipe. A lazy offer creates the source without
//! text: the pipes of `send` requests are kept and reported as
//! `BackendEvent::ClipboardRequest`, then written when the server provides
//! the text. Our sources also offer a private marker
//! MIME type, so selection events for our own sources are not reported as
//! native changes. Compositors only send selection events to the client
//! with keyboard focus, so native changes are seen when one of our windows
//! is focused.

use super::{BackendEvent, BackendResult, ClipboardSelection, WaylandBackend, WlState};
use std::io::Write;
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd};
use std::sync::Mutex;
use std::time::{Duration, Instant};
use wayland_client::globals::GlobalList;
use wayland_client::protocol::{
    wl_data_device, wl_data_device_manager, wl_data_offer, wl_data_source,
};
use wayland_client::{event_created_child, Connection, Dispatch, Proxy, QueueHandle};
use wayland_protocols::wp::primary_selection::zv1::client::{
    zwp_primary_selection_device_manager_v1 as primary_manager,
    zwp_primary_selection_device_v1 as primary_device,
    zwp_primary_selection_offer_v1 as primary_offer,
    zwp_primary_selection_source_v1 as primary_source,
};

/// Private MIME type offered by our own sources
const MARKER_MIME: &str = "application/x-x11anywhere-selection";

/// MIME types offered for text, in order of preference when reading
const TEXT_MIMES: [&str; 5] = [
    "text/plain;charset=utf-8",
    "UTF8_STRING",
    "text/plain",
    "STRING",
    "TEXT",
];

/// How long to wait for the selection owner to send the data
const RECEIVE_TIMEOUT: Duration = Duration::from_secs(1);

/// MIME types announced for an offer
type OfferMimes = Mutex<Vec<String>>;

enum Offer {
    Data(wl_data_offer::WlDataOffer),
    Primary(primary_offer::ZwpPrimarySelectionOfferV1),
}

impl Offer {
    fn mimes(&self) -> Vec<String> {
        let data = match self {
            Offer::Data(o) => o.data::<OfferMimes>(),
            Offer::Primary(o) => o.data::<OfferMimes>(),
        };
        data.map(|m| m.lock().unwrap().clone()).unwrap_or_default()
    }

    fn receive(&self, mime: &str, fd: std::os::fd::BorrowedFd<'_>) {
        match self {
            Offer::Data(o) => o.receive(mime.to_string(), fd),
            Offer::Primary(o) => o.receive(mime.to_string(), fd),
        }
    }

    fn destroy(&self) {
        match self {
            Offer::Data(o) => o.destroy(),
            Offer::Primary(o) => o.destroy(),
        }
    }
}

enum Source {
    Data(wl_data_source::WlDataSource),
    Primary(primary_source::ZwpPrimarySelectionSourceV1),
}

impl Source {
    fn destroy(&self) {
        match self {
            Source::Data(s) => s.destroy(),
            Source::Primary(s) => s.destroy(),
        }
    }
}

/// One bridged selection
#[derive(Default)]
struct Selection {
    /// Current selection offer from the compositor
    offer: Option<Offer>,
    /// Our source and its text while we own the selection
    source: Option<Source>,
    text: Option<String>,
    /// Receiving pipes waiting for the text of a lazy source
    waiting: Vec<OwnedFd>,
}

/// Clipboard state of the Wayland backend
#[derive(Default)]
pub(super) struct WlClipboard {
    manager: Option<wl_data_device_manager::WlDataDeviceManager>,
    device: Option<wl_data_device::WlDataDevice>,
    primary_manager: Option<primary_manager::ZwpPrimarySelectionDeviceManagerV1>,
    primary_device: Option<primary_device::ZwpPrimarySelectionDeviceV1>,
    clipboard: Selection,
    primary: Selection,
    /// Latest keyboard input serial (for set_selection)
    pub(super) serial: u32,
}

impl WlClipboard {
    fn selection(&mut self, selection: ClipboardSelection) -> &mut Selection {
        match selection {
            ClipboardSelection::Clipboard => &mut self.clipboard,
            ClipboardSelection::Primary => &mut self.primary,
        }
    }

    /// A new selection offer (None = cleared) from the compositor
    fn set_offer(
        &mut self,
        selection: ClipboardSelection,
        offer: Option<Offer>,
        events: &mut std::collections::VecDeque<BackendEvent>,
    ) {
        let own = offer
            .as_ref()
            .is_some_and(|o| o.mimes().iter().any(|m| m == MARKER_MIME));
        let sel = self.selection(selection);
        if let Some(old) = sel.offer.take() {
            old.destroy();
        }
        sel.offer = offer;
        if !own {
            events.push_back(BackendEvent::ClipboardChanged { selection });
        }
    }

    /// Our source was replaced by another client's selection
    fn source_cancelled(
        &mut self,
        selection: ClipboardSelection,
        source_id: &wayland_client::backend::ObjectId,
    ) {
        let sel = self.selection(selection);
        let ours = match &sel.source {
            Some(Source::Data(s)) => s.id() == *source_id,
            Some(Source::Primary(s)) => s.id() == *source_id,
            None => false,
        };
        if ours {
            if let Some(source) = sel.source.take() {
                source.destroy();
            }
            sel.text = None;
            // Closing the pipes ends the transfers with no data
            sel.waiting.clear();
        }
    }

    /// Write our text to a requesting client's pipe; a lazy source without
    /// text yet keeps the pipe and asks the server for the text
    fn send(
        &mut self,
        selection: ClipboardSelection,
        fd: OwnedFd,
        events: &mut std::collections::VecDeque<BackendEvent>,
    ) {
        let sel = self.selection(selection);
        match &sel.text {
            Some(text) => write_async(text.clone(), fd),
            None => {
                sel.waiting.push(fd);
                if sel.waiting.len() == 1 {
                    events.push_back(BackendEvent::ClipboardRequest { selection });
                }
            }
        }
    }
}

/// Write `text` to a pipe on a helper thread, so a slow reader never
/// blocks the backend
fn write_async(text: String, fd: OwnedFd) {
    std::thread::spawn(move || {
        let mut file = std::fs::File::from(fd);
        let _ = file.write_all(text.as_bytes());
    });
}

/// Bind the data device managers and create the devices for `seat`
pub(super) fn bind(globals: &GlobalList, qh: &QueueHandle<WlState>, state: &mut WlState) {
    let manager: Option<wl_data_device_manager::WlDataDeviceManager> =
        globals.bind(qh, 1..=3, ()).ok();
    let primary: Option<primary_manager::ZwpPrimarySelectionDeviceManagerV1> =
        globals.bind(qh, 1..=1, ()).ok();
    if let Some(seat) = &state.seat {
        state.clipboard.device = manager.as_ref().map(|m| m.get_data_device(seat, qh, ()));
        state.clipboard.primary_device = primary.as_ref().map(|m| m.get_device(seat, qh, ()));
    }
    state.clipboard.manager = manager;
    state.clipboard.primary_manager = primary;
}

impl WaylandBackend {
    pub(super) fn clip_supported(&self, selection: ClipboardSelection) -> bool {
        match selection {
            ClipboardSelection::Clipboard => self.state.clipboard.device.is_some(),
            ClipboardSelection::Primary => self.state.clipboard.primary_device.is_some(),
        }
    }

    pub(super) fn clip_set_text(
        &mut self,
        selection: ClipboardSelection,
        text: &str,
    ) -> BackendResult<()> {
        self.clip_own(selection, Some(text.to_string()))
    }

    /// Lazy offer: our source without text
    pub(super) fn clip_offer(&mut self, selection: ClipboardSelection) -> BackendResult<bool> {
        if !self.clip_supported(selection) {
            return Ok(false);
        }
        self.clip_own(selection, None)?;
        Ok(true)
    }

    /// Text for our lazy source: write it to the waiting pipes
    pub(super) fn clip_provide(
        &mut self,
        selection: ClipboardSelection,
        text: Option<&str>,
    ) -> BackendResult<()> {
        let sel = self.state.clipboard.selection(selection);
        if sel.source.is_none() {
            return Ok(());
        }
        let waiting = std::mem::take(&mut sel.waiting);
        match text {
            Some(text) => {
                sel.text = Some(text.to_string());
                for fd in waiting {
                    write_async(text.to_string(), fd);
                }
            }
            // Dropping the pipes ends the transfers with no data
            None => drop(waiting),
        }
        Ok(())
    }

    /// Give up our lazy source if it never got text
    pub(super) fn clip_withdraw(&mut self, selection: ClipboardSelection) -> BackendResult<()> {
        let serial = self.state.clipboard.serial.max(self.state.pointer_serial);
        let clip = &mut self.state.clipboard;
        let sel = clip.selection(selection);
        if sel.source.is_none() || sel.text.is_some() {
            return Ok(());
        }
        sel.waiting.clear();
        if let Some(source) = sel.source.take() {
            source.destroy();
        }
        match selection {
            ClipboardSelection::Clipboard => {
                if let Some(device) = &clip.device {
                    device.set_selection(None, serial);
                }
            }
            ClipboardSelection::Primary => {
                if let Some(device) = &clip.primary_device {
                    device.set_selection(None, serial);
                }
            }
        }
        if let Some(conn) = &self.state.conn {
            let _ = conn.flush();
        }
        Ok(())
    }

    /// Make our source (with `text`, or lazy with None) the selection
    fn clip_own(
        &mut self,
        selection: ClipboardSelection,
        text: Option<String>,
    ) -> BackendResult<()> {
        let Some(qh) = self.state.qh.clone() else {
            return Err("Wayland backend not initialized".into());
        };
        let serial = self.state.clipboard.serial.max(self.state.pointer_serial);
        let clip = &mut self.state.clipboard;
        let source = match selection {
            ClipboardSelection::Clipboard => {
                let (Some(manager), Some(device)) = (&clip.manager, &clip.device) else {
                    return Ok(());
                };
                let source = manager.create_data_source(&qh, selection);
                for mime in TEXT_MIMES.iter().chain([&MARKER_MIME]) {
                    source.offer(mime.to_string());
                }
                device.set_selection(Some(&source), serial);
                Source::Data(source)
            }
            ClipboardSelection::Primary => {
                let (Some(manager), Some(device)) = (&clip.primary_manager, &clip.primary_device)
                else {
                    return Ok(());
                };
                let source = manager.create_source(&qh, selection);
                for mime in TEXT_MIMES.iter().chain([&MARKER_MIME]) {
                    source.offer(mime.to_string());
                }
                device.set_selection(Some(&source), serial);
                Source::Primary(source)
            }
        };
        let sel = clip.selection(selection);
        if let Some(old) = sel.source.replace(source) {
            old.destroy();
        }
        // Pipes waiting for an earlier source get no data
        sel.waiting.clear();
        sel.text = text;
        if let Some(conn) = &self.state.conn {
            let _ = conn.flush();
        }
        Ok(())
    }

    pub(super) fn clip_get_text(
        &mut self,
        selection: ClipboardSelection,
    ) -> BackendResult<Option<String>> {
        // Pick up selection events not dispatched yet
        let _ = self.pump();
        let sel = self.state.clipboard.selection(selection);
        if let Some(text) = &sel.text {
            return Ok(Some(text.clone()));
        }
        if sel.source.is_some() {
            // Our own lazy source: reading it would wait for ourselves
            return Ok(None);
        }
        let Some(offer) = &sel.offer else {
            return Ok(None);
        };
        let mimes = offer.mimes();
        let Some(mime) = TEXT_MIMES.iter().find(|m| mimes.iter().any(|o| o == *m)) else {
            return Ok(None);
        };
        let (read, write) = pipe()?;
        offer.receive(mime, write.as_fd());
        drop(write);
        if let Some(conn) = &self.state.conn {
            conn.flush()
                .map_err(|e| format!("Wayland flush failed: {}", e))?;
        }
        let data = read_all(&read, RECEIVE_TIMEOUT)?;
        Ok(Some(String::from_utf8_lossy(&data).into_owned()))
    }
}

/// A close-on-exec pipe; the read end is non-blocking
fn pipe() -> BackendResult<(OwnedFd, OwnedFd)> {
    let mut fds = [0; 2];
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
        return Err(format!("pipe2 failed: {}", std::io::Error::last_os_error()).into());
    }
    let (read, write) = unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };
    unsafe {
        let flags = libc::fcntl(read.as_raw_fd(), libc::F_GETFL);
        libc::fcntl(read.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK);
    }
    Ok((read, write))
}

/// Read until EOF or until `timeout` expires
fn read_all(fd: &OwnedFd, timeout: Duration) -> BackendResult<Vec<u8>> {
    let deadline = Instant::now() + timeout;
    let mut data = Vec::new();
    let mut buf = [0u8; 16384];
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            log::warn!("Wayland selection owner did not finish sending in time");
            return Ok(data);
        }
        let mut pfd = libc::pollfd {
            fd: fd.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let ready = unsafe { libc::poll(&mut pfd, 1, remaining.as_millis().max(1) as i32) };
        if ready < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err.into());
        }
        if ready == 0 {
            continue;
        }
        let n = unsafe { libc::read(fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
        if n == 0 {
            return Ok(data);
        }
        if n < 0 {
            let err = std::io::Error::last_os_error();
            if matches!(
                err.kind(),
                std::io::ErrorKind::Interrupted | std::io::ErrorKind::WouldBlock
            ) {
                continue;
            }
            return Err(err.into());
        }
        data.extend_from_slice(&buf[..n as usize]);
    }
}

impl Dispatch<wl_data_device_manager::WlDataDeviceManager, ()> for WlState {
    fn event(
        _: &mut Self,
        _: &wl_data_device_manager::WlDataDeviceManager,
        _: wl_data_device_manager::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_data_device::WlDataDevice, ()> for WlState {
    fn event(
        state: &mut Self,
        _: &wl_data_device::WlDataDevice,
        event: wl_data_device::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_data_device::Event::Selection { id } => {
                state.clipboard.set_offer(
                    ClipboardSelection::Clipboard,
                    id.map(Offer::Data),
                    &mut state.events,
                );
            }
            // Drag-and-drop offers are not used
            wl_data_device::Event::Enter {
                id: Some(offer), ..
            } => offer.destroy(),
            _ => {}
        }
    }

    event_created_child!(WlState, wl_data_device::WlDataDevice, [
        wl_data_device::EVT_DATA_OFFER_OPCODE => (wl_data_offer::WlDataOffer, OfferMimes::default()),
    ]);
}

impl Dispatch<wl_data_offer::WlDataOffer, OfferMimes> for WlState {
    fn event(
        _: &mut Self,
        _: &wl_data_offer::WlDataOffer,
        event: wl_data_offer::Event,
        mimes: &OfferMimes,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_data_offer::Event::Offer { mime_type } = event {
            mimes.lock().unwrap().push(mime_type);
        }
    }
}

impl Dispatch<wl_data_source::WlDataSource, ClipboardSelection> for WlState {
    fn event(
        state: &mut Self,
        source: &wl_data_source::WlDataSource,
        event: wl_data_source::Event,
        selection: &ClipboardSelection,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_data_source::Event::Send { fd, .. } => {
                state.clipboard.send(*selection, fd, &mut state.events)
            }
            wl_data_source::Event::Cancelled => {
                state.clipboard.source_cancelled(*selection, &source.id());
            }
            _ => {}
        }
    }
}

impl Dispatch<primary_manager::ZwpPrimarySelectionDeviceManagerV1, ()> for WlState {
    fn event(
        _: &mut Self,
        _: &primary_manager::ZwpPrimarySelectionDeviceManagerV1,
        _: primary_manager::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<primary_device::ZwpPrimarySelectionDeviceV1, ()> for WlState {
    fn event(
        state: &mut Self,
        _: &primary_device::ZwpPrimarySelectionDeviceV1,
        event: primary_device::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let primary_device::Event::Selection { id } = event {
            state.clipboard.set_offer(
                ClipboardSelection::Primary,
                id.map(Offer::Primary),
                &mut state.events,
            );
        }
    }

    event_created_child!(WlState, primary_device::ZwpPrimarySelectionDeviceV1, [
        primary_device::EVT_DATA_OFFER_OPCODE => (primary_offer::ZwpPrimarySelectionOfferV1, OfferMimes::default()),
    ]);
}

impl Dispatch<primary_offer::ZwpPrimarySelectionOfferV1, OfferMimes> for WlState {
    fn event(
        _: &mut Self,
        _: &primary_offer::ZwpPrimarySelectionOfferV1,
        event: primary_offer::Event,
        mimes: &OfferMimes,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let primary_offer::Event::Offer { mime_type } = event {
            mimes.lock().unwrap().push(mime_type);
        }
    }
}

impl Dispatch<primary_source::ZwpPrimarySelectionSourceV1, ClipboardSelection> for WlState {
    fn event(
        state: &mut Self,
        source: &primary_source::ZwpPrimarySelectionSourceV1,
        event: primary_source::Event,
        selection: &ClipboardSelection,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            primary_source::Event::Send { fd, .. } => {
                state.clipboard.send(*selection, fd, &mut state.events)
            }
            primary_source::Event::Cancelled => {
                state.clipboard.source_cancelled(*selection, &source.id());
            }
            _ => {}
        }
    }
}
