//! Clipboard bridge of the X11 backend: the upstream server's CLIPBOARD and
//! PRIMARY selections.
//!
//! Setting text makes a hidden upstream window the owner of the upstream
//! selection; SelectionRequests from upstream clients are answered from
//! the stored text (TARGETS, TIMESTAMP, UTF8_STRING, STRING, TEXT,
//! text/plain, with INCR for large data). A lazy offer makes the hidden
//! window the owner without text: the first data request is held and
//! reported as `BackendEvent::ClipboardRequest`, and answered (with every
//! request that arrived meanwhile) when the server provides the text. Reading converts the upstream
//! selection into the hidden window (UTF8_STRING, then STRING; INCR
//! supported). Upstream ownership changes are reported through XFIXES
//! SelectSelectionInput, or by polling GetSelectionOwner when XFIXES is
//! missing.

use super::{Backend, BackendEvent, BackendResult, ClipboardSelection, X11Backend};
use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::time::{Duration, Instant};

/// How long to wait for an upstream selection owner
const CONVERT_TIMEOUT: Duration = Duration::from_secs(2);

/// Owner polling interval when XFIXES is unavailable
const POLL_INTERVAL: Duration = Duration::from_millis(500);

/// Event codes
const PROPERTY_NOTIFY: u8 = 28;
const SELECTION_CLEAR: u8 = 29;
const SELECTION_REQUEST: u8 = 30;
const SELECTION_NOTIFY: u8 = 31;

/// Predefined atoms
const ATOM_PRIMARY: u32 = 1;
const ATOM_ATOM: u32 = 4;
const ATOM_INTEGER: u32 = 19;
const ATOM_STRING: u32 = 31;

/// An INCR transfer to an upstream requestor
#[derive(Debug)]
struct IncrOut {
    requestor: u32,
    property: u32,
    type_: u32,
    data: Vec<u8>,
    offset: usize,
}

/// Upstream clipboard state of the X11 backend
#[derive(Debug, Default)]
pub(super) struct X11Clipboard {
    /// Hidden upstream window (0 = not created yet)
    window: u32,
    /// Interned upstream atoms
    atoms: HashMap<&'static str, u32>,
    /// Text of the selections owned by the hidden window, with the
    /// ownership time
    owned: HashMap<ClipboardSelection, String>,
    /// XFIXES first event code (None = not queried, Some(0) = missing)
    xfixes_event: Option<u8>,
    /// Last seen upstream owners when polling without XFIXES
    last_owner: HashMap<ClipboardSelection, u32>,
    last_poll: Option<Instant>,
    /// INCR transfers in progress
    outgoing: Vec<IncrOut>,
    /// Selections owned lazily (text in `owned` once provided)
    offered: HashSet<ClipboardSelection>,
    /// SelectionRequests waiting for the text of a lazy offer
    waiting: Vec<(ClipboardSelection, [u8; 32])>,
}

fn rd(buf: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]])
}

fn request(opcode: u8, data: u8, words: &[u32], tail: &[u8]) -> Vec<u8> {
    let padded = tail.len().div_ceil(4) * 4;
    let len = 1 + words.len() + padded / 4;
    let mut req = Vec::with_capacity(len * 4);
    req.push(opcode);
    req.push(data);
    req.extend_from_slice(&(len as u16).to_le_bytes());
    for w in words {
        req.extend_from_slice(&w.to_le_bytes());
    }
    req.extend_from_slice(tail);
    req.resize(len * 4, 0);
    req
}

fn encode_latin1(text: &str) -> Vec<u8> {
    text.chars()
        .map(|c| if (c as u32) < 0x100 { c as u8 } else { b'?' })
        .collect()
}

fn decode_text(type_: u32, data: &[u8]) -> String {
    let end = data.iter().rposition(|&b| b != 0).map_or(0, |i| i + 1);
    if type_ == ATOM_STRING {
        data[..end].iter().map(|&b| b as char).collect()
    } else {
        String::from_utf8_lossy(&data[..end]).into_owned()
    }
}

