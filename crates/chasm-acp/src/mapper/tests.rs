//! One test per row of the ACP mapping, on ACP with no dialect.

use chasm_model::{ActionId, ToolKind};
use serde_json::json;

use super::*;
use crate::PlainAcp;

const S: &str = "sess-1";

/// A run fed message by message, stdout lines at increasing offsets.
struct Feed<D = PlainAcp> {
    mapper: AcpMapper<D>,
    offset: u64,
    writes: u128,
}

impl Feed {
    fn new() -> Self {
        Feed::with(PlainAcp)
    }
}

/// A dialect whose agent says `FAILED` when a turn fails.
struct Failing;

impl Dialect for Failing {
    fn turn_failure(&self, text: &str) -> Option<String> {
        (text == "FAILED").then(|| text.to_owned())
    }
}

impl<D: Dialect> Feed<D> {
    fn with(dialect: D) -> Self {
        Self {
            mapper: AcpMapper::new(RunSeq(1), dialect),
            offset: 0,
            writes: 0,
        }
    }

    /// A line the agent wrote.
    fn out_line(&mut self, line: &str) -> Vec<CanonicalEvent> {
        let line = format!("{line}\n");
        let offset = self.offset;
        self.offset += line.len() as u64;
        self.mapper.evidence(RunEvidence::Out {
            offset,
            line: line.as_bytes(),
            at_ms: offset as i64,
        })
    }

    fn out(&mut self, msg: Value) -> Vec<CanonicalEvent> {
        let mut msg = msg;
        msg["jsonrpc"] = json!("2.0");
        self.out_line(&msg.to_string())
    }

    fn update(&mut self, update: Value) -> Vec<CanonicalEvent> {
        self.out(json!({"method": "session/update", "params": {"sessionId": S, "update": update}}))
    }

    /// A message chasm wrote.
    fn written(&mut self, msg: Message) -> Vec<CanonicalEvent> {
        self.writes += 1;
        self.mapper.evidence(RunEvidence::In {
            req_id: self.writes,
            bytes: &msg.to_line(),
            at_ms: 0,
        })
    }

    /// A new session's handshake, answered.
    fn session(&mut self) {
        self.written(wire::initialize(0.into(), "chasm", "0"));
        self.out(json!({"id": 0, "result": {"protocolVersion": 1}}));
        self.written(wire::new_session(1.into(), "/w"));
        self.out(json!({"id": 1, "result": {"sessionId": S}}));
    }

    fn prompt(&mut self, id: i64, text: &str) -> Vec<CanonicalEvent> {
        self.written(wire::prompt(id.into(), S, text, None))
    }

    fn reply(&mut self, id: i64, stop: &str) -> Vec<CanonicalEvent> {
        self.out(json!({"id": id, "result": {"stopReason": stop}}))
    }
}

fn turn(n: u32) -> TurnId {
    TurnId { run: RunSeq(1), n }
}

fn ended(events: &[CanonicalEvent]) -> Vec<(TurnId, TurnOutcome)> {
    events
        .iter()
        .filter_map(|e| match e {
            CanonicalEvent::TurnEnded { turn, outcome } => Some((*turn, outcome.clone())),
            _ => None,
        })
        .collect()
}

fn items(events: &[CanonicalEvent]) -> Vec<&Item> {
    events
        .iter()
        .filter_map(|e| match e {
            CanonicalEvent::ItemCompleted { item } => Some(item),
            _ => None,
        })
        .collect()
}

fn handshake_ready(session: &str) -> CanonicalEvent {
    CanonicalEvent::Handshake {
        stage: Handshake::Ready {
            session: session.into(),
        },
    }
}

fn completed() -> TurnOutcome {
    TurnOutcome::Completed {}
}

/// A clear's `session/new` starts the turn of the `/clear` that asked for
/// it, with no message of its own, and the run goes on in the new session
/// from an empty context.
#[test]
fn a_clear_goes_on_in_a_new_session() {
    let mut f = Feed::new();
    f.session();
    f.prompt(2, "remember");
    f.update(json!({"sessionUpdate": "usage_update", "used": 900, "size": 1000}));
    f.out(json!({"id": 2, "result": {"stopReason": "end_turn"}}));
    let action: ActionId = "01ARZ3NDEKTSV4RRFFQ69G5FAV".parse().unwrap();
    let opened = wire::new_session(1.into(), "/w").to_value();
    let mut ev = f.written(wire::clear_session(3.into(), action, &opened).unwrap());
    assert!(items(&ev).is_empty(), "{ev:?}");
    assert!(ev.iter().any(|e| matches!(e,
        CanonicalEvent::TurnStarted { cause: TurnCause::Prompt { action: Some(a), message: None }, .. }
            if *a == action)));
    ev.extend(f.out(json!({"id": 3, "result": {"sessionId": "new"}})));
    let reset = ev.iter().position(|e| {
        matches!(e, CanonicalEvent::ContextReset { cause } if *cause == chasm_model::ResetCause::Clear)
    });
    let ready = ev.iter().position(|e| *e == handshake_ready("new"));
    assert!(reset.is_some() && reset < ready, "{ev:?}");
    assert!(ev.iter().any(|e| matches!(e,
        CanonicalEvent::RunStarted { provider_session: Some(s), .. } if s == "new")));
    assert_eq!(ended(&ev), [(turn(2), completed())]);
    // The new session's first report of its size is news.
    let ev = f.out(
        json!({"method": "session/update", "params": {"sessionId": "new",
        "update": {"sessionUpdate": "usage_update", "used": 900, "size": 1000}}}),
    );
    assert!(
        ev.iter().any(|e| matches!(
            e,
            CanonicalEvent::Context {
                tokens: Some(900),
                ..
            }
        )),
        "{ev:?}"
    );
}

