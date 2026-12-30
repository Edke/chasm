//! The chasmd socket protocol: what the app and `chasm ctl` exchange with
//! chasmd.
//!
//! A client sends [`ClientMsg`]s and chasmd answers with [`ServerMsg`]s. Each
//! message is one JSON value inside a `chasm_shim_protocol` frame (length,
//! CRC-32, 16 MiB cap); see [`wire`]. The event and item types come from
//! [`chasm_model`], re-exported here.
//!
//! # Model
//!
//! - Clients subscribe to [`Topic`]s. chasmd answers with a [`TopicSnapshot`],
//!   then [`Op`]s. `Snapshot`, `Delta` and `PageAdded` carry a `seq` that
//!   starts at 0 with a subscription's first message and grows by exactly 1
//!   with each, through `Building` snapshots and resets alike. A gap is a
//!   bug: the client resubscribes. Reconnecting means resubscribing; there
//!   is no resume.
//! - Every published row is bounded in size: previews stand in for large
//!   content, which [`FetchReq::ItemContent`] reads in chunks, so a snapshot
//!   stays far below the frame cap. A text too long to publish whole is cut,
//!   and its row says how long it is ([`TimelineRow::text_total`]).
//! - Timeline rows carry an [`ItemRev`] and a [`TimelinePos`]. The position
//!   orders rows and never changes while the epoch holds, except that a
//!   rewind projects the session's timeline again and resets its
//!   subscriptions ([`ResetReason::Rewound`]); the revision grows with every
//!   change. [`Op::Append`]'s `base_len` counts UTF-8 bytes.
//! - Commands are [`Action`]s under a client-chosen [`ActionId`]. Retrying an
//!   ID returns the stored [`ActResult`]; the same ID with another payload is
//!   rejected.
//!
//! # Versioning
//!
//! [`PROTOCOL`] is exchanged in `Hello` and `Welcome` and is independent of
//! the build. What the app, CLI and chasmd do when their versions differ is
//! in `dev/compatibility.md`. Within a protocol version messages evolve
//! additively only:
//!
//! - Fields may only be added as optional or defaulted
//!   (`#[serde(default)]`). Existing fields are never renamed, removed or
//!   retyped, and no required field is ever added.
//! - Decoders ignore fields they don't know. Never use
//!   `#[serde(deny_unknown_fields)]`.
//! - Enums are externally tagged (`{"Variant":{...}}`). A variant that may
//!   gain data is a struct variant, written `Variant {}` when empty, never a
//!   unit or tuple variant: those can't gain fields. A newtype variant wraps
//!   a struct or enum that can.
//! - A new variant fails to decode on an older peer, with no fallback: never
//!   use `#[serde(other)]`. An unknown op therefore fails its whole `Delta`
//!   and an unknown action its whole `Act`, and the receiver resets the
//!   subscription or rejects the action instead of skipping it;
//!   [`wire::routing`] recovers which. A peer sends a new variant only when
//!   the protocol its peer reported includes it.
//!
//! # Notes
//!
//! - [`FetchReq::ItemContent`] serves an item's decoded text in chunks, so
//!   the UI never parses provider frames.
//! - The `Workspace` topic carries each worktree's windows and splits as a
//!   typed [`layout::WorktreeLayout`] row, the channel's selected worktree,
//!   and an opaque UI state blob chasmd stores for the app.
//! - `chasm ctl` speaks this protocol too, as [`ClientKind::Ctl`]: its
//!   administrative requests ([`ctl`]) travel in [`ClientMsg::Ctl`].
//! - [`ServerMsg::Refused`] answers a `Hello` or `ShutdownForUpgrade` chasmd
//!   won't accept.

mod action;
mod automation;
pub mod ctl;
mod device;
mod device_source;
mod device_use;
mod fetch;
mod git;
mod impact;
mod index;
pub mod interaction;
mod jobs;
pub mod layout;
mod live;
mod machines;
mod msg;
pub mod pane;
pub mod queue;
mod remote;
mod review;
mod schedule;
pub mod secret;
mod session_info;
mod status_bar;
mod topic;
mod transfer;
mod usage;
mod watch;
pub mod wire;

pub use action::*;
pub use automation::*;
pub use chasm_model::{
    self as model, ActionId, DividerId, Harness, InstanceId, PaneId, RunSeq, SessionId, TerminalId,
    WindowId,
};
pub use device::*;
pub use device_source::*;
pub use device_use::*;
pub use fetch::*;
pub use git::*;
pub use impact::*;
pub use index::*;
pub use jobs::*;
pub use live::*;
pub use machines::*;
pub use msg::*;
pub use remote::*;
pub use review::*;
pub use schedule::*;
pub use session_info::*;
pub use status_bar::*;
pub use topic::*;
pub use transfer::*;
pub use usage::*;
pub use watch::*;

/// Version of this protocol, exchanged in `Hello` and `Welcome`.
///
/// Bumped when a change can't be made additively: a removed or renamed
/// field or variant, or a changed meaning. chasmd speaks only this version
/// and refuses a `Hello` whose range lacks it, so a client built for
/// another version is stopped at the handshake instead of failing on rows
/// it can't decode.
pub const PROTOCOL: u16 = 172;
