//! The pane against a shim over a scripted device, and against one that
//! comes and goes.

use std::io::BufReader;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;

use chasm_core::channel::Channel;
use chasm_core::ipc::{IpcListener, IpcStream};
use chasm_device_protocol::journal::{Cursor, Entry, Item, JournalReader};
use chasm_device_protocol::run::{BackendIntent, Intent, JOURNAL_DIR, Limits};
use chasm_device_protocol::{
    Edge, Event, Features, FrameService, Hello, PROTOCOL, Point as DevicePoint, Power, Role,
    Screen, TouchPhase, Welcome, read_msg, write_gated,
};
use chasm_device_shim::fake::{Effect, Rule, Script, What, When};
use gpui::{Entity, Modifiers, MouseButton, TestAppContext, VisualTestContext, point, px, size};

use super::link::Target;
use super::*;

const TIMEOUT: Duration = Duration::from_secs(20);
const DEVICE: &str = "fake-1";
const RUN: &str = "run-1";

fn paths() -> ChannelPaths {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let n = NEXT.fetch_add(1, Ordering::SeqCst);
    let channel = format!("test-pane-{}-{n}", std::process::id());
    ChannelPaths::for_channel(Channel::parse(&channel).unwrap()).unwrap()
}

/// A run of a scripted device, served by a thread of the test's.
pub(super) struct Shim {
    pub paths: ChannelPaths,
    tmp: tempfile::TempDir,
}

impl Shim {
    pub fn start() -> Self {
        Self::serve(false, "Fake 1", [400., 800., 2.])
    }

    /// Of a device that isn't let to be used yet.
    pub fn locked(model: &str, screen: [f32; 3]) -> Self {
        Self::serve(true, model, screen)
    }

    fn serve(locked: bool, model: &str, screen: [f32; 3]) -> Self {
        Self::serve_script(locked, model, screen, Script::default())
    }

    fn serve_script(
        locked: bool,
        model: &str,
        [width, height, scale]: [f32; 3],
        change: Script,
    ) -> Self {
        let shim = Self {
            paths: paths(),
            tmp: tempfile::tempdir().unwrap(),
        };
        let now_ms = chasm_core::clock::system_ms() as u64;
        let script = Script {
            wall_ms: now_ms,
            model: model.into(),
            system: "fakeOS 1".into(),
            screen: Screen {
                width,
                height,
                scale,
                ..Screen::default()
            },
            // Nothing offers it: the tests bring their own picture.
            frames: Some(FrameService {
                name: "fi.zendit.chasm.test.no-frames".into(),
                version: 1,
            }),
            ..change
        };
        let file = shim.tmp.path().join("script.json");
        std::fs::write(&file, serde_json::to_vec(&script).unwrap()).unwrap();
        let intent = Intent {
            device_id: DEVICE.into(),
            run_id: RUN.into(),
            channel: shim.paths.channel.as_str().into(),
            backend: BackendIntent::Fake { script: file },
            limits: Limits::default(),
            user_away_ms: run::user_away_ms(),
            fresh: false,
            locked,
            about: run::About {
                since_ms: now_ms,
                ..run::About::default()
            },
        };
        let dir = run::create(&shim.paths, &intent).unwrap();
        thread::spawn(move || chasm_device_shim::run(&dir, || Ok(())).unwrap());
        shim
    }

    fn dir(&self) -> PathBuf {
        run::run_dir(&self.paths, DEVICE, RUN).unwrap()
    }

    pub fn input(&self) -> Vec<(Actor, InputEvent)> {
        let mut reader = JournalReader::open(&self.dir().join(JOURNAL_DIR), Cursor::Start).unwrap();
        std::iter::from_fn(|| reader.read_next().unwrap())
            .filter_map(|item| match item {
                Item::Record(record) => match record.entry {
                    Entry::Input { actor, event, .. } => Some((actor, event)),
                    _ => None,
                },
                Item::Gap(gap) => panic!("{gap:?}"),
            })
            .collect()
    }

    /// chasmd's connection, once the shim listens.
    pub fn daemon(&self) -> IpcStream {
        let socket = run::socket_path(&self.paths, DEVICE, RUN).unwrap();
        let end = std::time::Instant::now() + std::time::Duration::from_secs(20);
        let mut stream = loop {
            match IpcStream::connect(&socket) {
                Ok(stream) => break stream,
                Err(e) => assert!(std::time::Instant::now() < end, "no shim: {e}"),
            }
            thread::sleep(std::time::Duration::from_millis(5));
        };
        let hello = Request::Hello(Hello {
            protocol: PROTOCOL,
            channel: self.paths.channel.as_str().into(),
            role: Role::Daemon,
            epoch: 1,
            device_id: DEVICE.into(),
            run_id: RUN.into(),
            features: Features::EMPTY,
        });
        write_gated(&mut stream, Features::EMPTY, &hello).unwrap();
        stream
    }
}

