#![cfg(unix)]

//! Runs `chasm-device-shim` over a scripted device and talks to it through
//! its socket as chasmd and the app would.

mod common;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::thread;
use std::time::{Duration, Instant};

use chasm_device_protocol::journal::{
    ControlCause, Crash, Cursor, EndReason, Entry, Kinds, LogLevel, LogLine,
};
use chasm_device_protocol::run::{self, EndCause, Limits, Status};
use chasm_device_protocol::*;
use chasm_device_shim::fake::{What, When};
use common::*;

#[test]
fn the_wrong_clients_are_refused_with_a_reason() {
    let run = Run::start(script());
    let hello = run.hello(Role::Daemon, 5);
    let (mut daemon, _) = run.connect(Role::Daemon, 5);
    let cases = [
        (
            Hello {
                protocol: PROTOCOL + 1,
                ..hello.clone()
            },
            Refusal::UnsupportedProtocol,
        ),
        (
            Hello {
                channel: "other".into(),
                ..hello.clone()
            },
            Refusal::WrongChannel,
        ),
        (
            Hello {
                run_id: "other".into(),
                epoch: 9,
                ..hello.clone()
            },
            Refusal::WrongRun,
        ),
        (
            Hello {
                epoch: 4,
                ..hello.clone()
            },
            Refusal::StaleEpoch,
        ),
    ];
    for (hello, expected) in cases {
        let mut client = run.dial(&Request::Hello(hello));
        let event = client.event();
        assert!(
            matches!(&event, Event::Refused { reason, .. } if *reason == expected),
            "{event:?}"
        );
        assert!(client.closed());
    }
    let mut mute = run.dial(&Request::Shutdown {});
    assert_eq!(mute.refusal().0, Refusal::BadRequest);
    // None of them touched the daemon in charge.
    daemon.send(&Request::Tree {
        req: 1,
        offscreen: false,
    });
    daemon.wait(|e| matches!(e, Event::Tree { req: 1, .. }).then_some(()));
}

#[test]
fn a_viewer_cant_speak_for_an_agent_or_end_the_run() {
    let run = Run::start(script());
    let (mut viewer, _) = run.connect(Role::Viewer, 0);
    for request in [
        Request::Input {
            actor: agent(),
            event: touch(0, TouchPhase::Down, 1.0, 1.0),
        },
        Request::Act(Box::new(tap(1, "go"))),
        Request::Shutdown {},
    ] {
        viewer.send(&request);
        assert_eq!(viewer.refusal().0, Refusal::NotAllowed, "{request:?}");
    }
    let (mut daemon, _) = run.connect(Role::Daemon, 1);
    daemon.send(&Request::Show { visible: true });
    assert_eq!(daemon.refusal().0, Refusal::NotAllowed);
}

/// Sends everything that would use or read the device, and says what each is
/// refused as.
fn refused(client: &mut Client, actor: &Actor, daemon: bool) -> Vec<Refusal> {
    let mut requests = vec![
        Request::Input {
            actor: actor.clone(),
            event: touch(0, TouchPhase::Down, 1.0, 1.0),
        },
        Request::Screenshot { req: 1 },
    ];
    requests.push(match daemon {
        true => Request::Act(Box::new(tap(99, "go"))),
        false => Request::Tree {
            req: 2,
            offscreen: false,
        },
    });
    let mut reasons = Vec::new();
    for request in requests {
        client.send(&request);
        reasons.push(client.refusal().0);
    }
    reasons
}

#[test]
fn a_locked_device_is_watched_and_used_by_nobody() {
    let mut run = Run::start_locked(script());
    let (mut viewer, welcome) = run.connect(Role::Viewer, 0);
    assert!(welcome.state.locked);
    let all_busy = |reasons: Vec<Refusal>| assert!(reasons.iter().all(|r| *r == Refusal::Busy));
    all_busy(refused(&mut viewer, &Actor::User, false));
    // Only chasmd lets anybody in, and by saying so rather than by being there.
    viewer.send(&Request::Lock { locked: false });
    assert_eq!(viewer.refusal().0, Refusal::NotAllowed);
    let (mut daemon, _) = run.connect(Role::Daemon, 1);
    all_busy(refused(&mut daemon, &agent(), true));

    // It alone sees whether there is anything to use yet.
    daemon.send(&Request::Tree {
        req: 3,
        offscreen: false,
    });
    daemon.wait(|e| matches!(e, Event::Tree { req: 3, .. }).then_some(()));

    // Nor does a shim that takes the place of a killed one.
    daemon.send(&Request::Lock { locked: false });
    viewer.state(|s| !s.locked);
    run.kill();
    run.restart();
    let (mut viewer, welcome) = run.connect(Role::Viewer, 0);
    assert!(welcome.state.locked);
    all_busy(refused(&mut viewer, &Actor::User, false));
    assert_eq!(run.touches(), []);

    let (mut daemon, _) = run.connect(Role::Daemon, 2);
    daemon.send(&Request::Lock { locked: false });
    viewer.state(|s| !s.locked);
    assert_eq!(daemon.act(tap(2, "go")).delivered, Delivered::All);
}

#[test]
fn locking_a_device_stops_whatever_it_is_used_for() {
    let hold = HoldFile::new();
    let mut script = script();
    script.rule(When::Tap("go".into()), [(1, What::Hold(hold.path()))]);
    let run = Run::start(script);
    let (mut daemon, _) = run.connect(Role::Daemon, 1);
    let (mut viewer, _) = run.connect(Role::Viewer, 0);
    daemon.send(&Request::Act(Box::new(tap(1, "go"))));
    run.wait_input(1);
    daemon.send(&Request::Lock { locked: true });
    assert_eq!(daemon.result(1).stop, Stop::Cancelled);
    // Fingers are lifted, the user's too.
    daemon.send(&Request::Release { actor: agent() });
    daemon.send(&Request::Lock { locked: false });
    viewer.state(|s| s.control.is_none() && !s.locked);
    viewer.input(touch(0, TouchPhase::Down, 1.0, 1.0));
    run.wait_entries(|_| run.touches().last() == Some(&(Actor::User, TouchPhase::Down)));
    daemon.send(&Request::Lock { locked: true });
    run.wait_entries(|_| {
        matches!(
            run.touches().last(),
            Some((Actor::User, TouchPhase::Up | TouchPhase::Cancel))
        )
    });
    assert_eq!(refused(&mut daemon, &agent(), true), [Refusal::Busy; 3]);
}

