//! The window's side of a worktree's device, over what chasmd says of it.

use std::sync::atomic::{AtomicU32, Ordering};

use chasm_client::Event;
use chasm_protocol::{
    ActResult, Action, Created, DeviceBaseRow, DeviceBaseState, DeviceCommand, DeviceControl,
    DeviceDone, DeviceLease, DeviceLink, DevicePhase, DevicePool, DeviceProblem, DeviceRow,
    DeviceRun, DeviceSystem, DeviceWait, DevicesSnapshot, Rejection, ServerMsg, SessionStatus,
    SubId, Topic, TopicSnapshot, WorktreeRef,
};
use gpui::{Entity, Modifiers, TestAppContext, VisualTestContext};

use super::super::sidebar_view::tests::index_events;
use super::super::tests::{ack, id, last_acted};
use super::super::worktree_tests::{Start, agent, navigate, repo, shown};
use super::super::{PendingSheet, Shell};
use super::lease::{self, Asked, Lease, Offer};
use super::phase::Phase;
use crate::prefix::Cmd;
use crate::sync::SyncHub;

pub(super) fn row(phase: DevicePhase) -> DeviceRow {
    DeviceRow {
        platform: chasm_protocol::DevicePlatform::Ios,
        id: "d1".into(),
        worktree: repo(),
        base: Some("b1".into()),
        model: "iPhone 18".into(),
        system: "iOS 27.3".into(),
        udid: Some("U1".into()),
        phase,
        lease: Some(DeviceLease {
            since_ms: 1,
            session: None,
            profile: None,
        }),
        off: Vec::new(),
        memory_bytes: None,
        lost: false,
        unused: false,
        run: None,
        problem: None,
    }
}

fn base() -> DeviceBaseRow {
    DeviceBaseRow {
        platform: chasm_protocol::DevicePlatform::Ios,
        id: "b1".into(),
        model: "iPhone 18".into(),
        system: "iOS 27.3".into(),
        apps: Vec::new(),
        state: DeviceBaseState::Ready { prepared_ms: 1 },
        clones: 1,
        problem: None,
    }
}

pub(super) fn all(devices: Vec<DeviceRow>) -> DevicesSnapshot {
    DevicesSnapshot {
        enabled: true,
        pool: DevicePool {
            limit: 1,
            fixed: true,
            next_bytes: None,
            new_bytes: None,
            total: 2,
            booted: 1,
            elsewhere: 0,
        },
        bases: vec![base()],
        devices,
        installed: vec![
            DeviceSystem {
                platform: chasm_protocol::DevicePlatform::Ios,
                system: "iOS 26.5".into(),
                models: vec!["iPhone 17".into()],
            },
            DeviceSystem {
                platform: chasm_protocol::DevicePlatform::Ios,
                system: "iOS 27.3".into(),
                models: vec![
                    "iPhone 18 Pro".into(),
                    "iPhone 18".into(),
                    "iPad Air".into(),
                ],
            },
        ],
        looked: true,
        ..DevicesSnapshot::default()
    }
}

fn unavailable() -> DeviceRow {
    DeviceRow {
        run: Some(DeviceRun {
            id: "r1".into(),
            profile: None,
            link: DeviceLink::Unavailable {
                why: "this build can't drive simulators".into(),
            },
            ask: None,
            control: None,
            locked: false,
        }),
        ..row(DevicePhase::Ready {})
    }
}

fn card(all: &DevicesSnapshot) -> lease::Card {
    let name = |w: &WorktreeRef| w.path.trim_start_matches('/').to_owned();
    match lease::of(all, &repo(), &Asked::default(), &name) {
        Lease::Held(card) => card,
        running => panic!("{running:?}"),
    }
}

fn other(path: &str, phase: DevicePhase) -> DeviceRow {
    DeviceRow {
        id: path.into(),
        worktree: WorktreeRef {
            path: path.into(),
            ..repo()
        },
        ..row(phase)
    }
}

/// The worktrees whose devices the card offers to close.
fn closes(card: &lease::Card) -> Vec<&str> {
    (card.offers.iter())
        .filter_map(|offer| match offer {
            Offer::CloseOther { worktree, .. } => Some(worktree.path.as_str()),
            _ => None,
        })
        .collect()
}

#[test]
fn whatever_makes_room_can_be_closed_from_where_it_is_waited_for() {
    let agent = DeviceControl::Agent {
        session: "s1".into(),
    };
    let mut used = other("/login", DevicePhase::Ready {});
    used.run = Some(DeviceRun {
        link: DeviceLink::Connected {},
        control: Some(agent),
        ..unavailable().run.unwrap()
    });
    let waits = |wait, others: Vec<DeviceRow>| {
        let mut devices = vec![row(DevicePhase::Queued { position: 1, wait })];
        devices.extend(others);
        let mut all = all(devices);
        (all.pool.limit, all.pool.booted, all.pool.elsewhere) = (2, 2, 1);
        card(&all)
    };
    let free = || other("/checkout", DevicePhase::Ready {});
    let wait = DeviceWait::Slot {};

    // Several have the names they are told apart by.
    let two = waits(wait, vec![used.clone(), free()]);
    assert_eq!(closes(&two), ["/login", "/checkout"]);
    assert_eq!(two.offers[1].label(), "Close the one for checkout");
    assert_ne!(two.offers[0].id(), two.offers[1].id());
    assert_eq!(
        two.hint.unwrap(),
        "Chasm runs 2 devices at a time, and those for login and checkout are. \
         An agent is using the one for login."
    );
    // One that closes is no choice, nor is one that waits itself.
    let closing = other("/old", DevicePhase::Stopping {});
    let queued = other("/next", DevicePhase::Queued { position: 2, wait });
    let left = waits(wait, vec![closing.clone(), queued, free()]);
    assert_eq!(closes(&left), ["/checkout"]);

    // Closing one frees memory too, and a place among all simulators.
    for wait in [DeviceWait::Memory {}, DeviceWait::Elsewhere {}] {
        let one = waits(wait, vec![used.clone()]);
        assert_eq!(closes(&one), ["/login"]);
        let hint = one.hint.unwrap();
        assert!(
            hint.ends_with(
                " Closing the device for login, which an agent is using, makes room too."
            ),
            "{hint}"
        );
        assert_eq!(closes(&waits(wait, vec![used.clone(), free()])).len(), 2);
        let none = waits(wait, vec![closing.clone()]);
        assert_eq!(none.offers, [Offer::Cancel]);
        assert!(!none.hint.unwrap().contains("Closing"));
    }
}

