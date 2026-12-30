//! Looking at a device and acting on it for whoever runs `chasm device`:
//! one request, one answer that says what changed, why it stopped and what
//! to do next.
//!
//! An answer never suggests to repeat what may have reached the device.
//! What the shim says of an action decides that ([`verdict`]), and where
//! nothing was sent the answer is [`DeviceOutcome::NotDone`].
//!
//! What a session was last shown is kept with the run ([`Shown`]): changes
//! are told against it, and its references are what it saw. An element that
//! became another one since is refused by the shim, which compares it.

use std::collections::{HashMap, VecDeque};
use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use chasm_device_probe::EXACT_LINES;
use chasm_device_protocol::journal::{Crash, Cursor, Entry, Kinds};
use chasm_device_protocol::{
    Act, Action, ActionResult, Actor, Button, Delivered, Doing, Edge, ElementRef, Expectation,
    Expected, Fold, Mods, Orientation, Outside, Point, Refusal, Selector, Side, Step, StepPart,
    Stop, Target, Typed, UiTree, key_without_text,
};
use chasm_protocol::{
    DeviceExpect, DeviceExpected, DeviceInput, DeviceInspection, DeviceLogLine, DeviceLogs,
    DeviceOutcome, DevicePart, DevicePicture, DeviceProblem, DeviceReport, DeviceSide, DeviceTurn,
    DeviceVerb, SourceCertainty, WorktreeRef,
};

use super::core::{Core, lock};
use super::hold::{Barred, Holder, Permit, THEIRS, session_of};
use super::probe::Launch;
use super::runs::{self, Answer, NoAnswer, Run};
use super::screen::{self, Found, Said, Screen, plain};
use super::scrub::Scrub;
use super::sim::DeviceDriver;
use super::slim::Profile;
use chasm_protocol::DevicePlatform;

/// How long an action waits for its turn at the device.
const TURN: Duration = Duration::from_secs(10);
/// Between two tries to get it.
const TRY: Duration = Duration::from_millis(50);
/// How far `scroll --until` goes.
const SCROLLS: u32 = 25;
/// Between looks for what is expected, and before the one that shows whether
/// it stays.
const LOOKS: Duration = Duration::from_millis(80);
/// How long a menu may take to fold back.
const CLOSING: Duration = Duration::from_secs(2);
/// Between looks for something new.
const NEWS: Duration = Duration::from_millis(250);
const SCROLLING: Duration = Duration::from_secs(90);
/// How long after an app's end the system may take to report its crash.
const CRASH_REPORT: Duration = Duration::from_secs(12);
/// Errors in an answer.
const ERRORS: usize = 5;
const ERROR_TEXT: usize = 240;
const LOG_TEXT: usize = 400;
const SOURCE_TEXT: usize = 200;
/// The most that a step says of what it is about.
const STEP_TEXT: usize = 80;
/// From when on a tap is one that holds.
const HOLD_MS: u32 = 300;
/// Places told of one element.
const SOURCES: usize = 8;
/// Uses told of one view.
const USES: usize = 5;
const MAX_LOG_LINES: u32 = 1000;
/// Elements a session's references are kept of.
const REFS: usize = 5000;

/// What was shown of a run's device, by session, and who acts on it.
#[derive(Default)]
pub(super) struct Shown {
    to: Mutex<HashMap<String, Seen>>,
    /// Held through an action, so that agents of one worktree and parallel
    /// calls of one agent take turns.
    acting: Mutex<()>,
    /// What was typed as a secret on the device.
    secrets: Mutex<VecDeque<String>>,
}

impl Shown {
    /// Takes what was typed as a secret out of what is told. The shim hides
    /// it in values, but an element's label is part of its reference.
    fn scrub(&self) -> Scrub {
        Scrub::new(lock(&self.secrets).iter().cloned())
    }
}

#[derive(Default)]
struct Seen {
    tree: UiTree,
    screen: Option<Screen>,
    refs: HashMap<u64, ElementRef>,
    /// The journal's end as its last action began.
    since: Option<u64>,
    /// [`Run::user_came`] by then.
    user_came: u64,
    /// Crashes from this record on weren't told.
    crashes: Option<u64>,
}

impl Seen {
    /// Keeps references of before, for what is gone to be refused with what
    /// it was.
    fn keep(&mut self, old: HashMap<u64, ElementRef>) {
        for (id, element) in old {
            if self.refs.len() < REFS {
                self.refs.entry(id).or_insert(element);
            }
        }
    }
}

/// Who asks for what.
pub(super) struct Asked<'a> {
    pub worktree: &'a WorktreeRef,
    pub actor: Actor,
    pub verb: &'a DeviceVerb,
    /// Apps are launched so that they tell where their views come from.
    pub probe: bool,
    /// Set once nobody waits for the answer.
    pub gone: &'a AtomicBool,
}

pub(super) fn report(
    outcome: DeviceOutcome,
    message: impl Into<String>,
    next: impl Into<String>,
) -> DeviceReport {
    DeviceReport {
        outcome,
        message: message.into(),
        next: next.into(),
        expected: None,
        errors: Vec::new(),
        changes: None,
        screen: None,
        logs: None,
        picture: None,
        sources: Vec::new(),
        inspection: None,
    }
}

/// How an agent has the views of an app that Chasm didn't launch linked to
/// code.
fn relaunch(found: &DeviceInspection) -> String {
    match &found.app {
        Some(app) if found.outside => format!("Launch it with `chasm device launch {app}`"),
        _ => String::new(),
    }
}

fn not_done(message: impl Into<String>, next: impl Into<String>) -> DeviceReport {
    report(DeviceOutcome::NotDone, message, next)
}

pub(super) fn unusable(p: DeviceProblem) -> DeviceReport {
    report(DeviceOutcome::NoDevice, p.message, p.hint)
}

/// What the log never has.
const UNLOGGED: &str = "Debug messages aren't kept, and what an app prints is only if \
                        `chasm device launch` started it";

const LOOK: &str = "Look before you repeat it: it may have landed. `chasm device look`";

/// The answer to an agent that may not act.
fn barred(by: Barred) -> Box<DeviceReport> {
    let outcome = by.outcome();
    let DeviceProblem { message, hint, .. } = by.into();
    let mut first = message.chars();
    let capital = first.next().map(|c| c.to_ascii_uppercase());
    let message: String = capital.into_iter().chain(first).chain(['.']).collect();
    Box::new(report(outcome, message, hint))
}

pub(super) fn run(core: &Arc<Core>, asked: &Asked<'_>) -> DeviceReport {
    if let DeviceVerb::Ask { why } = asked.verb {
        return core
            .ask_control(asked.worktree, &asked.actor, &plain(why, 200))
            .unwrap_or_else(unusable);
    }
    core.driving(
        &asked.worktree.path,
        session_of(&asked.actor),
        |device, run, udid| {
            let driver = Driver {
                device,
                core,
                run,
                udid,
                actor: &asked.actor,
                worktree: Path::new(&asked.worktree.path),
                probe: asked.probe,
                gone: asked.gone,
                step: ulid::Ulid::generate().0,
            };
            let mut report = match asked.verb {
                DeviceVerb::Look { of, all, source } => {
                    let mut report = driver.look(of.as_deref(), *all, *source);
                    driver.tell_crash(&mut report, driver.crash());
                    report
                }
                DeviceVerb::Source { of } => driver.source(of),
                DeviceVerb::Inspect {} => driver.inspect(),
                DeviceVerb::Screenshot {} => driver.screenshot(),
                DeviceVerb::Logs { since, find, lines } => {
                    driver.logs(*since, find.as_deref(), (*lines).min(MAX_LOG_LINES))
                }
                DeviceVerb::Act {
                    input,
                    expect,
                    limit_ms,
                } => driver.act(input, expect.as_ref(), *limit_ms),
                DeviceVerb::Ask { .. } => unreachable!("answered above"),
            };
            hide(&run.shown.scrub(), &mut report);
            report
        },
    )
    .unwrap_or_else(unusable)
}

struct Driver<'a> {
    device: &'a dyn DeviceDriver,
    core: &'a Arc<Core>,
    run: &'a Arc<Run>,
    udid: &'a str,
    actor: &'a Actor,
    worktree: &'a Path,
    probe: bool,
    gone: &'a AtomicBool,
    /// What people follow the command by.
    step: u128,
}

/// An answer that ends the request early.
type Early<T> = Result<T, Box<DeviceReport>>;

