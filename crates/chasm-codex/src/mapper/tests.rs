use serde_json::json;

use super::*;

#[test]
fn speed_catalog_unifies_legacy_and_named_tiers_without_selecting_one() {
    let models = model_list(&json!([{"model":"m","defaultServiceTier":"priority",
        "serviceTiers":[{"id":"priority","name":"Fast","description":"2x usage"},{"id":"default"}],
        "additionalSpeedTiers":["fast","ultrafast","", "ultrafast"]},
        {"model":"legacy","additionalSpeedTiers":["fast"]}, {"model":"plain"}]));
    assert_eq!(models[0].speeds.len(), 2);
    assert_eq!(models[0].speeds[0].description, "2x usage");
    assert_eq!(models[0].speeds[1].id, "ultrafast");
    assert_eq!(models[1].speeds[0].id, "priority");
    assert!(models[2].speeds.is_empty());
}

#[test]
fn a_tier_is_explicitly_cleared_and_a_refusal_is_answered() {
    let [open, mut opened] = opened();
    opened.1["result"]["serviceTier"] = json!("fast");
    let standard = wire::set_speed("s", "T", chasm_model::STANDARD);
    assert_eq!(standard["params"].get("serviceTier"), Some(&Value::Null));
    assert!(
        wire::set_effort("e", "T", "low")["params"]
            .get("serviceTier")
            .is_none()
    );
    let events = feed(&[
        open,
        opened,
        (true, standard),
        (false, json!({"id":"s","result":{}})),
        (true, wire::set_speed("t", "T", "priority")),
        (false, json!({"id":"t","error":{"message":"denied"}})),
    ]);
    let tiers: Vec<_> = events
        .iter()
        .filter_map(|e| match e {
            CanonicalEvent::Speed { report } => Some(report.tier.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(tiers, ["priority", "default"]);
    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(e, CanonicalEvent::ChoiceAnswered {}))
            .count(),
        2
    );
}

/// Feeds `steps`, each chasm's write (`true`) or Codex's line, and
/// gives every event.
fn feed(steps: &[(bool, Value)]) -> Vec<CanonicalEvent> {
    let mut mapper = CodexMapper::new(RunSeq(1));
    let mut events = Vec::new();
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
        events.extend(mapper.evidence(ev));
    }
    events
}

/// A clear starts the turn of the prompt that asked for it, and Codex's
/// new thread becomes the run's: what came of the old one is no longer
/// its.
#[test]
fn a_clear_moves_the_run_to_a_new_thread() {
    let [open, opened] = opened();
    let action: chasm_model::ActionId = "01ARZ3NDEKTSV4RRFFQ69G5FAV".parse().unwrap();
    let clear = wire::clear(action, &open.1).unwrap();
    let id = clear["id"].clone();
    let events = feed(&[
        open,
        opened,
        (true, clear),
        // The new thread's news before Codex answers isn't the run's.
        (
            false,
            json!({"method": "thread/goal/cleared", "params": {"threadId": "U"}}),
        ),
        (
            false,
            json!({"id": id, "result": {"thread": {"id": "U"}, "model": "m"}}),
        ),
        (
            true,
            json!({"id": "p", "method": "turn/start", "params": {"threadId": "U", "input": []}}),
        ),
        (
            false,
            json!({"method": "turn/started", "params": {"threadId": "U", "turn": {"id": "t2"}}}),
        ),
    ]);
    let cleared: Vec<_> = events
        .iter()
        .filter_map(|e| match e {
            CanonicalEvent::TurnStarted { cause, .. } => Some(format!("{cause:?}")),
            CanonicalEvent::ContextReset { cause } => Some(format!("{cause:?}")),
            CanonicalEvent::Goal { goal: None } => Some("no goal".into()),
            CanonicalEvent::RunStarted {
                provider_session, ..
            } => provider_session.clone(),
            CanonicalEvent::Handshake {
                stage: Handshake::Ready { session },
            } => Some(format!("ready {session}")),
            CanonicalEvent::TurnEnded { outcome, .. } => Some(format!("{outcome:?}")),
            CanonicalEvent::TurnNamed { native, .. } => Some(native.clone()),
            CanonicalEvent::ItemCompleted { item } => Some(format!("{:?}", item.body.kind())),
            _ => None,
        })
        .collect();
    assert_eq!(
        cleared,
        [
            "T".to_owned(),
            "ready T".into(),
            format!("Prompt {{ action: Some({action:?}), message: None }}"),
            "Clear".into(),
            "no goal".into(),
            "U".into(),
            "ready U".into(),
            "Completed".into(),
            "Prompt { action: None, message: Some(\"p\") }".into(),
            "UserMessage".into(),
            "t2".into(),
        ]
    );
}

#[test]
fn a_clear_codex_refused_ends_its_turn_with_the_error() {
    let [open, opened] = opened();
    let action: chasm_model::ActionId = "01ARZ3NDEKTSV4RRFFQ69G5FAV".parse().unwrap();
    let clear = wire::clear(action, &open.1).unwrap();
    let id = clear["id"].clone();
    let events = feed(&[
        open,
        opened,
        (true, clear),
        (false, json!({"id": id, "error": {"message": "nope"}})),
    ]);
    assert_eq!(
        ends(&events),
        [TurnOutcome::Error {
            message: "Codex can't start a new thread: nope".into()
        }]
    );
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, CanonicalEvent::ContextReset { .. }))
    );
}

