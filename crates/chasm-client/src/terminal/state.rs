//! A viewer's state without I/O: the handshake check, the screen and its
//! resync, history replies, effects and the outgoing queue. The driver in
//! the parent module holds it behind one mutex.

use std::mem;
use std::time::Duration;

use chasm_shim_protocol::{
    Effect, Event, Features, FindQuery, Frame, Gated, Hyperlink, InputEvent, PROTOCOL, Request,
    Row, Screen, ShimKind,
};

use super::input::Input;
use super::{
    Attached, Damage, Failure, HistoryPage, MAX_EFFECTS, Ran, Refused, SendError, Status, Target,
    Updates,
};

/// The features a viewer offers: those whose events it handles and whose
/// requests it gates. Named one by one, so a feature added to the protocol
/// is offered only once the viewer implements it.
pub(super) const OFFERED: Features = Features(
    Features::KEY_EVENTS.0
        | Features::IME_COMMIT.0
        | Features::OWNERSHIP.0
        | Features::PALETTE_RESETS.0
        | Features::CLAIM_GEOMETRY.0
        | Features::PACKED_FRAMES.0
        | Features::PAUSE_FRAMES.0
        | Features::FIND.0
        | Features::CLEAR.0
        | Features::NUMBERED_INPUT.0
        | Features::RUN.0,
);

/// The most shifts [`Updates::shifts`] holds; more come as
/// [`Damage::All`].
const MAX_SHIFTS: usize = 64;

/// The `Hello` a viewer opens every connection with.
pub(super) fn hello(target: &Target) -> Request {
    Request::Hello {
        protocol: PROTOCOL,
        channel: target.channel.clone(),
        // Viewers are never fenced; only controllers compare epochs.
        epoch: 0,
        role: chasm_shim_protocol::Role::Viewer,
        frames: true,
        session_id: Some(target.session_id.clone()),
        run_id: Some(target.run_id.clone()),
        features: OFFERED,
    }
}

/// What a connection's first event says about it.
#[derive(Debug)]
pub(super) enum Handshake {
    /// The shim runs the target: a PTY, the session and run asked for.
    Verified {
        child_pid: i32,
        build_id: String,
        features: Features,
    },
    /// The shim refused or is not the target. Retrying can't help.
    Failed(Failure),
}

/// Checks the shim's answer to [`hello`]. The shim has checked the channel
/// and refuses another one; the session, run and kind are checked here too,
/// since an ack that leaves them out comes from a shim that checked nothing.
pub(super) fn check_ack(target: &Target, first: Event) -> Handshake {
    let failed = |detail: String| Handshake::Failed(Failure::Mismatch(detail));
    match first {
        Event::HelloAck {
            protocol,
            kind,
            build_id,
            child_pid,
            session_id,
            run_id,
            features,
            ..
        } => {
            if !chasm_shim_protocol::speaks(protocol) {
                return failed(format!(
                    "shim speaks protocol {protocol}, this build {PROTOCOL}"
                ));
            }
            if kind != ShimKind::Pty {
                return failed(format!("shim runs {kind:?}, not a PTY"));
            }
            if session_id.as_deref() != Some(&target.session_id) {
                return failed(format!("shim runs session {session_id:?}"));
            }
            if run_id.as_deref() != Some(&target.run_id) {
                return failed(format!("shim runs run {run_id:?}"));
            }
            Handshake::Verified {
                child_pid,
                build_id,
                features: OFFERED.intersection(features),
            }
        }
        Event::Refused { reason, detail, .. } => {
            Handshake::Failed(Failure::Refused(Refused { reason, detail }))
        }
        other => failed(format!("expected HelloAck, got {}", event_name(&other))),
    }
}

fn event_name(event: &Event) -> &'static str {
    match event {
        Event::HelloAck { .. } => "HelloAck",
        Event::Data { .. } => "Data",
        Event::Private(_) => "Private",
        Event::WriteAck { .. } => "WriteAck",
        Event::Frame(_) => "Frame",
        Event::Rows { .. } => "Rows",
        Event::Effect(_) => "Effect",
        Event::Meta(_) => "Meta",
        Event::Exited { .. } => "Exited",
        Event::Refused { .. } => "Refused",
        Event::Ownership { .. } => "Ownership",
        Event::Found(_) => "Found",
        Event::InputResumed { .. } => "InputResumed",
        Event::InputTaken { .. } => "InputTaken",
        Event::Ran { .. } => "Ran",
    }
}

/// A `GetRows` waiting for its `Rows`. The shim answers requests in order
/// and `Rows` carries no request ID, so a connection has at most one.
#[derive(Debug)]
struct PendingRows {
    stream_gen: u64,
    history_gen: Option<u64>,
    /// A full frame or a history generation change came in since it was
    /// asked: its reply is dropped. It still holds the slot until then, so
    /// the reply can't be taken for a newer request's.
    stale: bool,
}

/// Requests waiting for the writer of the current connection, taken in
/// this order, ahead of [`Input`].
#[derive(Debug, Default)]
pub(super) struct Outbox {
    /// Ask how much input the shim took (`ResumeInput`).
    resume: Option<Request>,
    /// Ask for a full frame (`Attach`).
    resync: bool,
    resize: Option<Request>,
    theme: Option<InputEvent>,
    /// Take ownership again on a new connection: `Focus(true)`.
    refocus: bool,
    /// Ask for frames to stop or start again (`Frames`).
    frames: Option<bool>,
    rows: Option<Request>,
    /// The latest `Find` not yet sent.
    find: Option<Request>,
    /// Clear the scrollback and the rows above the cursor (`Clear`).
    clear: bool,
    /// The command to run, not yet sent (`Run`).
    run: Option<Request>,
}

impl Outbox {
    fn clear(&mut self) {
        *self = Self::default();
    }
}

/// Everything the viewer knows, shared by the consumer, the reader and the
/// writer.
#[derive(Debug)]
pub(super) struct State {
    pub status: Status,
    pub screen: Option<Screen>,
    /// A delta didn't follow the screen: deltas are dropped until the full
    /// frame asked for arrives.
    resyncing: bool,
    /// The connection writes go to; 0 while there is none.
    pub conn: u64,
    /// The number of verified connections so far, which numbers them.
    conns: u64,
    /// The child of the first verified connection: a later connection to
    /// another child is not the same run.
    pinned_pid: Option<i32>,
    pub out: Outbox,
    /// What was typed and pasted, across connections.
    input: Input,
    /// The last size asked for, sent again on each new connection: it is
    /// the view's state, not input.
    size: Option<Request>,
    /// The last theme asked for, likewise.
    theme: Option<InputEvent>,
    /// Whether the view has focus, so a new connection takes ownership.
    focused: bool,
    /// Frames are paused, on each new connection too.
    paused: bool,
    rows: Option<PendingRows>,
    /// The command the shim was asked to run and hasn't answered for, by
    /// its ID, and whether it was sent.
    running: Option<(u64, bool)>,
    /// How many commands it was asked to run.
    runs: u64,
    /// Waiting for the consumer.
    updates: Updates,
    /// The screen's `(stream_gen, rev)` when `take_updates_into` last
    /// brought a copy up to date, which `updates.damage` is relative to;
    /// `None` once damage was taken without a copy.
    copied: Option<(u64, u64)>,
    /// Something for the consumer since it last took updates.
    pub dirty: bool,
    pub closed: bool,
}

impl State {
    pub fn new() -> Self {
        Self {
            status: Status::Connecting,
            screen: None,
            resyncing: false,
            conn: 0,
            conns: 0,
            pinned_pid: None,
            out: Outbox::default(),
            input: Input::new(),
            size: None,
            theme: None,
            focused: false,
            paused: false,
            rows: None,
            running: None,
            runs: 0,
            updates: Updates::default(),
            copied: None,
            dirty: false,
            closed: false,
        }
    }

