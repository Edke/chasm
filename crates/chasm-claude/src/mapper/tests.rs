use serde_json::json;

use chasm_model::{
    AgentCommand, CommandKind, CommandSource, SpoolFile, SpoolPos, StepKind, Todo, TodoOp,
    TodoStatus, ToolKind,
};

use super::*;

const SESSION: &str = "3f6c2a8e-5b1d-4e7a-9c30-8d2f61b4a915";

/// Decodes `frames` as consecutive lines of run 1, each at its offset in
/// milliseconds.
fn decode(frames: &[Value]) -> Vec<CanonicalEvent> {
    let mut mapper = Mapper::new(RunSeq(1));
    let mut offset = 0;
    let mut out = Vec::new();
    for frame in frames {
        let line = format!("{frame}\n");
        out.extend(mapper.line(offset, line.as_bytes(), offset as i64));
        offset += line.len() as u64;
    }
    out
}

fn init(model: &str) -> Value {
    json!({"type": "system", "subtype": "init", "session_id": SESSION, "model": model})
}

fn prompt(uuid: &str, text: &str) -> Value {
    json!({"type": "user", "isReplay": true, "uuid": uuid, "session_id": SESSION,
        "parent_tool_use_id": null, "message": {"role": "user", "content": text}})
}

fn tool_use(message: &str, tool: &str, name: &str, parent: Option<&str>) -> Value {
    json!({"type": "assistant", "uuid": format!("{message}-{tool}"),
        "parent_tool_use_id": parent,
        "message": {"id": message, "content": [
            {"type": "tool_use", "id": tool, "name": name, "input": {}}]}})
}

fn tool_result(tool: &str, content: Value, parent: Option<&str>) -> Value {
    json!({"type": "user", "parent_tool_use_id": parent, "message": {"role": "user",
        "content": [{"type": "tool_result", "tool_use_id": tool, "content": content}]}})
}

fn result(cost: f64, input_tokens: u64) -> Value {
    json!({"type": "result", "subtype": "success", "is_error": false,
        "terminal_reason": "completed", "total_cost_usd": cost,
        "usage": {"input_tokens": input_tokens, "output_tokens": input_tokens.min(1)},
        "modelUsage": {"claude-haiku-5-5": {"contextWindow": 200000},
            "claude-opus-5-5": {"contextWindow": 1000000}}})
}

fn model(model: &str) -> CanonicalEvent {
    CanonicalEvent::Context {
        model: Some(model.into()),
        tokens: None,
        window: None,
    }
}

#[test]
fn tool_heartbeats_report_activity_for_known_calls_during_a_turn() {
    let heartbeat = |parent| {
        json!({
            "type": "tool_progress", "tool_use_id": "heartbeat-0",
            "parent_tool_use_id": parent, "elapsed_time_seconds": 30, "heartbeat": true
        })
    };
    let events = decode(&[
        init("m"),
        heartbeat("b"),
        tool_use("m1", "b", "Bash", None),
        heartbeat("unknown"),
        heartbeat("b"),
        json!({"type": "keep_alive"}),
        tool_result("b", json!("done"), None),
        heartbeat("b"),
        result(0.0, 0),
        heartbeat("b"),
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
fn unknown_frames_are_kept_raw_and_a_late_session_is_reported() {
    let future = json!({"type": "future_frame", "x": [1, 2]});
    let events = decode(&[future.clone(), init("claude-haiku-5-5")]);
    let line = format!("{future}\n");
    assert_eq!(
        events,
        [
            CanonicalEvent::RunStarted {
                run: RunSeq(1),
                provider_session: None,
            },
            CanonicalEvent::Raw {
                at: SpoolPos {
                    run: RunSeq(1),
                    file: SpoolFile::Out,
                    offset: 0,
                    len: line.len() as u64,
                },
                json: raw_json(line.as_bytes()),
            },
            CanonicalEvent::RunStarted {
                run: RunSeq(1),
                provider_session: Some(SESSION.into()),
            },
            model("claude-haiku-5-5"),
        ]
    );
}

#[test]
fn interaction_undeclared_dialog_on_an_old_shim_stays_silent() {
    let events = decode(&[
        init("claude-haiku-5-5"),
        json!({"type":"control_request","request_id":"other","request":{"subtype":"request_user_dialog","dialog_kind":"unknown","payload":{}}}),
    ]);
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, CanonicalEvent::RequestOpened { .. }))
    );
}

#[test]
fn requests_open_and_resolve() {
    let request = |id: &str, request: Value| json!({"type": "control_request", "request_id": id, "request": request});
    let elicit = request("e1", json!({"subtype": "elicitation", "message": "token?"}));
    let events = decode(&[
        init("claude-haiku-5-5"),
        elicit.clone(),
        request(
            "p1",
            json!({"subtype": "can_use_tool", "tool_name": "Bash",
            "input": {"command": "ls"}, "tool_use_id": "toolu_1"}),
        ),
        request(
            "p2",
            json!({"subtype": "can_use_tool", "tool_name": "Write", "input": {}}),
        ),
        json!({"type": "control_cancel_request", "request_id": "e1"}),
        json!({"type": "control_response", "response": {"subtype": "error",
            "request_id": "p1", "error": "no"}}),
        json!({"type": "control_response", "response": {"subtype": "success",
            "request_id": "p2", "response": {"behavior": "deny", "message": "not now"}}}),
        // Answers chasm's own request.
        json!({"type": "control_response", "response": {"subtype": "success",
            "request_id": "init", "response": {}}}),
    ]);
    let id = |provider: &str| RequestId {
        run: RunSeq(1),
        provider: provider.into(),
    };
    assert_eq!(
        &events[2..],
        [
            CanonicalEvent::RequestOpened {
                id: id("e1"),
                req: Request::Unsupported {
                    subtype: "elicitation".into(),
                    raw: raw_json(elicit.to_string().as_bytes()),
                },
            },
            CanonicalEvent::RequestOpened {
                id: id("p1"),
                req: Request::Approval {
                    tool: "Bash".into(),
                    input: json!({"command": "ls"}),
                    item: Some(ItemId::tool(RunSeq(1), "toolu_1")),
                    always: None,
                    options: None,
                    subagent: None,
                    flagged: None,
                },
            },
            CanonicalEvent::RequestOpened {
                id: id("p2"),
                req: Request::Approval {
                    tool: "Write".into(),
                    input: json!({}),
                    item: None,
                    always: None,
                    options: None,
                    subagent: None,
                    flagged: None,
                },
            },
            CanonicalEvent::RequestResolved {
                id: id("e1"),
                how: Resolution::Cancelled {},
            },
            CanonicalEvent::RequestResolved {
                id: id("p1"),
                how: Resolution::Denied {
                    action: None,
                    message: Some("no".into()),
                    sent_back: false,
                },
            },
            CanonicalEvent::RequestResolved {
                id: id("p2"),
                how: Resolution::Denied {
                    action: None,
                    message: Some("not now".into()),
                    sent_back: false,
                },
            },
        ]
    );
}

#[test]
fn approvals_carry_the_allow_rules_claude_offers() {
    // As claude 2.1.325 asks for `touch denied.txt`.
    let events = decode(&[
        init("claude-haiku-5-5"),
        json!({"type": "control_request", "request_id": "p1", "request": {
        "subtype": "can_use_tool", "tool_name": "Bash",
        "input": {"command": "touch denied.txt"},
        "permission_suggestions": [
            {"type": "addRules", "rules": [{"toolName": "Bash",
                "ruleContent": "touch denied.txt"}],
             "behavior": "allow", "destination": "localSettings"},
            {"type": "addDirectories", "directories": ["/tmp/x"],
             "destination": "session"},
            {"type": "setMode", "mode": "acceptEdits", "destination": "session"},
            {"type": "addRules", "rules": [{"toolName": "Bash"}],
             "behavior": "deny", "destination": "session"},
        ]}}),
    ]);
    let Some(CanonicalEvent::RequestOpened {
        req:
            Request::Approval {
                always: Some(AlwaysOffer::Rules { rules }),
                ..
            },
        ..
    }) = events.last()
    else {
        panic!("{events:?}");
    };
    assert_eq!(
        rules,
        &[PermissionRule {
            tool: "Bash".into(),
            content: Some("touch denied.txt".into()),
        }]
    );
}

#[test]
fn an_answer_that_allows_always_keeps_its_rules() {
    // One saved to settings Claude keeps itself.
    let rule = json!([{"type": "addRules", "rules": [{"toolName": "Bash",
        "ruleContent": "cargo test"}], "behavior": "allow", "destination": "session"},
        {"type": "addRules", "rules": [{"toolName": "Read"}], "behavior": "allow",
        "destination": "localSettings"}]);
    let events = decode(&[
        init("claude-haiku-5-5"),
        json!({"type": "control_request", "request_id": "p1", "request": {
            "subtype": "can_use_tool", "tool_name": "Bash",
            "input": {"command": "cargo test"}}}),
        json!({"type": "control_response", "response": {"subtype": "success",
            "request_id": "p1", "response": {"behavior": "allow",
            "updatedInput": {"command": "cargo test"}, "updatedPermissions": rule}}}),
        // An answer to no open request keeps nothing.
        json!({"type": "control_response", "response": {"subtype": "success",
            "request_id": "p9", "response": {"behavior": "allow",
            "updatedPermissions": rule}}}),
    ]);
    let CanonicalEvent::RequestResolved {
        how:
            Resolution::Approved {
                always: true,
                rules: granted,
                ..
            },
        ..
    } = &events[events.len() - 2]
    else {
        panic!("{events:?}");
    };
    assert_eq!(
        granted,
        &[
            PermissionRule {
                tool: "Bash".into(),
                content: Some("cargo test".into()),
            },
            PermissionRule {
                tool: "Read".into(),
                content: None,
            },
        ]
    );
    assert_eq!(
        events.last(),
        Some(&CanonicalEvent::RulesAllowed {
            rules: vec![PermissionRule {
                tool: "Bash".into(),
                content: Some("cargo test".into()),
            }],
        })
    );
}

#[test]
fn an_error_answer_to_an_unsupported_request_is_a_refusal() {
    let events = decode(&[
        init("claude-haiku-5-5"),
        json!({"type": "control_request", "request_id": "e1", "request": {
            "subtype": "elicitation", "message": "token?"}}),
        json!({"type": "control_response", "response": {"subtype": "error",
            "request_id": "e1", "error": "chasm doesn't support this request"}}),
    ]);
    assert!(
        matches!(
            events.last(),
            Some(CanonicalEvent::RequestResolved {
                how: Resolution::Refused {},
                ..
            })
        ),
        "{events:?}"
    );
}

