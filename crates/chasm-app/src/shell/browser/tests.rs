use super::*;
use chasm_client::ConnState;
use chasm_client::Event;
use chasm_core::channel::Channel;
use gpui::{Modifiers, TestAppContext, point, size};

#[gpui::test]
fn comment_keeps_the_draft_and_retries_only_after_refusal(cx: &mut TestAppContext) {
    let home = tempfile::tempdir().unwrap();
    let owner: SessionId = format!("{:026}", 1).parse().unwrap();
    let hub = cx.update(|cx| {
        chasm_editor::init(cx);
        bind_keys(cx);
        let hub = SyncHub::init_offline(cx);
        Actions::init(cx);
        attachments::init(
            ChannelPaths::new(Channel::parse("dev-notes").unwrap(), home.path(), 501),
            cx,
        );
        hub.update(cx, |h, cx| {
            h.apply_events(vec![Event::DaemonReady, Event::State(ConnState::Ready)], cx)
        });
        Actions::global(cx).update(cx, |a, cx| a.edited(owner, "unfinished", cx));
        hub
    });
    let (pane, mut cx) = cx.add_window_view(|w, cx| Browser::new(owner, w, cx));
    let cx = &mut cx;
    for cancel in [true, false] {
        let frame = Frame::new(600, 400, vec![255; 600*400*4],
            br#"{"width":600,"height":400,"elements":[{"bounds":[20,20,50,48],"selector":"button"}]}"#
        ).unwrap();
        let image = frame.image.clone();
        pane.update(cx, |b, cx| {
            b.mode = Mode::Frozen {
                frame,
                size: size(px(600.), px(400.)),
                drag: None,
                crop: None,
            };
            cx.notify();
        });
        cx.run_until_parked_with_frame();
        let origin = pane.read_with(cx, |b, _| b.bounds.get().origin);
        cx.simulate_mouse_down(
            origin + point(px(10.), px(10.)),
            MouseButton::Left,
            Modifiers::none(),
        );
        cx.simulate_mouse_up(
            origin + point(px(160.), px(80.)),
            MouseButton::Left,
            Modifiers::none(),
        );
        cx.simulate_keystrokes("f i x shift-enter g a p");
        pane.read_with(cx, |b, cx| assert_eq!(b.editor.read(cx).text(), "fix\ngap"));
        if cancel {
            assert!(cx.update(|w, _| w.has_image_atlas_entry(&image)));
            cx.simulate_keystrokes("escape");
            assert!(!cx.update(|w, _| w.has_image_atlas_entry(&image)));
            pane.read_with(cx, |b, cx| {
                assert!(matches!(b.mode, Mode::Live));
                assert_eq!(Actions::global(cx).read(cx).prompts.all(owner).count(), 0);
            });
        }
    }
    for reject in [true, false] {
        cx.simulate_keystrokes("enter");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked_with_frame();
        let action_id = pane.read_with(cx, |b, cx| {
            let actions = Actions::global(cx).read(cx);
            let prompts = actions.prompts.all(owner).collect::<Vec<_>>();
            assert_eq!(prompts.len(), 1, "{:?}", b.error);
            let sent = prompts[0];
            assert!(hub.read(cx).acted().iter().any(|(id,action)|*id==sent.id &&
                matches!(action,Action::Send {session, attachments, consumes_draft_rev:None,from:None,..}
                    if *session==owner && *attachments==sent.attachments)));
            assert_eq!(sent.mode, SendMode::Queue);
            // The text is the comment alone; the layout rides on the crop.
            assert_eq!(sent.text, "fix\ngap");
            assert!(matches!(
                &sent.attachments[..],
                [chasm_model::Attachment::Image {
                    width: 150,
                    height: 70,
                    layout: Some(layout),
                    ..
                }] if layout.contains("button") && chasm_model::browser_note::is_layout(layout)
            ));
            assert_eq!(actions.draft(owner).unwrap().text(), "unfinished");
            sent.id
        });
        let result = if reject {
            ActResult::Rejected {
                reason: Rejection::RunUnavailable {},
            }
        } else {
            ActResult::Done {
                created: None,
                draft_rev: None,
            }
        };
        hub.update(cx, |h, cx| {
            h.apply_events(vec![Event::Ack { action_id, result }], cx)
        });
        cx.run_until_parked_with_frame();
        if !reject {
            assert!(cx.update(|w, cx| pane.read(cx).focus.is_focused(w)));
        }
        pane.read_with(cx, |b, cx| {
            if reject {
                assert!(b.error.is_some());
                assert_eq!(b.editor.read(cx).text(), "fix\ngap");
                assert_eq!(Actions::global(cx).read(cx).prompts.all(owner).count(), 0);
            } else {
                assert!(matches!(b.mode, Mode::Live));
            }
        });
    }
}

/// A pane on `owner`'s chat, connected, with a frozen 600 × 400 page.
fn frozen_pane(
    owner: SessionId,
    home: &std::path::Path,
    cx: &mut TestAppContext,
) -> (Entity<Browser>, Entity<SyncHub>, gpui::VisualTestContext) {
    let hub = cx.update(|cx| {
        chasm_editor::init(cx);
        bind_keys(cx);
        let hub = SyncHub::init_offline(cx);
        Actions::init(cx);
        attachments::init(
            ChannelPaths::new(Channel::parse("dev-notes").unwrap(), home, 501),
            cx,
        );
        hub.update(cx, |h, cx| {
            h.apply_events(vec![Event::DaemonReady, Event::State(ConnState::Ready)], cx)
        });
        hub
    });
    let (pane, mut window_cx) = cx.add_window_view(|w, cx| Browser::new(owner, w, cx));
    let cx = &mut window_cx;
    freeze_pane(&pane, cx);
    (pane, hub, window_cx)
}

fn freeze_pane(pane: &Entity<Browser>, cx: &mut gpui::VisualTestContext) {
    let frame = Frame::new(
        600,
        400,
        vec![255; 600 * 400 * 4],
        br#"{"width":600,"height":400,"elements":[{"bounds":[20,20,50,48],"selector":"button"}]}"#,
    )
    .unwrap();
    pane.update(cx, |b, cx| {
        b.page = Some("localhost:5173/usage".into());
        b.mode = Mode::Frozen {
            frame,
            size: size(px(600.), px(400.)),
            drag: None,
            crop: None,
        };
        cx.notify();
    });
    cx.run_until_parked_with_frame();
}

fn mark(
    pane: &Entity<Browser>,
    from: (f32, f32),
    to: (f32, f32),
    cx: &mut gpui::VisualTestContext,
) {
    let origin = pane.read_with(cx, |b, _| b.bounds.get().origin);
    let at = |(x, y): (f32, f32)| origin + point(px(x), px(y));
    cx.simulate_mouse_down(at(from), MouseButton::Left, Modifiers::none());
    cx.simulate_mouse_up(at(to), MouseButton::Left, Modifiers::none());
    cx.run_until_parked_with_frame();
}

#[gpui::test]
fn kept_notes_go_together_numbered_in_one_prompt(cx: &mut TestAppContext) {
    let home = tempfile::tempdir().unwrap();
    let owner: SessionId = format!("{:026}", 1).parse().unwrap();
    let (pane, hub, mut cx) = frozen_pane(owner, home.path(), cx);
    let cx = &mut cx;
    // Add note needs words, as Send does.
    mark(&pane, (10., 10.), (160., 80.), cx);
    cx.simulate_keystrokes(chasm_editor::secondary!("enter"));
    pane.read_with(cx, |b, _| {
        assert_eq!(b.error.as_deref(), Some("Write a comment first."));
        assert!(b.notes.notes.is_empty());
    });
    cx.simulate_keystrokes("o n e");
    cx.simulate_keystrokes(chasm_editor::secondary!("enter"));
    pane.read_with(cx, |b, cx| {
        assert_eq!(b.notes.notes.len(), 1);
        assert!(b.notes.open);
        assert!(matches!(
            b.mode,
            Mode::Frozen {
                crop: None,
                drag: None,
                ..
            }
        ));
        assert_eq!(b.editor.read(cx).text(), "");
        assert_eq!(b.notes.notes[0].frame, b.epoch);
    });
    mark(&pane, (300., 200.), (400., 260.), cx);
    cx.simulate_keystrokes("t w o");
    cx.simulate_keystrokes(chasm_editor::secondary!("enter"));
    // Leaving keeps them, folded, for the live page.
    cx.simulate_keystrokes("escape");
    pane.read_with(cx, |b, _| {
        assert!(matches!(b.mode, Mode::Live));
        assert_eq!(b.notes.notes.len(), 2);
        assert!(!b.notes.open);
    });
    // Marked again, the earlier notes have no pin: the page may have
    // changed since.
    freeze_pane(&pane, cx);
    pane.read_with(cx, |b, _| {
        assert!(b.notes.notes.iter().all(|n| n.frame != b.epoch))
    });
    mark(&pane, (20., 300.), (120., 360.), cx);
    cx.simulate_keystrokes("t h r e e");
    pane.update(cx, |b, _| b.page = Some("localhost:5173/invoices".into()));
    cx.simulate_keystrokes("enter");
    cx.run_until_parked_with_frame();
    let action_id = pane.read_with(cx, |b, cx| {
        let actions = Actions::global(cx).read(cx);
        let prompts = actions.prompts.all(owner).collect::<Vec<_>>();
        assert_eq!(prompts.len(), 1, "{:?}", b.error);
        let sent = prompts[0];
        assert_eq!(sent.mode, SendMode::Queue);
        assert_eq!(
            sent.text,
            "3 notes on localhost:5173/usage\n\n1. one\n2. two\n3. (/invoices) three"
        );
        let sizes: Vec<_> = (sent.attachments.iter())
            .map(|a| match a {
                chasm_model::Attachment::Image {
                    width,
                    height,
                    layout: Some(_),
                    ..
                } => (*width, *height),
                other => panic!("{other:?}"),
            })
            .collect();
        assert_eq!(sizes, [(150, 70), (100, 60), (100, 60)]);
        sent.id
    });
    hub.update(cx, |h, cx| {
        h.apply_events(
            vec![Event::Ack {
                action_id,
                result: ActResult::Done {
                    created: None,
                    draft_rev: None,
                },
            }],
            cx,
        )
    });
    cx.run_until_parked_with_frame();
    pane.read_with(cx, |b, _| {
        assert!(matches!(b.mode, Mode::Live));
        assert!(b.notes.notes.is_empty());
    });
}

