use super::*;

/// A click on the composer's button counts when the fade between Stop and
/// Send ends while it is held, or was drawn last before it.
#[gpui::test]
fn a_click_across_the_end_of_the_button_s_fade_counts(cx: &mut TestAppContext) {
    for held in [true, false] {
        let (chat, mut cx) = asked(cx, running_live());
        let cx = &mut cx;
        cx.advance_clock(composer::SETTLING);
        let click = |label: &'static str, stops: bool, cx: &mut VisualTestContext| {
            let fades = |cx: &mut VisualTestContext| {
                cx.update(|_, cx| chat.read_with(cx, |c, cx| c.action_swap(stops, cx).is_some()))
            };
            assert!(fades(cx), "{label} doesn't fade in");
            let position = cx.debug_bounds(label).expect(label).center();
            if !held {
                cx.advance_clock(style::motion::SWAP);
            }
            cx.simulate_event(gpui::MouseDownEvent {
                position,
                click_count: 1,
                ..Default::default()
            });
            if held {
                cx.advance_clock(style::motion::SWAP);
                find::tests::frames(cx);
            }
            assert!(!fades(cx), "{label} still fades");
            cx.simulate_event(gpui::MouseUpEvent {
                position,
                click_count: 1,
                ..Default::default()
            });
            cx.run_until_parked_with_frame();
        };
        cx.simulate_input("go on");
        click("Steer", false, cx);
        assert_eq!(sent(cx), 1, "Steer, held: {held}");
        assert_eq!(follow_up(cx), "");
        click("stop-live", true, cx);
        assert!(interrupting(cx), "Stop, held: {held}");
    }
}

/// Try again resends a failed turn's prompt once: the prompt on its
/// way takes the button away until the turn it starts ends.
#[gpui::test]
fn try_again_resends_a_failed_turn_s_prompt_once(cx: &mut TestAppContext) {
    let failed = chasm_model::TurnOutcome::Error {
        message: "API Error: 529 overloaded".into(),
    };
    let turn = chasm_model::TurnId {
        run: chasm_model::RunSeq(1),
        n: 1,
    };
    let (l, rows) = errored(failed, Some(turn));
    let (chat, mut cx) = transcript(cx, l.clone(), rows);
    let cx = &mut cx;
    let again = cx
        .debug_bounds("retry")
        .expect("Try again on a failed turn");
    cx.simulate_click(again.center(), Default::default());
    cx.run_until_parked_with_frame();
    assert_eq!(sends(cx), ["fix the lexer"]);
    // Pressed again while the resend is on its way.
    let press = |cx: &mut VisualTestContext| {
        if let Some(again) = cx.debug_bounds("retry") {
            cx.simulate_click(again.center(), Default::default());
            cx.run_until_parked_with_frame();
        }
    };
    press(cx);
    assert_eq!(text(&chat, cx), "");

    // chasmd takes it and queues it; the agent is still idle.
    let id = cx.update(|_, cx| {
        Actions::global(cx)
            .read(cx)
            .prompts
            .all(session(1))
            .next()
            .unwrap()
            .id
    });
    let hub = cx.update(|_, cx| SyncHub::global(cx));
    hub.update(cx, |hub, cx| {
        let ack = chasm_client::Event::Ack {
            action_id: id,
            result: chasm_protocol::ActResult::Done {
                created: None,
                draft_rev: Some(chasm_protocol::DraftRev(2)),
            },
        };
        hub.apply_events(vec![ack], cx);
    });
    let mut queued = l.clone();
    queued.queued.push(chasm_protocol::QueuedPrompt {
        source: None,
        editable: true,
        action: id,
        text: "fix the lexer".into(),
        attachments: Vec::new(),
        mode: chasm_protocol::SendMode::Queue,
        queued_ms: 0,
    });
    serve_live(cx, vec![(1, queued)], 1);
    press(cx);
    // Written, before the agent starts its turn or echoes it.
    serve_live(cx, vec![(1, l)], 2);
    press(cx);
    assert_eq!(sends(cx), ["fix the lexer"]);
    assert_eq!(text(&chat, cx), "");
}

