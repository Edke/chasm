//! Doing one thing to the device as a transaction: find the target, act, wait
//! for the screen to settle and say what changed.
//!
//! [`act`] works over any [`Device`], so its decisions are tested without one.

mod place;

use std::fmt;
use std::time::Duration;

pub use place::is_covered;

use place::{Place, TAB_BAR, enabled, fields_at, is_field_at, locate};

use crate::diff::{TreeDiff, diff};
use crate::geometry::{Edge, Fold, Point, Rect};
use crate::input::{self, Direction, EditingStyle, InputEvent, Orientation, Step};
use crate::keys::{Button, Key};
use crate::settle::{SettlePolicy, Settler, StopReason};
use crate::tree::{ElementRef, Node, Scope, UiTree, Unseen};
use crate::typing::{self, Confirmation, KeyLayout, TypeRefusal, TypeRoute};

/// What [`act`] needs of a device.
pub trait Device {
    type Error;

    /// Reads the whole tree, off-screen elements included.
    fn read_tree(&mut self) -> Result<UiTree, Self::Error>;
    fn send(&mut self, event: &InputEvent) -> Result<(), Self::Error>;
    fn key_layout(&mut self) -> Result<KeyLayout, Self::Error>;
    /// Time on a clock that only goes forward.
    fn now(&self) -> Duration;
    /// Waits for `time`. `false`, at once and from then on, when the action
    /// has been interrupted.
    fn wait(&mut self, time: Duration) -> bool;
    /// Whether nothing the device shows is on its way to somewhere, such as a
    /// sheet that slides in. The tree has it at its final place from the
    /// beginning, but the app takes no touches until it is there.
    fn is_at_rest(&mut self) -> bool {
        true
    }
    /// Hears where the action is about to touch the screen, for people to
    /// see. The touch doesn't wait for them.
    fn aim(&mut self, _aim: &Aim) {}
    /// How text fields on this device are cleared by keystrokes.
    fn editing_style(&self) -> EditingStyle {
        EditingStyle::Ios
    }
    /// Whether replacing a field's contents should send
    /// [`InputEvent::SetValue`] directly instead of clearing with keystrokes.
    fn prefers_set_value(&self, _field: &Node) -> bool {
        false
    }
}

/// Where an action is about to touch the screen.
#[derive(Clone, Debug, PartialEq)]
pub struct Aim {
    /// The element it is aimed at, and the part of it that shows.
    pub element: Option<(Node, Rect)>,
    pub at: Point,
    /// How long the finger is to rest there, in a long press.
    pub hold: Option<Duration>,
}

/// What to act on.
#[derive(Clone, Debug, PartialEq)]
pub enum Target {
    /// An element from an earlier tree, which must still be what it was.
    Element(ElementRef),
    /// The one element that matches.
    Query(Query),
    /// A place, whatever is there.
    Point(Point),
}

/// Matches elements that have everything given.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Query {
    pub identifier: Option<String>,
    pub label: Option<String>,
    /// The view's class, which is the app's own.
    pub class: Option<String>,
}

