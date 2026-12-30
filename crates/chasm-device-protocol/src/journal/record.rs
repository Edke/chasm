//! What a journal record says.

use chasm_shim_protocol::framing;
use serde::de::IgnoredAny;
use serde::{Deserialize, Serialize};

use crate::{
    Action, ActionResult, Actor, Aim, Availability, Button, Capabilities, Fold, InputEvent,
    Orientation, Outside, Power, Screen, Step, Target, UiTree, is_default,
};

/// One record.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Record {
    pub seq: u64,
    /// Nanoseconds on the run's clock.
    pub t: u64,
    /// What the entry is about, for passing over records without decoding
    /// the entry.
    pub kind: Kinds,
    pub entry: Entry,
}

/// [`Record`] without its entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
pub struct Envelope {
    pub seq: u64,
    pub t: u64,
    pub kind: Kinds,
    /// Skipped, whatever it is.
    #[serde(rename = "entry")]
    _entry: Skipped,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Skipped;

impl<'de> Deserialize<'de> for Skipped {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        IgnoredAny::deserialize(d).map(|_| Skipped)
    }
}

impl Envelope {
    /// Decodes a verified frame's envelope without decoding its entry.
    #[inline(never)]
    pub fn decode(payload: &[u8]) -> Result<Self, framing::Error> {
        framing::decode_cbor_generic(payload)
    }
}

impl Record {
    pub fn new(seq: u64, t: u64, entry: Entry) -> Self {
        Self {
            seq,
            t,
            kind: entry.kind(),
            entry,
        }
    }

    /// Decodes a verified frame's payload. An entry this build doesn't know
    /// becomes [`Entry::Unknown`].
    #[inline(never)]
    pub fn decode(payload: &[u8]) -> Result<Self, framing::Error> {
        framing::decode_msg(payload).or_else(|e| {
            let Envelope { seq, t, kind, .. } =
                Envelope::decode(payload).map_err(|_: framing::Error| e)?;
            Ok(Self {
                seq,
                t,
                kind,
                entry: Entry::Unknown,
            })
        })
    }
}

/// Kinds of records, as a bit set. The default is all of them, those this
/// build doesn't know included.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Kinds(pub u64);

impl Kinds {
    pub const ALL: Self = Self(u64::MAX);
    /// Headers, lost records, pauses and the end of the run.
    pub const JOURNAL: Self = Self(1 << 0);
    pub const DEVICE: Self = Self(1 << 1);
    pub const CONTROL: Self = Self(1 << 2);
    pub const INPUT: Self = Self(1 << 3);
    pub const ACTION: Self = Self(1 << 4);
    pub const TREE: Self = Self(1 << 5);
    pub const LOG: Self = Self(1 << 6);
    pub const CRASH: Self = Self(1 << 7);
    pub const MEDIA: Self = Self(1 << 8);

    pub const fn intersects(self, other: Self) -> bool {
        self.0 & other.0 != 0
    }

    #[must_use]
    pub const fn or(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }
}

