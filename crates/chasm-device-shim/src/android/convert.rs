//! Conversions between `chasm_device_protocol`, `chasm_device_input`,
//! `chasm_device_android`, and `chasm_device_capture` types for Android.

use std::time::Duration;

use chasm_device_android::input as android_input;
use chasm_device_input::act::{self, ActError, Query};
use chasm_device_input::diff::TreeDiff;
use chasm_device_input::geometry::{self, Rotation};
use chasm_device_input::input;
use chasm_device_input::keys::{self, Key};
use chasm_device_input::settle::StopReason;
use chasm_device_input::tree::{self, Fingerprint, Kind, UnseenReason};
use chasm_device_input::typing::Confirmation;
use chasm_device_protocol::{
    self as protocol, Action, Button, Change, Edge, Expectation, Mods, Node, Orientation, Point,
    Rect, Selector, Stop, Target, Traits, Typed, UiTree, Unseen,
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

/// Converts a protocol [`Orientation`] to the Z-axis rotation degrees passed
/// to `setPhysicalModel(ROTATION, [0, 0, deg], STEP)`.
pub fn orientation_to_z_degrees(to: Orientation) -> f32 {
    match to {
        Orientation::Portrait => 0.0,
        Orientation::LandscapeLeft => 90.0,
        Orientation::PortraitUpsideDown => 180.0,
        Orientation::LandscapeRight => -90.0,
    }
}

pub fn protocol_to_android_orientation(to: Orientation) -> android_input::Orientation {
    match to {
        Orientation::Portrait => android_input::Orientation::Portrait,
        Orientation::LandscapeLeft => android_input::Orientation::Landscape,
        Orientation::PortraitUpsideDown => android_input::Orientation::ReversePortrait,
        Orientation::LandscapeRight => android_input::Orientation::ReverseLandscape,
    }
}

/// Converts emulator `PhysicalModelValue(ROTATION)` Z-axis degrees to orientation.
pub fn z_degrees_to_android_orientation(deg: f32) -> android_input::Orientation {
    let norm = ((deg % 360.0) + 360.0) % 360.0;
    if (45.0..135.0).contains(&norm) {
        android_input::Orientation::Landscape
    } else if (135.0..225.0).contains(&norm) {
        android_input::Orientation::ReversePortrait
    } else if (225.0..315.0).contains(&norm) {
        android_input::Orientation::ReverseLandscape
    } else {
        android_input::Orientation::Portrait
    }
}

/// Converts emulator `ImageFormat.rotation.rotation` to `chasm_device_android::input::Orientation`.
pub fn proto_to_android_orientation(raw: i32) -> android_input::Orientation {
    match raw {
        1 => android_input::Orientation::Landscape,
        2 => android_input::Orientation::ReversePortrait,
        3 => android_input::Orientation::ReverseLandscape,
        _ => android_input::Orientation::Portrait,
    }
}

pub fn android_to_protocol_orientation(o: android_input::Orientation) -> Orientation {
    match o {
        android_input::Orientation::Portrait => Orientation::Portrait,
        android_input::Orientation::Landscape => Orientation::LandscapeLeft,
        android_input::Orientation::ReversePortrait => Orientation::PortraitUpsideDown,
        android_input::Orientation::ReverseLandscape => Orientation::LandscapeRight,
    }
}

pub fn android_to_rotation(o: android_input::Orientation) -> Rotation {
    match o {
        android_input::Orientation::Portrait => Rotation::Upright,
        android_input::Orientation::Landscape => Rotation::Counterclockwise,
        android_input::Orientation::ReversePortrait => Rotation::UpsideDown,
        android_input::Orientation::ReverseLandscape => Rotation::Clockwise,
    }
}

#[cfg(target_os = "macos")]
pub fn android_to_capture_orientation(
    o: android_input::Orientation,
) -> chasm_device_capture::Orientation {
    match o {
        android_input::Orientation::Portrait => chasm_device_capture::Orientation::Portrait,
        android_input::Orientation::Landscape => chasm_device_capture::Orientation::LandscapeLeft,
        android_input::Orientation::ReversePortrait => {
            chasm_device_capture::Orientation::PortraitUpsideDown
        }
        android_input::Orientation::ReverseLandscape => {
            chasm_device_capture::Orientation::LandscapeRight
        }
    }
}

pub fn held(to: Orientation) -> input::Orientation {
    match to {
        Orientation::Portrait => input::Orientation::Portrait,
        Orientation::PortraitUpsideDown => input::Orientation::PortraitUpsideDown,
        Orientation::LandscapeLeft => input::Orientation::LandscapeRight,
        Orientation::LandscapeRight => input::Orientation::LandscapeLeft,
    }
}

pub fn fold_back(to: geometry::Fold) -> protocol::Fold {
    match to {
        geometry::Fold::Closed => protocol::Fold::Closed,
        geometry::Fold::Open => protocol::Fold::Open,
    }
}

pub fn held_back(to: input::Orientation) -> Orientation {
    match to {
        input::Orientation::Portrait => Orientation::Portrait,
        input::Orientation::PortraitUpsideDown => Orientation::PortraitUpsideDown,
        input::Orientation::LandscapeLeft => Orientation::LandscapeRight,
        input::Orientation::LandscapeRight => Orientation::LandscapeLeft,
    }
}

/// Converts an upright dp/point coordinate into physical portrait panel pixels
/// for `EmulatorController::sendTouch`.
pub fn dp_to_panel_px(
    at: Point,
    panel_px: (u32, u32),
    dpi: u32,
    orientation: android_input::Orientation,
) -> (i32, i32) {
    let scale = f64::from(dpi.max(160)) / 160.0;
    let (pw, ph) = (panel_px.0.max(1) as i32, panel_px.1.max(1) as i32);
    let (upright_w, upright_h) = match orientation {
        android_input::Orientation::Portrait | android_input::Orientation::ReversePortrait => {
            (pw, ph)
        }
        android_input::Orientation::Landscape | android_input::Orientation::ReverseLandscape => {
            (ph, pw)
        }
    };
    let ux = ((f64::from(at.x) * scale).round() as i32).clamp(0, upright_w - 1);
    let uy = ((f64::from(at.y) * scale).round() as i32).clamp(0, upright_h - 1);
    let (px, py) = orientation.to_panel((pw, ph), (ux, uy));
    (px.clamp(0, pw - 1), py.clamp(0, ph - 1))
}

/// Maps a protocol hardware [`Button`] to its Linux evdev key code.
pub fn button_to_evdev(b: Button) -> Result<i32, BackendError> {
    match b {
        Button::Home => Ok(android_input::KEY_HOME),
        Button::Back => Ok(android_input::KEY_BACK),
        Button::Recents => Ok(android_input::KEY_APPSELECT),
        Button::Lock => Ok(android_input::KEY_POWER),
        Button::VolumeUp => Ok(android_input::KEY_VOLUMEUP),
        Button::VolumeDown => Ok(android_input::KEY_VOLUMEDOWN),
        Button::Keyboard => Err(BackendError::Unavailable(
            "Android emulators have no dedicated keyboard toggle key".to_owned(),
        )),
        Button::Action => Err(BackendError::Unavailable(
            "Android emulators have no Action button".to_owned(),
        )),
    }
}

pub fn button(b: Button) -> Result<keys::Button, BackendError> {
    match b {
        Button::Home => Ok(keys::Button::Home),
        Button::Back => Ok(keys::Button::Back),
        Button::Recents => Ok(keys::Button::Recents),
        Button::Lock => Ok(keys::Button::Lock),
        Button::VolumeUp => Ok(keys::Button::VolumeUp),
        Button::VolumeDown => Ok(keys::Button::VolumeDown),
        Button::Keyboard => Ok(keys::Button::Keyboard),
        Button::Action => Err(BackendError::Unavailable(
            "Android emulators have no Action button".to_owned(),
        )),
    }
}

pub fn button_back(b: keys::Button) -> Button {
    match b {
        keys::Button::Home => Button::Home,
        keys::Button::Back => Button::Back,
        keys::Button::Recents => Button::Recents,
        keys::Button::Lock => Button::Lock,
        keys::Button::VolumeUp => Button::VolumeUp,
        keys::Button::VolumeDown => Button::VolumeDown,
        keys::Button::Keyboard => Button::Keyboard,
    }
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
        Action::Fold { .. } => {
            return Err(Stop::Unavailable {
                why: "this device doesn't fold".into(),
            });
        }
        Action::Wait { after: _ } => act::Action::Wait,
    })
}

