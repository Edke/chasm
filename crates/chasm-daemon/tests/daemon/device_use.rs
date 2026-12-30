//! An agent looks at and acts on its worktree's device, through chasmd and
//! a real shim that follows a script.

use std::fs;
use std::io::BufReader;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use chasm_client::{TopicHandle, View};
use chasm_device_protocol::journal::{Cursor, Entry, Item, JournalReader};
use chasm_device_protocol::{
    Actor, Doing, Event, Features, Fold, Hello, InputEvent, Point, Refusal, Request, Role, Side,
    StepPart, TouchPhase, read_msg, run, write_gated,
};
use chasm_model::{SessionId, TurnState};
use chasm_protocol::{
    Action, DeviceCall, DeviceCommand, DeviceExpect, DeviceInput, DeviceLink, DeviceOutcome,
    DevicePhase, DeviceReport, DeviceRow, DeviceSide, DeviceStep, DeviceText, DeviceUse,
    DeviceVerb, Topic, ctl,
};
use serde_json::{Value, json};

use crate::devices::pretend;
use crate::moves::{send, session, story, to_path};
use crate::support::app::App;
use crate::support::wait_until;
use crate::worktrees::{Fixture, created, done, mid_turn};

fn node(id: u32, kind: &str, name: &str, label: &str, y: i32, traits: u32) -> Value {
    json!({
        "id": id, "class": "V", "kind": kind, "identifier": name, "label": label,
        "frame": {"x": 0.0, "y": f64::from(y), "width": 400.0, "height": 40.0}, "traits": traits,
    })
}

fn rule(when: Value, then: &[Value]) -> Value {
    json!({"when": when, "then": then})
}

/// A login, then a list of which the last row is further down.
fn app_script() -> Value {
    let show = |s: &str| json!({"what": {"Show": s}});
    let error = json!({"what": {"Log": {
        "level": "Error", "process": "App", "message": "token hunter2horse is\u{1b}[31m stale",
    }}});
    let list = |rows: &[&str], base: u32| {
        let mut nodes = vec![
            node(20, "Text", "title", "Inbox", 60, 0),
            node(21, "Table", "list", "", 100, 1 << 7),
        ];
        nodes[1]["frame"]["height"] = json!(600.0);
        for (i, row) in rows.iter().enumerate() {
            let i = i as u32;
            nodes.push(node(base + i, "Cell", row, row, 100 + 40 * i as i32, 0));
        }
        nodes
    };
    json!({
        "model": "iPhone 18", "system": "iOS 27.3", "start": "login",
        "screen": {"width": 400.0, "height": 800.0, "scale": 3.0},
        "screens": {
            "login": [
                node(1, "Text", "welcome", "Welcome to your Inbox", 60, 0),
                node(2, "TextField", "token", "Token", 100, 1 << 1),
                node(3, "Button", "signin", "Sign in", 160, 1),
                node(4, "Button", "help", "Help", 220, 1),
            ],
            "list": list(&["Ada", "Ben"], 30),
            "more": list(&["Cem", "Zoë"], 40),
        },
        "rules": [
            rule(json!({"Tap": "signin"}), &[error, show("list")]),
            rule(json!({"Drag": {"on": "list", "to": "Top"}}), &[show("more")]),
        ],
    })
}

struct World {
    pub fx: Fixture,
    pub app: App,
    devices: TopicHandle,
    pub agent: SessionId,
}

impl World {
    fn new() -> Self {
        Self::with(&["### respond"; 4])
    }

    fn with(scripts: &[&str]) -> Self {
        Self::showing(&app_script(), scripts)
    }

    fn showing(shown: &Value, scripts: &[&str]) -> Self {
        let mut fx = Fixture::with_scripts(30_000, scripts);
        (fx.live.os_vars).push(("CHASM_DEVICE_AWAY_MS", "300".into()));
        pretend(&mut fx.live, Some("enabled: true"), &shown.to_string());
        let mut app = App::new(&fx.live);
        let devices = app.subscribe(Topic::Devices {});
        let agent = session(&fx, &mut app);
        let mut world = Self {
            fx,
            app,
            devices,
            agent,
        };
        world.open();
        world
    }