#[test]
fn the_thread_s_goal_is_reported_and_a_change_codex_refused_noted() {
    let [open, opened] = opened();
    let updated = |status: &str| {
        json!({"method": "thread/goal/updated", "params": {"threadId": "T", "turnId": null,
            "goal": {"threadId": "T", "objective": "ship it", "status": status,
                     "tokenBudget": 50000, "tokensUsed": 1200, "timeUsedSeconds": 75,
                     "createdAt": 1, "updatedAt": 2}}})
    };
    let events = feed(&[
        open,
        opened,
        (false, updated("budgetLimited")),
        // Another thread's goal isn't the run's.
        (
            false,
            json!({"method": "thread/goal/cleared", "params": {"threadId": "U"}}),
        ),
        (
            false,
            json!({"method": "thread/goal/cleared", "params": {"threadId": "T"}}),
        ),
        (
            true,
            json!({"id": "g", "method": "thread/goal/set", "params": {"threadId": "T", "status": "paused"}}),
        ),
        (
            false,
            json!({"id": "g", "error": {"code": -32600, "message": "no goal exists"}}),
        ),
    ]);
    let goals: Vec<_> = events
        .iter()
        .filter_map(|e| match e {
            CanonicalEvent::Goal { goal } => Some(goal.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(
        goals,
        [
            Some(Goal {
                objective: "ship it".into(),
                status: GoalStatus::BudgetLimited,
                tokens_used: 1200,
                token_budget: Some(50_000),
                time_used_secs: 75,
            }),
            None,
        ]
    );
    assert!(events.iter().any(|e| matches!(e,
        CanonicalEvent::AgentError { message } if message.contains("no goal exists"))));
}

fn turn_start(id: &str) -> (bool, Value) {
    (
        true,
        json!({"id": id, "method": "turn/start", "params": {"threadId": "T", "input": [{"type": "text", "text": "hi"}]}}),
    )
}

fn ends(events: &[CanonicalEvent]) -> Vec<TurnOutcome> {
    events
        .iter()
        .filter_map(|e| match e {
            CanonicalEvent::TurnEnded { outcome, .. } => Some(outcome.clone()),
            _ => None,
        })
        .collect()
}

/// chasm opening thread `T`, and Codex's answer.
fn opened() -> [(bool, Value); 2] {
    [
        (
            true,
            json!({"id": "o", "method": "thread/start", "params": {"cwd": "/w"}}),
        ),
        (
            false,
            json!({"id": "o", "result": {"thread": {"id": "T"}, "model": "m", "reasoningEffort": "high"}}),
        ),
    ]
}

fn command(status: &str, rest: Value) -> Value {
    let mut item = json!({"type": "commandExecution", "id": "c1",
        "command": "/bin/zsh -lc 'cargo test'", "cwd": "/w", "status": status,
        "aggregatedOutput": null, "exitCode": null});
    for (k, v) in rest.as_object().unwrap() {
        item[k] = v.clone();
    }
    item
}

/// A command that prints `a` and `b`, then what `end` sends.
fn printing(end: impl IntoIterator<Item = (bool, Value)>) -> Vec<CanonicalEvent> {
    let mut steps = opened().to_vec();
    steps.extend([
        turn_start("s"),
        (
            false,
            json!({"method":"turn/started","params":{"turn":{"id":"t"}}}),
        ),
        (
            false,
            json!({"method": "item/started", "params": {"threadId": "T", "turnId": "t",
                "item": command("inProgress", json!({}))}}),
        ),
    ]);
    for delta in ["a\n", "b\n"] {
        steps.push((
            false,
            json!({"method": "item/commandExecution/outputDelta",
                "params": {"threadId": "T", "turnId": "t", "itemId": "c1", "delta": delta}}),
        ));
    }
    steps.extend(end);
    feed(&steps)
}

fn results(events: &[CanonicalEvent]) -> Vec<&ToolResult> {
    events
        .iter()
        .filter_map(|e| match e {
            CanonicalEvent::ItemResult { result, .. } => Some(result),
            _ => None,
        })
        .collect()
}

#[test]
fn output_deltas_count_even_without_a_tail_update() {
    let mut steps = opened().to_vec();
    steps.push(turn_start("s"));
    for item in [
        command("inProgress", json!({})),
        json!({"id": "edit", "type": "fileChange", "status": "inProgress", "changes": []}),
        json!({"id": "mcp", "type": "mcpToolCall", "status": "inProgress", "server": "s", "tool": "read"}),
    ] {
        steps.push((
            false,
            json!({"method": "item/started", "params": {"threadId": "T", "turnId": "t",
            "item": item}}),
        ));
    }
    for (method, item, delta) in [
        ("item/commandExecution/outputDelta", "c1", "a"),
        ("item/commandExecution/outputDelta", "c1", "b"),
        ("item/fileChange/outputDelta", "edit", "c"),
        ("item/fileChange/patchUpdated", "edit", ""),
        ("item/mcpToolCall/progress", "mcp", ""),
        ("item/commandExecution/outputDelta", "c1", ""),
        ("item/commandExecution/outputDelta", "unknown", "d"),
    ] {
        steps.push((
            false,
            json!({"method": method,
            "params": {"threadId": "T", "turnId": "t", "itemId": item, "delta": delta}}),
        ));
    }
    let events = feed(&steps);
    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(e, CanonicalEvent::ToolProgress { .. }))
            .count(),
        1
    );
    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(e, CanonicalEvent::WorkObserved {}))
            .count(),
        4
    );
}

#[test]
fn a_running_command_reports_its_output_and_exit_code() {
    let events = printing([(
        false,
        json!({"method": "item/completed", "params": {"threadId": "T", "turnId": "t",
            "item": command("failed", json!({"aggregatedOutput": "a\nb\n", "exitCode": 101}))}}),
    )]);
    let tails: Vec<_> = events
        .iter()
        .filter_map(|e| match e {
            CanonicalEvent::ToolProgress { tail, .. } => Some(tail.as_str()),
            _ => None,
        })
        .collect();
    // Each line it ends shows at once.
    assert_eq!(tails, ["a\n", "a\nb\n"]);
    let [result] = results(&events)[..] else {
        panic!("{events:?}");
    };
    assert_eq!(result.outcome, ToolOutcome::Error);
    assert_eq!(result.exit_code, Some(101));
}

#[test]
fn an_interrupted_command_keeps_what_it_printed() {
    let events = printing([
        (
            false,
            json!({"method": "turn/completed", "params": {"threadId": "T",
            "turn": {"id": "t", "status": "interrupted"}}}),
        ),
        (true, wire::list_terminals("list", "T")),
        (
            false,
            json!({"id":"list","result":{"data":[],"nextCursor":null}}),
        ),
    ]);
    let [result] = results(&events)[..] else {
        panic!("{events:?}");
    };
    assert_eq!(result.outcome, ToolOutcome::Interrupted);
    assert_eq!(result.preview, "a\nb\n");
}

#[test]
fn a_terminal_finishing_before_the_list_reply_is_not_resurrected() {
    let events = printing([
        (
            false,
            json!({"method":"turn/completed","params":{"turn":{"id":"t","status":"completed"}}}),
        ),
        (true, wire::list_terminals("list", "T")),
        (
            false,
            json!({"method":"item/completed","params":{"turnId":"t","item":command("completed",json!({"exitCode":0}))}}),
        ),
        (
            false,
            json!({"id":"list","result":{"data":[{"itemId":"c1","processId":"12"}]}}),
        ),
    ]);
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, CanonicalEvent::TaskUpdated { .. }))
    );
    let [result] = results(&events)[..] else {
        panic!("{events:?}")
    };
    assert_eq!(result.preview, "a\nb\n");
    assert_eq!(result.exit_code, Some(0));
}