fn serve(all: DevicesSnapshot, cx: &mut VisualTestContext) {
    let hub = cx.update(|_, cx| SyncHub::global(cx));
    hub.update(cx, |hub, cx| {
        let handle = hub.handle(&Topic::Devices {}).unwrap();
        // Each a new subscription, or a snapshot would need the next number.
        static NEXT: AtomicU32 = AtomicU32::new(9000);
        let sub = SubId(NEXT.fetch_add(1, Ordering::SeqCst));
        let seq = 0;
        let body = TopicSnapshot::Devices {
            snapshot: Box::new(all),
        };
        let msg = ServerMsg::Snapshot { sub, seq, body };
        let events = vec![
            Event::Resubscribed { handle, sub },
            Event::Topic { handle, msg },
        ];
        hub.apply_events(events, cx);
    });
    cx.run_until_parked_with_frame();
}

/// The shell of a server neither follows the devices of this machine nor
/// asks the server for any.
#[gpui::test]
fn a_servers_shell_has_no_devices(cx: &mut TestAppContext) {
    use crate::hosts::{HostRegistry, ServerId, ServerRecord};
    let registry = cx.update(HostRegistry::init_offline);
    let server = registry.update(cx, |hosts, cx| {
        let id = ServerId::parse("srv").unwrap();
        let record = ServerRecord::new(id, "build-box", "dev@build", "store", "stable");
        hosts.attach_remote_offline(record, cx).unwrap()
    });
    let there = server.hub().clone();
    let home = tempfile::tempdir().unwrap();
    let channel = chasm_core::channel::Channel::parse("test-no-devices").unwrap();
    let paths = chasm_core::channel::ChannelPaths::new(channel, home.path(), u32::MAX);
    let (shell, mut cx) =
        cx.add_window_view(|window, cx| Shell::new_for_host(server, paths, true, window, cx));
    let cx = &mut cx;
    let hub = cx.update(|_, cx| SyncHub::global(cx));
    let _here = hub.update(cx, |hub, cx| hub.acquire(Topic::Devices {}, cx));
    serve(all(vec![row(DevicePhase::Ready {})]), cx);
    assert!(there.read_with(cx, |hub, _| hub.handle(&Topic::Devices {}).is_none()));
    shell.update_in(cx, |shell, window, cx| {
        assert!(!shell.devices_on(cx));
        let why = shell.device_blocked(cx).unwrap();
        assert!(why.contains("server"), "{why}");
        assert!(shell.drive_device(&["booting"], window, cx).is_err());
    });
}

fn run(shell: &Entity<Shell>, cmd: Cmd, cx: &mut VisualTestContext) {
    shell.update_in(cx, |s, window, cx| s.run(cmd, window, cx));
    cx.run_until_parked_with_frame();
}

fn is_shown(shell: &Entity<Shell>, cx: &mut VisualTestContext) -> bool {
    let shown = shell.read_with(cx, |s, cx| s.device_shown(cx));
    assert_eq!(cx.debug_bounds("device-screen").is_some(), shown);
    shown
}

fn asked(cx: &mut VisualTestContext) -> Option<(chasm_protocol::ActionId, DeviceCommand)> {
    let (id, action) = last_acted(cx, |a| matches!(a, Action::Device(_)))?;
    match action {
        Action::Device(call) => {
            assert_eq!((call.worktree, call.from), (Some(repo()), None));
            Some((id, call.command))
        }
        _ => None,
    }
}

fn phase(shell: &Entity<Shell>, cx: &mut VisualTestContext) -> Phase {
    shell.read_with(cx, |s, cx| s.devices.panes[&repo()].read(cx).phase())
}

fn done(id: &str) -> ActResult {
    ActResult::Done {
        created: Some(Created::Device(DeviceDone {
            id: id.into(),
            ..DeviceDone::default()
        })),
        draft_rev: None,
    }
}

#[gpui::test]
fn a_device_opens_without_a_question_when_one_can_be_guessed(cx: &mut TestAppContext) {
    let (shell, mut cx) = shown(cx, Start::Placed);
    let cx = &mut cx;
    // The kind used last.
    serve(all(Vec::new()), cx);
    run(&shell, Cmd::ToggleDevice, cx);
    let (id, command) = asked(cx).unwrap();
    assert_eq!(
        command,
        DeviceCommand::Open {
            base: None,
            platform: None
        }
    );
    assert!(is_shown(&shell, cx));
    let Phase::Coming(card) = phase(&shell, cx) else {
        panic!()
    };
    assert_eq!(card.tone, lease::Tone::Busy);
    // Refused, the pane says why and offers another try.
    let problem = DeviceProblem {
        message: "no iOS Simulator is installed".into(),
        hint: "Install one".into(),
        ..DeviceProblem::default()
    };
    let reason = Rejection::Device(problem);
    ack(cx, id, ActResult::Rejected { reason });
    let Phase::Held(card) = phase(&shell, cx) else {
        panic!()
    };
    assert_eq!(card.message, "No iOS Simulator is installed");
    let again = cx.debug_bounds("device-open").unwrap().center();
    cx.simulate_click(again, Modifiers::none());
    assert_ne!(asked(cx).unwrap().0, id);

    // One that runs is only shown.
    run(&shell, Cmd::ToggleDevice, cx);
    let before = asked(cx);
    serve(all(vec![unavailable()]), cx);
    run(&shell, Cmd::ToggleDevice, cx);
    assert!(is_shown(&shell, cx));
    assert_eq!(asked(cx), before);
}

