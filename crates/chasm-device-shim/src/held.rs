//! What is held down on the device, and by whom.

use chasm_device_protocol::{Actor, Button, InputEvent, Press, Refusal, TouchPhase};

use crate::journal::Privacy;
use crate::shim::{Refused, Source};

/// What is down on the device.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Held {
    Finger(u8),
    Key(u16),
    Button(Button),
}

/// How it got there.
#[derive(Clone, Debug)]
pub(crate) struct Hold {
    pub source: Source,
    pub actor: Actor,
    /// Of the event that put it down. What follows is as private, wherever
    /// the focus is by then.
    pub privacy: Privacy,
    pub lift: InputEvent,
}

impl Held {
    pub fn of(event: &InputEvent) -> Option<Self> {
        match event {
            InputEvent::Touch { finger, .. } => Some(Held::Finger(*finger)),
            InputEvent::Key { usage, .. } => Some(Held::Key(*usage)),
            InputEvent::Button { button, .. } => Some(Held::Button(*button)),
            InputEvent::Text { .. } | InputEvent::Rotate { .. } | InputEvent::Fold { .. } => None,
        }
    }
}

pub(crate) fn find(held: &[(Held, Hold)], key: Held) -> Option<&Hold> {
    held.iter().find(|(h, _)| *h == key).map(|(_, hold)| hold)
}

pub(crate) fn is_lift(event: &InputEvent) -> bool {
    matches!(
        event,
        InputEvent::Touch {
            phase: TouchPhase::Up | TouchPhase::Cancel,
            ..
        } | InputEvent::Key {
            phase: Press::Up,
            ..
        } | InputEvent::Button {
            phase: Press::Up,
            ..
        }
    )
}

/// The event that undoes `event`, if it puts something down.
pub(crate) fn lift_of(event: &InputEvent) -> Option<InputEvent> {
    let mut lift = event.clone();
    match &mut lift {
        InputEvent::Touch { phase, edge, .. } if *phase == TouchPhase::Down => {
            *phase = TouchPhase::Cancel;
            *edge = None;
        }
        InputEvent::Key { phase, .. } | InputEvent::Button { phase, .. }
            if *phase == Press::Down =>
        {
            *phase = Press::Up;
        }
        _ => return None,
    }
    Some(lift)
}

/// Refuses what doesn't follow from what is down: putting down what is down
/// already, and moving or lifting what isn't, or is someone else's.
pub(crate) fn check_held(
    held: &[(Held, Hold)],
    source: Source,
    event: &InputEvent,
) -> Result<(), Refused> {
    let Some(key) = Held::of(event) else {
        return Ok(());
    };
    let theirs = held
        .iter()
        .any(|(_, h)| h.source != source && h.actor == Actor::User);
    match (find(held, key), lift_of(event).is_some()) {
        (None, true) if theirs && matches!(key, Held::Finger(_)) => Err(Refused::new(
            Refusal::Busy,
            "the user is touching the device in another view",
        )),
        (None, true) => Ok(()),
        (Some(hold), false) if hold.source == source => Ok(()),
        // Taking control lifts what an agent holds, before this arrives.
        (Some(hold), true) if hold.source != source && hold.actor != Actor::User => Ok(()),
        (Some(_), true) => Err(Refused::new(Refusal::BadRequest, "it is down already")),
        _ => Err(Refused::new(Refusal::BadRequest, "it isn't down")),
    }
}