#[test]
fn a_malformed_allow_rule_voids_the_offer() {
    let rules = |suggestions: Value| {
        let events = decode(&[
            init("claude-haiku-5-5"),
            json!({"type": "control_request", "request_id": "p1", "request": {
                "subtype": "can_use_tool", "tool_name": "Bash",
                "input": {"command": "ls"},
                "permission_suggestions": suggestions}}),
        ]);
        let Some(CanonicalEvent::RequestOpened {
            req: Request::Approval { always, .. },
            ..
        }) = events.last()
        else {
            panic!("{events:?}");
        };
        match always {
            Some(AlwaysOffer::Rules { rules }) => rules.clone(),
            None => Vec::new(),
            Some(other) => panic!("{other:?}"),
        }
    };
    let offer = |rules: Value| {
        json!([{"type": "addRules", "rules": rules,
        "behavior": "allow", "destination": "localSettings"}])
    };
    // A rule without a constraint covers the whole tool.
    assert_eq!(
        rules(offer(json!([{"toolName": "Read"}]))),
        [PermissionRule {
            tool: "Read".into(),
            content: None,
        }]
    );
    for bad in [
        json!([{"toolName": "Bash", "ruleContent": "ls"}, {"toolName": "Bash",
            "ruleContent": {"prefix": "rm"}}]),
        json!([{"toolName": "Bash", "ruleContent": ""}]),
        json!([{"ruleContent": "ls"}]),
        json!("Bash(ls)"),
    ] {
        assert_eq!(rules(offer(bad.clone())), [], "{bad}");
    }
}

#[test]
fn context_usage_answers_split_the_context() {
    // Claude 2.1.325's `get_context_usage` summary, cut to what's read.
    let answer = json!({
        "categories": [
            {"id": "system_prompt", "name": "System prompt", "tokens": 3560, "kind": "used"},
            {"id": "system_tools", "name": "System tools", "tokens": 9492, "kind": "used"},
            {"id": "system_tools_deferred", "name": "System tools (deferred)",
             "tokens": 19807, "isDeferred": true, "kind": "deferred"},
            {"id": "skills", "name": "Skills", "tokens": 2313, "kind": "used"},
            {"id": "messages", "name": "Messages", "tokens": 5333, "kind": "used"},
            {"id": "autocompact_buffer", "name": "Autocompact buffer", "tokens": 33000,
             "kind": "buffer"},
            {"id": "free_space", "name": "Free space", "tokens": 946302, "kind": "free"},
        ],
        "totalTokens": 20698, "maxTokens": 1000000,
        "autoCompactThreshold": 967000, "isAutoCompactEnabled": true,
    });
    let reply = |id: &str, answer: Value| {
        json!({"type": "control_response", "response": {"subtype": "success",
            "request_id": id, "response": answer}})
    };
    let mut off = answer.clone();
    off["isAutoCompactEnabled"] = json!(false);
    let events = decode(&[
        init("claude-haiku-5-5"),
        reply("chasm-00ab", answer.clone()),
        reply("chasm-00cd", off),
        // Only chasm's requests are read so.
        reply("other", answer),
    ]);
    assert_eq!(
        &events[2..],
        [
            CanonicalEvent::ContextSplit {
                tokens: 20698,
                system: 15365,
                window: Some(1_000_000),
                compacts_at: Some(967_000),
            },
            CanonicalEvent::ContextSplit {
                tokens: 20698,
                system: 15365,
                window: Some(1_000_000),
                compacts_at: None,
            },
        ]
    );
}

#[test]
fn an_initialize_answer_lists_commands_and_agents() {
    // Claude 2.1.325's `initialize` answer, cut to what's read.
    let events = decode(&[
        init("claude-opus-5-5"),
        json!({"type": "control_response", "response": {"subtype": "success",
        "request_id": "chasm-00ab", "response": {
            "commands": [
                {"name": "compact", "description": "Clear history but keep a summary",
                 "argumentHint": "<optional custom summarization instructions>", "builtin": true},
                {"name": "aven", "description": "Use the aven CLI (user)", "argumentHint": ""},
                {"name": "release", "description": "Tag a release (project)"},
                {"name": "mail", "description": "Draft a reply (claude.ai sync)"},
                {"name": "chasm:terminal", "description": "(chasm) Start a terminal",
                 "aliases": ["terminal"]},
                {"name": "plain", "description": "No mark"},
                {"name": "bare", "description": "(user)"},
                {"name": "near", "description": "Not a mark(user)"},
                {"description": "no name"},
            ],
            "agents": [{"name": "Explore", "description": "Search agent", "model": "inherit"}],
            "models": [
                {"value": "default", "resolvedModel": "claude-opus-5-5"},
                {"value": "opus", "resolvedModel": "claude-opus-5-5"},
            ],
            "output_style": "default",
        }}}),
        // Only chasm's requests are read so.
        json!({"type": "control_response", "response": {"subtype": "success",
            "request_id": "init", "response": {"commands": [], "agents": []}}}),
    ]);
    let command = |kind, name: &str, description: &str, source| AgentCommand {
        kind,
        name: name.into(),
        description: Some(description.into()),
        argument_hint: None,
        source,
    };
    let plugin = CommandSource::Plugin {
        name: "chasm".into(),
    };
    assert!(
        matches!(&events[2], CanonicalEvent::Models { models } if models[0].id == "opus" && models[0].default)
    );
    assert_eq!(
        &events[3..],
        [CanonicalEvent::Commands {
            commands: vec![
                AgentCommand {
                    argument_hint: Some("<optional custom summarization instructions>".into()),
                    ..command(
                        CommandKind::Command,
                        "compact",
                        "Clear history but keep a summary",
                        Some(CommandSource::BuiltIn),
                    )
                },
                command(
                    CommandKind::Command,
                    "aven",
                    "Use the aven CLI",
                    Some(CommandSource::User)
                ),
                command(
                    CommandKind::Command,
                    "release",
                    "Tag a release",
                    Some(CommandSource::Project)
                ),
                command(
                    CommandKind::Command,
                    "mail",
                    "Draft a reply",
                    Some(CommandSource::Synced)
                ),
                command(
                    CommandKind::Command,
                    "chasm:terminal",
                    "Start a terminal",
                    Some(plugin)
                ),
                command(CommandKind::Command, "plain", "No mark", None),
                AgentCommand {
                    description: None,
                    ..command(CommandKind::Command, "bare", "", Some(CommandSource::User))
                },
                command(CommandKind::Command, "near", "Not a mark(user)", None),
                command(CommandKind::Agent, "Explore", "Search agent", None),
            ]
        }]
    );
}

/// The `Commands` events of `events`, as `(kind, name, description)`.
fn command_lists(events: &[CanonicalEvent]) -> Vec<Vec<(CommandKind, String, Option<String>)>> {
    events
        .iter()
        .filter_map(|e| match e {
            CanonicalEvent::Commands { commands } => Some(
                commands
                    .iter()
                    .map(|c| (c.kind, c.name.clone(), c.description.clone()))
                    .collect(),
            ),
            _ => None,
        })
        .collect()
}

#[test]
fn stream_frames_list_the_commands_in_force_and_mark_skills() {
    let described = json!({"type": "control_response", "response": {"subtype": "success",
    "request_id": "chasm-00ab", "response": {
        "commands": [
            {"name": "compact", "description": "Summarize", "builtin": true},
            {"name": "review", "description": "Review a diff (user)"},
            {"name": "gone", "description": "Removed later (project)"},
            {"name": "mail", "description": "Draft a reply (claude.ai sync)"},
        ],
        "agents": [{"name": "Explore", "description": "Search agent"}],
    }}});
    let listed = |names: Value, skills: Value| {
        json!({"type": "system", "subtype": "init", "session_id": SESSION,
            "model": "claude-opus-5-5", "slash_commands": names, "skills": skills})
    };
    let k = |kind, name: &str, description: Option<&str>| {
        (kind, name.to_owned(), description.map(str::to_owned))
    };
    use CommandKind::{Agent, Command, Skill};
    let events = decode(&[
        listed(json!(["compact", "review", "gone"]), json!([])),
        described.clone(),
        // The same list on the next turn reports nothing new.
        listed(json!(["compact", "review", "gone"]), json!([])),
        // `gone` was unloaded, `review` is a skill, a claude.ai skill is
        // named as the stream names them, a new one has no description.
        listed(
            json!(["compact", "review", "anthropic-skills:mail", "fresh"]),
            json!(["review", "anthropic-skills:mail", "fresh"]),
        ),
        json!({"type": "system", "subtype": "commands_changed",
            "slash_commands": ["compact", "review"], "skills": ["review"]}),
    ]);
    let explore = k(Agent, "Explore", Some("Search agent"));
    assert_eq!(
        command_lists(&events),
        [
            // Named before they are described.
            vec![
                k(Command, "compact", None),
                k(Command, "review", None),
                k(Command, "gone", None),
            ],
            vec![
                k(Command, "compact", Some("Summarize")),
                k(Command, "review", Some("Review a diff")),
                k(Command, "gone", Some("Removed later")),
                explore.clone(),
            ],
            vec![
                k(Command, "compact", Some("Summarize")),
                k(Skill, "review", Some("Review a diff")),
                k(Skill, "mail", Some("Draft a reply")),
                k(Skill, "fresh", None),
                explore.clone(),
            ],
            vec![
                k(Command, "compact", Some("Summarize")),
                k(Skill, "review", Some("Review a diff")),
                explore,
            ],
        ]
    );
}

#[test]
fn a_described_commands_changed_keeps_kinds_and_agents() {
    let events = decode(&[
        json!({"type": "system", "subtype": "init", "session_id": SESSION,
            "slash_commands": ["compact", "review"], "skills": ["review"]}),
        json!({"type": "control_response", "response": {"subtype": "success",
            "request_id": "chasm-00ab", "response": {"commands": [], "agents": [
                {"name": "Explore", "description": "Search agent"}]}}}),
        json!({"type": "system", "subtype": "commands_changed", "commands": [
            {"name": "compact", "description": "Summarize", "builtin": true},
            {"name": "review", "description": "Review (user)"},
            {"name": "added", "description": "New (project)"},
        ]}),
    ]);
    let last = command_lists(&events).pop().unwrap();
    use CommandKind::{Agent, Command, Skill};
    let k =
        |kind, name: &str, description: &str| (kind, name.to_owned(), Some(description.to_owned()));
    assert_eq!(
        last,
        [
            k(Command, "compact", "Summarize"),
            k(Skill, "review", "Review"),
            k(Skill, "added", "New"),
            k(Agent, "Explore", "Search agent"),
        ]
    );
}