#[gpui::test]
fn a_device_can_be_called_off_from_the_click_on(cx: &mut TestAppContext) {
    let (shell, mut cx) = shown(cx, Start::Placed);
    let cx = &mut cx;
    serve(all(Vec::new()), cx);
    let opens = |cx: &mut VisualTestContext| {
        run(&shell, Cmd::ToggleDevice, cx);
        let (id, command) = asked(cx).unwrap();
        assert_eq!(
            command,
            DeviceCommand::Open {
                base: None,
                platform: None
            }
        );
        id
    };
    let message = |cx: &mut VisualTestContext| match phase(&shell, cx) {
        Phase::Coming(card) | Phase::Held(card) => card.message.to_string(),
        other => panic!("{other:?}"),
    };
    let id = opens(cx);
    let cancel = cx.debug_bounds("device-cancel").unwrap().center();
    cx.simulate_click(cancel, Modifiers::none());
    cx.run_until_parked_with_frame();
    // chasmd is asked once it has something to close, and never again shows
    // it as starting.
    assert_eq!(asked(cx).unwrap().0, id);
    assert_eq!(message(cx), "Closing iPhone 18");
    ack(cx, id, done("d1"));
    let (closed, command) = asked(cx).unwrap();
    assert_eq!(command, DeviceCommand::Close { delete: false });
    ack(cx, closed, done("d1"));
    for phase in [queued(), DevicePhase::Stopping {}] {
        assert_eq!(message(cx), "Closing iPhone 18");
        serve(all(vec![row(phase)]), cx);
    }
    assert_eq!(message(cx), "Closing iPhone 18");
    serve(all(vec![row(DevicePhase::Off {})]), cx);
    assert_eq!(message(cx), "iPhone 18 is closed");

    // One chasmd has is off for the user at once too, and starts anew.
    serve(all(vec![row(queued())]), cx);
    let cancel = cx.debug_bounds("device-cancel").unwrap().center();
    cx.simulate_click(cancel, Modifiers::none());
    cx.run_until_parked_with_frame();
    assert_eq!(message(cx), "Closing iPhone 18");
    serve(all(vec![row(queued())]), cx);
    assert_eq!(message(cx), "Closing iPhone 18");
    serve(all(vec![row(DevicePhase::Off {})]), cx);
    assert_eq!(message(cx), "iPhone 18 is closed");
    serve(all(vec![row(queued())]), cx);
    assert_ne!(message(cx), "Closing iPhone 18");
    serve(all(Vec::new()), cx);

    // Agreed to, it is on its way until it is seen there.
    run(&shell, Cmd::ToggleDevice, cx);
    let id = opens(cx);
    ack(cx, id, done("d1"));
    assert_eq!(message(cx), "Starting iPhone 18");
    serve(all(vec![row(queued())]), cx);
    serve(all(vec![row(DevicePhase::Off {})]), cx);
    assert_eq!(message(cx), "iPhone 18 is closed");
}

fn failed() -> DeviceRow {
    DeviceRow {
        problem: Some(DeviceProblem {
            message: "the simulator didn't boot in time".into(),
            hint: "Try again".into(),
            start_over: true,
            ..DeviceProblem::default()
        }),
        ..row(DevicePhase::Off {})
    }
}

#[test]
fn starting_over_says_what_is_lost() {
    let made = DeviceRow {
        udid: Some("U".into()),
        ..failed()
    };
    let loses = card(&all(vec![made]));
    assert!(loses.hint.unwrap().contains("deleted then, with its apps"));
    assert_eq!(
        loses.offers,
        [Offer::Open, Offer::StartOver { loses: true }]
    );
    let unmade = DeviceRow {
        udid: None,
        ..failed()
    };
    let new = card(&all(vec![unmade]));
    assert_eq!(new.hint.unwrap(), "Try again.");
    assert_eq!(new.offers, [Offer::StartOver { loses: false }]);
}

#[gpui::test]
fn starting_over_deletes_the_device_only_once_another_can_be_made(cx: &mut TestAppContext) {
    let (shell, mut cx) = shown(cx, Start::Placed);
    let cx = &mut cx;
    let made = DeviceRow {
        udid: Some("U".into()),
        base: Some("b1".into()),
        ..failed()
    };
    let mut told = all(vec![made]);
    told.bases[0].id = "b1".into();
    serve(told.clone(), cx);
    shell.update_in(cx, |s, _, cx| s.show_device(&repo(), cx));
    cx.run_until_parked_with_frame();
    let press = |cx: &mut VisualTestContext| {
        let over = cx.debug_bounds("device-start-over").unwrap().center();
        cx.simulate_click(over, Modifiers::none());
        asked(cx).unwrap()
    };
    // Its base is there.
    let (id, command) = press(cx);
    assert_eq!(command, DeviceCommand::Close { delete: true });
    ack(cx, id, done("d1"));
    let base = Some("b1".into());
    let (id, command) = asked(cx).unwrap();
    assert_eq!(
        command,
        DeviceCommand::Open {
            base,
            platform: Some(chasm_protocol::DevicePlatform::Ios),
        }
    );
    ack(cx, id, done("d2"));

    // Without it, one is made first. If none can be, the device stays.
    told.bases.clear();
    serve(told, cx);
    let (id, command) = press(cx);
    assert!(matches!(command, DeviceCommand::AddBase { .. }));
    let reason = Rejection::Device(DeviceProblem {
        message: "no space".into(),
        hint: String::new(),
        ..DeviceProblem::default()
    });
    ack(cx, id, ActResult::Rejected { reason });
    assert_eq!(asked(cx).unwrap().0, id);
    let (id, _) = press(cx);
    ack(cx, id, done("b9"));
    let (id, command) = asked(cx).unwrap();
    assert_eq!(command, DeviceCommand::Close { delete: true });
    ack(cx, id, done("d1"));
    let base = Some("b9".into());
    assert_eq!(
        asked(cx).unwrap().1,
        DeviceCommand::Open {
            base,
            platform: Some(chasm_protocol::DevicePlatform::Ios),
        }
    );
}

