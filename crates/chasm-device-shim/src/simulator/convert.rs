//! Between the simulator crates' terms and the protocol's.

use std::time::Duration;

use chasm_device_input::act::{self, ActError, Query};
use chasm_device_input::diff::TreeDiff;
use chasm_device_input::geometry::{self, Rotation};
use chasm_device_input::input;
use chasm_device_input::keys::{self, Key};
use chasm_device_input::settle::StopReason;
use chasm_device_input::tree::{self, Fingerprint, Kind, UnseenReason};
use chasm_device_input::typing::Confirmation;
use chasm_device_protocol::{
    self as protocol, Action, Button, Change, Edge, Expectation, Fold, Mods, Node, Orientation,
    Point, Rect, Selector, Stop, Target, Traits, Typed, UiTree, Unseen,
};

use crate::backend::{BackendError, Outcome};
use crate::steps::StepError;

/// A drag's time if none is given: slow enough not to be a flick.
const DRAG: Duration = Duration::from_millis(500);

pub fn point(p: Point) -> geometry::Point {
    geometry::Point::new(p.x.into(), p.y.into())
}

pub fn point_back(p: geometry::Point) -> Point {
    Point::new(p.x as f32, p.y as f32)
}

pub fn rect(r: &geometry::Rect) -> Rect {
    Rect {
        x: r.x as f32,
        y: r.y as f32,
        width: r.width as f32,
        height: r.height as f32,
    }
}

pub fn edge(e: Edge) -> geometry::Edge {
    match e {
        Edge::Top => geometry::Edge::Top,
        Edge::Bottom => geometry::Edge::Bottom,
        Edge::Left => geometry::Edge::Left,
        Edge::Right => geometry::Edge::Right,
    }
}

pub fn edge_back(e: geometry::Edge) -> Edge {
    match e {
        geometry::Edge::Top => Edge::Top,
        geometry::Edge::Bottom => Edge::Bottom,
        geometry::Edge::Left => Edge::Left,
        geometry::Edge::Right => Edge::Right,
    }
}

/// The way to hold the device so that the interface turns `to`: an interface
/// turned to the left belongs to a device turned to the right.
pub fn held(to: Orientation) -> input::Orientation {
    match to {
        Orientation::Portrait => input::Orientation::Portrait,
        Orientation::PortraitUpsideDown => input::Orientation::PortraitUpsideDown,
        Orientation::LandscapeLeft => input::Orientation::LandscapeRight,
        Orientation::LandscapeRight => input::Orientation::LandscapeLeft,
    }
}

/// The interface's orientation on a device held so.
pub fn held_back(to: input::Orientation) -> Orientation {
    match to {
        input::Orientation::Portrait => Orientation::Portrait,
        input::Orientation::PortraitUpsideDown => Orientation::PortraitUpsideDown,
        input::Orientation::LandscapeLeft => Orientation::LandscapeRight,
        input::Orientation::LandscapeRight => Orientation::LandscapeLeft,
    }
}

pub fn fold(to: Fold) -> geometry::Fold {
    match to {
        Fold::Closed => geometry::Fold::Closed,
        Fold::Open => geometry::Fold::Open,
    }
}

pub fn fold_back(to: geometry::Fold) -> Fold {
    match to {
        geometry::Fold::Closed => Fold::Closed,
        geometry::Fold::Open => Fold::Open,
    }
}

pub fn orientation(rotation: Rotation) -> Orientation {
    match rotation {
        Rotation::Upright => Orientation::Portrait,
        Rotation::UpsideDown => Orientation::PortraitUpsideDown,
        Rotation::Clockwise => Orientation::LandscapeRight,
        Rotation::Counterclockwise => Orientation::LandscapeLeft,
    }
}

pub fn button(b: Button) -> Result<keys::Button, BackendError> {
    match b {
        Button::Home => Ok(keys::Button::Home),
        Button::Lock => Ok(keys::Button::Lock),
        Button::VolumeUp => Ok(keys::Button::VolumeUp),
        Button::VolumeDown => Ok(keys::Button::VolumeDown),
        Button::Keyboard => Ok(keys::Button::Keyboard),
        Button::Back | Button::Recents => {
            Err(BackendError::Unavailable("Android button".to_owned()))
        }
        Button::Action => Err(BackendError::Unavailable(
            "simulators have no Action button".to_owned(),
        )),
    }
}

pub fn button_back(b: keys::Button) -> Button {
    match b {
        keys::Button::Home => Button::Home,
        keys::Button::Lock => Button::Lock,
        keys::Button::VolumeUp => Button::VolumeUp,
        keys::Button::VolumeDown => Button::VolumeDown,
        keys::Button::Keyboard => Button::Keyboard,
    }
}

