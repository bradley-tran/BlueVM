//! Pure SPICE VDAgent protocol framing, the clipboard's state machine, and text/image
//! format converters. Contains no Win32 calls so everything is unit-testable.
use crate::state::saved;
use anyhow::{Result, bail, ensure};
use bluevm_core::{ClipboardMode, Uuid};
use serde::{Deserialize, Serialize};
use std::{
    collections::VecDeque,
    io::Cursor,
    time::{Duration, Instant},
};

pub const VDP_CLIENT_PORT: u32 = 1;
#[cfg(test)]
pub const VDP_SERVER_PORT: u32 = 2;

pub const VD_AGENT_PROTOCOL: u32 = 1;
pub const VD_AGENT_MAX_DATA_SIZE: usize = 2048;
const MAX_CHUNK_SIZE: usize = 64 * 1024;

pub const MAX_CLIPBOARD_BYTES: usize = 16 << 20;
const MAX_MESSAGE_SIZE: usize = MAX_CLIPBOARD_BYTES + 16;
const MAX_IMAGE_DIM: u32 = 8192;
const MAX_DECODED_IMAGE_BYTES: usize = 64 << 20;
const FETCH_TIMEOUT: Duration = Duration::from_secs(5);

const VDI_CHUNK_HDR_LEN: usize = 8;
const VDA_MSG_HDR_LEN: usize = 20;

pub const VD_AGENT_CLIPBOARD: u32 = 4;
pub const VD_AGENT_ANNOUNCE_CAPABILITIES: u32 = 6;
pub const VD_AGENT_CLIPBOARD_GRAB: u32 = 7;
pub const VD_AGENT_CLIPBOARD_REQUEST: u32 = 8;
pub const VD_AGENT_CLIPBOARD_RELEASE: u32 = 9;
pub const VD_AGENT_FILE_XFER_START: u32 = 10;
pub const VD_AGENT_FILE_XFER_STATUS: u32 = 11;
pub const VD_AGENT_FILE_XFER_DATA: u32 = 12;
pub const VD_AGENT_MAX_CLIPBOARD: u32 = 14;

pub const FILE_CAN_SEND_DATA: u32 = 0;
pub const FILE_CANCELLED: u32 = 1;

pub const CAP_CLIPBOARD_BY_DEMAND: u32 = 5;
pub const CAP_CLIPBOARD_SELECTION: u32 = 6;
pub const CAP_GUEST_LINEEND_LF: u32 = 8;
pub const CAP_GUEST_LINEEND_CRLF: u32 = 9;
pub const CAP_MAX_CLIPBOARD: u32 = 10;
pub const CAP_FILE_XFER_DISABLED: u32 = 13;
pub const CAP_FILE_XFER_DETAILED_ERRORS: u32 = 14;
pub const CAP_CLIPBOARD_NO_RELEASE_ON_REGRAB: u32 = 16;

// Only advertise the clipboard and files so spice-vdagent never touches BlueVM's
// virtio-input tablet, virtio-gpu display, or virtio-snd audio devices.
pub const HOST_CAPS: u32 = (1 << CAP_CLIPBOARD_BY_DEMAND)
    | (1 << CAP_CLIPBOARD_SELECTION)
    | (1 << CAP_MAX_CLIPBOARD)
    | (1 << CAP_FILE_XFER_DETAILED_ERRORS)
    | (1 << CAP_CLIPBOARD_NO_RELEASE_ON_REGRAB);

pub const SELECTION_CLIPBOARD: u8 = 0;

pub const CLIPBOARD_NONE: u32 = 0;
pub const CLIPBOARD_UTF8_TEXT: u32 = 1;
pub const CLIPBOARD_IMAGE_PNG: u32 = 2;
pub const CLIPBOARD_IMAGE_BMP: u32 = 3;

pub const PNG_SIGNATURE: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];

const BI_RGB: u32 = 0;
const BI_BITFIELDS: u32 = 3;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VdaMessage {
    pub msg_type: u32,
    pub payload: Vec<u8>,
}

/// Encodes one `VDAgentMessage` split across `<= VD_AGENT_MAX_DATA_SIZE` byte
/// `VDIChunkHeader` frames.
pub fn encode_message(port: u32, msg_type: u32, payload: &[u8]) -> Vec<u8> {
    let mut msg = Vec::with_capacity(VDA_MSG_HDR_LEN + payload.len());
    msg.extend_from_slice(&VD_AGENT_PROTOCOL.to_le_bytes());
    msg.extend_from_slice(&msg_type.to_le_bytes());
    msg.extend_from_slice(&0u64.to_le_bytes()); // opaque
    msg.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    msg.extend_from_slice(payload);

    let chunk_count = msg.len().div_ceil(VD_AGENT_MAX_DATA_SIZE);
    let mut out = Vec::with_capacity(msg.len() + chunk_count * VDI_CHUNK_HDR_LEN);
    for chunk in msg.chunks(VD_AGENT_MAX_DATA_SIZE) {
        out.extend_from_slice(&port.to_le_bytes());
        out.extend_from_slice(&(chunk.len() as u32).to_le_bytes());
        out.extend_from_slice(chunk);
    }
    out
}

/// Tell the agent to give up a file and to delete what it has of it.
pub fn cancel_transfer(id: u32) -> Vec<u8> {
    let payload = [id.to_le_bytes(), FILE_CANCELLED.to_le_bytes()].concat();
    encode_message(VDP_CLIENT_PORT, VD_AGENT_FILE_XFER_STATUS, &payload)
}

/// Stateful streaming decoder for `VDIChunkHeader` + `VDAgentMessage`.
#[derive(Clone, Default, Serialize, Deserialize)]
pub struct VdaDecoder {
    hdr_buf: [u8; VDI_CHUNK_HDR_LEN],
    hdr_pos: usize,
    chunk_port: u32,
    chunk_rem: usize,

    msg_hdr_buf: [u8; VDA_MSG_HDR_LEN],
    msg_hdr_pos: usize,
    msg_type: u32,
    msg_expected: usize,
    msg_payload: Vec<u8>,
    in_msg_payload: bool,
}

impl VdaDecoder {
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    fn reset_message(&mut self) {
        self.msg_hdr_pos = 0;
        self.msg_type = 0;
        self.msg_expected = 0;
        self.msg_payload.clear();
        self.in_msg_payload = false;
    }

    pub fn push(&mut self, mut bytes: &[u8]) -> Vec<VdaMessage> {
        let mut out = Vec::new();
        while !bytes.is_empty() {
            if self.chunk_rem == 0 {
                let need = VDI_CHUNK_HDR_LEN - self.hdr_pos;
                let take = need.min(bytes.len());
                self.hdr_buf[self.hdr_pos..self.hdr_pos + take].copy_from_slice(&bytes[..take]);
                self.hdr_pos += take;
                bytes = &bytes[take..];
                if self.hdr_pos < VDI_CHUNK_HDR_LEN {
                    break;
                }
                self.hdr_pos = 0;
                let port = u32::from_le_bytes(self.hdr_buf[0..4].try_into().unwrap());
                let size = u32::from_le_bytes(self.hdr_buf[4..8].try_into().unwrap()) as usize;
                if size > MAX_CHUNK_SIZE {
                    tracing::warn!(port, size, "invalid VDI chunk size; resetting decoder");
                    self.reset();
                    break;
                }
                self.chunk_port = port;
                self.chunk_rem = size;
                continue;
            }

            let take = self.chunk_rem.min(bytes.len());
            let slice = &bytes[..take];
            self.chunk_rem -= take;
            bytes = &bytes[take..];

            if self.chunk_port != VDP_CLIENT_PORT {
                // Ignore server-port traffic without disturbing client-port reassembly.
                continue;
            }
            self.push_client_bytes(slice, &mut out);
        }
        out
    }