    fn command(&mut self, from: Option<SessionId>, command: DeviceCommand) {
        let worktree = self.row().map(|r| r.worktree);
        done(&self.app.act(Action::Device(DeviceCall {
            worktree: worktree.filter(|_| from.is_none()),
            from,
            command,
        })));
    }

    fn open(&mut self) {
        self.command(
            Some(self.agent),
            DeviceCommand::Open {
                base: None,
                platform: None,
            },
        );
        self.wait("the device", |r| {
            let link = r.run.as_ref().map(|r| &r.link);
            r.phase == DevicePhase::Ready {} && link == Some(&DeviceLink::Connected {})
        });
    }

    fn row(&self) -> Option<DeviceRow> {
        match &self.app.store.get(self.devices)?.view {
            View::Devices(devices) => devices.devices.first().cloned(),
            _ => None,
        }
    }

    fn wait(&mut self, what: &str, ready: impl Fn(&DeviceRow) -> bool) -> DeviceRow {
        let devices = self.devices;
        self.app.wait(what, |app| {
            matches!(&app.store.get(devices).unwrap().view,
                View::Devices(d) if d.devices.first().is_some_and(&ready))
        });
        self.row().unwrap()
    }

    fn ask(&self, verb: DeviceVerb) -> DeviceReport {
        let request = ctl::Request::Device(Box::new(DeviceUse {
            worktree: None,
            from: Some(self.agent),
            verb,
        }));
        match self.fx.live.ctl(request) {
            ctl::Response::Device(report) => *report,
            other => panic!("{other:?}"),
        }
    }

    fn look(&self) -> DeviceReport {
        self.ask(DeviceVerb::Look {
            of: None,
            all: false,
            source: false,
        })
    }

    fn act(&self, input: DeviceInput, expect: Option<&str>) -> DeviceReport {
        self.ask(DeviceVerb::Act {
            input,
            expect: expect.map(|t| DeviceExpect::Appears(t.into())),
            limit_ms: Some(2000),
        })
    }

    fn tap(&self, on: &str, expect: Option<&str>) -> DeviceReport {
        let on = on.to_owned();
        self.act(DeviceInput::Tap { on, hold_ms: None }, expect)
    }

    fn run_dir(&self) -> PathBuf {
        let row = self.row().unwrap();
        run::run_dir(&self.fx.live.env.paths, &row.id, &row.run.unwrap().id).unwrap()
    }

    /// The app's connection, by which the user touches the device.
    fn user(&self) -> (UnixStream, BufReader<UnixStream>) {
        let row = self.row().unwrap();
        let run = row.run.unwrap().id;
        let paths = &self.fx.live.env.paths;
        let socket = run::socket_path(paths, &row.id, &run).unwrap();
        let mut stream = UnixStream::connect(socket).unwrap();
        let hello = Request::Hello(Hello {
            protocol: chasm_device_protocol::PROTOCOL,
            channel: paths.channel.to_string(),
            role: Role::Viewer,
            epoch: 0,
            device_id: row.id,
            run_id: run,
            features: Features::EMPTY,
        });
        write_gated(&mut stream, Features::EMPTY, &hello).unwrap();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let welcome = read_msg::<Event>(&mut reader).unwrap();
        assert!(matches!(welcome, Some(Event::Welcome(_))), "{welcome:?}");
        let show = Request::Show { visible: true };
        write_gated(&mut stream, Features::EMPTY, &show).unwrap();
        (stream, reader)
    }
}

/// The user touches the device, away from any element.
fn touch(user: &mut UnixStream) {
    for phase in [TouchPhase::Down, TouchPhase::Up] {
        let event = InputEvent::Touch {
            finger: 0,
            phase,
            at: Point::new(1.0, 1.0),
            edge: None,
        };
        let actor = Actor::User;
        write_gated(user, Features::EMPTY, &Request::Input { actor, event }).unwrap();
    }
}

/// Whether the user has control.
fn in_control(r: &DeviceRow) -> bool {
    let control = r.run.as_ref().and_then(|r| r.control.clone());
    control == Some(chasm_protocol::DeviceControl::User {})
}

