//! The device's one gate: who is in control, what reaches the device, and
//! the action in progress.
//!
//! Every input passes through [`Shim`] with the gate locked, from the check
//! of control until the device has it and the journal says so. A takeover
//! needs the same lock. So a step of an agent is either wholly before the
//! user's first input or never happens, and the journal has the order the
//! device saw.
//!
//! Locks are taken in the order gate, journal, presence, clients. The
//! backend is called with none but the gate, and the gate only for
//! [`Backend::input`], [`Backend::set_paused`], [`Backend::text_focus`] and
//! the short calls of [`Steps::text`]. Before a key or text,
//! [`Backend::text_focus`] may ask the device where it goes and wait for the
//! answer.

use std::collections::VecDeque;
use std::panic::{self, AssertUnwindSafe};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use chasm_device_protocol::journal::{
    ActionNote, ControlCause, EndReason, Entry, LogLevel, MediaEntry,
};
use chasm_device_protocol::{
    Act, Action, ActionResult, Actor, Aim, Delivered, Doing, Event, InputEvent, MAX_COPIED, Power,
    Refusal, RequestId, Step, StepPart, Stop, UiTree, clip,
};
use chasm_run::fence::{Fence, StaleEpoch};

use crate::backend::{Backend, BackendError, TextFocus};
use crate::clients::Clients;
use crate::clock::{Clock, Halt, lock};
use crate::held::{Held, Hold, check_held, find, is_lift, lift_of};
use crate::journal::{Journal, Privacy, Recovered};
use crate::media::MediaStore;
use crate::reports::{Report, Reports};
use crate::secrets::{Certainty, Secrets};
use crate::steps::{StepError, Steps};

/// Crashes and errors kept for the result of an action.
const MAX_ERRORS: usize = 32;
/// By when an app has put on the clipboard what the user copies in it. What
/// comes later is taken for the app's own.
const COPIED_BY: Duration = Duration::from_millis(1500);
const COPIED_LOOK: Duration = Duration::from_millis(30);

pub(crate) struct Shim {
    pub backend: Arc<dyn Backend>,
    pub clock: Arc<dyn Clock>,
    pub journal: Journal,
    pub secrets: Secrets,
    pub clients: Clients,
    pub media: MediaStore,
    pub reports: Arc<Reports>,
    gate: Mutex<Gate>,
    /// What went wrong on the device since the running action began.
    errors: Mutex<Option<Vec<String>>>,
    presence: Mutex<Presence>,
    present: Condvar,
}

/// Whether the user, if they have control, can be using the device.
#[derive(Default)]
struct Presence {
    in_control: bool,
    watched: bool,
    /// Counts the changes, so that a short return isn't missed.
    changes: u64,
}

impl Presence {
    fn is_absent(&self) -> bool {
        self.in_control && !self.watched
    }
}

struct Gate {
    fence: Fence,
    control: Option<Actor>,
    running: Option<Running>,
    /// An action's thread is still in the backend. It may outlast the
    /// action, whose end doesn't wait for it.
    occupied: bool,
    /// In the order it was put down.
    held: Vec<(Held, Hold)>,
    /// The latest results, oldest first.
    results: VecDeque<(u128, ActionResult)>,
    /// chasmd lets nobody use the device.
    locked: bool,
    ended: bool,
}

impl Gate {
    fn check_unlocked(&self) -> Result<(), Refused> {
        match self.locked {
            true => Err(Refused::new(Refusal::Busy, "the device is still starting")),
            false => Ok(()),
        }
    }
}

struct Running {
    id: u128,
    actor: Actor,
    halt: Arc<Halt>,
    sent: bool,
    /// Whatever it enters is a secret.
    secret: bool,
    /// Connections to tell the result.
    waiting: Vec<u64>,
}

/// Where input comes from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Source {
    Client(u64),
    Action(u128),
}

/// A copy the user is about to make.
pub(crate) struct Copying {
    /// How many were made before it.
    before: u64,
    /// It is known to be no secret.
    openly: bool,
    until: Instant,
}

/// Why a request was declined.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Refused {
    pub reason: Refusal,
    pub detail: String,
}

impl Refused {
    pub fn new(reason: Refusal, detail: impl Into<String>) -> Self {
        Self {
            reason,
            detail: detail.into(),
        }
    }

    pub fn event(self, request: Option<RequestId>) -> Event {
        let mut detail = self.detail;
        clip(&mut detail);
        Event::Refused {
            reason: self.reason,
            request,
            detail,
        }
    }
}