    fn push_client_bytes(&mut self, mut data: &[u8], out: &mut Vec<VdaMessage>) {
        while !data.is_empty() {
            if !self.in_msg_payload {
                let need = VDA_MSG_HDR_LEN - self.msg_hdr_pos;
                let take = need.min(data.len());
                self.msg_hdr_buf[self.msg_hdr_pos..self.msg_hdr_pos + take]
                    .copy_from_slice(&data[..take]);
                self.msg_hdr_pos += take;
                data = &data[take..];
                if self.msg_hdr_pos < VDA_MSG_HDR_LEN {
                    break;
                }
                let protocol = u32::from_le_bytes(self.msg_hdr_buf[0..4].try_into().unwrap());
                let msg_type = u32::from_le_bytes(self.msg_hdr_buf[4..8].try_into().unwrap());
                let size =
                    u32::from_le_bytes(self.msg_hdr_buf[16..20].try_into().unwrap()) as usize;
                if protocol != VD_AGENT_PROTOCOL || size > MAX_MESSAGE_SIZE {
                    tracing::warn!(
                        protocol,
                        msg_type,
                        size,
                        "invalid VDAgent message header; resetting stream"
                    );
                    self.reset_message();
                    return;
                }
                self.msg_hdr_pos = 0;
                self.msg_type = msg_type;
                self.msg_expected = size;
                self.msg_payload.clear();
                if size == 0 {
                    out.push(VdaMessage {
                        msg_type,
                        payload: Vec::new(),
                    });
                } else {
                    self.in_msg_payload = true;
                }
            } else {
                let need = self.msg_expected - self.msg_payload.len();
                let take = need.min(data.len());
                self.msg_payload.extend_from_slice(&data[..take]);
                data = &data[take..];
                if self.msg_payload.len() == self.msg_expected {
                    let msg = VdaMessage {
                        msg_type: self.msg_type,
                        payload: std::mem::take(&mut self.msg_payload),
                    };
                    self.reset_message();
                    out.push(msg);
                }
            }
        }
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct HostClipboardData {
    pub text: Option<String>,
    pub png: Option<Vec<u8>>,
    pub dib: Option<Vec<u8>>,
}

impl HostClipboardData {
    pub fn is_empty(&self) -> bool {
        self.text.is_none() && self.png.is_none() && self.dib.is_none()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostAction {
    ProbeHostClipboard,
    ReadHostFormat(u32),
    WriteHostClipboard(HostClipboardData),
    ReadyChanged(bool),
    FileStatus(FileStatus),
}

/// What the agent says about a file that it gets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileStatus {
    pub id: u32,
    pub result: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
enum Owner {
    None,
    Host,
    Guest,
}

struct PendingFetch {
    current: u32,
    remaining: VecDeque<u32>,
    started: Instant,
    acc: HostClipboardData,
}

pub struct VdaEngine {
    mode: ClipboardMode,
    sync_active: bool,
    guest_open: bool,
    ready: bool,
    decoder: VdaDecoder,

    guest_selection: bool,
    guest_max_clipboard: bool,
    guest_lineend_lf: bool,
    guest_lineend_crlf: bool,
    guest_no_release_on_regrab: bool,
    guest_refuses_files: bool,

    /// The file that the agent gets now.
    pub transfer: Option<u32>,

    owner: Owner,
    pending_fetch: Option<PendingFetch>,
}

saved! {
    /// What the guest's agent knows about this side. A fetch from the guest
    /// that is under way is abandoned.
    pub struct SavedEngine of VdaEngine {
        guest_open: bool,
        ready: bool,
        decoder: VdaDecoder,
        guest_selection: bool,
        guest_max_clipboard: bool,
        guest_lineend_lf: bool,
        guest_lineend_crlf: bool,
        guest_no_release_on_regrab: bool,
        #[serde(default)]
        guest_refuses_files: bool,
        /// Also abandoned, but the agent has to be told.
        #[serde(default)]
        transfer: Option<u32>,
        owner: Owner,
    }
}

impl VdaEngine {
    pub fn save(&self) -> SavedEngine {
        self.save_fields()
    }

    pub fn restore(&mut self, saved: SavedEngine) {
        self.load_fields(saved);
    }

    pub fn new(mode: ClipboardMode) -> Self {
        Self {
            mode,
            sync_active: false,
            guest_open: false,
            ready: false,
            decoder: VdaDecoder::default(),
            guest_selection: false,
            guest_max_clipboard: false,
            guest_lineend_lf: false,
            guest_lineend_crlf: false,
            guest_no_release_on_regrab: false,
            guest_refuses_files: false,
            transfer: None,
            owner: Owner::None,
            pending_fetch: None,
        }
    }

    pub fn is_ready(&self) -> bool {
        self.ready
    }

    pub fn takes_files(&self) -> bool {
        self.ready && !self.guest_refuses_files
    }

    /// Begin with the next file. Its number differs from all that an agent may
    /// remember, also from before a restore.
    pub fn new_transfer(&mut self) -> u32 {
        let id = Uuid::new_v4().as_fields().0;
        self.transfer = Some(id);
        id
    }

    pub fn guest_crlf_only(&self) -> bool {
        self.guest_lineend_crlf && !self.guest_lineend_lf
    }

    fn reset_guest_state(&mut self, actions: &mut Vec<HostAction>) {
        let was_ready = self.ready;
        self.guest_open = false;
        self.ready = false;
        self.decoder.reset();
        self.guest_selection = false;
        self.guest_max_clipboard = false;
        self.guest_lineend_lf = false;
        self.guest_lineend_crlf = false;
        self.guest_no_release_on_regrab = false;
        self.guest_refuses_files = false;
        self.transfer = None;
        self.owner = Owner::None;
        self.pending_fetch = None;
        if was_ready {
            actions.push(HostAction::ReadyChanged(false));
        }
    }

    pub fn on_guest_connected(&mut self) -> (Vec<u8>, Vec<HostAction>) {
        let mut actions = Vec::new();
        self.reset_guest_state(&mut actions);
        self.guest_open = true;
        let bytes = Self::encode_announce_caps(true);
        (bytes, actions)
    }

    pub fn on_guest_disconnected(&mut self) -> (Vec<u8>, Vec<HostAction>) {
        let mut actions = Vec::new();
        self.reset_guest_state(&mut actions);
        (Vec::new(), actions)
    }

    pub fn on_reset(&mut self) -> (Vec<u8>, Vec<HostAction>) {
        self.on_guest_disconnected()
    }

    pub fn on_sync_active_changed(&mut self, active: bool) -> (Vec<u8>, Vec<HostAction>) {
        if active == self.sync_active {
            return (Vec::new(), Vec::new());
        }
        self.sync_active = active;
        let mut out = Vec::new();
        let mut actions = Vec::new();
        if !active {
            self.pending_fetch = None;
            if self.ready && self.owner == Owner::Host {
                out.extend_from_slice(&self.encode_release());
                self.owner = Owner::None;
            }
        } else if self.ready && self.mode.allows_host_to_guest() {
            actions.push(HostAction::ProbeHostClipboard);
        }
        (out, actions)
    }

    pub fn on_host_formats_available(&mut self, formats: &[u32]) -> (Vec<u8>, Vec<HostAction>) {
        if !self.ready || !self.sync_active || !self.mode.allows_host_to_guest() {
            return (Vec::new(), Vec::new());
        }
        let mut out = Vec::new();
        if formats.is_empty() {
            if self.owner == Owner::Host {
                out.extend_from_slice(&self.encode_release());
                self.owner = Owner::None;
            }
            return (out, Vec::new());
        }
        if self.owner == Owner::Host && !self.guest_no_release_on_regrab {
            out.extend_from_slice(&self.encode_release());
        }
        out.extend_from_slice(&self.encode_grab(formats));
        self.owner = Owner::Host;
        (out, Vec::new())
    }

    pub fn on_host_data_reply(
        &mut self,
        req_type: u32,
        data: Option<Vec<u8>>,
    ) -> (Vec<u8>, Vec<HostAction>) {
        if !self.ready {
            return (Vec::new(), Vec::new());
        }
        let out = match data {
            Some(bytes) if bytes.len() <= MAX_CLIPBOARD_BYTES => {
                self.encode_clipboard(SELECTION_CLIPBOARD, req_type, &bytes)
            }
            _ => self.encode_clipboard(SELECTION_CLIPBOARD, CLIPBOARD_NONE, &[]),
        };
        (out, Vec::new())
    }

    pub fn on_guest_bytes(&mut self, bytes: &[u8]) -> (Vec<u8>, Vec<HostAction>) {
        if !self.guest_open {
            return (Vec::new(), Vec::new());
        }
        if let Some(fetch) = &self.pending_fetch
            && fetch.started.elapsed() >= FETCH_TIMEOUT
        {
            tracing::debug!("guest clipboard fetch timed out");
            self.pending_fetch = None;
        }
        let mut out = Vec::new();
        let mut actions = Vec::new();
        for msg in self.decoder.push(bytes) {
            self.handle_message(msg, &mut out, &mut actions);
        }
        (out, actions)
    }

    fn handle_message(
        &mut self,
        msg: VdaMessage,
        out: &mut Vec<u8>,
        actions: &mut Vec<HostAction>,
    ) {
        match msg.msg_type {
            VD_AGENT_ANNOUNCE_CAPABILITIES => {
                self.handle_announce_caps(&msg.payload, out, actions);
            }
            VD_AGENT_CLIPBOARD_GRAB => self.handle_grab(&msg.payload, out),
            VD_AGENT_CLIPBOARD_REQUEST => self.handle_request(&msg.payload, out, actions),
            VD_AGENT_CLIPBOARD => self.handle_clipboard(&msg.payload, out, actions),
            VD_AGENT_CLIPBOARD_RELEASE => self.handle_release(&msg.payload),
            VD_AGENT_FILE_XFER_STATUS => self.handle_file_status(&msg.payload, out, actions),
            _ => (),
        }
    }

    fn handle_file_status(
        &mut self,
        payload: &[u8],
        out: &mut Vec<u8>,
        actions: &mut Vec<HostAction>,
    ) {
        if payload.len() < 8 {
            return;
        }
        let (id, result) = (u32_at(payload, 0), u32_at(payload, 4));
        if self.transfer == Some(id) {
            actions.push(HostAction::FileStatus(FileStatus { id, result }));
        } else if result == FILE_CAN_SEND_DATA {
            // The rest of this file is not coming. That happens if the memory
            // of the guest was saved just after the offer.
            out.extend(cancel_transfer(id));
        }
    }

    fn handle_announce_caps(
        &mut self,
        payload: &[u8],
        out: &mut Vec<u8>,
        actions: &mut Vec<HostAction>,
    ) {
        if payload.len() < 4 {
            return;
        }
        let request = u32::from_le_bytes(payload[0..4].try_into().unwrap());
        let caps_word = if payload.len() >= 8 {
            u32::from_le_bytes(payload[4..8].try_into().unwrap())
        } else {
            0
        };
        self.guest_selection = caps_word & (1 << CAP_CLIPBOARD_SELECTION) != 0;
        self.guest_max_clipboard = caps_word & (1 << CAP_MAX_CLIPBOARD) != 0;
        self.guest_lineend_lf = caps_word & (1 << CAP_GUEST_LINEEND_LF) != 0;
        self.guest_lineend_crlf = caps_word & (1 << CAP_GUEST_LINEEND_CRLF) != 0;
        self.guest_no_release_on_regrab =
            caps_word & (1 << CAP_CLIPBOARD_NO_RELEASE_ON_REGRAB) != 0;
        self.guest_refuses_files = caps_word & (1 << CAP_FILE_XFER_DISABLED) != 0;

        if request != 0 {
            out.extend_from_slice(&Self::encode_announce_caps(false));
        }
        if self.guest_max_clipboard {
            out.extend_from_slice(&encode_message(
                VDP_CLIENT_PORT,
                VD_AGENT_MAX_CLIPBOARD,
                &(MAX_CLIPBOARD_BYTES as i32).to_le_bytes(),
            ));
        }
        if !self.ready {
            self.ready = true;
            actions.push(HostAction::ReadyChanged(true));
        }
        if self.sync_active && self.mode.allows_host_to_guest() {
            actions.push(HostAction::ProbeHostClipboard);
        }
    }

    fn parse_selection<'a>(&self, payload: &'a [u8]) -> Option<(u8, &'a [u8])> {
        if self.guest_selection {
            if payload.len() < 4 {
                return None;
            }
            Some((payload[0], &payload[4..]))
        } else {
            Some((SELECTION_CLIPBOARD, payload))
        }
    }

    fn handle_grab(&mut self, payload: &[u8], out: &mut Vec<u8>) {
        let Some((selection, rest)) = self.parse_selection(payload) else {
            return;
        };
        if selection != SELECTION_CLIPBOARD {
            return;
        }
        if !self.sync_active || !self.mode.allows_guest_to_host() {
            return;
        }
        let mut has_text = false;
        let mut has_png = false;
        let mut has_bmp = false;
        for chunk in rest.as_chunks::<4>().0 {
            match u32::from_le_bytes(*chunk) {
                CLIPBOARD_UTF8_TEXT => has_text = true,
                CLIPBOARD_IMAGE_PNG => has_png = true,
                CLIPBOARD_IMAGE_BMP => has_bmp = true,
                _ => (),
            }
        }
        let mut queue = VecDeque::new();
        if has_text {
            queue.push_back(CLIPBOARD_UTF8_TEXT);
        }
        if has_png {
            queue.push_back(CLIPBOARD_IMAGE_PNG);
        } else if has_bmp {
            queue.push_back(CLIPBOARD_IMAGE_BMP);
        }
        self.owner = Owner::Guest;
        let Some(first) = queue.pop_front() else {
            self.pending_fetch = None;
            return;
        };
        self.pending_fetch = Some(PendingFetch {
            current: first,
            remaining: queue,
            started: Instant::now(),
            acc: HostClipboardData::default(),
        });
        out.extend_from_slice(&self.encode_request(first));
    }

    fn handle_request(&mut self, payload: &[u8], out: &mut Vec<u8>, actions: &mut Vec<HostAction>) {
        let Some((selection, rest)) = self.parse_selection(payload) else {
            return;
        };
        if rest.len() < 4 {
            return;
        }
        let req_type = u32::from_le_bytes(rest[0..4].try_into().unwrap());
        let supported = matches!(
            req_type,
            CLIPBOARD_UTF8_TEXT | CLIPBOARD_IMAGE_PNG | CLIPBOARD_IMAGE_BMP
        );
        if selection != SELECTION_CLIPBOARD
            || !self.sync_active
            || !self.mode.allows_host_to_guest()
            || !supported
        {
            out.extend_from_slice(&self.encode_clipboard(selection, CLIPBOARD_NONE, &[]));
            return;
        }
        actions.push(HostAction::ReadHostFormat(req_type));
    }

    fn handle_clipboard(
        &mut self,
        payload: &[u8],
        out: &mut Vec<u8>,
        actions: &mut Vec<HostAction>,
    ) {
        let Some((selection, rest)) = self.parse_selection(payload) else {
            return;
        };
        if selection != SELECTION_CLIPBOARD
            || !self.sync_active
            || !self.mode.allows_guest_to_host()
            || rest.len() < 4
        {
            return;
        }
        let data_type = u32::from_le_bytes(rest[0..4].try_into().unwrap());
        let body = &rest[4..];
        let Some(mut fetch) = self.pending_fetch.take() else {
            return;
        };
        if data_type != CLIPBOARD_NONE && data_type != fetch.current {
            self.pending_fetch = Some(fetch);
            return;
        }
        if data_type != CLIPBOARD_NONE && body.len() <= MAX_CLIPBOARD_BYTES {
            match data_type {
                CLIPBOARD_UTF8_TEXT => {
                    fetch.acc.text = Some(guest_text_to_host(body));
                }
                CLIPBOARD_IMAGE_PNG => {
                    if body.starts_with(&PNG_SIGNATURE) {
                        match png_to_dib(body) {
                            Ok(dib) => {
                                fetch.acc.png = Some(body.to_vec());
                                fetch.acc.dib = Some(dib);
                            }
                            Err(err) => {
                                tracing::warn!(%err, "failed to convert guest PNG to DIB");
                            }
                        }
                    }
                }
                CLIPBOARD_IMAGE_BMP => match bmp_to_dib_and_png(body) {
                    Ok((dib, png)) => {
                        fetch.acc.dib = Some(dib);
                        fetch.acc.png = Some(png);
                    }
                    Err(err) => {
                        tracing::warn!(%err, "failed to convert guest BMP to PNG/DIB");
                    }
                },
                _ => (),
            }
        }
        if let Some(next) = fetch.remaining.pop_front() {
            fetch.current = next;
            fetch.started = Instant::now();
            self.pending_fetch = Some(fetch);
            out.extend_from_slice(&self.encode_request(next));
        } else if !fetch.acc.is_empty() {
            actions.push(HostAction::WriteHostClipboard(fetch.acc));
        }
    }

    fn handle_release(&mut self, payload: &[u8]) {
        let Some((selection, _)) = self.parse_selection(payload) else {
            return;
        };
        if selection != SELECTION_CLIPBOARD {
            return;
        }
        self.pending_fetch = None;
        if self.owner == Owner::Guest {
            self.owner = Owner::None;
        }
    }

    fn encode_announce_caps(request: bool) -> Vec<u8> {
        let mut payload = [0u8; 8];
        payload[0..4].copy_from_slice(&u32::from(request).to_le_bytes());
        payload[4..8].copy_from_slice(&HOST_CAPS.to_le_bytes());
        encode_message(VDP_CLIENT_PORT, VD_AGENT_ANNOUNCE_CAPABILITIES, &payload)
    }

    fn push_selection_hdr(&self, payload: &mut Vec<u8>, selection: u8) {
        if self.guest_selection {
            payload.extend_from_slice(&[selection, 0, 0, 0]);
        }
    }

    fn encode_grab(&self, formats: &[u32]) -> Vec<u8> {
        let mut payload = Vec::with_capacity(4 + formats.len() * 4);
        self.push_selection_hdr(&mut payload, SELECTION_CLIPBOARD);
        for fmt in formats {
            payload.extend_from_slice(&fmt.to_le_bytes());
        }
        encode_message(VDP_CLIENT_PORT, VD_AGENT_CLIPBOARD_GRAB, &payload)
    }

    fn encode_request(&self, req_type: u32) -> Vec<u8> {
        let mut payload = Vec::with_capacity(8);
        self.push_selection_hdr(&mut payload, SELECTION_CLIPBOARD);
        payload.extend_from_slice(&req_type.to_le_bytes());
        encode_message(VDP_CLIENT_PORT, VD_AGENT_CLIPBOARD_REQUEST, &payload)
    }

    fn encode_release(&self) -> Vec<u8> {
        let mut payload = Vec::with_capacity(4);
        self.push_selection_hdr(&mut payload, SELECTION_CLIPBOARD);
        encode_message(VDP_CLIENT_PORT, VD_AGENT_CLIPBOARD_RELEASE, &payload)
    }

    fn encode_clipboard(&self, selection: u8, data_type: u32, data: &[u8]) -> Vec<u8> {
        let mut payload = Vec::with_capacity(8 + data.len());
        self.push_selection_hdr(&mut payload, selection);
        payload.extend_from_slice(&data_type.to_le_bytes());
        payload.extend_from_slice(data);
        encode_message(VDP_CLIENT_PORT, VD_AGENT_CLIPBOARD, &payload)
    }
}

/// Converts Windows clipboard UTF-8 text to guest line endings without a trailing NUL.
pub fn host_text_to_guest(text: &str, guest_crlf_only: bool) -> Vec<u8> {
    if guest_crlf_only {
        text.as_bytes().to_vec()
    } else {
        text.replace("\r\n", "\n").into_bytes()
    }
}

/// Decodes guest UTF-8 clipboard bytes (stripping trailing NULs) and normalizes
/// standalone LF line endings to CRLF for Windows applications.
pub fn guest_text_to_host(bytes: &[u8]) -> String {
    let trimmed = match bytes.iter().rposition(|&b| b != 0) {
        Some(idx) => &bytes[..=idx],
        None => &[],
    };
    let s = String::from_utf8_lossy(trimmed);
    let mut out = String::with_capacity(s.len());
    let mut prev_cr = false;
    for ch in s.chars() {
        if ch == '\n' && !prev_cr {
            out.push('\r');
        }
        out.push(ch);
        prev_cr = ch == '\r';
    }
    out
}

fn u16_at(bytes: &[u8], off: usize) -> u16 {
    u16::from_le_bytes(bytes[off..off + 2].try_into().unwrap())
}

fn u32_at(bytes: &[u8], off: usize) -> u32 {
    u32::from_le_bytes(bytes[off..off + 4].try_into().unwrap())
}

fn i32_at(bytes: &[u8], off: usize) -> i32 {
    i32::from_le_bytes(bytes[off..off + 4].try_into().unwrap())
}

fn bit_mask_shift_and_scale(val: u32, mask: u32) -> u8 {
    if mask == 0 {
        return 0;
    }
    let shift = mask.trailing_zeros();
    let max_val = mask >> shift;
    let raw = (val & mask) >> shift;
    if max_val == 255 {
        raw as u8
    } else {
        ((u64::from(raw) * 255 + u64::from(max_val) / 2) / u64::from(max_val)).min(255) as u8
    }
}

struct DibHeader {
    width: u32,
    height: u32,
    top_down: bool,
    bit_count: u16,
    compression: u32,
    pixel_offset: usize,
    r_mask: u32,
    g_mask: u32,
    b_mask: u32,
    a_mask: u32,
}

fn parse_dib_header(dib: &[u8]) -> Result<DibHeader> {
    ensure!(dib.len() >= 40, "DIB header too short");
    let bi_size = u32_at(dib, 0) as usize;
    ensure!(
        bi_size >= 40 && bi_size <= dib.len(),
        "invalid DIB header size {bi_size}"
    );
    let width_raw = i32_at(dib, 4);
    let height_raw = i32_at(dib, 8);
    let planes = u16_at(dib, 12);
    let bit_count = u16_at(dib, 14);
    let compression = u32_at(dib, 16);
    let clr_used = u32_at(dib, 32) as usize;

    ensure!(
        width_raw > 0 && (width_raw as u32) <= MAX_IMAGE_DIM,
        "invalid DIB width {width_raw}"
    );
    let height = height_raw.unsigned_abs();
    ensure!(
        height > 0 && height <= MAX_IMAGE_DIM,
        "invalid DIB height {height_raw}"
    );
    ensure!(planes == 1, "unsupported DIB plane count {planes}");

    let width = width_raw as u32;
    let top_down = height_raw < 0;

    let mut pixel_offset = bi_size;
    let (mut r_mask, mut g_mask, mut b_mask, mut a_mask) = (
        0x00ff_0000u32,
        0x0000_ff00u32,
        0x0000_00ffu32,
        0x0000_0000u32,
    );

    if compression == BI_BITFIELDS {
        ensure!(bit_count == 32, "unsupported BI_BITFIELDS bpp {bit_count}");
        if bi_size >= 52 {
            r_mask = u32_at(dib, 40);
            g_mask = u32_at(dib, 44);
            b_mask = u32_at(dib, 48);
            if bi_size >= 56 {
                a_mask = u32_at(dib, 52);
            }
            // Windows writes the masks again after the header if it derives
            // this format from another one.
            let pixels = u64::from(width) * u64::from(height) * 4;
            let rest = &dib[bi_size..];
            if rest.starts_with(&dib[40..52]) && rest.len() as u64 >= pixels + 12 {
                pixel_offset += 12;
            }
        } else {
            ensure!(dib.len() >= bi_size + 12, "truncated BI_BITFIELDS masks");
            r_mask = u32_at(dib, bi_size);
            g_mask = u32_at(dib, bi_size + 4);
            b_mask = u32_at(dib, bi_size + 8);
            pixel_offset += 12;
        }
    } else if compression == BI_RGB {
        if bit_count == 32 && bi_size >= 56 {
            let mr = u32_at(dib, 40);
            let mg = u32_at(dib, 44);
            let mb = u32_at(dib, 48);
            if mr != 0 || mg != 0 || mb != 0 {
                r_mask = mr;
                g_mask = mg;
                b_mask = mb;
                a_mask = u32_at(dib, 52);
            } else {
                a_mask = 0xff00_0000;
            }
        } else if bit_count == 32 {
            a_mask = 0xff00_0000;
        }
    } else {
        bail!("unsupported DIB compression {compression}");
    }

    if clr_used > 0 {
        pixel_offset = pixel_offset
            .checked_add(
                clr_used
                    .checked_mul(4)
                    .ok_or_else(|| anyhow::anyhow!("palette overflow"))?,
            )
            .ok_or_else(|| anyhow::anyhow!("palette offset overflow"))?;
    }
    ensure!(pixel_offset <= dib.len(), "DIB pixel offset out of range");

    Ok(DibHeader {
        width,
        height,
        top_down,
        bit_count,
        compression,
        pixel_offset,
        r_mask,
        g_mask,
        b_mask,
        a_mask,
    })
}

/// Converts a Windows `CF_DIB` / `CF_DIBV5` buffer (24-bit `BI_RGB`, 32-bit
/// `BI_RGB`, or 32-bit `BI_BITFIELDS`) to PNG.
pub fn dib_to_png(dib: &[u8]) -> Result<Vec<u8>> {
    let hdr = parse_dib_header(dib)?;
    let w = hdr.width as usize;
    let h = hdr.height as usize;
    let pixels_count = w
        .checked_mul(h)
        .ok_or_else(|| anyhow::anyhow!("image dimensions overflow"))?;
    ensure!(
        pixels_count
            .checked_mul(4)
            .is_some_and(|n| n <= MAX_DECODED_IMAGE_BYTES),
        "DIB image too large"
    );

    let (stride, src_bpp) = match hdr.bit_count {
        24 => ((w * 3 + 3) & !3, 3usize),
        32 => (w * 4, 4usize),
        other => bail!("unsupported DIB bit count {other}"),
    };
    let needed = stride
        .checked_mul(h)
        .ok_or_else(|| anyhow::anyhow!("DIB stride overflow"))?;
    ensure!(
        dib.len() - hdr.pixel_offset >= needed,
        "truncated DIB pixel data"
    );

    let src = &dib[hdr.pixel_offset..hdr.pixel_offset + needed];
    let mut use_alpha = hdr.bit_count == 32 && hdr.a_mask != 0;

    if use_alpha {
        // GDI / PrtScn 32-bit BI_RGB DIBs frequently fill every alpha byte with 0x00.
        // Treat an all-zero alpha channel as opaque so screenshots stay visible.
        let mut any_nonzero_alpha = false;
        'scan: for y in 0..h {
            let row = &src[y * stride..y * stride + w * 4];
            for px in row.as_chunks::<4>().0 {
                let val = u32::from_le_bytes(*px);
                if val & hdr.a_mask != 0 {
                    any_nonzero_alpha = true;
                    break 'scan;
                }
            }
        }
        use_alpha = any_nonzero_alpha;
    }

    let out_bpp = if use_alpha { 4 } else { 3 };
    let mut out_pixels = vec![0u8; pixels_count * out_bpp];
    for dst_y in 0..h {
        let src_y = if hdr.top_down { dst_y } else { h - 1 - dst_y };
        let src_row = &src[src_y * stride..src_y * stride + w * src_bpp];
        let dst_row = &mut out_pixels[dst_y * w * out_bpp..(dst_y + 1) * w * out_bpp];
        if hdr.bit_count == 24 {
            for (d, s) in dst_row
                .as_chunks_mut::<3>()
                .0
                .iter_mut()
                .zip(src_row.as_chunks::<3>().0)
            {
                d[0] = s[2];
                d[1] = s[1];
                d[2] = s[0];
            }
        } else if hdr.compression == BI_RGB
            && hdr.r_mask == 0x00ff_0000
            && hdr.g_mask == 0x0000_ff00
            && hdr.b_mask == 0x0000_00ff
        {
            if use_alpha {
                for (d, s) in dst_row
                    .as_chunks_mut::<4>()
                    .0
                    .iter_mut()
                    .zip(src_row.as_chunks::<4>().0)
                {
                    d[0] = s[2];
                    d[1] = s[1];
                    d[2] = s[0];
                    d[3] = s[3];
                }
            } else {
                for (d, s) in dst_row
                    .as_chunks_mut::<3>()
                    .0
                    .iter_mut()
                    .zip(src_row.as_chunks::<4>().0)
                {
                    d[0] = s[2];
                    d[1] = s[1];
                    d[2] = s[0];
                }
            }
        } else {
            for (d, s) in dst_row
                .chunks_exact_mut(out_bpp)
                .zip(src_row.as_chunks::<4>().0)
            {
                let val = u32::from_le_bytes(*s);
                d[0] = bit_mask_shift_and_scale(val, hdr.r_mask);
                d[1] = bit_mask_shift_and_scale(val, hdr.g_mask);
                d[2] = bit_mask_shift_and_scale(val, hdr.b_mask);
                if use_alpha {
                    d[3] = bit_mask_shift_and_scale(val, hdr.a_mask);
                }
            }
        }
    }

    let mut png_out = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut png_out, hdr.width, hdr.height);
        encoder.set_color(if use_alpha {
            png::ColorType::Rgba
        } else {
            png::ColorType::Rgb
        });
        encoder.set_depth(png::BitDepth::Eight);
        encoder.set_compression(png::Compression::Fast);
        let mut writer = encoder.write_header()?;
        writer.write_image_data(&out_pixels)?;
    }
    ensure!(
        png_out.len() <= MAX_CLIPBOARD_BYTES,
        "encoded PNG exceeds clipboard limit"
    );
    Ok(png_out)
}

