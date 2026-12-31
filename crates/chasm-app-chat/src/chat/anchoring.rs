//! Rows that change or arrive leave the row at the top of the viewport
//! where it was, unless the reader is at the bottom.

use chasm_model::{ItemId, ItemStatus, ScopeId};
use chasm_protocol::TimelineRow;
use gpui::{Entity, Focusable as _, ListOffset, Pixels, TestAppContext, VisualTestContext, px};

use super::find::tests::{frames, prompt, serve};
use super::model::RowKey;
use super::tests::{live, mount_split, reply, serve_live, session};
use super::{ChatView, timeline};
use crate::sync::SyncHub;

fn activate(cx: &mut VisualTestContext) {
    cx.update(|window, _| window.activate_window());
    frames(cx);
}

#[gpui::test]
fn opening_an_unread_turn_waits_for_the_timeline_and_marks_only_the_reply(cx: &mut TestAppContext) {
    let (chats, mut cx) = mount_split(cx);
    let cx = &mut cx;
    let chat = &chats[0];
    chat.update(cx, |c, _| c.resume_transcript(None, true));
    let turn = chasm_model::TurnId {
        run: chasm_model::RunSeq(1),
        n: 2,
    };
    let mut snapshot = live(1, "");
    snapshot.state.last_turn = Some(turn);
    serve_live(cx, vec![(1, snapshot)], 0);
    activate(cx);
    let mut rows = turns(0, 2);
    for row in &mut rows[2..] {
        row.item.turn = Some(turn);
    }
    serve(cx, rows, None);
    frames(cx);
    chat.read_with(cx, |c, _| {
        assert_eq!(
            c.rows[c.away.row.unwrap()].key,
            RowKey::Item(ScopeId::Main {}, ItemId::user("i3"))
        );
    });
}

#[gpui::test]
fn returning_to_a_long_reply_keeps_following_until_jump(cx: &mut TestAppContext) {
    let (chats, mut cx) = mount_split(cx);
    let cx = &mut cx;
    serve_live(cx, (1..=3).map(|n| (n, live(1, ""))).collect(), 0);
    for n in 2..=3 {
        super::tests::serve_timeline(cx, n, Vec::new());
    }
    serve(cx, turns(0, 3), None);
    let chat = &chats[0];
    activate(cx);
    let boundary = |cx: &mut VisualTestContext| chat.read_with(cx, |c, _| c.away.row);
    cx.deactivate_window();
    frames(cx);
    activate(cx);
    assert_eq!(boundary(cx), None);
    upsert(cx, turns(3, 4), 8, 1);
    assert_eq!(boundary(cx), None);
    cx.deactivate_window();
    frames(cx);
    upsert(
        cx,
        vec![reply(8, &rich(4, "").repeat(40), ItemStatus::Complete)],
        9,
        2,
    );
    assert_eq!(boundary(cx), None);
    activate(cx);
    let ix = boundary(cx).unwrap();
    assert!(chat.read_with(cx, |c, _| c.list.is_following_tail()));
    let pill = cx.debug_bounds("new-messages").unwrap();
    cx.simulate_click(pill.center(), gpui::Modifiers::none());
    frames(cx);
    assert!(cx.debug_bounds("new-divider").is_some());
    assert!(cx.debug_bounds("new-messages").is_none());
    assert_eq!(
        chat.read_with(cx, |c, _| c.list.logical_scroll_top().item_ix),
        ix
    );
    cx.deactivate_window();
    frames(cx);
    activate(cx);
    assert_eq!(boundary(cx), Some(ix));
    cx.update(|window, cx| {
        let focus = chat.read(cx).editor.read(cx).focus_handle(cx);
        window.focus(&focus, cx);
    });
    frames(cx);
    cx.simulate_input("hello");
    cx.simulate_keystrokes("enter");
    frames(cx);
    assert_eq!(super::tests::sent(cx), 1);
    assert_eq!(boundary(cx), None);
}

