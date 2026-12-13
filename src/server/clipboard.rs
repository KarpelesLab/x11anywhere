//! Native clipboard bridge
//!
//! Bridges the X11 CLIPBOARD selection (and PRIMARY where the backend has
//! an equivalent) with the native clipboard of the backend:
//!
//! - When a native application copies something, the backend reports
//!   `BackendEvent::ClipboardChanged`. The bridge then becomes the owner of
//!   the selection (the previous X owner receives SelectionClear) through a
//!   hidden server-internal window, and answers ConvertSelection itself for
//!   TARGETS, TIMESTAMP, UTF8_STRING, STRING, TEXT and text/plain
//!   (INCR for large data). The text is read from the native clipboard
//!   when a client asks for it.
//! - When an X client becomes the owner (once no pointer button is
//!   pressed, so a PRIMARY selection being dragged is exported once it is
//!   complete), the bridge offers the selection lazily when the backend
//!   supports promises (`Backend::clipboard_offer`): nothing is converted
//!   until a native application pastes. The backend then reports
//!   `BackendEvent::ClipboardRequest`, the bridge converts the selection
//!   from the X owner and answers with `Backend::clipboard_provide`; the
//!   text is kept for later pastes. Backends without promises get the text
//!   eagerly: the bridge converts the selection to UTF8_STRING (falling
//!   back to STRING) into its hidden window, like any requestor, and
//!   pushes it with `Backend::clipboard_set_text`.
//! - A lazily offered X owner may exit before anybody pasted. When it is
//!   likely to go away (the user closed its window natively) the text is
//!   fetched eagerly. Once the owner is gone, text already fetched is
//!   pushed to the native clipboard (and served to X clients by the
//!   bridge); otherwise the offer is withdrawn.
//!
//! Feedback loops are avoided twice: backends do not report changes made
//! by their own `clipboard_set_text`, and a reported change whose text is
//! what the bridge pushed while the X owner is still the owner is ignored.
//!
//! The bridge is enabled by `SecurityPolicy::clipboard_bridge` and only for
//! selections the backend supports (`Backend::clipboard_supported`).

use super::dispatch::{encode_selection_notify, encode_selection_request, event_code};
use super::{dispatch, PropertyValue, SelectionInfo, Server, WindowInfo};
use crate::backend::ClipboardSelection;
use crate::protocol::*;
use std::collections::HashMap;
use std::time::{Duration, Instant};

/// XID of the hidden server-internal window owning bridged selections and
/// receiving conversions from X owners (between the root window and the
/// server-allocated resource range, outside every client range)
pub const BRIDGE_WINDOW_ID: u32 = 0x101;

/// Data larger than this is sent with the INCR protocol (the advertised
/// maximum request length is 65535 4-byte units)
const INCR_THRESHOLD: usize = 65535 * 4 - 64;

/// Size of each INCR chunk
const INCR_CHUNK: usize = 64 * 1024;

/// An X owner that does not answer within this delay is given up on
const INBOUND_TIMEOUT: Duration = Duration::from_secs(10);

/// Pointer button bits of the core state mask (Button1Mask .. Button5Mask)
const BUTTON_MASK: u16 = 0x1F00;

/// A conversion from an X owner into the bridge window
#[derive(Debug)]
struct Inbound {
    /// Owner window and ownership time the conversion was asked from
    owner: Window,
    owner_time: u32,
    /// Property on the bridge window receiving the data
    property: Atom,
    /// Requested target (UTF8_STRING, then STRING)
    target: Atom,
    /// Data received so far by INCR (None = not an INCR transfer)
    incr: Option<(Atom, Vec<u8>)>,
    started: Instant,
}

/// A lazy offer of an X owner's selection on the native clipboard
#[derive(Debug)]
struct Offer {
    /// Owner window, ownership time and client the offer was made for
    owner: Window,
    owner_time: u32,
    client: u32,
    /// Text fetched from the owner (answers later requests and survives
    /// the owner)
    text: Option<String>,
    /// A native request waits for the text
    requested: bool,
}

/// An INCR transfer from the bridge to a requestor
#[derive(Debug)]
struct Outgoing {
    requestor: Window,
    property: Atom,
    type_: Atom,
    data: Vec<u8>,
    offset: usize,
}

/// State of the clipboard bridge
#[derive(Debug, Default)]
pub struct ClipboardBridge {
    /// The bridge window was looked at for initial native contents
    initialized: bool,
    /// Text last pushed to the native clipboard, per selection
    pushed: HashMap<ClipboardSelection, String>,
    /// Selections whose new X owner must be converted (waiting for the
    /// pointer buttons to be released)
    pending: Vec<ClipboardSelection>,
    /// Conversions in progress from X owners
    inbound: HashMap<ClipboardSelection, Inbound>,
    /// INCR transfers in progress to requestors
    outgoing: Vec<Outgoing>,
    /// Lazy offers made to the backend for X owners
    offers: HashMap<ClipboardSelection, Offer>,
}

/// Decode selection data of type `type_` to text
fn decode_text(type_: Atom, data: &[u8]) -> String {
    let end = data.iter().rposition(|&b| b != 0).map_or(0, |i| i + 1);
    let data = &data[..end];
    if type_ == Atom::STRING {
        data.iter().map(|&b| b as char).collect()
    } else {
        String::from_utf8_lossy(data).into_owned()
    }
}

/// Encode text as ISO Latin-1 (STRING); other characters become '?'
fn encode_latin1(text: &str) -> Vec<u8> {
    text.chars()
        .map(|c| if (c as u32) < 0x100 { c as u8 } else { b'?' })
        .collect()
}

impl Server {
    fn atom(&mut self, name: &str) -> Atom {
        self.intern_atom(name, false).unwrap_or(Atom::NONE)
    }