#[test]
fn an_act_settles_and_says_what_changed() {
    let mut script = script();
    script.rule(
        When::Tap("go".into()),
        [
            (0, What::Show("busy".into())),
            (700, What::Show("done".into())),
            (
                300,
                What::Log(LogLine {
                    level: LogLevel::Error,
                    process: "app".into(),
                    message: "it broke".into(),
                    ..LogLine::default()
                }),
            ),
        ],
    );
    let run = Run::start(script);
    let (mut daemon, _) = run.connect(Role::Daemon, 1);
    let result = daemon.act(tap(1, "go"));
    assert_eq!(result.stop, Stop::Settled);
    assert_eq!(result.delivered, Delivered::All);
    let identifiers = |nodes: &[Node]| -> Vec<String> {
        nodes
            .iter()
            .filter_map(|n| n.element.identifier.clone())
            .collect()
    };
    assert_eq!(identifiers(&result.diff.added), ["finished"]);
    assert_eq!(result.errors, ["app: it broke"]);

    // What it was aimed at is gone now.
    assert_eq!(daemon.act(tap(2, "go")).stop, Stop::NotFound);
    let mut stale = tap(3, "go");
    stale.action = Action::Tap {
        target: Target::Element(ElementRef {
            id: 9,
            identifier: Some("something else".into()),
            ..ElementRef::default()
        }),
        hold_ms: None,
    };
    let result = daemon.act(stale);
    assert!(matches!(result.stop, Stop::Stale { .. }), "{result:?}");
    assert_eq!(result.delivered, Delivered::Nothing);

    // An expectation that is never met ends at the limit.
    let mut wait = tap(4, "go");
    wait.action = Action::Wait { after: None };
    wait.expect = Some(Expectation::Appears(Selector::identifier("never")));
    wait.limit_ms = Some(Act::MAX_LIMIT_MS);
    let result = daemon.act(wait);
    assert_eq!((result.stop, result.met), (Stop::Settled, Some(false)));

    // The journal has the same, in order.
    let entries = run.entries(Kinds::ACTION.or(Kinds::INPUT).or(Kinds::CONTROL));
    assert!(
        matches!(
            entries[..],
            [
                Entry::Control {
                    to: Some(_),
                    cause: ControlCause::Input,
                    ..
                },
                Entry::ActionStarted { id: 1, .. },
                Entry::Aimed { action: 1, .. },
                Entry::Input {
                    action: Some(1),
                    error: None,
                    ..
                },
                Entry::Input {
                    action: Some(1),
                    ..
                },
                Entry::ActionFinished { id: 1, .. },
                Entry::ActionStarted { id: 2, .. },
                ..
            ]
        ),
        "{entries:#?}"
    );
}

#[test]
fn a_step_is_recorded_without_the_secrets_it_names() {
    const SECRET: &str = "correct horse";
    let run = Run::start(script());
    let (mut daemon, _) = run.connect(Role::Daemon, 1);
    let step = |part| {
        Request::Step(Box::new(Step {
            id: 9,
            actor: agent(),
            part,
        }))
    };
    let awaits = |text: &str| {
        step(StepPart::Awaits {
            expected: Expected {
                text: text.into(),
                gone: false,
            },
        })
    };
    let into = Some("Password".to_owned());
    daemon.send(&step(StepPart::Began {
        doing: Doing::Type { into },
    }));
    daemon.act(Act {
        action: Action::Type {
            target: Some(Target::Match(Selector::identifier("password"))),
            text: SECRET.into(),
            replace: false,
            secret: false,
        },
        step: Some(9),
        ..tap(1, "go")
    });
    daemon.send(&awaits("Welcome"));
    // As the screen is searched: in any case, and for a part of it.
    daemon.send(&awaits(&SECRET.to_uppercase()));
    daemon.send(&awaits(&SECRET[..5]));
    let not_done = Some(format!("Nothing on the screen says {:?}.", &SECRET[1..6]));
    daemon.send(&step(StepPart::Ended {
        met: None,
        not_done,
    }));
    run.wait_entries(|entries| {
        let ended =
            |e: &Entry| matches!(e, Entry::Step(s) if matches!(s.part, StepPart::Ended { .. }));
        entries.iter().any(ended)
    });
    let mut said: Vec<String> = Vec::new();
    for entry in run.entries(Kinds::ACTION) {
        match entry {
            Entry::Step(mut step) => said.extend(step.part.texts().map(|t| t.clone())),
            Entry::ActionStarted { step, .. } => assert_eq!(step, Some(9)),
            _ => {}
        }
    }
    let hidden = "[redacted]";
    assert_eq!(
        said,
        [
            "Password",
            "Welcome",
            hidden,
            hidden,
            "Nothing on the screen says \"[redacted]\"."
        ]
    );
}

#[test]
fn only_a_step_that_acts_by_itself_takes_control() {
    let run = Run::start(script());
    let (mut daemon, _) = run.connect(Role::Daemon, 1);
    let (mut viewer, _) = run.connect(Role::Viewer, 0);
    let began = |doing| {
        Request::Step(Box::new(Step {
            id: 9,
            actor: agent(),
            part: StepPart::Began { doing },
        }))
    };
    viewer.send(&began(Doing::Wait {}));
    assert_eq!(viewer.refusal().0, Refusal::NotAllowed);
    let tap = Doing::Tap {
        on: Some("Go".into()),
        hold: false,
    };
    daemon.send(&began(tap.clone()));
    run.wait_entries(|entries| entries.iter().any(|e| matches!(e, Entry::Step(_))));
    let controls = || run.entries(Kinds::CONTROL).len();
    assert_eq!(controls(), 0);
    daemon.send(&began(Doing::Launch { app: "Todo".into() }));
    viewer.state(|s| s.control == Some(agent()));
    viewer.touch();
    viewer.state(|s| s.control == Some(Actor::User));
    daemon.send(&began(tap));
    assert_eq!(daemon.refusal().0, Refusal::NotInControl);
}

