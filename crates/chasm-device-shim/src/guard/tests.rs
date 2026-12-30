use chasm_device_input::geometry::{Rotation, Screen, Size};
use chasm_device_input::tree::{ElementRef, Fingerprint, Kind, Unseen, UnseenReason};
use chasm_device_protocol::{Edge, Point};

use super::*;
use crate::secrets::Certainty;

const APP: i32 = 10;
const HOME: i32 = 1;
const OTHER: i32 = 20;

fn node(number: u32, kind: Kind, frame: Rect) -> Node {
    Node {
        element: ElementRef {
            number,
            fingerprint: Fingerprint::of("V", None, None),
        },
        parent: None,
        kind,
        class: "V".into(),
        identifier: None,
        label: None,
        value: None,
        placeholder: None,
        frame: Some(frame),
        visible: Some(frame),
        point: None,
        behind: None,
        secure: false,
        secret_len: None,
        editing: false,
        selected: false,
        disabled: false,
    }
}

fn plain(number: u32, text: &str) -> Node {
    let y = f64::from(number) * 100.0;
    Node {
        value: Some(text.into()),
        ..node(number, Kind::TextField, Rect::new(0.0, y, 300.0, 40.0))
    }
}

fn secure(number: u32, len: usize) -> Node {
    Node {
        secure: true,
        value: None,
        secret_len: Some(len),
        ..plain(number, "")
    }
}

/// A password field with the cursor in it.
fn editing(len: usize) -> Node {
    Node {
        editing: true,
        ..secure(1, len)
    }
}

const KEYS: Rect = Rect {
    x: 0.0,
    y: 500.0,
    width: 400.0,
    height: 300.0,
};

fn keyboard() -> Node {
    node(90, Kind::Keyboard, KEYS)
}

fn make_tree<const N: usize>(process: i32, nodes: [Node; N]) -> UiTree {
    let size = Size {
        width: 400.0,
        height: 800.0,
    };
    UiTree {
        process,
        screen: Screen {
            panel: size,
            scale: 3.0,
            rotation: Rotation::Upright,
            digitizer: 0,
            fold: None,
        },
        nodes: nodes.into(),
        unseen: Vec::new(),
        truncated: false,
        closing: false,
    }
}

struct Rig {
    guard: Guard,
    now: u64,
}

impl Rig {
    /// A guard that has seen a screen without a secret for long enough.
    fn new() -> Self {
        Self::with_guard(Guard::new(false))
    }

    fn strict() -> Self {
        Self::with_guard(Guard::strict(false))
    }

    fn with_guard(guard: Guard) -> Self {
        let mut rig = Rig {
            guard,
            now: 10_000 * MS,
        };
        assert_eq!(rig.look(APP, Taker::Nothing, []), stop(GapCause::Starting));
        rig.pass(600);
        assert!(rig.clear(Taker::Nothing, []));
        rig
    }

    fn pass(&mut self, ms: u64) {
        self.now += ms * MS;
    }

    fn look<const N: usize>(&mut self, process: i32, taker: Taker, nodes: [Node; N]) -> Verdict {
        self.look_with(process, taker, nodes, |_| true)
    }

    fn look_with<const N: usize>(
        &mut self,
        process: i32,
        taker: Taker,
        nodes: [Node; N],
        alive: impl Fn(i32) -> bool,
    ) -> Verdict {
        let tree = make_tree(process, nodes);
        let look = Look::from_tree(self.now, Focus { process, taker }, &tree);
        self.guard.look(&look, self.now + 10 * MS, alive)
    }

    fn look_keyboard<const N: usize>(
        &mut self,
        process: i32,
        taker: Taker,
        nodes: [Node; N],
        keyboard: Keyboard,
    ) -> Verdict {
        let tree = make_tree(process, nodes);
        let look = Look {
            at: self.now,
            focus: Focus { process, taker },
            tree: &tree,
            keyboard,
        };
        self.guard.look(&look, self.now + 10 * MS, |_| true)
    }

    fn clear<const N: usize>(&mut self, taker: Taker, nodes: [Node; N]) -> bool {
        matches!(self.look(APP, taker, nodes), Verdict::Clear(_))
    }

    fn input(&mut self, event: &InputEvent) -> TextFocus {
        let focus = match event {
            InputEvent::Touch { .. } => self.guard.touching(self.now),
            _ => self.guard.typing(self.now),
        };
        self.guard.input(event, &focus, self.now);
        focus
    }
}

fn stop(cause: GapCause) -> Verdict {
    Verdict::Stop(cause)
}

fn key(usage: u16) -> InputEvent {
    InputEvent::Key {
        usage,
        phase: Press::Down,
    }
}

fn touch(phase: TouchPhase, x: f32, y: f32) -> InputEvent {
    InputEvent::Touch {
        finger: 0,
        phase,
        at: Point::new(x, y),
        edge: None,
    }
}

