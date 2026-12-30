use super::*;
use crate::testing::{node, tree};
use crate::tree::{Kind, UnseenReason};

const MS: Duration = Duration::from_millis(1);

/// A scripted app: `react` changes the screen for each event, and `later`
/// holds screens that appear at a time.
struct Script {
    screen: UiTree,
    later: Vec<(Duration, UiTree)>,
    react: fn(&InputEvent, Duration, &mut Script),
    sent: Vec<InputEvent>,
    now: Duration,
    layout: KeyLayout,
    interrupt_at: Option<Duration>,
    failing_until: Duration,
    refuses_input: bool,
    /// Until when a sheet slides in.
    moving_until: Duration,
    /// Where it was told that an action goes.
    aimed: Vec<Aim>,
    editing_style: EditingStyle,
    prefers_set_value: bool,
}

impl Script {
    fn new(screen: UiTree, react: fn(&InputEvent, Duration, &mut Script)) -> Self {
        Self {
            screen,
            later: Vec::new(),
            react,
            sent: Vec::new(),
            now: Duration::ZERO,
            layout: KeyLayout::Us,
            interrupt_at: None,
            failing_until: Duration::ZERO,
            refuses_input: false,
            moving_until: Duration::ZERO,
            aimed: Vec::new(),
            editing_style: EditingStyle::Ios,
            prefers_set_value: false,
        }
    }

    fn act(&mut self, action: Action) -> Result<Outcome, ActError<&'static str>> {
        self.act_until(action, None)
    }

    fn act_until(
        &mut self,
        action: Action,
        until: Option<Until>,
    ) -> Result<Outcome, ActError<&'static str>> {
        act(self, &action, until, SettlePolicy::default())
    }
}

impl Device for Script {
    type Error = &'static str;

    fn read_tree(&mut self) -> Result<UiTree, &'static str> {
        self.now += 10 * MS;
        if self.now < self.failing_until {
            return Err("not ready");
        }
        while let Some(i) = self.later.iter().position(|(at, _)| *at <= self.now) {
            self.screen = self.later.remove(i).1;
        }
        Ok(self.screen.clone())
    }

    fn is_at_rest(&mut self) -> bool {
        self.now >= self.moving_until
    }

    fn send(&mut self, event: &InputEvent) -> Result<(), &'static str> {
        if self.refuses_input {
            return Err("no input");
        }
        self.sent.push(event.clone());
        (self.react)(event, self.now, self);
        Ok(())
    }

    fn key_layout(&mut self) -> Result<KeyLayout, &'static str> {
        Ok(self.layout)
    }

    fn now(&self) -> Duration {
        self.now
    }

    fn wait(&mut self, time: Duration) -> bool {
        self.now += time;
        self.interrupt_at.is_none_or(|at| self.now < at)
    }

    fn aim(&mut self, aim: &Aim) {
        self.aimed.push(aim.clone());
    }

    fn editing_style(&self) -> EditingStyle {
        self.editing_style
    }

    fn prefers_set_value(&self, _field: &Node) -> bool {
        self.prefers_set_value
    }
}

fn labelled(label: &str) -> Target {
    Target::Query(Query {
        label: Some(label.into()),
        ..Query::default()
    })
}

fn tapped_at(events: &[InputEvent]) -> Point {
    match events[0] {
        InputEvent::TouchDown {
            contacts: input::Contacts::One(p),
            ..
        } => p,
        ref other => panic!("not a touch: {other:?}"),
    }
}

fn nothing(_: &InputEvent, _: Duration, _: &mut Script) {}

#[test]
fn a_reused_view_is_stale_and_never_touched() {
    let old = node(1, Kind::Cell, "Row 1").element;
    let mut app = Script::new(tree([node(1, Kind::Cell, "Row 20")]), nothing);
    match app.act(Action::Tap(Target::Element(old))) {
        Err(ActError::Stale { now: Some(now) }) => assert_eq!(now.name(), "Row 20"),
        other => panic!("{other:?}"),
    }
    let gone = node(9, Kind::Cell, "x").element;
    let result = app.act(Action::Tap(Target::Element(gone)));
    assert!(matches!(result, Err(ActError::Stale { now: None })));
    assert!(app.sent.is_empty());
}

