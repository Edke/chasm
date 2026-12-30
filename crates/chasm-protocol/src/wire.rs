//! JSON messages in `chasm_shim_protocol` frames.
//!
//! The frame layout and its checks are the shim protocol's; only the payload
//! encoding differs: JSON here, CBOR there. Errors are the shim protocol's
//! [`Error`], so a payload that isn't a known message is a non-fatal
//! [`Error::Decode`] and the next frame can still be read.

use std::io::{self, Read, Write};
use std::sync::Arc;

use chasm_model::{ActionId, CanonicalEvent, Item, LiveState};
pub use chasm_shim_protocol::framing::{Error, MAX_FRAME_LEN};
use chasm_shim_protocol::framing::{HEADER_LEN, read_frame, seal};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::{
    ActResult, Action, ClientMsg, FetchBody, FetchError, FetchId, FetchReq, JobsSnapshot, Op,
    PageCursor, PullRequest, ServerMsg, SessionInfo, SubId, TimelineRow, TopicSnapshot,
    WatchProposal, WorktreeFailure,
};

/// `e` as an I/O error of the same kind, so a caller can tell a peer that
/// went away from one that sent something wrong.
pub fn io_error(e: Error) -> io::Error {
    match e {
        Error::Io(e) => e,
        Error::Truncated => io::Error::new(io::ErrorKind::UnexpectedEof, e),
        e => io::Error::other(e),
    }
}

fn encode_into_generic<T: Serialize>(frame: &mut Vec<u8>, msg: &T) -> Result<(), Error> {
    frame.clear();
    frame.resize(HEADER_LEN, 0);
    serde_json::to_writer(&mut *frame, msg).map_err(|e| Error::Encode(e.to_string()))?;
    seal(frame)
}