#[test]
fn a_model_switch_reports_the_model_claude_resolved() {
    // Claude 2.1.325's answers to `set_model`.
    let events = decode(&[
        init("claude-opus-5-5"),
        json!({"type": "control_response", "response": {"subtype": "success",
            "request_id": "chasm-00ab", "response": {"model": "claude-haiku-5-5"}}}),
        json!({"type": "control_response", "response": {"subtype": "error",
            "request_id": "chasm-00cd", "error": "Model 'nope' not found",
            "error_code": "not_found", "model": "claude-haiku-5-5"}}),
    ]);
    assert_eq!(
        &events[2..],
        [
            CanonicalEvent::ModelSwitched {
                model: "claude-haiku-5-5".into()
            },
            CanonicalEvent::Context {
                model: Some("claude-haiku-5-5".into()),
                tokens: None,
                window: None,
            },
        ]
    );
}

#[test]
fn a_failed_speed_write_is_visible_and_only_the_readback_counts() {
    let events = decode(&[
        json!({"type":"control_response","response":{"request_id":"chasm-set-speed-1","subtype":"error","error":"not allowed"}}),
        json!({"type":"control_response","response":{"request_id":"chasm-speed-1","subtype":"success","response":{"fast_mode_state":"off"}}}),
    ]);
    assert!(
        events
            .iter()
            .any(|e| matches!(e, CanonicalEvent::AgentError { .. }))
    );
    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(e, CanonicalEvent::ChoiceAnswered {}))
            .count(),
        1
    );
}

#[test]
fn initialize_lists_the_models_as_claude_names_them() {
    // As Claude Code 2.1 answers, trimmed.
    let events = decode(&[json!({"type":"control_response","response":{
        "request_id":"chasm-init","subtype":"success","response":{"models":[
        {"value":"default","resolvedModel":"claude-opus-5-5","displayName":"Default (recommended)",
         "description":"Opus 5.5 · Best for everyday, complex tasks","supportsEffort":true,
         "supportedEffortLevels":["low","medium","high","xhigh","max"],"supportsFastMode":true},
        {"value":"opus","resolvedModel":"claude-opus-5-5","displayName":"Opus 5.5",
         "description":"For complex work and everyday tasks","supportsEffort":true,
         "supportedEffortLevels":["low","medium","high","xhigh","max"],"supportsFastMode":true},
        {"value":"haiku","resolvedModel":"claude-haiku-5-5","displayName":"Haiku 5.5",
         "description":"Fastest for quick answers","supportsEffort":true,
         "supportedEffortLevels":["low","medium","high"]},
        {"value":"claude-haiku-4-5-20251001","resolvedModel":"claude-haiku-4-5-20251001",
         "displayName":"Haiku 4.5","description":"Fastest for quick answers"},
        {"value":"claude-mythos-6","resolvedModel":"claude-mythos-6"}
    ]}}})]);
    let models = events
        .iter()
        .find_map(|e| match e {
            CanonicalEvent::Models { models } => Some(models),
            _ => None,
        })
        .unwrap();
    let shown: Vec<_> = (models.iter())
        .map(|m| {
            (
                m.id.as_str(),
                m.name.as_str(),
                m.description.as_deref(),
                m.default,
            )
        })
        .collect();
    // `default` isn't a model: the one it resolves to is the default.
    assert_eq!(
        shown,
        [
            (
                "opus",
                "Opus 5.5",
                Some("For complex work and everyday tasks"),
                true
            ),
            (
                "haiku",
                "Haiku 5.5",
                Some("Fastest for quick answers"),
                false
            ),
            (
                "claude-haiku-4-5-20251001",
                "Haiku 4.5",
                Some("Fastest for quick answers"),
                false
            ),
            // Unnamed, it is named from its ID.
            ("claude-mythos-6", "Mythos 6", None, false),
        ]
    );
    assert_eq!(models[0].resolved.as_deref(), Some("claude-opus-5-5"));
    assert_eq!(models[1].efforts, ["low", "medium", "high"]);
    // A model without efforts takes none.
    assert!(models[2].efforts.is_empty());
    assert_eq!(models[0].speeds[0].id, "fast");
    assert!(models[1].speeds.is_empty());
}

#[test]
fn fast_requires_model_support_and_reports_opt_in_and_cooldown() {
    let events = decode(&[
        json!({"type":"control_response","response":{"request_id":"chasm-init","subtype":"success",
            "response":{"fast_mode_state":"off","fast_mode_disabled_reason":"sdk_opt_in_required",
            "models":[{"value":"opus","resolvedModel":"claude-opus-5-5","supportsFastMode":true},
                      {"value":"haiku"}]}}}),
        json!({"type":"system","subtype":"init","model":"claude-opus-5-5","fast_mode_state":"on","session_id":"x"}),
        json!({"type":"result","subtype":"success","fast_mode_state":"cooldown","session_id":"x"}),
    ]);
    let models = events
        .iter()
        .find_map(|e| match e {
            CanonicalEvent::Models { models } => Some(models),
            _ => None,
        })
        .unwrap();
    assert_eq!(models[0].speeds[0].id, "fast");
    assert!(models[1].speeds.is_empty());
    let reports: Vec<_> = events
        .iter()
        .filter_map(|e| match e {
            CanonicalEvent::Speed { report } => Some((
                report.tier.as_str(),
                report.cooldown,
                report.disabled_reason.as_deref(),
            )),
            _ => None,
        })
        .collect();
    assert_eq!(
        reports,
        [
            ("default", false, Some("sdk_opt_in_required")),
            ("fast", false, None),
            ("fast", true, None)
        ]
    );
}

#[test]
fn an_older_mode_reply_cannot_replace_the_latest_confirmation() {
    let mut mapper = Mapper::new(RunSeq(1));
    for (id, mode) in [("chasm-a", "auto"), ("chasm-b", "plan")] {
        mapper.written(json!({"type":"control_request","request_id":id,"request":{"subtype":"set_permission_mode","mode":mode}}).to_string().as_bytes());
    }
    let mut events = Vec::new();
    for (id, mode) in [("chasm-b", "plan"), ("chasm-a", "auto")] {
        mapper.control_response(
            &json!({"subtype":"success","request_id":id,"response":{"mode":mode}}),
            &mut events,
        );
    }
    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(e, CanonicalEvent::ModeAnswered { .. }))
            .count(),
        1
    );
    assert_eq!(mapper.mode.as_deref(), Some("plan"));
}

#[test]
fn explicit_negative_auto_capability_is_reported() {
    let events = decode(&[
        json!({"type":"control_response","response":{"request_id":"chasm-init","subtype":"success",
        "response":{"models":[{"value":"opus","resolvedModel":"claude-opus-5-5","supportsAutoMode":false},{"value":"haiku"}]}}}),
    ]);
    assert!(events.contains(&CanonicalEvent::AutoUnsupported {
        models: vec!["opus".into(), "claude-opus-5-5".into()]
    }));
}

#[test]
fn the_mode_and_an_effort_given_are_reported_as_claude_takes_them() {
    let mut mapper = Mapper::new(RunSeq(1));
    let mut out = Vec::new();
    let mut read = |mapper: &mut Mapper, frame: Value| {
        out.extend(mapper.line(0, format!("{frame}\n").as_bytes(), 0));
    };
    let mut init = init("claude-opus-5-5");
    init["permissionMode"] = json!("default");
    read(&mut mapper, init);
    // chasm's writes, as Claude 2.1.325 answers them.
    mapper.evidence(RunEvidence::In {
        req_id: 1,
        bytes: br#"{"type":"control_request","request_id":"chasm-01","request":{"subtype":"apply_flag_settings","settings":{"effortLevel":"high"}}}
"#,
        at_ms: 0,
    });
    read(
        &mut mapper,
        json!({"type": "control_response", "response": {"subtype": "success",
            "request_id": "chasm-02", "response": {"mode": "plan"}}}),
    );
    read(
        &mut mapper,
        json!({"type": "system", "subtype": "status", "status": null, "permissionMode": "plan"}),
    );
    read(
        &mut mapper,
        json!({"type": "control_response", "response": {"subtype": "success",
            "request_id": "chasm-01", "response": {}}}),
    );
    // Approving a plan leaves plan mode.
    read(
        &mut mapper,
        json!({"type": "system", "subtype": "status", "status": null, "permissionMode": "default"}),
    );
    let reported: Vec<_> = out
        .into_iter()
        .filter(|e| {
            matches!(
                e,
                CanonicalEvent::Mode { .. } | CanonicalEvent::Effort { .. }
            )
        })
        .collect();
    assert_eq!(
        reported,
        [
            CanonicalEvent::Mode {
                mode: "default".into()
            },
            CanonicalEvent::Mode {
                mode: "plan".into()
            },
            CanonicalEvent::Effort {
                effort: Some("high".into())
            },
            CanonicalEvent::Mode {
                mode: "default".into()
            },
        ]
    );
}

#[test]
fn a_get_settings_answer_reports_the_effort_claude_applies() {
    let answer = |effort: Value| {
        json!({"type": "control_response", "response": {"subtype": "success",
            "request_id": "chasm-03", "response": {
                "effective": {"effortLevel": "low"},
                "sources": [{"source": "userSettings", "settings": {}}],
                "applied": {"model": "claude-opus-5-5", "effort": effort,
                            "advisor": null}}}})
    };
    let events = decode(&[
        init("claude-opus-5-5"),
        answer(json!("medium")),
        answer(Value::Null),
    ]);
    let efforts: Vec<_> = events
        .into_iter()
        .filter(|e| matches!(e, CanonicalEvent::Effort { .. }))
        .collect();
    assert_eq!(
        efforts,
        [
            CanonicalEvent::Effort {
                effort: Some("medium".into())
            },
            // None is sent: the model decides.
            CanonicalEvent::Effort { effort: None },
        ]
    );
}

#[test]
fn a_run_that_fails_before_a_turn_reports_it_in_one() {
    let events = decode(&[
        json!({"type": "result", "subtype": "error_during_execution",
        "is_error": true, "errors": ["No conversation found"], "session_id": SESSION}),
    ]);
    let turn = TurnId {
        run: RunSeq(1),
        n: 1,
    };
    assert_eq!(
        &events[1..],
        [
            CanonicalEvent::TurnStarted {
                turn,
                cause: TurnCause::Resume {},
            },
            CanonicalEvent::TurnEnded {
                turn,
                outcome: TurnOutcome::Error {
                    message: "No conversation found".into(),
                },
            },
        ]
    );
}