/// Whether the key of a usage enters characters, alone or with others held.
pub fn enters_text(usage: u16) -> bool {
    matches!(usage, 0x04..=0x27 | 0x2c..=0x38 | 0x54..=0x57 | 0x59..=0x64 | 0x67 | 0x87..=0x8b)
}

fn modifiers(mods: Mods) -> Vec<Key> {
    [
        (Mods::SHIFT, Key::SHIFT),
        (Mods::ALT, Key::OPTION),
        (Mods::CTRL, Key::CONTROL),
        (Mods::COMMAND, Key::COMMAND),
    ]
    .into_iter()
    .filter(|(bit, _)| mods.0 & bit != 0)
    .map(|(_, key)| key)
    .collect()
}

/// `Err` says why it can't be performed at all.
pub fn action(action: &Action) -> Result<act::Action, Stop> {
    Ok(match action {
        Action::Tap {
            target: to,
            hold_ms: None,
        } => act::Action::Tap(target(to)?),
        Action::Tap {
            target: to,
            hold_ms: Some(ms),
        } => act::Action::LongPress(target(to)?, Duration::from_millis((*ms).into())),
        Action::Drag {
            from,
            to,
            duration_ms,
            edge: None,
        } => act::Action::Drag {
            from: target(from)?,
            to: target(to)?,
            time: duration_ms.map_or(DRAG, |ms| Duration::from_millis(ms.into())),
        },
        // The system's own gesture, which has its own way across the screen.
        Action::Drag {
            edge: Some(from), ..
        } => act::Action::EdgeSwipe(edge(*from)),
        Action::Type {
            target: field,
            text,
            replace,
            secret: _,
        } => act::Action::Type {
            field: field.as_ref().map(target).transpose()?,
            text: text.0.clone(),
            replace: *replace,
        },
        Action::Key { usage, mods } => act::Action::Press {
            key: Key(*usage),
            modifiers: modifiers(*mods),
        },
        Action::Button { button: b } => act::Action::PressButton(button(*b)?),
        Action::Rotate { to } => act::Action::Rotate(held(*to)),
        Action::Fold { to } => act::Action::Fold(fold(*to)),
        Action::Wait { after: _ } => act::Action::Wait,
    })
}

fn target(target: &Target) -> Result<act::Target, Stop> {
    Ok(match target {
        Target::Element(e) => act::Target::Element(tree::ElementRef {
            number: u32::try_from(e.id).map_err(|_| Stop::NotFound)?,
            fingerprint: Fingerprint::of(&e.class, e.identifier.as_deref(), e.label.as_deref()),
        }),
        // One without any property matches nothing.
        Target::Match(selector) if *selector == Selector::default() => return Err(Stop::NotFound),
        Target::Match(selector) if selector.text.is_some() => {
            return Err(
                BackendError::Unavailable("acting on an element by its text".into()).into(),
            );
        }
        Target::Match(selector) => {
            let Selector {
                identifier,
                label,
                class,
                text: _,
            } = selector.clone();
            act::Target::Query(Query {
                identifier,
                label,
                class,
            })
        }
        Target::Point(at) => act::Target::Point(point(*at)),
    })
}

/// Whether the elements on the screen are as expected.
pub fn is_met(expect: &Expectation, tree: &tree::UiTree) -> bool {
    let mut on_screen = (tree.nodes.iter()).filter(|n| n.is_on_screen()).map(node);
    match expect {
        Expectation::Appears(s) => on_screen.any(|n| s.matches(&n)),
        Expectation::Disappears(s) => !on_screen.any(|n| s.matches(&n)),
        Expectation::Value { of, is } => {
            on_screen.any(|n| of.matches(&n) && n.value.as_deref() == Some(&is.0))
        }
    }
}

pub fn element(node: &tree::Node) -> protocol::ElementRef {
    protocol::ElementRef {
        id: node.element.number.into(),
        class: node.class.clone(),
        identifier: node.identifier.clone(),
        label: node.label.clone(),
    }
}

/// An element that is known only by its number.
fn bare(e: &tree::ElementRef, among: &tree::UiTree) -> protocol::ElementRef {
    match among.get(e.number) {
        Some(node) => element(node),
        None => protocol::ElementRef {
            id: e.number.into(),
            ..Default::default()
        },
    }
}

