//! A device that follows a script, for tests on every platform.
//!
//! It is deterministic: its clock stands still except when something waits
//! on it, and then it jumps ahead to when the wait is over, with the
//! script's effects taking place on the way. So a wait of ten seconds takes
//! no time, and gives the same result every run.

mod script;

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::Duration;

use chasm_device_protocol::journal::DeviceEntry;
use chasm_device_protocol::{
    Action, Aim, Availability, Capabilities, Change, Edge, Expectation, Fold, InputEvent, Mods,
    Node, Point, Power, Press, Screen, Stop, Target, TouchPhase, Traits, TreeDiff, Typed, UiTree,
};

pub use script::{Effect, Rule, Script, What, When};

use crate::backend::{Backend, BackendError, Host, Keyboard, Outcome, TextFocus};
use crate::clock::{Clock, Halt, lock};
use crate::steps::{StepError, Steps};

/// A PNG file of one pixel.
const PNG: &[u8] = &[
    0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0, 0, 0, 0x0d, b'I', b'H', b'D', b'R', 0, 0, 0,
    1, 0, 0, 0, 1, 8, 0, 0, 0, 0, 0x3a, 0x7e, 0x9b, 0x55, 0, 0, 0, 0x0a, b'I', b'D', b'A', b'T',
    0x78, 0x9c, 0x63, 0x60, 0, 0, 0, 2, 0, 1, 0x48, 0xaf, 0xa4, 0x71, 0, 0, 0, 0, b'I', b'E', b'N',
    b'D', 0xae, 0x42, 0x60, 0x82,
];
const TAP_MS: u64 = 40;
const DRAG_MS: u64 = 200;
const DRAG_STEPS: u32 = 10;
/// The interface has settled once it is the same for this many reads in a
/// row, this far apart.
const READ_EVERY: Duration = Duration::from_millis(50);
const QUIET_READS: u32 = 4;

pub struct FakeDevice {
    world: Arc<World>,
}

struct World {
    script: Script,
    host: OnceLock<Host>,
    state: Mutex<State>,
}

struct State {
    now_ns: u64,
    power: Power,
    display: Screen,
    screen: String,
    screens: BTreeMap<String, Vec<Node>>,
    /// What is on the clipboard, and how many times something was put there.
    copied: String,
    copies: u64,
    /// Effects to come and when, in order.
    due: Vec<(u64, What)>,
    /// What each finger went down on.
    fingers: BTreeMap<u8, Finger>,
    hold: Option<(PathBuf, bool)>,
    panic: bool,
}

struct Finger {
    on: Option<String>,
    at: Point,
    edge: Option<Edge>,
}

/// The edge a finger moved towards, unless it stayed about where it was.
fn towards(from: Point, to: Point) -> Option<Edge> {
    const TAP: f32 = 10.0;
    let (x, y) = (to.x - from.x, to.y - from.y);
    if x.abs().max(y.abs()) < TAP {
        return None;
    }
    Some(match (x.abs() > y.abs(), x > 0.0, y > 0.0) {
        (true, true, _) => Edge::Right,
        (true, false, _) => Edge::Left,
        (false, _, true) => Edge::Bottom,
        (false, _, false) => Edge::Top,
    })
}

impl FakeDevice {
    pub fn new(script: Script) -> Self {
        let mut display = script.screen;
        if script.inner_screen.is_some() && display.fold.is_none() {
            display.fold = Some(Fold::Closed);
        }
        let state = State {
            now_ns: script.start_ns,
            power: Power::On,
            display,
            screen: script.start.clone(),
            screens: script.screens.clone(),
            copied: String::new(),
            copies: 0,
            due: Vec::new(),
            fingers: BTreeMap::new(),
            hold: None,
            panic: false,
        };
        Self {
            world: Arc::new(World {
                script,
                host: OnceLock::new(),
                state: Mutex::new(state),
            }),
        }
    }

    fn nodes(&self) -> Vec<Node> {
        let state = lock(&self.world.state);
        state
            .screens
            .get(&state.screen)
            .cloned()
            .unwrap_or_default()
    }

