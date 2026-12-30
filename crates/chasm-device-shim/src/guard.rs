//! Whether the screen, or what is typed, may be a secret.
//!
//! The [`Guard`] is told of every look at the interface and of every input,
//! and from that says two things. Where typed text goes, which decides
//! whether input is written to the journal. And whether the pictures up to a
//! moment may be written: nothing shows a secret on its own account, so what
//! was recorded waits until a later look finds no secret, and is dropped if
//! one does.
//!
//! What it goes by:
//!
//! - A secure field has the focus or has text in it. It shows the last
//!   character typed for a moment, and all of it if the app has a button for
//!   that.
//! - Such a field stays a secret when the app turns it into a plain one, or
//!   puts a plain one in its place. It stays one while another app is in
//!   front, since the system shows pictures of the app it left. One that was
//!   empty then, and into which nothing can have been entered since it was
//!   looked at, has nothing to show there.
//! - Any text on the screen has a secret in it that was entered before.
//! - Something that isn't known to be a field takes the keyboard. Apps' own
//!   views for passcodes are like that.

use std::time::Duration;

use chasm_device_input::geometry::Rect;
use chasm_device_input::keys::Key;
use chasm_device_input::tree::{Focus, Node, Taker, UiTree};
use chasm_device_protocol::journal::GapCause;
use chasm_device_protocol::{InputEvent, Press, Rect as ProtocolRect, TouchPhase};

use crate::backend::{Keyboard, TextFocus};
use crate::secrets::Secrets;

const MS: u64 = 1_000_000;
/// How long input may take to move the focus on iOS. A look from before then
/// says nothing about what comes after.
pub const FOCUS_MOVES: u64 = 150 * MS;
/// How soon after input a keyboard can be on the screen on iOS, and by when it
/// has its place.
const KEYBOARD_COMES: u64 = 250 * MS;
pub const KEYBOARD_THERE: u64 = 400 * MS;
/// How long what is known of the focus holds while text is entered: an app
/// may go on to the next field by itself.
const TYPING_HOLDS: u64 = 100 * MS;
/// The interface may be on the screen this long before a look finds it.
const MARGIN: u64 = 100 * MS;
/// How long the screen must have been without a secret. Transitions show
/// what the interface no longer has.
const CLEAR_FOR: u64 = 600 * MS;
/// How long it may stay unclear what the screen shows. A keyboard on its
/// way out belongs to no field, and an app that starts doesn't answer.
const DOUBT: u64 = 2000 * MS;
/// Fields remembered beyond those that hold a secret now.
const MAX_FIELDS: usize = 64;
/// Fields within this many points of each other are in the same place.
const SAME_PLACE: f64 = 12.0;

/// Timing and failure policy for a backend's [`Guard`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GuardPolicy {
    /// How long input may take to move focus before a look counts as fresh.
    pub focus_settle: u64,
    /// How long after stirring input a prior keyboard state may still be used.
    pub keyboard_grace: u64,
    /// How long after stirring input keyboard geometry is assumed to have
    /// settled.
    pub keyboard_settle: u64,
    /// Whether a sustained look failure may clear video when the keyboard was
    /// previously hidden.
    pub clear_on_failure: bool,
    /// Whether any delivered input immediately invalidates cached focus and
    /// keyboard observations until a fresh look arrives.
    pub invalidate_on_input: bool,
    /// Whether [`Keyboard::Hidden`] or clear verdicts require a complete tree
    /// (neither truncated nor missing unseen regions).
    pub require_complete_tree: bool,
    /// Whether open input/touch verdicts require a fresh explicit IME
    /// observation at least as new as the current focus.
    pub require_explicit_ime: bool,
    /// Whether a secure field with unknown contents (`secret_len` and `value`
    /// both `None`) is treated as still holding a secret.
    pub require_positive_empty: bool,
    /// Whether protected field locations persist across intermediate trees for
    /// as long as the owning process stays alive.
    pub persist_secret_locations: bool,
    /// Whether labels and placeholders on protected nodes are always stripped
    /// during concealment even when raw value text is unavailable.
    pub scrub_protected_labels: bool,
    /// Whether a complete tree showing a different foreground process clears
    /// active secret display for background processes while retaining their
    /// secret field identities if they return to the foreground.
    pub background_apps_hidden: bool,
}

