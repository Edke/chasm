use serde_json::json;

use super::*;

/// Feeds `steps`, each chasm's write (`true`) or Pi's line, and gives
/// the turns started and ended.
fn turns(steps: &[(bool, Value)]) -> (Vec<TurnId>, Vec<(TurnId, TurnOutcome)>) {
    let mut mapper = PiMapper::new(RunSeq(1));
    let (mut started, mut ended) = (Vec::new(), Vec::new());
    for (ix, (written, msg)) in steps.iter().enumerate() {
        let line = format!("{msg}\n");
        let ev = if *written {
            RunEvidence::In {
                req_id: ix as u128,
                bytes: line.as_bytes(),
                at_ms: ix as i64,
            }
        } else {
            RunEvidence::Out {
                offset: ix as u64 * 1000,
                line: line.as_bytes(),
                at_ms: ix as i64,
            }
        };
        for event in mapper.evidence(ev) {
            match event {
                CanonicalEvent::TurnStarted { turn, .. } => started.push(turn),
                CanonicalEvent::TurnEnded { turn, outcome } => ended.push((turn, outcome)),
                _ => {}
            }
        }
    }
    (started, ended)
}

fn prompt(id: &str) -> (bool, Value) {
    (true, json!({"id": id, "type": "prompt", "message": id}))
}

fn answer(id: &str, disposition: &str) -> (bool, Value) {
    let data = json!({"disposition": disposition});
    (
        false,
        json!({"id": id, "type": "response", "command": "prompt", "success": true, "data": data}),
    )
}

fn pi(kind: &str) -> (bool, Value) {
    (false, json!({"type": kind, "aborted": false}))
}

/// Feeds Pi's `lines`, a millisecond apart from `at_ms` each, and gives
/// every event.
fn feed(lines: &[(i64, Value)]) -> Vec<CanonicalEvent> {
    let mut mapper = PiMapper::new(RunSeq(1));
    let mut events = Vec::new();
    for (ix, (at_ms, msg)) in lines.iter().enumerate() {
        let line = format!("{msg}\n");
        events.extend(mapper.evidence(RunEvidence::Out {
            offset: ix as u64 * 1000,
            line: line.as_bytes(),
            at_ms: *at_ms,
        }));
    }
    events
}

fn bash_line(kind: &str, extra: Value) -> Value {
    let mut msg = json!({"type": kind, "toolCallId": "c1", "toolName": "bash",
        "args": {"command": "cargo test"}});
    for (k, v) in extra.as_object().unwrap() {
        msg[k] = v.clone();
    }
    msg
}

fn partial(text: &str) -> Value {
    json!({"partialResult": {"content": [{"type": "text", "text": text}]}})
}

#[test]
fn retry_preserves_output_limit_failure() {
    let events = feed(&[
        (0, pi("agent_start").1),
        (1, pi("auto_retry_start").1),
        (
            2,
            json!({"type":"message_end","message":{"role":"assistant","stopReason":"length"}}),
        ),
        (3, json!({"type":"auto_retry_end","success":true})),
        (4, pi("agent_settled").1),
    ]);
    assert!(
        matches!(
            events.last(),
            Some(CanonicalEvent::TurnEnded {
                outcome: TurnOutcome::Error { .. },
                ..
            })
        ),
        "{events:?}"
    );
}

#[test]
fn retry_rounds_jitter_and_omits_blank_reasons_and_zero_counts() {
    let events = feed(&[(
        0,
        json!({"type":"auto_retry_start","attempt":0,"maxAttempts":0,"delayMs":1234.5,"errorMessage":"  "}),
    )]);
    assert!(
        events.contains(&CanonicalEvent::ProviderRetry {
            retry: Some(chasm_model::ProviderRetry {
                delay_ms: Some(1235),
                ..Default::default()
            })
        }),
        "{events:?}"
    );
}