impl Query {
    fn matches(&self, node: &Node) -> bool {
        self.identifier
            .as_ref()
            .is_none_or(|i| node.identifier.as_ref() == Some(i))
            && self
                .label
                .as_ref()
                .is_none_or(|l| node.label.as_ref() == Some(l))
            && self.class.as_ref().is_none_or(|c| node.class == *c)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Action {
    Tap(Target),
    LongPress(Target, Duration),
    /// Swipes a finger across the target, or across the screen.
    Swipe(Option<Target>, Direction),
    Drag {
        from: Target,
        to: Target,
        time: Duration,
    },
    /// Moves two fingers apart (above 1) or together on the target.
    Pinch(Target, f64),
    EdgeSwipe(Edge),
    Type {
        /// The field, which is tapped first unless it has the keyboard.
        /// `None` is the one that has it.
        field: Option<Target>,
        text: String,
        /// Whether the text takes the place of what the field holds.
        replace: bool,
    },
    Press {
        key: Key,
        modifiers: Vec<Key>,
    },
    PressButton(Button),
    Rotate(Orientation),
    Fold(Fold),
    /// Does nothing but wait for the screen.
    Wait,
}

/// Whether a tree shows what an action is to lead to.
pub type Until<'a> = &'a dyn Fn(&UiTree) -> bool;

/// How an action went.
#[derive(Clone, Debug)]
pub struct Outcome {
    /// The element acted on.
    pub target: Option<Node>,
    pub stop: StopReason,
    /// What changed among the elements on the screen.
    pub diff: TreeDiff,
    /// Elements that kept changing and were ignored while waiting.
    pub noisy: Vec<ElementRef>,
    /// Spinners that appeared since the action and are still there.
    pub busy: Vec<ElementRef>,
    /// The action was sent and nothing the tree shows answered it. It may have
    /// worked without a trace, or have been ignored: a web page that has just
    /// loaded and a device that is folding or turning ignore touches for a
    /// moment, without a sign that they do. Another way to tell, such as a
    /// screenshot, is needed before doing it again.
    pub unanswered: bool,
    /// Whether the screen showed what was waited for, if anything was.
    pub met: Option<bool>,
    /// For text, whether it arrived.
    pub typed: Option<Confirmation>,
    /// The screen as last read, on-screen elements only. Its
    /// [`unseen`](UiTree::unseen) parts may have changed without `diff`
    /// showing it.
    pub tree: UiTree,
    pub timing: Timing,
}

impl Outcome {
    pub fn unseen(&self) -> &[Unseen] {
        &self.tree.unseen
    }
}

/// Where an action's time went.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Timing {
    pub resolve: Duration,
    pub settle: Duration,
}

/// Why an action didn't happen, or how far it got.
#[derive(Clone, Debug, PartialEq)]
pub enum ActError<E> {
    /// Nothing on the device matches, as far as the tree shows: it may be in
    /// one of the `unseen` parts.
    NotFound { unseen: Vec<Unseen> },
    /// Several elements match.
    Ambiguous(Vec<ElementRef>),
    /// The element is gone, or its view now shows something else (`now`).
    Stale { now: Option<Box<Node>> },
    /// The element exists but isn't visible; scroll to it first.
    OffScreen(Box<Node>),
    /// Something is over the element, as `by` names it.
    Covered { target: Box<Node>, by: String },
    /// The element takes no touches now.
    Disabled(Box<Node>),
    /// The point isn't on the screen.
    PointOffScreen(Point),
    /// The text can't be typed exactly.
    Refused(TypeRefusal),
    /// The action was interrupted before anything was sent.
    Interrupted,
    /// The device failed. `sent` says whether it had already been given part
    /// of the action, so that doing it again could do it twice.
    Device { error: E, sent: bool },
}

impl<E: fmt::Display> fmt::Display for ActError<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ActError::NotFound { unseen } if unseen.is_empty() => f.write_str("no element matches"),
            ActError::NotFound { .. } => f.write_str(
                "no element matches, but part of the screen can't be read; look at a screenshot",
            ),
            ActError::Ambiguous(all) => {
                write!(f, "{} elements match:", all.len())?;
                all.iter().try_for_each(|e| write!(f, " {e}"))
            }
            ActError::Stale { now: None } => {
                f.write_str("the element is gone; read the tree again")
            }
            ActError::Stale { now: Some(node) } => write!(
                f,
                "the element is now {:?}; read the tree again",
                node.name()
            ),
            ActError::OffScreen(node) => {
                write!(f, "{:?} is not visible; scroll to it first", node.name())
            }
            ActError::Covered { target, by } => {
                write!(f, "{:?} is behind {by}", target.name())?;
                match by == TAB_BAR {
                    true => f.write_str("; scroll a little further"),
                    false => Ok(()),
                }
            }
            ActError::Disabled(node) => write!(f, "{:?} is disabled", node.name()),
            ActError::PointOffScreen(p) => write!(f, "({}, {}) is off the screen", p.x, p.y),
            ActError::Refused(why) => why.fmt(f),
            ActError::Interrupted => f.write_str("interrupted before it started"),
            ActError::Device { error, sent: false } => error.fmt(f),
            ActError::Device { error, sent: true } => {
                write!(f, "failed part of the way through: {error}")
            }
        }
    }
}

impl<E: fmt::Debug + fmt::Display> std::error::Error for ActError<E> {}