    fn resolve(&self, target: &Target) -> Result<Point, Stop> {
        let nodes = self.nodes();
        match target {
            Target::Point(at) => Ok(*at),
            Target::Element(wanted) => match nodes.iter().find(|n| n.element.id == wanted.id) {
                None => Err(Stop::NotFound),
                Some(node) if node.element == *wanted => Ok(node.frame.center()),
                Some(node) => Err(Stop::Stale {
                    detail: format!("it is now {:?}", node.element),
                }),
            },
            Target::Match(selector) => {
                let found: Vec<_> = nodes.iter().filter(|n| selector.matches(n)).collect();
                match found.as_slice() {
                    [] => Err(Stop::NotFound),
                    [node] => Ok(node.frame.center()),
                    several => Err(Stop::Ambiguous {
                        matches: several.len() as u32,
                    }),
                }
            }
        }
    }

    /// Where `target` is, which whoever watches is told.
    fn aimed(
        &self,
        target: &Target,
        hold_ms: Option<u32>,
        steps: &Steps,
    ) -> Result<Point, Failure> {
        let at = self.resolve(target)?;
        let nodes = self.nodes();
        let node = nodes.iter().find(|n| match target {
            Target::Point(_) => false,
            Target::Element(wanted) => n.element == *wanted,
            Target::Match(selector) => selector.matches(n),
        });
        let aim = Aim {
            element: node.map(|n| n.element.clone()),
            frame: node.map(|n| n.frame),
            at,
            hold_ms,
        };
        steps.aim(aim)?;
        Ok(at)
    }

    fn perform(&self, action: &Action, steps: &Steps) -> Result<(), Failure> {
        match action {
            Action::Tap { target, hold_ms } => {
                let at = self.aimed(target, *hold_ms, steps)?;
                let hold = hold_ms.map_or(TAP_MS, u64::from);
                self.stroke(steps, (at, at), None, 1, hold)
            }
            Action::Drag {
                from,
                to,
                duration_ms,
                edge,
            } => {
                let (from, to) = (self.aimed(from, None, steps)?, self.resolve(to)?);
                let duration = duration_ms.map_or(DRAG_MS, u64::from);
                self.stroke(steps, (from, to), *edge, DRAG_STEPS, duration)
            }
            Action::Type {
                target,
                text,
                replace,
                secret: _,
            } => {
                if let Some(target) = target {
                    let at = self.aimed(target, None, steps)?;
                    self.stroke(steps, (at, at), None, 1, TAP_MS)?;
                }
                if *replace {
                    self.world.clear();
                }
                Ok(self.type_text(&text.0, steps)?)
            }
            Action::Key { usage, mods } => {
                let mut keys = modifier_keys(*mods);
                keys.push(*usage);
                let press = |usage, phase| InputEvent::Key { usage, phase };
                for &usage in &keys {
                    steps.input(press(usage, Press::Down))?;
                }
                for &usage in keys.iter().rev() {
                    steps.input(press(usage, Press::Up))?;
                }
                Ok(())
            }
            Action::Button { button } => {
                for phase in [Press::Down, Press::Up] {
                    steps.input(InputEvent::Button {
                        button: *button,
                        phase,
                    })?;
                }
                Ok(())
            }
            Action::Rotate { to } => Ok(steps.input(InputEvent::Rotate { to: *to })?),
            Action::Fold { to } => {
                if self.world.script.inner_screen.is_none() {
                    return Err(Failure::Target(Stop::Unavailable {
                        why: "this device doesn't fold".to_owned(),
                    }));
                }
                if lock(&self.world.state).display.fold == Some(*to) {
                    return Ok(());
                }
                Ok(steps.input(InputEvent::Fold { to: *to })?)
            }
            Action::Wait { .. } => Ok(()),
        }
    }

