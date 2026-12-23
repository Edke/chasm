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
    assert_eq!(
        args(&live, 0),
        [
            "--mode",
            "rpc",
            "--skill",
            guide.to_str().unwrap(),
            "--append-system-prompt",
            chasm_daemon::skill::HINT
        ]
    );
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
    let live = Live::pi(&scripts("choose"));
    let mut app = App::new(&live);
    let session = new_session(&live, &mut app);
    let session_id = session.to_string();
    let set_model = |model: &str| Action::SetModel {
        session,
        model: model.into(),
    };
    let set_effort = |effort: &str| Action::SetEffort {
        session,
        effort: effort.into(),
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

/// A model and level chosen before Pi runs go to it as it starts, ahead
/// of the first prompt.
#[test]
fn a_choice_made_before_the_run_starts_is_given_to_it() {
    let live = Live::pi(&scripts("choose-first"));
    let mut app = App::new(&live);
    let session = new_session(&live, &mut app);
    let session_id = session.to_string();
    done(app.act(Action::SetModel {
        session,
        model: "deepseek/deepseek-flash".into(),
    }));
    done(app.act(Action::SetEffort {
        session,
        effort: "low".into(),
    }));
    send(&mut app, session, "Say hello.");
    wait_turn(&live, &session_id, RunSeq(1), 1);
    let writes = accepted(&live, &session_id, "1");
    let (_, writes): (Vec<u64>, Vec<Value>) = writes.into_iter().unzip();
    assert_eq!(
        types(&writes)[3..],
        ["set_model", "set_thinking_level", "prompt"]
    );
    let state = live.live_state(&session_id);
    assert_eq!(state.model.as_deref(), Some("deepseek/deepseek-flash"));
    assert_eq!(state.effort.as_deref(), Some("low"));
}

/// An interrupt drops the prompts waiting to steer the run, then aborts
/// it; the turn ends interrupted.
#[test]
fn an_interrupt_aborts_the_run() {
    let live = Live::pi(&scripts("abort"));
    let mut app = App::new(&live);
    let session = new_session(&live, &mut app);
    let session_id = session.to_string();
    send(
        &mut app,
        session,
        "Count from 1 to 300, one number per line, no tools.",
    );
    wait_until("the turn to stream", || {
        matches!(live.live_state(&session_id).turn, TurnState::Running { .. })
            && texts(&live.timeline(&session_id)).len() > 1
    });
    let TurnState::Running { turn, .. } = live.live_state(&session_id).turn else {
        unreachable!();
    };
    done(app.act(Action::Interrupt { session, turn }));
    wait_turn(&live, &session_id, RunSeq(1), 1);
    let writes = written(&live, &session_id, "1");
    assert_eq!(types(&writes)[3..], ["prompt", "clear_queue", "abort"]);
    let ended: Vec<_> = live
        .timeline(&session_id)
        .into_iter()
        .filter_map(|(_, item)| match item.body {
            ItemBody::AssistantText { .. } => Some(item.status),
            _ => None,
        })
        .collect();
    assert_eq!(ended, [chasm_model::ItemStatus::Interrupted]);
    let end = live.live_state(&session_id).last_turn_end.unwrap();
    assert_eq!(end.outcome, TurnOutcome::Interrupted {});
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

/// Extensions' dialogs are questions: a pick is answered by its option,
/// a text field by its text, a confirmation by Yes or No.
#[test]
fn extension_dialogs_are_answered() {
    let live = Live::pi(&scripts("dialogs"));
    let mut app = App::new(&live);
    let session = new_session(&live, &mut app);
    let session_id = session.to_string();
    let answer = |app: &mut App, labels: &[&str], text: Option<&str>| {
        let open = wait_request(&live, &session_id);
        let Request::Question { questions } = &open.req else {
            panic!("{open:?}");
        };
        done(app.act(Action::Answer {
            session,
            request: open.id.clone(),
            answers: vec![QuestionAnswer {
                question: questions[0].question.clone(),
                labels: labels.iter().map(|l| (*l).to_owned()).collect(),
                text: text.map(str::to_owned),
            }],
            from: None,
        }));
        wait_until("the answer to be written", || {
            live.live_state(&session_id)
                .open_requests
                .iter()
                .all(|r| r.id != open.id)
        });
        questions[0].clone()
    };
    send(&mut app, session, "/chasm-ask");
    let pick = answer(&mut app, &["Blue"], None);
    assert!(pick.options.iter().any(|o| o.label == "Blue"), "{pick:?}");
    let field = answer(&mut app, &[], Some("Sky"));
    assert!(field.options.is_empty(), "{field:?}");
    wait_turn(&live, &session_id, RunSeq(1), 1);
    send(&mut app, session, "/chasm-ping");
    wait_turn(&live, &session_id, RunSeq(1), 2);
    send(
        &mut app,
        session,
        "Use the bash tool to run `echo chasm-guarded` once. If it is refused, reply with only the word REFUSED.",
    );
    let confirm = answer(&mut app, &["No"], None);
    let labels: Vec<_> = confirm.options.iter().map(|o| o.label.as_str()).collect();
    assert_eq!(labels, ["Yes", "No"]);
    wait_turn(&live, &session_id, RunSeq(1), 3);
    let replies: Vec<_> = written(&live, &session_id, "1")
        .into_iter()
        .filter(|w| w["type"] == "extension_ui_response")
        .map(|mut w| {
            w.as_object_mut().unwrap().remove("id");
            w
        })
        .collect();
    assert_eq!(
        replies,
        [
            serde_json::json!({"type": "extension_ui_response", "value": "Blue"}),
            serde_json::json!({"type": "extension_ui_response", "value": "Sky"}),
            serde_json::json!({"type": "extension_ui_response", "confirmed": false}),
        ]
    );
    assert_eq!(
        texts(&live.timeline(&session_id)).last().unwrap().1,
        "REFUSED"
    );
}

/// A send to a session whose Pi exited, or died mid-turn, continues its
/// Pi session in a new run, named on Pi's command line.
#[test]
fn a_send_after_pi_exits_resumes_its_session() {
    for (name, first) in [
        ("resume", "Remember the word teal."),
        ("crash-mid-turn", "Count slowly."),
    ] {
        let mut runs = scripts(name);
        if name == "resume" {
            runs[0].push_str("{\"do\": \"exit\", \"code\": 0}\n");
        }
        let live = Live::pi(&runs);
        let mut app = App::new(&live);
        let session = new_session(&live, &mut app);
        let session_id = session.to_string();
        send(&mut app, session, first);
        wait_until("the run to end", || {
            matches!(live.live_state(&session_id).run, RunState::Ended { .. })
        });
        send(&mut app, session, "What was the word?");
        wait_turn(&live, &session_id, RunSeq(2), 1);
        let guide = live.env.paths.data_dir.join(chasm_daemon::plugin::PI.dir);
        assert_eq!(
            args(&live, 1),
            [
                "--mode",
                "rpc",
                "--session-id",
                PI_SESSION,
                "--skill",
                guide.to_str().unwrap(),
                "--append-system-prompt",
                chasm_daemon::skill::HINT
            ],
            "{name}"
        );
        assert_eq!(
            types(&written(&live, &session_id, "2")),
            [
                "get_available_models",
                "get_commands",
                "get_state",
                "prompt"
            ],
            "{name}"
        );
    }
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

/// A Pi session kept outside chasm resumes from its file in a new session,
/// which shows the session's earlier conversation above its own turns,
/// once, however the file grows.
#[test]
fn a_session_kept_outside_chasm_resumes_with_its_conversation() {
    let live = Live::pi(&[scripts("resume").remove(1)]);
    let file = live
        .pi_agent_dir()
        .join("sessions/--w--")
        .join(format!("2026-12-07T00-00-00-000Z_{PI_SESSION}.jsonl"));
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    let entry = |id: &str, parent: Option<&str>, message: Value| {
        serde_json::json!({"type": "message", "id": id, "parentId": parent,
            "timestamp": "2026-12-07T00:00:00.000Z", "message": message})
        .to_string()
            + "\n"
    };
    let earlier = format!("{{\"type\":\"session\",\"id\":\"{PI_SESSION}\",\"cwd\":\"/w\"}}\n")
        + &entry(
            "u1",
            None,
            serde_json::json!({"role": "user",
                "content": [{"type": "text", "text": "remember the word teal"}]}),
        )
        + &entry(
            "a1",
            Some("u1"),
            serde_json::json!({"role": "assistant", "stopReason": "stop",
                "content": [{"type": "text", "text": "Remembered."}]}),
        );
    fs::write(&file, &earlier).unwrap();
    let mut app = App::new(&live);
    let cwd = project(&live);
    let ActResult::Done {
        created: Some(Created::Session { session }),
        ..
    } = app.act(Action::NewSession {
        parent: None,
        harness: Harness::Pi,
        cwd: cwd.to_str().unwrap().to_owned(),
        resume: Some(PI_SESSION.to_owned()),
        fork: false,
        ask_approvals: false,
    })
    else {
        panic!("no session\n{}", live.log());
    };
    let session_id = session.to_string();
    let shown = |live: &Live| -> Vec<String> {
        live.timeline(&session_id)
            .into_iter()
            .filter_map(|(_, item)| match item.body {
                ItemBody::UserMessage { text, .. } => Some(format!("user: {text}")),
                ItemBody::AssistantText { text, .. } => Some(format!("agent: {text}")),
                ItemBody::Notice {
                    notice: chasm_model::Notice::Imported { harness, .. },
                } => Some(format!("note: {harness:?}")),
                _ => None,
            })
            .collect()
    };
    wait_until("the earlier conversation to show", || {
        shown(&live)
            == [
                "user: remember the word teal",
                "agent: Remembered.",
                "note: Pi",
            ]
    });
    send(&mut app, session, "What was the word?");
    wait_turn(&live, &session_id, RunSeq(1), 1);
    assert_eq!(args(&live, 0)[2..4], ["--session", file.to_str().unwrap()]);
    // Pi appends to the file, which isn't read again: the turn shows once.
    fs::write(
        &file,
        earlier
            + &entry(
                "u2",
                Some("a1"),
                serde_json::json!({"role": "user",
                    "content": [{"type": "text", "text": "appended"}]}),
            ),
    )
    .unwrap();
    let said = shown(&live);
    assert_eq!(said.len(), 5, "{said:?}");
    assert_eq!(said[2], "note: Pi");
    assert_eq!(said[3], "user: What was the word?");
    assert!(said[4].starts_with("agent: "), "{said:?}");
}

/// Pi's session doesn't say which entry holds which of chasm's prompts,
/// so a rewind opens a new session: the next prompt carries the
/// conversation kept ahead of its own text, and the timeline shows the
/// text typed.
#[test]
fn a_rewind_starts_pi_afresh_with_the_conversation_kept() {
    let turn = scripts("simple-turn").remove(0);
    let lines: Vec<&str> = turn.lines().collect();
    // The same turn again, after the handshake, as a second prompt.
    let again: String = lines[6..].iter().map(|l| format!("{l}\n")).collect();
    let live = Live::pi(&[format!("{turn}{again}"), turn.clone()]);
    let mut app = App::new(&live);
    let session = new_session(&live, &mut app);
    let id = session.to_string();
    send(&mut app, session, "Say hello.");
    wait_turn(&live, &id, RunSeq(1), 1);
    let second = send(&mut app, session, "Say hello.");
    wait_turn(&live, &id, RunSeq(1), 2);

    let rewind = Action::Rewind {
        session,
        to: chasm_model::ItemId::for_action(second),
        files: false,
    };
    let rewound = app.act(rewind);
    assert!(
        matches!(rewound, ActResult::Done { .. }),
        "{rewound:?}\n{}",
        live.log()
    );
    continue_after_rewind(&live, &mut app, session);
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

/// A prompt of an attachment alone, with no text, is one a rewind goes
/// back to before.
#[test]
fn a_rewind_goes_back_to_before_a_prompt_of_an_attachment_alone() {
    let turn = scripts("simple-turn").remove(0);
    let lines: Vec<&str> = turn.lines().collect();
    let again: String = lines[6..].iter().map(|l| format!("{l}\n")).collect();
    let live = Live::pi(&[format!("{turn}{again}")]);
    let mut app = App::new(&live);
    let session = new_session(&live, &mut app);
    let id = session.to_string();
    send(&mut app, session, "Say hello.");
    wait_turn(&live, &id, RunSeq(1), 1);
    let paste = chasm_core::attachments::store(&live.env.paths, b"pasted\nlines").unwrap();
    let second = chasm_client::new_action_id();
    let sent = app.act_as(
        second,
        Action::Send {
            attachments: vec![chasm_model::Attachment::Text {
                blob: paste.parse().unwrap(),
                bytes: 12,
                lines: 2,
            }],
            session,
            text: String::new(),
            mode: SendMode::Queue,
            consumes_draft_rev: None,
            from: None,
            no_report: false,
        },
    );
    assert!(matches!(sent, ActResult::Done { .. }), "{sent:?}");
    wait_turn(&live, &id, RunSeq(1), 2);

    let rewound = app.act(Action::Rewind {
        session,
        to: chasm_model::ItemId::for_action(second),
        files: false,
    });
    assert!(
        matches!(rewound, ActResult::Done { .. }),
        "{rewound:?}\n{}",
        live.log()
    );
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

/// A side chat's first prompt carries the text made when it started
/// ahead of the question, in what the agent gets only: its timeline
/// shows the side chat's notice and the question, and the next prompt
/// goes without it. A side chat with nothing to fork starts afresh.
#[test]
fn a_side_chats_first_prompt_carries_its_start_text_to_the_agent_only() {
    let live = Live::pi(&scripts("resume"));
    let mut app = App::new(&live);
    let parent = new_session(&live, &mut app);
    let session = new_session(&live, &mut app);
    let id = session.to_string();
    let notice = Item {
        id: chasm_model::ItemId::fork_note(),
        scope: chasm_model::ScopeId::Main {},
        parent: None,
        turn: None,
        status: chasm_model::ItemStatus::Complete,
        at_ms: 0,
        body: ItemBody::Notice {
            notice: chasm_model::Notice::SideChat {
                from: parent,
                title: None,
                mid_turn: true,
                no_reply: true,
            },
        },
    };
    // As `side_chat::record` keeps a side chat with nothing to fork.
    let carried = "You are in a side chat beside the main session.\n\nMain session activity:";
    live.env
        .db()
        .execute(
            "INSERT INTO session_forks (session_id, source_session, resume_at, items, \
             carry_action, carry_text) VALUES (?1, ?2, '', ?3, ?4, ?5)",
            rusqlite::params![
                id,
                parent.to_string(),
                serde_json::to_string(&[&notice]).unwrap(),
                ActionId(ulid::Ulid::generate()).to_string(),
                carried
            ],
        )
        .unwrap();
    let typed = "Remember the word teal.";
    send(&mut app, session, typed);
    wait_turn(&live, &id, RunSeq(1), 1);
    let prompts = |live: &Live| -> Vec<String> {
        written(live, &id, "1")
            .iter()
            .filter(|w| w["type"] == "prompt")
            .map(|w| w["message"].as_str().unwrap().to_owned())
            .collect()
    };
    assert_eq!(prompts(&live), [format!("{carried}\n\n{typed}")]);
    let shown = live.timeline(&id);
    assert_eq!(shown.first().map(|(_, i)| i), Some(&notice), "{shown:?}");
    let users: Vec<String> = texts(&shown)
        .into_iter()
        .filter(|(who, _)| who == "user")
        .map(|(_, text)| text)
        .collect();
    assert_eq!(users, [typed]);
    send(&mut app, session, "What was the word?");
    wait_turn(&live, &id, RunSeq(1), 2);
    assert_eq!(prompts(&live)[1], "What was the word?");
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

/// With `titles.harness: pi`, the title comes from a one-shot `pi -p`
/// after the first turn, with no session kept, no tools and no
/// extensions, and the first prompt after `--`.
#[test]
fn pi_titles_a_session_with_a_one_shot_print() {
    let mut live = Live::pi_with_vars(&scripts("simple-turn"), &[]);
    live.kill9();
    let bin = live.fake.path().join("title");
    support::live::link_script(
        &bin,
        "#!/bin/sh\nprintf '%s\\n' \"$@\" >> \"$0.calls\"\necho 'Greet the user'\n",
    );
    live.os_vars
        .push((chasm_daemon::titles::TITLE_BIN_ENV, bin.into_os_string()));
    live.env.write_config("titles: { harness: pi }\n");
    live.start();
    let mut app = App::new(&live);
    let index = app.subscribe(Topic::Index {});
    let session = new_session(&live, &mut app);
    send(&mut app, session, "Say hello.");
    app.wait("the generated title", |app| {
        app.summary(index, session).and_then(|s| s.title).as_deref() == Some("Greet the user")
    });
    let calls = fs::read_to_string(live.fake.path().join("title.calls")).unwrap();
    let args: Vec<&str> = calls.lines().take(4).collect();
    assert_eq!(
        args,
        ["-p", "--no-session", "--no-tools", "--no-extensions"]
    );
    assert!(
        calls.contains("--\n<message>\nSay hello.\n</message>"),
        "{calls}"
    );
    assert!(!calls.contains("--model"), "{calls}");
    assert!(calls.contains("Write a title for a coding agent session"));
}

/// The title comes while the first turn still runs, and the turn's end
/// doesn't ask for another.
#[test]
fn pi_is_titled_once_while_the_first_turn_is_running() {
    use chasm_protocol::SessionStatus;

    // The turn can't end until the test lets it.
    let script = scripts("simple-turn")[0].replace(
        "{\"dir\": \"out\", \"msg\": {\"type\": \"turn_end\"}}",
        "{\"do\": \"wait\", \"file\": \"end\"}\n{\"dir\": \"out\", \"msg\": {\"type\": \"turn_end\"}}",
    );
    let mut live = Live::pi(&[script]);
    live.kill9();
    let bin = live.fake.path().join("title");
    support::live::link_script(
        &bin,
        "#!/bin/sh\nprintf '%s\\n' \"$@\" >> \"$0.calls\"\necho 'Greet the user'\n",
    );
    live.os_vars
        .push((chasm_daemon::titles::TITLE_BIN_ENV, bin.into_os_string()));
    live.start();
    let mut app = App::new(&live);
    let index = app.subscribe(Topic::Index {});
    let session = new_session(&live, &mut app);
    let sid = session.to_string();
    send(&mut app, session, "Say hello.");
    app.wait("the generated title during the first turn", |app| {
        app.summary(index, session).is_some_and(|s| {
            s.status == SessionStatus::Working {} && s.title.as_deref() == Some("Greet the user")
        })
    });
    let state = live.live_state(&sid);
    assert!(matches!(state.turn, TurnState::Running { .. }));
    assert!(state.last_turn_end.is_none());
    fs::write(live.pi_dir().join("end"), "").unwrap();
    wait_turn(&live, &sid, RunSeq(1), 1);
    std::thread::sleep(std::time::Duration::from_millis(300));
    let calls = fs::read_to_string(live.fake.path().join("title.calls")).unwrap();
    assert_eq!(calls.matches("<message>").count(), 1, "{calls}");
    assert!(
        calls.contains("<message>\nSay hello.\n</message>"),
        "{calls}"
    );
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

/// The Pi `subagent` extension's tool call projects as native subagents:
/// the launch item, its task in live state and the child's own transcript.
#[test]
fn pi_subagent_extension_projects_as_native_subagents() {
    use chasm_model::{ItemBody, ScopeId, TaskKind, TaskStatus};
    use serde_json::json;
    let mut script = scripts("simple-turn").remove(0);
    let messages = json!([
        {"role": "user", "content": "Task: Inspect the dock"},
        {"role": "assistant", "content": [
            {"type": "text", "text": "Looking"},
            {"type": "toolCall", "id": "t1", "name": "read", "arguments": {"path": "a.rs"}}
        ]},
        {"role": "toolResult", "toolCallId": "t1", "toolName": "read",
            "content": [{"type": "text", "text": "fn main() {}"}], "isError": false},
        {"role": "assistant", "content": [{"type": "text", "text": "Done."}]}
    ]);
    let subagent_events = [
        json!({"dir": "out", "msg": {
            "type": "tool_execution_start", "toolCallId": "sub-c1",
            "toolName": "subagent", "args": {"agent": "explore", "task": "Inspect the dock"}
        }}),
        json!({"dir": "out", "msg": {
            "type": "tool_execution_update", "toolCallId": "sub-c1", "toolName": "subagent",
            "partialResult": {"content": [{"type": "text", "text": "(running...)"}],
                "details": {"mode": "single", "isError": false, "results": [{
                    "agent": "explore", "agentSource": "user", "task": "Inspect the dock",
                    "status": "running", "exitCode": null, "messages": messages,
                    "stderr": "", "model": "openai-codex/gpt-6.2-astra",
                    "usage": {"input": 10, "output": 5, "cacheRead": 2, "cacheWrite": 0,
                        "cost": {"total": 0}, "contextTokens": 17, "turns": 1}
                }]}}
        }}),
        json!({"dir": "out", "msg": {
            "type": "tool_execution_end", "toolCallId": "sub-c1", "toolName": "subagent",
            "isError": false, "result": {
                "content": [{"type": "text", "text": "Done."}],
                "details": {"mode": "single", "isError": false, "results": [{
                    "agent": "explore", "agentSource": "user", "task": "Inspect the dock",
                    "status": "completed", "exitCode": 0, "messages": messages,
                    "stderr": "", "model": "openai-codex/gpt-6.2-astra",
                    "usage": {"input": 10, "output": 5, "cacheRead": 2, "cacheWrite": 0,
                        "cost": {"total": 0}, "contextTokens": 17, "turns": 1}
                }]}
            }
        }}),
    ];
    let marker = r#"{"dir": "out", "msg": {"type": "agent_settled", "aborted": false}}"#;
    let insert = subagent_events
        .iter()
        .map(|v| v.to_string())
        .collect::<Vec<_>>()
        .join("\n");
    script = script.replace(marker, &format!("{insert}\n{marker}"));
    let live = Live::pi(&[script]);
    let mut app = App::new(&live);
    let session = new_session(&live, &mut app);
    let session_id = session.to_string();
    let handle = app.subscribe(Topic::Live { session });
    let agent_scope = app.subscribe(Topic::Timeline {
        session,
        scope: ScopeId::Agent {
            task: chasm_model::TaskId("sub-c1".into()),
        },
        tail: 50,
    });
    send(&mut app, session, "Say hello.");
    wait_turn(&live, &session_id, RunSeq(1), 1);
    app.wait("the subagent task", |a| {
        a.live(handle)
            .is_some_and(|s| s.state.tasks.iter().any(|t| t.id.0 == "sub-c1"))
    });
    let live_state = app.live(handle).unwrap();
    let task = live_state
        .state
        .tasks
        .iter()
        .find(|t| t.id.0 == "sub-c1")
        .unwrap();
    assert_eq!(task.kind, TaskKind::Subagent);
    assert_eq!(task.status, TaskStatus::Completed);
    assert_eq!(task.description, "Inspect the dock");
    let main = live.timeline(&session_id);
    let launch = main
        .iter()
        .find_map(|(_, item)| match &item.body {
            ItemBody::Subagent {
                task, description, ..
            } if task.as_ref().is_some_and(|t| t.0 == "sub-c1") => {
                Some((item, description.clone()))
            }
            _ => None,
        })
        .expect("a subagent launch card");
    assert_eq!(launch.1, "Inspect the dock");
    app.wait("the child's own transcript", |a| {
        a.rows(agent_scope)
            .is_some_and(|rows| rows.len() >= 4)
    });
    let child = app.rows(agent_scope).unwrap();
    assert!(child.iter().any(|i| matches!(
        &i.body,
        ItemBody::ToolCall { name, result: Some(r), .. }
            if name == "read" && r.preview == "fn main() {}"
    )));
    assert!(child.iter().all(|i| i.parent.as_ref() == Some(&launch.0.id)));
}