fn ids(report: &DeviceReport) -> Vec<&str> {
    let screen = report.screen.as_ref().expect("a screen");
    screen.elements.iter().map(|e| e.id.as_str()).collect()
}

fn files(dir: &Path) -> Vec<u8> {
    let mut all = Vec::new();
    for entry in fs::read_dir(dir).unwrap().flatten() {
        if entry.path().is_dir() {
            all.extend(files(&entry.path()));
        } else if entry.file_type().unwrap().is_file() {
            all.extend(fs::read(entry.path()).unwrap());
        }
    }
    all
}

#[test]
fn an_agent_logs_in_and_finds_a_row_without_its_secret_being_told() {
    let w = World::new();
    // A reference it was never shown touches nothing.
    let unseen = w.tap("e3", None);
    assert_eq!(unseen.outcome, DeviceOutcome::NotDone, "{unseen:?}");
    assert_eq!(ids(&unseen), ["e1", "e2", "e3", "e4"]);

    let secret = "hunter2horse";
    let typed = w.act(
        DeviceInput::Type {
            into: "token".into(),
            text: DeviceText(secret.into()),
            append: false,
            secret: true,
        },
        None,
    );
    assert_eq!(typed.outcome, DeviceOutcome::Done, "{typed:?}");
    let changed = &typed.changes.as_ref().unwrap().changed;
    assert_eq!(changed[0].id, "e2");

    // "Inbox" is on the screen before; the title that comes is news.
    let tapped = w.tap("sign in", Some("inbox"));
    assert_eq!(tapped.outcome, DeviceOutcome::Done, "{tapped:?}");
    assert_eq!(tapped.expected.as_ref().unwrap().held, Some(true));
    assert_eq!(ids(&tapped), ["e20", "e21", "e30", "e31"]);
    assert_eq!(tapped.errors.len(), 1);
    assert!(tapped.errors[0].contains("stale"), "{:?}", tapped.errors);
    assert!(!tapped.errors[0].contains('\u{1b}'));

    let logs = w.ask(DeviceVerb::Logs {
        since: None,
        find: Some("TOKEN".into()),
        lines: 10,
    });
    assert_eq!(logs.logs.as_ref().unwrap().lines.len(), 1, "{logs:?}");

    let scrolled = w.act(
        DeviceInput::Scroll {
            to: DeviceSide::Down,
            on: None,
            until: Some("zoë".into()),
        },
        None,
    );
    assert_eq!(scrolled.outcome, DeviceOutcome::Done, "{scrolled:?}");

    // What scrolled away isn't tapped where it was.
    let gone = w.tap("e30", None);
    assert_eq!(gone.outcome, DeviceOutcome::NotDone, "{gone:?}");
    // Nothing answers this one, and nothing new says so either.
    let nothing = w.tap("Zoë", Some("zoë"));
    assert_eq!(nothing.outcome, DeviceOutcome::Unmet, "{nothing:?}");
    let nothing = w.tap("Zoë", None);
    assert_eq!(nothing.outcome, DeviceOutcome::Unsure, "{nothing:?}");

    for told in [&typed, &tapped, &logs, &scrolled] {
        assert!(!format!("{told:?}").contains(secret), "{told:?}");
    }
    let kept = files(&w.run_dir());
    let has = |text: &str| kept.windows(text.len()).any(|k| k == text.as_bytes());
    assert!(has("Sign in"));
    assert!(!has(secret));
    assert!(has(&w.agent.to_string()), "who acted is recorded");
}

#[test]
fn a_secret_where_a_text_is_cut_leaves_no_beginning() {
    let mut script = app_script();
    // A label is told to 120 characters, or to 2000 by itself.
    let label = |chars: usize| format!("{} hunter2horse", "x".repeat(chars - 5));
    script["screens"]["login"][0]["label"] = json!(label(120));
    script["screens"]["login"][3]["label"] = json!(label(2000));
    let w = World::showing(&script, &["### respond"]);
    let typed = w.act(
        DeviceInput::Type {
            into: "token".into(),
            text: DeviceText("hunter2horse".into()),
            append: false,
            secret: true,
        },
        None,
    );
    assert_eq!(typed.outcome, DeviceOutcome::Done, "{typed:?}");
    let look = |of: Option<&str>, all| {
        w.ask(DeviceVerb::Look {
            of: of.map(str::to_owned),
            all,
            source: false,
        })
    };
    let parts = w.ask(DeviceVerb::Inspect {});
    for told in [
        look(None, false),
        look(None, true),
        look(Some("e4"), false),
        parts,
    ] {
        assert_eq!(told.outcome, DeviceOutcome::Done, "{told:?}");
        assert!(!format!("{told:?}").contains("hunt"), "{told:?}");
    }
    // It is still what its reference stands for.
    let tapped = w.tap("e4", None);
    assert_eq!(tapped.outcome, DeviceOutcome::Unsure, "{tapped:?}");
}