    fn stroke(
        &self,
        steps: &Steps,
        (from, to): (Point, Point),
        edge: Option<Edge>,
        count: u32,
        ms: u64,
    ) -> Result<(), Failure> {
        let touch = |phase, at| InputEvent::Touch {
            finger: 0,
            phase,
            at,
            edge: edge.filter(|_| phase == TouchPhase::Down),
        };
        steps.input(touch(TouchPhase::Down, from))?;
        for i in 1..=count {
            steps.wait(Duration::from_millis(ms) / count)?;
            if from != to {
                let part = i as f32 / count as f32;
                let at = Point::new(
                    from.x + (to.x - from.x) * part,
                    from.y + (to.y - from.y) * part,
                );
                steps.input(touch(TouchPhase::Move, at))?;
            }
        }
        Ok(steps.input(touch(TouchPhase::Up, to))?)
    }

    /// Waits until the interface is quiet, no spinner is new since `before`
    /// and the expectation is met.
    fn settle(
        &self,
        before: &[Node],
        expect: Option<&Expectation>,
        steps: &Steps,
    ) -> Result<(Stop, Option<bool>), StepError> {
        let deadline = steps.now_ns() + steps.limit().as_nanos() as u64;
        let is_busy = |n: &&Node| n.traits.has(Traits::BUSY);
        let mut last = self.nodes();
        let mut quiet = 0;
        loop {
            let met = expect.map(|e| is_met(e, &last));
            let busy = last
                .iter()
                .filter(is_busy)
                .any(|n| !before.iter().any(|b| b.element == n.element));
            if quiet >= QUIET_READS && !busy && met != Some(false) {
                return Ok((Stop::Settled, met));
            }
            if steps.now_ns() >= deadline {
                let stop = if busy {
                    Stop::StillBusy
                } else if quiet >= QUIET_READS {
                    Stop::Settled
                } else {
                    Stop::LimitReached
                };
                return Ok((stop, met));
            }
            steps.wait(READ_EVERY)?;
            let now = self.nodes();
            quiet = if now == last { quiet + 1 } else { 0 };
            last = now;
        }
    }
}

/// Why an action didn't get to settling.
enum Failure {
    Target(Stop),
    Step(StepError),
}

impl From<Stop> for Failure {
    fn from(stop: Stop) -> Self {
        Failure::Target(stop)
    }
}

impl From<StepError> for Failure {
    fn from(e: StepError) -> Self {
        Failure::Step(e)
    }
}

fn is_met(expect: &Expectation, nodes: &[Node]) -> bool {
    match expect {
        Expectation::Appears(s) => nodes.iter().any(|n| s.matches(n)),
        Expectation::Disappears(s) => !nodes.iter().any(|n| s.matches(n)),
        Expectation::Value { of, is } => nodes
            .iter()
            .any(|n| of.matches(n) && n.value.as_deref() == Some(&is.0)),
    }
}

fn diff(before: &[Node], after: &[Node]) -> TreeDiff {
    let same = |a: &Node, b: &Node| a.element.id == b.element.id;
    let missing = |from: &[Node], other: &[Node]| -> Vec<Node> {
        from.iter()
            .filter(|n| !other.iter().any(|o| same(n, o)))
            .cloned()
            .collect()
    };
    TreeDiff {
        moved: Vec::new(),
        added: missing(after, before),
        removed: missing(before, after),
        changed: before
            .iter()
            .filter_map(|b| {
                let after = after.iter().find(|a| same(a, b))?;
                (after != b).then(|| Change {
                    before: b.clone(),
                    after: after.clone(),
                })
            })
            .collect(),
        truncated: false,
    }
}

/// The HID usages of the left modifier keys.
fn modifier_keys(mods: Mods) -> Vec<u16> {
    [
        (Mods::CTRL, 0xe0),
        (Mods::SHIFT, 0xe1),
        (Mods::ALT, 0xe2),
        (Mods::COMMAND, 0xe3),
    ]
    .into_iter()
    .filter(|(bit, _)| mods.0 & bit != 0)
    .map(|(_, usage)| usage)
    .collect()
}

impl Backend for FakeDevice {
    fn clock(&self) -> Arc<dyn Clock> {
        self.world.clone()
    }