#[test]
fn a_failed_inventory_interrupts_but_preserves_draining_output() {
    let events = printing([
        (
            false,
            json!({"method":"turn/completed","params":{"turn":{"id":"t","status":"completed"}}}),
        ),
        (true, wire::list_terminals("list", "T")),
        (
            false,
            json!({"id":"list","error":{"message":"unsupported"}}),
        ),
        (
            false,
            json!({"method":"item/commandExecution/outputDelta","params":{"turnId":"t","itemId":"c1","delta":"last\n"}}),
        ),
        (
            false,
            json!({"method":"item/completed","params":{"turnId":"t","item":command("completed",json!({"exitCode":0}))}}),
        ),
    ]);
    assert_eq!(results(&events)[0].outcome, ToolOutcome::Interrupted);
    assert!(events.iter().any(
        |e| matches!(e,CanonicalEvent::AgentError{message} if message.contains("unsupported"))
    ));
    assert!(events.iter().any(|e|matches!(e,CanonicalEvent::ItemCompleted{item:Item{body:ItemBody::ToolCall{result:Some(r),..},..}} if r.preview=="a\nb\nlast\n")));
}

#[test]
fn stop_rechecks_the_process_owner() {
    let mut mapper = CodexMapper::new(RunSeq(1));
    let [open, ready] = opened();
    let task = wire::terminal_task("T", "12", "c1");
    let check = wire::check_terminal("action", &task).unwrap();
    for (written, msg) in [
        open,
        ready,
        turn_start("s"),
        (
            false,
            json!({"method":"item/started","params":{"item":command("inProgress",json!({}))}}),
        ),
        (
            false,
            json!({"method":"turn/completed","params":{"turn":{"id":"t","status":"completed"}}}),
        ),
        (true, wire::list_terminals("list", "T")),
        (
            false,
            json!({"id":"list","result":{"data":[{"itemId":"c1","processId":"12"}]}}),
        ),
        (true, check.clone()),
        (
            false,
            json!({"id":check["id"],"result":{"data":[{"itemId":"other","processId":"12"}]}}),
        ),
    ] {
        if written {
            mapper.written(&msg, 0, &mut Vec::new())
        } else {
            mapper.out(&StdoutLine::new(0, &wire::line(&msg), 0), &mut Vec::new())
        }
    }
    assert!(mapper.pending_control().is_none());
}

#[test]
fn terminal_exit_can_precede_the_stop_response() {
    let task = wire::terminal_task("T", "12", "c1");
    for (stopped, code, outcome, status) in [
        (true, -1, ToolOutcome::Interrupted, TaskStatus::Stopped),
        (false, -1, ToolOutcome::Error, TaskStatus::Failed),
        (true, 0, ToolOutcome::Success, TaskStatus::Completed),
    ] {
        let events = printing([
            (
                false,
                json!({"method":"turn/completed","params":{"turn":{"id":"t","status":"completed"}}}),
            ),
            (true, wire::list_terminals("list", "T")),
            (
                false,
                json!({"id":"list","result":{"data":[{"itemId":"c1","processId":"12"}]}}),
            ),
            (true, wire::terminate_terminal("stop", &task).unwrap()),
            (true, wire::terminate_terminal("second", &task).unwrap()),
            (
                false,
                json!({"method":"item/completed","params":{"turnId":"t","item":command("completed",json!({"exitCode":code}))}}),
            ),
            (
                false,
                json!({"id":"second:c1","result":{"terminated":false}}),
            ),
            (
                false,
                json!({"id":"stop:c1","result":{"terminated":stopped}}),
            ),
        ]);
        let [result] = results(&events)[..] else {
            panic!("{events:?}")
        };
        assert_eq!(result.outcome, outcome);
        assert!(
            events.iter().any(
                |e| matches!(e, CanonicalEvent::TaskUpdated { task } if task.status == status)
            )
        );
    }
}

#[test]
fn steer_pickup_is_the_matching_user_item_not_the_rpc_response() {
    let [open, opened] = opened();
    let action = "01ARZ3NDEKTSV4RRFFQ69G5FAV".parse().unwrap();
    let echo = |thread: &str, turn: &str| {
        (
            false,
            json!({
                "method": "item/started", "params": {"threadId": thread, "turnId": turn,
                    "item": {"id": "u", "type": "userMessage", "clientId": action}}
            }),
        )
    };
    let mut steps = vec![
        open,
        opened,
        turn_start("a"),
        (false, json!({"id":"a","result":{"turn":{"id":"t"}}})),
        (
            true,
            wire::steer(
                "s",
                "T",
                "t",
                action,
                vec![json!({"type":"text","text":"more"})],
            ),
        ),
        (false, json!({"id":"s","result":{"turnId":"t"}})),
        echo("child", "t"),
        echo("T", "other"),
    ];
    let before = feed(&steps);
    assert!(
        before
            .iter()
            .any(|e| matches!(e, CanonicalEvent::SteerPending { action: a, .. } if *a == action))
    );
    assert!(
        before
            .iter()
            .any(|e| matches!(e, CanonicalEvent::ItemCompleted { item }
        if item.id == ItemId::for_action(action) && item.status == ItemStatus::Complete))
    );
    assert!(
        !before
            .iter()
            .any(|e| matches!(e, CanonicalEvent::UserMessageRecorded { .. }))
    );
    steps.push(echo("T", "t"));
    assert_eq!(
        &feed(&steps)[before.len()..],
        &[CanonicalEvent::UserMessageRecorded { action }]
    );
}