#[test]
fn successful_retry_clears_the_failed_message_before_settling() {
    let events = feed(&[
        (0, pi("agent_start").1),
        (
            1,
            json!({"type":"message_end","message":{"role":"assistant","stopReason":"error"}}),
        ),
        (2, pi("auto_retry_start").1),
        (3, json!({"type":"auto_retry_end","success":true})),
        (4, pi("agent_settled").1),
    ]);
    assert!(matches!(
        events.as_slice(),
        [
            ..,
            CanonicalEvent::ProviderRetry { retry: Some(_) },
            CanonicalEvent::ProviderRetry { retry: None },
            CanonicalEvent::TurnEnded {
                outcome: TurnOutcome::Completed {},
                ..
            }
        ]
    ));
}

#[test]
fn a_compaction_starts_and_ends_compacted_or_failed() {
    let start = json!({"type": "compaction_start", "reason": "threshold"});
    let compacted = json!({"type": "compaction_end", "reason": "threshold", "aborted": false,
        "willRetry": false, "result": {"tokensBefore": 900, "estimatedTokensAfter": 100}});
    let failed = json!({"type": "compaction_end", "reason": "threshold", "aborted": false,
        "willRetry": false, "errorMessage": "Auto-compaction failed: no"});
    let aborted = json!({"type": "compaction_end", "reason": "manual", "aborted": true,
        "willRetry": false});
    let events = feed(&[
        (0, start.clone()),
        (1, compacted),
        (2, start.clone()),
        (3, failed),
        (4, start),
        (5, aborted),
    ]);
    let compactions: Vec<_> = events
        .into_iter()
        .filter(|e| {
            matches!(
                e,
                CanonicalEvent::Compacting {}
                    | CanonicalEvent::Compacted { .. }
                    | CanonicalEvent::CompactFailed { .. }
            )
        })
        .collect();
    assert_eq!(
        compactions,
        [
            CanonicalEvent::Compacting {},
            CanonicalEvent::Compacted {
                pre_tokens: Some(900),
                post_tokens: Some(100)
            },
            CanonicalEvent::Compacting {},
            CanonicalEvent::CompactFailed {
                message: Some("Auto-compaction failed: no".into())
            },
            CanonicalEvent::Compacting {},
        ]
    );
}

#[test]
fn a_running_command_reports_its_output_and_exit_code() {
    let ended = json!({"result": {"content": [{"type": "text",
        "text": "a\nb\nc\n\nCommand exited with code 101"}]}, "isError": true});
    let events = feed(&[
        (0, pi("agent_start").1),
        (0, bash_line("tool_execution_start", json!({}))),
        (10, bash_line("tool_execution_update", partial("a\n"))),
        (50, bash_line("tool_execution_update", partial("a\nb\n"))),
        (60, bash_line("tool_execution_update", partial("a\nb\nc"))),
        (61, bash_line("tool_execution_update", partial("a\nb\nc"))),
        (
            200,
            bash_line("tool_execution_update", partial("a\nb\nc\n")),
        ),
        (300, bash_line("tool_execution_end", ended)),
    ]);
    let tails: Vec<_> = events
        .iter()
        .filter_map(|e| match e {
            CanonicalEvent::ToolProgress { tail, .. } => Some(tail.as_str()),
            _ => None,
        })
        .collect();
    // A line still being written waits for the interval; ended lines
    // show at once.
    assert_eq!(tails, ["a\n", "a\nb\n", "a\nb\nc\n"]);
    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(e, CanonicalEvent::WorkObserved {}))
            .count(),
        1
    );
    let result = events.iter().find_map(|e| match e {
        CanonicalEvent::ItemResult { result, .. } => Some(result),
        _ => None,
    });
    let result = result.expect("a result");
    assert_eq!(result.outcome, ToolOutcome::Error);
    assert_eq!(result.exit_code, Some(101));
}