    fn start(&self, host: Host) -> Result<(), BackendError> {
        host.device(self.world.device(Power::On));
        host.frames(self.world.script.frames.clone());
        let _ = self.world.host.set(host);
        Ok(())
    }

    fn input(&self, event: &InputEvent) -> Result<(), BackendError> {
        self.world.running()?;
        match event {
            InputEvent::Touch {
                finger,
                phase,
                at,
                edge,
            } => self.world.touch(*finger, *phase, *at, *edge),
            InputEvent::Key {
                usage,
                phase: Press::Down,
            } => self.world.follow(&[When::Key(*usage)]),
            InputEvent::Button {
                button,
                phase: Press::Down,
            } => self.world.follow(&[When::Button(*button)]),
            InputEvent::Fold { to } => self.world.fold(*to)?,
            _ => {}
        }
        Ok(())
    }

    fn text_focus(&self, _typing: bool) -> TextFocus {
        let nodes = self.nodes();
        match nodes.iter().find(|n| n.traits.has(Traits::FOCUSED)) {
            Some(node) if node.is_secure() => TextFocus::Secure {
                keyboard: nodes
                    .iter()
                    .find(|n| n.element.class == "Keyboard")
                    .map_or(Keyboard::Hidden, |k| Keyboard::At(k.frame)),
            },
            _ => TextFocus::Plain,
        }
    }

    fn type_text(&self, text: &str, steps: &Steps) -> Result<(), StepError> {
        steps.text(text, self.text_focus(true), || {
            self.world.running()?;
            self.world.enter(text)
        })
    }

    fn act(
        &self,
        action: &Action,
        expect: Option<&Expectation>,
        steps: &Steps,
    ) -> Result<Outcome, StepError> {
        self.world.running()?;
        let before = self.nodes();
        match self.perform(action, steps) {
            Ok(()) => {}
            Err(Failure::Target(stop)) => return Ok(stop.into()),
            Err(Failure::Step(e)) => return Err(e),
        }
        let (stop, met) = self.settle(&before, expect, steps)?;
        let diff = diff(&before, &self.nodes());
        Ok(Outcome {
            met,
            unanswered: !matches!(
                action,
                Action::Wait { .. } | Action::Type { .. } | Action::Fold { .. }
            ) && diff.is_empty(),
            typed: match action {
                Action::Type { .. } => Some(match self.text_focus(true) {
                    TextFocus::Secure { .. } => Typed::LengthOnly,
                    _ => Typed::Exact,
                }),
                _ => None,
            },
            diff,
            ..stop.into()
        })
    }

    fn tree(&self, _offscreen: bool) -> Result<UiTree, BackendError> {
        self.world.running()?;
        if self
            .world
            .script
            .bare_while
            .as_ref()
            .is_some_and(|f| f.exists())
        {
            return Ok(UiTree::default());
        }
        let screen = lock(&self.world.state).screen.clone();
        let app = self.world.script.apps.get(&screen);
        let tree = UiTree {
            app: Some(app.map_or("fake.app", String::as_str).to_owned()),
            nodes: self.nodes(),
            closing: self.world.script.closing.contains(&screen),
            ..UiTree::default()
        };
        if tree.closing {
            // Whoever looks again must find it later.
            let mut state = lock(&self.world.state);
            let later = state.now_ns + 100_000_000;
            self.world.advance(&mut state, later);
        }
        Ok(tree)
    }

    fn screenshot(&self) -> Result<Vec<u8>, BackendError> {
        self.world.running()?;
        Ok(PNG.to_vec())
    }

    fn copies(&self) -> Option<u64> {
        Some(lock(&self.world.state).copies)
    }

    fn copies_openly(&self) -> bool {
        self.text_focus(true) == TextFocus::Plain
    }

    fn copied(&self) -> Result<String, BackendError> {
        Ok(lock(&self.world.state).copied.clone())
    }

    fn set_paused(&self, _paused: bool) {}

    fn stop(&self) {}
}