#[test]
fn a_target_that_cannot_be_touched_is_refused() {
    let mut below = node(1, Kind::Button, "Below");
    below.visible = None;
    let twins = [node(2, Kind::Button, "Twin"), node(3, Kind::Button, "Twin")];
    let mut app = Script::new(tree([below].into_iter().chain(twins)), nothing);
    let mut tap = |target| app.act(Action::Tap(target)).unwrap_err();
    assert!(matches!(tap(labelled("Below")), ActError::OffScreen(_)));
    assert!(matches!(tap(labelled("Twin")), ActError::Ambiguous(all) if all.len() == 2));
    assert!(matches!(tap(labelled("Nope")), ActError::NotFound { .. }));
    let outside = Target::Point(Point::new(-1.0, 5.0));
    assert!(matches!(tap(outside), ActError::PointOffScreen(_)));
    assert!(app.sent.is_empty());
}

#[test]
fn a_switch_named_as_its_row_is_tapped_on_its_knob() {
    let mut row = node(1, Kind::Switch, "Wi-Fi");
    row.visible = Some(Rect::new(20.0, 100.0, 360.0, 50.0));
    let mut knob = node(2, Kind::Switch, "");
    knob.label = None;
    knob.parent = Some(0);
    knob.visible = Some(Rect::new(310.0, 110.0, 60.0, 30.0));
    let mut app = Script::new(tree([row, knob]), nothing);
    let done = act(
        &mut app,
        &Action::Tap(labelled("Wi-Fi")),
        None,
        SettlePolicy::default(),
    )
    .unwrap();
    assert_eq!(tapped_at(&app.sent), Point::new(340.0, 125.0));
    assert_eq!(done.target.unwrap().name(), "Wi-Fi");
}

#[test]
fn the_keyboard_and_alerts_cover_what_is_under_them() {
    let place = |n: &mut Node, y, height| {
        n.frame = Some(Rect::new(0.0, y, 400.0, height));
        n.visible = n.frame;
    };
    let mut keyboard = node(1, Kind::Keyboard, "Keyboard");
    place(&mut keyboard, 500.0, 300.0);
    let mut key = node(2, Kind::Key, "q");
    place(&mut key, 510.0, 40.0);
    key.parent = Some(0);
    let mut under = node(3, Kind::Button, "Under");
    place(&mut under, 600.0, 40.0);
    let mut half = node(4, Kind::Button, "Half");
    place(&mut half, 460.0, 100.0);
    let mut app = Script::new(tree([keyboard, key, under, half]), nothing);
    let covered = app.act(Action::Tap(labelled("Under")));
    assert!(matches!(covered, Err(ActError::Covered { .. })));
    app.act(Action::Tap(labelled("q"))).unwrap();
    app.sent.clear();
    app.act(Action::Tap(labelled("Half"))).unwrap();
    assert_eq!(tapped_at(&app.sent).y, 480.0);

    let mut ok = node(6, Kind::Button, "OK");
    ok.parent = Some(1);
    let mut app = Script::new(
        tree([
            node(1, Kind::Button, "Behind"),
            node(5, Kind::Alert, "Sure?"),
            ok,
        ]),
        nothing,
    );
    let behind = app.act(Action::Tap(labelled("Behind")));
    assert!(matches!(behind, Err(ActError::Covered { by, .. }) if by == "an alert (\"Sure?\")"));
    app.act(Action::Tap(labelled("OK"))).unwrap();
}

#[test]
fn a_tab_bar_covers_the_rows_that_go_on_under_it() {
    let place = |n: &mut Node, parent, y, height| {
        n.frame = Some(Rect::new(0.0, y, 400.0, height));
        n.visible = n.frame;
        n.parent = parent;
    };
    let mut nodes = [
        node(1, Kind::Table, "List"),
        node(2, Kind::Cell, "Under"),
        node(3, Kind::Cell, "Half"),
        node(4, Kind::Other, "Tab Bar"),
        node(5, Kind::Tab, "Home"),
    ];
    place(&mut nodes[0], None, 0.0, 800.0);
    place(&mut nodes[1], Some(0), 740.0, 60.0);
    place(&mut nodes[2], Some(0), 680.0, 60.0);
    place(&mut nodes[3], None, 720.0, 80.0);
    nodes[3].class = "UITabBar".into();
    place(&mut nodes[4], Some(3), 725.0, 50.0);
    let mut app = Script::new(tree(nodes), nothing);
    let covered = app.act(Action::Tap(labelled("Under"))).unwrap_err();
    assert_eq!(
        covered.to_string(),
        r#""Under" is behind the tab bar; scroll a little further"#
    );
    app.act(Action::Tap(labelled("Half"))).unwrap();
    assert_eq!(tapped_at(&app.sent).y, 700.0);
    app.act(Action::Tap(labelled("Home"))).unwrap();
}

