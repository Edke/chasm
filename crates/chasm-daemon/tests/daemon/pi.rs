//! Pi sessions end to end: a real chasmd whose Pi runs are fake-pi playing
//! `chasm_pi`'s scenarios and recordings, driven as the app drives them.

use crate::support;

use std::fs;
use std::path::PathBuf;

use chasm_client::ctl::{self, Request as Ctl, Response};
use chasm_fake::pi as scenario;
use chasm_model::{
    ActionId, Handshake, Harness, Item, ItemBody, Request, RunSeq, RunState, SessionId,
    TurnOutcome, TurnState,
};
use chasm_protocol::{
    ActResult, Action, Created, FetchBody, FetchReq, QuestionAnswer, Rejection, SendMode, Topic,
};
use chasm_run::session_dir::{self, IN_LOG, InRecord};
use serde_json::Value;
use support::app::App;
use support::live::{HISTORY_TICK, Live, now_ns};
use support::wait_until;

/// The Pi session the scenarios' handshakes name.
const PI_SESSION: &str = "01a24d60-0000-7000-8000-000000000001";

fn scripts(name: &str) -> Vec<String> {
    scenario::scripts(name).unwrap()
}

fn project(live: &Live) -> PathBuf {
    let cwd = live.env.home.path().join(format!("proj-{}", now_ns()));
    fs::create_dir(&cwd).unwrap();
    cwd
}

fn new_session(live: &Live, app: &mut App) -> SessionId {
    let cwd = project(live);
    match app.act(Action::NewSession {
        parent: None,
        harness: Harness::Pi,
        cwd: cwd.to_str().unwrap().to_owned(),
        resume: None,
        fork: false,
        ask_approvals: false,
        model: None,
        effort: None,
        mode: None,
        last_picked: false,
    }) {
        ActResult::Done {
            created: Some(Created::Session { session }),
            ..
        } => session,
        other => panic!("{other:?}\n{}", live.log()),
    }
}

fn send(app: &mut App, session: SessionId, text: &str) -> ActionId {
    send_as(app, session, text, SendMode::Queue)
}

fn send_as(app: &mut App, session: SessionId, text: &str, mode: SendMode) -> ActionId {
    let id = chasm_client::new_action_id();
    let action = Action::Send {
        attachments: Vec::new(),
        session,
        text: text.into(),
        mode,
        consumes_draft_rev: None,
        from: None,
        no_report: false,
    };
    assert!(
        matches!(app.act_as(id, action), ActResult::Done { .. }),
        "the send is taken"
    );
    id
}

fn done(result: ActResult) {
    assert!(matches!(result, ActResult::Done { .. }), "{result:?}");
}

fn wait_turn(live: &Live, session: &str, run: RunSeq, n: u32) {
    wait_until(&format!("turn {n} of run {run} to end"), || {
        let state = live.live_state(session);
        state.turn == TurnState::Idle {}
            && state.last_turn.is_some_and(|t| t.run == run && t.n >= n)
    });
}

fn wait_request(live: &Live, session: &str) -> chasm_model::OpenRequest {
    wait_until("a request", || {
        !live.live_state(session).open_requests.is_empty()
    });
    live.live_state(session).open_requests[0].clone()
}

/// The JSON chasm wrote to the run, in order.
fn written(live: &Live, session: &str, run: &str) -> Vec<Value> {
    accepted(live, session, run)
        .into_iter()
        .map(|(_, w)| w)
        .collect()
}

/// The JSON chasm wrote to the run, in order, each with how much of Pi's
/// output there was as it was written.
fn accepted(live: &Live, session: &str, run: &str) -> Vec<(u64, Value)> {
    let log = live.dir(session, run).join(IN_LOG);
    session_dir::scan_log::<InRecord>(&log)
        .unwrap()
        .records
        .into_iter()
        .filter_map(|r| match r {
            InRecord::Accepted {
                payload,
                out_offset,
                ..
            } => Some((out_offset, payload)),
            _ => None,
        })
        // A write may hold more than one command.
        .flat_map(|(at, payload)| {
            payload
                .split(|b| *b == b'\n')
                .filter(|l| !l.is_empty())
                .map(|l| (at, serde_json::from_slice::<Value>(l).unwrap()))
                .collect::<Vec<_>>()
        })
        .collect()
}

/// Where Pi's answer to command `id` ends in the run's output.
fn answered_at(live: &Live, session: &str, run: &str, id: &str) -> u64 {
    let out = fs::read(live.dir(session, run).join(session_dir::OUT)).unwrap();
    let mut end = 0;
    for line in out.split_inclusive(|b| *b == b'\n') {
        end += line.len() as u64;
        if let Ok(msg) = serde_json::from_slice::<Value>(line)
            && msg["type"] == "response"
            && msg["id"] == id
        {
            return end;
        }
    }
    panic!("Pi never answered {id}")
}

fn types(writes: &[Value]) -> Vec<String> {
    writes
        .iter()
        .map(|w| w["type"].as_str().unwrap().to_owned())
        .collect()
}

fn texts(items: &[(u64, Item)]) -> Vec<(String, String)> {
    items
        .iter()
        .filter_map(|(_, item)| match &item.body {
            ItemBody::UserMessage { text, .. } => Some(("user".into(), text.clone())),
            ItemBody::AssistantText { text, .. } => Some(("agent".into(), text.clone())),
            _ => None,
        })
        .collect()
}

