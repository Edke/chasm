//! Per-connection feature negotiation and the send gate that enforces it.

use std::io::Write;

use serde::{Deserialize, Serialize};

use crate::{
    Button, CursorShape, Effect, Error, Event, InputEvent, Key, KeyKind, Meta, MouseKind, Refusal,
    Request, Role, ShimKind, WriteState, write_msg,
};

/// Optional protocol features, as a bit set. A client offers features in
/// `Hello`; the shim answers in `HelloAck` with the subset it uses on that
/// connection, which both sides then hold to. A peer that predates a
/// feature neither offers nor acknowledges it, so the connection runs
/// without it. Unknown bits are preserved and never acknowledged.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Features(pub u64);

/// Only declare dialogs whose result contract the app understands.
pub const CLAUDE_DIALOGS: &[&str] = &["resume_return", "refusal_fallback_prompt"];

impl Features {
    pub const EMPTY: Self = Self(0);
    /// `InputEvent::Key` with a `kind` other than `Press`.
    pub const KEY_EVENTS: Self = Self(1 << 0);
    /// `InputEvent::ImeCommit`.
    pub const IME_COMMIT: Self = Self(1 << 1);
    /// `Event::Ownership`, and ownership of size, theme and clipboard
    /// writes by one viewer at a time.
    pub const OWNERSHIP: Self = Self(1 << 2);
    /// `Frame::palette_resets` on a delta.
    pub const PALETTE_RESETS: Self = Self(1 << 3);
    /// With [`Self::OWNERSHIP`]: a display viewer's `Resize` claims the
    /// size and theme while no viewer owns them and no other display is
    /// attached, without focus or clipboard writes; once the other
    /// displays leave, its last `Resize` claims them. The claim lasts until
    /// the claimant leaves or a viewer takes ownership; a display attaching
    /// later doesn't end it. Gates no message; it changes what an existing
    /// one does.
    pub const CLAIM_GEOMETRY: Self = Self(1 << 4);
    /// `Frame::shift` and `Frame::packed`.
    pub const PACKED_FRAMES: Self = Self(1 << 5);
    /// `Request::Frames`.
    pub const PAUSE_FRAMES: Self = Self(1 << 6);
    /// `Request::Find` and `Event::Found`.
    pub const FIND: Self = Self(1 << 7);
    /// `Request::SignalForeground`, for a PTY shim's controller.
    pub const SIGNAL_FOREGROUND: Self = Self(1 << 8);
    /// Unspooled control exchanges with an agent's controller.
    pub const PRIVATE_RPC: Self = Self(1 << 9);
    /// Private RPCs to inspect and settle provider-initiated requests.
    pub const INTERACTIONS: Self = Self(1 << 10);
    pub const SIGNALS: Self = Self(1 << 11);
    /// `Request::Clear`, for a PTY display.
    pub const CLEAR: Self = Self(1 << 12);
    /// `Request::ResumeInput`, `Request::NumberedInput` and what answers
    /// them: input that reaches the program once however often the viewer's
    /// connection drops.
    pub const NUMBERED_INPUT: Self = Self(1 << 13);
    /// `Request::Run` and `Event::Ran`: a command that is typed only at a
    /// shell's prompt.
    pub const RUN: Self = Self(1 << 14);
    /// Private RPC for Pi's MCP status and sign-in through its built-in
    /// `/mcp` command: the shim keeps the command's extension UI requests
    /// off the spool and answers the controller in their place.
    pub const PI_MCP: Self = Self(1 << 15);
    /// Every feature this build defines.
    pub const ALL: Self = Self(
        Self::KEY_EVENTS.0
            | Self::IME_COMMIT.0
            | Self::OWNERSHIP.0
            | Self::PALETTE_RESETS.0
            | Self::CLAIM_GEOMETRY.0
            | Self::PACKED_FRAMES.0
            | Self::PAUSE_FRAMES.0
            | Self::FIND.0
            | Self::SIGNAL_FOREGROUND.0
            | Self::PRIVATE_RPC.0
            | Self::INTERACTIONS.0
            | Self::SIGNALS.0
            | Self::CLEAR.0
            | Self::NUMBERED_INPUT.0
            | Self::RUN.0
            | Self::PI_MCP.0,
    );

    pub const fn is_empty(&self) -> bool {
        self.0 == 0
    }

    pub const fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }

    /// The features both sets have: what a shim acknowledges given an
    /// offer and what it supports, and what a client uses given its offer
    /// and the acknowledgement.
    #[must_use]
    pub const fn intersection(self, other: Self) -> Self {
        Self(self.0 & other.0)
    }
}

/// A message whose sending may depend on negotiated features.
pub trait Gated {
    /// The features a connection must have negotiated to carry this
    /// message. Matches are exhaustive, nested enums included, so that a
    /// new variant has to state what it needs. The enums inside frame and
    /// page rows (`Width`, `Color`, `NamedColor`) are not matched per cell;
    /// a variant added to them needs a feature checked on `Frame` and
    /// `Rows` here.
    fn required_features(&self) -> Features;
}