fn target(target: &Target) -> Result<act::Target, Stop> {
    Ok(match target {
        Target::Element(e) => act::Target::Element(tree::ElementRef {
            number: u32::try_from(e.id).map_err(|_| Stop::NotFound)?,
            fingerprint: Fingerprint::of(&e.class, e.identifier.as_deref(), e.label.as_deref()),
        }),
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
                if act::is_covered(n, tree) || n.behind.is_some() {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dp_to_panel_inverse_rotates_all_orientations() {
        // 1080x2400 @ 320 dpi -> scale = 2.0
        let panel = (1080, 2400);
        let dpi = 320;
        assert_eq!(
            dp_to_panel_px(
                Point::new(50.0, 100.0),
                panel,
                dpi,
                android_input::Orientation::Portrait
            ),
            (100, 200)
        );
        // Upright (200, 979) px = (100.0, 489.5) dp in Landscape -> panel (100, 200).
        assert_eq!(
            dp_to_panel_px(
                Point::new(100.0, 489.5),
                panel,
                dpi,
                android_input::Orientation::Landscape
            ),
            (100, 200)
        );
        // Upright (979, 2199) px = (489.5, 1099.5) dp in ReversePortrait -> panel (100, 200).
        assert_eq!(
            dp_to_panel_px(
                Point::new(489.5, 1099.5),
                panel,
                dpi,
                android_input::Orientation::ReversePortrait
            ),
            (100, 200)
        );
        // Upright (2199, 100) px = (1099.5, 50.0) dp in ReverseLandscape -> panel (100, 200).
        assert_eq!(
            dp_to_panel_px(
                Point::new(1099.5, 50.0),
                panel,
                dpi,
                android_input::Orientation::ReverseLandscape
            ),
            (100, 200)
        );
    }

    #[test]
    fn android_buttons_map_to_evdev() {
        assert_eq!(button_to_evdev(Button::Home).unwrap(), 102);
        assert_eq!(button_to_evdev(Button::Back).unwrap(), 158);
        assert_eq!(button_to_evdev(Button::Recents).unwrap(), 580);
        assert_eq!(button_to_evdev(Button::Lock).unwrap(), 116);
        assert_eq!(button_to_evdev(Button::VolumeUp).unwrap(), 115);
        assert_eq!(button_to_evdev(Button::VolumeDown).unwrap(), 114);
        assert!(button_to_evdev(Button::Action).is_err());
    }
}