#[gpui::test]
fn another_kind_takes_the_place_of_the_device_once_the_user_agrees(cx: &mut TestAppContext) {
    let (shell, mut cx) = shown(cx, Start::Placed);
    let cx = &mut cx;
    cx.update(|_, cx| {
        crate::shell::init(cx);
        crate::shell::init_replace_device(cx);
    });
    let mut told = all(vec![row(DevicePhase::Off {})]);
    let ready = DeviceBaseRow {
        id: "b2".into(),
        model: "iPhone 17".into(),
        system: "iOS 26.5".into(),
        ..base()
    };
    told.bases.push(ready);
    serve(told.clone(), cx);
    let enter = |cx: &mut VisualTestContext| {
        cx.simulate_keystrokes("enter");
        let keystroke = gpui::Keystroke::parse("enter").unwrap();
        cx.simulate_event(gpui::KeyUpEvent { keystroke });
        cx.run_until_parked_with_frame();
    };
    let choose = |what: &str, cx: &mut VisualTestContext| {
        run(&shell, Cmd::ChooseDevice, cx);
        cx.simulate_input(what);
        enter(cx);
    };
    let asks = |cx: &mut VisualTestContext| cx.debug_bounds("replace-device-confirm").is_some();
    // Nothing goes before the user agrees.
    choose("iphone 17", cx);
    assert!(asks(cx) && asked(cx).is_none());
    cx.simulate_keystrokes("escape");
    cx.run_until_parked_with_frame();
    assert!(!asks(cx) && asked(cx).is_none());

    choose("iphone 17", cx);
    let confirm = cx.debug_bounds("replace-device-confirm").unwrap().center();
    cx.simulate_click(confirm, Modifiers::none());
    cx.run_until_parked_with_frame();
    assert!(!asks(cx) && is_shown(&shell, cx));
    let (id, command) = asked(cx).unwrap();
    assert_eq!(command, DeviceCommand::Close { delete: true });
    ack(cx, id, done("d1"));
    let base = Some("b2".into());
    let (id, command) = asked(cx).unwrap();
    assert_eq!(
        command,
        DeviceCommand::Open {
            base,
            platform: Some(chasm_protocol::DevicePlatform::Ios),
        }
    );
    ack(cx, id, done("d2"));

    // A kind that is new is taken on before the device goes.
    choose("ipad", cx);
    enter(cx);
    let (id, command) = asked(cx).unwrap();
    assert!(matches!(command, DeviceCommand::AddBase { .. }));
    ack(cx, id, done("b9"));
    let (id, command) = asked(cx).unwrap();
    assert_eq!(command, DeviceCommand::Close { delete: true });
    ack(cx, id, done("d1"));

    // A device the user wasn't told of stays.
    choose("iphone 17", cx);
    told.devices[0].id = "d7".into();
    serve(told, cx);
    enter(cx);
    let base = Some("b2".into());
    assert_eq!(
        asked(cx).unwrap().1,
        DeviceCommand::Open {
            base,
            platform: Some(chasm_protocol::DevicePlatform::Ios),
        }
    );
}

#[gpui::test]
fn an_agent_uses_a_device_only_while_its_turn_runs(cx: &mut TestAppContext) {
    let (shell, mut cx) = shown(cx, Start::Placed);
    let cx = &mut cx;
    let mut told = all(vec![row(DevicePhase::Ready {})]);
    told.devices[0].run = Some(DeviceRun {
        control: Some(DeviceControl::Agent {
            session: id::<chasm_model::SessionId>(0).to_string(),
        }),
        ..unavailable().run.unwrap()
    });
    serve(told, cx);
    let hub = cx.update(|_, cx| SyncHub::global(cx));
    let turns = [
        (SessionStatus::Idle {}, false),
        (SessionStatus::Working {}, true),
        // It waits for the user's answer.
        (SessionStatus::Blocked {}, true),
        (SessionStatus::Idle {}, false),
    ];
    for (seq, (status, in_use)) in turns.into_iter().enumerate() {
        hub.update(cx, |hub, cx| {
            let index = hub.handle(&Topic::Index {}).unwrap();
            let rows = vec![agent(0, status.clone())];
            hub.apply_events(index_events(index, false, seq as u64 + 1, rows), cx);
        });
        cx.run_until_parked_with_frame();
        shell.update(cx, |s, cx| {
            let (kinds, _) = s.device_kinds(cx);
            let other = kinds.iter().find(|kind| kind.replaces.is_some()).unwrap();
            s.open_kind(other, cx);
            let Some(PendingSheet::ReplaceDevice { old, .. }) = s.pending_sheet.take() else {
                panic!("nothing is asked")
            };
            assert_eq!(old.in_use, in_use, "{status:?}");
        });
    }
}