/// A reply of a paragraph opening with `lead`, a list and a code block.
fn rich(t: u64, lead: &str) -> String {
    format!(
        "Turn {t}: {lead}the change touches the middleware.\n\n\
         - the limiter keys on the API key\n- unkeyed clients on their address\n\n\
         ```rust\nfn limit() -> u32 {{\n    120\n}}\n```",
    )
}

fn turns(from: u64, to: u64) -> Vec<TimelineRow> {
    (from..to)
        .flat_map(|t| {
            [
                prompt(t * 2, &format!("Question {t}")),
                reply(t * 2 + 1, &rich(t, ""), ItemStatus::Complete),
            ]
        })
        .collect()
}

/// chasmd's delta `seq` upserting `rows` into the first chat's main scope,
/// which then holds `len` items.
fn upsert(cx: &mut VisualTestContext, rows: Vec<TimelineRow>, len: u64, seq: u64) {
    use chasm_client::Event;
    use chasm_protocol::{Op, Row, ServerMsg, SubId};
    let hub = cx.update(|_, cx| SyncHub::global(cx));
    let handle = hub.read_with(cx, |hub, _| {
        hub.handle(&timeline(session(1), ScopeId::Main {})).unwrap()
    });
    let mut ops: Vec<_> = rows
        .into_iter()
        .map(|r| Op::Upsert(Box::new(Row::Item(r))))
        .collect();
    ops.push(Op::Len { len });
    let msg = ServerMsg::Delta {
        sub: SubId(201),
        seq,
        ops,
    };
    hub.update(cx, |hub, cx| {
        hub.apply_events(vec![Event::Topic { handle, msg }], cx)
    });
    frames(cx);
}

/// A chat on a 30-turn transcript, scrolled 17 px into the first row of
/// turn 20's reply.
fn scrolled_up(cx: &mut TestAppContext) -> (Entity<ChatView>, VisualTestContext) {
    let (chats, mut window_cx) = mount_split(cx);
    let cx = &mut window_cx;
    serve_live(cx, vec![(1, live(0, ""))], 0);
    serve(cx, turns(0, 30), None);
    let chat = chats[0].clone();
    chat.read_with(cx, |c, _| {
        let key = RowKey::Item(ScopeId::Main {}, ItemId::user("i41"));
        c.list.scroll_to(ListOffset {
            item_ix: c.rows.iter().position(|r| r.key == key).unwrap(),
            offset_in_item: px(17.),
        });
    });
    cx.update(|window, _| window.refresh());
    frames(cx);
    (chat, window_cx)
}

/// The row at the scroll top, how far into it, and its height.
fn top(chat: &Entity<ChatView>, cx: &mut VisualTestContext) -> (RowKey, Pixels, Pixels) {
    chat.read_with(cx, |c, _| {
        let top = c.list.logical_scroll_top();
        let height = c.list.bounds_for_item(top.item_ix).unwrap().size.height;
        (c.rows[top.item_ix].key.clone(), top.offset_in_item, height)
    })
}

/// The top row grows, and the replies above and below it gain rows.
#[gpui::test]
fn late_heights_leave_the_top_row_in_place(cx: &mut TestAppContext) {
    let (chat, mut cx) = scrolled_up(cx);
    let cx = &mut cx;
    let before = top(&chat, cx);
    let lead = "a sentence long enough to wrap the paragraph, and another after \
                it that wraps it onto a third line at least, and a third to be sure. ";
    let grown = [19, 20, 21].map(|t| {
        let text = format!("{}\n\nA later paragraph.", rich(t, lead));
        let mut row = reply(t * 2 + 1, &text, ItemStatus::Complete);
        row.rev.n = 2;
        row
    });
    upsert(cx, grown.into(), 60, 1);
    let after = top(&chat, cx);
    assert_eq!((&after.0, after.1), (&before.0, before.1));
    assert!(after.2 > before.2, "the top row didn't grow");
}

