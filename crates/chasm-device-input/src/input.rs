//! Input events, and the gestures made of them.

use std::time::Duration;

use crate::geometry::{Edge, Fold, Point, Rect, Screen};
use crate::keys::{Button, Key};
use crate::tree::ElementRef;

/// The fingers on the screen. The simulator's digitizer takes at most two.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Contacts {
    One(Point),
    Two(Point, Point),
}

/// The way the device is held. Whether the interface follows is up to the app;
/// [`Screen::rotation`] says what it did.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Orientation {
    Portrait,
    PortraitUpsideDown,
    /// Turned a quarter counterclockwise.
    LandscapeLeft,
    /// Turned a quarter clockwise.
    LandscapeRight,
}

/// One thing done to the device.
#[derive(Clone, Debug, PartialEq)]
pub enum InputEvent {
    TouchDown {
        contacts: Contacts,
        /// Set for a system edge gesture.
        edge: Option<Edge>,
    },
    TouchMove(Contacts),
    TouchUp,
    KeyDown(Key),
    KeyUp(Key),
    ButtonDown(Button),
    ButtonUp(Button),
    /// Text for whichever field has the keyboard.
    Text(String),
    /// Replaces what a field holds without the keyboard.
    SetValue {
        element: ElementRef,
        text: String,
    },
    Rotate(Orientation),
    Fold(Fold),
}

/// An event and how long to wait after it.
#[derive(Clone, Debug, PartialEq)]
pub struct Step {
    pub event: InputEvent,
    pub then: Duration,
}

/// The way a finger moves.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Direction {
    Up,
    Down,
    Left,
    Right,
}

/// Platform-specific text-editing shortcuts.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum EditingStyle {
    /// iOS: Cmd+Down, Shift+Cmd+Up, Backspace.
    #[default]
    Ios,
    /// Android: Ctrl+A, Backspace.
    Android,
}

/// How long a finger stays down in a tap: well above one frame, so no app
/// misses it, and well below a long press.
const TAP_HOLD: Duration = Duration::from_millis(40);
/// One frame at 60 Hz, the rate the digitizer is read at.
const FRAME: Duration = Duration::from_millis(16);
const BUTTON_HOLD: Duration = Duration::from_millis(60);
const KEY_HOLD: Duration = Duration::from_millis(4);
const SWIPE_TIME: Duration = Duration::from_millis(200);

fn step(event: InputEvent, then: Duration) -> Step {
    Step { event, then }
}

pub fn tap(at: Point) -> Vec<Step> {
    press(at, TAP_HOLD)
}

/// A tap held for `hold`.
pub fn press(at: Point, hold: Duration) -> Vec<Step> {
    let down = InputEvent::TouchDown {
        contacts: Contacts::One(at),
        edge: None,
    };
    vec![step(down, hold), step(InputEvent::TouchUp, Duration::ZERO)]
}

/// Moves from `start` to `end` over `time`, one move a frame.
fn glide(time: Duration, edge: Option<Edge>, at: impl Fn(f64) -> Contacts) -> Vec<Step> {
    let moves = (time.as_millis() / FRAME.as_millis()).max(2) as u32;
    let mut steps = vec![step(
        InputEvent::TouchDown {
            contacts: at(0.0),
            edge,
        },
        FRAME,
    )];
    steps.extend((1..=moves).map(|i| {
        let contacts = at(f64::from(i) / f64::from(moves));
        step(InputEvent::TouchMove(contacts), time / moves)
    }));
    steps.push(step(InputEvent::TouchUp, Duration::ZERO));
    steps
}

pub fn drag(from: Point, to: Point, time: Duration) -> Vec<Step> {
    glide(time, None, |f| Contacts::One(from.toward(to, f)))
}

/// A quick swipe through the middle of `area`.
pub fn swipe(area: Rect, direction: Direction) -> Vec<Step> {
    const REACH: f64 = 0.35;
    let center = area.center();
    let (dx, dy) = match direction {
        Direction::Up => (0.0, -area.height * REACH),
        Direction::Down => (0.0, area.height * REACH),
        Direction::Left => (-area.width * REACH, 0.0),
        Direction::Right => (area.width * REACH, 0.0),
    };
    let from = Point::new(center.x - dx, center.y - dy);
    let to = Point::new(center.x + dx, center.y + dy);
    drag(from, to, SWIPE_TIME)
}

/// Fast enough to go home from the bottom of an iPad. A swipe of 200 ms over
/// the same way opened the app switcher in a quarter of the tries.
const EDGE_SWIPE_TIME: Duration = Duration::from_millis(120);

/// A swipe in from the middle of an edge to the middle of the screen, which
/// the system takes as its own gesture.
pub fn edge_swipe(screen: &Screen, edge: Edge) -> Vec<Step> {
    let size = screen.size();
    let middle = screen.bounds().center();
    let from = match edge {
        Edge::Top => Point::new(middle.x, 0.0),
        Edge::Bottom => Point::new(middle.x, size.height - 1.0),
        Edge::Left => Point::new(0.0, middle.y),
        Edge::Right => Point::new(size.width - 1.0, middle.y),
    };
    glide(EDGE_SWIPE_TIME, Some(edge), |f| {
        Contacts::One(from.toward(middle, f))
    })
}