const A: u16 = 0x04;

#[test]
fn a_secure_field_stops_the_recording_until_it_was_gone_for_a_while() {
    let mut rig = Rig::new();
    let secret = stop(GapCause::Secret);
    // An empty one that nobody types in is no secret.
    assert!(rig.clear(Taker::Nothing, [secure(1, 0)]));
    let focused = Node {
        editing: true,
        ..secure(1, 0)
    };
    assert_eq!(rig.look(APP, Taker::SecureField, [focused]), secret);
    // Nor does it take the focus once there is text in it.
    assert_eq!(rig.look(APP, Taker::Nothing, [secure(1, 5)]), secret);
    // Leaving the screen is an animation that shows it.
    rig.pass(100);
    assert_eq!(rig.look(APP, Taker::Nothing, []), secret);
    rig.pass(500);
    assert_eq!(rig.look(APP, Taker::Nothing, []), secret);
    rig.pass(100);
    let now = rig.now;
    let verdict = rig.look(APP, Taker::Nothing, []);
    assert_eq!(verdict, Verdict::Clear(now - MARGIN));
}

#[test]
fn a_shown_password_is_a_secret_still() {
    let secret = stop(GapCause::Secret);
    // The same field turned plain.
    let mut rig = Rig::new();
    rig.look(APP, Taker::SecureField, [secure(1, 3)]);
    assert_eq!(rig.look(APP, Taker::Field, [plain(1, "abc")]), secret);
    // While it shows, no field's text is known to be harmless.
    assert!(rig.input(&key(A)).hides(&key(A)));
    let (mut shown, mut other) = (plain(1, "abc"), plain(2, "me"));
    rig.guard.conceal(&mut shown);
    rig.guard.conceal(&mut other);
    assert!(shown.secure && shown.value.is_none());
    assert_eq!(other.value.as_deref(), Some("me"));

    // Another field in its place.
    let mut rig = Rig::new();
    rig.look(APP, Taker::SecureField, [secure(1, 3)]);
    let shown = Node {
        element: ElementRef {
            number: 7,
            fingerprint: Fingerprint::of("W", None, None),
        },
        ..plain(1, "abc")
    };
    assert_eq!(rig.look(APP, Taker::Field, [shown.clone()]), secret);
    rig.pass(5000);
    assert_eq!(rig.look(APP, Taker::Field, [shown]), secret);
}

#[test]
fn a_secret_that_an_app_shows_in_its_text_stops_the_recording() {
    let secret = stop(GapCause::Secret);
    let says = |text: &str| Node {
        label: Some(text.into()),
        ..node(5, Kind::Text, Rect::new(0.0, 300.0, 300.0, 20.0))
    };
    let mut rig = Rig::new();
    let secrets = Secrets::default();
    rig.guard.know(secrets.clone());
    secrets.learn("hunter2horse", Certainty::Sure);
    secrets.learn("Home", Certainty::Possible);
    assert!(rig.clear(Taker::Nothing, [says("Home")]));
    rig.look(APP, Taker::SecureField, [secure(1, 12)]);
    for _ in 0..3 {
        rig.pass(1000);
        let shown = says("You typed hunter2horse");
        assert_eq!(rig.look(APP, Taker::Nothing, [shown]), secret);
    }
    // The system shows a picture of an app that was left.
    assert_eq!(rig.look(HOME, Taker::Nothing, []), secret);
    assert_eq!(rig.look(APP, Taker::Nothing, [says("Welcome")]), secret);
    rig.pass(700);
    assert!(rig.clear(Taker::Nothing, [says("Welcome")]));
    // The secret is known after a restart of the device too.
    rig.guard.restarted();
    let field = plain(2, "hunter2horse");
    assert_eq!(rig.look(APP, Taker::Nothing, [field]), secret);
}

#[test]
fn a_secret_outlasts_its_app_being_in_front_but_not_its_process() {
    let mut rig = Rig::new();
    rig.look(APP, Taker::SecureField, [secure(1, 3)]);
    for _ in 0..5 {
        rig.pass(1000);
        let home = rig.look(HOME, Taker::Nothing, []);
        assert_eq!(home, stop(GapCause::Secret));
    }
    let gone = |p| p != APP;
    rig.look_with(HOME, Taker::Nothing, [], gone);
    rig.pass(700);
    let verdict = rig.look_with(HOME, Taker::Nothing, [], gone);
    assert!(matches!(verdict, Verdict::Clear(_)));
}