#[test]
fn a_tab_bar_at_the_top_leaves_what_is_below_it() {
    let place = |n: &mut Node, parent, y, height| {
        n.frame = Some(Rect::new(0.0, y, 400.0, height));
        n.visible = n.frame;
        n.parent = parent;
    };
    let mut nodes = [
        node(1, Kind::ScrollView, "Page"),
        node(2, Kind::Image, "Tall"),
        node(3, Kind::Cell, "Half"),
        node(4, Kind::Cell, "Under"),
        node(5, Kind::Collection, "Bar"),
        node(6, Kind::Tab, "Home"),
        node(7, Kind::Other, "Home's own"),
        node(8, Kind::Keyboard, "Keyboard"),
    ];
    place(&mut nodes[0], None, 0.0, 800.0);
    place(&mut nodes[1], Some(0), 0.0, 800.0);
    place(&mut nodes[2], Some(0), 40.0, 60.0);
    // More of it is above the bar than below.
    place(&mut nodes[3], Some(0), 0.0, 76.0);
    place(&mut nodes[4], None, 30.0, 40.0);
    place(&mut nodes[5], Some(4), 30.0, 40.0);
    place(&mut nodes[6], Some(5), 30.0, 40.0);
    place(&mut nodes[7], None, 500.0, 300.0);
    for part in &mut nodes[5..7] {
        part.class = "_UIFloatingTabBarItemView".into();
    }
    let mut app = Script::new(tree(nodes), nothing);
    let mut tapped = |name| {
        app.sent.clear();
        app.act(Action::Tap(labelled(name)))
            .map(|_| tapped_at(&app.sent).y)
    };
    // Between the bar and the keyboard.
    assert_eq!(tapped("Tall"), Ok(285.0));
    assert_eq!(tapped("Half"), Ok(85.0));
    assert!(matches!(tapped("Under"), Err(ActError::Covered { .. })));
    assert_eq!(tapped("Home"), Ok(50.0));
}

#[test]
fn an_interruption_lifts_the_finger_and_ends_the_action() {
    let mut app = Script::new(tree([node(1, Kind::Button, "Go")]), nothing);
    app.interrupt_at = Some(100 * MS);
    let drag = Action::Drag {
        from: labelled("Go"),
        to: Target::Point(Point::new(300.0, 700.0)),
        time: Duration::from_secs(1),
    };
    let outcome = app.act(drag.clone()).unwrap();
    assert_eq!(outcome.stop, StopReason::Interrupted);
    assert_eq!(app.sent.last(), Some(&InputEvent::TouchUp));
    assert!(app.sent.len() < 10, "the rest of the drag was dropped");

    app.sent.clear();
    assert!(matches!(app.act(drag), Err(ActError::Interrupted)));
    assert!(app.sent.is_empty(), "nothing starts after an interruption");
}

#[test]
fn a_failure_says_whether_anything_was_sent() {
    let mut app = Script::new(tree([node(1, Kind::Button, "Go")]), nothing);
    app.refuses_input = true;
    let result = app.act(Action::Tap(labelled("Go")));
    assert!(matches!(result, Err(ActError::Device { sent: false, .. })));

    let mut app = Script::new(tree([node(1, Kind::Button, "Go")]), |_, _, app| {
        app.refuses_input = true;
    });
    let result = app.act(Action::Tap(labelled("Go")));
    assert!(matches!(result, Err(ActError::Device { sent: true, .. })));
}

#[test]
fn an_app_that_is_still_launching_is_waited_for() {
    let mut app = Script::new(tree([node(1, Kind::Button, "Go")]), nothing);
    app.failing_until = Duration::from_secs(1);
    app.act(Action::Tap(labelled("Go"))).unwrap();
    app.failing_until = Duration::from_secs(60);
    let result = app.act(Action::Tap(labelled("Go")));
    assert!(matches!(result, Err(ActError::Device { sent: false, .. })));
}