    /// A state for a new viewer on the same run: the view's size, theme
    /// and focus carry over, and so does the child connections must reach.
    /// Input the shim may not have goes over to it.
    pub fn successor(&mut self) -> Self {
        let mut input = mem::replace(&mut self.input, Input::new());
        input.disconnected();
        Self {
            input,
            pinned_pid: self.pinned_pid,
            size: self.size.clone(),
            theme: self.theme.clone(),
            focused: self.focused,
            paused: self.paused,
            ..Self::new()
        }
    }

    /// Marks a change for the consumer. Returns whether it is the first
    /// since the consumer last took updates, which is when to wake it.
    fn changed(&mut self) -> bool {
        !mem::replace(&mut self.dirty, true)
    }

    fn set_status(&mut self, status: Status) -> bool {
        self.status = status;
        self.changed()
    }

    /// The consumer takes what changed.
    pub fn take_updates(&mut self) -> Updates {
        self.dirty = false;
        self.copied = None;
        Updates {
            status: self.status.clone(),
            ..mem::take(&mut self.updates)
        }
    }

    /// [`take_updates`](Self::take_updates), bringing `screen` up to date.
    /// See [`Viewer::take_updates_into`](super::Viewer::take_updates_into).
    pub fn take_updates_into(&mut self, screen: &mut Option<Screen>) -> Updates {
        let copied = self.copied;
        let mut updates = self.take_updates();
        let Some(src) = &self.screen else {
            return updates;
        };
        self.copied = Some((src.stream_gen, src.rev));
        // `dst` is the copy the damage is relative to.
        let current = |dst: &Screen| {
            copied == Some((dst.stream_gen, dst.rev))
                && dst.size == src.size
                && dst.rows.len() == src.rows.len()
        };
        match (screen.as_mut(), &updates.damage) {
            (Some(dst), _) if !updates.screen_changed && current(dst) => {}
            (Some(dst), damage) if *damage != Damage::All && current(dst) => {
                copy_all_but_rows(dst, src);
                for shift in &updates.shifts {
                    shift.apply(&mut dst.rows);
                }
                if let Damage::Rows(rows) = damage {
                    for &r in rows {
                        let r = usize::from(r);
                        let dst_row = &mut dst.rows[r];
                        let src_row = &src.rows[r];
                        dst_row.wrapped = src_row.wrapped;
                        dst_row.cells.clone_from(&src_row.cells);
                    }
                }
            }
            _ => {
                *screen = Some(src.clone());
                updates.damage = Damage::All;
                updates.shifts.clear();
                updates.screen_changed = true;
            }
        }
        updates
    }

    /// Whether the viewer is done: nothing more will happen.
    pub fn finished(&self) -> bool {
        self.closed || matches!(self.status, Status::Exited { .. } | Status::Failed(_))
    }

    /// A connection passed [`check_ack`]. Returns its number and whether
    /// to wake the consumer, or a failure when it reached another child
    /// than the first one did.
    pub fn connected(
        &mut self,
        child_pid: i32,
        build_id: String,
        features: Features,
    ) -> Result<(u64, bool), Failure> {
        if let Some(pinned) = self.pinned_pid
            && pinned != child_pid
        {
            return Err(Failure::Mismatch(format!(
                "shim runs child {child_pid}, not {pinned}"
            )));
        }
        self.pinned_pid = Some(child_pid);
        self.conns += 1;
        self.conn = self.conns;
        self.out.clear();
        self.input.connected(features);
        self.out.resume = self.input.resume();
        self.out.resize.clone_from(&self.size);
        self.out.theme.clone_from(&self.theme);
        // After the size and theme, so taking ownership applies both.
        self.out.refocus = self.focused;
        self.out.frames =
            (self.paused && features.contains(Features::PAUSE_FRAMES)).then_some(false);
        self.rows = None;
        // The shim starts every connection with a full frame. Until it
        // arrives the screen is the last connection's, which deltas don't
        // follow and history can't be read against.
        self.resyncing = self.screen.is_some();
        let owned = features.contains(Features::OWNERSHIP).then_some(false);
        let wake = self.set_status(Status::Ready(Attached {
            conn: self.conn,
            child_pid,
            build_id,
            features,
            owned,
        }));
        Ok((self.conn, wake))
    }

    /// Forgets the current connection's requests and replies. `live`
    /// effects stay: those of a connection that ended cleanly happened.
    fn end_connection(&mut self, live: bool) {
        self.conn = 0;
        self.out.clear();
        self.rows = None;
        self.updates.pages.clear();
        self.updates.found = None;
        if let Some((_, sent)) = self.running.take() {
            self.updates.ran = Some(if sent { Ran::Unknown } else { Ran::NotTyped });
        }
        if !live {
            // Effects are live: those the consumer didn't take before the
            // drop aren't shown late.
            self.updates.effects.clear();
        }
    }

    /// Connection `conn` closed. Its requests are dropped; input waits
    /// for the next one, if the shim can tell what it has.
    pub fn disconnected(&mut self, conn: u64) -> bool {
        if self.conn != conn {
            return false;
        }
        self.end_connection(false);
        self.input.disconnected();
        matches!(self.status, Status::Ready(_)) && self.set_status(Status::Connecting)
    }

    /// The child exited, as its shim recorded, with no connection left
    /// to tell.
    pub fn exited(&mut self, status: Option<i32>, signal: Option<i32>) -> bool {
        self.end_connection(true);
        self.input.clear();
        self.set_status(Status::Exited { status, signal })
    }

    /// Shows `frame`, the full frame a gone shim saved, in place of any
    /// screen a connection left.
    pub fn last_frame(&mut self, mut frame: Frame) -> bool {
        frame.full && self.frame(&mut frame)
    }

    pub fn fail(&mut self, failure: Failure) -> bool {
        self.end_connection(false);
        self.input.disconnected();
        if failure.is_final() {
            self.input.clear();
        }
        self.set_status(Status::Failed(failure))
    }

    fn attached(&self) -> Result<&Attached, SendError> {
        match &self.status {
            Status::Ready(attached) if !self.closed => Ok(attached),
            Status::Exited { .. } => Err(SendError::Exited),
            _ => Err(SendError::NotReady),
        }
    }

    /// Whether input reaches the program, now or once there is a
    /// connection again.
    pub fn takes_input(&self) -> bool {
        match &self.status {
            Status::Exited { .. } => false,
            Status::Failed(failure) if failure.is_final() => false,
            _ => self.attached().is_ok() || self.input.outlives_connections(),
        }
    }

    /// Whether the shim doesn't have, for all the viewer knows, everything
    /// typed.
    pub fn input_waiting(&self) -> bool {
        !self.input.is_empty()
    }

    pub fn input(&mut self, event: InputEvent) -> Result<(), SendError> {
        let connected = match self.attached() {
            Ok(attached) => {
                let required = event.required_features();
                if !attached.features.contains(required) {
                    return Err(SendError::NotNegotiated(required));
                }
                true
            }
            Err(_) if self.takes_input() => false,
            Err(e) => return Err(e),
        };
        self.input.push(event, connected)
    }

    /// Records the size for later connections and, when attached, asks
    /// for it now, replacing a size not yet sent.
    pub fn resize(&mut self, request: Request) -> Result<(), SendError> {
        self.size = Some(request.clone());
        self.attached()?;
        self.out.resize = Some(request);
        Ok(())
    }