/// How long a tapped field may take to get the keyboard, and how often it is
/// tapped. The first tap may only close a menu or a spelling suggestion, and
/// another does a field no harm.
const FOCUS_LIMIT: Duration = Duration::from_millis(1500);
const FOCUS_ATTEMPTS: u32 = 2;
/// How long an app may take to answer the first read, as while it launches,
/// and it or a web page to show its elements.
const READY_LIMIT: Duration = Duration::from_secs(6);
/// How long a field may take to become empty.
const CLEAR_LIMIT: Duration = Duration::from_millis(300);
/// The pause after each shortcut that empties a field, for each attempt. An
/// app takes them at once, but a web page selects text in its own time.
const CLEAR_PAUSES: [Duration; 3] = [
    Duration::ZERO,
    Duration::from_millis(150),
    Duration::from_millis(500),
];
/// How long to wait for a moving target or picture to stop.
const STILL_LIMIT: Duration = Duration::from_secs(1);
/// How often to see whether the picture is at rest, which costs nothing.
const PICTURE_INTERVAL: Duration = Duration::from_millis(10);
/// How long an app may take to go on changing typed text. One that shows
/// none of it yet may only be slow, and has as long as the action.
const TEXT_LIMIT: Duration = Duration::from_secs(1);

/// Performs `action` on `device`. With `until`, the screen has settled only
/// once that holds too, for as long as the policy's limit.
pub fn act<D: Device>(
    device: &mut D,
    action: &Action,
    until: Option<Until>,
    policy: SettlePolicy,
) -> Result<Outcome, ActError<D::Error>> {
    Actor::new(device, policy).run(action, until)
}

/// Enters text into whatever has the keyboard, as a person does by pasting:
/// without waiting for its effect. Something that isn't a text field gets it
/// too, since an app's own view may take it. A field of one line gets one, as
/// from iOS's own paste: a line break at the end goes, others are spaces.
pub fn enter<D: Device>(device: &mut D, text: &str) -> Result<(), ActError<D::Error>> {
    let mut actor = Actor::new(device, SettlePolicy::default());
    let tree = actor.device.read_tree().map_err(|e| actor.failed(e))?;
    let steps = match tree.focused() {
        Some(field) if field.kind.is_one_line() => {
            let lines = text.trim_end_matches(['\r', '\n']).replace("\r\n", " ");
            let line = lines.replace(['\r', '\n'], " ");
            if line.is_empty() {
                return Ok(());
            }
            actor.typing_steps(field, &line, false)?
        }
        Some(field) => actor.typing_steps(field, text, false)?,
        None => vec![Step {
            event: InputEvent::Text(text.to_owned()),
            then: Duration::ZERO,
        }],
    };
    actor.perform(&steps)
}

struct Actor<'a, D: Device> {
    device: &'a mut D,
    policy: SettlePolicy,
    sent: bool,
    interrupted: bool,
}

type Result_<T, D> = Result<T, ActError<<D as Device>::Error>>;

impl<'a, D: Device> Actor<'a, D> {
    fn new(device: &'a mut D, policy: SettlePolicy) -> Self {
        Self {
            device,
            policy,
            sent: false,
            interrupted: false,
        }
    }

    fn run(mut self, action: &Action, until: Option<Until>) -> Result_<Outcome, D> {
        let started = self.device.now();
        let before = self.read_ready(action)?;
        let mut before = self.wait_until_still(action, before)?;
        if touches(action, &before) && self.wait_for_picture()? {
            // What came to rest may have brought something else.
            before = self.read_ready(action)?;
        }
        // What is wrong with the target is found when it is acted on.
        if let Some(aim) = aim(action, &before) {
            self.device.aim(&aim);
        }
        let mut typed = None;
        let (target, steps) = match action {
            Action::Type {
                field,
                text,
                replace,
            } => {
                let field = self.focus(&before, field.as_ref())?;
                typed = Some((field.clone(), text.as_str(), *replace));
                let steps = self.typing_steps(&field, text, *replace)?;
                let sets_value = |s: &Step| matches!(s.event, InputEvent::SetValue { .. });
                if *replace && !steps.iter().any(sets_value) {
                    self.empty(&field)?;
                }
                (Some(field), steps)
            }
            _ => plan(action, &before)?,
        };
        if !self.sent && !self.pause(Duration::ZERO) {
            return Err(ActError::Interrupted);
        }
        let resolve = self.device.now() - started;
        self.perform(&steps)?;
        let confirmation = match typed {
            Some((field, text, replace)) => Some(self.read_back(&field, text, replace)?),
            None => None,
        };
        let performed = self.device.now();
        let before = before.scoped(Scope::OnScreen);
        let transition = transition(action, &self.policy);
        let fold = match action {
            Action::Fold(to) if before.screen.fold != Some(*to) => Some(*to),
            _ => None,
        };
        let (stop, met, settled) = self.settle(&before, transition, fold, until);
        let (tree, noisy, busy) = match settled {
            Some(s) => (s.tree, s.noisy, s.busy),
            None => (before.clone(), Vec::new(), Vec::new()),
        };
        let diff = diff(&before, &tree);
        Ok(Outcome {
            target,
            stop,
            unanswered: !matches!(action, Action::Wait | Action::Fold(_))
                && confirmation.is_none()
                && diff.is_empty()
                && before.screen == tree.screen,
            met,
            diff,
            noisy,
            busy,
            typed: confirmation,
            tree,
            timing: Timing {
                resolve,
                settle: self.device.now() - performed,
            },
        })
    }

