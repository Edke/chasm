//! One simulator, joined from the crates that capture and control it.

use std::io::{self, Read};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use chasm_device_capture::{Capture, StillError};
use chasm_device_input::act;
use chasm_device_input::geometry;
use chasm_device_input::input::Contacts;
use chasm_device_input::keys::Key;
use chasm_device_input::settle::SettlePolicy;
use chasm_device_input::simulator::{Options, Simulator, SimulatorError, TouchStream};
use chasm_device_input::tree::{self, Scope};
use chasm_device_protocol::journal::GapCause;
use chasm_device_protocol::{
    Action, Expectation, InputEvent, MAX_COPIED, Press, TouchPhase, UiTree,
};

use super::acting::Acting;
use super::guard::{FOCUS_ANSWERS, FOCUS_ANSWERS_COPY, Guard};
use super::tethered::Tether;
use super::{convert, logs, output, supervise, tethered, watch};
use crate::backend::{Backend, BackendError, Host, Outcome, TextFocus};
use crate::clock::{Clock, Halt, lock};
use crate::steps::{StepError, Steps};

/// How long a picture may take, as of a device that is starting.
const STILL: Duration = Duration::from_secs(5);
/// How long the user's ⌘C may wait for the count of copies before it.
const COPIES_ANSWER: Duration = Duration::from_millis(500);

/// The capture's clock, which dates the videos.
struct SystemClock;

impl Clock for SystemClock {
    fn now_ns(&self) -> u64 {
        now()
    }

    fn wall_ms(&self) -> u64 {
        chasm_core::clock::system_ms().max(0) as u64
    }

    fn wait(&self, duration: Duration, halt: &Halt) {
        halt.wait(duration);
    }
}

/// The backend for a simulator.
pub struct SimulatorDevice(Arc<Inner>);

pub(super) struct Inner {
    pub sim: Simulator,
    /// The set the device is in, if not the user's own.
    pub set: Option<PathBuf>,
    pub guard: Mutex<Guard>,
    fingers: Mutex<Fingers>,
    focus: FocusRequests,
    pub capture: OnceLock<Capture>,
    pub host: OnceLock<Host>,
    /// Keeps the process that reads the log.
    pub log_reader: Mutex<Option<Tether>>,
    pub status: Mutex<supervise::Status>,
    pub connecting: AtomicBool,
    /// Why the recording is about to be ended, for the journal.
    pub gap: Mutex<Option<GapCause>>,
    pub paused: AtomicBool,
    /// A pause began that the recording hasn't been ended for yet.
    pub pause_began: AtomicBool,
    /// The recording ended by itself.
    pub recording_failed: AtomicBool,
    /// When to stop everything.
    pub halt: Halt,
}

/// Asks for a look at the focus by a thread of its own, so that waiting for
/// the answer has a limit.
#[derive(Default)]
struct FocusRequests {
    asked: Mutex<bool>,
    changed: Condvar,
    /// When the last look that was answered began.
    answered: AtomicU64,
}

/// The fingers that are down.
struct Fingers {
    stream: TouchStream,
    down: Vec<(u8, geometry::Point)>,
}

impl From<SimulatorError> for BackendError {
    fn from(e: SimulatorError) -> Self {
        match e {
            SimulatorError::NotBooted { .. } => BackendError::NoDevice,
            SimulatorError::Unavailable(what) => BackendError::Unavailable(what),
            other => BackendError::Failed(other.to_string()),
        }
    }
}

impl SimulatorDevice {
    /// `fresh`: it was off until just now, and no other shim served it since.
    pub fn open(udid: &str, set: Option<PathBuf>, fresh: bool) -> Result<Self, BackendError> {
        let options = Options {
            device_set: set.clone(),
            helper_dir: None,
        };
        let sim = Simulator::open(udid, options)?;
        Ok(Self(Arc::new(Inner {
            fingers: Mutex::new(Fingers {
                stream: sim.touches(),
                down: Vec::new(),
            }),
            sim,
            set,
            guard: Mutex::new(Guard::new(fresh)),
            focus: FocusRequests::default(),
            capture: OnceLock::new(),
            host: OnceLock::new(),
            log_reader: Mutex::default(),
            status: Mutex::default(),
            connecting: AtomicBool::new(false),
            gap: Mutex::default(),
            paused: AtomicBool::new(false),
            pause_began: AtomicBool::new(false),
            recording_failed: AtomicBool::new(false),
            halt: Halt::default(),
        })))
    }
}