#[test]
fn a_keyboard_without_a_field_stops_it_unless_it_goes_away() {
    let mut rig = Rig::new();
    assert!(rig.clear(Taker::Field, [plain(1, "a"), keyboard()]));
    // On its way out.
    let looked = rig.look(APP, Taker::Nothing, [plain(1, "a"), keyboard()]);
    assert_eq!(looked, Verdict::Wait);
    rig.pass(300);
    assert!(rig.clear(Taker::Nothing, [plain(1, "a")]));
    // There to stay.
    rig.look(APP, Taker::Nothing, [keyboard()]);
    rig.pass(2100);
    let looked = rig.look(APP, Taker::Nothing, [keyboard()]);
    assert_eq!(looked, stop(GapCause::Unknown));
}

#[test]
fn an_app_that_doesnt_answer_is_trusted_unless_a_keyboard_was_up() {
    for (nodes, verdict) in [
        (vec![], None),
        (vec![keyboard()], Some(stop(GapCause::Unknown))),
    ] {
        let mut rig = Rig::new();
        match <[Node; 1]>::try_from(nodes) {
            Ok(nodes) => drop(rig.look(APP, Taker::Field, nodes)),
            Err(_) => drop(rig.look(APP, Taker::Field, [])),
        }
        assert_eq!(rig.guard.failed(rig.now), Verdict::Wait);
        rig.pass(2000);
        let failed = rig.guard.failed(rig.now);
        assert_eq!(failed, verdict.unwrap_or(Verdict::Clear(rig.now - MARGIN)));
    }
    // One that started before this shim's eyes shows no secret.
    let mut guard = Guard::new(false);
    guard.restarted();
    guard.failed(5000 * MS);
    assert_eq!(guard.failed(8000 * MS), Verdict::Clear(7900 * MS));
}

#[test]
fn a_device_that_was_off_needs_one_look_without_a_secret() {
    let fresh = || Rig {
        guard: Guard::new(true),
        now: 10_000 * MS,
    };
    // However long nothing can be read, that is no look.
    let mut rig = fresh();
    for _ in 0..20 {
        assert_eq!(rig.guard.failed(rig.now), stop(GapCause::Starting));
        rig.pass(500);
    }
    assert!(rig.clear(Taker::Nothing, []));

    // One with a secret, or what may be one, makes it as any other.
    let locked = |rig: &mut Rig| rig.look(APP, Taker::Nothing, [keyboard()]);
    let signing_in = |rig: &mut Rig| rig.look(APP, Taker::SecureField, [secure(1, 3)]);
    let typed = |rig: &mut Rig| {
        rig.input(&key(A));
        rig.look(APP, Taker::Nothing, [])
    };
    for (seen, cause) in [
        (&locked as &dyn Fn(&mut Rig) -> Verdict, GapCause::Unknown),
        (&signing_in, GapCause::Secret),
        (&typed, GapCause::Unknown),
    ] {
        let mut rig = fresh();
        assert_eq!(seen(&mut rig), stop(cause));
        rig.pass(600);
        assert_eq!(rig.look(APP, Taker::Nothing, []), stop(cause));
        rig.pass(600);
        assert!(rig.clear(Taker::Nothing, []));
    }
}

#[test]
fn only_keys_without_text_are_told_where_no_field_is_known() {
    let silent = [Key::ESCAPE.0, Key::RETURN.0, Key::TAB.0];
    // Letters, a digit, the space bar, delete, shift and one no one knows.
    let telling = [A, 0x1e, 0x2c, 0x2a, 0xe1, 0xffff];
    let unknown = Rig::new().guard.typing(0);
    assert_eq!(unknown, TextFocus::Unknown);
    let mut rig = Rig::new();
    rig.look(APP, Taker::SecureField, [secure(1, 3)]);
    let password = rig.input(&key(A));
    assert!(matches!(password, TextFocus::Secure { .. }));
    for usage in silent {
        assert!(!unknown.hides(&key(usage)));
        assert!(password.hides(&key(usage)));
        assert!(!enters_text(usage));
    }
    for usage in telling {
        assert!(unknown.hides(&key(usage)));
        assert!(password.hides(&key(usage)));
    }
    let text = "a".into();
    assert!(unknown.hides(&InputEvent::Text { text }));
}

#[test]
fn typing_is_open_only_into_a_field_seen_just_now() {
    let mut rig = Rig::new();
    rig.look(APP, Taker::Field, [plain(1, "")]);
    assert_eq!(rig.input(&key(A)), TextFocus::Plain);
    rig.pass(101);
    assert!(rig.guard.is_stale(rig.now));
    assert_eq!(rig.guard.typing(rig.now), TextFocus::Unknown);
    rig.look(APP, Taker::Field, [plain(1, "")]);
    // Tab may have gone to the password.
    rig.input(&key(Key::TAB.0));
    rig.pass(50);
    let early = Focus {
        process: APP,
        taker: Taker::Field,
    };
    rig.guard.note_focus(early, rig.now);
    assert_eq!(rig.guard.typing(rig.now), TextFocus::Unknown);
    rig.pass(100);
    rig.guard.note_focus(early, rig.now);
    assert_eq!(rig.guard.typing(rig.now), TextFocus::Plain);
}