impl Driver<'_> {
    fn holder(&self) -> String {
        match self.actor {
            Actor::User => "user".to_owned(),
            Actor::Agent { session, .. } => session.clone(),
        }
    }

    fn seen<T>(&self, f: impl FnOnce(&mut Seen) -> T) -> T {
        f(lock(&self.run.shown.to).entry(self.holder()).or_default())
    }

    /// Whether the user had the device since the session last saw it. It is
    /// told once.
    fn user_was_here(&self) -> bool {
        let came = self.run.user_came();
        self.seen(|seen| {
            let before = std::mem::replace(&mut seen.user_came, came);
            seen.screen.is_some() && before != came && *self.actor != Actor::User
        })
    }

    fn size(&self) -> [i32; 2] {
        let state = self.run.state().unwrap_or_default();
        screen::size(state.screen.as_ref())
    }

    fn limit(limit_ms: Option<u32>) -> u32 {
        (limit_ms.unwrap_or(Act::DEFAULT_LIMIT_MS)).min(Act::MAX_LIMIT_MS)
    }

    // Looking

    /// A text of the device's to be told, cut to `max` characters.
    fn plain(&self, text: &str, max: usize) -> String {
        self.run.shown.scrub().plain(text, max)
    }

    fn brief(&self, tree: &UiTree) -> Screen {
        Screen::brief(&self.run.shown.scrub().tree(tree), self.size())
    }

    fn whole(&self, tree: &UiTree, of: Option<usize>) -> Screen {
        Screen::whole(&self.run.shown.scrub().tree(tree), self.size(), of)
    }

    /// The screen as it is once no menu folds back any more, during which
    /// buttons that a person sees are missing.
    fn tree(&self, offscreen: bool) -> Early<UiTree> {
        let until = Instant::now() + CLOSING;
        loop {
            let tree = self.tree_now(offscreen)?;
            if !tree.closing || Instant::now() >= until || self.gone.load(Ordering::SeqCst) {
                return Ok(tree);
            }
            thread::sleep(LOOKS);
        }
    }

    fn tree_now(&self, offscreen: bool) -> Early<UiTree> {
        self.run.tree(offscreen).map_err(|why| {
            let picture = "`chasm device screenshot` may still show it";
            Box::new(not_done(
                format!(
                    "The screen can't be read: {}.",
                    self.plain(&why, ERROR_TEXT)
                ),
                picture,
            ))
        })
    }

    /// Notes that the session was shown `tree`. What is `untold` of an
    /// element, by its ID, leaves what it was known as before.
    fn showed(&self, tree: UiTree, screen: Screen, untold: impl Fn(u64) -> bool) {
        self.seen(|seen| {
            let old = std::mem::take(&mut seen.refs);
            seen.refs = (tree.nodes.iter())
                .map(|n| {
                    let id = n.element.id;
                    let kept = old.get(&id).filter(|_| untold(id));
                    (id, kept.unwrap_or(&n.element).clone())
                })
                .collect();
            seen.keep(old);
            seen.tree = tree;
            seen.screen = Some(screen);
        });
    }

    /// Adds the screen to a report about something that wasn't done: only
    /// what is new of it, if anything is.
    fn with_screen(&self, mut report: DeviceReport) -> DeviceReport {
        if let Ok(tree) = self.tree(false) {
            self.tell_screen(&mut report, tree, false);
        }
        report
    }

    /// Adds to a report what the session doesn't know of the screen: how it
    /// changed, or all of it if it is another one or `whole` is asked for.
    fn tell_screen(&self, answer: &mut DeviceReport, tree: UiTree, whole: bool) {
        let screen = self.brief(&tree);
        let before = self.seen(|seen| seen.screen.take());
        match before.filter(|_| !whole).and_then(|b| screen.since(&b)) {
            Some(changes) => answer.changes = Some(changes),
            None => answer.screen = Some(screen.show()),
        }
        // One that became another where the list of changes was cut keeps
        // what it was, for the shim to refuse.
        let cut = (answer.changes.as_ref()).is_some_and(|c| c.more > 0);
        let told: Vec<u64> = (answer.changes.iter())
            .flat_map(|c| c.added.iter().chain(&c.changed))
            .filter_map(|e| screen::reference(&e.id))
            .collect();
        self.showed(tree, screen, |id| cut && !told.contains(&id));
    }

    fn look(&self, of: Option<&str>, all: bool, source: bool) -> DeviceReport {
        let tree = match self.tree(all) {
            Ok(tree) => tree,
            Err(early) => return *early,
        };
        let brief = self.brief(&tree);
        let mut answer = report(DeviceOutcome::Done, "", "");
        let mut shown = match of {
            None if all => self.whole(&tree, None).show(),
            None => brief.show(),
            Some(of) => {
                let found = match screen::reference(of) {
                    Some(id) => tree.nodes.iter().position(|n| n.element.id == id),
                    None => match screen::find(&tree, &brief, of) {
                        Found::One(at) => Some(at),
                        Found::Maybe(near) => return self.choose(of, near),
                        Found::Nothing => None,
                    },
                };
                let Some(at) = found else {
                    let none = format!("Nothing on the screen is {}.", quoted(of));
                    return self.with_screen(not_done(none, "Name one of these"));
                };
                self.whole(&tree, Some(at)).show()
            }
        };
        if tree.truncated {
            answer.message =
                "The screen has more elements than can be read; some are missing.".into();
        } else if brief.elements.is_empty() && of.is_none() {
            answer.message = "Nothing on the screen can be read.".into();
            answer.next = "See it with `chasm device screenshot`".into();
        }
        if self.user_was_here() {
            let was = "The user used the device since you last saw it.";
            answer.message = format!("{was} {}", answer.message).trim().to_owned();
        }
        if source {
            let mut found = self.inspection(&tree);
            for element in &mut shown.elements {
                let part = part_at(&found, element.frame.map(|v| v as f32));
                element.source = part
                    .and_then(|p| found.parts[p].source.clone())
                    .map(Box::new);
            }
            found.notes.insert(0, std::mem::take(&mut answer.message));
            found.notes.retain(|n| !n.is_empty());
            answer.message = found.notes.join(" ");
            if answer.next.is_empty() {
                answer.next = relaunch(&found);
            }
        }
        answer.screen = Some(shown);
        if all {
            // What is outside the screen isn't there in later trees and
            // would be told as gone.
            if let Ok(now) = self.tree(false) {
                let brief = self.brief(&now);
                self.showed(now, brief, |_| false);
                self.seen(|seen| {
                    for n in tree.nodes {
                        seen.refs.entry(n.element.id).or_insert(n.element);
                    }
                });
            }
        } else {
            self.showed(tree, brief, |_| false);
        }
        answer
    }

    fn choose(&self, asked: &str, near: Vec<chasm_protocol::DeviceElement>) -> DeviceReport {
        let mut answer = not_done(
            format!(
                "Several elements may be {}, or none exactly is.",
                quoted(asked)
            ),
            "Nothing was touched. Name one of these by its reference",
        );
        // The references are of a tree not shown before.
        if let Ok(tree) = self.tree(false) {
            self.seen(|seen| {
                for n in tree.nodes {
                    if near
                        .iter()
                        .any(|e| screen::reference(&e.id) == Some(n.element.id))
                    {
                        seen.refs.insert(n.element.id, n.element);
                    }
                }
            });
        }
        answer.screen = Some(chasm_protocol::DeviceScreen {
            size: self.size(),
            elements: near,
            ..Default::default()
        });
        answer
    }

    /// The front app's views with their sources. The app isn't touched.
    fn inspection(&self, tree: &UiTree) -> DeviceInspection {
        DeviceInspection {
            size: self.size(),
            ..inspect(
                self.core,
                self.device,
                self.worktree,
                self.udid,
                tree,
                &self.run.shown.scrub(),
                self.probe,
            )
        }
    }

    fn inspect(&self) -> DeviceReport {
        // What the device tells only adds to it.
        let tree = self.run.tree(false).unwrap_or_default();
        DeviceReport {
            inspection: Some(Box::new(self.inspection(&tree))),
            ..report(DeviceOutcome::Done, "", "")
        }
    }

    /// Where what is at `of` comes from, and what it is in.
    fn source(&self, of: &str) -> DeviceReport {
        let found = || -> Early<DeviceReport> {
            let tree = self.tree(false)?;
            let (target, element) = self.aim(of)?;
            let node = (element.as_ref())
                .and_then(|e| tree.nodes.iter().find(|n| n.element.id == e.id))
                .map(|n| [n.frame.x, n.frame.y, n.frame.width, n.frame.height]);
            let inspection = self.inspection(&tree);
            let (at, frame) = match (target, node) {
                (Target::Point(at), _) => ([at.x, at.y], None),
                (_, Some([x, y, w, h])) => ([x + w / 2.0, y + h / 2.0], Some([x, y, w, h])),
                _ => {
                    let gone = format!("{} isn't on the screen anymore.", quoted(of));
                    return Ok(self.with_screen(not_done(gone, "Pick from the screen as it is")));
                }
            };
            let part = match frame {
                Some(frame) => part_at(&inspection, frame),
                None => inspection.at(at[0], at[1]),
            };
            let label = (element.and_then(|e| e.label)).filter(|label| label != of);
            let asked = match label {
                Some(label) => format!("{} ({:?})", quoted(of), self.plain(&label, 80)),
                None => quoted(of),
            };
            let (sources, known) = trace(&inspection, part, at);
            let notes = inspection.notes.join(" ");
            let next = match self.device.platform() != DevicePlatform::Ios
                || notes.contains(EXACT_LINES)
            {
                true => String::new(),
                false => EXACT_LINES.to_owned(),
            };
            if sources.is_empty() {
                let none = format!("Nothing is known of where {asked} comes from. {notes}");
                // The notes say why, and exact lines may be no help.
                return Ok(not_done(none.trim(), relaunch(&inspection)));
            }
            let said = match known {
                Known::Itself => String::new(),
                Known::Around => {
                    format!("Where {asked} itself comes from isn't known. This is what it is in.")
                }
                Known::Near => format!(
                    "Where {asked} itself comes from isn't known. This is the nearest view that is."
                ),
            };
            let exact = |p: &DevicePart| {
                let certainty = p.source.as_ref().map(|s| s.certainty);
                certainty >= Some(SourceCertainty::Near)
            };
            let next = match sources.iter().any(exact) {
                true => String::new(),
                false => next,
            };
            Ok(DeviceReport {
                sources,
                ..report(DeviceOutcome::Done, format!("{said} {notes}").trim(), next)
            })
        };
        found().unwrap_or_else(|early| *early)
    }

    fn screenshot(&self) -> DeviceReport {
        match self.run.screenshot() {
            Ok(file) => DeviceReport {
                picture: Some(DevicePicture {
                    file: file.display().to_string(),
                    size: self.size(),
                }),
                ..report(DeviceOutcome::Done, "", "")
            },
            Err(why) => not_done(
                format!(
                    "No picture could be taken: {}.",
                    self.plain(&why, ERROR_TEXT)
                ),
                "`chasm device look` reads the screen instead",
            ),
        }
    }

    fn logs(&self, since: Option<u64>, find: Option<&str>, lines: u32) -> DeviceReport {
        let from = since.or_else(|| self.seen(|seen| seen.since));
        match read_logs(self.run, from.unwrap_or(0), find, lines as usize) {
            Ok(logs) => {
                let mut answer = report(DeviceOutcome::Done, "", "");
                if logs.lines.is_empty() {
                    let since = match (since, from) {
                        (None, Some(_)) => " since your last action began",
                        (Some(1..), _) => " since then",
                        _ => "",
                    };
                    answer.message = match self.run.state().is_some_and(|s| s.paused) {
                        true => "The user paused the recording, and no log is kept.".into(),
                        false => format!("Nothing was logged{since}."),
                    };
                    if since == " since your last action began" {
                        answer.next = "`chasm device logs --since 0` shows everything".into();
                    }
                    answer.next = [answer.next.as_str(), UNLOGGED]
                        .into_iter()
                        .filter(|n| !n.is_empty())
                        .collect::<Vec<_>>()
                        .join(". ");
                }
                answer.logs = Some(logs);
                answer
            }
            Err(e) => not_done(format!("The log can't be read: {e}."), ""),
        }
    }

    // Finding

    /// The element that `asked` names. Nothing is touched if there is none.
    fn aim(&self, asked: &str) -> Early<(Target, Option<ElementRef>)> {
        self.aim_by(asked, screen::find)
    }

    fn aim_by(
        &self,
        asked: &str,
        find: impl Fn(&UiTree, &Screen, &str) -> Found,
    ) -> Early<(Target, Option<ElementRef>)> {
        if let Some(id) = screen::reference(asked) {
            return match self.seen(|seen| seen.refs.get(&id).cloned()) {
                Some(element) => Ok((Target::Element(element.clone()), Some(element))),
                None => Err(Box::new(self.with_screen(not_done(
                    format!("No element you were shown is {}.", plain(asked, 20)),
                    "Nothing was touched. Pick from the screen as it is now",
                )))),
            };
        }
        if let Some(at) = screen::point(asked) {
            let [w, h] = self.size();
            let inside = at.x >= 0.0 && at.y >= 0.0 && at.x < w as f32 && at.y < h as f32;
            return if inside {
                Ok((Target::Point(at), None))
            } else {
                Err(Box::new(not_done(
                    format!("The screen is {w} by {h} points, and that is outside it."),
                    "Nothing was touched. A picture by `chasm device screenshot` has one pixel \
                     for each point",
                )))
            };
        }
        let tree = self.tree(false)?;
        let brief = self.brief(&tree);
        match find(&tree, &brief, asked) {
            Found::One(at) => {
                let element = tree.nodes[at].element.clone();
                Ok((Target::Element(element.clone()), Some(element)))
            }
            Found::Maybe(near) => Err(Box::new(self.choose(asked, near))),
            Found::Nothing if self.is_behind(asked) => {
                let none = format!("Nothing on the screen says {}.", quoted(asked));
                let next = "Nothing was touched. It is behind what is open on the screen: \
                            close that first";
                Err(Box::new(self.with_screen(not_done(none, next))))
            }
            Found::Nothing => {
                let unseen = tree.unseen.iter().map(|u| plain(&u.why, 80)).next();
                let next = match unseen {
                    Some(why) => format!(
                        "Nothing was touched. It may be in a part of the screen that can't be \
                         read ({why}): take a `chasm device screenshot` and tap by place"
                    ),
                    None if brief.is_busy() => "Nothing was touched. The app is still loading: \
                         `chasm device wait --expect <text>`"
                        .to_owned(),
                    None => "Nothing was touched. If it is further down, \
                             `chasm device scroll down --until <text>`"
                        .to_owned(),
                };
                let none = format!("Nothing on the screen says {}.", quoted(asked));
                Err(Box::new(self.with_screen(not_done(none, next))))
            }
        }
    }

    /// Whether something that says `text` is there with something over it.
    fn is_behind(&self, text: &str) -> bool {
        let tree = self.run.tree(true).unwrap_or_default();
        self.saying(&tree, text).iter().any(|s| s.covered)
    }

    fn saying(&self, tree: &UiTree, text: &str) -> Vec<Said> {
        screen::saying(tree, &self.brief(tree), text)
    }

    /// The visible part of the element `asked` names, or of what scrolls.
    fn area(&self, asked: Option<&str>) -> Early<[f32; 4]> {
        let size = self.size();
        let Some(asked) = asked else {
            return Ok(screen::scroll_area(&self.tree(false)?, size));
        };
        if let Some(at) = screen::point(asked) {
            // Around the place, as far as the screen goes.
            let (w, h) = (
                at.x.min(size[0] as f32 - at.x),
                at.y.min(size[1] as f32 - at.y),
            );
            return Ok([at.x - w, at.y - h, w * 2.0, h * 2.0]);
        }
        let (_, element) = self.aim(asked)?;
        let tree = self.tree(false)?;
        let node = (tree.nodes.iter()).find(|n| Some(&n.element) == element.as_ref());
        let area = node.map(|n| screen::on_screen(n, size));
        area.filter(|a| a[2] >= 1.0 && a[3] >= 1.0).ok_or_else(|| {
            Box::new(self.with_screen(not_done(
                format!("{} isn't on the screen anymore.", quoted(asked)),
                "Nothing was touched. Pick from the screen as it is now",
            )))
        })
    }

    // Acting

    /// Leave for the actor to act ([`super::hold`]).
    fn permit(&self) -> Early<Permit> {
        let worktree = self.worktree.to_string_lossy();
        let permit = self.core.permit(&worktree, session_of(self.actor));
        permit.map_err(barred)
    }

    fn perform(&self, action: Action, limit_ms: u32) -> Early<ActionResult> {
        self.perform_while(action, None, limit_ms, self.gone)
    }

    fn tell_step(&self, part: StepPart) {
        self.run.note_step(Step {
            id: self.step,
            actor: self.actor.clone(),
            part,
        });
    }

    fn tell_awaited(&self, expect: &DeviceExpect) {
        let (text, gone) = match expect {
            DeviceExpect::Appears(text) => (text, false),
            DeviceExpect::Disappears(text) => (text, true),
        };
        let text = self.plain(text, STEP_TEXT);
        self.tell_step(StepPart::Awaits {
            expected: Expected { text, gone },
        });
    }

    /// What `input` does, in the words for people.
    fn doing(&self, input: &DeviceInput) -> Doing {
        let name = |asked: &str| {
            if screen::point(asked).is_some() {
                return None;
            }
            let name = match screen::reference(asked) {
                Some(id) => self.seen(|seen| {
                    let element = seen.refs.get(&id)?;
                    element.label.clone().or(element.identifier.clone())
                }),
                None => Some(asked.to_owned()),
            };
            name.map(|name| self.plain(&name, STEP_TEXT))
        };
        let on_name = |on: &Option<String>| on.as_deref().and_then(name);
        match input {
            DeviceInput::Tap { on, hold_ms } => Doing::Tap {
                on: name(on),
                hold: hold_ms.is_some_and(|ms| ms >= HOLD_MS),
            },
            DeviceInput::Type { into, .. } => Doing::Type { into: name(into) },
            DeviceInput::Press { key } => {
                let told = android_button(self.device.platform(), input).is_some()
                    || match press(key) {
                        Ok(Action::Key { usage, .. }) => key_without_text(usage).is_some(),
                        Ok(_) => true,
                        Err(_) => false,
                    };
                Doing::Press {
                    key: told.then(|| plain(key.trim(), STEP_TEXT)),
                }
            }
            DeviceInput::Scroll { to, until, .. } => Doing::Scroll {
                to: side(*to),
                until: until.as_deref().map(|text| self.plain(text, STEP_TEXT)),
            },
            DeviceInput::Swipe { to, on } => Doing::Swipe {
                to: side(*to),
                on: on_name(on),
            },
            DeviceInput::Back {} => Doing::Back {},
            DeviceInput::Rotate { .. } => Doing::Rotate {},
            DeviceInput::Fold { open } => Doing::Fold {
                to: if *open { Fold::Open } else { Fold::Closed },
            },
            DeviceInput::OpenUrl { url } => Doing::OpenUrl {
                url: self.plain(url, STEP_TEXT),
            },
            DeviceInput::Launch { bundle, .. } => {
                let app = (self.device.platform() == DevicePlatform::Ios)
                    .then(|| self.device.app(self.udid, bundle))
                    .flatten();
                let name = app.and_then(|app| Some(app.file_stem()?.to_string_lossy().into()));
                let name: String = name.unwrap_or_else(|| {
                    // The end of it is what the app is called by its makers.
                    bundle.rsplit('.').next().unwrap_or(bundle).to_owned()
                });
                Doing::Launch {
                    app: plain(&name, STEP_TEXT),
                }
            }
            DeviceInput::Wait {} => Doing::Wait {},
        }
    }

    /// As [`Self::perform`], but calls the action off once `gone` is set.
    fn perform_while(
        &self,
        action: Action,
        expect: Option<Expectation>,
        limit_ms: u32,
        gone: &AtomicBool,
    ) -> Early<ActionResult> {
        let until = Instant::now() + TURN;
        let answer = loop {
            let act = Act {
                id: ulid::Ulid::generate().0,
                actor: self.actor.clone(),
                action: action.clone(),
                expect: expect.clone(),
                limit_ms: Some(limit_ms),
                step: Some(self.step),
            };
            let answer = self.run.act(act, gone);
            // Nothing was done where it was refused, and these two pass.
            let Ok(Answer::Refused(reason @ (Refusal::Busy | Refusal::NotInControl), _)) = &answer
            else {
                break answer;
            };
            if Instant::now() >= until || gone.load(Ordering::SeqCst) {
                break answer;
            }
            thread::sleep(TRY);
            if *reason == Refusal::NotInControl {
                self.others_hold()?;
            }
        };
        let (reason, detail) = match answer {
            Ok(Answer::Acted(result)) => return Ok(*result),
            Ok(Answer::Refused(reason, detail)) => (reason, self.plain(&detail, ERROR_TEXT)),
            Ok(other) => (Refusal::Unsupported, format!("{other:?}")),
            Err(NoAnswer { sent: true, why }) => {
                let what = format!("No answer came, so what was done isn't known: {why}.");
                return Err(Box::new(report(DeviceOutcome::Unsure, what, LOOK)));
            }
            Err(NoAnswer { sent: false, why }) => {
                return Err(Box::new(report(
                    DeviceOutcome::NoDevice,
                    format!("The device can't be driven: {why}. Nothing was done."),
                    "`chasm device list` shows its state",
                )));
            }
        };
        Err(Box::new(match reason {
            Refusal::Busy => not_done(
                "Another action is still in progress, so nothing was done.",
                "Try again in a moment",
            ),
            Refusal::NotInControl => {
                self.others_hold()?;
                not_done(format!("Nothing was done: {detail}."), "Try again")
            }
            _ => not_done(
                format!("The device refused, and nothing was done: {detail}."),
                "",
            ),
        }))
    }

    /// Waits until the screen is as `ready` wants it, at most `limit_ms`,
    /// and says whether that ended it. It is one action, during which the
    /// user can take over as in any.
    fn wait_until(
        &self,
        ready: &(dyn Fn(&UiTree) -> bool + Sync),
        limit_ms: u32,
    ) -> Early<(ActionResult, bool)> {
        // The shim doesn't know what the lines of a screen show together, so
        // it is given what never comes, and called off.
        let never = Expectation::Appears(Selector {
            class: Some("chasm.never".into()),
            ..Selector::default()
        });
        let [stop, done, came] = [const { AtomicBool::new(false) }; 3];
        let result = thread::scope(|scope| {
            scope.spawn(|| {
                while !done.load(Ordering::SeqCst) {
                    let is_ready = self.run.tree(false).is_ok_and(|tree| ready(&tree));
                    came.store(is_ready, Ordering::SeqCst);
                    if is_ready || self.gone.load(Ordering::SeqCst) {
                        return stop.store(true, Ordering::SeqCst);
                    }
                    thread::sleep(LOOKS);
                }
            });
            let wait = Action::Wait { after: None };
            let result = self.perform_while(wait, Some(never), limit_ms, &stop);
            done.store(true, Ordering::SeqCst);
            result
        })?;
        // It may have ended by itself in the same moment.
        let called_off = matches!(result.stop, Stop::Cancelled);
        Ok((result, called_off && came.load(Ordering::SeqCst)))
    }

    /// Refuses if another holds the device, who took it after the action
    /// was allowed.
    fn others_hold(&self) -> Early<()> {
        match self.run.holder() {
            Holder::User => Err(barred(Barred::User)),
            Holder::Agent(by) if by != self.holder() => {
                Err(barred(self.core.barred_by(by, self.run)))
            }
            _ => Ok(()),
        }
    }

    fn act(
        &self,
        input: &DeviceInput,
        expect: Option<&DeviceExpect>,
        limit_ms: Option<u32>,
    ) -> DeviceReport {
        let _turn = lock(&self.run.shown.acting);
        let _permit = match self.permit() {
            Ok(permit) => permit,
            Err(mut early) => {
                self.tell_crash(&mut early, self.crash());
                return *early;
            }
        };
        let had = self.run.state().and_then(|s| s.control);
        let app = match input {
            DeviceInput::Launch { bundle, .. } => Some(bundle.clone()),
            _ => self.run.tree(false).ok().and_then(|tree| tree.app),
        };
        let earlier = self.crash();
        self.tell_step(StepPart::Began {
            doing: self.doing(input),
        });
        let mut done = self
            .act_now(input, expect, Self::limit(limit_ms))
            .unwrap_or_else(|early| *early);
        self.tell_step(ended(&done));
        let launched = matches!(input, DeviceInput::Launch { .. });
        if !self.app_after(&mut done, app.as_deref(), launched) {
            self.tell_crash(&mut done, earlier);
        }
        if *self.actor == Actor::User && had != Some(Actor::User) {
            // The user's command isn't the user at the device.
            self.run.release(&Actor::User);
        }
        done
    }

    /// Puts it first in the answer to an action if `app`, which was in front
    /// before it, is no more. Its end is seen at once, and what it died of
    /// is waited for. The report of a crash before the action may come only
    /// now, so one that `launched` the app led to it only if that is gone.
    /// Whether anything was told.
    fn app_after(&self, answer: &mut DeviceReport, app: Option<&str>, launched: bool) -> bool {
        use DeviceOutcome::*;
        let acted = matches!(answer.outcome, Done | Unmet | Unsure);
        let ended = app.filter(|app| {
            let front = self.seen(|seen| seen.tree.app.clone());
            // Of what came with the system nothing is known.
            acted
                && front.as_deref() != Some(app)
                && self.device.app(self.udid, app).is_some()
                && self.device.pid(self.udid, app).is_none()
        });
        let begun = Instant::now();
        let crash = loop {
            let crash = self.crash();
            let waits = ended.is_some() && begun.elapsed() < CRASH_REPORT;
            if crash.is_some() || !waits || self.gone.load(Ordering::SeqCst) {
                break crash;
            }
            thread::sleep(NEWS);
        };
        let during = |crash: &Crash| {
            let is_app = crash.bundle.is_none() || crash.bundle.as_deref() == app;
            is_app && (!launched || ended.is_some())
        };
        match (crash, ended) {
            (Some(crash), _) if acted && during(&crash) => {
                answer.outcome = Crashed;
                answer.message = self.said_of(&crash, "");
                answer.next =
                    "Where it was, and what was logged before it: `chasm device logs`".into();
                // The shim tells of it among the errors too.
                answer.errors.retain(|e| !e.contains(" crashed: "));
            }
            (None, Some(app)) => {
                answer.outcome = Crashed;
                answer.message = format!(
                    "{} quit. The system has no report of a crash.",
                    plain(app, 120)
                );
                answer.next = "What was logged before it: `chasm device logs`".into();
            }
            (None, None) => return false,
            (crash, _) => self.tell_crash(answer, crash),
        }
        true
    }

    /// The record from which on the session wasn't told of crashes. Those
    /// before it first used the device aren't its.
    fn untold_crashes(&self) -> Option<u64> {
        if let Some(from) = self.seen(|seen| seen.crashes) {
            return Some(from);
        }
        let next = self.run.next_seq().ok()?;
        self.seen(|seen| seen.crashes = Some(next));
        Some(next)
    }

    /// The last crash the session wasn't told of.
    fn crash(&self) -> Option<Crash> {
        let from = Cursor::Seq(self.untold_crashes()?);
        let mut last = None;
        let next = runs::each(&self.run.journal(), from, Kinds::CRASH, |r| {
            if let Entry::Crash(crash) = r.entry {
                last = Some(crash);
            }
        });
        let next = next.ok()?;
        self.seen(|seen| seen.crashes = Some(next));
        last
    }

    fn said_of(&self, crash: &Crash, when: &str) -> String {
        let process = plain(&crash.process, 60);
        let place = (crash.frames.first())
            .map(|frame| format!(" at {}", self.plain(frame, ERROR_TEXT)))
            .unwrap_or_default();
        match self.plain(&crash.reason, ERROR_TEXT).trim_end_matches('.') {
            "" => format!("{process} crashed{when}{place}."),
            reason => format!("{process} crashed{when}: {reason}{place}."),
        }
    }

    /// Begins an answer with a crash that came before what it is about.
    fn tell_crash(&self, answer: &mut DeviceReport, crash: Option<Crash>) {
        if let Some(crash) = crash {
            let told = self.said_of(&crash, " since your last command");
            let told = format!("{told} {}", answer.message);
            answer.message = told.trim_end().to_owned();
        }
    }

    fn act_now(
        &self,
        input: &DeviceInput,
        expect: Option<&DeviceExpect>,
        limit_ms: u32,
    ) -> Early<DeviceReport> {
        // What the agent goes by may be gone, and a place has nothing that
        // tells.
        let starts_anew = matches!(input, DeviceInput::Launch { .. } | DeviceInput::Wait {});
        if self.user_was_here() && !starts_anew {
            return Err(Box::new(self.with_screen(not_done(
                "The user used the device since you last saw it, so nothing was done.",
                "Go on from the screen as it is now",
            ))));
        }
        // What was typed is in a report only through here.
        if let DeviceInput::Type {
            text, secret: true, ..
        } = input
        {
            let mut secrets = lock(&self.run.shown.secrets);
            if !text.0.is_empty() && !secrets.contains(&text.0) {
                secrets.truncate(31);
                secrets.push_front(text.0.clone());
            }
        }
        let since = self.run.next_seq();
        // Where what ran before is still on the screen, it says nothing of
        // what comes.
        let anew = matches!(
            input,
            DeviceInput::Launch { .. } | DeviceInput::OpenUrl { .. }
        );
        let before = match expect {
            Some(expect) if !anew && *input != (DeviceInput::Wait {}) => {
                self.said_before(expect)?
            }
            _ => Vec::new(),
        };
        let mut said = String::new();
        let action = match input {
            _ if let Some(button) = android_button(self.device.platform(), input) => {
                Action::Button { button }
            }
            DeviceInput::Tap { on, hold_ms } => Action::Tap {
                target: self.aim(on)?.0,
                hold_ms: *hold_ms,
            },
            DeviceInput::Type {
                into,
                text,
                append,
                secret,
            } => Action::Type {
                target: Some(self.aim_by(into, screen::find_field)?.0),
                text: text.0.as_str().into(),
                replace: !append,
                secret: *secret,
            },
            DeviceInput::Press { key } => press(key)?,
            DeviceInput::Scroll { to, on, until } => {
                if let Some(until) = until {
                    return self.scroll_until(*to, on.as_deref(), until, limit_ms, since);
                }
                self.drag(*to, on.as_deref(), true)?
            }
            DeviceInput::Swipe { to, on } => self.drag(*to, on.as_deref(), false)?,
            DeviceInput::Back {} => {
                let tree = self.tree(false)?;
                match screen::back_button(&tree) {
                    Some(at) => Action::Tap {
                        target: Target::Element(tree.nodes[at].element.clone()),
                        hold_ms: None,
                    },
                    // A swipe would end as a tap on what is there.
                    None if tree.nodes.iter().any(|n| n.kind == "NavigationBar") => {
                        let none = "The title bar has no back button, so this is a first screen.";
                        let next = "Nothing was touched. If the app goes back by a gesture of \
                                    its own, `chasm device swipe right`";
                        return Err(Box::new(self.with_screen(not_done(none, next))));
                    }
                    None => {
                        said = "The app shows no back button, so this swiped from the left edge."
                            .into();
                        back_stroke(self.size())
                    }
                }
            }
            DeviceInput::Rotate { to } => Action::Rotate {
                to: match to {
                    DeviceTurn::Portrait => Orientation::Portrait,
                    DeviceTurn::PortraitUpsideDown => Orientation::PortraitUpsideDown,
                    DeviceTurn::LandscapeLeft => Orientation::LandscapeLeft,
                    DeviceTurn::LandscapeRight => Orientation::LandscapeRight,
                },
            },
            DeviceInput::Fold { open } => Action::Fold {
                to: if *open { Fold::Open } else { Fold::Closed },
            },
            DeviceInput::OpenUrl { url } => {
                (self.device.open_url(self.udid, url)).map_err(|e| {
                    let mut p = e.problem();
                    if p.hint.is_empty() {
                        p.hint = self.installed();
                    }
                    self.failed(&p)
                })?;
                said = format!("Opened {}.", plain(url, 120));
                let web = url.starts_with("http:") || url.starts_with("https:");
                if web && self.is_off("universal-links") {
                    said += " Universal links are off on this device, so it opens in Safari \
                             whatever the app declares.";
                }
                Action::Wait {
                    after: Some(Outside::OpenedUrl { url: url.clone() }),
                }
            }
            DeviceInput::Launch { bundle, args, env } => {
                super::check_bundle(bundle).map_err(|p| self.failed(&p))?;
                super::check_env(env).map_err(|p| self.failed(&p))?;
                let output = self.run.state().and_then(|s| s.output);
                let launch = Launch {
                    output: output.as_ref(),
                    worktree: self.worktree,
                    udid: self.udid,
                    bundle,
                    args,
                    env,
                    probe: self.probe,
                };
                let running = (self.core.probes.launch(self.device, &launch))
                    .map_err(|e| self.not_launched(bundle, &e.problem()))?;
                said = format!("Launched {bundle} (pid {}).", running.pid);
                if let Some(note) = running.note {
                    said = format!("{said} {note}");
                }
                Action::Wait {
                    after: Some(Outside::Launched {
                        bundle: bundle.clone(),
                    }),
                }
            }
            DeviceInput::Wait {} => Action::Wait { after: None },
        };
        let waits = matches!(action, Action::Wait { .. });
        let aimed = match &action {
            Action::Tap {
                target: Target::Element(e),
                ..
            }
            | Action::Type {
                target: Some(Target::Element(e)),
                ..
            } => Some(e.clone()),
            _ => None,
        };
        // What is there before it, as the tap may change it.
        let beside = (aimed.as_ref()).and_then(|e| {
            let tree = self.run.tree(false).ok()?;
            screen::at_the_same_place(&tree, e.id)
        });
        if let Ok(since) = since
            && *input != (DeviceInput::Wait {})
        {
            self.seen(|seen| seen.since = Some(since));
        }
        if let (Some(expect), DeviceInput::Wait {}) = (expect, input) {
            self.tell_awaited(expect);
        }
        let before_fold = self.run.state().and_then(|s| s.screen?.fold);
        let until = Instant::now() + Duration::from_millis(limit_ms.into());
        let mut result = self.perform(action, limit_ms)?;
        if let Some(expect) = expect {
            if *input != (DeviceInput::Wait {}) && result.stop.ran_its_course() {
                self.tell_awaited(expect);
            }
            let asked = matches!(input, DeviceInput::OpenUrl { .. });
            result = self.await_expected(expect, &before, asked, result, until)?;
        }
        if let DeviceInput::Fold { open } = input
            && result.stop.ran_its_course()
        {
            let target = if *open { Fold::Open } else { Fold::Closed };
            let now_fold = self.run.state().and_then(|s| s.screen?.fold);
            said = match (before_fold, now_fold) {
                (Some(Fold::Closed), Some(Fold::Closed)) if target == Fold::Closed => {
                    "Already folded; the outer screen is on."
                }
                (Some(Fold::Open), Some(Fold::Open)) if target == Fold::Open => {
                    "Already unfolded; the inner screen is on."
                }
                (_, Some(Fold::Closed)) if target == Fold::Closed => {
                    "Folded; the outer screen is on."
                }
                (_, Some(Fold::Open)) if target == Fold::Open => {
                    "Unfolded; the inner screen is on."
                }
                (_, Some(Fold::Closed)) => "Still on the outer screen.",
                (_, Some(Fold::Open)) => "Still on the inner screen.",
                (_, None) => "",
            }
            .to_owned();
        }
        let mut answer = verdict(&self.run.shown.scrub(), &result, waits, limit_ms);
        if let (Some(e), Stop::Stale { .. } | Stop::NotFound, Delivered::Nothing) =
            (&aimed, &result.stop, &result.delivered)
        {
            answer.message = self.what_became_of(e);
            answer.next = "Nothing was touched. Pick from the screen as it is now".into();
        }
        if let Some(beside) = beside.filter(|_| result.unanswered) {
            let beside = quoted(&self.plain(&beside, 80));
            answer.message += &format!(" {beside} is at the same place and may be over it.");
        }
        if !said.is_empty() {
            answer.message = match answer.message.as_str() {
                "Waited." | "Done." => said,
                message => format!("{said} {message}"),
            };
        }
        if let Some(what) = expect {
            answer.expected = Some(DeviceExpected {
                what: shown_expectation(what),
                held: result.met,
            });
        }
        if result.met == Some(false)
            && !before.is_empty()
            && matches!(expect, Some(DeviceExpect::Appears(_)))
        {
            answer.message += " It was on the screen before, and nothing new says it.";
        }
        let mut answer = self.with_changes(answer, &result, anew);
        let asks = self.seen(|seen| {
            let alert = &seen.tree.nodes[screen::system_asks(&seen.tree)?];
            Some(alert.element.label.clone().unwrap_or_default())
        });
        if let (Some(asks), DeviceInput::OpenUrl { .. }) = (asks, input) {
            answer.message = format!(
                "iOS asks {:?}. Nothing else can be used until that is answered.",
                self.plain(&asks, 120)
            );
            let expect = match expect {
                Some(DeviceExpect::Appears(text)) => format!(" --expect {}", quoted(text)),
                Some(DeviceExpect::Disappears(text)) => format!(" --expect-gone {}", quoted(text)),
                None => String::new(),
            };
            answer.next = format!(
                "Answer it with one of its buttons: `chasm device tap <reference>{expect}`"
            );
            if let Some(expected) = &mut answer.expected
                && expected.held != Some(true)
            {
                answer.outcome = DeviceOutcome::Unmet;
                expected.held = Some(false);
            }
        }
        Ok(answer)
    }

    /// Says that `element`, which was shown, is no more what it was.
    fn what_became_of(&self, element: &ElementRef) -> String {
        let named = |e: &ElementRef| {
            let name = e.label.as_deref().or(e.identifier.as_deref());
            name.map(|n| quoted(&self.plain(n, 80)))
        };
        let id = element.id;
        let was = match named(element) {
            Some(name) => format!("{name} (e{id})"),
            None => format!("Element e{id}"),
        };
        let tree = self.run.tree(true).unwrap_or_default();
        let now = tree.nodes.iter().find(|n| n.element.id == element.id);
        match now.and_then(|n| named(&n.element)) {
            Some(now) => format!("{was} is now {now}."),
            None => format!("{was} is gone."),
        }
    }

    /// What can be launched on the device, for one who asked for another.
    fn installed(&self) -> String {
        match &self.device.apps(self.udid)[..] {
            [] => {
                let extension = match self.device.platform() {
                    DevicePlatform::Ios => ".app",
                    DevicePlatform::Android => ".apk",
                };
                format!("No app is installed yet: `chasm device install <path to the {extension}>`")
            }
            apps => format!("Installed on it: {}", plain(&apps.join(", "), ERROR_TEXT)),
        }
    }

    fn not_launched(&self, bundle: &str, p: &DeviceProblem) -> Box<DeviceReport> {
        // Apps of the system are there without having been installed.
        if bundle.starts_with("com.apple.") || self.device.app(self.udid, bundle).is_some() {
            return self.failed(p);
        }
        let none = format!("Nothing was done: {bundle} isn't installed on the device.");
        Box::new(not_done(none, self.installed()))
    }

    /// What already says the text that is expected to appear. Waiting for
    /// it would end at once, whether or not the action works, so only what
    /// says it anew counts ([`Self::await_expected`]). Something expected to go must
    /// be there.
    fn said_before(&self, expect: &DeviceExpect) -> Early<Vec<Said>> {
        let tree = self.tree(false)?;
        let (DeviceExpect::Appears(text) | DeviceExpect::Disappears(text)) = expect;
        let before = self.saying(&tree, text);
        if before.is_empty() && matches!(expect, DeviceExpect::Disappears(_)) {
            let none = format!(
                "Nothing on the screen says {}, so it can't go.",
                quoted(text)
            );
            let next = "Nothing was touched. Correct the expectation or leave it out";
            return Err(Box::new(self.with_screen(not_done(none, next))));
        }
        Ok(before)
    }

    /// Waits after an action until the screen shows what is expected, by
    /// something that isn't in `before`, and can be used: at once if it came
    /// in its place ([`screen::in_place`]), else once the screen is still. Puts whether it came
    /// into the result. No longer once iOS asks something, if `asked`:
    /// nothing comes before that is answered.
    ///
    /// The shim waits only for the screen to be still. What a screen says is
    /// decided here alone ([`screen::saying`]).
    fn await_expected(
        &self,
        expect: &DeviceExpect,
        before: &[Said],
        asked: bool,
        mut result: ActionResult,
        until: Instant,
    ) -> Early<ActionResult> {
        let holds = |tree: &UiTree| match expect {
            DeviceExpect::Appears(text) => {
                (self.saying(tree, text).iter()).any(|said| !before.contains(said))
            }
            DeviceExpect::Disappears(text) => self.saying(tree, text).is_empty(),
        };
        let asks = |tree: &UiTree| asked && screen::system_asks(tree).is_some();
        let mut first = None;
        let mut over = false;
        while result.stop.ran_its_course() {
            // One that can't be read is waited for, as while an app starts.
            let tree = self.run.tree(false).ok();
            let met = tree.as_ref().is_some_and(holds);
            over |= tree.as_ref().is_some_and(asks) || self.gone.load(Ordering::SeqCst);
            if first.is_some() && tree != first {
                result.unanswered = false;
            }
            // What it shows has arrived, if the screen was still.
            let arrived = tree.clone().filter(|_| result.stop == Stop::Settled);
            first = first.or(tree);
            let left = || until.saturating_duration_since(Instant::now()).as_millis() as u32;
            if met || over || left() == 0 {
                result.met = Some(met);
                break;
            }
            let (waited, came) = self.wait_until(&|tree| holds(tree) || asks(tree), left())?;
            result.errors.extend(waited.errors);
            result.stop = waited.stop;
            if came && arrived.is_some_and(|tree| self.stays(&tree, expect, before)) {
                result.stop = Stop::Settled;
                result.unanswered = false;
                result.met = Some(true);
                break;
            }
            if came {
                let still = self.perform(Action::Wait { after: None }, left().max(1))?;
                result.errors.extend(still.errors);
                result.stop = still.stop;
            }
            over = !came;
        }
        Ok(result)
    }

    /// Whether what is expected has come in its place on the still screen
    /// that `from` was, and is the same a moment later.
    fn stays(&self, from: &UiTree, expect: &DeviceExpect, before: &[Said]) -> bool {
        let Ok(now) = self.run.tree(false) else {
            return false;
        };
        let in_place = match expect {
            DeviceExpect::Appears(text) => (self.saying(&now, text).iter())
                .any(|said| !before.contains(said) && screen::in_place(from, &now, said)),
            DeviceExpect::Disappears(text) => {
                self.saying(&now, text).is_empty()
                    && (self.saying(from, text).iter())
                        .all(|said| screen::in_place(&now, from, said))
            }
        };
        in_place && !now.closing && {
            thread::sleep(LOOKS);
            self.run.tree(false).is_ok_and(|then| then == now)
        }
    }

    fn failed(&self, p: &DeviceProblem) -> Box<DeviceReport> {
        let message = format!("Nothing was done: {}", self.plain(&p.message, ERROR_TEXT));
        Box::new(not_done(message, p.hint.clone()))
    }

    /// A drag across what `on` names, else what scrolls.
    fn drag(&self, to: DeviceSide, on: Option<&str>, scroll: bool) -> Early<Action> {
        Ok(stroke(self.area(on)?, to, scroll))
    }

    fn scroll_until(
        &self,
        to: DeviceSide,
        on: Option<&str>,
        until: &str,
        limit_ms: u32,
        since: io::Result<u64>,
    ) -> Early<DeviceReport> {
        let expected = |held| {
            Some(DeviceExpected {
                what: DeviceExpect::Appears(plain(until, 120)),
                held: Some(held),
            })
        };
        let there = |tree: &UiTree| reach(&self.saying(tree, until), tree);
        let mut found = there(&self.tree(false)?);
        if found == Reach::Free {
            let mut answer = report(DeviceOutcome::Done, "It is on the screen already.", "");
            answer.expected = expected(true);
            return Ok(self.with_screen(answer));
        }
        if let Ok(since) = since {
            self.seen(|seen| seen.since = Some(since));
        }
        let end = Instant::now() + SCROLLING;
        let mut errors = Vec::new();
        for n in 1..=SCROLLS {
            let action = match found {
                // It is all but there, and a whole stroke may take it away.
                Reach::Covered(way) => nudge(self.area(on)?, way.unwrap_or(to), to),
                _ => self.drag(to, on, true)?,
            };
            let mut result = self.perform(action, limit_ms)?;
            errors.append(&mut result.errors);
            result.errors = errors.clone();
            if !result.stop.ran_its_course() {
                return Ok(self.with_changes(
                    verdict(&self.run.shown.scrub(), &result, false, limit_ms),
                    &result,
                    false,
                ));
            }
            found = there(&self.tree(false)?);
            let came = found == Reach::Free;
            let times = if n == 1 {
                "once"
            } else {
                &format!("{n} times")
            };
            let (outcome, message, next) = if came {
                (DeviceOutcome::Done, format!("Scrolled {times}."), "")
            } else if result.unanswered && found != Reach::Nowhere {
                (
                    DeviceOutcome::Unmet,
                    format!("Scrolled {times}. It is there, but something is over it."),
                    "Nothing moves anymore. See it with `chasm device screenshot`",
                )
            } else if result.unanswered {
                (
                    DeviceOutcome::Unmet,
                    format!("Scrolled {times}; nothing moves anymore, so that is the end."),
                    "",
                )
            } else if n == SCROLLS || Instant::now() >= end || self.gone.load(Ordering::SeqCst) {
                (
                    DeviceOutcome::Unmet,
                    format!("Scrolled {times} without finding it."),
                    "The list goes on. Search in the app instead, or go on scrolling",
                )
            } else {
                continue;
            };
            let mut answer = report(outcome, message, next);
            answer.expected = expected(came);
            return Ok(self.with_changes(answer, &result, false));
        }
        unreachable!("the last round answers")
    }

    fn is_off(&self, feature: &str) -> bool {
        self.device.platform() == DevicePlatform::Ios
            && Profile::named(self.run.profile())
                .off()
                .any(|f| f.name == feature)
    }

    /// Adds what the screen shows after an action, and what went wrong.
    fn with_changes(
        &self,
        mut answer: DeviceReport,
        result: &ActionResult,
        anew: bool,
    ) -> DeviceReport {
        answer.errors = (result.errors.iter())
            .take(ERRORS)
            .map(|e| self.plain(e, ERROR_TEXT))
            .collect();
        let more = result.errors.len().saturating_sub(ERRORS);
        let mut notes = Vec::new();
        if more > 0 {
            notes.push(format!("{more} more errors: `chasm device logs`"));
        }
        for (feature, signs) in SIGNS {
            let told = result.errors.iter().any(|e| {
                let e = e.to_lowercase();
                signs.iter().any(|s| e.contains(s))
            });
            if told && self.is_off(feature) {
                notes.push(format!(
                    "`{feature}` is off on this device, so an error about it may not be the \
                     app's fault (`chasm skill device`)"
                ));
            }
        }
        if matches!(result.stop, Stop::DeviceLost) {
            return answer;
        }
        let Ok(tree) = self.tree(false) else {
            notes.push("The screen can't be read now: `chasm device screenshot`".into());
            return noted(answer, notes);
        };
        let puzzling = result.unanswered || answer.outcome != DeviceOutcome::Done;
        let unseen = tree.unseen.iter().map(|u| plain(&u.why, 80)).next();
        let busy = self.brief(&tree).is_busy();
        self.tell_screen(&mut answer, tree, anew);
        if let Some(why) = unseen.filter(|_| puzzling && answer.screen.is_none()) {
            notes.push(format!(
                "Part of the screen can't be read ({why}); `chasm device screenshot` shows it"
            ));
        }
        if answer.outcome == DeviceOutcome::Unmet && busy {
            notes.push("The app is still loading: `chasm device wait --expect <text>`".into());
        }
        noted(answer, notes)
    }
}