#[gpui::test]
fn hiding_the_pane_leaves_the_device_and_offers_to_close_it(cx: &mut TestAppContext) {
    let (shell, mut cx) = shown(cx, Start::Placed);
    let cx = &mut cx;
    // One there was before the app started shows by its marks alone.
    serve(all(vec![unavailable()]), cx);
    assert!(!is_shown(&shell, cx));
    shell.read_with(cx, |s, cx| {
        assert_eq!(s.device_marks(cx)[&repo()].0, lease::Mark::Runs)
    });

    run(&shell, Cmd::ToggleDevice, cx);
    assert!(is_shown(&shell, cx));
    // Its way out is whole however narrow the pane is.
    let whole = cx.update(|window, _| window.viewport_size());
    cx.simulate_resize(gpui::size(gpui::px(820.), gpui::px(600.)));
    cx.run_until_parked_with_frame();
    let (hide, strip) = ["device-hide", "device-strip"]
        .map(|id| cx.debug_bounds(id).unwrap())
        .into();
    assert!(hide.right() < strip.right(), "{hide:?} in {strip:?}");
    cx.simulate_resize(whole);
    cx.run_until_parked_with_frame();
    let hide = cx.debug_bounds("device-hide").unwrap().center();
    cx.simulate_click(hide, Modifiers::none());
    cx.run_until_parked_with_frame();
    assert!(!is_shown(&shell, cx) && asked(cx).is_none());
    shell.update(cx, |s, cx| {
        let toast = s.toasts.toasts.iter().last().unwrap();
        assert!(toast.text.contains("iPhone 18 is still running"));
        assert!(toast.text.contains("closes after 10 minutes"));
        let id = toast.id;
        s.take_toast_action(id, cx);
    });
    cx.run_until_parked_with_frame();
    let close = DeviceCommand::Close { delete: false };
    assert_eq!(asked(cx).unwrap().1, close);

    // Closed by whoever, there is nothing left to close or mark.
    serve(all(vec![row(DevicePhase::Off {})]), cx);
    shell.read_with(cx, |s, cx| {
        assert!(s.device_marks(cx).is_empty());
        assert!(s.device_close_blocked(cx).is_some());
    });
}

#[gpui::test]
fn an_open_pane_is_kept_and_comes_back_without_starting_a_device(cx: &mut TestAppContext) {
    let (shell, mut cx) = shown(cx, Start::Placed);
    let cx = &mut cx;
    serve(all(vec![unavailable()]), cx);
    run(&shell, Cmd::ToggleDevice, cx);
    // One save at a time: the one before may be on its way.
    let kept = |cx: &mut VisualTestContext| {
        last_acted(cx, |a| matches!(a, Action::SetUiState { .. })).unwrap()
    };
    let (first, _) = kept(cx);
    let saved = ActResult::Done {
        created: None,
        draft_rev: None,
    };
    ack(cx, first, saved);
    let (_, Action::SetUiState { ui_state, .. }) = kept(cx) else {
        panic!()
    };
    // As another window reads it, with the device closed meanwhile.
    shell.update(cx, |s, cx| {
        s.devices.panes.clear();
        s.devices.opened = super::Opened::parse(Some(&ui_state));
        cx.notify();
    });
    serve(all(vec![row(DevicePhase::Off {})]), cx);
    assert!(is_shown(&shell, cx) && asked(cx).is_none());
    // The worktree goes, and its pane with it.
    shell.update(cx, |s, _| {
        s.all = Default::default();
        s.forget_gone_devices();
        assert!(s.devices.panes.is_empty() && !s.devices.opened.contains(&repo()));
    });
}

#[gpui::test]
fn what_a_device_gives_goes_to_the_chat_it_is_for(cx: &mut TestAppContext) {
    use chasm_core::channel::{Channel, ChannelPaths};

    let home = tempfile::tempdir().unwrap();
    let (shell, mut cx) = shown(cx, Start::Placed);
    let cx = &mut cx;
    cx.update(|_, cx| {
        let channel = Channel::parse("dev-device-chat").unwrap();
        crate::chat::attachments::init(ChannelPaths::new(channel, home.path(), 501), cx);
    });
    serve(all(vec![unavailable()]), cx);
    run(&shell, Cmd::ToggleDevice, cx);
    let pane = shell.read_with(cx, |s, cx| {
        let pane = s.devices.panes[&repo()].clone();
        assert_eq!(pane.read(cx).chat_id(), s.chat_beside_device());
        pane
    });
    navigate(&shell, cx, 0);
    let first = shell.read_with(cx, |s, _| s.chat_beside_device().unwrap());
    // The user goes on to another chat before the picture is there.
    navigate(&shell, cx, 1);
    let second = shell.read_with(cx, |s, _| s.chat_beside_device().unwrap());
    assert_ne!(first, second);
    pane.update(cx, |_, cx| {
        let picture = (Vec::new(), "shot.png".to_owned());
        cx.emit(super::DeviceEvent::Attach(
            Some(first),
            picture.0,
            picture.1,
        ));
        cx.emit(super::DeviceEvent::Send(
            Some(first),
            Box::new(super::MomentNote {
                still: None,
                text: "a moment".into(),
            }),
        ));
        let actions = crate::actions::Actions::global(cx);
        cx.defer(move |cx| {
            let actions = actions.read(cx);
            assert!(actions.importing(first) && !actions.importing(second));
        });
    });
    cx.run_until_parked_with_frame();
    shell.read_with(cx, |s, _| {
        let toast = s.toasts.toasts.iter().last().unwrap();
        assert!(toast.text.starts_with("Added to your message in "));
    });
}