/// A todo that is a button made of a text and an icon, which a tap changes
/// after `after_ms`, and an empty field with a hint.
fn todo_script(after_ms: u32) -> Value {
    let screen = |icon: &str| {
        let mut nodes = vec![
            node(60, "Table", "list", "", 100, 1 << 7),
            node(61, "Button", "todo", "", 100, 1),
            node(62, "Text", "title", "Buy milk", 100, 0),
            node(63, "Image", "icon", icon, 100, 0),
            node(64, "TextField", "new", "", 200, 1 << 1),
        ];
        for (at, parent) in [(1, 0), (2, 1), (3, 1), (4, 0)] {
            nodes[at]["parent"] = json!(parent);
        }
        for at in [1, 4] {
            nodes[at].as_object_mut().unwrap().remove("label");
        }
        // What is tapped is the button.
        for at in [0, 2, 3] {
            nodes[at]["frame"]["width"] = json!(1.0);
        }
        nodes[4]["placeholder"] = json!("New todo");
        nodes
    };
    let show = |s: &str| json!({"after_ms": after_ms, "what": {"Show": s}});
    let mut script = app_script();
    script["start"] = json!("done");
    script["screens"] = json!({"done": screen("Selected"), "open": screen("Circle")});
    script["rules"] = json!([rule(json!({"Tap": "todo"}), &[show("open")])]);
    script
}

#[test]
fn what_a_line_shows_can_be_expected() {
    // Long after the screen is still.
    let w = World::showing(&todo_script(1200), &["### respond"]);
    let look = w.look();
    let line = |r: &DeviceReport| r.screen.as_ref().unwrap().elements[1].text.clone();
    assert_eq!(line(&look), "Buy milk, Selected");
    let hint = w.act(DeviceInput::Wait {}, Some("New todo"));
    assert_eq!(hint.outcome, DeviceOutcome::Done, "{hint:?}");

    let told = w.tap("Buy milk", Some("Buy milk, Circle"));
    assert_eq!(told.outcome, DeviceOutcome::Done, "{told:?}");
    assert_eq!(told.expected.as_ref().unwrap().held, Some(true));
    let changed = &told.changes.as_ref().unwrap().changed;
    assert_eq!(changed[0].text, "Buy milk, Circle");
    // The text by itself was there before, and is no news.
    let same = w.tap("Buy milk", Some("Buy milk"));
    assert_eq!(same.outcome, DeviceOutcome::Unmet, "{same:?}");
}

#[test]
fn an_answer_has_the_buttons_that_a_closing_menu_hides() {
    let row = node(60, "Text", "row", "Buy bread", 100, 0);
    let sort = node(61, "Button", "sort", "Sort", 300, 1);
    let show = |s: &str, after_ms: u32| json!({"after_ms": after_ms, "what": {"Show": s}});
    let mut script = app_script();
    script["screens"] = json!({
        "menu": [node(62, "Button", "price", "Price", 200, 1)],
        "folds": [row],
        "all": [row, sort],
    });
    script["start"] = json!("menu");
    script["closing"] = json!(["folds"]);
    let then = [show("folds", 0), show("all", 1300)];
    script["rules"] = json!([rule(json!({"Tap": "price"}), &then)]);
    let w = World::showing(&script, &["### respond"]);
    w.look();
    let told = w.tap("Price", Some("Buy bread"));
    assert_eq!(told.outcome, DeviceOutcome::Done, "{told:?}");
    let shown = told.screen.as_ref().unwrap().elements.iter();
    assert_eq!(
        shown.map(|e| &e.text).collect::<Vec<_>>(),
        ["Buy bread", "Sort"]
    );
}

