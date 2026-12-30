use std::path::Path;

use chasm_model::{
    ImageFrom, Item, ItemBody, ItemId, ItemStatus, RunSeq, ScopeId, ToolImage, ToolKind,
    ToolOutcome, ToolResult, TurnCause, TurnId, TurnState, WorkClock,
};
use chasm_protocol::{FetchBody, FetchId, FetchReq, ItemRev, TimelinePos, TimelineRow};
use gpui::{TestAppContext, VisualTestContext};

use super::*;
use crate::chat::find::tests::frames;

fn write_png(path: &Path) {
    let img = image::RgbaImage::from_pixel(320, 200, image::Rgba([60, 120, 220, 255]));
    img.save_with_format(path, image::ImageFormat::Png).unwrap();
}

fn turn(n: u32) -> TurnId {
    TurnId { run: RunSeq(1), n }
}

fn running_turn(n: u32) -> TurnState {
    TurnState::Running {
        turn: turn(n),
        cause: TurnCause::Prompt {
            action: None,
            message: None,
        },
        since_ms: 1000,
        work: WorkClock::start(1000),
    }
}

fn read_image_call(pos: u64, turn_id: TurnId, path: &Path, done: bool) -> TimelineRow {
    TimelineRow {
        pos: TimelinePos(pos),
        rev: ItemRev {
            epoch: 1,
            n: if done { 2 } else { 1 },
        },
        item: Item {
            id: ItemId::user(&format!("r{pos}")),
            scope: ScopeId::Main {},
            parent: None,
            turn: Some(turn_id),
            at_ms: (pos as i64) * 1000,
            status: if done {
                ItemStatus::Complete
            } else {
                ItemStatus::Streaming
            },
            body: ItemBody::ToolCall {
                tool: ToolKind::Read,
                name: "Read".into(),
                input: serde_json::json!({ "file_path": path.display().to_string() }),
                result: done.then(|| ToolResult {
                    outcome: ToolOutcome::Success,
                    preview: "[image]".into(),
                    full: None,
                    patch: Vec::new(),
                    exit_code: None,
                    images: vec![ToolImage {
                        from: ImageFrom::File {
                            path: path.display().to_string(),
                        },
                        size: Some((320, 200)),
                        of: None,
                    }],
                }),
                ended_ms: done.then_some((pos as i64) * 1000 + 200),
                live_tail: None,
            },
        },
        text_total: None,
    }
}

fn bash_call(pos: u64, turn_id: TurnId, done: bool) -> TimelineRow {
    TimelineRow {
        pos: TimelinePos(pos),
        rev: ItemRev {
            epoch: 1,
            n: if done { 2 } else { 1 },
        },
        item: Item {
            id: ItemId::user(&format!("b{pos}")),
            scope: ScopeId::Main {},
            parent: None,
            turn: Some(turn_id),
            at_ms: (pos as i64) * 1000,
            status: if done {
                ItemStatus::Complete
            } else {
                ItemStatus::Streaming
            },
            body: ItemBody::ToolCall {
                tool: ToolKind::Bash,
                name: "Bash".into(),
                input: serde_json::json!({ "command": "cargo test" }),
                result: done.then(|| ToolResult {
                    outcome: ToolOutcome::Success,
                    preview: "ok".into(),
                    full: None,
                    patch: Vec::new(),
                    exit_code: Some(0),
                    images: Vec::new(),
                }),
                ended_ms: done.then_some((pos as i64) * 1000 + 300),
                live_tail: None,
            },
        },
        text_total: None,
    }
}

fn answer_tool_image_fetches(path: &Path, cx: &mut VisualTestContext) {
    let hub = cx.update(|_, cx| SyncHub::global(cx));
    let asked: Vec<FetchId> = hub.read_with(cx, |hub, _| {
        hub.asked()
            .iter()
            .filter_map(|(id, what)| matches!(what, FetchReq::ToolImage { .. }).then_some(*id))
            .collect()
    });
    for id in asked {
        hub.update(cx, |hub, cx| {
            hub.answer(
                id,
                Ok(FetchBody::ToolImage {
                    path: path.to_path_buf(),
                }),
                cx,
            );
        });
    }
}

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
        hub.apply_events(vec![Event::Topic { handle, msg }], cx);
    });
}

