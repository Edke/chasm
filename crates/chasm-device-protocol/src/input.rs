//! Input to a device: who sends it and what it is.

use std::fmt;

use serde::{Deserialize, Serialize};

use crate::is_default;

/// Who input comes from.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Actor {
    User,
    Agent {
        session: String,
        /// The turn of the session that sent it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        turn: Option<String>,
    },
}

impl Actor {
    /// Whether both are the same holder of control: the user, or one agent
    /// session in any of its turns.
    pub fn same_holder(&self, other: &Actor) -> bool {
        match (self, other) {
            (Actor::User, Actor::User) => true,
            (Actor::Agent { session: a, .. }, Actor::Agent { session: b, .. }) => a == b,
            _ => false,
        }
    }
}

/// A place on the screen, in points from the top left as the interface is
/// turned now.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Point {
    pub x: f32,
    pub y: f32,
}

impl Point {
    pub const fn new(x: f32, y: f32) -> Self {
        Self { x, y }
    }

    pub fn is_finite(self) -> bool {
        self.x.is_finite() && self.y.is_finite()
    }
}

/// An area of the screen, in the points of [`Point`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

impl Rect {
    pub fn contains(&self, p: Point) -> bool {
        p.x >= self.x && p.y >= self.y && p.x < self.x + self.width && p.y < self.y + self.height
    }

    pub fn center(&self) -> Point {
        Point::new(self.x + self.width / 2.0, self.y + self.height / 2.0)
    }
}

/// One event of a stream of input, sent as it happens.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum InputEvent {
    Touch {
        /// Tells fingers down at the same time apart.
        finger: u8,
        phase: TouchPhase,
        at: Point,
        /// The screen edge a system gesture starts from, on `Down`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        edge: Option<Edge>,
    },
    Key {
        /// USB HID usage on the keyboard page (0x07), which names a key by
        /// its place and not by what a layout makes of it.
        usage: u16,
        phase: Press,
    },
    Button {
        button: Button,
        phase: Press,
    },
    /// Text entered exactly as given, whatever the keyboard's layout and
    /// autocorrection.
    Text {
        text: TypedText,
    },
    Rotate {
        to: Orientation,
    },
    Fold {
        to: Fold,
    },
}

/// The name of the key of a `usage` that enters no character and changes none
/// that were entered: it sends, leaves or moves. That it was pressed tells
/// nothing of a secret.
pub fn key_without_text(usage: u16) -> Option<&'static str> {
    Some(match usage {
        0x28 | 0x58 => "Return",
        0x29 => "Escape",
        0x2b => "Tab",
        0x4f => "the right arrow key",
        0x50 => "the left arrow key",
        0x51 => "the down arrow key",
        0x52 => "the up arrow key",
        _ => return None,
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum TouchPhase {
    Down,
    Move,
    Up,
    /// The finger is gone without completing a gesture.
    Cancel,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Press {
    Down,
    Up,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Edge {
    Top,
    Bottom,
    Left,
    Right,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Button {
    Home,
    Lock,
    VolumeUp,
    VolumeDown,
    Action,
    /// Shows or hides the on-screen keyboard.
    Keyboard,
    Back,
    Recents,
}

/// Whether a folding device is closed (outer screen) or open (inner screen).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Fold {
    Closed,
    Open,
}

/// Which way the interface is turned.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Orientation {
    #[default]
    Portrait,
    PortraitUpsideDown,
    LandscapeLeft,
    LandscapeRight,
}

/// Text on its way into a field that may be secure. Printing it shows only
/// that it is there, so it can't reach a log by way of `{:?}`.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct TypedText(pub String);

impl fmt::Debug for TypedText {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("<text>")
    }
}

impl From<&str> for TypedText {
    fn from(text: &str) -> Self {
        Self(text.to_owned())
    }
}

/// Modifier keys held with a key. Unknown bits are preserved.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Mods(pub u8);

impl Mods {
    pub const SHIFT: u8 = 1 << 0;
    pub const ALT: u8 = 1 << 1;
    pub const CTRL: u8 = 1 << 2;
    pub const COMMAND: u8 = 1 << 3;

    pub fn is_empty(&self) -> bool {
        is_default(self)
    }
}