impl GuardPolicy {
    /// Policy matching iOS Simulator accessibility and keyboard timing.
    pub const fn ios() -> Self {
        Self {
            focus_settle: FOCUS_MOVES,
            keyboard_grace: KEYBOARD_COMES,
            keyboard_settle: KEYBOARD_THERE,
            clear_on_failure: true,
            invalidate_on_input: false,
            require_complete_tree: false,
            require_explicit_ime: false,
            require_positive_empty: false,
            persist_secret_locations: false,
            scrub_protected_labels: false,
            background_apps_hidden: false,
        }
    }

    /// Strict policy for backends (such as Android) that invalidate
    /// immediately on state changes, require explicit IME certainty, and never
    /// authorize undecided video frames when observation fails.
    pub const fn strict() -> Self {
        Self {
            focus_settle: 0,
            keyboard_grace: 0,
            keyboard_settle: 0,
            clear_on_failure: false,
            invalidate_on_input: true,
            require_complete_tree: true,
            require_explicit_ime: true,
            require_positive_empty: true,
            persist_secret_locations: true,
            scrub_protected_labels: true,
            background_apps_hidden: true,
        }
    }
}

impl Default for GuardPolicy {
    fn default() -> Self {
        Self::ios()
    }
}

/// One look at the interface.
pub struct Look<'a> {
    /// When it began.
    pub at: u64,
    pub focus: Focus,
    pub tree: &'a UiTree,
    /// Explicit on-screen keyboard state observed for this look.
    pub keyboard: Keyboard,
}

impl<'a> Look<'a> {
    /// Builds a look whose keyboard state is derived from `tree`.
    pub fn from_tree(at: u64, focus: Focus, tree: &'a UiTree) -> Self {
        Self {
            at,
            focus,
            tree,
            keyboard: keyboard_from_tree(tree),
        }
    }
}

/// Derives an explicit [`Keyboard`] state from a tree's keyboard node.
pub fn keyboard_from_tree(tree: &UiTree) -> Keyboard {
    tree.keyboard().map_or(Keyboard::Hidden, |area| {
        Keyboard::At(ProtocolRect {
            x: area.x as f32,
            y: area.y as f32,
            width: area.width as f32,
            height: area.height as f32,
        })
    })
}

/// Whether the key of a USB HID usage enters characters, alone or with others
/// held.
pub fn enters_text(usage: u16) -> bool {
    matches!(usage, 0x04..=0x27 | 0x2c..=0x38 | 0x54..=0x57 | 0x59..=0x64 | 0x67 | 0x87..=0x8b)
}

/// What to do with the recording.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    /// Pictures up to this time may be written.
    Clear(u64),
    /// Not known yet. Look again.
    Wait,
    /// End it without what isn't cleared.
    Stop(GapCause),
}

#[derive(Default)]
pub struct Guard {
    policy: GuardPolicy,
    /// Fields that are or were secure, the latest last.
    fields: Vec<Field>,
    focus: Option<(u64, Focus)>,
    /// When the last look at the tree began, and its explicit keyboard state.
    tree: Option<(u64, Keyboard)>,
    /// The last input that may have moved the focus.
    stirred: u64,
    /// Any observation taken before this timestamp is stale and cannot clear
    /// video or authorize open input.
    invalidated: u64,
    /// The last input that may have been a secret.
    entered: Option<(u64, GapCause)>,
    /// All of that input came while the focus moved on from a plain field.
    moving_on: bool,
    /// Processes that had a secure field, or one that was taken for a secret.
    secretive: Vec<i32>,
    /// The last input that may have changed what a field holds.
    touched: u64,
    /// The touch that goes on is a gesture of the system's.
    swiping: bool,
    /// Another process's part of the screen wasn't read.
    partial: bool,
    doubt_since: Option<u64>,
    /// Why nothing is recorded, and since when nothing speaks for it.
    stopped: Option<(GapCause, Option<u64>)>,
    /// The device had just started when this began, and nothing seen or
    /// entered since may be a secret.
    fresh: bool,
    secrets: Secrets,
    /// The processes whose text had one of them when last seen.
    telling: Vec<i32>,
}

#[derive(Debug)]
struct Field {
    process: i32,
    number: u32,
    frame: Option<Rect>,
    /// It had the focus or text in it when last seen.
    holds: bool,
    /// It has held a secret (or been focused as one) at this location, retained
    /// across intermediate trees while the owner process is alive.
    had_secret: bool,
    /// It wasn't secure when last seen.
    revealed: bool,
    /// It was secure and empty when last seen, and nothing can have been
    /// entered into it since.
    empty: bool,
}

impl Guard {
    /// Nothing is recorded before a look has found no secret. One is enough
    /// if the device is `fresh`: it was off until just now, so there is no
    /// secret from before that the screen may show for longer than the
    /// interface has it.
    pub fn new(fresh: bool) -> Self {
        Self::with_policy(fresh, GuardPolicy::ios())
    }