    /// Records the theme for later connections and, when attached, sends
    /// it now, replacing a theme not yet sent. `theme` is a `Theme` event.
    pub fn set_theme(&mut self, theme: InputEvent) -> Result<(), SendError> {
        debug_assert!(matches!(theme, InputEvent::Theme { .. }));
        self.theme = Some(theme.clone());
        self.attached()?;
        self.out.theme = Some(theme);
        Ok(())
    }

    /// Records whether the view has focus and, when attached, reports it
    /// in order with input: gaining it takes ownership. The report isn't
    /// bounded by the input limits, so focus is never lost to a full
    /// queue; a report not yet sent is replaced instead.
    pub fn set_focus(&mut self, focused: bool) -> Result<(), SendError> {
        if self.focused == focused {
            return Ok(());
        }
        self.focused = focused;
        // A refocus not yet sent is answered by this report or made moot.
        self.out.refocus = false;
        self.attached()?;
        self.input.focus(focused);
        Ok(())
    }

    /// Records whether frames are wanted and, when attached, asks for
    /// them to stop or start again. Paused, the screen stays as it is
    /// until the program exits, whose last frame still comes.
    pub fn set_frames(&mut self, on: bool) -> Result<(), SendError> {
        if self.paused == !on {
            return Ok(());
        }
        self.paused = !on;
        let features = self.attached()?.features;
        if !features.contains(Features::PAUSE_FRAMES) {
            return Err(SendError::NotNegotiated(Features::PAUSE_FRAMES));
        }
        self.out.frames = Some(on);
        Ok(())
    }

    pub fn get_rows(&mut self, from_abs_line: u64, count: u32) -> Result<(), SendError> {
        self.attached()?;
        if self.rows.is_some() {
            return Err(SendError::Busy);
        }
        let screen = self.screen.as_ref().ok_or(SendError::NotReady)?;
        if self.resyncing {
            return Err(SendError::NotReady);
        }
        self.rows = Some(PendingRows {
            stream_gen: screen.stream_gen,
            history_gen: screen.history_gen,
            stale: false,
        });
        self.out.rows = Some(Request::GetRows {
            from_abs_line,
            count,
        });
        Ok(())
    }

    /// Asks for `query`'s matches, replacing a query not yet sent.
    pub fn find(&mut self, query: FindQuery) -> Result<(), SendError> {
        if !self.attached()?.features.contains(Features::FIND) {
            return Err(SendError::NotNegotiated(Features::FIND));
        }
        self.out.find = Some(Request::Find(query));
        Ok(())
    }

    /// Asks the shim to clear the scrollback and the rows above the cursor.
    pub fn clear(&mut self) -> Result<(), SendError> {
        if !self.attached()?.features.contains(Features::CLEAR) {
            return Err(SendError::NotNegotiated(Features::CLEAR));
        }
        self.out.clear = true;
        Ok(())
    }

    /// Asks the shim to run `command` once its shell is surely at its prompt,
    /// waiting `wait` for that. [`Updates::ran`] answers.
    pub fn run(&mut self, command: String, wait: Duration) -> Result<(), SendError> {
        if !self.attached()?.features.contains(Features::RUN) {
            return Err(SendError::NotNegotiated(Features::RUN));
        }
        if self.running.is_some() {
            return Err(SendError::Busy);
        }
        self.runs += 1;
        self.running = Some((self.runs, false));
        self.out.run = Some(Request::Run {
            id: self.runs,
            command,
            wait_ms: wait.as_millis().try_into().unwrap_or(u32::MAX),
        });
        Ok(())
    }

    /// The next request for connection `conn`'s writer.
    pub fn next_request(&mut self, conn: u64) -> Option<Request> {
        if self.conn != conn {
            return None;
        }
        let out = &mut self.out;
        if let Some(request) = out.resume.take() {
            return Some(request);
        }
        if mem::take(&mut out.resync) {
            return Some(Request::Attach { from_offset: 0 });
        }
        if let Some(request) = out.resize.take() {
            return Some(request);
        }
        if let Some(theme) = out.theme.take() {
            return Some(Request::Input(theme));
        }
        if mem::take(&mut out.refocus) {
            return Some(Request::Input(InputEvent::Focus(true)));
        }
        if let Some(on) = out.frames.take() {
            return Some(Request::Frames { on });
        }
        if let Some(request) = out.rows.take() {
            return Some(request);
        }
        if let Some(request) = out.find.take() {
            return Some(request);
        }
        if mem::take(&mut out.clear) {
            return Some(Request::Clear);
        }
        // After what was typed before it, which decides whether it runs.
        self.input.next().or_else(|| {
            let run = self.out.run.take()?;
            if let Some((_, sent)) = &mut self.running {
                *sent = true;
            }
            Some(run)
        })
    }

    /// Applies an event from connection `conn`. Returns whether to wake
    /// the consumer.
    pub fn apply(&mut self, conn: u64, event: Event) -> bool {
        if self.conn != conn {
            return false;
        }
        match event {
            Event::Frame(mut frame) => self.frame(&mut frame),
            Event::Rows {
                from_abs_line,
                evicted_before,
                rows,
                history_gen,
                links,
            } => self.rows(from_abs_line, evicted_before, rows, history_gen, links),
            Event::Effect(effect) => self.effect(effect),
            Event::Found(found) => {
                self.updates.found = Some(found);
                self.changed()
            }
            Event::Ran { id, typed } => match self.running {
                Some((asked, _)) if asked == id => {
                    self.running = None;
                    self.updates.ran = Some(if typed { Ran::Typed } else { Ran::NotTyped });
                    self.changed()
                }
                _ => false,
            },
            Event::InputResumed { taken } => {
                self.input.resumed(taken);
                false
            }
            Event::InputTaken { seq, resend } => {
                self.input.taken(seq);
                if resend {
                    self.input.send_again();
                }
                false
            }
            Event::Ownership { owned } => match &mut self.status {
                Status::Ready(attached) if attached.owned.is_some() => {
                    attached.owned = Some(owned);
                    // A size asked for before ownership came didn't apply.
                    if owned {
                        self.out.resize.clone_from(&self.size);
                    }
                    self.changed()
                }
                _ => false,
            },
            Event::Exited { status, signal, .. } => self.exited(status, signal),
            Event::Refused { reason, detail, .. } => {
                let refusals = &mut self.updates.refusals;
                if refusals.len() >= MAX_EFFECTS {
                    refusals.remove(0);
                }
                refusals.push(Refused { reason, detail });
                self.changed()
            }
            // Metadata is chasmd's to fold into the sidebar; the title the
            // view shows is in the frames.
            Event::Meta(_)
            | Event::HelloAck { .. }
            | Event::Data { .. }
            | Event::Private(_)
            | Event::WriteAck { .. } => false,
        }
    }

    fn frame(&mut self, frame: &mut Frame) -> bool {
        if self.resyncing && !frame.full {
            return false;
        }
        let gen_before = self.screen.as_ref().map(|s| (s.stream_gen, s.history_gen));
        let applied = match &mut self.screen {
            Some(screen) if !self.resyncing => screen.apply_swapping_rows(frame).is_ok(),
            _ => match Screen::from_full_swapping_rows(frame) {
                Some(screen) => {
                    self.screen = Some(screen);
                    true
                }
                None => false,
            },
        };
        if !applied {
            // The screen keeps its last good state meanwhile.
            self.resyncing = true;
            self.out.resync = true;
            self.invalidate_rows();
            return false;
        }
        self.resyncing = false;
        // A full frame that came anyway answers a resync not yet asked for.
        self.out.resync &= !frame.full;
        if frame.full {
            self.updates.damage = Damage::All;
            self.updates.shifts.clear();
        } else if self.updates.damage != Damage::All {
            if let Some(shift) = frame.shift {
                if self.updates.shifts.len() == MAX_SHIFTS {
                    // Replaying more would cost more than preparing every row.
                    self.updates.damage = Damage::All;
                    self.updates.shifts.clear();
                } else {
                    self.updates.damage.shift(shift);
                    self.updates.shifts.push(shift);
                    self.updates.damage.add(frame.rows.iter().map(|(i, _)| *i));
                }
            } else {
                self.updates.damage.add(frame.rows.iter().map(|(i, _)| *i));
            }
        }
        let screen = self.screen.as_ref().expect("applied");
        if frame.full || gen_before != Some((screen.stream_gen, screen.history_gen)) {
            self.invalidate_rows();
        }
        self.updates.screen_changed = true;
        self.changed()
    }