#[test]
fn a_screen_that_arrives_late_is_in_the_result() {
    let spinner = node(9, Kind::Spinner, "spinner");
    let mut app = Script::new(tree([node(1, Kind::Button, "Load")]), |event, now, app| {
        if *event == InputEvent::TouchUp {
            app.screen.nodes.push(node(9, Kind::Spinner, "spinner"));
            app.later = vec![(now + 900 * MS, tree([node(3, Kind::Text, "Loaded")]))];
        }
    });
    let outcome = app.act(Action::Tap(labelled("Load"))).unwrap();
    assert_eq!(outcome.stop, StopReason::Settled);
    assert_eq!(outcome.diff.added[0].name(), "Loaded");
    assert!(outcome.busy.is_empty());

    let mut app = Script::new(tree([node(1, Kind::Button, "Load")]), |_, _, app| {
        if app.screen.nodes.len() == 1 {
            app.screen.nodes.push(node(9, Kind::Spinner, "spinner"));
        }
    });
    let outcome = app.act(Action::Tap(labelled("Load"))).unwrap();
    assert_eq!(outcome.stop, StopReason::StillBusy);
    assert_eq!(outcome.busy, [spinner.element]);
}

#[test]
fn what_the_tree_cannot_show_is_in_the_result() {
    let mut screen = tree([node(1, Kind::Button, "Go")]);
    screen.unseen.push(Unseen {
        element: None,
        frame: None,
        reason: UnseenReason::OtherProcess,
    });
    let mut app = Script::new(screen, nothing);
    let outcome = app.act(Action::Tap(labelled("Go"))).unwrap();
    assert!(outcome.diff.is_empty() && outcome.unanswered);
    assert_eq!(outcome.unseen().len(), 1);
}

fn text_field(number: u32, name: &str, value: &str) -> Node {
    let mut n = node(number, Kind::TextField, name);
    n.value = Some(value.into());
    n
}

/// Behaves as text fields do: a tap gives the keyboard, text is appended and
/// the clearing shortcut empties the field.
fn fields(event: &InputEvent, _: Duration, app: &mut Script) {
    let nodes = &mut app.screen.nodes;
    match event {
        InputEvent::TouchDown {
            contacts: input::Contacts::One(p),
            ..
        } => {
            for n in nodes {
                n.editing = n.frame.unwrap().center() == *p;
            }
        }
        InputEvent::Text(text) => {
            for n in nodes.iter_mut().filter(|n| n.editing && !n.secure) {
                n.value.as_mut().unwrap().push_str(text);
            }
        }
        InputEvent::KeyDown(Key::BACKSPACE) => {
            for n in nodes.iter_mut().filter(|n| n.editing) {
                if n.secure {
                    n.secret_len = Some(0);
                } else {
                    n.value = Some(String::new());
                }
            }
        }
        InputEvent::KeyDown(k) if (0x04..=0x38).contains(&k.0) => {
            for n in nodes.iter_mut().filter(|n| n.editing && n.secure) {
                *n.secret_len.as_mut().unwrap() += 1;
            }
        }
        InputEvent::SetValue { element, text } => {
            let field = nodes.iter_mut().find(|n| n.element == *element).unwrap();
            if field.secure {
                field.secret_len = Some(text.chars().count());
            } else {
                field.value = Some(text.clone());
            }
        }
        _ => {}
    }
}

fn type_into(field: Option<Target>, text: &str, replace: bool) -> Action {
    Action::Type {
        field,
        text: text.into(),
        replace,
    }
}

#[test]
fn typing_focuses_the_field_and_reads_the_text_back() {
    let mut app = Script::new(tree([text_field(1, "Name", "Ann")]), fields);
    let typed = |app: &mut Script, action| app.act(action).unwrap().typed;
    let append = type_into(Some(labelled("Name")), " ä漢", false);
    assert_eq!(typed(&mut app, append), Some(Confirmation::Exact));
    assert_eq!(app.screen.nodes[0].value.as_deref(), Some("Ann ä漢"));

    // It has the keyboard now, so it needs neither a name nor another tap.
    app.sent.clear();
    let replace = type_into(None, "Bo", true);
    assert_eq!(typed(&mut app, replace), Some(Confirmation::Exact));
    assert_eq!(app.screen.nodes[0].value.as_deref(), Some("Bo"));
    assert!(!app.sent.contains(&InputEvent::TouchUp));
}