fn args(live: &Live, n: usize) -> Vec<String> {
    live.pi_record(n)["args"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a.as_str().unwrap().to_owned())
        .collect()
}

/// A send runs a turn in the Pi session chasm opened, with chasm's skill
/// and the user's own Pi settings; the models the user scoped Pi to are
/// the session's choices, and a cache rebuilt from the run shows the same
/// timeline.
#[test]
fn a_send_runs_a_turn_with_chasms_skill() {
    let mut live = Live::pi(&scripts("simple-turn"));
    fs::create_dir_all(live.pi_agent_dir()).unwrap();
    fs::write(
        live.pi_agent_dir().join("settings.json"),
        r#"{"enabledModels": ["openai-codex/*"]}"#,
    )
    .unwrap();
    let mut app = App::new(&live);
    let session = new_session(&live, &mut app);
    let session_id = session.to_string();
    let sent = send(&mut app, session, "Say hello.");
    wait_turn(&live, &session_id, RunSeq(1), 1);

    let writes = written(&live, &session_id, "1");
    assert_eq!(
        types(&writes),
        [
            "get_available_models",
            "get_commands",
            "get_state",
            "prompt"
        ]
    );
    assert_eq!(writes[3]["chasm"]["action"], sent.to_string());
    let state = live.live_state(&session_id);
    assert_eq!(
        state.handshake.map(|h| h.stage),
        Some(Handshake::Ready {
            session: PI_SESSION.into()
        })
    );
    assert_eq!(state.provider_session.as_deref(), Some(PI_SESSION));
    let models: Vec<_> = state.models.iter().map(|m| m.id.as_str()).collect();
    assert_eq!(models, ["openai-codex/gpt-6.2-astra"], "scoped");
    assert_eq!(state.model.as_deref(), Some("openai-codex/gpt-6.2-astra"));
    let timeline = live.timeline(&session_id);
    assert_eq!(
        texts(&timeline),
        [
            ("user".into(), "Say hello.".into()),
            ("agent".into(), "Hello!".into())
        ]
    );

    // A new session is Pi's to name; chasm's skill comes along, and Pi
    // doesn't update itself mid-session.
    let guide = live.env.paths.data_dir.join(chasm_daemon::plugin::PI.dir);
    let extension = guide.join(chasm_daemon::plugin::PI_SUBAGENT_EXTENSION);
    let hint = live
        .env
        .paths
        .data_dir
        .join(chasm_daemon::plugin::HINT_FILE);
    assert_eq!(
        args(&live, 0),
        [
            "--mode",
            "rpc",
            "--skill",
            guide.to_str().unwrap(),
            "--extension",
            extension.to_str().unwrap(),
            "--append-system-prompt",
            hint.to_str().unwrap()
        ]
    );
    assert_eq!(
        fs::read_to_string(&hint).unwrap(),
        chasm_daemon::skill::HINT
    );
    support::live::assert_no_hint(&args(&live, 0));
    let skill = fs::read_to_string(guide.join("skills/chasm/SKILL.md")).unwrap();
    assert_eq!(skill, chasm_daemon::skill::SKILL_MD);
    let env = &live.pi_record(0)["env"];
    assert_eq!(env["PI_SKIP_VERSION_CHECK"], "1");
    assert!(env.get(support::live::SENTINEL).is_none());

    drop(app);
    live.kill9();
    let dir = &live.env.paths.data_dir;
    fs::remove_file(dir.join(chasm_daemon::cache::CACHE_FILE)).unwrap();
    for suffix in ["-wal", "-shm"] {
        let _ = fs::remove_file(dir.join(format!("{}{suffix}", chasm_daemon::cache::CACHE_FILE)));
    }
    live.start();
    wait_turn(&live, &session_id, RunSeq(1), 1);
    assert_eq!(live.timeline(&session_id), timeline, "the rebuilt timeline");
}