#[test]
fn text_for_something_unknown_stops_the_recording() {
    let mut rig = Rig::new();
    rig.look(APP, Taker::Nothing, []);
    // Arrows enter nothing.
    rig.input(&key(Key::LEFT.0));
    rig.pass(200);
    assert!(rig.clear(Taker::Nothing, []));
    rig.input(&key(A));
    rig.pass(200);
    let looked = rig.look(APP, Taker::Nothing, []);
    assert_eq!(looked, stop(GapCause::Unknown));
}

#[test]
fn touches_on_the_keyboard_are_hidden_when_it_may_enter_a_secret() {
    let mut rig = Rig::new();
    let key_at = touch(TouchPhase::Down, 50.0, 600.0);
    let above = touch(TouchPhase::Down, 50.0, 100.0);
    let hides = |rig: &Rig, event: &InputEvent| rig.guard.touching(rig.now).hides(event);

    rig.look(APP, Taker::Field, [plain(1, ""), keyboard()]);
    rig.pass(1000);
    assert!(!hides(&rig, &key_at));
    // Return may have gone on to the password.
    rig.input(&touch(TouchPhase::Up, 390.0, 790.0));
    assert!(hides(&rig, &key_at) && !hides(&rig, &above));
    // Once the keyboard may be elsewhere, nothing is known until a look.
    rig.pass(500);
    assert!(hides(&rig, &above));
    rig.look(APP, Taker::SecureField, [secure(1, 0), keyboard()]);
    assert!(hides(&rig, &key_at) && !hides(&rig, &above));
    rig.look(APP, Taker::Nothing, []);
    assert!(!hides(&rig, &key_at));
}

#[test]
fn what_is_copied_is_open_only_where_no_secret_may_be() {
    let open = |rig: &Rig| rig.guard.copies_openly(rig.now);
    // Before anything was seen.
    assert!(!Guard::new(false).copies_openly(10_000 * MS));
    let mut rig = Rig::new();
    rig.look(APP, Taker::Field, [plain(1, "a word")]);
    assert!(open(&rig));
    // Text that is no field.
    rig.pass(700);
    assert!(rig.clear(Taker::Nothing, []) && open(&rig));
    // What was seen before may not be what is there now.
    rig.pass(1000);
    assert!(!open(&rig));
    rig.look(APP, Taker::SecureField, [secure(2, 5)]);
    assert!(!open(&rig));
    // The app shows the password.
    rig.pass(200);
    rig.look(APP, Taker::Field, [plain(2, "horse")]);
    assert!(!open(&rig));
    // Anything that isn't a field may show it from then on.
    rig.pass(200);
    rig.look(APP, Taker::Nothing, []);
    rig.pass(700);
    rig.look(APP, Taker::Nothing, []);
    assert!(!open(&rig));
}

/// Another app comes to the front, and enough time goes by.
fn leaves(rig: &mut Rig) -> Verdict {
    rig.pass(200);
    rig.look(OTHER, Taker::Nothing, []);
    rig.pass(700);
    rig.look(OTHER, Taker::Nothing, [])
}

fn button() -> InputEvent {
    InputEvent::Button {
        button: chasm_device_protocol::Button::Home,
        phase: Press::Down,
    }
}

#[test]
fn an_empty_password_field_of_an_app_that_was_left_is_no_secret() {
    let secret = stop(GapCause::Secret);
    let rig = || {
        let mut rig = Rig::new();
        rig.input(&touch(TouchPhase::Down, 200., 100.));
        rig.input(&touch(TouchPhase::Up, 200., 100.));
        rig.pass(500);
        assert_eq!(rig.look(APP, Taker::SecureField, [editing(0)]), secret);
        rig
    };
    let mut left = rig();
    left.input(&button());
    assert!(matches!(leaves(&mut left), Verdict::Clear(_)));
    // What is done in the other app doesn't touch it.
    left.input(&touch(TouchPhase::Down, 200., 100.));
    left.input(&touch(TouchPhase::Up, 200., 100.));
    left.pass(700);
    assert!(matches!(
        left.look(OTHER, Taker::Nothing, []),
        Verdict::Clear(_)
    ));
    // Back in front it is what it was.
    assert_eq!(left.look(APP, Taker::SecureField, [editing(0)]), secret);

    // A swipe from the edge enters nothing.
    let mut swiped = rig();
    for phase in [TouchPhase::Down, TouchPhase::Move, TouchPhase::Up] {
        let edge = (phase == TouchPhase::Down).then_some(Edge::Bottom);
        let mut event = touch(phase, 200., 790.);
        if let InputEvent::Touch { edge: from, .. } = &mut event {
            *from = edge;
        }
        swiped.input(&event);
    }
    assert!(matches!(leaves(&mut swiped), Verdict::Clear(_)));

    // It has text in it.
    let mut full = Rig::new();
    full.look(APP, Taker::SecureField, [editing(3)]);
    full.input(&button());
    assert_eq!(leaves(&mut full), secret);
}

