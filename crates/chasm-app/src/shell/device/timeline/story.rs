//! What happened during a run, as its journal and videos tell it: what was
//! done and by whom, what went wrong, and where there is no picture and why.

use std::collections::{HashMap, HashSet};
use std::hash::{DefaultHasher, Hash as _, Hasher as _};
use std::sync::Arc;

use chasm_device_capture::Index;
use chasm_device_protocol::journal::{
    ControlCause, DeviceEntry, Entry, GapCause, Header, Kinds, LogLevel, MediaEntry, Record,
};
use chasm_device_protocol::{
    Actor, Availability, Edge, InputEvent, Orientation, Point, Power, Press, Screen, TouchPhase,
    key_without_text,
};
use gpui::SharedString;

use super::super::follow::{Deed, Deeds, MS, STILL, name_of};

pub(in crate::shell::device) const SECOND: u64 = 1000 * MS;
/// Moments kept. Of more, the least telling go.
const MAX_MOMENTS: usize = 20_000;
/// Kinds of errors told apart.
const MAX_KINDS: usize = 2000;
/// A stretch without a picture that is shorter needs no mention, if nothing
/// says that there was a reason.
const BLINK: u64 = SECOND / 4;
/// So soon before or after a gap with a reason, the lack of a picture has
/// that reason too: recording takes a moment to go on.
const NEAR: u64 = 5 * SECOND;
/// The longest that the recorder is taken to be getting ready. After that
/// whatever else is known says more.
const READY: u64 = 60 * SECOND;
/// The longest between two lines of a log that go together.
const SPELL: u64 = 4 * SECOND;
/// How long a finger rests on the screen in more than a tap.
const HELD: u64 = SECOND / 2;
/// The longest between two scrolls that are one.
const ON: u64 = SECOND;
/// The longest between the two taps of a double tap, and how far apart in the
/// device's points they are.
const TWICE: u64 = 350 * MS;
const BESIDE: f32 = 40.;

#[derive(Clone, Debug, PartialEq)]
pub(in crate::shell::device) struct Moment {
    pub t: u64,
    /// When it was over.
    pub until: u64,
    /// Its place in the journal.
    pub seq: u64,
    pub what: What,
}

#[derive(Clone, Debug, PartialEq)]
pub(in crate::shell::device) enum What {
    /// An action of an agent's, or the user's through chasmd.
    Action {
        id: u128,
        actor: Actor,
        says: SharedString,
        /// `None` while it is going on.
        done: Option<Done>,
    },
    /// Input that is part of no action.
    Input { actor: Actor, says: SharedString },
    /// The interface changed.
    Screen,
    /// The first of its kind.
    Error {
        process: SharedString,
        message: SharedString,
        times: u32,
    },
    Crash {
        process: SharedString,
        reason: SharedString,
    },
    /// Something about the device or the recording.
    Note(SharedString),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::shell::device) struct Done {
    /// What there is to say of it, if it didn't go as asked.
    pub says: Option<SharedString>,
    /// It couldn't be done, or what was expected of it didn't come.
    pub failed: bool,
    /// What it says tells of what was expected.
    pub unmet: bool,
}

impl Moment {
    /// Who did it, if it is something somebody did.
    pub fn actor(&self) -> Option<&Actor> {
        match &self.what {
            What::Action { actor, .. } | What::Input { actor, .. } => Some(actor),
            _ => None,
        }
    }

    /// The crash that it is, in words.
    pub fn crash(&self) -> Option<SharedString> {
        match &self.what {
            What::Crash { process, reason } if reason.is_empty() => {
                Some(format!("{process} crashed").into())
            }
            What::Crash { process, reason } => Some(format!("{process} crashed: {reason}").into()),
            _ => None,
        }
    }

    /// What crashed, if it is a crash.
    pub fn crashed(&self) -> Option<&SharedString> {
        match &self.what {
            What::Crash { process, .. } => Some(process),
            _ => None,
        }
    }

    pub fn is_trouble(&self) -> bool {
        matches!(self.what, What::Error { .. } | What::Crash { .. })
    }

    /// Whether it is something that was tried and failed.
    pub fn failed(&self) -> bool {
        matches!(&self.what, What::Action { done: Some(done), .. } if done.failed)
    }

    /// Whether stepping from moment to moment stops at it.
    fn is_stop(&self) -> bool {
        self.what != What::Screen
    }
}

/// A video.
#[derive(Clone, Debug)]
pub(in crate::shell::device) struct Film {
    pub file: String,
    /// The run's clock at its beginning.
    pub t0: u64,
    /// Until when its last picture was on the screen.
    pub end: u64,
    pub index: Arc<Index>,
    /// The screen it shows, a [`Screen::id`], and how the interface is
    /// turned.
    pub screen: u32,
    pub orientation: Orientation,
}

/// Why there is no picture.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(in crate::shell::device) enum Why {
    /// The greater reason comes first: it is the one told.
    Secret,
    Unsure,
    Paused,
    Off,
    Starting,
    /// The recorder hadn't looked at the device yet.
    Readying,
    Failed(SharedString),
    /// The file was deleted to keep the run within its size.
    Deleted,
    /// Nothing says why.
    Unknown,
}

/// How long after an action a crash is taken to come of it.
#[cfg(any(target_os = "macos", test))]
const SOON: u64 = 30 * SECOND;

/// The longest that a crash report is taken to be under way.
pub(super) const LATE: u64 = 120 * SECOND;

/// When a crash report says that the process died, in ms since 1970.
fn died_ms(report: &str) -> Option<u64> {
    let (_, rest) = report.split_once("\"captureTime\"")?;
    let time = rest.split('"').nth(1)?;
    let time = chrono::DateTime::parse_from_str(time, "%Y-%m-%d %H:%M:%S%.f %z").ok()?;
    time.timestamp_millis().try_into().ok()
}