    /// Creates a guard with [`GuardPolicy::strict`], for backends that require
    /// immediate invalidation, explicit IME certainty, and fail-closed
    /// observation.
    pub fn strict(fresh: bool) -> Self {
        Self::with_policy(fresh, GuardPolicy::strict())
    }

    /// Creates a guard with an explicit [`GuardPolicy`].
    pub fn with_policy(fresh: bool, policy: GuardPolicy) -> Self {
        Self {
            policy,
            stopped: Some((GapCause::Starting, None)),
            fresh,
            ..Self::default()
        }
    }

    /// Goes by these secrets, which are learned as they are entered.
    pub fn know(&mut self, secrets: Secrets) {
        self.secrets = secrets;
    }

    /// The device was off, so nothing from before is on the screen.
    pub fn restarted(&mut self) {
        let tree = self
            .policy
            .clear_on_failure
            .then_some((0, Keyboard::Hidden));
        *self = Self {
            policy: self.policy,
            tree,
            secrets: self.secrets.clone(),
            ..Self::default()
        };
    }

    /// Immediately invalidates cached focus and keyboard observations, e.g. on
    /// focus, input, window, or rotation changes.
    ///
    /// Any observation taken before `now` is treated as stale and cannot clear
    /// video or authorize open input.
    pub fn invalidate(&mut self, now: u64) {
        self.stirred = self.stirred.max(now);
        self.invalidated = self.invalidated.max(now);
        self.focus = None;
        self.tree = None;
    }

    /// Observation was lost (for example, the guest accessibility helper
    /// disconnected or yielded). Invalidates cached state and stops recording
    /// immediately so undecided frames are never cleared.
    pub fn observation_lost(&mut self, now: u64) -> Verdict {
        self.invalidate(now);
        self.doubt_since = None;
        self.stop(GapCause::Unknown)
    }

    /// Why nothing may be recorded now, if so.
    pub fn stopped(&self) -> Option<GapCause> {
        self.stopped.map(|(cause, _)| cause)
    }

    /// Takes in a look, which was finished at `now`. `alive` tells whether a
    /// process still runs.
    pub fn look(&mut self, look: &Look, now: u64, alive: impl Fn(i32) -> bool) -> Verdict {
        self.fields.retain(|f| alive(f.process));
        self.telling.retain(|p| alive(*p));
        self.secretive.retain(|p| alive(*p));
        let superseded = self.tree.is_some_and(|(last, _)| last > look.at)
            || self.focus.is_some_and(|(last, _)| last > look.at);
        let effective_keyboard = self.effective_keyboard(look.tree, look.keyboard);
        self.note_tree_with_keyboard(look.tree, effective_keyboard, look.at);
        self.note_focus(look.focus, look.at);
        let front = look.focus.process;
        let whole = !look.tree.truncated && look.tree.unseen.is_empty();
        let foreground_confirmed = self.policy.background_apps_hidden
            && whole
            && look.at >= self.invalidated
            && front != 0
            && look.tree.process == front;
        let left_empty = |f: &Field| f.empty && front != 0 && front != f.process;
        let hidden_in_background = |f: &Field| {
            foreground_confirmed && f.process != front && look.tree.get(f.number).is_none()
        };
        let shown = self
            .fields
            .iter()
            .any(|f| f.holds && !left_empty(f) && !hidden_in_background(f));
        let shown = shown
            || if foreground_confirmed {
                self.telling.contains(&front)
            } else {
                !self.telling.is_empty()
            };
        let newer_secure_focus = self
            .focus
            .is_some_and(|(_, f)| f.taker == Taker::SecureField);
        let cause = if shown || look.focus.taker == Taker::SecureField || newer_secure_focus {
            Some(GapCause::Secret)
        } else if let Some((at, cause)) = self.entered
            && look.at < at + CLEAR_FOR
        {
            // Entered on the way from one plain field to the next, where no
            // app has a secret one. Where it went is known once the focus has
            // come to rest.
            if self.moving_on && self.stopped.is_none() && self.secretive.is_empty() {
                if look.at < self.invalidated
                    || look.at < at.max(self.stirred) + self.policy.focus_settle
                {
                    return self.doubt(now, true);
                }
                let whole = !look.tree.truncated && look.tree.unseen.is_empty();
                (!whole || !self.is_plain(look.focus)).then_some(cause)
            } else {
                Some(cause)
            }
        } else {
            None
        };
        if let Some(cause) = cause {
            self.doubt_since = None;
            return self.stop(cause);
        }
        // A look started before an invalidation, superseded by a newer
        // observation, with an unknown keyboard, or with a keyboard up while
        // no plain field has focus, cannot clear.
        let uncertain = look.at < self.invalidated
            || (self.policy.require_explicit_ime && superseded)
            || effective_keyboard == Keyboard::Unknown
            || matches!(self.tree, Some((_, Keyboard::Unknown)))
            || (look.focus.taker != Taker::Field && matches!(effective_keyboard, Keyboard::At(_)));
        if uncertain {
            if matches!(self.stopped, Some((GapCause::Starting, _))) {
                return self.stop(GapCause::Unknown);
            }
            return self.doubt(now, true);
        }
        self.doubt_since = None;
        self.clear(look.at)
    }