/// A clear the agent refuses ends its turn with the error, and the run
/// stays in the session it had.
#[test]
fn a_refused_clear_keeps_the_session() {
    let mut f = Feed::new();
    f.session();
    let action: ActionId = "01ARZ3NDEKTSV4RRFFQ69G5FAV".parse().unwrap();
    let opened = wire::new_session(1.into(), "/w").to_value();
    f.written(wire::clear_session(2.into(), action, &opened).unwrap());
    let ev = f.out(json!({"id": 2, "error": {"code": -32603, "message": "busy"}}));
    assert!(
        !ev.iter().any(|e| matches!(
            e,
            CanonicalEvent::Handshake { .. } | CanonicalEvent::ContextReset { .. }
        )),
        "{ev:?}"
    );
    assert!(
        matches!(&ended(&ev)[..], [(t, TurnOutcome::Error { message })]
        if *t == turn(1) && message.starts_with("Can't start a new session") && message.contains("busy"))
    );
}

#[test]
fn failed_handshake_requests_end_a_turn_with_their_error() {
    for (msg, method) in [
        (wire::initialize(1.into(), "chasm", "0"), "initialize"),
        (wire::new_session(1.into(), "/w"), "new"),
        (wire::resume_session(1.into(), "old", "/w"), "resume"),
        (wire::fork_session(1.into(), "old", "/w"), "fork"),
    ] {
        let mut f = Feed::new();
        f.written(msg);
        let ev = f.out(
            json!({"id": 1, "error": {"code": -32603, "message": "Failed to read session old"}}),
        );
        assert_eq!(
            ev[0],
            CanonicalEvent::Handshake {
                stage: Handshake::Failed {}
            },
            "{method}"
        );
        assert!(
            matches!(
                &ev[1],
                CanonicalEvent::TurnStarted {
                    cause: TurnCause::Resume {},
                    ..
                }
            ),
            "{method}: {ev:?}"
        );
        assert_eq!(
            ended(&ev),
            [(turn(1), error("Failed to read session old"))],
            "{method}"
        );
    }
}

#[test]
fn a_written_prompt_starts_its_turn_with_its_message() {
    let mut f = Feed::new();
    f.session();
    let ev = f.prompt(5, "hello");
    assert_eq!(
        ev[0],
        CanonicalEvent::TurnStarted {
            turn: turn(1),
            cause: TurnCause::Prompt {
                action: None,
                message: Some("5".into()),
            },
        }
    );
    let [item] = items(&ev)[..] else {
        panic!("{ev:?}")
    };
    assert_eq!(item.id, ItemId::user("1-5"));
    assert_eq!(item.turn, Some(turn(1)));
    assert!(
        matches!(&item.body, ItemBody::UserMessage { text, action: None, .. } if text == "hello")
    );

    // chasm's own prompts carry their action.
    let action: ActionId = "01ARZ3NDEKTSV4RRFFQ69G5FAV".parse().unwrap();
    f.reply(5, "end_turn");
    let ev = f.written(wire::prompt("chasm-1".into(), S, "again", Some(action)));
    let [item] = items(&ev)[..] else {
        panic!("{ev:?}")
    };
    assert_eq!(item.id, ItemId::for_action(action));
    assert!(matches!(item.body, ItemBody::UserMessage { action: Some(a), .. } if a == action));
}

#[test]
fn a_prompt_written_into_a_running_turn_steers_it() {
    let mut f = Feed::new();
    f.session();
    f.prompt(2, "first");
    let ev = f.prompt(3, "second");
    assert_eq!(
        ev[0],
        CanonicalEvent::TurnStarted {
            turn: turn(2),
            cause: TurnCause::Steer { action: None },
        }
    );
    // The steered prompt's reply comes at once and ends only its own turn.
    let ev = f.out(json!({"id": 2, "result": {"stopReason": "end_turn",
        "usage": {"inputTokens": 10, "outputTokens": 1}}}));
    assert_eq!(ended(&ev), [(turn(1), completed())]);
    let ev = f.out(json!({"id": 3, "result": {"stopReason": "end_turn",
        "usage": {"inputTokens": 5, "outputTokens": 2, "cachedReadTokens": 7}}}));
    assert_eq!(ended(&ev), [(turn(2), completed())]);
    // Usage adds up over the steered prompts.
    assert!(ev.contains(&CanonicalEvent::Usage {
        usage: UsageSnapshot {
            input_tokens: 15,
            output_tokens: 3,
            cache_read_tokens: 7,
            ..Default::default()
        }
    }));
    // The next prompt is a turn of its own.
    let ev = f.prompt(4, "third");
    assert!(matches!(
        &ev[0],
        CanonicalEvent::TurnStarted {
            cause: TurnCause::Prompt { .. },
            ..
        }
    ));
}