impl Why {
    pub fn says(&self) -> SharedString {
        match self {
            Why::Secret => "Not recorded: a password field was in use".into(),
            Why::Unsure => "Not recorded: what was typed could have been a password".into(),
            Why::Paused => "Not recorded: recording was paused".into(),
            Why::Off => "Not recorded: the device was off".into(),
            Why::Starting => "Not recorded: the device was starting".into(),
            Why::Readying => "Not recorded: the recorder was getting ready".into(),
            Why::Failed(why) => format!("Not recorded: {why}").into(),
            Why::Deleted => "Deleted to keep the recording within its size".into(),
            Why::Unknown => "Not recorded".into(),
        }
    }

    /// Whether the picture was left out on purpose. None is shown for such
    /// a time, whatever the files have.
    pub fn is_kept_out(&self) -> bool {
        matches!(self, Why::Secret | Why::Unsure | Why::Paused)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::shell::device) struct Gap {
    pub from: u64,
    pub to: u64,
    pub why: Why,
}

/// What there is to show for a time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::shell::device) enum Place<'a> {
    /// Picture `number` of a film.
    Picture {
        film: usize,
        number: usize,
    },
    Gap(&'a Gap),
    /// Nothing is known of it.
    Nothing,
}

/// A run so far.
#[derive(Clone, Debug, Default)]
pub(in crate::shell::device) struct Story {
    pub start: u64,
    /// Until when it is known what happened.
    pub end: u64,
    /// In order of time.
    pub moments: Vec<Moment>,
    /// What was done by commands, in more detail than the moments have.
    pub deeds: Deeds,
    pub films: Vec<Film>,
    pub gaps: Vec<Gap>,
    /// The device's model, if it is known.
    pub model: String,
    /// The device's screens that were lit so far, the last one last.
    pub screens: Vec<Screen>,
    /// From when to when the app logged, lines no more than [`SPELL`] apart
    /// as one.
    pub logged: Vec<(u64, u64)>,
    pub axis: super::axis::Axis,
    /// The run's clock and the time of day, in milliseconds.
    wall: Vec<(u64, u64)>,
}

impl Story {
    pub fn is_empty(&self) -> bool {
        self.end <= self.start
    }

    /// The time of day at `t`, in milliseconds since the Unix epoch.
    pub fn wall_ms(&self, t: u64) -> u64 {
        let after = self.wall.partition_point(|(at, _)| *at <= t);
        match self.wall.get(after.saturating_sub(1)) {
            Some((at, wall)) if t >= *at => wall + (t - at) / MS,
            Some((at, wall)) => wall.saturating_sub((at - t) / MS),
            None => 0,
        }
    }

    /// The run's clock at a time of day, if what happened then is known.
    pub fn holds(&self, wall_ms: u64) -> Option<u64> {
        let timed = !self.is_empty() && !self.wall.is_empty();
        let begun = timed && wall_ms >= self.wall_ms(self.start);
        let t = self.at_wall(wall_ms);
        (begun && t <= self.end).then_some(t)
    }

    /// The run's clock at a time of day.
    pub fn at_wall(&self, wall_ms: u64) -> u64 {
        let after = self.wall.partition_point(|(_, wall)| *wall <= wall_ms);
        match self.wall.get(after.saturating_sub(1)) {
            Some((at, wall)) if wall_ms >= *wall => at + (wall_ms - wall) * MS,
            Some((at, wall)) => at.saturating_sub((wall - wall_ms) * MS),
            None => 0,
        }
    }

    /// When the process died whose crash `report` was written down at `t`:
    /// that comes seconds after what it tells of.
    pub(super) fn died(&self, t: u64, report: &str) -> u64 {
        let told = died_ms(report).map(|ms| self.at_wall(ms));
        let within = t.saturating_sub(LATE)..t;
        told.filter(|at| within.contains(at)).unwrap_or(t)
    }

    pub fn place(&self, t: u64) -> Place<'_> {
        let gap = self.gaps.partition_point(|g| g.to <= t);
        if let Some(gap) = self.gaps.get(gap).filter(|g| g.from <= t) {
            return Place::Gap(gap);
        }
        let after = self.films.partition_point(|f| f.t0 <= t);
        let Some(film) = after.checked_sub(1) else {
            return Place::Nothing;
        };
        let film_t = t - self.films[film].t0;
        match self.films[film].index.at(film_t) {
            Some(number) => Place::Picture { film, number },
            None => Place::Nothing,
        }
    }

    /// Whether anything between two times was left out on purpose.
    pub fn keeps_out(&self, a: u64, b: u64) -> bool {
        let (from, to) = (a.min(b), a.max(b));
        let mut gaps = self.gaps.iter().filter(|gap| gap.why.is_kept_out());
        gaps.any(|gap| gap.from < to && gap.to > from)
    }

    /// When the picture after or before the one at `t` appeared. A gap
    /// counts as one, and a stretch in which nothing happened is passed over.
    pub fn step(&self, t: u64, ahead: bool) -> u64 {
        let to = match self.place(t) {
            Place::Picture { film, number } => {
                let film = &self.films[film];
                let next = match ahead {
                    true => Some(number + 1),
                    // Within the picture, back is its beginning no more than
                    // the one before it.
                    false => number.checked_sub(1),
                };
                let time = next
                    .and_then(|n| film.index.time_ns(n))
                    .map(|n| film.t0 + n);
                match (time, ahead) {
                    (Some(time), _) => time,
                    (None, true) => film.end,
                    (None, false) => film.t0.saturating_sub(1),
                }
            }
            Place::Gap(gap) if ahead => gap.to,
            Place::Gap(gap) => gap.from.saturating_sub(1),
            Place::Nothing if ahead => t + SECOND,
            Place::Nothing => t.saturating_sub(SECOND),
        };
        // The gap between two may be passed over at once.
        self.axis.over(to, ahead).clamp(self.start, self.end)
    }

