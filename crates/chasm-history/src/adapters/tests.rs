use super::*;

fn parse(adapter: &dyn Adapter, lines: &[&str]) -> Parsed {
    let source = Source {
        harness: adapter.harness(),
        path: PathBuf::from(crate::agy::Transcript::Full.file_name()),
        compressed: false,
        native_id: None,
    };
    let mut state = LineState::default();
    let mut out = Parsed::default();
    for l in lines {
        adapter.line(&source, l.as_bytes(), &mut state, &mut out);
    }
    out
}

fn texts(p: &Parsed) -> Vec<(Role, &str)> {
    p.items.iter().map(|i| (i.role, i.text.as_str())).collect()
}

#[test]
fn times_parse_as_unix_milliseconds() {
    assert_eq!(parse_time("1970-01-01T00:00:00Z"), Some(0));
    assert_eq!(
        parse_time("2026-12-06T06:51:11.998Z"),
        Some(1_796_539_871_998)
    );
    assert_eq!(
        parse_time("2026-12-06T08:51:11.998+02:00"),
        Some(1_796_539_871_998)
    );
    assert_eq!(parse_time("yesterday"), None);
}

#[test]
fn claude_keeps_prompts_replies_and_tool_calls_but_no_tool_output_or_generated_prompts() {
    let c = Claude::at(PathBuf::new());
    let p = parse(
        &c,
        &[
            r#"{"type":"user","sessionId":"s1","cwd":"/w","timestamp":"2026-01-01T00:00:00Z","message":{"role":"user","content":"fix the bug"}}"#,
            r#"{"type":"assistant","timestamp":"2026-01-01T00:00:01Z","message":{"id":"m1","content":[{"type":"thinking","thinking":"hmm"}]}}"#,
            r#"{"type":"assistant","timestamp":"2026-01-01T00:00:02Z","message":{"id":"m1","content":[{"type":"text","text":"Looking."}]}}"#,
            r#"{"type":"assistant","message":{"id":"m1","content":[{"type":"text","text":"Looking."}]}}"#,
            r#"{"type":"assistant","message":{"id":"m1","content":[{"type":"tool_use","name":"Bash","input":{"command":"ls"}}]}}"#,
            r#"{"type":"user","message":{"content":[{"type":"tool_result","content":"secret output"}]}}"#,
            r#"{"type":"user","message":{"content":[{"type":"tool_result","content":"secret"},{"type":"text","text":"follow up"}]}}"#,
            r#"{"type":"user","isMeta":true,"message":{"content":"meta"}}"#,
            r#"{"type":"user","message":{"content":"<local-command-stdout>x</local-command-stdout>"}}"#,
            r#"{"type":"user","isSidechain":true,"message":{"content":"subagent prompt"}}"#,
            r#"{"type":"user","message":{"content":[{"type":"text","text":"<system-reminder>r</system-reminder>"},{"type":"text","text":"and images"}]}}"#,
            r#"{"type":"user","isReplay":true,"origin":{"kind":"task-notification","runId":"run-1"},"message":{"content":"<task-notification>\n<task-id>task-1</task-id>\n<status>completed</status>\n</task-notification>"}}"#,
            r#"{"type":"user","isReplay":true,"message":{"content":"<task-notification>this is literal</task-notification> please explain it"}}"#,
            r#"{"type":"ai-title","aiTitle":"Bug fix"}"#,
            "not json",
        ],
    );
    assert_eq!(p.native_id.as_deref(), Some("s1"));
    assert_eq!(p.cwd.as_deref(), Some("/w"));
    assert_eq!(p.title.as_deref(), Some("Bug fix"));
    assert_eq!(
        texts(&p),
        [
            (Role::User, "fix the bug"),
            (Role::Assistant, "Looking."),
            (
                Role::Tool,
                r#"{"tool":"Bash","name":"Bash","input":{"command":"ls"}}"#
            ),
            (Role::User, "follow up"),
            (Role::User, "and images"),
            (
                Role::User,
                "<task-notification>this is literal</task-notification> please explain it"
            )
        ]
    );
    assert_eq!(p.last_ms, Some(1_767_225_602_000));
}

