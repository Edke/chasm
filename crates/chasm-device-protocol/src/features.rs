//! What a connection's peers both know beyond the first version.

use serde::{Deserialize, Serialize};

use crate::{Action, Button, Doing, Event, InputEvent, Refusal, Request, StepPart};

/// Optional parts of the protocol, as a bit set. A client offers features
/// in `Hello` and the shim answers with those of them it uses on that
/// connection, which both sides then hold to. A bit a peer doesn't know is
/// preserved and never acknowledged.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Features(pub u64);

impl Features {
    pub const EMPTY: Self = Self(0);
    /// [`Event::Frames`]: the client can receive the device's picture. Only
    /// a client that offers this learns the frame service's name.
    pub const FRAMES: Self = Self(1 << 0);
    /// [`InputEvent::Fold`], [`Action::Fold`] and [`Doing::Fold`].
    pub const FOLD: Self = Self(1 << 1);
    /// Back and Recents in manual input and agent actions.
    pub const ANDROID_BUTTONS: Self = Self(1 << 2);
    /// Every feature this build defines.
    pub const ALL: Self = Self(Self::FRAMES.0 | Self::FOLD.0 | Self::ANDROID_BUTTONS.0);

    pub const fn is_empty(&self) -> bool {
        self.0 == 0
    }

    pub const fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }

    #[must_use]
    pub const fn intersection(self, other: Self) -> Self {
        Self(self.0 & other.0)
    }
}

/// A message whose sending may depend on negotiated features. Matches are
/// exhaustive, so that a new variant has to state what it needs. A new
/// variant of an enum nested in a message ([`crate::Stop`],
/// [`crate::Power`], [`crate::InputEvent`] and the like) needs a feature
/// too, checked here on the messages that carry it.
pub trait Gated {
    fn required_features(&self) -> Features;
}

impl Gated for Request {
    fn required_features(&self) -> Features {
        match self {
            Request::Input { event, .. } => match event {
                InputEvent::Button { button, .. } => needs(*button),
                InputEvent::Fold { .. } => Features::FOLD,
                InputEvent::Touch { .. }
                | InputEvent::Key { .. }
                | InputEvent::Text { .. }
                | InputEvent::Rotate { .. } => Features::EMPTY,
            },
            Request::Act(act) => match &act.action {
                Action::Button { button } => needs(*button),
                Action::Fold { .. } => Features::FOLD,
                Action::Tap { .. }
                | Action::Drag { .. }
                | Action::Type { .. }
                | Action::Key { .. }
                | Action::Rotate { .. }
                | Action::Wait { .. } => Features::EMPTY,
            },
            Request::Step(step) => match &step.part {
                StepPart::Began {
                    doing: Doing::Fold { .. },
                } => Features::FOLD,
                _ => Features::EMPTY,
            },
            Request::Hello(_)
            | Request::Show { .. }
            | Request::CancelAct { .. }
            | Request::Release { .. }
            | Request::Tree { .. }
            | Request::Screenshot { .. }
            | Request::Tail { .. }
            | Request::Shutdown {}
            | Request::Pause { .. }
            | Request::Lock { .. }
            | Request::Copy { .. } => Features::EMPTY,
        }
    }
}

fn needs(button: Button) -> Features {
    match button {
        Button::Back | Button::Recents => Features::ANDROID_BUTTONS,
        Button::Home
        | Button::Lock
        | Button::VolumeUp
        | Button::VolumeDown
        | Button::Action
        | Button::Keyboard => Features::EMPTY,
    }
}

impl Gated for Event {
    fn required_features(&self) -> Features {
        match self {
            Event::Frames { .. } => Features::FRAMES,
            Event::Refused { reason, .. } => match reason {
                Refusal::UnsupportedProtocol
                | Refusal::WrongChannel
                | Refusal::WrongRun
                | Refusal::StaleEpoch
                | Refusal::Fenced
                | Refusal::NotAllowed
                | Refusal::NotInControl
                | Refusal::Busy
                | Refusal::Unavailable
                | Refusal::Unsupported
                | Refusal::BadRequest => Features::EMPTY,
            },
            Event::Welcome(_)
            | Event::State(_)
            | Event::ActDone { .. }
            | Event::Tree { .. }
            | Event::Screenshot { .. }
            | Event::Copied { .. }
            | Event::Tailed(_)
            | Event::Ended { .. } => Features::EMPTY,
        }
    }
}