#[gpui::test]
fn a_pane_stays_open_while_a_new_chasmd_reads_the_worktrees(cx: &mut TestAppContext) {
    use super::super::sidebar_view::tests::index_events;
    use crate::fixtures::{project, worktree};

    let (shell, mut cx) = shown(cx, Start::Placed);
    let cx = &mut cx;
    serve(all(vec![unavailable()]), cx);
    run(&shell, Cmd::ToggleDevice, cx);
    let pane = shell.read_with(cx, |s, _| s.devices.panes[&repo()].clone());
    let index = |rows, seq, cx: &mut VisualTestContext| {
        let hub = cx.update(|_, cx| SyncHub::global(cx));
        hub.update(cx, |hub, cx| {
            let index = hub.handle(&Topic::Index {}).unwrap();
            hub.apply_events(index_events(index, true, seq, rows), cx);
        });
        cx.run_until_parked_with_frame();
    };
    // Its projects come out of its database, their worktrees from git.
    let mut unread = project("p", "Repo", "/repo");
    if let chasm_protocol::Row::Project(p) = &mut unread {
        p.worktrees_unread = true;
    }
    index(vec![unread], 1, cx);
    let kept = |s: &Shell| s.devices.panes.get(&repo()) == Some(&pane);
    shell.read_with(cx, |s, _| {
        assert!(s.all.worktree(&repo()).is_some());
        assert!(kept(s));
    });
    let main = worktree("p", "/repo", Some("main"), true);
    index(vec![project("p", "Repo", "/repo"), main], 2, cx);
    assert!(is_shown(&shell, cx));
    shell.read_with(cx, |s, _| assert!(kept(s)));
    // Another is read, and this one isn't there.
    let other = worktree("p", "/other", Some("main"), true);
    index(vec![project("p", "Repo", "/repo"), other], 3, cx);
    shell.read_with(cx, |s, _| assert!(s.devices.panes.is_empty()));
}

/// A shell showing agent 0's chat in a tab of the worktree.
fn chatting(cx: &mut TestAppContext) -> (Entity<Shell>, VisualTestContext) {
    let (shell, mut window_cx) = super::super::sidebar_view::tests::mount(cx);
    let cx = &mut window_cx;
    chat_in(None, cx);
    (shell, window_cx)
}

/// Has chasmd tell the window of agent 0's chat in a tab of the worktree,
/// and of what an earlier window kept.
fn chat_in(kept: Option<String>, cx: &mut VisualTestContext) {
    use super::super::tests::{serve_chats, workspace_events};
    use super::super::worktree_tests::agent;
    use crate::fixtures::{project, worktree};
    use chasm_protocol::layout::{
        Binding, LayoutRev, Node, Window, WorkspaceSelection, WorktreeLayout,
    };
    use chasm_protocol::{Row, SessionStatus};

    let mut layout = WorktreeLayout::new(repo(), LayoutRev(1));
    layout.windows.push(Window {
        id: id(50),
        name: None,
        root: Node::leaf(id(1), Binding::Agent { session: id(0) }),
        selected: id(1),
        zoomed: false,
    });
    layout.active = Some(id(50));
    let selected = WorkspaceSelection {
        rev: LayoutRev(1),
        worktree: Some(repo()),
    };
    let layout = vec![
        Row::WorktreeLayout(layout),
        Row::WorkspaceSelection(selected),
    ];
    let rows = vec![
        project("p", "Repo", "/repo"),
        worktree("p", "/repo", Some("main"), true),
        agent(0, SessionStatus::Idle {}),
        agent(1, SessionStatus::Idle {}),
    ];
    let hub = cx.update(|_, cx| SyncHub::global(cx));
    let mut workspace = workspace_events(cx, 0, layout);
    for event in &mut workspace {
        if let Event::Topic { msg, .. } = event
            && let ServerMsg::Snapshot { body, .. } = msg
            && let TopicSnapshot::Workspace { ui_state, .. } = body
        {
            ui_state.clone_from(&kept);
        }
    }
    hub.update(cx, |hub, cx| {
        let index = hub.handle(&Topic::Index {}).unwrap();
        hub.apply_events(index_events(index, true, 0, rows), cx);
        hub.apply_events(workspace, cx);
    });
    cx.run_until_parked_with_frame();
    serve_chats(cx);
}

/// One that an agent had started once the app ran.
fn by_agent(phase: DevicePhase, since_ms: i64) -> DeviceRow {
    let session = "01JEB6Q9X1Y2Z3A4B5C6D7E8G0".parse().ok();
    DeviceRow {
        lease: Some(DeviceLease {
            since_ms: LATER + since_ms,
            session,
            profile: None,
        }),
        ..row(phase)
    }
}

const LATER: i64 = 1 << 50;

fn queued() -> DevicePhase {
    let wait = DeviceWait::Slot {};
    DevicePhase::Queued { position: 1, wait }
}

/// Whether the worktree is marked, as the button's dot shows.
fn dot(shell: &Entity<Shell>, cx: &mut VisualTestContext) -> bool {
    shell.read_with(cx, |s, cx| s.device_marks(cx).contains_key(&repo()))
}

#[gpui::test]
fn an_agent_s_device_shows_as_it_starts_and_leaves_the_keyboard(cx: &mut TestAppContext) {
    let (shell, mut cx) = chatting(cx);
    let cx = &mut cx;
    serve(all(Vec::new()), cx);
    let chat = shell.read_with(cx, |s, _| s.selected_chat().cloned().unwrap());
    let composer = chat.read_with(cx, |c, cx| c.composer_focus(cx).unwrap());
    cx.update(|window, cx| window.focus(&composer, cx));
    cx.run_until_parked_with_frame();
    cx.simulate_input("half a ");
    serve(all(vec![by_agent(queued(), 0)]), cx);
    assert!(is_shown(&shell, cx));
    assert!(matches!(phase(&shell, cx), Phase::Coming(_)));
    assert!(cx.update(|window, _| composer.is_focused(window)));
    cx.simulate_input("message");
    assert!(cx.update(|window, _| composer.is_focused(window)));
    let text = chat.read_with(cx, |c, cx| c.composer_editor().read(cx).text().to_owned());
    assert_eq!(text, "half a message");
    assert!(asked(cx).is_none());
}

