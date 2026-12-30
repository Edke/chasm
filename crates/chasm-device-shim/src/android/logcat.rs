//! Parser for Android binary `logcat -B` (`logger_entry`) streams.
//!
//! API 36 emits a 28-byte little-endian header:
//! - `0..2`: `len: u16` (payload length)
//! - `2..4`: `hdr_size: u16` (header length, >= 20, typically 28)
//! - `4..8`: `pid: i32`
//! - `8..12`: `tid: i32`
//! - `12..16`: `sec: u32`
//! - `16..20`: `nsec: u32`
//! - `20..24`: `lid: u32` (buffer id: 0=main, 1=radio, 2=events, 3=system, 4=crash)
//! - `24..28`: `uid: u32`

use chasm_device_protocol::journal::{LogLevel, LogLine};

pub const BUFFER_MAIN: u32 = 0;
pub const BUFFER_EVENTS: u32 = 2;
#[allow(dead_code)]
pub const BUFFER_SYSTEM: u32 = 3;
pub const BUFFER_CRASH: u32 = 4;

pub const PRIO_VERBOSE: u8 = 2;
pub const PRIO_DEBUG: u8 = 3;
pub const PRIO_INFO: u8 = 4;
pub const PRIO_WARN: u8 = 5;
pub const PRIO_ERROR: u8 = 6;
pub const PRIO_FATAL: u8 = 7;

const MIN_HDR_SIZE: usize = 20;
const MAX_HDR_SIZE: usize = 256;

/// One decoded text record from `logcat -B`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RawLogEntry {
    pub pid: i32,
    pub tid: i32,
    pub sec: u32,
    pub nsec: u32,
    pub buffer_id: u32,
    pub uid: u32,
    pub priority: u8,
    pub tag: String,
    pub message: String,
}

impl RawLogEntry {
    pub fn level(&self) -> LogLevel {
        match self.priority {
            PRIO_VERBOSE | PRIO_DEBUG => LogLevel::Debug,
            PRIO_INFO | PRIO_WARN => LogLevel::Info,
            PRIO_ERROR => LogLevel::Error,
            PRIO_FATAL.. => LogLevel::Fault,
            _ => LogLevel::Debug,
        }
    }

    /// Converts to a journal [`LogLine`], retaining a `[W] ` marker for
    /// warnings since the protocol maps both Info and Warn to `LogLevel::Info`.
    pub fn to_log_line(&self, process: String, subsystem: String) -> LogLine {
        let message = if self.priority == PRIO_WARN {
            format!("[W] {}", self.message)
        } else {
            self.message.clone()
        };
        LogLine {
            level: self.level(),
            process,
            subsystem,
            category: self.tag.clone(),
            message,
        }
    }

    /// Whether this entry should be kept under default filtering (drops
    /// verbose/debug chatter unless it belongs to crash diagnostics).
    pub fn keep_by_default(&self) -> bool {
        if self.buffer_id == BUFFER_CRASH {
            return true;
        }
        if matches!(
            self.tag.as_str(),
            "AndroidRuntime" | "DEBUG" | "libc" | "ActivityManager"
        ) {
            return true;
        }
        self.priority >= PRIO_INFO
    }
}

/// Incremental parser for fragmented `logcat -B` byte streams.
#[derive(Default)]
pub struct LogcatParser {
    buf: Vec<u8>,
}

impl LogcatParser {
    pub fn new() -> Self {
        Self {
            buf: Vec::with_capacity(8192),
        }
    }