/// Takes secrets out of a report as well that are only whole in it, such as
/// one of which a row's texts have a part each.
fn hide(scrub: &Scrub, report: &mut DeviceReport) {
    let hide = |text: &mut String| *text = scrub.text(text);
    let texts = |e: &mut chasm_protocol::DeviceElement| {
        hide(&mut e.text);
        e.value.iter_mut().for_each(hide);
        e.placeholder.iter_mut().for_each(hide);
    };
    report.errors.iter_mut().for_each(hide);
    if let Some(c) = &mut report.changes {
        for list in [&mut c.added, &mut c.changed, &mut c.gone] {
            list.iter_mut().for_each(texts);
        }
    }
    if let Some(s) = &mut report.screen {
        s.elements.iter_mut().for_each(texts);
    }
    let parts =
        (report.sources.iter_mut()).chain(report.inspection.iter_mut().flat_map(|i| &mut i.parts));
    for part in parts {
        part.text.iter_mut().for_each(hide);
    }
    if let Some(l) = &mut report.logs {
        l.lines.iter_mut().for_each(|l| hide(&mut l.message));
    }
}

/// How the step that `done` answers for came out.
fn ended(done: &DeviceReport) -> StepPart {
    use DeviceOutcome::*;
    let not_done = matches!(done.outcome, NotDone | NotInControl | NoDevice).then(|| {
        let first = done.message.split(". ").next().unwrap_or_default();
        first.trim_end_matches('.').to_owned()
    });
    StepPart::Ended {
        met: done.expected.as_ref().and_then(|e| e.held),
        not_done,
    }
}