/// An error that didn't end a failed turn, such as a speed change the
/// agent refused, has no prompt to try again.
#[gpui::test]
fn try_again_is_only_for_a_failed_turn(cx: &mut TestAppContext) {
    let turn = chasm_model::TurnId {
        run: chasm_model::RunSeq(1),
        n: 1,
    };
    // Reported while idle, after the turn completed.
    let (l, rows) = errored(chasm_model::TurnOutcome::Completed {}, None);
    let (_, mut cx) = transcript(cx, l, rows);
    let cx = &mut cx;
    assert!(cx.debug_bounds("retry").is_none(), "offered while idle");
    // Reported during a turn that then completed.
    let (l, rows) = errored(chasm_model::TurnOutcome::Completed {}, Some(turn));
    serve_live(cx, vec![(1, l)], 1);
    serve_timeline(cx, 1, rows);
    find::tests::frames(cx);
    assert!(cx.debug_bounds("retry").is_none(), "offered mid-turn");
}

/// While no agent can run, the composer offers each its setup and keeps
/// what is typed; the first that can run then takes the session. Coming
/// back to the window looks again for agents, only while the chat waits
/// for a first one.
#[gpui::test]
fn a_first_agent_is_set_up_from_the_composer(cx: &mut TestAppContext) {
    use super::super::agent_setup::Step;
    use chasm_model::Harness;
    use chasm_protocol::{Action, Availability, HarnessRow};
    let (chat, mut cx) = asked(cx, live(1, "fix the lexer"));
    let cx = &mut cx;
    let installs = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let sign_ins = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    chat.update(cx, |_, cx| {
        let (installs, sign_ins) = (installs.clone(), sign_ins.clone());
        cx.subscribe_self(move |_, e: &super::super::InstallAgent, _| {
            installs.borrow_mut().push((e.harness, e.command.clone()));
        })
        .detach();
        cx.subscribe_self(move |_, e: &super::super::SignIn, _| {
            sign_ins.borrow_mut().push(e.harness);
        })
        .detach();
    });
    let set = |codex: Availability, folder: bool, cx: &mut VisualTestContext| {
        chat.update(cx, |chat, cx| {
            let mut facts = facts(Harness::Claude, "/repo".into());
            facts.blank = true;
            facts.worktree = folder.then(|| {
                let at = chasm_protocol::WorktreeRef {
                    project: chasm_protocol::ProjectId("p".into()),
                    path: "/repo".into(),
                };
                (at, None)
            });
            facts.harnesses = (Harness::ALL.into_iter())
                .map(|harness| HarnessRow {
                    harness,
                    availability: match harness {
                        Harness::Codex => codex.clone(),
                        _ => Availability::Missing {
                            path: "/usr/bin".into(),
                        },
                    },
                    sign_in: String::new(),
                })
                .collect();
            chat.facts = Some(facts);
            chat.follow_setup(cx);
            cx.notify();
        });
        cx.run_until_parked_with_frame();
    };
    let take = |harness, step: Step, cx: &mut VisualTestContext| {
        chat.update(cx, |chat, cx| chat.take_setup_step(harness, &step, cx));
        cx.run_until_parked_with_frame();
    };
    let rechecks = |cx: &mut VisualTestContext| {
        cx.update(|_, cx| {
            (SyncHub::global(cx).read(cx).acted().iter())
                .filter(|(_, a)| matches!(a, Action::RecheckHarnesses {}))
                .count()
        })
    };
    let come_back = |cx: &mut VisualTestContext| {
        cx.deactivate_window();
        cx.update(|window, _| window.activate_window());
        cx.run_until_parked_with_frame();
    };
    set(Availability::SignedOut {}, true, cx);
    assert!(chat.read_with(cx, |chat, cx| chat.needs_agent(cx)));
    let before = rechecks(cx);
    come_back(cx);
    assert_eq!(rechecks(cx), before + 1);
    assert!(!chat.read_with(cx, |chat, _| chat.rechecking), "quietly");
    take(Harness::Pi, Step::Install, cx);
    take(Harness::Codex, Step::SignIn, cx);
    assert_eq!(
        *installs.borrow(),
        [(
            Harness::Pi,
            crate::harness::install_command(Harness::Pi).to_owned()
        )]
    );
    assert_eq!(*sign_ins.borrow(), [Harness::Codex]);
    cx.simulate_keystrokes("enter");
    assert_eq!(sends(cx), Vec::<String>::new());

    // With no folder to open a terminal in, the command is copied.
    set(Availability::SignedOut {}, false, cx);
    take(Harness::Pi, Step::Install, cx);
    assert_eq!(installs.borrow().len(), 1);
    assert_eq!(
        cx.read(|cx| cx.read_clipboard(gpui::ClipboardKind::Standard))
            .and_then(|c| c.text())
            .as_deref(),
        Some(crate::harness::install_command(Harness::Pi))
    );

    set(Availability::Ready {}, true, cx);
    assert!(!chat.read_with(cx, |chat, cx| chat.needs_agent(cx)));
    let before = rechecks(cx);
    come_back(cx);
    assert_eq!(rechecks(cx), before);
    let set_to: Vec<_> = cx.update(|_, cx| {
        (SyncHub::global(cx).read(cx).acted().iter())
            .filter_map(|(_, a)| match a {
                Action::SetHarness { harness, .. } => Some(*harness),
                _ => None,
            })
            .collect()
    });
    assert_eq!(set_to, [Harness::Codex]);
    assert_eq!(
        chat.read_with(cx, |chat, cx| chat.draft_text(cx)),
        "fix the lexer"
    );
}