#[test]
fn what_may_have_been_entered_as_the_app_was_left_keeps_its_field_a_secret() {
    let secret = stop(GapCause::Secret);
    let text = InputEvent::Text { text: "abc".into() };
    let tap = touch(TouchPhase::Down, 200., 100.);
    for event in [key(A), text, tap] {
        let mut rig = Rig::new();
        rig.look(APP, Taker::SecureField, [editing(0)]);
        rig.input(&event);
        // Before what it did shows.
        rig.pass(100);
        rig.look(APP, Taker::SecureField, [editing(0)]);
        rig.input(&button());
        assert_eq!(leaves(&mut rig), secret, "{event:?}");
    }
    // Which app is in front isn't known.
    let mut rig = Rig::new();
    rig.look(APP, Taker::SecureField, [editing(0)]);
    rig.pass(500);
    rig.input(&button());
    rig.pass(50);
    rig.input(&key(A));
    assert_eq!(leaves(&mut rig), secret);
}

/// A letter right after Tab, from a plain field, and the looks after it.
fn tabs(rig: &mut Rig, then: Taker) -> [Verdict; 2] {
    rig.look(APP, Taker::Field, [plain(1, "me")]);
    rig.input(&key(Key::TAB.0));
    rig.pass(50);
    assert_eq!(rig.input(&key(A)), TextFocus::Unknown);
    rig.pass(50);
    let first = rig.look(APP, then, [plain(1, "me"), plain(2, "a")]);
    rig.pass(150);
    [first, rig.look(APP, then, [plain(1, "me"), plain(2, "a")])]
}

#[test]
fn a_letter_between_two_plain_fields_drops_no_picture() {
    let mut rig = Rig::new();
    let [first, then] = tabs(&mut rig, Taker::Field);
    assert_eq!(first, Verdict::Wait);
    assert!(matches!(then, Verdict::Clear(_)));

    // An app's own view for a passcode says nothing of itself.
    let unknown = stop(GapCause::Unknown);
    assert_eq!(tabs(&mut Rig::new(), Taker::Nothing)[1], unknown);
    let mut own = Rig::new();
    own.look(APP, Taker::Nothing, []);
    own.input(&key(A));
    own.pass(200);
    assert_eq!(own.look(APP, Taker::Field, [plain(1, "")]), unknown);

    // Nor is it let by where any app has had a password field,
    let mut had = Rig::new();
    had.look(OTHER, Taker::Nothing, [secure(9, 0)]);
    had.pass(700);
    had.look(APP, Taker::Field, [plain(1, "me")]);
    assert_eq!(tabs(&mut had, Taker::Field), [unknown; 2]);

    // or while the focus goes on moving.
    let mut moves = Rig::new();
    moves.look(APP, Taker::Field, [plain(1, "")]);
    for _ in 0..30 {
        moves.input(&key(Key::TAB.0));
        moves.input(&key(A));
        moves.pass(100);
        moves.look(APP, Taker::Field, [plain(1, "")]);
    }
    assert_eq!(moves.guard.stopped(), Some(GapCause::Unknown));
}

#[test]
fn immediate_invalidation_discards_stale_hidden_and_focus_state() {
    let mut rig = Rig::strict();
    let tap_down = touch(TouchPhase::Down, 50.0, 100.0);
    // Start from a clean, known Hidden state.
    assert!(rig.clear(Taker::Nothing, []));
    assert_eq!(rig.guard.touching(rig.now), TextFocus::Plain);

    // Explicit invalidation (e.g. window, focus, or rotation change) clears
    // cached focus and keyboard immediately, with no 250ms Hidden grace.
    let before = rig.now;
    rig.pass(10);
    rig.guard.invalidate(rig.now);
    assert_eq!(rig.guard.touching(rig.now), TextFocus::Unknown);
    assert!(rig.guard.touching(rig.now).hides(&tap_down));
    assert_eq!(rig.guard.typing(rig.now), TextFocus::Unknown);
    assert!(!rig.guard.copies_openly(rig.now));

    // A late look started before the invalidation cannot clear video or restore
    // Hidden/Plain state.
    let stale_tree = make_tree(APP, []);
    let stale_look = Look::from_tree(
        before,
        Focus {
            process: APP,
            taker: Taker::Nothing,
        },
        &stale_tree,
    );
    assert_eq!(
        rig.guard.look(&stale_look, rig.now + 10 * MS, |_| true),
        Verdict::Wait
    );
    assert_eq!(rig.guard.touching(rig.now), TextFocus::Unknown);

    // A fresh look taken after invalidation restores clear state.
    rig.pass(10);
    assert!(rig.clear(Taker::Nothing, []));
    assert_eq!(rig.guard.touching(rig.now), TextFocus::Plain);

    // Under strict policy, delivering input immediately invalidates too.
    assert_eq!(rig.input(&tap_down), TextFocus::Plain);
    assert_eq!(rig.guard.touching(rig.now), TextFocus::Unknown);
    assert!(rig.guard.touching(rig.now).hides(&tap_down));
}

