//! What a kind of device has to provide.
//!
//! A [`Backend`] does things to one device and reports what happens on it.
//! It decides nothing about who may do what: the shim calls it only for
//! input it has let through, and everything an action does goes through its
//! [`Steps`], so that a user can take over between any two of them.

use std::fmt;
use std::path::PathBuf;
use std::sync::Arc;

use chasm_device_protocol::{
    Action, ElementRef, Expectation, InputEvent, Rect, Stop, TouchPhase, TreeDiff, Typed, UiTree,
    Unseen, key_without_text,
};

use crate::clock::Clock;
pub use crate::reports::Host;
pub use crate::steps::{StepError, Steps};

/// A device's driver. Any method may be called while others run, from any
/// thread, except that at most one `act` or `type_text` for an agent runs at
/// a time.
pub trait Backend: Send + Sync + 'static {
    /// The clock of the run. Always the same one.
    fn clock(&self) -> Arc<dyn Clock>;

    /// Starts watching the device and reporting to `host`: first what the
    /// device is, then every change. Called once, before anything else but
    /// `clock`. A device that isn't running is no error; the backend waits
    /// for it, and follows it through restarts.
    ///
    /// Input that an earlier process held down on the device is let go of.
    fn start(&self, host: Host) -> Result<(), BackendError>;

    /// Delivers one event of input, any but `Text`. Must be quick, since a
    /// user who takes over waits for it. Lifts come as touches with the
    /// phase `Cancel` and as releases.
    fn input(&self, event: &InputEvent) -> Result<(), BackendError>;

    /// Where typed text goes now. When in doubt it is
    /// [`TextFocus::Unknown`], which keeps the input out of the journal.
    /// Before text is entered, which `typing` says, the backend may ask the
    /// device, if it does so quickly. Otherwise it goes by what it knows.
    fn text_focus(&self, typing: bool) -> TextFocus;

    /// Enters `text` into the focused field through [`Steps::text`].
    fn type_text(&self, text: &str, steps: &Steps) -> Result<(), StepError>;

    /// Performs `action`, waits until the interface has settled and
    /// `expect` is met, and says what changed. All input goes through
    /// `steps` and all waiting through [`Steps::wait`].
    fn act(
        &self,
        action: &Action,
        expect: Option<&Expectation>,
        steps: &Steps,
    ) -> Result<Outcome, StepError>;

    /// Reads the interface, by default only what is on the screen.
    fn tree(&self, offscreen: bool) -> Result<UiTree, BackendError>;

    /// The screen now, as a PNG file's bytes.
    fn screenshot(&self) -> Result<Vec<u8>, BackendError>;

    /// How many times something was put on the device's clipboard, or `None`
    /// if it doesn't say quickly.
    fn copies(&self) -> Option<u64>;

    /// Whether what the user copies now is known to be no secret.
    fn copies_openly(&self) -> bool;

    /// The text on the device's clipboard, cut a little beyond
    /// [`MAX_COPIED`](chasm_device_protocol::MAX_COPIED) bytes.
    fn copied(&self) -> Result<String, BackendError>;

    /// Whether the user paused the recording. Until they let it go on, no
    /// video is recorded from the moment this is called, and nothing else
    /// needs to be reported that the journal then leaves out. May be called
    /// before `start`.
    fn set_paused(&self, paused: bool);

    /// Finishes what is being recorded and lets go of the device, leaving
    /// it as it is.
    fn stop(&self);
}

/// Where the backend puts videos.
#[derive(Clone, Debug)]
pub struct Media {
    pub dir: PathBuf,
    /// About how large one file may grow before the next is started. The
    /// shim deletes whole files, the oldest first, never the one being
    /// written.
    pub max_file_bytes: u64,
}

/// What came of an action that ran its course.
#[derive(Clone, Debug, PartialEq)]
pub struct Outcome {
    pub stop: Stop,
    pub met: Option<bool>,
    /// As in [`chasm_device_protocol::ActionResult::unanswered`].
    pub unanswered: bool,
    pub typed: Option<Typed>,
    pub diff: TreeDiff,
    pub unseen: Vec<Unseen>,
    pub noisy: Vec<ElementRef>,
}

impl From<Stop> for Outcome {
    fn from(stop: Stop) -> Self {
        Self {
            stop,
            met: None,
            unanswered: false,
            typed: None,
            diff: TreeDiff::default(),
            unseen: Vec::new(),
            noisy: Vec::new(),
        }
    }
}

/// The field that has the keyboard's focus.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum TextFocus {
    /// A field whose text is no secret, or none.
    Plain,
    /// A secure field, and where the on-screen keyboard is.
    Secure { keyboard: Keyboard },
    #[default]
    Unknown,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum Keyboard {
    Hidden,
    At(Rect),
    #[default]
    Unknown,
}

impl TextFocus {
    /// Whether `event` may enter text that is a secret: typing, and touches
    /// that may be on the on-screen keyboard. Of a field known to be secure
    /// no key is told.
    pub fn hides(&self, event: &InputEvent) -> bool {
        match event {
            InputEvent::Key { usage, .. } if *self == TextFocus::Unknown => {
                key_without_text(*usage).is_none()
            }
            InputEvent::Key { .. } | InputEvent::Text { .. } => *self != TextFocus::Plain,
            InputEvent::Touch {
                phase: TouchPhase::Down,
                at,
                ..
            } => match self {
                TextFocus::Plain => false,
                TextFocus::Secure {
                    keyboard: Keyboard::At(area),
                } => area.contains(*at),
                TextFocus::Secure {
                    keyboard: Keyboard::Hidden,
                } => false,
                TextFocus::Secure {
                    keyboard: Keyboard::Unknown,
                }
                | TextFocus::Unknown => true,
            },
            InputEvent::Touch { .. }
            | InputEvent::Button { .. }
            | InputEvent::Rotate { .. }
            | InputEvent::Fold { .. } => false,
        }
    }

    /// Whether a tap somewhere may be on a key that enters a secret.
    pub fn hides_targets(&self) -> bool {
        !matches!(
            self,
            TextFocus::Plain
                | TextFocus::Secure {
                    keyboard: Keyboard::Hidden
                }
        )
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BackendError {
    /// The device can't do this, now or ever.
    Unavailable(String),
    /// The device isn't running.
    NoDevice,
    Failed(String),
}

impl fmt::Display for BackendError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            BackendError::Unavailable(why) => f.write_str(why),
            BackendError::NoDevice => f.write_str("the device isn't running"),
            BackendError::Failed(error) => f.write_str(error),
        }
    }
}

impl std::error::Error for BackendError {}

impl From<BackendError> for Stop {
    fn from(e: BackendError) -> Self {
        match e {
            BackendError::Unavailable(why) => Stop::Unavailable { why },
            BackendError::NoDevice => Stop::DeviceLost,
            BackendError::Failed(error) => Stop::Failed { error },
        }
    }
}
