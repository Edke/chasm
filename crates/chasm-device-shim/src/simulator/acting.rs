//! An action as `chasm-device-input` performs it, step by step through the
//! gate.

use std::sync::Arc;
use std::time::Duration;

use chasm_device_capture::Capture;
use chasm_device_input::act::{self, Device};
use chasm_device_input::geometry;
use chasm_device_input::input::{self, Contacts};
use chasm_device_input::keys::Key;
use chasm_device_input::tree;
use chasm_device_input::typing::KeyLayout;
use chasm_device_protocol::{Aim, InputEvent, Press, TouchPhase};

use super::convert;
use super::device::{Inner, now};
use super::guard::FOCUS_ANSWERS_ACTION;
use crate::backend::{BackendError, TextFocus};
use crate::clock::lock;
use crate::steps::{StepError, Steps};

/// An action on its way through [`Steps`].
pub(super) struct Acting<'a> {
    device: &'a Arc<Inner>,
    steps: &'a Steps<'a>,
    /// What the action enters, which may be a secret.
    text: Option<&'a str>,
    /// What it enters is a secret, whatever the field says of itself.
    pub secret: bool,
    /// The field that has the keyboard, as last read, and its process.
    field: Option<(i32, tree::Node)>,
    /// The fingers it has down.
    down: Option<Contacts>,
    /// Elements whose text is a secret, as last read.
    secure: Vec<u32>,
}

impl<'a> Acting<'a> {
    pub fn new(device: &'a Arc<Inner>, steps: &'a Steps<'a>, text: Option<&'a str>) -> Self {
        Self {
            device,
            steps,
            text,
            secret: false,
            field: None,
            down: None,
            secure: Vec::new(),
        }
    }

    pub fn ended(&self) -> Result<(), StepError> {
        match self.steps.is_stopped() {
            true => Err(StepError::Stopped),
            false => Ok(()),
        }
    }

    fn touch(&self, finger: u8, phase: TouchPhase, at: geometry::Point) -> InputEvent {
        InputEvent::Touch {
            finger,
            phase,
            at: convert::point_back(at),
            edge: None,
        }
    }

    /// Sends what differs between the fingers now and `to`.
    fn fingers(
        &mut self,
        to: Option<Contacts>,
        from_edge: Option<geometry::Edge>,
    ) -> Result<(), StepError> {
        let points = |contacts: Option<Contacts>| match contacts {
            None => [None, None],
            Some(Contacts::One(a)) => [Some(a), None],
            Some(Contacts::Two(a, b)) => [Some(a), Some(b)],
        };
        let (before, after) = (points(self.down), points(to));
        for (finger, (before, after)) in (0..).zip(before.into_iter().zip(after)) {
            let (phase, at) = match (before, after) {
                (None, None) => continue,
                (None, Some(at)) => (TouchPhase::Down, at),
                (Some(_), Some(at)) => (TouchPhase::Move, at),
                (Some(at), None) => (TouchPhase::Up, at),
            };
            let mut event = self.touch(finger, phase, at);
            if let InputEvent::Touch { edge, .. } = &mut event
                && phase == TouchPhase::Down
            {
                *edge = from_edge.map(convert::edge_back);
            }
            self.steps.input(event)?;
        }
        self.down = to;
        Ok(())
    }

    fn enter(
        &mut self,
        text: &str,
        focus: TextFocus,
        field: Option<tree::ElementRef>,
    ) -> Result<(), StepError> {
        let mut entry = self.device.sim.entry().map_err(BackendError::from)?;
        self.steps.text(text, focus, || {
            let sent = match field {
                Some(field) => entry.set_value(field, text),
                None => entry.type_text(text),
            };
            Ok(sent?)
        })?;
        let event = InputEvent::Text { text: text.into() };
        lock(&self.device.guard).input(&event, &focus, now());
        Ok(entry.finish().map_err(BackendError::from)?)
    }