/// A user's touch, in the middle of an action whose driver may or may not
/// listen, ends it at once and is the next thing the device gets.
#[test]
fn a_user_takes_over_in_the_middle_of_an_action() {
    for deaf in [false, true] {
        let hold = HoldFile::new();
        let mut script = script();
        let what = if deaf {
            What::Hang(hold.path())
        } else {
            What::Hold(hold.path())
        };
        // Held up with the finger down.
        script.rule(When::Down("go".into()), [(1, what)]);
        let run = Run::start(script);
        let (mut daemon, _) = run.connect(Role::Daemon, 1);
        let (mut viewer, _) = run.connect(Role::Viewer, 0);
        daemon.send(&Request::Act(Box::new(tap(1, "go"))));
        run.wait_input(1);

        viewer.input(touch(0, TouchPhase::Down, 5.0, 5.0));
        let result = daemon.result(1);
        assert_eq!(result.stop, Stop::TakenOver { by: Actor::User });
        assert_eq!(result.delivered, Delivered::Partly);
        viewer.input(touch(0, TouchPhase::Up, 5.0, 5.0));
        // A viewer that goes has its fingers cancelled, maybe before the shim
        // has read the last it sent.
        run.wait_entries(|_| run.touches().contains(&(Actor::User, TouchPhase::Up)));
        let state = viewer.state(|s| s.control == Some(Actor::User) && !s.acting);
        assert_eq!(state.power, Power::On);

        // Until the user gives it back the agent gets nothing, also once
        // the user has let go and has left.
        drop(viewer);
        for request in [
            Request::Act(Box::new(tap(2, "go"))),
            Request::Input {
                actor: agent(),
                event: touch(0, TouchPhase::Down, 1.0, 1.0),
            },
        ] {
            daemon.send(&request);
            assert_eq!(daemon.refusal().0, Refusal::NotInControl, "{request:?}");
        }
        hold.release();
        let (mut viewer, _) = run.connect(Role::Viewer, 0);
        viewer.send(&Request::Release { actor: Actor::User });
        viewer.state(|s| s.control.is_none());
        // Nothing holds the driver up now.
        let result = retry_busy(&mut daemon, tap(3, "go"));
        assert_eq!(result.stop, Stop::Settled);

        let touches = run.touches();
        assert_eq!(
            touches[..4],
            [
                (agent(), TouchPhase::Down),
                (agent(), TouchPhase::Cancel),
                (Actor::User, TouchPhase::Down),
                (Actor::User, TouchPhase::Up),
            ],
            "deaf: {deaf}"
        );
    }
}

/// Whenever the takeover comes, the agent has no input after it.
#[test]
fn takeover_races_never_let_the_agent_in_after_the_user() {
    let run = Run::start(script());
    let (mut daemon, _) = run.connect(Role::Daemon, 1);
    let (mut viewer, _) = run.connect(Role::Viewer, 0);
    for round in 0..150u32 {
        let id = u128::from(round) + 1;
        daemon.send(&Request::Act(Box::new(Act {
            action: Action::Drag {
                from: Target::Point(Point::new(1.0, 1.0)),
                to: Target::Point(Point::new(50.0, 50.0)),
                duration_ms: None,
                edge: None,
            },
            ..tap(id, "go")
        })));
        // Spread over the time an action takes.
        thread::sleep(Duration::from_micros(u64::from(round % 50) * 20));
        viewer.input(touch(1, TouchPhase::Down, 9.0, 9.0));
        viewer.input(touch(1, TouchPhase::Up, 9.0, 9.0));
        let answer = daemon.wait(|e| match e {
            Event::ActDone { id: done, result } if done == id => Some(Some(result.stop)),
            Event::Refused { reason, .. } => {
                // `Busy` while the last action's thread is on its way out.
                assert!(matches!(reason, Refusal::NotInControl | Refusal::Busy));
                Some(None)
            }
            _ => None,
        });
        assert!(
            matches!(
                answer,
                None | Some(Stop::Settled | Stop::TakenOver { by: Actor::User })
            ),
            "{answer:?}"
        );
        viewer.state(|s| s.control == Some(Actor::User));
        viewer.send(&Request::Release { actor: Actor::User });
        viewer.state(|s| s.control.is_none());
    }
    let mut control = None;
    let mut down = Vec::new();
    let mut taken = 0;
    for entry in run.entries(Kinds::ALL) {
        match entry {
            Entry::Control { from, to, .. } => {
                assert_eq!(from, control);
                assert!(down.is_empty(), "{down:?} held across a change");
                control = to;
            }
            Entry::Input {
                actor,
                event: InputEvent::Touch { finger, phase, .. },
                ..
            } => {
                // Lifting what the last one held comes just before.
                assert_eq!(Some(&actor), control.as_ref());
                match phase {
                    TouchPhase::Down => down.push(finger),
                    TouchPhase::Up | TouchPhase::Cancel => down.retain(|f| *f != finger),
                    TouchPhase::Move => assert!(down.contains(&finger)),
                }
            }
            Entry::ActionFinished { result, .. } => {
                taken += u32::from(matches!(result.stop, Stop::TakenOver { .. }));
            }
            _ => {}
        }
    }
    assert!(taken > 0, "no round tested what it is for");
    println!("taken over mid-action in {taken} of 150 rounds");
}

#[test]
fn agents_wait_for_each_other() {
    let run = Run::start(script());
    let (mut daemon, _) = run.connect(Role::Daemon, 1);
    let other = Actor::Agent {
        session: "s2".into(),
        turn: None,
    };
    assert_eq!(daemon.act(tap(1, "go")).stop, Stop::Settled);
    // Another turn of the same session is the same holder.
    let act = |id, actor: &Actor| Act {
        actor: actor.clone(),
        ..tap(id, "go")
    };
    let later = Actor::Agent {
        session: "s1".into(),
        turn: Some("t9".into()),
    };
    assert_eq!(daemon.act(act(2, &later)).stop, Stop::Settled);
    daemon.send(&Request::Act(Box::new(act(3, &other))));
    let (reason, detail) = daemon.refusal();
    assert_eq!(reason, Refusal::NotInControl);
    assert!(detail.contains("s1"), "{detail}");
    // Someone else's release does nothing.
    daemon.send(&Request::Release {
        actor: other.clone(),
    });
    daemon.send(&Request::Release { actor: agent() });
    daemon.state(|s| s.control.is_none());
    daemon.send(&Request::Act(Box::new(act(4, &other))));
    daemon.state(|s| s.control == Some(other.clone()));
}

#[test]
fn an_action_can_be_cancelled_and_a_panicking_driver_survived() {
    let hold = HoldFile::new();
    let mut script = script();
    script.rule(When::Tap("go".into()), [(1, What::Hold(hold.path()))]);
    script.rule(When::Tap("field".into()), [(1, What::Panic)]);
    let run = Run::start(script);
    let (mut daemon, _) = run.connect(Role::Daemon, 1);
    daemon.send(&Request::Act(Box::new(tap(1, "go"))));
    run.wait_input(1);
    daemon.send(&Request::Act(Box::new(tap(2, "go"))));
    assert_eq!(daemon.refusal().0, Refusal::Busy);
    daemon.send(&Request::CancelAct { id: 1 });
    assert_eq!(daemon.result(1).stop, Stop::Cancelled);
    let result = retry_busy(&mut daemon, tap(3, "field"));
    assert!(matches!(result.stop, Stop::Failed { .. }), "{result:?}");
    // Cancelling left the agent in control.
    let state = run.wait_state(|s| !s.acting);
    assert_eq!(state.control, Some(agent()));
    // The panic is reported on the run's own channel, and goes with it.
    let crashes = run.crashes_dir();
    let reports = chasm_core::crash::reports(&crashes);
    assert_eq!(reports.len(), 1, "{reports:?}");
    assert!(reports[0].first_line().ends_with("the script says so"));
    drop(run);
    assert!(!crashes.parent().unwrap().exists());
}