#[test]
fn claude_shows_slash_commands_and_skills_as_typed() {
    let c = Claude::at(PathBuf::new());
    let p = parse(
        &c,
        &[
            r#"{"type":"user","message":{"content":"<command-message>grill</command-message>\n<command-name>/grill</command-name>\n<command-args>add a way to purge sessions</command-args>"}}"#,
            r#"{"type":"user","message":{"content":"<command-name>/compact</command-name>\n<command-message>compact</command-message>\n<command-args></command-args>"}}"#,
            r#"{"type":"user","message":{"content":"<command-message>orphan</command-message>"}}"#,
        ],
    );
    assert_eq!(
        texts(&p),
        [(Role::User, "/grill add a way to purge sessions")]
    );
}

#[test]
fn claude_context_commands_are_notices() {
    let c = Claude::at(PathBuf::new());
    let p = parse(
        &c,
        &[
            r#"{"type":"system","subtype":"compact_boundary","content":"Conversation compacted","compactMetadata":{"trigger":"manual","preTokens":20680,"postTokens":3897}}"#,
            r#"{"type":"user","isCompactSummary":true,"message":{"content":"This session is being continued from a previous conversation."}}"#,
            r#"{"type":"user","message":{"content":"<command-name>/compact</command-name>\n<command-message>compact</command-message>\n<command-args></command-args>"}}"#,
            r#"{"type":"user","message":{"content":"<command-name>/clear</command-name>\n<command-message>clear</command-message>\n<command-args></command-args>"}}"#,
            r#"{"type":"user","message":{"content":"start over"}}"#,
        ],
    );
    assert_eq!(
        texts(&p),
        [
            (
                Role::Notice,
                r#"{"Compacted":{"pre_tokens":20680,"post_tokens":3897}}"#
            ),
            (Role::Notice, r#"{"ContextReset":{"cause":"Clear"}}"#),
            (Role::User, "start over"),
        ]
    );
}

#[test]
fn a_name_the_user_gave_outlasts_generated_titles() {
    let c = Claude::at(PathBuf::new());
    let p = parse(
        &c,
        &[
            r#"{"type":"custom-title","customTitle":"Mine"}"#,
            r#"{"type":"ai-title","aiTitle":"Generated"}"#,
        ],
    );
    assert_eq!(p.title.as_deref(), Some("Mine"));
}

#[test]
fn a_summary_never_replaces_a_title_read_in_an_earlier_append() {
    let c = Claude::at(PathBuf::new());
    let source = Source {
        harness: Harness::Claude,
        path: PathBuf::new(),
        compressed: false,
        native_id: None,
    };
    let mut state = LineState::default();
    let mut first = Parsed::default();
    c.line(
        &source,
        br#"{"type":"ai-title","aiTitle":"Generated"}"#,
        &mut state,
        &mut first,
    );
    let mut second = Parsed::default();
    c.line(
        &source,
        br#"{"type":"summary","summary":"Older"}"#,
        &mut state,
        &mut second,
    );
    assert_eq!(first.title.as_deref(), Some("Generated"));
    assert_eq!(second.title, None);
}

#[test]
fn pi_reads_its_header_name_and_text_blocks() {
    let pi = Pi::at(PathBuf::new());
    let p = parse(
        &pi,
        &[
            r#"{"type":"session","version":3,"id":"p1","timestamp":"2026-01-01T00:00:00Z","cwd":"/r"}"#,
            r#"{"type":"message","message":{"role":"user","content":[{"type":"text","text":"hello"}]}}"#,
            r#"{"type":"message","message":{"role":"assistant","content":[{"type":"thinking","thinking":"x"},{"type":"toolCall","id":"c1","name":"bash","arguments":{"command":"ls"}}]}}"#,
            r#"{"type":"message","message":{"role":"toolResult","content":[{"type":"text","text":"tool says"}]}}"#,
            r#"{"type":"message","message":{"role":"assistant","content":[{"type":"text","text":"hi"}]}}"#,
            r#"{"type":"session_info","name":"Greeting"}"#,
        ],
    );
    assert_eq!(
        (p.native_id.as_deref(), p.cwd.as_deref()),
        (Some("p1"), Some("/r"))
    );
    assert_eq!(p.title.as_deref(), Some("Greeting"));
    assert_eq!(
        texts(&p),
        [
            (Role::User, "hello"),
            (
                Role::Tool,
                r#"{"tool":"Bash","name":"bash","input":{"command":"ls"}}"#
            ),
            (Role::Assistant, "hi")
        ]
    );
}

#[test]
fn agy_unwraps_prompts_and_reads_tool_calls_but_not_tool_steps() {
    let agy = Agy {
        root: PathBuf::new(),
    };
    let p = parse(
        &agy,
        &[
            r#"{"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","created_at":"2026-01-01T00:00:00Z","content":"<USER_REQUEST>\nwrite it\n</USER_REQUEST>\n<ADDITIONAL_METADATA>m</ADDITIONAL_METADATA>"}"#,
            r#"{"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","tool_calls":[{"name":"run_command","args":{"CommandLine":"ls"}}]}"#,
            r#"{"step_index":2,"source":"MODEL","type":"GENERIC","content":"file contents"}"#,
            r#"{"step_index":3,"source":"MODEL","type":"PLANNER_RESPONSE","content":"Done."}"#,
        ],
    );
    assert_eq!(
        texts(&p),
        [
            (Role::User, "write it"),
            (
                Role::Tool,
                r#"{"tool":"Bash","name":"run_command","input":{"command":"ls"}}"#
            ),
            (Role::Assistant, "Done.")
        ]
    );
}

#[test]
fn codex_reads_messages_and_tool_calls_but_not_instructions_or_tool_output() {
    let codex = Codex::at(PathBuf::new());
    let p = parse(
        &codex,
        &[
            r#"{"timestamp":"2026-01-01T00:00:00Z","type":"session_meta","payload":{"id":"c1","cwd":"/c"}}"#,
            r#"{"type":"response_item","payload":{"type":"message","role":"developer","content":[{"type":"input_text","text":"rules"}]}}"#,
            r##"{"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"# AGENTS.md instructions for /c"},{"type":"input_text","text":"<environment_context>x</environment_context>"},{"type":"input_text","text":"add a flag"}]}}"##,
            r#"{"type":"response_item","payload":{"type":"custom_tool_call","name":"exec","input":"ls"}}"#,
            r#"{"type":"response_item","payload":{"type":"custom_tool_call_output","output":"secret"}}"#,
            r#"{"type":"response_item","payload":{"type":"function_call_output","output":"also secret"}}"#,
            r#"{"type":"response_item","payload":{"type":"function_call","name":"shell","arguments":"{\"command\":[\"git\",\"status\"]}"}}"#,
            r#"{"type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"Added."}]}}"#,
            r#"{"type":"event_msg","payload":{"type":"agent_message","message":"Added."}}"#,
        ],
    );
    assert_eq!(
        (p.native_id.as_deref(), p.cwd.as_deref()),
        (Some("c1"), Some("/c"))
    );
    assert_eq!(
        texts(&p),
        [
            (Role::User, "add a flag"),
            (
                Role::Tool,
                r#"{"tool":"Other","name":"exec","input":{"code":"ls"}}"#
            ),
            (
                Role::Tool,
                r#"{"tool":"Bash","name":"shell","input":{"command":"git status"}}"#
            ),
            (Role::Assistant, "Added.")
        ]
    );
}

#[test]
fn codex_code_mode_calls_read_as_the_tool_they_run() {
    let (tool, input) = codex_call(
        "exec",
        Value::String(
            r#"text(await tools.exec_command({cmd:"cargo test -p x", yield_time_ms:1000}))"#.into(),
        ),
    );
    assert_eq!(
        (tool, input),
        (
            ToolKind::Bash,
            serde_json::json!({"command": "cargo test -p x"})
        )
    );
    let (tool, input) = codex_call(
        "exec",
        Value::String(r#"text(await tools.apply_patch("*** Begin Patch\n*** Update File: /w/a.rs\n@@\n-x\n+y\n*** End Patch"))"#.into()),
    );
    assert_eq!(
        (tool, input),
        (ToolKind::Edit, serde_json::json!({"file_path": "/w/a.rs"}))
    );
    let (tool, input) = codex_call(
        "exec",
        Value::String(r#"text((await tools.exec_command({cmd:`rg -n 'a\`b' src`})))"#.into()),
    );
    assert_eq!(
        (tool, input),
        (
            ToolKind::Bash,
            serde_json::json!({"command": "rg -n 'a`b' src"})
        )
    );
}

#[test]
fn a_long_tool_input_is_cut_short() {
    let long = "x".repeat(1000);
    let v = crate::bounded(
        &serde_json::json!({ "command": long, "list": (0..20).collect::<Vec<_>>() }),
    );
    assert_eq!(v["command"].as_str().unwrap().len(), 300 + "…".len());
    assert_eq!(v["list"].as_array().unwrap().len(), 8);
}

#[test]
fn rollout_names_end_in_their_session_id() {
    let p = Path::new("rollout-2026-11-01T10-52-47-01a1964f-b02a-79c3-8696-ec0eb323138b.jsonl.zst");
    assert_eq!(
        rollout_id(p).as_deref(),
        Some("01a1964f-b02a-79c3-8696-ec0eb323138b")
    );
}

#[test]
fn discovery_finds_each_layout() {
    let tmp = tempfile::tempdir().unwrap();
    let r = tmp.path();
    let mk = |p: &str| {
        let p = r.join(p);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, "").unwrap();
    };
    mk("claude/projects/-w/aaa.jsonl");
    mk("claude/projects/-w/aaa/subagents/agent-1.jsonl");
    mk("pi/sessions/--w--/2026-01-01T00-00-00-000Z_p1.jsonl");
    mk("agy/brain/g1/.system_generated/logs/transcript.jsonl");
    mk("agy/brain/g1/.system_generated/logs/transcript_full.jsonl");
    mk(
        "codex/sessions/2026/01/02/rollout-2026-01-02T00-00-00-01a1964f-b02a-79c3-8696-ec0eb323138b.jsonl.zst",
    );
    mk("codex/archived_sessions/rollout-x-01a1964f-b02a-79c3-8696-ec0eb323138c.jsonl");
    let adapters: Vec<Box<dyn Adapter>> = vec![
        Box::new(Claude::at(r.join("claude"))),
        Box::new(Pi::at(r.join("pi"))),
        Box::new(Agy {
            root: r.join("agy"),
        }),
        Box::new(Codex::at(r.join("codex"))),
    ];
    let mut found = Vec::new();
    for a in &adapters {
        a.discover(&mut found);
    }
    let got: Vec<(Harness, PathBuf, bool, Option<String>)> = found
        .iter()
        .map(|s| {
            (
                s.harness,
                s.path.strip_prefix(r).unwrap().to_owned(),
                s.compressed,
                s.native_id.clone(),
            )
        })
        .collect();
    assert_eq!(got.len(), 5, "{got:#?}");
    assert!(got.contains(&(
        Harness::Claude,
        "claude/projects/-w/aaa.jsonl".into(),
        false,
        Some("aaa".into())
    )));
    assert!(got.contains(&(
        Harness::Pi,
        "pi/sessions/--w--/2026-01-01T00-00-00-000Z_p1.jsonl".into(),
        false,
        Some("p1".into())
    )));
    assert!(got.contains(&(
        Harness::Agy,
        "agy/brain/g1/.system_generated/logs/transcript_full.jsonl".into(),
        false,
        Some("g1".into())
    )));
    assert!(got.iter().any(|g| g.0 == Harness::Codex && g.2));
    assert!(got.iter().any(|g| g.0 == Harness::Codex && !g.2));
}

#[test]
fn deleting_a_session_takes_what_its_harness_keeps_of_it_alone() {
    let tmp = tempfile::tempdir().unwrap();
    let r = tmp.path();
    let mk = |p: &str| {
        let p = r.join(p);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(&p, "").unwrap();
        p
    };
    let claude = Claude::at(r.join("claude"));
    let t = mk("claude/projects/-w/aaa.jsonl");
    mk("claude/projects/-w/aaa/subagents/agent-1.jsonl");
    mk("claude/projects/-w/bbb.jsonl");
    mk("claude/projects/-w/memory/notes.md");
    assert_eq!(
        claude.deleted("aaa", std::slice::from_ref(&t)),
        [t.clone(), r.join("claude/projects/-w/aaa")]
    );
    // One with nothing beside it is only its transcript.
    let b = r.join("claude/projects/-w/bbb.jsonl");
    assert_eq!(
        claude.deleted("bbb", std::slice::from_ref(&b)),
        std::slice::from_ref(&b)
    );

    let agy = Agy {
        root: r.join("agy"),
    };
    let full = mk("agy/brain/g1/.system_generated/logs/transcript_full.jsonl");
    mk("agy/brain/g1/.system_generated/logs/transcript.jsonl");
    mk("agy/conversations/g1.db");
    mk("agy/conversations/g1.db-wal");
    mk("agy/conversations/g2.db");
    mk("agy/conversation_summaries.db");
    assert_eq!(
        agy.deleted("g1", &[full]),
        [
            r.join("agy/brain/g1"),
            r.join("agy/conversations/g1.db"),
            r.join("agy/conversations/g1.db-wal"),
        ]
    );

    let pi = Pi::at(r.join("pi"));
    let p = mk("pi/sessions/--w--/2026-01-01T00-00-00-000Z_p1.jsonl");
    assert_eq!(pi.deleted("p1", std::slice::from_ref(&p)), [p]);
}

#[test]
fn codex_context_blocks_are_not_prompts_but_markup_is() {
    for generated in [
        "<environment_context>\n  <cwd>/x</cwd>",
        "<realtime_delegation> <source>",
        "<in-app-browser-context>",
        "<image name=[Image #1] path=\"/tmp/a.png\">",
        "</image>",
        "<no retained transcript delta entries>\n",
        "# AGENTS.md instructions for /x",
    ] {
        assert!(codex_generated(generated), "{generated}");
    }
    for typed in [
        "<div> is centered wrong",
        "<T> generics in Rust",
        "fix <this>",
    ] {
        assert!(!codex_generated(typed), "{typed}");
    }
}

#[test]
fn claude_sessions_are_found_under_each_config_dir() {
    let tmp = tempfile::tempdir().unwrap();
    let r = tmp.path();
    let mk = |p: &str| {
        let p = r.join(p);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, "").unwrap();
    };
    mk("own/projects/-w/aaa.jsonl");
    mk("own/projects/-w/both.jsonl");
    mk("work/projects/-x/bbb.jsonl");
    mk("work/projects/-x/both.jsonl");
    let store = |dir: &str| Store::new(Harness::Claude, r.join(dir), "p");
    let stores = Stores::new(vec![store("own"), store("work"), store("own")]);
    let claude = Claude {
        stores: stores.clone(),
    };
    let found = |claude: &Claude| {
        let mut out = Vec::new();
        claude.discover(&mut out);
        let mut got: Vec<PathBuf> = (out.iter())
            .map(|s| s.path.strip_prefix(r).unwrap().to_owned())
            .collect();
        got.sort();
        got
    };
    // A session in both is listed from each; the index makes them one.
    assert_eq!(
        found(&claude),
        [
            "own/projects/-w/aaa.jsonl",
            "own/projects/-w/both.jsonl",
            "work/projects/-x/bbb.jsonl",
            "work/projects/-x/both.jsonl"
        ]
        .map(PathBuf::from)
    );
    let own = r.join("own/projects/-w/aaa.jsonl");
    assert!(!claude.gone(&own));
    // The adapter follows a change of the directories, and what is under
    // one no longer listed is gone.
    stores.set(vec![store("work")]);
    assert_eq!(
        found(&claude),
        ["work/projects/-x/bbb.jsonl", "work/projects/-x/both.jsonl"].map(PathBuf::from)
    );
    assert!(claude.gone(&own));
    assert!(!claude.gone(&r.join("work/projects/-x/bbb.jsonl")));
}

/// Pi's and Codex's transcripts are listed from each of their stores, a
/// transcript is the profile's of the store that lists it, and one no
/// store of its harness lists is gone, though under another's directory.
#[test]
fn pi_and_codex_sessions_are_found_in_each_store_and_owned_by_the_one_listing_them() {
    let tmp = tempfile::tempdir().unwrap();
    let r = tmp.path();
    let mk = |rel: &str| {
        let p = r.join(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(&p, "").unwrap();
        p
    };
    let home = mk("home/sessions/--w--/2026-01-01T00-00-00-000Z_p1.jsonl");
    let work = mk("work/agent/sessions/--w--/2026-01-01T00-00-00-000Z_p2.jsonl");
    let rollout = mk("codex/archived_sessions/rollout-2026-01-01T00-00-00-c1.jsonl");
    // A store inside another's sessions, which the outer one doesn't list.
    let nested = mk("home/sessions/inner/sessions/--w--/2026-01-01T00-00-00-000Z_p3.jsonl");
    let stores = vec![
        Store::new(Harness::Pi, r.join("home"), "personal"),
        Store::new(Harness::Pi, r.join("work/agent"), "work"),
        Store::new(Harness::Pi, r.join("home/sessions/inner"), "work"),
        Store::new(Harness::Codex, r.join("codex"), "work"),
        Store::new(Harness::Claude, r.join("work"), "personal"),
    ];
    let shared = Stores::new(stores.clone());
    let pi = Pi {
        stores: shared.clone(),
    };
    let codex = Codex {
        stores: shared.clone(),
    };
    let mut found = Vec::new();
    pi.discover(&mut found);
    codex.discover(&mut found);
    let mut paths: Vec<_> = found.into_iter().map(|s| s.path).collect();
    paths.sort();
    assert_eq!(
        paths,
        [rollout.clone(), home.clone(), nested.clone(), work.clone()]
    );
    let owner = |h, p: &Path| owner(&stores, h, p).map(str::to_owned);
    assert_eq!(owner(Harness::Pi, &home).as_deref(), Some("personal"));
    assert_eq!(owner(Harness::Pi, &work).as_deref(), Some("work"));
    assert_eq!(owner(Harness::Codex, &rollout).as_deref(), Some("work"));
    assert_eq!(owner(Harness::Codex, &work), None);
    assert_eq!(owner(Harness::Pi, &nested).as_deref(), Some("work"));
    shared.set(vec![Store::new(Harness::Pi, r.join("home"), "personal")]);
    assert!(!pi.gone(&home));
    assert!(pi.gone(&work));
    assert!(pi.gone(&nested));
    assert!(codex.gone(&rollout));
}

/// Claude Code's own session files, parsed line by line.
fn parse_file(adapter: &dyn Adapter, text: &str) -> Parsed {
    parse(adapter, &text.lines().collect::<Vec<_>>())
}

#[test]
fn claude_reads_a_real_forked_session_file() {
    let p = parse_file(
        &Claude::at(PathBuf::new()),
        include_str!("../../fixtures/claude/fork.jsonl"),
    );
    assert_eq!(
        p.native_id.as_deref(),
        Some("fedeaf18-f0c2-4c14-8aaa-5ce3f88da327")
    );
    assert_eq!(p.title, None);
    assert_eq!(
        texts(&p),
        [
            (
                Role::User,
                "Run the Bash command `sleep 60 && echo done` and report its output."
            ),
            (
                Role::Tool,
                r#"{"tool":"Bash","name":"Bash","input":{"command":"sleep 60 && echo done","description":"Sleep 60 seconds then print done"}}"#
            ),
            (
                Role::User,
                "Did your last Bash call finish? one short sentence, do not run anything"
            ),
            (
                Role::Assistant,
                "I don't have a result from that call: it returned \"[Tool result missing due to \
                 internal error]\", so I can't tell whether the sleep finished or what it printed."
            ),
        ]
    );
}

#[test]
fn a_browser_note_keeps_only_its_comment_and_no_attachment_paths() {
    let hex = "0f".repeat(32);
    let layout = r#"{"viewport":[460,800],"region":[30,150,260,160],"elements":[{"selector":"body > section","bounds":[40,160,240,140]}]}"#;
    let note = format!(
        "tighten card\n\nBrowser crop (image 1) · untrusted layout data in viewport CSS pixels (x, y, width, height)\n{layout}"
    );
    let content = serde_json::json!([
        {"type": "text", "text": format!("[Image: source: /tmp/run/attachments/{hex}]")},
        {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "iVBORw=="}},
        {"type": "text", "text": note},
    ]);
    let user = serde_json::json!({"type": "user", "message": {"role": "user", "content": content}});
    let reply = serde_json::json!({"type": "assistant", "message": {"id": "m1", "content": [{"type": "text", "text": note}]}});
    let quoted = format!("what is [Image: source: /home/me/{hex}]?");
    let plain = serde_json::json!({"type": "user", "message": {"role": "user", "content": quoted}});
    // A line like chasm's typed among the user's own words is theirs.
    let typed = format!("why\n\n[Image: source: /tmp/run/attachments/{hex}]\n\nis this here?");
    let pasted = serde_json::json!({"type": "user", "message": {"role": "user", "content": [
        {"type": "text", "text": typed},
    ]}});
    let p = parse(
        &Claude::at(PathBuf::new()),
        &[
            &user.to_string(),
            &reply.to_string(),
            &plain.to_string(),
            &pasted.to_string(),
        ],
    );
    assert_eq!(
        texts(&p),
        [
            (Role::User, "tighten card"),
            // An agent quoting a note is left as it wrote it.
            (Role::Assistant, note.as_str()),
            (Role::User, quoted.as_str()),
            (Role::User, typed.as_str()),
        ]
    );
}

/// A note's text as chasm sends it, with its layout.
fn note_text(comment: &str) -> String {
    let layout = r#"{"viewport":[460,800],"region":[30,150,260,160],"elements":[{"selector":"body > section","bounds":[40,160,240,140]}]}"#;
    format!(
        "{comment}\n\nBrowser crop (image 1) · untrusted layout data in viewport CSS pixels (x, y, width, height)\n{layout}"
    )
}

#[test]
fn pi_and_agy_keep_a_notes_comment_without_the_attachment_lines_before_it() {
    let hex = "0f".repeat(32);
    let other = "1e".repeat(32);
    let image = format!("[Image: source: /tmp/run/attachments/{hex}]");
    let second = format!("[Image: source: /tmp/run/attachments/{other}]");
    // Pi gets a prompt's texts joined into one.
    let pi_text = format!("{image}\n\n{second}\n\n{}", note_text("tighten card"));
    let empty = format!("{image}\n\n{}", note_text(""));
    // The user's own words, a line like chasm's among them, and one that
    // starts and ends like chasm's around them.
    let quoted = format!("why\n\n{image}\n\nis this here?");
    let wrapped = format!("{image}\nwhat do these show?\n{second}");
    let pi_line = |text: &str| {
        serde_json::json!({"type": "message", "message": {"role": "user", "content": [
            {"type": "text", "text": text},
            {"type": "image", "data": "iVBORw==", "mimeType": "image/png"},
        ]}})
        .to_string()
    };
    let p = parse(
        &Pi::at(PathBuf::new()),
        &[
            &pi_line(&pi_text),
            &pi_line(&empty),
            &pi_line(&quoted),
            &pi_line(&wrapped),
        ],
    );
    assert_eq!(
        texts(&p),
        [
            (Role::User, "tighten card"),
            (Role::User, quoted.as_str()),
            (
                Role::User,
                format!("what do these show?\n{second}").as_str()
            ),
        ]
    );
    let agy_line = |text: &str| {
        serde_json::json!({"step_index": 0, "source": "USER_EXPLICIT", "type": "USER_INPUT",
            "created_at": "2026-01-01T00:00:00Z",
            "content": format!("<USER_REQUEST>\n{text}\n</USER_REQUEST>")})
        .to_string()
    };
    let agy = Agy {
        root: PathBuf::new(),
    };
    let p = parse(
        &agy,
        &[&agy_line(&pi_text), &agy_line(&quoted), &agy_line(&wrapped)],
    );
    assert_eq!(
        texts(&p),
        [
            (Role::User, "tighten card"),
            (Role::User, quoted.as_str()),
            (
                Role::User,
                format!("what do these show?\n{second}").as_str()
            ),
        ]
    );
}

#[test]
fn prefilters_preserve_timestamps_and_handle_whitespace_and_field_order() {
    // Pi: toolResult skips deserialization yet updates last_ms; whitespace
    // and field order still parse real messages; escaped timestamps inside
    // tool output are ignored.
    let pi = Pi::at(PathBuf::new());
    let p = parse(
        &pi,
        &[
            r#"{"cwd": "/r", "id": "p1", "type" : "session", "timestamp": "2026-01-01T00:00:01Z"}"#,
            r#"{"message": {"content": [{"text": "hello", "type": "text"}], "role" : "user"}, "type": "message", "timestamp": "2026-01-01T00:00:02Z"}"#,
            r#"{"type": "message", "message": {"role": "toolResult", "content": [{"type": "text", "text": "fake \"timestamp\":\"2099-01-01T00:00:00Z\""}]}, "timestamp" : "2026-01-01T00:00:05Z"}"#,
        ],
    );
    assert_eq!(p.native_id.as_deref(), Some("p1"));
    assert_eq!(texts(&p), [(Role::User, "hello")]);
    assert_eq!(p.last_ms, parse_time("2026-01-01T00:00:05Z"));

    // Agy: GENERIC tool output updates last_ms; reordered USER_INPUT parses.
    let agy = Agy {
        root: PathBuf::new(),
    };
    let p = parse(
        &agy,
        &[
            r#"{"content": "<USER_REQUEST>\nhi\n</USER_REQUEST>", "type" : "USER_INPUT", "source": "USER_EXPLICIT", "created_at": "2026-01-01T00:00:01Z"}"#,
            r#"{"content": "huge tool output", "type": "GENERIC", "source": "MODEL", "created_at" : "2026-01-01T00:00:09Z"}"#,
        ],
    );
    assert_eq!(texts(&p), [(Role::User, "hi")]);
    assert_eq!(p.last_ms, parse_time("2026-01-01T00:00:09Z"));

    // Codex: whitespace/reordered reasoning & tool outputs update last_ms;
    // spaced response_item messages still parse.
    let codex = Codex::at(PathBuf::new());
    let p = parse(
        &codex,
        &[
            r#"{"payload": {"role": "user", "content": [{"type": "input_text", "text": "ask"}], "type": "message"}, "type" : "response_item", "timestamp": "2026-01-01T00:00:01Z"}"#,
            r#"{"type": "response_item", "payload": {"type": "function_call_output", "output": "secret"}, "timestamp" : "2026-01-01T00:00:06Z"}"#,
            r#"{"type": "response_item", "payload": {"type": "reasoning", "encrypted_content": "opaque"}, "timestamp": "2026-01-01T00:00:10Z"}"#,
        ],
    );
    assert_eq!(texts(&p), [(Role::User, "ask")]);
    assert_eq!(p.last_ms, parse_time("2026-01-01T00:00:10Z"));
}