    fn failed(&self, error: D::Error) -> ActError<D::Error> {
        ActError::Device {
            error,
            sent: self.sent,
        }
    }

    /// Waits unless interrupted, and says whether to go on.
    fn pause(&mut self, time: Duration) -> bool {
        self.interrupted = self.interrupted || !self.device.wait(time);
        !self.interrupted
    }

    /// Reads the screen that `action` starts from, once it can be read, isn't
    /// turning or folding and anything still missing isn't in a part that may
    /// be loading or under a menu that closes.
    fn read_ready(&mut self, action: &Action) -> Result_<UiTree, D> {
        let started = self.device.now();
        loop {
            match self.device.read_tree() {
                Ok(tree) => {
                    let may_miss = !tree.unseen.is_empty() || tree.closing;
                    let complete = !tree.is_between_screens()
                        && (!may_miss || targets(action).all(|t| t.is_in(&tree)));
                    if complete || self.device.now() - started >= READY_LIMIT {
                        return Ok(tree);
                    }
                    if !self.pause(self.policy.interval) {
                        return Err(ActError::Interrupted);
                    }
                }
                Err(error) if self.device.now() - started >= READY_LIMIT => {
                    return Err(self.failed(error));
                }
                Err(_) if self.pause(self.policy.interval) => {}
                Err(_) => return Err(ActError::Interrupted),
            }
        }
    }

    /// Reads the screen again until the targets are where they were a moment
    /// ago. They may be scrolling, or on a web page that has just loaded, whose
    /// first answer has them where they were before its layout. A page also
    /// takes no touches for a moment after that, so it has to be still for
    /// longer.
    fn wait_until_still(&mut self, action: &Action, mut tree: UiTree) -> Result_<UiTree, D> {
        let started = self.device.now();
        let mut still_since = started;
        let has_elements = targets(action).any(|t| !matches!(t, Target::Point(_)));
        while has_elements && self.device.now() - started < STILL_LIMIT {
            if !self.pause(self.policy.interval) {
                return Err(ActError::Interrupted);
            }
            let Ok(next) = self.device.read_tree() else {
                continue;
            };
            let now = self.device.now();
            if !targets(action).all(|t| t.frames(&tree) == t.frames(&next)) {
                still_since = now;
            }
            tree = next;
            let in_page = targets(action).any(|t| t.candidates(&tree).any(Node::is_web_content));
            let enough = if in_page {
                self.policy.quiet
            } else {
                self.policy.interval
            };
            if now - still_since >= enough {
                break;
            }
        }
        Ok(tree)
    }

    /// Waits until the picture is at rest, and says whether it wasn't.
    fn wait_for_picture(&mut self) -> Result_<bool, D> {
        let started = self.device.now();
        let mut waited = false;
        while !self.device.is_at_rest() && self.device.now() - started < STILL_LIMIT {
            if !self.pause(PICTURE_INTERVAL) {
                return Err(ActError::Interrupted);
            }
            waited = true;
        }
        Ok(waited)
    }

    /// Sends the steps. When interrupted, only what lifts fingers and keys is
    /// still sent, so that the device isn't left with them down.
    fn perform(&mut self, steps: &[Step]) -> Result_<(), D> {
        for step in steps {
            let releases = matches!(
                step.event,
                InputEvent::TouchUp | InputEvent::KeyUp(_) | InputEvent::ButtonUp(_)
            );
            if self.interrupted && !releases {
                continue;
            }
            self.device.send(&step.event).map_err(|e| self.failed(e))?;
            self.sent = true;
            self.pause(step.then);
        }
        Ok(())
    }