#[test]
fn a_command_cut_short_by_the_turn_keeps_what_it_printed() {
    let events = feed(&[
        (0, pi("agent_start").1),
        (0, bash_line("tool_execution_start", json!({}))),
        (10, bash_line("tool_execution_update", partial("a\n"))),
        (20, bash_line("tool_execution_update", partial("a\nb\n"))),
        (30, json!({"type": "agent_settled", "aborted": true})),
    ]);
    let result = events.iter().find_map(|e| match e {
        CanonicalEvent::ItemResult { result, .. } => Some(result),
        _ => None,
    });
    let result = result.expect("a result");
    assert_eq!(result.outcome, ToolOutcome::Interrupted);
    assert_eq!(result.preview, "a\nb\n");
}

#[test]
fn a_steer_that_misses_the_run_is_a_turn_of_its_own() {
    let t = |n| TurnId { run: RunSeq(1), n };
    let done = TurnOutcome::Completed {};
    let (started, ended) = turns(&[
        prompt("a"),
        answer("a", "started"),
        pi("agent_start"),
        prompt("b"),
        pi("agent_settled"),
        answer("b", "started"),
        pi("agent_start"),
        pi("agent_settled"),
    ]);
    assert_eq!(started, [t(1), t(2)]);
    assert_eq!(ended, [(t(1), done.clone()), (t(2), done.clone())]);

    // A steer Pi took into the run ends with it.
    let (started, ended) = turns(&[
        prompt("a"),
        answer("a", "started"),
        pi("agent_start"),
        prompt("b"),
        answer("b", "queued"),
        pi("agent_settled"),
    ]);
    assert_eq!(started, [t(1), t(2)]);
    assert_eq!(ended, [(t(1), done.clone()), (t(2), done.clone())]);

    // One an extension's command took ends then.
    let (_, ended) = turns(&[
        prompt("a"),
        answer("a", "started"),
        pi("agent_start"),
        prompt("b"),
        pi("agent_settled"),
        answer("b", "handled"),
    ]);
    assert_eq!(ended, [(t(1), done.clone()), (t(2), done)]);
}

#[test]
fn a_refused_steer_ends_alone_and_the_run_goes_on() {
    let t = |n| TurnId { run: RunSeq(1), n };
    let refused = (
        false,
        json!({"id": "b", "type": "response", "command": "prompt", "success": false, "error": "no"}),
    );
    let (started, ended) = turns(&[
        prompt("a"),
        answer("a", "started"),
        pi("agent_start"),
        prompt("b"),
        refused,
        pi("agent_settled"),
    ]);
    assert_eq!(started, [t(1), t(2)]);
    assert_eq!(
        ended,
        [
            (
                t(2),
                TurnOutcome::Error {
                    message: "no".into()
                }
            ),
            (t(1), TurnOutcome::Completed {}),
        ]
    );
}

#[test]
fn a_steer_refused_before_the_run_starts_leaves_the_first_prompt() {
    let t = |n| TurnId { run: RunSeq(1), n };
    let refused = (
        false,
        json!({"id": "b", "type": "response", "command": "prompt", "success": false, "error": "no"}),
    );
    let (_, ended) = turns(&[
        prompt("a"),
        prompt("b"),
        refused,
        answer("a", "started"),
        pi("agent_start"),
        pi("agent_settled"),
    ]);
    assert_eq!(
        ended,
        [
            (
                t(2),
                TurnOutcome::Error {
                    message: "no".into()
                }
            ),
            (t(1), TurnOutcome::Completed {}),
        ]
    );
}