    fn step(&mut self, event: &input::InputEvent) -> Result<(), StepError> {
        // A replaced value goes to a field with the keyboard as well.
        if self.secret
            && matches!(
                event,
                input::InputEvent::Text(_)
                    | input::InputEvent::SetValue { .. }
                    | input::InputEvent::KeyDown(_)
            )
            && let Some((process, node)) = &self.field
        {
            lock(&self.device.guard).keep_secret(*process, node);
        }
        let key = |key: &Key, phase| InputEvent::Key {
            usage: key.0,
            phase,
        };
        let button = |b, phase| InputEvent::Button {
            button: convert::button_back(b),
            phase,
        };
        let event = match event {
            input::InputEvent::TouchDown { contacts, edge } => {
                return self.fingers(Some(*contacts), *edge);
            }
            input::InputEvent::TouchMove(contacts) => return self.fingers(Some(*contacts), None),
            input::InputEvent::TouchUp => return self.fingers(None, None),
            input::InputEvent::Text(text) => {
                let focus = self.device.typing(FOCUS_ANSWERS_ACTION);
                return self.enter(text, focus, None);
            }
            input::InputEvent::SetValue { element, text } => {
                let focus = match self.secure.contains(&element.number) {
                    true => TextFocus::Secure {
                        keyboard: crate::backend::Keyboard::Unknown,
                    },
                    false => TextFocus::Plain,
                };
                return self.enter(text, focus, Some(*element));
            }
            input::InputEvent::KeyDown(k) => key(k, Press::Down),
            input::InputEvent::KeyUp(k) => key(k, Press::Up),
            input::InputEvent::ButtonDown(b) => button(*b, Press::Down),
            input::InputEvent::ButtonUp(b) => button(*b, Press::Up),
            input::InputEvent::Rotate(to) => InputEvent::Rotate {
                to: convert::held_back(*to),
            },
            input::InputEvent::Fold(to) => InputEvent::Fold {
                to: convert::fold_back(*to),
            },
        };
        if let Some(text) = self.text
            && matches!(event, InputEvent::Key { .. })
        {
            let focus = self.device.typing(FOCUS_ANSWERS_ACTION);
            if focus.hides(&event) {
                self.steps.learn(text, focus);
                self.text = None;
            }
        }
        self.steps.input(event)
    }
}

impl Device for Acting<'_> {
    type Error = StepError;

    fn read_tree(&mut self) -> Result<tree::UiTree, StepError> {
        let tree = self.device.read_tree().map_err(BackendError::from)?;
        let guard = lock(&self.device.guard);
        self.secure = tree
            .nodes
            .iter()
            .filter(|n| n.secure || guard.is_secret(n.element.number))
            .map(|n| n.element.number)
            .collect();
        drop(guard);
        self.field = tree.focused().map(|n| (tree.process, n.clone()));
        Ok(tree)
    }

    fn send(&mut self, event: &input::InputEvent) -> Result<(), StepError> {
        match self.step(event) {
            // What was held is lifted by now, and the next wait says that
            // the action is over.
            Err(StepError::Stopped) => Ok(()),
            other => other,
        }
    }

    fn key_layout(&mut self) -> Result<KeyLayout, StepError> {
        let layout = self.device.sim.key_layout();
        Ok(layout.map_err(BackendError::from)?)
    }

    fn now(&self) -> Duration {
        Duration::from_nanos(self.steps.now_ns())
    }

    fn wait(&mut self, time: Duration) -> bool {
        self.steps.wait(time).is_ok()
    }

    fn is_at_rest(&mut self) -> bool {
        (self.device.capture.get()).is_none_or(Capture::is_at_rest)
    }

    fn aim(&mut self, aim: &act::Aim) {
        let aim = Aim {
            element: aim.element.as_ref().map(|(node, _)| convert::element(node)),
            frame: aim.element.as_ref().map(|(_, area)| convert::rect(area)),
            at: convert::point_back(aim.at),
            hold_ms: aim.hold.map(|hold| hold.as_millis() as u32),
        };
        // One that was stopped hears so when it touches.
        let _ = self.steps.aim(aim);
    }
}