    /// The history's line numbers may have changed: pages and requests
    /// made under the old ones are stale.
    fn invalidate_rows(&mut self) {
        self.updates.pages.clear();
        if self.out.rows.take().is_some() {
            // Not sent yet, so no reply will come.
            self.rows = None;
        } else if let Some(pending) = &mut self.rows {
            pending.stale = true;
        }
    }

    fn rows(
        &mut self,
        from_abs_line: u64,
        evicted_before: u64,
        rows: Vec<Row>,
        history_gen: Option<u64>,
        links: Vec<Hyperlink>,
    ) -> bool {
        let Some(pending) = self.rows.take() else {
            return false;
        };
        let current = self.screen.as_ref().map(|s| (s.stream_gen, s.history_gen));
        if pending.stale
            || self.resyncing
            || history_gen != pending.history_gen
            || current != Some((pending.stream_gen, pending.history_gen))
        {
            // The slot is free again: a consumer told `Busy` may ask anew.
            return self.changed();
        }
        self.updates.pages.push(HistoryPage {
            from_abs_line,
            evicted_before,
            rows,
            history_gen,
            links,
        });
        self.changed()
    }

    fn effect(&mut self, effect: Effect) -> bool {
        // A shim that can't tell owners apart sends clipboard writes to
        // every viewer; they are for the owner alone.
        if matches!(effect, Effect::Clipboard(_))
            && !matches!(&self.status, Status::Ready(a) if a.features.contains(Features::OWNERSHIP))
        {
            return false;
        }
        let effects = &mut self.updates.effects;
        // Like the shim: only the latest bell or clipboard write matters.
        let same_kind = |e: &Effect| {
            matches!(
                (&effect, e),
                (Effect::Bell, Effect::Bell) | (Effect::Clipboard(_), Effect::Clipboard(_))
            )
        };
        if let Some(i) = effects.iter().position(same_kind) {
            effects.remove(i);
        } else if effects.len() >= MAX_EFFECTS {
            effects.remove(0);
        }
        effects.push(effect);
        self.changed()
    }
}

/// Copies everything but the rows, which [`Damage`] says how to copy.
fn copy_all_but_rows(dst: &mut Screen, src: &Screen) {
    // Destructured so that a field added to `Screen` is copied too.
    let Screen {
        stream_gen,
        rev,
        size,
        cursor,
        alt_screen,
        modes,
        history_len,
        history_start,
        history_gen,
        rows: _,
        palette,
        default_colors,
        links,
        title,
    } = src;
    dst.stream_gen = *stream_gen;
    dst.rev = *rev;
    dst.size = *size;
    dst.cursor = *cursor;
    dst.alt_screen = *alt_screen;
    dst.modes = *modes;
    dst.history_len = *history_len;
    dst.history_start = *history_start;
    dst.history_gen = *history_gen;
    if dst.palette != *palette {
        dst.palette.clone_from(palette);
    }
    dst.default_colors = *default_colors;
    if dst.links != *links {
        dst.links.clone_from(links);
    }
    if dst.title != *title {
        dst.title.clone_from(title);
    }
}

#[cfg(test)]
mod tests {
    use chasm_shim_protocol::{
        Button, Cell, Cursor, CursorShape, Key, MAX_INPUT_TEXT, Mods, MouseKind, Refusal, Rgb,
        Width,
    };

    use super::super::{MAX_INPUT_BYTES, MAX_INPUT_EVENTS};
    use super::*;

    fn target() -> Target {
        Target {
            channel: "dev".into(),
            session_id: "S".into(),
            run_id: "1".into(),
        }
    }

    fn ack(kind: ShimKind, session: &str, run: &str, pid: i32) -> Event {
        Event::HelloAck {
            protocol: PROTOCOL,
            kind,
            build_id: "b".into(),
            child_pid: pid,
            pgid: pid,
            out_start: 0,
            out_end: 0,
            session_id: Some(session.into()),
            run_id: Some(run.into()),
            features: Features::ALL,
        }
    }

    fn row(text: &str) -> Row {
        Row {
            wrapped: false,
            cells: text
                .chars()
                .map(|c| Cell {
                    text: c.to_string().into(),
                    width: Width::Single,
                    fg: chasm_shim_protocol::Color::fg(),
                    bg: chasm_shim_protocol::Color::bg(),
                    underline: None,
                    flags: 0,
                    link: None,
                })
                .collect(),
        }
    }

    fn full(stream_gen: u64, rev: u64, text: &str) -> Frame {
        Frame {
            stream_gen,
            rev,
            full: true,
            size: (4, 1),
            cursor: Cursor {
                col: 0,
                row: 0,
                shape: CursorShape::Block,
                visible: true,
                blinking: false,
            },
            alt_screen: false,
            history_len: 0,
            rows: vec![(0, row(text))],
            palette: None,
            title: None,
            history_start: 0,
            history_gen: Some(1),
            modes: None,
            palette_resets: Vec::new(),
            default_colors: None,
            links: Vec::new(),
            shift: None,
            packed: None,
        }
    }

    fn delta(prev: &Frame, text: &str) -> Frame {
        Frame {
            full: false,
            rev: prev.rev + 1,
            rows: vec![(0, row(text))],
            ..prev.clone()
        }
    }

    fn frame(f: &Frame) -> Event {
        Event::Frame(Box::new(f.clone()))
    }

    /// What a shim from before numbered input negotiates.
    const UNNUMBERED: Features = Features(OFFERED.0 & !Features::NUMBERED_INPUT.0);

    fn ready() -> State {
        let mut state = State::new();
        state.connected(10, "b".into(), UNNUMBERED).unwrap();
        state.take_updates();
        state
    }

    fn text(state: &State) -> String {
        state.screen.as_ref().unwrap().row_text(0)
    }

    fn drain(state: &mut State) -> Vec<Request> {
        std::iter::from_fn(|| state.next_request(state.conn)).collect()
    }

    fn key(c: &str) -> InputEvent {
        InputEvent::key(Key::Char(c.into()), Mods::default(), None)
    }

    #[test]
    fn ack_must_name_the_target_pty() {
        let t = target();
        assert!(matches!(
            check_ack(&t, ack(ShimKind::Pty, "S", "1", 5)),
            Handshake::Verified { child_pid: 5, .. }
        ));
        for wrong in [
            ack(ShimKind::Agent, "S", "1", 5),
            ack(ShimKind::Pty, "T", "1", 5),
            ack(ShimKind::Pty, "S", "2", 5),
            frame(&full(1, 1, "x")),
        ] {
            assert!(
                matches!(
                    check_ack(&t, wrong),
                    Handshake::Failed(Failure::Mismatch(_))
                ),
                "accepted"
            );
        }
        let mut no_ids = ack(ShimKind::Pty, "S", "1", 5);
        if let Event::HelloAck {
            session_id, run_id, ..
        } = &mut no_ids
        {
            *session_id = None;
            *run_id = None;
        }
        assert!(matches!(check_ack(&t, no_ids), Handshake::Failed(_)));
        let mut newer = ack(ShimKind::Pty, "S", "1", 5);
        if let Event::HelloAck { protocol, .. } = &mut newer {
            *protocol = PROTOCOL + 1;
        }
        assert!(matches!(
            check_ack(&t, newer),
            Handshake::Failed(Failure::Mismatch(_))
        ));
        let refused = Event::Refused {
            reason: Refusal::WrongChannel,
            req_id: None,
            detail: "shim channel is other".into(),
        };
        assert!(matches!(
            check_ack(&t, refused),
            Handshake::Failed(Failure::Refused(Refused {
                reason: Refusal::WrongChannel,
                ..
            }))
        ));
    }