impl From<BackendError> for Refused {
    fn from(e: BackendError) -> Self {
        Refused::new(Refusal::Unavailable, e.to_string())
    }
}

impl From<StepError> for Refused {
    fn from(e: StepError) -> Self {
        match e {
            StepError::Stopped => Refused::new(Refusal::NotInControl, "control was lost"),
            StepError::Device(e) => e.into(),
        }
    }
}

impl Shim {
    pub fn new(
        backend: Arc<dyn Backend>,
        journal: Journal,
        recovered: Recovered,
        media: MediaStore,
        locked: bool,
    ) -> Self {
        let presence = Presence {
            in_control: recovered.at.control == Some(Actor::User),
            ..Presence::default()
        };
        Self {
            presence: Mutex::new(presence),
            present: Condvar::new(),
            clock: backend.clock(),
            backend,
            secrets: journal.secrets(),
            clients: Clients::new(&recovered.at, locked),
            journal,
            media,
            reports: Arc::default(),
            gate: Mutex::new(Gate {
                fence: Fence::default(),
                control: recovered.at.control,
                running: None,
                occupied: false,
                held: Vec::new(),
                results: recovered.actions,
                locked,
                ended: false,
            }),
            errors: Mutex::new(None),
        }
    }

    /// Appends to the journal and lets the clients know.
    fn record(&self, entry: Entry) -> Result<u64, String> {
        self.recorded(self.journal.append(entry))
    }

    fn recorded<T>(&self, written: Result<T, String>) -> Result<T, String> {
        self.clients.journal_grew();
        written
    }

    /// Records what already happened. A failure is in the journal once it
    /// can be written again.
    fn note(&self, entry: Entry) {
        let _ = self.record(entry);
    }

    /// Makes up for what the journal couldn't take of the state.
    pub fn catch_up(&self) {
        if let Some(written) = self.journal.catch_up() {
            let _ = self.recorded(written);
        }
    }

    // Connections.

    /// Admits a connection. A daemon's fences the one before it: from here
    /// on nothing that one sent is acted on.
    pub fn admit(&self, daemon: bool, epoch: u64) -> Result<(u64, Option<u64>), Refused> {
        let mut gate = lock(&self.gate);
        if gate.ended {
            return Err(Refused::new(Refusal::Unavailable, "the run ended"));
        }
        gate.fence
            .admit(daemon, epoch)
            .map_err(|StaleEpoch { accepted }| {
                Refused::new(
                    Refusal::StaleEpoch,
                    format!("epoch {epoch} is below {accepted}"),
                )
            })
    }

    /// Lets go of what connection `id` held down. Control stays.
    pub fn disconnected(&self, id: u64) {
        let mut gate = lock(&self.gate);
        gate.fence.release(id);
        self.lift(&mut gate, |hold| hold.source == Source::Client(id));
        drop(gate);
        self.watch();
    }

    /// Notes whether some viewer shows the device, if that changed.
    pub fn watch(&self) {
        // Held throughout, so that the last to note it notes the latest.
        let mut presence = lock(&self.presence);
        let now = self.clients.watched();
        if presence.watched != now {
            presence.watched = now;
            presence.changes += 1;
            self.present.notify_all();
            self.clients.update(|state| state.watched = now);
        }
    }

    fn presence(&self, change: impl FnOnce(&mut Presence)) {
        let mut presence = lock(&self.presence);
        change(&mut presence);
        presence.changes += 1;
        self.present.notify_all();
    }

    /// Takes control from a user who can't have used the device for `away`.
    /// Input held down is lifted when its viewer goes or hides, so there is
    /// none.
    pub fn end_absences(&self, away: Duration) -> ! {
        loop {
            let absent = (self.present)
                .wait_while(lock(&self.presence), |p| !p.is_absent())
                .unwrap_or_else(PoisonError::into_inner);
            let since = absent.changes;
            let (still, waited) = (self.present)
                .wait_timeout_while(absent, away, |p| p.changes == since)
                .unwrap_or_else(PoisonError::into_inner);
            drop(still);
            if !waited.timed_out() {
                continue;
            }
            let mut gate = lock(&self.gate);
            // They may have come back while the gate was taken.
            if lock(&self.presence).changes == since && !gate.ended {
                self.lift(&mut gate, |_| true);
                self.set_control(&mut gate, None, ControlCause::Lapsed);
            }
        }
    }