fn json_len_generic<T: Serialize + ?Sized>(value: &T) -> Result<usize, Error> {
    struct Count(usize);
    impl Write for Count {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0 += buf.len();
            Ok(buf.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    let mut count = Count(0);
    serde_json::to_writer(&mut count, value).map_err(|e| Error::Encode(e.to_string()))?;
    Ok(count.0)
}

fn decode_generic<T: DeserializeOwned>(payload: &[u8]) -> Result<T, Error> {
    serde_json::from_slice(payload).map_err(|_| Error::Decode("invalid protocol message".into()))
}

/// A framed wire message whose `serde_json` encoding and decoding are compiled
/// once in `chasm-protocol` so consumer crates do not re-monomorphize the
/// protocol tree.
pub trait WireMsg: Sized {
    fn encode_into(&self, frame: &mut Vec<u8>) -> Result<(), Error>;
    fn encoded_len(&self) -> Result<usize, Error>;
    fn decode(payload: &[u8]) -> Result<Self, Error>;
}

macro_rules! impl_wire_msg {
    ($($ty:ty),* $(,)?) => {
        $(
            impl WireMsg for $ty {
                #[inline(never)]
                fn encode_into(&self, frame: &mut Vec<u8>) -> Result<(), Error> {
                    encode_into_generic(frame, self)
                }

                #[inline(never)]
                fn encoded_len(&self) -> Result<usize, Error> {
                    Ok(HEADER_LEN + json_len_generic(self)?)
                }

                #[inline(never)]
                fn decode(payload: &[u8]) -> Result<Self, Error> {
                    decode_generic(payload)
                }
            }
        )*
    };
}

impl_wire_msg!(ClientMsg, ServerMsg, CanonicalEvent);

/// A protocol type whose compact JSON encoding is compiled once in
/// `chasm-protocol`.
pub trait WireJsonEncode {
    fn to_json_string(&self) -> Result<String, serde_json::Error>;
    fn to_json_vec(&self) -> Result<Vec<u8>, serde_json::Error>;
}

macro_rules! impl_wire_json_encode {
    ($($ty:ty),* $(,)?) => {
        $(
            impl WireJsonEncode for $ty {
                #[inline(never)]
                fn to_json_string(&self) -> Result<String, serde_json::Error> {
                    serde_json::to_string(self)
                }

                #[inline(never)]
                fn to_json_vec(&self) -> Result<Vec<u8>, serde_json::Error> {
                    serde_json::to_vec(self)
                }
            }
        )*
    };
}

impl_wire_json_encode!(
    ServerMsg,
    Action,
    ActResult,
    FetchBody,
    FetchError,
    Item,
    PullRequest,
);

/// A protocol type whose JSON decoding is compiled once in `chasm-protocol`
/// (always via `SliceRead`, never `StrRead`).
pub trait WireJsonDecode: Sized {
    fn from_json_slice(bytes: &[u8]) -> Result<Self, serde_json::Error>;
}

macro_rules! impl_wire_json_decode {
    ($($ty:ty),* $(,)?) => {
        $(
            impl WireJsonDecode for $ty {
                #[inline(never)]
                fn from_json_slice(bytes: &[u8]) -> Result<Self, serde_json::Error> {
                    serde_json::from_slice(bytes)
                }
            }
        )*
    };
}

impl_wire_json_decode!(
    Action,
    ActResult,
    FetchReq,
    Item,
    WatchProposal,
    PullRequest,
    WorktreeFailure,
);

/// A protocol type whose pretty-printed JSON encoding is compiled once in
/// `chasm-protocol`.
pub trait WireJsonPretty {
    fn to_json_string_pretty(&self) -> Result<String, serde_json::Error>;
}

macro_rules! impl_wire_json_pretty {
    ($($ty:ty),* $(,)?) => {
        $(
            impl WireJsonPretty for $ty {
                #[inline(never)]
                fn to_json_string_pretty(&self) -> Result<String, serde_json::Error> {
                    serde_json::to_string_pretty(self)
                }
            }
        )*
    };
}

impl_wire_json_pretty!(SessionInfo, LiveState, JobsSnapshot);

/// A protocol type whose JSON byte length calculation is compiled once in
/// `chasm-protocol`.
pub trait WireJsonLen {
    fn json_len(&self) -> Result<usize, Error>;
}

macro_rules! impl_wire_json_len {
    ($($ty:ty),* $(,)?) => {
        $(
            impl WireJsonLen for $ty {
                #[inline(never)]
                fn json_len(&self) -> Result<usize, Error> {
                    json_len_generic(self)
                }
            }
        )*
    };
}

impl_wire_json_len!(
    Item,
    WatchProposal,
    ServerMsg,
    TopicSnapshot,
    Op,
    Vec<TimelineRow>,
    Option<PageCursor>,
    str,
);

/// Encodes `value` as compact JSON using the concrete monomorphization in
/// `chasm-protocol`.
pub fn to_json_string<T: WireJsonEncode>(value: &T) -> Result<String, serde_json::Error> {
    value.to_json_string()
}

/// Encodes `value` as compact JSON bytes using the concrete monomorphization
/// in `chasm-protocol`.
pub fn to_json_vec<T: WireJsonEncode>(value: &T) -> Result<Vec<u8>, serde_json::Error> {
    value.to_json_vec()
}

/// Encodes `value` as pretty-printed JSON using the concrete monomorphization
/// in `chasm-protocol`.
pub fn to_json_string_pretty<T: WireJsonPretty>(value: &T) -> Result<String, serde_json::Error> {
    value.to_json_string_pretty()
}

/// Decodes `bytes` as JSON using the concrete `SliceRead` monomorphization in
/// `chasm-protocol`.
pub fn from_json_slice<T: WireJsonDecode>(bytes: &[u8]) -> Result<T, serde_json::Error> {
    T::from_json_slice(bytes)
}

/// Decodes `s` as JSON through [`from_json_slice`], avoiding a separate
/// `StrRead` monomorphization.
pub fn from_json_str<T: WireJsonDecode>(s: &str) -> Result<T, serde_json::Error> {
    T::from_json_slice(s.as_bytes())
}

/// Encodes `msg` as a complete frame, header included, so a writer can
/// measure it before sending it with one `write_all`.
pub fn encode<T: WireMsg>(msg: &T) -> Result<Vec<u8>, Error> {
    let mut frame = Vec::new();
    encode_into(&mut frame, msg)?;
    Ok(frame)
}

/// [`encode`] into `frame`, replacing what it held, so a writer can reuse
/// one buffer for every message.
pub fn encode_into<T: WireMsg>(frame: &mut Vec<u8>, msg: &T) -> Result<(), Error> {
    msg.encode_into(frame)
}

/// The length of the frame [`encode`] would make of `msg`, header
/// included, without building it.
pub fn encoded_len<T: WireMsg>(msg: &T) -> Result<usize, Error> {
    msg.encoded_len()
}

/// The length of `value` as JSON, counted without building it.
pub fn json_len<T: WireJsonLen + ?Sized>(value: &T) -> Result<usize, Error> {
    value.json_len()
}

/// Decodes a message from a verified frame payload.
pub fn decode<T: WireMsg>(payload: &[u8]) -> Result<T, Error> {
    T::decode(payload)
}

/// Encodes `msg` and writes it as one frame. Doesn't flush.
pub fn write<T: WireMsg>(w: &mut impl Write, msg: &T) -> Result<(), Error> {
    write_with(w, &mut Vec::new(), msg)
}

/// The most a writer's reused frame buffer keeps between frames: a rare
/// large message's buffer is let go.
const FRAME_KEEP: usize = 1 << 20;

/// Pre-encodes a [`TopicSnapshot`] as compact JSON once so it can be queued
/// and written (or shared across subscribers) without re-serializing.
#[inline(never)]
pub fn encode_snapshot_body(snapshot: &TopicSnapshot) -> Result<Arc<[u8]>, Error> {
    serde_json::to_vec(snapshot)
        .map(Arc::from)
        .map_err(|e| Error::Encode(e.to_string()))
}

/// Pre-encodes the `rows` and optional `older` fields of a
/// [`ServerMsg::PageAdded`] as compact JSON once.
#[inline(never)]
pub fn encode_page_fields(
    rows: &[TimelineRow],
    older: &Option<PageCursor>,
) -> Result<Arc<[u8]>, Error> {
    let mut buf = Vec::with_capacity(256);
    buf.extend_from_slice(b"\"rows\":");
    serde_json::to_writer(&mut buf, rows).map_err(|e| Error::Encode(e.to_string()))?;
    if let Some(older) = older {
        buf.extend_from_slice(b",\"older\":");
        serde_json::to_writer(&mut buf, older).map_err(|e| Error::Encode(e.to_string()))?;
    }
    Ok(Arc::from(buf))
}

/// Encodes `msg` as a complete framed byte slice, header included.
pub fn encode_frame<T: WireMsg>(msg: &T) -> Result<Arc<[u8]>, Error> {
    encode(msg).map(Arc::from)
}

/// Builds a framed [`ServerMsg::Snapshot`] around a pre-encoded `body_json`.
pub fn seal_snapshot_frame(
    frame: &mut Vec<u8>,
    sub: SubId,
    seq: u64,
    body_json: &[u8],
) -> Result<(), Error> {
    frame.clear();
    frame.reserve(HEADER_LEN + 64 + body_json.len());
    frame.resize(HEADER_LEN, 0);
    let _ = write!(
        frame,
        "{{\"Snapshot\":{{\"sub\":{},\"seq\":{},\"body\":",
        sub.0, seq
    );
    frame.extend_from_slice(body_json);
    frame.extend_from_slice(b"}}");
    seal(frame)
}

/// Builds a framed [`ServerMsg::PageAdded`] around pre-encoded `page_fields`.
pub fn seal_page_frame(
    frame: &mut Vec<u8>,
    sub: SubId,
    seq: u64,
    page_fields: &[u8],
) -> Result<(), Error> {
    frame.clear();
    frame.reserve(HEADER_LEN + 64 + page_fields.len());
    frame.resize(HEADER_LEN, 0);
    let _ = write!(
        frame,
        "{{\"PageAdded\":{{\"sub\":{},\"seq\":{},",
        sub.0, seq
    );
    frame.extend_from_slice(page_fields);
    frame.extend_from_slice(b"}}");
    seal(frame)
}

/// Writes an [`crate::queue::OutFrame`] to `w`, reusing `frame` when an
/// envelope needs to be sealed around pre-encoded JSON or a delta encoded.
pub fn write_out_frame(
    w: &mut impl Write,
    frame: &mut Vec<u8>,
    out: &crate::queue::OutFrame,
) -> Result<(), Error> {
    let written = match out {
        crate::queue::OutFrame::Framed(bytes) => Ok(w.write_all(bytes)?),
        crate::queue::OutFrame::Snapshot { sub, seq, body } => {
            seal_snapshot_frame(frame, *sub, *seq, body).and_then(|()| Ok(w.write_all(frame)?))
        }
        crate::queue::OutFrame::PageAdded { sub, seq, fields } => {
            seal_page_frame(frame, *sub, *seq, fields).and_then(|()| Ok(w.write_all(frame)?))
        }
        crate::queue::OutFrame::Msg(msg) => {
            encode_into(frame, msg).and_then(|()| Ok(w.write_all(frame)?))
        }
    };
    if frame.capacity() > FRAME_KEEP {
        *frame = Vec::new();
    }
    written
}

/// [`write`], encoding into `frame`, a buffer the caller reuses.
pub fn write_with<T: WireMsg>(
    w: &mut impl Write,
    frame: &mut Vec<u8>,
    msg: &T,
) -> Result<(), Error> {
    let written = encode_into(frame, msg).and_then(|()| Ok(w.write_all(frame)?));
    if frame.capacity() > FRAME_KEEP {
        *frame = Vec::new();
    }
    written
}

/// The fields a receiver needs to answer a message whose body failed to
/// decode, such as one carrying a newer action or op: the action to reject,
/// or the subscription to reset. Decoded from the same payload.
#[derive(Clone, Debug, PartialEq, Deserialize)]
pub enum Routing {
    Act { action_id: ActionId },
    Fetch { req: FetchId },
    Ctl { req: FetchId },
    Snapshot { sub: SubId },
    Delta { sub: SubId },
    PageAdded { sub: SubId },
}

/// Reads one frame's verified payload, for callers that decode it
/// themselves and fall back to [`routing`] on failure.
pub fn read_payload(r: &mut impl Read) -> Result<Option<Vec<u8>>, Error> {
    read_frame(r)
}

/// The routing fields of `payload`, if it is a message that has them.
#[inline(never)]
pub fn routing(payload: &[u8]) -> Option<Routing> {
    serde_json::from_slice(payload).ok()
}

/// Reads and decodes one message. Returns `Ok(None)` when the stream ends
/// cleanly between frames.
pub fn read<T: WireMsg>(r: &mut impl Read) -> Result<Option<T>, Error> {
    read_frame(r)?.map(|payload| decode(&payload)).transpose()
}
