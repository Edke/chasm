//! Framed stdin/stdout binary protocol between the host shim and the
//! persistent Android guest DEX helper (`GuestHelper`).
//!
//! Payloads are UTF-8 JSON (or a 1-byte flag for `OP_TREE`) and must never be
//! logged because `OP_SET_TEXT` carries user/agent text that may be a secret.

use std::io::{self, Read, Write};

use serde::{Deserialize, Serialize};

pub const HELLO_MAGIC: [u8; 12] = *b"CHASM_GUEST\x01";
pub const REQ_MAGIC: u32 = 0x4347_5251; // "CGRQ"
pub const RESP_MAGIC: u32 = 0x4347_5253; // "CGRS"
pub const PROTOCOL_VERSION: u16 = 1;
pub const MAX_PAYLOAD: usize = 4 * 1024 * 1024;

#[allow(dead_code)]
pub const OP_PING: u16 = 1;
#[allow(dead_code)]
pub const OP_FOCUS: u16 = 2;
pub const OP_TREE: u16 = 3;
pub const OP_SET_TEXT: u16 = 4;
pub const OP_SHUTDOWN: u16 = 5;

pub const STATUS_OK: u16 = 0;
#[allow(dead_code)]
pub const STATUS_ERR: u16 = 1;
#[allow(dead_code)]
pub const STATUS_UNSUPPORTED: u16 = 2;

/// Reads the initial version hello banner from the guest helper, skipping any
/// leading noise bytes up to a small cap in case Android's shell emits a line
/// before `app_process` starts.
pub fn read_hello(reader: &mut impl Read) -> io::Result<u64> {
    const MAX_PREFIX: usize = 4096;
    let mut matched = 0usize;
    let mut seen = 0usize;
    let mut byte = [0u8; 1];
    while matched < HELLO_MAGIC.len() {
        reader.read_exact(&mut byte)?;
        seen += 1;
        if seen > MAX_PREFIX + HELLO_MAGIC.len() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "guest helper hello banner not found",
            ));
        }
        if byte[0] == HELLO_MAGIC[matched] {
            matched += 1;
        } else if byte[0] == HELLO_MAGIC[0] {
            matched = 1;
        } else {
            matched = 0;
        }
    }
    let mut gen_bytes = [0u8; 8];
    reader.read_exact(&mut gen_bytes)?;
    Ok(u64::from_le_bytes(gen_bytes))
}

/// Encodes and writes one framed request to the guest helper.
pub fn write_request(
    writer: &mut impl Write,
    op: u16,
    req_id: u64,
    payload: &[u8],
) -> io::Result<()> {
    if payload.len() > MAX_PAYLOAD {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "guest request payload exceeds limit",
        ));
    }
    let mut header = [0u8; 20];
    header[0..4].copy_from_slice(&REQ_MAGIC.to_le_bytes());
    header[4..6].copy_from_slice(&PROTOCOL_VERSION.to_le_bytes());
    header[6..8].copy_from_slice(&op.to_le_bytes());
    header[8..16].copy_from_slice(&req_id.to_le_bytes());
    header[16..20].copy_from_slice(&(payload.len() as u32).to_le_bytes());
    writer.write_all(&header)?;
    if !payload.is_empty() {
        writer.write_all(payload)?;
    }
    writer.flush()
}

/// Decoded response frame from the guest helper.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResponseFrame {
    pub status: u16,
    pub req_id: u64,
    pub generation: u64,
    pub payload: Vec<u8>,
}