fn side(side: DeviceSide) -> Side {
    match side {
        DeviceSide::Up => Side::Up,
        DeviceSide::Down => Side::Down,
        DeviceSide::Left => Side::Left,
        DeviceSide::Right => Side::Right,
    }
}

/// A drag across most of `area`. For a scroll `to` is where the content to
/// see lies, else it is where the finger goes.
fn stroke(area: [f32; 4], to: DeviceSide, scroll: bool) -> Action {
    let [x, y, w, h] = area;
    let (near, far) = if scroll { (0.2, 0.8) } else { (0.12, 0.88) };
    let at = |fx: f32, fy: f32| Target::Point(Point::new(x + w * fx, y + h * fy));
    // The finger goes against where a scroll is to go.
    let finger = match (to, scroll) {
        (side, false) => side,
        (DeviceSide::Up, true) => DeviceSide::Down,
        (DeviceSide::Down, true) => DeviceSide::Up,
        (DeviceSide::Left, true) => DeviceSide::Right,
        (DeviceSide::Right, true) => DeviceSide::Left,
    };
    let (from, to) = match finger {
        DeviceSide::Up => (at(0.5, far), at(0.5, near)),
        DeviceSide::Down => (at(0.5, near), at(0.5, far)),
        DeviceSide::Left => (at(far, 0.5), at(near, 0.5)),
        DeviceSide::Right => (at(near, 0.5), at(far, 0.5)),
    };
    Action::Drag {
        from,
        to,
        duration_ms: Some(if scroll { 500 } else { 200 }),
        edge: None,
    }
}