#[test]
fn a_prompt_refused_for_want_of_a_login_ends_signed_out() {
    // Recorded from 2.1.325 with an empty CLAUDE_CONFIG_DIR.
    let events = decode(&[
        init("claude-opus-5-5"),
        prompt("u-1", "Ping"),
        json!({"type": "assistant", "message": {"id": "dc2bea7f", "model": "<synthetic>",
            "role": "assistant", "stop_reason": "stop_sequence", "type": "message",
            "usage": {"input_tokens": 0, "output_tokens": 0,
                "cache_creation_input_tokens": 0, "cache_read_input_tokens": 0},
            "content": [{"type": "text", "text": "Not logged in · Please run /login"}]},
            "parent_tool_use_id": null, "session_id": SESSION, "uuid": "1285963d",
            "error": "authentication_failed", "is_api_error_message": true}),
        json!({"type": "result", "subtype": "success", "is_error": true, "num_turns": 1,
            "result": "Not logged in · Please run /login", "terminal_reason": "api_error",
            "modelUsage": {}, "session_id": SESSION}),
    ]);
    // Neither the stand-in reply nor its model shows.
    assert!(!format!("{events:?}").contains("Not logged in"));
    assert!(!events.contains(&model("<synthetic>")));
    assert!(events.contains(&model("claude-opus-5-5")));
    assert!(matches!(
        events.last(),
        Some(CanonicalEvent::TurnEnded {
            outcome: TurnOutcome::SignedOut {},
            ..
        })
    ));
}

#[test]
fn a_synthetic_reply_doesnt_change_the_model() {
    // As an interrupt's stand-in reply is.
    let events = decode(&[
        init("claude-opus-5-5"),
        prompt("u-1", "Ping"),
        json!({"type": "assistant", "message": {"id": "m-1", "model": "<synthetic>",
            "role": "assistant", "content": [{"type": "text", "text": "[Request interrupted]"}],
            "usage": {"input_tokens": 0}}, "parent_tool_use_id": null, "uuid": "a-1",
            "session_id": SESSION}),
    ]);
    assert!(!events.contains(&model("<synthetic>")));
}

#[test]
fn usage_follows_the_model_and_costs_the_turn() {
    let events = decode(&[
        init("claude-haiku-5-5"),
        prompt("u1", "hi"),
        result(0.25, 10),
        init("claude-opus-5-5"),
        prompt("u2", "hi again"),
        result(1.0, 20),
        // A turn with no model call keeps the last usage.
        prompt("u3", "/compact"),
        result(1.0, 0),
    ]);
    let usage: Vec<_> = events
        .iter()
        .filter_map(|event| match event {
            CanonicalEvent::Usage { usage } => Some((usage.context_window, usage.cost_usd)),
            _ => None,
        })
        .collect();
    assert_eq!(
        usage,
        [(Some(200000), Some(0.25)), (Some(1000000), Some(0.75))]
    );
}