    #[test]
    fn negotiates_only_what_both_offer() {
        let mut ack = ack(ShimKind::Pty, "S", "1", 5);
        if let Event::HelloAck { features, .. } = &mut ack {
            *features = Features(Features::OWNERSHIP.0 | 1 << 40);
        }
        let Handshake::Verified { features, .. } = check_ack(&target(), ack) else {
            panic!();
        };
        assert_eq!(features, Features::OWNERSHIP);
    }

    #[test]
    fn no_input_after_exit() {
        let mut state = State::new();
        let (conn, _) = state.connected(10, "b".into(), Features::EMPTY).unwrap();
        state.input(key("a")).unwrap();
        state.apply(
            conn,
            Event::Exited {
                status: Some(0),
                signal: None,
                final_offset: 0,
            },
        );
        assert_eq!(state.input(key("b")), Err(SendError::Exited));
        assert!(drain(&mut state).is_empty());
    }

    #[test]
    fn gated_input_needs_its_feature() {
        let mut state = State::new();
        state.connected(10, "b".into(), Features::EMPTY).unwrap();
        let ime = InputEvent::ImeCommit { text: "あ".into() };
        assert_eq!(
            state.input(ime.clone()),
            Err(SendError::NotNegotiated(Features::IME_COMMIT))
        );
        let mut state = ready();
        state.input(ime).unwrap();
    }

    #[test]
    fn input_is_bounded_by_count_and_bytes() {
        let mut state = ready();
        let big = "x".repeat(MAX_INPUT_TEXT + 1);
        assert_eq!(
            state.input(InputEvent::Paste(big)),
            Err(SendError::TooLarge)
        );
        let most = "x".repeat(MAX_INPUT_TEXT);
        for _ in 1..MAX_INPUT_BYTES / MAX_INPUT_TEXT {
            state.input(InputEvent::Paste(most.clone())).unwrap();
        }
        assert_eq!(state.input(InputEvent::Paste(most)), Err(SendError::Full));
        // What would fit isn't taken after it either.
        assert_eq!(state.input(key("a")), Err(SendError::Full));
        drain(&mut state);
        for _ in 0..MAX_INPUT_EVENTS {
            state.input(key("a")).unwrap();
        }
        assert_eq!(state.input(key("a")), Err(SendError::Full));
        assert_eq!(drain(&mut state).len(), MAX_INPUT_EVENTS);
        state.input(key("a")).unwrap();
    }

    #[test]
    fn unsent_input_is_dropped_with_its_connection() {
        let mut state = ready();
        let first = state.conn;
        state.input(key("a")).unwrap();
        state.input(InputEvent::Paste("rm -rf x\n".into())).unwrap();
        state.disconnected(first);
        assert!(matches!(state.status, Status::Connecting));
        assert_eq!(state.next_request(first), None);
        let (second, _) = state.connected(10, "b".into(), UNNUMBERED).unwrap();
        assert_ne!(first, second);
        assert!(drain(&mut state).is_empty());
        // Nor is anything taken between connections.
        state.disconnected(second);
        assert!(!state.takes_input());
        assert_eq!(state.input(key("a")), Err(SendError::NotReady));
    }

    #[test]
    fn what_is_typed_before_the_first_connection_fits_an_older_shim() {
        let mut state = State::new();
        state.input(key("a")).unwrap();
        state
            .input(InputEvent::ImeCommit { text: "éa".into() })
            .unwrap();
        state.connected(10, "b".into(), Features::EMPTY).unwrap();
        let typed = |c: &str| InputEvent::key(Key::Char(c.into()), Mods::default(), Some(c.into()));
        let sent = [key("a"), typed("é"), typed("a")].map(Request::Input);
        assert_eq!(drain(&mut state), sent);
    }

    /// Connects `state` to a shim that takes numbered input and last took
    /// `taken`.
    fn connect(state: &mut State, taken: Option<u64>) {
        let (conn, _) = state.connected(10, "b".into(), OFFERED).unwrap();
        let asked = drain(state);
        assert!(
            matches!(asked[..], [Request::ResumeInput { .. }]),
            "input before the answer: {asked:?}"
        );
        state.apply(conn, Event::InputResumed { taken });
    }

    fn drop_connection(state: &mut State) {
        let conn = state.conn;
        state.disconnected(conn);
    }

    fn take(state: &mut State, seq: u64, resend: bool) {
        state.apply(state.conn, Event::InputTaken { seq, resend });
    }

    /// The numbers and keys sent next, all of them numbered.
    fn sent(state: &mut State) -> Vec<(u64, InputEvent)> {
        let sent = drain(state).into_iter().map(|r| match r {
            Request::NumberedInput { seq, input } => (seq, input),
            other => panic!("{other:?}"),
        });
        sent.collect()
    }

    #[test]
    fn input_not_acknowledged_is_sent_again_and_what_is_typed_meanwhile_follows() {
        let mut state = State::new();
        state.input(key("a")).unwrap();
        connect(&mut state, None);
        state.input(key("b")).unwrap();
        state.input(key("c")).unwrap();
        assert_eq!(
            sent(&mut state),
            [(1, key("a")), (2, key("b")), (3, key("c"))]
        );
        take(&mut state, 1, false);

        // The shim took b, and the answer was lost.
        drop_connection(&mut state);
        assert!(state.takes_input() && state.input_waiting());
        state.input(key("d")).unwrap();
        connect(&mut state, Some(2));
        assert_eq!(sent(&mut state), [(3, key("c")), (4, key("d"))]);

        // It drops again before anything arrived, and once more before
        // the shim even answered.
        drop_connection(&mut state);
        state.connected(10, "b".into(), OFFERED).unwrap();
        state.input(key("e")).unwrap();
        drop_connection(&mut state);
        connect(&mut state, Some(2));
        let rest = [(3, key("c")), (4, key("d")), (5, key("e"))];
        assert_eq!(sent(&mut state), rest);
        take(&mut state, 5, false);
        assert!(!state.input_waiting());

        // A new viewer takes over from one that gave up or was closed.
        state.input(key("f")).unwrap();
        assert_eq!(sent(&mut state), [(6, key("f"))]);
        state.fail(Failure::Unreachable("gone".into()));
        state.input(key("g")).unwrap();
        let mut next = state.successor();
        assert!(!state.input_waiting());
        connect(&mut next, Some(5));
        assert_eq!(sent(&mut next), [(6, key("f")), (7, key("g"))]);
    }

    #[test]
    fn input_the_shim_had_no_room_for_is_sent_again() {
        let mut state = State::new();
        connect(&mut state, None);
        for c in ["a", "b", "c"] {
            state.input(key(c)).unwrap();
        }
        assert_eq!(sent(&mut state).len(), 3);
        take(&mut state, 1, true);
        assert_eq!(sent(&mut state), [(2, key("b")), (3, key("c"))]);
    }