/// A short scroll `way`, or `to` if that is sideways.
fn nudge(area: [f32; 4], way: DeviceSide, to: DeviceSide) -> Action {
    let way = match to {
        DeviceSide::Left | DeviceSide::Right => to,
        _ => way,
    };
    let [x, y, w, h] = area;
    // A third of the way of a whole one.
    let part = [x + w / 3.0, y + h / 3.0, w / 3.0, h / 3.0];
    stroke(part, way, true)
}

/// How far a scroll has come to what it is to bring.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Reach {
    Nowhere,
    /// Something is over it, which a scroll this way takes it out from.
    Covered(Option<DeviceSide>),
    /// It can be tapped.
    Free,
}

/// `said` is what says it on the screen that `tree` is of.
fn reach(said: &[Said], tree: &UiTree) -> Reach {
    if said.iter().any(|s| !s.covered) {
        return Reach::Free;
    }
    let Some(first) = said.first() else {
        return Reach::Nowhere;
    };
    let height = tree.nodes.first().map_or(0.0, |app| app.frame.height);
    let middle = first.frame.y + first.frame.height / 2.0;
    Reach::Covered((height > 0.0).then_some(match middle < height / 2.0 {
        true => DeviceSide::Up,
        false => DeviceSide::Down,
    }))
}