impl X11Backend {
    fn clip_atom(&mut self, name: &'static str) -> BackendResult<u32> {
        if let Some(&atom) = self.clipboard.atoms.get(name) {
            return Ok(atom);
        }
        let mut tail = (name.len() as u16).to_le_bytes().to_vec();
        tail.extend_from_slice(&[0, 0]);
        tail.extend_from_slice(name.as_bytes());
        let reply = self.send_request_with_reply(&request(16, 0, &[], &tail))?;
        let atom = rd(&reply, 8);
        self.clipboard.atoms.insert(name, atom);
        Ok(atom)
    }

    fn clip_selection_atom(&mut self, selection: ClipboardSelection) -> BackendResult<u32> {
        match selection {
            ClipboardSelection::Primary => Ok(ATOM_PRIMARY),
            ClipboardSelection::Clipboard => self.clip_atom("CLIPBOARD"),
        }
    }

    fn clip_selection_for(&self, atom: u32) -> Option<ClipboardSelection> {
        if atom == ATOM_PRIMARY {
            Some(ClipboardSelection::Primary)
        } else if self.clipboard.atoms.get("CLIPBOARD") == Some(&atom) {
            Some(ClipboardSelection::Clipboard)
        } else {
            None
        }
    }

    /// The hidden upstream window, created on first use, with XFIXES
    /// selection notifications requested for both selections
    fn clip_window(&mut self) -> BackendResult<u32> {
        if self.clipboard.window != 0 {
            return Ok(self.clipboard.window);
        }
        let root = self
            .setup_info
            .as_ref()
            .ok_or("Not initialized")?
            .roots
            .first()
            .ok_or("No screen")?
            .root
            .id()
            .get();
        let window = self.allocate_server_resource_id();
        // CreateWindow InputOnly 1x1, override-redirect, PropertyChange
        self.send_request(&request(
            1,
            0,
            &[
                window,
                root,
                0xFFFF_FFFF, // x = y = -1
                0x0001_0001, // 1x1
                2 << 16,     // border 0, class InputOnly
                0,           // visual CopyFromParent
                0x200 | 0x800,
                1,
                0x0040_0000,
            ],
            &[],
        ))?;
        self.clipboard.window = window;
        self.clip_init_xfixes()?;
        Ok(window)
    }

    fn clip_init_xfixes(&mut self) -> BackendResult<()> {
        let name = b"XFIXES";
        let mut tail = (name.len() as u16).to_le_bytes().to_vec();
        tail.extend_from_slice(&[0, 0]);
        tail.extend_from_slice(name);
        let reply = self.send_request_with_reply(&request(98, 0, &[], &tail))?;
        if reply[8] == 0 {
            self.clipboard.xfixes_event = Some(0);
            return Ok(());
        }
        let (major, first_event) = (reply[9], reply[10]);
        // XFixesQueryVersion(5, 0) is required before any other request
        self.send_request_with_reply(&request(major, 0, &[5, 0], &[]))?;
        let window = self.clipboard.window;
        for selection in ClipboardSelection::ALL {
            let atom = self.clip_selection_atom(selection)?;
            // SelectSelectionInput: SetSelectionOwner | window destroy | client close
            self.send_request(&request(major, 2, &[window, atom, 7], &[]))?;
        }
        self.flush()?;
        self.clipboard.xfixes_event = Some(first_event);
        Ok(())
    }

    pub(super) fn clip_set_text(
        &mut self,
        selection: ClipboardSelection,
        text: &str,
    ) -> BackendResult<()> {
        let window = self.clip_window()?;
        let atom = self.clip_selection_atom(selection)?;
        self.clipboard.offered.remove(&selection);
        self.clipboard.owned.insert(selection, text.to_string());
        self.clipboard.last_owner.insert(selection, window);
        // SetSelectionOwner(window, selection, CurrentTime)
        self.send_request(&request(22, 0, &[window, atom, 0], &[]))?;
        self.clip_answer_waiting(selection)?;
        self.flush()
    }

    /// Own the upstream selection without text (lazy offer)
    pub(super) fn clip_offer(&mut self, selection: ClipboardSelection) -> BackendResult<()> {
        let window = self.clip_window()?;
        let atom = self.clip_selection_atom(selection)?;
        self.clipboard.owned.remove(&selection);
        self.clipboard.offered.insert(selection);
        // Requests for an earlier offer can no longer be answered
        self.clip_answer_waiting(selection)?;
        self.clipboard.last_owner.insert(selection, window);
        self.send_request(&request(22, 0, &[window, atom, 0], &[]))?;
        self.flush()
    }