#[test]
fn strict_failed_and_observation_lost_never_clear_undecided_frames() {
    // Previously hidden keyboard under strict policy: even a single failure
    // immediately stops Unknown so undecided buffered frames are discarded,
    // and a clean look before CLEAR_FOR cannot release the failed interval.
    let mut rig = Rig::strict();
    assert!(rig.clear(Taker::Nothing, []));
    assert_eq!(rig.guard.failed(rig.now), stop(GapCause::Unknown));
    assert_eq!(rig.guard.touching(rig.now), TextFocus::Unknown);
    rig.pass(500);
    assert_eq!(rig.look(APP, Taker::Nothing, []), stop(GapCause::Unknown));
    rig.pass(600);
    assert!(rig.clear(Taker::Nothing, []));

    // Restarted strict guard also never clears on failure.
    let mut guard = Guard::strict(false);
    guard.restarted();
    assert_eq!(guard.failed(5000 * MS), stop(GapCause::Unknown));
    assert_eq!(guard.failed(8000 * MS), stop(GapCause::Unknown));

    // Explicit observation_lost (helper disconnect) immediately invalidates and
    // stops Unknown without waiting or clearing.
    let mut rig = Rig::new();
    assert!(rig.clear(Taker::Nothing, []));
    assert_eq!(rig.guard.observation_lost(rig.now), stop(GapCause::Unknown));
    assert_eq!(rig.guard.touching(rig.now), TextFocus::Unknown);

    // If already stopped for Secret, observation_lost preserves Secret.
    let mut rig = Rig::strict();
    assert_eq!(
        rig.look(APP, Taker::SecureField, [secure(1, 3)]),
        stop(GapCause::Secret)
    );
    assert_eq!(rig.guard.observation_lost(rig.now), stop(GapCause::Secret));
}

#[test]
fn explicit_unknown_keyboard_hides_input_and_pauses_video_safely() {
    let mut rig = Rig::strict();
    let tap_down = touch(TouchPhase::Down, 50.0, 100.0);

    // Even when focus claims a plain field, explicit Keyboard::Unknown hides
    // taps and keys and holds video undecided until resolved or timed out.
    assert_eq!(
        rig.look_keyboard(APP, Taker::Field, [plain(1, "a")], Keyboard::Unknown),
        Verdict::Wait
    );
    assert!(rig.guard.touching(rig.now).hides(&tap_down));
    assert!(rig.guard.typing(rig.now).hides(&key(A)));
    assert!(!rig.guard.copies_openly(rig.now));

    rig.pass(2100);
    assert_eq!(
        rig.look_keyboard(APP, Taker::Field, [plain(1, "a")], Keyboard::Unknown),
        stop(GapCause::Unknown)
    );

    // Under strict policy, a partial/unseen tree cannot claim Keyboard::Hidden.
    let mut rig = Rig::strict();
    let mut partial = make_tree(APP, []);
    partial.unseen.push(Unseen {
        element: None,
        frame: None,
        reason: UnseenReason::OtherProcess,
    });
    let look = Look {
        at: rig.now,
        focus: Focus {
            process: APP,
            taker: Taker::Nothing,
        },
        tree: &partial,
        keyboard: Keyboard::Hidden,
    };
    assert_eq!(
        rig.guard.look(&look, rig.now + 10 * MS, |_| true),
        Verdict::Wait
    );
    assert!(rig.guard.touching(rig.now).hides(&tap_down));
}