#[test]
fn a_refused_steer_is_a_notice_and_leaves_the_turn_running() {
    let mut steps = opened().to_vec();
    steps.extend([
        turn_start("a"),
        (
            true,
            json!({"id": "s", "method": "turn/steer", "params": {"threadId": "T", "expectedTurnId": "t", "input": [{"type": "text", "text": "more"}]}}),
        ),
        (
            false,
            json!({"id": "s", "error": {"code": -1, "message": "no active turn"}}),
        ),
    ]);
    let events = feed(&steps);
    // Only the steer's turn ends, as an error; the running one goes on.
    assert!(matches!(
        ends(&events).as_slice(),
        [TurnOutcome::Error { .. }]
    ));
    let steer = events.iter().find_map(|e| match e {
        CanonicalEvent::TurnStarted {
            turn,
            cause: TurnCause::Steer { .. },
        } => Some(*turn),
        _ => None,
    });
    assert!(
        events
            .iter()
            .any(|e| matches!(e, CanonicalEvent::TurnEnded { turn, .. } if Some(*turn) == steer))
    );
}

#[test]
fn a_null_effort_is_the_default() {
    let mut steps = opened().to_vec();
    steps.push((
        false,
        json!({"method": "thread/settings/updated", "params": {"threadId": "T", "threadSettings": {"model": "m", "effort": null}}}),
    ));
    let efforts: Vec<_> = feed(&steps)
        .into_iter()
        .filter_map(|e| match e {
            CanonicalEvent::Effort { effort } => Some(effort),
            _ => None,
        })
        .collect();
    assert_eq!(efforts, [Some("high".to_owned()), None]);
}

#[test]
fn a_network_approval_shows_where_it_goes() {
    let events = feed(&[
        turn_start("a"),
        (
            false,
            json!({"id": 7, "method": "item/commandExecution/requestApproval", "params": {
                "threadId": "T", "turnId": "t", "itemId": "i",
                "networkApprovalContext": {"host": "example.com", "protocol": "https"},
                "availableDecisions": ["accept", "acceptForSession", "cancel"]}}),
        ),
    ]);
    let req = events.iter().find_map(|e| match e {
        CanonicalEvent::RequestOpened { req, .. } => Some(req.clone()),
        _ => None,
    });
    let Some(Request::Approval {
        tool,
        input,
        always,
        ..
    }) = req
    else {
        panic!("an approval");
    };
    assert_eq!(tool, "Network");
    assert_eq!(input["host"], "example.com");
    assert!(always.is_some());
}

#[test]
fn a_refused_turn_does_not_change_the_threads_approvals() {
    let [open, mut opened] = opened();
    opened.1["result"]["approvalPolicy"] = json!("never");
    let mut start = turn_start("a");
    start.1["params"]["approvalPolicy"] = json!("on-request");
    let events = feed(&[
        open,
        opened,
        start,
        (
            false,
            json!({"id":"a","error":{"message":"invalid thread settings override"}}),
        ),
    ]);
    let modes: Vec<_> = events
        .iter()
        .filter_map(|e| match e {
            CanonicalEvent::Mode { mode } => Some(mode.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(modes, ["bypassPermissions"]);
}

#[test]
fn a_refused_turn_ends_with_codex_s_error() {
    let events = feed(&[
        turn_start("a"),
        (
            false,
            json!({"id": "a", "error": {"code": -32600, "message": "thread not found"}}),
        ),
    ]);
    assert_eq!(
        ends(&events),
        [TurnOutcome::Error {
            message: "thread not found".into()
        }]
    );
}

#[test]
fn retry_progress_is_distinct_from_ratios_in_diagnostics() {
    let cases = [
        "Rate limit 10/100 requests on 2026/12/05",
        "01/05/2026 connection reset",
        "timeout 1/2s",
        "HTTP/2 stream error (2/5)",
        "POST https://api.openai.com/v1/responses failed: Reconnecting... 2/5",
        "Attempt 2/5: overloaded",
        "Connection dropped (2/5): EOF",
        "reconnecting... 2/5",
    ];
    let got = cases.map(|message| {
        let r = provider_retry(&json!({"message":message}));
        (r.attempt, r.max_attempts, r.reason)
    });
    assert_eq!(
        got,
        [
            (None, None, Some(cases[0].into())),
            (None, None, Some(cases[1].into())),
            (None, None, Some(cases[2].into())),
            (Some(2), Some(5), Some("HTTP/2 stream error".into())),
            (
                Some(2),
                Some(5),
                Some("POST https://api.openai.com/v1/responses failed".into())
            ),
            (Some(2), Some(5), Some("overloaded".into())),
            (Some(2), Some(5), Some("Connection dropped: EOF".into())),
            (Some(2), Some(5), None)
        ]
    );
}

#[test]
fn retries_use_the_progress_in_codex_messages_and_the_detail_when_available() {
    let events = feed(&[
        turn_start("a"),
        (
            false,
            json!({"method":"error", "params":{"willRetry":true, "error":{
            "message":"Reconnecting... 2/5", "additionalDetails":"Disconnected"}}}),
        ),
        (
            false,
            json!({"method":"error", "params":{"willRetry":true, "error":{
            "message":"waiting for network"}}}),
        ),
    ]);
    let retries: Vec<_> = events
        .iter()
        .filter_map(|event| match event {
            CanonicalEvent::ProviderRetry { retry: Some(r) } => {
                Some((r.attempt, r.max_attempts, r.delay_ms, r.reason.as_deref()))
            }
            _ => None,
        })
        .collect();
    assert_eq!(
        retries,
        [
            (Some(2), Some(5), None, Some("Disconnected")),
            (None, None, None, Some("waiting for network")),
        ]
    );
}

#[test]
fn a_failed_turn_carries_the_error_codex_gave_up_on() {
    let events = feed(&[
        turn_start("a"),
        (
            false,
            json!({"method": "error", "params": {"error": {"message": "retrying"}, "willRetry": true}}),
        ),
        (
            false,
            json!({"method": "error", "params": {"error": {"message": "429 too many"}, "willRetry": false}}),
        ),
        (
            false,
            json!({"method": "turn/completed", "params": {"turn": {"id": "t", "status": "failed", "error": null}}}),
        ),
    ]);
    assert_eq!(
        ends(&events),
        [TurnOutcome::Error {
            message: "429 too many".into()
        }]
    );
}

/// Recorded from codex-cli 0.178.0 with an empty CODEX_HOME: five
/// refused WebSocket calls, a fall back to HTTPS, five more, then the end.
#[test]
fn a_turn_refused_as_unauthorized_ends_signed_out_without_its_retries() {
    let refused = |n: u32, will_retry: bool, url: &str| {
        let info = match will_retry {
            true => json!({"responseStreamDisconnected": {"httpStatusCode": 401}}),
            false => json!({"httpConnectionFailed": {"httpStatusCode": 401}}),
        };
        let detail = format!(
            "unexpected status 401 Unauthorized: Missing bearer or basic authentication in \
             header, url: {url}, cf-ray: a6d761bd3fdaa2e2-HEL"
        );
        let message = match will_retry {
            true => format!("Reconnecting... {n}/5"),
            false => detail.clone(),
        };
        (
            false,
            json!({"method": "error", "params": {"error": {"message": message,
                "codexErrorInfo": info, "additionalDetails": detail},
                "willRetry": will_retry, "threadId": "T", "turnId": "t"}}),
        )
    };
    let mut steps = vec![turn_start("a")];
    steps.extend((2..=5).map(|n| refused(n, true, "wss://api.openai.com/v1/responses")));
    steps.push((
        false,
        json!({"method": "warning", "params": {"threadId": "T", "message":
            "Falling back from WebSockets to HTTPS transport. unexpected status 401 \
             Unauthorized: Missing bearer or basic authentication in header"}}),
    ));
    steps.extend((1..=5).map(|n| refused(n, true, "https://api.openai.com/v1/responses")));
    steps.push(refused(0, false, "https://api.openai.com/v1/responses"));
    steps.push((
        false,
        json!({"method": "turn/completed", "params": {"threadId": "T", "turn": {"id": "t",
            "status": "failed", "error": {"message": "unexpected status 401 Unauthorized",
            "codexErrorInfo": {"httpConnectionFailed": {"httpStatusCode": 401}}}}}}),
    ));
    let events = feed(&steps);
    assert_eq!(ends(&events), [TurnOutcome::SignedOut {}]);
    assert!(!events.iter().any(|e| matches!(
        e,
        CanonicalEvent::ProviderRetry { .. } | CanonicalEvent::AgentError { .. }
    )));
}

/// What shows of an automatic review that Codex reports as `message`,
/// then as `status` with `rationale`.
fn review_errors(message: Option<&str>, status: &str, rationale: Option<&str>) -> Vec<String> {
    let review = |method: &str, review: Value| {
        (
            false,
            json!({"method": method, "params": {"threadId": "T", "turnId": "t", "reviewId": "r",
                "targetItemId": "x", "review": review,
                "action": {"type": "command", "source": "unifiedExec", "command": "ls", "cwd": "/w"}}}),
        )
    };
    let [open, opened] = opened();
    let mut steps = vec![
        open,
        opened,
        turn_start("a"),
        review(
            "item/autoApprovalReview/started",
            json!({"status": "inProgress"}),
        ),
    ];
    steps.extend(message.map(|message| {
        (
            false,
            json!({"method": "guardianWarning", "params": {"threadId": "T", "message": message}}),
        )
    }));
    steps.push(review(
        "item/autoApprovalReview/completed",
        json!({"status": status, "rationale": rationale}),
    ));
    let events = feed(&steps);
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, CanonicalEvent::Raw { .. }))
    );
    errors(events)
}