/// `/login` signs in to the session's agent in a terminal instead of going
/// to the agent, whose own `/login` needs its terminal interface; it does
/// so while the agent can't run, which is when it is needed.
#[gpui::test]
fn login_signs_in_to_the_agent_instead_of_sending(cx: &mut TestAppContext) {
    use chasm_model::Harness;
    use chasm_protocol::{Availability, HarnessRow};
    let (chat, mut cx) = asked(cx, live(1, "/login"));
    let cx = &mut cx;
    let asked = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    chat.update(cx, |chat, cx| {
        let mut facts = facts(Harness::Claude, "/repo/sub".into());
        facts.blank = true;
        facts.worktree = Some((
            chasm_protocol::WorktreeRef {
                project: chasm_protocol::ProjectId("p".into()),
                path: "/repo".into(),
            },
            None,
        ));
        facts.harnesses = vec![HarnessRow {
            harness: Harness::Claude,
            availability: Availability::SignedOut {},
            sign_in: "/opt/claude auth login".into(),
        }];
        chat.facts = Some(facts);
        let asked = asked.clone();
        cx.subscribe_self(move |_, e: &super::super::SignIn, _| {
            asked
                .borrow_mut()
                .push((e.harness, e.command.clone(), e.cwd.clone()));
        })
        .detach();
        cx.notify();
    });
    cx.run_until_parked_with_frame();
    assert!(chat.read_with(cx, |chat, cx| chat.harness_cant_start(cx)));
    cx.simulate_keystrokes("enter");
    cx.run_until_parked_with_frame();
    assert_eq!(sends(cx), Vec::<String>::new());
    assert_eq!(
        *asked.borrow(),
        [(
            Harness::Claude,
            "/opt/claude auth login".to_owned(),
            "/repo/sub".to_owned()
        )]
    );
    assert_eq!(chat.read_with(cx, |chat, cx| chat.draft_text(cx)), "");
}

#[gpui::test]
fn enter_while_the_chat_loads_sends_once_it_has(cx: &mut TestAppContext) {
    for edited in [false, true] {
        let mut cx = cx.new_app();
        let (chats, mut cx) = mount_split(&mut cx);
        let cx = &mut cx;
        let lives = (1..=3).map(|n| (n, live(1, ""))).collect();
        serve_live(cx, lives, 0);
        let chat = chats[0].clone();
        cx.update(|window, cx| {
            let focus = chat.read(cx).editor.read(cx).focus_handle(cx);
            window.focus(&focus, cx);
        });
        // The transcripts are still on their way.
        cx.simulate_input("fix it");
        cx.simulate_keystrokes("enter");
        assert_eq!((sent(cx), text(&chat, cx).as_str()), (0, "fix it"));
        if edited {
            cx.simulate_input(" later");
        }
        for n in 1..=3 {
            serve_timeline(cx, n, Vec::new());
        }
        // One changed since isn't what the user sent.
        let expected = if edited { (0, "fix it later") } else { (1, "") };
        assert_eq!((sent(cx), text(&chat, cx).as_str()), expected);
    }
}