#[test]
fn tool_calls_are_items_revised_by_updates_and_ended_by_their_result() {
    let mut f = Feed::new();
    f.session();
    f.prompt(2, "go");
    let ev = f.update(json!({"sessionUpdate": "tool_call", "toolCallId": "c1",
        "title": "ls", "kind": "execute", "status": "pending", "rawInput": {"command": "ls"}}));
    assert!(matches!(
        &ev[0],
        CanonicalEvent::ItemStarted {
            kind: ItemKind::ToolCall {
                tool: ToolKind::Bash,
                ..
            },
            ..
        }
    ));
    let [item] = items(&ev)[..] else {
        panic!("{ev:?}")
    };
    assert_eq!(item.id, ItemId::tool(RunSeq(1), "c1"));
    // The change to running is activity without an item revision.
    assert_eq!(
        f.update(
            json!({"sessionUpdate": "tool_call_update", "toolCallId": "c1",
        "status": "in_progress"})
        ),
        [CanonicalEvent::WorkObserved {}]
    );
    assert!(
        f.update(
            json!({"sessionUpdate": "tool_call_update", "toolCallId": "c1",
        "status": "in_progress"})
        )
        .is_empty()
    );
    // An update that changes the input revises the item.
    let ev = f.update(
        json!({"sessionUpdate": "tool_call_update", "toolCallId": "c1",
        "rawInput": {"command": "ls -la"}}),
    );
    assert!(
        matches!(&items(&ev)[0].body, ItemBody::ToolCall { input, .. } if input["command"] == "ls -la")
    );
    let ev = f.update(json!({"sessionUpdate": "tool_call_update", "toolCallId": "c1",
        "status": "completed", "content": [{"type": "content", "content": {"type": "text", "text": "a.txt"}}]}));
    assert_eq!(
        ev,
        [CanonicalEvent::ItemResult {
            id: ItemId::tool(RunSeq(1), "c1"),
            result: ToolResult {
                outcome: ToolOutcome::Success,
                preview: "a.txt".into(),
                full: None,
                patch: Vec::new(),
                exit_code: None,
                images: Vec::new(),
            },
        }]
    );
    // A repeated end gives nothing.
    assert_eq!(
        f.update(
            json!({"sessionUpdate": "tool_call_update", "toolCallId": "c1",
        "status": "completed"})
        ),
        []
    );

    // A failed call's raw output is its result.
    f.update(json!({"sessionUpdate": "tool_call", "toolCallId": "c2", "kind": "read"}));
    let ev = f.update(
        json!({"sessionUpdate": "tool_call_update", "toolCallId": "c2",
        "status": "failed", "rawOutput": {"output": "no such file"}}),
    );
    assert!(matches!(&ev[0], CanonicalEvent::ItemResult { result, .. }
        if result.outcome == ToolOutcome::Error && result.preview == "no such file"));

    // A long output is cut, pointing at the whole of it.
    f.update(json!({"sessionUpdate": "tool_call", "toolCallId": "c3", "kind": "read"}));
    let ev = f.update(
        json!({"sessionUpdate": "tool_call_update", "toolCallId": "c3",
        "status": "completed", "rawOutput": "x".repeat(chasm_model::PREVIEW_MAX + 1)}),
    );
    assert!(matches!(&ev[0], CanonicalEvent::ItemResult { result, .. }
        if result.preview.len() == chasm_model::PREVIEW_MAX && result.full.is_some()));
}

#[test]
fn a_cut_output_is_read_back_from_the_line_it_points_at() {
    let mut f = Feed::new();
    f.session();
    f.update(json!({"sessionUpdate": "tool_call", "toolCallId": "c1", "kind": "read"}));
    let whole = "x".repeat(chasm_model::PREVIEW_MAX + 1);
    let update = json!({"jsonrpc": "2.0", "method": "session/update", "params": {
        "sessionId": S, "update": {"sessionUpdate": "tool_call_update",
        "toolCallId": "c1", "status": "completed", "rawOutput": whole}}});
    let line = format!("{update}\n");
    let ev = f.out_line(&line);
    let Some(CanonicalEvent::ItemResult { result, .. }) = ev.first() else {
        panic!("{ev:?}")
    };
    assert!(result.full.is_some());
    assert_eq!(crate::tool_output(line.as_bytes(), "c1"), Some(whole));
    assert_eq!(crate::tool_output(line.as_bytes(), "c2"), None);
    assert_eq!(crate::tool_output(b"{}", "c1"), None);
}