    fn bridge_window() -> Window {
        Window::new(BRIDGE_WINDOW_ID)
    }

    /// Whether `selection` is bridged with the native clipboard
    pub fn clipboard_bridged(&self, selection: ClipboardSelection) -> bool {
        self.security_policy.clipboard_bridge && self.backend.clipboard_supported(selection)
    }

    /// The bridged selection named by `atom`, if any
    fn bridged_selection(&self, atom: Atom) -> Option<ClipboardSelection> {
        let selection = if atom == Atom::PRIMARY {
            ClipboardSelection::Primary
        } else if self.atom_names.get("CLIPBOARD") == Some(&atom) {
            ClipboardSelection::Clipboard
        } else {
            return None;
        };
        self.clipboard_bridged(selection).then_some(selection)
    }

    fn selection_atom(&mut self, selection: ClipboardSelection) -> Atom {
        match selection {
            ClipboardSelection::Primary => Atom::PRIMARY,
            ClipboardSelection::Clipboard => self.atom("CLIPBOARD"),
        }
    }

    /// Create the hidden bridge window if needed (it is not part of the
    /// root's children, so QueryTree never lists it)
    fn ensure_bridge_window(&mut self) -> Window {
        let window = Self::bridge_window();
        if !self.window_info.contains_key(&window) {
            let mut info = WindowInfo::new(self.root_window, -1, -1, 1, 1, 0);
            info.class = WindowClass::InputOnly;
            self.window_info.insert(window, info);
        }
        window
    }

    /// Does the bridge own `selection` (an X11 selection atom)?
    fn bridge_owns(&self, selection: Atom) -> bool {
        self.selections
            .get(&selection)
            .is_some_and(|s| s.client == 0 && s.owner == Self::bridge_window())
    }

    /// Live X client owning `selection`, with its owner window and time
    fn x_owner(&self, selection: Atom) -> Option<SelectionInfo> {
        self.selections
            .get(&selection)
            .filter(|s| {
                s.owner != Window::NONE && s.client != 0 && self.live_clients.contains(&s.client)
            })
            .cloned()
    }

    /// Make the bridge the owner of a selection (SelectionClear to the
    /// previous X owner)
    fn bridge_take_ownership(&mut self, selection: ClipboardSelection) {
        let atom = self.selection_atom(selection);
        let window = self.ensure_bridge_window();
        let time = self.server_time();
        if let Some(prev) = self.x_owner(atom) {
            self.queue_event(
                prev.client,
                dispatch::encode_selection_clear(time, prev.owner, atom),
            );
        }
        self.selections.insert(
            atom,
            SelectionInfo {
                owner: window,
                time,
                client: 0,
            },
        );
        self.clipboard.inbound.remove(&selection);
        self.clipboard.pending.retain(|&s| s != selection);
        self.drop_offer(selection);
        log::debug!("Clipboard bridge owns {}", selection.atom_name());
    }

    /// The backend reported a change of the native clipboard
    pub(crate) fn clipboard_native_changed(&mut self, selection: ClipboardSelection) {
        if !self.clipboard_bridged(selection) {
            return;
        }
        let text = match self.backend.clipboard_get_text(selection) {
            Ok(text) => text,
            Err(e) => {
                log::warn!("Failed to read the native clipboard: {}", e);
                return;
            }
        };
        let atom = self.selection_atom(selection);
        if self.x_owner(atom).is_some() {
            // Echo of the text the bridge pushed for the current X owner
            if text.is_some() && text.as_ref() == self.clipboard.pushed.get(&selection) {
                return;
            }
            // A cleared native clipboard does not take ownership away
            if text.as_deref().is_none_or(str::is_empty) {
                return;
            }
        }
        self.clipboard.pushed.remove(&selection);
        if text.as_deref().is_none_or(str::is_empty) {
            if self.bridge_owns(atom) {
                self.selections.remove(&atom);
            }
            return;
        }
        self.bridge_take_ownership(selection);
    }

    /// An X client changed the owner of `selection` (SetSelectionOwner)
    pub(crate) fn clipboard_owner_changed(&mut self, selection: Atom) {
        let Some(selection) = self.bridged_selection(selection) else {
            return;
        };
        self.clipboard.inbound.remove(&selection);
        self.clipboard.pending.retain(|&s| s != selection);
        self.drop_offer(selection);
        let atom = self.selection_atom(selection);
        if self.x_owner(atom).is_some() {
            self.clipboard.pending.push(selection);
            self.clipboard_tick();
        }
    }

    /// Forget the lazy offer of `selection`, failing a pending native
    /// request
    fn drop_offer(&mut self, selection: ClipboardSelection) {
        if let Some(offer) = self.clipboard.offers.remove(&selection) {
            if offer.requested {
                self.provide(selection, None);
            }
        }
    }

    fn provide(&mut self, selection: ClipboardSelection, text: Option<&str>) {
        if let Err(e) = self.backend.clipboard_provide(selection, text) {
            log::warn!("Failed to provide the native clipboard data: {}", e);
        }
    }

    /// Offer the X owner's selection to the native clipboard: lazily when
    /// the backend supports it, otherwise by converting it now
    fn start_export(&mut self, selection: ClipboardSelection) {
        let atom = self.selection_atom(selection);
        let Some(owner) = self.x_owner(atom) else {
            return;
        };
        match self.backend.clipboard_offer(selection) {
            Ok(true) => {
                log::debug!(
                    "Clipboard bridge: {} offered lazily for window 0x{:x}",
                    selection.atom_name(),
                    owner.owner.id().get()
                );
                self.clipboard.pushed.remove(&selection);
                self.clipboard.offers.insert(
                    selection,
                    Offer {
                        owner: owner.owner,
                        owner_time: owner.time,
                        client: owner.client,
                        text: None,
                        requested: false,
                    },
                );
            }
            Ok(false) => self.start_inbound(selection),
            Err(e) => {
                log::warn!("Lazy clipboard offer failed ({}), copying eagerly", e);
                self.start_inbound(selection);
            }
        }
    }

