use chasm_core::channel::{Channel, ChannelPaths};
use chasm_run::session_dir::{IN_LOG, OUT, OUT_IDX};
use serde_json::{Value, json};

use super::*;

const SESSION: &str = "01K0A7Z8B4C5D6E7F8G9HJKMNP";

/// A session of `harness` whose runs' evidence tests write.
struct Chat {
    source: RunSource,
    db: Connection,
    home: tempfile::TempDir,
}

/// A line the agent wrote, or a write of chasm's, at a time.
enum Io {
    Out(u64, Value),
    In(u64, Value),
}
use Io::{In, Out};

impl Chat {
    fn new(harness: Harness) -> Self {
        let home = tempfile::tempdir().unwrap();
        let paths = ChannelPaths::new(Channel::parse("test-pace").unwrap(), home.path(), 501);
        std::fs::create_dir_all(&paths.data_dir).unwrap();
        let db = crate::db::open(&paths.data_dir.join(crate::db::DB_FILE)).unwrap();
        db.execute(
            "INSERT INTO sessions (session_id, profile_id, cwd, created_at, harness) \
             VALUES (?1, 'p', '/', 0, ?2)",
            params![SESSION, harness.as_str()],
        )
        .unwrap();
        Self {
            source: RunSource::new(paths),
            db,
            home,
        }
    }

    /// Writes the evidence of run `run` so far.
    fn run(&self, run: u32, evidence: &[Io]) {
        let dir = self.source.dir(SESSION, RunSeq(run));
        std::fs::create_dir_all(&dir).unwrap();
        let (mut out, mut idx, mut input) = (Vec::new(), Vec::new(), Vec::new());
        for (seq, io) in evidence.iter().enumerate() {
            let obs_seq = seq as u64 + 1;
            match io {
                Out(at, line) => {
                    out.extend(format!("{line}\n").into_bytes());
                    let record = IdxRecord {
                        out_offset: out.len() as u64,
                        wall_ms: *at,
                        mono_ns: *at,
                        obs_seq,
                    };
                    idx.extend(chasm_shim_protocol::encode_msg(&record).unwrap());
                }
                In(at, line) => {
                    let record = InRecord::Accepted {
                        req_id: obs_seq.into(),
                        epoch: 1,
                        out_offset: out.len() as u64,
                        obs_seq,
                        wall_ms: *at,
                        payload: format!("{line}\n").into_bytes(),
                    };
                    input.extend(chasm_shim_protocol::encode_msg(&record).unwrap());
                }
            }
        }
        std::fs::write(dir.join(OUT), out).unwrap();
        std::fs::write(dir.join(OUT_IDX), idx).unwrap();
        std::fs::write(dir.join(IN_LOG), input).unwrap();
    }

    fn pace(&self) -> ChatPace {
        count(&self.db, &self.source, SESSION).unwrap().unwrap()
    }
}

fn event(event: Value) -> Value {
    json!({"type": "stream_event", "event": event, "parent_tool_use_id": null})
}

fn tool_use(id: &str) -> Value {
    json!({"type": "assistant", "parent_tool_use_id": null,
        "message": {"content": [{"type": "tool_use", "id": id, "name": "Bash", "input": {}}]}})
}

fn tool_result(id: &str) -> Value {
    json!({"type": "user", "parent_tool_use_id": null,
        "message": {"content": [{"type": "tool_result", "tool_use_id": id, "content": "x"}]}})
}