#[test]
fn a_dialog_waits_past_the_run_until_answered_or_given_up() {
    let mut mapper = PiMapper::new(RunSeq(1));
    let mut feed = |ms: i64, msg: Value| {
        let line = format!("{msg}\n");
        let ev = RunEvidence::Out {
            offset: ms as u64,
            line: line.as_bytes(),
            at_ms: ms,
        };
        mapper
            .evidence(ev)
            .into_iter()
            .filter_map(|event| match event {
                CanonicalEvent::RequestResolved { id, how } => Some((id.provider, how)),
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    let ask = |id: &str, timeout: Option<u64>| {
        json!({"type": "extension_ui_request", "id": id, "method": "confirm",
            "title": "Sure?", "timeout": timeout})
    };
    assert!(feed(1, ask("a", None)).is_empty());
    assert!(feed(2, ask("b", Some(100))).is_empty());
    let settled = json!({"type": "agent_settled", "aborted": false});
    assert!(feed(3, settled).is_empty());
    assert!(feed(50, json!({"type": "queue_update"})).is_empty());
    assert_eq!(
        feed(102, json!({"type": "queue_update"})),
        [("confirm:b".to_owned(), Resolution::Cancelled {})]
    );
}

#[test]
fn an_abort_after_the_run_finished_changes_nothing() {
    let (_, ended) = turns(&[
        prompt("a"),
        answer("a", "started"),
        pi("agent_start"),
        (true, json!({"id": "x", "type": "abort"})),
        pi("agent_settled"),
    ]);
    assert_eq!(ended[0].1, TurnOutcome::Completed {});
}

/// Feeds `steps` as [`turns`] does, and gives the replies, notes
/// (`note`-prefixed) and notices (`!`-prefixed) shown, the dialogs
/// closed, and `answered` where Pi answered a prompt itself.
fn shown(steps: &[(bool, Value)]) -> Vec<String> {
    let mut mapper = PiMapper::new(RunSeq(1));
    let mut shown = Vec::new();
    for (ix, (written, msg)) in steps.iter().enumerate() {
        let line = format!("{msg}\n");
        let ev = if *written {
            RunEvidence::In {
                req_id: ix as u128,
                bytes: line.as_bytes(),
                at_ms: ix as i64,
            }
        } else {
            RunEvidence::Out {
                offset: ix as u64 * 1000,
                line: line.as_bytes(),
                at_ms: ix as i64,
            }
        };
        for event in mapper.evidence(ev) {
            match event {
                CanonicalEvent::Noted {
                    notice: Notice::Note { text, .. },
                } => shown.push(format!("note {text}")),
                CanonicalEvent::ItemCompleted {
                    item:
                        Item {
                            body: ItemBody::AssistantText { text, .. },
                            ..
                        },
                } => shown.push(text),
                CanonicalEvent::AgentError { message } => shown.push(format!("!{message}")),
                CanonicalEvent::AnsweredLocally { .. } => shown.push("answered".to_owned()),
                CanonicalEvent::RequestResolved { id, how } => {
                    shown.push(format!("closed {} {how:?}", id.provider));
                }
                _ => {}
            }
        }
    }
    shown
}

fn command(id: &str, message: &str) -> (bool, Value) {
    (
        true,
        json!({"id": id, "type": "prompt", "message": message}),
    )
}

fn notify(message: &str, kind: &str) -> (bool, Value) {
    (
        false,
        json!({"type": "extension_ui_request", "id": "n", "method": "notify",
            "message": message, "notifyType": kind}),
    )
}

#[test]
fn a_commands_info_notices_are_its_reply() {
    // As Pi 1.9.0 answers `/mcp` in RPC mode.
    let status = "browsermcp: connected, 1 tools (codemode)\nfastmail: needs sign-in";
    let steps = [
        notify("startup chatter", "info"),
        command("p", "/mcp"),
        notify(&format!("{status}\n"), "info"),
        answer("p", "handled"),
        notify("later chatter", "info"),
    ];
    assert_eq!(shown(&steps), [status, "answered"]);
    let (_, ended) = turns(&steps);
    assert_eq!(ended[0].1, TurnOutcome::Completed {});
}

#[test]
fn a_command_that_shows_nothing_says_so() {
    assert_eq!(
        shown(&[command("p", "/rewind"), answer("p", "handled")]),
        [
            "note /rewind gave no output. Commands that open Pi's terminal UI don't work in chasm.",
            "answered"
        ]
    );
    // Its warning is its output.
    assert_eq!(
        shown(&[
            command("p", "/llama"),
            notify("/llama is available in interactive mode", "warning"),
            answer("p", "handled"),
        ]),
        ["!/llama is available in interactive mode", "answered"]
    );
    // A prompt template starts a run, which shows for itself.
    let started = [command("p", "/review this"), answer("p", "started")];
    assert!(shown(&started).is_empty());
    // A prompt that isn't a command shows nothing of its own.
    assert_eq!(
        shown(&[prompt("hello"), answer("hello", "handled")]),
        ["answered"]
    );
}

#[test]
fn a_commands_dialogs_close_when_pi_answers_it() {
    // `/mcp login`: Pi waits for a pasted redirect, and gives up on it
    // once the browser's sign-in came through.
    let input = json!({"type": "extension_ui_request", "id": "d", "method": "input",
        "title": "Waiting for sign-in to \"docs\""});
    assert_eq!(
        shown(&[
            command("p", "/mcp login docs"),
            notify(
                "Sign in to MCP server \"docs\" in your browser:\nhttps://x",
                "info"
            ),
            (false, input),
            notify("Signed in to MCP server \"docs\" (3 tools).", "info"),
            answer("p", "handled"),
        ]),
        [
            "Sign in to MCP server \"docs\" in your browser:\nhttps://x",
            "Signed in to MCP server \"docs\" (3 tools).",
            "closed input:d Cancelled",
            "answered",
        ]
    );
}

#[test]
fn chasm_subagent_maps_to_native_subagent_and_child_scope() {
    let mut mapper = PiMapper::new(RunSeq(1));
    let mut events = Vec::new();
    let feed = |mapper: &mut PiMapper, at_ms: i64, offset: u64, msg: Value| {
        let line = format!("{msg}\n");
        mapper.evidence(RunEvidence::Out {
            offset,
            line: line.as_bytes(),
            at_ms,
        })
    };

    events.extend(feed(&mut mapper, 100, 0, json!({"type": "agent_start"})));
    events.extend(feed(
        &mut mapper,
        110,
        10,
        json!({
            "type": "tool_execution_start",
            "toolCallId": "sub_1",
            "toolName": "subagent",
            "args": {"description": "Inspect readme", "prompt": "Read README.md"}
        }),
    ));
    // Deferred until the first update confirms chasm's extension.
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, CanonicalEvent::ItemStarted { .. }))
    );

    events.extend(feed(
        &mut mapper,
        115,
        20,
        json!({
            "type": "tool_execution_update",
            "toolCallId": "sub_1",
            "toolName": "subagent",
            "partialResult": {
                "content": [],
                "details": {
                    "chasmSubagent": 1,
                    "kind": "start",
                    "description": "Inspect readme",
                    "prompt": "Read README.md",
                    "model": "openai/gpt-5-mini",
                    "effort": "low"
                }
            }
        }),
    ));
    events.extend(feed(
        &mut mapper,
        120,
        30,
        json!({
            "type": "tool_execution_update",
            "toolCallId": "sub_1",
            "toolName": "subagent",
            "partialResult": {
                "content": [],
                "details": {
                    "chasmSubagent": 1,
                    "kind": "tool_start",
                    "toolCallId": "c1",
                    "toolName": "read",
                    "args": {"path": "README.md"}
                }
            }
        }),
    ));
    events.extend(feed(
        &mut mapper,
        130,
        40,
        json!({
            "type": "tool_execution_update",
            "toolCallId": "sub_1",
            "toolName": "subagent",
            "partialResult": {
                "content": [],
                "details": {
                    "chasmSubagent": 1,
                    "kind": "tool_end",
                    "toolCallId": "c1",
                    "toolName": "read",
                    "isError": false,
                    "text": "# Chasm"
                }
            }
        }),
    ));
    events.extend(feed(
        &mut mapper,
        140,
        50,
        json!({
            "type": "tool_execution_update",
            "toolCallId": "sub_1",
            "toolName": "subagent",
            "partialResult": {
                "content": [],
                "details": {
                    "chasmSubagent": 1,
                    "kind": "assistant_end",
                    "model": "openai/gpt-5-mini",
                    "thinking": "Checking title",
                    "text": "The README title is Chasm.",
                    "usage": {"totalTokens": 250}
                }
            }
        }),
    ));
    events.extend(feed(
        &mut mapper,
        150,
        60,
        json!({
            "type": "tool_execution_end",
            "toolCallId": "sub_1",
            "toolName": "subagent",
            "isError": false,
            "result": {
                "content": [{"type": "text", "text": "The README title is Chasm."}],
                "details": {
                    "chasmSubagent": 1,
                    "kind": "end",
                    "status": "completed",
                    "model": "openai/gpt-5-mini",
                    "effort": "low",
                    "durationMs": 40,
                    "turns": 1,
                    "toolCalls": 1,
                    "tokens": 250
                }
            }
        }),
    ));

    let task = chasm_model::TaskId("sub_1".to_owned());
    let agent_scope = ScopeId::Agent { task: task.clone() };
    assert!(events.iter().any(|e| matches!(
        e,
        CanonicalEvent::ItemCompleted { item }
            if matches!(&item.body, ItemBody::Subagent { description, .. } if description == "Inspect readme")
    )));
    assert!(events.iter().any(|e| matches!(
        e,
        CanonicalEvent::ItemCompleted { item }
            if item.scope == agent_scope
                && matches!(&item.body, ItemBody::ToolCall { name, input, .. }
                    if name == "read" && input["file_path"] == "README.md")
    )));
    assert!(events.iter().any(|e| matches!(
        e,
        CanonicalEvent::ItemCompleted { item }
            if item.scope == agent_scope
                && matches!(&item.body, ItemBody::AssistantText { text, .. } if text == "The README title is Chasm.")
    )));
    assert!(events.iter().any(|e| matches!(
        e,
        CanonicalEvent::TaskStep { task: t, state: chasm_model::StepState::Done, .. } if *t == task
    )));
    assert!(events.iter().any(|e| matches!(
        e,
        CanonicalEvent::TaskUpdated { task: t } if t.id == task && t.status == chasm_model::TaskStatus::Completed
    )));
    assert!(events.iter().any(|e| matches!(
        e,
        CanonicalEvent::ItemResult { id, result }
            if *id == ItemId::tool(RunSeq(1), "sub_1") && result.outcome == ToolOutcome::Success
    )));
}