#[gpui::test]
fn a_note_on_text_leaves_the_page_live_and_goes_with_one_on_an_area(cx: &mut TestAppContext) {
    let home = tempfile::tempdir().unwrap();
    let owner: SessionId = format!("{:026}", 1).parse().unwrap();
    let (pane, _, mut cx) = frozen_pane(owner, home.path(), cx);
    let cx = &mut cx;
    let frame = Frame::new(
        600,
        400,
        vec![255; 600 * 400 * 4],
        br#"{"width":600,"height":400,"elements":[],"selection":{"text":"Ask in any chat","length":15,
            "heading":"Agents","before":"","after":"","region":[20,20,100,18]}}"#,
    )
    .unwrap();
    pane.update_in(cx, |b, window, cx| {
        let size = size(px(600.), px(400.));
        let (rect, crop) = frame.quote(size, b.page.as_deref()).unwrap();
        b.mode = Mode::Frozen {
            frame,
            size,
            drag: Some((rect.origin, rect.bottom_right())),
            crop: Some(crop),
        };
        b.focus(window, cx);
        cx.notify();
    });
    cx.run_until_parked_with_frame();
    cx.simulate_keystrokes("r e w o r d");
    cx.simulate_keystrokes(chasm_editor::secondary!("enter"));
    pane.read_with(cx, |b, _| {
        assert!(matches!(b.mode, Mode::Live), "more text can be selected");
        assert_eq!(b.notes.notes.len(), 1);
    });
    freeze_pane(&pane, cx);
    mark(&pane, (20., 300.), (120., 360.), cx);
    cx.simulate_keystrokes("g a p");
    cx.simulate_keystrokes("enter");
    cx.run_until_parked_with_frame();
    pane.read_with(cx, |_, cx| {
        let actions = Actions::global(cx).read(cx);
        let prompts = actions.prompts.all(owner).collect::<Vec<_>>();
        assert_eq!(
            prompts[0].text,
            "2 notes on localhost:5173/usage\n\n1. reword\n2. gap"
        );
        let wire = chasm_model::browser_note::wire("", &prompts[0].attachments).into_owned();
        let [text, area] = wire.split("\n\n").collect::<Vec<_>>()[..] else {
            panic!("{wire}")
        };
        assert!(text.starts_with("Selected text (image 1)"), "{text}");
        assert!(text.contains(r#""selected":"Ask in any chat","page":"localhost:5173/usage""#));
        assert!(area.starts_with("Browser crop (image 2)"), "{area}");
        assert!(!area.contains("Ask in any chat"));
    });
}

#[gpui::test]
fn removed_notes_come_back_and_closing_with_notes_asks(cx: &mut TestAppContext) {
    let home = tempfile::tempdir().unwrap();
    let owner: SessionId = format!("{:026}", 1).parse().unwrap();
    let (pane, _, mut cx) = frozen_pane(owner, home.path(), cx);
    let cx = &mut cx;
    for (n, word) in ["a l p h a", "b e t a", "g a m m a"].iter().enumerate() {
        let y = 10. + 100. * n as f32;
        mark(&pane, (10., y), (100., y + 50.), cx);
        cx.simulate_keystrokes(word);
        cx.simulate_keystrokes(chasm_editor::secondary!("enter"));
    }
    let removed = Rc::new(Cell::new(0));
    cx.update(|_, cx| {
        let removed = removed.clone();
        cx.subscribe(&pane, move |_, NotesRemoved(n), _| removed.set(*n))
            .detach()
    });
    let texts = |cx: &mut gpui::VisualTestContext| {
        pane.read_with(cx, |b, _| {
            b.notes
                .notes
                .iter()
                .map(|n| n.text.clone())
                .collect::<Vec<_>>()
        })
    };
    // The keys move between rows, edit one and remove another.
    pane.update_in(cx, |b, w, cx| b.show_notes(w, cx));
    cx.run_until_parked_with_frame();
    cx.simulate_keystrokes("down enter");
    cx.run_until_parked_with_frame();
    pane.read_with(cx, |b, _| {
        assert_eq!(b.notes.editing, Some(b.notes.notes[1].id))
    });
    cx.simulate_keystrokes("backspace backspace backspace o t a enter");
    assert_eq!(texts(cx), ["alpha", "bota", "gamma"]);
    cx.simulate_keystrokes("down enter x escape");
    assert_eq!(texts(cx), ["alpha", "bota", "gamma"]);
    cx.simulate_keystrokes("up backspace");
    assert_eq!(texts(cx), ["alpha", "gamma"]);
    assert_eq!(removed.get(), 1);
    pane.update(cx, |b, cx| b.restore_notes(cx));
    assert_eq!(texts(cx), ["alpha", "bota", "gamma"]);
    // Closing with notes kept asks first; asked, it closes.
    let closed = Rc::new(Cell::new(false));
    cx.update(|_, cx| {
        let closed = closed.clone();
        cx.subscribe(&pane, move |_, _: &Close, _| closed.set(true))
            .detach()
    });
    pane.update(cx, |b, cx| b.close(cx));
    assert!(!closed.get());
    pane.read_with(cx, |b, _| assert!(b.confirm_close));
    pane.update(cx, |b, cx| b.close(cx));
    assert!(closed.get());
}

#[gpui::test]
fn the_card_keeps_room_for_itself_within_a_prompt(cx: &mut TestAppContext) {
    let home = tempfile::tempdir().unwrap();
    let owner: SessionId = format!("{:026}", 1).parse().unwrap();
    let (pane, _, mut cx) = frozen_pane(owner, home.path(), cx);
    let cx = &mut cx;
    for n in 0..notes::MAX_NOTES {
        let x = 10. + 25. * n as f32;
        mark(&pane, (x, 10.), (x + 20., 50.), cx);
        cx.simulate_keystrokes("n");
        cx.simulate_keystrokes(chasm_editor::secondary!("enter"));
    }
    // The last note can only be sent: one prompt takes 20.
    pane.read_with(cx, |b, _| {
        assert_eq!(b.notes.notes.len(), notes::MAX_NOTES - 1);
        assert_eq!(b.sending_count(), notes::MAX_NOTES);
    });
}

#[gpui::test]
fn agent_browser_requests_reveal_the_pane_without_replacing_work(cx: &mut TestAppContext) {
    cx.update(|cx| {
        chasm_editor::init(cx);
        SyncHub::init_offline(cx);
    });
    let (pane, mut cx) =
        cx.add_window_view(|w, cx| Browser::new(format!("{:026}", 1).parse().unwrap(), w, cx));
    let cx = &mut cx;
    let url = chasm_protocol::BrowserUrl::try_from("http://localhost:5173/".to_owned()).unwrap();
    pane.update(cx, |b, cx| {
        b.collapsed = true;
        assert_eq!(b.split, Direction::Right);
        b.request(Some(url.clone()), Some(Direction::Left), cx);
        b.request(None, None, cx);
        assert_eq!(b.split, Direction::Left);
        assert!(!b.collapsed);
        assert_eq!(b.pending.take().as_ref(), Some(&url));
        b.address.update(cx, |e, cx| e.set_text("localhost:8", cx));
        b.request(Some(url.clone()), None, cx);
        assert!(b.pending.is_none());
        b.mode = Mode::Live;
        b.page = Some("localhost:5173".into());
        b.request(Some(url.clone()), Some(Direction::Down), cx);
        assert_eq!(b.split, Direction::Down);
        assert!(b.pending.is_none());
        b.mode = Mode::Capturing;
        b.page = None;
        b.request(Some(url), Some(Direction::Up), cx);
        assert_eq!(b.split, Direction::Down);
        assert!(b.pending.is_none());
    });
}

#[gpui::test]
fn marking_another_area_replaces_the_crop_and_keeps_the_note(cx: &mut TestAppContext) {
    let home = tempfile::tempdir().unwrap();
    let owner: SessionId = format!("{:026}", 1).parse().unwrap();
    let (pane, _, mut cx) = frozen_pane(owner, home.path(), cx);
    let cx = &mut cx;
    let summary = |cx: &mut gpui::VisualTestContext| {
        pane.read_with(cx, |b, _| match &b.mode {
            Mode::Frozen {
                crop: Some(crop), ..
            } => crop.summary.to_string(),
            _ => panic!("no area is marked"),
        })
    };
    mark(&pane, (10., 10.), (160., 80.), cx);
    assert_eq!(summary(cx), "150 × 70 · 1 element");
    cx.simulate_keystrokes("f i x");
    pane.update(cx, |b, cx| {
        b.request(
            Some("http://localhost:8080/".to_owned().try_into().unwrap()),
            Some(Direction::Up),
            cx,
        );
        assert_eq!(b.split, Direction::Right);
        assert!(b.pending.is_none());
        assert!(matches!(b.mode, Mode::Frozen { crop: Some(_), .. }));
    });
    // The second area starts clear of the note beside the first.
    mark(&pane, (300., 300.), (400., 380.), cx);
    assert_eq!(summary(cx), "100 × 80 · 0 elements");
    cx.simulate_keystrokes("space i t");
    pane.read_with(cx, |b, cx| assert_eq!(b.editor.read(cx).text(), "fix it"));
}

#[cfg(unix)] // Windows has no embedded browser pane.
mod in_the_shell {
    use super::*;
    use crate::shell::sidebar_view::tests::{index_events, mount, rows};
    use crate::shell::tests::{id, serve_chats, workspace_events};
    use chasm_protocol::layout::{Node, WorkspaceSelection, WorktreeLayout};
    use chasm_protocol::{ProjectId, Row, Topic};
    use gpui::VisualTestContext;

    /// `annotate-page`'s built-in key.
    const ANNOTATE: &str = chasm_editor::by_platform!("cmd-shift-m", "ctrl-shift-m");

    /// A shell showing agent 0's chat in `/w/0`, the composer focused,
    /// and its browser open beside it, live on a page that has loaded.
    fn shown(cx: &mut TestAppContext) -> (Entity<Shell>, Entity<Browser>, VisualTestContext) {
        let (shell, mut window_cx) = mount(cx);
        let cx = &mut window_cx;
        cx.update(|_, cx| crate::shell::init(cx));
        let worktree = WorktreeRef {
            project: ProjectId("p".into()),
            path: "/w/0".into(),
        };
        let mut layout = WorktreeLayout::new(worktree.clone(), LayoutRev(1));
        layout.windows.push(chasm_protocol::layout::Window {
            id: id(50),
            name: None,
            root: Node::leaf(id(1), Binding::Agent { session: id(0) }),
            selected: id(1),
            zoomed: false,
        });
        layout.active = Some(id(50));
        let layout = vec![
            Row::WorktreeLayout(layout),
            Row::WorkspaceSelection(WorkspaceSelection {
                rev: LayoutRev(1),
                worktree: Some(worktree.clone()),
            }),
        ];
        let hub = cx.update(|_, cx| SyncHub::global(cx));
        let index = hub.read_with(cx, |hub, _| hub.handle(&Topic::Index {}).unwrap());
        let workspace = workspace_events(cx, 0, layout);
        let mut index_rows = rows(1, 0);
        for row in &mut index_rows {
            if let Row::Session(s) = row {
                s.worktree = Some(worktree.clone());
            }
        }
        hub.update(cx, |hub, cx| {
            hub.apply_events(index_events(index, true, 0, index_rows), cx);
            hub.apply_events(workspace, cx);
        });
        cx.run_until_parked_with_frame();
        serve_chats(cx);
        let agent: SessionId = id(0);
        shell.update_in(cx, |s, w, cx| s.open_browser(agent, w, cx));
        cx.run_until_parked_with_frame();
        let browser = shell.read_with(cx, |s, _| s.browsers[&agent].clone());
        focus_composer(&shell, cx);
        (shell, browser, window_cx)
    }

    fn focus_composer(shell: &Entity<Shell>, cx: &mut VisualTestContext) {
        let chat = shell.read_with(cx, |s, _| s.slots[&id(1)].chat.clone().unwrap());
        cx.update(|window, cx| {
            let focus = chat.read(cx).composer_focus(cx).expect("an active chat");
            window.focus(&focus, cx);
        });
        cx.run_until_parked_with_frame();
    }

    fn load(browser: &Entity<Browser>, cx: &mut VisualTestContext) {
        browser.update(cx, |b, cx| {
            b.mode = Mode::Live;
            b.page = Some("localhost:5173".into());
            b.status = None;
            b.loaded = true;
            cx.notify();
        });
        cx.run_until_parked_with_frame();
    }

    fn hint(shell: &Entity<Shell>, cx: &mut VisualTestContext) -> Option<String> {
        shell.read_with(cx, |s, _| s.hint.as_ref().map(|(text, _)| text.to_string()))
    }

    #[gpui::test]
    fn the_annotate_key_works_from_the_chat_and_does_nothing_elsewhere(cx: &mut TestAppContext) {
        let (shell, browser, mut cx) = shown(cx);
        let cx = &mut cx;
        let composer = cx.update(|window, cx| window.focused(cx)).unwrap();
        let mode = |cx: &mut VisualTestContext| {
            browser.read_with(cx, |b, _| match b.mode {
                Mode::Address => "address",
                Mode::Live => "live",
                Mode::Capturing => "capturing",
                Mode::Frozen { .. } => "frozen",
            })
        };
        // No page yet: the key does nothing, says nothing, and leaves the
        // keyboard in the chat.
        cx.simulate_keystrokes(ANNOTATE);
        assert_eq!(mode(cx), "address");
        assert_eq!(hint(&shell, cx), None);
        assert!(cx.update(|w, _| composer.is_focused(w)));
        // The palette, which runs it by name, says why.
        shell.update_in(cx, |s, w, cx| s.run(prefix::Cmd::AnnotatePage, w, cx));
        assert_eq!(
            hint(&shell, cx).as_deref(),
            Some("No local page is open beside the chat.")
        );

        load(&browser, cx);
        browser.update(cx, |b, _| b.status = Some(LOADING.into()));
        cx.simulate_keystrokes(ANNOTATE);
        assert_eq!(mode(cx), "live");

        // Something over the page: the key passes on, and nothing waits
        // for the page to show.
        load(&browser, cx);
        browser.read_with(cx, |b, _| b.over.set(Over::Whole));
        cx.simulate_keystrokes(ANNOTATE);
        browser.read_with(cx, |b, _| {
            assert!(matches!(b.mode, Mode::Live) && !b.annotate_when_shown.get());
        });

        // Loaded: the key freezes the page from the chat, and takes the
        // keyboard from the composer, whose Esc would stop the turn. The
        // host here has no page, so the capture fails, as it would for a
        // page that changed, and the keyboard goes back.
        load(&browser, cx);
        browser.read_with(cx, |b, _| b.over.set(Over::Nothing));
        cx.simulate_keystrokes(ANNOTATE);
        browser.read_with(cx, |b, _| {
            assert!(matches!(b.mode, Mode::Live));
            assert!(
                b.error
                    .as_deref()
                    .is_some_and(|e| e.starts_with("Capture failed"))
            );
            assert!(b.restore.is_none());
        });
        assert!(cx.update(|w, _| composer.is_focused(w)));

        // Marking an area, the key does nothing; Esc puts the area away
        // and gives the keyboard back to the chat.
        browser.update_in(cx, |b, w, cx| {
            b.restore = Some(Restore::Field(composer.clone()));
            w.focus(&b.focus, cx);
            b.mode = Mode::Frozen {
                frame: Frame::new(1, 1, vec![255; 4], br#"{"width":300,"height":200}"#).unwrap(),
                size: size(px(300.), px(200.)),
                drag: None,
                crop: None,
            };
            cx.notify();
        });
        cx.simulate_keystrokes(ANNOTATE);
        assert_eq!(mode(cx), "frozen");
        assert_eq!(
            hint(&shell, cx).as_deref(),
            Some("No local page is open beside the chat.")
        );
        cx.simulate_keystrokes("escape");
        assert_eq!(mode(cx), "live");
        assert!(cx.update(|w, _| composer.is_focused(w)));

        // A page that had the keys and lost them before GPUI heard leaves
        // them where they went.
        #[cfg(target_os = "macos")]
        {
            browser.update_in(cx, |b, w, cx| b.hear(super::super::Event::Focused, w, cx));
            assert!(cx.update(|w, _| composer.is_focused(w)));
        }

        load(&browser, cx);

        // Hidden, the browser's page can't be annotated.
        shell.update_in(cx, |s, w, cx| s.open_browser(id(0), w, cx));
        cx.run_until_parked_with_frame();
        focus_composer(&shell, cx);
        cx.simulate_keystrokes(ANNOTATE);
        assert_eq!(mode(cx), "live");
        assert!(cx.update(|w, _| composer.is_focused(w)));
    }

    /// The actions `key` tries where the keyboard is, in the order GPUI
    /// tries them: each that propagates gives way to the next.
    fn bound(key: &'static str, cx: &mut VisualTestContext) -> Vec<&'static str> {
        let stroke = gpui::Keystroke::parse(key).unwrap();
        cx.update(|window, cx| {
            let keymap = cx.key_bindings();
            let (bindings, _) = keymap
                .borrow()
                .bindings_for_input(&[stroke], &crate::app_window::key_contexts(window, cx));
            bindings.iter().map(|b| b.action().name()).collect()
        })
    }

    /// The action `key` runs first where the keyboard is.
    fn resolved(key: &'static str, cx: &mut VisualTestContext) -> Option<&'static str> {
        bound(key, cx).first().copied()
    }

    /// The page's keys win over the window's where the pane has the
    /// keyboard, in the page or its address bar: ⌘R reloads there and
    /// restarts the app elsewhere. A key the config gives a command stays
    /// that command's in the pane too.
    #[gpui::test]
    fn the_reload_key_reloads_the_page_where_the_pane_has_the_keyboard(cx: &mut TestAppContext) {
        let (_shell, browser, mut cx) = shown(cx);
        let cx = &mut cx;
        load(&browser, cx);
        let reloaded = |cx: &mut VisualTestContext| {
            browser.read_with(cx, |b, _| b.status.as_deref() == Some(LOADING) && !b.loaded)
        };

        // In the chat, ⌘R restarts the app.
        for key in RELOAD_KEYS {
            assert_ne!(resolved(key, cx), Some("browser::Reload"), "{key}");
        }
        assert_eq!(
            resolved(crate::keymap::RESTART_KEY, cx),
            Some("shell::RestartApp")
        );

        // The page has the keyboard.
        browser.update_in(cx, |b, w, cx| b.focus(w, cx));
        for key in RELOAD_KEYS {
            assert_eq!(resolved(key, cx), Some("browser::Reload"), "{key}");
            load(&browser, cx);
            cx.simulate_keystrokes(key);
            assert!(reloaded(cx), "{key}");
        }

        // ⌘L moves the keyboard to the address, where ⌘R still reloads.
        load(&browser, cx);
        cx.simulate_keystrokes(ADDRESS_KEY);
        assert!(cx.update(|w, cx| browser.read(cx).address.focus_handle(cx).is_focused(w)));
        for key in RELOAD_KEYS {
            assert_eq!(resolved(key, cx), Some("browser::Reload"), "{key}");
            load(&browser, cx);
            cx.simulate_keystrokes(key);
            assert!(reloaded(cx), "{key}");
        }

        // A frozen page waits for its note: the key does nothing.
        browser.update_in(cx, |b, w, cx| {
            b.status = None;
            b.loaded = true;
            b.mode = Mode::Frozen {
                frame: Frame::new(1, 1, vec![255; 4], br#"{"width":300,"height":200}"#).unwrap(),
                size: size(px(300.), px(200.)),
                drag: None,
                crop: None,
            };
            w.focus(&b.focus, cx);
            cx.notify();
        });
        cx.simulate_keystrokes(RELOAD_KEYS[0]);
        assert!(!reloaded(cx));

        // The config gives the key to a command: it runs that in the pane.
        load(&browser, cx);
        browser.update_in(cx, |b, w, cx| b.focus(w, cx));
        let taken = RELOAD_KEYS[RELOAD_KEYS.len() - 1];
        let yaml = format!("keys:\n  direct:\n    {taken}: toggle-sidebar\n");
        let parsed = chasm_config::parse(&yaml, "", std::path::Path::new("/"));
        assert!(parsed.diagnostics.is_empty(), "{:?}", parsed.diagnostics);
        let keymap = crate::keymap::Keymap::new(&chasm_protocol::Interaction {
            keys: parsed.config.unwrap().keys,
            ..Default::default()
        });
        cx.update(|_, cx| crate::keymap::apply(&keymap, cx));
        // The restart gives way to a command bound on its key.
        assert!(!bound(taken, cx).contains(&"browser::Reload"));
        assert!(bound(taken, cx).contains(&"prefix::Run"));
        for key in &RELOAD_KEYS[..RELOAD_KEYS.len() - 1] {
            assert_eq!(resolved(key, cx), Some("browser::Reload"), "{key}");
        }
        assert_eq!(resolved(ADDRESS_KEY, cx), Some("browser::FocusAddress"));
    }

    /// A dialog the page opens shows under the toolbar and takes the
    /// keys from the pane; ↵ and Esc answer it and give them back. While
    /// it waits, agents' calls and Annotate are refused. While an agent
    /// acts, a dialog is answered for it, and the agent is told.
    #[gpui::test]
    fn page_dialogs_go_to_the_user_unless_an_agent_acts(cx: &mut TestAppContext) {
        use super::super::{Ask, Event};
        let (_shell, browser, mut cx) = shown(cx);
        let cx = &mut cx;
        load(&browser, cx);
        browser.update_in(cx, |b, w, cx| b.focus(w, cx));
        let ask = |ask: Ask, cx: &mut VisualTestContext| {
            browser.update_in(cx, |b, w, cx| {
                let event = Event::Dialog {
                    id: 1,
                    ask,
                    message: "Delete it?".into(),
                    default: "draft".into(),
                };
                b.hear(event, w, cx)
            });
            cx.run_until_parked_with_frame();
        };
        let has_keys = |cx: &mut VisualTestContext| {
            browser.update_in(cx, |b, w, cx| {
                (
                    b.dialog_focus.contains_focused(w, cx),
                    b.focus.contains_focused(w, cx),
                )
            })
        };

        browser.update(cx, |b, _| {
            b.notice = Some("Chasm closed the page's alert".into())
        });
        ask(Ask::Prompt, cx);
        browser.update_in(cx, |b, w, cx| {
            assert!(b.dialog.is_some());
            assert_eq!(b.notice, None);
            assert!(b.dialog_field.focus_handle(cx).is_focused(w));
            assert_eq!(b.dialog_field.read(cx).text(), "draft");
            assert!(
                b.free_for(&chasm_protocol::BrowserCommand::Snapshot {})
                    .is_err()
            );
            assert!(b.annotate_blocked().is_some());
            assert!(
                b.free_for(&chasm_protocol::BrowserCommand::Reload {})
                    .is_ok()
            );
        });
        cx.simulate_keystrokes("escape");
        browser.read_with(cx, |b, _| assert!(b.dialog.is_none()));
        assert_eq!(has_keys(cx), (false, true));

        ask(Ask::Confirm, cx);
        assert_eq!(has_keys(cx), (true, true));
        cx.simulate_keystrokes("enter");
        browser.read_with(cx, |b, _| {
            assert!(b.dialog.is_none());
            assert!(
                b.free_for(&chasm_protocol::BrowserCommand::Snapshot {})
                    .is_ok()
            );
        });
        assert_eq!(has_keys(cx), (false, true));

        browser.update(cx, |b, _| b.agent_calls = 1);
        ask(Ask::Confirm, cx);
        browser.read_with(cx, |b, _| {
            assert!(b.dialog.is_none());
            assert_eq!(b.answered.len(), 1);
            assert!(b.answered[0].starts_with(
                "The page opened a confirm dialog (\"Delete it?\"); Chasm answered Cancel."
            ));
        });
    }

    /// Dialogs answered for an agent after its call ended are told to its
    /// next call as such, and the user sees what became of them. A page
    /// that keeps asking tells only the first few.
    #[gpui::test]
    fn dialogs_answered_for_an_agent_are_told_as_they_came(cx: &mut TestAppContext) {
        use super::super::{Ask, Event};
        let (_shell, browser, mut cx) = shown(cx);
        let cx = &mut cx;
        load(&browser, cx);
        let ask = |n: u32, cx: &mut VisualTestContext| {
            browser.update_in(cx, |b, w, cx| {
                let event = Event::Dialog {
                    id: n,
                    ask: Ask::Alert,
                    message: n.to_string(),
                    default: String::new(),
                };
                b.hear(event, w, cx)
            });
        };

        // A call ended a moment ago.
        browser.update(cx, |b, _| b.agent_ended = Some(std::time::Instant::now()));
        ask(0, cx);
        browser.read_with(cx, |b, _| {
            assert!(b.dialog.is_none());
            assert_eq!(
                b.answered,
                [
                    "After your previous call ended, the page opened an alert dialog (\"0\"); \
                  Chasm closed it."
                ]
            );
            assert_eq!(
                b.notice.as_deref(),
                Some("Chasm closed the page's alert for the agent.")
            );
        });

        browser.update(cx, |b, _| {
            b.answered.clear();
            b.agent_calls = 1
        });
        for n in 0..100 {
            ask(n, cx);
        }
        browser.update(cx, |b, _| {
            let told = b.take_answered();
            assert_eq!(told.len(), super::super::MAX_TOLD + 1);
            assert!(told[0].starts_with("The page opened an alert dialog (\"0\")"));
            assert_eq!(
                told.last().unwrap(),
                &format!(
                    "…and {} more the same way.",
                    100usize.saturating_sub(super::super::MAX_TOLD)
                )
            );
            assert!(b.take_answered().is_empty());
        });
    }

    /// The history keys stay the text's in the pane's other fields, as a
    /// prompt's answer, where the editor indents with ⌘[ and ⌘] on macOS.
    #[gpui::test]
    fn the_history_keys_stay_the_texts_in_a_dialogs_field(cx: &mut TestAppContext) {
        use super::super::{Ask, Event, SaveNote};
        let (_shell, browser, mut cx) = shown(cx);
        let cx = &mut cx;
        load(&browser, cx);
        // Stands for the editor's own action on the keys, which Linux's
        // editor doesn't bind, bound before the pane's as the editor's are.
        cx.update(|_, cx| {
            cx.bind_keys([
                KeyBinding::new(BACK_KEY, SaveNote, Some("Editor")),
                KeyBinding::new(FORWARD_KEY, SaveNote, Some("Editor")),
            ]);
            super::super::bind_page_keys(|_| false, |_| false, cx)
        });
        browser.update_in(cx, |b, w, cx| b.focus(w, cx));
        browser.update_in(cx, |b, w, cx| {
            let event = Event::Dialog {
                id: 1,
                ask: Ask::Prompt,
                message: "Name?".into(),
                default: "draft".into(),
            };
            b.hear(event, w, cx)
        });
        cx.run_until_parked_with_frame();
        assert!(cx.update(|w, cx| browser.read(cx).dialog_field.focus_handle(cx).is_focused(w)));
        assert_eq!(resolved(BACK_KEY, cx), Some("browser::SaveNote"));
        assert_eq!(resolved(FORWARD_KEY, cx), Some("browser::SaveNote"));

        // The address keeps them a browser's.
        browser.update_in(cx, |b, w, cx| b.focus_address(w, cx));
        assert_eq!(resolved(BACK_KEY, cx), Some("browser::GoBack"));
    }

    /// A page an agent's action opens in a new window doesn't open in the
    /// user's system browser; the agent is told its address.
    #[gpui::test]
    fn a_new_window_an_agent_opens_stays_closed(cx: &mut TestAppContext) {
        let (_shell, browser, mut cx) = shown(cx);
        let cx = &mut cx;
        load(&browser, cx);
        browser.update(cx, |b, _| b.agent_calls = 1);
        browser.update_in(cx, |b, w, cx| {
            b.hear(
                super::super::Event::Open("https://example.test/docs".into()),
                w,
                cx,
            )
        });
        cx.run_until_parked_with_frame();
        assert_eq!(cx.platform().opened_url(), None);
        browser.read_with(cx, |b, _| {
            assert_eq!(
                b.answered,
                [
                    "The page asked to open https://example.test/docs in a new window; Chasm \
                  didn't open it."
                ]
            );
            assert_eq!(
                b.notice.as_deref(),
                Some("Didn't open example.test for the agent.")
            );
        });
    }

    /// A page the page opens in a new window that isn't local goes to the
    /// system browser, saying so, and the page stays; one that isn't on
    /// the web goes nowhere.
    #[gpui::test]
    fn a_new_window_off_this_computer_opens_in_the_system_browser(cx: &mut TestAppContext) {
        let (_shell, browser, mut cx) = shown(cx);
        let cx = &mut cx;
        load(&browser, cx);
        let open = |url: &str, cx: &mut VisualTestContext| {
            let url = url.to_owned();
            browser.update_in(cx, |b, w, cx| b.hear(super::super::Event::Open(url), w, cx));
            cx.run_until_parked_with_frame();
        };
        open("javascript:alert(1)", cx);
        open("file:///etc/passwd", cx);
        assert_eq!(cx.platform().opened_url(), None);
        assert_eq!(browser.read_with(cx, |b, _| b.notice.clone()), None);

        open("https://example.test/docs", cx);
        assert_eq!(
            cx.platform().opened_url().as_deref(),
            Some("https://example.test/docs")
        );
        browser.read_with(cx, |b, _| {
            assert_eq!(
                b.notice.as_deref(),
                Some("Opened example.test in the system browser.")
            );
            assert_eq!(b.page.as_deref(), Some("localhost:5173"));
            assert!(b.loaded);
        });

        // The page's next move puts the notice away.
        browser.update_in(cx, |b, w, cx| {
            b.hear(super::super::Event::Status(Some(LOADING.into())), w, cx)
        });
        assert_eq!(browser.read_with(cx, |b, _| b.notice.clone()), None);
    }

    /// GPUI hears a Linux page's presses and keys: a press gives the page
    /// the keys, which it then takes before the chat, Annotate from it
    /// gives them back to it, and a press elsewhere takes them away. The
    /// page has them only while the window is active.
    #[cfg(target_os = "linux")]
    #[gpui::test]
    fn a_pressed_page_takes_the_keys_until_a_press_elsewhere(cx: &mut TestAppContext) {
        let (_shell, browser, mut cx) = shown(cx);
        let cx = &mut cx;
        load(&browser, cx);
        cx.update(|window, _| window.activate_window());
        cx.run_until_parked_with_frame();
        let page = browser.read_with(cx, |b, _| b.bounds.get());
        let chat = point(page.left() - px(200.), page.center().y);
        let keys = |cx: &mut VisualTestContext| {
            cx.update(|w, cx| {
                let host = &browser.read(cx).host;
                (host.focus.is_focused(w), host.has_focus())
            })
        };
        let typed = |key: &str, cx: &mut VisualTestContext| {
            browser.read_with(cx, |b, _| b.host.down.borrow().contains_key(key))
        };
        assert_eq!(keys(cx), (false, false));

        // A press, released over the chat, still ends on the page.
        cx.simulate_mouse_down(page.center(), MouseButton::Left, Modifiers::none());
        assert_eq!(keys(cx), (true, true));
        assert_eq!(browser.read_with(cx, |b, _| b.host.pressed.get()), 1);
        cx.simulate_mouse_up(chat, MouseButton::Left, Modifiers::none());
        assert_eq!(browser.read_with(cx, |b, _| b.host.pressed.get()), 0);
        crate::chat::fixtures::hold(cx, "x");
        assert!(typed("x", cx));

        // Annotate from the page: it keeps the keys, and what shows only
        // while it has them, until captured, though no key reaches it.
        browser.update_in(cx, |b, w, cx| {
            b.annotate(w, cx);
            assert!(matches!(b.mode, Mode::Capturing));
            assert!(b.host.focus.is_focused(w) && b.host.has_focus());
        });
        cx.simulate_keystrokes("z");
        assert!(!typed("z", cx));
        // The capture fails, as there is no helper here, and the keys stay
        // with the page.
        cx.run_until_parked_with_frame();
        assert_eq!(keys(cx), (true, true));
        // Esc puts a capture away and gives the page its keys back.
        browser.update_in(cx, |b, w, cx| {
            b.error = None;
            b.annotate(w, cx);
            assert!(matches!(b.mode, Mode::Capturing));
        });
        cx.simulate_keystrokes("escape");
        browser.read_with(cx, |b, _| {
            assert!(matches!(b.mode, Mode::Live) && b.error.is_none());
        });
        assert_eq!(keys(cx), (true, true));
        assert!(!typed("escape", cx));

        // Annotate from the page by its key; the capture fails, and the
        // keys go back to the page.
        cx.simulate_keystrokes(ANNOTATE);
        browser.read_with(cx, |b, _| {
            assert!(matches!(b.mode, Mode::Live));
            assert!(
                b.error
                    .as_deref()
                    .is_some_and(|e| e.starts_with("Capture failed"))
            );
        });
        assert_eq!(keys(cx), (true, true));

        // From the browser's own handle, as after an address is entered,
        // a press gives the page the keys and they stay.
        browser.update_in(cx, |b, w, cx| w.focus(&b.focus, cx));
        cx.run_until_parked_with_frame();
        assert_eq!(keys(cx), (false, false));
        cx.simulate_mouse_down(page.center(), MouseButton::Left, Modifiers::none());
        cx.simulate_mouse_up(page.center(), MouseButton::Left, Modifiers::none());
        assert_eq!(keys(cx), (true, true));

        // Another app's window takes them, however often the page paints,
        // until this one is active again.
        cx.deactivate_window();
        cx.run_until_parked_with_frame();
        assert_eq!(keys(cx), (true, false));
        browser.update(cx, |_, cx| cx.notify());
        cx.run_until_parked_with_frame();
        assert_eq!(keys(cx), (true, false));
        cx.update(|window, _| window.activate_window());
        cx.run_until_parked_with_frame();
        assert_eq!(keys(cx), (true, true));

        // A press over the chat takes them; typing no longer reaches it.
        cx.simulate_mouse_down(chat, MouseButton::Left, Modifiers::none());
        cx.simulate_mouse_up(chat, MouseButton::Left, Modifiers::none());
        assert_eq!(keys(cx), (false, false));
        cx.simulate_keystrokes("y");
        assert!(!typed("y", cx));
    }

    /// Lets the frames asked for draw.
    fn settle(cx: &mut VisualTestContext) {
        for _ in 0..2 {
            cx.run_until_parked_with_frame();
            cx.run_frame();
        }
        cx.run_until_parked_with_frame();
    }

    fn run(shell: &Entity<Shell>, cmd: prefix::Cmd, cx: &mut VisualTestContext) {
        shell.update_in(cx, |s, w, cx| s.run(cmd, w, cx));
        settle(cx);
    }

    fn maximised(shell: &Entity<Shell>, cx: &mut VisualTestContext) -> bool {
        shell.read_with(cx, |s, _| s.beside_maximised())
    }

    fn has_keys(shell: &Entity<Shell>, cx: &mut VisualTestContext) -> bool {
        cx.update(|w, cx| shell.read(cx).browser_has_keys(w, cx))
    }

    /// `close-pane` closes a maximised browser rather than the chat under
    /// it, and `maximise-browser` opens a hidden one.
    #[gpui::test]
    fn closing_a_maximised_browser_shows_the_chat(cx: &mut TestAppContext) {
        let (shell, browser, mut cx) = shown(cx);
        let cx = &mut cx;
        load(&browser, cx);
        run(&shell, prefix::Cmd::ToggleBrowser, cx);
        assert!(!shell.read_with(cx, |s, cx| s.browser_open(id(0), cx)));
        run(&shell, prefix::Cmd::MaximiseBrowser, cx);
        assert!(maximised(&shell, cx));
        run(&shell, prefix::Cmd::ToggleBrowser, cx);
        assert!(!maximised(&shell, cx));
        assert!(!shell.read_with(cx, |s, cx| s.browser_open(id(0), cx)));

        run(&shell, prefix::Cmd::MaximiseBrowser, cx);
        run(&shell, prefix::Cmd::ClosePane, cx);
        shell.read_with(cx, |s, _| {
            assert!(s.browsers.is_empty() && !s.beside_maximised());
            assert!(s.slots.contains_key(&id(1)) && !s.panes_covered());
        });
        assert!(!has_keys(&shell, cx));
    }

    /// A device over the tabs has the keys, as the changes panel and a
    /// browser do there, whatever had them and with whatever is selected.
    #[gpui::test]
    fn what_covers_the_tabs_takes_the_keys(cx: &mut TestAppContext) {
        let (shell, browser, mut cx) = shown(cx);
        let cx = &mut cx;
        load(&browser, cx);
        shell.update(cx, |s, _| s.window_visible = true);
        let gone = cx.update(|_, cx| cx.focus_handle());
        let refocus = |cx: &mut VisualTestContext| {
            // As when an overlay closes.
            shell.update(cx, |s, cx| {
                s.focus_selected = true;
                cx.notify();
            });
            settle(cx);
        };
        run(&shell, prefix::Cmd::MaximiseBrowser, cx);
        assert!(maximised(&shell, cx) && has_keys(&shell, cx));
        cx.update(|w, cx| w.focus(&gone, cx));
        settle(cx);
        assert!(has_keys(&shell, cx));
        run(&shell, prefix::Cmd::MaximiseBrowser, cx);

        shell
            .update_in(cx, |s, w, cx| s.drive_device(&["booting", "it"], w, cx))
            .unwrap();
        settle(cx);
        run(&shell, prefix::Cmd::MaximiseBrowser, cx);
        let device =
            |cx: &mut VisualTestContext| cx.update(|w, cx| shell.read(cx).device_has_keys(w, cx));
        assert!(maximised(&shell, cx) && device(cx));
        refocus(cx);
        assert!(device(cx));
        focus_composer(&shell, cx);
        refocus(cx);
        assert!(device(cx));
        cx.update(|w, cx| w.focus(&gone, cx));
        settle(cx);
        assert!(device(cx));
    }

    fn over(browser: &Entity<Browser>, cx: &mut VisualTestContext) -> Over {
        browser.read_with(cx, |b, _| b.over.get())
    }

    /// Whether the page draws, as the last frame left it.
    #[cfg(target_os = "linux")]
    fn draws(browser: &Entity<Browser>, cx: &mut VisualTestContext) -> bool {
        browser.read_with(cx, |b, _| b.host.shown())
    }

    #[gpui::test]
    fn a_sheet_hides_the_page(cx: &mut TestAppContext) {
        let (shell, browser, mut cx) = shown(cx);
        let cx = &mut cx;
        load(&browser, cx);
        #[cfg(target_os = "linux")]
        assert!(draws(&browser, cx));
        shell.update_in(cx, |s, w, cx| s.open_project(w, cx));
        settle(cx);
        assert!(shell.read_with(cx, |s, _| s.dims_window()));
        assert_eq!(over(&browser, cx), Over::Whole);
        #[cfg(target_os = "linux")]
        assert!(!draws(&browser, cx));
    }

    /// Sending a note from a maximised browser keeps it maximised, on the
    /// same live page, with a toast naming the agent and a way back to the
    /// chat. Failure keeps the note and shows no confirmation.
    #[gpui::test]
    fn sending_from_a_maximised_browser_keeps_it_maximised(cx: &mut TestAppContext) {
        let home = tempfile::tempdir().unwrap();
        let (shell, browser, mut cx) = shown(cx);
        let cx = &mut cx;
        let hub = cx.update(|_, cx| {
            attachments::init(
                ChannelPaths::new(Channel::parse("dev-notes").unwrap(), home.path(), 501),
                cx,
            );
            SyncHub::global(cx)
        });
        load(&browser, cx);
        let agent = id(0);
        let agent_name = shell.read_with(cx, |s, _| sidebar::model::agent_name(s.all.agent(agent)));
        let composer = shell.read_with(cx, |s, cx| {
            s.slots[&id(1)]
                .chat
                .as_ref()
                .unwrap()
                .read(cx)
                .composer_focus(cx)
                .unwrap()
        });
        let live_toasts = |cx: &mut VisualTestContext| {
            shell.read_with(cx, |s, _| {
                s.toasts
                    .toasts
                    .iter()
                    .filter(|t| t.leaving.is_none())
                    .map(|t| (t.id, t.text.to_string()))
                    .collect::<Vec<_>>()
            })
        };
        let ack = |result: ActResult, cx: &mut VisualTestContext| {
            let action_id = cx.update(|_, cx| {
                Actions::global(cx)
                    .read(cx)
                    .prompts
                    .all(agent)
                    .last()
                    .expect("sent prompt")
                    .id
            });
            hub.update(cx, |h, cx| {
                h.apply_events(vec![Event::Ack { action_id, result }], cx)
            });
            settle(cx);
        };

        // Maximise the browser over the chat.
        run(&shell, prefix::Cmd::MaximiseBrowser, cx);
        assert!(maximised(&shell, cx));

        // 1. Marked area: a rejected send keeps the note and shows no toast.
        freeze_pane(&browser, cx);
        mark(&browser, (10., 10.), (160., 80.), cx);
        cx.simulate_keystrokes("f i x space g a p enter");
        settle(cx);
        ack(
            ActResult::Rejected {
                reason: Rejection::RunUnavailable {},
            },
            cx,
        );
        assert!(maximised(&shell, cx));
        assert!(live_toasts(cx).is_empty());
        browser.read_with(cx, |b, cx| {
            assert!(b.error.is_some());
            assert_eq!(b.editor.read(cx).text(), "fix gap");
            assert!(matches!(b.mode, Mode::Frozen { crop: Some(_), .. }));
        });

        // 2. Sending the marked area succeeds: stays maximised, live, focused,
        // and confirms in a toast naming the agent.
        cx.simulate_keystrokes("enter");
        settle(cx);
        ack(
            ActResult::Done {
                created: None,
                draft_rev: None,
            },
            cx,
        );
        assert!(maximised(&shell, cx));
        assert!(has_keys(&shell, cx));
        assert!(!cx.update(|w, _| composer.is_focused(w)));
        browser.read_with(cx, |b, _| assert!(matches!(b.mode, Mode::Live)));
        assert_eq!(
            live_toasts(cx)
                .iter()
                .map(|(_, t)| t.as_str())
                .collect::<Vec<_>>(),
            vec![format!("Sent note to {agent_name}")]
        );

        // 3. Selected text: stays maximised and confirms in a toast.
        let text_frame = Frame::new(
            600,
            400,
            vec![255; 600 * 400 * 4],
            br#"{"width":600,"height":400,"elements":[],"selection":{"text":"Ask in any chat","length":15,
                "heading":"Agents","before":"","after":"","region":[20,20,100,18]}}"#,
        )
        .unwrap();
        browser.update_in(cx, |b, w, cx| {
            let size = size(px(600.), px(400.));
            let (rect, crop) = text_frame.quote(size, b.page.as_deref()).unwrap();
            b.mode = Mode::Frozen {
                frame: text_frame,
                size,
                drag: Some((rect.origin, rect.bottom_right())),
                crop: Some(crop),
            };
            b.focus(w, cx);
            cx.notify();
        });
        settle(cx);
        cx.simulate_keystrokes("r e w o r d enter");
        settle(cx);
        ack(
            ActResult::Done {
                created: None,
                draft_rev: None,
            },
            cx,
        );
        assert!(maximised(&shell, cx));
        assert!(!cx.update(|w, _| composer.is_focused(w)));
        browser.read_with(cx, |b, _| assert!(matches!(b.mode, Mode::Live)));
        assert_eq!(
            live_toasts(cx)
                .iter()
                .map(|(_, t)| t.as_str())
                .collect::<Vec<_>>(),
            vec![format!("Sent note to {agent_name}")]
        );

        // 4. Notes kept in the tray ("Add note") and sent from the tray
        // while maximised stay maximised and report the count.
        freeze_pane(&browser, cx);
        mark(&browser, (10., 10.), (120., 60.), cx);
        cx.simulate_keystrokes("o n e");
        cx.simulate_keystrokes(chasm_editor::secondary!("enter"));
        mark(&browser, (200., 100.), (320., 160.), cx);
        cx.simulate_keystrokes("t w o");
        cx.simulate_keystrokes(chasm_editor::secondary!("enter"));
        cx.simulate_keystrokes("escape");
        browser.read_with(cx, |b, _| {
            assert!(matches!(b.mode, Mode::Live));
            assert_eq!(b.notes.notes.len(), 2);
        });
        browser.update_in(cx, |b, w, cx| b.show_notes(w, cx));
        settle(cx);
        cx.simulate_keystrokes(chasm_editor::secondary!("enter"));
        settle(cx);
        ack(
            ActResult::Done {
                created: None,
                draft_rev: None,
            },
            cx,
        );
        assert!(maximised(&shell, cx));
        assert!(!cx.update(|w, _| composer.is_focused(w)));
        browser.read_with(cx, |b, _| {
            assert!(matches!(b.mode, Mode::Live));
            assert!(b.notes.notes.is_empty());
        });
        let toasts = live_toasts(cx);
        let (toast_id, _) = toasts
            .iter()
            .find(|(_, text)| text == &format!("Sent 2 notes to {agent_name}"))
            .expect("multi-note toast");

        // 5. Taking the toast's Open chat action returns to the chat and focuses it.
        shell.update(cx, |s, cx| s.take_toast_action(*toast_id, cx));
        settle(cx);
        assert!(!maximised(&shell, cx));
        assert!(cx.update(|w, _| composer.is_focused(w)));

        // 6. Beside its chat (not maximised), sending stays quiet (no toast).
        let before = live_toasts(cx).len();
        freeze_pane(&browser, cx);
        mark(&browser, (10., 10.), (120., 60.), cx);
        cx.simulate_keystrokes("b e s i d e");
        cx.simulate_keystrokes(chasm_editor::secondary!("enter"));
        settle(cx);
        ack(
            ActResult::Done {
                created: None,
                draft_rev: None,
            },
            cx,
        );
        assert!(!maximised(&shell, cx));
        assert_eq!(live_toasts(cx).len(), before);
    }

    fn web_job(pid: i32, path: &str, ports: &[u16]) -> chasm_protocol::Job {
        let mut job = crate::fixtures::job(
            chasm_protocol::JobOwner::Stray {},
            chasm_protocol::JobRole::Command {},
            pid,
            1,
        );
        job.worktree = Some(WorktreeRef {
            project: ProjectId("p".into()),
            path: path.into(),
        });
        job.ports = (ports.iter())
            .map(|&port| chasm_protocol::Port {
                port,
                web: Some(true),
                named_url: None,
            })
            .collect();
        job
    }

    fn set_jobs(jobs: Vec<chasm_protocol::Job>, cx: &mut VisualTestContext) {
        cx.update(|_, cx| {
            let host = crate::hosts::HostId::Local;
            let latest = crate::resources::Latest {
                jobs: Some(std::rc::Rc::new(crate::fixtures::jobs_snapshot(jobs, None))),
                ..crate::resources::Latest::for_host(&host, cx)
                    .cloned()
                    .unwrap_or_default()
            };
            crate::resources::Latest::set_for_host(&host, latest, cx);
        });
    }

    /// Opening a browser with no page opens the sole web server in the
    /// chat's worktree with the keyboard in the page; with none or several,
    /// the start page opens with the address focused. Reopening an empty
    /// start page after a server starts opens it too, while an existing
    /// page stays put.
    #[gpui::test]
    fn opening_browser_loads_the_sole_server_in_the_worktree(cx: &mut TestAppContext) {
        let (shell, mut window_cx) = mount(cx);
        let cx = &mut window_cx;
        cx.update(|_, cx| crate::shell::init(cx));
        let worktree = WorktreeRef {
            project: ProjectId("p".into()),
            path: "/w/0".into(),
        };
        let mut layout = WorktreeLayout::new(worktree.clone(), LayoutRev(1));
        layout.windows.push(chasm_protocol::layout::Window {
            id: id(50),
            name: None,
            root: Node::Split {
                divider: id(99),
                axis: chasm_protocol::layout::Axis::LeftRight,
                ratio: chasm_protocol::layout::Ratio::HALF,
                first: Box::new(Node::leaf(id(1), Binding::Agent { session: id(0) })),
                second: Box::new(Node::leaf(id(2), Binding::Terminal { terminal: id(10) })),
            },
            selected: id(1),
            zoomed: false,
        });
        layout.active = Some(id(50));
        let layout = vec![
            Row::WorktreeLayout(layout),
            Row::WorkspaceSelection(WorkspaceSelection {
                rev: LayoutRev(1),
                worktree: Some(worktree.clone()),
            }),
        ];
        let hub = cx.update(|_, cx| SyncHub::global(cx));
        let index = hub.read_with(cx, |hub, _| hub.handle(&Topic::Index {}).unwrap());
        let workspace = workspace_events(cx, 0, layout);
        let mut index_rows = rows(1, 0);
        for row in &mut index_rows {
            if let Row::Session(s) = row {
                s.worktree = Some(worktree.clone());
            }
        }
        hub.update(cx, |hub, cx| {
            hub.apply_events(index_events(index, true, 0, index_rows), cx);
            hub.apply_events(workspace, cx);
        });
        cx.run_until_parked_with_frame();
        serve_chats(cx);
        let agent: SessionId = id(0);

        // No server: start page with the address field focused.
        run(&shell, prefix::Cmd::ToggleBrowser, cx);
        let browser = shell.read_with(cx, |s, _| s.browsers[&agent].clone());
        browser.read_with(cx, |b, _| {
            assert!(matches!(b.mode, Mode::Address));
            assert_eq!(b.page, None);
        });
        assert!(cx.update(|w, cx| browser.read(cx).address.focus_handle(cx).is_focused(w)));

        // Hiding, then starting a sole server in this worktree (plus one
        // in another worktree): reopening opens this worktree's server
        // with the keyboard in the page.
        run(&shell, prefix::Cmd::ToggleBrowser, cx);
        assert!(!shell.read_with(cx, |s, cx| s.browser_open(agent, cx)));
        set_jobs(
            vec![
                web_job(100, "/w/0", &[4387]),
                web_job(101, "/w/other", &[8000]),
            ],
            cx,
        );
        run(&shell, prefix::Cmd::ToggleBrowser, cx);
        assert!(shell.read_with(cx, |s, cx| s.browser_open(agent, cx)));
        browser.read_with(cx, |b, _| {
            assert!(matches!(b.mode, Mode::Live));
            assert_eq!(b.page.as_deref(), Some("localhost:4387"));
        });
        assert!(has_keys(&shell, cx));
        assert!(!cx.update(|w, cx| browser.read(cx).address.focus_handle(cx).is_focused(w)));

        // Hiding and reopening keeps the existing page even when another
        // server starts in the worktree.
        run(&shell, prefix::Cmd::ToggleBrowser, cx);
        assert!(!shell.read_with(cx, |s, cx| s.browser_open(agent, cx)));
        set_jobs(
            vec![web_job(100, "/w/0", &[4387]), web_job(102, "/w/0", &[5173])],
            cx,
        );
        run(&shell, prefix::Cmd::ToggleBrowser, cx);
        browser.read_with(cx, |b, _| {
            assert!(matches!(b.mode, Mode::Live));
            assert_eq!(b.page.as_deref(), Some("localhost:4387"));
        });

        // Closing the browser and opening again with two servers keeps the
        // start page with the address field focused.
        shell.update(cx, |s, cx| s.close_shown_browser(cx));
        settle(cx);
        assert!(shell.read_with(cx, |s, _| s.browsers.is_empty()));
        run(&shell, prefix::Cmd::ToggleBrowser, cx);
        let browser = shell.read_with(cx, |s, _| s.browsers[&agent].clone());
        browser.read_with(cx, |b, _| {
            assert!(matches!(b.mode, Mode::Address));
            assert_eq!(b.page, None);
        });
        assert!(cx.update(|w, cx| browser.read(cx).address.focus_handle(cx).is_focused(w)));

        // Closing, selecting the terminal beside the chat, and toggling
        // with one server opens and hides the chat's browser from there.
        shell.update(cx, |s, cx| s.close_shown_browser(cx));
        settle(cx);
        set_jobs(vec![web_job(100, "/w/0", &[4387])], cx);
        shell.update(cx, |s, cx| {
            if let Some(place) = &mut s.place {
                place.pane = id(2);
                place.shows = Selection::Terminal(id(10));
            }
            s.browser_owner = None;
            cx.notify();
        });
        settle(cx);
        run(&shell, prefix::Cmd::ToggleBrowser, cx);
        assert_eq!(
            shell.read_with(cx, |s, cx| s.browser_shown_for(cx)),
            Some(agent)
        );
        shell.read_with(cx, |s, cx| {
            let b = s.browsers[&agent].read(cx);
            assert!(matches!(b.mode, Mode::Live));
            assert_eq!(b.page.as_deref(), Some("localhost:4387"));
        });
        run(&shell, prefix::Cmd::ToggleBrowser, cx);
        assert_eq!(shell.read_with(cx, |s, cx| s.browser_shown_for(cx)), None);
    }

    /// `toggle-zoom` expands whatever has the keyboard (browser, device,
    /// changes panel, or a split pane), or the panel open beside a
    /// single-pane tab, and puts back whatever is already expanded while
    /// keeping the keyboard where it is.
    #[gpui::test]
    fn toggle_zoom_chooses_target_and_puts_it_back(cx: &mut TestAppContext) {
        let (shell, browser, mut cx) = shown(cx);
        let cx = &mut cx;
        load(&browser, cx);
        cx.update(|_, cx| crate::keymap::apply(&crate::keymap::Keymap::default(), cx));

        let zoom_key = chasm_editor::by_platform!("shift-cmd-enter", "ctrl-shift-enter");
        let sidebar_focus = shell.read_with(cx, |s, _| s.focus.clone());

        // Single-pane (loose) chat with browser open: from the chat,
        // `toggle-zoom` expands the browser.
        assert_eq!(
            shell.read_with(cx, |s, cx| s.blocked(prefix::Cmd::ToggleZoom, cx)),
            None
        );
        assert!(shell.read_with(cx, |s, cx| s.prefix_here(cx).zooms));
        focus_composer(&shell, cx);
        assert!(!has_keys(&shell, cx));
        run(&shell, prefix::Cmd::ToggleZoom, cx);
        assert!(maximised(&shell, cx));
        assert!(has_keys(&shell, cx));
        // While maximised, the prefix card and palette both treat zoom as
        // available to put it back.
        assert!(shell.read_with(cx, |s, cx| s.prefix_here(cx).zooms));
        let palette_title = shell.read_with(cx, |s, cx| {
            let origin = s.palette_origin(false, cx);
            s.palette_items(&origin, cx)
                .into_iter()
                .find(|i| i.name == "toggle-zoom")
                .map(|i| (i.title, i.blocked))
        });
        assert_eq!(palette_title, Some(("Unzoom".to_owned(), None)));

        // Pressing the shortcut key from the browser puts it back and
        // keeps the keyboard in the browser.
        cx.simulate_keystrokes(zoom_key);
        settle(cx);
        assert!(!maximised(&shell, cx));
        assert!(has_keys(&shell, cx));

        // Pressing the shortcut key from the browser page expands it again.
        cx.simulate_keystrokes(zoom_key);
        settle(cx);
        assert!(maximised(&shell, cx));
        assert!(has_keys(&shell, cx));

        // Moving the keyboard elsewhere while maximised, `toggle-zoom`
        // still puts it back and leaves the keyboard where it was.
        cx.update(|w, cx| w.focus(&sidebar_focus, cx));
        settle(cx);
        run(&shell, prefix::Cmd::ToggleZoom, cx);
        assert!(!maximised(&shell, cx));
        assert!(cx.update(|w, _| sidebar_focus.is_focused(w)));

        // Closing the browser leaves one pane and no panel: blocked.
        run(&shell, prefix::Cmd::ToggleBrowser, cx);
        assert!(
            shell
                .read_with(cx, |s, cx| s.blocked(prefix::Cmd::ToggleZoom, cx))
                .is_some()
        );
        assert!(!shell.read_with(cx, |s, cx| s.prefix_here(cx).zooms));

        // Opening the changes panel beside the single pane: `toggle-zoom`
        // expands it from the chat, and puts it back keeping focus in it.
        run(&shell, prefix::Cmd::ToggleChanges, cx);
        focus_composer(&shell, cx);
        run(&shell, prefix::Cmd::ToggleZoom, cx);
        assert!(shell.read_with(cx, |s, _| s.changes_maximised()));
        assert!(cx.update(|w, cx| shell.read(cx).panel_has_keys(w, cx)));
        run(&shell, prefix::Cmd::ToggleZoom, cx);
        assert!(!shell.read_with(cx, |s, _| s.changes_maximised()));
        assert!(cx.update(|w, cx| shell.read(cx).panel_has_keys(w, cx)));
        run(&shell, prefix::Cmd::ToggleChanges, cx);

        // Device beside the single pane: `toggle-zoom` expands it and puts
        // it back keeping focus in the device.
        shell
            .update_in(cx, |s, w, cx| s.drive_device(&["booting", "it"], w, cx))
            .unwrap();
        settle(cx);
        focus_composer(&shell, cx);
        run(&shell, prefix::Cmd::ToggleZoom, cx);
        assert!(maximised(&shell, cx));
        assert!(cx.update(|w, cx| shell.read(cx).device_has_keys(w, cx)));
        run(&shell, prefix::Cmd::ToggleZoom, cx);
        assert!(!maximised(&shell, cx));
        assert!(cx.update(|w, cx| shell.read(cx).device_has_keys(w, cx)));
    }

    /// In a split tab with a panel open beside it, `toggle-zoom` expands
    /// the panel when it has the keyboard and zooms the pane otherwise;
    /// once a pane is zoomed, `toggle-zoom` unzooms it even from the panel.
    #[gpui::test]
    fn toggle_zoom_in_split_tab_with_panel(cx: &mut TestAppContext) {
        let (shell, mut window_cx) = mount(cx);
        let cx = &mut window_cx;
        cx.update(|_, cx| crate::shell::init(cx));
        let worktree = WorktreeRef {
            project: ProjectId("p".into()),
            path: "/w/0".into(),
        };
        let mut layout = WorktreeLayout::new(worktree.clone(), LayoutRev(1));
        layout.windows.push(chasm_protocol::layout::Window {
            id: id(50),
            name: None,
            root: Node::Split {
                divider: id(99),
                axis: chasm_protocol::layout::Axis::LeftRight,
                ratio: chasm_protocol::layout::Ratio::HALF,
                first: Box::new(Node::leaf(id(1), Binding::Agent { session: id(0) })),
                second: Box::new(Node::leaf(id(2), Binding::Terminal { terminal: id(10) })),
            },
            selected: id(1),
            zoomed: false,
        });
        layout.active = Some(id(50));
        let layout_rows = vec![
            Row::WorktreeLayout(layout),
            Row::WorkspaceSelection(WorkspaceSelection {
                rev: LayoutRev(1),
                worktree: Some(worktree.clone()),
            }),
        ];
        let hub = cx.update(|_, cx| SyncHub::global(cx));
        let index = hub.read_with(cx, |hub, _| hub.handle(&Topic::Index {}).unwrap());
        let workspace = workspace_events(cx, 0, layout_rows);
        let mut index_rows = rows(1, 0);
        for row in &mut index_rows {
            if let Row::Session(s) = row {
                s.worktree = Some(worktree.clone());
            }
        }
        hub.update(cx, |hub, cx| {
            hub.apply_events(index_events(index, true, 0, index_rows), cx);
            hub.apply_events(workspace, cx);
        });
        cx.run_until_parked_with_frame();
        serve_chats(cx);

        let last_zoom = |cx: &mut VisualTestContext| {
            hub.read_with(cx, |h, _| {
                h.acted().iter().rev().find_map(|(_, a)| match a {
                    chasm_protocol::Action::Layout(LayoutAction::SetZoom { zoomed, .. }) => {
                        Some(*zoomed)
                    }
                    _ => None,
                })
            })
        };

        // Open browser beside the split tab; keyboard is in the browser,
        // so `toggle-zoom` expands the browser, not the pane.
        run(&shell, prefix::Cmd::ToggleBrowser, cx);
        assert!(has_keys(&shell, cx));
        run(&shell, prefix::Cmd::ToggleZoom, cx);
        assert!(maximised(&shell, cx));
        assert_eq!(last_zoom(cx), None);

        // Put the browser back; focus stays in the browser.
        run(&shell, prefix::Cmd::ToggleZoom, cx);
        assert!(!maximised(&shell, cx));
        assert!(has_keys(&shell, cx));

        // Move focus to the chat pane: `toggle-zoom` zooms the pane while
        // the browser stays open beside it.
        focus_composer(&shell, cx);
        run(&shell, prefix::Cmd::ToggleZoom, cx);
        assert!(!maximised(&shell, cx));
        assert_eq!(last_zoom(cx), Some(true));

        let ws_handle = hub.read_with(cx, |hub, _| hub.handle(&Topic::Workspace {}).unwrap());
        let set_zoomed = |zoomed: bool, seq: u64, cx: &mut VisualTestContext| {
            let mut layout = WorktreeLayout::new(worktree.clone(), LayoutRev(seq + 1));
            layout.windows.push(chasm_protocol::layout::Window {
                id: id(50),
                name: None,
                root: Node::Split {
                    divider: id(99),
                    axis: chasm_protocol::layout::Axis::LeftRight,
                    ratio: chasm_protocol::layout::Ratio::HALF,
                    first: Box::new(Node::leaf(id(1), Binding::Agent { session: id(0) })),
                    second: Box::new(Node::leaf(id(2), Binding::Terminal { terminal: id(10) })),
                },
                selected: id(1),
                zoomed,
            });
            layout.active = Some(id(50));
            let ack = hub.read_with(cx, |h, _| {
                h.acted()
                    .last()
                    .map(|(action_id, _)| chasm_client::Event::Ack {
                        action_id: *action_id,
                        result: chasm_protocol::ActResult::Done {
                            created: None,
                            draft_rev: None,
                        },
                    })
            });
            let event = chasm_client::Event::Topic {
                handle: ws_handle,
                msg: chasm_protocol::ServerMsg::Delta {
                    sub: chasm_protocol::SubId(2),
                    seq,
                    ops: vec![chasm_protocol::Op::Upsert(Box::new(Row::WorktreeLayout(
                        layout,
                    )))],
                },
            };
            let mut events = Vec::new();
            if let Some(ack) = ack {
                events.push(ack);
            }
            events.push(event);
            hub.update(cx, |hub, cx| hub.apply_events(events, cx));
            settle(cx);
        };

        // Simulate chasmd applying the zoom, move focus to the browser,
        // and press `toggle-zoom`: it unzooms the pane and keeps focus in
        // the browser.
        set_zoomed(true, 1, cx);
        assert!(shell.read_with(cx, |s, _| s.tab_zoomed()));
        let browser = shell.read_with(cx, |s, _| s.browsers[&id(0)].clone());
        browser.update_in(cx, |b, w, cx| b.focus(w, cx));
        settle(cx);
        assert!(has_keys(&shell, cx));
        run(&shell, prefix::Cmd::ToggleZoom, cx);
        assert!(!maximised(&shell, cx));
        assert_eq!(last_zoom(cx), Some(false));
        assert!(has_keys(&shell, cx));

        // Reset zoom and open changes panel beside the split tab: from
        // changes it expands changes; from the chat it zooms the pane.
        set_zoomed(false, 2, cx);
        run(&shell, prefix::Cmd::ToggleChanges, cx);
        let changes_focus =
            shell.read_with(cx, |s, cx| s.shown_changes().unwrap().focus_handle(cx));
        cx.update(|w, cx| w.focus(&changes_focus, cx));
        settle(cx);
        run(&shell, prefix::Cmd::ToggleZoom, cx);
        assert!(shell.read_with(cx, |s, _| s.changes_maximised()));
        run(&shell, prefix::Cmd::ToggleZoom, cx);
        assert!(!shell.read_with(cx, |s, _| s.changes_maximised()));
        assert!(cx.update(|w, cx| shell.read(cx).panel_has_keys(w, cx)));

        focus_composer(&shell, cx);
        run(&shell, prefix::Cmd::ToggleZoom, cx);
        assert!(!shell.read_with(cx, |s, _| s.changes_maximised()));
        assert_eq!(last_zoom(cx), Some(true));
    }
}

#[gpui::test]
fn annotate_cursor_tracks_marking_and_controls(cx: &mut TestAppContext) {
    let owner: SessionId = format!("{:026}", 1).parse().unwrap();
    cx.update(|cx| {
        chasm_editor::init(cx);
        let _ = SyncHub::init_offline(cx);
        Actions::init(cx);
    });
    let (pane, mut cx) = cx.add_window_view(|w, cx| Browser::new(owner, w, cx));
    let cx = &mut cx;
    pane.update(cx, |b, cx| {
        b.mode = Mode::Live;
        b.loaded = true;
        b.page = Some("localhost:3000".into());
        cx.notify();
    });
    cx.run_until_parked_with_frame();

    let cursor = |cx: &mut gpui::VisualTestContext| {
        cx.read(|cx| {
            cx.debug_state()["windows"][0]["cursor_style"]
                .as_str()
                .map(str::to_owned)
        })
    };

    let bounds = pane.read_with(cx, |b, _| b.bounds.get());
    let over_page = bounds.origin + point(px(120.), px(120.));
    cx.simulate_mouse_move(over_page, None, Modifiers::none());
    assert_eq!(cursor(cx), None);

    // Turning on Annotate with the mouse still over the page switches to
    // crosshair at once, without waiting for another mouse move.
    let frame = Frame::new(
        300,
        200,
        vec![255; 300 * 200 * 4],
        br#"{"width":300,"height":200,"elements":[]}"#,
    )
    .unwrap();
    pane.update(cx, |b, cx| {
        b.mode = Mode::Frozen {
            frame,
            size: size(px(300.), px(200.)),
            drag: None,
            crop: None,
        };
        cx.notify();
    });
    cx.run_until_parked_with_frame();
    assert_eq!(cursor(cx).as_deref(), Some("Crosshair"));

    // Beside a frozen page smaller than the pane, a drag does nothing so the
    // cursor is not crosshair.
    if bounds.size.width > px(320.) {
        cx.simulate_mouse_move(
            bounds.origin + point(px(310.), px(50.)),
            None,
            Modifiers::none(),
        );
        assert_eq!(cursor(cx), None);
    }

    // Selecting an area opens the note card below it (20..120 x 20..80),
    // which keeps the default cursor while the page around it stays crosshair.
    cx.simulate_mouse_down(
        bounds.origin + point(px(20.), px(20.)),
        MouseButton::Left,
        Modifiers::none(),
    );
    cx.simulate_mouse_up(
        bounds.origin + point(px(120.), px(80.)),
        MouseButton::Left,
        Modifiers::none(),
    );
    cx.run_until_parked_with_frame();
    cx.simulate_mouse_move(
        bounds.origin + point(px(26.), px(94.)),
        None,
        Modifiers::none(),
    );
    assert_eq!(cursor(cx).as_deref(), Some("Arrow"));
    cx.simulate_mouse_move(
        bounds.origin + point(px(200.), px(50.)),
        None,
        Modifiers::none(),
    );
    assert_eq!(cursor(cx).as_deref(), Some("Crosshair"));

    // While sending, a drag cannot start and the cursor leaves crosshair.
    pane.update(cx, |b, cx| {
        b.delivery = Delivery::Encoding;
        cx.notify();
    });
    cx.run_until_parked_with_frame();
    assert_eq!(cursor(cx), None);

    // Leaving Annotate restores the live cursor without moving the mouse.
    pane.update(cx, |b, cx| {
        b.delivery = Delivery::Idle;
        b.resume(cx);
    });
    cx.run_until_parked_with_frame();
    assert_eq!(cursor(cx), None);
}

#[cfg(target_os = "linux")]
#[gpui::test]
fn hiding_offscreen_browser_releases_cached_gpu_frame(cx: &mut TestAppContext) {
    cx.update(|cx| {
        chasm_editor::init(cx);
        SyncHub::init_offline(cx);
    });
    let owner: SessionId = format!("{:026}", 1).parse().unwrap();
    let (pane, mut cx) = cx.add_window_view(|w, cx| Browser::new(owner, w, cx));
    let cx = &mut cx;
    let image = capture::page_image(64, 64, vec![255; 64 * 64 * 4]).unwrap();
    pane.update(cx, |b, cx| {
        b.mode = Mode::Live;
        b.page = Some("localhost:5173".into());
        *b.host.frame.borrow_mut() = Some((image.clone(), size(px(64.), px(64.))));
        cx.notify();
    });
    cx.run_until_parked_with_frame();
    assert!(cx.update(|w, _| w.has_image_atlas_entry(&image)));

    pane.update(cx, |b, cx| {
        b.over.set(Over::Whole);
        cx.notify();
    });
    cx.run_until_parked_with_frame();
    cx.run_until_parked();
    pane.read_with(cx, |b, _| assert!(b.host.frame.borrow().is_none()));
    assert!(!cx.update(|w, _| w.has_image_atlas_entry(&image)));
}

#[gpui::test]
fn find_bar_opens_updates_reloads_and_closes_in_browser(cx: &mut TestAppContext) {
    cx.update(|cx| {
        chasm_editor::init(cx);
        bind_keys(cx);
        SyncHub::init_offline(cx);
    });
    let owner: SessionId = format!("{:026}", 1).parse().unwrap();
    let (pane, mut cx) = cx.add_window_view(|w, cx| Browser::new(owner, w, cx));
    let cx = &mut cx;

    // On the start page (Mode::Address), Find does nothing.
    pane.update_in(cx, |b, w, cx| {
        w.focus(&b.focus, cx);
        b.open_find(w, cx);
    });
    pane.read_with(cx, |b, _| assert!(b.find.is_none()));

    // On a live page, Find opens the bar and focuses its query editor — also
    // when invoked while the address bar has focus.
    pane.update_in(cx, |b, w, cx| {
        b.mode = Mode::Live;
        b.page = Some("localhost:4377".into());
        b.loaded = true;
        b.focus_address(w, cx);
        b.open_find(w, cx);
    });
    cx.run_until_parked_with_frame();
    pane.read_with(cx, |b, cx| {
        let find = b.find.as_ref().expect("find bar open");
        assert!(find.count().is_none());
        assert_eq!(find.editor.read(cx).text(), "");
    });
    cx.update(|w, cx| {
        let editor = pane.read(cx).find.as_ref().unwrap().editor.clone();
        assert!(editor.focus_handle(cx).is_focused(w));
    });

    // Typing a query and receiving results updates the formatted count.
    cx.simulate_input("needle");
    pane.update(cx, |b, cx| {
        b.hear_found(
            find::Found {
                matched: true,
                current: Some(1),
                total: Some(5),
                capped: false,
            },
            cx,
        );
    });
    pane.read_with(cx, |b, _| {
        assert_eq!(
            b.find.as_ref().unwrap().count(),
            Some(("2/5".to_owned(), false))
        );
    });

    // No matches reports "No matches" in error tone.
    pane.update(cx, |b, cx| {
        b.hear_found(
            find::Found {
                matched: false,
                current: None,
                total: Some(0),
                capped: false,
            },
            cx,
        );
    });
    pane.read_with(cx, |b, _| {
        assert_eq!(
            b.find.as_ref().unwrap().count(),
            Some(("No matches".to_owned(), true))
        );
    });

    // Linux-style result (total without current index, and capped total).
    pane.update(cx, |b, cx| {
        b.hear_found(
            find::Found {
                matched: true,
                current: None,
                total: Some(1000),
                capped: true,
            },
            cx,
        );
    });
    pane.read_with(cx, |b, _| {
        assert_eq!(
            b.find.as_ref().unwrap().count(),
            Some(("1000+".to_owned(), false))
        );
    });

    // Navigating / reloading clears the stale count while keeping the bar open
    // and its query intact.
    pane.update_in(cx, |b, w, cx| {
        b.hear(super::Event::Status(Some(LOADING.into())), w, cx);
    });
    pane.read_with(cx, |b, _| {
        let find = b.find.as_ref().expect("find bar stays open during load");
        assert_eq!(find.query, "needle");
        assert!(find.count().is_none());
    });

    // Esc closes the find bar and returns focus to the browser pane.
    cx.simulate_keystrokes("escape");
    cx.run_until_parked_with_frame();
    pane.read_with(cx, |b, _| assert!(b.find.is_none()));
    cx.update(|w, cx| {
        assert!(pane.read(cx).focus.contains_focused(w, cx));
    });
}

#[gpui::test]
fn note_card_enter_sends_shift_enter_adds_newline_and_ime_does_not_send(cx: &mut TestAppContext) {
    use gpui::EntityInputHandler as _;

    let home = tempfile::tempdir().unwrap();
    let owner: SessionId = format!("{:026}", 41).parse().unwrap();
    let (pane, _hub, mut cx) = frozen_pane(owner, home.path(), cx);
    let cx = &mut cx;

    mark(&pane, (10., 10.), (160., 80.), cx);
    cx.simulate_keystrokes("f i r s t shift-enter s e c o n d");
    pane.read_with(cx, |b, cx| {
        assert_eq!(b.editor.read(cx).text(), "first\nsecond");
        assert_eq!(Actions::global(cx).read(cx).prompts.all(owner).count(), 0);
    });

    // An Enter while an IME composition is active must neither send nor add a newline.
    let editor = pane.read_with(cx, |b, _| b.editor.clone());
    cx.update(|window, cx| {
        editor.update(cx, |e, cx| {
            e.replace_and_mark_text_in_range(None, "日", Some(1..1), window, cx);
        });
    });
    cx.run_until_parked_with_frame();
    cx.simulate_keystrokes("enter");
    cx.run_until_parked_with_frame();
    pane.read_with(cx, |b, cx| {
        assert!(b.editor.read(cx).is_composing());
        assert_eq!(b.editor.read(cx).text(), "first\nsecond日");
        assert_eq!(Actions::global(cx).read(cx).prompts.all(owner).count(), 0);
    });

    // Once committed, Enter sends the note.
    cx.update(|window, cx| {
        editor.update(cx, |e, cx| {
            e.replace_text_in_range(None, "日", window, cx);
        });
    });
    cx.run_until_parked_with_frame();
    cx.simulate_keystrokes("enter");
    cx.run_until_parked_with_frame();
    pane.read_with(cx, |b, cx| {
        let prompts: Vec<_> = Actions::global(cx).read(cx).prompts.all(owner).collect();
        assert_eq!(prompts.len(), 1, "{:?}", b.error);
        assert_eq!(prompts[0].text, "first\nsecond日");
    });
}

#[gpui::test]
fn note_card_and_tray_steer_or_queue_by_agent_status(cx: &mut TestAppContext) {
    let home = tempfile::tempdir().unwrap();
    let owner: SessionId = format!("{:026}", 42).parse().unwrap();
    let (pane, hub, mut cx) = frozen_pane(owner, home.path(), cx);
    let cx = &mut cx;

    let ack = |action_id: ActionId, cx: &mut gpui::VisualTestContext| {
        hub.update(cx, |h, cx| {
            h.apply_events(
                vec![Event::Ack {
                    action_id,
                    result: ActResult::Done {
                        created: None,
                        draft_rev: None,
                    },
                }],
                cx,
            )
        });
        cx.run_until_parked_with_frame();
    };
    let latest = |cx: &mut gpui::VisualTestContext| -> (ActionId, String, SendMode) {
        cx.read(|cx| {
            let prompt = Actions::global(cx)
                .read(cx)
                .prompts
                .all(owner)
                .last()
                .unwrap();
            (prompt.id, prompt.text.clone(), prompt.mode)
        })
    };

    // While working: Enter steers, Alt+Enter queues, Cmd/Ctrl+Enter adds to tray.
    pane.update(cx, |b, cx| {
        b.working = true;
        cx.notify();
    });
    mark(&pane, (10., 10.), (160., 80.), cx);
    cx.simulate_keystrokes("s t e e r m e enter");
    cx.run_until_parked_with_frame();
    let (id, text, mode) = latest(cx);
    assert_eq!((text.as_str(), mode), ("steerme", SendMode::Steer));
    ack(id, cx);

    freeze_pane(&pane, cx);
    mark(&pane, (10., 10.), (160., 80.), cx);
    cx.simulate_keystrokes("q u e u e m e alt-enter");
    cx.run_until_parked_with_frame();
    let (id, text, mode) = latest(cx);
    assert_eq!((text.as_str(), mode), ("queueme", SendMode::Queue));
    ack(id, cx);

    // Tray while working: Enter edits, Cmd/Ctrl+Enter steers, Alt+Enter queues.
    freeze_pane(&pane, cx);
    mark(&pane, (10., 10.), (160., 80.), cx);
    cx.simulate_keystrokes("k e p t");
    cx.simulate_keystrokes(chasm_editor::secondary!("enter"));
    cx.simulate_keystrokes("escape");
    pane.update_in(cx, |b, w, cx| b.show_notes(w, cx));
    cx.run_until_parked_with_frame();
    cx.simulate_keystrokes("enter");
    pane.read_with(cx, |b, _| assert!(b.notes.editing.is_some()));
    cx.simulate_keystrokes("escape");
    cx.simulate_keystrokes("alt-enter");
    cx.run_until_parked_with_frame();
    let (id, text, mode) = latest(cx);
    assert_eq!((text.as_str(), mode), ("kept", SendMode::Queue));
    ack(id, cx);

    freeze_pane(&pane, cx);
    mark(&pane, (10., 10.), (160., 80.), cx);
    cx.simulate_keystrokes("k e p t 2");
    cx.simulate_keystrokes(chasm_editor::secondary!("enter"));
    cx.simulate_keystrokes("escape");
    pane.update_in(cx, |b, w, cx| b.show_notes(w, cx));
    cx.run_until_parked_with_frame();
    cx.simulate_keystrokes(chasm_editor::secondary!("enter"));
    cx.run_until_parked_with_frame();
    let (id, text, mode) = latest(cx);
    assert_eq!((text.as_str(), mode), ("kept2", SendMode::Steer));
    ack(id, cx);

    // Going idle while the card is open sends as Queue (normal prompt) on both Enter and Alt+Enter.
    freeze_pane(&pane, cx);
    mark(&pane, (10., 10.), (160., 80.), cx);
    pane.update(cx, |b, cx| {
        b.working = false;
        cx.notify();
    });
    cx.simulate_keystrokes("i d l e 1 enter");
    cx.run_until_parked_with_frame();
    let (id, text, mode) = latest(cx);
    assert_eq!((text.as_str(), mode), ("idle1", SendMode::Queue));
    ack(id, cx);

    freeze_pane(&pane, cx);
    mark(&pane, (10., 10.), (160., 80.), cx);
    cx.simulate_keystrokes("i d l e 2 alt-enter");
    cx.run_until_parked_with_frame();
    let (id, text, mode) = latest(cx);
    assert_eq!((text.as_str(), mode), ("idle2", SendMode::Queue));
    ack(id, cx);
}

#[gpui::test]
fn open_external_follows_current_page_and_ignores_unusable_urls(cx: &mut TestAppContext) {
    let owner: SessionId = format!("{:026}", 1).parse().unwrap();
    cx.update(|cx| {
        chasm_editor::init(cx);
        bind_keys(cx);
        SyncHub::init_offline(cx);
    });
    let (pane, mut cx) = cx.add_window_view(|w, cx| Browser::new(owner, w, cx));
    let cx = &mut cx;
    cx.run_until_parked_with_frame();

    // No page open in Mode::Address: no external URL and no button.
    assert_eq!(pane.read_with(cx, |b, _| b.external_url()), None);
    assert!(cx.debug_bounds("browser-open-external").is_none());

    // Load a local page and click the toolbar button.
    pane.update(cx, |b, cx| assert!(b.navigate("localhost:5173/start", cx)));
    cx.run_until_parked_with_frame();
    let bounds = cx
        .debug_bounds("browser-open-external")
        .expect("open-external button shown in Mode::Live");
    cx.simulate_click(bounds.center(), Modifiers::none());
    cx.run_until_parked_with_frame();
    assert_eq!(
        cx.platform().opened_url().as_deref(),
        Some("http://localhost:5173/start")
    );

    // Follow navigation inside the page.
    pane.update(cx, |b, cx| {
        b.now_at("localhost:5173/guild/123?tab=2#top".into(), cx);
        cx.notify();
    });
    cx.run_until_parked_with_frame();
    let bounds = cx.debug_bounds("browser-open-external").unwrap();
    cx.simulate_click(bounds.center(), Modifiers::none());
    cx.run_until_parked_with_frame();
    assert_eq!(
        cx.platform().opened_url().as_deref(),
        Some("http://localhost:5173/guild/123?tab=2#top")
    );

    // Non-web or missing URLs make the button unusable.
    for unusable in [Some("file:///etc/passwd"), None] {
        pane.update(cx, |b, cx| {
            b.page = unusable.map(str::to_owned);
            cx.notify();
        });
        cx.run_until_parked_with_frame();
        assert_eq!(pane.read_with(cx, |b, _| b.external_url()), None);
        let bounds = cx.debug_bounds("browser-open-external").unwrap();
        cx.simulate_click(bounds.center(), Modifiers::none());
        cx.run_until_parked_with_frame();
        assert_eq!(
            cx.platform().opened_url().as_deref(),
            Some("http://localhost:5173/guild/123?tab=2#top")
        );
    }
}