    #[test]
    fn input_is_dropped_with_its_run_or_when_the_shim_forgot_the_viewer() {
        let mut state = State::new();
        connect(&mut state, None);
        state.input(key("a")).unwrap();
        drop_connection(&mut state);
        assert!(state.connected(11, "b".into(), OFFERED).is_err());
        state.fail(Failure::Mismatch("another child".into()));
        assert!(!state.input_waiting() && !state.takes_input());
        assert_eq!(state.input(key("b")), Err(SendError::NotReady));

        let mut state = State::new();
        connect(&mut state, None);
        state.input(key("a")).unwrap();
        drop_connection(&mut state);
        connect(&mut state, None);
        assert!(drain(&mut state).is_empty());
        state.input(key("b")).unwrap();
        assert_eq!(sent(&mut state), [(1, key("b"))]);
    }

    #[test]
    fn a_full_queue_takes_nothing_until_the_shim_has_it_all() {
        let mut state = State::new();
        connect(&mut state, None);
        for _ in 0..MAX_INPUT_EVENTS {
            state.input(key("a")).unwrap();
        }
        assert_eq!(state.input(key("b")), Err(SendError::Full));
        assert_eq!(sent(&mut state).len(), MAX_INPUT_EVENTS);
        take(&mut state, MAX_INPUT_EVENTS as u64 - 1, false);
        drop_connection(&mut state);
        assert_eq!(state.input(key("b")), Err(SendError::Full));
        connect(&mut state, Some(MAX_INPUT_EVENTS as u64));
        state.input(key("c")).unwrap();
        assert_eq!(sent(&mut state), [(MAX_INPUT_EVENTS as u64 + 1, key("c"))]);
    }

    #[test]
    fn mouse_events_are_not_sent_late_but_a_held_button_is_released() {
        let mouse = |kind, col| InputEvent::Mouse {
            col,
            row: 1,
            button: Button::Left,
            kind,
            mods: Mods::default(),
        };
        let mut state = State::new();
        connect(&mut state, None);
        state.input(mouse(MouseKind::Press, 3)).unwrap();
        assert_eq!(
            drain(&mut state),
            [Request::Input(mouse(MouseKind::Press, 3))]
        );
        state.input(mouse(MouseKind::Motion, 4)).unwrap();
        state.input(key("a")).unwrap();
        drop_connection(&mut state);
        for kind in [MouseKind::Motion, MouseKind::Release, MouseKind::Press] {
            state.input(mouse(kind, 5)).unwrap();
        }
        connect(&mut state, Some(0));
        state.input(mouse(MouseKind::Release, 6)).unwrap();
        let release = mouse(MouseKind::Release, 3);
        assert_eq!(sent(&mut state), [(1, key("a")), (2, release)]);

        // However much of it there is, typing has room.
        for _ in 0..2 * MAX_INPUT_EVENTS {
            state.input(mouse(MouseKind::Motion, 7)).unwrap();
        }
        state.input(key("b")).unwrap();
    }

    #[test]
    fn theme_and_focus_are_restored_on_a_new_connection_after_the_size() {
        let mut state = State::new();
        let theme = InputEvent::Theme {
            fg: Rgb::default(),
            bg: Rgb { r: 1, g: 2, b: 3 },
            cursor: Rgb::default(),
            ansi: Some([Rgb::default(); 16]),
        };
        let resize = Request::Resize {
            cols: 80,
            rows: 10,
            cell_width: 9,
            cell_height: 17,
        };
        // Remembered before any connection.
        assert_eq!(state.set_theme(theme.clone()), Err(SendError::NotReady));
        assert_eq!(state.set_focus(true), Err(SendError::NotReady));
        assert_eq!(state.resize(resize.clone()), Err(SendError::NotReady));
        state.connected(10, "b".into(), UNNUMBERED).unwrap();
        let restored = vec![
            resize.clone(),
            Request::Input(theme.clone()),
            Request::Input(InputEvent::Focus(true)),
        ];
        assert_eq!(drain(&mut state), restored);
        // Live focus changes go in order with input, once each.
        state.input(key("a")).unwrap();
        state.set_focus(false).unwrap();
        state.set_focus(false).unwrap();
        assert_eq!(
            drain(&mut state),
            vec![
                Request::Input(key("a")),
                Request::Input(InputEvent::Focus(false))
            ]
        );
        // Unfocused, a new connection doesn't take ownership.
        let conn = state.conn;
        state.disconnected(conn);
        state.connected(10, "b".into(), UNNUMBERED).unwrap();
        assert_eq!(drain(&mut state), restored[..2]);

        // A full input queue doesn't lose focus; reports not yet sent
        // collapse into the last.
        while state.input(key("a")).is_ok() {}
        state.set_focus(true).unwrap();
        state.set_focus(false).unwrap();
        state.set_focus(true).unwrap();
        let sent = drain(&mut state);
        assert_eq!(sent.len(), MAX_INPUT_EVENTS + 1);
        assert_eq!(sent.last(), Some(&Request::Input(InputEvent::Focus(true))));

        // A successor viewer restores all three, for the same child only.
        let mut next = state.successor();
        assert!(matches!(
            next.connected(11, "b".into(), OFFERED),
            Err(Failure::Mismatch(_))
        ));
        let mut next = state.successor();
        next.connected(10, "b".into(), UNNUMBERED).unwrap();
        assert_eq!(drain(&mut next), restored);
    }

    #[test]
    fn clipboard_writes_need_a_shim_that_knows_the_owner() {
        let mut state = State::new();
        let conn = state.connected(10, "b".into(), Features::EMPTY).unwrap().0;
        state.apply(conn, Event::Effect(Effect::Clipboard("x".into())));
        state.apply(conn, Event::Effect(Effect::Bell));
        assert_eq!(state.take_updates().effects, vec![Effect::Bell]);
    }

