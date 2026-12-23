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
fn openai_summary_sections_stay_apart() {
    // Pi passes an OpenAI model's reasoning summary through as
    // thinking, ending each section with a blank line.
    let update = |ev: Value| json!({"type": "message_update", "assistantMessageEvent": ev});
    let delta = |d: &str| update(json!({"type": "thinking_delta", "contentIndex": 0, "delta": d}));
    let sections = [
        "**Reviewing alias mapping tests**",
        "\n\n",
        "**Running app",
        " clippy check**",
        "\n\n",
        "**Checking tests**\n\nThe tests cover both cases.",
        "\n\n",
    ];
    let summary = "**Reviewing alias mapping tests**\n\n**Running app clippy check**\n\n\
        **Checking tests**\n\nThe tests cover both cases.";
    let mut lines = vec![
        (0, pi("agent_start").1),
        (
            0,
            update(json!({"type": "thinking_start", "contentIndex": 0})),
        ),
    ];
    lines.extend(sections.iter().map(|d| (1, delta(d))));
    lines.push((
        2,
        update(json!({"type": "thinking_end", "contentIndex": 0, "content": summary})),
    ));
    let events = feed(&lines);
    let streamed: String = (events.iter())
        .filter_map(|e| match e {
            CanonicalEvent::ItemDelta {
                delta: Delta::Text { text },
                ..
            } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(streamed, format!("{summary}\n\n"));
    let done = events.iter().find_map(|e| match e {
        CanonicalEvent::ItemCompleted {
            item:
                Item {
                    body: ItemBody::Reasoning { text },
                    ..
                },
        } => Some(text.as_str()),
        _ => None,
    });
    assert_eq!(done, Some(summary));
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
fn cumulative_output_can_grow_without_changing_the_tail() {
    let output = "x".repeat(chasm_model::TAIL_MAX);
    let longer = format!("x{output}");
    let events = feed(&[
        (0, pi("agent_start").1),
        (0, bash_line("tool_execution_start", json!({}))),
        (10, bash_line("tool_execution_update", partial(&output))),
        (20, bash_line("tool_execution_update", partial(&longer))),
        (30, bash_line("tool_execution_update", partial(&longer))),
    ]);
    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(e, CanonicalEvent::WorkObserved {}))
            .count(),
        1
    );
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
fn commands_that_need_pis_terminal_ui_are_not_offered() {
    let list = json!([
        {"name": "mcp", "source": "extension",
            "sourceInfo": {"path": "builtin:mcp", "source": "builtin"}},
        {"name": "llama", "source": "extension",
            "sourceInfo": {"path": "builtin:llama.cpp", "source": "builtin"}},
        {"name": "llama", "source": "extension",
            "sourceInfo": {"path": "/ext/llama.ts", "scope": "user"}},
        {"name": "review", "source": "prompt"},
    ]);
    let names: Vec<_> = command_list(&list)
        .unwrap()
        .into_iter()
        .map(|c| (c.name, c.source))
        .collect();
    assert_eq!(
        names,
        [
            ("mcp".to_owned(), None),
            ("llama".to_owned(), Some(CommandSource::User)),
            ("review".to_owned(), None),
        ]
    );
}

#[test]
fn efforts_are_the_levels_pi_takes_for_the_model() {
    assert!(efforts(&json!({"reasoning": false})).is_empty());
    assert_eq!(
        efforts(&json!({"reasoning": true})),
        ["off", "minimal", "low", "medium", "high"]
    );
    // As Pi 1.8.0 describes deepseek-flash.
    let flash = json!({"reasoning": true, "thinkingLevelMap":
        {"minimal": null, "low": "low", "medium": null, "high": "high", "max": "max"}});
    assert_eq!(efforts(&flash), ["off", "low", "high", "max"]);
}

#[test]
fn subagent_extension_calls_become_native_subagents_with_child_items() {
    use chasm_model::{ItemBody, ScopeId, SubagentOutcome, TaskStatus};
    let messages1 = json!([
        {"role": "user", "content": "Task: Inspect the dock"},
        {"role": "assistant", "content": [
            {"type": "text", "text": "Looking"},
            {"type": "toolCall", "id": "t1", "name": "read", "arguments": {"path": "a.rs"}}
        ], "model": "openai/gpt"}
    ]);
    let messages2 = json!([
        {"role": "user", "content": "Task: Inspect the dock"},
        {"role": "assistant", "content": [
            {"type": "text", "text": "Looking"},
            {"type": "toolCall", "id": "t1", "name": "read", "arguments": {"path": "a.rs"}}
        ], "model": "openai/gpt"},
        {"role": "toolResult", "toolCallId": "t1", "toolName": "read",
            "content": [{"type": "text", "text": "fn main() {}"}], "isError": false},
        {"role": "assistant", "content": [{"type": "text", "text": "Done."}],
            "model": "openai/gpt"}
    ]);
    let details = |status: &str, messages: &Value| json!({
        "mode": "single",
        "isError": false,
        "results": [{
            "agent": "explore", "agentSource": "user", "task": "Inspect the dock",
            "status": status, "exitCode": null, "messages": messages, "stderr": "",
            "usage": {"input": 10, "output": 5, "cacheRead": 2, "cacheWrite": 0,
                "cost": {"total": 0}, "contextTokens": 15, "turns": 1},
            "model": "openai/gpt"
        }]
    });
    let events = feed(&[
        (0, pi("agent_start").1),
        (1, json!({"type": "tool_execution_start", "toolCallId": "c1",
            "toolName": "subagent", "args": {"agent": "explore", "task": "Inspect the dock"}})),
        (2, json!({"type": "tool_execution_update", "toolCallId": "c1",
            "toolName": "subagent", "partialResult": {
                "content": [{"type": "text", "text": "(running...)"}],
                "details": details("running", &messages1)
            }})),
        (3, json!({"type": "tool_execution_end", "toolCallId": "c1",
            "toolName": "subagent", "isError": false, "result": {
                "content": [{"type": "text", "text": "Done."}],
                "details": details("completed", &messages2)
            }})),
        (4, json!({ "type": "agent_settled", "aborted": false })),
    ]);
    let launch = events
        .iter()
        .find_map(|e| match e {
            CanonicalEvent::ItemCompleted { item } if matches!(item.body, ItemBody::Subagent { .. }) => {
                Some(item.clone())
            }
            _ => None,
        })
        .expect("a subagent launch item");
    let ItemBody::Subagent {
        task,
        description,
        prompt,
        agent,
        ..
    } = &launch.body
    else {
        unreachable!()
    };
    assert_eq!(task.as_ref().map(|t| t.0.as_str()), Some("c1"));
    assert_eq!(description, "Inspect the dock");
    assert_eq!(prompt, "Inspect the dock");
    assert_eq!(agent.agent_type.as_deref(), Some("explore"));
    assert!(
        events.iter().any(|e| matches!(
            e,
            CanonicalEvent::SubagentInfo { agent, .. }
                if agent.model.as_deref() == Some("openai/gpt")
        )),
        "{events:?}"
    );
    let statuses: Vec<_> = events
        .iter()
        .filter_map(|e| match e {
            CanonicalEvent::TaskUpdated { task } if task.id.0 == "c1" => Some(task.status),
            _ => None,
        })
        .collect();
    assert!(
        statuses.contains(&TaskStatus::Running) && statuses.contains(&TaskStatus::Completed),
        "{statuses:?}"
    );
    assert!(events.iter().any(|e| matches!(
        e,
        CanonicalEvent::SubagentReported { task, stats, .. }
            if task.0 == "c1" && stats.steps == Some(1) && stats.tokens == Some(17)
    )));
    let launch_result = events
        .iter()
        .find_map(|e| match e {
            CanonicalEvent::ItemResult { id, result } if *id == launch.id => Some(result),
            _ => None,
        })
        .expect("the launch result");
    assert_eq!(launch_result.outcome, ToolOutcome::Success);
    assert_eq!(launch_result.preview, "Done.");
    // Child messages live under the subagent's own scope, parented to its
    // launch card.
    let child: Vec<_> = events
        .iter()
        .filter_map(|e| match e {
            CanonicalEvent::ItemCompleted { item: item @ Item { scope: ScopeId::Agent { task }, .. } }
                if task.0 == "c1" =>
            {
                Some(item.clone())
            }
            _ => None,
        })
        .collect();
    assert!(child.iter().all(|i| i.parent.as_ref() == Some(&launch.id)));
    assert!(child.iter().any(|i| matches!(
        &i.body,
        ItemBody::AssistantText { text, .. } if text == "Looking"
    )));
    assert!(child.iter().any(|i| matches!(
        &i.body,
        ItemBody::ToolCall { name, .. } if name == "read"
    )));
    assert!(child.iter().any(|i| matches!(
        &i.body,
        ItemBody::AssistantText { text, .. } if text == "Done."
    )));
    assert!(events.iter().any(|e| matches!(
        e,
        CanonicalEvent::ItemResult { id, result }
            if id.tool_use_id() == Some("c1:t1")
                && result.preview == "fn main() {}"
                && result.outcome == ToolOutcome::Success
    )));
    // The launch item itself ended as completed without a background report.
    assert!(events.iter().any(|e| matches!(
        e,
        CanonicalEvent::SubagentReported { .. }
    )));
    let _ = SubagentOutcome::Finished;
}

#[test]
fn parallel_subagent_results_get_a_card_each_as_they_start() {
    use chasm_model::{ItemBody, TaskStatus};
    let details = |results: Value| json!({
        "mode": "parallel", "isError": false, "results": results
    });
    let result = |agent: &str, task: &str, status: &str| json!({
        "agent": agent, "agentSource": "user", "task": task, "status": status,
        "exitCode": 0, "messages": [
            {"role": "assistant", "content": [{"type": "text", "text": format!("{agent} done")}]}
        ], "stderr": "", "usage": {"input": 1, "output": 1, "cacheRead": 0,
            "cacheWrite": 0, "cost": {"total": 0}, "contextTokens": 2, "turns": 1},
        "model": "openai/gpt"
    });
    let events = feed(&[
        (0, pi("agent_start").1),
        (1, json!({"type": "tool_execution_start", "toolCallId": "c2",
            "toolName": "subagent", "args": {"tasks": [
                {"agent": "explore", "task": "One"},
                {"agent": "review", "task": "Two"}
            ]}})),
        (2, json!({"type": "tool_execution_update", "toolCallId": "c2",
            "toolName": "subagent", "partialResult": {
                "content": [{"type": "text", "text": "1/2"}],
                "details": details(json!([
                    result("explore", "One", "running"),
                    result("review", "Two", "pending")
                ]))
            }})),
        (3, json!({"type": "tool_execution_end", "toolCallId": "c2",
            "toolName": "subagent", "isError": false, "result": {
                "content": [{"type": "text", "text": "2/2 succeeded"}],
                "details": details(json!([
                    result("explore", "One", "completed"),
                    result("review", "Two", "completed")
                ]))
            }})),
        (4, json!({ "type": "agent_settled", "aborted": false })),
    ]);
    let cards: Vec<_> = events
        .iter()
        .filter_map(|e| match e {
            CanonicalEvent::ItemCompleted { item } if matches!(item.body, ItemBody::Subagent { .. }) => {
                Some(item.clone())
            }
            _ => None,
        })
        .collect();
    assert_eq!(cards.len(), 2);
    let tasks: Vec<_> = cards
        .iter()
        .filter_map(|c| match &c.body {
            ItemBody::Subagent { task, description, .. } => {
                Some((task.as_ref().unwrap().0.as_str(), description.as_str()))
            }
            _ => None,
        })
        .collect();
    assert_eq!(tasks, [("c2:0", "One"), ("c2:1", "Two")]);
    assert!(events.iter().any(|e| matches!(
        e,
        CanonicalEvent::TaskUpdated { task }
            if task.id.0 == "c2:1" && task.status == TaskStatus::Completed
    )));
}