/// The swipe from the left edge that goes back where no button does.
fn back_stroke(size: [i32; 2]) -> Action {
    let [w, h] = size.map(|v| v as f32);
    Action::Drag {
        from: Target::Point(Point::new(1.0, h / 2.0)),
        to: Target::Point(Point::new(w * 0.8, h / 2.0)),
        duration_ms: Some(250),
        edge: Some(Edge::Left),
    }
}

/// The views on a screen with their sources, for an app built of the
/// checkout at `code`, without the secrets of `scrub`. The app isn't touched.
fn inspect(
    core: &Core,
    driver: &dyn DeviceDriver,
    code: &Path,
    udid: &str,
    tree: &UiTree,
    scrub: &Scrub,
    probe: bool,
) -> DeviceInspection {
    let shown: Vec<_> = (tree.nodes.iter())
        .filter(|n| n.element.label.is_some() || n.element.identifier.is_some())
        .map(|n| {
            let kind = if n.kind.is_empty() {
                &n.element.class
            } else {
                &n.kind
            };
            // A value may be what was typed.
            let text = |t: &Option<String>| t.as_deref().map(|t| scrub.plain(t, SOURCE_TEXT));
            chasm_device_probe::Shown {
                frame: [n.frame.x, n.frame.y, n.frame.width, n.frame.height],
                kind: plain(kind, SOURCE_TEXT),
                text: text(&n.element.label),
                identifier: text(&n.element.identifier),
            }
        })
        .collect();
    let app = tree.app.as_deref();
    (core.probes).inspect(driver, code, udid, app, &shown, scrub, probe)
}