    /// The next moment after or before `t` that says something.
    pub fn step_moment(&self, t: u64, ahead: bool) -> Option<&Moment> {
        match ahead {
            true => {
                let after = self.moments.partition_point(|m| m.t <= t);
                self.moments[after..].iter().find(|m| m.is_stop())
            }
            false => {
                let before = self.moments.partition_point(|m| m.t < t);
                self.moments[..before].iter().rfind(|m| m.is_stop())
            }
        }
    }

    /// The last thing somebody did by `t`.
    pub fn cause(&self, t: u64) -> Option<&Moment> {
        let upto = self.moments.partition_point(|m| m.t <= t);
        self.moments[..upto].iter().rfind(|m| m.actor().is_some())
    }

    /// The crash that the action done last by `t` led to: one soon after,
    /// with nothing done in between.
    #[cfg(any(target_os = "macos", test))]
    pub fn crash_after(&self, t: u64) -> Option<SharedString> {
        let action = (self.cause(t)).filter(|m| matches!(m.what, What::Action { .. }))?;
        let after = self.moments.partition_point(|m| m.t < action.t);
        let crash = (self.moments[after..].iter())
            .take_while(|m| m.t <= action.t + SOON)
            .find(|m| matches!(m.what, What::Crash { .. }))?;
        let same = self.cause(crash.t).is_some_and(|c| c.seq == action.seq);
        same.then(|| crash.crash()).flatten()
    }

    /// The last thing an agent did by `t`, and its session.
    pub fn agent_before(&self, t: u64) -> Option<(&Moment, &str)> {
        let upto = self.moments.partition_point(|m| m.t <= t);
        (self.moments[..upto].iter().rev()).find_map(|m| match m.actor()? {
            Actor::Agent { session, .. } => Some((m, session.as_str())),
            Actor::User => None,
        })
    }

    /// The last moment by `t` that says something.
    pub fn latest(&self, t: u64) -> Option<&Moment> {
        let upto = self.moments.partition_point(|m| m.t <= t);
        self.moments[..upto].iter().rfind(|m| m.is_stop())
    }
}

/// A finger or a stretch of typing in progress.
struct Going {
    /// Its moment's place in the journal.
    seq: u64,
    t: u64,
    from: Point,
    /// It went down at the screen's lower edge, where iOS's own gesture that
    /// goes home starts.
    edge: bool,
    /// Another finger is down with it.
    pinches: bool,
    /// What was done before it, if nothing else was in between.
    after: Option<Touched>,
}

/// What the last finger that was lifted did.
#[derive(Clone)]
struct Touched {
    /// Its moment's place in the journal.
    seq: u64,
    until: u64,
    at: Point,
    actor: Actor,
    did: &'static str,
}

impl Touched {
    /// What `next`, which began at `t`, makes of it if both are one gesture to
    /// who made them. A long scroll takes several fingers' ways: each starts
    /// where the one before ran into the edge.
    fn joined(&self, t: u64, next: &Touched) -> Option<&'static str> {
        let away = (next.at.x - self.at.x).hypot(next.at.y - self.at.y);
        let since = t.saturating_sub(self.until);
        match (self.did, next.did) {
            _ if self.actor != next.actor => None,
            (SCROLLED, SCROLLED) | (SWIPED, SWIPED) if since < ON => Some(next.did),
            (TAPPED, TAPPED) if since < TWICE && away < BESIDE => Some("double-tapped"),
            _ => None,
        }
    }
}

const TAPPED: &str = "tapped";
const SCROLLED: &str = "scrolled";
const SWIPED: &str = "swiped";

/// A stretch that the journal says has no picture, or no reliable one.
struct Silence {
    from: u64,
    to: Option<u64>,
    why: Why,
}

/// Writes the story from the journal, record by record.
#[derive(Default)]
pub(super) struct Scribe {
    pub story: Story,
    instance: u32,
    fingers: HashMap<u8, Going>,
    /// Nothing but the screen changed since.
    touched: Option<Touched>,
    /// The last moment, if it is typing that goes on.
    typing: Option<u64>,
    silences: Vec<Silence>,
    /// Kinds of errors there were, and where the first is.
    errors: HashMap<u64, u64>,
    /// The videos the journal names that have no file, with their times.
    deleted: Vec<(u64, u64)>,
    /// The video being written.
    open: Option<String>,
    /// When each video ended, by file.
    ended: HashMap<String, u64>,
    pub over: bool,
}

/// A video the journal names, for the reader to find.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Named {
    pub file: String,
    pub t0: u64,
    pub screen: u32,
    pub orientation: Orientation,
}