#[test]
fn text_is_only_replaced_in_an_emptied_field() {
    // Loses the first backspace, as a page does whose field was just tapped.
    let mut app = Script::new(tree([text_field(1, "Name", "old")]), |event, now, app| {
        let backspaces = |e: &&InputEvent| **e == InputEvent::KeyDown(Key::BACKSPACE);
        if app.sent.iter().filter(backspaces).count() != 1 || !backspaces(&event) {
            fields(event, now, app);
        }
    });
    let outcome = app.act(type_into(Some(labelled("Name")), "new", true));
    assert_eq!(outcome.unwrap().typed, Some(Confirmation::Exact));
    assert_eq!(app.screen.nodes[0].value.as_deref(), Some("new"));

    let mut app = Script::new(tree([text_field(1, "Name", "old")]), |event, now, app| {
        if *event != InputEvent::KeyDown(Key::BACKSPACE) {
            fields(event, now, app);
        }
    });
    let refused = app.act(type_into(Some(labelled("Name")), "new", true));
    assert!(matches!(
        refused,
        Err(ActError::Refused(TypeRefusal::OldTextStays))
    ));
    assert_eq!(app.screen.nodes[0].value.as_deref(), Some("old"));
}

#[test]
fn a_page_that_is_still_loading_is_waited_for() {
    let page = || node(1, Kind::WebView, "web");
    let unseen = Unseen {
        element: Some(page().element),
        frame: page().frame,
        reason: UnseenReason::OtherProcess,
    };
    let mut loading = tree([page()]);
    loading.unseen = vec![unseen.clone()];
    let mut app = Script::new(loading.clone(), nothing);
    app.later = vec![(800 * MS, tree([page(), node(2, Kind::Button, "Buy")]))];
    assert!(app.act(Action::Tap(labelled("Buy"))).is_ok());

    let mut app = Script::new(loading, nothing);
    let Err(ActError::NotFound { unseen: told }) = app.act(Action::Tap(labelled("Buy"))) else {
        panic!("found nothing to tap");
    };
    assert_eq!(told, [unseen]);
}

#[test]
fn a_moving_target_is_tapped_where_it_stops() {
    let at = |x: f64| {
        let mut go = node(1, Kind::Button, "Go");
        go.frame.as_mut().unwrap().x = x;
        go.visible = go.frame;
        tree([go])
    };
    let mut app = Script::new(at(0.0), nothing);
    app.later = (1..=5)
        .map(|i| (i * 40 * MS, at(f64::from(i) * 20.0)))
        .collect();
    app.act(Action::Tap(labelled("Go"))).unwrap();
    assert_eq!(tapped_at(&app.sent).x, 150.0);
}

#[test]
fn a_web_page_is_given_time_to_take_touches() {
    let resolve = |class: &str| {
        let mut go = node(1, Kind::Button, "Go");
        go.class = class.into();
        let mut app = Script::new(tree([go]), nothing);
        let outcome = app.act(Action::Tap(labelled("Go"))).unwrap();
        outcome.timing.resolve
    };
    assert!(resolve("UIButton") < 60 * MS);
    assert!(resolve("WebAccessibilityObjectWrapper") >= 200 * MS);
}

#[test]
fn text_that_comes_late_is_waited_for() {
    let typed = |text: &str| {
        let field = text_field(1, "Name", "");
        let mut app = Script::new(tree([field]), |event, now, app| match event {
            InputEvent::Text(text) => {
                let (after, comes) = match text.as_str() {
                    "Bo" => (2000 * MS, "BO"),
                    "Cleo" => (60_000 * MS, "Cleo"),
                    text => (2000 * MS, text),
                };
                let mut taken = app.screen.clone();
                taken.nodes[0].value = Some(comes.into());
                app.later = vec![(now + after, taken)];
            }
            other => fields(other, now, app),
        });
        let outcome = app.act(type_into(Some(labelled("Name")), text, false));
        outcome.unwrap().typed
    };
    assert_eq!(typed("Ada"), Some(Confirmation::Exact));
    assert_eq!(typed("Bo"), Some(Confirmation::Differs));
    assert_eq!(typed("Cleo"), Some(Confirmation::Differs));
}

#[test]
fn a_secure_field_gets_keys_or_its_value_set() {
    let mut password = node(1, Kind::TextField, "Password");
    password.secure = true;
    password.secret_len = Some(0);
    for (layout, text, by_keys) in [
        (KeyLayout::Us, "aB1", true),
        (KeyLayout::Us, "aä1", false),
        (KeyLayout::Unknown, "aB1", false),
    ] {
        let mut app = Script::new(tree([password.clone()]), fields);
        app.layout = layout;
        let outcome = app.act(type_into(Some(labelled("Password")), text, false));
        assert_eq!(outcome.unwrap().typed, Some(Confirmation::LengthOnly));
        let set = |e: &InputEvent| matches!(e, InputEvent::SetValue { .. });
        assert_eq!(app.sent.iter().any(set), !by_keys, "{text} {layout:?}");
        assert!(!app.sent.iter().any(|e| matches!(e, InputEvent::Text(_))));
    }
}