#[test]
fn user_subagent_extension_stays_plain_tool_call() {
    let mut mapper = PiMapper::new(RunSeq(1));
    let mut events = Vec::new();
    let mut feed = |at_ms: i64, offset: u64, msg: Value| {
        let line = format!("{msg}\n");
        events.extend(mapper.evidence(RunEvidence::Out {
            offset,
            line: line.as_bytes(),
            at_ms,
        }));
    };

    feed(100, 0, json!({"type": "agent_start"}));
    feed(
        110,
        10,
        json!({
            "type": "tool_execution_start",
            "toolCallId": "u1",
            "toolName": "subagent",
            "args": {"agent": "scout", "task": "list files"}
        }),
    );
    feed(
        120,
        20,
        json!({
            "type": "tool_execution_end",
            "toolCallId": "u1",
            "toolName": "subagent",
            "isError": false,
            "result": {
                "content": [{"type": "text", "text": "found 3 files"}],
                "details": {"mode": "single", "results": []}
            }
        }),
    );

    assert!(!events.iter().any(|e| matches!(
        e,
        CanonicalEvent::ItemCompleted { item } if matches!(item.body, ItemBody::Subagent { .. })
    )));
    assert!(events.iter().any(|e| matches!(
        e,
        CanonicalEvent::ItemCompleted { item }
            if matches!(&item.body, ItemBody::ToolCall { name, .. } if name == "subagent")
    )));
}