#[test]
fn usage_updates_report_the_context_when_it_changes() {
    let mut f = Feed::new();
    f.session();
    let ev = f.update(json!({"sessionUpdate": "usage_update", "used": 10, "size": 100}));
    assert_eq!(
        ev,
        [CanonicalEvent::Context {
            model: None,
            tokens: Some(10),
            window: Some(100),
        }]
    );
    assert_eq!(
        f.update(json!({"sessionUpdate": "usage_update", "used": 10, "size": 100})),
        []
    );
    f.prompt(2, "go");
    let update = json!({"sessionUpdate": "usage_update", "used": 30, "size": 100});
    let ev = f.update(update.clone());
    assert!(matches!(
        &ev[..],
        [
            CanonicalEvent::WorkObserved {},
            CanonicalEvent::Context { .. }
        ]
    ));
    assert!(f.update(update).is_empty());
}

#[test]
fn a_prompt_reply_ends_the_turn_by_its_stop_reason_with_its_usage() {
    for (stop, outcome) in [
        ("end_turn", completed()),
        ("cancelled", TurnOutcome::Interrupted {}),
        ("max_tokens", error("the model reached its output limit")),
        (
            "max_turn_requests",
            error("the turn reached its request limit"),
        ),
        ("refusal", error("the model refused to continue")),
    ] {
        let mut f = Feed::new();
        f.session();
        f.update(json!({"sessionUpdate": "usage_update", "used": 10, "size": 100}));
        f.prompt(2, "go");
        let ev = f.out(json!({"id": 2, "result": {"stopReason": stop,
            "usage": {"inputTokens": 3, "outputTokens": 4, "cachedReadTokens": 5,
                      "cachedWriteTokens": 6, "thoughtTokens": 1, "totalTokens": 18}}}));
        assert_eq!(
            ev,
            [
                CanonicalEvent::Usage {
                    usage: UsageSnapshot {
                        input_tokens: 3,
                        output_tokens: 4,
                        cache_read_tokens: 5,
                        cache_creation_tokens: 6,
                        context_window: Some(100),
                        cost_usd: None,
                    },
                },
                CanonicalEvent::TurnEnded {
                    turn: turn(1),
                    outcome,
                },
            ],
            "{stop}"
        );
    }
}

#[test]
fn a_missing_session_reaches_the_dialect_with_its_error_data() {
    struct Missing;
    impl Dialect for Missing {
        fn error_message(&self, method: &str, error: &RpcError) -> String {
            assert_eq!(method, "session/resume");
            assert_eq!(error.code, -32602);
            format!(
                "missing {}",
                error.data.as_ref().unwrap()["sessionId"].as_str().unwrap()
            )
        }
    }

    let mut f = Feed::with(Missing);
    f.written(wire::resume_session(1.into(), "old", "/w"));
    let response = json!({"jsonrpc":"2.0", "id":1, "error":{
        "code":-32602, "message":"Invalid params: session not found: old",
        "data":{"sessionId":"old"}
    }});
    assert_eq!(
        Message::from_value(response.clone()).unwrap().to_value(),
        response
    );
    let events = f.out(response);
    assert_eq!(ended(&events), [(turn(1), error("missing old"))]);
}

#[test]
fn replay_keeps_overlapping_prompt_and_permission_ids_separate() {
    let replay = || {
        let mut f = Feed::new();
        f.session();
        let mut events = f.prompt(2, "go");
        events.extend(f.out(
            json!({"id": 2, "method": "session/request_permission", "params": {
                "sessionId": S,
                "options": [{"optionId":"reject", "name":"Reject", "kind":"reject_once"}],
                "toolCall":{"toolCallId":"c1", "title":"echo", "kind":"execute"}
            }}),
        ));
        events.extend(f.written(wire::permission_selected(2.into(), "reject")));
        events.extend(f.reply(2, "cancelled"));
        events
    };
    let events = replay();
    assert_eq!(events, replay());
    assert!(
        events
            .iter()
            .any(|e| matches!(e, CanonicalEvent::RequestResolved {
        id, how: Resolution::Denied { .. }
    } if id.provider == "#2"))
    );
    assert_eq!(ended(&events), [(turn(1), TurnOutcome::Interrupted {})]);
}

#[test]
fn a_withdrawn_request_is_cancelled_once() {
    let mut f = Feed::new();
    f.session();
    f.prompt(2, "go");
    f.out(
        json!({"id": "1", "method": "session/request_permission", "params": {
        "sessionId": S, "options": [], "toolCall": {"toolCallId": "c1"}}}),
    );
    let ev = f.out(json!({"method": "$/cancel_request", "params": {"requestId": "1"}}));
    assert!(matches!(
        &ev[..],
        [CanonicalEvent::RequestResolved {
            how: Resolution::Cancelled {},
            ..
        }]
    ));
    // A late answer resolves nothing.
    assert_eq!(f.written(wire::permission_selected("1".into(), "yes")), []);
}