#[test]
fn a_vanished_viewer_leaves_no_finger_down_but_keeps_control() {
    let run = Run::start(script());
    let (mut viewer, _) = run.connect(Role::Viewer, 0);
    viewer.input(touch(0, TouchPhase::Down, 5.0, 5.0));
    viewer.input(touch(0, TouchPhase::Move, 6.0, 7.0));
    viewer.input(InputEvent::Key {
        usage: 0xe1,
        phase: Press::Down,
    });
    // Input of different connections has no order of its own.
    run.wait_entries(|entries| {
        let is_key = |e: &Entry| {
            matches!(
                e,
                Entry::Input {
                    event: InputEvent::Key { .. },
                    ..
                }
            )
        };
        entries.iter().any(is_key)
    });
    let (mut second, _) = run.connect(Role::Viewer, 0);
    second.input(touch(1, TouchPhase::Down, 1.0, 1.0));
    assert_eq!(second.refusal().0, Refusal::Busy);
    second.input(touch(1, TouchPhase::Up, 1.0, 1.0));
    assert_eq!(second.refusal().0, Refusal::BadRequest);
    drop(viewer);
    run.wait_entries(|entries| {
        entries.iter().any(|e| {
            matches!(e, Entry::Input {
                event: InputEvent::Touch { phase: TouchPhase::Cancel, at, .. }, ..
            } if *at == Point::new(6.0, 7.0))
        }) && entries.iter().any(|e| {
            matches!(
                e,
                Entry::Input {
                    event: InputEvent::Key {
                        usage: 0xe1,
                        phase: Press::Up
                    },
                    ..
                }
            )
        })
    });
    second.input(touch(1, TouchPhase::Down, 1.0, 1.0));
    second.input(touch(1, TouchPhase::Up, 1.0, 1.0));
    let (_, welcome) = run.connect(Role::Viewer, 0);
    assert_eq!(welcome.state.control, Some(Actor::User));
}

#[test]
fn what_is_typed_into_a_secure_field_stays_out_of_the_run() {
    let mut script = script();
    script.rule(
        When::Tap("go".into()),
        [(
            0,
            What::Log(LogLine {
                level: LogLevel::Error,
                process: "app".into(),
                message: "login with correct horse".into(),
                ..LogLine::default()
            }),
        )],
    );
    let run = Run::start(script);
    let (mut daemon, _) = run.connect(Role::Daemon, 1);
    let (mut viewer, _) = run.connect(Role::Viewer, 0);
    let typed = |id, field: &str, text: &str| Act {
        action: Action::Type {
            target: Some(Target::Match(Selector::identifier(field))),
            text: text.into(),
            replace: false,
            secret: false,
        },
        expect: Some(Expectation::Value {
            of: Selector::identifier(field),
            is: text.into(),
        }),
        limit_ms: Some(1000),
        ..tap(id, "go")
    };
    assert_eq!(daemon.act(typed(1, "field", "plain words")).met, Some(true));
    daemon.act(typed(2, "password", "correct horse"));
    daemon.act(tap(3, "go"));
    // The user, key by key, by pasting, and on the on-screen keyboard.
    let key = |phase| InputEvent::Key { usage: 0x2b, phase };
    viewer.input(key(Press::Down));
    viewer.input(key(Press::Up));
    viewer.input(InputEvent::Text {
        text: "battery staple".into(),
    });
    viewer.input(touch(0, TouchPhase::Down, 33.0, 433.0));
    viewer.input(touch(0, TouchPhase::Up, 33.0, 433.0));
    viewer.input(touch(0, TouchPhase::Down, 77.0, 7.0));
    viewer.input(touch(0, TouchPhase::Up, 77.0, 7.0));
    viewer.send(&Request::Tree {
        req: 1,
        offscreen: false,
    });
    viewer.wait(|e| matches!(e, Event::Tree { .. }).then_some(()));

    let entries = run.wait_entries(|entries| entries.iter().any(|e| matches!(e, Entry::Tree(_))));
    let mut all = Vec::new();
    for file in run.files() {
        all.extend(fs::read(file).unwrap());
    }
    let has = |text: &str| all.windows(text.len()).any(|w| w == text.as_bytes());
    assert!(has("plain words"));
    assert!(has("login with [redacted]"));
    for secret in ["correct horse", "battery staple", "•"] {
        assert!(!has(secret), "{secret}");
    }
    let users: Vec<_> = entries
        .iter()
        .filter(|e| {
            matches!(
                e,
                Entry::Input {
                    actor: Actor::User,
                    ..
                } | Entry::SecureInput {
                    actor: Actor::User,
                    ..
                }
            )
        })
        .collect();
    // One for all that may have been secret, then the tap elsewhere.
    assert!(
        matches!(
            users[..],
            [
                Entry::SecureInput { .. },
                Entry::Input {
                    event: InputEvent::Touch {
                        phase: TouchPhase::Down,
                        ..
                    },
                    ..
                },
                Entry::Input { .. },
            ]
        ),
        "{users:#?}"
    );
}

#[test]
fn the_user_is_told_what_they_copied_unless_it_may_be_a_secret() {
    const SECRET: &str = "correct horse";
    let mut script = script();
    for (key, text) in [(0x06, "a word"), (0x1b, SECRET)] {
        script.rule(When::Key(key), [(0, What::Copy(text.into()))]);
    }
    let run = Run::start(script);
    let (mut daemon, _) = run.connect(Role::Daemon, 1);
    let (mut viewer, _) = run.connect(Role::Viewer, 0);
    let press = |client: &mut Client, usage| {
        for phase in [Press::Down, Press::Up] {
            client.input(InputEvent::Key { usage, phase });
        }
    };
    let told = |client: &mut Client, req| {
        client.wait(|e| match e {
            Event::Copied { req: r, text } if r == req => Some(Ok(text.0)),
            Event::Refused {
                request: Some(RequestId::Req(r)),
                reason,
                ..
            } if r == req => Some(Err(reason)),
            _ => None,
        })
    };
    daemon.act(Act {
        action: Action::Type {
            target: Some(Target::Match(Selector::identifier("password"))),
            text: SECRET.into(),
            replace: false,
            secret: false,
        },
        ..tap(1, "go")
    });
    // From the field itself.
    viewer.send(&Request::Copy { req: 1 });
    press(&mut viewer, 0x06);
    assert_eq!(told(&mut viewer, 1), Err(Refusal::NotAllowed));
    viewer.input(touch(0, TouchPhase::Down, 22.0, 222.0));
    viewer.input(touch(0, TouchPhase::Up, 22.0, 222.0));
    viewer.send(&Request::Copy { req: 2 });
    press(&mut viewer, 0x06);
    assert_eq!(told(&mut viewer, 2), Ok("a word".into()));
    // From anywhere else that has it.
    viewer.send(&Request::Copy { req: 3 });
    press(&mut viewer, 0x1b);
    assert_eq!(told(&mut viewer, 3), Err(Refusal::NotAllowed));
    // A key that copies nothing has nothing told of what was there.
    viewer.send(&Request::Copy { req: 4 });
    press(&mut viewer, 0x4f);
    assert_eq!(told(&mut viewer, 4), Ok(String::new()));
    daemon.send(&Request::Copy { req: 5 });
    assert_eq!(told(&mut daemon, 5), Err(Refusal::NotAllowed));

    let mut all = Vec::new();
    for file in run.files() {
        if !file.ends_with("script.json") {
            all.extend(fs::read(file).unwrap());
        }
    }
    let has = |text: &str| all.windows(text.len()).any(|w| w == text.as_bytes());
    assert!(!has("a word") && !has(SECRET));
}