    /// Finds the field to type into and gives it the keyboard.
    fn focus(&mut self, tree: &UiTree, field: Option<&Target>) -> Result_<Node, D> {
        let no_field = ActError::Refused(TypeRefusal::NoFocusedField);
        let Some(target) = field else {
            return tree.focused().cloned().ok_or(no_field);
        };
        let place = locate(target, tree)?;
        if let Some(node) = &place.node {
            if !node.kind.is_text_input() {
                return Err(ActError::Refused(TypeRefusal::NotATextField));
            }
            if node.editing {
                return Ok(node.clone());
            }
            enabled(&place)?;
        }
        if !self.pause(Duration::ZERO) {
            return Err(ActError::Interrupted);
        }
        // A key there would go to the field that has the keyboard.
        let keys = tree.keyboard().filter(|_| place.node.is_none());
        if keys.is_some_and(|area| area.contains(place.point)) {
            return Err(ActError::Refused(TypeRefusal::NotATextField));
        }
        let is_wanted = |focused: &Node| match &place.node {
            Some(node) => node.element.number == focused.element.number,
            None => is_field_at(place.point, focused, tree),
        };
        // What isn't a field may do something again with each tap.
        let attempts = match place.node.is_some() || fields_at(place.point, tree).next().is_some() {
            true => FOCUS_ATTEMPTS,
            false => 1,
        };
        for _ in 0..attempts {
            self.perform(&input::tap(place.point))?;
            let tapped = self.device.now();
            while self.device.now() - tapped < FOCUS_LIMIT {
                if !self.pause(self.policy.interval) {
                    return Err(no_field);
                }
                // The app may answer no reads while it brings up the keyboard.
                let Ok(tree) = self.device.read_tree() else {
                    continue;
                };
                if let Some(node) = tree.focused().filter(|n| is_wanted(n)) {
                    return Ok(node.clone());
                }
            }
        }
        Err(no_field)
    }

    /// Empties the field that has the keyboard.
    fn empty(&mut self, field: &Node) -> Result_<(), D> {
        let is_empty = |tree: &UiTree| {
            tree.get(field.element.number).is_some_and(|n| {
                n.secret_len == Some(0) || !n.secure && n.value.as_deref().unwrap_or("").is_empty()
            })
        };
        for pause in CLEAR_PAUSES {
            self.perform(&input::clear_field_for(self.device.editing_style(), pause))?;
            let cleared = self.device.now();
            loop {
                if self.device.read_tree().is_ok_and(|tree| is_empty(&tree)) {
                    return Ok(());
                }
                if !self.pause(self.policy.interval) {
                    // The rest of the action ends by itself.
                    return Ok(());
                }
                if self.device.now() - cleared >= CLEAR_LIMIT {
                    break;
                }
            }
        }
        Err(ActError::Refused(TypeRefusal::OldTextStays))
    }

    fn typing_steps(&mut self, field: &Node, text: &str, replace: bool) -> Result_<Vec<Step>, D> {
        if replace && self.device.prefers_set_value(field) {
            let _ =
                typing::route(field, text, KeyLayout::Unknown, true).map_err(ActError::Refused)?;
            return Ok(vec![Step {
                event: InputEvent::SetValue {
                    element: field.element,
                    text: text.to_owned(),
                },
                then: Duration::ZERO,
            }]);
        }
        // Only secure fields need the layout, and reading it is a round trip.
        let layout = if field.secure {
            self.device.key_layout().map_err(|e| self.failed(e))?
        } else {
            KeyLayout::Unknown
        };
        let route = typing::route(field, text, layout, replace).map_err(ActError::Refused)?;
        let mut steps = Vec::new();
        let event = |event| Step {
            event,
            then: Duration::ZERO,
        };
        match route {
            TypeRoute::Unicode if text.is_empty() => {}
            TypeRoute::Unicode => steps.push(event(InputEvent::Text(text.to_owned()))),
            TypeRoute::SetValue => {
                steps.push(event(InputEvent::SetValue {
                    element: field.element,
                    text: text.to_owned(),
                }));
                if field.is_web_content() {
                    // A page isn't told of a value set this way, but gets all
                    // of it with the next key.
                    steps.extend(input::chord(&[], Key::SPACE));
                    steps.extend(input::chord(&[], Key::BACKSPACE));
                }
            }
            TypeRoute::Keys(keys) => {
                for (key, shift) in keys {
                    let modifiers: &[Key] = if shift { &[Key::SHIFT] } else { &[] };
                    steps.extend(input::chord(modifiers, key));
                }
            }
        }
        Ok(steps)
    }