/// agy's mode and thinking level are reported in chasm's words as they
/// change, from its options and its mode updates.
#[test]
fn the_mode_and_thinking_level_are_reported_as_they_change() {
    let mut f = Feed::new();
    f.session();
    let options = |mode: &str, level: &str| {
        json!({"sessionUpdate": "config_option_update", "configOptions": [
            {"id": "thought_level", "currentValue": level},
            {"id": "mode", "currentValue": mode}]})
    };
    assert_eq!(
        f.update(options("accept-edits", "high")),
        [
            CanonicalEvent::Mode {
                mode: "acceptEdits".into()
            },
            CanonicalEvent::Effort {
                effort: Some("high".into())
            },
        ]
    );
    assert_eq!(f.update(options("accept-edits", "high")), []);
    let plan = json!({"sessionUpdate": "current_mode_update", "currentModeId": "plan"});
    assert_eq!(
        f.update(plan),
        [CanonicalEvent::Mode {
            mode: "plan".into()
        }]
    );
    assert_eq!(
        f.update(options("plan", "low")),
        [CanonicalEvent::Effort {
            effort: Some("low".into())
        }]
    );
}

fn chunk(text: &str) -> Value {
    json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": text}})
}

fn started(events: &[CanonicalEvent]) -> Vec<TurnId> {
    events
        .iter()
        .filter_map(|e| match e {
            CanonicalEvent::TurnStarted { turn, .. } => Some(*turn),
            _ => None,
        })
        .collect()
}

#[test]
fn a_steered_turns_failure_outlives_the_reply_to_the_prompt_it_steered() {
    let mut f = Feed::with(Failing);
    f.session();
    f.prompt(2, "first");
    f.prompt(3, "second");
    f.update(chunk("FAILED"));
    f.update(
        json!({"sessionUpdate": "agent_thought_chunk", "content": {"type": "text", "text": "hm"}}),
    );
    assert_eq!(ended(&f.reply(2, "end_turn")), [(turn(1), completed())]);
    assert_eq!(
        ended(&f.reply(3, "end_turn")),
        [(
            turn(2),
            TurnOutcome::Error {
                message: "FAILED".into()
            }
        )]
    );
}

#[test]
fn a_failed_steer_leaves_the_prompt_it_steered_to_end_the_work() {
    let mut f = Feed::new();
    f.session();
    f.prompt(2, "first");
    f.prompt(3, "second");
    let error = TurnOutcome::Error {
        message: "busy".into(),
    };
    let ev = f.out(json!({"id": 3, "error": {"code": -32603, "message": "busy"}}));
    assert_eq!(ended(&ev), [(turn(2), error)]);
    // The first prompt's work goes on in a turn of its own, which its
    // reply ends.
    let ev = f.update(chunk("still working"));
    assert_eq!(started(&ev), [turn(3)]);
    let ev = f.reply(2, "end_turn");
    assert_eq!(ended(&ev), [(turn(1), completed()), (turn(3), completed())]);
    // So the next prompt is a prompt, not a steer.
    let ev = f.prompt(4, "third");
    assert!(ev.iter().any(|e| matches!(
        e,
        CanonicalEvent::TurnStarted {
            cause: TurnCause::Prompt { .. },
            ..
        }
    )));
}

#[test]
fn a_superseded_prompts_error_is_kept() {
    let mut f = Feed::new();
    f.session();
    f.prompt(2, "first");
    f.prompt(3, "second");
    let ev = f.out(json!({"id": 2, "result": {"stopReason": "refusal"}}));
    assert!(matches!(&ended(&ev)[..], [(t, TurnOutcome::Error { .. })] if *t == turn(1)));
    assert_eq!(ended(&f.reply(3, "end_turn")), [(turn(2), completed())]);
}

#[test]
fn a_late_update_of_a_finished_call_starts_no_turn() {
    let mut f = Feed::new();
    f.session();
    f.prompt(2, "go");
    let done = json!({"sessionUpdate": "tool_call", "toolCallId": "c", "title": "ls",
        "kind": "execute", "status": "completed"});
    f.update(done.clone());
    f.reply(2, "end_turn");
    let mut late = done;
    late["sessionUpdate"] = json!("tool_call_update");
    assert_eq!(f.update(late), []);
    let ev = f.prompt(3, "next");
    assert!(ev.iter().any(|e| matches!(
        e,
        CanonicalEvent::TurnStarted {
            cause: TurnCause::Prompt { .. },
            ..
        }
    )));
}