#[test]
fn revealed_password_with_strict_guard_never_emits_plaintext_or_records() {
    let mut rig = Rig::strict();
    let secret = stop(GapCause::Secret);
    assert_eq!(rig.look(APP, Taker::SecureField, [editing(5)]), secret);

    // Password is revealed (isPassword flips false, focus becomes Field).
    let mut revealed = Node {
        editing: true,
        ..plain(1, "hunter2")
    };
    assert_eq!(rig.look(APP, Taker::Field, [revealed.clone()]), secret);
    assert!(rig.guard.typing(rig.now).hides(&key(A)));
    assert!(!rig.guard.copies_openly(rig.now));

    // Conceal always strips plaintext for remembered or secure fields.
    rig.guard.conceal(&mut revealed);
    assert!(revealed.secure);
    assert!(revealed.value.is_none());
    assert_eq!(revealed.secret_len, Some(7));

    // Even if a node arrives with secure=true and a leaked value, conceal strips it.
    let mut leaked = Node {
        secure: true,
        value: Some("secret".into()),
        secret_len: None,
        ..plain(99, "")
    };
    rig.guard.conceal(&mut leaked);
    assert!(leaked.secure);
    assert!(leaked.value.is_none());
    assert_eq!(leaked.secret_len, Some(6));

    // Secret-bearing labels and placeholders are stripped as well.
    let mut labelled = Node {
        label: Some("hunter2".into()),
        placeholder: Some("Password: hunter2".into()),
        ..plain(1, "hunter2")
    };
    rig.guard.conceal(&mut labelled);
    assert!(labelled.secure);
    assert!(labelled.value.is_none());
    assert!(labelled.label.is_none());
    assert!(labelled.placeholder.is_none());
}

#[test]
fn strict_focus_only_reply_cannot_expose_gesture_before_ime_arrives() {
    let mut rig = Rig::strict();
    let tap_down = touch(TouchPhase::Down, 50.0, 100.0);
    assert!(rig.clear(Taker::Nothing, []));

    // After invalidation, a focus-only reply without a fresh IME observation
    // must keep touching, typing, and copying closed.
    rig.pass(10);
    rig.guard.invalidate(rig.now);
    rig.pass(10);
    rig.guard.note_focus(
        Focus {
            process: APP,
            taker: Taker::Field,
        },
        rig.now,
    );
    assert_eq!(rig.guard.touching(rig.now), TextFocus::Unknown);
    assert!(rig.guard.touching(rig.now).hides(&tap_down));
    assert_eq!(rig.guard.typing(rig.now), TextFocus::Unknown);
    assert!(!rig.guard.copies_openly(rig.now));

    // A direct focus change to SecureField after a Hidden look cannot reuse
    // the older Hidden keyboard state.
    rig.pass(10);
    assert!(rig.clear(Taker::Nothing, []));
    rig.pass(10);
    rig.guard.note_focus(
        Focus {
            process: APP,
            taker: Taker::SecureField,
        },
        rig.now,
    );
    assert_eq!(rig.guard.touching(rig.now), TextFocus::Unknown);
    assert!(rig.guard.touching(rig.now).hides(&tap_down));
}

#[test]
fn strict_superseded_and_incomplete_looks_never_clear() {
    // Older Hidden look finishing after a newer Keyboard::Unknown observation.
    let mut rig = Rig::strict();
    assert!(rig.clear(Taker::Nothing, []));
    let old_at = rig.now + 10 * MS;
    rig.pass(20);
    let newer_tree = make_tree(APP, []);
    rig.guard
        .note_tree_with_keyboard(&newer_tree, Keyboard::Unknown, rig.now);
    let old_tree = make_tree(APP, []);
    let old_look = Look {
        at: old_at,
        focus: Focus {
            process: APP,
            taker: Taker::Nothing,
        },
        tree: &old_tree,
        keyboard: Keyboard::Hidden,
    };
    assert_eq!(
        rig.guard.look(&old_look, rig.now + 10 * MS, |_| true),
        Verdict::Wait
    );

    // Older Hidden look finishing after a newer SecureField focus-only reply.
    let mut rig = Rig::strict();
    assert!(rig.clear(Taker::Nothing, []));
    let old_at = rig.now + 10 * MS;
    rig.pass(20);
    rig.guard.note_focus(
        Focus {
            process: APP,
            taker: Taker::SecureField,
        },
        rig.now,
    );
    let old_tree = make_tree(APP, []);
    let old_look = Look::from_tree(
        old_at,
        Focus {
            process: APP,
            taker: Taker::Nothing,
        },
        &old_tree,
    );
    assert_eq!(
        rig.guard.look(&old_look, rig.now + 10 * MS, |_| true),
        stop(GapCause::Secret)
    );

    // Incomplete tree with a visible IME (Keyboard::At) and plain focus must
    // still not clear in strict mode.
    let mut rig = Rig::strict();
    let mut truncated = make_tree(APP, [plain(1, "a"), keyboard()]);
    truncated.truncated = true;
    let look = Look::from_tree(
        rig.now,
        Focus {
            process: APP,
            taker: Taker::Field,
        },
        &truncated,
    );
    assert_eq!(
        rig.guard.look(&look, rig.now + 10 * MS, |_| true),
        Verdict::Wait
    );
}