#[test]
fn task_notification_replays_update_task_state_not_user_messages() {
    let task_started = |id: &str| {
        json!({"type": "system", "subtype": "task_started", "task_id": id,
            "tool_use_id": format!("toolu_{id}"), "task_type": "local_bash",
            "description": "Run a check", "is_backgrounded": true})
    };
    let task_notification = |uuid: &str, task_id: &str, status: &str| {
        json!({"type": "user", "message": {"role": "user", "content": format!(
            "<task-notification>\n<task-id>{task_id}</task-id>\n<status>{status}</status>\n</task-notification>"
        )}, "session_id": SESSION, "parent_tool_use_id": null, "uuid": uuid,
        "isReplay": true, "origin": {"kind": "task-notification", "runId": "run-1"}})
    };
    let quoted_markup = "<task-notification>is this literal?</task-notification> explain it";
    let events = decode(&[
        init("claude-haiku-5-5"),
        task_started("done"),
        json!({"type": "system", "subtype": "task_updated", "task_id": "done",
            "patch": {"status": "completed"}}),
        json!({"type": "system", "subtype": "task_notification", "task_id": "done",
            "status": "completed"}),
        task_notification("internal-done", "done", "completed"),
        json!({"type": "assistant", "parent_tool_use_id": null,
        "message": {"id": "done-reply", "content": [
            {"type": "text", "text": "The check finished."}
        ]}}),
        result(0.1, 1),
        task_started("stopped"),
        json!({"type": "system", "subtype": "task_updated", "task_id": "stopped",
            "patch": {"status": "killed"}}),
        json!({"type": "system", "subtype": "task_notification", "task_id": "stopped",
            "status": "stopped"}),
        task_notification("internal-stopped", "stopped", "killed"),
        prompt("genuine", quoted_markup),
    ]);

    let updates: Vec<_> = events
        .iter()
        .filter_map(|event| match event {
            CanonicalEvent::TaskUpdated { task } => Some((task.id.0.as_str(), task.status)),
            _ => None,
        })
        .collect();
    assert_eq!(
        updates,
        [
            ("done", TaskStatus::Running),
            ("done", TaskStatus::Completed),
            ("stopped", TaskStatus::Running),
            ("stopped", TaskStatus::Stopped),
        ]
    );
    let user_messages: Vec<_> = events
        .iter()
        .filter_map(|event| match event {
            CanonicalEvent::ItemCompleted { item } => match &item.body {
                ItemBody::UserMessage { text, .. } => Some(text.as_str()),
                _ => None,
            },
            _ => None,
        })
        .collect();
    assert_eq!(user_messages, [quoted_markup]);
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, CanonicalEvent::Raw { .. }))
    );
    let turns: Vec<_> = events
        .iter()
        .filter_map(|event| match event {
            CanonicalEvent::TurnStarted { cause, .. } => Some(cause.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(
        turns,
        [
            TurnCause::Task {
                task: TaskId("done".into()),
            },
            TurnCause::Prompt {
                action: None,
                message: Some("genuine".into()),
            },
        ]
    );
}

/// Claude reports a background command it stopped at its time limit as one
/// the host stopped, then starts a turn without a prompt for it.
#[test]
fn a_command_stopped_at_its_time_limit_starts_a_turn_of_its_own() {
    let stopped = |id: &str| {
        json!({"type": "system", "subtype": "task_notification", "task_id": id,
            "status": "stopped"})
    };
    let started = |id: &str| {
        json!({"type": "system", "subtype": "task_started", "task_id": id,
            "task_type": "local_bash", "description": "Serve", "is_backgrounded": true})
    };
    let says = |id: &str| {
        json!({"type": "assistant", "parent_tool_use_id": null,
            "message": {"id": id, "content": [{"type": "text", "text": "It stopped."}]}})
    };
    let events = decode(&[
        init("claude-haiku-5-5"),
        started("limit"),
        stopped("limit"),
        init("claude-haiku-5-5"),
        says("m1"),
        result(0.1, 1),
        started("host"),
        stopped("host"),
        prompt("u1", "go on"),
        says("m2"),
        result(0.1, 1),
        // A subagent's end starts the turn, not the stop before it.
        json!({"type": "system", "subtype": "task_started", "task_id": "agent",
            "task_type": "local_agent", "description": "Look", "is_backgrounded": true}),
        started("host2"),
        stopped("host2"),
        json!({"type": "system", "subtype": "task_notification", "task_id": "agent",
            "status": "completed"}),
        says("m3"),
        result(0.1, 1),
    ]);
    let turns: Vec<_> = events
        .iter()
        .filter_map(|event| match event {
            CanonicalEvent::TurnStarted { cause, .. } => Some(cause.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(
        turns,
        [
            TurnCause::Task {
                task: TaskId("limit".into()),
            },
            TurnCause::Prompt {
                action: None,
                message: Some("u1".into()),
            },
            TurnCause::Task {
                task: TaskId("agent".into()),
            },
        ]
    );
}

#[test]
fn results_point_at_output_the_preview_leaves_out() {
    let long = "x".repeat(chasm_model::PREVIEW_MAX + 1);
    let mut mapper = Mapper::new(RunSeq(1));
    let mut offset = 0;
    let mut results = Vec::new();
    for frame in [
        init("claude-haiku-5-5"),
        prompt("u1", "go"),
        tool_use("m1", "toolu_1", "Bash", None),
        tool_result("toolu_1", json!(long), None),
        tool_use("m2", "toolu_2", "ToolSearch", None),
        tool_result(
            "toolu_2",
            json!([{"type": "tool_reference", "tool_name": "TodoWrite"}]),
            None,
        ),
        tool_use("m3", "toolu_3", "Read", None),
        tool_result("toolu_3", json!([{"type": "document", "source": {}}]), None),
    ] {
        let line = format!("{frame}\n");
        for event in mapper.line(offset, line.as_bytes(), 0) {
            if let CanonicalEvent::ItemResult { result, .. } = event {
                results.push((offset, line.len() as u64, result));
            }
        }
        offset += line.len() as u64;
    }
    let full = |i: usize| SpoolPos {
        run: RunSeq(1),
        file: SpoolFile::Out,
        offset: results[i].0,
        len: results[i].1,
    };
    assert_eq!(results[0].2.full, Some(full(0)));
    assert_eq!(results[0].2.preview.len(), chasm_model::PREVIEW_MAX);
    assert_eq!(
        (results[1].2.preview.as_str(), results[1].2.full.clone()),
        ("TodoWrite", None)
    );
    assert_eq!(results[2].2.full, Some(full(2)));
}

#[test]
fn a_result_before_its_calls_final_frame_is_kept() {
    let events = decode(&[
        init("claude-haiku-5-5"),
        prompt("u1", "go"),
        json!({"type": "stream_event", "parent_tool_use_id": null,
            "event": {"type": "message_start", "message": {"id": "m1"}}}),
        json!({"type": "stream_event", "parent_tool_use_id": null,
            "event": {"type": "content_block_start", "index": 0,
                "content_block": {"type": "tool_use", "id": "toolu_1", "name": "Bash"}}}),
        tool_result("toolu_1", json!("done"), None),
        tool_use("m1", "toolu_1", "Bash", None),
    ]);
    assert!(events.iter().any(|event| matches!(event,
        CanonicalEvent::ItemResult { id, .. } if *id == ItemId::tool(RunSeq(1), "toolu_1"))));
}

/// A call whose input takes a while to stream, such as a long heredoc
/// command, is named from its block's start and fills in as it streams.
#[test]
fn a_streaming_call_shows_its_name_and_input_so_far() {
    use chasm_model::reducer::{Evidence, ItemChange, State};

    let stream = |event: Value| {
        json!({"type": "stream_event", "parent_tool_use_id": null,
        "event": event})
    };
    let delta = |partial: &str| {
        stream(json!({"type": "content_block_delta", "index": 0,
            "delta": {"type": "input_json_delta", "partial_json": partial}}))
    };
    let command = "cat <<'EOF' > a.txt\nhello\nEOF";
    let frames = [
        init("claude-haiku-5-5"),
        prompt("u1", "go"),
        stream(json!({"type": "message_start", "message": {"id": "m1"}})),
        stream(json!({"type": "content_block_start", "index": 0,
            "content_block": {"type": "tool_use", "id": "toolu_1", "name": "Bash", "input": {}}})),
        delta(""),
        delta(r#"{"command": "cat <<'EOF' > a"#),
        delta(r#".txt\nhel"#),
        delta(r#"lo\nEOF", "descr"#),
        delta(r#"iption": "Write a file"}"#),
        json!({"type": "assistant", "uuid": "a1", "parent_tool_use_id": null,
            "message": {"id": "m1", "content": [{"type": "tool_use", "id": "toolu_1",
                "name": "Bash", "input": {"command": command, "description": "Write a file"}}]}}),
    ];
    let mut state = State::default();
    let mut cards = Vec::new();
    for (i, event) in decode(&frames).into_iter().enumerate() {
        let ev = Evidence {
            pos: SpoolPos {
                run: RunSeq(1),
                file: SpoolFile::Out,
                offset: i as u64,
                len: 1,
            },
            at_ms: i as i64,
        };
        for change in state.apply(&ev, event) {
            if let ItemChange::Upsert { item, .. } = change
                && let ItemBody::ToolCall { name, input, .. } = item.body
            {
                cards.push((item.status, name, input));
            }
        }
    }
    let streaming = |input: Value| (ItemStatus::Streaming, "Bash".to_owned(), input);
    assert_eq!(
        cards,
        [
            streaming(Value::Null),
            streaming(json!({"command": "cat <<'EOF' > a"})),
            streaming(json!({"command": "cat <<'EOF' > a.txt\nhel"})),
            streaming(json!({"command": command})),
            streaming(json!({"command": command, "description": "Write a file"})),
            (
                ItemStatus::Complete,
                "Bash".to_owned(),
                json!({"command": command, "description": "Write a file"})
            ),
        ]
    );
}

#[test]
fn command_prompts_are_shown_as_typed() {
    let echo = "<command-name>/compact</command-name>\n  <command-message>compact</command-message>\n  <command-args></command-args>";
    assert_eq!(command_prompt(echo).as_deref(), Some("/compact"));
    let echo = "<command-name>/model</command-name><command-args>haiku</command-args>";
    assert_eq!(command_prompt(echo).as_deref(), Some("/model haiku"));
    let skill = "<command-message>grill</command-message>\n<command-name>/grill</command-name>\n<command-args>add a way to purge sessions</command-args>";
    assert_eq!(
        command_prompt(skill).as_deref(),
        Some("/grill add a way to purge sessions")
    );
    let echo = "<command-args>haiku</command-args><command-name>/model</command-name>";
    assert_eq!(command_prompt(echo).as_deref(), Some("/model haiku"));
    assert_eq!(
        command_prompt("<command-message>grill</command-message>"),
        None
    );
    assert_eq!(command_prompt("hello"), None);
    let quoted = "explain <command-name>/compact</command-name> markup";
    assert_eq!(command_prompt(quoted), None);
}

fn context_events(events: &[CanonicalEvent]) -> Vec<(Option<&str>, Option<u64>, Option<u64>)> {
    events
        .iter()
        .filter_map(|event| match event {
            CanonicalEvent::Context {
                model,
                tokens,
                window,
            } => Some((model.as_deref(), *tokens, *window)),
            _ => None,
        })
        .collect()
}

/// A model reached through a cloud provider has the window reported for
/// it in Anthropic's form.
#[test]
fn a_provider_model_takes_the_window_of_its_anthropic_id() {
    let events = decode(&[
        init("us.anthropic.claude-opus-5-5-v1:0"),
        prompt("u1", "hi"),
        result(0.1, 0),
        init("claude-haiku-5-5@20261101"),
    ]);
    let windows: Vec<_> = context_events(&events)
        .into_iter()
        .filter(|(model, ..)| model.is_some())
        .collect();
    assert_eq!(
        windows,
        [
            (Some("us.anthropic.claude-opus-5-5-v1:0"), None, None),
            (Some("claude-haiku-5-5@20261101"), None, Some(200000)),
        ]
    );
}

#[test]
fn context_follows_the_model_each_call_uses() {
    let start = |id: &str, model: &str, input: u64| {
        json!({"type": "stream_event", "parent_tool_use_id": null, "event": {
            "type": "message_start", "message": {"id": id, "model": model,
                "usage": {"input_tokens": input, "output_tokens": 1}}}})
    };
    let message = |id: &str, model: &str, input: u64| {
        json!({"type": "assistant", "parent_tool_use_id": null, "message": {"id": id,
            "model": model, "usage": {"input_tokens": input},
            "content": [{"type": "text", "text": "x"}]}})
    };
    let events = decode(&[
        init("claude-haiku-5-5"),
        prompt("u1", "plan"),
        // Plan mode plans with another model than the configured one.
        start("m1", "claude-opus-5-5", 1000),
        message("m1", "claude-opus-5-5", 1000),
        result(0.1, 0),
        init("claude-haiku-5-5"),
        prompt("u2", "go"),
        start("m2", "claude-opus-5-5", 2000),
        init("claude-opus-5-5[1m]"),
    ]);
    assert_eq!(
        context_events(&events),
        [
            (Some("claude-haiku-5-5"), None, None),
            // Measured from the call's start, its window not known yet.
            (Some("claude-opus-5-5"), None, None),
            (None, Some(1000), None),
            (None, None, Some(1_000_000)),
            (Some("claude-haiku-5-5"), None, Some(200_000)),
            (Some("claude-opus-5-5"), None, Some(1_000_000)),
            (None, Some(2000), None),
            (Some("claude-opus-5-5[1m]"), None, Some(1_000_000)),
        ]
    );
}

#[test]
fn task_list_changes_once_the_result_confirms_them() {
    let call = |message: &str, tool: &str, name: &str, input: Value, parent: Option<&str>| {
        json!({"type": "assistant", "uuid": format!("{message}-{tool}"),
            "parent_tool_use_id": parent, "message": {"id": message, "content": [
                {"type": "tool_use", "id": tool, "name": name, "input": input}]}})
    };
    let applied = |tool: &str, text: &str, applied: Value| {
        json!({"type": "user", "parent_tool_use_id": null, "tool_use_result": applied,
            "message": {"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": tool, "content": text}]}})
    };
    let failed = |tool: &str| {
        json!({"type": "user", "parent_tool_use_id": null, "message": {"role": "user",
            "content": [{"type": "tool_result", "tool_use_id": tool, "is_error": true,
                "content": "no such task"}]}})
    };
    let start = |tool: &str, name: &str| {
        json!({"type": "stream_event", "parent_tool_use_id": null, "event": {
            "type": "content_block_start", "index": 0,
            "content_block": {"type": "tool_use", "id": tool, "name": name}}})
    };
    let events = decode(&[
        init("claude-haiku-5-5"),
        prompt("u1", "go"),
        call(
            "m1",
            "t1",
            "TaskCreate",
            json!({"subject": "write tests", "activeForm": "Writing tests"}),
            None,
        ),
        applied(
            "t1",
            "Task #1 created successfully: write tests",
            json!({"task": {"id": "1", "subject": "write tests"}}),
        ),
        // The result can come before the call's final frame.
        json!({"type": "stream_event", "parent_tool_use_id": null,
            "event": {"type": "message_start", "message": {"id": "m2"}}}),
        start("t2", "TaskUpdate"),
        applied(
            "t2",
            "Updated task #1 status",
            json!({"success": true, "taskId": "1",
            "statusChange": {"from": "pending", "to": "in_progress"}}),
        ),
        call(
            "m2",
            "t2",
            "TaskUpdate",
            json!({"taskId": "1", "status": "in_progress"}),
            None,
        ),
        // A failed call changes nothing.
        call(
            "m3",
            "t3",
            "TaskUpdate",
            json!({"taskId": "7", "status": "deleted"}),
            None,
        ),
        failed("t3"),
        // So does one Claude refused.
        call(
            "m3b",
            "t3b",
            "TaskUpdate",
            json!({"taskId": "8", "status": "completed"}),
            None,
        ),
        applied(
            "t3b",
            "Task not found",
            json!({"success": false, "taskId": "8", "error": "Task not found"}),
        ),
        // A subagent's list is its own.
        call(
            "m4",
            "t4",
            "TodoWrite",
            json!({"todos": [{"content": "sub", "status": "pending"}]}),
            Some("toolu_agent"),
        ),
        tool_result("t4", json!("ok"), Some("toolu_agent")),
        call(
            "m5",
            "t5",
            "TaskUpdate",
            json!({"taskId": "1", "status": "deleted"}),
            None,
        ),
        applied("t5", "Updated task #1 deleted", Value::Null),
        call(
            "m6",
            "t6",
            "TodoWrite",
            json!({"todos": [{"content": "asked", "status": "pending"}]}),
            None,
        ),
        applied(
            "t6",
            "Todos have been modified successfully.",
            json!({"newTodos": [
            {"content": "stored", "status": "in_progress", "activeForm": "Storing"}]}),
        ),
    ]);
    let ops: Vec<_> = events
        .iter()
        .filter_map(|event| match event {
            CanonicalEvent::Todos { op } => Some(op.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(
        ops,
        [
            TodoOp::Create {
                id: "1".into(),
                todo: Todo {
                    content: "write tests".into(),
                    status: TodoStatus::Pending,
                    active_form: Some("Writing tests".into()),
                },
            },
            TodoOp::Update {
                id: "1".into(),
                content: None,
                status: Some(TodoStatus::InProgress),
                active_form: None,
            },
            TodoOp::Delete { id: "1".into() },
            TodoOp::Replace {
                todos: vec![Todo {
                    content: "stored".into(),
                    status: TodoStatus::InProgress,
                    active_form: Some("Storing".into()),
                }],
            },
        ]
    );
}

#[test]
fn rate_limit_events_report_the_plans_usage_windows() {
    let limit = |info: Value| {
        let frame = json!({"type": "rate_limit_event", "rate_limit_info": info});
        match decode(&[init("claude-opus-5-5"), frame]).pop() {
            Some(CanonicalEvent::RateLimit { limit }) => limit,
            other => panic!("not a rate limit: {other:?}"),
        }
    };
    let window = |span, used_pct, resets_at_ms| PlanWindow {
        span,
        used_pct,
        resets_at_ms: Some(resets_at_ms),
        group: None,
    };
    // As Claude Code 2.1.325 reports it: both windows, the top level
    // naming the one nearest its limit.
    let unified = limit(json!({"status": "allowed_warning", "resetsAt": 1796410800,
        "rateLimitType": "seven_day", "utilization": 0.76, "surpassedThreshold": 0.75,
        "unifiedWindows": {
            "five_hour": {"utilization": 0.1, "resetsAt": 1796415000, "status": "allowed"},
            "seven_day": {"utilization": 0.76, "resetsAt": 1796410800,
                "status": "allowed_warning", "surpassedThreshold": 0.75}}}));
    assert_eq!(unified.status, "allowed_warning");
    assert_eq!(
        unified.windows,
        [
            window(PlanSpan::FiveHours, 10, 1_796_415_000_000),
            window(PlanSpan::SevenDays, 76, 1_796_410_800_000),
        ]
    );

    // Without unified windows, the one the top level names.
    let top = limit(json!({"status": "allowed", "resetsAt": 1796433000,
        "rateLimitType": "five_hour", "utilization": 0.405}));
    assert_eq!(
        top.windows,
        [window(PlanSpan::FiveHours, 41, 1_796_433_000_000)]
    );

    // A window without a usable utilization is left out; a zero is kept.
    let partial = limit(json!({"status": "allowed", "unifiedWindows": {
        "five_hour": {"utilization": "high", "resetsAt": 1796433000},
        "seven_day": {"utilization": 0, "resetsAt": 1797015600}}}));
    assert_eq!(
        partial.windows,
        [window(PlanSpan::SevenDays, 0, 1_797_015_600_000)]
    );

    // A status alone, as fake-claude sends, reports no usage.
    let bare = limit(json!({"status": "allowed", "rateLimitType": "five_hour"}));
    assert_eq!(bare.windows, []);
}

/// Newer models send a thought as its signature alone: the block opens, only
/// a `signature_delta` follows, and the final message has `thinking: ""`.
/// The mapper must not invent text or drop the item, and a `redacted_thinking`
/// block takes the same shape.
#[test]
fn a_thought_with_no_text_stays_an_empty_reasoning_item() {
    let events = decode(&[
        init("claude-opus-5-5"),
        json!({"type": "stream_event", "session_id": SESSION, "parent_tool_use_id": null,
            "event": {"type": "message_start", "message": {"id": "msg_1"}}}),
        json!({"type": "stream_event", "session_id": SESSION, "parent_tool_use_id": null,
            "event": {"type": "content_block_start", "index": 0,
                "content_block": {"type": "thinking", "thinking": "", "signature": ""}}}),
        json!({"type": "stream_event", "session_id": SESSION, "parent_tool_use_id": null,
            "event": {"type": "content_block_delta", "index": 0,
                "delta": {"type": "thinking_delta", "thinking": ""}}}),
        json!({"type": "stream_event", "session_id": SESSION, "parent_tool_use_id": null,
            "event": {"type": "content_block_delta", "index": 0,
                "delta": {"type": "signature_delta", "signature": "EqQB"}}}),
        json!({"type": "assistant", "uuid": "u-1", "parent_tool_use_id": null,
            "message": {"id": "msg_1", "content": [
                {"type": "thinking", "thinking": "", "signature": "EqQB"},
                {"type": "redacted_thinking", "data": "abc"}]}}),
    ]);
    let thoughts: Vec<&str> = events
        .iter()
        .filter_map(|event| match event {
            CanonicalEvent::ItemCompleted { item } => match &item.body {
                ItemBody::Reasoning { text } => Some(text.as_str()),
                _ => None,
            },
            _ => None,
        })
        .collect();
    assert_eq!(thoughts, ["", ""]);
}

/// The notices `frames` give, in order.
fn noted(frames: &[Value]) -> Vec<Notice> {
    let out = decode(frames);
    assert!(
        !out.iter().any(|e| matches!(e, CanonicalEvent::Raw { .. })),
        "{out:?}"
    );
    out.into_iter()
        .filter_map(|e| match e {
            CanonicalEvent::Noted { notice } => Some(notice),
            _ => None,
        })
        .collect()
}

#[test]
fn git_and_pull_request_events_are_notes() {
    let notes = noted(&[
        init("claude-sonnet-4-5"),
        prompt("u1", "ship it"),
        json!({"type": "system", "subtype": "vcs_state_changed", "kind": "push",
            "branch": "feature-x", "cwd": "/work/repo", "uuid": "a", "session_id": SESSION}),
        json!({"type": "system", "subtype": "vcs_state_changed", "kind": "rebase",
            "cwd": "/work/repo", "uuid": "b", "session_id": SESSION}),
        json!({"type": "system", "subtype": "code_change_published",
            "provider": "github-enterprise",
            "url": "https://ghe.example.test/org/repo/pull/16930", "repo": "org/repo",
            "identifier": "16930", "action": "created", "branch": "feature-x",
            "uuid": "c", "session_id": SESSION}),
    ]);
    assert_eq!(
        notes,
        [
            Notice::Vcs {
                kind: "push".into(),
                branch: Some("feature-x".into()),
                cwd: Some("/work/repo".into()),
            },
            Notice::Vcs {
                kind: "rebase".into(),
                branch: None,
                cwd: Some("/work/repo".into()),
            },
            Notice::Published {
                provider: "github-enterprise".into(),
                url: "https://ghe.example.test/org/repo/pull/16930".into(),
                repo: "org/repo".into(),
                identifier: "16930".into(),
                action: Some("created".into()),
                branch: Some("feature-x".into()),
            },
        ]
    );
}

#[test]
fn api_retry_reports_the_wait_and_falls_back_to_http_status() {
    let events = decode(&[
        init("claude-sonnet-4-5"),
        prompt("u1", "go"),
        json!({"type":"system", "subtype":"api_retry", "attempt":2, "max_retries":5,
            "retry_delay_ms":8000, "error_status":529, "error":"overloaded"}),
        json!({"type":"system", "subtype":"api_retry", "error_status":429}),
    ]);
    let retries: Vec<_> = events
        .iter()
        .filter_map(|e| match e {
            CanonicalEvent::ProviderRetry { retry: Some(r) } => {
                Some((r.attempt, r.max_attempts, r.delay_ms, r.reason.as_deref()))
            }
            _ => None,
        })
        .collect();
    assert_eq!(
        retries,
        [
            (Some(2), Some(5), Some(8000), Some("overloaded")),
            (None, None, None, Some("HTTP 429")),
        ]
    );
}

#[test]
fn a_notification_shows_once_a_turn_with_what_the_stop_hook_wrote() {
    let notify = json!({"type": "system", "subtype": "notification", "key": "stop-hook-error",
        "text": "Stop hook error occurred · ctrl+o to see", "priority": "immediate",
        "uuid": "n", "session_id": SESSION});
    let notes = noted(&[
        init("claude-sonnet-4-5"),
        prompt("u1", "go"),
        json!({"type": "system", "subtype": "hook_response", "hook_id": "h",
            "hook_name": "Stop", "hook_event": "Stop", "output": "", "stdout": "",
            "stderr": "lint failed: 3 errors\n", "exit_code": 1, "outcome": "error",
            "uuid": "h", "session_id": SESSION}),
        notify.clone(),
        notify,
        json!({"type": "system", "subtype": "notification", "key": "lsp-server-start-failed:x",
            "text": "x couldn't start", "priority": "high", "color": "warning",
            "uuid": "m", "session_id": SESSION}),
        json!({"type": "system", "subtype": "informational", "content": "Hook said hello",
            "level": "info", "uuid": "i", "session_id": SESSION}),
        json!({"type": "system", "subtype": "api_retry", "attempt": 1, "max_retries": 10,
            "retry_delay_ms": 500, "error_status": 529, "error": "overloaded",
            "uuid": "r", "session_id": SESSION}),
        json!({"type": "system", "subtype": "ui_toast", "text": "hi", "uuid": "t",
            "session_id": SESSION}),
    ]);
    assert_eq!(
        notes,
        [
            Notice::Note {
                text: "Stop hook error occurred".into(),
                warn: true,
                detail: Some("Stop:\nlint failed: 3 errors".into()),
            },
            Notice::Note {
                text: "x couldn't start".into(),
                warn: true,
                detail: None,
            },
            Notice::Note {
                text: "Hook said hello".into(),
                warn: false,
                detail: None,
            },
        ]
    );
}

#[test]
fn a_skill_s_instructions_go_under_the_call_that_loaded_it() {
    let skill = |message: &str, tool: &str, name: &str| {
        let mut frame = tool_use(message, tool, "Skill", None);
        frame["message"]["content"][0]["input"] = json!({"skill": name});
        frame
    };
    let text = |uuid: &str, flag: &str, text: &str| {
        json!({"type": "user", "uuid": uuid, flag: true, "parent_tool_use_id": null,
            "message": {"role": "user", "content": [{"type": "text", "text": text}]}})
    };
    let failed = json!({"type": "user", "parent_tool_use_id": null, "message": {
        "role": "user", "content": [{"type": "tool_result", "tool_use_id": "t3",
            "is_error": true, "content": "<tool_use_error>Unknown skill: nope</tool_use_error>"}]}});
    let mut named = text("s2", "isMeta", "Base directory for this skill: /b\n\nB");
    named["sourceToolUseID"] = json!("t2");
    let events = decode(&[
        init("claude-opus-5-5"),
        prompt("u1", "use the skills"),
        skill("m1", "t1", "a"),
        tool_result("t1", json!("Launching skill: a"), None),
        // Neither is a skill's, so neither takes the place of its own.
        text(
            "c1",
            "isMeta",
            "<local-command-caveat>Caveat</local-command-caveat>",
        ),
        text("e1", "isMeta", " "),
        // Claude's stdout says only by its place which call it is for.
        text(
            "s1",
            "isSynthetic",
            "Base directory for this skill: /a\n\nA",
        ),
        skill("m2", "t2", "b"),
        tool_result("t2", json!("Launching skill: b"), None),
        named,
        skill("m3", "t3", "nope"),
        failed,
        // Not a skill's: the failed call loaded none.
        text("s3", "isSynthetic", "something else"),
    ]);
    let instructions: Vec<_> = events
        .iter()
        .filter_map(|e| match e {
            CanonicalEvent::ItemCompleted {
                item:
                    Item {
                        id,
                        parent,
                        body: ItemBody::SkillInstructions { text },
                        ..
                    },
            } => Some((id.as_str(), parent.clone(), text.as_str())),
            _ => None,
        })
        .collect();
    assert_eq!(
        instructions,
        [
            (
                "skill:s1",
                Some(ItemId::tool(RunSeq(1), "t1")),
                "Base directory for this skill: /a\n\nA"
            ),
            (
                "skill:s2",
                Some(ItemId::tool(RunSeq(1), "t2")),
                "Base directory for this skill: /b\n\nB"
            ),
        ]
    );
    let kinds: Vec<_> = events
        .iter()
        .filter_map(|e| match e {
            CanonicalEvent::ItemCompleted {
                item:
                    Item {
                        body: ItemBody::ToolCall { tool, .. },
                        ..
                    },
            } => Some(*tool),
            _ => None,
        })
        .collect();
    assert_eq!(kinds, [ToolKind::Skill; 3]);
}

fn lifecycle(uuid: &str) -> Value {
    json!({"type": "command_lifecycle", "command_uuid": uuid, "state": "started",
        "session_id": SESSION})
}

fn command_echo(uuid: &str, session: &str, name: &str) -> Value {
    let text = format!(
        "<command-name>/{name}</command-name>\n            \
         <command-message>{name}</command-message>\n            <command-args></command-args>"
    );
    json!({"type": "user", "isReplay": true, "uuid": uuid, "session_id": session,
        "parent_tool_use_id": null, "message": {"role": "user", "content": text}})
}

fn in_session(mut frame: Value, session: &str) -> Value {
    frame["session_id"] = json!(session);
    frame
}

/// The user messages, context notices' events and session changes of
/// `events`, in order.
fn context_story(events: &[CanonicalEvent]) -> Vec<String> {
    events
        .iter()
        .filter_map(|event| match event {
            CanonicalEvent::ItemCompleted { item } => match &item.body {
                ItemBody::UserMessage { text, .. } => Some(format!("prompt {text}")),
                _ => None,
            },
            CanonicalEvent::RunStarted {
                provider_session: Some(s),
                ..
            } => Some(format!("session {s}")),
            CanonicalEvent::ContextReset { cause } => Some(format!("reset {cause:?}")),
            CanonicalEvent::Compacting {} => Some("compacting".into()),
            CanonicalEvent::Compacted { .. } => Some("compacted".into()),
            CanonicalEvent::CompactFailed { message } => Some(format!("failed {message:?}")),
            CanonicalEvent::TurnEnded { .. } => Some("end".into()),
            _ => None,
        })
        .collect()
}

#[test]
fn a_clear_is_a_reset_under_a_new_session_and_shows_no_prompt() {
    let next = "76db6799-314f-4206-bd6e-fdafb228a6c0";
    let events = decode(&[
        init("claude-opus-5-5"),
        lifecycle("u1"),
        json!({"type": "conversation_reset", "new_conversation_id": "c2", "uuid": "c2",
            "trigger": "clear", "user_message_uuid": "u1", "session_id": SESSION}),
        json!({"type": "system", "subtype": "hook_started", "hook_name": "SessionStart:clear",
            "session_id": next}),
        json!({"type": "system", "subtype": "init", "session_id": next,
            "model": "claude-opus-5-5"}),
        command_echo("u1", next, "clear"),
        json!({"type": "result", "subtype": "success", "is_error": false, "num_turns": 0,
            "total_cost_usd": 0, "usage": {}, "local_command": "clear", "session_id": next}),
        in_session(lifecycle("u2"), next),
        in_session(prompt("u2", "Start over"), next),
    ]);
    assert_eq!(
        context_story(&events),
        [
            format!("session {SESSION}"),
            "reset Clear".into(),
            format!("session {next}"),
            "end".into(),
            "prompt Start over".into(),
        ]
    );
}

#[test]
fn a_compact_command_shows_its_compaction_alone_and_a_failure_says_why() {
    let status = |fields: Value| {
        let mut frame = json!({"type": "system", "subtype": "status", "session_id": SESSION});
        frame
            .as_object_mut()
            .unwrap()
            .extend(fields.as_object().unwrap().clone());
        frame
    };
    let events = decode(&[
        init("claude-opus-5-5"),
        lifecycle("u1"),
        status(json!({"status": "compacting"})),
        status(json!({"status": null, "compact_result": "failed",
            "compact_error": "Not enough messages to compact."})),
        command_echo("u1", SESSION, "compact"),
        result(0.0, 0),
        // Compacting on its own in a prompt's turn keeps the prompt.
        lifecycle("u2"),
        prompt("u2", "go on"),
        status(json!({"status": "compacting"})),
        json!({"type": "system", "subtype": "compact_boundary", "session_id": SESSION,
            "compact_metadata": {"trigger": "auto", "pre_tokens": 9, "post_tokens": 3}}),
        result(0.0, 0),
    ]);
    assert_eq!(
        context_story(&events),
        [
            format!("session {SESSION}"),
            "compacting".into(),
            "failed Some(\"Not enough messages to compact.\")".into(),
            "end".into(),
            "prompt go on".into(),
            "compacting".into(),
            "compacted".into(),
            "end".into(),
        ]
    );
}

/// The frames of background subagent `task`'s launch by call `call`,
/// acknowledged with `ack` as its `tool_use_result`.
fn background_launch(call: &str, task: &str, ack: Value) -> Vec<Value> {
    let mut result = tool_result(call, json!("Async agent launched successfully."), None);
    result["tool_use_result"] = ack;
    vec![
        tool_use(&format!("m-{call}"), call, "Agent", None),
        json!({"type": "system", "subtype": "task_started", "task_id": task,
            "tool_use_id": call, "task_type": "local_agent", "description": "look",
            "is_backgrounded": true}),
        result,
    ]
}

fn notified(task: &str, call: &str, status: &str) -> Value {
    json!({"type": "system", "subtype": "task_notification", "task_id": task,
        "tool_use_id": call, "status": status, "summary": "said"})
}

#[test]
fn each_background_subagent_that_ends_gets_the_next_turn_claude_starts() {
    let mut frames = vec![init("claude-haiku-5-5"), prompt("u1", "go")];
    frames.extend(background_launch(
        "toolu_a",
        "a1",
        json!({"status": "async_launched"}),
    ));
    frames.extend(background_launch(
        "toolu_b",
        "b1",
        json!({"status": "async_launched"}),
    ));
    // Both end before the launching turn does.
    frames.extend([
        notified("a1", "toolu_a", "failed"),
        notified("b1", "toolu_b", "stopped"),
        result(0.1, 1),
    ]);
    for n in 2..4 {
        frames.extend([
            init("claude-haiku-5-5"),
            json!({"type": "assistant", "parent_tool_use_id": null, "message": {
                "id": format!("relay-{n}"), "content": [{"type": "text", "text": "ok"}]}}),
            result(0.2, 1),
        ]);
    }
    let causes: Vec<_> = (decode(&frames).into_iter())
        .filter_map(|e| match e {
            CanonicalEvent::TurnStarted { cause, .. } => Some(cause),
            _ => None,
        })
        .collect();
    assert_eq!(
        causes[1..],
        [
            TurnCause::Task {
                task: TaskId("a1".into())
            },
            TurnCause::Task {
                task: TaskId("b1".into())
            },
        ]
    );
}

#[test]
fn a_subagent_s_steps_end_with_their_results_and_its_edits_count() {
    let mut frames = vec![init("claude-haiku-5-5"), prompt("u1", "go")];
    frames.extend(background_launch(
        "toolu_a",
        "a1",
        json!({"status": "async_launched"}),
    ));
    let call = |tool: &str, name: &str, input: Value| {
        json!({"type": "assistant", "parent_tool_use_id": "toolu_a", "agent_id": "a1",
            "uuid": format!("u-{tool}"), "message": {"id": format!("m-{tool}"), "content": [
                {"type": "tool_use", "id": tool, "name": name, "input": input}]}})
    };
    let todos = json!({"todos": [{"content": "x", "status": "pending", "activeForm": "x"}]});
    let edit = |old: &str, new: &str| {
        json!({"file_path": "a.txt", "old_string": old,
        "new_string": new})
    };
    let mut failed = tool_result("t-fail", json!("no"), Some("toolu_a"));
    failed["message"]["content"][0]["is_error"] = json!(true);
    frames.extend([
        call("t-todo", "TodoWrite", todos),
        tool_result("t-todo", json!("ok"), Some("toolu_a")),
        call("t-edit", "Edit", edit("a\nb", "a\nc")),
        tool_result("t-edit", json!("ok"), Some("toolu_a")),
        call("t-fail", "Edit", edit("x", "y")),
        failed,
        call("t-more", "Edit", edit("c", "d\ne")),
        tool_result("t-more", json!("ok"), Some("toolu_a")),
        json!({"type": "system", "subtype": "task_notification", "task_id": "a1",
            "tool_use_id": "toolu_a", "status": "completed", "summary": "done",
            "usage": {"total_tokens": 5, "tool_uses": 4, "duration_ms": 9}}),
    ]);
    let events = decode(&frames);
    let steps: Vec<_> = (events.iter())
        .filter_map(|e| match e {
            CanonicalEvent::TaskStep {
                step, kind, state, ..
            } => Some((step.to_string(), *kind, *state)),
            _ => None,
        })
        .collect();
    let step = |tool: &str| format!("tool:1:{tool}");
    assert_eq!(
        steps,
        [
            (step("t-todo"), Some(StepKind::Other), StepState::Running),
            (step("t-todo"), None, StepState::Done),
            (step("t-edit"), Some(StepKind::Edit), StepState::Running),
            (step("t-edit"), None, StepState::Done),
            (step("t-fail"), Some(StepKind::Edit), StepState::Running),
            (step("t-fail"), None, StepState::Failed),
            (step("t-more"), Some(StepKind::Edit), StepState::Running),
            (step("t-more"), None, StepState::Done),
        ]
    );
    let (text, stats) = (events.iter())
        .find_map(|e| match e {
            CanonicalEvent::SubagentReported { text, stats, .. } => Some((text, stats)),
            _ => None,
        })
        .unwrap();
    assert_eq!(text.as_deref(), Some("done"));
    assert_eq!(
        (stats.tokens, stats.steps, stats.duration_ms),
        (Some(5), Some(4), Some(9))
    );
    // The failed edit changed nothing; the two applied to one file add up.
    assert_eq!(
        stats.files,
        [FileStat {
            path: "a.txt".into(),
            added: 3,
            removed: 2
        }]
    );
}

/// What `flagged` makes of a request as claude 2.1.354 asks for a delete by
/// a variable, with `change` over it.
fn flagged_with(change: Value) -> Option<String> {
    let mut request = json!({
        "subtype": "can_use_tool", "tool_name": "Bash", "display_name": "Bash",
        "input": {"command": "rm -f $S/*.png"}, "permission_suggestions": [],
        "decision_reason": "Dangerous rm operation on possibly-empty variable path",
        "decision_reason_type": "safetyCheck", "classifier_approvable": false,
        "tool_use_id": "toolu_1", "suppress_always_allow_rule": true,
    });
    for (key, value) in change.as_object().unwrap() {
        request[key] = value.clone();
    }
    let events = decode(&[
        init("claude-haiku-5-5"),
        json!({"type": "control_request", "request_id": "p1", "request": request}),
    ]);
    match events.last() {
        Some(CanonicalEvent::RequestOpened {
            req: Request::Approval { flagged, .. },
            ..
        }) => flagged.clone(),
        other => panic!("{other:?}"),
    }
}

#[test]
fn only_safety_checks_on_shell_commands_are_flagged() {
    for change in [
        json!({}),
        // One part of a compound command.
        json!({"decision_reason_type": "subcommandResults"}),
        json!({"decision_reason_code": "wide_removal"}),
        json!({"agent_id": "a1"}),
        json!({"tool_name": "Monitor"}),
    ] {
        assert_eq!(
            flagged_with(change.clone()).as_deref(),
            Some("Dangerous rm operation on possibly-empty variable path"),
            "{change}"
        );
    }
    for change in [
        json!({"decision_reason_type": "rule"}),
        json!({"decision_reason_type": "hook"}),
        json!({"decision_reason_type": "other"}),
        json!({"decision_reason_type": null}),
        // A compound command with no safety check in it.
        json!({"decision_reason_type": "subcommandResults", "classifier_approvable": null}),
        // A protected file.
        json!({"classifier_approvable": true}),
        json!({"tool_name": "Edit"}),
        json!({"tool_name": "mcp__drive__send"}),
        json!({"decision_reason_code": "outside_reads_blocked"}),
        // The user's own rule or hook asks too.
        json!({"matched_ask_rule": {"source": "userSettings", "tool_name": "Bash"}}),
        json!({"hook_asked": true}),
        json!({"requires_user_interaction": true}),
        json!({"decision_reason": null}),
    ] {
        assert_eq!(flagged_with(change.clone()), None, "{change}");
    }
}

#[test]
fn a_denial_the_host_decided_is_one_sent_back() {
    let resolved = |answer: Value| {
        let events = decode(&[
            init("claude-haiku-5-5"),
            json!({"type": "control_request", "request_id": "p1", "request": {
                "subtype": "can_use_tool", "tool_name": "Bash", "input": {}}}),
            json!({"type": "control_response", "response": {"subtype": "success",
                "request_id": "p1", "response": answer}}),
        ]);
        match events.last() {
            Some(CanonicalEvent::RequestResolved {
                how: Resolution::Denied { sent_back, .. },
                ..
            }) => *sent_back,
            other => panic!("{other:?}"),
        }
    };
    assert!(resolved(
        json!({"behavior": "deny", "message": "m", "decisionClassification": "config"})
    ));
    assert!(!resolved(json!({"behavior": "deny", "message": "m"})));
}

#[test]
fn prompt_cache_tracks_ttl_preserves_across_pure_reads_and_clears_on_compact() {
    let mut mapper = Mapper::new(RunSeq(1));
    let feed = |mapper: &mut Mapper, frame: Value, at_ms: i64| {
        let line = format!("{frame}\n");
        mapper.line(0, line.as_bytes(), at_ms)
    };
    feed(&mut mapper, init("claude-opus-5-5"), 100);
    // Initial 1h cache creation.
    feed(
        &mut mapper,
        json!({"type": "assistant", "message": {"id": "m1", "model": "claude-opus-5-5",
            "content": [{"type": "text", "text": "hi"}],
            "usage": {"input_tokens": 5, "cache_creation_input_tokens": 210_000,
                "cache_read_input_tokens": 0,
                "cache_creation": {"ephemeral_1h_input_tokens": 210_000,
                    "ephemeral_5m_input_tokens": 0}}}}),
        1_000,
    );
    assert_eq!(
        mapper.prompt_cache(),
        Some(chasm_model::PromptCache {
            at_ms: 1_000,
            ttl_ms: Some(60 * 60 * 1_000),
        })
    );
    // A pure cache read refreshes `at_ms` without losing the 1h TTL.
    feed(
        &mut mapper,
        json!({"type": "assistant", "message": {"id": "m2", "model": "claude-opus-5-5",
            "content": [{"type": "text", "text": "next"}],
            "usage": {"input_tokens": 5, "cache_creation_input_tokens": 0,
                "cache_read_input_tokens": 210_000,
                "cache_creation": {"ephemeral_1h_input_tokens": 0,
                    "ephemeral_5m_input_tokens": 0}}}}),
        5_000,
    );
    assert_eq!(
        mapper.prompt_cache(),
        Some(chasm_model::PromptCache {
            at_ms: 5_000,
            ttl_ms: Some(60 * 60 * 1_000),
        })
    );
    // A 5m API-key cache updates TTL to 5m.
    feed(
        &mut mapper,
        json!({"type": "assistant", "message": {"id": "m3", "model": "claude-opus-5-5",
            "content": [{"type": "text", "text": "api"}],
            "usage": {"input_tokens": 5, "cache_creation_input_tokens": 100,
                "cache_read_input_tokens": 0,
                "cache_creation": {"ephemeral_1h_input_tokens": 0,
                    "ephemeral_5m_input_tokens": 100}}}}),
        9_000,
    );
    assert_eq!(
        mapper.prompt_cache(),
        Some(chasm_model::PromptCache {
            at_ms: 9_000,
            ttl_ms: Some(5 * 60 * 1_000),
        })
    );
    // Compaction clears the prompt cache until the next model request.
    feed(
        &mut mapper,
        json!({"type": "system", "subtype": "compact_boundary", "session_id": SESSION,
            "compact_metadata": {"pre_tokens": 210_000, "post_tokens": 12_000}}),
        10_000,
    );
    assert_eq!(mapper.prompt_cache(), None);
}

#[test]
fn idle_compact_turn_is_tagged_quiet_and_recorded_settled() {
    let uuid = crate::protocol::idle_compact_uuid(42);
    assert!(crate::protocol::is_idle_compact_uuid(&uuid));

    let mut mapper = Mapper::new(RunSeq(1));
    let mut events = Vec::new();
    let mut feed = |frame: Value, at_ms: i64| {
        let line = format!("{frame}\n");
        events.extend(mapper.line(0, line.as_bytes(), at_ms));
    };
    feed(init("claude-opus-5-5"), 100);
    // Real Claude order for `/compact`: command_lifecycle -> status -> compact_boundary
    // -> late user replay -> result.
    feed(
        json!({"type": "command_lifecycle", "command_uuid": uuid, "state": "started"}),
        200,
    );
    feed(
        json!({"type": "system", "subtype": "status", "status": "compacting"}),
        250,
    );
    feed(
        json!({"type": "system", "subtype": "compact_boundary", "session_id": SESSION,
            "compact_metadata": {"pre_tokens": 220_000, "post_tokens": 14_000}}),
        300,
    );
    feed(
        prompt(
            &uuid,
            "<command-name>/compact</command-name><command-message>compact</command-message>",
        ),
        310,
    );
    feed(
        json!({"type": "result", "subtype": "success", "is_error": false,
            "user_message_uuid": uuid, "local_command": "compact",
            "usage": {"input_tokens": 0, "output_tokens": 0}}),
        320,
    );

    assert!(events.iter().any(|e| matches!(
        e,
        CanonicalEvent::TurnStarted {
            cause: TurnCause::Compact { idle: true },
            ..
        }
    )));
    // The idle `/compact` prompt echo must not produce a UserMessage item.
    assert!(!events.iter().any(|e| matches!(
        e,
        CanonicalEvent::ItemCompleted { item }
            if matches!(item.body, ItemBody::UserMessage { .. })
    )));
    assert_eq!(mapper.settled_idle_compacts(), &[uuid]);
}

#[test]
fn fast_stream_delta_matches_value_fallback_for_escapes_whitespace_and_edge_cases() {
    let setup = [
        r#"{"type":"stream_event","session_id":"s1","event":{"type":"message_start","message":{"id":"m1"}}}"#,
        r#"{"type":"stream_event","session_id":"s1","event":{"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":""}}}"#,
        r#"{"type":"stream_event","session_id":"s1","event":{"type":"content_block_start","index":1,"content_block":{"type":"text","text":""}}}"#,
        r#"{"type":"stream_event","session_id":"s1","event":{"type":"content_block_start","index":2,"content_block":{"type":"tool_use","id":"tu1","name":"Bash"}}}"#,
    ];
    let deltas = [
        r#"  { "type": "stream_event", "session_id": "s1", "extra": 1, "event": { "type": "content_block_delta", "index": 0, "delta": { "type": "thinking_delta", "thinking": "hm\u2026" } } }  "#,
        r#"{"type":"stream_event","session_id":"s1","event":{"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"caf\u00e9\n\"hi\""}}}"#,
        r#"{"type":"stream_event","session_id":"s1","event":{"type":"content_block_delta","index":2,"delta":{"type":"input_json_delta","partial_json":"{\"cmd\":\"ls\"}"}}}"#,
        r#"{"type":"stream_event","session_id":"s1","event":{"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"sig"}}}"#,
        // Missing `text` in `text_delta` must fall back and emit Raw.
        r#"{"type":"stream_event","session_id":"s1","event":{"type":"content_block_delta","index":1,"delta":{"type":"text_delta"}}}"#,
        // Interaction frame carrying the keyword must still be handled as interaction.
        r#"{"chasm_interaction":"i1","outcome":"open","note":"content_block_delta"}"#,
    ];

    let run = |escape_keyword: bool| {
        let mut mapper = Mapper::new(RunSeq(1));
        let mut out = Vec::new();
        for (i, line) in setup.iter().enumerate() {
            out.extend(mapper.line(i as u64, line.as_bytes(), i as i64));
        }
        for (i, line) in deltas.iter().enumerate() {
            let line = if escape_keyword {
                line.replace("content_block_delta", "content_block\\u005fdelta")
            } else {
                (*line).to_owned()
            };
            out.extend(mapper.line((i + 10) as u64, line.as_bytes(), (i + 10) as i64));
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