#[test]
fn a_call_cancelled_mid_run_is_interrupted_whenever_it_fails() {
    let mut f = Feed::new();
    f.session();
    f.prompt(2, "go");
    f.update(
        json!({"sessionUpdate": "tool_call", "toolCallId": "c", "title": "sleep",
        "kind": "execute", "status": "in_progress"}),
    );
    f.written(wire::cancel(S));
    f.reply(2, "cancelled");
    // A prompt after the cancel steers nothing; its own call fails plainly.
    f.prompt(3, "next");
    f.update(
        json!({"sessionUpdate": "tool_call", "toolCallId": "d", "title": "ls",
        "kind": "execute", "status": "failed"}),
    );
    let ev = f.update(
        json!({"sessionUpdate": "tool_call_update", "toolCallId": "c", "status": "failed"}),
    );
    let outcomes: Vec<_> = ev
        .iter()
        .chain(&[])
        .filter_map(|e| match e {
            CanonicalEvent::ItemResult { id, result } => Some((id.clone(), result.outcome)),
            _ => None,
        })
        .collect();
    assert_eq!(
        outcomes,
        [(ItemId::tool(RunSeq(1), "c"), ToolOutcome::Interrupted)]
    );
    let mut f2 = Feed::new();
    f2.session();
    f2.prompt(2, "go");
    let ev = f2.update(
        json!({"sessionUpdate": "tool_call", "toolCallId": "d", "title": "ls",
        "kind": "execute", "status": "failed"}),
    );
    assert!(ev.iter().any(|e| matches!(e, CanonicalEvent::ItemResult { result, .. } if result.outcome == ToolOutcome::Error)));
}

#[test]
fn partial_output_without_a_status_reports_progress_only_when_it_changes() {
    let mut f = Feed::new();
    f.session();
    f.prompt(2, "go");
    f.update(json!({"sessionUpdate": "tool_call", "toolCallId": "c", "kind": "execute"}));
    for update in [
        json!({"sessionUpdate": "tool_call_update", "toolCallId": "c", "rawOutput": "a"}),
        json!({"sessionUpdate": "tool_call_update", "toolCallId": "c",
            "content": [{"type": "content", "content": {"type": "text", "text": "ab"}}]}),
    ] {
        assert_eq!(f.update(update.clone()), [CanonicalEvent::WorkObserved {}]);
        assert!(f.update(update).is_empty());
    }
    let done = f.update(
        json!({"sessionUpdate": "tool_call_update", "toolCallId": "c",
        "status": "completed", "rawOutput": "abc"}),
    );
    assert!(matches!(&done[..], [CanonicalEvent::ItemResult { .. }]));
}

#[test]
fn a_call_completed_by_its_status_alone_keeps_its_earlier_output() {
    let mut f = Feed::new();
    f.session();
    f.prompt(2, "go");
    f.update(
        json!({"sessionUpdate": "tool_call", "toolCallId": "c", "title": "ls",
        "kind": "execute", "status": "in_progress"}),
    );
    f.update(
        json!({"sessionUpdate": "tool_call_update", "toolCallId": "c",
        "content": [{"type": "content", "content": {"type": "text", "text": "a.txt"}}]}),
    );
    let ev = f.update(
        json!({"sessionUpdate": "tool_call_update", "toolCallId": "c", "status": "completed"}),
    );
    assert!(
        matches!(&ev[..], [CanonicalEvent::ItemResult { result, .. }] if result.preview == "a.txt")
    );
}

#[test]
fn requests_still_open_when_the_agent_stops_are_cancelled() {
    let mut f = Feed::new();
    f.session();
    f.prompt(2, "go");
    f.out(
        json!({"id": "1", "method": "session/request_permission", "params": {
        "toolCall": {"toolCallId": "c", "title": "rm"},
        "options": [{"optionId": "yes", "kind": "allow_once", "name": "Yes"}]}}),
    );
    f.written(wire::cancel(S));
    let ev = f.reply(2, "cancelled");
    let resolved: Vec<_> = ev
        .iter()
        .filter_map(|e| match e {
            CanonicalEvent::RequestResolved { id, how } => {
                Some((id.provider.as_str(), how.clone()))
            }
            _ => None,
        })
        .collect();
    assert_eq!(resolved, [("1", Resolution::Cancelled {})]);
    // chasm's late answer resolves nothing again.
    assert_eq!(f.written(wire::permission_selected("1".into(), "yes")), []);
}

#[test]
fn request_ids_keep_numbers_and_strings_apart_and_a_reused_one_stays_raw() {
    let mut f = Feed::new();
    f.session();
    f.prompt(2, "go");
    let ask =
        |id: Value| json!({"id": id, "method": "fs/read_text_file", "params": {"path": "/a"}});
    let opened = |ev: &[CanonicalEvent]| -> Vec<String> {
        ev.iter()
            .filter_map(|e| match e {
                CanonicalEvent::RequestOpened { id, .. } => Some(id.provider.clone()),
                _ => None,
            })
            .collect()
    };
    assert_eq!(opened(&f.out(ask(json!(1)))), ["#1"]);
    assert_eq!(opened(&f.out(ask(json!("1")))), ["1"]);
    let ev = f.out(ask(json!("1")));
    assert!(matches!(&ev[..], [CanonicalEvent::Raw { .. }]), "{ev:?}");
}