#[test]
fn what_a_line_showed_can_be_expected_to_go() {
    let w = World::showing(&todo_script(1200), &["### respond"]);
    let gone = |text: &str| {
        w.ask(DeviceVerb::Act {
            input: DeviceInput::Tap {
                on: "Buy milk".into(),
                hold_ms: None,
            },
            expect: Some(DeviceExpect::Disappears(text.into())),
            limit_ms: Some(2000),
        })
    };
    let never = gone("Buy milk, Circle");
    assert_eq!(never.outcome, DeviceOutcome::NotDone, "{never:?}");
    let told = gone("Buy milk, Selected");
    assert_eq!(told.outcome, DeviceOutcome::Done, "{told:?}");
    let still = gone("New todo");
    assert_eq!(still.outcome, DeviceOutcome::Unmet, "{still:?}");
}

#[test]
fn a_crash_is_what_an_action_is_told_as() {
    let mut script = app_script();
    let crash = |bundle: Value| {
        json!({"what": {"Crash": {
            "process": "App", "bundle": bundle, "reason": "EXC_BREAKPOINT (SIGTRAP)",
            "frames": ["Cart.add(_:) (Cart.swift:31)", "main (main.swift:4)"],
            "file": "/reports/App.ips", "report": "{\"app_name\":\"App\"}",
        }}})
    };
    let rules = script["rules"].as_array_mut().unwrap();
    rules.push(rule(json!({"Tap": "help"}), &[crash(json!("fake.app"))]));
    rules.push(rule(
        json!({"Tap": "welcome"}),
        &[crash(json!("other.app"))],
    ));
    let w = World::showing(&script, &["### respond"]);
    w.look();
    let died = w.tap("e4", None);
    assert_eq!(died.outcome, DeviceOutcome::Crashed, "{died:?}");
    assert_eq!(
        died.message,
        "App crashed: EXC_BREAKPOINT (SIGTRAP) at Cart.add(_:) (Cart.swift:31)."
    );
    assert!(died.errors.is_empty(), "it is told once: {died:?}");
    assert!(!w.look().message.contains("crashed"), "and only then");
    let logs = |find: &str| {
        w.ask(DeviceVerb::Logs {
            since: Some(0),
            find: Some(find.into()),
            lines: 100,
        })
        .logs
        .unwrap()
        .lines
    };
    // All of it, whichever part is looked for.
    let whole = [
        "EXC_BREAKPOINT (SIGTRAP)",
        "at Cart.add(_:) (Cart.swift:31)",
        "at main (main.swift:4)",
        "report: /reports/App.ips",
    ];
    for find in ["crash", "cart.swift"] {
        let lines = logs(find);
        let said: Vec<_> = lines.iter().map(|l| l.message.as_str()).collect();
        assert_eq!(said, whole);
        assert!(lines.iter().all(|l| l.level == "crash"));
    }
    // Of an app that wasn't in front, the action isn't the cause.
    let other = w.tap("e1", None);
    assert_ne!(other.outcome, DeviceOutcome::Crashed, "{other:?}");
    let told = "App crashed since your last command: EXC_BREAKPOINT (SIGTRAP) at ";
    assert!(other.message.starts_with(told), "{other:?}");
}

#[test]
fn what_the_system_asks_of_a_link_ends_the_wait_for_what_it_shows() {
    let mut script = app_script();
    script["start"] = json!("asks");
    script["apps"] = json!({"asks": "com.apple.springboard"});
    script["screens"]["asks"] = json!([
        node(50, "Alert", "alert", "Open in “Notes”?", 300, 0),
        node(51, "Button", "cancel", "Cancel", 360, 1),
        node(52, "Button", "open", "Open", 360, 1),
    ]);
    let w = World::showing(&script, &["### respond"]);
    let begun = Instant::now();
    let limit = Duration::from_secs(50);
    let told = w.ask(DeviceVerb::Act {
        input: DeviceInput::OpenUrl {
            url: "notes://1".into(),
        },
        expect: Some(DeviceExpect::Appears("Inbox".into())),
        limit_ms: Some(limit.as_millis() as u32),
    });
    assert!(begun.elapsed() < limit / 2, "{told:?}");
    assert_eq!(told.outcome, DeviceOutcome::Unmet, "{told:?}");
    assert!(
        told.message.starts_with("iOS asks \"Open in “Notes”?\"."),
        "{told:?}"
    );
    assert!(told.next.contains("--expect \"Inbox\""), "{told:?}");
    assert_eq!(told.expected.unwrap().held, Some(false));
}