#[test]
fn a_restarted_daemon_gets_the_result_it_missed() {
    let hold = HoldFile::new();
    let mut script = script();
    script.rule(
        When::Tap("go".into()),
        [(1, What::Hold(hold.path())), (2, What::Show("done".into()))],
    );
    let run = Run::start(script);
    let (mut first, _) = run.connect(Role::Daemon, 1);
    first.send(&Request::Act(Box::new(tap(7, "go"))));
    run.wait_input(7);
    drop(first);
    let (mut second, welcome) = run.connect(Role::Daemon, 2);
    // The action went on without it.
    assert!(welcome.state.acting);
    second.send(&Request::Act(Box::new(tap(7, "go"))));
    hold.release();
    let result = second.result(7);
    assert_eq!(result.stop, Stop::Settled);
    // Asked again after its end, it gets the same without another tap.
    assert_eq!(second.act(tap(7, "go")), result);
    assert_eq!(run.touches().len(), 2);
}

#[test]
fn a_later_daemon_shuts_out_the_earlier_one() {
    let run = Run::start(script());
    let (mut old, _) = run.connect(Role::Daemon, 1);
    let (mut new, _) = run.connect(Role::Daemon, 2);
    assert_eq!(old.refusal().0, Refusal::Fenced);
    assert!(old.closed());
    assert_eq!(new.act(tap(1, "go")).stop, Stop::Settled);
}

#[test]
fn nothing_private_is_recorded_during_a_pause() {
    let mut script = script();
    script.rule(
        When::Tap("go".into()),
        [(
            0,
            What::Log(LogLine {
                level: LogLevel::Error,
                process: "app".into(),
                message: "tapped".into(),
                ..LogLine::default()
            }),
        )],
    );
    let mut run = Run::start(script);
    let (mut daemon, _) = run.connect(Role::Daemon, 1);
    let (mut viewer, _) = run.connect(Role::Viewer, 0);
    daemon.send(&Request::Pause { paused: true });
    let refused = daemon.wait(|e| match e {
        Event::Refused { reason, .. } => Some(reason),
        _ => None,
    });
    assert_eq!(refused, Refusal::NotAllowed);

    viewer.send(&Request::Pause { paused: true });
    run.wait_state(|s| s.paused);
    // An agent goes on, and gets its answer whole.
    assert_eq!(daemon.act(tap(1, "go")).errors, ["app: tapped"]);
    // The next shim keeps to it.
    run.kill();
    run.restart();
    assert!(run.wait_state(|_| true).paused);
    let (mut daemon, _) = run.connect(Role::Daemon, 1);
    let (mut viewer, _) = run.connect(Role::Viewer, 0);
    daemon.act(tap(2, "go"));
    viewer.input(touch(1, TouchPhase::Down, 1.0, 1.0));
    viewer.input(touch(1, TouchPhase::Up, 1.0, 1.0));
    viewer.send(&Request::Pause { paused: false });
    run.wait_state(|s| !s.paused);
    let kinds = Kinds::TREE.or(Kinds::LOG).or(Kinds::INPUT);
    assert_eq!(run.entries(kinds), []);
    let finished = |entries: Vec<Entry>| -> Vec<_> {
        let result = |e| match e {
            Entry::ActionFinished { result, .. } => Some(result.errors),
            _ => None,
        };
        entries.into_iter().filter_map(result).collect()
    };
    assert_eq!(
        finished(run.entries(Kinds::ACTION)),
        [Vec::<String>::new(), Vec::new()]
    );

    viewer.send(&Request::Release { actor: Actor::User });
    run.wait_state(|s| s.control.is_none());
    daemon.act(tap(3, "go"));
    assert_eq!(run.entries(Kinds::LOG).len(), 1);
    assert!(!run.entries(Kinds::INPUT).is_empty());
}

#[test]
fn a_killed_shim_is_taken_up_by_the_next() {
    let hold = HoldFile::new();
    let mut script = script();
    script.rule(When::Tap("go".into()), [(1, What::Hold(hold.path()))]);
    let mut run = Run::start(script);
    let (mut daemon, _) = run.connect(Role::Daemon, 1);
    daemon.act(tap(1, "field"));
    daemon.send(&Request::Act(Box::new(tap(2, "go"))));
    run.wait_input(2);
    let before = run.records().last().unwrap().seq;
    let Status::Served(Some(info)) = run::status(&run.dir()).unwrap() else {
        panic!("not served");
    };
    assert_eq!(info.pid, run.pid());
    run.kill();
    assert_eq!(run::status(&run.dir()).unwrap(), Status::Unserved);

    run.restart();
    // chasmd resumes the journal where it was.
    let (mut daemon, welcome) = run.connect(Role::Daemon, 1);
    assert_eq!(welcome.instance, 2);
    assert_eq!(welcome.state.control, Some(agent()));
    assert!(!welcome.state.acting);
    // The action cut off isn't repeated, and one before it is remembered.
    let result = daemon.act(tap(2, "go"));
    assert_eq!(result.stop, Stop::Interrupted);
    assert_eq!(result.delivered, Delivered::Partly);
    assert_eq!(daemon.act(tap(1, "field")).stop, Stop::Settled);
    daemon.send(&Request::Tail {
        from: Cursor::Seq(before + 1),
        kinds: Kinds::ALL,
    });
    let chunk = daemon.wait(|e| match e {
        Event::Tailed(chunk) => Some(chunk),
        _ => None,
    });
    assert_eq!(chunk.gap, None);
    let records = chunk.records().unwrap();
    assert_eq!(records[0].seq, before + 1);
    assert!(matches!(&records[0].entry, Entry::Header(h) if h.instance == 2));
}