#[test]
fn a_new_model_reports_its_context_even_if_unchanged() {
    let mut f = Feed::new();
    f.written(wire::initialize(0.into(), "chasm", "0"));
    f.out(json!({"id": 0, "result": {"protocolVersion": 1}}));
    f.written(wire::new_session(1.into(), "/w"));
    // The model list and the model option name the model differently.
    f.out(
        json!({"id": 1, "result": {"sessionId": S, "models": {"currentModelId": "m-high"},
        "configOptions": [{"id": "model", "currentValue": "m"}]}}),
    );
    let usage = json!({"sessionUpdate": "usage_update", "used": 10, "size": 100});
    assert_eq!(f.update(usage.clone()).len(), 1);
    // Another option changing leaves the model as it is.
    let same = json!({"sessionUpdate": "config_option_update", "configOptions": [
        {"id": "model", "currentValue": "m"}, {"id": "other", "currentValue": "fast"}]});
    assert_eq!(f.update(same), []);
    let other = json!({"sessionUpdate": "config_option_update", "configOptions": [
        {"id": "model", "currentValue": "n"}]});
    assert_eq!(f.update(other).len(), 1);
    assert_eq!(f.update(usage).len(), 1);
}

#[test]
fn a_choice_is_answered_with_the_options_it_set_or_an_error() {
    let mut f = Feed::new();
    f.session();
    let answered = |ev: &[CanonicalEvent]| {
        ev.iter()
            .filter(|e| matches!(e, CanonicalEvent::ChoiceAnswered {}))
            .count()
    };
    f.written(wire::set_config_option(5.into(), S, "model", "n"));
    let ev = f.out(json!({"id": 5, "result": {"configOptions": [
        {"id": "model", "currentValue": "n", "options": [{"value": "n", "name": "N"}]},
        {"id": "thought_level", "currentValue": "medium", "options": []}]}}));
    assert_eq!(answered(&ev), 1);
    assert!(ev.iter().any(|e| matches!(e,
        CanonicalEvent::ModelSwitched { model } if model == "N")));
    assert!(ev.iter().any(|e| matches!(e,
        CanonicalEvent::Effort { effort: Some(e) } if e == "medium")));
    f.written(wire::set_config_option(6.into(), S, "thought_level", "max"));
    let ev = f.out(json!({"id": 6, "error": {"code": -32602, "message": "not offered"}}));
    assert_eq!(answered(&ev), 1);
    assert!(ev.iter().any(|e| matches!(e,
        CanonicalEvent::AgentError { message } if message == "not offered")));
}

#[test]
fn only_json_rpc_2_answers_a_call() {
    let mut f = Feed::new();
    f.session();
    f.prompt(2, "go");
    let ev = f.out_line(r#"{"id": 2, "result": {"stopReason": "end_turn"}}"#);
    assert!(matches!(&ev[..], [CanonicalEvent::Raw { .. }]));
    let ev = f.out(json!({"id": 2, "result": {"stopReason": "end_turn"}, "error": null}));
    assert_eq!(ended(&ev), [(turn(1), completed())]);
}

#[test]
fn a_late_reply_from_earlier_work_adds_nothing_to_the_next_prompts_usage() {
    let mut f = Feed::new();
    f.session();
    f.prompt(2, "first");
    f.prompt(3, "second");
    f.out(json!({"id": 3, "result": {"stopReason": "end_turn", "usage": {"inputTokens": 5}}}));
    f.prompt(4, "third");
    let ev =
        f.out(json!({"id": 2, "result": {"stopReason": "end_turn", "usage": {"inputTokens": 7}}}));
    assert!(!ev.iter().any(|e| matches!(e, CanonicalEvent::Usage { .. })));
    let ev =
        f.out(json!({"id": 4, "result": {"stopReason": "end_turn", "usage": {"inputTokens": 3}}}));
    assert!(
        ev.iter()
            .any(|e| matches!(e, CanonicalEvent::Usage { usage } if usage.input_tokens == 3))
    );
}

#[test]
fn a_new_session_without_an_id_fails_the_handshake() {
    let mut f = Feed::new();
    f.written(wire::initialize(1.into(), "chasm", "0"));
    let ev = f.out(json!({"id": 1, "result": {}}));
    assert_eq!(
        ev,
        [CanonicalEvent::Handshake {
            stage: Handshake::Initialized {
                appends_system_prompt: false,
            }
        }]
    );
    f.written(wire::new_session(2.into(), "/w"));
    let ev = f.out(json!({"id": 2, "result": {}}));
    assert_eq!(
        ev[0],
        CanonicalEvent::Handshake {
            stage: Handshake::Failed {}
        }
    );
}

#[test]
fn in_place_tool_updates_skip_unchanged_body_and_release_body_on_completion() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct Counting(AtomicUsize);
    impl Dialect for Counting {
        fn tool(&self, call: &Value) -> ItemBody {
            self.0.fetch_add(1, Ordering::Relaxed);
            PlainAcp.tool(call)
        }
    }

    let mut f = Feed::with(Counting(AtomicUsize::new(0)));
    f.session();
    f.prompt(2, "go");
    f.update(json!({
        "sessionUpdate": "tool_call",
        "toolCallId": "c1",
        "title": "write_file",
        "kind": "edit",
        "rawInput": {"path": "/tmp/a.txt", "content": "hello"}
    }));
    assert_eq!(f.mapper.dialect.0.load(Ordering::Relaxed), 1);

    // Progress updates changing only status / rawOutput must not re-run dialect.tool().
    let ev = f.update(json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": "c1",
        "status": "in_progress",
        "rawOutput": {"stdout": "step 1"}
    }));
    assert_eq!(ev, [CanonicalEvent::WorkObserved {}]);
    assert_eq!(f.mapper.dialect.0.load(Ordering::Relaxed), 1);

    // Duplicate rawOutput produces no progress and does not re-run dialect.tool().
    let ev = f.update(json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": "c1",
        "status": "in_progress",
        "rawOutput": {"stdout": "step 1"}
    }));
    assert!(ev.is_empty());
    assert_eq!(f.mapper.dialect.0.load(Ordering::Relaxed), 1);

    // Changing title re-runs dialect.tool() and emits the revised item.
    let ev = f.update(json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": "c1",
        "title": "write_file /tmp/a.txt"
    }));
    assert!(matches!(
        ev.as_slice(),
        [CanonicalEvent::ItemCompleted {
            item: Item {
                body: ItemBody::ToolCall { name, .. },
                ..
            }
        }] if name == "write_file /tmp/a.txt"
    ));
    assert_eq!(f.mapper.dialect.0.load(Ordering::Relaxed), 2);

    // Completing the tool releases both call and body from self.tools.
    let ev = f.update(json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": "c1",
        "status": "completed",
        "rawOutput": {"stdout": "done"}
    }));
    assert!(matches!(ev.as_slice(), [CanonicalEvent::ItemResult { .. }]));
    assert!(matches!(
        f.mapper.tools.get("c1"),
        Some(Tool {
            state: ToolState::Done,
            ..
        })
    ));
    assert_eq!(f.mapper.dialect.0.load(Ordering::Relaxed), 2);
}