#[test]
fn aborted_and_interrupted_subagent_ends_as_stopped() {
    let mut mapper = PiMapper::new(RunSeq(1));
    let mut events = Vec::new();
    let mut feed = |at_ms: i64, offset: u64, msg: Value| {
        let line = format!("{msg}\n");
        events.extend(mapper.evidence(RunEvidence::Out {
            offset,
            line: line.as_bytes(),
            at_ms,
        }));
    };

    feed(100, 0, json!({"type": "agent_start"}));
    feed(
        110,
        10,
        json!({
            "type": "tool_execution_start",
            "toolCallId": "s_abort",
            "toolName": "subagent",
            "args": {"description": "Long task", "prompt": "Sleep"}
        }),
    );
    feed(
        115,
        20,
        json!({
            "type": "tool_execution_update",
            "toolCallId": "s_abort",
            "toolName": "subagent",
            "partialResult": {
                "content": [],
                "details": {"chasmSubagent": 1, "kind": "start", "description": "Long task", "prompt": "Sleep"}
            }
        }),
    );
    feed(
        120,
        30,
        json!({
            "type": "tool_execution_end",
            "toolCallId": "s_abort",
            "toolName": "subagent",
            "isError": true,
            "result": {
                "content": [{"type": "text", "text": "Subagent was aborted"}],
                "details": {"chasmSubagent": 1, "kind": "end", "status": "aborted"}
            }
        }),
    );

    let task = chasm_model::TaskId("s_abort".to_owned());
    assert!(events.iter().any(|e| matches!(
        e,
        CanonicalEvent::TaskUpdated { task: t } if t.id == task && t.status == chasm_model::TaskStatus::Stopped
    )));
    assert!(events.iter().any(|e| matches!(
        e,
        CanonicalEvent::ItemResult { id, result }
            if *id == ItemId::tool(RunSeq(1), "s_abort") && result.outcome == ToolOutcome::Interrupted
    )));
}