/// The part that an element at `frame` is: the one that shares most of its
/// place, of several the one whose source is known best, and of those the
/// innermost.
fn part_at(found: &DeviceInspection, frame: [f32; 4]) -> Option<usize> {
    let [x, y, w, h] = frame;
    let shared = |part: &DevicePart| {
        let [px, py, pw, ph] = part.frame;
        let across = (x + w).min(px + pw) - x.max(px);
        let down = (y + h).min(py + ph) - y.max(py);
        let both = across.max(0.0) * down.max(0.0);
        both / (w * h + pw * ph - both).max(1.0)
    };
    let rank = |part: &DevicePart| {
        let certainty = part.source.as_ref().map(|s| s.certainty);
        ((shared(part) * 20.0).round() as u32, certainty)
    };
    let best = (0..found.parts.len()).max_by_key(|i| (rank(&found.parts[*i]), *i))?;
    if shared(&found.parts[best]) >= 0.5 {
        return Some(best);
    }
    found.at(x + w / 2.0, y + h / 2.0)
}

/// What [`trace`] found the source of.
#[derive(Debug, PartialEq)]
enum Known {
    Itself,
    /// What the element is in.
    Around,
    /// The view that is nearest to it, or the smallest it lies on.
    Near,
}

/// What is known of the sources of `part`, then of those it is in. If
/// nothing is, those of the view nearest to the point `at`.
fn trace(found: &DeviceInspection, part: Option<usize>, at: [f32; 2]) -> (Vec<DevicePart>, Known) {
    let sourced = |part: usize| -> Vec<DevicePart> {
        let mut sources: Vec<DevicePart> = Vec::new();
        for part in found.within(part) {
            let part = &found.parts[part];
            let Some(source) = &part.source else { continue };
            // Those a framework put between say nothing new.
            let told = |s: &DevicePart| s.source.as_ref().is_some_and(|s| s.at == source.at);
            if sources.iter().any(told) {
                continue;
            }
            let mut part = part.clone();
            if let Some(source) = &mut part.source {
                source.uses.truncate(USES);
            }
            sources.push(part);
            if sources.len() == SOURCES {
                break;
            }
        }
        sources
    };
    if let Some(part) = part {
        let sources = sourced(part);
        if !sources.is_empty() {
            let known = match found.parts[part].source {
                Some(_) => Known::Itself,
                None => Known::Around,
            };
            return (sources, known);
        }
    }
    let far = |p: &DevicePart| {
        let [x, y, w, h] = p.frame;
        let across = (x - at[0]).max(at[0] - x - w).max(0.0);
        let down = (y - at[1]).max(at[1] - y - h).max(0.0);
        (across.hypot(down), w * h)
    };
    let nearest = (found.parts.iter().enumerate())
        .filter(|(_, p)| p.source.is_some())
        .min_by(|(_, a), (_, b)| {
            let (a, b) = (far(a), far(b));
            a.0.total_cmp(&b.0).then(a.1.total_cmp(&b.1))
        });
    let sources = nearest.map_or(Vec::new(), |(i, _)| sourced(i));
    (sources, Known::Near)
}

/// What errors say of features a device may run without.
const SIGNS: &[(&str, &[&str])] = &[
    ("push", &["apsd", "remote notification", "aps-environment"]),
    ("storekit", &["storekit", "skerror", "skproduct"]),
    ("universal-links", &["swcd", "associated domain"]),
    ("healthkit", &["healthkit", "hkerror", "healthd"]),
    ("widgets", &["widgetkit", "activitykit", "chronod"]),
    ("icloud", &["cloudkit", "ckerror", "cloudd"]),
    ("siri", &["sirikit", "appintents", "sfspeech"]),
    ("spotlight", &["corespotlight", "searchd"]),
    ("homekit", &["homekit", "hmerror"]),
    ("wallet", &["passkit", "pkpass"]),
    ("watch", &["watchconnectivity", "wcerror"]),
];

fn noted(mut answer: DeviceReport, notes: Vec<String>) -> DeviceReport {
    let own = std::mem::take(&mut answer.next);
    let all: Vec<String> = (std::iter::once(own).chain(notes))
        .filter(|n| !n.is_empty())
        .collect();
    answer.next = all.join(". ");
    answer
}

fn quoted(text: &str) -> String {
    format!("{:?}", plain(text, 80))
}

fn shown_expectation(expect: &DeviceExpect) -> DeviceExpect {
    match expect {
        DeviceExpect::Appears(text) => DeviceExpect::Appears(plain(text, 120)),
        DeviceExpect::Disappears(text) => DeviceExpect::Disappears(plain(text, 120)),
    }
}

/// What a result means for whoever asked for the action.
fn verdict(scrub: &Scrub, result: &ActionResult, waits: bool, limit_ms: u32) -> DeviceReport {
    use DeviceOutcome::*;
    let secs = f64::from(limit_ms) / 1000.0;
    let touched = result.delivered != Delivered::Nothing;
    let done = if waits { "Waited" } else { "Done" };
    let cut_off = |why: &str| {
        if touched {
            report(Unsure, format!("{why} Part of the action was done."), LOOK)
        } else {
            not_done(format!("{why} Nothing was done."), "")
        }
    };
    match &result.stop {
        stop if stop.ran_its_course() && result.met == Some(true) => {
            report(Done, format!("{done}."), "")
        }
        stop if stop.ran_its_course() && result.met == Some(false) => {
            let what = if waits {
                format!("It didn't come within {secs} s.")
            } else {
                format!("Done, but what you expected didn't come within {secs} s.")
            };
            let next = if waits {
                ""
            } else {
                "Don't repeat the action: it was delivered"
            };
            report(Unmet, what, next)
        }
        Stop::Settled if result.unanswered => report(
            Unsure,
            "Delivered, but nothing on the screen answered it.",
            "It may have worked without a trace. Look, or take a `chasm device screenshot`, \
             before you repeat it",
        ),
        Stop::Settled => match result.typed {
            Some(Typed::Differs) => report(
                Unsure,
                "Typed, but the field holds something else than the text.",
                "The app may have changed or refused some of it. Read the field below",
            ),
            Some(Typed::Unknown) => report(
                Unsure,
                "Typed, but the field can't be read anymore.",
                "Look before you type it again",
            ),
            Some(Typed::LengthOnly) => report(
                Done,
                "Done. The field hides its text; its length is right.",
                "",
            ),
            _ => report(Done, format!("{done}."), ""),
        },
        Stop::StillBusy => report(
            Unsure,
            format!("{done}, and the app was still loading after {secs} s."),
            "Don't repeat the action. Wait with `chasm device wait --expect <text>`",
        ),
        Stop::LimitReached => report(
            Unsure,
            format!("{done}, and the screen was still changing after {secs} s."),
            "Don't repeat the action. Look again",
        ),
        Stop::Unreadable => report(
            Unsure,
            format!("{done}, but the screen can't be read, so what it led to isn't known."),
            "Don't repeat the action. See it with `chasm device screenshot`",
        ),
        Stop::TakenOver { by: Actor::User } => {
            let how = match (waits, touched) {
                (true, _) => "while this waited",
                (false, true) => "in the middle of this. Part of it was done",
                (false, false) => "before anything was done",
            };
            report(
                NotInControl,
                format!("The user took control {how}."),
                THEIRS,
            )
        }
        Stop::TakenOver { .. } => report(
            NotInControl,
            "Another agent of this worktree took control.",
            "Agree with it on who uses the device: `chasm agent list`",
        ),
        Stop::Cancelled => cut_off("It was called off."),
        Stop::Stale { detail } => {
            let mut answer = cut_off(&format!(
                "That element isn't what it was: {}.",
                scrub.plain(detail, ERROR_TEXT)
            ));
            if !touched {
                answer.next = "Pick from the screen as it is now".into();
            }
            answer
        }
        Stop::NotFound => cut_off("That element isn't on the screen anymore."),
        Stop::Ambiguous { matches } => cut_off(&format!("{matches} elements match.")),
        Stop::Unavailable { why } => cut_off(&format!(
            "The device can't do this: {}.",
            scrub.plain(why, ERROR_TEXT)
        )),
        // Why it can't be touched as it is.
        Stop::Failed { error } if !touched => not_done(
            format!("Nothing was done: {}.", scrub.plain(error, ERROR_TEXT)),
            "",
        ),
        Stop::Failed { error } => {
            cut_off(&format!("It failed: {}.", scrub.plain(error, ERROR_TEXT)))
        }
        Stop::Interrupted => report(
            Unsure,
            "Chasm's connection to the device broke during this. Some or all of it was done.",
            LOOK,
        ),
        Stop::DeviceLost => report(
            NoDevice,
            "The device shut down during this.",
            "`chasm device list` says why. What is installed on it stays",
        ),
    }
}