    /// Text for a lazy offer (None = unavailable): answer the waiting
    /// requests
    pub(super) fn clip_provide(
        &mut self,
        selection: ClipboardSelection,
        text: Option<&str>,
    ) -> BackendResult<()> {
        if !self.clipboard.offered.contains(&selection) {
            return Ok(());
        }
        if let Some(text) = text {
            self.clipboard.owned.insert(selection, text.to_string());
        }
        self.clip_answer_waiting(selection)?;
        self.flush()
    }

    /// Give up a lazy offer still unanswered
    pub(super) fn clip_withdraw(&mut self, selection: ClipboardSelection) -> BackendResult<()> {
        if !self.clipboard.offered.remove(&selection) {
            return Ok(());
        }
        self.clipboard.owned.remove(&selection);
        self.clip_answer_waiting(selection)?;
        let window = self.clipboard.window;
        if self.clipboard.last_owner.get(&selection) == Some(&window) {
            let atom = self.clip_selection_atom(selection)?;
            // SetSelectionOwner(None, selection, CurrentTime)
            self.send_request(&request(22, 0, &[0, atom, 0], &[]))?;
            self.clipboard.last_owner.insert(selection, 0);
        }
        self.flush()
    }

    /// Answer the requests waiting for `selection` with the current text
    /// (refused when there is none)
    fn clip_answer_waiting(&mut self, selection: ClipboardSelection) -> BackendResult<()> {
        let (ready, rest): (Vec<_>, Vec<_>) = std::mem::take(&mut self.clipboard.waiting)
            .into_iter()
            .partition(|(s, _)| *s == selection);
        self.clipboard.waiting = rest;
        let text = self.clipboard.owned.get(&selection).cloned();
        for (_, ev) in ready {
            self.clip_answer(&ev, text.as_deref())?;
        }
        Ok(())
    }

    pub(super) fn clip_get_text(
        &mut self,
        selection: ClipboardSelection,
    ) -> BackendResult<Option<String>> {
        let window = self.clip_window()?;
        if let Some(text) = self.clipboard.owned.get(&selection) {
            return Ok(Some(text.clone()));
        }
        if self.clipboard.offered.contains(&selection) {
            // Our own lazy offer: converting it would wait for ourselves
            return Ok(None);
        }
        let atom = self.clip_selection_atom(selection)?;
        let utf8 = self.clip_atom("UTF8_STRING")?;
        let property = self.clip_atom("_X11ANYWHERE_SELECTION")?;
        for target in [utf8, ATOM_STRING] {
            // ConvertSelection(requestor, selection, target, property, CurrentTime)
            self.send_request(&request(24, 0, &[window, atom, target, property, 0], &[]))?;
            self.flush()?;
            let Some(notify) = self.clip_wait_event(|e| {
                e[0] & 0x7F == SELECTION_NOTIFY && rd(e, 8) == window && rd(e, 12) == atom
            })?
            else {
                return Ok(None);
            };
            if rd(&notify, 20) == 0 {
                continue;
            }
            return self.clip_read_property(window, property).map(|data| {
                data.map(|(type_, data)| decode_text(type_, &data))
                    .filter(|t| !t.is_empty())
            });
        }
        Ok(None)
    }

    /// GetProperty(delete) of the whole property: (type, data)
    fn clip_get_property(&mut self, window: u32, property: u32) -> BackendResult<(u32, Vec<u8>)> {
        let reply = self.send_request_with_reply(&request(
            20,
            1,
            &[window, property, 0, 0, 0x0FFF_FFFF],
            &[],
        ))?;
        let format = reply[1] as usize;
        let len = rd(&reply, 16) as usize * format / 8;
        let data = reply.get(32..32 + len).unwrap_or_default().to_vec();
        Ok((rd(&reply, 8), data))
    }