/// Prepends a 14-byte `BITMAPFILEHEADER` to a validated `CF_DIB` buffer.
pub fn dib_to_bmp(dib: &[u8]) -> Result<Vec<u8>> {
    let hdr = parse_dib_header(dib)?;
    let total = 14usize
        .checked_add(dib.len())
        .filter(|&n| n <= MAX_CLIPBOARD_BYTES)
        .ok_or_else(|| anyhow::anyhow!("BMP exceeds clipboard limit"))?;
    let off_bits = 14usize
        .checked_add(hdr.pixel_offset)
        .ok_or_else(|| anyhow::anyhow!("BMP pixel offset overflow"))?;
    let mut out = Vec::with_capacity(total);
    out.extend_from_slice(b"BM");
    out.extend_from_slice(&(total as u32).to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&(off_bits as u32).to_le_bytes());
    out.extend_from_slice(dib);
    Ok(out)
}

/// Decodes a PNG image to a bottom-up 24-bit `BI_RGB` `CF_DIB` buffer for
/// broad compatibility with Windows applications. Alpha is composited over white.
pub fn png_to_dib(png_bytes: &[u8]) -> Result<Vec<u8>> {
    ensure!(
        png_bytes.starts_with(&PNG_SIGNATURE),
        "invalid PNG signature"
    );
    let mut decoder = png::Decoder::new(Cursor::new(png_bytes));
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder.read_info()?;
    let info = reader.info();
    ensure!(
        info.width > 0
            && info.width <= MAX_IMAGE_DIM
            && info.height > 0
            && info.height <= MAX_IMAGE_DIM,
        "invalid PNG dimensions {}x{}",
        info.width,
        info.height
    );
    let width = info.width as usize;
    let height = info.height as usize;
    let color = info.color_type;
    let buf_size = reader
        .output_buffer_size()
        .ok_or_else(|| anyhow::anyhow!("PNG output buffer size overflow"))?;
    ensure!(buf_size <= MAX_DECODED_IMAGE_BYTES, "PNG image too large");

    let mut decoded = vec![0u8; buf_size];
    let frame = reader.next_frame(&mut decoded)?;
    let pixels = &decoded[..frame.buffer_size()];

    let row_stride = (width * 3 + 3) & !3;
    let pixel_bytes = row_stride
        .checked_mul(height)
        .ok_or_else(|| anyhow::anyhow!("DIB size overflow"))?;
    let total = 40usize
        .checked_add(pixel_bytes)
        .filter(|&n| n <= MAX_DECODED_IMAGE_BYTES)
        .ok_or_else(|| anyhow::anyhow!("DIB exceeds decoded limit"))?;

    let mut dib = vec![0u8; total];
    dib[0..4].copy_from_slice(&40u32.to_le_bytes()); // biSize
    dib[4..8].copy_from_slice(&(width as i32).to_le_bytes());
    dib[8..12].copy_from_slice(&(height as i32).to_le_bytes()); // positive = bottom-up
    dib[12..14].copy_from_slice(&1u16.to_le_bytes()); // biPlanes
    dib[14..16].copy_from_slice(&24u16.to_le_bytes()); // biBitCount
    dib[16..20].copy_from_slice(&BI_RGB.to_le_bytes());
    dib[20..24].copy_from_slice(&(pixel_bytes as u32).to_le_bytes());

    let blend = |c: u8, a: u8| -> u8 {
        let a16 = u16::from(a);
        ((u16::from(c) * a16 + 255 * (255 - a16) + 127) / 255) as u8
    };

    for src_y in 0..height {
        let dst_y = height - 1 - src_y;
        let dst_row = &mut dib[40 + dst_y * row_stride..40 + dst_y * row_stride + width * 3];
        match color {
            png::ColorType::Rgb => {
                let src_row = &pixels[src_y * width * 3..(src_y + 1) * width * 3];
                for (d, s) in dst_row
                    .as_chunks_mut::<3>()
                    .0
                    .iter_mut()
                    .zip(src_row.as_chunks::<3>().0)
                {
                    d[0] = s[2];
                    d[1] = s[1];
                    d[2] = s[0];
                }
            }
            png::ColorType::Rgba => {
                let src_row = &pixels[src_y * width * 4..(src_y + 1) * width * 4];
                for (d, s) in dst_row
                    .as_chunks_mut::<3>()
                    .0
                    .iter_mut()
                    .zip(src_row.as_chunks::<4>().0)
                {
                    let a = s[3];
                    d[0] = blend(s[2], a);
                    d[1] = blend(s[1], a);
                    d[2] = blend(s[0], a);
                }
            }
            png::ColorType::Grayscale => {
                let src_row = &pixels[src_y * width..(src_y + 1) * width];
                for (d, &g) in dst_row
                    .as_chunks_mut::<3>()
                    .0
                    .iter_mut()
                    .zip(src_row.iter())
                {
                    d[0] = g;
                    d[1] = g;
                    d[2] = g;
                }
            }
            png::ColorType::GrayscaleAlpha => {
                let src_row = &pixels[src_y * width * 2..(src_y + 1) * width * 2];
                for (d, s) in dst_row
                    .as_chunks_mut::<3>()
                    .0
                    .iter_mut()
                    .zip(src_row.as_chunks::<2>().0)
                {
                    let g = blend(s[0], s[1]);
                    d[0] = g;
                    d[1] = g;
                    d[2] = g;
                }
            }
            other => bail!("unsupported expanded PNG color type {other:?}"),
        }
    }
    Ok(dib)
}

