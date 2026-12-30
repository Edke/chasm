//! Scripted trees for the unit tests.

use crate::geometry::{Rect, Rotation, Screen, Size};
use crate::tree::{ElementRef, Fingerprint, Kind, Node, UiTree};

pub fn screen() -> Screen {
    Screen {
        panel: Size {
            width: 400.0,
            height: 800.0,
        },
        scale: 3.0,
        rotation: Rotation::Upright,
        digitizer: 0,
        fold: None,
    }
}

/// An element labelled `label`, at a place of its own for its number.
pub fn node(number: u32, kind: Kind, label: &str) -> Node {
    let frame = Rect::new(10.0, f64::from(number) * 20.0, 100.0, 18.0);
    Node {
        element: ElementRef {
            number,
            fingerprint: Fingerprint::of("UIView", None, Some(label)),
        },
        parent: None,
        kind,
        class: "UIView".into(),
        identifier: None,
        label: Some(label.into()),
        value: None,
        placeholder: None,
        frame: Some(frame),
        visible: Some(frame),
        point: None,
        behind: None,
        secure: false,
        secret_len: None,
        editing: false,
        selected: false,
        disabled: false,
    }
}

pub fn tree(nodes: impl IntoIterator<Item = Node>) -> UiTree {
    UiTree {
        process: 100,
        screen: screen(),
        nodes: nodes.into_iter().collect(),
        unseen: Vec::new(),
        truncated: false,
        closing: false,
    }
}