fn errors(events: Vec<CanonicalEvent>) -> Vec<String> {
    events
        .into_iter()
        .filter_map(|e| match e {
            CanonicalEvent::AgentError { message } => Some(message),
            _ => None,
        })
        .collect()
}

#[test]
fn an_approved_automatic_review_adds_nothing() {
    for (risk, authorization) in [("low", "high"), ("critical", "unknown")] {
        let message = format!(
            "Automatic approval review approved (risk: {risk}, authorization: {authorization}): \
             Lists the files."
        );
        let shown = review_errors(Some(&message), "approved", Some("Lists the files."));
        assert!(shown.is_empty(), "{shown:?}");
    }
    // An approval taken from an earlier score comes without a warning.
    assert!(review_errors(None, "approved", Some("Scored low.")).is_empty());
}

#[test]
fn an_automatic_review_that_does_not_approve_shows_its_reason_once() {
    let denied = "Automatic approval review denied (risk: high, authorization: low): \
                  Automatic approval review approved (risk: low, says the file.";
    let timed_out = "Automatic approval review timed out while evaluating the requested approval.";
    let failed = "Automatic approval review failed: authorization changed before approval \
                  could be applied";
    let too_big = "Automatic approval review failed: the complete action and minimum review \
                   context exceed the reviewer input budget";
    for (message, status) in [
        (denied, "denied"),
        (timed_out, "timedOut"),
        (failed, "denied"),
        (too_big, "aborted"),
        ("Automatic approval review says something new", "denied"),
    ] {
        assert_eq!(
            review_errors(Some(message), status, Some(message)),
            [message]
        );
    }
}

#[test]
fn warnings_that_are_not_an_approval_show() {
    let too_many = "Automatic approval review rejected too many approval requests for this turn \
                    (3 consecutive, 3 in the last 50 reviews); interrupting the turn.";
    // Only the reviewer's own channel reports approvals.
    let quoted = format!("{REVIEW_APPROVED}quoted by another warning)");
    let events = feed(&[
        turn_start("a"),
        (
            false,
            json!({"method": "guardianWarning", "params": {"threadId": "T", "message": too_many}}),
        ),
        (
            false,
            json!({"method": "warning", "params": {"threadId": "T", "message": quoted}}),
        ),
        (
            false,
            json!({"method": "configWarning", "params": {"summary": "Unknown key"}}),
        ),
    ]);
    assert_eq!(errors(events), [too_many, &quoted, "Unknown key"]);
}

/// Accepting for the session allows calls like it from then on;
/// accepting once doesn't.
#[test]
fn an_approval_accepted_for_the_session_is_always() {
    let ask = |id: i64| {
        (
            false,
            json!({"id": id, "method": "item/commandExecution/requestApproval", "params": {"itemId": "x", "command": "ls", "cwd": "/w"}}),
        )
    };
    let events = feed(&[
        turn_start("a"),
        ask(0),
        (true, json!({"id": 0, "result": {"decision": "accept"}})),
        ask(1),
        (
            true,
            json!({"id": 1, "result": {"decision": ACCEPT_FOR_SESSION}}),
        ),
    ]);
    let always: Vec<_> = events
        .iter()
        .filter_map(|e| match e {
            CanonicalEvent::RequestResolved {
                how: Resolution::Approved { always, .. },
                ..
            } => Some(*always),
            _ => None,
        })
        .collect();
    assert_eq!(always, [false, true]);
}