    /// A look failed.
    pub fn failed(&mut self, now: u64) -> Verdict {
        if !self.policy.clear_on_failure {
            return self.observation_lost(now);
        }
        let typing = !matches!(self.tree, Some((_, Keyboard::Hidden)));
        self.doubt(now, typing)
    }

    fn effective_keyboard(&self, tree: &UiTree, keyboard: Keyboard) -> Keyboard {
        if self.policy.require_complete_tree && (tree.truncated || !tree.unseen.is_empty()) {
            Keyboard::Unknown
        } else {
            keyboard
        }
    }

    fn ime_uncertain(&self) -> bool {
        if matches!(self.tree, Some((_, Keyboard::Unknown))) {
            return true;
        }
        if !self.policy.require_explicit_ime {
            return false;
        }
        match (self.focus, self.tree) {
            (_, None) => true,
            (Some((focus_at, _)), Some((tree_at, _))) => tree_at < focus_at,
            (None, Some(_)) => false,
        }
    }

    fn doubt(&mut self, now: u64, typing: bool) -> Verdict {
        let since = *self.doubt_since.get_or_insert(now);
        if let Some((cause, quiet)) = &mut self.stopped {
            *quiet = None;
            return Verdict::Stop(*cause);
        }
        match now - since < DOUBT {
            true => Verdict::Wait,
            false if typing => self.stop(GapCause::Unknown),
            false => self.clear(now),
        }
    }

    fn stop(&mut self, cause: GapCause) -> Verdict {
        // What it is once it is known.
        let cause = match self.stopped {
            Some((GapCause::Secret, _)) => GapCause::Secret,
            _ => cause,
        };
        self.stopped = Some((cause, None));
        self.fresh = false;
        Verdict::Stop(cause)
    }

    fn clear(&mut self, at: u64) -> Verdict {
        if let Some((cause, quiet)) = &mut self.stopped {
            let since = *quiet.get_or_insert(at);
            if at < since + CLEAR_FOR && !self.fresh {
                return Verdict::Stop(*cause);
            }
            self.stopped = None;
            self.fresh = false;
        }
        Verdict::Clear(at.saturating_sub(MARGIN))
    }

    /// Takes in what the tree says, deriving keyboard state from the tree.
    pub fn note_tree(&mut self, tree: &UiTree, at: u64) {
        self.note_tree_with_keyboard(tree, keyboard_from_tree(tree), at);
    }

