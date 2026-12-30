//! Actions: input as a transaction that finds its target, acts, waits for
//! the interface to settle and says what changed.

use serde::{Deserialize, Serialize};

use crate::bound::LIST_BYTES;
use crate::{
    Actor, Button, Edge, ElementRef, Fold, Mods, Node, Orientation, Point, TypedText, Unseen, clip,
    is_default,
};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum Action {
    Tap {
        target: Target,
        /// How long the finger stays down; a plain tap's time if absent.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        hold_ms: Option<u32>,
    },
    Drag {
        from: Target,
        to: Target,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        duration_ms: Option<u32>,
        /// The screen edge a system gesture starts from.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        edge: Option<Edge>,
    },
    /// Enters text exactly as given, into `target` or, without one, the
    /// focused field.
    Type {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target: Option<Target>,
        text: TypedText,
        /// The text takes the place of what the field holds.
        #[serde(default, skip_serializing_if = "is_default")]
        replace: bool,
        /// The text is a secret whatever field it goes into: it is neither
        /// recorded nor shown where the app repeats it.
        #[serde(default, skip_serializing_if = "is_default")]
        secret: bool,
    },
    /// Presses and releases a key, by its HID usage as in
    /// [`crate::InputEvent::Key`].
    Key {
        usage: u16,
        #[serde(default, skip_serializing_if = "Mods::is_empty")]
        mods: Mods,
    },
    Button {
        button: Button,
    },
    Rotate {
        to: Orientation,
    },
    Fold {
        to: Fold,
    },
    /// Does nothing but wait for the expectation.
    Wait {
        /// What chasmd has just done to the device by another way, which
        /// this waits for the interface to answer. It is recorded with the
        /// action.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        after: Option<Outside>,
    },
}

/// What is done to a device without input.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Outside {
    Launched { bundle: String },
    OpenedUrl { url: String },
}

/// What an action is aimed at.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum Target {
    /// An element of a tree read earlier.
    Element(ElementRef),
    /// The one element that matches.
    Match(Selector),
    Point(Point),
}

/// Elements having every property given.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Selector {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identifier: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub class: Option<String>,
    /// Part of what the element says: its label, its value or, whole, its
    /// identifier. Case and runs of white space don't matter.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
}

impl Selector {
    pub fn identifier(identifier: &str) -> Self {
        Self {
            identifier: Some(identifier.to_owned()),
            ..Self::default()
        }
    }

    pub fn text(text: &str) -> Self {
        Self {
            text: Some(text.to_owned()),
            ..Self::default()
        }
    }

    /// A selector without any property matches nothing.
    pub fn matches(&self, node: &Node) -> bool {
        let element = &node.element;
        *self != Self::default()
            && self.text.as_ref().is_none_or(|t| says(node, t))
            && self.class.as_ref().is_none_or(|c| *c == element.class)
            && (self.identifier.is_none() || self.identifier == element.identifier)
            && (self.label.is_none() || self.label == element.label)
    }
}

/// Whether `c` has no look of its own, but may disguise a text or turn it
/// around.
pub fn is_invisible(c: char) -> bool {
    matches!(c, '\u{ad}' | '\u{61c}' | '\u{180e}' | '\u{feff}'
        | '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}'
        | '\u{2060}'..='\u{206f}' | '\u{fff9}'..='\u{fffb}'
        | '\u{e0000}'..='\u{e007f}')
}

/// `text` as it looks, in lower case with single spaces, for comparing.
pub fn folded(text: &str) -> String {
    let seen: String = (text.chars().filter(|c| !is_invisible(*c)))
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let words: Vec<_> = seen.split_whitespace().collect();
    words.join(" ").to_lowercase()
}

fn says(node: &Node, text: &str) -> bool {
    let text = folded(text);
    // The keys of the on-screen keyboard would match any single letter.
    if text.is_empty() || node.kind == "Key" {
        return false;
    }
    let element = &node.element;
    let has = |t: &Option<String>| t.as_ref().is_some_and(|t| folded(t).contains(&text));
    has(&element.label)
        || (!node.is_secure() && has(&node.value))
        || (element.identifier.as_ref()).is_some_and(|i| folded(i) == text)
}

/// What the action should lead to. The action waits for it, up to its
/// limit.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Expectation {
    Appears(Selector),
    Disappears(Selector),
    Value { of: Selector, is: TypedText },
}