#[gpui::test]
fn a_pane_the_user_closed_stays_closed_while_the_worktree_has_the_device(cx: &mut TestAppContext) {
    let (shell, mut cx) = chatting(cx);
    let cx = &mut cx;
    // One the user took from a terminal opens once an agent uses it.
    let used = |since_ms, by: bool| {
        let mut row = DeviceRow {
            run: unavailable().run,
            ..by_agent(DevicePhase::Ready {}, since_ms)
        };
        row.lease.as_mut().unwrap().session = None;
        let session = "01JEB6Q9X1Y2Z3A4B5C6D7E8G0".to_owned();
        row.run.as_mut().unwrap().control =
            by.then_some(chasm_protocol::DeviceControl::Agent { session });
        all(vec![row])
    };
    serve(used(0, false), cx);
    assert!(!is_shown(&shell, cx) && dot(&shell, cx));
    serve(used(0, true), cx);
    assert!(is_shown(&shell, cx));

    run(&shell, Cmd::ToggleDevice, cx);
    for by in [false, true] {
        serve(used(0, by), cx);
        assert!(!is_shown(&shell, cx) && dot(&shell, cx));
    }
    navigate(&shell, cx, 1);
    shell.update(cx, |s, cx| s.leave_loose(cx));
    cx.run_until_parked_with_frame();
    assert!(!is_shown(&shell, cx));
    // Given up and taken again, it is another time.
    serve(all(vec![row(DevicePhase::Off {})]), cx);
    serve(all(vec![by_agent(queued(), 9)]), cx);
    assert!(is_shown(&shell, cx));
}

#[gpui::test]
fn a_device_from_before_the_app_started_opens_no_pane(cx: &mut TestAppContext) {
    let (shell, mut cx) = chatting(cx);
    let cx = &mut cx;
    let mut before = by_agent(DevicePhase::Ready {}, 0);
    before.run = unavailable().run;
    before.lease.as_mut().unwrap().since_ms = 1;
    serve(all(vec![before]), cx);
    assert!(!is_shown(&shell, cx) && dot(&shell, cx));
}

#[gpui::test]
fn what_the_user_has_beside_the_chat_stays_there(cx: &mut TestAppContext) {
    let (shell, mut cx) = chatting(cx);
    let cx = &mut cx;
    serve(all(Vec::new()), cx);
    let chat = shell.read_with(cx, |s, _| s.chat_beside_device().unwrap());
    let toggle = |cx: &mut VisualTestContext| {
        shell.update_in(cx, |s, window, cx| s.open_browser(chat, window, cx));
        cx.run_until_parked_with_frame();
    };
    let opens = |since_ms, cx: &mut VisualTestContext| {
        serve(all(vec![by_agent(queued(), since_ms)]), cx);
        is_shown(&shell, cx)
    };
    // Windows has no web previews.
    if !cfg!(windows) {
        toggle(cx);
        assert!(!opens(1, cx));
        shell.read_with(cx, |s, cx| assert!(s.browser_open(chat, cx)));
        // Closing it asks for no other pane.
        toggle(cx);
        assert!(!is_shown(&shell, cx) && dot(&shell, cx));
        toggle(cx);
        run(&shell, Cmd::MaximiseBrowser, cx);
        assert!(!opens(2, cx));
        assert!(shell.read_with(cx, |s, _| s.beside_maximised()));
        run(&shell, Cmd::MaximiseBrowser, cx);
        toggle(cx);
    }

    shell.update_in(cx, |s, window, cx| s.toggle_changes(window, cx));
    cx.run_until_parked_with_frame();
    assert!(!opens(3, cx));
    assert!(shell.read_with(cx, |s, _| s.shown_changes().is_some()));
    shell.update(cx, |s, cx| s.close_changes(cx));
    cx.run_until_parked_with_frame();
    assert!(!is_shown(&shell, cx));

    let whole = cx.update(|window, _| window.viewport_size());
    cx.simulate_resize(gpui::size(gpui::px(780.), gpui::px(600.)));
    cx.run_until_parked_with_frame();
    assert!(!opens(4, cx) && dot(&shell, cx));
    cx.simulate_resize(whole);
    cx.run_until_parked_with_frame();
    assert!(!is_shown(&shell, cx));
    assert!(opens(5, cx));
}

#[gpui::test]
fn android_project_shows_button_and_opens_android_even_without_xcode(cx: &mut TestAppContext) {
    use chasm_protocol::{DevicePlatform, DevicePlatformStatus, DeviceProject};

    let (shell, mut cx) = chatting(cx);
    let cx = &mut cx;
    let mut snapshot = all(Vec::new());
    snapshot.bases = vec![DeviceBaseRow {
        platform: DevicePlatform::Android,
        id: "b-android".into(),
        model: "Pixel 8".into(),
        system: "Android 15".into(),
        apps: Vec::new(),
        state: DeviceBaseState::Ready { prepared_ms: 1 },
        clones: 0,
        problem: None,
    }];
    snapshot.installed = vec![DeviceSystem {
        platform: DevicePlatform::Android,
        system: "Android 15".into(),
        models: vec!["Pixel 8".into(), "Pixel 9".into()],
    }];
    snapshot.problem = Some(DeviceProblem {
        message: "Chasm needs Xcode".into(),
        hint: "Install Xcode".into(),
        ..DeviceProblem::default()
    });
    snapshot.platforms = vec![
        DevicePlatformStatus {
            platform: DevicePlatform::Ios,
            root: None,
            looked: true,
            problem: snapshot.problem.clone(),
            outage: None,
        },
        DevicePlatformStatus {
            platform: DevicePlatform::Android,
            root: Some("/avd".into()),
            looked: true,
            problem: None,
            outage: None,
        },
    ];
    snapshot.project_platforms = vec![DeviceProject {
        project: repo().project,
        platforms: vec![DevicePlatform::Android],
    }];
    serve(snapshot.clone(), cx);

    // Header button appears for an Android-only project even when `projects` is empty.
    let has_button = shell.update(cx, |s, cx| s.device_button(id(0), cx).is_some());
    assert!(has_button);

    // Missing Xcode does not block the closed card or picker when Android is available.
    let closed_card = card(&snapshot);
    assert_eq!(closed_card.tone, lease::Tone::Idle);
    assert_eq!(closed_card.message, "No device yet");

    let (kinds, _) = shell.read_with(cx, |s, cx| s.device_kinds(cx));
    assert!(
        kinds
            .iter()
            .any(|k| k.platform == DevicePlatform::Android && k.model == "Pixel 8")
    );

    // Opening on an Android-only project passes platform: Some(Android).
    run(&shell, Cmd::ToggleDevice, cx);
    let (_, command) = asked(cx).unwrap();
    assert_eq!(
        command,
        DeviceCommand::Open {
            base: None,
            platform: Some(DevicePlatform::Android),
        }
    );
}