    /// The gate, for a request of connection `id`.
    fn enter(&self, id: u64, daemon: bool) -> Result<MutexGuard<'_, Gate>, Refused> {
        let gate = lock(&self.gate);
        if gate.ended {
            return Err(Refused::new(Refusal::Unavailable, "the run ended"));
        }
        if daemon && gate.fence.controller != Some(id) {
            return Err(Refused::new(Refusal::Fenced, "a later chasmd took over"));
        }
        Ok(gate)
    }

    // Control.

    pub fn release(&self, id: u64, daemon: bool, actor: &Actor) -> Result<(), Refused> {
        let mut gate = self.enter(id, daemon)?;
        if gate.control.as_ref().is_some_and(|c| c.same_holder(actor)) {
            self.finish_early(&mut gate, Stop::Cancelled);
            self.lift(&mut gate, |_| true);
            self.set_control(&mut gate, None, ControlCause::Asked);
        }
        Ok(())
    }

    /// Gives `actor` control if it may have it: a user always, an agent
    /// while nobody else has it.
    fn take(&self, gate: &mut Gate, actor: &Actor) -> Result<(), Refused> {
        check_control(gate.control.as_ref(), actor)?;
        if gate.control.as_ref().is_some_and(|c| c.same_holder(actor)) {
            return Ok(());
        }
        self.finish_early(gate, Stop::TakenOver { by: actor.clone() });
        self.lift(gate, |_| true);
        self.set_control(gate, Some(actor.clone()), ControlCause::Input);
        Ok(())
    }

    fn set_control(&self, gate: &mut Gate, to: Option<Actor>, cause: ControlCause) {
        let from = std::mem::replace(&mut gate.control, to.clone());
        self.note(Entry::Control {
            from,
            to: to.clone(),
            cause,
        });
        let in_control = to == Some(Actor::User);
        self.clients.update(|state| {
            state.control = to;
            state.lapsed = cause == ControlCause::Lapsed;
        });
        self.presence(|p| p.in_control = in_control);
    }

    /// Lets nobody use the device, or lets them again. Whoever has control
    /// keeps it.
    pub fn lock(&self, id: u64, locked: bool) -> Result<(), Refused> {
        let mut gate = self.enter(id, true)?;
        if gate.locked == locked {
            return Ok(());
        }
        if locked {
            self.finish_early(&mut gate, Stop::Cancelled);
            self.lift(&mut gate, |_| true);
        }
        gate.locked = locked;
        self.clients.update(|state| state.locked = locked);
        Ok(())
    }

    // Recording.

    /// Stops recording what happens, or goes on.
    pub fn pause(&self, id: u64, paused: bool) -> Result<(), Refused> {
        // What was reported during a pause stays out of the journal.
        self.reports.settle();
        let _gate = self.enter(id, false)?;
        if self.journal.is_paused() == paused {
            return Ok(());
        }
        self.backend.set_paused(paused);
        let _ = self.recorded(self.journal.pause(paused));
        self.clients.update(|state| state.paused = paused);
        Ok(())
    }

    // Input.

    /// One event from a client.
    pub fn input(
        &self,
        id: u64,
        daemon: bool,
        actor: Actor,
        event: InputEvent,
    ) -> Result<(), Refused> {
        let source = Source::Client(id);
        let mut gate = self.enter(id, daemon)?;
        gate.check_unlocked()?;
        check_control(gate.control.as_ref(), &actor)?;
        // A stray lift isn't input, so it is refused before it could take
        // control.
        check_held(&gate.held, source, &event)?;
        if actor != Actor::User
            && let Some(running) = &gate.running
            && running.actor.same_holder(&actor)
        {
            return Err(Refused::new(Refusal::Busy, "an action is in progress"));
        }
        self.take(&mut gate, &actor)?;
        let InputEvent::Text { text } = event else {
            return Ok(self.deliver(&mut gate, source, &actor, event)?);
        };
        drop(gate);
        let steps = Steps {
            shim: self,
            source,
            actor,
            halt: Arc::default(),
            limit: Duration::ZERO,
        };
        Ok(self.backend.type_text(&text.0, &steps)?)
    }

    /// Gives the device an event that may reach it, and records that.
    fn deliver(
        &self,
        gate: &mut Gate,
        source: Source,
        actor: &Actor,
        event: InputEvent,
    ) -> Result<(), BackendError> {
        let held = Held::of(&event);
        let told = matches!(event, InputEvent::Key { .. })
            && matches!(source, Source::Action(_))
            && gate.running.as_ref().is_some_and(|r| r.secret);
        let privacy = match held.and_then(|h| find(&gate.held, h)) {
            Some(hold) => hold.privacy,
            None if told => Privacy::Secret,
            None => {
                let typing = matches!(event, InputEvent::Key { .. } | InputEvent::Text { .. });
                match self.backend.text_focus(typing).hides(&event) {
                    true => Privacy::Secret,
                    false => Privacy::Open,
                }
            }
        };
        let delivered = self.backend.input(&event);
        if let Some(held) = held {
            match lift_of(&event) {
                Some(lift) if delivered.is_ok() => {
                    let hold = Hold {
                        source,
                        actor: actor.clone(),
                        privacy,
                        lift,
                    };
                    gate.held.push((held, hold));
                }
                Some(_) => {}
                None if is_lift(&event) => {
                    gate.held.retain(|(h, _)| *h != held);
                }
                None => {
                    // A finger is lifted from where it was last.
                    if let (Some((_, hold)), InputEvent::Touch { at, .. }) =
                        (gate.held.iter_mut().find(|(h, _)| *h == held), &event)
                        && let InputEvent::Touch { at: last, .. } = &mut hold.lift
                    {
                        *last = *at;
                    }
                }
            }
        }
        self.mark_sent(gate, source);
        let entry = Entry::Input {
            actor: actor.clone(),
            action: source.action(),
            event,
            error: delivered.as_ref().err().map(BackendError::to_string),
        };
        let _ = self.recorded(self.journal.append_input(entry, privacy));
        delivered
    }

    fn mark_sent(&self, gate: &mut Gate, source: Source) {
        if let Some(running) = &mut gate.running
            && source == Source::Action(running.id)
        {
            running.sent = true;
        }
    }

    /// Lifts what is held down and `which` says, the last put down first.
    fn lift(&self, gate: &mut Gate, which: impl Fn(&Hold) -> bool) {
        let (lifted, kept) = std::mem::take(&mut gate.held)
            .into_iter()
            .partition(|(_, hold)| which(hold));
        // Gone from `held` even if the device doesn't take the lift: it is
        // as lifted as it can be.
        gate.held = kept;
        for (_, hold) in Vec::into_iter(lifted).rev() {
            let delivered = self.backend.input(&hold.lift);
            let entry = Entry::Input {
                actor: hold.actor,
                action: hold.source.action(),
                event: hold.lift,
                error: delivered.err().map(|e| e.to_string()),
            };
            let _ = self.recorded(self.journal.append_input(entry, hold.privacy));
        }
    }

    // Steps of the backend.

    fn step_allowed(&self, gate: &Gate, steps: &Steps) -> bool {
        let may = match steps.source {
            Source::Action(id) => gate.running.as_ref().is_some_and(|r| r.id == id),
            Source::Client(_) => gate
                .control
                .as_ref()
                .is_some_and(|c| c.same_holder(&steps.actor)),
        };
        !gate.ended && !gate.locked && may
    }

    /// The gate, if `steps` may go on.
    fn enter_step(&self, steps: &Steps) -> Result<MutexGuard<'_, Gate>, StepError> {
        let gate = lock(&self.gate);
        if !self.step_allowed(&gate, steps) {
            steps.halt.set();
            return Err(StepError::Stopped);
        }
        Ok(gate)
    }

    pub fn step_input(&self, steps: &Steps, event: InputEvent) -> Result<(), StepError> {
        let mut gate = self.enter_step(steps)?;
        if let Err(refused) = check_held(&gate.held, steps.source, &event) {
            return Err(BackendError::Failed(refused.detail).into());
        }
        Ok(self.deliver(&mut gate, steps.source, &steps.actor, event)?)
    }

    /// Records where an action is about to touch, unless that may tell a
    /// secret.
    pub fn step_aim(&self, steps: &Steps, aim: Aim) -> Result<(), StepError> {
        let _gate = self.enter_step(steps)?;
        let Source::Action(action) = steps.source else {
            return Ok(());
        };
        if !self.backend.text_focus(false).hides_targets() && !self.journal.is_paused() {
            self.note(Entry::Aimed { action, aim });
        }
        Ok(())
    }

    pub fn step_text(
        &self,
        steps: &Steps,
        text: &str,
        focus: TextFocus,
        enter: impl FnOnce() -> Result<(), BackendError>,
    ) -> Result<(), StepError> {
        let (event, privacy) = {
            let gate = self.enter_step(steps)?;
            let event = InputEvent::Text { text: text.into() };
            let told = matches!(steps.source, Source::Action(_))
                && gate.running.as_ref().is_some_and(|r| r.secret);
            let privacy = if told || focus.hides(&event) {
                let certainty = match told {
                    true => Certainty::Sure,
                    false => Certainty::of(focus),
                };
                self.secrets.learn(text, certainty);
                Privacy::Secret
            } else {
                Privacy::Open
            };
            (event, privacy)
        };
        // Release `self.gate` across `enter()` so blocking guest/gRPC IPC
        // never stalls user clicks or takeover.
        let entered = enter();
        let mut gate = lock(&self.gate);
        let still_allowed = self.step_allowed(&gate, steps);
        if still_allowed {
            self.mark_sent(&mut gate, steps.source);
        }
        let entry = Entry::Input {
            actor: steps.actor.clone(),
            action: steps.source.action(),
            event,
            error: entered.as_ref().err().map(BackendError::to_string),
        };
        let _ = self.recorded(self.journal.append_input(entry, privacy));
        drop(gate);
        if !still_allowed {
            steps.halt.set();
            return Err(StepError::Stopped);
        }
        Ok(entered?)
    }

    // Actions.

    /// Starts `act`, or finds the result it already has.
    pub fn act(self: &Arc<Self>, client: u64, act: Act) -> Result<(), Refused> {
        let mut gate = self.enter(client, true)?;
        if let Some((id, result)) = gate.results.iter().find(|(id, _)| *id == act.id) {
            self.clients.send(client, &done(*id, result.clone()));
            return Ok(());
        }
        if let Some(running) = &mut gate.running
            && running.id == act.id
        {
            running.waiting.push(client);
            return Ok(());
        }
        gate.check_unlocked()?;
        // Before the check for another action, whose end wouldn't help an
        // agent that can't have control.
        check_control(gate.control.as_ref(), &act.actor)?;
        // The user's own actions wait their turn like an agent's.
        if gate.running.is_some() || gate.occupied {
            return Err(Refused::new(Refusal::Busy, "an action is in progress"));
        }
        self.take(&mut gate, &act.actor)?;
        // What the client itself held down would disturb the action.
        self.lift(&mut gate, |_| true);

        // Known before the device gets it, whole: it may be entered in parts
        // or key by key.
        let secret = match &act.action {
            Action::Type {
                text, secret: true, ..
            } => {
                self.secrets.learn(&text.0, Certainty::Sure);
                true
            }
            _ => false,
        };
        *lock(&self.errors) = Some(Vec::new());
        let private = self.backend.text_focus(false).hides_targets();
        let started = Entry::ActionStarted {
            id: act.id,
            actor: act.actor.clone(),
            action: ActionNote::new(&act.action, private),
            step: act.step,
        };
        self.record(started).map_err(|e| {
            Refused::new(Refusal::Unavailable, format!("it can't be recorded: {e}"))
        })?;
        let halt = Arc::<Halt>::default();
        gate.running = Some(Running {
            id: act.id,
            actor: act.actor.clone(),
            halt: halt.clone(),
            sent: false,
            secret,
            waiting: vec![client],
        });
        gate.occupied = true;
        self.clients.update(|state| state.acting = true);
        let shim = self.clone();
        thread::spawn(move || shim.perform(act, halt));
        Ok(())
    }

    /// Records what chasmd tells of a step.
    pub fn step(&self, client: u64, mut step: Step) -> Result<(), Refused> {
        let mut gate = self.enter(client, true)?;
        gate.check_unlocked()?;
        check_control(gate.control.as_ref(), &step.actor)?;
        if let StepPart::Began { doing } = &step.part
            && matches!(doing, Doing::Launch { .. } | Doing::OpenUrl { .. })
        {
            self.take(&mut gate, &step.actor)?;
        }
        if self.backend.text_focus(false).hides_targets() {
            // It may be a key that enters a secret.
            if let StepPart::Began {
                doing: Doing::Tap { on, .. },
            } = &mut step.part
            {
                *on = None;
            }
        }
        self.note(Entry::Step(step));
        Ok(())
    }

    pub fn cancel(&self, client: u64, id: u128) -> Result<(), Refused> {
        let mut gate = self.enter(client, true)?;
        if gate.running.as_ref().is_some_and(|r| r.id == id) {
            self.finish_early(&mut gate, Stop::Cancelled);
        }
        Ok(())
    }

    /// The action's thread.
    fn perform(&self, act: Act, halt: Arc<Halt>) {
        let steps = Steps {
            shim: self,
            source: Source::Action(act.id),
            limit: act.limit(),
            actor: act.actor,
            halt,
        };
        let ran = panic::catch_unwind(AssertUnwindSafe(|| {
            self.backend.act(&act.action, act.expect.as_ref(), &steps)
        }));
        // Errors the backend reported meanwhile belong to the result.
        self.reports.settle();
        let mut gate = lock(&self.gate);
        gate.occupied = false;
        // A takeover may have ended the action just now, and then its
        // result stands, whatever the backend made of it.
        let Some(sent) = gate
            .running
            .as_ref()
            .filter(|r| r.id == act.id)
            .map(|r| r.sent)
        else {
            return;
        };
        let partly = if sent {
            Delivered::Partly
        } else {
            Delivered::Nothing
        };
        let result = match ran {
            Ok(Ok(outcome)) => ActionResult {
                delivered: if outcome.stop.ran_its_course() {
                    Delivered::All
                } else {
                    partly
                },
                stop: outcome.stop,
                met: outcome.met,
                unanswered: outcome.unanswered,
                typed: outcome.typed,
                diff: outcome.diff,
                unseen: outcome.unseen,
                noisy: outcome.noisy,
                errors: Vec::new(),
            },
            Ok(Err(e)) => ActionResult::stopped(e.into(), partly),
            Err(_) => {
                let error = "the device's driver panicked".to_owned();
                ActionResult::stopped(Stop::Failed { error }, partly)
            }
        };
        self.finish(&mut gate, result);
    }

    /// Ends the running action, if there is one, without waiting for its
    /// thread.
    fn finish_early(&self, gate: &mut Gate, stop: Stop) {
        if let Some(running) = &gate.running {
            running.halt.set();
            let delivered = if running.sent {
                Delivered::Partly
            } else {
                Delivered::Nothing
            };
            self.finish(gate, ActionResult::stopped(stop, delivered));
        }
    }

    fn finish(&self, gate: &mut Gate, mut result: ActionResult) {
        let Some(running) = gate.running.take() else {
            return;
        };
        self.lift(gate, |hold| hold.source == Source::Action(running.id));
        result.errors = lock(&self.errors).take().unwrap_or_default();
        self.journal.hide_in_result(&mut result);
        result.bound();
        self.note(Entry::ActionFinished {
            id: running.id,
            result: Box::new(result.clone()),
        });
        if gate.results.len() == Act::REMEMBERED {
            gate.results.pop_front();
        }
        gate.results.push_back((running.id, result.clone()));
        self.clients.update(|state| state.acting = false);
        for client in running.waiting {
            self.clients.send(client, &done(running.id, result.clone()));
        }
    }

    // Reads.

    /// Whether the interface may be read. chasmd reads that of a locked
    /// device to learn when there is one, and lets no agent see it.
    pub fn check_readable(&self, daemon: bool) -> Result<(), Refused> {
        match daemon {
            true => Ok(()),
            false => lock(&self.gate).check_unlocked(),
        }
    }

    pub fn tree(&self, offscreen: bool) -> Result<UiTree, Refused> {
        let mut tree = self.backend.tree(offscreen)?;
        let _ = self.recorded(self.journal.append_tree(&tree));
        // A secret that was cut wouldn't be found.
        self.journal.hide_in_tree(&mut tree);
        tree.bound();
        Ok(tree)
    }

    pub fn screenshot(&self) -> Result<String, Refused> {
        lock(&self.gate).check_unlocked()?;
        let png = self.backend.screenshot()?;
        let file = self.media.add_screenshot(&png).map_err(|e| {
            Refused::new(
                Refusal::Unavailable,
                format!("cannot save the picture: {e}"),
            )
        })?;
        self.note(Entry::Media(MediaEntry::Screenshot { file: file.clone() }));
        Ok(file)
    }

    /// The clipboard as it is just before the user copies something.
    pub fn copying(&self) -> Result<Copying, Refused> {
        lock(&self.gate).check_unlocked()?;
        let before = self.backend.copies().ok_or_else(|| {
            Refused::new(
                Refusal::Unavailable,
                "the device doesn't tell what is copied",
            )
        })?;
        Ok(Copying {
            before,
            openly: self.backend.copies_openly(),
            until: Instant::now() + COPIED_BY,
        })
    }

    /// What the user has copied since, waiting for the device to take it.
    pub fn copied(&self, copying: Copying) -> Result<String, Refused> {
        while self.backend.copies().is_none_or(|n| n == copying.before) {
            if Instant::now() >= copying.until {
                return Ok(String::new());
            }
            thread::sleep(COPIED_LOOK);
        }
        let secret = || Refused::new(Refusal::NotAllowed, "it may be a password");
        // From when an agent has control it may be the agent that copied.
        if lock(&self.gate).control != Some(Actor::User) {
            return Ok(String::new());
        }
        if !copying.openly {
            return Err(secret());
        }
        let text = self.backend.copied()?;
        if self.secrets.shows(&text) {
            return Err(secret());
        }
        if text.is_empty() {
            return Err(Refused::new(Refusal::Unsupported, "it isn't text"));
        }
        if text.len() > MAX_COPIED {
            return Err(Refused::new(Refusal::Unsupported, "it is too long"));
        }
        Ok(text)
    }

    // Reports of the backend.

    pub fn handle(&self, report: Report) {
        match report {
            Report::Device(device) => {
                self.note(Entry::Device((*device).clone()));
                let lost = matches!(device.power, Power::Off | Power::ShuttingDown);
                self.clients.update(|state| state.set_device(&device));
                if lost {
                    let mut gate = lock(&self.gate);
                    self.finish_early(&mut gate, Stop::DeviceLost);
                    // Nothing is down on a device that is off.
                    gate.held.clear();
                }
            }
            Report::Frames(service) => self.clients.set_frames(service),
            Report::Output(output) => self.clients.update(|state| state.output = Some(output)),
            Report::Tree(tree) => {
                let _ = self.recorded(self.journal.append_tree(&tree));
            }
            Report::Log(line) => {
                if line.level >= LogLevel::Error {
                    self.note_error(format!("{}: {}", line.process, line.message));
                }
                self.note(Entry::Log(line));
            }
            Report::LogsDropped(count) => self.note(Entry::LogsDropped { count }),
            Report::Crash(crash) => {
                self.note_error(format!("{} crashed: {}", crash.process, crash.reason));
                self.note(Entry::Crash(crash));
            }
            Report::Media(entry) => {
                self.media.note(&entry);
                self.note(Entry::Media(entry));
                let recording = self.media.is_recording();
                self.clients.update(|state| state.recording = recording);
            }
            Report::Gone => self.end(EndReason::DeviceGone),
        }
    }

    fn note_error(&self, mut error: String) {
        self.secrets.known().hide(&mut error);
        clip(&mut error);
        if let Some(errors) = &mut *lock(&self.errors)
            && errors.len() < MAX_ERRORS
            && !errors.contains(&error)
        {
            errors.push(error);
        }
    }

    // The end.

    /// Ends the run, once. Its clients are told and the main thread, which
    /// waits in [`Clients::wait_ended`], finishes.
    pub fn end(&self, reason: EndReason) {
        let mut gate = lock(&self.gate);
        if gate.ended {
            return;
        }
        self.finish_early(&mut gate, Stop::DeviceLost);
        self.lift(&mut gate, |_| true);
        gate.ended = true;
        drop(gate);
        self.clients.ending(reason);
    }

    /// Whether `client` is the daemon in charge.
    pub fn end_by(&self, client: u64) -> Result<(), Refused> {
        drop(self.enter(client, true)?);
        self.end(EndReason::Shutdown);
        Ok(())
    }

    /// Closes the journal.
    pub fn record_end(&self, reason: EndReason) {
        self.reports.settle();
        self.journal.close(reason);
        self.clients.journal_grew();
        if let Err(e) = self.journal.sync() {
            log!("cannot sync the journal: {e}");
        }
    }
}