    /// Reads the field until it holds the text, or until it has had the time.
    fn read_back(&mut self, field: &Node, text: &str, replace: bool) -> Result_<Confirmation, D> {
        let typed = self.device.now();
        let mut last = Confirmation::Unknown;
        let mut limit = TEXT_LIMIT;
        loop {
            if let Ok(tree) = self.device.read_tree() {
                let now = tree.get(field.element.number);
                last = typing::confirm(field, now, text, replace);
                limit = match now.is_some_and(|now| typing::is_untouched(field, now, replace)) {
                    true => TEXT_LIMIT.max(self.policy.limit),
                    false => TEXT_LIMIT,
                };
            }
            let done = matches!(last, Confirmation::Exact | Confirmation::LengthOnly);
            if done || self.device.now() - typed >= limit || !self.pause(self.policy.interval) {
                return Ok(last);
            }
        }
    }

    fn settle(
        &mut self,
        before: &UiTree,
        transition: Option<Duration>,
        fold: Option<Fold>,
        until: Option<Until>,
    ) -> (StopReason, Option<bool>, Option<crate::settle::Settled>) {
        let started = self.device.now();
        let mut met = until.map(|_| false);
        let mut settler = Settler::new(self.policy, before, self.device.now());
        if let Some(time) = transition {
            settler = settler.expect_transition(before, time);
        }
        if let Some(target) = fold {
            settler = settler.expect_fold(target, self.policy.transition);
        }
        let stop = loop {
            if self.interrupted {
                break StopReason::Interrupted;
            }
            let read = self.device.read_tree();
            let now = self.device.now();
            let stop = match read {
                Ok(tree) => {
                    met = until.map(|holds| holds(&tree));
                    settler.observe(tree.scoped(Scope::OnScreen), now)
                }
                Err(_) => settler.observe_failure(now),
            };
            let waits = stop == Some(StopReason::Settled)
                && met == Some(false)
                && now - started < self.policy.limit;
            if let Some(reason) = stop.filter(|_| !waits) {
                break reason;
            }
            self.pause(self.policy.interval);
        };
        (stop, met, settler.finish())
    }
}

impl Target {
    /// The elements in `tree` that it may mean.
    fn candidates<'a>(&'a self, tree: &'a UiTree) -> impl Iterator<Item = &'a Node> {
        tree.nodes.iter().filter(move |n| match self {
            Target::Element(element) => n.element == *element,
            Target::Query(query) => query.matches(n),
            Target::Point(_) => false,
        })
    }

    fn is_in(&self, tree: &UiTree) -> bool {
        matches!(self, Target::Point(_)) || self.candidates(tree).next().is_some()
    }

    fn frames(&self, tree: &UiTree) -> Vec<Option<Rect>> {
        self.candidates(tree).map(|n| n.frame).collect()
    }
}

fn targets(action: &Action) -> impl Iterator<Item = &Target> {
    let targets = match action {
        Action::Tap(t) | Action::LongPress(t, _) | Action::Pinch(t, _) => [Some(t), None],
        Action::Swipe(t, _) | Action::Type { field: t, .. } => [t.as_ref(), None],
        Action::Drag { from, to, .. } => [Some(from), Some(to)],
        Action::EdgeSwipe(_)
        | Action::Press { .. }
        | Action::PressButton(_)
        | Action::Rotate(_)
        | Action::Fold(_)
        | Action::Wait => [None, None],
    };
    targets.into_iter().flatten()
}