#[gpui::test]
fn picker_lists_both_platforms_and_switching_platform_confirms_replace(cx: &mut TestAppContext) {
    use chasm_protocol::DevicePlatform;

    let (shell, mut cx) = shown(cx, Start::Placed);
    let cx = &mut cx;
    cx.update(|_, cx| {
        crate::shell::init(cx);
        crate::shell::init_replace_device(cx);
    });
    let mut snapshot = all(vec![row(DevicePhase::Off {})]);
    snapshot.installed.push(DeviceSystem {
        platform: DevicePlatform::Android,
        system: "Android 15".into(),
        models: vec!["Pixel 8".into()],
    });
    serve(snapshot, cx);

    let (kinds, _) = shell.read_with(cx, |s, cx| s.device_kinds(cx));
    assert!(kinds.iter().any(|k| k.platform == DevicePlatform::Ios));
    assert!(
        kinds
            .iter()
            .any(|k| k.platform == DevicePlatform::Android && k.model == "Pixel 8")
    );
    let android_matches = crate::palette::device_lines(&kinds, "android");
    assert_eq!(android_matches.len(), 1);
    assert_eq!(kinds[android_matches[0]].model, "Pixel 8");

    // Picking Android while an iOS device exists triggers the replace confirmation.
    let android_kind = kinds[android_matches[0]].clone();
    shell.update(cx, |s, cx| s.open_kind(&android_kind, cx));
    cx.run_until_parked_with_frame();
    let confirm = cx.debug_bounds("replace-device-confirm").unwrap().center();
    cx.simulate_click(confirm, Modifiers::none());
    cx.run_until_parked_with_frame();

    let (id, command) = asked(cx).unwrap();
    assert_eq!(
        command,
        DeviceCommand::AddBase {
            platform: Some(DevicePlatform::Android),
            model: Some("Pixel 8".into()),
            system: Some("Android 15".into()),
            apps: Vec::new(),
        }
    );
    ack(cx, id, done("b-android"));
    let (id, command) = asked(cx).unwrap();
    assert_eq!(command, DeviceCommand::Close { delete: true });
    ack(cx, id, done("d1"));
    assert_eq!(
        asked(cx).unwrap().1,
        DeviceCommand::Open {
            base: Some("b-android".into()),
            platform: Some(DevicePlatform::Android),
        }
    );
}

#[gpui::test]
fn uncloned_row_switches_platform_and_android_does_not_show_ios_base(cx: &mut TestAppContext) {
    use chasm_protocol::{DevicePlatform, DeviceProject};

    let (shell, mut cx) = shown(cx, Start::Placed);
    let cx = &mut cx;

    // Worktree has an un-cloned iOS row (udid: None) and an Android system installed.
    let uncloned_ios = DeviceRow {
        udid: None,
        ..row(DevicePhase::Off {})
    };
    let mut snapshot = all(vec![uncloned_ios]);
    snapshot.installed.push(DeviceSystem {
        platform: DevicePlatform::Android,
        system: "Android 15".into(),
        models: vec!["Pixel 8".into()],
    });
    serve(snapshot.clone(), cx);

    let (kinds, _) = shell.read_with(cx, |s, cx| s.device_kinds(cx));
    let android = kinds
        .iter()
        .find(|k| k.platform == DevicePlatform::Android && k.model == "Pixel 8")
        .unwrap();
    // Cross-platform switch sets `replaces` even when the existing row has udid == None.
    assert!(android.replaces.is_some());
    // Same-platform kind does not need replacement when udid == None.
    let ios_other = kinds
        .iter()
        .find(|k| k.platform == DevicePlatform::Ios && k.model == "iPhone 17")
        .unwrap();
    assert!(ios_other.replaces.is_none());

    // When only 1 iOS base exists, opening Android must not transiently show the iOS model.
    let mut android_project = all(Vec::new());
    android_project.project_platforms = vec![DeviceProject {
        project: repo().project,
        platforms: vec![DevicePlatform::Android],
    }];
    serve(android_project.clone(), cx);
    let told = lease::Told::of(&android_project, &repo(), &Asked::default());
    assert_eq!(told.likely, None);

    run(&shell, Cmd::ToggleDevice, cx);
    let (_, command) = asked(cx).unwrap();
    assert_eq!(
        command,
        DeviceCommand::Open {
            base: None,
            platform: Some(DevicePlatform::Android),
        }
    );
    let asked_state = shell.read_with(cx, |s, _| s.devices.asked[&repo()].clone());
    assert_eq!(asked_state.kind, None);
    let told_opening = lease::Told::of(&android_project, &repo(), &asked_state);
    assert_eq!(told_opening.kind, None);
    assert_eq!(told_opening.likely, None);
}