/// A turn added below moves a reader scrolled up nowhere, and one at the
/// bottom on to it.
#[gpui::test]
fn rows_added_below_move_only_a_reader_at_the_bottom(cx: &mut TestAppContext) {
    let (chat, mut cx) = scrolled_up(cx);
    let cx = &mut cx;
    let before = top(&chat, cx);
    upsert(cx, turns(30, 31), 62, 1);
    assert_eq!(top(&chat, cx), before);

    chat.read_with(cx, |c, _| c.list.scroll_to_end());
    cx.update(|window, _| window.refresh());
    frames(cx);
    upsert(cx, turns(31, 32), 64, 2);
    chat.read_with(cx, |c, _| {
        assert!(c.list.is_following_tail());
        assert_eq!(c.rows_in_view().unwrap().1, c.rows.len() - 1);
    });
}

fn tool_call(pos: u64, turn: chasm_model::TurnId, cmd: &str) -> TimelineRow {
    use chasm_model::{Item, ItemBody, ToolKind, ToolOutcome, ToolResult};
    use chasm_protocol::{ItemRev, TimelinePos};
    TimelineRow {
        pos: TimelinePos(pos),
        rev: ItemRev { epoch: 1, n: 1 },
        item: Item {
            id: ItemId::user(&format!("i{pos}")),
            scope: ScopeId::Main {},
            parent: None,
            turn: Some(turn),
            status: ItemStatus::Complete,
            at_ms: (pos as i64) * 1000,
            body: ItemBody::ToolCall {
                tool: ToolKind::Bash,
                name: "Bash".into(),
                input: serde_json::json!({"command": cmd}),
                result: Some(ToolResult {
                    outcome: ToolOutcome::Success,
                    preview: "ok".into(),
                    full: None,
                    exit_code: Some(0),
                    patch: Vec::new(),
                    images: Vec::new(),
                }),
                ended_ms: Some((pos as i64) * 1000 + 500),
                live_tail: None,
            },
        },
        text_total: None,
    }
}

fn running_turn_rows(turn: chasm_model::TurnId, base: u64, steps: u64) -> Vec<TimelineRow> {
    let mut rows = Vec::new();
    let mut p = prompt(base, "Filter huts by winter");
    p.item.turn = Some(turn);
    rows.push(p);
    let mut pos = base + 1;
    for i in 0..steps {
        rows.push(tool_call(pos, turn, &format!("echo step-{i}")));
        pos += 1;
        let mut mid = reply(
            pos,
            &rich(i, "checking filter state: "),
            ItemStatus::Complete,
        );
        mid.item.turn = Some(turn);
        rows.push(mid);
        pos += 1;
    }
    let mut ans = reply(
        pos,
        "The winter filter works as expected.",
        ItemStatus::Complete,
    );
    ans.item.turn = Some(turn);
    rows.push(ans);
    rows
}

fn live_running(turn: chasm_model::TurnId) -> chasm_protocol::LiveSnapshot {
    let mut snap = live(0, "");
    snap.state.turn = chasm_model::TurnState::Running {
        turn,
        cause: chasm_model::TurnCause::Prompt {
            action: None,
            message: None,
        },
        since_ms: 1000,
        work: chasm_model::WorkClock::Running {
            since_ms: 1000,
            prior_ms: 0,
        },
    };
    snap
}

fn live_ended(turn: chasm_model::TurnId) -> chasm_protocol::LiveSnapshot {
    let mut snap = live(0, "");
    snap.state.turn = chasm_model::TurnState::Idle {};
    snap.state.last_turn = Some(turn);
    snap.state.last_worked_ms = Some(12_000);
    snap.state.last_turn_end = Some(chasm_model::TurnEnd {
        turn,
        outcome: chasm_model::TurnOutcome::Completed {},
        since_ms: 1000,
        at_ms: 20_000,
    });
    snap
}