/// Two fingers moving apart (`scale` above 1) or together about the middle of
/// `area`, staying inside it.
pub fn pinch(area: Rect, scale: f64) -> Vec<Step> {
    let center = area.center();
    let widest = area.width * 0.45;
    let (from, to) = if scale >= 1.0 {
        (widest / scale, widest)
    } else {
        (widest, widest * scale)
    };
    glide(Duration::from_millis(400), None, |f| {
        let reach = from + (to - from) * f;
        Contacts::Two(
            Point::new(center.x - reach, center.y),
            Point::new(center.x + reach, center.y),
        )
    })
}

/// Presses `key` with `modifiers` held.
pub fn chord(modifiers: &[Key], key: Key) -> Vec<Step> {
    let down = |&k: &Key| step(InputEvent::KeyDown(k), KEY_HOLD);
    let up = |&k: &Key| step(InputEvent::KeyUp(k), KEY_HOLD);
    modifiers
        .iter()
        .map(down)
        .chain([down(&key), up(&key)])
        .chain(modifiers.iter().rev().map(up))
        .collect()
}

pub fn button(button: Button) -> Vec<Step> {
    vec![
        step(InputEvent::ButtonDown(button), BUTTON_HOLD),
        step(InputEvent::ButtonUp(button), Duration::ZERO),
    ]
}

/// Empties the field that has the keyboard using iOS shortcuts. `pause` is how
/// long each takes to have its effect.
pub fn clear_field(pause: Duration) -> Vec<Step> {
    clear_field_for(EditingStyle::Ios, pause)
}

/// Empties the field that has the keyboard using the platform's shortcuts.
/// `pause` is how long each takes to have its effect.
pub fn clear_field_for(style: EditingStyle, pause: Duration) -> Vec<Step> {
    let shortcuts: Vec<Vec<Step>> = match style {
        EditingStyle::Ios => vec![
            chord(&[Key::COMMAND], Key::DOWN),
            chord(&[Key::SHIFT, Key::COMMAND], Key::UP),
            chord(&[], Key::BACKSPACE),
        ],
        EditingStyle::Android => vec![chord(&[Key::CONTROL], Key::A), chord(&[], Key::BACKSPACE)],
    };
    let mut steps = Vec::new();
    for shortcut in shortcuts {
        steps.extend(shortcut);
        if let Some(last) = steps.last_mut() {
            last.then += pause;
        }
    }
    steps
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::screen;

    /// Every gesture must leave nothing held down.
    fn assert_released(steps: &[Step]) {
        let (mut touching, mut keys) = (false, Vec::new());
        for s in steps {
            match &s.event {
                InputEvent::TouchDown { .. } => {
                    assert!(!touching);
                    touching = true;
                }
                InputEvent::TouchMove(_) => assert!(touching),
                InputEvent::TouchUp => touching = false,
                InputEvent::KeyDown(k) => keys.push(*k),
                InputEvent::KeyUp(k) => keys.retain(|held| held != k),
                _ => {}
            }
        }
        assert!(!touching && keys.is_empty());
    }

    #[test]
    fn gestures_release_what_they_press() {
        let area = Rect::new(0.0, 0.0, 200.0, 300.0);
        let p = Point::new(5.0, 5.0);
        for steps in [
            tap(p),
            press(p, Duration::from_secs(1)),
            drag(p, Point::new(9.0, 9.0), Duration::ZERO),
            swipe(area, Direction::Left),
            edge_swipe(&screen(), Edge::Bottom),
            pinch(area, 2.0),
            clear_field(Duration::ZERO),
            clear_field_for(EditingStyle::Android, Duration::ZERO),
        ] {
            assert_released(&steps);
        }
    }

    #[test]
    fn android_clear_field_sends_ctrl_a_then_backspace() {
        let pause = Duration::from_millis(50);
        let steps = clear_field_for(EditingStyle::Android, pause);
        let events: Vec<_> = steps.iter().map(|s| s.event.clone()).collect();
        assert_eq!(
            events,
            vec![
                InputEvent::KeyDown(Key::CONTROL),
                InputEvent::KeyDown(Key::A),
                InputEvent::KeyUp(Key::A),
                InputEvent::KeyUp(Key::CONTROL),
                InputEvent::KeyDown(Key::BACKSPACE),
                InputEvent::KeyUp(Key::BACKSPACE),
            ]
        );
        assert_eq!(steps[3].then, KEY_HOLD + pause);
        assert_eq!(steps[5].then, KEY_HOLD + pause);
    }

    #[test]
    fn a_drag_ends_exactly_where_asked_and_takes_its_time() {
        let to = Point::new(100.0, 50.0);
        let steps = drag(Point::new(0.0, 0.0), to, Duration::from_millis(320));
        assert_eq!(
            steps[steps.len() - 2].event,
            InputEvent::TouchMove(Contacts::One(to))
        );
        let total: Duration = steps.iter().map(|s| s.then).sum();
        assert_eq!(total, Duration::from_millis(320) + FRAME);
    }
}