fn android_button(platform: DevicePlatform, input: &DeviceInput) -> Option<Button> {
    if platform != DevicePlatform::Android {
        return None;
    }
    match input {
        DeviceInput::Back {} => Some(Button::Back),
        DeviceInput::Press { key } if key.trim().eq_ignore_ascii_case("back") => Some(Button::Back),
        DeviceInput::Press { key } if key.trim().eq_ignore_ascii_case("recents") => {
            Some(Button::Recents)
        }
        _ => None,
    }
}

/// The key, chord or button of a name.
fn press(name: &str) -> Early<Action> {
    let asked = name.trim().to_lowercase();
    let button = match asked.as_str() {
        "home" => Some(Button::Home),
        "lock" => Some(Button::Lock),
        "volume-up" => Some(Button::VolumeUp),
        "volume-down" => Some(Button::VolumeDown),
        "action" => Some(Button::Action),
        "keyboard" => Some(Button::Keyboard),
        _ => None,
    };
    if let Some(button) = button {
        return Ok(Action::Button { button });
    }
    let mut mods = 0;
    let mut parts: Vec<&str> = asked.split('+').collect();
    let key = parts.pop().unwrap_or_default();
    let known = parts.iter().all(|part| {
        mods |= match *part {
            "shift" => Mods::SHIFT,
            "alt" | "option" => Mods::ALT,
            "ctrl" | "control" => Mods::CTRL,
            "cmd" | "command" => Mods::COMMAND,
            _ => return false,
        };
        true
    });
    let usage = match (key, key.as_bytes()) {
        ("enter" | "return", _) => 0x28,
        ("escape" | "esc", _) => 0x29,
        ("backspace" | "delete", _) => 0x2a,
        ("tab", _) => 0x2b,
        ("space", _) => 0x2c,
        ("right", _) => 0x4f,
        ("left", _) => 0x50,
        ("down", _) => 0x51,
        ("up", _) => 0x52,
        (_, [c @ b'a'..=b'z']) => 0x04 + u16::from(c - b'a'),
        (_, b"0") => 0x27,
        (_, [c @ b'1'..=b'9']) => 0x1e + u16::from(c - b'1'),
        _ => 0,
    };
    if !known || usage == 0 {
        return Err(Box::new(not_done(
            format!("There is no key {}.", quoted(name)),
            "Keys: enter, escape, backspace, tab, space, up, down, left, right, a letter or \
             digit, with cmd+, shift+, alt+ or ctrl+ before it. Buttons: home, lock, volume-up, \
             volume-down, action, keyboard. For text use `chasm device type`",
        )));
    }
    Ok(Action::Key {
        usage,
        mods: Mods(mods),
    })
}

fn pause_line(paused: bool) -> DeviceLogLine {
    let message = match paused {
        true => "the user paused the recording: no log is kept from here",
        false => "the recording goes on",
    };
    DeviceLogLine {
        level: "info".into(),
        process: "chasm".into(),
        message: message.into(),
        times: 1,
    }
}

/// A crash as lines of the log: what it died of, then where.
fn crash_lines(crash: Crash) -> Vec<String> {
    let mut lines = vec![match crash.reason.as_str() {
        "" => "crashed".to_owned(),
        reason => reason.to_owned(),
    }];
    lines.extend(crash.frames.iter().map(|frame| format!("at {frame}")));
    if let Some(file) = crash.file {
        if crash.frames.is_empty() {
            lines.push("none of the app's own code is in the report".into());
        }
        lines.push(format!("report: {file}"));
    }
    lines
}

fn read_logs(run: &Run, from: u64, find: Option<&str>, keep: usize) -> io::Result<DeviceLogs> {
    let find = find.map(str::to_lowercase);
    let scrub = run.shown.scrub();
    let mut lines: VecDeque<DeviceLogLine> = VecDeque::new();
    let mut earlier = 0;
    let kinds = Kinds::LOG.or(Kinds::CRASH).or(Kinds::JOURNAL);
    let from = Cursor::Seq(from);
    let next = runs::each(&run.journal(), from, kinds, |record| {
        // Lines that belong together are found and told together.
        let (level, process, messages) = match record.entry {
            Entry::Log(line) => (line.level.name(), line.process, vec![line.message]),
            Entry::Crash(crash) => ("crash", crash.process.clone(), crash_lines(crash)),
            Entry::LogsDropped { count } => (
                "info",
                "chasm".into(),
                vec![format!(
                    "{count} lines weren't kept: the device logged too much"
                )],
            ),
            // Told whatever is looked for: a line that isn't there may
            // not have been kept.
            Entry::Paused { paused } => {
                lines.push_back(pause_line(paused));
                return;
            }
            _ => return,
        };
        let process = plain(&process, 60);
        let messages: Vec<String> = (messages.iter())
            .map(|m| scrub.plain(m, LOG_TEXT))
            .collect();
        let hit = |f: &String| {
            let said = |text: &str| text.to_lowercase().contains(f);
            said(&process) || f == level || messages.iter().any(|m| said(m))
        };
        if !find.as_ref().is_none_or(hit) {
            return;
        }
        for message in messages {
            let line = DeviceLogLine {
                level: level.into(),
                process: process.clone(),
                message,
                times: 1,
            };
            if let Some(last) = lines.back_mut()
                && (&last.level, &last.process, &last.message)
                    == (&line.level, &line.process, &line.message)
            {
                last.times += 1;
                continue;
            }
            if lines.len() >= keep {
                lines.pop_front();
                earlier += 1;
            }
            lines.push_back(line);
        }
    })?;
    Ok(DeviceLogs {
        lines: lines.into(),
        earlier,
        next,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_cannot_be_touched_was_not_done() {
        let stop = Stop::Failed {
            error: "\"Save\" is disabled".into(),
        };
        let result = ActionResult::stopped(stop, Delivered::Nothing);
        let told = verdict(&Scrub::new(Vec::<String>::new()), &result, false, 1000);
        assert_eq!(told.outcome, DeviceOutcome::NotDone);
        assert_eq!(told.message, "Nothing was done: \"Save\" is disabled.");
    }

    #[test]
    fn an_element_without_a_source_has_what_it_is_in_or_near() {
        let part = |parent, name: &str, frame, file: Option<&str>| DevicePart {
            parent,
            name: name.into(),
            frame,
            source: file.map(|file| {
                let source = serde_json::json!({"file": file, "certainty": "File"});
                serde_json::from_value(source).unwrap()
            }),
            ..DevicePart::default()
        };
        let screen = [0., 0., 400., 800.];
        let mut found = DeviceInspection {
            parts: vec![
                part(None, "HostingView", screen, None),
                part(Some(0), "Page", [0., 0., 400., 600.], Some("Page.swift")),
                part(Some(1), "Row", [0., 100., 400., 40.], Some("Row.swift")),
                part(Some(2), "Label", [10., 110., 50., 20.], None),
            ],
            ..DeviceInspection::default()
        };
        let trace = |found: &DeviceInspection, part, at| {
            let (parts, known) = trace(found, part, at);
            let names: Vec<_> = parts.into_iter().map(|p| p.name).collect();
            (names.join(" "), known)
        };
        let told = |names: &str, known| (names.to_owned(), known);
        assert_eq!(
            trace(&found, Some(2), [0., 0.]),
            told("Row Page", Known::Itself)
        );
        assert_eq!(
            trace(&found, Some(3), [0., 0.]),
            told("Row Page", Known::Around)
        );
        // A button that is only known as the whole screen.
        let near = told("Row Page", Known::Near);
        assert_eq!(trace(&found, Some(0), [200., 120.]), near);
        assert_eq!(trace(&found, None, [200., 700.]), told("Page", Known::Near));
        found.parts.truncate(1);
        assert_eq!(trace(&found, Some(0), [1., 1.]).0, "");
    }

    #[test]
    fn mixed_devices_route_android_buttons_only_on_android() {
        for (input, button) in [
            (DeviceInput::Back {}, Button::Back),
            (DeviceInput::Press { key: "back".into() }, Button::Back),
            (
                DeviceInput::Press {
                    key: "recents".into(),
                },
                Button::Recents,
            ),
        ] {
            assert_eq!(
                android_button(DevicePlatform::Android, &input),
                Some(button)
            );
            assert_eq!(android_button(DevicePlatform::Ios, &input), None);
        }
    }
}