    /// Takes in what the tree says with an explicit [`Keyboard`] observation.
    pub fn note_tree_with_keyboard(&mut self, tree: &UiTree, keyboard: Keyboard, at: u64) {
        if self.tree.is_some_and(|(last, _)| last > at) {
            return;
        }
        let fresh = at >= self.invalidated;
        if fresh {
            self.tree = Some((at, self.effective_keyboard(tree, keyboard)));
            self.partial = !tree.unseen.is_empty();
        }
        let process = tree.process;
        // What was entered before may not show yet.
        let settled = at >= self.touched + KEYBOARD_THERE;
        let empty = |node: &Node| settled && node.secure && node.secret_len == Some(0);
        let require_positive_empty = self.policy.require_positive_empty;
        let holds = |node: &Node, protected: bool| {
            node.editing
                || node.secret_len.is_some_and(|len| len > 0)
                || node.value.as_ref().is_some_and(|v| !v.is_empty())
                || (protected
                    && require_positive_empty
                    && node.secret_len.is_none()
                    && node.value.is_none())
        };
        // Another process's part that wasn't read may have what is missing.
        let whole = !tree.truncated && tree.unseen.is_empty();
        let mut missing = Vec::new();
        for field in self.fields.iter_mut().filter(|f| f.process == process) {
            match tree.get(field.number) {
                Some(node) if fresh => {
                    field.frame = node.frame;
                    field.holds = holds(node, true);
                    field.had_secret |= field.holds;
                    field.revealed = !node.secure;
                    field.empty = empty(node);
                }
                Some(node) => {
                    // Pre-invalidation read can only make state more conservative.
                    field.holds |= holds(node, true);
                    field.had_secret |= field.holds;
                    field.revealed |= !node.secure;
                    field.empty &= empty(node);
                }
                None if fresh && whole => {
                    missing.extend(field.frame.filter(|_| field.holds));
                    field.holds = false;
                }
                None => {}
            }
        }
        let tells = |node: &Node| {
            let texts = [&node.label, &node.value, &node.placeholder];
            (texts.into_iter().flatten()).any(|text| self.secrets.shows(text))
        };
        let told = tree.nodes.iter().any(tells);
        if told || (fresh && whole) {
            self.telling.retain(|p| *p != process);
        }
        if told {
            self.telling.push(process);
        }
        let secret_frames: Vec<Rect> = if self.policy.persist_secret_locations {
            self.fields
                .iter()
                .filter(|f| f.process == process && f.had_secret && tree.get(f.number).is_none())
                .filter_map(|f| f.frame)
                .collect()
        } else {
            missing
        };
        for node in &tree.nodes {
            let replaces = |old: &Rect| node.frame.is_some_and(|f| f.is_near(old, SAME_PLACE));
            let revealed = !node.secure
                && node.kind.is_text_input()
                && holds(node, false)
                && secret_frames.iter().any(replaces);
            if (node.secure || revealed) && !self.is_secret(node.element.number) {
                let held = holds(node, true);
                self.fields.push(Field {
                    process,
                    number: node.element.number,
                    frame: node.frame,
                    holds: held,
                    had_secret: held,
                    revealed,
                    empty: empty(node),
                });
                self.note_secretive(process);
            }
        }
        while self.fields.len() > MAX_FIELDS
            && let Some(old) = self
                .fields
                .iter()
                .position(|f| !f.holds && (!self.policy.persist_secret_locations || !f.had_secret))
        {
            self.fields.remove(old);
        }
    }

    fn note_secretive(&mut self, process: i32) {
        if !self.secretive.contains(&process) {
            self.secretive.push(process);
        }
    }

    pub fn note_focus(&mut self, focus: Focus, at: u64) {
        if focus.taker == Taker::SecureField {
            self.note_secretive(focus.process);
        }
        if at < self.invalidated {
            return;
        }
        if self.policy.require_explicit_ime && self.tree.is_some_and(|(tree_at, _)| tree_at > at) {
            return;
        }
        if self.focus.is_none_or(|(last, _)| last <= at) {
            if self.policy.require_explicit_ime
                && self.tree.is_some_and(|(tree_at, _)| tree_at < at)
                && (self.focus.is_some_and(|(_, prev)| prev != focus)
                    || focus.taker == Taker::SecureField)
            {
                self.tree = None;
            }
            self.focus = Some((at, focus));
        }
    }

    /// Takes in a lightweight focus + explicit IME observation (such as
    /// Android's `OP_FOCUS`) without walking the full UI tree.
    pub fn note_focus_with_keyboard(&mut self, focus: Focus, keyboard: Keyboard, at: u64) {
        if focus.taker == Taker::SecureField {
            self.note_secretive(focus.process);
        }
        if at < self.invalidated {
            return;
        }
        if self.tree.is_some_and(|(tree_at, _)| tree_at > at) {
            return;
        }
        self.tree = Some((at, keyboard));
        if self.focus.is_none_or(|(last, _)| last <= at) {
            self.focus = Some((at, focus));
        }
    }

    /// Takes `node`, which is about to get a secret, for a secret from here on.
    pub fn keep_secret(&mut self, process: i32, node: &Node) {
        self.note_secretive(process);
        if !self.is_secret(node.element.number) {
            self.fields.push(Field {
                process,
                number: node.element.number,
                frame: node.frame,
                holds: true,
                had_secret: true,
                revealed: !node.secure,
                empty: false,
            });
        }
    }

    /// Whether an element is a secret, whatever it says of itself. Its
    /// number is no other's in any process.
    pub fn is_secret(&self, number: u32) -> bool {
        self.fields.iter().any(|f| f.number == number)
    }