#[test]
fn password_location_survives_intervening_tree_and_unknown_contents_stay_secret() {
    let secret = stop(GapCause::Secret);

    // Secure field -> same-process dialog without it -> replacement plain field
    // at the original location stays secret.
    let mut rig = Rig::strict();
    assert_eq!(rig.look(APP, Taker::SecureField, [secure(1, 3)]), secret);
    rig.pass(100);
    // Same-process dialog hides the password field temporarily.
    assert_eq!(rig.look(APP, Taker::Nothing, []), secret);
    rig.pass(700);
    let mut replacement = Node {
        element: ElementRef {
            number: 7,
            fingerprint: Fingerprint::of("W", None, None),
        },
        ..plain(1, "abc")
    };
    assert_eq!(rig.look(APP, Taker::Field, [replacement.clone()]), secret);
    rig.guard.conceal(&mut replacement);
    assert!(replacement.secure);
    assert!(replacement.value.is_none());

    // Unfocused secure field with unknown contents (secret_len=None, value=None)
    // stays secret under strict mode until positively empty.
    let mut rig = Rig::strict();
    assert_eq!(rig.look(APP, Taker::SecureField, [secure(1, 3)]), secret);
    let unknown_contents = Node {
        secure: true,
        value: None,
        secret_len: None,
        editing: false,
        ..plain(1, "")
    };
    rig.pass(1000);
    assert_eq!(
        rig.look(APP, Taker::Nothing, [unknown_contents.clone()]),
        secret
    );
    rig.pass(1000);
    assert_eq!(rig.look(APP, Taker::Nothing, [unknown_contents]), secret);
}

#[test]
fn superseded_look_cannot_reopen_input_and_strict_history_never_evicts_live_owners() {
    let secret = stop(GapCause::Secret);
    let key_at = touch(TouchPhase::Down, 50.0, 600.0);

    // 1. Invalidate, start a plain Field look at t, receive a newer tree with
    //    an editing secure field + Keyboard::At at t+20, then finish the older
    //    look. The superseded focus must not be installed.
    let mut rig = Rig::strict();
    rig.pass(10);
    rig.guard.invalidate(rig.now);
    let old_at = rig.now + 10 * MS;
    rig.pass(30);
    let newer_tree = make_tree(APP, [editing(3), keyboard()]);
    rig.guard
        .note_tree_with_keyboard(&newer_tree, keyboard_from_tree(&newer_tree), rig.now);
    let old_tree = make_tree(APP, [plain(2, "a")]);
    let old_look = Look::from_tree(
        old_at,
        Focus {
            process: APP,
            taker: Taker::Field,
        },
        &old_tree,
    );
    assert_eq!(
        rig.guard.look(&old_look, rig.now + 10 * MS, |_| true),
        secret
    );
    assert!(rig.guard.touching(rig.now).hides(&key_at));

    // 2. iOS policy preserves immediate-only replacement: an intervening empty
    //    tree releases an unrelated plain search field at the same coordinates.
    let mut ios = Rig::new();
    assert_eq!(ios.look(APP, Taker::SecureField, [secure(1, 3)]), secret);
    ios.pass(100);
    assert_eq!(ios.look(APP, Taker::Nothing, []), secret);
    ios.pass(700);
    let mut search = Node {
        element: ElementRef {
            number: 7,
            fingerprint: Fingerprint::of("Search", None, None),
        },
        ..plain(1, "cats")
    };
    assert!(matches!(
        ios.look(APP, Taker::Field, [search.clone()]),
        Verdict::Clear(_)
    ));
    ios.guard.conceal(&mut search);
    assert!(!search.secure && search.value.as_deref() == Some("cats"));

    // 3. Strict policy retains >MAX_FIELDS protected locations while the owner
    //    process is alive.
    let mut rig = Rig::strict();
    for i in 1..=65u32 {
        assert_eq!(rig.look(APP, Taker::SecureField, [secure(i, 3)]), secret);
        rig.pass(10);
    }
    // Dialog hides all 65 fields.
    assert_eq!(rig.look(APP, Taker::Nothing, []), secret);
    rig.pass(700);
    let mut first_revealed = Node {
        element: ElementRef {
            number: 999,
            fingerprint: Fingerprint::of("W", None, None),
        },
        ..plain(1, "secret1")
    };
    assert_eq!(
        rig.look(APP, Taker::Field, [first_revealed.clone()]),
        secret
    );
    rig.guard.conceal(&mut first_revealed);
    assert!(first_revealed.secure && first_revealed.value.is_none());

    // 4. Strict conceal suppresses unverified protected labels even when value
    //    is already None and secrets store never learned the keystrokes.
    let mut scrubbed_val = Node {
        label: Some("hunter2".into()),
        value: None,
        secret_len: Some(7),
        ..plain(1, "")
    };
    rig.guard.conceal(&mut scrubbed_val);
    assert!(scrubbed_val.secure);
    assert!(scrubbed_val.label.is_none());
}