    /// A native application wants the data of a lazily offered selection
    pub(crate) fn clipboard_native_request(&mut self, selection: ClipboardSelection) {
        if !self.clipboard_bridged(selection) {
            self.provide(selection, None);
            return;
        }
        let atom = self.selection_atom(selection);
        let Some(owner) = self.x_owner(atom) else {
            // Owner gone: text fetched earlier, if any
            let text = self
                .clipboard
                .offers
                .get(&selection)
                .and_then(|o| o.text.clone());
            self.provide(selection, text.as_deref());
            return;
        };
        let current = self
            .clipboard
            .offers
            .get(&selection)
            .is_some_and(|o| o.owner == owner.owner && o.owner_time == owner.time);
        if !current {
            // Request racing with an owner change: serve the current owner
            self.drop_offer(selection);
            self.clipboard.offers.insert(
                selection,
                Offer {
                    owner: owner.owner,
                    owner_time: owner.time,
                    client: owner.client,
                    text: None,
                    requested: false,
                },
            );
        }
        let Some(offer) = self.clipboard.offers.get_mut(&selection) else {
            return;
        };
        if let Some(text) = offer.text.clone() {
            self.provide(selection, Some(&text));
            return;
        }
        offer.requested = true;
        let converting = self
            .clipboard
            .inbound
            .get(&selection)
            .is_some_and(|i| i.owner == owner.owner);
        if !converting {
            self.start_inbound(selection);
        }
    }

    /// `client` is likely to exit soon (its window was closed natively):
    /// fetch the selections it offered lazily while it can still answer
    pub(crate) fn clipboard_owner_may_vanish(&mut self, client: u32) {
        let selections: Vec<ClipboardSelection> = self
            .clipboard
            .offers
            .iter()
            .filter(|(s, o)| {
                o.client == client && o.text.is_none() && !self.clipboard.inbound.contains_key(s)
            })
            .map(|(&s, _)| s)
            .collect();
        for selection in selections {
            log::debug!(
                "Clipboard bridge: fetching {} before its owner exits",
                selection.atom_name()
            );
            self.start_inbound(selection);
        }
    }

    /// A conversion from the X owner failed
    fn inbound_failed(&mut self, selection: ClipboardSelection) {
        self.clipboard.inbound.remove(&selection);
        if let Some(offer) = self.clipboard.offers.get_mut(&selection) {
            if std::mem::take(&mut offer.requested) {
                self.provide(selection, None);
            }
        }
    }

    /// Periodic work: initial native contents, conversions waiting for the
    /// pointer buttons, timeouts, ownership after an X owner went away
    pub(crate) fn clipboard_tick(&mut self) {
        if !self.security_policy.clipboard_bridge {
            return;
        }
        if !self.clipboard.initialized {
            self.clipboard.initialized = true;
            for selection in ClipboardSelection::ALL {
                if !self.clipboard_bridged(selection) {
                    continue;
                }
                let atom = self.selection_atom(selection);
                if self.x_owner(atom).is_none()
                    && matches!(self.backend.clipboard_get_text(selection),
                        Ok(Some(text)) if !text.is_empty())
                {
                    self.bridge_take_ownership(selection);
                }
            }
        }

        // The X owner of pushed text went away: the native clipboard still
        // holds it, so the bridge serves it to X clients from now on
        let orphaned: Vec<ClipboardSelection> = self
            .clipboard
            .pushed
            .keys()
            .copied()
            .filter(|&s| {
                let atom = match s {
                    ClipboardSelection::Primary => Some(Atom::PRIMARY),
                    ClipboardSelection::Clipboard => self.atom_names.get("CLIPBOARD").copied(),
                };
                atom.is_some_and(|a| self.x_owner(a).is_none() && !self.bridge_owns(a))
            })
            .collect();
        for selection in orphaned {
            self.bridge_take_ownership(selection);
        }

        // The X owner of a lazy offer went away
        let gone: Vec<ClipboardSelection> = self
            .clipboard
            .offers
            .iter()
            .filter(|(&s, o)| {
                let atom = match s {
                    ClipboardSelection::Primary => Some(Atom::PRIMARY),
                    ClipboardSelection::Clipboard => self.atom_names.get("CLIPBOARD").copied(),
                };
                atom.is_none_or(|a| self.x_owner(a).is_none_or(|x| x.owner != o.owner))
            })
            .map(|(&s, _)| s)
            .collect();
        for selection in gone {
            self.offer_orphaned(selection);
        }

        let now = Instant::now();
        let expired: Vec<ClipboardSelection> = self
            .clipboard
            .inbound
            .iter()
            .filter(|(_, i)| now.duration_since(i.started) >= INBOUND_TIMEOUT)
            .map(|(&s, _)| s)
            .collect();
        for selection in expired {
            self.inbound_failed(selection);
        }
        let windows = &self.window_info;
        self.clipboard
            .outgoing
            .retain(|o| windows.contains_key(&o.requestor));

        if self.pointer_state & BUTTON_MASK == 0 {
            for selection in std::mem::take(&mut self.clipboard.pending) {
                self.start_export(selection);
            }
        }
    }