impl Backend for SimulatorDevice {
    fn clock(&self) -> Arc<dyn Clock> {
        Arc::new(SystemClock)
    }

    fn start(&self, host: Host) -> Result<(), BackendError> {
        lock(&self.0.guard).know(host.secrets().clone());
        let _ = self.0.host.set(host);
        supervise::start(&self.0)?;
        for run in [answer_focus, watch::run, logs::run, output::run] {
            let device = self.0.clone();
            thread::spawn(move || run(&device));
        }
        Ok(())
    }

    fn input(&self, event: &InputEvent) -> Result<(), BackendError> {
        self.0.input(event)
    }

    fn text_focus(&self, typing: bool) -> TextFocus {
        match typing {
            true => self.0.typing(FOCUS_ANSWERS),
            false => lock(&self.0.guard).touching(now()),
        }
    }

    fn type_text(&self, text: &str, steps: &Steps) -> Result<(), StepError> {
        let mut acting = Acting::new(&self.0, steps, None);
        act::enter(&mut acting, text)
            .or_else(|e| convert::failure(e).and_then(entered))
            .and_then(|()| acting.ended())
    }

    fn act(
        &self,
        action: &Action,
        expect: Option<&Expectation>,
        steps: &Steps,
    ) -> Result<Outcome, StepError> {
        let folded = matches!(action, Action::Fold { .. });
        let (text, secret) = match action {
            Action::Type { text, secret, .. } => (Some(text.0.as_str()), *secret),
            _ => (None, false),
        };
        let action = match convert::action(action) {
            Ok(action) => action,
            Err(stop) => return Ok(stop.into()),
        };
        let policy = SettlePolicy {
            limit: steps.limit(),
            busy_limit: steps.limit(),
            ..SettlePolicy::default()
        };
        let mut acting = Acting::new(&self.0, steps, text);
        acting.secret = secret;
        let met = expect.map(|expect| move |tree: &tree::UiTree| convert::is_met(expect, tree));
        let until = met.as_ref().map(|met| met as act::Until);
        let done = act::act(&mut acting, &action, until, policy);
        if folded {
            supervise::refresh(&self.0);
            supervise::publish(&self.0);
        }
        acting.ended()?;
        match done {
            Ok(mut done) => {
                // What was no secret when it was read may be known as one now.
                let guard = lock(&self.0.guard);
                let diff = &mut done.diff;
                let changed = diff.changed.iter_mut();
                changed
                    .flat_map(|c| [&mut c.before, &mut c.after])
                    .chain(diff.added.iter_mut().chain(&mut diff.removed))
                    .for_each(|node| guard.conceal(node));
                drop(guard);
                convert::outcome(&done).ok_or(StepError::Stopped)
            }
            Err(e) => convert::failure(e),
        }
    }

    fn tree(&self, offscreen: bool) -> Result<UiTree, BackendError> {
        let scope = match offscreen {
            true => Scope::Everything,
            false => Scope::OnScreen,
        };
        let tree = self.0.read_tree()?;
        Ok(self.0.report(&tree.scoped(scope)))
    }

    fn screenshot(&self) -> Result<Vec<u8>, BackendError> {
        let capture =
            self.0.capture.get().ok_or_else(|| {
                BackendError::Unavailable("the screen can't be captured".to_owned())
            })?;
        match capture.still(STILL) {
            Ok(still) => Ok(still.png),
            Err(StillError::NoPicture(chasm_device_capture::ScreenState::Off)) => {
                Err(BackendError::NoDevice)
            }
            Err(e) => Err(BackendError::Failed(e.to_string())),
        }
    }