#[test]
fn text_without_a_field_to_take_it_is_refused() {
    let mut app = Script::new(tree([node(1, Kind::Button, "Go")]), nothing);
    let refused = |r: Result<Outcome, _>, why| matches!(r, Err(ActError::Refused(w)) if w == why);
    let blind = app.act(type_into(None, "a", false));
    assert!(refused(blind, TypeRefusal::NoFocusedField));
    let button = app.act(type_into(Some(labelled("Go")), "a", false));
    assert!(refused(button, TypeRefusal::NotATextField));
    assert!(app.sent.is_empty());

    // A field that never takes the keyboard.
    let mut app = Script::new(tree([text_field(1, "Name", "")]), nothing);
    let dead = app.act(type_into(Some(labelled("Name")), "a", false));
    assert!(refused(dead, TypeRefusal::NoFocusedField));
    assert!(app.now >= FOCUS_LIMIT);
}

#[test]
fn the_home_gesture_is_waited_for_until_the_app_is_gone() {
    let mut app = Script::new(tree([node(1, Kind::Text, "App")]), |event, now, app| {
        if *event == InputEvent::ButtonUp(Button::Home) {
            let mut home = tree([node(1, Kind::Button, "Maps")]);
            home.process = 99;
            app.later = vec![(now + 900 * MS, home)];
        }
    });
    let outcome = app.act(Action::PressButton(Button::Home)).unwrap();
    assert!(outcome.diff.process_changed);
    assert_eq!(outcome.tree.process, 99);
    let settled = outcome.timing.settle;
    assert!((900 * MS..1500 * MS).contains(&settled), "{settled:?}");

    // A button that changes nothing visible still comes to an end.
    let mut app = Script::new(tree([node(1, Kind::Text, "App")]), nothing);
    let outcome = app.act(Action::PressButton(Button::VolumeUp)).unwrap();
    assert_eq!(outcome.stop, StopReason::Settled);
    assert!(outcome.timing.settle >= 1200 * MS);
}

#[test]
fn a_gesture_on_a_point_stays_around_it() {
    let mut app = Script::new(tree([node(1, Kind::Text, "Map")]), nothing);
    let at = Point::new(100.0, 250.0);
    app.act(Action::Pinch(Target::Point(at), 2.0)).unwrap();
    let InputEvent::TouchDown {
        contacts: input::Contacts::Two(a, b),
        ..
    } = app.sent[0]
    else {
        panic!("{:?}", app.sent[0])
    };
    assert_eq!(a.toward(b, 0.5), at);
}

#[test]
fn a_device_that_is_folding_is_waited_for() {
    let window = |width: f64, height: f64| {
        let mut window = node(1, Kind::Window, "main");
        window.frame = Some(Rect::new(0.0, 0.0, width, height));
        window
    };
    let mut hidden = node(2, Kind::Button, "Go");
    hidden.visible = None;
    let go = node(2, Kind::Button, "Go");
    let mut app = Script::new(tree([window(600.0, 900.0), hidden]), nothing);
    app.later = vec![(800 * MS, tree([window(400.0, 800.0), go]))];
    app.act(Action::Tap(labelled("Go"))).unwrap();
}

#[test]
fn waiting_sends_nothing_and_ends_when_the_condition_holds() {
    let mut app = Script::new(tree([node(1, Kind::Text, "Loading")]), nothing);
    app.later
        .push((2000 * MS, tree([node(1, Kind::Text, "Ready")])));
    let ready = |tree: &UiTree| tree.nodes.iter().any(|n| n.name() == "Ready");
    let outcome = app.act_until(Action::Wait, Some(&ready)).unwrap();
    assert_eq!(outcome.met, Some(true));
    assert_eq!(outcome.stop, StopReason::Settled);
    assert!(app.now >= 2000 * MS && !outcome.unanswered);
    assert!(app.sent.is_empty());
}

#[test]
fn a_condition_that_never_holds_ends_at_the_limit() {
    let mut app = Script::new(tree([node(1, Kind::Text, "Loading")]), nothing);
    let outcome = app.act_until(Action::Wait, Some(&|_| false)).unwrap();
    assert_eq!(outcome.met, Some(false));
    let limit = SettlePolicy::default().limit;
    assert!(app.now >= limit && app.now < limit + 1000 * MS);
}