    /// The owner of a lazy offer is gone: keep its text on the native
    /// clipboard if it was fetched, otherwise withdraw the offer
    fn offer_orphaned(&mut self, selection: ClipboardSelection) {
        let Some(offer) = self.clipboard.offers.remove(&selection) else {
            return;
        };
        if offer.requested {
            self.provide(selection, offer.text.as_deref());
        }
        let atom = self.selection_atom(selection);
        let Some(text) = offer.text.filter(|t| !t.is_empty()) else {
            log::debug!(
                "Clipboard bridge: owner of {} gone before a paste, offer withdrawn",
                selection.atom_name()
            );
            if let Err(e) = self.backend.clipboard_withdraw(selection) {
                log::warn!("Failed to withdraw the native clipboard offer: {}", e);
            }
            return;
        };
        if let Err(e) = self.backend.clipboard_set_text(selection, &text) {
            log::warn!("Failed to set the native clipboard: {}", e);
            return;
        }
        self.clipboard.pushed.insert(selection, text);
        // Another X client may own the selection by now
        if self.x_owner(atom).is_none() {
            self.bridge_take_ownership(selection);
        }
    }

    /// Ask the X owner of `selection` to convert it into the bridge window
    fn start_inbound(&mut self, selection: ClipboardSelection) {
        let atom = self.selection_atom(selection);
        let Some(owner) = self.x_owner(atom) else {
            return;
        };
        let target = self.atom("UTF8_STRING");
        let property = self.atom(match selection {
            ClipboardSelection::Clipboard => "_X11ANYWHERE_CLIPBOARD",
            ClipboardSelection::Primary => "_X11ANYWHERE_PRIMARY",
        });
        let window = self.ensure_bridge_window();
        if let Some(props) = self.properties.get_mut(&window) {
            props.remove(&property);
        }
        self.clipboard.inbound.insert(
            selection,
            Inbound {
                owner: owner.owner,
                owner_time: owner.time,
                property,
                target,
                incr: None,
                started: Instant::now(),
            },
        );
        self.request_inbound(selection);
    }

    fn request_inbound(&mut self, selection: ClipboardSelection) {
        let Some(inbound) = self.clipboard.inbound.get(&selection) else {
            return;
        };
        let (owner, time, target, property) = (
            inbound.owner,
            inbound.owner_time,
            inbound.target,
            inbound.property,
        );
        let atom = self.selection_atom(selection);
        let Some(info) = self.x_owner(atom).filter(|o| o.owner == owner) else {
            self.inbound_failed(selection);
            return;
        };
        let event =
            encode_selection_request(time, owner, Self::bridge_window(), atom, target, property);
        self.queue_event(info.client, event);
    }

    /// The selection data from the X owner is complete: push it to the
    /// native clipboard
    fn finish_inbound(&mut self, selection: ClipboardSelection, type_: Atom, data: &[u8]) {
        let owner = self.clipboard.inbound.remove(&selection).map(|i| i.owner);
        let text = decode_text(type_, data);
        if let Some(offer) = self
            .clipboard
            .offers
            .get_mut(&selection)
            .filter(|o| Some(o.owner) == owner)
        {
            // Lazy offer: answer the native request, keep the text
            offer.text = Some(text.clone());
            if std::mem::take(&mut offer.requested) {
                self.provide(selection, Some(&text));
            }
            return;
        }
        if text.is_empty() {
            return;
        }
        if self.clipboard.pushed.get(&selection) == Some(&text) {
            return;
        }
        log::debug!(
            "Clipboard bridge: pushing {} bytes of {} to the native clipboard",
            text.len(),
            selection.atom_name()
        );
        if let Err(e) = self.backend.clipboard_set_text(selection, &text) {
            log::warn!("Failed to set the native clipboard: {}", e);
            return;
        }
        self.clipboard.pushed.insert(selection, text);
    }

    fn take_bridge_property(&mut self, property: Atom) -> Option<PropertyValue> {
        let value = self
            .properties
            .get(&Self::bridge_window())?
            .get(&property)
            .cloned()?;
        self.delete_property(Self::bridge_window(), property);
        Some(value)
    }

    /// SendEvent aimed at the bridge window: the SelectionNotify of an X
    /// owner answering a conversion. Returns true if the event was consumed.
    pub(crate) fn clipboard_send_event(&mut self, dest: Window, event: &[u8; 32]) -> bool {
        if dest != Self::bridge_window() || !self.window_info.contains_key(&dest) {
            return false;
        }
        if event[0] & 0x7F != event_code::SELECTION_NOTIFY {
            return true;
        }
        let rd =
            |o: usize| u32::from_le_bytes([event[o], event[o + 1], event[o + 2], event[o + 3]]);
        let atom = Atom::new(rd(12));
        let target = Atom::new(rd(16));
        let property = Atom::new(rd(20));
        let Some(selection) = self.bridged_selection(atom) else {
            return true;
        };
        let Some(inbound) = self.clipboard.inbound.get(&selection) else {
            return true;
        };
        if inbound.target != target || inbound.incr.is_some() {
            return true;
        }
        if property == Atom::NONE {
            // Conversion refused: retry with STRING for older clients
            if target != Atom::STRING {
                if let Some(i) = self.clipboard.inbound.get_mut(&selection) {
                    i.target = Atom::STRING;
                }
                self.request_inbound(selection);
            } else {
                self.inbound_failed(selection);
            }
            return true;
        }
        let Some(value) = self.take_bridge_property(property) else {
            self.inbound_failed(selection);
            return true;
        };
        if value.type_ == self.atom("INCR") {
            // Deleting the property (done above) asks for the first chunk
            if let Some(i) = self.clipboard.inbound.get_mut(&selection) {
                i.property = property;
                i.incr = Some((Atom::NONE, Vec::new()));
            }
            return true;
        }
        self.finish_inbound(selection, value.type_, &value.data);
        true
    }