    /// Marks an element that is a secret as such and strips any plaintext value
    /// or secret-bearing label/placeholder.
    pub fn conceal(&self, node: &mut Node) {
        if node.secure || self.is_secret(node.element.number) {
            node.secure = true;
            let taken = node.value.take();
            if let Some(v) = &taken {
                node.secret_len.get_or_insert_with(|| v.chars().count());
            }
            if self.policy.scrub_protected_labels {
                node.label = None;
                node.placeholder = None;
            } else if let Some(v) = taken.filter(|v| !v.is_empty()) {
                if node.label.as_deref().is_some_and(|l| l.contains(&v)) {
                    node.label = None;
                }
                if node.placeholder.as_deref().is_some_and(|p| p.contains(&v)) {
                    node.placeholder = None;
                }
            }
        }
        if node.label.as_deref().is_some_and(|l| self.secrets.shows(l)) {
            node.label = None;
        }
        if node
            .placeholder
            .as_deref()
            .is_some_and(|p| self.secrets.shows(p))
        {
            node.placeholder = None;
        }
    }

    /// Input was delivered at `now` that went where [`Self::focus`] said.
    pub fn input(&mut self, event: &InputEvent, focus: &TextFocus, now: u64) {
        self.note_touched(event, now);
        let stirs = match event {
            InputEvent::Touch { phase, .. } => {
                matches!(phase, TouchPhase::Up | TouchPhase::Cancel)
            }
            InputEvent::Key { usage, .. } => [Key::RETURN, Key::TAB, Key::ESCAPE]
                .iter()
                .any(|k| k.0 == *usage),
            InputEvent::Text { text } => text.0.contains(['\n', '\t']),
            InputEvent::Button { .. } | InputEvent::Rotate { .. } | InputEvent::Fold { .. } => true,
        };
        if stirs {
            self.stirred = now;
        }
        let enters = match event {
            InputEvent::Key { usage, phase } => *phase == Press::Down && enters_text(*usage),
            InputEvent::Text { .. } => true,
            _ => false,
        };
        if enters && focus.hides(event) {
            let cause = match focus {
                TextFocus::Secure { .. } => GapCause::Secret,
                _ => GapCause::Unknown,
            };
            let known = self.focus.is_some_and(|(_, focus)| self.is_plain(focus));
            let moving_on = cause == GapCause::Unknown && known && self.is_stale(now);
            let recent = self.entered.filter(|(at, _)| now < at + CLEAR_FOR);
            self.moving_on = moving_on && (recent.is_none() || self.moving_on);
            // Nothing that comes after a secret makes it none.
            let cause = match recent {
                Some((_, GapCause::Secret)) => GapCause::Secret,
                _ => cause,
            };
            self.entered = Some((now, cause));
        }
        if self.policy.invalidate_on_input {
            self.invalidate(now);
        }
    }

    /// Forgets that the fields are empty that `event` may enter something
    /// into: those of the app in front, and all where that isn't known.
    fn note_touched(&mut self, event: &InputEvent, now: u64) {
        let types = match event {
            InputEvent::Touch { phase, edge, .. } => {
                if *phase == TouchPhase::Down {
                    self.swiping = edge.is_some();
                }
                if self.swiping {
                    return;
                }
                false
            }
            InputEvent::Key { .. } | InputEvent::Text { .. } => true,
            InputEvent::Button { .. } | InputEvent::Rotate { .. } | InputEvent::Fold { .. } => {
                return;
            }
        };
        self.touched = now;
        let front = self.focus.filter(|(at, focus)| {
            let known = match types {
                true => !self.is_stale(now),
                // Another app's part of the screen can be touched as well.
                false => {
                    *at >= self.invalidated
                        && *at >= self.stirred + self.policy.focus_settle
                        && !self.partial
                }
            };
            known && focus.process != 0
        });
        for field in &mut self.fields {
            field.empty &= front.is_some_and(|(_, focus)| focus.process != field.process);
        }
    }

    /// When a look at the focus is due, if none has been since the last
    /// input or invalidation that may have moved it.
    pub fn focus_due(&self) -> Option<u64> {
        let due = self
            .invalidated
            .max(self.stirred + self.policy.focus_settle);
        self.focus.is_none_or(|(at, _)| at < due).then_some(due)
    }

    /// The same for a look at the tree.
    pub fn tree_due(&self) -> Option<u64> {
        let due = self
            .invalidated
            .max(self.stirred + self.policy.keyboard_settle);
        self.tree.is_none_or(|(at, _)| at < due).then_some(due)
    }

    /// Whether text entered now needs a fresh look at the focus.
    pub fn is_stale(&self, now: u64) -> bool {
        self.focus.is_none_or(|(at, _)| {
            at < self.invalidated
                || at < self.stirred + self.policy.focus_settle
                || now > at + TYPING_HOLDS
        })
    }