impl Scribe {
    /// Takes in a record, and says which video began with it.
    pub fn note(&mut self, record: Record) -> Option<Named> {
        let Record {
            seq,
            t,
            kind,
            entry,
        } = record;
        if self.story.wall.is_empty() && self.story.end == 0 {
            self.story.start = t;
        }
        self.story.end = self.story.end.max(t);
        let typing = self.typing.take();
        if kind == Kinds::TREE {
            // Changes come in bursts, of which one mark tells enough.
            let same = (self.story.moments.last())
                .is_some_and(|m| m.what == What::Screen && t < m.until + SECOND);
            match self.story.moments.last_mut().filter(|_| same) {
                Some(last) => last.until = t,
                None => self.add(t, seq, What::Screen),
            }
            self.typing = typing;
            return None;
        }
        if let Some(deed) = self.story.deeds.note(t, &entry) {
            self.deed(t, seq, &deed);
        }
        match entry {
            Entry::Header(header) => {
                self.typing = typing;
                self.header(header, t);
            }
            Entry::Ended { .. } => {
                self.over = true;
                self.end_silences(t, |_| true);
            }
            Entry::Lost { .. } => self.say(t, seq, "Some of what happened here wasn't recorded"),
            Entry::Device(device) => {
                self.device(&device);
                self.power(device.power, t, Some(seq));
                if let Availability::Unavailable { why } = device.capabilities.video
                    && device.power == Power::On
                {
                    self.silence(t, Why::Failed(why.into()));
                } else {
                    self.end_silences(t, |why| matches!(why, Why::Failed(_)));
                }
            }
            Entry::Control { from, to, cause } => {
                let says = match (&from, &to, cause) {
                    (_, Some(Actor::User), _) => "You took control",
                    (_, Some(Actor::Agent { .. }), _) => "An agent took control",
                    (Some(Actor::User), None, ControlCause::Lapsed) => {
                        "Your control ended while no pane showed the device"
                    }
                    (Some(Actor::User), None, _) => "You handed control back",
                    _ => "Control was given up",
                };
                self.say(t, seq, says);
            }
            Entry::Input {
                actor,
                action,
                event,
                error,
            } => {
                if action.is_none() && error.is_none() {
                    self.input(t, seq, actor, event, typing);
                }
            }
            Entry::SecureInput { actor, action } => {
                if action.is_none() {
                    let says = "typed something private".into();
                    self.add(t, seq, What::Input { actor, says });
                }
            }
            Entry::Log(line) => {
                self.typing = typing;
                match self.story.logged.last_mut() {
                    Some(spell) if t <= spell.1 + SPELL => spell.1 = t.max(spell.1),
                    _ => self.story.logged.push((t, t)),
                }
                if line.level >= LogLevel::Error {
                    self.error(t, seq, line.process, line.message);
                }
            }
            Entry::Crash(crash) => {
                let died = self.story.died(t, &crash.report);
                let process = crash.process.into();
                let reason = crash.reason.into();
                self.add(died, seq, What::Crash { process, reason });
            }
            Entry::Media(entry) => {
                self.typing = typing;
                return self.media(t, entry);
            }
            Entry::Paused { paused } => {
                self.say(
                    t,
                    seq,
                    match paused {
                        true => "Recording was paused",
                        false => "Recording went on",
                    },
                );
                match paused {
                    true => self.silence(t, Why::Paused),
                    false => self.end_silences(t, |why| *why == Why::Paused),
                }
            }
            Entry::ActionStarted { .. }
            | Entry::Aimed { .. }
            | Entry::ActionFinished { .. }
            | Entry::Step(_) => {}
            Entry::LogsDropped { .. } | Entry::Tree(_) | Entry::Unknown => self.typing = typing,
        }
        None
    }

    fn device(&mut self, device: &DeviceEntry) {
        if !device.model.is_empty() {
            self.story.model.clone_from(&device.model);
        }
        if let Some(screen) = device.screen {
            self.story.screens.retain(|s| s.id != screen.id);
            self.story.screens.push(screen);
        }
    }

    fn header(&mut self, header: Header, t: u64) {
        self.story.wall.push((t, header.wall_ms));
        if self.instance != 0 && header.instance != self.instance {
            // The shim before it died, and its video with it.
            self.open = None;
            self.end_silences(t, |why| {
                matches!(why, Why::Secret | Why::Unsure | Why::Readying)
            });
        }
        self.instance = header.instance;
        self.device(&header.device);
        self.power(header.device.power, t, None);
        match header.paused {
            true => self.silence(t, Why::Paused),
            false => self.end_silences(t, |why| *why == Why::Paused),
        }
    }

    fn power(&mut self, power: Power, t: u64, seq: Option<u64>) {
        let why = match power {
            Power::On => None,
            Power::Booting => Some(Why::Starting),
            Power::Off | Power::ShuttingDown => Some(Why::Off),
        };
        let was = |s: &Silence| s.to.is_none() && matches!(s.why, Why::Off | Why::Starting);
        let before = (self.silences.iter())
            .rfind(|s| was(s))
            .map(|s| s.why.clone());
        if before == why {
            return;
        }
        // The shim says that the device is off until it has looked.
        let start = self.story.start;
        let unseen = |s: &&mut Silence| was(s) && s.why == Why::Off && s.from == start;
        if why.is_none()
            && let Some(first) = self.silences.iter_mut().find(unseen)
        {
            first.why = Why::Readying;
            return;
        }
        self.end_silences(t, |why| matches!(why, Why::Off | Why::Starting));
        match (&why, seq) {
            (Some(Why::Off), Some(seq)) if self.story.end > self.story.start => {
                self.say(t, seq, "The device went off");
            }
            (None, Some(seq)) => self.say(t, seq, "The device started"),
            _ => {}
        }
        if let Some(why) = why {
            self.silence(t, why);
        }
    }

    fn media(&mut self, t: u64, entry: MediaEntry) -> Option<Named> {
        match entry {
            MediaEntry::VideoStarted {
                file,
                screen,
                t0,
                orientation,
                ..
            } => {
                self.end_silences(t0, |why| {
                    let of_start = *why == Why::Readying;
                    of_start || matches!(why, Why::Secret | Why::Unsure | Why::Failed(_))
                });
                self.open = Some(file.clone());
                return Some(Named {
                    file,
                    t0,
                    screen,
                    orientation,
                });
            }
            MediaEntry::VideoEnded { file } => {
                if self.open.as_ref() == Some(&file) {
                    self.open = None;
                }
                self.ended.insert(file, t);
            }
            MediaEntry::Video(Availability::Unavailable { why }) => {
                self.open = None;
                self.silence(t, Why::Failed(why.into()));
            }
            MediaEntry::VideoGap { cause, since } => {
                let why = match cause {
                    GapCause::Secret => Why::Secret,
                    GapCause::Unknown => Why::Unsure,
                    GapCause::Starting => Why::Readying,
                };
                self.silence(since, why);
            }
            MediaEntry::Video(Availability::Available) | MediaEntry::Screenshot { .. } => {}
        }
        None
    }