impl Default for Kinds {
    fn default() -> Self {
        Self::ALL
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum Entry {
    /// The first record of every segment, and of no other place.
    Header(Header),
    /// `count` records before this one couldn't be written.
    Lost {
        count: u64,
    },
    /// The run ended. The last record.
    Ended {
        reason: EndReason,
    },
    /// What the device is, on every change.
    Device(DeviceEntry),
    /// Control went from one to the other, `None` for nobody.
    Control {
        #[serde(default)]
        from: Option<Actor>,
        #[serde(default)]
        to: Option<Actor>,
        cause: ControlCause,
    },
    /// The device got this input. Text is only what went into a field known
    /// not to be secure.
    Input {
        actor: Actor,
        /// The action it is part of.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        action: Option<u128>,
        event: InputEvent,
        /// The device's error, if it refused the input.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    /// Input that went, or may have gone, into a secure field: one entry
    /// for all of it until something else happens.
    SecureInput {
        actor: Actor,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        action: Option<u128>,
    },
    /// Written before the action's first input. One without an
    /// `ActionFinished` was cut off by the shim's death.
    ActionStarted {
        id: u128,
        actor: Actor,
        action: ActionNote,
        /// The step it is part of.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        step: Option<u128>,
    },
    /// Where the action is about to touch the screen. There is none if that
    /// may be on a key that enters a secret.
    Aimed {
        action: u128,
        aim: Aim,
    },
    ActionFinished {
        id: u128,
        result: Box<ActionResult>,
    },
    Step(Step),
    /// The whole interface, when it was read and had changed.
    Tree(Box<UiTree>),
    Log(LogLine),
    /// The log had more than the journal takes; `count` lines were dropped.
    LogsDropped {
        count: u64,
    },
    Crash(Crash),
    Media(MediaEntry),
    /// The user paused the recording, or let it go on. Meanwhile there is no
    /// video, interface, log or input, nor where it goes, and actions are
    /// without what they changed. Crashes, control and the device's state are
    /// there.
    Paused {
        paused: bool,
    },
    /// An entry a newer build wrote. Never written.
    #[serde(skip)]
    Unknown,
}

impl Entry {
    pub fn kind(&self) -> Kinds {
        match self {
            Entry::Header(_) | Entry::Lost { .. } | Entry::Ended { .. } | Entry::Paused { .. } => {
                Kinds::JOURNAL
            }
            Entry::Device(_) => Kinds::DEVICE,
            Entry::Control { .. } => Kinds::CONTROL,
            Entry::Input { .. } | Entry::SecureInput { .. } => Kinds::INPUT,
            Entry::ActionStarted { .. }
            | Entry::Aimed { .. }
            | Entry::ActionFinished { .. }
            | Entry::Step(_) => Kinds::ACTION,
            Entry::Tree(_) => Kinds::TREE,
            Entry::Log(_) | Entry::LogsDropped { .. } => Kinds::LOG,
            Entry::Crash(_) => Kinds::CRASH,
            Entry::Media(_) => Kinds::MEDIA,
            Entry::Unknown => Kinds(0),
        }
    }
}

/// The version of the journal's layout. It changes only if old readers
/// can't read the new layout; new entries and fields don't change it.
pub const FORMAT: u32 = 1;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Header {
    pub format: u32,
    pub device_id: String,
    pub run_id: String,
    /// The shim that wrote the segment, counted from 1 within the run. A
    /// change says the one before it died.
    pub instance: u32,
    pub build_id: String,
    /// Milliseconds since the Unix epoch at the record's time.
    pub wall_ms: u64,
    pub boot_uuid: String,
    /// Who has control as the segment begins.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub control: Option<Actor>,
    /// What the device is as the segment begins.
    #[serde(default)]
    pub device: DeviceEntry,
    /// The recording is paused as the segment begins.
    #[serde(default, skip_serializing_if = "is_default")]
    pub paused: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct DeviceEntry {
    pub power: Power,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub model: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub system: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub screen: Option<Screen>,
    #[serde(default)]
    pub capabilities: Capabilities,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ControlCause {
    /// The user's input took it, or an agent acted while nobody had it.
    Input,
    /// [`crate::Request::Release`].
    Asked,
    /// No viewer has shown the device for a while, so the user can't be
    /// using it.
    Lapsed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum EndReason {
    /// chasmd asked for it.
    Shutdown,
    /// The device no longer exists.
    DeviceGone,
}

/// An action as it is recorded before it is performed, when it isn't known
/// yet whether its text goes into a secure field. So it has no place for
/// text or keys: those are in the `Input` entries that follow, if they may
/// be. A target is left out if it may be a key of the on-screen keyboard
/// while a secure field has the focus.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum ActionNote {
    Tap {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target: Option<Target>,
    },
    Drag {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        from: Option<Target>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        to: Option<Target>,
    },
    Type {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target: Option<Target>,
    },
    Key {},
    Button {
        button: Button,
    },
    Rotate {
        to: Orientation,
    },
    Fold {
        to: Fold,
    },
    Wait {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        after: Option<Outside>,
    },
}

impl ActionNote {
    /// `private` leaves out what the action is aimed at.
    pub fn new(action: &Action, private: bool) -> Self {
        let shown = |target: &Target| (!private).then(|| target.clone());
        match action {
            Action::Tap { target, .. } => ActionNote::Tap {
                target: shown(target),
            },
            Action::Drag { from, to, .. } => ActionNote::Drag {
                from: shown(from),
                to: shown(to),
            },
            Action::Type { target, .. } => ActionNote::Type {
                target: target.as_ref().and_then(shown),
            },
            Action::Key { .. } => ActionNote::Key {},
            Action::Button { button } => ActionNote::Button { button: *button },
            Action::Rotate { to } => ActionNote::Rotate { to: *to },
            Action::Fold { to } => ActionNote::Fold { to: *to },
            Action::Wait { after } => ActionNote::Wait {
                after: after.clone(),
            },
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogLine {
    pub level: LogLevel,
    pub process: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub subsystem: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub category: String,
    pub message: String,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum LogLevel {
    Debug,
    #[default]
    Info,
    Error,
    Fault,
}

impl LogLevel {
    /// The level in a word, as it is shown.
    pub fn name(self) -> &'static str {
        match self {
            LogLevel::Debug => "debug",
            LogLevel::Info => "info",
            LogLevel::Error => "error",
            LogLevel::Fault => "fault",
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Crash {
    pub process: String,
    /// The bundle identifier of the app or extension it was.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bundle: Option<String>,
    /// What it died of, such as a signal or an exception's name.
    pub reason: String,
    /// The app's own code it was in, innermost first, such as
    /// `Cart.add(_:) (Cart.swift:31)`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub frames: Vec<String>,
    /// Where the Mac keeps the crash report.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    /// The start of the crash report.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub report: String,
}

/// A file in the run's [media directory](crate::run::MEDIA_DIR). A file
/// that isn't there anymore was deleted to keep the run within its cap.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum MediaEntry {
    VideoStarted {
        file: String,
        /// The screen it shows, a [`Screen::id`].
        #[serde(default, skip_serializing_if = "is_default")]
        screen: u32,
        /// The run's clock at the video's time zero. The video has the same
        /// pace from there on.
        t0: u64,
        width: u32,
        height: u32,
        #[serde(default, skip_serializing_if = "is_default")]
        orientation: Orientation,
    },
    VideoEnded {
        file: String,
    },
    Screenshot {
        file: String,
    },
    /// The video stopped being recorded, or can be again.
    Video(Availability),
    /// The screen isn't recorded from `since` to the next `VideoStarted`,
    /// on purpose.
    VideoGap {
        cause: GapCause,
        /// Until when the last picture before was on the screen, on the
        /// run's clock. It is earlier than the record's time.
        since: u64,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum GapCause {
    /// A secure field has the focus or is on the screen with text in it.
    Secret,
    /// It can't be told whether what is typed is a secret.
    Unknown,
    /// The shim has just come to the device, and hasn't seen yet that there
    /// is no secret on the screen.
    Starting,
}
