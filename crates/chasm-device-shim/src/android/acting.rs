//! Adapts the Android emulator backend to `chasm_device_input::act::Device`,
//! routing every input and wait through [`Steps`] so user takeover interrupts
//! immediately.

use std::sync::Arc;
use std::time::Duration;

#[cfg(target_os = "macos")]
use chasm_device_capture::Capture;
use chasm_device_input::act::{self, Device};
use chasm_device_input::geometry;
use chasm_device_input::input::{self, Contacts, EditingStyle};
use chasm_device_input::keys::Key;
use chasm_device_input::tree;
use chasm_device_input::typing::KeyLayout;
use chasm_device_protocol::{Aim, InputEvent, Press, TouchPhase};

use super::convert;
use super::device::{Inner, now};
use crate::backend::{BackendError, Keyboard, TextFocus};
use crate::clock::lock;
use crate::guard::FOCUS_ANSWERS_ACTION;
use crate::steps::{StepError, Steps};

pub(super) struct Acting<'a> {
    device: &'a Arc<Inner>,
    steps: &'a Steps<'a>,
    text: Option<&'a str>,
    pub secret: bool,
    field: Option<(i32, tree::Node)>,
    down: Option<Contacts>,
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
        replace: bool,
    ) -> Result<(), StepError> {
        let target = match field {
            Some(e) => {
                let target = lock(&self.device.session_map)
                    .guest_target(e.number)
                    .ok_or_else(|| {
                        StepError::Device(BackendError::Failed("stale target element".to_owned()))
                    })?;
                Some(target)
            }
            None => None,
        };
        let allow_secret = self.secret || focus != TextFocus::Plain;
        // Prepare/verify the guest helper OUTSIDE the shim's control gate so
        // staging or reconnection never blocks user takeover.
        self.device.ensure_guest_ready()?;
        if self.steps.is_stopped() {
            return Err(StepError::Stopped);
        }
        self.steps.text(text, focus, || {
            let res = self.device.set_text_prepared(
                text,
                replace,
                target,
                allow_secret,
                &self.steps.halt,
            );
            if res.is_err() {
                // Protect the attempted payload before returning an error so an
                // open-classified write rejected by a secure destination is
                // still redacted in the journal.
                self.steps.learn(
                    text,
                    TextFocus::Secure {
                        keyboard: Keyboard::Unknown,
                    },
                );
            }
            res
        })?;
        let event = InputEvent::Text { text: text.into() };
        lock(&self.device.guard).input(&event, &focus, now());
        Ok(())
    }

    fn step(&mut self, event: &input::InputEvent) -> Result<(), StepError> {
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
                let replace = should_replace_text(focus);
                let bound = self.field.as_ref().map(|(_, node)| node.element);
                return self.enter(text, focus, bound, replace);
            }
            input::InputEvent::SetValue { element, text } => {
                let focus = if self.secret || self.secure.contains(&element.number) {
                    TextFocus::Secure {
                        keyboard: Keyboard::Unknown,
                    }
                } else {
                    TextFocus::Plain
                };
                return self.enter(text, focus, Some(*element), true);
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
        let tree = self.device.read_tree()?;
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
            Err(StepError::Stopped) => Ok(()),
            other => other,
        }
    }

    fn key_layout(&mut self) -> Result<KeyLayout, StepError> {
        Ok(KeyLayout::Us)
    }

    fn now(&self) -> Duration {
        Duration::from_nanos(self.steps.now_ns())
    }

    fn wait(&mut self, time: Duration) -> bool {
        self.steps.wait(time).is_ok()
    }

    fn is_at_rest(&mut self) -> bool {
        #[cfg(target_os = "macos")]
        {
            (self.device.capture.get()).is_none_or(Capture::is_at_rest)
        }
        #[cfg(not(target_os = "macos"))]
        {
            true
        }
    }

    fn aim(&mut self, aim: &act::Aim) {
        let aim = Aim {
            element: aim.element.as_ref().map(|(node, _)| convert::element(node)),
            frame: aim.element.as_ref().map(|(_, area)| convert::rect(area)),
            at: convert::point_back(aim.at),
            hold_ms: aim.hold.map(|hold| hold.as_millis() as u32),
        };
        let _ = self.steps.aim(aim);
    }

    fn editing_style(&self) -> EditingStyle {
        EditingStyle::Android
    }

    fn prefers_set_value(&self, _field: &tree::Node) -> bool {
        true
    }
}

/// Whether `InputEvent::Text` (append/insert intent) must fall back to
/// replacement because the focused field is secure and its existing text
/// cannot be read. Secrecy of the input payload (`self.secret`) is kept
/// separate so `type --append --from` appends cleanly in plain fields.
fn should_replace_text(focus: TextFocus) -> bool {
    matches!(focus, TextFocus::Secure { .. })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn append_secret_into_plain_field_does_not_replace_existing_text() {
        // `type --append --from` into a plain field sets `secret = true` and
        // emits `InputEvent::Text` with `focus = TextFocus::Plain`.
        assert!(!should_replace_text(TextFocus::Plain));
        assert!(!should_replace_text(TextFocus::Unknown));
        assert!(should_replace_text(TextFocus::Secure {
            keyboard: Keyboard::Hidden,
        }));
    }
}