#[gpui::test]
fn inline_thumbnails_stay_on_group_line_open_viewer_and_keep_opened_calls_large(
    cx: &mut TestAppContext,
) {
    let dir = tempfile::tempdir().unwrap();
    let img = dir.path().join("shot.png");
    write_png(&img);

    let (chats, mut cx) = mount_split(cx);
    let chat = chats[0].clone();
    let mut live_snap = live(1, "");
    live_snap.state.turn = running_turn(2);
    serve_live(
        &mut cx,
        vec![(1, live_snap), (2, live(2, "")), (3, live(3, ""))],
        0,
    );
    let initial: Vec<TimelineRow> = (1..=12)
        .map(|i| {
            let mut r = reply(
                i,
                &format!("Earlier message line {i}."),
                ItemStatus::Complete,
            );
            r.item.turn = Some(turn(1));
            r
        })
        .collect();
    serve_timeline(&mut cx, 1, initial);
    serve_timeline(&mut cx, 2, Vec::new());
    serve_timeline(&mut cx, 3, Vec::new());
    frames(&mut cx);
    let cx = &mut cx;

    // 5 image reads followed by a Bash call in the same live run.
    let mut batch: Vec<TimelineRow> = (0..5u64)
        .map(|k| read_image_call(20 + k, turn(2), &img, true))
        .collect();
    batch.push(bash_call(30, turn(2), false));
    upsert(cx, batch, 18, 1);
    frames(cx);
    answer_tool_image_fetches(&img, cx);
    frames(cx);

    // No large strip under the closed live/run rows.
    assert!(cx.debug_bounds("tool-images").is_none());
    // 4 inline thumbnails + "+1" overflow badge on the group line.
    assert!(cx.debug_bounds("tool-images-inline").is_some());
    assert!(cx.debug_bounds("tool-inline-image-0").is_some());
    assert!(cx.debug_bounds("tool-inline-image-3").is_some());
    assert!(cx.debug_bounds("tool-inline-more").is_some());

    // Clicking an inline thumbnail opens the image viewer without opening the fold.
    let thumb = cx.debug_bounds("tool-inline-image-0").unwrap();
    cx.simulate_click(thumb.center(), gpui::Modifiers::none());
    frames(cx);
    chat.update(cx, |c, cx| {
        assert!(
            c.viewed_file(cx).is_some(),
            "clicking inline thumb opens viewer"
        );
    });

    // Opening the run (user asked to see its calls) shows the large strip for listed items.
    cx.simulate_keystrokes("escape");
    frames(cx);
    let run_key = chat.read_with(cx, |c, _| {
        c.rows
            .iter()
            .find(|r| matches!(r.key, model::RowKey::Run(..)))
            .map(|r| r.key.clone())
            .unwrap()
    });
    chat.update(cx, |c, cx| c.toggle(run_key, cx));
    frames(cx);
    assert!(
        cx.debug_bounds("tool-images").is_some(),
        "opened run still shows large previews for listed tool calls"
    );
}

#[gpui::test]
fn opening_old_chat_and_reduced_motion_animate_nothing(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let img = dir.path().join("shot.png");
    write_png(&img);

    let (chats, mut cx) = mount_split(cx);
    let chat = chats[0].clone();
    serve_live(
        &mut cx,
        vec![(1, live(1, "")), (2, live(2, "")), (3, live(3, ""))],
        0,
    );
    let old_rows = vec![
        read_image_call(1, turn(1), &img, true),
        read_image_call(2, turn(1), &img, true),
        bash_call(3, turn(1), true),
    ];
    serve_timeline(&mut cx, 1, old_rows);
    serve_timeline(&mut cx, 2, Vec::new());
    serve_timeline(&mut cx, 3, Vec::new());
    frames(&mut cx);
    let now = cx.update(|_, cx| cx.background_executor().now());
    assert!(!chat.read_with(&cx, |c, _| c.tool_images.has_fading_inline(now)));
    assert!(cx.debug_bounds("tool-images-inline").is_some());
    assert!(cx.debug_bounds("tool-images").is_none());

    cx.update(|_, cx| cx.set_reduce_motion(true));
    let mut live_snap = live(1, "");
    live_snap.state.turn = running_turn(2);
    serve_live(&mut cx, vec![(1, live_snap)], 1);
    upsert(
        &mut cx,
        vec![read_image_call(10, turn(2), &img, true)],
        4,
        1,
    );
    frames(&mut cx);
    let now = cx.update(|_, cx| cx.background_executor().now());
    assert!(!chat.read_with(&cx, |c, _| c.tool_images.has_fading_inline(now)));
    assert!(cx.debug_bounds("tool-images").is_none());
}