    /// Read the converted selection, following INCR
    fn clip_read_property(
        &mut self,
        window: u32,
        property: u32,
    ) -> BackendResult<Option<(u32, Vec<u8>)>> {
        let incr = self.clip_atom("INCR")?;
        let (type_, data) = self.clip_get_property(window, property)?;
        if type_ != incr {
            return Ok(Some((type_, data)));
        }
        // Deleting the INCR property asked for the first chunk
        let mut all = Vec::new();
        let mut chunk_type = 0;
        loop {
            let new_value = self.clip_wait_event(|e| {
                e[0] & 0x7F == PROPERTY_NOTIFY
                    && rd(e, 4) == window
                    && rd(e, 8) == property
                    && e[16] == 0
            })?;
            if new_value.is_none() {
                return Ok(None);
            }
            let (type_, data) = self.clip_get_property(window, property)?;
            if data.is_empty() {
                return Ok(Some((chunk_type, all)));
            }
            chunk_type = type_;
            all.extend_from_slice(&data);
        }
    }

    /// Wait (bounded) for an upstream event matching `want`; other events
    /// are kept for poll_events
    fn clip_wait_event(
        &mut self,
        want: impl Fn(&[u8; 32]) -> bool,
    ) -> BackendResult<Option<[u8; 32]>> {
        if let Some(i) = self.pending_events.iter().position(&want) {
            return Ok(self.pending_events.remove(i));
        }
        let deadline = Instant::now() + CONVERT_TIMEOUT;
        let mut result = None;
        let mut extra = Vec::new();
        {
            let conn = self.connection.as_mut().ok_or("Not connected")?;
            loop {
                let now = Instant::now();
                if now >= deadline {
                    break;
                }
                conn.set_read_timeout(Some(deadline - now))?;
                let mut buf = [0u8; 32];
                match conn.read_exact(&mut buf) {
                    Ok(()) if want(&buf) => {
                        result = Some(buf);
                        break;
                    }
                    Ok(()) => extra.push(buf),
                    Err(e)
                        if matches!(
                            e.kind(),
                            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                        ) =>
                    {
                        break
                    }
                    Err(e) => return Err(e.into()),
                }
            }
            conn.set_read_timeout(None)?;
        }
        self.pending_events.extend(extra);
        if result.is_none() {
            log::warn!("Upstream selection owner did not answer in time");
        }
        Ok(result)
    }

    /// Handle the clipboard-related events among `raw` (removing them) and
    /// return the resulting backend events
    pub(super) fn clip_filter_events(&mut self, raw: &mut Vec<[u8; 32]>) -> Vec<BackendEvent> {
        let mut events = Vec::new();
        if self.clipboard.window == 0 {
            return events;
        }
        let window = self.clipboard.window;
        let xfixes = self.clipboard.xfixes_event.unwrap_or(0);
        let mut kept = Vec::with_capacity(raw.len());
        for ev in raw.drain(..) {
            let code = ev[0] & 0x7F;
            let handled = match code {
                SELECTION_REQUEST if rd(&ev, 8) == window => {
                    match self.clip_answer_request(&ev) {
                        Ok(Some(event)) => events.push(event),
                        Ok(None) => {}
                        Err(e) => log::warn!("Failed to answer upstream SelectionRequest: {}", e),
                    }
                    true
                }
                SELECTION_CLEAR if rd(&ev, 8) == window => {
                    if let Some(selection) = self.clip_selection_for(rd(&ev, 12)) {
                        self.clipboard.owned.remove(&selection);
                        self.clipboard.offered.remove(&selection);
                        if let Err(e) = self.clip_answer_waiting(selection) {
                            log::warn!("Failed to refuse upstream SelectionRequests: {}", e);
                        }
                        self.clipboard.last_owner.remove(&selection);
                        if xfixes == 0 {
                            events.push(BackendEvent::ClipboardChanged { selection });
                        }
                    }
                    true
                }
                SELECTION_NOTIFY if rd(&ev, 8) == window => true,
                PROPERTY_NOTIFY => {
                    if ev[16] == 1 {
                        self.clip_incr_next(rd(&ev, 4), rd(&ev, 8));
                    }
                    rd(&ev, 4) == window
                        || self
                            .clipboard
                            .outgoing
                            .iter()
                            .any(|o| o.requestor == rd(&ev, 4))
                }
                c if xfixes != 0 && c == xfixes && rd(&ev, 4) == window => {
                    // XFixesSelectionNotify: owner(8), selection(12)
                    if rd(&ev, 8) != window {
                        if let Some(selection) = self.clip_selection_for(rd(&ev, 12)) {
                            self.clipboard.owned.remove(&selection);
                            events.push(BackendEvent::ClipboardChanged { selection });
                        }
                    }
                    true
                }
                _ => false,
            };
            if !handled {
                kept.push(ev);
            }
        }
        *raw = kept;
        if xfixes == 0 {
            self.clip_poll_owners(&mut events);
        }
        events
    }