    /// Where text entered at `now` goes.
    pub fn typing(&self, now: u64) -> TextFocus {
        if self.is_stale(now) || self.ime_uncertain() {
            return TextFocus::Unknown;
        }
        match self.focus {
            Some((_, focus)) if self.is_plain(focus) => TextFocus::Plain,
            Some((_, focus)) if matches!(focus.taker, Taker::Field | Taker::SecureField) => {
                TextFocus::Secure {
                    keyboard: self.keyboard(now),
                }
            }
            _ => TextFocus::Unknown,
        }
    }

    /// Whether what is copied at `now` is known to be no secret: from a plain
    /// field, or where nothing was seen that may be one.
    pub fn copies_openly(&self, now: u64) -> bool {
        if self.ime_uncertain() {
            return false;
        }
        match self.typing(now) {
            TextFocus::Plain => true,
            TextFocus::Secure { .. } => false,
            TextFocus::Unknown => {
                let front = self.focus.map(|(_, focus)| focus.process);
                !self.is_stale(now)
                    && self.stopped.is_none()
                    && front.is_some_and(|p| p != 0 && !self.secretive.contains(&p))
            }
        }
    }

    /// Whether what a touch at `now` presses may enter a secret.
    pub fn touching(&self, now: u64) -> TextFocus {
        let Some((at, focus)) = self.focus else {
            return TextFocus::Unknown;
        };
        if self.ime_uncertain() {
            return TextFocus::Unknown;
        }
        // An own view that takes the keyboard says nothing.
        let quiet = focus.taker == Taker::Nothing
            && matches!(self.tree, Some((tree_at, Keyboard::Hidden)) if tree_at >= self.invalidated);
        if at >= self.invalidated
            && at >= self.stirred + self.policy.focus_settle
            && (quiet || self.is_plain(focus))
        {
            return TextFocus::Plain;
        }
        TextFocus::Secure {
            keyboard: self.keyboard(now),
        }
    }

    /// Whether the focus is in a field that never was a secret. Which field
    /// it is isn't told, so none is while one shows its secret.
    fn is_plain(&self, focus: Focus) -> bool {
        let revealed = |f: &Field| f.process == focus.process && f.revealed && f.holds;
        focus.taker == Taker::Field && !self.fields.iter().any(revealed)
    }

    fn keyboard(&self, now: u64) -> Keyboard {
        if self.ime_uncertain() {
            return Keyboard::Unknown;
        }
        match self.tree {
            Some((at, keyboard))
                if at >= self.invalidated
                    && (at >= self.stirred + self.policy.keyboard_settle
                        || now < self.stirred + self.policy.keyboard_grace) =>
            {
                keyboard
            }
            _ => Keyboard::Unknown,
        }
    }
}

/// How long to let the focus be asked for before text is entered anyway, as
/// a secret.
pub const FOCUS_ANSWERS: Duration = Duration::from_millis(40);
/// The same for an action's text, which nobody waits for as they do for the
/// letters they type. A busy Mac takes longer to answer, and text taken for
/// a secret is hidden from then on wherever it shows.
pub const FOCUS_ANSWERS_ACTION: Duration = Duration::from_secs(2);
/// The same for a copy, which stays on the device if the answer is late.
pub const FOCUS_ANSWERS_COPY: Duration = Duration::from_millis(500);

#[cfg(test)]
mod tests;

#[cfg(test)]
mod strict_app_switch_tests {
    use super::*;
    use chasm_device_input::geometry::{Rect, Rotation, Screen, Size};
    use chasm_device_input::tree::{ElementRef, Fingerprint, Kind};

    fn make_tree(process: i32, nodes: Vec<Node>) -> UiTree {
        UiTree {
            process,
            screen: Screen {
                panel: Size {
                    width: 400.0,
                    height: 800.0,
                },
                rotation: Rotation::Upright,
                scale: 2.0,
                digitizer: 0,
                fold: None,
            },
            nodes,
            unseen: Vec::new(),
            truncated: false,
            closing: false,
        }
    }

    fn field_node(
        number: u32,
        secure: bool,
        value: Option<&str>,
        secret_len: Option<usize>,
    ) -> Node {
        Node {
            element: ElementRef {
                number,
                fingerprint: Fingerprint::of("EditText", None, None),
            },
            parent: None,
            kind: Kind::TextField,
            class: "android.widget.EditText".to_owned(),
            identifier: None,
            label: Some("Password".to_owned()),
            value: value.map(str::to_owned),
            placeholder: None,
            frame: Some(Rect {
                x: 20.0,
                y: 100.0,
                width: 300.0,
                height: 48.0,
            }),
            visible: Some(Rect {
                x: 20.0,
                y: 100.0,
                width: 300.0,
                height: 48.0,
            }),
            point: None,
            behind: None,
            secure,
            secret_len,
            editing: false,
            selected: false,
            disabled: false,
        }
    }