    fn silence(&mut self, from: u64, why: Why) {
        let goes_on = |s: &Silence| s.to.is_none() && s.why == why;
        if !self.silences.iter().any(goes_on) {
            self.silences.push(Silence {
                from,
                to: None,
                why,
            });
        }
    }

    fn end_silences(&mut self, t: u64, which: impl Fn(&Why) -> bool) {
        for silence in &mut self.silences {
            if silence.to.is_none() && which(&silence.why) {
                silence.to = Some(t.max(silence.from));
            }
        }
    }

    fn input(&mut self, t: u64, seq: u64, actor: Actor, event: InputEvent, typing: Option<u64>) {
        let says = |scribe: &mut Self, says: SharedString| {
            let actor = actor.clone();
            scribe.add(t, seq, What::Input { actor, says });
        };
        match event {
            InputEvent::Touch {
                finger,
                phase,
                at,
                edge,
            } => match phase {
                TouchPhase::Down => {
                    // Fingers that are down together do one thing.
                    let first = self.fingers.values_mut().next().map(|first| {
                        first.pinches = true;
                        first.seq
                    });
                    let after = self.touched.take().filter(|_| first.is_none());
                    if first.is_none() {
                        says(self, "touched the screen".into());
                    }
                    let going = Going {
                        seq: first.unwrap_or(seq),
                        t,
                        from: at,
                        edge: edge == Some(Edge::Bottom),
                        pinches: first.is_some(),
                        after,
                    };
                    self.fingers.insert(finger, going);
                }
                TouchPhase::Move => {}
                TouchPhase::Up | TouchPhase::Cancel => {
                    let Some(going) = self.fingers.remove(&finger) else {
                        return;
                    };
                    let (x, y) = (at.x - going.from.x, at.y - going.from.y);
                    let did = match () {
                        () if going.pinches => "pinched",
                        () if x.hypot(y) <= STILL && t - going.t < HELD => TAPPED,
                        () if x.hypot(y) <= STILL => "held a finger on the screen",
                        () if going.edge && -y > x.abs() => "went to the home screen",
                        () if y.abs() >= x.abs() => SCROLLED,
                        () => SWIPED,
                    };
                    let mut touched = Touched {
                        seq: going.seq,
                        until: t,
                        at,
                        actor: actor.clone(),
                        did,
                    };
                    if let Some(before) = &going.after
                        && let Some(both) = before.joined(going.t, &touched)
                    {
                        self.story.moments.retain(|m| m.seq != going.seq);
                        (touched.seq, touched.did) = (before.seq, both);
                    }
                    self.change(touched.seq, t, |what| {
                        if let What::Input { says, .. } = what {
                            *says = touched.did.into();
                        }
                    });
                    self.touched = self.fingers.is_empty().then_some(touched);
                }
            },
            InputEvent::Key { usage, phase }
                if typing.is_none() && key_without_text(usage).is_some() =>
            {
                if phase == Press::Down {
                    let key = key_without_text(usage).unwrap_or_default();
                    says(self, format!("pressed {key}").into());
                }
            }
            InputEvent::Key { .. } | InputEvent::Text { .. } => match typing {
                Some(first) => {
                    self.change(first, t, |_| {});
                    self.typing = Some(first);
                }
                None => {
                    says(self, "typed".into());
                    self.typing = Some(seq);
                }
            },
            InputEvent::Button { button, phase } => {
                if phase == Press::Down {
                    says(self, format!("pressed {}", name_of(button)).into());
                }
            }
            InputEvent::Rotate { .. } => says(self, "turned the device".into()),
            InputEvent::Fold { to } => says(
                self,
                match to {
                    chasm_device_protocol::Fold::Closed => "folded the device",
                    chasm_device_protocol::Fold::Open => "unfolded the device",
                }
                .into(),
            ),
        }
    }

    /// Tells of `deed`, which changed at `t`.
    fn deed(&mut self, t: u64, seq: u64, deed: &Deed) {
        let (how, failed) = (deed.how(), deed.failed());
        let over = deed.ended.is_some() || how.is_some() || failed;
        let what = What::Action {
            id: deed.id,
            actor: deed.actor.clone(),
            says: deed.did(),
            done: over.then_some(Done {
                says: how,
                failed,
                unmet: deed.unmet(),
            }),
        };
        let is = |m: &&mut Moment| matches!(m.what, What::Action { id, .. } if id == deed.id);
        match self.story.moments.iter_mut().rev().find(is) {
            Some(moment) => (moment.until, moment.what) = (t, what),
            None => self.add(t, seq, what),
        }
    }

    fn change(&mut self, seq: u64, until: u64, f: impl FnOnce(&mut What)) {
        if let Some(moment) = self.story.moments.iter_mut().rev().find(|m| m.seq == seq) {
            moment.until = until;
            f(&mut moment.what);
        }
    }