#[test]
fn a_killed_shim_doesnt_give_the_agent_the_users_control() {
    let mut run = Run::start(script());
    let (mut viewer, _) = run.connect(Role::Viewer, 0);
    viewer.input(touch(0, TouchPhase::Down, 5.0, 5.0));
    viewer.state(|s| s.control == Some(Actor::User));
    for _ in 0..2 {
        run.kill();
        run.restart();
    }
    let (mut daemon, welcome) = run.connect(Role::Daemon, 1);
    assert_eq!(welcome.state.control, Some(Actor::User));
    daemon.send(&Request::Act(Box::new(tap(1, "go"))));
    assert_eq!(daemon.refusal().0, Refusal::NotInControl);
}

#[test]
fn a_second_shim_leaves_the_first_alone() {
    let run = Run::start(script());
    let (mut daemon, _) = run.connect(Role::Daemon, 1);
    let status = run.command().status().unwrap();
    assert!(!status.success());
    assert_eq!(daemon.act(tap(1, "go")).stop, Stop::Settled);
}

#[test]
fn the_run_ends_in_order_when_asked() {
    let hold = HoldFile::new();
    let mut script = script();
    script.rule(When::Tap("go".into()), [(1, What::Hold(hold.path()))]);
    let mut run = Run::start(script);
    let (mut daemon, _) = run.connect(Role::Daemon, 1);
    let (mut viewer, _) = run.connect(Role::Viewer, 0);
    viewer.send(&Request::Tail {
        from: Cursor::Start,
        kinds: Kinds::ALL,
    });
    daemon.send(&Request::Act(Box::new(tap(1, "go"))));
    run.wait_input(1);
    daemon.send(&Request::Shutdown {});
    assert_eq!(daemon.result(1).stop, Stop::DeviceLost);
    // A viewer gets all of the journal before it is told.
    let mut last = None;
    viewer.wait(|e| match e {
        Event::Tailed(chunk) => {
            last = chunk.records().unwrap().pop().or(last.take());
            None
        }
        Event::Ended { reason } => {
            assert_eq!(reason, EndReason::Shutdown);
            Some(())
        }
        _ => None,
    });
    assert!(matches!(last.unwrap().entry, Entry::Ended { .. }));
    assert!(viewer.closed());
    run.wait_exit();
    let Status::Ended(ended) = run::status(&run.dir()).unwrap() else {
        panic!("not ended");
    };
    assert_eq!(ended.cause, EndCause::Finished);
    assert!(!run.socket().exists());
    // It can't be taken up again.
    assert!(!run.command().status().unwrap().success());
}

#[test]
fn a_deleted_device_ends_the_run_and_a_stopped_one_doesnt() {
    let mut script = script();
    script.rule(
        When::Tap("field".into()),
        [
            (10, What::Power(Power::Off)),
            (20, What::Power(Power::Booting)),
        ],
    );
    script.rule(When::Tap("go".into()), [(0, What::Gone)]);
    let mut run = Run::start(script.clone());
    let (mut daemon, _) = run.connect(Role::Daemon, 1);
    assert_eq!(daemon.act(tap(1, "field")).stop, Stop::DeviceLost);
    assert!(!run.wait_state(|s| s.power == Power::Booting).acting);
    let stop = retry_busy(&mut daemon, tap(2, "go")).stop;
    assert_eq!(stop, Stop::DeviceLost);
    daemon.send(&Request::Shutdown {});
    run.wait_exit();

    let mut run = Run::start(script);
    let (mut viewer, _) = run.connect(Role::Viewer, 0);
    let (x, y) = GO;
    viewer.input(touch(0, TouchPhase::Down, x, y));
    viewer.input(touch(0, TouchPhase::Up, x, y));
    let reason = viewer.wait(|e| match e {
        Event::Ended { reason } => Some(reason),
        _ => None,
    });
    assert_eq!(reason, EndReason::DeviceGone);
    run.wait_exit();
}

#[test]
fn a_client_that_doesnt_read_holds_nobody_up() {
    let run = Run::start(script());
    // It asks for much and never reads.
    let (mut stuck, _) = run.connect(Role::Viewer, 0);
    stuck.send(&Request::Tail {
        from: Cursor::Start,
        kinds: Kinds::ALL,
    });
    let (mut viewer, _) = run.connect(Role::Viewer, 0);
    let (mut daemon, _) = run.connect(Role::Daemon, 1);
    let start = Instant::now();
    for i in 0..20_000 {
        let phase = match i {
            0 => TouchPhase::Down,
            _ => TouchPhase::Move,
        };
        viewer.input(touch(0, phase, i as f32, 1.0));
    }
    viewer.send(&Request::Tree {
        req: 1,
        offscreen: false,
    });
    viewer.wait(|e| matches!(e, Event::Tree { .. }).then_some(()));
    println!("20000 touches in {:?}", start.elapsed());
    daemon.state(|s| s.control == Some(Actor::User));
    // Once it reads again it gets every record, unless it was cut off.
    let mut expected = 1;
    let complete = std::iter::from_fn(|| stuck.next()).any(|event| {
        if let Event::Tailed(chunk) = event {
            assert_eq!(chunk.gap, None);
            for record in chunk.records().unwrap() {
                assert_eq!(record.seq, expected);
                expected += 1;
            }
        }
        expected > 20_000
    });
    assert!(complete, "it was cut off at {expected}");
}

#[test]
fn a_client_that_floods_without_reading_is_cut_off() {
    let run = Run::start(script());
    let (mut flood, _) = run.connect(Role::Viewer, 0);
    let stray = Request::Input {
        actor: Actor::User,
        event: touch(0, TouchPhase::Up, 1.0, 1.0),
    };
    let deadline = Instant::now() + TIMEOUT;
    // Each is refused, and the refusals pile up.
    while flood.try_send(&stray) {
        assert!(Instant::now() < deadline, "never cut off");
    }
    let (_, welcome) = run.connect(Role::Viewer, 0);
    assert_eq!(welcome.state.control, None, "a stray lift took control");
}