#[test]
fn manual_compaction_can_fail_before_its_item_starts() {
    let start = (true, wire::compact("c", "T"));
    let accepted = (false, json!({"id":"c", "result":{}}));
    let events = feed(&[start.clone(), accepted.clone()]);
    assert!(matches!(events.last(), Some(CanonicalEvent::Compacting {})));
    assert!(ends(&events).is_empty());
    let events = feed(&[
        start,
        accepted,
        (
            false,
            json!({"method":"turn/started","params":{"turn":{"id":"t"}}}),
        ),
        (
            false,
            json!({"method":"turn/completed","params":{"turn":{"id":"t","status":"failed","error":{"message":"too big"}}}}),
        ),
    ]);
    assert!(events.contains(&CanonicalEvent::CompactFailed {
        message: Some("too big".into())
    }));
    assert_eq!(
        ends(&events),
        [TurnOutcome::Error {
            message: "too big".into()
        }]
    );
}

/// A compaction starts with its item and ends as it completes, or
/// as the turn it failed fails.
#[test]
fn a_compaction_starts_and_completes_or_fails() {
    let compaction = |method: &str| {
        (
            false,
            json!({"method": method, "params": {"threadId": "T", "turnId": "t",
                "item": {"type": "contextCompaction", "id": "k"}}}),
        )
    };
    let ended = |status: &str| {
        (
            false,
            json!({"method": "turn/completed", "params": {"threadId": "T", "turn": {"id": "t",
                "status": status, "error": {"message": "too big"}}}}),
        )
    };
    let failed = ended("failed");
    let compactions = |events: Vec<CanonicalEvent>| -> Vec<CanonicalEvent> {
        events
            .into_iter()
            .filter(|e| {
                matches!(
                    e,
                    CanonicalEvent::Compacting {}
                        | CanonicalEvent::Compacted { .. }
                        | CanonicalEvent::CompactFailed { .. }
                )
            })
            .collect()
    };
    assert_eq!(
        compactions(feed(&[
            turn_start("a"),
            compaction("item/started"),
            compaction("item/completed"),
            failed.clone(),
        ])),
        [
            CanonicalEvent::Compacting {},
            CanonicalEvent::Compacted {
                pre_tokens: None,
                post_tokens: None
            },
        ]
    );
    assert_eq!(
        compactions(feed(&[turn_start("a"), compaction("item/started"), failed])),
        [
            CanonicalEvent::Compacting {},
            CanonicalEvent::CompactFailed {
                message: Some("too big".into())
            },
        ]
    );
    // One after the turn's answer fails without failing the turn; an
    // interrupt stops one.
    let events = feed(&[
        turn_start("a"),
        compaction("item/started"),
        ended("completed"),
    ]);
    assert_eq!(ends(&events), [TurnOutcome::Completed {}]);
    assert_eq!(
        compactions(events),
        [
            CanonicalEvent::Compacting {},
            CanonicalEvent::CompactFailed { message: None },
        ]
    );
    assert_eq!(
        compactions(feed(&[
            turn_start("a"),
            compaction("item/started"),
            ended("interrupted"),
        ])),
        [CanonicalEvent::Compacting {}]
    );
}