#[test]
fn fast_chunk_path_matches_value_fallback_for_escapes_whitespace_and_edge_cases() {
    let lines = [
        // Standard text chunk with unicode escapes, extra whitespace, and extra fields.
        r#"  { "jsonrpc": "2.0", "method": "session/update", "extra": [1, 2], "params": { "sessionId": "ses-1", "update": { "sessionUpdate": "agent_message_chunk", "messageId": "m1", "content": { "type": "text", "text": "caf\u00e9 \n\"ok\"" }, "unused": true } } }  "#,
        // Thought chunk switching from text.
        r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"ses-1","update":{"sessionUpdate":"agent_thought_chunk","content":{"type":"text","text":"thinking\t..."}}}}"#,
        // Presence of `"id": null` is not a valid JSON-RPC 2.0 notification -> Raw.
        r#"{"jsonrpc":"2.0","id":null,"method":"session/update","params":{"sessionId":"ses-1","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"bad"}}}}"#,
        // Presence of `_meta` falls back cleanly.
        r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"ses-1","_meta":{"k":1},"update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"meta"}}}}"#,
    ];

    let run = |escape_keyword: bool| {
        let mut f = Feed::new();
        f.session();
        f.prompt(2, "go");
        let mut out = Vec::new();
        for (i, line) in lines.iter().enumerate() {
            let line = if escape_keyword {
                line.replace("_chunk", "\\u005fchunk")
            } else {
                (*line).to_owned()
            };
            let pos = 10_000 + (i as u64) * 1000;
            out.extend(f.mapper.evidence(RunEvidence::Out {
                offset: pos,
                line: line.as_bytes(),
                at_ms: pos as i64,
            }));
        }
        out
    };

    let normalize = |events: Vec<CanonicalEvent>| -> Vec<CanonicalEvent> {
        events
            .into_iter()
            .map(|e| match e {
                CanonicalEvent::Raw { at, json } => {
                    let parsed = serde_json::to_value(&json).unwrap();
                    CanonicalEvent::Raw {
                        at: chasm_model::SpoolPos { len: 0, ..at },
                        json: chasm_model::raw_json(parsed.to_string().as_bytes()),
                    }
                }
                other => other,
            })
            .collect()
    };

    let fast = run(false);
    let fallback = run(true);
    assert_eq!(normalize(fast.clone()), normalize(fallback));
    assert!(fast.iter().any(|e| matches!(
        e,
        CanonicalEvent::ItemDelta { delta: Delta::Text { text }, .. } if text == "café \n\"ok\""
    )));
    assert!(fast.iter().any(|e| matches!(e, CanonicalEvent::Raw { .. })));
}