pub fn png_to_bmp(png_bytes: &[u8]) -> Result<Vec<u8>> {
    dib_to_bmp(&png_to_dib(png_bytes)?)
}

pub fn bmp_to_dib_and_png(bmp: &[u8]) -> Result<(Vec<u8>, Vec<u8>)> {
    ensure!(bmp.len() >= 54 && &bmp[..2] == b"BM", "invalid BMP header");
    let dib = &bmp[14..];
    let png = dib_to_png(dib)?;
    Ok((dib.to_vec(), png))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decode_all(bytes: &[u8]) -> Vec<VdaMessage> {
        let mut dec = VdaDecoder::default();
        dec.push(bytes)
    }

    fn make_caps_msg(request: u32, caps: u32) -> Vec<u8> {
        let mut p = [0u8; 8];
        p[0..4].copy_from_slice(&request.to_le_bytes());
        p[4..8].copy_from_slice(&caps.to_le_bytes());
        encode_message(VDP_CLIENT_PORT, VD_AGENT_ANNOUNCE_CAPABILITIES, &p)
    }

    fn make_grab_msg(selection: u8, types: &[u32]) -> Vec<u8> {
        let mut p = vec![selection, 0, 0, 0];
        for t in types {
            p.extend_from_slice(&t.to_le_bytes());
        }
        encode_message(VDP_CLIENT_PORT, VD_AGENT_CLIPBOARD_GRAB, &p)
    }

    fn make_req_msg(selection: u8, req_type: u32) -> Vec<u8> {
        let mut p = vec![selection, 0, 0, 0];
        p.extend_from_slice(&req_type.to_le_bytes());
        encode_message(VDP_CLIENT_PORT, VD_AGENT_CLIPBOARD_REQUEST, &p)
    }

    fn make_clip_msg(selection: u8, data_type: u32, data: &[u8]) -> Vec<u8> {
        let mut p = vec![selection, 0, 0, 0];
        p.extend_from_slice(&data_type.to_le_bytes());
        p.extend_from_slice(data);
        encode_message(VDP_CLIENT_PORT, VD_AGENT_CLIPBOARD, &p)
    }

    fn make_release_msg(selection: u8) -> Vec<u8> {
        encode_message(
            VDP_CLIENT_PORT,
            VD_AGENT_CLIPBOARD_RELEASE,
            &[selection, 0, 0, 0],
        )
    }

    fn handshake(engine: &mut VdaEngine, guest_caps: u32) {
        let (out, _) = engine.on_guest_connected();
        let msgs = decode_all(&out);
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].msg_type, VD_AGENT_ANNOUNCE_CAPABILITIES);
        assert_eq!(u32_at(&msgs[0].payload, 0), 1);
        assert_eq!(u32_at(&msgs[0].payload, 4), HOST_CAPS);

        let (reply, actions) = engine.on_guest_bytes(&make_caps_msg(1, guest_caps));
        assert!(actions.contains(&HostAction::ReadyChanged(true)));
        let rmsgs = decode_all(&reply);
        assert_eq!(rmsgs[0].msg_type, VD_AGENT_ANNOUNCE_CAPABILITIES);
        assert_eq!(u32_at(&rmsgs[0].payload, 0), 0);
        if guest_caps & (1 << CAP_MAX_CLIPBOARD) != 0 {
            assert_eq!(rmsgs[1].msg_type, VD_AGENT_MAX_CLIPBOARD);
            assert_eq!(u32_at(&rmsgs[1].payload, 0), MAX_CLIPBOARD_BYTES as u32);
        }
    }

    #[test]
    fn chunked_streaming_and_server_port_isolation() {
        let big: Vec<u8> = (0..5000).map(|i| (i % 251) as u8).collect();
        let mut wire = encode_message(VDP_CLIENT_PORT, VD_AGENT_CLIPBOARD, &big);
        // Inject a VDP_SERVER_PORT chunk right between client chunks.
        let split_at = VDI_CHUNK_HDR_LEN + VD_AGENT_MAX_DATA_SIZE;
        let server = encode_message(VDP_SERVER_PORT, VD_AGENT_ANNOUNCE_CAPABILITIES, b"ignored");
        let tail = wire.split_off(split_at);
        wire.extend_from_slice(&server);
        wire.extend_from_slice(&tail);

        let mut dec = VdaDecoder::default();
        let mut got = Vec::new();
        for b in wire {
            got.extend(dec.push(&[b]));
        }
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].msg_type, VD_AGENT_CLIPBOARD);
        assert_eq!(got[0].payload, big);
    }

    #[test]
    fn capabilities_reannounce_and_primary_selection_ignored() {
        let mut engine = VdaEngine::new(ClipboardMode::Bidirectional);
        let caps = (1 << CAP_CLIPBOARD_BY_DEMAND)
            | (1 << CAP_CLIPBOARD_SELECTION)
            | (1 << CAP_MAX_CLIPBOARD)
            | (1 << CAP_GUEST_LINEEND_LF);
        handshake(&mut engine, caps);
        let (_, actions) = engine.on_sync_active_changed(true);
        assert_eq!(actions, vec![HostAction::ProbeHostClipboard]);

        // Re-announce caps (e.g., new user session) replies and re-probes.
        let (reply, actions) = engine.on_guest_bytes(&make_caps_msg(1, caps));
        assert!(actions.contains(&HostAction::ProbeHostClipboard));
        assert!(!actions.contains(&HostAction::ReadyChanged(true)));
        assert_eq!(
            decode_all(&reply)[0].msg_type,
            VD_AGENT_ANNOUNCE_CAPABILITIES
        );

        // PRIMARY selection (1) must be ignored in grab/request/release.
        let (out, actions) = engine.on_guest_bytes(&make_grab_msg(1, &[CLIPBOARD_UTF8_TEXT]));
        assert!(out.is_empty() && actions.is_empty());

        let (out, actions) = engine.on_guest_bytes(&make_req_msg(1, CLIPBOARD_UTF8_TEXT));
        assert!(actions.is_empty());
        let msgs = decode_all(&out);
        assert_eq!(msgs[0].msg_type, VD_AGENT_CLIPBOARD);
        assert_eq!(msgs[0].payload[0], 1);
        assert_eq!(u32_at(&msgs[0].payload, 4), CLIPBOARD_NONE);

        // CLIPBOARD selection (0) fetches text eagerly.
        let (out, _) = engine.on_guest_bytes(&make_grab_msg(0, &[CLIPBOARD_UTF8_TEXT]));
        let reqs = decode_all(&out);
        assert_eq!(reqs.len(), 1);
        assert_eq!(reqs[0].msg_type, VD_AGENT_CLIPBOARD_REQUEST);
        assert_eq!(u32_at(&reqs[0].payload, 4), CLIPBOARD_UTF8_TEXT);

        let (out, actions) =
            engine.on_guest_bytes(&make_clip_msg(0, CLIPBOARD_UTF8_TEXT, b"a\nb\0"));
        assert!(out.is_empty());
        assert_eq!(
            actions,
            vec![HostAction::WriteHostClipboard(HostClipboardData {
                text: Some("a\r\nb".into()),
                png: None,
                dib: None,
            })]
        );

        let (out, _) = engine.on_guest_bytes(&make_release_msg(0));
        assert!(out.is_empty());
    }

    #[test]
    fn direction_modes_and_pause_policy() {
        let caps = (1 << CAP_CLIPBOARD_BY_DEMAND) | (1 << CAP_CLIPBOARD_SELECTION);

        // HostToGuest ignores guest grabs, serves host grabs.
        let mut h2g = VdaEngine::new(ClipboardMode::HostToGuest);
        handshake(&mut h2g, caps);
        let _ = h2g.on_sync_active_changed(true);
        let (out, _) = h2g.on_guest_bytes(&make_grab_msg(0, &[CLIPBOARD_UTF8_TEXT]));
        assert!(out.is_empty());
        let (out, _) = h2g.on_host_formats_available(&[CLIPBOARD_UTF8_TEXT]);
        assert_eq!(decode_all(&out)[0].msg_type, VD_AGENT_CLIPBOARD_GRAB);
        let (_, actions) = h2g.on_guest_bytes(&make_req_msg(0, CLIPBOARD_UTF8_TEXT));
        assert_eq!(
            actions,
            vec![HostAction::ReadHostFormat(CLIPBOARD_UTF8_TEXT)]
        );

        // Pausing releases host ownership and rejects guest requests with NONE.
        let (out, _) = h2g.on_sync_active_changed(false);
        assert_eq!(decode_all(&out)[0].msg_type, VD_AGENT_CLIPBOARD_RELEASE);
        let (out, actions) = h2g.on_guest_bytes(&make_req_msg(0, CLIPBOARD_UTF8_TEXT));
        assert!(actions.is_empty());
        let msgs = decode_all(&out);
        assert_eq!(u32_at(&msgs[0].payload, 4), CLIPBOARD_NONE);

        // GuestToHost ignores host formats and rejects guest requests with NONE.
        let mut g2h = VdaEngine::new(ClipboardMode::GuestToHost);
        handshake(&mut g2h, caps);
        let _ = g2h.on_sync_active_changed(true);
        let (out, _) = g2h.on_host_formats_available(&[CLIPBOARD_UTF8_TEXT]);
        assert!(out.is_empty());
        let (out, actions) = g2h.on_guest_bytes(&make_req_msg(0, CLIPBOARD_UTF8_TEXT));
        assert!(actions.is_empty());
        assert_eq!(u32_at(&decode_all(&out)[0].payload, 4), CLIPBOARD_NONE);
    }

    #[test]
    fn line_endings() {
        assert_eq!(host_text_to_guest("a\r\nb\r\n", false), b"a\nb\n");
        assert_eq!(host_text_to_guest("a\r\nb", true), b"a\r\nb");
        assert_eq!(guest_text_to_host(b"a\nb\r\nc\0\0"), "a\r\nb\r\nc");
    }

    #[test]
    fn dib_bmp_png_round_trips() -> Result<()> {
        // 2x2 24-bit bottom-up BI_RGB DIB (row stride padded to 8 bytes).
        let mut dib24 = vec![0u8; 40 + 16];
        dib24[0..4].copy_from_slice(&40u32.to_le_bytes());
        dib24[4..8].copy_from_slice(&2i32.to_le_bytes());
        dib24[8..12].copy_from_slice(&2i32.to_le_bytes());
        dib24[12..14].copy_from_slice(&1u16.to_le_bytes());
        dib24[14..16].copy_from_slice(&24u16.to_le_bytes());
        // Bottom row (y=1): blue, green. Top row (y=0): red, white.
        dib24[40..46].copy_from_slice(&[255, 0, 0, 0, 255, 0]);
        dib24[48..54].copy_from_slice(&[0, 0, 255, 255, 255, 255]);

        let png = dib_to_png(&dib24)?;
        assert!(png.starts_with(&PNG_SIGNATURE));
        let bmp = dib_to_bmp(&dib24)?;
        assert_eq!(&bmp[..2], b"BM");
        let (dib_back, png_from_bmp) = bmp_to_dib_and_png(&bmp)?;
        assert_eq!(dib_back, dib24);
        assert_eq!(png_from_bmp, png);

        let round_dib = png_to_dib(&png)?;
        assert_eq!(round_dib[40..46], dib24[40..46]);
        assert_eq!(round_dib[48..54], dib24[48..54]);

        // 32-bit BI_RGB with all-zero alpha bytes must produce opaque RGB PNG.
        let mut dib32 = vec![0u8; 40 + 16];
        dib32[0..4].copy_from_slice(&40u32.to_le_bytes());
        dib32[4..8].copy_from_slice(&2i32.to_le_bytes());
        dib32[8..12].copy_from_slice(&(-2i32).to_le_bytes()); // top-down
        dib32[12..14].copy_from_slice(&1u16.to_le_bytes());
        dib32[14..16].copy_from_slice(&32u16.to_le_bytes());
        dib32[40..44].copy_from_slice(&[0, 0, 255, 0]); // red, alpha=0
        let png32 = dib_to_png(&dib32)?;
        let info = png::Decoder::new(Cursor::new(&png32)).read_info()?;
        assert_eq!(info.info().color_type, png::ColorType::Rgb);

        // 32-bit BI_BITFIELDS (40-byte header + 12-byte masks).
        let mut dib_bf = vec![0u8; 40 + 12 + 4];
        dib_bf[0..4].copy_from_slice(&40u32.to_le_bytes());
        dib_bf[4..8].copy_from_slice(&1i32.to_le_bytes());
        dib_bf[8..12].copy_from_slice(&1i32.to_le_bytes());
        dib_bf[12..14].copy_from_slice(&1u16.to_le_bytes());
        dib_bf[14..16].copy_from_slice(&32u16.to_le_bytes());
        dib_bf[16..20].copy_from_slice(&BI_BITFIELDS.to_le_bytes());
        dib_bf[40..44].copy_from_slice(&0x0000_00ffu32.to_le_bytes()); // R
        dib_bf[44..48].copy_from_slice(&0x0000_ff00u32.to_le_bytes()); // G
        dib_bf[48..52].copy_from_slice(&0x00ff_0000u32.to_le_bytes()); // B
        dib_bf[52..56].copy_from_slice(&[12, 34, 56, 0]);
        let png_bf = dib_to_png(&dib_bf)?;
        let mut r = png::Decoder::new(Cursor::new(&png_bf)).read_info()?;
        let mut px = vec![0u8; 3];
        r.next_frame(&mut px)?;
        assert_eq!(px, [12, 34, 56]);

        // Windows repeats the masks after a longer header, but others do not.
        dib_bf[40..44].copy_from_slice(&0x00ff_0000u32.to_le_bytes());
        dib_bf[48..52].copy_from_slice(&0x0000_00ffu32.to_le_bytes());
        let mut dib_v5 = dib_bf[..52].to_vec();
        dib_v5[0..4].copy_from_slice(&124u32.to_le_bytes());
        dib_v5.resize(124, 0);
        let mut repeated = dib_v5.clone();
        repeated.extend_from_slice(&dib_bf[40..52]);
        // This pixel looks like the first mask.
        for dib in [&mut dib_v5, &mut repeated] {
            dib.extend_from_slice(&[0, 0, 255, 0]);
            let png = dib_to_png(dib)?;
            let mut r = png::Decoder::new(Cursor::new(&png)).read_info()?;
            r.next_frame(&mut px)?;
            assert_eq!(px, [255, 0, 0]);
        }

        // Oversized dimensions rejected.
        let mut bad = vec![0u8; 40];
        bad[0..4].copy_from_slice(&40u32.to_le_bytes());
        bad[4..8].copy_from_slice(&9000i32.to_le_bytes());
        bad[8..12].copy_from_slice(&1i32.to_le_bytes());
        bad[12..14].copy_from_slice(&1u16.to_le_bytes());
        bad[14..16].copy_from_slice(&24u16.to_le_bytes());
        assert!(dib_to_png(&bad).is_err());
        Ok(())
    }
}