impl World {
    fn device(&self, power: Power) -> DeviceEntry {
        let display = lock(&self.state).display;
        self.device_with(power, display)
    }

    fn device_with(&self, power: Power, display: Screen) -> DeviceEntry {
        let yes = || Availability::Available;
        let no = || Availability::Unavailable {
            why: "a scripted device has none".to_owned(),
        };
        DeviceEntry {
            power,
            model: self.script.model.clone(),
            system: self.script.system.clone(),
            screen: Some(display),
            capabilities: Capabilities {
                frames: if self.script.frames.is_some() {
                    yes()
                } else {
                    no()
                },
                touch: yes(),
                keys: yes(),
                buttons: yes(),
                text: yes(),
                rotation: yes(),
                fold: if self.script.inner_screen.is_some() {
                    yes()
                } else {
                    Availability::Unavailable {
                        why: "this device doesn't fold".to_owned(),
                    }
                },
                tree: yes(),
                screenshots: yes(),
                video: no(),
                logs: yes(),
                crashes: yes(),
            },
        }
    }

    fn fold(&self, to: Fold) -> Result<(), BackendError> {
        let Some(mut inner) = self.script.inner_screen else {
            return Err(BackendError::Unavailable(
                "this device doesn't fold".to_owned(),
            ));
        };
        inner.fold = Some(Fold::Open);
        let mut outer = self.script.screen;
        outer.fold = Some(Fold::Closed);
        let target = match to {
            Fold::Closed => outer,
            Fold::Open => inner,
        };
        let entry = {
            let mut state = lock(&self.state);
            if state.display.fold == Some(to) {
                return Ok(());
            }
            state.display = target;
            self.device_with(state.power, target)
        };
        if let Some(host) = self.host.get() {
            host.device(entry);
        }
        self.follow(&[When::Fold(to)]);
        Ok(())
    }

    fn running(&self) -> Result<(), BackendError> {
        match lock(&self.state).power {
            Power::On => Ok(()),
            _ => Err(BackendError::NoDevice),
        }
    }

    fn touch(&self, finger: u8, phase: TouchPhase, at: Point, edge: Option<Edge>) {
        let mut state = lock(&self.state);
        let on = state
            .screens
            .get(&state.screen)
            .and_then(|nodes| {
                let hit = |n: &&Node| n.element.identifier.is_some() && n.frame.contains(at);
                nodes.iter().rev().find(hit)
            })
            .and_then(|n| n.element.identifier.clone());
        let whens = match phase {
            TouchPhase::Down => {
                let finger_down = Finger {
                    on: on.clone(),
                    at,
                    edge,
                };
                state.fingers.insert(finger, finger_down);
                on.map(When::Down).into_iter().collect()
            }
            TouchPhase::Move => Vec::new(),
            TouchPhase::Up => match state.fingers.remove(&finger) {
                None => Vec::new(),
                Some(down) => match (down.edge, towards(down.at, at)) {
                    (Some(_), _) => Vec::new(),
                    (None, Some(to)) => {
                        let nodes = state.nodes_mut().iter();
                        let under = nodes.filter(|n| n.frame.contains(down.at));
                        under
                            .filter_map(|n| n.element.identifier.clone())
                            .map(|on| When::Drag { on, to })
                            .collect()
                    }
                    (None, None) => on
                        .filter(|on| down.on.as_ref() == Some(on))
                        .map(|on| {
                            state.focus(&on);
                            When::Tap(on)
                        })
                        .into_iter()
                        .collect(),
                },
            },
            TouchPhase::Cancel => {
                state.fingers.remove(&finger);
                Vec::new()
            }
        };
        drop(state);
        self.follow(&whens);
    }

    /// Has the rules for `whens` take effect.
    fn follow(&self, whens: &[When]) {
        let mut state = lock(&self.state);
        let now = state.now_ns;
        for rule in self.script.rules.iter().filter(|r| whens.contains(&r.when)) {
            for effect in &rule.then {
                let at = now + effect.after_ms * 1_000_000;
                state.due.push((at, effect.what.clone()));
            }
        }
        // Stable, so that effects of one moment keep the script's order.
        state.due.sort_by_key(|(at, _)| *at);
        self.advance(&mut state, now);
    }