fn node(node: &tree::Node) -> Node {
    let mut traits = 0;
    for (has, bit) in [
        (
            matches!(node.kind, Kind::Button | Kind::Key),
            Traits::BUTTON,
        ),
        (node.kind.is_text_input(), Traits::TEXT_FIELD),
        (node.secure, Traits::SECURE),
        (node.editing, Traits::FOCUSED),
        (node.disabled, Traits::DISABLED),
        (node.selected, Traits::SELECTED),
        (node.kind == Kind::Spinner, Traits::BUSY),
        (
            matches!(
                node.kind,
                Kind::ScrollView | Kind::Table | Kind::Collection | Kind::WebView
            ),
            Traits::SCROLLS,
        ),
    ] {
        traits |= if has { bit } else { 0 };
    }
    Node {
        element: element(node),
        kind: match node.kind {
            Kind::Other => String::new(),
            kind => format!("{kind:?}"),
        },
        parent: node.parent.map(|p| p as u32),
        // A secure field tells only its length.
        value: (node.value.clone()).or_else(|| Some("•".repeat(node.secret_len?))),
        placeholder: node.placeholder.clone(),
        frame: node.frame.as_ref().map(rect).unwrap_or_default(),
        traits: Traits(traits),
    }
}

fn unseen(all: &[tree::Unseen]) -> Vec<Unseen> {
    let one = |u: &tree::Unseen| Unseen {
        frame: u.frame.as_ref().map(rect).unwrap_or_default(),
        why: match u.reason {
            UnseenReason::OtherProcess => "another process draws it and didn't answer",
            UnseenReason::NothingExposed => "the app exposes nothing to accessibility",
        }
        .to_owned(),
    };
    all.iter().map(one).collect()
}

pub fn ui_tree(tree: &tree::UiTree, app: Option<String>) -> UiTree {
    UiTree {
        app,
        nodes: (tree.nodes.iter())
            .map(|n| {
                let mut shown = node(n);
                if act::is_covered(n, tree) {
                    shown.traits.0 |= Traits::COVERED;
                }
                shown
            })
            .collect(),
        truncated: tree.truncated,
        unseen: unseen(&tree.unseen),
        closing: tree.closing,
    }
}

fn diff(diff: &TreeDiff, after: &tree::UiTree) -> protocol::TreeDiff {
    protocol::TreeDiff {
        added: diff.added.iter().map(node).collect(),
        removed: diff.removed.iter().map(node).collect(),
        changed: diff
            .changed
            .iter()
            .map(|c| Change {
                before: node(&c.before),
                after: node(&c.after),
            })
            .collect(),
        moved: diff.moved.iter().map(|e| bare(e, after)).collect(),
        truncated: false,
    }
}

/// `None` if the action was interrupted.
pub fn outcome(done: &act::Outcome) -> Option<Outcome> {
    Some(Outcome {
        stop: match done.stop {
            StopReason::Settled => Stop::Settled,
            StopReason::StillBusy => Stop::StillBusy,
            StopReason::LimitReached => Stop::LimitReached,
            StopReason::Unreadable => Stop::Unreadable,
            StopReason::Interrupted => return None,
        },
        met: done.met,
        unanswered: done.unanswered,
        typed: done.typed.map(|typed| match typed {
            Confirmation::Exact => Typed::Exact,
            Confirmation::LengthOnly => Typed::LengthOnly,
            Confirmation::Differs => Typed::Differs,
            Confirmation::Unknown => Typed::Unknown,
        }),
        diff: diff(&done.diff, &done.tree),
        unseen: unseen(done.unseen()),
        noisy: done.noisy.iter().map(|e| bare(e, &done.tree)).collect(),
    })
}

/// What an action that didn't happen comes to.
pub fn failure(error: ActError<StepError>) -> Result<Outcome, StepError> {
    let stop = match error {
        ActError::NotFound { unseen: parts } => {
            return Ok(Outcome {
                unseen: unseen(&parts),
                ..Stop::NotFound.into()
            });
        }
        ActError::Ambiguous(all) => Stop::Ambiguous {
            matches: all.len() as u32,
        },
        ActError::Stale { .. } => Stop::Stale {
            detail: error.to_string(),
        },
        ActError::OffScreen(_)
        | ActError::Covered { .. }
        | ActError::Disabled(_)
        | ActError::PointOffScreen(_)
        | ActError::Refused(_) => Stop::Failed {
            error: error.to_string(),
        },
        ActError::Interrupted => return Err(StepError::Stopped),
        ActError::Device { error, .. } => return Err(error),
    };
    Ok(stop.into())
}

impl From<BackendError> for Outcome {
    fn from(e: BackendError) -> Self {
        Stop::from(e).into()
    }
}