/// Where `action` first touches the screen, if it can and does.
fn aim(action: &Action, tree: &UiTree) -> Option<Aim> {
    let target = match action {
        Action::Type { field, .. } => {
            let field = field.as_ref()?;
            // It has the keyboard already, and isn't touched.
            if field.candidates(tree).any(|n| n.editing) {
                return None;
            }
            Some(field)
        }
        _ => targets(action).next(),
    };
    let (_, steps) = match action {
        Action::Type { .. } => (None, Vec::new()),
        _ => plan::<()>(action, tree).ok()?,
    };
    let touch = steps.iter().find_map(|step| match step.event {
        InputEvent::TouchDown { contacts, .. } => Some(match contacts {
            input::Contacts::One(at) | input::Contacts::Two(at, _) => at,
        }),
        _ => None,
    });
    let place = target.and_then(|t| locate::<()>(t, tree).ok());
    Some(Aim {
        at: touch.or(place.as_ref().map(|p| p.point))?,
        element: place.and_then(|p| Some((p.node?, p.area))),
        hold: match action {
            Action::LongPress(_, hold) => Some(*hold),
            _ => None,
        },
    })
}

/// Whether `action` touches the screen, if its target is there.
fn touches(action: &Action, tree: &UiTree) -> bool {
    match action {
        // A field that has the keyboard already isn't touched.
        Action::Type { field, .. } => {
            (field.as_ref()).is_some_and(|field| !field.candidates(tree).any(|n| n.editing))
        }
        Action::Press { .. }
        | Action::PressButton(_)
        | Action::Rotate(_)
        | Action::Fold(_)
        | Action::Wait => false,
        Action::Tap(_)
        | Action::LongPress(..)
        | Action::Swipe(..)
        | Action::Drag { .. }
        | Action::Pinch(..)
        | Action::EdgeSwipe(_) => true,
    }
}

/// How long the system may take over `action`, if it and not the app answers.
fn transition(action: &Action, policy: &SettlePolicy) -> Option<Duration> {
    match action {
        // These end with another process in front, so there is something to
        // wait for on a slow Mac.
        Action::PressButton(Button::Home) | Action::EdgeSwipe(Edge::Bottom) => Some(policy.limit),
        Action::EdgeSwipe(_) | Action::PressButton(_) | Action::Rotate(_) => {
            Some(policy.transition)
        }
        // A list comes to rest slower than its places tell, and until then a
        // tap only stops it.
        Action::Swipe(..) | Action::Drag { .. } => Some(policy.transition),
        _ => None,
    }
}

/// The target of an action and the steps that perform it. Typing has a plan of
/// its own, since it reads the device between steps.
fn plan<E>(action: &Action, tree: &UiTree) -> Result<(Option<Node>, Vec<Step>), ActError<E>> {
    let at = |target: &Target, steps: &dyn Fn(&Place) -> Vec<Step>| {
        let place = locate(target, tree)?;
        let steps = steps(&place);
        Ok((place.node, steps))
    };
    match action {
        Action::Tap(target) | Action::LongPress(target, _) => {
            let place = locate(target, tree)?;
            enabled(&place)?;
            let steps = match action {
                Action::LongPress(_, hold) => input::press(place.point, *hold),
                _ => input::tap(place.point),
            };
            Ok((place.node, steps))
        }
        Action::Swipe(Some(target), way) => at(target, &|p| input::swipe(p.area, *way)),
        Action::Swipe(None, way) => Ok((None, input::swipe(tree.screen.bounds(), *way))),
        Action::Pinch(target, scale) => at(target, &|p| input::pinch(p.area, *scale)),
        Action::Drag { from, to, time } => {
            let end = locate(to, tree)?.point;
            at(from, &|p| input::drag(p.point, end, *time))
        }
        Action::EdgeSwipe(edge) => Ok((None, input::edge_swipe(&tree.screen, *edge))),
        Action::Press { key, modifiers } => Ok((None, input::chord(modifiers, *key))),
        Action::PressButton(button) => Ok((None, input::button(*button))),
        Action::Rotate(orientation) => Ok((
            None,
            vec![Step {
                event: InputEvent::Rotate(*orientation),
                then: Duration::ZERO,
            }],
        )),
        Action::Fold(to) => {
            if tree.screen.fold == Some(*to) {
                return Ok((None, Vec::new()));
            }
            Ok((
                None,
                vec![Step {
                    event: InputEvent::Fold(*to),
                    then: Duration::ZERO,
                }],
            ))
        }
        Action::Wait => Ok((None, Vec::new())),
        Action::Type { .. } => unreachable!("typing is planned by `focus` and `typing_steps`"),
    }
}

#[cfg(test)]
mod tests;