    #[test]
    fn damage_names_the_rows_frames_changed() {
        let mut state = ready();
        let conn = state.conn;
        let mut copy = None;
        let first = Frame {
            size: (4, 3),
            rows: vec![(0, row("a")), (1, row("b")), (2, row("c"))],
            ..full(1, 1, "")
        };
        state.apply(conn, frame(&first));
        let updates = state.take_updates_into(&mut copy);
        assert_eq!(updates.damage, Damage::All);
        assert_eq!(copy.as_ref(), state.screen.as_ref());

        let mut second = delta(&first, "x");
        second.rows = vec![(2, row("y"))];
        let mut third = delta(&second, "");
        third.rows = vec![(0, row("z"))];
        third.title = Some("t".into());
        state.apply(conn, frame(&second));
        state.apply(conn, frame(&third));
        let updates = state.take_updates_into(&mut copy);
        assert_eq!(updates.damage, Damage::Rows([0, 2].into()));
        assert_eq!(copy.as_ref(), state.screen.as_ref());

        // A shift changes every row it moves, and the copy follows it.
        let mut shifted = delta(&third, "");
        shifted.shift = Some(chasm_shim_protocol::RowShift {
            top: 1,
            bottom: 3,
            delta: 1,
        });
        shifted.rows = vec![(2, row("w"))];
        state.apply(conn, frame(&shifted));
        let shift = shifted.shift.unwrap();
        // Two shifts before a take come in order.
        let mut again = delta(&shifted, "");
        again.shift = Some(shift);
        again.rows = vec![(2, row("v"))];
        state.apply(conn, frame(&again));
        let updates = state.take_updates_into(&mut copy);
        assert_eq!(updates.damage, Damage::Rows([1, 2].into()));
        assert_eq!(updates.shifts, [shift, shift]);
        assert_eq!(copy.as_ref(), state.screen.as_ref());
        assert_eq!(state.screen.as_ref().unwrap().text(), ["z", "w", "v"]);
        let shifted = again;

        // A cursor-only frame changes no row.
        let mut fourth = delta(&shifted, "");
        fourth.shift = None;
        fourth.rows.clear();
        fourth.cursor.col = 3;
        state.apply(conn, frame(&fourth));
        let updates = state.take_updates_into(&mut copy);
        assert!(updates.screen_changed);
        assert_eq!(updates.damage, Damage::None);
        assert_eq!(copy.as_ref(), state.screen.as_ref());

        // Damage taken without a copy leaves the copy behind: it is
        // replaced.
        let mut fifth = delta(&fourth, "");
        fifth.rows = vec![(0, row("p"))];
        let mut sixth = delta(&fifth, "");
        sixth.rows = vec![(1, row("q"))];
        state.apply(conn, frame(&fifth));
        state.take_updates();
        state.apply(conn, frame(&sixth));
        let updates = state.take_updates_into(&mut copy);
        assert_eq!(updates.damage, Damage::All);
        assert_eq!(copy.as_ref(), state.screen.as_ref());

        // A copy of another size is replaced.
        let mut other = state.screen.clone();
        other.as_mut().unwrap().rows.pop();
        let updates = state.take_updates_into(&mut other);
        assert_eq!(updates.damage, Damage::All);
        assert_eq!(other.as_ref(), state.screen.as_ref());

        // A consumer that falls behind gets the whole screen instead.
        let mut last = sixth.clone();
        for _ in 0..=MAX_SHIFTS {
            let mut next = delta(&last, "");
            next.shift = Some(shift);
            next.rows = vec![(2, row("s"))];
            state.apply(conn, frame(&next));
            last = next;
        }
        let updates = state.take_updates_into(&mut copy);
        assert_eq!(updates.damage, Damage::All);
        assert!(updates.shifts.is_empty());
        assert_eq!(copy.as_ref(), state.screen.as_ref());
        let sixth = last;

        // A full frame after a shift leaves no shift to replay.
        let mut seventh = delta(&sixth, "");
        seventh.shift = Some(shift);
        seventh.rows = vec![(2, row("u"))];
        state.apply(conn, frame(&seventh));
        state.apply(conn, frame(&full(1, seventh.rev + 1, "")));
        let updates = state.take_updates();
        assert_eq!(updates.damage, Damage::All);
        assert!(updates.shifts.is_empty());
    }

    #[test]
    fn a_gap_asks_once_for_a_full_frame_and_keeps_the_last_screen() {
        let mut state = ready();
        let conn = state.conn;
        let f1 = full(1, 1, "a");
        assert!(state.apply(conn, frame(&f1)));
        let d2 = delta(&f1, "b");
        state.apply(conn, frame(&d2));
        state.take_updates();
        // d3 is lost: d4 doesn't follow.
        let d3 = delta(&d2, "c");
        let d4 = delta(&d3, "d");
        assert!(!state.apply(conn, frame(&d4)));
        assert_eq!(text(&state), "b");
        // Deltas already in flight are dropped without asking again.
        assert!(!state.apply(conn, frame(&delta(&d4, "e"))));
        assert_eq!(drain(&mut state), vec![Request::Attach { from_offset: 0 }]);
        assert!(state.apply(conn, frame(&full(2, 7, "f"))));
        assert_eq!(text(&state), "f");
        state.apply(conn, frame(&delta(&full(2, 7, "f"), "g")));
        assert_eq!(text(&state), "g");
        assert!(state.take_updates().screen_changed);
    }

    #[test]
    fn events_of_an_old_connection_are_ignored() {
        let mut state = ready();
        let old = state.conn;
        state.disconnected(old);
        state.connected(10, "b".into(), UNNUMBERED).unwrap();
        assert!(!state.apply(old, frame(&full(1, 1, "a"))));
        assert!(!state.apply(old, Event::Effect(Effect::Bell)));
        assert!(state.screen.is_none());
    }

    #[test]
    fn find_sends_the_latest_query_and_hands_over_its_answer() {
        let mut state = ready();
        let conn = state.conn;
        let query = |id| FindQuery {
            id,
            query: "x".into(),
            ..FindQuery::default()
        };
        state.find(query(1)).unwrap();
        state.find(query(2)).unwrap();
        assert_eq!(drain(&mut state), vec![Request::Find(query(2))]);
        let found = chasm_shim_protocol::Found {
            id: 2,
            ..Default::default()
        };
        assert!(state.apply(conn, Event::Found(found.clone())));
        assert_eq!(state.take_updates().found, Some(found.clone()));
        // An answer the connection's end cut off isn't handed over.
        state.apply(conn, Event::Found(found));
        state.disconnected(conn);
        assert_eq!(state.take_updates().found, None);
    }

    #[test]
    fn clear_is_sent_once_and_needs_a_shim_that_has_it() {
        let mut state = ready();
        state.clear().unwrap();
        state.clear().unwrap();
        assert_eq!(drain(&mut state), vec![Request::Clear]);
        let mut state = State::new();
        let without = Features(OFFERED.0 & !Features::CLEAR.0);
        state.connected(10, "b".into(), without).unwrap();
        assert_eq!(
            state.clear(),
            Err(SendError::NotNegotiated(Features::CLEAR))
        );
    }

    #[test]
    fn a_command_is_sent_once_and_its_answer_told() {
        let mut state = ready();
        let wait = Duration::from_millis(5);
        state.run("ls".into(), wait).unwrap();
        assert_eq!(state.run("ls".into(), wait), Err(SendError::Busy));
        let sent = Request::Run {
            id: 1,
            command: "ls".into(),
            wait_ms: 5,
        };
        assert_eq!(drain(&mut state), vec![sent]);
        assert_eq!(state.take_updates().ran, None);
        state.apply(state.conn, Event::Ran { id: 1, typed: true });
        assert_eq!(state.take_updates().ran, Some(Ran::Typed));
        // Without an answer there is no telling, and it isn't sent again.
        state.run("pwd".into(), wait).unwrap();
        drain(&mut state);
        drop_connection(&mut state);
        assert_eq!(state.take_updates().ran, Some(Ran::Unknown));
        connect(&mut state, None);
        assert!((drain(&mut state).iter()).all(|r| !matches!(r, Request::Run { .. })));
        // One that wasn't sent wasn't typed.
        state.run("id".into(), wait).unwrap();
        drop_connection(&mut state);
        assert_eq!(state.take_updates().ran, Some(Ran::NotTyped));
    }

    #[test]
    fn find_needs_a_shim_that_has_it() {
        let mut state = State::new();
        let without = Features(OFFERED.0 & !Features::FIND.0);
        state.connected(10, "b".into(), without).unwrap();
        assert_eq!(
            state.find(FindQuery::default()),
            Err(SendError::NotNegotiated(Features::FIND))
        );
    }

    fn rows_reply(history_gen: Option<u64>) -> Event {
        Event::Rows {
            from_abs_line: 0,
            evicted_before: 0,
            rows: vec![row("h")],
            history_gen,
            links: Vec::new(),
        }
    }