#[test]
fn a_question_answered_with_nothing_is_denied() {
    let ask = |id: i64| {
        (
            false,
            json!({"id": id, "method": "item/tool/requestUserInput", "params": {"itemId": "x",
                "questions": [{"id": "q", "header": "Q", "question": "Which?", "options": null}]}}),
        )
    };
    let events = feed(&[
        turn_start("a"),
        ask(0),
        (true, json!({"id": 0, "result": {"answers": {}}})),
        ask(1),
        (
            true,
            json!({"id": 1, "result": {"answers": {"q": {"answers": ["teal"]}}}}),
        ),
    ]);
    let how: Vec<_> = events
        .iter()
        .filter_map(|e| match e {
            CanonicalEvent::RequestResolved { how, .. } => Some(how.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(
        how,
        [
            Resolution::Denied {
                action: None,
                message: None,
                sent_back: false,
            },
            Resolution::Answered {
                action: None,
                answers: vec!["teal".into()],
            },
        ]
    );
}

#[test]
fn a_request_codex_withdrew_is_cancelled_and_an_answered_one_resolved() {
    let ask = |id: i64| {
        (
            false,
            json!({"id": id, "method": "item/commandExecution/requestApproval", "params": {"itemId": "x", "command": "ls", "cwd": "/w"}}),
        )
    };
    let events = feed(&[
        turn_start("a"),
        ask(0),
        (true, json!({"id": 0, "result": {"decision": "decline"}})),
        ask(1),
        (
            false,
            json!({"method": "serverRequest/resolved", "params": {"requestId": 1}}),
        ),
    ]);
    let how: Vec<_> = events
        .iter()
        .filter_map(|e| match e {
            CanonicalEvent::RequestResolved { id, how } => Some((id.provider.clone(), how.clone())),
            _ => None,
        })
        .collect();
    assert_eq!(
        how,
        [
            (
                "0".to_owned(),
                Resolution::Denied {
                    action: None,
                    message: None,
                    sent_back: false,
                }
            ),
            ("1".to_owned(), Resolution::Cancelled {}),
        ]
    );
}

#[test]
fn usage_is_the_turn_s_share_of_the_thread_s() {
    let usage = |input: u64, cached: u64, output: u64| {
        (
            false,
            json!({"method": "thread/tokenUsage/updated", "params": {"tokenUsage": {
                "total": {"inputTokens": input, "cachedInputTokens": cached, "cacheWriteInputTokens": 0, "outputTokens": output, "totalTokens": input + output},
                "last": {"totalTokens": 50},
                "modelContextWindow": 1000}}}),
        )
    };
    let events = feed(&[usage(100, 40, 10), turn_start("a"), usage(160, 70, 15)]);
    let last = events
        .iter()
        .rev()
        .find_map(|e| match e {
            CanonicalEvent::Usage { usage } => Some(usage.clone()),
            _ => None,
        })
        .unwrap();
    assert_eq!(
        (
            last.input_tokens,
            last.cache_read_tokens,
            last.output_tokens
        ),
        (30, 30, 5)
    );
    assert_eq!(last.context_window, Some(1000));
}

#[test]
fn another_turn_s_usage_counts_before_the_running_one() {
    let usage = |turn: &str, input: u64| {
        (
            false,
            json!({"method": "thread/tokenUsage/updated", "params": {"turnId": turn, "tokenUsage": {
                "total": {"inputTokens": input, "cachedInputTokens": 0, "cacheWriteInputTokens": 0, "outputTokens": 0, "totalTokens": input},
                "last": {"totalTokens": input}}}}),
        )
    };
    let events = feed(&[
        turn_start("a"),
        usage("old", 900),
        (
            false,
            json!({"method": "turn/started", "params": {"turn": {"id": "new"}}}),
        ),
        usage("new", 950),
    ]);
    let inputs: Vec<_> = events
        .iter()
        .filter_map(|e| match e {
            CanonicalEvent::Usage { usage } => Some(usage.input_tokens),
            _ => None,
        })
        .collect();
    assert_eq!(inputs, [50]);
}

#[test]
fn async_questions_complete_once_and_plain_async_messages_stay_text() {
    let mut steps = opened().to_vec();
    steps.push(turn_start("a"));
    let question = json!({"id":"call_1", "type":"agentMessage", "delivery":"async",
        "text":"Context\n\nColour?\n- Blue\n- Teal\n\nNotes?",
        "questions":[{"title":"Colour?", "options":["Blue","Teal"]},{"title":"Notes?"}]});
    for method in [
        "item/started",
        "item/completed",
        "item/started",
        "item/completed",
    ] {
        steps.push((false, json!({"method":method, "params":{"item":question}})));
    }
    let events = feed(&steps);
    assert!(
        events
            .iter()
            .any(|e| matches!(e, CanonicalEvent::ItemCompleted {
        item: Item { body: ItemBody::AsyncQuestions { context, questions }, .. }
    } if context == "Context" && questions.len() == 2 && questions[1].options.is_empty()
        && questions[1].id == r#"["request_user_input_async","call_1",1]"#))
    );
    steps.push((
        false,
        json!({"method":"item/completed", "params":{"item":{
        "id":"other","type":"agentMessage","delivery":"async","text":"Just a note."}}}),
    ));
    steps.push((
        false,
        json!({"method":"turn/completed","params":{"turn":{"status":"completed"}}}),
    ));
    let bodies = feed(&steps)
        .into_iter()
        .filter_map(|e| match e {
            CanonicalEvent::ItemCompleted { item } => Some(item.body),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert!(matches!(bodies.as_slice(), [ItemBody::UserMessage { .. },
        ItemBody::AsyncQuestions { .. }, ItemBody::AssistantText { text, .. }] if text == "Just a note."));
}

#[test]
fn a_reply_codex_sends_whole_shows_at_once_and_ends_its_turn() {
    let mut steps = opened().to_vec();
    let item = |method: &str, item: Value| {
        (
            false,
            json!({"method": method, "params": {"threadId": "T", "turnId": "U", "item": item}}),
        )
    };
    steps.extend([
        turn_start("a"),
        (false, json!({"id": "a", "result": {"turn": {"id": "U"}}})),
        item(
            "item/completed",
            json!({"id": "m", "type": "agentMessage", "text": "Hi."}),
        ),
    ]);
    let shown = feed(&steps);
    assert!(
        shown.iter().any(|e| matches!(e,
            CanonicalEvent::ItemDelta { delta: Delta::Text { text }, .. } if text == "Hi.")),
        "{shown:?}"
    );
    // An item chasm shows nothing of leaves the reply the turn's last.
    steps.extend([
        item("item/started", json!({"id": "p", "type": "plan", "text": ""})),
        item("item/completed", json!({"id": "p", "type": "plan", "text": ""})),
        (
            false,
            json!({"method": "turn/completed", "params": {"threadId": "T", "turn": {"id": "U", "status": "completed"}}}),
        ),
    ]);
    let replies: Vec<_> = feed(&steps)
        .into_iter()
        .filter_map(|e| match e {
            CanonicalEvent::ItemCompleted {
                item:
                    Item {
                        body: ItemBody::AssistantText { text, resume_at },
                        ..
                    },
            } => Some((text, resume_at)),
            _ => None,
        })
        .collect();
    assert_eq!(replies, [("Hi.".to_owned(), Some("U".to_owned()))]);
}

#[test]
fn turn_plan_updates_replace_the_checklist_even_when_empty() {
    let update = |plan: Value| {
        (
            false,
            json!({"method": "turn/plan/updated", "params": {
                "threadId": "T", "turnId": "U", "plan": plan
            }}),
        )
    };
    let events = feed(&[
        turn_start("a"),
        (false, json!({"id": "a", "result": {"turn": {"id": "U"}}})),
        update(json!([
            {"step": "Read", "status": "completed"},
            {"step": "Edit", "status": "inProgress"},
            {"step": "Test", "status": "pending"}
        ])),
        update(json!([{"step": "Test", "status": "completed"}])),
        update(json!([])),
        (
            false,
            json!({"method": "turn/completed", "params": {
                "threadId": "T", "turn": {"id": "U", "status": "completed"}
            }}),
        ),
        turn_start("b"),
        update(json!([{"step": "Stale", "status": "pending"}])),
    ]);
    let snapshots: Vec<_> = events
        .into_iter()
        .filter_map(|event| match event {
            CanonicalEvent::Todos { op } => Some(op),
            _ => None,
        })
        .collect();
    let step = |content: &str, status| Todo {
        content: content.into(),
        status,
        active_form: None,
    };
    assert_eq!(
        snapshots,
        [
            TodoOp::Replace {
                todos: vec![
                    step("Read", TodoStatus::Completed),
                    step("Edit", TodoStatus::InProgress),
                    step("Test", TodoStatus::Pending),
                ]
            },
            TodoOp::Replace {
                todos: vec![step("Test", TodoStatus::Completed)]
            },
            TodoOp::Replace { todos: vec![] },
        ]
    );
}

fn plan_item(method: &str, text: &str) -> (bool, Value) {
    (
        false,
        json!({"method": method, "params": {"threadId": "T", "turnId": "U",
        "item": {"id": "p", "type": "plan", "text": text}}}),
    )
}

fn plan_delta(delta: &str) -> (bool, Value) {
    (
        false,
        json!({"method": "item/plan/delta", "params": {
            "threadId": "T", "turnId": "U", "itemId": "p", "delta": delta
        }}),
    )
}

#[test]
fn a_plan_streams_once_and_completes_with_the_revised_markdown() {
    let events = feed(&[
        plan_item("item/started", "# "),
        plan_item("item/started", "# "),
        plan_delta("Draft"),
        plan_item("item/completed", "# Revised"),
        plan_item("item/completed", "# Revised"),
        plan_delta(" late"),
        plan_item("item/started", "# Duplicate"),
    ]);
    let [
        CanonicalEvent::RunStarted { .. },
        CanonicalEvent::TurnStarted { .. },
        CanonicalEvent::ItemStarted {
            id,
            kind: ItemKind::Plan {},
            ..
        },
        CanonicalEvent::ItemDelta {
            id: first,
            delta: Delta::Text { text: a },
        },
        CanonicalEvent::ItemDelta {
            id: second,
            delta: Delta::Text { text: b },
        },
        CanonicalEvent::ItemCompleted { item },
    ] = events.as_slice()
    else {
        panic!("expected a single streamed plan, got {events:?}");
    };
    assert_eq!(id, &ItemId::message_block(RunSeq(1), "p", 0));
    assert_eq!([first, second, &item.id], [id; 3]);
    assert_eq!([a, b], ["# ", "Draft"]);
    assert_eq!(item.status, ItemStatus::Complete);
    assert_eq!(
        item.body,
        ItemBody::Plan {
            markdown: "# Revised".into()
        }
    );
}

#[test]
fn a_plan_can_arrive_whole_or_in_deltas_without_a_start() {
    for (mut steps, final_text) in [
        (vec![], "One step"),
        (vec![plan_delta("One ")], "One step"),
        (vec![plan_delta("One step")], "One step"),
        (vec![plan_delta("One step")], ""),
    ] {
        steps.push(plan_item("item/completed", final_text));
        let events = feed(&steps);
        let streamed: String = events
            .iter()
            .filter_map(|event| match event {
                CanonicalEvent::ItemDelta {
                    delta: Delta::Text { text },
                    ..
                } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(streamed, "One step");
        assert!(matches!(events.last(), Some(CanonicalEvent::ItemCompleted {
            item: Item { body: ItemBody::Plan { markdown }, .. }
        }) if markdown == "One step"));
    }
}

#[test]
fn open_reasoning_streams_unless_it_has_a_summary() {
    let delta = |method: &str, id: &str, text: &str| {
        (
            false,
            json!({"method": method, "params": {"threadId": "T", "turnId": "U",
                "itemId": id, "delta": text}}),
        )
    };
    let mut steps = opened().to_vec();
    steps.extend([
        turn_start("a"),
        (false, json!({"id": "a", "result": {"turn": {"id": "U"}}})),
        delta("item/reasoning/textDelta", "open", "weighing "),
        delta("item/reasoning/textDelta", "open", "options"),
        delta("item/reasoning/summaryTextDelta", "both", "**Title**"),
        delta("item/reasoning/textDelta", "both", "raw words"),
    ]);
    let text: Vec<_> = feed(&steps)
        .into_iter()
        .filter_map(|e| match e {
            CanonicalEvent::ItemDelta {
                id,
                delta: Delta::Text { text },
            } => Some((id, text)),
            _ => None,
        })
        .map(|(_, text)| text)
        .collect();
    assert_eq!(text, ["weighing ", "options", "**Title**"]);
}

#[test]
fn a_rate_limit_report_keeps_the_windows_it_leaves_out() {
    let report = |rate_limits: Value| {
        (
            false,
            json!({"method": "account/rateLimits/updated", "params": {"rateLimits": rate_limits}}),
        )
    };
    let limits: Vec<_> = feed(&[
        report(json!({"limitId": "codex",
            "primary": {"usedPercent": 40, "windowDurationMins": 300, "resetsAt": 10},
            "secondary": {"usedPercent": 60, "windowDurationMins": 10080, "resetsAt": 20},
            "rateLimitReachedType": null})),
        report(json!({"limitId": "codex",
            "primary": {"usedPercent": 100, "windowDurationMins": 300, "resetsAt": 11},
            "secondary": null, "rateLimitReachedType": null})),
    ])
    .into_iter()
    .filter_map(|e| match e {
        CanonicalEvent::RateLimit { limit } => Some(limit),
        _ => None,
    })
    .collect();
    let window = |span, used_pct, resets_at_ms| PlanWindow {
        span,
        used_pct,
        resets_at_ms: Some(resets_at_ms),
        group: None,
    };
    assert_eq!(limits[0].status, "allowed");
    assert_eq!(
        limits[1],
        RateLimitInfo {
            status: "rejected".to_owned(),
            resets_at_ms: Some(11_000),
            windows: vec![
                window(PlanSpan::FiveHours, 100, 11_000),
                window(PlanSpan::SevenDays, 60, 20_000),
            ],
        }
    );
}

#[test]
fn fast_delta_path_matches_value_fallback_for_escapes_whitespace_and_edge_cases() {
    let lines = [
        r#"  { "method": "item/agentMessage/delta", "extra": true, "params": { "threadId": "T", "turnId": "U", "itemId": "m1", "delta": "caf\u00e9\n\"hi\"" } }  "#,
        r#"{"method":"item/plan/delta","params":{"threadId":"T","turnId":"U","itemId":"p1","delta":"step 1"}}"#,
        r#"{"method":"item/reasoning/summaryTextDelta","params":{"threadId":"T","turnId":"U","itemId":"r1","delta":"sum"}}"#,
        r#"{"method":"item/reasoning/textDelta","params":{"threadId":"T","turnId":"U","itemId":"r1","delta":"ignored"}}"#,
        // Presence of `id` makes it a request, not a notification.
        r#"{"id":null,"method":"item/agentMessage/delta","params":{"threadId":"T","turnId":"U","itemId":"m1","delta":"nope"}}"#,
        // Interaction frame containing the keyword still emits RequestOpened.
        r#"{"chasm_interaction":"i1","outcome":"open","note":"item/agentMessage/delta"}"#,
    ];

    let run = |escape_keyword: bool| {
        let mut mapper = CodexMapper::new(RunSeq(1));
        let mut out = Vec::new();
        for (i, line) in lines.iter().enumerate() {
            let line = if escape_keyword {
                line.replace("/delta", "/\\u0064elta")
                    .replace("Delta", "\\u0044elta")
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
        CanonicalEvent::ItemDelta { delta: Delta::Text { text }, .. } if text == "café\n\"hi\""
    )));
    assert!(fast.iter().any(|e| matches!(
        e,
        CanonicalEvent::RequestOpened {
            req: Request::Interactive {},
            ..
        }
    )));
}