#[test]
fn an_older_client_gets_only_what_it_knows() {
    let run = Run::start(script());
    let mut hello = run.hello(Role::Viewer, 0);
    hello.features = Features::EMPTY;
    let mut old = run.dial(&Request::Hello(hello.clone()));
    let Event::Welcome(welcome) = old.event() else {
        panic!("not welcomed");
    };
    assert_eq!(welcome.features, Features::EMPTY);
    old.touch();
    let mut seen = Vec::new();
    old.wait(|e| {
        seen.push(e.clone());
        matches!(e, Event::State(s) if s.control.is_some()).then_some(())
    });
    assert!(!seen.iter().any(|e| matches!(e, Event::Frames { .. })));

    // One from the future offers more than there is, and says things this
    // shim doesn't know. The connection goes on.
    hello.features = Features(u64::MAX);
    let mut new = run.dial(&Request::Hello(hello));
    let Event::Welcome(welcome) = new.event() else {
        panic!("not welcomed");
    };
    assert_eq!(welcome.features, Features::ALL);
    let service = new.wait(|e| match e {
        Event::Frames { service } => service,
        _ => None,
    });
    assert_eq!(service.name, FRAMES);
    new.send_raw(&FutureRequest::Fold { angle: 90 });
    assert_eq!(new.refusal().0, Refusal::BadRequest);
    new.send(&Request::Screenshot { req: 3 });
    let file = new.wait(|e| match e {
        Event::Screenshot { req: 3, file } => Some(file),
        _ => None,
    });
    let png = run.dir().join(run::MEDIA_DIR).join(file);
    assert!(fs::read(&png).unwrap().starts_with(b"\x89PNG"));
    // The name of the frame service is a secret.
    for file in run.files() {
        let data = fs::read(&file).unwrap();
        let found = data.windows(FRAMES.len()).any(|w| w == FRAMES.as_bytes());
        // The script is the test's own.
        assert!(!found || file.ends_with("script.json"), "{file:?}");
    }
}

#[test]
fn oversized_and_malformed_requests_are_refused() {
    let run = Run::start(script());
    let (mut viewer, _) = run.connect(Role::Viewer, 0);
    let text = |len: usize| Request::Input {
        actor: Actor::User,
        event: InputEvent::Text {
            text: TypedText("x".repeat(len)),
        },
    };
    for request in [
        text(MAX_TEXT + 1),
        text(MAX_REQUEST),
        Request::Input {
            actor: Actor::User,
            event: touch(0, TouchPhase::Down, f32::NAN, 0.0),
        },
    ] {
        viewer.send_raw(&request);
        assert_eq!(viewer.refusal().0, Refusal::BadRequest);
    }
    let (_, welcome) = run.connect(Role::Viewer, 0);
    assert_eq!(welcome.state.control, None);
}

#[test]
fn the_run_keeps_within_its_caps() {
    let limits = Limits {
        journal_bytes: 200 << 10,
        media_bytes: 1000,
    };
    let run = Run::start_with(script(), limits);
    let (mut viewer, _) = run.connect(Role::Viewer, 0);
    let mut shots = Vec::new();
    for req in 0..30 {
        for i in 0..200 {
            let phase = match i {
                0 => TouchPhase::Down,
                199 => TouchPhase::Up,
                _ => TouchPhase::Move,
            };
            viewer.input(touch(0, phase, i as f32, 1.0));
        }
        viewer.send(&Request::Screenshot { req });
        shots.push(viewer.wait(|e| match e {
            Event::Screenshot { file, .. } => Some(file),
            _ => None,
        }));
    }
    let size = |dir: &str| -> u64 {
        fs::read_dir(run.dir().join(dir))
            .unwrap()
            .map(|e| e.unwrap().metadata().unwrap().len())
            .sum()
    };
    assert!(size(run::JOURNAL_DIR) <= limits.journal_bytes);
    assert!(size(run::MEDIA_DIR) <= limits.media_bytes);
    let media = run.dir().join(run::MEDIA_DIR);
    assert!(!media.join(&shots[0]).exists());
    assert!(media.join(shots.last().unwrap()).exists());

    // A client that asks from the start is told what is gone.
    viewer.send(&Request::Tail {
        from: Cursor::Seq(1),
        kinds: Kinds::MEDIA,
    });
    let chunk = viewer.wait(|e| match e {
        Event::Tailed(chunk) => Some(chunk),
        _ => None,
    });
    assert_eq!(chunk.gap.map(|g| g.from_seq), Some(1));
}

#[test]
fn a_run_is_private_to_the_user() {
    let run = Run::start(script());
    let (mut viewer, _) = run.connect(Role::Viewer, 0);
    viewer.send(&Request::Screenshot { req: 1 });
    viewer.wait(|e| matches!(e, Event::Screenshot { .. }).then_some(()));
    let mode = |path: PathBuf| fs::metadata(path).unwrap().permissions().mode() & 0o777;
    for dir in ["", run::JOURNAL_DIR, run::MEDIA_DIR] {
        assert_eq!(mode(run.dir().join(dir)), 0o700, "{dir}");
    }
    for file in run.files() {
        assert_eq!(mode(file.clone()) & 0o077, 0, "{file:?}");
    }
}

#[test]
fn showing_is_counted_per_viewer() {
    let run = Run::start(script());
    let (mut one, _) = run.connect(Role::Viewer, 0);
    let (mut two, _) = run.connect(Role::Viewer, 0);
    one.send(&Request::Show { visible: true });
    two.send(&Request::Show { visible: true });
    two.state(|s| s.watched);
    one.send(&Request::Show { visible: false });
    drop(two);
    one.state(|s| !s.watched);
}

#[test]
fn a_secret_typed_into_any_field_stays_out_of_the_run_and_the_answers() {
    let mut script = script();
    script.rule(
        When::Tap("go".into()),
        [(
            0,
            What::Log(LogLine {
                level: LogLevel::Error,
                process: "app".into(),
                message: "token hunter2horse refused".into(),
                ..LogLine::default()
            }),
        )],
    );
    let run = Run::start(script);
    let (mut daemon, _) = run.connect(Role::Daemon, 1);
    let typed = daemon.act(Act {
        action: Action::Type {
            target: Some(Target::Match(Selector::identifier("field"))),
            text: "hunter2horse".into(),
            replace: true,
            secret: true,
        },
        expect: None,
        ..tap(1, "go")
    });
    assert_eq!(typed.stop, Stop::Settled, "{typed:?}");
    let tapped = daemon.act(tap(2, "go"));
    daemon.send(&Request::Tree {
        req: 1,
        offscreen: true,
    });
    let tree = daemon.wait(|e| match e {
        Event::Tree { .. } => Some(format!("{e:?}")),
        _ => None,
    });
    run.wait_entries(|entries| entries.iter().any(|e| matches!(e, Entry::Tree(_))));
    for answer in [format!("{typed:?}"), format!("{tapped:?}"), tree] {
        assert!(!answer.contains("hunter2horse"), "{answer}");
    }
    for file in run.files() {
        let bytes = fs::read(file).unwrap();
        assert!(!bytes.windows(12).any(|w| w == b"hunter2horse"));
    }
}