impl Drop for Shim {
    fn drop(&mut self) {
        for dir in [&self.paths.data_dir, &self.paths.runtime_dir] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

/// A run of the device that is over, from `since_ms` on for `ms`.
pub(super) fn past_run(paths: &ChannelPaths, run_id: &str, worktree: &str, since_ms: u64, ms: u64) {
    let intent = Intent {
        device_id: DEVICE.into(),
        run_id: run_id.into(),
        channel: paths.channel.as_str().into(),
        backend: BackendIntent::Fake {
            script: PathBuf::new(),
        },
        limits: Limits::default(),
        user_away_ms: run::user_away_ms(),
        fresh: false,
        locked: false,
        about: run::About {
            worktree: Some(worktree.into()),
            model: String::new(),
            system: String::new(),
            since_ms,
        },
    };
    let dir = run::create(paths, &intent).unwrap();
    let ended = run::Ended {
        cause: run::EndCause::Finished,
        wall_ms: since_ms + ms,
    };
    let ended = serde_json::to_vec(&ended).unwrap();
    std::fs::write(dir.join(run::EXIT), ended).unwrap();
}

pub(super) fn target() -> Target {
    Target {
        device_id: DEVICE.into(),
        run_id: RUN.into(),
    }
}

/// The one the pane is of.
pub(super) fn worktree() -> WorktreeRef {
    WorktreeRef {
        project: chasm_protocol::ProjectId("p".into()),
        path: "/w".into(),
    }
}

pub(super) fn mount(
    paths: &ChannelPaths,
    cx: &mut TestAppContext,
) -> (Entity<DevicePane>, VisualTestContext) {
    use gpui::TestBackgroundExecutorExt as _;
    cx.executor().allow_parking();
    cx.update(|cx| {
        chasm_editor::init(cx);
        bind_keys(cx);
    });
    let (pane, mut window_cx) =
        cx.add_window_view(|w, cx| DevicePane::new(paths.clone(), worktree(), w, cx));
    let cx = &mut window_cx;
    cx.simulate_resize(size(px(420.), px(760.)));
    pane.update(cx, |pane, cx| {
        pane.set_shown(true, cx);
        pane.set_lease(Lease::Running(target()), cx);
    });
    (pane, window_cx)
}

/// Waits for threads of the link's and the shim's.
pub(super) fn wait(
    what: &str,
    cx: &mut VisualTestContext,
    mut ready: impl FnMut(&mut VisualTestContext) -> bool,
) {
    let deadline = Instant::now() + TIMEOUT;
    loop {
        cx.run_until_parked_with_frame();
        if ready(cx) {
            // It may have come after the frame, which then doesn't show it.
            cx.run_until_parked_with_frame();
            return;
        }
        assert!(Instant::now() < deadline, "no {what}");
        thread::sleep(Duration::from_millis(5));
    }
}

/// Gives the pane a picture once it is connected, of a device that is
/// recorded.
pub(super) fn go_live(pane: &Entity<DevicePane>, cx: &mut VisualTestContext) {
    // The shim's word that it is watched is the last until something is done,
    // and has a state that would take the place of this one.
    wait("connection", cx, |cx| {
        pane.read_with(cx, |p, _| {
            p.connection == Connection::Up && p.state.as_ref().is_some_and(|s| s.watched)
        })
    });
    pane.update(cx, |p, cx| {
        p.frames.fake(800, 1600);
        p.state.as_mut().unwrap().recording = true;
        cx.notify();
    });
    cx.run_until_parked_with_frame();
    pane.read_with(cx, |p, _| assert_eq!(p.phase(), Phase::Live));
}

fn control(pane: &Entity<DevicePane>, cx: &mut VisualTestContext) -> Option<Actor> {
    pane.read_with(cx, |p, _| p.control().cloned())
}

#[gpui::test]
fn the_user_s_touches_and_keys_reach_the_device(cx: &mut TestAppContext) {
    let shim = Shim::start();
    let (pane, mut cx) = mount(&shim.paths, cx);
    let cx = &mut cx;
    go_live(&pane, cx);
    let placed = pane.read_with(cx, |p, _| p.placed.get().unwrap());
    assert_eq!((placed.shape.width, placed.shape.height), (400., 800.));

    let at = placed.to_window(DevicePoint::new(100., 200.));
    cx.simulate_mouse_down(at, MouseButton::Left, Modifiers::none());
    // Off the pane, the finger stays at the screen's edge.
    cx.simulate_mouse_move(point(px(2000.), at.y), MouseButton::Left, Modifiers::none());
    cx.simulate_mouse_up(point(px(2000.), at.y), MouseButton::Left, Modifiers::none());
    wait("control", cx, |cx| control(&pane, cx) == Some(Actor::User));

    cx.simulate_keystrokes("h alt-shift-x enter");
    cx.simulate_event(KeyUpEvent {
        keystroke: gpui::Keystroke::parse("enter").unwrap(),
    });
    cx.simulate_keystrokes("cmd-a");
    // ⌘ comes up last.
    let command_up = InputEvent::Key {
        usage: 0xe3,
        phase: Press::Up,
    };
    wait("keys", cx, |_| {
        shim.input().last().is_some_and(|(_, e)| *e == command_up)
    });
    let input = shim.input();
    assert!(input.iter().all(|(actor, _)| *actor == Actor::User));
    let touches: Vec<_> = (input.iter())
        .filter_map(|(_, event)| match event {
            InputEvent::Touch { phase, at, .. } => Some((*phase, at.x.round(), at.y.round())),
            _ => None,
        })
        .collect();
    assert_eq!(
        touches,
        [
            (TouchPhase::Down, 100., 200.),
            (TouchPhase::Move, 400., 200.),
            (TouchPhase::Up, 400., 200.),
        ]
    );
    let usages: Vec<_> = (input.iter())
        .filter_map(|(_, event)| match event {
            InputEvent::Key { usage, phase } => Some((*usage, *phase == Press::Down)),
            _ => None,
        })
        .collect();
    let expected = [
        (0x28, true),
        (0x28, false),
        (0xe3, true),
        (0x04, true),
        (0x04, false),
        (0xe3, false),
    ];
    assert_eq!(usages, expected);

    pane.update(cx, |p, cx| p.hand_back(cx));
    wait("release", cx, |cx| control(&pane, cx).is_none());
}

#[gpui::test]
fn what_is_copied_on_the_device_is_on_the_mac_s_clipboard(cx: &mut TestAppContext) {
    let copies = |usage, text: &str| Rule {
        when: When::Key(usage),
        then: vec![Effect {
            after_ms: 0,
            what: What::Copy(text.into()),
        }],
    };
    // Its app copies at a press of the arrow as well, of its own accord.
    let script = Script {
        rules: vec![
            copies(0x06, "copied"),
            copies(0x1b, "cut"),
            copies(0x4f, "the app's own"),
        ],
        ..Script::default()
    };
    let shim = Shim::serve_script(false, "Fake 1", [400., 800., 2.], script);
    let (pane, mut cx) = mount(&shim.paths, cx);
    let cx = &mut cx;
    go_live(&pane, cx);
    cx.update(|window, cx| {
        let focus = pane.read(cx).focus.clone();
        window.focus(&focus, cx);
        cx.write_clipboard(
            gpui::ClipboardKind::Standard,
            ClipboardItem::new_string("the Mac's".into()),
        );
    });
    let has = |cx: &mut VisualTestContext| {
        cx.read(|cx| cx.read_clipboard(gpui::ClipboardKind::Standard))
            .and_then(|i| i.text())
    };
    cx.simulate_keystrokes("right");
    wait("a key", cx, |_| !shim.input().is_empty());
    cx.run_until_parked_with_frame();
    assert_eq!(has(cx).as_deref(), Some("the Mac's"));
    for (keys, text) in [("cmd-c", "copied"), ("cmd-x", "cut")] {
        cx.simulate_keystrokes(keys);
        wait("a copy", cx, |cx| has(cx).as_deref() == Some(text));
    }
    pane.read_with(cx, |p, _| assert!(p.copies.is_empty()));
}

#[gpui::test]
fn a_held_key_is_let_go_of_as_command_goes_down(cx: &mut TestAppContext) {
    let shim = Shim::start();
    let (pane, mut cx) = mount(&shim.paths, cx);
    let cx = &mut cx;
    go_live(&pane, cx);
    cx.update(|window, cx| {
        let focus = pane.read(cx).focus.clone();
        window.focus(&focus, cx);
    });
    cx.run_until_parked_with_frame();
    // macOS tells nothing of the key coming up before ⌘ does.
    cx.simulate_event(KeyDownEvent {
        keystroke: gpui::Keystroke::parse("backspace").unwrap(),
        is_held: false,
        prefer_character_input: false,
    });
    cx.simulate_modifiers_change(Modifiers::command());
    cx.simulate_modifiers_change(Modifiers::none());
    wait("keys", cx, |_| shim.input().len() == 2);
    let backspace = |phase| InputEvent::Key { usage: 0x2a, phase };
    let events = shim.input().into_iter().map(|(_, event)| event);
    let expected = [Press::Down, Press::Up].map(backspace);
    assert!(events.eq(expected));
}

#[gpui::test]
fn composed_text_waits_until_it_is_done(cx: &mut TestAppContext) {
    let shim = Shim::start();
    let (pane, mut cx) = mount(&shim.paths, cx);
    let cx = &mut cx;
    go_live(&pane, cx);
    cx.update(|window, cx| {
        let focus = pane.read(cx).focus.clone();
        window.focus(&focus, cx);
    });
    cx.run_until_parked_with_frame();
    let mut input = text::DeviceInput {
        pane: pane.downgrade(),
        at: Default::default(),
    };
    use gpui::InputHandler as _;
    cx.update(|w, cx| input.replace_and_mark_text_in_range(None, "´", None, w, cx));
    // The input method has the keys meanwhile.
    cx.simulate_keystrokes("backspace");
    assert!(pane.read_with(cx, |p, _| p.preedit.is_some()));
    assert_eq!(shim.input(), []);
    cx.update(|w, cx| input.replace_text_in_range(None, "é", w, cx));
    assert!(pane.read_with(cx, |p, _| p.preedit.is_none()));
    wait("text", cx, |cx| control(&pane, cx) == Some(Actor::User));
}

#[gpui::test]
fn a_hidden_pane_lifts_its_fingers_and_tells_the_shim(cx: &mut TestAppContext) {
    let shim = Shim::start();
    let (pane, mut cx) = mount(&shim.paths, cx);
    let cx = &mut cx;
    go_live(&pane, cx);
    let watched = |cx: &mut VisualTestContext| {
        pane.read_with(cx, |p, _| p.state.as_ref().is_some_and(|s| s.watched))
    };
    wait("viewer", cx, watched);
    let placed = pane.read_with(cx, |p, _| p.placed.get().unwrap());
    cx.simulate_mouse_down(placed.screen.center(), MouseButton::Left, Modifiers::none());
    pane.update(cx, |p, cx| p.set_shown(false, cx));
    wait("hidden pane", cx, |cx| !watched(cx));
    let phases: Vec<_> = (shim.input().into_iter())
        .filter_map(|(_, event)| match event {
            InputEvent::Touch { phase, .. } => Some(phase),
            _ => None,
        })
        .collect();
    assert_eq!(phases, [TouchPhase::Down, TouchPhase::Cancel]);
    pane.update(cx, |p, cx| p.set_shown(true, cx));
    wait("viewer", cx, watched);
}

#[gpui::test]
fn a_screenshot_goes_to_the_chat_whatever_becomes_of_its_file(cx: &mut TestAppContext) {
    let shim = Shim::start();
    let (pane, mut cx) = mount(&shim.paths, cx);
    let cx = &mut cx;
    go_live(&pane, cx);
    let attached = Rc::new(Cell::new(None));
    let heard = attached.clone();
    cx.update(|_, cx| {
        cx.subscribe(&pane, move |_, event: &DeviceEvent, _| match event {
            DeviceEvent::Attach(_, png, name) => heard.set(Some(Ok((png.clone(), name.clone())))),
            DeviceEvent::Failed(why) => heard.set(Some(Err(why.clone()))),
            _ => {}
        })
        .detach()
    });
    let answer = |cx: &mut VisualTestContext| {
        let mut heard = None;
        wait("screenshot", cx, |_| {
            heard = attached.take();
            heard.is_some()
        });
        heard.unwrap()
    };
    pane.update(cx, |p, cx| p.screenshot(Shot::Attach(None), cx));
    let (png, name) = answer(cx).unwrap();
    let media = shim.dir().join(run::MEDIA_DIR);
    assert_eq!(std::fs::read(media.join(&name)).unwrap(), png);

    // Once it is heard of, the file may go.
    pane.update(cx, |p, cx| {
        p.shots.insert(77, Shot::Attach(None));
        p.shot(77, &name, cx);
    });
    std::fs::remove_file(media.join(&name)).unwrap();
    assert_eq!(answer(cx).unwrap().0, png);

    // One already gone is told without its path or the system's error.
    pane.update(cx, |p, cx| {
        p.shots.insert(78, Shot::Attach(None));
        p.shot(78, &name, cx);
    });
    assert_eq!(answer(cx).unwrap_err(), SHOT_LOST);
}

#[gpui::test]
fn a_screenshot_is_for_the_chat_it_was_taken_in(cx: &mut TestAppContext) {
    let chat = |n: u8| format!("{n:026}").parse::<SessionId>().unwrap();
    let shim = Shim::start();
    let (pane, mut cx) = mount(&shim.paths, cx);
    let cx = &mut cx;
    go_live(&pane, cx);
    pane.update(cx, |p, _| p.chat = Some((chat(1), "First".into())));
    let heard = Rc::new(Cell::new(None));
    let to = heard.clone();
    cx.update(|_, cx| {
        cx.subscribe(&pane, move |_, event: &DeviceEvent, _| {
            if let DeviceEvent::Attach(chat, ..) = event {
                to.set(Some(*chat));
            }
        })
        .detach()
    });
    // The user goes to another before the device answers.
    pane.update(cx, |p, cx| {
        p.screenshot(Shot::Attach(p.chat_id()), cx);
        p.chat = Some((chat(2), "Second".into()));
    });
    wait("screenshot", cx, |_| heard.get().is_some());
    assert_eq!(heard.get(), Some(Some(chat(1))));
}

#[gpui::test]
fn the_end_of_the_run_is_said(cx: &mut TestAppContext) {
    let shim = Shim::start();
    let (pane, mut cx) = mount(&shim.paths, cx);
    let cx = &mut cx;
    go_live(&pane, cx);
    write_gated(&mut shim.daemon(), Features::EMPTY, &Request::Shutdown {}).unwrap();
    wait("end", cx, |cx| {
        pane.read_with(cx, |p, _| matches!(p.phase(), Phase::Ended { .. }))
    });
}

/// Accepts a viewer as a shim does.
fn welcome(listener: &IpcListener, instance: u32) -> BufReader<IpcStream> {
    let (mut stream, _) = listener.accept().unwrap();
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let hello = read_msg::<Request>(&mut reader).unwrap().unwrap();
    assert!(matches!(hello, Request::Hello(_)));
    let welcome = Event::Welcome(Box::new(Welcome {
        protocol: PROTOCOL,
        build_id: "test".into(),
        device_id: DEVICE.into(),
        run_id: RUN.into(),
        instance,
        features: Features::ALL,
        next_seq: 7,
        state: DeviceState {
            power: Power::On,
            capabilities: Capabilities {
                frames: Availability::Available,
                touch: Availability::Available,
                ..Capabilities::default()
            },
            watched: true,
            ..DeviceState::default()
        },
    }));
    write_gated(&mut stream, Features::ALL, &welcome).unwrap();
    reader
}

#[gpui::test]
fn a_restarted_shim_is_found_and_gets_nothing_meant_for_the_last(cx: &mut TestAppContext) {
    let paths = paths();
    let tmp = Shim {
        paths: paths.clone(),
        tmp: tempfile::tempdir().unwrap(),
    };
    let socket = run::socket_path(&paths, DEVICE, RUN).unwrap();
    std::fs::create_dir_all(socket.parent().unwrap()).unwrap();
    let listener = IpcListener::bind(&socket).unwrap();
    let (pane, mut cx) = mount(&paths, cx);
    let cx = &mut cx;
    let first = welcome(&listener, 1);
    go_live(&pane, cx);
    let placed = pane.read_with(cx, |p, _| p.placed.get().unwrap());
    cx.simulate_mouse_down(placed.screen.center(), MouseButton::Left, Modifiers::none());

    drop(first);
    drop(listener);
    std::fs::remove_file(&socket).unwrap();
    wait("loss", cx, |cx| {
        pane.read_with(cx, |p, _| p.phase() == Phase::Stale)
    });
    // The picture and the outline stay, and input goes nowhere.
    assert_eq!(pane.read_with(cx, |p, _| p.placed.get()), Some(placed));
    assert!(pane.read_with(cx, |p, _| p.frames.size().is_some()));
    cx.simulate_mouse_up(placed.screen.center(), MouseButton::Left, Modifiers::none());
    cx.simulate_mouse_down(placed.screen.center(), MouseButton::Left, Modifiers::none());
    cx.simulate_mouse_up(placed.screen.center(), MouseButton::Left, Modifiers::none());

    let listener = IpcListener::bind(&socket).unwrap();
    let mut second = welcome(&listener, 2);
    let first = read_msg::<Request>(&mut second).unwrap().unwrap();
    assert_eq!(first, Request::Show { visible: true });
    let tail = read_msg::<Request>(&mut second).unwrap().unwrap();
    assert!(matches!(
        tail,
        Request::Tail {
            from: Cursor::Seq(7),
            ..
        }
    ));
    go_live(&pane, cx);
    // A swipe from beyond the lower edge starts there.
    let below = placed.screen.bottom_center() + point(px(0.), px(4.));
    cx.simulate_mouse_down(below, MouseButton::Left, Modifiers::none());
    let next = read_msg::<Request>(&mut second).unwrap().unwrap();
    assert!(matches!(
        next,
        Request::Input {
            event: InputEvent::Touch {
                phase: TouchPhase::Down,
                edge: Some(Edge::Bottom),
                ..
            },
            ..
        }
    ));
    drop(tmp);
}

#[gpui::test]
fn the_user_answers_an_agent_that_asks_for_control(cx: &mut TestAppContext) {
    let shim = Shim::start();
    let (pane, mut cx) = mount(&shim.paths, cx);
    let cx = &mut cx;
    go_live(&pane, cx);
    let ask = chasm_protocol::DeviceAsk {
        session: "01JEB6Q9X1Y2Z3A4B5C6D7E8G0".parse().unwrap(),
        why: "check the banner".into(),
        since_ms: 1,
    };
    pane.update(cx, |p, cx| {
        p.told.ask = Some(ask);
        cx.notify();
    });
    cx.run_until_parked_with_frame();
    // There is nothing to answer before the user has control.
    assert!(cx.debug_bounds("device-keep").is_none());
    let screen = pane.read_with(cx, |p, _| p.placed.get().unwrap().screen);
    cx.simulate_click(screen.center(), Modifiers::none());
    wait("control", cx, |cx| control(&pane, cx) == Some(Actor::User));

    let declined = std::rc::Rc::new(std::cell::Cell::new(0));
    let count = declined.clone();
    let _heard = cx.update(|_, cx| {
        cx.subscribe(&pane, move |_, event, _| {
            if *event == super::DeviceEvent::Decline {
                count.set(count.get() + 1)
            }
        })
    });
    let click = |id, cx: &mut VisualTestContext| {
        let at = cx.debug_bounds(id).unwrap().center();
        cx.simulate_click(at, Modifiers::none());
    };
    click("device-keep", cx);
    assert_eq!(declined.get(), 1);
    assert_eq!(control(&pane, cx), Some(Actor::User));
    click("device-hand-over", cx);
    wait("release", cx, |cx| control(&pane, cx).is_none());
    assert_eq!(declined.get(), 1);
}

/// A pane whose user has control.
fn controlled(shim: &Shim, cx: &mut TestAppContext) -> (Entity<DevicePane>, VisualTestContext) {
    let (pane, mut window_cx) = mount(&shim.paths, cx);
    let cx = &mut window_cx;
    go_live(&pane, cx);
    let screen = pane.read_with(cx, |p, _| p.placed.get().unwrap().screen);
    cx.simulate_click(screen.center(), Modifiers::none());
    wait("control", cx, |cx| control(&pane, cx) == Some(Actor::User));
    // The click is over once the finger is up.
    let up = |(_, event): &(Actor, InputEvent)| {
        matches!(
            event,
            InputEvent::Touch {
                phase: TouchPhase::Up,
                ..
            }
        )
    };
    wait("the finger to lift", cx, |_| shim.input().iter().any(up));
    (pane, window_cx)
}

/// What an agent asks for control with.
pub(super) fn asked() -> chasm_protocol::DeviceAsk {
    chasm_protocol::DeviceAsk {
        session: "01JEB6Q9X1Y2Z3A4B5C6D7E8G0".parse().unwrap(),
        why: "check the banner that comes after signing in".into(),
        since_ms: 1,
    }
}

#[gpui::test]
fn a_locked_device_says_so_and_a_click_wakes_it(cx: &mut TestAppContext) {
    let shim = Shim::start();
    let (pane, mut cx) = controlled(&shim, cx);
    let cx = &mut cx;
    let says = |cx: &mut VisualTestContext| {
        cx.run_until_parked_with_frame();
        cx.debug_bounds("device-locked").is_some()
    };
    assert!(!says(cx));
    let touches = |shim: &Shim| {
        let touch = |(_, event): &(Actor, InputEvent)| matches!(event, InputEvent::Touch { .. });
        shim.input().iter().filter(|i| touch(i)).count()
    };
    let before = touches(&shim);
    let side_button = |cx: &mut VisualTestContext| {
        // The button pressed before it is let go of.
        cx.advance_clock(PRESS);
        cx.run_until_parked_with_frame();
        pane.update(cx, |p, cx| p.press_button(Button::Lock, cx));
    };
    side_button(cx);
    wait("lock", cx, says);

    // The click goes to the button that wakes it, and not to what is there.
    let screen = pane.read_with(cx, |p, _| p.placed.get().unwrap().screen);
    cx.simulate_click(screen.center(), Modifiers::none());
    wait("waking", cx, |cx| !says(cx));
    let home = |(_, event): &(Actor, InputEvent)| {
        matches!(
            event,
            InputEvent::Button {
                button: Button::Home,
                phase: Press::Down
            }
        )
    };
    assert_eq!(shim.input().iter().filter(|i| home(i)).count(), 1);
    assert_eq!(touches(&shim), before);

    // The side button wakes it as well.
    for locked in [true, false] {
        side_button(cx);
        wait("the side button", cx, |cx| says(cx) == locked);
    }
}

#[test]
fn a_locked_device_is_awake_once_its_screen_moves() {
    let start = Instant::now();
    let at = |ms: u64| start + Duration::from_millis(ms);
    // Many pictures show it go dark, and then its clock moves on.
    let sleeps = || {
        let mut locked = Locked::new(100);
        locked.since = start;
        for (ms, pictures) in [
            (16, 101),
            (900, 140),
            (2100, 141),
            (60_000, 142),
            (60_100, 144),
        ] {
            assert!(!locked.wakes(pictures, at(ms)), "{ms}");
        }
        locked
    };
    // Something wakes it.
    let mut locked = sleeps();
    let woke = (0..20).find(|n| locked.wakes(145 + n, at(70_000 + n * 16)));
    assert!(woke.is_some());
    // One picture a second is no wake.
    let mut locked = sleeps();
    assert!((0..60).all(|n| !locked.wakes(145 + n, at(70_000 + n * 1000))));
}

#[gpui::test]
fn the_key_beside_hand_back_hands_back(cx: &mut TestAppContext) {
    let shim = Shim::start();
    let (pane, mut cx) = controlled(&shim, cx);
    let cx = &mut cx;
    cx.run_until_parked_with_frame();
    assert!(cx.debug_bounds("device-hand-back").is_some());
    let left = std::rc::Rc::new(std::cell::Cell::new(0));
    let counts = left.clone();
    cx.update(|_, cx| {
        cx.subscribe(&pane, move |_, event: &DeviceEvent, _| {
            if *event == DeviceEvent::Leave {
                counts.set(counts.get() + 1);
            }
        })
        .detach()
    });
    // Leaving what is inspected hands nothing back.
    assert!(pane.read_with(cx, |p, _| p.leaving_hands_back()));
    cx.update(|window, cx| pane.update(cx, |p, cx| p.toggle_inspecting(window, cx)));
    pane.update(cx, |p, _| assert!(p.inspecting()));
    assert!(!pane.read_with(cx, |p, _| p.leaving_hands_back()));
    cx.update(|window, cx| pane.update(cx, |p, cx| p.toggle_inspecting(window, cx)));
    cx.run_until_parked_with_frame();
    cx.simulate_keystrokes("shift-escape");
    wait("no control", cx, |cx| control(&pane, cx).is_none());
    assert_eq!(left.get(), 1);
}

#[gpui::test]
fn folding_device_exposes_fold_and_keeps_inspected_shape(cx: &mut TestAppContext) {
    // Non-folding device: can_fold is false.
    {
        let plain = Shim::start();
        let (pane, mut visual) = mount(&plain.paths, cx);
        go_live(&pane, &mut visual);
        assert!(!pane.read_with(&visual, |p, _| p.can_fold()));
    }

    // Folding device: can_fold is true, toggling sends Fold and takes control,
    // and folding underneath an open Inspect keeps the frozen screen's shape.
    let script = Script {
        inner_screen: Some(Screen {
            id: 3,
            width: 951.,
            height: 669.,
            scale: 3.,
            orientation: Orientation::Portrait,
            fold: Some(Fold::Open),
        }),
        ..Default::default()
    };
    let shim = Shim::serve_script(false, "iPhone Duo", [466., 678., 3.], script);
    let (pane, mut cx) = mount(&shim.paths, cx);
    let cx = &mut cx;
    go_live(&pane, cx);
    assert!(pane.read_with(cx, |p, _| p.can_fold()));
    assert_eq!(
        pane.read_with(cx, |p, _| p.fold_state()),
        Some(Fold::Closed)
    );

    // Toggle fold from pane: sends Fold::Open and updates state.
    pane.update(cx, |p, cx| p.toggle_fold(cx));
    wait("unfolded", cx, |cx| {
        pane.read_with(cx, |p, _| p.fold_state() == Some(Fold::Open))
    });
    assert!(
        shim.input()
            .contains(&(Actor::User, InputEvent::Fold { to: Fold::Open }))
    );

    // Start Inspect on the inner screen, then fold back to outer screen while
    // Inspect is open: drawn_shape must remain the frozen inner screen's shape.
    pane.update(cx, |p, cx| {
        p.frames.fake(2853, 2007);
        cx.notify();
    });
    cx.run_until_parked_with_frame();
    let inner_shape = pane.read_with(cx, |p, _| p.drawn_shape());
    cx.update(|window, cx| pane.update(cx, |p, cx| p.toggle_inspecting(window, cx)));
    assert!(pane.read_with(cx, |p, _| p.inspecting()));
    let mut state = pane.read_with(cx, |p, _| p.state.clone().unwrap());
    state.screen = Some(Screen {
        id: 1,
        width: 466.,
        height: 678.,
        scale: 3.,
        orientation: Orientation::Portrait,
        fold: Some(Fold::Closed),
    });
    pane.update(cx, |p, cx| {
        p.set_state(state);
        cx.notify();
    });
    assert_eq!(pane.read_with(cx, |p, _| p.drawn_shape()), inner_shape);
}

#[gpui::test]
fn android_pane_offers_back_and_recents_and_renders_without_ios_outline(cx: &mut TestAppContext) {
    let shim = Shim::serve_script(
        false,
        "Pixel 8",
        [412., 915., 2.625],
        Script {
            system: "Android 15".into(),
            ..Script::default()
        },
    );
    let (pane, mut cx) = mount(&shim.paths, cx);
    let cx = &mut cx;
    pane.update(cx, |p, cx| {
        p.told.platform = Some(chasm_protocol::DevicePlatform::Android);
        cx.notify();
    });
    go_live(&pane, cx);

    // Pixel 8 has no Xcode outline; its screen geometry and rounded outline come from DeviceState.
    let (placed, outline) = pane.read_with(cx, |p, _| {
        let placed = p.placed.get().unwrap();
        let outline = p.seen().outline(placed.shape);
        (placed, outline)
    });
    assert_eq!((placed.shape.width, placed.shape.height), (412., 915.));
    assert!(!outline.points().is_empty());

    // Toolbar shows Back and Recents for Android and clicking them sends the buttons to the shim.
    let back = cx.debug_bounds("device-back").unwrap().center();
    let recents = cx.debug_bounds("device-recents").unwrap().center();
    cx.simulate_click(back, Modifiers::none());
    cx.advance_clock(PRESS);
    cx.run_until_parked_with_frame();
    cx.simulate_click(recents, Modifiers::none());
    cx.advance_clock(PRESS);
    cx.run_until_parked_with_frame();

    let pressed = |button: Button| {
        shim.input().iter().any(|(_, e)| {
            matches!(
                e,
                InputEvent::Button {
                    button: b,
                    phase: Press::Down
                } if *b == button
            )
        })
    };
    wait("android buttons", cx, |_| {
        pressed(Button::Back) && pressed(Button::Recents)
    });

    // Menu includes Back and Recents for Android, and omits them for iOS.
    let caps = Capabilities {
        buttons: Availability::Available,
        ..Capabilities::default()
    };
    let android_menu = view::menu_items(
        Some(&caps),
        true,
        true,
        false,
        Orientation::Portrait,
        None,
        &[],
    );
    assert!(android_menu.iter().any(|i| i.label == "Back" && i.enabled));
    assert!(
        android_menu
            .iter()
            .any(|i| i.label == "Recents" && i.enabled)
    );
    assert!(android_menu.iter().any(|i| i.label == "Power button"));
    assert!(
        !android_menu
            .iter()
            .any(|i| i.label == "Show or hide keyboard")
    );

    let ios_menu = view::menu_items(
        Some(&caps),
        false,
        true,
        false,
        Orientation::Portrait,
        None,
        &[],
    );
    assert!(!ios_menu.iter().any(|i| i.label == "Back"));
    assert!(!ios_menu.iter().any(|i| i.label == "Recents"));
    assert!(ios_menu.iter().any(|i| i.label == "Side button"));
    assert!(ios_menu.iter().any(|i| i.label == "Show or hide keyboard"));
}

#[gpui::test]
fn android_edit_shortcuts_send_ctrl_and_sync_clipboard(cx: &mut TestAppContext) {
    let copies = |usage, text: &str| Rule {
        when: When::Key(usage),
        then: vec![Effect {
            after_ms: 0,
            what: What::Copy(text.into()),
        }],
    };
    let script = Script {
        system: "Android 15".into(),
        rules: vec![copies(0x06, "copied"), copies(0x1b, "cut")],
        ..Script::default()
    };
    let shim = Shim::serve_script(false, "Pixel 8", [412., 915., 2.625], script);
    let (pane, mut cx) = mount(&shim.paths, cx);
    let cx = &mut cx;
    pane.update(cx, |p, cx| {
        p.told.platform = Some(chasm_protocol::DevicePlatform::Android);
        cx.notify();
    });
    go_live(&pane, cx);
    cx.update(|window, cx| {
        let focus = pane.read(cx).focus.clone();
        window.focus(&focus, cx);
    });
    cx.run_until_parked_with_frame();

    let has = |cx: &mut VisualTestContext| {
        cx.read(|cx| cx.read_clipboard(gpui::ClipboardKind::Standard))
            .and_then(|i| i.text())
    };

    // Edit actions (Copy, Cut, SelectAll, Undo, Redo) translate to Ctrl chords on Android
    // and sync clipboard on Copy/Cut.
    cx.simulate_keystrokes(chasm_editor::secondary!("c"));
    wait("copy sync", cx, |cx| has(cx).as_deref() == Some("copied"));
    cx.simulate_keystrokes(chasm_editor::secondary!("x"));
    wait("cut sync", cx, |cx| has(cx).as_deref() == Some("cut"));
    cx.simulate_keystrokes(chasm_editor::secondary!("a"));
    cx.simulate_keystrokes(chasm_editor::secondary!("z"));
    cx.simulate_keystrokes(chasm_editor::secondary!("shift-z"));

    // Keys no binding makes an action of do the same, held with ⌘ or ⌃.
    for keys in ["ctrl-c", "cmd-c"] {
        cx.update(|_, cx| {
            cx.write_clipboard(
                gpui::ClipboardKind::Standard,
                ClipboardItem::new_string("stale".into()),
            );
        });
        cx.simulate_keystrokes(keys);
        wait(keys, cx, |cx| has(cx).as_deref() == Some("copied"));
    }

    let key_usages: Vec<(u16, bool)> = shim
        .input()
        .into_iter()
        .filter_map(|(_, e)| match e {
            InputEvent::Key { usage, phase } => Some((usage, phase == Press::Down)),
            _ => None,
        })
        .collect();
    // Never sends HID Command/Meta (0xe3); always uses Ctrl (0xe0).
    assert!(
        !key_usages.iter().any(|(u, _)| *u == 0xe3),
        "unexpected Meta key on Android: {key_usages:?}"
    );
    assert!(key_usages.contains(&(0xe0, true)), "{key_usages:?}");
    for usage in [0x06, 0x1b, 0x04, 0x1d] {
        assert!(
            key_usages.contains(&(usage, true)),
            "missing key usage {usage:#x} in {key_usages:?}"
        );
    }
    assert!(key_usages.contains(&(0xe1, true)), "{key_usages:?}");
    pane.read_with(cx, |p, _| assert!(p.copies.is_empty()));
}