#[gpui::test]
fn typing_in_composer_does_not_redraw_transcript(cx: &mut TestAppContext) {
    let rows = vec![
        reply(
            1,
            "Here is a reply with **markdown** prose.",
            ItemStatus::Complete,
        ),
        reply(
            2,
            "Another paragraph in the transcript.",
            ItemStatus::Complete,
        ),
    ];
    let (chat, mut cx) = transcript(cx, live(1, ""), rows);
    let cx = &mut cx;
    cx.update(|window, cx| {
        let focus = chat.read(cx).editor.read(cx).focus_handle(cx);
        window.focus(&focus, cx);
    });
    cx.run_until_parked_with_frame();
    // First character transitions empty -> non-empty (Send button enable).
    cx.simulate_input("t");
    cx.run_until_parked_with_frame();
    let before = chat.read_with(cx, |c, _| c.transcript_renders);
    for ch in "yping twenty chars!".chars() {
        let mut s = [0u8; 4];
        cx.simulate_input(ch.encode_utf8(&mut s));
        cx.run_until_parked_with_frame();
    }
    let after = chat.read_with(cx, |c, _| c.transcript_renders);
    assert_eq!(text(&chat, cx), "typing twenty chars!");
    assert_eq!(
        after - before,
        0,
        "typing in the composer should not redraw the cached transcript"
    );
}

#[gpui::test]
fn typing_in_composer_keeps_transcript_spinners_alive(cx: &mut TestAppContext) {
    let rows = vec![reply(
        1,
        "Working through the implementation.",
        ItemStatus::Complete,
    )];
    let (chat, mut cx) = transcript(cx, running_live(), rows);
    let cx = &mut cx;
    cx.update(|window, cx| {
        let focus = chat.read(cx).editor.read(cx).focus_handle(cx);
        window.focus(&focus, cx);
    });
    cx.run_until_parked_with_frame();
    let spinners_before = cx.update(|_, cx| crate::icons::visible_spinners(cx));
    assert!(
        spinners_before > 0,
        "running turn should have an active spinner"
    );
    cx.simulate_input("a");
    cx.run_until_parked_with_frame();
    let before = chat.read_with(cx, |c, _| c.transcript_renders);
    for ch in "bcdefghij".chars() {
        let mut s = [0u8; 4];
        cx.simulate_input(ch.encode_utf8(&mut s));
        cx.run_until_parked_with_frame();
    }
    let after = chat.read_with(cx, |c, _| c.transcript_renders);
    let spinners_after = cx.update(|_, cx| crate::icons::visible_spinners(cx));
    assert_eq!(after - before, 0);
    assert_eq!(
        spinners_after, spinners_before,
        "transcript spinners must remain alive while typing in composer"
    );
}

#[gpui::test]
fn large_markdown_table_virtualizes_rows_in_transcript(cx: &mut TestAppContext) {
    let mut md = String::from(
        "| Col A | Col B | Col C | Col D | Col E |\n| --- | --- | --- | --- | --- |\n",
    );
    for i in 1..=60 {
        md.push_str(&format!(
            "| row {i} | metric {i} | value {i} | delta {i} | notes for row {i} |\n"
        ));
    }
    let (chat, mut cx) = transcript(cx, live(1, ""), vec![reply(1, &md, ItemStatus::Complete)]);
    let cx = &mut cx;
    cx.run_until_parked_with_frame();
    let total_rows = chat.read_with(cx, |c, _| c.rows.len());
    // 61 table row parts (header + 60 body rows) in the list.
    assert!(
        total_rows >= 61,
        "expected >= 61 virtualized transcript rows, got {total_rows}"
    );
    // Only a subset of rows should be painted in the viewport (not all 61 rows).
    let in_view = chat.read_with(cx, |c, _| c.rows_in_view());
    let (first, last) = in_view.expect("table rows should be painted in view");
    let painted_rows = last - first + 1;
    assert!(
        painted_rows > 0 && painted_rows < 45,
        "expected virtualized table to paint only visible rows, painted {painted_rows} of {total_rows}"
    );
}