#[test]
fn a_secret_across_a_cut_leaves_no_part_of_itself() {
    const SECRET: &str = "QZQZhunterQZQZhorse";
    // Cut in its middle: after 4096 bytes, and a report after 256 KiB.
    let across = |cut: usize| format!("{}{SECRET} end", ".".repeat(cut - 9));
    let mut script = script();
    script.rule(
        When::Tap("go".into()),
        [
            (
                0,
                What::Log(LogLine {
                    level: LogLevel::Error,
                    process: "app".into(),
                    message: across(4096),
                    ..LogLine::default()
                }),
            ),
            (
                0,
                What::Crash(Crash {
                    process: "app".into(),
                    bundle: None,
                    reason: across(4096),
                    frames: vec![across(4096)],
                    file: None,
                    report: across(256 << 10),
                }),
            ),
            (
                0,
                What::SetValue {
                    of: "field".into(),
                    to: across(4096),
                },
            ),
        ],
    );
    let run = Run::start(script);
    let (mut daemon, _) = run.connect(Role::Daemon, 1);
    daemon.act(Act {
        action: Action::Type {
            target: Some(Target::Match(Selector::identifier("password"))),
            text: SECRET.into(),
            replace: true,
            secret: false,
        },
        ..tap(1, "go")
    });
    let tapped = daemon.act(tap(2, "go"));
    daemon.send(&Request::Tree {
        req: 1,
        offscreen: true,
    });
    let tree = daemon.wait(|e| match e {
        Event::Tree { .. } => Some(format!("{e:?}")),
        _ => None,
    });
    run.wait_entries(|entries| entries.iter().any(|e| matches!(e, Entry::Tree(_))));
    for answer in [format!("{tapped:?}"), tree] {
        assert!(!answer.contains("QZQZ"), "{answer}");
    }
    for file in run.files() {
        let bytes = fs::read(&file).unwrap();
        let found = bytes.windows(4).any(|w| w == b"QZQZ");
        assert!(!found, "{}", file.display());
    }
}

#[test]
fn text_is_found_by_part_of_what_an_element_says() {
    let run = Run::start(script());
    let (mut daemon, _) = run.connect(Role::Daemon, 1);
    let mut waits = |id, text: &str| {
        let mut act = tap(id, "go");
        act.action = Action::Wait { after: None };
        act.expect = Some(Expectation::Appears(Selector::text(text)));
        act.limit_ms = Some(300);
        daemon.act(act).met
    };
    let field = Selector::text("GO");
    assert_eq!(field.text.as_deref(), Some("GO"));
    assert_eq!(waits(1, "GO"), Some(true));
    assert_eq!(waits(2, "nowhere"), Some(false));
}

#[test]
fn the_user_s_control_lapses_only_while_nobody_shows_the_device() {
    let away = 300;
    let mut run = Run::start_away(script(), Limits::default(), away);
    let (mut daemon, _) = run.connect(Role::Daemon, 1);
    let (mut viewer, _) = run.connect(Role::Viewer, 0);
    viewer.send(&Request::Show { visible: true });
    viewer.touch();
    daemon.state(|s| s.control == Some(Actor::User) && s.watched);

    // Idle in a pane that is shown, and gone for less than it takes.
    thread::sleep(Duration::from_millis(2 * away));
    viewer.send(&Request::Show { visible: false });
    daemon.state(|s| !s.watched);
    viewer.send(&Request::Show { visible: true });
    let back = daemon.state(|s| s.watched);
    assert_eq!(back.control, Some(Actor::User));
    thread::sleep(Duration::from_millis(2 * away));

    drop(viewer);
    let left = daemon.state(|s| s.control.is_none());
    assert!(left.lapsed && !left.watched);
    let lapses = |run: &Run| {
        let lapsed = |e: &Entry| {
            matches!(
                e,
                Entry::Control {
                    to: None,
                    cause: ControlCause::Lapsed,
                    ..
                }
            )
        };
        run.entries(Kinds::ALL).iter().filter(|e| lapsed(e)).count()
    };
    assert_eq!(lapses(&run), 1);

    // A shim that starts anew goes on waiting for a user who doesn't come.
    let (mut viewer, _) = run.connect(Role::Viewer, 0);
    viewer.touch();
    let taken = daemon.state(|s| s.control.is_some());
    assert!(!taken.lapsed);
    run.kill();
    run.restart();
    run.wait_state(|s| s.lapsed);
}

#[test]
fn folding_switches_screens_respects_control_and_fails_on_non_folding_devices() {
    // Non-folding device: capability unavailable, fold action fails without touching it.
    let plain = Run::start(script());
    let (mut daemon, welcome) = plain.connect(Role::Daemon, 1);
    assert!(matches!(
        welcome.state.capabilities.fold,
        Availability::Unavailable { .. }
    ));
    assert_eq!(welcome.state.screen.unwrap().fold, None);
    let fold_act = |id, to| Act {
        id,
        actor: agent(),
        action: Action::Fold { to },
        expect: None,
        limit_ms: None,
        step: None,
    };
    let res = daemon.act(fold_act(1, Fold::Open));
    assert!(matches!(res.stop, Stop::Unavailable { .. }), "{res:?}");
    assert_eq!(res.delivered, Delivered::Nothing);

    // Folding device: switches between outer and inner screens, idempotent, respects control.
    let mut foldable = script();
    foldable.screen = Screen {
        id: 1,
        width: 466.0,
        height: 678.0,
        scale: 3.0,
        orientation: Orientation::Portrait,
        fold: Some(Fold::Closed),
    };
    foldable.inner_screen = Some(Screen {
        id: 3,
        width: 951.0,
        height: 669.0,
        scale: 3.0,
        orientation: Orientation::Portrait,
        fold: Some(Fold::Open),
    });
    let run = Run::start(foldable);
    let (mut daemon, welcome) = run.connect(Role::Daemon, 1);
    let (mut viewer, _) = run.connect(Role::Viewer, 0);
    assert_eq!(welcome.state.capabilities.fold, Availability::Available);
    assert_eq!(welcome.state.screen.unwrap().fold, Some(Fold::Closed));

    // Folding an already-folded device is no error.
    let res = daemon.act(fold_act(1, Fold::Closed));
    assert_eq!(res.stop, Stop::Settled);
    assert!(!res.unanswered);

    // Unfolding switches to the inner screen.
    let res = daemon.act(fold_act(2, Fold::Open));
    assert_eq!(res.stop, Stop::Settled);
    assert!(!res.unanswered);
    let state = viewer.state(|s| s.screen.and_then(|s| s.fold) == Some(Fold::Open));
    assert_eq!(state.screen.unwrap().width, 951.0);

    // Viewer folding takes control from the agent and switches back to outer screen.
    viewer.input(InputEvent::Fold { to: Fold::Closed });
    let state = daemon.state(|s| {
        s.control == Some(Actor::User) && s.screen.and_then(|s| s.fold) == Some(Fold::Closed)
    });
    assert_eq!(state.screen.unwrap().width, 466.0);

    // Agent can't fold while the user has control.
    daemon.send(&Request::Act(Box::new(fold_act(3, Fold::Open))));
    assert_eq!(daemon.refusal().0, Refusal::NotInControl);
}