#[gpui::test]
fn turn_fold_in_place_animates_only_watched_turns_and_respects_reduced_motion(
    cx: &mut TestAppContext,
) {
    let turn = chasm_model::TurnId {
        run: chasm_model::RunSeq(1),
        n: 1,
    };

    // Opening an already-finished chat starts folded with no animation.
    {
        let (chats, mut cx) = mount_split(cx);
        let cx = &mut cx;
        cx.update(|_, cx| cx.set_reduce_motion(false));
        serve_live(cx, vec![(1, live_ended(turn))], 0);
        serve(cx, running_turn_rows(turn, 0, 2), None);
        frames(cx);
        chats[0].read_with(cx, |c, _| {
            assert!(!c.turn_fold.has_active());
            assert!(c.rows.iter().any(|r| r.fold == Some(turn)));
        });
    }

    // Watching a live turn finish folds smoothly in place, and Reduce Motion
    // folds without starting an animation.
    for reduced in [false, true] {
        let (chats, mut cx) = mount_split(cx);
        let cx = &mut cx;
        cx.update(|_, cx| cx.set_reduce_motion(reduced));
        serve_live(cx, vec![(1, live_running(turn))], 0);
        serve(cx, running_turn_rows(turn, 0, 2), None);
        frames(cx);
        serve_live(cx, vec![(1, live_ended(turn))], 1);
        frames(cx);
        chats[0].read_with(cx, |c, _| {
            assert!(c.rows.iter().any(|r| r.fold == Some(turn)));
            assert_eq!(c.turn_fold.has_active(), !reduced);
        });
    }
}

#[gpui::test]
fn scrolled_up_reading_step_keeps_step_still_when_turn_ends(cx: &mut TestAppContext) {
    let turn = chasm_model::TurnId {
        run: chasm_model::RunSeq(1),
        n: 1,
    };
    let (chats, mut cx) = mount_split(cx);
    let cx = &mut cx;
    serve_live(cx, vec![(1, live_running(turn))], 0);
    serve(cx, running_turn_rows(turn, 0, 20), None);
    frames(cx);
    let chat = &chats[0];
    let step_key = RowKey::Item(ScopeId::Main {}, ItemId::user("i10"));
    chat.read_with(cx, |c, _| {
        let ix = c.rows.iter().position(|r| r.key == step_key).unwrap();
        c.list.scroll_to(ListOffset {
            item_ix: ix,
            offset_in_item: px(11.),
        });
    });
    cx.update(|window, _| window.refresh());
    frames(cx);
    let before = top(chat, cx);
    assert_eq!(before.0, step_key);

    serve_live(cx, vec![(1, live_ended(turn))], 1);
    frames(cx);
    let after = top(chat, cx);
    assert_eq!((&after.0, after.1), (&before.0, before.1));
    chat.read_with(cx, |c, _| {
        assert!(!c.rows.iter().any(|r| r.fold == Some(turn)));
    });

    // Leaving the chat folds the held-open turn silently.
    chat.update(cx, |c, cx| c.set_mode(super::Mode::ReadOnly, cx));
    frames(cx);
    chat.read_with(cx, |c, _| {
        assert!(c.rows.iter().any(|r| r.fold == Some(turn)));
        assert!(!c.turn_fold.has_active());
    });
}

#[gpui::test]
fn text_selected_in_step_is_preserved_when_turn_ends(cx: &mut TestAppContext) {
    let turn = chasm_model::TurnId {
        run: chasm_model::RunSeq(1),
        n: 1,
    };
    let (chats, mut cx) = mount_split(cx);
    let cx = &mut cx;
    serve_live(cx, vec![(1, live_running(turn))], 0);
    serve(cx, running_turn_rows(turn, 0, 2), None);
    frames(cx);
    let chat = &chats[0];
    let step_key = RowKey::Item(ScopeId::Main {}, ItemId::user("i2"));
    let ix = chat.read_with(cx, |c, _| {
        c.rows.iter().position(|r| r.key == step_key).unwrap()
    });
    let (key, len) = chat
        .read_with(cx, |c, cx| {
            c.selection
                .read(cx)
                .paragraphs()
                .find(|((body, _), _)| *body == ix * 2)
                .map(|(k, t)| (k, t.len()))
        })
        .expect("step paragraph registered in selection");
    chat.update(cx, |c, cx| {
        c.selection.update(cx, |s, cx| {
            s.select(
                chasm_ui::selectable::Pos { key, offset: 0 },
                chasm_ui::selectable::Pos {
                    key,
                    offset: len.min(12),
                },
                cx,
            );
        });
    });
    frames(cx);
    let selected_before = chat.read_with(cx, |c, cx| c.selection.read(cx).selected_text());
    assert!(!selected_before.is_empty());

    serve_live(cx, vec![(1, live_ended(turn))], 1);
    frames(cx);
    let selected_after = chat.read_with(cx, |c, cx| c.selection.read(cx).selected_text());
    assert_eq!(selected_after, selected_before);
}