/// What came of an action.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ActionResult {
    pub stop: Stop,
    /// Whether the device got any of the action's input. Anything but
    /// [`Delivered::Nothing`] means that repeating the action isn't safe.
    pub delivered: Delivered,
    /// Whether the expectation was met; `None` if there was none or the
    /// action ended before it could be judged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub met: Option<bool>,
    /// All of the action was delivered and nothing the tree shows answered
    /// it. It may have worked without a trace, or the interface may have
    /// ignored it, as one that has just appeared can. Only another look, at
    /// the screen or at [`Self::unseen`], tells whether to repeat it.
    #[serde(default, skip_serializing_if = "is_default")]
    pub unanswered: bool,
    /// Whether text that was entered is in its field now.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub typed: Option<Typed>,
    #[serde(default, skip_serializing_if = "is_default")]
    pub diff: TreeDiff,
    /// Areas whose content the tree can't see: what the action changed, or
    /// the element that wasn't found, may be there.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unseen: Vec<Unseen>,
    /// Elements that kept changing and weren't waited for.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub noisy: Vec<ElementRef>,
    /// Crashes and logged errors since the action began, the first of them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub errors: Vec<String>,
}

impl ActionResult {
    /// A result that says only why the action stopped.
    pub fn stopped(stop: Stop, delivered: Delivered) -> Self {
        Self {
            stop,
            delivered,
            met: None,
            unanswered: false,
            typed: None,
            diff: TreeDiff::default(),
            unseen: Vec::new(),
            noisy: Vec::new(),
            errors: Vec::new(),
        }
    }

    /// Cuts the result to what a message holds.
    pub fn bound(&mut self) {
        const MAX_LISTED: usize = 32;
        self.stop.clip();
        self.diff.bound();
        Unseen::bound(&mut self.unseen);
        self.noisy.truncate(MAX_LISTED);
        self.noisy.iter_mut().for_each(ElementRef::clip);
        self.errors.truncate(MAX_LISTED);
        self.errors.iter_mut().for_each(clip);
    }
}

/// What a field shows of the text that was entered into it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Typed {
    /// All of it.
    Exact,
    /// As many characters, in a field that doesn't show which.
    LengthOnly,
    /// Something else, as when the app changed or refused some of it.
    Differs,
    /// The field can't be read anymore.
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Delivered {
    /// Nothing reached the device.
    Nothing,
    /// Some of it did, or may have.
    Partly,
    All,
}

/// Why an action stopped.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Stop {
    /// The interface stopped changing.
    Settled,
    /// It was still working, as a spinner shows, at the limit.
    StillBusy,
    /// It was still changing at the limit.
    LimitReached,
    /// It couldn't be read anymore, so what the action led to is unknown.
    Unreadable,
    /// Control went to `by` in the middle of the action.
    TakenOver {
        by: Actor,
    },
    /// [`crate::Request::CancelAct`], or a release of the agent's control.
    Cancelled,
    /// The target is no longer what its [`ElementRef`] describes.
    Stale {
        detail: String,
    },
    NotFound,
    /// Several elements match, and none was chosen.
    Ambiguous {
        matches: u32,
    },
    /// The device can't do this.
    Unavailable {
        why: String,
    },
    Failed {
        error: String,
    },
    /// The shim died during the action. A later one found it unfinished.
    Interrupted,
    /// The device shut down, or the run ended.
    DeviceLost,
}

impl Stop {
    /// Whether all of the action was done, whatever the interface made of
    /// it.
    pub fn ran_its_course(&self) -> bool {
        matches!(
            self,
            Stop::Settled | Stop::StillBusy | Stop::LimitReached | Stop::Unreadable
        )
    }

    fn clip(&mut self) {
        match self {
            Stop::Stale { detail: text }
            | Stop::Unavailable { why: text }
            | Stop::Failed { error: text } => clip(text),
            _ => {}
        }
    }
}

/// How the interface differs from before.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct TreeDiff {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub added: Vec<Node>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub removed: Vec<Node>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub changed: Vec<Change>,
    /// Elements that only moved.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub moved: Vec<ElementRef>,
    /// Some were left out to keep the message within its bounds.
    #[serde(default, skip_serializing_if = "is_default")]
    pub truncated: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Change {
    pub before: Node,
    pub after: Node,
}

impl TreeDiff {
    pub fn is_empty(&self) -> bool {
        self.added.is_empty()
            && self.removed.is_empty()
            && self.changed.is_empty()
            && self.moved.is_empty()
    }

    fn bound(&mut self) {
        let one = |node: &mut Node| {
            node.clip();
            node.cost()
        };
        self.truncated |= bound_list(&mut self.added, LIST_BYTES, one);
        self.truncated |= bound_list(&mut self.removed, LIST_BYTES, one);
        self.truncated |= bound_list(&mut self.changed, LIST_BYTES, |c| {
            one(&mut c.before) + one(&mut c.after)
        });
        self.truncated |= bound_list(&mut self.moved, LIST_BYTES / 8, |e| {
            e.clip();
            e.cost()
        });
    }
}

/// Keeps the items that fit in `bytes`. Whether some didn't.
fn bound_list<T>(items: &mut Vec<T>, bytes: usize, mut cost: impl FnMut(&mut T) -> usize) -> bool {
    let mut total = 0;
    let over = items.iter_mut().position(|item| {
        total += cost(item);
        total > bytes
    });
    if let Some(end) = over {
        items.truncate(end);
    }
    over.is_some()
}