    #[test]
    fn strict_switching_apps_resumes_recording_and_reengages_on_return() {
        const APP_A: i32 = 10;
        const APP_B: i32 = 20;
        let mut guard = Guard::strict(false);
        let mut now = 1_000 * MS;

        // 1. Enter password in app A -> recording stops with Secret.
        let pw_a = field_node(1, true, None, Some(7));
        let tree_a = make_tree(APP_A, vec![pw_a.clone()]);
        let look_a = Look {
            at: now,
            focus: Focus {
                process: APP_A,
                taker: Taker::SecureField,
            },
            tree: &tree_a,
            keyboard: Keyboard::Hidden,
        };
        assert_eq!(
            guard.look(&look_a, now, |_| true),
            Verdict::Stop(GapCause::Secret)
        );

        // 2. Switch to app B with a complete tree -> recording resumes after CLEAR_FOR.
        let plain_b = field_node(2, false, Some("hello"), None);
        let tree_b = make_tree(APP_B, vec![plain_b]);
        now += 100 * MS;
        let look_b1 = Look {
            at: now,
            focus: Focus {
                process: APP_B,
                taker: Taker::Nothing,
            },
            tree: &tree_b,
            keyboard: Keyboard::Hidden,
        };
        // First look in app B starts the CLEAR_FOR quiet period.
        assert_eq!(
            guard.look(&look_b1, now, |_| true),
            Verdict::Stop(GapCause::Secret)
        );
        now += CLEAR_FOR;
        let look_b2 = Look {
            at: now,
            focus: Focus {
                process: APP_B,
                taker: Taker::Nothing,
            },
            tree: &tree_b,
            keyboard: Keyboard::Hidden,
        };
        assert!(
            matches!(guard.look(&look_b2, now, |_| true), Verdict::Clear(_)),
            "recording must resume once a complete tree confirms app B is in front"
        );

        // 3. Return to app A where the password field is now revealed (plain):
        //    concealment and recording pause must re-engage immediately.
        now += 100 * MS;
        let mut revealed_a = field_node(1, false, Some("hunter2"), None);
        let tree_a_back = make_tree(APP_A, vec![revealed_a.clone()]);
        let look_a_back = Look {
            at: now,
            focus: Focus {
                process: APP_A,
                taker: Taker::Nothing,
            },
            tree: &tree_a_back,
            keyboard: Keyboard::Hidden,
        };
        assert_eq!(
            guard.look(&look_a_back, now, |_| true),
            Verdict::Stop(GapCause::Secret),
            "returning to app A must immediately re-pause recording"
        );
        guard.conceal(&mut revealed_a);
        assert!(
            revealed_a.secure,
            "retained field identity must stay secure"
        );
        assert!(
            revealed_a.value.is_none(),
            "revealed password value must be stripped"
        );
    }

    #[test]
    fn strict_event_seq_invalidation_at_same_timestamp_does_not_reject_observation() {
        const APP_A: i32 = 10;
        let mut guard = Guard::strict(true);
        let at = 1_000 * MS;

        // Simulate read_observation observing a new event_seq and invalidating
        // at `at`, then passing that same `at` into Look / note_focus_with_keyboard.
        guard.invalidate(at);
        let tree = make_tree(APP_A, vec![field_node(1, false, Some("hi"), None)]);
        let look = Look {
            at,
            focus: Focus {
                process: APP_A,
                taker: Taker::Field,
            },
            tree: &tree,
            keyboard: Keyboard::Hidden,
        };
        assert!(
            matches!(guard.look(&look, at + 5 * MS, |_| true), Verdict::Clear(_)),
            "fresh observation at post-invalidation timestamp must not be rejected as stale"
        );
        assert_eq!(guard.typing(at + 5 * MS), TextFocus::Plain);

        // Same for lightweight OP_FOCUS path (`note_focus_with_keyboard`).
        let at2 = at + 50 * MS;
        guard.invalidate(at2);
        guard.note_focus_with_keyboard(
            Focus {
                process: APP_A,
                taker: Taker::Field,
            },
            Keyboard::Hidden,
            at2,
        );
        assert_eq!(guard.typing(at2 + 5 * MS), TextFocus::Plain);
    }
}