#[test]
fn fast_message_update_matches_value_fallback_for_escapes_whitespace_and_edge_cases() {
    let lines = [
        r#"  { "type": "message_update", "usage": { "input": 10, "cost": { "total": 0.01 } }, "assistantMessageEvent": { "type": "thinking_delta", "contentIndex": 0, "delta": "hm\u2026" } }  "#,
        r#"{"type":"message_update","usage":{"input":0},"assistantMessageEvent":{"type":"text_delta","contentIndex":1,"delta":"caf\u00e9\n\"hi\""}}"#,
        r#"{"type":"message_update","assistantMessageEvent":{"type":"toolcall_delta","contentIndex":2,"delta":"ignored"}}"#,
        r#"{"type":"message_update","assistantMessageEvent":{"type":"text_end","contentIndex":1,"content":"caf\u00e9\n\"hi\""}}"#,
        // Non-u64 contentIndex falls back to Value cleanly.
        r#"{"type":"message_update","assistantMessageEvent":{"type":"text_delta","contentIndex":-1,"delta":"neg"}}"#,
    ];

    let run = |escape_keyword: bool| {
        let mut mapper = PiMapper::new(RunSeq(1));
        let mut out = Vec::new();
        for (i, line) in lines.iter().enumerate() {
            let line = if escape_keyword {
                line.replace("message_update", "message\\u005fupdate")
            } else {
                (*line).to_owned()
            };
            out.extend(mapper.evidence(RunEvidence::Out {
                offset: i as u64,
                line: line.as_bytes(),
                at_ms: i as i64,
            }));
        }
        out
    };

    let fast = run(false);
    let fallback = run(true);
    assert_eq!(fast, fallback);
    assert!(fast.iter().any(|e| matches!(
        e,
        CanonicalEvent::ItemDelta { delta: Delta::Text { text }, .. } if text == "café\n\"hi\""
    )));
}