#[test]
fn pasted_lines_become_one_in_a_field_of_one_line() {
    let pasted = |kind, text| {
        let mut field = text_field(1, "Name", "");
        (field.kind, field.editing) = (kind, true);
        let mut app = Script::new(tree([field]), nothing);
        enter(&mut app, text).unwrap();
        app.sent
    };
    let text = |text: &str| vec![InputEvent::Text(text.into())];
    assert_eq!(pasted(Kind::TextField, "a line\n"), text("a line"));
    assert_eq!(
        pasted(Kind::TextField, "one\r\ntwo\nthree\n\n"),
        text("one two three")
    );
    assert_eq!(pasted(Kind::TextField, "\n"), []);
    assert_eq!(pasted(Kind::TextView, "one\ntwo\n"), text("one\ntwo\n"));
}

#[test]
fn text_for_a_point_goes_to_the_field_there() {
    let at = |n: &Node| Some(Target::Point(n.frame.unwrap().center()));
    let mut first = text_field(1, "First", "kept");
    first.editing = true;
    let second = text_field(2, "Second", "");
    let button = node(3, Kind::Button, "Go");
    let values = |app: &Script| {
        let values = app.screen.nodes.iter().map(|n| n.value.clone());
        values.flatten().collect::<Vec<_>>()
    };
    // The focus takes a while to move, and until then the first field has it.
    let slowly = |event: &InputEvent, now: Duration, app: &mut Script| {
        if let InputEvent::TouchDown { .. } = event {
            let before = app.screen.clone();
            fields(event, now, app);
            let after = std::mem::replace(&mut app.screen, before);
            app.later = vec![(now + 400 * MS, after)];
        } else {
            fields(event, now, app);
        }
    };
    let screen = tree([first.clone(), second.clone(), button.clone()]);
    let mut app = Script::new(screen.clone(), slowly);
    let typed = app.act(type_into(at(&second), "new", true)).unwrap();
    assert_eq!(typed.target.unwrap().name(), "Second");
    assert_eq!(values(&app), ["kept", "new"]);

    // Nothing there takes text, so the field that had the keyboard keeps it.
    let mut app = Script::new(screen.clone(), nothing);
    let refused = app.act(type_into(at(&button), "lost", true));
    assert!(matches!(refused, Err(ActError::Refused(_))), "{refused:?}");
    assert_eq!(values(&app), ["kept", ""]);
    assert_eq!(app.sent.len(), 2, "one tap: {:?}", app.sent);

    // The on-screen keyboard is there, whose keys type into that field.
    let mut keyboard = node(5, Kind::Keyboard, "Keyboard");
    keyboard.frame = Some(Rect::new(0.0, 500.0, 400.0, 300.0));
    keyboard.visible = keyboard.frame;
    let mut app = Script::new(tree([first.clone(), keyboard.clone()]), nothing);
    let refused = app.act(type_into(at(&keyboard), "lost", true));
    assert!(matches!(refused, Err(ActError::Refused(_))), "{refused:?}");
    assert!(app.sent.is_empty());

    // The field that has it already is there.
    let mut app = Script::new(screen, fields);
    app.act(type_into(at(&first), "new", true)).unwrap();
    assert_eq!(values(&app), ["new", ""]);

    // It lies under another one, which doesn't get the keyboard.
    let mut over = text_field(4, "Over", "");
    over.frame = first.frame;
    over.visible = first.visible;
    let mut app = Script::new(tree([first.clone(), over]), nothing);
    let refused = app.act(type_into(at(&first), "lost", true));
    assert!(matches!(refused, Err(ActError::Refused(_))), "{refused:?}");
}

#[test]
fn a_touch_waits_until_the_picture_is_at_rest() {
    let screen = || tree([node(1, Kind::Button, "Save")]);
    let first_touch = |event: &InputEvent, now: Duration, app: &mut Script| {
        if matches!(event, InputEvent::TouchDown { .. }) {
            assert!(now >= app.moving_until || now > STILL_LIMIT);
        }
    };
    let resolve = |moving_until| {
        let mut app = Script::new(screen(), first_touch);
        app.moving_until = moving_until;
        let outcome = app.act(Action::Tap(labelled("Save"))).unwrap();
        assert_eq!(app.sent.len(), 2, "one tap");
        outcome.timing.resolve
    };
    let still = resolve(Duration::ZERO);
    assert_eq!(resolve(still), still);
    assert!(resolve(500 * MS) < 600 * MS);
    // One that never rests is tapped all the same.
    assert!(resolve(Duration::MAX) < STILL_LIMIT + still * 2);
}