/// Whether `actor` has control or may take it from `holder`: a user always,
/// an agent while nobody has it.
fn check_control(holder: Option<&Actor>, actor: &Actor) -> Result<(), Refused> {
    let detail = match holder {
        None => return Ok(()),
        Some(holder) if holder.same_holder(actor) || *actor == Actor::User => return Ok(()),
        Some(Actor::User) => "the user is in control".to_owned(),
        Some(Actor::Agent { session, .. }) => format!("agent {session} is in control"),
    };
    Err(Refused::new(Refusal::NotInControl, detail))
}

fn done(id: u128, result: ActionResult) -> Event {
    Event::ActDone {
        id,
        result: Box::new(result),
    }
}

impl Source {
    fn action(self) -> Option<u128> {
        match self {
            Source::Action(id) => Some(id),
            Source::Client(_) => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;

    use chasm_device_protocol::{Action, Expectation, Point, TouchPhase, TypedText};

    use super::*;
    use crate::backend::{Host, Outcome};
    use crate::journal::Origin;

    struct SlowTextClock;
    impl Clock for SlowTextClock {
        fn now_ns(&self) -> u64 {
            1
        }
        fn wall_ms(&self) -> u64 {
            1
        }
        fn wait(&self, duration: Duration, halt: &Halt) {
            halt.wait(duration);
        }
    }

    struct SlowTextBackend {
        in_enter_tx: Mutex<Option<mpsc::Sender<()>>>,
        release_rx: Mutex<Option<mpsc::Receiver<()>>>,
    }

    impl Backend for SlowTextBackend {
        fn clock(&self) -> Arc<dyn Clock> {
            Arc::new(SlowTextClock)
        }
        fn start(&self, _host: Host) -> Result<(), BackendError> {
            Ok(())
        }
        fn input(&self, _event: &InputEvent) -> Result<(), BackendError> {
            Ok(())
        }
        fn text_focus(&self, _typing: bool) -> TextFocus {
            TextFocus::Plain
        }
        fn type_text(&self, _text: &str, _steps: &Steps) -> Result<(), StepError> {
            Ok(())
        }
        fn act(
            &self,
            _action: &Action,
            _expect: Option<&Expectation>,
            steps: &Steps,
        ) -> Result<Outcome, StepError> {
            let in_enter = self.in_enter_tx.lock().unwrap().take();
            let release = self.release_rx.lock().unwrap().take();
            steps.text("hello", TextFocus::Plain, || {
                if let Some(tx) = in_enter {
                    let _ = tx.send(());
                }
                if let Some(rx) = release {
                    let _ = rx.recv_timeout(Duration::from_secs(5));
                }
                Ok(())
            })?;
            Ok(Outcome::from(Stop::Settled))
        }
        fn tree(&self, _offscreen: bool) -> Result<UiTree, BackendError> {
            Err(BackendError::NoDevice)
        }
        fn screenshot(&self) -> Result<Vec<u8>, BackendError> {
            Err(BackendError::NoDevice)
        }
        fn copies(&self) -> Option<u64> {
            None
        }
        fn copies_openly(&self) -> bool {
            false
        }
        fn copied(&self) -> Result<String, BackendError> {
            Err(BackendError::NoDevice)
        }
        fn set_paused(&self, _paused: bool) {}
        fn stop(&self) {}
    }

    #[test]
    fn user_takeover_is_not_blocked_while_step_text_is_in_flight() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (in_enter_tx, in_enter_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let backend = Arc::new(SlowTextBackend {
            in_enter_tx: Mutex::new(Some(in_enter_tx)),
            release_rx: Mutex::new(Some(release_rx)),
        });
        let origin = Origin {
            device_id: "test-device".to_owned(),
            run_id: "run-1".to_owned(),
            instance: 1,
            build_id: "test".to_owned(),
            boot_uuid: "boot-1".to_owned(),
        };
        let journal_dir = dir.path().join("journal");
        std::fs::create_dir_all(&journal_dir).expect("create journal dir");
        let journal = Journal::resume(
            journal_dir,
            origin,
            backend.clock(),
            1024 * 1024,
            Default::default(),
            VecDeque::new(),
        )
        .expect("journal");
        let media = MediaStore::new(dir.path().join("media"), 1024 * 1024, 1).expect("media");
        let shim = Arc::new(Shim::new(
            backend,
            journal,
            Recovered::default(),
            media,
            false,
        ));

        let (daemon_id, _) = shim.admit(true, 1).expect("admit daemon");
        let (user_id, _) = shim.admit(false, 1).expect("admit user");

        let act = Act {
            id: 42,
            actor: Actor::Agent {
                session: "s1".to_owned(),
                turn: None,
            },
            action: Action::Type {
                text: TypedText("hello".to_owned()),
                secret: false,
                target: None,
                replace: false,
            },
            expect: None,
            step: None,
            limit_ms: Some(5000),
        };
        shim.act(daemon_id, act).expect("start act");

        // Wait until the action thread is inside `enter()` (which would have
        // held `self.gate` before the fix).
        in_enter_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("action entered step_text");

        // User click/takeover must succeed immediately while `enter()` is still blocked!
        let started = Instant::now();
        shim.input(
            user_id,
            false,
            Actor::User,
            InputEvent::Touch {
                finger: 0,
                phase: TouchPhase::Down,
                at: Point { x: 10.0, y: 10.0 },
                edge: None,
            },
        )
        .expect("user takeover must succeed immediately");
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "user takeover waited on in-flight step_text: {:?}",
            started.elapsed()
        );

        // Unblock the in-flight enter() so the action thread exits cleanly.
        let _ = release_tx.send(());
    }
}