    fn error(&mut self, t: u64, seq: u64, process: String, mut message: String) {
        let mut hasher = DefaultHasher::new();
        process.hash(&mut hasher);
        // Addresses, times and counts don't make it another error.
        for c in message.chars().filter(|c| !c.is_ascii_hexdigit()).take(400) {
            c.hash(&mut hasher);
        }
        let kind = hasher.finish();
        if let Some(&first) = self.errors.get(&kind) {
            let known = self.story.moments.iter_mut().rev().find(|m| m.seq == first);
            if let Some(What::Error { times, .. }) = known.map(|m| &mut m.what) {
                *times += 1;
            }
            return;
        }
        if self.errors.len() >= MAX_KINDS {
            return;
        }
        self.errors.insert(kind, seq);
        if message.len() > 400 {
            message.truncate(message.floor_char_boundary(400));
        }
        self.add(
            t,
            seq,
            What::Error {
                process: process.into(),
                message: message.into(),
                times: 1,
            },
        );
    }

    fn say(&mut self, t: u64, seq: u64, says: impl Into<SharedString>) {
        self.add(t, seq, What::Note(says.into()));
    }

    fn add(&mut self, t: u64, seq: u64, what: What) {
        if what != What::Screen {
            self.touched = None;
        }
        let moments = &mut self.story.moments;
        let moment = Moment {
            t,
            until: t,
            seq,
            what,
        };
        // Nearly always the last.
        let after = moments.iter().rev().take_while(|m| m.t > t).count();
        moments.insert(moments.len() - after, moment);
        if moments.len() > MAX_MOMENTS {
            // First the old marks that only say that something moved, then
            // the oldest, half as many as there may be.
            let half = moments.len() / 2;
            let mut at = 0;
            moments.retain(|m| {
                at += 1;
                at > half || m.what != What::Screen
            });
            if moments.len() > MAX_MOMENTS * 3 / 4 {
                moments.drain(..MAX_MOMENTS / 4);
            }
        }
    }

    /// The video being written now.
    pub fn open_film(&self) -> Option<&str> {
        self.open.as_deref()
    }

    /// The video named `file` isn't there.
    pub fn film_is_gone(&mut self, named: &Named) {
        self.story.films.retain(|f| f.file != named.file);
        let end = self.ended.get(&named.file).copied().unwrap_or(named.t0);
        self.deleted.push((named.t0, end));
    }

    /// Puts a video's index in place of the one before it.
    pub fn film(&mut self, named: &Named, index: Arc<Index>) {
        let end = named.t0 + index.end_ns();
        let film = Film {
            file: named.file.clone(),
            t0: named.t0,
            end,
            index,
            screen: named.screen,
            orientation: named.orientation,
        };
        let films = &mut self.story.films;
        match films.iter_mut().find(|f| f.file == film.file) {
            Some(known) => *known = film,
            None => {
                let at = films.partition_point(|f| f.t0 <= film.t0);
                films.insert(at, film);
            }
        }
    }

    /// Finds where there are pictures and where none, up to `now`, of which
    /// all is known.
    pub fn settle(&mut self, now: u64) {
        let open = self.open.clone();
        let story = &mut self.story;
        story.end = story.end.max(now);
        if let Some(film) = story
            .films
            .iter_mut()
            .find(|f| Some(&f.file) == open.as_ref())
        {
            // Its last picture is still on the screen.
            film.end = film.end.max(now);
        }
        // A video whose next one has begun shows nothing from there on.
        let starts: Vec<u64> = story.films.iter().skip(1).map(|f| f.t0).collect();
        for (film, next) in story.films.iter_mut().zip(starts) {
            film.end = film.end.min(next);
        }
        let end = story.end;
        let mut holes = Vec::new();
        let mut at = story.start;
        for film in &story.films {
            if film.t0 > at {
                holes.push((at, film.t0));
            }
            at = at.max(film.end);
        }
        if end > at {
            holes.push((at, end));
        }
        let mut gaps: Vec<Gap> = Vec::new();
        let kept_out = (self.silences.iter()).filter(|s| s.why.is_kept_out());
        gaps.extend(kept_out.map(|s| Gap {
            from: s.from.max(story.start),
            to: s.to.unwrap_or(end).min(end),
            why: s.why.clone(),
        }));
        for (from, to) in holes {
            self.explain(from, to, end, &mut gaps);
        }
        self.story.gaps = tidy(gaps);
        self.story.axis = super::axis::Axis::of(&self.story);
    }

    /// Splits a stretch without a picture by its reasons.
    fn explain(&self, from: u64, to: u64, end: u64, gaps: &mut Vec<Gap>) {
        let deleted = (self.deleted.iter()).map(|(a, b)| (*a, *b, Why::Deleted));
        let reasons: Vec<(u64, u64, Why)> = (self.silences.iter())
            .map(|s| (s.from, s.to.unwrap_or(end), s.why.clone()))
            .filter(|(a, b, why)| *why != Why::Readying || b - a < READY)
            .chain(deleted)
            .filter(|(a, b, _)| *a < to && *b > from)
            .collect();
        let mut cuts: Vec<u64> = (reasons.iter())
            .flat_map(|(a, b, _)| [*a, *b])
            .filter(|t| *t > from && *t < to)
            .chain([from, to])
            .collect();
        cuts.sort_unstable();
        cuts.dedup();
        for pair in cuts.windows(2) {
            let (a, b) = (pair[0], pair[1]);
            let why = (reasons.iter())
                .filter(|(from, to, _)| *from <= a && *to >= b)
                .map(|(_, _, why)| why)
                .min();
            gaps.push(Gap {
                from: a,
                to: b,
                why: why.cloned().unwrap_or(Why::Unknown),
            });
        }
    }
}