/// How far `key`'s row is below the viewport's top.
fn below_top(chat: &Entity<ChatView>, key: &RowKey, cx: &mut VisualTestContext) -> Pixels {
    chat.read_with(cx, |c, _| {
        let ix = c.rows.iter().position(|r| r.key == *key).unwrap();
        c.list.bounds_for_item(ix).unwrap().top() - c.list.viewport_bounds().top()
    })
}

#[gpui::test]
fn switching_steps_keeps_what_is_read_in_place_and_the_end_at_the_end(cx: &mut TestAppContext) {
    let turn = |n| chasm_model::TurnId {
        run: chasm_model::RunSeq(1),
        n,
    };
    let (chats, mut cx) = mount_split(cx);
    let cx = &mut cx;
    let chat = &chats[0];
    let mut rows = running_turn_rows(turn(1), 0, 20);
    rows.extend(running_turn_rows(turn(2), 100, 20));
    // Enough below them to scroll once they fold.
    rows.extend(turns(100, 110));
    serve_live(cx, vec![(1, live_ended(turn(2)))], 0);
    serve(cx, rows, None);
    frames(cx);
    let switch = |cx: &mut VisualTestContext| {
        chat.update(cx, |c, cx| c.toggle_steps(cx));
        // In place in the first frame, not a later one.
        cx.run_until_parked_with_frame();
    };
    let item = |n: u64| RowKey::Item(ScopeId::Main {}, ItemId::user(&format!("i{n}")));
    let scroll = |key: &RowKey, by: Pixels, cx: &mut VisualTestContext| {
        chat.read_with(cx, |c, _| {
            c.list.scroll_to(ListOffset {
                item_ix: c.rows.iter().position(|r| r.key == *key).unwrap(),
                offset_in_item: px(0.),
            });
        });
        cx.update(|window, _| window.refresh());
        frames(cx);
        chat.read_with(cx, |c, _| c.list.scroll_by(by));
        cx.update(|window, _| window.refresh());
        frames(cx);
    };

    let folded = chat.read_with(cx, |c, _| c.rows.len());
    switch(cx);
    chat.read_with(cx, |c, _| {
        assert!(c.rows.len() > folded + 80);
        assert!(!c.rows.iter().any(|r| matches!(r.key, RowKey::Run(..))));
        assert!(c.list.is_following_tail());
        assert_eq!(c.rows_in_view().unwrap().1, c.rows.len() - 1);
    });

    // Reading the first turn's reply, below its last steps.
    let reply = item(41);
    scroll(&reply, px(-90.), cx);
    let before = below_top(chat, &reply, cx);
    assert!(before > px(80.));
    switch(cx);
    assert_eq!(below_top(chat, &reply, cx), before);
    chat.read_with(cx, |c, _| {
        assert!(c.rows.iter().any(|r| r.fold == Some(turn(1))))
    });

    // At the summary of the second: its first step takes its place.
    let fold = RowKey::Run(ScopeId::Main {}, ItemId::user("i101"));
    scroll(&fold, px(0.), cx);
    let before = below_top(chat, &fold, cx);
    switch(cx);
    assert_eq!(below_top(chat, &item(101), cx), before);
}