    #[test]
    fn history_is_kept_only_under_the_generation_it_was_asked_in() {
        let mut state = ready();
        let conn = state.conn;
        let f1 = full(1, 1, "a");
        assert_eq!(state.get_rows(0, 1), Err(SendError::NotReady));
        state.apply(conn, frame(&f1));
        // Asks, and lets the writer send the request.
        let ask = |state: &mut State| {
            state.get_rows(0, 1).unwrap();
            assert!(matches!(drain(state)[..], [Request::GetRows { .. }]));
        };
        let pages = |state: &mut State, reply| {
            state.apply(conn, reply);
            state.take_updates().pages.len()
        };

        ask(&mut state);
        assert_eq!(state.get_rows(0, 1), Err(SendError::Busy));
        assert_eq!(pages(&mut state, rows_reply(Some(1))), 1);

        // The generation changes while the request is out: the reply is
        // dropped, and the slot stays taken until it arrives, which wakes
        // the consumer to ask again.
        ask(&mut state);
        let mut d2 = delta(&f1, "b");
        d2.history_gen = Some(2);
        state.apply(conn, frame(&d2));
        assert_eq!(state.get_rows(0, 1), Err(SendError::Busy));
        state.take_updates();
        assert!(state.apply(conn, rows_reply(Some(1))));
        assert!(state.take_updates().pages.is_empty());

        // A reply read under another generation than the screen's.
        ask(&mut state);
        assert_eq!(pages(&mut state, rows_reply(Some(1))), 0);

        // A full frame makes an outstanding request stale.
        ask(&mut state);
        state.apply(conn, frame(&full(3, 1, "c")));
        assert_eq!(pages(&mut state, rows_reply(Some(2))), 0);

        // A page not yet taken goes stale with its generation.
        ask(&mut state);
        state.apply(conn, rows_reply(Some(1)));
        let mut d = delta(&full(3, 1, "c"), "d");
        d.history_gen = Some(5);
        state.apply(conn, frame(&d));
        assert!(state.take_updates().pages.is_empty());

        // A request not yet sent is dropped, freeing the slot.
        state.get_rows(0, 1).unwrap();
        state.apply(conn, frame(&full(4, 1, "e")));
        assert!(drain(&mut state).is_empty());
        state.get_rows(0, 1).unwrap();
        drain(&mut state);
        assert_eq!(pages(&mut state, rows_reply(Some(1))), 1);

        // Unasked rows are dropped.
        assert_eq!(pages(&mut state, rows_reply(Some(1))), 0);
    }

    #[test]
    fn history_waits_for_a_new_connections_first_frame() {
        let mut state = ready();
        let conn = state.conn;
        state.apply(conn, frame(&full(1, 1, "a")));
        state.get_rows(0, 1).unwrap();
        state.apply(conn, rows_reply(Some(1)));
        state.disconnected(conn);
        assert!(state.take_updates().pages.is_empty());
        let (conn, _) = state.connected(10, "b".into(), UNNUMBERED).unwrap();
        assert_eq!(state.get_rows(0, 1), Err(SendError::NotReady));
        // A delta of the old stream is no use; the new full frame is.
        assert!(!state.apply(conn, frame(&delta(&full(1, 1, "a"), "x"))));
        assert!(drain(&mut state).is_empty(), "the shim sends it unasked");
        state.apply(conn, frame(&full(2, 1, "b")));
        assert_eq!(text(&state), "b");
        state.get_rows(0, 1).unwrap();
    }

    #[test]
    fn wakes_once_until_the_consumer_takes_updates() {
        let mut state = ready();
        state.take_updates();
        let conn = state.conn;
        let f1 = full(1, 1, "a");
        assert!(state.apply(conn, frame(&f1)));
        let d2 = delta(&f1, "b");
        assert!(!state.apply(conn, frame(&d2)));
        assert!(!state.apply(conn, frame(&delta(&d2, "c"))));
        assert_eq!(text(&state), "c");
        state.take_updates();
        assert!(state.apply(conn, Event::Effect(Effect::Bell)));

        // A reconnect before the consumer took the drop wakes it once.
        state.take_updates();
        assert!(state.disconnected(conn));
        let (_, wake) = state.connected(10, "b".into(), UNNUMBERED).unwrap();
        assert!(!wake);
    }

    #[test]
    fn ownership_is_tracked_when_negotiated() {
        let mut state = ready();
        let conn = state.conn;
        state
            .resize(Request::Resize {
                cols: 90,
                rows: 10,
                cell_width: 0,
                cell_height: 0,
            })
            .unwrap();
        drain(&mut state);
        state.apply(conn, Event::Ownership { owned: true });
        // The size is asked for again now that it applies.
        assert!(matches!(
            drain(&mut state)[..],
            [Request::Resize { cols: 90, .. }]
        ));
        assert!(matches!(
            &state.status,
            Status::Ready(Attached {
                owned: Some(true),
                ..
            })
        ));
        let mut state = State::new();
        let (conn, _) = state.connected(10, "b".into(), Features::EMPTY).unwrap();
        assert!(!state.apply(conn, Event::Ownership { owned: true }));
    }

    #[test]
    fn shift_remaps_pending_damage_and_copies_only_replaced_rows() {
        let mut state = ready();
        let conn = state.conn;
        let mut copy = None;
        let first = Frame {
            size: (4, 5),
            rows: vec![
                (0, row("aaaa")),
                (1, row("bbbb")),
                (2, row("cccc")),
                (3, row("dddd")),
                (4, row("eeee")),
            ],
            ..full(1, 1, "")
        };
        state.apply(conn, frame(&first));
        state.take_updates_into(&mut copy);

        // Single 1-line scroll: only the exposed row is in damage.
        let mut s1 = delta(&first, "");
        s1.history_len = 1;
        s1.shift = Some(chasm_shim_protocol::RowShift {
            top: 0,
            bottom: 5,
            delta: 1,
        });
        s1.rows = vec![(4, row("ffff"))];
        state.apply(conn, frame(&s1));
        let updates = state.take_updates_into(&mut copy);
        assert_eq!(updates.damage, Damage::Rows([4].into()));
        assert_eq!(updates.shifts, [s1.shift.unwrap()]);
        assert_eq!(copy.as_ref(), state.screen.as_ref());
        assert_eq!(
            copy.as_ref().unwrap().text(),
            ["bbbb", "cccc", "dddd", "eeee", "ffff"]
        );

        // A replaced row before a partial DECSTBM shift up moves with the
        // region; a row shifted out is dropped; a row outside stays put.
        let mut d2 = delta(&s1, "");
        d2.shift = None;
        d2.rows = vec![(0, row("0000")), (1, row("1111")), (3, row("3333"))];
        state.apply(conn, frame(&d2));

        let mut d3 = delta(&d2, "");
        d3.shift = Some(chasm_shim_protocol::RowShift {
            top: 1,
            bottom: 4,
            delta: 1,
        });
        d3.rows = vec![(3, row("xxxx"))];
        state.apply(conn, frame(&d3));

        let updates = state.take_updates_into(&mut copy);
        // Row 0 stayed outside, row 1 shifted out, row 3 moved to 2, row 3 exposed.
        assert_eq!(updates.damage, Damage::Rows([0, 2, 3].into()));
        assert_eq!(copy.as_ref(), state.screen.as_ref());
        assert_eq!(
            copy.as_ref().unwrap().text(),
            ["0000", "dddd", "3333", "xxxx", "ffff"]
        );

        // Scroll down inside a region: replaced row above bottom shifts down.
        let mut d4 = delta(&d3, "");
        d4.shift = None;
        d4.rows = vec![(1, row("yyyy")), (3, row("zzzz"))];
        state.apply(conn, frame(&d4));

        let mut d5 = delta(&d4, "");
        d5.shift = Some(chasm_shim_protocol::RowShift {
            top: 1,
            bottom: 4,
            delta: -1,
        });
        d5.rows = vec![(1, row("wwww"))];
        state.apply(conn, frame(&d5));

        let updates = state.take_updates_into(&mut copy);
        // Row 3 shifted out, row 1 moved to 2, row 1 exposed.
        assert_eq!(updates.damage, Damage::Rows([1, 2].into()));
        assert_eq!(copy.as_ref(), state.screen.as_ref());
        assert_eq!(
            copy.as_ref().unwrap().text(),
            ["0000", "wwww", "yyyy", "3333", "ffff"]
        );
    }
}