    fn copies(&self) -> Option<u64> {
        let (tell, told) = mpsc::channel();
        let device = self.0.clone();
        thread::spawn(move || tell.send(device.sim.copies()));
        told.recv_timeout(COPIES_ANSWER).ok()?.ok()
    }

    fn copies_openly(&self) -> bool {
        self.0.typing(FOCUS_ANSWERS_COPY);
        lock(&self.0.guard).copies_openly(now())
    }

    fn copied(&self) -> Result<String, BackendError> {
        self.0
            .copied()
            .map_err(|e| BackendError::Failed(format!("the device's clipboard can't be read: {e}")))
    }

    fn set_paused(&self, paused: bool) {
        self.0.paused.store(paused, Ordering::Release);
        if paused {
            self.0.pause_began.store(true, Ordering::Release);
        }
    }

    fn stop(&self) {
        self.0.halt.set();
        lock(&self.0.log_reader).take();
        if let Some(capture) = self.0.capture.get() {
            drop(capture.stop_recording());
        }
        // Nothing is left to let go of if it fails.
        let _ = self.0.sim.release();
        // For what the recording's end was.
        supervise::drain(&self.0);
    }
}

/// Text that couldn't be entered, for a caller that wants no outcome.
fn entered(outcome: Outcome) -> Result<(), StepError> {
    use chasm_device_protocol::Stop;
    let why = match outcome.stop {
        Stop::Failed { error } => error,
        other => format!("{other:?}"),
    };
    Err(BackendError::Failed(why).into())
}

pub(super) fn now() -> u64 {
    chasm_device_capture::now_ns()
}

impl Inner {
    fn input(self: &Arc<Self>, event: &InputEvent) -> Result<(), BackendError> {
        let delivered = self.deliver(event);
        if delivered == Err(SimulatorError::NotConnected) {
            supervise::connect(self);
        }
        let now = now();
        let mut guard = lock(&self.guard);
        let focus = match event {
            InputEvent::Key { .. } | InputEvent::Text { .. } => guard.typing(now),
            _ => guard.touching(now),
        };
        guard.input(event, &focus, now);
        drop(guard);
        if let Some(capture) = self.capture.get() {
            capture.nudge();
        }
        Ok(delivered?)
    }

    fn deliver(&self, event: &InputEvent) -> Result<(), SimulatorError> {
        match event {
            InputEvent::Touch {
                finger,
                phase,
                at,
                edge,
            } => {
                let at = convert::point(*at);
                lock(&self.fingers).touch(*finger, *phase, at, edge.map(convert::edge))
            }
            InputEvent::Key { usage, phase } => self.sim.key(Key(*usage), *phase == Press::Down),
            InputEvent::Button { button, phase } => {
                let button = convert::button(*button)
                    .map_err(|e| SimulatorError::Unavailable(e.to_string()))?;
                self.sim.button(button, *phase == Press::Down)
            }
            InputEvent::Rotate { to } => self.sim.rotate(convert::held(*to)),
            InputEvent::Fold { to } => self.sim.fold(convert::fold(*to)),
            // Entered through `Steps::text`.
            InputEvent::Text { .. } => Ok(()),
        }
    }

    /// Where text goes, asking the device for up to `limit` if it isn't known.
    pub fn typing(&self, limit: Duration) -> TextFocus {
        let begun = Instant::now();
        loop {
            let asked = now();
            let left = limit.saturating_sub(begun.elapsed());
            if left.is_zero() || !lock(&self.guard).is_stale(asked) {
                break;
            }
            *lock(&self.focus.asked) = true;
            self.focus.changed.notify_all();
            let answered = || self.focus.answered.load(Ordering::Acquire) >= asked;
            // An answer that took long, or from while the focus moved, is
            // stale itself, and the device is asked again.
            drop(
                self.focus
                    .changed
                    .wait_timeout_while(lock(&self.focus.asked), left, |_| !answered()),
            );
        }
        lock(&self.guard).typing(now())
    }