/// A model and a thinking level chosen between turns are written before
/// the next prompt, once Pi has listed its models, each once Pi answered
/// the one before; a model it doesn't list, or a level the chosen model
/// doesn't take, is refused.
#[test]
fn a_model_and_thinking_level_are_chosen_between_turns() {
    let mut runs = scripts("choose");
    // The first turn stays open until what waits for its end is chosen.
    let held = r#"{"do": "wait", "file": "go"}"#;
    runs[0] = runs[0].replace(r#"{"do": "sleep", "ms": 2000}"#, held);
    let live = Live::pi(&runs);
    let mut app = App::new(&live);
    let session = new_session(&live, &mut app);
    let session_id = session.to_string();
    let set_model = |model: &str| Action::SetModel {
        session,
        model: model.into(),
        picked: false,
    };
    let set_effort = |effort: &str| Action::SetEffort {
        session,
        effort: effort.into(),
        picked: false,
    };
    let unsupported = ActResult::Rejected {
        reason: Rejection::Unsupported {},
    };
    // Before Pi runs, a model is taken as Pi names it, and an effort as
    // any of its levels; its list decides once it has one (below).
    assert_eq!(app.act(set_model("flash")), unsupported);
    assert_eq!(app.act(set_effort("extreme")), unsupported);
    send(&mut app, session, "Say hello.");
    // Chosen while a turn runs, with a prompt waiting behind it, all go
    // once it ends.
    wait_until("the first turn", || {
        let state = live.live_state(&session_id);
        matches!(state.turn, TurnState::Running { .. }) && !state.models.is_empty()
    });
    assert_eq!(app.act(set_model("nope/none")), unsupported);
    assert_eq!(app.act(set_effort("extreme")), unsupported);
    done(app.act(set_model("deepseek/deepseek-flash")));
    // The chosen model doesn't think at medium, though Pi's own does.
    assert_eq!(app.act(set_effort("medium")), unsupported);
    done(app.act(set_effort("low")));
    send(&mut app, session, "Say it again.");
    assert!(matches!(
        live.live_state(&session_id).turn,
        TurnState::Running { .. }
    ));
    fs::write(live.pi_dir().join("go"), "").unwrap();
    wait_turn(&live, &session_id, RunSeq(1), 2);
    let writes = accepted(&live, &session_id, "1");
    let (at, writes): (Vec<u64>, Vec<Value>) = writes.into_iter().unzip();
    assert_eq!(
        types(&writes)[3..],
        ["prompt", "set_model", "set_thinking_level", "prompt"]
    );
    assert_eq!(writes[4]["provider"], "deepseek");
    assert_eq!(writes[4]["modelId"], "deepseek-flash");
    // Pi applies a model as it can; what follows waits for its answer.
    for ix in [4, 5] {
        let id = writes[ix]["id"].as_str().unwrap();
        assert!(
            at[ix + 1] >= answered_at(&live, &session_id, "1", id),
            "{id}"
        );
    }
    let state = live.live_state(&session_id);
    assert_eq!(state.model.as_deref(), Some("deepseek/deepseek-flash"));
    assert_eq!(state.effort.as_deref(), Some("low"));
}

/// An interrupt refuses an extension's open dialog first: the tool
/// awaiting it would keep the run from stopping.
#[test]
fn an_interrupt_refuses_an_open_dialog() {
    let live = Live::pi(&scripts("interrupt-dialog"));
    let mut app = App::new(&live);
    let session = new_session(&live, &mut app);
    let session_id = session.to_string();
    send(&mut app, session, "Say hello.");
    wait_request(&live, &session_id);
    let TurnState::Running { turn, .. } = live.live_state(&session_id).turn else {
        panic!("the turn runs");
    };
    done(app.act(Action::Interrupt { session, turn }));
    wait_turn(&live, &session_id, RunSeq(1), 1);
    let writes = written(&live, &session_id, "1");
    assert_eq!(
        types(&writes)[3..],
        ["prompt", "extension_ui_response", "clear_queue", "abort"]
    );
    assert_eq!(writes[4]["cancelled"], true);
    let state = live.live_state(&session_id);
    assert!(state.open_requests.is_empty());
    assert_eq!(
        state.last_turn_end.unwrap().outcome,
        TurnOutcome::Interrupted {}
    );
}

/// A send to a session whose Pi died mid-turn continues its Pi session in
/// a new run, named on Pi's command line.
#[test]
fn a_send_after_pi_exits_resumes_its_session() {
    let live = Live::pi(&scripts("crash-mid-turn"));
    let mut app = App::new(&live);
    let session = new_session(&live, &mut app);
    let session_id = session.to_string();
    send(&mut app, session, "Count slowly.");
    wait_until("the run to end", || {
        matches!(live.live_state(&session_id).run, RunState::Ended { .. })
    });
    send(&mut app, session, "What was the word?");
    wait_turn(&live, &session_id, RunSeq(2), 1);
    let guide = live.env.paths.data_dir.join(chasm_daemon::plugin::PI.dir);
    let extension = guide.join(chasm_daemon::plugin::PI_SUBAGENT_EXTENSION);
    let hint = live
        .env
        .paths
        .data_dir
        .join(chasm_daemon::plugin::HINT_FILE);
    assert_eq!(
        args(&live, 1),
        [
            "--mode",
            "rpc",
            "--session-id",
            PI_SESSION,
            "--skill",
            guide.to_str().unwrap(),
            "--extension",
            extension.to_str().unwrap(),
            "--append-system-prompt",
            hint.to_str().unwrap()
        ]
    );
    assert_eq!(
        types(&written(&live, &session_id, "2")),
        [
            "get_available_models",
            "get_commands",
            "get_state",
            "prompt"
        ]
    );
}

/// A session Pi kept a file of continues from that file; once the file
/// is gone, resuming would start Pi's session afresh, so it is refused.
#[test]
fn a_session_continues_from_pi_s_file_and_not_without_it() {
    let mut runs = scripts("resume");
    runs[0].push_str("{\"do\": \"exit\", \"code\": 0}\n");
    let live = Live::pi(&runs);
    let file = live
        .pi_agent_dir()
        .join("sessions/--w--")
        .join(format!("2026-12-07T00-00-00-000Z_{PI_SESSION}.jsonl"));
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    fs::write(
        &file,
        format!("{{\"type\":\"session\",\"id\":\"{PI_SESSION}\"}}\n"),
    )
    .unwrap();
    let mut app = App::new(&live);
    let session = new_session(&live, &mut app);
    let session_id = session.to_string();
    send(&mut app, session, "Remember the word teal.");
    wait_until("the run to end", || {
        matches!(live.live_state(&session_id).run, RunState::Ended { .. })
    });
    let resume = || {
        live.ctl(Ctl::Resume {
            session_id: session_id.clone(),
        })
    };
    let kept = fs::read(&file).unwrap();
    fs::remove_file(&file).unwrap();
    match resume() {
        Response::ResumeBlocked {
            check: ctl::Check::Unavailable,
            ..
        } => {}
        other => panic!("{other:?}"),
    }
    fs::write(&file, kept).unwrap();
    match resume() {
        Response::Resumed {
            check: ctl::Check::Match,
            ..
        } => {}
        other => panic!("{other:?}"),
    }
    wait_until("the second pi", || live.pi_dir().join("record-1").exists());
    assert_eq!(args(&live, 1)[2..4], ["--session", file.to_str().unwrap()]);
}

#[test]
fn rewind_removes_a_steer_cleared_by_interrupt_and_undo_restores_it() {
    let turn = scripts("simple-turn").remove(0);
    // Pi has finished writing the reply but hasn't settled when the steer arrives.
    let (reply, _) = turn
        .split_once(r#"{"dir": "out", "msg": {"type": "turn_end"#)
        .unwrap();
    let mut script = reply.to_owned();
    script.push_str(
        r#"{"dir":"in","msg":{"id":"s","type":"prompt"}}
{"dir":"out","msg":{"id":"s","type":"response","command":"prompt","success":true,"data":{"disposition":"queued"}}}
{"dir":"in","msg":{"id":"c","type":"clear_queue"}}
{"dir":"out","msg":{"id":"c","type":"response","command":"clear_queue","success":true,"data":{"steering":["discard me"],"followUp":[]}}}
{"dir":"in","msg":{"id":"a","type":"abort"}}
{"dir":"out","msg":{"type":"turn_end"}}
{"dir":"out","msg":{"type":"agent_end","messages":[]}}
{"dir":"out","msg":{"type":"agent_settled","aborted":true}}
{"dir":"out","msg":{"id":"a","type":"response","command":"abort","success":true}}
"#
    );
    let live = Live::pi(&[script, turn]);
    let mut app = App::new(&live);
    let session = new_session(&live, &mut app);
    let id = session.to_string();
    send(&mut app, session, "Say hello.");
    wait_until("the reply", || texts(&live.timeline(&id)).len() == 2);
    let kept = texts(&live.timeline(&id));
    let steer = send_as(&mut app, session, "discard me", SendMode::Steer);
    wait_until("the steer", || texts(&live.timeline(&id)).len() == 3);
    let TurnState::Running { turn, .. } = live.live_state(&id).turn else {
        panic!("the steer is pending");
    };
    done(app.act(Action::Interrupt { session, turn }));
    wait_turn(&live, &id, RunSeq(1), 2);
    let original = texts(&live.timeline(&id));
    let to = chasm_model::ItemId::for_action(steer);
    let Ok(FetchBody::RewindPreview { preview }) = app.fetch(FetchReq::RewindPreview {
        session,
        to: to.clone(),
    }) else {
        panic!("no preview");
    };
    assert_eq!(preview.refused, None);
    let action = || Action::Rewind {
        session,
        to: to.clone(),
        files: false,
    };
    let rewind = chasm_client::new_action_id();
    done(app.act_as(rewind, action()));
    wait_until("the steer to disappear", || {
        texts(&live.timeline(&id)) == kept
    });
    after_stop(&mut app, || Action::UndoRewind { session, rewind });
    wait_until("the steer to return", || {
        texts(&live.timeline(&id)) == original
    });
    after_stop(&mut app, action);
    continue_after_rewind(&live, &mut app, session);
}

fn continue_after_rewind(live: &Live, app: &mut App, session: SessionId) {
    let id = session.to_string();
    wait_until("the rewound run to end", || {
        matches!(live.live_state(&id).run, RunState::Ended { .. })
    });
    let typed = "Carry on.";
    let action = || Action::Send {
        attachments: Vec::new(),
        session,
        text: typed.into(),
        mode: SendMode::Queue,
        consumes_draft_rev: None,
        from: None,
        no_report: false,
    };
    after_stop(app, action);
    wait_turn(live, &id, RunSeq(2), 1);

    // A new Pi session, whose first prompt opens with the conversation
    // kept.
    assert!(
        !args(live, 1)
            .iter()
            .any(|a| a.starts_with("--session") || a == "--fork"),
        "{:?}",
        args(live, 1)
    );
    let writes = written(live, &id, "2");
    let prompt = writes.iter().find(|w| w["type"] == "prompt").unwrap();
    let message = prompt["message"].as_str().unwrap();
    assert!(message.starts_with("<earlier-conversation>"), "{message}");
    assert_eq!(message.matches("User: Say hello.").count(), 1, "{message}");
    assert!(message.contains("Hello!"), "{message}");
    assert!(!message.contains("discard me"), "{message}");
    assert!(message.ends_with(typed), "{message}");
    let users: Vec<String> = texts(&live.timeline(&id))
        .into_iter()
        .filter(|(who, _)| who == "user")
        .map(|(_, text)| text)
        .collect();
    assert_eq!(users, ["Say hello.", typed]);
}

fn after_stop(app: &mut App, action: impl Fn() -> Action) {
    wait_until("the rewind's stop to land", || match app.act(action()) {
        ActResult::Rejected {
            reason: Rejection::StopPending {},
        } => false,
        result => {
            done(result);
            true
        }
    });
}

/// Without Pi installed a new Pi session is refused before anything is
/// made for it.
#[test]
fn pi_not_installed_gets_no_session() {
    let live = Live::with_vars(&[], &[(chasm_pi::launch::BIN_ENV, "/nonexistent/pi")]);
    let mut app = App::new(&live);
    let cwd = project(&live);
    let refused = app.act(Action::NewSession {
        parent: None,
        harness: Harness::Pi,
        cwd: cwd.to_str().unwrap().to_owned(),
        resume: None,
        fork: false,
        ask_approvals: false,
        model: None,
        effort: None,
        mode: None,
        last_picked: false,
    });
    let ActResult::Rejected {
        reason: Rejection::HarnessUnavailable { harness, reason },
    } = refused
    else {
        panic!("{refused:?}");
    };
    assert_eq!(harness, Harness::Pi);
    assert!(reason.starts_with("pi is not installed"), "{reason}");
}

/// A Claude session handed over to Pi: a new session in the same
/// directory shows the conversation under a note naming the source, and
/// its first prompt gives Pi a transcript of it, tool output summarised,
/// ahead of the text typed, which is what its timeline shows. The source
/// is left as it was.
#[test]
fn a_claude_session_handed_over_to_pi_carries_its_conversation() {
    const SID: &str = "3f6c2a8e-5b1d-4e7a-9c30-8d2f61b4a915";
    let line = |s: String| s + "\n";
    let long = "y".repeat(5_000);
    let claude = [
        format!(
            ">>> {}",
            support::user_line("The secret word is heron. Run the tests.")
        ),
        line(format!(
            r#"{{"type":"system","subtype":"init","cwd":"/tmp","session_id":"{SID}","tools":[],"model":"m","permissionMode":"default","uuid":"init-u"}}"#
        )),
        line(format!(
            r#"{{"type":"user","message":{{"role":"user","content":"The secret word is heron. Run the tests."}},"session_id":"{SID}","parent_tool_use_id":null,"uuid":"00000000-0000-4000-8000-000000000001","isReplay":true}}"#
        )),
        line(format!(
            r#"{{"type":"assistant","message":{{"model":"m","id":"msg_1","type":"message","role":"assistant","content":[{{"type":"tool_use","id":"tu_1","name":"Bash","input":{{"command":"cargo test"}}}}]}},"parent_tool_use_id":null,"session_id":"{SID}","uuid":"msg_1-u"}}"#
        )),
        line(format!(
            r#"{{"type":"user","message":{{"role":"user","content":[{{"type":"tool_result","tool_use_id":"tu_1","content":"test result: FAILED {long}","is_error":true}}]}},"parent_tool_use_id":null,"session_id":"{SID}","uuid":"tr-u"}}"#
        )),
        line(format!(
            r#"{{"type":"assistant","message":{{"model":"m","id":"msg_2","type":"message","role":"assistant","content":[{{"type":"text","text":"Noted the word; one test fails."}}]}},"parent_tool_use_id":null,"session_id":"{SID}","uuid":"msg_2-u"}}"#
        )),
        line(format!(
            r#"{{"type":"result","subtype":"success","is_error":false,"result":"ok","stop_reason":"end_turn","num_turns":1,"session_id":"{SID}"}}"#
        )),
        "### eof\n".to_owned(),
    ]
    .concat();
    let live = Live::claude_and_pi(&[&claude], &scripts("simple-turn"));
    let mut app = App::new(&live);
    let cwd = project(&live);
    let ActResult::Done {
        created: Some(Created::Session { session: source }),
        ..
    } = app.act(Action::NewSession {
        parent: None,
        harness: Harness::Claude,
        cwd: cwd.to_str().unwrap().to_owned(),
        resume: None,
        fork: false,
        ask_approvals: false,
        model: None,
        effort: None,
        mode: None,
        last_picked: false,
    })
    else {
        panic!("no session\n{}", live.log());
    };
    let source_id = source.to_string();
    send(&mut app, source, "The secret word is heron. Run the tests.");
    wait_turn(&live, &source_id, RunSeq(1), 1);
    let before = live.timeline(&source_id);

    // Not to its own harness.
    let same = app.act(Action::HandOver {
        session: source,
        to: Harness::Claude,
    });
    assert!(
        matches!(
            same,
            ActResult::Rejected {
                reason: Rejection::CannotHandOver { .. }
            }
        ),
        "{same:?}"
    );
    let ActResult::Done {
        created: Some(Created::Session { session }),
        ..
    } = app.act(Action::HandOver {
        session: source,
        to: Harness::Pi,
    })
    else {
        panic!("no handover\n{}", live.log());
    };
    let id = session.to_string();
    let cwd_of = |s: &str| -> String {
        live.env
            .db()
            .query_row("SELECT cwd FROM sessions WHERE session_id = ?1", [s], |r| {
                r.get(0)
            })
            .unwrap()
    };
    assert_eq!(cwd_of(&id), cwd_of(&source_id), "the same directory");
    let shown = live.timeline(&id);
    assert_eq!(
        texts(&shown),
        [
            (
                "user".into(),
                "The secret word is heron. Run the tests.".into()
            ),
            ("agent".into(), "Noted the word; one test fails.".into()),
        ]
    );
    assert!(
        matches!(
            shown.last().map(|(_, i)| &i.body),
            Some(ItemBody::Notice {
                notice: chasm_model::Notice::HandedOver { from, harness: Harness::Claude, .. }
            }) if *from == source
        ),
        "{shown:?}"
    );
    // Its harness can change before it runs, but not back to the source's.
    let switch = app.act(Action::SetHarness {
        session,
        harness: Harness::Claude,
    });
    assert_eq!(
        switch,
        ActResult::Rejected {
            reason: Rejection::Unsupported {}
        }
    );

    let typed = "What is the secret word?";
    send(&mut app, session, typed);
    wait_turn(&live, &id, RunSeq(1), 1);
    let writes = written(&live, &id, "1");
    let prompt = writes.iter().find(|w| w["type"] == "prompt").unwrap();
    let message = prompt["message"].as_str().unwrap();
    assert!(message.starts_with("<earlier-conversation>"), "{message}");
    assert!(
        message.contains("handed over to you from Claude Code"),
        "{message}"
    );
    assert!(
        message.contains("User: The secret word is heron. Run the tests."),
        "{message}"
    );
    assert!(
        message.contains("Tool Bash: cargo test (failed)\n  test result: FAILED"),
        "{message}"
    );
    assert!(message.len() < 3_000, "tool output is cut short: {message}");
    assert!(
        message.ends_with(&format!("</earlier-conversation>\n\n{typed}")),
        "{message}"
    );
    // The timeline shows what was typed.
    let users: Vec<String> = texts(&live.timeline(&id))
        .into_iter()
        .filter(|(who, _)| who == "user")
        .map(|(_, text)| text)
        .collect();
    assert_eq!(users, ["The secret word is heron. Run the tests.", typed]);
    // So a mention's turn counts the prompts it shows, as the chat and
    // `chasm agent read <id>#<n>` do: the typed prompt is turn 2, though
    // the agent's own transcript opens with it.
    let Ok(FetchBody::SessionPrompts { prompts }) = app.fetch(FetchReq::SessionPrompts {
        session,
        before: chasm_protocol::TimelinePos(i64::MAX as u64),
    }) else {
        panic!("no prompts");
    };
    assert_eq!(prompts.len(), 2);
    assert_eq!(prompts[1].text, typed);
    // The rows before a position are those of the turns before it.
    let Ok(FetchBody::Peek { rows, .. }) = app.fetch(FetchReq::Peek {
        session,
        tail: 100,
        preview: false,
        before: Some(prompts[1].pos),
    }) else {
        panic!("no rows");
    };
    assert!(!rows.is_empty());
    assert!(rows.iter().all(|r| r.pos < prompts[1].pos), "{rows:?}");
    assert_eq!(rows[0].pos, prompts[0].pos);
    // Carried once: the next prompt goes without it.
    let carried: i64 = live
        .env
        .db()
        .query_row(
            "SELECT count(*) FROM prompts WHERE session_id = ?1 AND catch_up IS NOT NULL",
            [&id],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(carried, 1);
    // The source is as it was.
    assert_eq!(live.timeline(&source_id), before);
}

/// A session chasmd hasn't loaded since it started is listed with the
/// name Pi gave it, as it is once opened, not with its first prompt. An
/// action loading it keeps that name and asks no model for another.
#[test]
fn an_unloaded_session_is_listed_with_the_name_pi_gave_it() {
    let mut runs = scripts("simple-turn");
    runs[0].push_str("{\"do\": \"exit\", \"code\": 0}\n");
    let mut live = Live::pi_with_vars(&runs, &[HISTORY_TICK]);
    let mut app = App::new(&live);
    let session = new_session(&live, &mut app);
    let session_id = session.to_string();
    send(&mut app, session, "Say hello.");
    wait_until("the run to end", || {
        matches!(live.live_state(&session_id).run, RunState::Ended { .. })
    });
    let file = live
        .pi_agent_dir()
        .join("sessions/--w--")
        .join(format!("2026-12-07T00-00-00-000Z_{PI_SESSION}.jsonl"));
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    let lines = [
        serde_json::json!({"type": "session", "id": PI_SESSION, "cwd": "/w"}),
        serde_json::json!({"type": "message", "id": "u1", "parentId": null,
            "timestamp": "2026-12-07T00:00:00.000Z",
            "message": {"role": "user", "content": [{"type": "text", "text": "Say hello."}]}}),
        serde_json::json!({"type": "session_info", "name": "Greeting the user"}),
    ];
    let text: String = lines.iter().map(|l| format!("{l}\n")).collect();
    fs::write(&file, text).unwrap();
    wait_until("the name in the history index", || {
        live.indexed_title("pi", PI_SESSION).as_deref() == Some("Greeting the user")
    });

    drop(app);
    live.kill9();
    let bin = live.fake.path().join("title");
    support::live::link_script(
        &bin,
        "#!/bin/sh\nprintf '%s\\n' \"$@\" >> \"$0.calls\"\necho 'Generated'\n",
    );
    live.os_vars
        .push((chasm_daemon::titles::TITLE_BIN_ENV, bin.into_os_string()));
    live.start();
    let mut app = App::new(&live);
    let index = app.subscribe(Topic::Index {});
    app.wait("the session listed", |app| {
        app.summary(index, session).is_some()
    });
    let summary = app.summary(index, session).unwrap();
    assert_eq!(summary.title.as_deref(), Some("Greeting the user"));

    // Loaded for the action, it reads Pi's name before it publishes.
    done(app.act(Action::SetDraft {
        attachments: Vec::new(),
        session,
        text: "next".into(),
        base_rev: chasm_protocol::DraftRev(0),
    }));
    let summary = app.summary(index, session).unwrap();
    assert_eq!(summary.title.as_deref(), Some("Greeting the user"));
    std::thread::sleep(std::time::Duration::from_millis(500));
    let claimed: bool = live
        .env
        .db()
        .query_row(
            "SELECT title_claimed FROM sessions WHERE session_id = ?1",
            [&session_id],
            |r| r.get(0),
        )
        .unwrap();
    assert!(!claimed, "a title was generated");
    assert!(!live.fake.path().join("title.calls").exists());
}

/// What chasmd reported of `session`'s turns to the agent that prompted
/// it: the `reports` keys, `request:…` for a request, `end:…` for the
/// turn's end.
fn reports(live: &Live, session: SessionId) -> Vec<String> {
    let db = live.env.db();
    let mut stmt = db
        .prepare("SELECT key FROM reports WHERE session_id = ?1 ORDER BY at_ms, key")
        .unwrap();
    stmt.query_map([session.to_string()], |r| r.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

/// Has a worker, prompted by another agent, run `/chasm-ask`, whose two
/// dialogs come in one turn; the first is answered `from` the agent named,
/// or by the user. Returns the reports made of its turn once its end was
/// reported.
fn ask_for_an_agent(first_from: impl FnOnce(SessionId) -> Option<SessionId>) -> Vec<String> {
    let live = Live::pi(&scripts("dialogs"));
    let mut app = App::new(&live);
    // The sender needn't run, but a report is recorded only for a session
    // that exists.
    let boss = new_session(&live, &mut app);
    let worker = new_session(&live, &mut app);
    let id = worker.to_string();
    done(app.act(Action::Send {
        attachments: Vec::new(),
        session: worker,
        text: "/chasm-ask".into(),
        mode: SendMode::Queue,
        consumes_draft_rev: None,
        from: Some(boss),
        no_report: false,
    }));
    let answer = |app: &mut App, open: &chasm_model::OpenRequest, label: &str, text, from| {
        let Request::Question { questions } = &open.req else {
            panic!("{open:?}");
        };
        done(app.act(Action::Answer {
            session: worker,
            request: open.id.clone(),
            answers: vec![QuestionAnswer {
                question: questions[0].question.clone(),
                labels: (!label.is_empty()).then(|| label.to_owned()).into_iter().collect(),
                text,
            }],
            from,
        }));
    };
    let first = wait_request(&live, &id);
    // The first request is reported at once.
    wait_until("the first request reported", || {
        reports(&live, worker)
            .iter()
            .any(|k| k.starts_with("request:"))
    });
    answer(&mut app, &first, "Blue", None, first_from(boss));
    wait_until("the second request", || {
        (live.live_state(&id).open_requests.iter()).any(|r| r.id != first.id)
    });
    let second = live.live_state(&id).open_requests[0].clone();
    answer(&mut app, &second, "", Some("Sky".to_owned()), None);
    wait_turn(&live, &id, RunSeq(1), 1);
    wait_until("the turn's end reported", || {
        reports(&live, worker).iter().any(|k| k.starts_with("end:"))
    });
    reports(&live, worker)
}

/// Once the user answers one of a worker's requests in the worker itself,
/// its later requests in that turn aren't reported to the agent that
/// prompted it; the turn's end still is.
#[test]
fn requests_after_the_users_answer_are_not_reported() {
    let keys = ask_for_an_agent(|_| None);
    let requests = keys.iter().filter(|k| k.starts_with("request:")).count();
    let ends = keys.iter().filter(|k| k.starts_with("end:")).count();
    assert_eq!((requests, ends), (1, 1), "{keys:?}");
}

/// An answer an agent gives doesn't quiet the reports: the user hasn't
/// been at the worker.
#[test]
fn an_agents_answer_leaves_later_requests_reported() {
    let keys = ask_for_an_agent(Some);
    let requests = keys.iter().filter(|k| k.starts_with("request:")).count();
    let ends = keys.iter().filter(|k| k.starts_with("end:")).count();
    assert_eq!((requests, ends), (2, 1), "{keys:?}");
}

/// Pi's MCP status and sign-in use private RPC through its built-in `/mcp`
/// command: the status text and login URL/input dialogs stay out of the
/// transcript, log and spool, and a pasted callback completes the sign-in.
#[test]
fn pi_mcp_status_login_and_callback_are_private() {
    use chasm_protocol::McpStatus;
    let mut script = scripts("simple-turn").remove(0);
    script = script.replace("\"name\": \"review\"", "\"name\": \"mcp\"");
    script.push_str(concat!(
        "\n",
        r#"{"dir":"in","msg":{"id":"s","type":"prompt","match":{"message":"/mcp","chasm":{"mcp":"status"}}}}"#,
        "\n",
        r#"{"dir":"out","msg":{"type":"extension_ui_request","id":"n1","method":"notify","message":"docs: needs sign-in, run /mcp login docs (codemode)\nwiki: connected, 2 tools (direct)\nmail: disabled (hidden)\nbroken: failed (codemode)\n    connection refused\nsleepy: starting (deferred)\nidle: disconnected, reconnects on next call (codemode)","notifyType":"info"}}"#,
        "\n",
        r#"{"dir":"out","msg":{"id":"s","type":"response","command":"prompt","success":true,"data":{"disposition":"handled"}}}"#,
        "\n",
        r#"{"dir":"in","msg":{"id":"l","type":"prompt","match":{"message":"/mcp login docs"}}}"#,
        "\n",
        r#"{"dir":"out","msg":{"type":"extension_ui_request","id":"n2","method":"notify","message":"Sign in to MCP server \"docs\" in your browser:\nhttps://auth.example.invalid/login?state=private-fixture","notifyType":"info"}}"#,
        "\n",
        r#"{"dir":"out","msg":{"type":"extension_ui_request","id":"dlg","method":"input","title":"Waiting for sign-in to \"docs\". If the browser cannot reach this machine, paste the URL it was redirected to.","placeholder":"http://127.0.0.1:.../callback?code=..."}}"#,
        "\n",
        r#"{"dir":"in","msg":{"id":"dlg","type":"extension_ui_response","value":"http://127.0.0.1:7777/callback?code=private-fixture"}}"#,
        "\n",
        r#"{"dir":"out","msg":{"type":"extension_ui_request","id":"n3","method":"notify","message":"Signed in to MCP server \"docs\" (3 tools).","notifyType":"info"}}"#,
        "\n",
        r#"{"dir":"out","msg":{"id":"l","type":"response","command":"prompt","success":true,"data":{"disposition":"handled"}}}"#,
        "\n",
        r#"{"dir":"in","msg":{"id":"s2","type":"prompt","match":{"message":"/mcp"}}}"#,
        "\n",
        r#"{"dir":"out","msg":{"type":"extension_ui_request","id":"n4","method":"notify","message":"docs: connected, 3 tools (codemode)","notifyType":"info"}}"#,
        "\n",
        r#"{"dir":"out","msg":{"id":"s2","type":"response","command":"prompt","success":true,"data":{"disposition":"handled"}}}"#,
        "\n",
    ));
    let live = Live::pi(&[script]);
    let mut app = App::new(&live);
    let session = new_session(&live, &mut app);
    let session_id = session.to_string();
    let handle = app.subscribe(Topic::Live { session });
    send(&mut app, session, "Say hello.");
    wait_turn(&live, &session_id, RunSeq(1), 1);
    let request = |sign_in| FetchReq::Mcp {
        session,
        run: RunSeq(1),
        sign_in,
        callback: None,
    };
    assert_eq!(
        app.fetch(request(None)),
        Ok(FetchBody::Mcp {
            browser: None,
            callback_expected: false,
        })
    );
    app.wait("Pi's MCP list", |a| {
        a.live(handle).is_some_and(|s| s.mcp.len() == 6)
    });
    let rows = app.live(handle).unwrap().mcp;
    let statuses: Vec<_> = rows
        .iter()
        .map(|r| (r.key.name.as_str(), r.status))
        .collect();
    assert_eq!(
        statuses,
        [
            ("broken", McpStatus::Failed),
            ("docs", McpStatus::NeedsSignIn),
            ("idle", McpStatus::Unknown),
            ("mail", McpStatus::Disabled),
            ("sleepy", McpStatus::Connecting),
            ("wiki", McpStatus::Connected),
        ]
    );
    let docs = rows.iter().find(|r| r.key.name == "docs").unwrap();
    let wiki = rows.iter().find(|r| r.key.name == "wiki").unwrap();
    assert!(docs.can_sign_in && !wiki.can_sign_in);
    let Ok(FetchBody::Mcp {
        browser: Some(browser),
        callback_expected: true,
    }) = app.fetch(request(Some(docs.key.clone())))
    else {
        panic!("missing Pi browser handoff");
    };
    assert!(browser.as_str().contains("private-fixture"));
    assert!(!format!("{browser:?}{rows:?}").contains("private-fixture"));
    let callback = FetchReq::Mcp {
        session,
        run: RunSeq(1),
        sign_in: Some(docs.key.clone()),
        callback: Some(
            chasm_protocol::BrowserAuth::try_from(
                "http://127.0.0.1:7777/callback?code=private-fixture".to_owned(),
            )
            .unwrap(),
        ),
    };
    assert!(app.fetch(callback).is_ok());
    app.wait("Pi to mark signing in", |a| {
        a.live(handle).is_some_and(|s| {
            s.mcp
                .iter()
                .any(|r| r.key.name == "docs" && r.status == McpStatus::Connecting)
        })
    });
    assert_eq!(
        app.fetch(request(None)),
        Ok(FetchBody::Mcp {
            browser: None,
            callback_expected: false,
        })
    );
    app.wait("Pi connected", |a| {
        a.live(handle).is_some_and(|s| {
            s.mcp
                .iter()
                .any(|r| r.key.name == "docs" && r.status == McpStatus::Connected)
        })
    });
    let timeline = live.timeline(&session_id);
    assert_eq!(
        texts(&timeline),
        [
            ("user".into(), "Say hello.".into()),
            ("agent".into(), "Hello!".into())
        ]
    );
    for file in [IN_LOG, session_dir::OUT] {
        let data = String::from_utf8_lossy(&fs::read(live.dir(&session_id, "1").join(file)).unwrap())
            .into_owned();
        assert!(
            !data.contains("private-fixture")
                && !data.contains("chasm-private-")
                && !data.contains("/mcp")
                && !data.contains("needs sign-in"),
            "{file}: {data}"
        );
    }
}