    /// Without XFIXES: report upstream owner changes by polling
    fn clip_poll_owners(&mut self, events: &mut Vec<BackendEvent>) {
        let now = Instant::now();
        if self
            .clipboard
            .last_poll
            .is_some_and(|t| now.duration_since(t) < POLL_INTERVAL)
        {
            return;
        }
        self.clipboard.last_poll = Some(now);
        for selection in ClipboardSelection::ALL {
            let Ok(atom) = self.clip_selection_atom(selection) else {
                return;
            };
            let Ok(reply) = self.send_request_with_reply(&request(23, 0, &[atom], &[])) else {
                return;
            };
            let owner = rd(&reply, 8);
            let previous = self.clipboard.last_owner.insert(selection, owner);
            if previous.is_some_and(|p| p != owner) && owner != self.clipboard.window {
                self.clipboard.owned.remove(&selection);
                events.push(BackendEvent::ClipboardChanged { selection });
            }
        }
    }

    /// SelectionRequest(time 4, owner 8, requestor 12, selection 16,
    /// target 20, property 24) for a selection the hidden window owns.
    /// A data request for a lazy offer without text is held, and the
    /// first one held is reported as a `ClipboardRequest`.
    fn clip_answer_request(&mut self, ev: &[u8; 32]) -> BackendResult<Option<BackendEvent>> {
        let selection = self.clip_selection_for(rd(ev, 16));
        let text = selection.and_then(|s| self.clipboard.owned.get(&s).cloned());
        if let (Some(selection), None) = (selection, &text) {
            let target = rd(ev, 20);
            let metadata = [self.clip_atom("TARGETS")?, self.clip_atom("TIMESTAMP")?];
            if self.clipboard.offered.contains(&selection) && !metadata.contains(&target) {
                let first = !self.clipboard.waiting.iter().any(|(s, _)| *s == selection);
                self.clipboard.waiting.push((selection, *ev));
                return Ok(first.then_some(BackendEvent::ClipboardRequest { selection }));
            }
            if self.clipboard.offered.contains(&selection) {
                // TARGETS / TIMESTAMP need no text
                self.clip_answer(ev, Some(""))?;
                return Ok(None);
            }
        }
        self.clip_answer(ev, text.as_deref())?;
        Ok(None)
    }

    /// Answer a SelectionRequest with `text` (None = refused)
    fn clip_answer(&mut self, ev: &[u8; 32], text: Option<&str>) -> BackendResult<()> {
        let (time, requestor, atom, target, property) =
            (rd(ev, 4), rd(ev, 12), rd(ev, 16), rd(ev, 20), rd(ev, 24));
        let property = if property == 0 { target } else { property };
        let stored = match text {
            Some(text) => self.clip_store(requestor, target, property, text)?,
            None => false,
        };
        let mut notify = [0u8; 32];
        notify[0] = SELECTION_NOTIFY;
        for (off, v) in [
            (4, time),
            (8, requestor),
            (12, atom),
            (16, target),
            (20, if stored { property } else { 0 }),
        ] {
            notify[off..off + 4].copy_from_slice(&v.to_le_bytes());
        }
        // SendEvent(propagate false, requestor, mask 0)
        self.send_request(&request(25, 0, &[requestor, 0], &notify))?;
        self.flush()
    }