/// Orders gaps, lets the greater reason win where two overlap, and joins
/// what belongs together.
fn tidy(gaps: Vec<Gap>) -> Vec<Gap> {
    let cuts: HashSet<u64> = gaps.iter().flat_map(|g| [g.from, g.to]).collect();
    let mut cuts: Vec<u64> = cuts.into_iter().collect();
    cuts.sort_unstable();
    let mut gaps = gaps;
    gaps.retain(|g| g.from < g.to);
    gaps.sort_unstable_by_key(|g| g.from);
    let mut tidy: Vec<Gap> = Vec::new();
    let mut active: Vec<&Gap> = Vec::new();
    let mut coming = gaps.iter().peekable();
    for pair in cuts.windows(2) {
        let (from, to) = (pair[0], pair[1]);
        while let Some(gap) = coming.next_if(|g| g.from <= from) {
            active.push(gap);
        }
        active.retain(|g| g.to > from);
        let Some(why) = active.iter().map(|g| &g.why).min() else {
            continue;
        };
        match tidy.last_mut() {
            Some(last) if last.to == from && last.why == *why => last.to = to,
            _ => tidy.push(Gap {
                from,
                to,
                why: why.clone(),
            }),
        }
    }
    // What has no reason of its own gets that of the gap it touches.
    let mut n = 0;
    while n < tidy.len() {
        let short = tidy[n].to - tidy[n].from < NEAR;
        if tidy[n].why == Why::Unknown && short {
            let before = n.checked_sub(1).filter(|b| tidy[*b].to == tidy[n].from);
            let after = Some(n + 1).filter(|a| tidy.get(*a).is_some_and(|g| g.from == tidy[n].to));
            if let Some(before) = before {
                tidy[before].to = tidy[n].to;
                tidy.remove(n);
                continue;
            } else if let Some(after) = after {
                tidy[after].from = tidy[n].from;
                tidy.remove(n);
                continue;
            } else if tidy[n].to - tidy[n].from < BLINK {
                tidy.remove(n);
                continue;
            }
        }
        n += 1;
    }
    tidy
}

#[cfg(test)]
pub(super) mod tests {
    use std::path::Path;

    use chasm_device_protocol::journal::{ActionNote, Crash, DeviceEntry, LogLine};
    use chasm_device_protocol::{ActionResult, Capabilities, Delivered, Selector, Stop, Target};

    use super::*;

    pub fn on() -> DeviceEntry {
        DeviceEntry {
            power: Power::On,
            capabilities: Capabilities {
                video: Availability::Available,
                ..Capabilities::default()
            },
            ..DeviceEntry::default()
        }
    }

    pub fn header() -> Entry {
        Entry::Header(Header {
            format: 1,
            device_id: "d".into(),
            run_id: "r".into(),
            instance: 1,
            build_id: String::new(),
            wall_ms: 1_700_000_000_000,
            boot_uuid: String::new(),
            control: None,
            device: on(),
            paused: false,
        })
    }

    pub fn agent() -> Actor {
        Actor::Agent {
            session: "s".into(),
            turn: Some("1.2".into()),
        }
    }

    /// Writes a story of `entries` at so many seconds, the videos among
    /// them with ten pictures a second.
    pub fn told(entries: Vec<(f64, Entry)>, now: f64) -> Scribe {
        let at = |s: f64| (s * SECOND as f64) as u64;
        let mut scribe = Scribe::default();
        let mut films = Vec::new();
        for (seq, (t, entry)) in entries.into_iter().enumerate() {
            let ended = match &entry {
                Entry::Media(MediaEntry::VideoEnded { file }) => Some((file.clone(), at(t))),
                _ => None,
            };
            films.extend(
                scribe
                    .note(Record::new(seq as u64 + 1, at(t), entry))
                    .map(|n| (n, None)),
            );
            if let Some((file, t)) = ended {
                let film = films.iter_mut().find(|(n, _)| n.file == file);
                film.unwrap().1 = Some(t);
            }
        }
        for (named, end) in films {
            let end = end.unwrap_or(named.t0 + SECOND) - named.t0;
            let times: Vec<u64> = (0..end / (SECOND / 10)).map(|n| n * SECOND / 10).collect();
            let index = Index::pretend(Path::new(&named.file), &times, end);
            scribe.film(&named, Arc::new(index));
        }
        scribe.settle(at(now));
        scribe
    }

    /// A run whose one video has `pictures`, at these seconds.
    pub fn story_of(pictures: &[f64], entries: Vec<(f64, Entry)>, end: f64) -> Story {
        let mut all = vec![(0., header()), (0., started("a", 0.))];
        all.extend(entries);
        let mut scribe = told(all, end);
        let ns = |s: f64| (s * SECOND as f64) as u64;
        let times: Vec<u64> = pictures.iter().map(|s| ns(*s)).collect();
        let named = Named {
            file: "a".into(),
            t0: 0,
            screen: 0,
            orientation: Default::default(),
        };
        let index = Index::pretend(Path::new("a"), &times, ns(end));
        scribe.film(&named, Arc::new(index));
        scribe.settle(ns(end));
        scribe.story
    }

    pub fn started(file: &str, t0: f64) -> Entry {
        Entry::Media(MediaEntry::VideoStarted {
            file: file.into(),
            screen: 0,
            t0: (t0 * SECOND as f64) as u64,
            width: 1206,
            height: 2622,
            orientation: Default::default(),
        })
    }

    pub fn ended(file: &str) -> Entry {
        Entry::Media(MediaEntry::VideoEnded { file: file.into() })
    }

    fn gaps(story: &Story) -> Vec<(u64, u64, Why)> {
        let tenth = |t: u64| t / (SECOND / 10);
        (story.gaps.iter())
            .map(|g| (tenth(g.from), tenth(g.to), g.why.clone()))
            .collect()
    }