    /// Lets the time become `now`, and what is due until then happen.
    fn advance(&self, state: &mut State, now: u64) {
        while state.due.first().is_some_and(|(at, _)| *at <= now) {
            let (at, what) = state.due.remove(0);
            state.now_ns = state.now_ns.max(at);
            let host = self.host.get().expect("started before it was touched");
            match what {
                What::Show(screen) => state.screen = screen,
                What::SetValue { of, to } => {
                    for node in state.nodes_mut() {
                        if node.element.identifier.as_ref() == Some(&of) {
                            node.value = Some(to.clone());
                        }
                    }
                }
                What::Copy(text) => {
                    state.copies += 1;
                    state.copied = text;
                }
                What::Log(line) => host.log(line),
                What::Crash(crash) => host.crash(crash),
                What::Power(power) => {
                    state.power = power;
                    host.device(self.device_with(power, state.display));
                }
                What::Gone => host.gone(),
                What::Hold(path) => state.hold = Some((path, false)),
                What::Hang(path) => state.hold = Some((path, true)),
                What::Panic => state.panic = true,
            }
        }
        state.now_ns = state.now_ns.max(now);
    }

    /// Empties the field that has the focus.
    fn clear(&self) {
        let mut state = lock(&self.state);
        let focused = |n: &&mut Node| n.traits.has(Traits::FOCUSED);
        if let Some(field) = state.nodes_mut().iter_mut().find(focused) {
            field.value = None;
        }
    }

    fn enter(&self, text: &str) -> Result<(), BackendError> {
        let mut state = lock(&self.state);
        let field = state
            .nodes_mut()
            .iter_mut()
            .find(|n| n.traits.has(Traits::FOCUSED))
            .ok_or_else(|| BackendError::Failed("no field has the focus".to_owned()))?;
        // A secure field shows a dot for each character.
        let shown = if field.is_secure() {
            "•".repeat(text.chars().count())
        } else {
            text.to_owned()
        };
        field.value.get_or_insert_default().push_str(&shown);
        Ok(())
    }
}

impl State {
    fn nodes_mut(&mut self) -> &mut [Node] {
        self.screens
            .get_mut(&self.screen)
            .map_or(&mut [], Vec::as_mut_slice)
    }

    /// A tapped text field gets the focus.
    fn focus(&mut self, identifier: &str) {
        let nodes = self.nodes_mut();
        let is_tapped = |n: &Node| n.element.identifier.as_deref() == Some(identifier);
        if nodes
            .iter()
            .any(|n| is_tapped(n) && n.traits.has(Traits::TEXT_FIELD))
        {
            for node in nodes {
                node.traits.0 &= !Traits::FOCUSED;
                if is_tapped(node) {
                    node.traits.0 |= Traits::FOCUSED;
                }
            }
        }
    }
}

impl Clock for World {
    fn now_ns(&self) -> u64 {
        lock(&self.state).now_ns
    }

    fn wall_ms(&self) -> u64 {
        let passed = self.now_ns() - self.script.start_ns;
        self.script.wall_ms + passed / 1_000_000
    }

    fn wait(&self, duration: Duration, halt: &Halt) {
        if halt.is_set() {
            return;
        }
        let hold = {
            let mut state = lock(&self.state);
            let until = state.now_ns + duration.as_nanos() as u64;
            self.advance(&mut state, until);
            if std::mem::take(&mut state.panic) {
                drop(state);
                panic!("the script says so");
            }
            state.hold.take()
        };
        if let Some((path, deaf)) = hold {
            // The file belongs to another process, the test, so there is
            // nothing to wait on but its being there.
            while fs::exists(&path).unwrap_or(false) && (deaf || !halt.is_set()) {
                thread::sleep(Duration::from_millis(5));
            }
        }
    }
}