    /// Reads the clipboard as `simctl` does, which asks nobody on the device.
    fn copied(&self) -> io::Result<String> {
        let set = self.set.as_ref().map(|set| set.to_string_lossy());
        let mut command = vec!["/usr/bin/xcrun", "simctl"];
        if let Some(set) = &set {
            command.extend(["--set", set]);
        }
        command.extend(["pbpaste", self.sim.udid()]);
        let (tether, _process, output) = tethered::spawn(&command)?;
        let mut text = Vec::new();
        output.take(MAX_COPIED as u64 + 4).read_to_end(&mut text)?;
        drop(tether);
        Ok(String::from_utf8_lossy(&text).into_owned())
    }

    pub fn read_tree(&self) -> Result<tree::UiTree, SimulatorError> {
        let at = now();
        let tree = self.sim.tree(Scope::Everything)?;
        lock(&self.guard).note_tree(&tree, at);
        Ok(tree)
    }

    /// A tree as the protocol has it, without the secrets that it tells.
    pub fn report(&self, tree: &tree::UiTree) -> UiTree {
        let mut tree = tree.clone();
        let guard = lock(&self.guard);
        tree.nodes.iter_mut().for_each(|node| guard.conceal(node));
        drop(guard);
        convert::ui_tree(&tree, self.sim.app(tree.process))
    }

    /// Forgets the fingers of a device that went off.
    pub fn forget_fingers(&self) {
        lock(&self.fingers).down.clear();
    }
}

/// Looks at the focus when asked.
fn answer_focus(device: &Arc<Inner>) {
    let requests = &device.focus;
    while !device.halt.is_set() {
        let waited = requests.changed.wait_timeout_while(
            lock(&requests.asked),
            Duration::from_secs(1),
            |asked| !*asked,
        );
        let mut asked = waited.unwrap_or_else(|e| e.into_inner()).0;
        if !std::mem::take(&mut *asked) {
            continue;
        }
        drop(asked);
        let at = now();
        if let Ok(focus) = device.sim.focus() {
            lock(&device.guard).note_focus(focus, at);
        }
        // Under the lock, so that it can't come between a waiter's look at
        // it and its wait.
        let asked = lock(&requests.asked);
        requests.answered.store(at, Ordering::Release);
        drop(asked);
        requests.changed.notify_all();
    }
}

impl Fingers {
    /// The device takes one gesture of one or two fingers.
    fn touch(
        &mut self,
        finger: u8,
        phase: TouchPhase,
        at: geometry::Point,
        edge: Option<geometry::Edge>,
    ) -> Result<(), SimulatorError> {
        let known = self.down.iter().position(|(f, _)| *f == finger);
        match (phase, known) {
            (TouchPhase::Down, _) => {
                if self.down.len() == 2 {
                    return Err(SimulatorError::Refused("a third finger".to_owned()));
                }
                self.down.push((finger, at));
                let done = match self.contacts() {
                    Some(contacts @ Contacts::Two(..)) => self.stream.move_to(contacts),
                    Some(contacts) => self.stream.down(contacts, edge),
                    None => Ok(()),
                };
                if done.is_err() {
                    self.down.retain(|(f, _)| *f != finger);
                }
                done
            }
            (TouchPhase::Move, Some(i)) => {
                self.down[i].1 = at;
                self.go_on()
            }
            (TouchPhase::Up | TouchPhase::Cancel, Some(i)) if self.down.len() > 1 => {
                self.down.remove(i);
                self.go_on()
            }
            (TouchPhase::Up | TouchPhase::Cancel, Some(_)) => {
                self.down[0].1 = at;
                let moved = self.go_on();
                self.down.clear();
                moved.and(self.stream.up())
            }
            // Its gesture was lost before.
            (_, None) => Err(SimulatorError::TouchLost),
        }
    }

    fn go_on(&mut self) -> Result<(), SimulatorError> {
        match self.contacts() {
            Some(contacts) => self.stream.move_to(contacts),
            None => Ok(()),
        }
    }

    fn contacts(&self) -> Option<Contacts> {
        match self.down[..] {
            [] => None,
            [(_, a)] => Some(Contacts::One(a)),
            [(_, a), (_, b), ..] => Some(Contacts::Two(a, b)),
        }
    }
}