    fn clip_change_property(
        &mut self,
        window: u32,
        property: u32,
        type_: u32,
        format: u8,
        data: &[u8],
    ) -> BackendResult<()> {
        let units = data.len() / (format as usize / 8);
        let mut tail = vec![format, 0, 0, 0];
        tail.extend_from_slice(&(units as u32).to_le_bytes());
        tail.extend_from_slice(data);
        self.send_request(&request(18, 0, &[window, property, type_], &tail))
    }

    fn clip_store(
        &mut self,
        requestor: u32,
        target: u32,
        property: u32,
        text: &str,
    ) -> BackendResult<bool> {
        let targets = self.clip_atom("TARGETS")?;
        let timestamp = self.clip_atom("TIMESTAMP")?;
        let utf8 = self.clip_atom("UTF8_STRING")?;
        let text_atom = self.clip_atom("TEXT")?;
        let mime_utf8 = self.clip_atom("text/plain;charset=utf-8")?;
        let mime_plain = self.clip_atom("text/plain")?;
        if target == targets {
            let list: Vec<u8> = [
                targets,
                timestamp,
                utf8,
                ATOM_STRING,
                text_atom,
                mime_utf8,
                mime_plain,
            ]
            .iter()
            .flat_map(|a| a.to_le_bytes())
            .collect();
            self.clip_change_property(requestor, property, ATOM_ATOM, 32, &list)?;
            return Ok(true);
        }
        if target == timestamp {
            self.clip_change_property(requestor, property, ATOM_INTEGER, 32, &[0; 4])?;
            return Ok(true);
        }
        let (type_, data) = if target == ATOM_STRING || target == mime_plain {
            (target, encode_latin1(text))
        } else if target == text_atom {
            (utf8, text.as_bytes().to_vec())
        } else if target == utf8 || target == mime_utf8 {
            (target, text.as_bytes().to_vec())
        } else {
            return Ok(false);
        };
        let max_request = self
            .setup_info
            .as_ref()
            .map_or(65535, |s| s.maximum_request_length as usize)
            * 4;
        if data.len() + 64 <= max_request {
            self.clip_change_property(requestor, property, type_, 8, &data)?;
            return Ok(true);
        }
        // INCR: watch the requestor's property deletions
        let incr = self.clip_atom("INCR")?;
        self.send_request(&request(2, 0, &[requestor, 0x800, 0x0040_0000], &[]))?;
        self.clip_change_property(
            requestor,
            property,
            incr,
            32,
            &(data.len() as u32).to_le_bytes(),
        )?;
        self.clipboard
            .outgoing
            .retain(|o| !(o.requestor == requestor && o.property == property));
        self.clipboard.outgoing.push(IncrOut {
            requestor,
            property,
            type_,
            data,
            offset: 0,
        });
        Ok(true)
    }

    /// The requestor deleted `property`: send the next INCR chunk
    fn clip_incr_next(&mut self, window: u32, property: u32) {
        let Some(index) = self
            .clipboard
            .outgoing
            .iter()
            .position(|o| o.requestor == window && o.property == property)
        else {
            return;
        };
        let transfer = &mut self.clipboard.outgoing[index];
        let end = (transfer.offset + 64 * 1024).min(transfer.data.len());
        let chunk = transfer.data[transfer.offset..end].to_vec();
        transfer.offset = end;
        let type_ = transfer.type_;
        if chunk.is_empty() {
            self.clipboard.outgoing.remove(index);
        }
        let result = self
            .clip_change_property(window, property, type_, 8, &chunk)
            .and_then(|_| self.flush());
        if let Err(e) = result {
            log::warn!("INCR transfer failed: {}", e);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_padding_and_length() {
        let req = request(16, 0, &[], &[3, 0, 0, 0, b'a', b'b', b'c']);
        assert_eq!(req.len(), 12);
        assert_eq!(u16::from_le_bytes([req[2], req[3]]), 3);
        let req = request(22, 0, &[1, 2, 3], &[]);
        assert_eq!(req.len(), 16);
        assert_eq!(rd(&req, 4), 1);
    }

    #[test]
    fn text_codecs() {
        assert_eq!(encode_latin1("é€"), vec![0xE9, b'?']);
        assert_eq!(decode_text(ATOM_STRING, &[0xE9, 0]), "é");
        assert_eq!(decode_text(0, "✓".as_bytes()), "✓");
    }
}