/// Reads one framed response from the guest helper.
pub fn read_response(reader: &mut impl Read) -> io::Result<ResponseFrame> {
    let mut header = [0u8; 28];
    reader.read_exact(&mut header)?;
    let magic = u32::from_le_bytes(header[0..4].try_into().unwrap());
    let version = u16::from_le_bytes(header[4..6].try_into().unwrap());
    let status = u16::from_le_bytes(header[6..8].try_into().unwrap());
    let req_id = u64::from_le_bytes(header[8..16].try_into().unwrap());
    let generation = u64::from_le_bytes(header[16..24].try_into().unwrap());
    let payload_len = u32::from_le_bytes(header[24..28].try_into().unwrap()) as usize;
    if magic != RESP_MAGIC {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid guest response magic",
        ));
    }
    if version != PROTOCOL_VERSION {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("unsupported guest protocol version {version}"),
        ));
    }
    if payload_len > MAX_PAYLOAD {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "guest response payload exceeds limit",
        ));
    }
    let mut payload = vec![0u8; payload_len];
    if payload_len > 0 {
        reader.read_exact(&mut payload)?;
    }
    Ok(ResponseFrame {
        status,
        req_id,
        generation,
        payload,
    })
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct GuestIme {
    pub state: String,
    #[serde(default)]
    pub rect: Option<[i32; 4]>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[allow(dead_code)]
pub struct GuestFocusNode {
    pub key: u64,
    #[serde(default)]
    pub package: Option<String>,
    #[serde(default)]
    pub class: Option<String>,
    #[serde(default)]
    pub view_id: Option<String>,
    #[serde(default)]
    pub editable: bool,
    #[serde(default)]
    pub password: bool,
    #[serde(default)]
    pub input_type: i32,
    #[serde(default)]
    pub focused: bool,
    #[serde(default)]
    pub bounds: [i32; 4],
    #[serde(default)]
    pub showing_hint: bool,
    #[serde(default)]
    pub secret_len: Option<usize>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[allow(dead_code)]
pub struct GuestFocusReply {
    #[serde(default)]
    pub generation: u64,
    #[serde(default)]
    pub event_seq: u64,
    #[serde(default)]
    pub guest_mono_ns: i64,
    #[serde(default)]
    pub display_w: i32,
    #[serde(default)]
    pub display_h: i32,
    #[serde(default)]
    pub top_package: Option<String>,
    #[serde(default)]
    pub ime: GuestIme,
    #[serde(default)]
    pub focused: Option<GuestFocusNode>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[allow(dead_code)]
pub struct GuestWindow {
    pub id: i32,
    #[serde(rename = "type")]
    pub kind: i32,
    #[serde(default)]
    pub layer: i32,
    #[serde(default)]
    pub active: bool,
    #[serde(default)]
    pub focused: bool,
    #[serde(default)]
    pub bounds: [i32; 4],
    #[serde(default)]
    pub title: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[allow(dead_code)]
pub struct GuestNode {
    pub key: u64,
    #[serde(default)]
    pub parent: Option<usize>,
    pub window_id: i32,
    pub window_type: i32,
    #[serde(default)]
    pub window_layer: i32,
    #[serde(default)]
    pub package: Option<String>,
    #[serde(default)]
    pub class: Option<String>,
    #[serde(default)]
    pub view_id: Option<String>,
    #[serde(default)]
    pub text: Option<String>,
    #[serde(default)]
    pub content_desc: Option<String>,
    #[serde(default)]
    pub hint: Option<String>,
    #[serde(default)]
    pub showing_hint: bool,
    #[serde(default)]
    pub secret_len: Option<usize>,
    #[serde(default)]
    pub bounds: [i32; 4],
    #[serde(default)]
    pub visible: bool,
    #[serde(default)]
    pub editable: bool,
    #[serde(default)]
    pub password: bool,
    #[serde(default)]
    pub input_type: i32,
    #[serde(default)]
    pub focused: bool,
    #[serde(default)]
    pub selected: bool,
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub scrollable: bool,
    #[serde(default)]
    pub clickable: bool,
    #[serde(default)]
    pub focusable: bool,
    #[serde(default)]
    pub checkable: bool,
    #[serde(default)]
    pub checked: bool,
    #[serde(default)]
    pub multiline: bool,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct GuestTreeReply {
    #[serde(default)]
    pub generation: u64,
    #[serde(default)]
    pub event_seq: u64,
    #[serde(default)]
    pub guest_mono_ns: i64,
    #[serde(default)]
    pub display_w: i32,
    #[serde(default)]
    pub display_h: i32,
    #[serde(default)]
    pub top_package: Option<String>,
    #[serde(default)]
    pub ime: GuestIme,
    #[serde(default)]
    pub focused: Option<GuestFocusNode>,
    #[serde(default)]
    pub windows: Vec<GuestWindow>,
    #[serde(default)]
    pub nodes: Vec<GuestNode>,
    #[serde(default)]
    pub truncated: bool,
    #[serde(default)]
    pub unseen_other: bool,
}

#[derive(Serialize)]
pub struct SetTextRequest<'a> {
    pub text: &'a str,
    pub replace: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expected_gen: Option<u64>,
    pub allow_secret: bool,
    pub budget_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deadline_guest_mono_ns: Option<i64>,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct SetTextReply {
    #[serde(default)]
    pub ok: bool,
    #[serde(default)]
    pub error: Option<String>,
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::*;

    #[test]
    fn hello_skips_shell_prefix_and_reads_generation() {
        let mut wire = b"warning: some shell line\n".to_vec();
        wire.extend_from_slice(&HELLO_MAGIC);
        wire.extend_from_slice(&0x0102_0304_0506_0708u64.to_le_bytes());
        let generation = read_hello(&mut Cursor::new(wire)).unwrap();
        assert_eq!(generation, 0x0102_0304_0506_0708);
    }

    #[test]
    fn request_and_response_framing_round_trip() {
        let mut req_buf = Vec::new();
        write_request(&mut req_buf, OP_SET_TEXT, 42, b"{\"text\":\"hi\"}").unwrap();
        assert_eq!(
            u32::from_le_bytes(req_buf[0..4].try_into().unwrap()),
            REQ_MAGIC
        );
        assert_eq!(
            u16::from_le_bytes(req_buf[4..6].try_into().unwrap()),
            PROTOCOL_VERSION
        );
        assert_eq!(
            u16::from_le_bytes(req_buf[6..8].try_into().unwrap()),
            OP_SET_TEXT
        );
        assert_eq!(u64::from_le_bytes(req_buf[8..16].try_into().unwrap()), 42);
        assert_eq!(u32::from_le_bytes(req_buf[16..20].try_into().unwrap()), 13);
        assert_eq!(&req_buf[20..], b"{\"text\":\"hi\"}");

        let body = b"{\"ok\":true}";
        let mut resp_buf = Vec::new();
        resp_buf.extend_from_slice(&RESP_MAGIC.to_le_bytes());
        resp_buf.extend_from_slice(&PROTOCOL_VERSION.to_le_bytes());
        resp_buf.extend_from_slice(&STATUS_OK.to_le_bytes());
        resp_buf.extend_from_slice(&42u64.to_le_bytes());
        resp_buf.extend_from_slice(&99u64.to_le_bytes());
        resp_buf.extend_from_slice(&(body.len() as u32).to_le_bytes());
        resp_buf.extend_from_slice(body);

        let frame = read_response(&mut Cursor::new(resp_buf)).unwrap();
        assert_eq!(frame.status, STATUS_OK);
        assert_eq!(frame.req_id, 42);
        assert_eq!(frame.generation, 99);
        assert_eq!(frame.payload, body);
    }

    #[test]
    fn rejects_bad_magic_and_oversized_payload() {
        let mut bad = vec![0u8; 28];
        assert!(read_response(&mut Cursor::new(bad.clone())).is_err());

        bad[0..4].copy_from_slice(&RESP_MAGIC.to_le_bytes());
        bad[4..6].copy_from_slice(&PROTOCOL_VERSION.to_le_bytes());
        bad[24..28].copy_from_slice(&((MAX_PAYLOAD as u32) + 1).to_le_bytes());
        assert!(read_response(&mut Cursor::new(bad)).is_err());
    }
}