    /// A property changed: drive INCR transfers in both directions.
    /// Called after the PropertyNotify was delivered.
    pub(crate) fn clipboard_property_notify(&mut self, window: Window, atom: Atom, state: u8) {
        if state == dispatch::PROPERTY_NEW_VALUE && window == Self::bridge_window() {
            let selection = self
                .clipboard
                .inbound
                .iter()
                .find(|(_, i)| i.property == atom && i.incr.is_some())
                .map(|(&s, _)| s);
            let Some(selection) = selection else {
                return;
            };
            let Some(value) = self.take_bridge_property(atom) else {
                return;
            };
            let Some(inbound) = self.clipboard.inbound.get_mut(&selection) else {
                return;
            };
            let Some((type_, data)) = inbound.incr.as_mut() else {
                return;
            };
            if value.data.is_empty() {
                let (type_, data) = (*type_, std::mem::take(data));
                self.finish_inbound(selection, type_, &data);
            } else {
                *type_ = value.type_;
                data.extend_from_slice(&value.data);
                inbound.started = Instant::now();
            }
            return;
        }
        if state == dispatch::PROPERTY_DELETED {
            let Some(index) = self
                .clipboard
                .outgoing
                .iter()
                .position(|o| o.requestor == window && o.property == atom)
            else {
                return;
            };
            // Next chunk; the final one is empty and ends the transfer
            let transfer = &mut self.clipboard.outgoing[index];
            let end = (transfer.offset + INCR_CHUNK).min(transfer.data.len());
            let chunk = transfer.data[transfer.offset..end].to_vec();
            transfer.offset = end;
            let (requestor, property, type_) =
                (transfer.requestor, transfer.property, transfer.type_);
            if chunk.is_empty() {
                self.clipboard.outgoing.remove(index);
            }
            let _ = self.change_property(requestor, property, type_, 8, 0, chunk);
        }
    }

    /// ConvertSelection of a selection the bridge owns: answered by the
    /// bridge itself. Returns false if the bridge does not own `selection`.
    pub(crate) fn clipboard_convert(
        &mut self,
        client: u32,
        requestor: Window,
        selection: Atom,
        target: Atom,
        property: Atom,
        time: u32,
    ) -> bool {
        if !self.bridge_owns(selection) {
            return false;
        }
        let Some(bridged) = self.bridged_selection(selection) else {
            return false;
        };
        let property = if property == Atom::NONE {
            target
        } else {
            property
        };
        let stored = self.convert_native(bridged, selection, requestor, target, property);
        let reply = if stored { property } else { Atom::NONE };
        self.queue_event(
            client,
            encode_selection_notify(time, requestor, selection, target, reply),
        );
        true
    }

    /// Store the native clipboard converted to `target` in `property` of
    /// `requestor`. Returns false if the conversion is refused.
    fn convert_native(
        &mut self,
        bridged: ClipboardSelection,
        selection: Atom,
        requestor: Window,
        target: Atom,
        property: Atom,
    ) -> bool {
        let targets = self.atom("TARGETS");
        let timestamp = self.atom("TIMESTAMP");
        let utf8 = self.atom("UTF8_STRING");
        let text_atom = self.atom("TEXT");
        let mime_utf8 = self.atom("text/plain;charset=utf-8");
        let mime_plain = self.atom("text/plain");

        if target == targets {
            let list = [
                targets,
                timestamp,
                utf8,
                Atom::STRING,
                text_atom,
                mime_utf8,
                mime_plain,
            ];
            let data = list.iter().flat_map(|a| a.get().to_le_bytes()).collect();
            return self
                .change_property(requestor, property, Atom::ATOM, 32, 0, data)
                .is_ok();
        }
        if target == timestamp {
            let time = self.selections.get(&selection).map_or(0, |s| s.time);
            return self
                .change_property(
                    requestor,
                    property,
                    Atom::INTEGER,
                    32,
                    0,
                    time.to_le_bytes().to_vec(),
                )
                .is_ok();
        }
        if ![utf8, Atom::STRING, text_atom, mime_utf8, mime_plain].contains(&target) {
            return false;
        }
        let text = match self.backend.clipboard_get_text(bridged) {
            Ok(Some(text)) => text,
            Ok(None) => return false,
            Err(e) => {
                log::warn!("Failed to read the native clipboard: {}", e);
                return false;
            }
        };
        let (type_, data) = if target == Atom::STRING || target == mime_plain {
            (target, encode_latin1(&text))
        } else if target == text_atom {
            if text.is_ascii() {
                (Atom::STRING, text.into_bytes())
            } else {
                (utf8, text.into_bytes())
            }
        } else {
            (target, text.into_bytes())
        };
        self.store_selection_data(requestor, property, type_, data)
    }