#[test]
fn while_the_user_has_control_an_agent_asks_and_is_told_their_answer() {
    let mut w = World::new();
    w.look();
    let (mut user, reader) = w.user();
    touch(&mut user);
    w.wait("the user to have control", in_control);
    let refused = w.tap("e3", None);
    assert_eq!(refused.outcome, DeviceOutcome::NotInControl, "{refused:?}");
    assert!(refused.next.contains("chasm device ask"));
    assert_eq!(w.look().outcome, DeviceOutcome::Done, "it may still look");

    let ask = || DeviceVerb::Ask {
        why: "one\nmore tap".into(),
    };
    assert_eq!(w.ask(ask()).outcome, DeviceOutcome::Done);
    let asked = w.wait("the request", |r| {
        r.run.as_ref().is_some_and(|r| r.ask.is_some())
    });
    let shown = asked.run.unwrap().ask.unwrap();
    assert_eq!(
        (shown.session, shown.why.as_str()),
        (w.agent, "one more tap")
    );

    let told = |w: &World, text: &str| {
        let session = w.agent;
        wait_until("the answer", || {
            story(&w.fx, session).iter().any(|s| s.contains(text))
        });
    };
    w.command(None, DeviceCommand::DeclineAsk {});
    told(&w, "keeps control");
    let asking = |r: &DeviceRow| r.run.as_ref().is_some_and(|r| r.ask.is_some());
    w.wait("the request to go", |r| !asking(r));

    // The next one outlives chasmd, and the user hands control over.
    assert_eq!(w.ask(ask()).outcome, DeviceOutcome::Done);
    w.fx.live.kill9();
    w.fx.live.start();
    w.app = App::new(&w.fx.live);
    w.devices = w.app.subscribe(Topic::Devices {});
    w.wait("the request again", |r| asking(r) && in_control(r));
    w.wait("it to be ready", |r| r.phase == DevicePhase::Ready {});
    let actor = Actor::User;
    write_gated(&mut user, Features::EMPTY, &Request::Release { actor }).unwrap();
    told(&w, "handed you control");
    w.wait("the request to go", |r| !asking(r));
    // This chasmd has shown the agent nothing yet.
    assert!(w.look().message.is_empty());

    // They come back, and quit the app without a word.
    touch(&mut user);
    w.wait("the user to have control", in_control);
    assert_eq!(w.ask(ask()).outcome, DeviceOutcome::Done);
    w.wait("the request", asking);
    drop((user, reader));
    told(&w, "no longer at the device");
    let blind = w.tap("e3", None);
    assert_eq!(blind.outcome, DeviceOutcome::NotDone, "{blind:?}");
    assert!(blind.message.contains("user used the device"));
    assert!(w.look().message.is_empty(), "it is told once");
    assert_eq!(w.tap("e3", None).outcome, DeviceOutcome::Done);
}

/// The shim says who has control, so a chasmd that just started doesn't
/// know yet.
#[test]
fn what_the_user_holds_no_agent_closes_or_changes_over_a_restart_of_chasmd_too() {
    let mut w = World::new();
    let app = w.fx.dir.join("App.app").display().to_string();
    let install = || DeviceCommand::Install { app: app.clone() };
    w.command(Some(w.agent), install());
    let (mut user, _reader) = w.user();
    touch(&mut user);
    let before = w.wait("the user to have control", in_control);
    let bundle = || "test.App".to_owned();
    for restarted in [false, true] {
        for command in [
            DeviceCommand::Close { delete: false },
            DeviceCommand::Close { delete: true },
            install(),
            DeviceCommand::ResetApp { bundle: bundle() },
        ] {
            if restarted {
                w.fx.live.kill9();
                w.fx.live.start();
                w.app = App::new(&w.fx.live);
                w.devices = w.app.subscribe(Topic::Devices {});
            }
            let refused = w.app.act(Action::Device(DeviceCall {
                worktree: None,
                from: Some(w.agent),
                command: command.clone(),
            }));
            let told = format!("{refused:?}");
            assert!(told.contains("the user has control"), "{command:?}: {told}");
        }
    }
    let after = w.wait("the user to have control still", in_control);
    assert_eq!(after.run.unwrap().id, before.run.unwrap().id);
    // The user closes it, whoever has it.
    w.command(None, DeviceCommand::Close { delete: false });
    w.wait("it to be off", |r| r.phase == DevicePhase::Off {});
}