/// A turn of two calls: the first starts two tools, one while it still
/// writes and one that the user has to allow.
fn claude_turn() -> Vec<Io> {
    let requesting = || json!({"type": "system", "subtype": "status", "status": "requesting"});
    vec![
        Out(1000, requesting()),
        Out(
            2010,
            json!({"type": "stream_event", "ttft_ms": 1000,
            "event": {"type": "message_start"}, "parent_tool_use_id": null}),
        ),
        Out(2210, event(json!({"type": "content_block_start"}))),
        Out(3000, tool_use("a")),
        Out(
            4210,
            event(json!({"type": "message_delta", "usage": {"output_tokens": 100}})),
        ),
        Out(4210, tool_use("b")),
        // A subagent's call is its tool's time.
        Out(
            4300,
            json!({"type": "stream_event", "event": {"type": "message_delta",
            "usage": {"output_tokens": 9000}}, "parent_tool_use_id": "a"}),
        ),
        Out(
            5210,
            json!({"type": "control_request", "request_id": "r",
            "request": {"subtype": "can_use_tool"}}),
        ),
        Out(6000, tool_result("a")),
        In(
            60000,
            json!({"type": "control_response", "response": {"request_id": "r"}}),
        ),
        Out(61000, tool_result("b")),
        Out(61000, requesting()),
        Out(
            61500,
            json!({"type": "stream_event", "ttft_ms": 500,
            "event": {"type": "message_start"}, "parent_tool_use_id": null}),
        ),
        Out(61600, event(json!({"type": "content_block_start"}))),
        Out(
            62600,
            event(json!({"type": "message_delta", "usage": {"output_tokens": 200}})),
        ),
        Out(62700, json!({"type": "result", "subtype": "success"})),
    ]
}

#[test]
fn time_is_the_models_or_the_tools_once_and_never_the_users() {
    let chat = Chat::new(Harness::Claude);
    let turn = claude_turn();
    let whole = ChatPace {
        turns: 1,
        calls: 2,
        // 1010 to 4210, 61000 to 62600.
        model_ms: 4800,
        // 4210 to 5210, 60000 to 61000.
        tool_ms: 2000,
        partial: false,
        // 1200 and 600.
        first_token_ms: Some(900),
        // 300 tokens in 2 and 1 seconds.
        tokens_per_s: Some(100.),
    };
    // However often it is read on the way.
    for upto in 1..=turn.len() {
        chat.run(1, &turn[..upto]);
        let _ = count(&chat.db, &chat.source, SESSION).unwrap();
    }
    assert_eq!(chat.pace(), whole);
    // A run cut off in a call: the next one's turn is another.
    chat.run(2, &turn[..3]);
    chat.run(3, &turn);
    let pace = chat.pace();
    assert_eq!((pace.turns, pace.calls), (2, 4));
    assert_eq!(so_far(&chat.db, SESSION).unwrap(), Some(pace));
}

#[test]
fn a_call_asked_at_an_unknown_time_has_no_first_token() {
    let chat = Chat::new(Harness::Claude);
    let start = json!({"type": "message_start"});
    chat.run(
        1,
        &[
            Out(1000, event(start)),
            Out(1000, event(json!({"type": "content_block_start"}))),
            Out(
                3000,
                event(json!({"type": "message_delta", "usage": {"output_tokens": 200}})),
            ),
            Out(3000, json!({"type": "result", "subtype": "success"})),
        ],
    );
    let pace = chat.pace();
    assert_eq!((pace.model_ms, pace.partial), (2000, true));
    assert_eq!(pace.first_token_ms, None);
    assert_eq!(pace.tokens_per_s, Some(100.));
}

#[test]
fn antigravity_is_asked_again_once_all_its_tools_are_done() {
    let chat = Chat::new(Harness::Agy);
    let update = |update: Value| json!({"method": "session/update", "params": {"sessionId": "s", "update": update}});
    let tool = |id: &str, status: &str| {
        update(json!({"sessionUpdate": "tool_call_update", "toolCallId": id, "status": status}))
    };
    let used = || {
        update(json!({"sessionUpdate": "usage_update",
            "_meta": {"antigravity": {"turnUsage": {"inputTokens": 1}}}}))
    };
    chat.run(
        1,
        &[
            In(
                1000,
                json!({"id": 1, "method": "session/prompt", "params": {"sessionId": "s"}}),
            ),
            Out(3000, used()),
            Out(3000, tool("a", "in_progress")),
            Out(4000, tool("a", "completed")),
            // Of the same answer.
            Out(4500, tool("b", "in_progress")),
            Out(5000, tool("b", "completed")),
            Out(9000, used()),
            Out(9100, json!({"id": 1, "result": {"stopReason": "end_turn"}})),
        ],
    );
    let pace = chat.pace();
    assert_eq!((pace.turns, pace.calls), (1, 2));
    assert_eq!((pace.model_ms, pace.tool_ms), (6000, 1500));
    assert_eq!((pace.first_token_ms, pace.tokens_per_s), (None, None));
}