    /// Store converted data, with the INCR protocol when it is large
    fn store_selection_data(
        &mut self,
        requestor: Window,
        property: Atom,
        type_: Atom,
        data: Vec<u8>,
    ) -> bool {
        if data.len() <= INCR_THRESHOLD {
            return self
                .change_property(requestor, property, type_, 8, 0, data)
                .is_ok();
        }
        let incr = self.atom("INCR");
        let size = (data.len().min(u32::MAX as usize) as u32).to_le_bytes();
        self.clipboard
            .outgoing
            .retain(|o| !(o.requestor == requestor && o.property == property));
        if self
            .change_property(requestor, property, incr, 32, 0, size.to_vec())
            .is_err()
        {
            return false;
        }
        self.clipboard.outgoing.push(Outgoing {
            requestor,
            property,
            type_,
            data,
            offset: 0,
        });
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::null::{NullBackend, NullClipboard};
    use crate::server::dispatch::{event_mask, WindowAttributes, PROPERTY_DELETED};

    const C1: u32 = 1;
    const C2: u32 = 2;
    const CLIP: ClipboardSelection = ClipboardSelection::Clipboard;

    fn server() -> (Server, NullClipboard) {
        let clipboard = NullClipboard::default();
        let backend = NullBackend::new().with_clipboard(clipboard.clone());
        let mut s = Server::new(Box::new(backend)).unwrap();
        assert_eq!(s.register_client(), C1);
        assert_eq!(s.register_client(), C2);
        for (client, id) in [(C1, 0x10), (C2, 0x20)] {
            let root = s.root_window();
            s.create_window(
                client,
                Window::new(id),
                root,
                0,
                0,
                10,
                10,
                0,
                WindowClass::InputOutput,
                VisualID::new(0x21),
                &WindowAttributes::default(),
            )
            .unwrap();
        }
        (s, clipboard)
    }

    fn u32_at(e: &[u8], off: usize) -> u32 {
        u32::from_le_bytes([e[off], e[off + 1], e[off + 2], e[off + 3]])
    }

    fn take_code(s: &mut Server, client: u32, code: u8) -> Vec<Vec<u8>> {
        s.take_client_events(client)
            .into_iter()
            .filter(|e| e[0] & 0x7F == code)
            .collect()
    }

    fn prop(s: &Server, window: u32, property: Atom) -> Option<PropertyValue> {
        s.properties
            .get(&Window::new(window))
            .and_then(|p| p.get(&property))
            .cloned()
    }

    /// C2 converts CLIPBOARD to `target` into property P on window 0x20
    fn convert(s: &mut Server, target: &str) -> (Atom, Vec<Vec<u8>>) {
        let clip = s.atom("CLIPBOARD");
        let target = s.atom(target);
        let p = s.atom("P");
        s.convert_selection(C2, Window::new(0x20), clip, target, p, 0)
            .unwrap();
        (p, take_code(s, C2, event_code::SELECTION_NOTIFY))
    }

    /// C1 owns CLIPBOARD with window 0x10
    fn x_copy(s: &mut Server) -> Atom {
        let clip = s.atom("CLIPBOARD");
        s.set_selection_owner(C1, Window::new(0x10), clip, 0)
            .unwrap();
        clip
    }

    /// C1 answers the bridge's SelectionRequest with `data` of type `type_`
    fn answer_request(s: &mut Server, type_: Atom, data: &[u8]) -> Vec<u8> {
        let requests = take_code(s, C1, event_code::SELECTION_REQUEST);
        assert_eq!(requests.len(), 1, "one SelectionRequest to the owner");
        let req = requests[0].clone();
        let requestor = Window::new(u32_at(&req, 12));
        assert_eq!(requestor.id().get(), BRIDGE_WINDOW_ID);
        let property = Atom::new(u32_at(&req, 24));
        s.change_property(requestor, property, type_, 8, 0, data.to_vec())
            .unwrap();
        let mut notify = [0u8; 32];
        notify[0] = event_code::SELECTION_NOTIFY;
        notify[8..12].copy_from_slice(&BRIDGE_WINDOW_ID.to_le_bytes());
        notify[12..24].copy_from_slice(&req[16..28]);
        s.send_event(C1, false, BRIDGE_WINDOW_ID, 0, notify)
            .unwrap();
        req
    }

    #[test]
    fn native_copy_makes_bridge_owner_and_clears_x_owner() {
        let (mut s, clipboard) = server();
        let clip = x_copy(&mut s);
        s.take_client_events(C1);
        clipboard.native_copy(CLIP, "native text");
        s.poll_and_queue_events();
        assert_eq!(s.get_selection_owner(clip).id().get(), BRIDGE_WINDOW_ID);
        let clears = take_code(&mut s, C1, event_code::SELECTION_CLEAR);
        assert_eq!(clears.len(), 1);
        assert_eq!(u32_at(&clears[0], 8), 0x10);
        // The bridge window is hidden from QueryTree
        let root = s.root_window();
        assert!(!s
            .get_children(root)
            .contains(&Window::new(BRIDGE_WINDOW_ID)));
    }

    #[test]
    fn bridge_answers_convert_selection() {
        let (mut s, clipboard) = server();
        clipboard.native_copy(CLIP, "héllo");
        s.poll_and_queue_events();

        let (p, notify) = convert(&mut s, "UTF8_STRING");
        assert_eq!(notify.len(), 1);
        assert_eq!(u32_at(&notify[0], 20), p.get());
        let value = prop(&s, 0x20, p).unwrap();
        assert_eq!(value.data, "héllo".as_bytes());
        assert_eq!(value.type_, s.atom("UTF8_STRING"));

        let (p, _) = convert(&mut s, "STRING");
        assert_eq!(prop(&s, 0x20, p).unwrap().data, b"h\xe9llo");

        let (p, _) = convert(&mut s, "TARGETS");
        let value = prop(&s, 0x20, p).unwrap();
        assert_eq!(value.type_, Atom::ATOM);
        let atoms: Vec<u32> = value.data.chunks(4).map(|c| u32_at(c, 0)).collect();
        assert!(atoms.contains(&s.atom("UTF8_STRING").get()));
        assert!(atoms.contains(&Atom::STRING.get()));

        let (p, _) = convert(&mut s, "TIMESTAMP");
        assert_eq!(prop(&s, 0x20, p).unwrap().type_, Atom::INTEGER);

        // Unsupported target: refused
        let (_, notify) = convert(&mut s, "image/png");
        assert_eq!(u32_at(&notify[0], 20), 0);
    }

    #[test]
    fn x_owner_text_is_pushed_to_native() {
        let (mut s, clipboard) = server();
        x_copy(&mut s);
        let utf8 = s.atom("UTF8_STRING");
        let req = answer_request(&mut s, utf8, "from X ✓".as_bytes());
        assert_eq!(u32_at(&req, 20), utf8.get());
        assert_eq!(clipboard.set_calls(), vec![(CLIP, "from X ✓".to_string())]);
        // The bridge property is cleaned up
        let property = Atom::new(u32_at(&req, 24));
        assert!(prop(&s, BRIDGE_WINDOW_ID, property).is_none());
    }

    #[test]
    fn refused_utf8_falls_back_to_string() {
        let (mut s, clipboard) = server();
        x_copy(&mut s);
        let req = take_code(&mut s, C1, event_code::SELECTION_REQUEST).remove(0);
        let mut notify = [0u8; 32];
        notify[0] = event_code::SELECTION_NOTIFY;
        notify[12..20].copy_from_slice(&req[16..24]); // property None: refused
        s.send_event(C1, false, BRIDGE_WINDOW_ID, 0, notify)
            .unwrap();
        let req = answer_request(&mut s, Atom::STRING, b"caf\xe9");
        assert_eq!(u32_at(&req, 20), Atom::STRING.get());
        assert_eq!(clipboard.text(CLIP).as_deref(), Some("café"));
    }

    #[test]
    fn conversion_waits_for_button_release() {
        let (mut s, clipboard) = server();
        s.pointer_state = 0x100;
        s.set_selection_owner(C1, Window::new(0x10), Atom::PRIMARY, 0)
            .unwrap();
        assert!(take_code(&mut s, C1, event_code::SELECTION_REQUEST).is_empty());
        s.pointer_state = 0;
        s.poll_and_queue_events();
        let req = answer_request(&mut s, Atom::STRING, b"sel");
        assert_eq!(u32_at(&req, 16), Atom::PRIMARY.get());
        assert_eq!(
            clipboard.text(ClipboardSelection::Primary).as_deref(),
            Some("sel")
        );
    }

    #[test]
    fn no_feedback_loop() {
        let (mut s, clipboard) = server();
        let clip = x_copy(&mut s);
        let utf8 = s.atom("UTF8_STRING");
        answer_request(&mut s, utf8, b"loop");
        s.take_client_events(C1);
        // A backend echoing the push must not take ownership from C1
        clipboard.native_copy(CLIP, "loop");
        s.poll_and_queue_events();
        assert_eq!(s.get_selection_owner(clip), Window::new(0x10));
        assert!(take_code(&mut s, C1, event_code::SELECTION_CLEAR).is_empty());
        // Native ownership does not push anything back
        clipboard.native_copy(CLIP, "other");
        s.poll_and_queue_events();
        assert_eq!(s.get_selection_owner(clip).id().get(), BRIDGE_WINDOW_ID);
        assert_eq!(clipboard.set_calls().len(), 1);
        assert!(take_code(&mut s, C1, event_code::SELECTION_REQUEST).is_empty());
        // A new X owner takes over and gets converted again
        x_copy(&mut s);
        answer_request(&mut s, utf8, b"again");
        assert_eq!(clipboard.set_calls().len(), 2);
    }

    #[test]
    fn x_owner_going_away_leaves_bridge_owner() {
        let (mut s, clipboard) = server();
        let clip = x_copy(&mut s);
        let utf8 = s.atom("UTF8_STRING");
        answer_request(&mut s, utf8, b"kept");
        s.destroy_window(Window::new(0x10)).unwrap();
        s.poll_and_queue_events();
        assert_eq!(s.get_selection_owner(clip).id().get(), BRIDGE_WINDOW_ID);
        let (p, _) = convert(&mut s, "UTF8_STRING");
        assert_eq!(prop(&s, 0x20, p).unwrap().data, b"kept");
        assert_eq!(clipboard.set_calls().len(), 1);
    }

    #[test]
    fn incr_outgoing() {
        let (mut s, clipboard) = server();
        let big: String = "0123456789abcdef".repeat(INCR_THRESHOLD / 16 + 100);
        clipboard.native_copy(CLIP, &big);
        s.poll_and_queue_events();
        s.set_client_event_mask(Window::new(0x20), C2, event_mask::PROPERTY_CHANGE);
        let (p, notify) = convert(&mut s, "UTF8_STRING");
        assert_eq!(u32_at(&notify[0], 20), p.get());
        let value = prop(&s, 0x20, p).unwrap();
        assert_eq!(value.type_, s.atom("INCR"));
        assert_eq!(u32_at(&value.data, 0) as usize, big.len());
        // The requestor deletes the property to ask for each chunk
        let mut received = Vec::new();
        for _ in 0..100 {
            s.delete_property(Window::new(0x20), p);
            let value = prop(&s, 0x20, p).expect("next chunk");
            assert_eq!(value.type_, s.atom("UTF8_STRING"));
            if value.data.is_empty() {
                break;
            }
            assert!(value.data.len() <= INCR_CHUNK);
            received.extend_from_slice(&value.data);
        }
        assert_eq!(received, big.as_bytes());
        s.delete_property(Window::new(0x20), p);
        assert!(s.clipboard.outgoing.is_empty());
        // PropertyNotify(Deleted) still reached the requestor
        let events = s.take_client_events(C2);
        assert!(events
            .iter()
            .any(|e| e[0] == event_code::PROPERTY_NOTIFY && e[16] == PROPERTY_DELETED));
    }

    #[test]
    fn incr_inbound() {
        let (mut s, clipboard) = server();
        x_copy(&mut s);
        let incr = s.atom("INCR");
        let utf8 = s.atom("UTF8_STRING");
        let req = answer_request(&mut s, incr, &[0, 0, 1, 0]);
        let bridge = Window::new(BRIDGE_WINDOW_ID);
        let property = Atom::new(u32_at(&req, 24));
        // The bridge deleted the INCR property to ask for the data
        assert!(prop(&s, BRIDGE_WINDOW_ID, property).is_none());
        for chunk in [&b"part1 "[..], b"part2", b""] {
            s.change_property(bridge, property, utf8, 8, 0, chunk.to_vec())
                .unwrap();
            assert!(prop(&s, BRIDGE_WINDOW_ID, property).is_none());
        }
        assert_eq!(clipboard.text(CLIP).as_deref(), Some("part1 part2"));
    }

    #[test]
    fn disabled_by_policy() {
        let (mut s, clipboard) = server();
        s.set_security_policy(crate::security::SecurityPolicy::strict());
        clipboard.native_copy(CLIP, "x");
        s.poll_and_queue_events();
        let clip = s.atom("CLIPBOARD");
        assert_eq!(s.get_selection_owner(clip), Window::NONE);
        x_copy(&mut s);
        assert!(take_code(&mut s, C1, event_code::SELECTION_REQUEST).is_empty());
        // Regular X-to-X conversions are unaffected
        let target = s.atom("UTF8_STRING");
        assert_eq!(
            s.convert_selection(C2, Window::new(0x20), clip, target, target, 0),
            Ok(())
        );
        assert_eq!(
            take_code(&mut s, C1, event_code::SELECTION_REQUEST).len(),
            1
        );
    }

    fn lazy_server() -> (Server, NullClipboard) {
        let (s, clipboard) = server();
        clipboard.0.lock().unwrap().lazy = true;
        (s, clipboard)
    }

    #[test]
    fn lazy_offer_converts_on_native_paste() {
        let (mut s, clipboard) = lazy_server();
        x_copy(&mut s);
        // Offered, nothing converted yet
        assert!(take_code(&mut s, C1, event_code::SELECTION_REQUEST).is_empty());
        assert_eq!(clipboard.0.lock().unwrap().offers, vec![CLIP]);
        assert!(clipboard.set_calls().is_empty());

        clipboard.native_paste(CLIP);
        s.poll_and_queue_events();
        let utf8 = s.atom("UTF8_STRING");
        answer_request(&mut s, utf8, b"lazy text");
        assert_eq!(clipboard.provided(), vec![(CLIP, Some("lazy text".into()))]);
        assert!(clipboard.set_calls().is_empty(), "nothing pushed eagerly");

        // A second paste is answered from the fetched text
        clipboard.native_paste(CLIP);
        s.poll_and_queue_events();
        assert!(take_code(&mut s, C1, event_code::SELECTION_REQUEST).is_empty());
        assert_eq!(clipboard.provided().len(), 2);
    }

    #[test]
    fn lazy_refused_conversion_provides_nothing() {
        let (mut s, clipboard) = lazy_server();
        x_copy(&mut s);
        clipboard.native_paste(CLIP);
        s.poll_and_queue_events();
        for _ in 0..2 {
            // UTF8_STRING then STRING refused
            let req = take_code(&mut s, C1, event_code::SELECTION_REQUEST).remove(0);
            let mut notify = [0u8; 32];
            notify[0] = event_code::SELECTION_NOTIFY;
            notify[12..20].copy_from_slice(&req[16..24]);
            s.send_event(C1, false, BRIDGE_WINDOW_ID, 0, notify)
                .unwrap();
        }
        assert_eq!(clipboard.provided(), vec![(CLIP, None)]);
    }

    #[test]
    fn lazy_owner_gone_unfetched_withdraws() {
        let (mut s, clipboard) = lazy_server();
        let clip = x_copy(&mut s);
        s.destroy_window(Window::new(0x10)).unwrap();
        s.poll_and_queue_events();
        assert_eq!(clipboard.0.lock().unwrap().withdrawn, vec![CLIP]);
        assert!(clipboard.0.lock().unwrap().offers.is_empty());
        assert_eq!(s.get_selection_owner(clip), Window::NONE);
    }

    #[test]
    fn lazy_owner_closing_is_fetched_eagerly_and_kept() {
        let (mut s, clipboard) = lazy_server();
        let clip = x_copy(&mut s);
        // The owner's window is closed natively: the text is fetched
        // before WM_DELETE_WINDOW / the kill
        s.native_close_request(Window::new(0x10));
        let utf8 = s.atom("UTF8_STRING");
        answer_request(&mut s, utf8, b"keep me");
        assert!(clipboard.provided().is_empty());
        // The owner exits: the text moves to the native clipboard and the
        // bridge serves it to X clients
        s.destroy_window(Window::new(0x10)).unwrap();
        s.poll_and_queue_events();
        assert_eq!(clipboard.set_calls(), vec![(CLIP, "keep me".to_string())]);
        assert_eq!(s.get_selection_owner(clip).id().get(), BRIDGE_WINDOW_ID);
        let (p, _) = convert(&mut s, "UTF8_STRING");
        assert_eq!(prop(&s, 0x20, p).unwrap().data, b"keep me");
    }

    #[test]
    fn lazy_new_owner_drops_pending_request() {
        let (mut s, clipboard) = lazy_server();
        x_copy(&mut s);
        clipboard.native_paste(CLIP);
        s.poll_and_queue_events();
        take_code(&mut s, C1, event_code::SELECTION_REQUEST);
        // C2 takes the selection before C1 answered
        let clip = s.atom("CLIPBOARD");
        s.set_selection_owner(C2, Window::new(0x20), clip, 0)
            .unwrap();
        assert_eq!(clipboard.provided(), vec![(CLIP, None)]);
        // C2 is offered in turn
        assert_eq!(clipboard.0.lock().unwrap().offers, vec![CLIP]);
        assert!(take_code(&mut s, C2, event_code::SELECTION_REQUEST).is_empty());
    }

    #[test]
    fn initial_native_contents_are_owned() {
        let clipboard = NullClipboard::default();
        clipboard
            .0
            .lock()
            .unwrap()
            .texts
            .insert(CLIP, "at start".into());
        let backend = NullBackend::new().with_clipboard(clipboard);
        let mut s = Server::new(Box::new(backend)).unwrap();
        s.register_client();
        s.poll_and_queue_events();
        let clip = s.atom("CLIPBOARD");
        assert_eq!(s.get_selection_owner(clip).id().get(), BRIDGE_WINDOW_ID);
        assert_eq!(
            s.get_selection_owner(Atom::PRIMARY),
            Window::NONE,
            "empty native PRIMARY is not owned"
        );
    }
}