#[test]
fn a_device_is_let_go_once_it_shows_something_to_use() {
    let dir = tempfile::tempdir().unwrap();
    let bare = dir.path().join("bare");
    let mut script = app_script();
    script["bare_while"] = json!(bare);
    let mut w = World::showing(&script, &["### respond"; 4]);
    w.command(None, DeviceCommand::Close { delete: false });
    w.wait("it to be off", |r| r.phase == DevicePhase::Off {});
    fs::write(&bare, "").unwrap();
    w.command(
        None,
        DeviceCommand::Open {
            base: None,
            platform: None,
        },
    );
    let connects = |r: &DeviceRow| {
        let step = DeviceStep::Connect {};
        matches!(&r.phase, DevicePhase::Starting { step: at, .. } if *at == step)
    };
    // Booted and checked, it still shows the logo.
    let locked = |r: &DeviceRow| r.run.as_ref().is_some_and(|r| r.locked);
    w.wait("only its interface to be missing", |r| {
        connects(r) && locked(r)
    });
    std::thread::sleep(std::time::Duration::from_millis(500));
    let row = w.row().unwrap();
    assert!(connects(&row) && locked(&row), "{row:?}");
    assert_ne!(w.look().outcome, DeviceOutcome::Done);
    // Until then the user may watch it, but not use it either.
    let (mut user, mut events) = w.user();
    touch(&mut user);
    let refusal = loop {
        match read_msg::<Event>(&mut events).unwrap().unwrap() {
            Event::Refused { reason, .. } => break reason,
            Event::State(state) => assert_eq!(state.control, None),
            _ => {}
        }
    };
    assert_eq!(refusal, Refusal::Busy);
    fs::remove_file(&bare).unwrap();
    w.wait("it to be ready", |r| r.phase == DevicePhase::Ready {});
    assert_eq!(w.look().outcome, DeviceOutcome::Done);
    touch(&mut user);
    w.wait("the user to have control", in_control);
}

#[test]
fn a_session_that_moves_lets_go_of_the_device() {
    let mut w = World::new();
    created(&w.app.act(w.fx.create("other", false)));
    // The user leased it, so that it stays when the agent goes.
    w.command(
        None,
        DeviceCommand::Open {
            base: None,
            platform: None,
        },
    );
    w.look();
    assert_eq!(w.tap("Help", None).outcome, DeviceOutcome::Unsure);
    w.wait("the agent to have control", |r| {
        r.run.as_ref().is_some_and(|r| r.control.is_some())
    });
    let to = w.fx.path("other");
    created(&w.app.act(to_path(w.agent, &to)));
    w.wait("its control to end", |r| {
        r.run.as_ref().is_some_and(|r| r.control.is_none())
    });
    let there = w.look();
    assert_eq!(there.outcome, DeviceOutcome::NoDevice, "{there:?}");
    send(&mut w.app, w.agent, "goes on");
}

/// What the run's journal has of steps, each with how many actions it took.
fn steps_of(w: &World) -> Vec<(Vec<StepPart>, usize)> {
    let journal = w.run_dir().join(run::JOURNAL_DIR);
    let mut reader = JournalReader::open(&journal, Cursor::Start).unwrap();
    let mut steps: Vec<(u128, Vec<StepPart>, usize)> = Vec::new();
    while let Some(Item::Record(record)) = reader.read_next().unwrap() {
        match record.entry {
            Entry::Step(step) => match steps.iter_mut().find(|(id, ..)| *id == step.id) {
                Some((_, parts, _)) => parts.push(step.part),
                None => steps.push((step.id, vec![step.part], 0)),
            },
            Entry::ActionStarted { step, .. } => {
                let of = steps.iter_mut().find(|(id, ..)| Some(*id) == step);
                of.expect("an action of a step that began").2 += 1;
            }
            _ => {}
        }
    }
    steps.into_iter().map(|(_, p, n)| (p, n)).collect()
}