#[test]
fn codex_s_times_are_its_rollout_s_of_the_turns_that_chasm_ran() {
    let chat = Chat::new(Harness::Codex);
    let days = chat.home.path().join("codex/sessions/2026/12/31");
    std::fs::create_dir_all(&days).unwrap();
    let path = days.join("rollout-2026-12-31T00-00-00-main.jsonl");
    let notify = |method: &str, params: Value| {
        let mut params = params;
        params["threadId"] = json!("main");
        json!({"method": method, "params": params})
    };
    let used = |turn: &str, total: u64| {
        notify(
            "thread/tokenUsage/updated",
            json!({"turnId": turn, "tokenUsage": {"total": {"totalTokens": total}}}),
        )
    };
    chat.run(
        1,
        &[
            Out(
                900,
                json!({"id": 1, "result": {"model": "m",
                "thread": {"id": "main", "path": path}}}),
            ),
            // What a resumed thread repeats is no call.
            Out(950, used("old", 5)),
            Out(1000, notify("turn/started", json!({"turn": {"id": "t"}}))),
            Out(
                5000,
                json!({"id": 7, "method": "item/commandExecution/requestApproval",
                "params": {"threadId": "main"}}),
            ),
            In(8000, json!({"id": 7, "result": {}})),
            Out(9000, used("t", 10)),
            Out(12000, used("t", 20)),
            Out(
                12000,
                notify("turn/completed", json!({"turn": {"id": "t"}})),
            ),
        ],
    );
    let pace = chat.pace();
    assert_eq!((pace.turns, pace.calls, pace.model_ms), (1, 2, 0));
    assert!(pace.partial, "the rollout isn't there");

    let at = |ms: i64| {
        let time = chrono::DateTime::from_timestamp_millis(ms).unwrap();
        time.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string()
    };
    let line = |ms: i64, kind: &str, payload: Value| {
        format!(
            "{}\n",
            json!({"timestamp": at(ms), "type": kind, "payload": payload})
        )
    };
    let call_used = json!({"usage": {"output_tokens": 50}});
    let turn = |id: &str| {
        [
            line(
                1000,
                "event_msg",
                json!({"type": "task_started", "turn_id": id}),
            ),
            line(
                1500,
                "response_item",
                json!({"type": "message", "role": "user"}),
            ),
            line(
                3000,
                "event_msg",
                json!({"type": "item_completed", "started_at_ms": 2500,
                "item": {"type": "Reasoning"}}),
            ),
            line(
                3500,
                "response_item",
                json!({"type": "custom_tool_call", "call_id": "c"}),
            ),
            line(3500, "token_usage_record", call_used.clone()),
            line(
                9000,
                "response_item",
                json!({"type": "custom_tool_call_output", "call_id": "c"}),
            ),
            line(9000, "event_msg", json!({"type": "token_count"})),
            // Only a tool call: its first token doesn't show.
            line(
                11000,
                "response_item",
                json!({"type": "function_call", "call_id": "d"}),
            ),
            line(11000, "token_usage_record", call_used.clone()),
            line(
                12000,
                "event_msg",
                json!({"type": "task_complete", "turn_id": id}),
            ),
        ]
        .concat()
    };
    std::fs::write(&path, turn("elsewhere") + &turn("t")).unwrap();
    let pace = chat.pace();
    assert_eq!((pace.turns, pace.calls), (1, 2));
    // 1500 to 3500 and 9000 to 11000.
    assert_eq!(pace.model_ms, 4000);
    // 3500 to 9000 less 5000 to 8000, and 11000 to 12000.
    assert_eq!(pace.tool_ms, 3500);
    assert_eq!(pace.first_token_ms, Some(1000));
    assert_eq!(pace.tokens_per_s, Some(50.));
    assert!(!pace.partial);
    assert_eq!(chat.pace(), pace, "it is read once");
}