#[test]
fn an_element_is_touched_where_it_says() {
    let whole = Rect::new(36.0, 350.0, 330.0, 34.0);
    let value = Point { x: 331.5, y: 367.0 };
    let tapped = |kind: Kind, point: Point, visible: Rect| {
        let mut picker = node(1, kind, "Priority, None");
        (picker.frame, picker.visible, picker.point) = (Some(whole), Some(visible), Some(point));
        let mut app = Script::new(tree([picker]), nothing);
        app.act(Action::Tap(labelled("Priority, None"))).unwrap();
        tapped_at(&app.sent)
    };
    assert_eq!(tapped(Kind::Button, value, whole), value);
    // Not where that can't be seen.
    let part = Rect::new(36.0, 350.0, 200.0, 34.0);
    assert_eq!(tapped(Kind::Button, value, part), part.center());
    // It would put the cursor before the text.
    let first = Point { x: 41.0, y: 355.0 };
    assert_eq!(tapped(Kind::TextView, first, whole), whole.center());
}

/// A list without its button "Sort" while the menu of that folds back.
fn closing() -> UiTree {
    UiTree {
        closing: true,
        ..tree([node(1, Kind::Text, "Milk")])
    }
}

#[test]
fn an_action_ends_once_a_menu_has_folded_back() {
    fn all() -> UiTree {
        tree([node(1, Kind::Text, "Milk"), node(2, Kind::Button, "Sort")])
    }
    let menu = tree([node(9, Kind::Button, "By price")]);
    let mut app = Script::new(menu, |event, now, app| {
        if *event == InputEvent::TouchUp {
            app.screen = closing();
            app.later.push((now + 1300 * MS, all()));
        }
    });
    let outcome = app.act(Action::Tap(labelled("By price"))).unwrap();
    assert_eq!(outcome.stop, StopReason::Settled);
    assert_eq!(outcome.tree, all());
}

#[test]
fn android_editing_clears_with_ctrl_a_or_replaces_via_set_value() {
    // Keystroke clear path uses Ctrl+A then Backspace (not Cmd).
    let mut app = Script::new(tree([text_field(1, "Name", "old")]), fields);
    app.editing_style = EditingStyle::Android;
    let outcome = app
        .act(type_into(Some(labelled("Name")), "new", true))
        .unwrap();
    assert_eq!(outcome.typed, Some(Confirmation::Exact));
    assert_eq!(app.screen.nodes[0].value.as_deref(), Some("new"));
    assert!(app.sent.contains(&InputEvent::KeyDown(Key::CONTROL)));
    assert!(app.sent.contains(&InputEvent::KeyDown(Key::A)));
    assert!(app.sent.contains(&InputEvent::KeyDown(Key::BACKSPACE)));
    assert!(!app.sent.contains(&InputEvent::KeyDown(Key::COMMAND)));

    // Native replacement path uses SetValue directly without clearing keystrokes.
    let mut app = Script::new(tree([text_field(1, "Name", "old")]), fields);
    app.editing_style = EditingStyle::Android;
    app.prefers_set_value = true;
    let outcome = app
        .act(type_into(Some(labelled("Name")), "Zürich 😀", true))
        .unwrap();
    assert_eq!(outcome.typed, Some(Confirmation::Exact));
    assert_eq!(app.screen.nodes[0].value.as_deref(), Some("Zürich 😀"));
    assert!(app.sent.iter().any(|e| matches!(
        e,
        InputEvent::SetValue { text, .. } if text == "Zürich 😀"
    )));
    assert!(!app.sent.contains(&InputEvent::KeyDown(Key::BACKSPACE)));
    assert!(!app.sent.iter().any(|e| matches!(e, InputEvent::Text(_))));

    // Line-break validation still applies on the SetValue path.
    let refused = app.act(type_into(None, "a\nb", true));
    assert!(matches!(
        refused,
        Err(ActError::Refused(TypeRefusal::LineBreakInOneLineField))
    ));
}

#[test]
fn android_navigation_buttons_press_and_release() {
    for button in [Button::Back, Button::Recents] {
        let mut app = Script::new(tree([node(1, Kind::Text, "App")]), nothing);
        app.act(Action::PressButton(button)).unwrap();
        assert_eq!(
            app.sent,
            vec![InputEvent::ButtonDown(button), InputEvent::ButtonUp(button),]
        );
    }
}