#[test]
fn each_command_is_a_step_that_people_can_follow() {
    let mut script = app_script();
    script["inner_screen"] = json!({"width": 700.0, "height": 800.0, "scale": 3.0});
    let mut w = World::showing(&script, &[&mid_turn()]);
    let id = w.agent.to_string();
    send(&mut w.app, w.agent, "one");
    wait_until("the turn", || {
        matches!(w.fx.live.live_state(&id).turn, TurnState::Running { .. })
    });
    let awaits = |text: &str| {
        let text = text.to_owned();
        let gone = false;
        StepPart::Awaits {
            expected: chasm_device_protocol::Expected { text, gone },
        }
    };
    let began = |doing| StepPart::Began { doing };
    let ended = |met, why: Option<&str>| StepPart::Ended {
        met,
        not_done: why.map(Into::into),
    };
    let on = |on: &str| {
        began(Doing::Tap {
            on: Some(on.into()),
            hold: false,
        })
    };
    // Whoever watches takes nothing from an action's time or its answer.
    let _user = w.user();
    let nope = w.tap("Nope", None);
    assert_eq!(nope.outcome, DeviceOutcome::NotDone);
    // By its reference it is called what the screen calls it.
    let done = w.tap("e3", Some("Inbox"));
    assert_eq!(done.outcome, DeviceOutcome::Done, "{done:?}");
    let input = DeviceInput::Scroll {
        to: DeviceSide::Down,
        on: None,
        until: Some("Zoë".into()),
    };
    assert_eq!(w.act(input, None).outcome, DeviceOutcome::Done);
    let unfold = w.act(DeviceInput::Fold { open: true }, None);
    assert_eq!(unfold.outcome, DeviceOutcome::Done, "{unfold:?}");
    assert_eq!(unfold.message, "Unfolded; the inner screen is on.");
    let unmet = w.act(DeviceInput::Wait {}, Some("Dan"));
    assert_eq!(unmet.outcome, DeviceOutcome::Unmet);
    // The answer comes before the end of the step is written.
    let mut steps = steps_of(&w);
    wait_until("the last step's end", || {
        steps = steps_of(&w);
        (steps.last()).is_some_and(|(p, _)| matches!(p.last(), Some(StepPart::Ended { .. })))
    });
    let parts: Vec<_> = steps.iter().map(|(parts, _)| parts.clone()).collect();
    assert_eq!(
        parts,
        [
            vec![
                on("Nope"),
                ended(None, Some("Nothing on the screen says \"Nope\"")),
            ],
            vec![on("Sign in"), awaits("Inbox"), ended(Some(true), None)],
            vec![
                began(Doing::Scroll {
                    to: Side::Down,
                    until: Some("Zoë".into()),
                }),
                ended(Some(true), None),
            ],
            vec![began(Doing::Fold { to: Fold::Open }), ended(None, None),],
            vec![
                began(Doing::Wait {}),
                awaits("Dan"),
                ended(Some(false), None),
            ],
        ]
    );
    assert_eq!(steps[0].1, 0);
    assert!(steps[1..].iter().all(|(_, actions)| *actions > 0));

    // What an agent does is recorded with its turn.
    let journal = w.run_dir().join(run::JOURNAL_DIR);
    let mut reader = JournalReader::open(&journal, Cursor::Start).unwrap();
    let acted: Vec<String> = std::iter::from_fn(|| reader.read_next().unwrap())
        .filter_map(|item| match item {
            Item::Record(record) => Some(format!("{:?}", record.entry)),
            Item::Gap(_) => None,
        })
        .filter(|entry| entry.contains(&id))
        .collect();
    assert!(!acted.is_empty());
    let turn = r#"turn: Some("1.1")"#;
    assert!(acted.iter().all(|a| a.contains(turn)), "{acted:?}");
}