#[test]
fn opencode_s_times_are_its_database_s() {
    let home = tempfile::tempdir().unwrap();
    let path = home.path().join("opencode.db");
    let db = Connection::open(&path).unwrap();
    db.execute_batch(
        "CREATE TABLE session_message (id TEXT, session_id TEXT, type TEXT, time_created INTEGER, \
         data TEXT); \
         CREATE TABLE session_part (session_id TEXT, message_id TEXT, ordinal INTEGER, data TEXT);",
    )
    .unwrap();
    let message = |id: &str, at: i64| {
        let data = json!({"time": {"created": at, "firstToken": at + 500, "streamed": at + 1500,
            "completed": at + 3000}, "content": [], "tokens": {"output": 30, "reasoning": 10}});
        db.execute(
            "INSERT INTO session_message VALUES (?1, 'ses', 'assistant', ?2, ?3)",
            params![id, at, data.to_string()],
        )
        .unwrap();
    };
    // One that a fork copied, and the turn's own.
    message("copied", 10);
    message("own", 1100);
    let thought = json!({"type": "reasoning"});
    let part = json!({"type": "tool", "time": {"created": 2500, "ran": 2600, "completed": 4000}});
    for (ordinal, part) in [thought, part].iter().enumerate() {
        db.execute(
            "INSERT INTO session_part VALUES ('ses', 'own', ?1, ?2)",
            params![ordinal as i64, part.to_string()],
        )
        .unwrap();
    }
    let mut state = State::new();
    let prompt = evidence::write(
        Harness::OpenCode,
        br#"{"id":1,"method":"session/prompt","params":{"sessionId":"ses"}}"#,
    );
    state.wrote(Harness::OpenCode, prompt.unwrap(), 1000);
    let line = |line: Value| line.to_string().into_bytes();
    let said = json!({"method": "session/update", "params": {"sessionId": "ses",
        "update": {"sessionUpdate": "agent_message_chunk"}}});
    state.line(Harness::OpenCode, &line(said), 1600);
    let done = json!({"id": 1, "result": {"stopReason": "end_turn"}});
    state.line(Harness::OpenCode, &line(done), 4100);
    own::messages(&mut state, &path).unwrap();
    state.settle();
    assert_eq!(
        state.pace(),
        Some(ChatPace {
            turns: 1,
            calls: 1,
            model_ms: 1500,
            tool_ms: 1400,
            partial: false,
            first_token_ms: Some(500),
            tokens_per_s: Some(40.),
        })
    );
}

#[test]
fn an_answer_that_hides_when_it_began_has_no_first_token() {
    let chat = Chat::new(Harness::Pi);
    let mut evidence = vec![Out(0, json!({"type": "agent_start"}))];
    // Each is asked at its time, begins a second later and writes for one.
    let answers = [
        ("thinking_start", 10, 100, 1000),
        ("text_start", 0, 100, 1000),
        ("text_start", 10, 9000, 1000),
        ("toolcall_start", 0, 9000, 1000),
        ("text_start", 0, 9000, 1),
    ];
    for (n, (began, reasoning, output, writing)) in answers.into_iter().enumerate() {
        let at = 10_000 * (n as u64 + 1);
        let message = |usage: Value| json!({"role": "assistant", "usage": usage});
        evidence.extend([
            Out(at, json!({"type": "turn_start"})),
            Out(
                at + 900,
                json!({"type": "message_start", "message": message(json!({}))}),
            ),
            Out(
                at + 1000,
                json!({"type": "message_update",
                "assistantMessageEvent": {"type": began}}),
            ),
            Out(
                at + 1000 + writing,
                json!({"type": "message_end",
                "message": message(json!({"output": output, "reasoning": reasoning}))}),
            ),
        ]);
    }
    chat.run(1, &evidence);
    let pace = chat.pace();
    assert_eq!((pace.calls, pace.model_ms), (5, 9001));
    assert_eq!(
        (pace.first_token_ms, pace.tokens_per_s),
        (Some(1000), Some(100.))
    );
}