    /// Appends `chunk` and returns all complete text log entries decoded so far.
    pub fn push(&mut self, chunk: &[u8]) -> Vec<RawLogEntry> {
        self.buf.extend_from_slice(chunk);
        let mut out = Vec::new();
        let mut offset = 0usize;

        while self.buf.len().saturating_sub(offset) >= 4 {
            let payload_len = u16::from_le_bytes([self.buf[offset], self.buf[offset + 1]]) as usize;
            let hdr_size =
                u16::from_le_bytes([self.buf[offset + 2], self.buf[offset + 3]]) as usize;

            if !(MIN_HDR_SIZE..=MAX_HDR_SIZE).contains(&hdr_size) {
                // Resynchronize by advancing one byte on corrupt stream data.
                offset += 1;
                continue;
            }
            let total = hdr_size + payload_len;
            if self.buf.len() - offset < total {
                break;
            }

            let hdr = &self.buf[offset..offset + hdr_size];
            let payload = &self.buf[offset + hdr_size..offset + total];
            offset += total;

            let pid = i32::from_le_bytes(hdr[4..8].try_into().unwrap());
            let tid = i32::from_le_bytes(hdr[8..12].try_into().unwrap());
            let sec = u32::from_le_bytes(hdr[12..16].try_into().unwrap());
            let nsec = u32::from_le_bytes(hdr[16..20].try_into().unwrap());
            let buffer_id = if hdr_size >= 24 {
                u32::from_le_bytes(hdr[20..24].try_into().unwrap())
            } else {
                BUFFER_MAIN
            };
            let uid = if hdr_size >= 28 {
                u32::from_le_bytes(hdr[24..28].try_into().unwrap())
            } else {
                0
            };

            if buffer_id == BUFFER_EVENTS || payload.is_empty() {
                continue;
            }

            let priority = payload[0];
            let rest = &payload[1..];
            let (tag_bytes, msg_bytes) = match rest.iter().position(|&b| b == 0) {
                Some(nul) => (&rest[..nul], &rest[nul + 1..]),
                None => (rest, &[][..]),
            };
            // Strip trailing NULs and trailing newline from payload message.
            let msg_bytes = trim_trailing_nul_and_newline(msg_bytes);
            out.push(RawLogEntry {
                pid,
                tid,
                sec,
                nsec,
                buffer_id,
                uid,
                priority,
                tag: String::from_utf8_lossy(tag_bytes).into_owned(),
                message: String::from_utf8_lossy(msg_bytes).into_owned(),
            });
        }

        if offset > 0 {
            self.buf.drain(..offset);
        }
        out
    }
}

fn trim_trailing_nul_and_newline(mut bytes: &[u8]) -> &[u8] {
    while let Some(&last) = bytes.last() {
        if last == 0 || last == b'\n' || last == b'\r' {
            bytes = &bytes[..bytes.len() - 1];
        } else {
            break;
        }
    }
    bytes
}

#[cfg(test)]
pub(crate) fn encode_binary_entry(
    pid: i32,
    tid: i32,
    buffer_id: u32,
    uid: u32,
    priority: u8,
    tag: &str,
    message: &str,
) -> Vec<u8> {
    let mut payload = Vec::new();
    payload.push(priority);
    payload.extend_from_slice(tag.as_bytes());
    payload.push(0);
    payload.extend_from_slice(message.as_bytes());
    payload.push(0);

    let mut out = Vec::with_capacity(28 + payload.len());
    out.extend_from_slice(&(payload.len() as u16).to_le_bytes());
    out.extend_from_slice(&28u16.to_le_bytes());
    out.extend_from_slice(&pid.to_le_bytes());
    out.extend_from_slice(&tid.to_le_bytes());
    out.extend_from_slice(&1_700_000_000u32.to_le_bytes());
    out.extend_from_slice(&123_456u32.to_le_bytes());
    out.extend_from_slice(&buffer_id.to_le_bytes());
    out.extend_from_slice(&uid.to_le_bytes());
    out.extend_from_slice(&payload);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_fragmented_binary_logcat_records() {
        let mut wire = encode_binary_entry(
            3400,
            3401,
            BUFFER_MAIN,
            10150,
            PRIO_WARN,
            "MyTag",
            "line1\nline2",
        );
        wire.extend_from_slice(&encode_binary_entry(
            3400,
            3401,
            BUFFER_CRASH,
            10150,
            PRIO_ERROR,
            "AndroidRuntime",
            "FATAL EXCEPTION: main",
        ));

        let mut parser = LogcatParser::new();
        let mut parsed = Vec::new();
        // Feed 3 bytes at a time to exercise fragmented reads.
        for chunk in wire.chunks(3) {
            parsed.extend(parser.push(chunk));
        }

        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].pid, 3400);
        assert_eq!(parsed[0].uid, 10150);
        assert_eq!(parsed[0].tag, "MyTag");
        assert_eq!(parsed[0].message, "line1\nline2");
        assert_eq!(parsed[0].level(), LogLevel::Info);
        let line = parsed[0].to_log_line("com.example".into(), "com.example".into());
        assert_eq!(line.message, "[W] line1\nline2");

        assert_eq!(parsed[1].buffer_id, BUFFER_CRASH);
        assert_eq!(parsed[1].level(), LogLevel::Error);
        assert_eq!(parsed[1].tag, "AndroidRuntime");
    }

    #[test]
    fn filters_debug_chatter_by_default() {
        let debug = RawLogEntry {
            pid: 1,
            tid: 1,
            sec: 0,
            nsec: 0,
            buffer_id: BUFFER_MAIN,
            uid: 10150,
            priority: PRIO_DEBUG,
            tag: "Noise".into(),
            message: "verbose".into(),
        };
        assert!(!debug.keep_by_default());

        let crash_dbg = RawLogEntry {
            buffer_id: BUFFER_CRASH,
            ..debug
        };
        assert!(crash_dbg.keep_by_default());
    }
}