    #[test]
    fn what_was_left_out_is_a_gap_whatever_the_files_have() {
        let secret = |since: f64| {
            Entry::Media(MediaEntry::VideoGap {
                cause: GapCause::Secret,
                since: (since * SECOND as f64) as u64,
            })
        };
        let scribe = told(
            vec![
                (1., header()),
                (1.1, started("a", 1.)),
                // The file goes on for longer than the secret was away.
                (10., ended("a")),
                (10., secret(8.)),
                (20.5, started("b", 20.)),
                (30., Entry::Paused { paused: true }),
                (30.1, ended("b")),
                (40., Entry::Paused { paused: false }),
                (41., started("c", 41.)),
            ],
            60.,
        );
        let story = &scribe.story;
        assert_eq!(
            gaps(story),
            [(80, 200, Why::Secret), (300, 410, Why::Paused)]
        );
        for t in [8, 9, 15, 19] {
            assert!(matches!(story.place(t * SECOND), Place::Gap(g) if g.why == Why::Secret));
        }
        assert_eq!(
            story.place(8 * SECOND - 1),
            Place::Picture {
                film: 0,
                number: 69
            }
        );
        // The last picture of the file being written is still there.
        assert!(matches!(
            story.place(59 * SECOND),
            Place::Picture { film: 2, .. }
        ));
    }

    #[test]
    fn steps_go_picture_by_picture_and_over_gaps() {
        let scribe = told(
            vec![
                (0., header()),
                (0., started("a", 0.)),
                (1., ended("a")),
                (3., started("b", 3.)),
                (4., ended("b")),
            ],
            4.,
        );
        let story = &scribe.story;
        let tenth = SECOND / 10;
        let near = |t: u64, tenths: u64| t.abs_diff(tenths * tenth) < MS;
        assert!(near(story.step(5 * tenth + MS, true), 6));
        assert!(near(story.step(5 * tenth + MS, false), 4));
        // Over the end into the gap, and out of it.
        let gap = story.step(9 * tenth + MS, true);
        assert!(matches!(story.place(gap), Place::Gap(_)), "{gap}");
        let next = story.step(gap, true);
        assert_eq!(story.place(next), Place::Picture { film: 1, number: 0 });
        let back = story.step(next, false);
        assert!(matches!(story.place(back), Place::Gap(_)));
        assert!(matches!(
            story.place(story.step(back, false)),
            Place::Picture { film: 0, number: 9 }
        ));
    }

    #[test]
    fn a_film_without_its_file_and_a_shim_that_died_are_told_apart() {
        let mut scribe = told(
            vec![
                (0., header()),
                (0., started("a", 0.)),
                (10., ended("a")),
                (10., started("b", 10.)),
                (
                    50.,
                    Entry::Header(Header {
                        instance: 2,
                        ..match header() {
                            Entry::Header(h) => h,
                            _ => unreachable!(),
                        }
                    }),
                ),
                (50., started("c", 50.)),
            ],
            60.,
        );
        let gone = Named {
            file: "a".into(),
            t0: 0,
            screen: 0,
            orientation: Default::default(),
        };
        scribe.film_is_gone(&gone);
        scribe.settle(60 * SECOND);
        // Of `b` only what was written is there: one second.
        assert_eq!(
            gaps(&scribe.story),
            [(0, 100, Why::Deleted), (110, 500, Why::Unknown)]
        );
    }

    #[test]
    fn trouble_leads_to_what_was_done_before_it() {
        let tap = Entry::ActionStarted {
            id: 7,
            actor: agent(),
            action: ActionNote::Tap {
                target: Some(Target::Match(Selector::text("Sign in"))),
            },
            step: None,
        };
        let touch = |phase| Entry::Input {
            actor: Actor::User,
            action: None,
            event: InputEvent::Touch {
                finger: 0,
                phase,
                at: Point::new(5., 5.),
                edge: None,
            },
            error: None,
        };
        let scribe = told(
            vec![
                (0., header()),
                (1., touch(TouchPhase::Down)),
                (1.1, touch(TouchPhase::Up)),
                (2., tap),
                (2.5, error(20)),
                (2.6, error(31)),
                (
                    3.,
                    Entry::ActionFinished {
                        id: 7,
                        result: Box::new(ActionResult::stopped(Stop::Settled, Delivered::All)),
                    },
                ),
                (
                    4.,
                    Entry::Crash(Crash {
                        process: "App".into(),
                        reason: "SIGABRT".into(),
                        ..Crash::default()
                    }),
                ),
            ],
            5.,
        );
        let story = &scribe.story;
        let says: Vec<_> = (story.moments.iter())
            .map(|m| match &m.what {
                What::Action { says, done, .. } => format!("{says} {}", done.is_some()),
                What::Input { says, .. } => says.to_string(),
                What::Error { times, .. } => format!("error {times}"),
                other => format!("{other:?}").chars().take(5).collect(),
            })
            .collect();
        assert_eq!(
            says,
            ["tapped", "tapped “Sign in” true", "error 2", "Crash"]
        );
        let crash = story.moments.last().unwrap();
        let cause = story.cause(crash.t).unwrap();
        assert!(matches!(cause.what, What::Action { id: 7, .. }));
        assert_eq!(cause.actor(), Some(&agent()));
        assert_eq!(story.wall_ms(4 * SECOND), 1_700_000_004_000);
        assert_eq!(story.at_wall(1_700_000_004_000), 4 * SECOND);
        assert_eq!(story.step_moment(crash.t, false).unwrap().seq, 5);
        assert_eq!(
            story.crash_after(3 * SECOND).as_deref(),
            Some("App crashed: SIGABRT")
        );
        // By then the user's touch was the last thing done.
        assert_eq!(story.crash_after(3 * SECOND / 2), None);
    }

    fn error(n: u32) -> Entry {
        Entry::Log(LogLine {
            level: LogLevel::Error,
            process: "App".into(),
            message: format!("no token after {n} ms"),
            ..LogLine::default()
        })
    }
}