impl Gated for Request {
    fn required_features(&self) -> Features {
        match self {
            Request::SendSignal {
                foreground: None, ..
            } => Features::SIGNALS,
            Request::SendSignal {
                foreground: Some(_),
                ..
            } => Features(Features::SIGNALS.0 | Features::SIGNAL_FOREGROUND.0),
            Request::Private(_) => Features::PRIVATE_RPC,
            Request::Input(input) => input.required_features(),
            Request::Hello { role, .. } => match role {
                Role::Controller | Role::Viewer => Features::EMPTY,
            },
            Request::Attach { .. }
            | Request::Write { .. }
            | Request::Resize { .. }
            | Request::GetRows { .. }
            | Request::Signal { .. }
            | Request::Ack { .. } => Features::EMPTY,
            Request::Frames { .. } => Features::PAUSE_FRAMES,
            Request::Find(_) => Features::FIND,
            Request::Clear => Features::CLEAR,
            Request::ResumeInput { .. } => Features::NUMBERED_INPUT,
            Request::NumberedInput { input, .. } => {
                Features(Features::NUMBERED_INPUT.0 | input.required_features().0)
            }
            Request::SignalForeground { .. } => Features::SIGNAL_FOREGROUND,
            Request::Run { .. } => Features::RUN,
        }
    }
}

impl Gated for InputEvent {
    fn required_features(&self) -> Features {
        match self {
            InputEvent::Key { key, kind, .. } => {
                match key {
                    Key::Char(_)
                    | Key::Enter
                    | Key::Tab
                    | Key::Backspace
                    | Key::Escape
                    | Key::Insert
                    | Key::Delete
                    | Key::Home
                    | Key::End
                    | Key::PageUp
                    | Key::PageDown
                    | Key::Up
                    | Key::Down
                    | Key::Left
                    | Key::Right
                    | Key::F(_) => {}
                }
                match kind {
                    KeyKind::Press => Features::EMPTY,
                    KeyKind::Repeat | KeyKind::Release => Features::KEY_EVENTS,
                }
            }
            InputEvent::ImeCommit { .. } => Features::IME_COMMIT,
            InputEvent::Mouse { button, kind, .. } => {
                match button {
                    Button::None
                    | Button::Left
                    | Button::Middle
                    | Button::Right
                    | Button::WheelUp
                    | Button::WheelDown
                    | Button::WheelLeft
                    | Button::WheelRight => {}
                }
                match kind {
                    MouseKind::Press | MouseKind::Release | MouseKind::Motion => Features::EMPTY,
                }
            }
            InputEvent::Paste(_) | InputEvent::Focus(_) | InputEvent::Theme { .. } => {
                Features::EMPTY
            }
        }
    }
}

impl Gated for Event {
    fn required_features(&self) -> Features {
        match self {
            Event::Private(_) => Features::PRIVATE_RPC,
            Event::Frame(frame) => {
                match frame.cursor.shape {
                    CursorShape::Block
                    | CursorShape::Underline
                    | CursorShape::Beam
                    | CursorShape::HollowBlock => {}
                }
                let resets = if !frame.full && !frame.palette_resets.is_empty() {
                    Features::PALETTE_RESETS
                } else {
                    Features::EMPTY
                };
                let packed = if frame.shift.is_some() || frame.packed.is_some() {
                    Features::PACKED_FRAMES
                } else {
                    Features::EMPTY
                };
                Features(resets.0 | packed.0)
            }
            Event::Ownership { .. } => Features::OWNERSHIP,
            Event::Found(_) => Features::FIND,
            Event::InputResumed { .. } | Event::InputTaken { .. } => Features::NUMBERED_INPUT,
            Event::Ran { .. } => Features::RUN,
            Event::Effect(effect) => match effect {
                Effect::Bell | Effect::Clipboard(_) | Effect::Notify { .. } => Features::EMPTY,
            },
            Event::Meta(meta) => match meta {
                Meta::Title(_)
                | Meta::Cwd(_)
                | Meta::Fg { .. }
                | Meta::Activity { .. }
                | Meta::Bell { .. }
                | Meta::CommandFinished { .. } => Features::EMPTY,
            },
            Event::Refused { reason, .. } => match reason {
                Refusal::UnsupportedProtocol
                | Refusal::WrongChannel
                | Refusal::WrongSession
                | Refusal::StaleEpoch
                | Refusal::Fenced
                | Refusal::NotController
                | Refusal::ChildExited
                | Refusal::Unavailable
                | Refusal::Unsupported
                | Refusal::BadRequest => Features::EMPTY,
            },
            Event::HelloAck { kind, .. } => match kind {
                ShimKind::Agent | ShimKind::Pty => Features::EMPTY,
            },
            Event::WriteAck { state, .. } => match state {
                WriteState::Accepted | WriteState::Written | WriteState::Failed => Features::EMPTY,
            },
            Event::Data { .. } | Event::Rows { .. } | Event::Exited { .. } => Features::EMPTY,
        }
    }
}

/// [`write_msg`] for a connection that negotiated `features`. A message
/// needing more is refused with [`Error::NotNegotiated`] and nothing is
/// written. Before the handshake completes, pass [`Features::EMPTY`].
pub fn write_gated<T: Gated + crate::framing::WireCbor>(
    w: &mut impl Write,
    features: Features,
    msg: &T,
) -> Result<(), Error> {
    let required = msg.required_features();
    if !features.contains(required) {
        return Err(Error::NotNegotiated(required));
    }
    write_msg(w, msg)
}
