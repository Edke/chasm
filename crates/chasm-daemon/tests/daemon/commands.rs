//! Actions end to end: a real chasmd and fake-claude runs, driven by a
//! `chasm-client` as the app drives them.

use crate::support;

use std::fs;
use std::io::BufReader;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

use chasm_daemon::outbox;
use chasm_fake::claude;
use chasm_model::{
    Attachment, ChasmSource, Item, ItemBody, PromptSource, RequestId, Resolution, RunSeq,
    SessionId, TurnState,
};
use chasm_protocol::{
    ActResult, Action, Created, Draft, DraftRev, FetchBody, FetchReq, HistoryHit, QueuePlace,
    Rejection, SendMode, Topic,
};
use chasm_run::session_dir::{self, IN_LOG, InRecord};
use chasm_shim_protocol as shim;
use rusqlite::OptionalExtension as _;
use support::app::App;
use support::live::{HISTORY_TICK, Live, link_script, now_ns};
use support::wait_until;

const INIT: &str =
    r#"{"type":"control_request","request_id":"init","request":{"subtype":"initialize"}}"#;
pub(crate) const SID: &str = "3f6c2a8e-5b1d-4e7a-9c30-8d2f61b4a915";

fn new_session(live: &Live, app: &mut App) -> SessionId {
    let cwd = project(live);
    match app.act(Action::NewSession {
        parent: None,
        harness: chasm_model::Harness::Claude,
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

fn project(live: &Live) -> PathBuf {
    let cwd = live.env.home.path().join(format!("proj-{}", now_ns()));
    fs::create_dir(&cwd).unwrap();
    cwd
}

pub(crate) fn send(session: SessionId, text: &str, mode: SendMode) -> Action {
    Action::Send {
        attachments: Vec::new(),
        session,
        text: text.into(),
        mode,
        consumes_draft_rev: None,
        from: None,
        no_report: false,
    }
}

fn done(draft_rev: Option<u64>) -> ActResult {
    ActResult::Done {
        created: None,
        draft_rev: draft_rev.map(DraftRev),
    }
}

fn rejected(reason: Rejection) -> ActResult {
    ActResult::Rejected { reason }
}

/// The writes accepted into the run's `in.log`, but for the context
/// probes chasmd sends between turns.
fn accepted(live: &Live, session: &str, run: &str) -> Vec<(u128, Vec<u8>)> {
    accepted_all(live, session, run)
        .into_iter()
        .filter(|(_, payload)| !is_probe(payload) && !asks_commands(payload))
        .collect()
}

fn accepted_all(live: &Live, session: &str, run: &str) -> Vec<(u128, Vec<u8>)> {
    let log = session_dir::scan_log::<InRecord>(&live.dir(session, run).join(IN_LOG)).unwrap();
    log.records
        .into_iter()
        .filter_map(|r| match r {
            InRecord::Accepted {
                req_id, payload, ..
            } => Some((req_id, payload)),
            _ => None,
        })
        .collect()
}

fn is_probe(payload: &[u8]) -> bool {
    String::from_utf8_lossy(payload).contains("get_context_usage")
}

/// Whether `payload` is chasmd's own `initialize`, asking a run for its
/// commands.
fn asks_commands(payload: &[u8]) -> bool {
    let text = String::from_utf8_lossy(payload);
    text.contains(r#""subtype":"initialize""#) && text.contains(r#""request_id":"chasm-"#)
}

fn user_texts(items: &[(u64, Item)]) -> Vec<String> {
    items
        .iter()
        .filter_map(|(_, item)| match &item.body {
            ItemBody::UserMessage { text, .. } => Some(text.clone()),
            _ => None,
        })
        .collect()
}

#[test]
fn typed_chasm_commands_send_their_guide_and_keep_the_typed_prompt() {
    let live = Live::new(&["### respond"]);
    let mut app = App::new(&live);
    let (typed, guide) = ("/merge -k", chasm_core::skill::MERGE);
    let session = new_session(&live, &mut app);
    let id = session.to_string();
    assert_eq!(app.act(send(session, typed, SendMode::Queue)), done(None));
    wait_until("the typed command in the transcript", || {
        user_texts(&live.timeline(&id)) == [typed]
    });
    let writes = accepted(&live, &id, "1");
    let message = writes
        .iter()
        .find_map(|(_, bytes)| {
            let value: serde_json::Value = serde_json::from_slice(bytes).ok()?;
            value["message"]["content"].as_str().map(str::to_owned)
        })
        .unwrap();
    assert_eq!(message, format!("{guide}\nUser invocation: {typed}"));
}

/// A draft is stashed, swapped with the composer's on restore, deleted,
/// and kept across a restart of chasmd.
#[test]
fn drafts_are_stashed_restored_and_dropped() {
    let mut live = Live::new(&[]);
    let mut app = App::new(&live);
    let session = new_session(&live, &mut app);
    let handle = app.subscribe(Topic::Live { session });
    app.wait("the snapshot", |app| app.live(handle).is_some());
    let stash = |app: &App| -> Vec<String> {
        app.live(handle)
            .unwrap()
            .stash
            .into_iter()
            .map(|d| d.text)
            .collect()
    };
    let draft = |app: &App| app.live(handle).unwrap().draft;
    let stash_draft = |text: &str, consumes: Option<u64>| Action::StashDraft {
        session,
        text: text.into(),
        attachments: Vec::new(),
        consumes_draft_rev: consumes.map(DraftRev),
    };
    let set = |text: &str, base: u64| Action::SetDraft {
        attachments: Vec::new(),
        session,
        text: text.into(),
        base_rev: DraftRev(base),
    };

    // Stashing what the composer holds clears the draft it was typed over.
    assert_eq!(app.act(set("long prompt", 0)), done(Some(1)));
    let first = chasm_client::new_action_id();
    assert_eq!(
        app.act_as(first, stash_draft("long prompt, edited", Some(1))),
        done(Some(2))
    );
    assert_eq!(stash(&app), ["long prompt, edited"]);
    assert_eq!(draft(&app).text, "");
    // A stale revision keeps the draft and stashes nothing; a blank draft
    // has nothing to stash.
    assert!(matches!(
        app.act(stash_draft("other", Some(1))),
        ActResult::Rejected {
            reason: Rejection::DraftConflict { .. }
        }
    ));
    assert_eq!(
        app.act(stash_draft(" \n", None)),
        rejected(Rejection::NotFound {})
    );
    assert_eq!(stash(&app), ["long prompt, edited"]);

    // Restoring swaps it with the draft, which goes onto the stash under
    // the restore's ID.
    assert_eq!(app.act(set("quick one", 2)), done(Some(3)));
    let restore = chasm_client::new_action_id();
    let action = Action::RestoreStashed {
        session,
        stash: first,
        base_rev: DraftRev(3),
    };
    assert_eq!(app.act_as(restore, action.clone()), done(Some(4)));
    assert_eq!(draft(&app).text, "long prompt, edited");
    assert_eq!(stash(&app), ["quick one"]);
    assert_eq!(app.live(handle).unwrap().stash[0].id, restore);
    // A retry gets its receipt; the entry is gone for another.
    assert_eq!(app.act_as(restore, action.clone()), done(Some(4)));
    assert_eq!(
        app.act(Action::RestoreStashed {
            session,
            stash: first,
            base_rev: DraftRev(4),
        }),
        rejected(Rejection::NotFound {})
    );
    // A stale revision leaves both the stash and the draft.
    assert!(matches!(
        app.act(Action::RestoreStashed {
            session,
            stash: restore,
            base_rev: DraftRev(3),
        }),
        ActResult::Rejected {
            reason: Rejection::DraftConflict { .. }
        }
    ));
    assert_eq!(stash(&app), ["quick one"]);

    // Stashed drafts stay through a restart, newest first.
    assert_eq!(app.act(stash_draft("another", None)), done(None));
    drop(app);
    live.kill9();
    live.start();
    let mut app = App::new(&live);
    let handle = app.subscribe(Topic::Live { session });
    app.wait("the snapshot", |app| app.live(handle).is_some());
    let texts: Vec<String> = app
        .live(handle)
        .unwrap()
        .stash
        .into_iter()
        .map(|d| d.text)
        .collect();
    assert_eq!(texts, ["another", "quick one"]);

    let drop_stashed = Action::DropStashed {
        session,
        stash: restore,
    };
    assert_eq!(app.act(drop_stashed.clone()), done(None));
    assert_eq!(app.act(drop_stashed), rejected(Rejection::NotFound {}));
    let texts: Vec<String> = app
        .live(handle)
        .unwrap()
        .stash
        .into_iter()
        .map(|d| d.text)
        .collect();
    assert_eq!(texts, ["another"]);
}

#[test]
fn receipts_drafts_and_marks() {
    let live = Live::new(&[]);
    let mut app = App::new(&live);
    let session = new_session(&live, &mut app);
    let handle = app.subscribe(Topic::Live { session });
    let index = app.subscribe(Topic::Index {});
    app.wait("the snapshots", |app| {
        app.live(handle).is_some() && app.summary(index, session).is_some()
    });
    assert_eq!(app.live(handle).unwrap().draft.rev, DraftRev(0));

    // The draft is published, and previewed in the index, before the ack.
    let id = chasm_client::new_action_id();
    let set = |text: &str, base: u64| Action::SetDraft {
        attachments: Vec::new(),
        session,
        text: text.into(),
        base_rev: DraftRev(base),
    };
    assert_eq!(app.act_as(id, set("hello", 0)), done(Some(1)));
    let preview = app.summary(index, session).unwrap().draft_preview;
    assert_eq!(preview.as_deref(), Some("hello"));
    let snapshot = app.live(handle).unwrap();
    assert_eq!(
        snapshot.draft,
        Draft {
            attachments: Vec::new(),
            rev: DraftRev(1),
            text: "hello".into()
        }
    );

    // A retry gets the stored result, another payload under its ID is
    // refused, and a stale revision conflicts.
    assert_eq!(app.act_as(id, set("hello", 0)), done(Some(1)));
    assert_eq!(
        app.act_as(id, set("bye", 0)),
        rejected(Rejection::PayloadMismatch {})
    );
    let conflict = rejected(Rejection::DraftConflict {
        current: Draft {
            attachments: Vec::new(),
            rev: DraftRev(1),
            text: "hello".into(),
        },
    });
    assert_eq!(app.act(set("other", 0)), conflict);
    let stale = Action::Send {
        attachments: Vec::new(),
        session,
        text: "hello".into(),
        mode: SendMode::Queue,
        consumes_draft_rev: Some(DraftRev(0)),
        from: None,
        no_report: false,
    };
    assert_eq!(app.act(stale), conflict);
    assert!(app.live(handle).unwrap().queued.is_empty());

    // Nothing to mark seen or answer in a session with no turns.
    let turn = chasm_model::TurnId {
        run: RunSeq(1),
        n: 1,
    };
    assert_eq!(
        app.act(Action::MarkSeen {
            session,
            turn: Some(turn)
        }),
        rejected(Rejection::NotFound {})
    );
    let request = RequestId {
        run: RunSeq(1),
        provider: "perm-1".into(),
    };
    assert_eq!(
        app.act(Action::Approve {
            session,
            request,
            mode: None,
            from: None,
            chat: None,
        }),
        rejected(Rejection::NotFound {})
    );
    assert_eq!(
        app.act(Action::Interrupt { session, turn }),
        rejected(Rejection::NotCurrentTurn {})
    );

    // Receipts survive a restart.
    drop(app);
    let mut live = live;
    live.kill9();
    live.start();
    let mut app = App::new(&live);
    assert_eq!(app.act_as(id, set("hello", 0)), done(Some(1)));
    let unknown = SessionId("01JF0000000000000000000000".parse().unwrap());
    assert_eq!(
        app.act(set_draft(unknown)),
        rejected(Rejection::NotFound {})
    );
}

fn set_draft(session: SessionId) -> Action {
    Action::SetDraft {
        attachments: Vec::new(),
        session,
        text: "x".into(),
        base_rev: DraftRev(0),
    }
}

#[test]
fn secret_cleanup_precedes_reattaching_to_a_surviving_shim() {
    use chasm_protocol::secret::{Answer, Label, Reply, Request};
    let script = fs::read_to_string(claude::dir("approval-pending").join("script-0")).unwrap();
    let mut live = Live::new(&[&script]);
    let (sid, _) = live.new_session();
    let session = sid.parse().unwrap();
    live.sent(&sid, INIT);
    let mut app = App::new(&live);
    let index = app.subscribe(Topic::Index {});
    let handle = app.subscribe(Topic::Live { session });
    assert_eq!(
        app.act(send(session, "list the files", SendMode::Queue)),
        done(None)
    );
    app.wait("approval", |a| {
        a.live(handle)
            .is_some_and(|l| !l.state.open_requests.is_empty())
    });
    let mut cli = App::with_kind(&live, chasm_protocol::ClientKind::Ctl);
    let ready = cli.subscribe(Topic::Live { session });
    cli.wait("connected caller", |c| c.live(ready).is_some());
    let req = cli.ask(FetchReq::Secret {
        session,
        request: Request::Start(Label {
            name: "TOKEN".into(),
            purpose: "Test".into(),
        }),
    });
    app.wait("secret beside approval", |a| {
        a.live(handle).is_some_and(|l| l.secret.is_some())
            && a.summary(index, session).is_some_and(|s| {
                matches!(
                    s.effective_attention.map(|e| e.reason),
                    Some(chasm_protocol::AttentionReason::Approval { .. })
                )
            })
    });
    let id = app.live(handle).unwrap().secret.unwrap().id;
    let submit = FetchReq::Secret {
        session,
        request: Request::Provide {
            id,
            answer: Answer::try_from("synthetic".to_owned()).unwrap(),
        },
    };
    assert_eq!(
        app.fetch(submit.clone()),
        Ok(FetchBody::Secret(Reply::Settled))
    );
    let Ok(FetchBody::Secret(Reply::Path(path))) = cli.answers(&[req]).remove(0) else {
        panic!("missing path")
    };
    drop(cli);
    drop(app);
    live.kill9();
    assert!(Path::new(&path).exists());
    live.start();
    assert!(!Path::new(&path).exists());
    assert_eq!(live.live_state(&sid).open_requests.len(), 1);
    let mut app = App::new(&live);
    let handle = app.subscribe(Topic::Live { session });
    app.wait("reconnected", |a| a.live(handle).is_some());
    assert_eq!(app.fetch(submit), Ok(FetchBody::Secret(Reply::Failed)));
}

/// The approval-pending scenario, approved with chasmd killed while the
/// approval is decided and written: whatever point it died at, the answer
/// reaches the run once.
#[test]
fn an_approval_is_written_once_across_a_crash() {
    let script = fs::read_to_string(claude::dir("approval-pending").join("script-0")).unwrap();
    for delay_ms in [0, 5] {
        let mut live = Live::new(&[&script]);
        let (session_id, run) = live.new_session();
        let session: SessionId = session_id.parse().unwrap();
        live.sent(&session_id, INIT);
        let mut app = App::new(&live);
        assert_eq!(
            app.act(send(session, "list the files", SendMode::Queue)),
            done(None)
        );
        wait_until("the approval request", || {
            !live.live_state(&session_id).open_requests.is_empty()
        });
        let request = live.live_state(&session_id).open_requests[0].id.clone();
        assert_eq!(request.provider, "perm-1");

        let id = chasm_client::new_action_id();
        app.client.act_with_id(
            id,
            Action::Approve {
                session,
                request: request.clone(),
                mode: None,
                from: None,
                chat: None,
            },
        );
        std::thread::sleep(Duration::from_millis(delay_ms));
        live.kill9();
        drop(app);
        live.start();

        let mut app = App::new(&live);
        let approve = Action::Approve {
            session,
            request,
            mode: None,
            from: None,
            chat: None,
        };
        // Decided before the kill or after, the action is done once.
        assert_eq!(app.act_as(id, approve.clone()), done(None));
        assert_eq!(app.act_as(id, approve), done(None), "a retry");
        wait_until("the turn to end", || {
            let state = live.live_state(&session_id);
            state.last_turn.is_some() && state.turn == TurnState::Idle {}
        });
        let answers: Vec<_> = accepted(&live, &session_id, &run)
            .into_iter()
            .filter(|(_, payload)| payload.windows(6).any(|w| w == b"perm-1"))
            .collect();
        assert_eq!(answers.len(), 1, "delay {delay_ms}ms: {answers:?}");
    }
}

pub(crate) fn user_line(uuid: &str, text: &str) -> String {
    format!(
        r#"{{"type":"user","session_id":"","parent_tool_use_id":null,"uuid":"{uuid}","message":{{"role":"user","content":"{text}"}}}}"#
    )
}

pub(crate) fn replay(uuid: &str, text: &str) -> String {
    format!(
        r#"{{"type":"user","message":{{"role":"user","content":"{text}"}},"session_id":"{SID}","parent_tool_use_id":null,"uuid":"{uuid}","isReplay":true}}"#
    )
}

pub(crate) fn assistant(id: &str, text: &str) -> String {
    format!(
        r#"{{"type":"assistant","message":{{"model":"m","id":"{id}","type":"message","role":"assistant","content":[{{"type":"text","text":"{text}"}}]}},"parent_tool_use_id":null,"session_id":"{SID}","uuid":"{id}-u"}}"#
    )
}

pub(crate) fn result() -> String {
    format!(
        r#"{{"type":"result","subtype":"success","is_error":false,"result":"ok","stop_reason":"end_turn","num_turns":1,"session_id":"{SID}"}}"#
    )
}

pub(crate) fn system_init() -> String {
    format!(
        r#"{{"type":"system","subtype":"init","cwd":"/tmp","session_id":"{SID}","tools":[],"model":"m","permissionMode":"default","uuid":"init-u"}}"#
    )
}

/// A turn that waits for a steer before it ends, then one turn per queued
/// prompt. A prompt written at the wrong time fails the script.
fn steer_script(init: bool) -> String {
    let mut s = String::new();
    if init {
        s += &format!(
            ">>> {INIT}\n{}\n",
            r#"{"type":"control_response","response":{"subtype":"success","request_id":"init","response":{}}}"#
        );
    }
    let u = |n: u32| format!("00000000-0000-4000-8000-{n:012}");
    s += &format!(">>> {}\n", user_line(&u(1), "first"));
    s += &format!("{}\n{}\n", system_init(), replay(&u(1), "first"));
    s += &format!("{}\n", assistant("msg_1", "working"));
    s += &format!(">>> {}\n", user_line(&u(2), "steer"));
    s += &format!(
        "{}\n{}\n{}\n",
        replay(&u(2), "steer"),
        assistant("msg_2", "steered"),
        result()
    );
    for (n, text) in [(3, "queued one"), (4, "queued two")] {
        s += &format!(">>> {}\n", user_line(&u(n), text));
        s += &format!("{}\n", replay(&u(n), text));
        s += &format!("{}\n{}\n", assistant(&format!("msg_{n}"), "done"), result());
    }
    s += "### eof\n";
    s
}

#[test]
fn project_close_rechecks_a_listed_shells_new_command() {
    use chasm_model::RunSeq;
    use chasm_protocol::{
        ProjectCloseActivity, ProjectClosePlan, ProjectCloseTab, SessionStatus, WorktreeRef,
    };
    use support::viewer::Viewer;

    let live = Live::with_config(&["### respond\n"], &[], "terminal:\n  shell: /bin/sh\n");
    let mut app = App::new(&live);
    let index = app.subscribe(chasm_protocol::Topic::Index {});
    let workspace = app.subscribe(chasm_protocol::Topic::Workspace {});
    let cwd = project(&live)
        .canonicalize()
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned();
    let ActResult::Done {
        created: Some(Created::Project { project, root }),
        ..
    } = app.act(Action::OpenProject { path: cwd.clone() })
    else {
        panic!("could not open the project")
    };
    let worktree = WorktreeRef {
        project: project.clone(),
        path: root,
    };
    let ActResult::Done {
        created: Some(Created::Session { session }),
        ..
    } = app.act(Action::NewSession {
        parent: None,
        harness: chasm_model::Harness::Claude,
        cwd,
        resume: None,
        fork: false,
        ask_approvals: false,
        model: None,
        effort: None,
        mode: None,
        last_picked: false,
    })
    else {
        panic!("could not create the agent")
    };
    let ActResult::Done {
        created: Some(Created::Terminal { terminal }),
        ..
    } = app.act(Action::CreateShell {
        worktree: worktree.clone(),
    })
    else {
        panic!("could not start the shell")
    };
    let status = |app: &App, status| {
        app.summary(index, session)
            .is_some_and(|s| s.status == status)
    };
    let shell = |app: &App| {
        let Some(chasm_client::View::Index(rows)) = app.store.get(index).map(|t| &t.view) else {
            return None;
        };
        rows.values().find_map(|r| match r {
            chasm_protocol::Row::Terminal(s) if s.id == terminal => Some(s.clone()),
            _ => None,
        })
    };
    let foreground =
        |app: &App, name: &str| shell(app).is_some_and(|s| s.foreground.as_deref() == Some(name));
    app.wait("shell running", |app| {
        shell(app).is_some_and(|s| s.lifecycle == chasm_protocol::TerminalLifecycle::Running {})
    });
    let socket = live
        .env
        .paths
        .shim_socket_path(&terminal.to_string(), "1")
        .unwrap();
    let mut viewer = Viewer::connect(
        &socket,
        live.env.paths.channel.as_str(),
        &terminal.to_string(),
        "1",
    );
    assert_eq!(
        app.act(send(session, "done setup", SendMode::Queue)),
        done(None)
    );
    app.wait("agent idle", |app| status(app, SessionStatus::Idle {}));
    assert_eq!(
        app.act(send(session, "work existing", SendMode::Queue)),
        done(None)
    );
    app.wait_turn(&live, index, session);

    // The sheet already has one reason to ask. Neither the session nor
    // the terminal needs a new ID to start more work while it is open.
    let chasm_client::View::Workspace(view) = &app.store.get(workspace).unwrap().view else {
        panic!("no workspace");
    };
    let agent_activity = |app: &App| {
        let summary = app.summary(index, session).unwrap();
        ProjectCloseActivity::observed(
            summary.clock,
            summary.status == SessionStatus::Working {},
            summary.open_request.is_some(),
        )
        .map(|activity| (session, activity))
    };
    let confirmed_command = || (terminal, "sleep".to_owned());
    let plan = ProjectClosePlan {
        agents: vec![session],
        tabs: view.layouts[&worktree]
            .windows
            .iter()
            .map(|w| ProjectCloseTab {
                worktree: worktree.clone(),
                window: w.id,
                panes: w
                    .root
                    .leaves()
                    .into_iter()
                    .map(|(p, b)| (p, b.clone()))
                    .collect(),
            })
            .collect(),
        tab_terminals: vec![(terminal, RunSeq(1))],
        active_agents: agent_activity(&app).into_iter().collect(),
        foreground_commands: Vec::new(),
        ..Default::default()
    };
    viewer.type_line("sleep 120");
    app.wait("new foreground command", |app| foreground(app, "sleep"));
    let close = |plan| Action::CloseProject {
        project: project.clone(),
        plan,
    };
    assert_eq!(
        app.act(close(plan.clone())),
        rejected(Rejection::ProjectCloseChanged {})
    );

    let db = live.env.db();
    let terminal_id = terminal.to_string();
    let agent_id = session.to_string();
    let untouched = || {
        db.query_row(
            "SELECT NOT EXISTS(SELECT 1 FROM stop_intents WHERE session_id = ?1)
            AND EXISTS(SELECT 1 FROM terminals WHERE terminal_id = ?2 AND closed_at IS NULL)
            AND NOT EXISTS(SELECT 1 FROM runs WHERE session_id IN (?1, ?2))",
            rusqlite::params![agent_id, terminal_id],
            |row| row.get::<_, bool>(0),
        )
        .unwrap()
    };
    assert!(untouched());
    assert!(app.summary(index, session).unwrap().disposition.is_none());
    assert!(foreground(&app, "sleep"));

    let mut fresh = ProjectClosePlan {
        active_agents: agent_activity(&app).into_iter().collect(),
        foreground_commands: vec![confirmed_command()],
        ..plan
    };
    use chasm_shim_protocol::{InputEvent, Request};
    viewer.send(&Request::Input(InputEvent::Paste("\x03".into())));
    app.wait("shell back at its prompt", |app| {
        shell(app).is_some_and(|s| {
            s.foreground
                .as_deref()
                .is_some_and(|name| chasm_protocol::project_close_command(name).is_none())
        })
    });
    viewer.type_line("cat");
    app.wait("a different foreground command", |app| {
        foreground(app, "cat")
    });
    assert_eq!(
        app.act(close(fresh.clone())),
        rejected(Rejection::ProjectCloseChanged {})
    );
    assert!(untouched());
    fresh.foreground_commands = vec![(terminal, "cat".to_owned())];
    viewer.type_line("output from the same command");
    viewer.wait_row("output from the same command");
    assert_eq!(
        app.act(send(session, "steer in the same turn", SendMode::Steer)),
        done(None)
    );
    wait_until("the working agent receives the steer", || {
        user_texts(&live.timeline(&agent_id))
            .last()
            .is_some_and(|text| text == "steer in the same turn")
    });
    assert_eq!(app.act(close(fresh)), done(None));
    wait_until("both processes exit after the confirmed close", || {
        db.query_row(
            "SELECT COUNT(*) = 2 FROM runs WHERE session_id IN (?1, ?2)",
            rusqlite::params![agent_id, terminal_id],
            |row| row.get::<_, bool>(0),
        )
        .unwrap()
    });
}

#[test]
fn queued_prompts_wait_for_the_turn_and_a_steer_lands_in_it() {
    let live = Live::new(&[&steer_script(true)]);
    let (session_id, run) = live.new_session();
    let session: SessionId = session_id.parse().unwrap();
    live.sent(&session_id, INIT);
    let mut app = App::new(&live);
    let handle = app.subscribe(Topic::Live { session });
    assert_eq!(app.act(send(session, "first", SendMode::Queue)), done(None));
    wait_until("the first turn", || {
        matches!(live.live_state(&session_id).turn, TurnState::Running { .. })
    });

    for text in ["queued one", "queued two"] {
        assert_eq!(app.act(send(session, text, SendMode::Queue)), done(None));
    }
    // Both wait, published before their acks.
    let queued: Vec<String> = app
        .live(handle)
        .unwrap()
        .queued
        .into_iter()
        .map(|q| q.text)
        .collect();
    assert_eq!(queued, ["queued one", "queued two"]);
    assert_eq!(app.act(send(session, "steer", SendMode::Steer)), done(None));

    wait_until("every prompt to run", || {
        let state = live.live_state(&session_id);
        state.turn == TurnState::Idle {} && state.last_turn.is_some_and(|t| t.n == 3)
    });
    assert_eq!(
        user_texts(&live.timeline(&session_id)),
        ["first", "steer", "queued one", "queued two"]
    );
    // Written prompts leave Live: the transcript has them.
    app.wait("the queue and outbox to empty", |app| {
        app.live(handle)
            .is_some_and(|l| l.queued.is_empty() && l.outbox.is_empty())
    });
    // Each turn's end asks once for the context's breakdown.
    let probes = || {
        accepted_all(&live, &session_id, &run)
            .into_iter()
            .filter(|(_, payload)| is_probe(payload))
            .count()
    };
    wait_until("a probe per turn", || probes() == 3);

    // One write each, and each prompt's user message is its action's.
    let writes = accepted(&live, &session_id, &run);
    assert_eq!(writes.len(), 5, "{writes:?}");
    let db = live.env.db();
    let dispatched: i64 = db
        .query_row(
            "SELECT count(*) FROM prompts WHERE session_id = ?1 AND status = 'dispatched'",
            [&session_id],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(dispatched, 4);
    // Queued while the run ran: none asks for a resume.
    let marked: i64 = db
        .query_row(
            "SELECT count(*) FROM prompts WHERE session_id = ?1 AND resume_from IS NOT NULL",
            [&session_id],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(marked, 0);
    wait_until("every write settled", || {
        outbox_rows(&live, &session_id)
            .iter()
            .all(|row| row.status == outbox::Status::Written)
    });

    // Seen marks move only forward, and the index row is seen once the
    // latest turn is.
    let index = app.subscribe(Topic::Index {});
    app.wait("the session unseen", |app| {
        app.summary(index, session)
            .is_some_and(|s| s.unseen && s.completed && s.queued == 0)
    });
    let turn = |n| chasm_model::TurnId { run: RunSeq(1), n };
    assert_eq!(
        app.act(Action::MarkSeen {
            session,
            turn: Some(turn(3))
        }),
        done(None)
    );
    assert!(!app.summary(index, session).unwrap().unseen);
    assert_eq!(
        app.act(Action::MarkSeen {
            session,
            turn: Some(turn(1))
        }),
        done(None)
    );
    let seen: i64 = db
        .query_row(
            "SELECT turn FROM seen_marks WHERE session_id = ?1",
            [&session_id],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(seen, 3);
    assert_eq!(
        app.act(Action::MarkSeen {
            session,
            turn: Some(turn(4))
        }),
        rejected(Rejection::NotFound {})
    );

    // Marked unread, the latest turn shows unseen, and finished, again;
    // marked seen with no turn named, it is seen up to the latest.
    assert_eq!(app.act(Action::MarkUnread { session }), done(None));
    app.wait("the session unread again", |app| {
        app.summary(index, session).is_some_and(|s| {
            s.unseen
                && s.effective_attention.as_ref().map(|a| a.rank)
                    == Some(chasm_protocol::AttentionRank::FinishedUnread)
        })
    });
    assert_eq!(
        app.act(Action::MarkSeen {
            session,
            turn: None
        }),
        done(None)
    );
    app.wait("the session seen again", |app| {
        app.summary(index, session)
            .is_some_and(|s| !s.unseen && s.effective_attention.is_none())
    });
}

fn outbox_rows(live: &Live, session: &str) -> Vec<outbox::Summary> {
    outbox::summaries(&live.env.db())
        .unwrap()
        .into_iter()
        .filter(|r| r.session_id == session)
        .collect()
}

/// The hits of a history search once there are at least `at_least` (one
/// or more), waiting for the index to read what changed: chasmd may index
/// transcripts written while it runs in separate passes.
fn search_history(app: &mut App, query: &str, at_least: usize) -> Vec<HistoryHit> {
    assert!((1..=10).contains(&at_least), "searches return 1 to 10 hits");
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    loop {
        let body = app.fetch(FetchReq::SearchHistory {
            query: query.into(),
            limit: 10,
            profile: None,
        });
        match body {
            Ok(FetchBody::SearchHistory { hits, .. }) if hits.len() >= at_least => {
                return hits;
            }
            Ok(FetchBody::SearchHistory { .. }) => {}
            // Sent before the client connected.
            Err(chasm_protocol::FetchError::Internal { message }) if message == "disconnected" => {}
            other => panic!("{other:?}"),
        }
        assert!(
            std::time::Instant::now() < deadline,
            "fewer than {at_least} found for {query:?}"
        );
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// A session made to continue a Claude session chasm didn't start resumes
/// it in its first run, and search finds that Claude session as the chasm
/// session from then on.
#[test]
fn a_new_session_resumes_a_claude_session_search_found() {
    let u = "00000000-0000-4000-8000-000000000001";
    let script = format!(
        "### args --resume {SID}\n>>> {}\n{}\n{}\n{}\n{}\n### eof\n",
        user_line(u, "again"),
        system_init(),
        replay(u, "again"),
        assistant("msg_r", "back"),
        result()
    );
    let live = Live::with_vars(&[&script], &[HISTORY_TICK]);
    let cwd = project(&live);
    // As Claude left it, run outside Chasm.
    let transcript = live
        .fake
        .path()
        .join("projects/-p")
        .join(format!("{SID}.jsonl"));
    fs::create_dir_all(transcript.parent().unwrap()).unwrap();
    fs::write(
        &transcript,
        format!(
            r#"{{"type":"user","uuid":"e1","parentUuid":null,"sessionId":"{SID}","cwd":"{}","timestamp":"2026-01-01T00:00:00Z","message":{{"role":"user","content":"untangle the zebra parser"}}}}"#,
            cwd.display()
        ) + "\n"
            + r#"{"type":"assistant","uuid":"e2","parentUuid":"e1","timestamp":"2026-01-01T00:00:05Z","message":{"id":"msg_e","role":"assistant","content":[{"type":"text","text":"Untangled."}]}}"#
            + "\n",
    )
    .unwrap();
    let mut app = App::new(&live);
    let hits = search_history(&mut app, "zebra pars", 1);
    assert_eq!(hits.len(), 1, "{hits:?}");
    assert_eq!(hits[0].title, "untangle the zebra parser");
    // Indexed with its symlinks resolved, as git names worktrees.
    let real = fs::canonicalize(&cwd).unwrap();
    assert_eq!(hits[0].cwd.as_deref(), real.to_str());
    assert_eq!(hits[0].session, None);
    assert_eq!(hits[0].resume_command, format!("claude --resume {SID}"));
    let native_id = hits[0].native_id.clone();
    assert_eq!(native_id, SID);

    let ActResult::Done {
        created: Some(Created::Session { session }),
        ..
    } = app.act(Action::NewSession {
        parent: None,
        harness: chasm_model::Harness::Claude,
        cwd: cwd.to_str().unwrap().to_owned(),
        resume: Some(native_id),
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
    assert_eq!(
        search_history(&mut app, "zebra", 1)[0].session,
        Some(session)
    );
    // The session shows the conversation it resumes, then the note saying
    // where chasm's part begins, before anything is sent.
    let shown = |live: &Live| -> Vec<String> {
        live.timeline(&session.to_string())
            .into_iter()
            .filter_map(|(_, item)| match item.body {
                chasm_model::ItemBody::UserMessage { text, .. } => Some(format!("user: {text}")),
                chasm_model::ItemBody::AssistantText { text, .. } => Some(format!("agent: {text}")),
                chasm_model::ItemBody::Notice {
                    notice: chasm_model::Notice::Imported { .. },
                } => Some("note".to_owned()),
                // The runs' own notices.
                _ => None,
            })
            .collect()
    };
    wait_until("the earlier conversation to show", || {
        shown(&live)
            == [
                "user: untangle the zebra parser",
                "agent: Untangled.",
                "note",
            ]
    });
    // Resuming it again, as a second window might, answers with the same
    // session rather than a second one on the same conversation.
    let again = app.act(Action::NewSession {
        parent: None,
        harness: chasm_model::Harness::Claude,
        cwd: cwd.to_str().unwrap().to_owned(),
        resume: Some(SID.to_owned()),
        fork: false,
        ask_approvals: false,
        model: None,
        effort: None,
        mode: None,
        last_picked: false,
    });
    assert_eq!(
        again,
        ActResult::Done {
            created: Some(Created::Session { session }),
            draft_rev: None
        }
    );
    assert_eq!(app.act(send(session, "again", SendMode::Queue)), done(None));
    let session_id = session.to_string();
    wait_until("the resumed turn to end", || {
        let state = live.live_state(&session_id);
        state.turn == TurnState::Idle {} && state.last_turn.is_some()
    });
    // Its runs append to the same transcript, which isn't read again: the
    // new turn shows once, below the note.
    fs::write(
        &transcript,
        fs::read_to_string(&transcript).unwrap()
            + r#"{"type":"user","uuid":"e3","parentUuid":"e2","message":{"role":"user","content":"again"}}"#
            + "\n",
    )
    .unwrap();
    assert_eq!(
        shown(&live),
        [
            "user: untangle the zebra parser",
            "agent: Untangled.",
            "note",
            "user: again",
            "agent: back"
        ]
    );
    // Once archived, no session shows it, but search names the archived one
    // to restore; restored, it is found as the session again.
    assert_eq!(
        app.act(Action::RenameSession {
            session,
            title: "Striped horse".into()
        }),
        done(None)
    );
    assert_eq!(
        app.act(Action::Archive {
            session,
            force: false
        }),
        done(None)
    );
    wait_until("the archived session to be found as archived", || {
        let hits = search_history(&mut app, "striped", 1);
        hits[0].session.is_none() && hits[0].archived == Some(session)
    });
    // Its run is stopped first.
    wait_until("the archived run to stop", || {
        app.act(Action::Restore { session }) == done(None)
    });
    wait_until("the restored session to be found again", || {
        let hits = search_history(&mut app, "zebra", 1);
        hits[0].session == Some(session) && hits[0].archived.is_none()
    });
    // Restored, it shows the same conversation, imported once.
    wait_until("the restored session to show it all", || {
        shown(&live)
            == [
                "user: untangle the zebra parser",
                "agent: Untangled.",
                "note",
                "user: again",
                "agent: back",
            ]
    });
    // An ID that isn't one passes to claude as nothing.
    let refused = app.act(Action::NewSession {
        parent: None,
        harness: chasm_model::Harness::Claude,
        cwd: cwd.to_str().unwrap().to_owned(),
        resume: Some("--help".into()),
        fork: false,
        ask_approvals: false,
        model: None,
        effort: None,
        mode: None,
        last_picked: false,
    });
    assert!(matches!(refused, ActResult::Rejected { .. }), "{refused:?}");
}

/// Writes a Claude transcript of session `sid` in `cwd`, as Claude leaves
/// one run outside chasm: a prompt at `minute`, a reply, a subagent's
/// reply on a side chain after it, and a tool call cut off unanswered.
fn past_claude_session(live: &Live, sid: &str, cwd: &std::path::Path, minute: u32, prompt: &str) {
    let path = live
        .fake
        .path()
        .join("projects/-p")
        .join(format!("{sid}.jsonl"));
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let cwd = cwd.display();
    let lines = [
        format!(
            r#"{{"type":"user","sessionId":"{sid}","uuid":"{sid}-u","cwd":"{cwd}","timestamp":"2026-01-01T00:{minute:02}:00Z","message":{{"role":"user","content":"{prompt}"}}}}"#
        ),
        format!(
            r#"{{"type":"assistant","sessionId":"{sid}","uuid":"{sid}-a","cwd":"{cwd}","timestamp":"2026-01-01T00:{minute:02}:01Z","message":{{"id":"m-{sid}","role":"assistant","content":[{{"type":"text","text":"**done** with {prompt}"}}]}}}}"#
        ),
        format!(
            r#"{{"type":"assistant","isSidechain":true,"sessionId":"{sid}","uuid":"{sid}-side","cwd":"{cwd}","timestamp":"2026-01-01T00:{minute:02}:02Z","message":{{"id":"s-{sid}","role":"assistant","content":[{{"type":"text","text":"side"}}]}}}}"#
        ),
        format!(
            r#"{{"type":"assistant","sessionId":"{sid}","uuid":"{sid}-call","cwd":"{cwd}","timestamp":"2026-01-01T00:{minute:02}:03Z","message":{{"id":"c-{sid}","role":"assistant","content":[{{"type":"tool_use","id":"t-{sid}","name":"Bash","input":{{}}}}]}}}}"#
        ),
    ];
    fs::write(&path, lines.join("\n") + "\n").unwrap();
}

/// Deleting a past session moves its transcript, and Claude's directory
/// of the same name, to the Trash and drops it from search, for good:
/// chasmd restarted doesn't find it again. One written to just now, or
/// that a chasm session is about to resume, isn't deleted.
#[test]
fn a_deleted_past_session_goes_to_the_trash_and_stays_gone() {
    const A: &str = "00000000-0000-4000-8000-00000000000a";
    const B: &str = "00000000-0000-4000-8000-00000000000b";
    const C: &str = "00000000-0000-4000-8000-00000000000c";
    let trash = tempfile::tempdir().unwrap();
    let dir: &'static str = Box::leak(trash.path().to_str().unwrap().to_owned().into_boxed_str());
    let mut live = Live::with_vars(&[], &[("CHASM_TEST_TRASH", dir), HISTORY_TICK]);
    let cwd = project(&live);
    let projects = live.fake.path().join("projects/-p");
    let an_hour_ago = std::time::SystemTime::now() - Duration::from_secs(3600);
    let age = |path: PathBuf| {
        fs::File::open(&path)
            .unwrap()
            .set_modified(an_hour_ago)
            .unwrap()
    };
    for (sid, minute, prompt) in [(A, 1, "untangle the yak parser"), (B, 2, "shave the yak")] {
        past_claude_session(&live, sid, &cwd, minute, prompt);
        age(projects.join(format!("{sid}.jsonl")));
    }
    fs::create_dir_all(projects.join(A).join("subagents")).unwrap();
    fs::write(projects.join(A).join("subagents/agent-1.jsonl"), "").unwrap();
    let mut app = App::new(&live);
    assert_eq!(search_history(&mut app, "yak", 2).len(), 2);
    let hit = search_history(&mut app, "untangle", 1).remove(0);
    assert_eq!(Path::new(&hit.path), projects.join(format!("{A}.jsonl")));

    let ask = |sid: &str| FetchReq::HistoryDeletion {
        harness: chasm_model::Harness::Claude,
        native_id: sid.to_owned(),
    };
    let delete = |sid: &str, confirmed: &chasm_protocol::HistoryDeletion| Action::DeleteHistory {
        harness: chasm_model::Harness::Claude,
        native_id: sid.to_owned(),
        paths: confirmed.paths.clone(),
        archived: confirmed.archived,
    };
    // A subagent of it written to just now may still be running.
    let Ok(FetchBody::HistoryDeletion { deletion }) = app.fetch(ask(A)) else {
        panic!("no deletion\n{}", live.log());
    };
    assert!(
        deletion.refused.as_deref().unwrap().contains("written to"),
        "{deletion:?}"
    );
    for path in ["subagents/agent-1.jsonl", "subagents", ""] {
        age(projects.join(A).join(path));
    }
    let Ok(FetchBody::HistoryDeletion { deletion }) = app.fetch(ask(A)) else {
        panic!("no deletion");
    };
    assert_eq!(deletion.refused, None);
    assert_eq!(deletion.archived, 0);
    let names: Vec<_> = (deletion.paths.iter())
        .map(|p| {
            Path::new(p)
                .file_name()
                .unwrap()
                .to_str()
                .unwrap()
                .to_owned()
        })
        .collect();
    assert_eq!(names, [format!("{A}.jsonl"), A.to_owned()]);
    // Confirmed on what it no longer does, it isn't deleted.
    let stale = chasm_protocol::HistoryDeletion {
        paths: deletion.paths[..1].to_vec(),
        ..deletion.clone()
    };
    assert!(matches!(
        app.act(delete(A, &stale)),
        ActResult::Rejected { reason: Rejection::CannotDelete { reason } } if reason.contains("changed")
    ));
    assert!(projects.join(format!("{A}.jsonl")).is_file());
    assert_eq!(app.act(delete(A, &deletion)), done(None));
    assert!(trash.path().join(format!("{A}.jsonl")).is_file());
    assert!(
        trash
            .path()
            .join(A)
            .join("subagents/agent-1.jsonl")
            .is_file()
    );
    assert!(!projects.join(format!("{A}.jsonl")).exists());
    let ids = |hits: Vec<HistoryHit>| hits.into_iter().map(|h| h.native_id).collect::<Vec<_>>();
    assert_eq!(ids(search_history(&mut app, "yak", 1)), [B]);
    assert!(matches!(
        app.fetch(FetchReq::HistoryMessages {
            harness: chasm_model::Harness::Claude,
            native_id: A.into(),
            before: None,
            limit: 10,
            until: None
        }),
        Err(chasm_protocol::FetchError::NotFound {})
    ));
    // Done again, as there's nothing left to delete.
    assert_eq!(app.act(delete(A, &deletion)), done(None));

    // Written to just now, it may be running outside Chasm.
    past_claude_session(&live, C, &cwd, 3, "groom the yak");
    search_history(&mut app, "groom", 1);
    let Ok(FetchBody::HistoryDeletion { deletion }) = app.fetch(ask(C)) else {
        panic!("no deletion");
    };
    assert!(
        deletion.refused.as_deref().unwrap().contains("written to"),
        "{deletion:?}"
    );
    assert!(matches!(
        app.act(delete(C, &deletion)),
        ActResult::Rejected {
            reason: Rejection::CannotDelete { .. }
        }
    ));
    assert!(projects.join(format!("{C}.jsonl")).is_file());

    // A chasm session about to resume it holds it.
    let resumed = app.act(Action::NewSession {
        parent: None,
        harness: chasm_model::Harness::Claude,
        cwd: cwd.to_str().unwrap().to_owned(),
        resume: Some(B.to_owned()),
        fork: false,
        ask_approvals: false,
        model: None,
        effort: None,
        mode: None,
        last_picked: false,
    });
    assert!(matches!(resumed, ActResult::Done { .. }), "{resumed:?}");
    let Ok(FetchBody::HistoryDeletion { deletion }) = app.fetch(ask(B)) else {
        panic!("no deletion");
    };
    assert!(
        deletion
            .refused
            .as_deref()
            .unwrap()
            .contains("open in chasm"),
        "{deletion:?}"
    );
    assert!(matches!(
        app.act(delete(B, &deletion)),
        ActResult::Rejected {
            reason: Rejection::CannotDelete { .. }
        }
    ));

    // Restarted, chasmd indexes again and doesn't find it.
    drop(app);
    live.kill9();
    live.start();
    let mut app = App::new(&live);
    search_history(&mut app, "groom", 1);
    let mut found = ids(search_history(&mut app, "yak", 2));
    found.sort();
    assert_eq!(found, [B, C]);
}

/// A past Claude session forked from History starts a session of its
/// own: its first run resumes the session forked at its last reply on the
/// main chain, and the past session isn't taken over by it.
#[test]
fn a_past_claude_session_forks_at_its_last_reply() {
    const FORKED: &str = "9b1e7c2d-0a4f-4c3e-8e21-5d7a3f6b0c19";
    let u = "00000000-0000-4000-8000-000000000003";
    let forked = |line: String| line.replace(SID, FORKED);
    let script = format!(
        "### args --resume {SID} --fork-session --resume-session-at {SID}-a\n>>> {}\n{}\n{}\n{}\n{}\n### eof\n",
        user_line(u, "and then"),
        forked(system_init()),
        forked(replay(u, "and then")),
        forked(assistant("msg_f", "forked")),
        forked(result()),
    );
    let live = Live::with_vars(&[&script], &[HISTORY_TICK]);
    let cwd = project(&live);
    past_claude_session(&live, SID, &cwd, 1, "brush the walrus");
    let mut app = App::new(&live);
    search_history(&mut app, "walrus", 1);
    let fork = |harness| Action::NewSession {
        parent: None,
        harness,
        cwd: cwd.to_str().unwrap().to_owned(),
        resume: Some(SID.to_owned()),
        fork: true,
        ask_approvals: false,
        model: None,
        effort: None,
        mode: None,
        last_picked: false,
    };
    // Pi has no session of that ID to fork, or isn't installed here.
    let refused = app.act(fork(chasm_model::Harness::Pi));
    assert!(
        matches!(&refused, ActResult::Rejected { .. }),
        "{refused:?}"
    );
    let ActResult::Done {
        created: Some(Created::Session { session }),
        ..
    } = app.act(fork(chasm_model::Harness::Claude))
    else {
        panic!("no session\n{}", live.log());
    };
    // A second fork is another session, not the first again.
    let Ok(again) = (match app.act(fork(chasm_model::Harness::Claude)) {
        ActResult::Done {
            created: Some(Created::Session { session }),
            ..
        } => Ok(session),
        other => Err(other),
    }) else {
        panic!("no second fork");
    };
    assert_ne!(again, session);
    assert_eq!(search_history(&mut app, "walrus", 1)[0].session, None);
    assert_eq!(
        app.act(send(session, "and then", SendMode::Queue)),
        done(None)
    );
    let id = session.to_string();
    wait_until("the forked turn to end", || {
        let state = live.live_state(&id);
        state.turn == TurnState::Idle {} && state.last_turn.is_some()
    });
    assert_eq!(
        live.live_state(&id).provider_session.as_deref(),
        Some(FORKED)
    );
}

/// A session forked from a reply shows the conversation up to it, and its
/// first run resumes the source's Claude session forked at that reply's
/// transcript entry; the source keeps its own timeline and Claude session.
#[test]
fn a_fork_continues_from_a_reply_and_leaves_the_source() {
    const FORKED: &str = "9b1e7c2d-0a4f-4c3e-8e21-5d7a3f6b0c18";
    let u = |n: u32| format!("00000000-0000-4000-8000-{n:012}");
    let transcript = format!("$FAKE_CLAUDE_DIR/projects/-p/{SID}.jsonl");
    let entry =
        |uuid: &str| format!(r#"{{"type":"assistant","sessionId":"{SID}","uuid":"{uuid}"}}"#);
    let mut source = String::new();
    for (n, (prompt, reply)) in [("first", "one"), ("second", "two")].iter().enumerate() {
        let n = n as u32 + 1;
        source += &format!(">>> {}\n", user_line(&u(n), prompt));
        if n == 1 {
            source += &format!("{}\n", system_init());
        }
        source += &format!("{}\n", replay(&u(n), prompt));
        source += &format!("### append {transcript} {}\n", entry(&format!("msg_{n}-u")));
        source += &format!("{}\n{}\n", assistant(&format!("msg_{n}"), reply), result());
    }
    source += "### eof\n";
    let forked = |line: String| line.replace(SID, FORKED);
    let fork = format!(
        "### args --resume {SID} --fork-session --resume-session-at msg_1-u\n>>> {}\n{}\n{}\n{}\n{}\n### eof\n",
        user_line(&u(3), "and then"),
        forked(system_init()),
        forked(replay(&u(3), "and then")),
        forked(assistant("msg_f", "forked")),
        forked(result()),
    );
    let live = Live::new(&[&source, &fork]);
    let mut app = App::new(&live);
    let session = new_session(&live, &mut app);
    let source_id = session.to_string();
    for (n, text) in [(1, "first"), (2, "second")] {
        assert_eq!(app.act(send(session, text, SendMode::Queue)), done(None));
        wait_until("the turn to end", || {
            let state = live.live_state(&source_id);
            state.turn == TurnState::Idle {} && state.last_turn.is_some_and(|t| t.n == n)
        });
    }
    let before = live.timeline(&source_id);
    let reply = |items: &[(u64, Item)], text: &str| {
        items
            .iter()
            .find(|(_, i)| matches!(&i.body, ItemBody::AssistantText { text: t, .. } if t == text))
            .map(|(_, i)| i.clone())
            .unwrap()
    };
    let one = reply(&before, "one");
    assert!(matches!(
        &one.body,
        ItemBody::AssistantText { resume_at: Some(at), .. } if at == "msg_1-u"
    ));

    let ActResult::Done {
        created: Some(Created::Session { session: fork }),
        ..
    } = app.act(Action::ForkSession {
        session,
        at: Some(one.id.clone()),
    })
    else {
        panic!("no fork\n{}", live.log());
    };
    let fork_id = fork.to_string();
    // It shows the conversation up to the reply, and nothing after it.
    let shown = live.timeline(&fork_id);
    assert_eq!(user_texts(&shown), ["first"]);
    assert!(
        shown
            .iter()
            .all(|(_, i)| i.id != one.id && i.turn.is_none())
    );
    assert!(matches!(
        shown.last().map(|(_, i)| &i.body),
        Some(ItemBody::Notice {
            notice: chasm_model::Notice::Forked { from, .. }
        }) if *from == session
    ));
    assert!(
        !shown
            .iter()
            .any(|(_, i)| matches!(&i.body, ItemBody::AssistantText { text, .. } if text == "two"))
    );
    assert_eq!(
        live.live_state(&fork_id).first_prompt.as_deref(),
        Some("first (fork)")
    );

    // Its first run forks Claude's session at that reply; the script
    // checks the arguments.
    assert_eq!(app.act(send(fork, "and then", SendMode::Queue)), done(None));
    wait_until("the fork's turn to end", || {
        let state = live.live_state(&fork_id);
        state.turn == TurnState::Idle {} && state.last_turn.is_some()
    });
    assert_eq!(user_texts(&live.timeline(&fork_id)), ["first", "and then"]);
    assert_eq!(
        live.live_state(&fork_id).provider_session.as_deref(),
        Some(FORKED)
    );
    // The source is as it was, and Claude's session stays its own.
    assert_eq!(live.timeline(&source_id), before);
    let owner = |sid: &str| -> String {
        live.env
            .db()
            .query_row(
                "SELECT session_id FROM provider_sessions WHERE provider_session_id = ?1",
                [sid],
                |r| r.get(0),
            )
            .unwrap()
    };
    assert_eq!(owner(SID), source_id);
    assert_eq!(owner(FORKED), fork_id);

    // Only a reply is a place to fork from.
    let prompt = before
        .iter()
        .find(|(_, i)| matches!(&i.body, ItemBody::UserMessage { .. }))
        .map(|(_, i)| i.id.clone())
        .unwrap();
    let refused = app.act(Action::ForkSession {
        session,
        at: Some(prompt),
    });
    assert!(
        matches!(
            &refused,
            ActResult::Rejected {
                reason: Rejection::CannotFork { .. }
            }
        ),
        "{refused:?}"
    );
}

/// A prompt steered into a running turn can be rewound to: Claude goes
/// back to before the turn it joined, and the next prompt carries that turn
/// up to the steer, and nothing before it. Undone, the steer is back.
#[test]
fn a_rewind_to_a_steer_forks_claude_before_its_turn_and_carries_the_turn() {
    let args = format!("### args --resume {SID} --fork-session --resume-session-at msg_1-u\n");
    let live = Live::new(&[&steered_run(&joins(false)), &again_run(&args, STEER_FORK)]);
    let mut app = App::new(&live);
    let (session, steer) = steered(&live, &mut app, 2);
    let id = session.to_string();

    let preview = rewind_preview(&mut app, session, &steer);
    assert_eq!(preview.refused, None, "{preview:?}");
    assert_eq!(preview.prompts, 1, "{preview:?}");
    assert!(preview.joined_turn && !preview.context, "{preview:?}");

    rewind_to(&live, &mut app, session, steer);
    wait_until("the rewind to show", || {
        user_texts(&live.timeline(&id)) == ["before", "start"]
    });
    assert_eq!(draft_text(&live, &id), "steer");
    assert_eq!(app.act(send(session, "again", SendMode::Queue)), done(None));
    let prompt = again_ran(&live, session);
    assert_eq!(
        user_texts(&live.timeline(&id)),
        ["before", "start", "again"]
    );
    assert_eq!(
        live.live_state(&id).provider_session.as_deref(),
        Some(STEER_FORK)
    );
    // The fork has the turn before; the prompt carries the turn the steer
    // joined, up to it.
    assert!(prompt.contains("<earlier-conversation>"), "{prompt}");
    assert!(prompt.contains("partway through a turn"), "{prompt}");
    assert!(prompt.contains("User: start"), "{prompt}");
    assert!(prompt.contains("Assistant: working on start"), "{prompt}");
    assert!(!prompt.contains("User: before"), "{prompt}");
    assert!(!prompt.contains("steered"), "{prompt}");
}

/// A line appending an entry to the transcript of [`SID`], as claude does:
/// a message with `stop` as its stop reason, or a note of a `system` entry.
fn transcript_entry(kind: &str, uuid: &str, parent: &str, stop: Option<&str>) -> String {
    let (kind, subtype) = kind.split_once(':').unwrap_or((kind, ""));
    let mut entry = serde_json::json!({
        "type": kind,
        "sessionId": SID,
        "uuid": uuid,
        "parentUuid": Some(parent).filter(|p| !p.is_empty()),
    });
    if !subtype.is_empty() {
        entry["subtype"] = subtype.into();
    }
    if let Some(stop) = stop {
        entry["message"] = serde_json::json!({ "stop_reason": stop });
    }
    format!("### append $FAKE_CLAUDE_DIR/projects/-p/{SID}.jsonl {entry}\n")
}

/// The first run of a session that gets "before", then "start", and "steer"
/// while "start" works, which goes on as `rest`.
fn steered_run(rest: &str) -> String {
    let u = |n: u32| format!("00000000-0000-4000-8000-{n:012}");
    let mut s = format!(">>> {}\n", user_line(&u(1), "before"));
    s += &format!("{}\n{}\n", system_init(), replay(&u(1), "before"));
    s += &transcript_entry("user", &u(1), "", None);
    s += &transcript_entry("assistant", "msg_1-u", &u(1), Some("end_turn"));
    s += &format!("{}\n{}\n", assistant("msg_1", "did before"), result());
    s += &format!(">>> {}\n", user_line(&u(2), "start"));
    s += &format!("{}\n", replay(&u(2), "start"));
    s += &transcript_entry("user", &u(2), "msg_1-u", None);
    s += &transcript_entry("assistant", "msg_2-u", &u(2), Some("tool_use"));
    s += &format!("{}\n", assistant("msg_2", "working on start"));
    s += &format!(">>> {}\n", user_line(&u(3), "steer"));
    s + rest + "### eof\n"
}

/// What [`steered_run`] goes on with where the steer joins the turn.
fn joins(compacted: bool) -> String {
    let steer = "00000000-0000-4000-8000-000000000003";
    let mut s = format!("{}\n", replay(steer, "steer"));
    s += &transcript_entry("user", steer, "msg_2-u", None);
    let mut parent = steer;
    if compacted {
        s += &transcript_entry("system:compact_boundary", "b-u", "", None);
        parent = "b-u";
    }
    s += &transcript_entry("assistant", "msg_3-u", parent, Some("end_turn"));
    s + &format!("{}\n{}\n", assistant("msg_3", "steered"), result())
}

/// A run that takes prompt "again" after `args`, in session `sid`.
fn again_run(args: &str, sid: &str) -> String {
    let u = "00000000-0000-4000-8000-000000000004";
    let of = |line: String| line.replace(SID, sid);
    format!(
        "{args}### prompt {u}\n{}\n{}\n{}\n{}\n### eof\n",
        of(system_init()),
        of(replay(u, "again")),
        of(assistant("msg_4", "again done")),
        of(result()),
    )
}

/// A session whose first run was a [`steered_run`], idle again after
/// `turns` turns, and its prompt "steer".
fn steered(live: &Live, app: &mut App, turns: u32) -> (SessionId, chasm_model::ItemId) {
    let session = new_session(live, app);
    let id = session.to_string();
    let idle_after = |n: u32| {
        let state = live.live_state(&id);
        state.turn == TurnState::Idle {} && state.last_turn.is_some_and(|t| t.n == n)
    };
    assert_eq!(
        app.act(send(session, "before", SendMode::Queue)),
        done(None)
    );
    wait_until("the first turn to end", || idle_after(1));
    assert_eq!(app.act(send(session, "start", SendMode::Queue)), done(None));
    wait_until("the second turn to work", || {
        says(&live.timeline(&id), "working on start")
    });
    assert_eq!(app.act(send(session, "steer", SendMode::Steer)), done(None));
    wait_until("the agent to be idle", || idle_after(turns));
    let steer = live
        .timeline(&id)
        .into_iter()
        .find(|(_, i)| matches!(&i.body, ItemBody::UserMessage { text, .. } if text == "steer"))
        .map(|(_, i)| i.id)
        .unwrap();
    (session, steer)
}

/// Whether the agent said `reply`.
fn says(items: &[(u64, Item)], reply: &str) -> bool {
    items
        .iter()
        .any(|(_, i)| matches!(&i.body, ItemBody::AssistantText { text, .. } if text == reply))
}

/// Rewinds `session` to `to` and waits for its run to end.
fn rewind_to(
    live: &Live,
    app: &mut App,
    session: SessionId,
    to: chasm_model::ItemId,
) -> chasm_model::ActionId {
    let rewind = chasm_client::new_action_id();
    let action = Action::Rewind {
        session,
        to,
        files: false,
    };
    assert_eq!(app.act_as(rewind, action), done(None));
    wait_until("the rewound run to end", || {
        let db = live.env.db();
        let stopping: bool = db
            .query_row(
                "SELECT EXISTS (SELECT 1 FROM stop_intents WHERE session_id = ?1 \
                 AND completed_ms IS NULL)",
                [session.to_string()],
                |r| r.get(0),
            )
            .unwrap();
        !stopping
            && matches!(
                live.live_state(&session.to_string()).run,
                chasm_model::RunState::Ended { .. }
            )
    });
    rewind
}

/// Waits for "again" to have run its turn; the line the agent got for it.
fn again_ran(live: &Live, session: SessionId) -> String {
    let id = session.to_string();
    wait_until("the next turn to end", || {
        says(&live.timeline(&id), "again done") && live.live_state(&id).turn == TurnState::Idle {}
    });
    accepted(live, &id, "2")
        .into_iter()
        .map(|(_, payload)| String::from_utf8(payload).unwrap())
        .find(|p| p.contains("again"))
        .unwrap()
}

/// The arguments claude's second run started with.
fn second_args(live: &Live) -> String {
    let record: serde_json::Value =
        serde_json::from_slice(&fs::read(live.fake.path().join("record-1")).unwrap()).unwrap();
    record["args"].to_string()
}

fn rewind_preview(
    app: &mut App,
    session: SessionId,
    to: &chasm_model::ItemId,
) -> chasm_protocol::RewindPreview {
    match app.fetch(FetchReq::RewindPreview {
        session,
        to: to.clone(),
    }) {
        Ok(FetchBody::RewindPreview { preview }) => preview,
        other => panic!("{other:?}"),
    }
}

/// Leaves "again" queued in `session` with its resume blocked, as a rewind
/// to before a compaction used to; returns the prompt.
fn block_queued(live: &Live, session: SessionId) -> chasm_model::ActionId {
    let prompt = chasm_client::new_action_id();
    let id = session.to_string();
    let db = live.env.db();
    db.execute(
        "INSERT INTO prompts (action_id, session_id, text, mode, status, queued_at) \
         VALUES (?1, ?2, 'again', 'queue', 'queued', 1)",
        [&prompt.to_string(), &id],
    )
    .unwrap();
    db.execute(
        "INSERT INTO resume_attempts (session_id, from_run, check_result, detail, created_at) \
         VALUES (?1, '1', 'unavailable', 'it was compacted', 1)",
        [&id],
    )
    .unwrap();
    prompt
}

const STEER_FORK: &str = "9b1e7c2d-0a4f-4c3e-8e21-5d7a3f6b0c18";

/// A prompt sent while the agent wrote its last reply starts the next turn,
/// though chasm sent it into the one running: a rewind goes back to right
/// before it, past a compaction in the turn before, with that turn's reply
/// kept and nothing to carry.
#[test]
fn a_rewind_to_a_prompt_sent_as_a_turn_ended_keeps_that_turn() {
    let steer = "00000000-0000-4000-8000-000000000003";
    let mut rest = transcript_entry("system:compact_boundary", "b-u", "", None);
    rest += &transcript_entry("assistant", "msg_3-u", "b-u", Some("end_turn"));
    rest += &transcript_entry("system:stop_hook_summary", "hook-u", "msg_3-u", None);
    rest += &format!("{}\n{}\n", assistant("msg_3", "start is done"), result());
    rest += &format!("{}\n{}\n", system_init(), replay(steer, "steer"));
    rest += &transcript_entry("user", steer, "hook-u", None);
    rest += &transcript_entry("assistant", "msg_5-u", steer, Some("end_turn"));
    rest += &format!("{}\n{}\n", assistant("msg_5", "steered"), result());
    let fork = again_run(
        &format!("### args --resume {SID} --fork-session --resume-session-at hook-u\n"),
        STEER_FORK,
    );
    let live = Live::new(&[&steered_run(&rest), &fork]);
    let mut app = App::new(&live);
    let (session, steer) = steered(&live, &mut app, 3);
    let id = session.to_string();
    let preview = rewind_preview(&mut app, session, &steer);
    assert_eq!((preview.refused.as_deref(), preview.prompts), (None, 1));
    assert!(!preview.joined_turn && !preview.context, "{preview:?}");

    rewind_to(&live, &mut app, session, steer);
    let shown = live.timeline(&id);
    assert_eq!(user_texts(&shown), ["before", "start"]);
    assert!(says(&shown, "start is done"), "{shown:?}");
    assert!(!says(&shown, "steered"), "{shown:?}");
    assert_eq!(draft_text(&live, &id), "steer");

    assert_eq!(app.act(send(session, "again", SendMode::Queue)), done(None));
    let prompt = again_ran(&live, session);
    assert!(!prompt.contains("<earlier-conversation>"), "{prompt}");
}

/// Claude can't go back to before a compaction, so a rewind to a steer into
/// a turn compacted since starts it afresh, as its preview says, and the
/// next prompt carries all of the conversation kept.
#[test]
fn a_rewind_to_before_a_compaction_starts_claude_afresh() {
    let live = Live::new(&[&steered_run(&joins(true)), &again_run("", STEER_FORK)]);
    let mut app = App::new(&live);
    let (session, steer) = steered(&live, &mut app, 2);
    let preview = rewind_preview(&mut app, session, &steer);
    assert_eq!(preview.refused, None);
    assert!(preview.context && !preview.joined_turn, "{preview:?}");

    rewind_to(&live, &mut app, session, steer);
    assert_eq!(app.act(send(session, "again", SendMode::Queue)), done(None));
    let prompt = again_ran(&live, session);
    assert!(!second_args(&live).contains("--resume"));
    for kept in ["starting it afresh", "User: before", "User: start"] {
        assert!(prompt.contains(kept), "{kept}: {prompt}");
    }
    assert!(!prompt.contains("steered"), "{prompt}");
    assert_eq!(
        live.live_state(&session.to_string())
            .provider_session
            .as_deref(),
        Some(STEER_FORK)
    );
}

/// What a chat used keeps the turns a rewind took back, and is the same
/// after chasmd is killed, with the timeline projected again and the chat
/// resumed.
#[test]
fn what_a_chat_used_outlasts_a_rewind_a_restart_and_a_resume() {
    // Claude reports its running total, which the resumed run goes on from.
    let mut turns = 0;
    let mut reporting = |script: String| -> String {
        (script.split_inclusive('\n'))
            .map(|line| {
                if !line.starts_with(r#"{"type":"result""#) {
                    return line.to_owned();
                }
                turns += 1;
                let mut line: serde_json::Value = serde_json::from_str(line).unwrap();
                line["usage"] = serde_json::json!({"input_tokens": 100, "output_tokens": 10});
                line["total_cost_usd"] = turns.into();
                line["modelUsage"] = serde_json::json!({"m": {
                    "inputTokens": 100 * turns, "outputTokens": 10 * turns, "costUSD": turns}});
                format!("{line}\n")
            })
            .collect()
    };
    let first = reporting(steered_run(&joins(false)));
    let second = reporting(again_run("", STEER_FORK));
    let mut live = Live::new(&[&first, &second]);
    let mut app = App::new(&live);
    let (session, steer) = steered(&live, &mut app, 2);
    let used = |app: &mut App, turns: u64| {
        let handle = app.subscribe(Topic::Live { session });
        app.wait("the chat's usage", |app| {
            app.live(handle)
                .and_then(|l| l.usage.clone())
                .is_some_and(|u| {
                    (u.input, u.output, u.cost_usd) == (100 * turns, 10 * turns, Some(turns as f64))
                })
        });
    };
    used(&mut app, 2);
    rewind_to(&live, &mut app, session, steer);
    used(&mut app, 2);

    drop(app);
    live.kill9();
    for name in ["cache.sqlite", "cache.sqlite-wal", "cache.sqlite-shm"] {
        let _ = fs::remove_file(live.env.paths.data_dir.join(name));
    }
    live.start();
    let mut app = App::new(&live);
    used(&mut app, 2);
    assert_eq!(app.act(send(session, "again", SendMode::Queue)), done(None));
    again_ran(&live, session);
    used(&mut app, 3);
}

/// A chat rewound to a point Claude has compacted away since, its prompt
/// left queued by a blocked resume, goes on with Send now: Claude starts
/// afresh with the conversation kept, and the notice says so.
#[test]
fn a_chat_stuck_after_a_rewind_goes_on_afresh() {
    let live = Live::new(&[&steered_run(&joins(false)), &again_run("", STEER_FORK)]);
    let mut app = App::new(&live);
    let (session, steer) = steered(&live, &mut app, 2);
    let id = session.to_string();
    let preview = rewind_preview(&mut app, session, &steer);
    assert!(preview.joined_turn && !preview.context, "{preview:?}");
    rewind_to(&live, &mut app, session, steer);

    let jsonl = live.fake.path().join(format!("projects/-p/{SID}.jsonl"));
    let mut transcript = fs::read_to_string(&jsonl).unwrap();
    transcript += "{\"type\":\"system\",\"subtype\":\"compact_boundary\",\"uuid\":\"b-u\",\"parentUuid\":null}\n";
    fs::write(&jsonl, transcript).unwrap();
    let prompt = block_queued(&live, session);
    assert_eq!(
        app.act(Action::SendQueuedNow { session, prompt }),
        done(None)
    );
    let prompt = again_ran(&live, session);
    assert!(!second_args(&live).contains("--resume"));
    // All of it, not only the turn the steer joined.
    assert!(prompt.contains("User: before"), "{prompt}");
    assert!(prompt.contains("User: start"), "{prompt}");
    assert_eq!(
        user_texts(&live.timeline(&id)),
        ["before", "start", "again"]
    );
}

/// A rewind whose next prompt couldn't be sent is undone with that prompt
/// still queued: it stays there, the chat says why, and Send now sends it
/// to the whole conversation. One about to go holds the undo off, which
/// says so.
#[test]
fn a_rewind_is_undone_with_a_blocked_prompt_queued() {
    let resumed = again_run(&format!("### args --resume {SID}\n"), SID);
    let live = Live::new(&[&steered_run(&joins(false)), &resumed]);
    let mut app = App::new(&live);
    let (session, steer) = steered(&live, &mut app, 2);
    let id = session.to_string();
    let rewind = rewind_to(&live, &mut app, session, steer);
    let prompt = block_queued(&live, session);

    let mark = |run: Option<&str>| {
        live.env
            .db()
            .execute(
                "UPDATE prompts SET resume_from = ?1 WHERE action_id = ?2",
                rusqlite::params![run, prompt.to_string()],
            )
            .unwrap();
    };
    mark(Some("0"));
    let refused = app.act(Action::UndoRewind { session, rewind });
    assert!(
        matches!(
            &refused,
            ActResult::Rejected { reason: Rejection::CannotRewind { reason } }
                if reason.contains("a queued prompt is about to go")
        ),
        "{refused:?}"
    );
    mark(None);

    let handle = app.subscribe(Topic::Live { session });
    assert_eq!(app.act(Action::UndoRewind { session, rewind }), done(None));
    wait_until("the undo to show", || {
        user_texts(&live.timeline(&id)) == ["before", "start", "steer"]
    });
    assert_eq!(draft_text(&live, &id), "");
    app.wait("why the prompt waits", |app| {
        app.live(handle).is_some_and(|l| {
            l.queued.len() == 1
                && (l.resume_blocked.as_deref()).is_some_and(|w| w.contains("rewind was undone"))
        })
    });
    assert_eq!(
        app.act(Action::SendQueuedNow { session, prompt }),
        done(None)
    );
    let prompt = again_ran(&live, session);
    assert!(!prompt.contains("<earlier-conversation>"), "{prompt}");
}

/// The script of a run playing turns `prompts`, numbered from `first`,
/// each writing `file` and appending to the transcript as claude does.
fn rewind_turns(sid: &str, prompts: &[&str], first: u32, file: &Path, parent: &str) -> String {
    let u = |n: u32| format!("00000000-0000-4000-8000-{n:012}");
    let transcript = format!("$FAKE_CLAUDE_DIR/projects/-p/{sid}.jsonl");
    let mut s = String::new();
    let mut parent = parent.to_owned();
    for (i, prompt) in prompts.iter().enumerate() {
        let n = first + i as u32;
        let with = |line: String| line.replace(SID, sid);
        s += &format!(">>> {}\n", user_line(&u(n), prompt));
        if i == 0 {
            s += &format!("{}\n", with(system_init()));
        }
        s += &format!("{}\n", with(replay(&u(n), prompt)));
        let parent_json = match parent.as_str() {
            "" => "null".to_owned(),
            p => format!("\"{p}\""),
        };
        s += &format!(
            "### append {transcript} {{\"type\":\"user\",\"sessionId\":\"{sid}\",\"uuid\":\"{}\",\"parentUuid\":{parent_json}}}\n",
            u(n)
        );
        s += &format!(
            "### append {transcript} {{\"type\":\"assistant\",\"sessionId\":\"{sid}\",\"uuid\":\"msg_{n}-u\",\"parentUuid\":\"{}\"}}\n",
            u(n)
        );
        s += &format!("### write {} \"{prompt}\"\n", file.display());
        s += &format!(
            "{}\n{}\n",
            with(assistant(&format!("msg_{n}"), &format!("did {prompt}"))),
            with(result())
        );
        parent = format!("msg_{n}-u");
    }
    s + "### eof\n"
}

fn draft_text(live: &Live, session: &str) -> String {
    live.env
        .db()
        .query_row(
            "SELECT text FROM drafts WHERE session_id = ?1",
            [session],
            |r| r.get(0),
        )
        .unwrap_or_default()
}

fn rewound(items: &[(u64, Item)]) -> Vec<(String, chasm_model::RewoundFiles)> {
    items
        .iter()
        .filter_map(|(_, i)| match &i.body {
            ItemBody::Notice {
                notice: chasm_model::Notice::Rewound { prompt, files, .. },
            } => Some((prompt.clone(), files.clone())),
            _ => None,
        })
        .collect()
}

fn git(dir: &Path, args: &[&str]) {
    let ok = std::process::Command::new("git")
        .current_dir(dir)
        .args(["-c", "user.name=t", "-c", "user.email=t@t"])
        .args(args)
        .status()
        .unwrap()
        .success();
    assert!(ok, "git {args:?}");
}

/// A file's patch is read from one diff of its scope, and follows the file
/// as it changes: a patch asked after an edit shows the edit, whichever
/// file of the scope was read before it.
#[test]
fn a_scopes_patches_follow_the_files_as_they_change() {
    let home = tempfile::tempdir().unwrap();
    let cwd = home.path().join("proj");
    fs::create_dir(&cwd).unwrap();
    let cwd = cwd.canonicalize().unwrap();
    git(&cwd, &["init", "-q"]);
    let file = cwd.join("notes.txt");
    fs::write(&file, "before\n").unwrap();
    fs::write(cwd.join("a.txt"), "a\n").unwrap();
    fs::write(cwd.join("b.txt"), "b\n").unwrap();
    git(&cwd, &["add", "-A"]);
    git(&cwd, &["commit", "-q", "-m", "base"]);
    let script = rewind_turns(SID, &["first"], 1, &file, "");
    let live = Live::new(&[&script]);
    let mut app = App::new(&live);
    let ActResult::Done {
        created: Some(Created::Session { .. }),
        ..
    } = app.act(Action::NewSession {
        parent: None,
        harness: chasm_model::Harness::Claude,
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
    let mut project = None;
    wait_until("the project to register", || {
        project = live
            .env
            .db()
            .query_row("SELECT project_id FROM projects", [], |r| {
                r.get::<_, String>(0)
            })
            .ok();
        project.is_some()
    });
    let worktree = chasm_protocol::WorktreeRef {
        project: chasm_protocol::ProjectId(project.unwrap()),
        path: cwd.to_str().unwrap().to_owned(),
    };
    let lines_of = |app: &mut App, path: &str| -> Vec<String> {
        let Ok(FetchBody::ChangedFile { patch }) = app.fetch(FetchReq::ChangedFile {
            worktree: worktree.clone(),
            scope: chasm_protocol::ChangeScope::Uncommitted {},
            path: path.into(),
            old_path: None,
            ignore_whitespace: false,
        }) else {
            panic!("no patch");
        };
        match patch {
            chasm_protocol::FilePatch::Hunks { hunks, .. } => {
                hunks.into_iter().flat_map(|h| h.lines).collect()
            }
            other => vec![format!("{other:?}")],
        }
    };
    fs::write(cwd.join("a.txt"), "a1\n").unwrap();
    fs::write(cwd.join("b.txt"), "b1\n").unwrap();
    fs::write(cwd.join("fresh.txt"), "fresh\n").unwrap();
    // The first read takes the scope's diff; the others are cut from it.
    wait_until("a's edit to show", || {
        lines_of(&mut app, "a.txt") == ["-a", "+a1"]
    });
    assert_eq!(lines_of(&mut app, "b.txt"), ["-b", "+b1"]);
    assert_eq!(lines_of(&mut app, "fresh.txt"), ["+fresh"]);
    assert_eq!(lines_of(&mut app, "a.txt"), ["-a", "+a1"]);

    // An edit after they were read shows in the file asked next, and in
    // the one read before.
    fs::write(cwd.join("b.txt"), "b2\n").unwrap();
    wait_until("b's second edit to show", || {
        lines_of(&mut app, "b.txt") == ["-b", "+b2"]
    });
    assert_eq!(lines_of(&mut app, "a.txt"), ["-a", "+a1"]);
    fs::write(cwd.join("a.txt"), "a2\n").unwrap();
    wait_until("a's second edit to show", || {
        lines_of(&mut app, "a.txt") == ["-a", "+a2"]
    });
    // So does a file made after the scope was read.
    fs::write(cwd.join("later.txt"), "later\n").unwrap();
    wait_until("the new file to show", || {
        lines_of(&mut app, "later.txt") == ["+later"]
    });
    // And a commit, which empties the scope.
    git(&cwd, &["add", "-A"]);
    git(&cwd, &["commit", "-q", "-m", "all"]);
    wait_until("the commit to empty a's patch", || {
        lines_of(&mut app, "a.txt")
            .iter()
            .all(|l| l.contains("Unchanged"))
    });
}

/// A turn another began after keeps the files and patches it had, however
/// the files change later and however often it is asked, while the latest
/// turn, whose end is the files now, follows them.
#[test]
fn an_ended_turn_keeps_its_diff_and_the_running_one_follows_the_files() {
    let home = tempfile::tempdir().unwrap();
    let cwd = home.path().join("proj");
    fs::create_dir(&cwd).unwrap();
    let cwd = cwd.canonicalize().unwrap();
    git(&cwd, &["init", "-q"]);
    let file = cwd.join("notes.txt");
    fs::write(&file, "before\n").unwrap();
    fs::write(cwd.join("a.txt"), "a\n").unwrap();
    git(&cwd, &["add", "-A"]);
    git(&cwd, &["commit", "-q", "-m", "base"]);
    let script = rewind_turns(SID, &["first", "second", "third"], 1, &file, "");
    let live = Live::new(&[&script]);
    let mut app = App::new(&live);
    let ActResult::Done {
        created: Some(Created::Session { session }),
        ..
    } = app.act(Action::NewSession {
        parent: None,
        harness: chasm_model::Harness::Claude,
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
    let id = session.to_string();
    for (n, text) in [(1, "first"), (2, "second"), (3, "third")] {
        assert_eq!(app.act(send(session, text, SendMode::Queue)), done(None));
        wait_until("the turn to end", || {
            let state = live.live_state(&id);
            state.turn == TurnState::Idle {} && state.last_turn.is_some_and(|t| t.n == n)
        });
        // What the turn left, which the next one's checkpoint finds.
        fs::write(cwd.join("a.txt"), format!("a after {n}\n")).unwrap();
    }
    // Every prompt started a turn as it went out. A checkpoint of a prompt
    // readied and never sent, as one that went ahead of it may leave, ends
    // no turn.
    {
        let db = live.env.db();
        let started: Vec<i64> = db
            .prepare("SELECT started FROM turn_checkpoints WHERE session_id = ?1")
            .unwrap()
            .query_map([&id], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(started, [1, 1, 1]);
        // This test writes `a after {n}` after each turn ends (simulating
        // turns without an end-of-turn checkpoint, which fall back to the
        // next prompt's checkpoint or live files). Mark end checkpoints
        // skipped so an in-flight end capture cannot race with this setup.
        db.execute(
            "UPDATE turn_checkpoints SET end_status = 'skipped', end_top = NULL \
             WHERE session_id = ?1",
            [&id],
        )
        .unwrap();
        db.execute(
            "INSERT INTO turn_checkpoints (session_id, action_id, status, top, created_at) \
             SELECT session_id, 'readied', 'ready', top, created_at + 1 FROM turn_checkpoints \
             WHERE session_id = ?1 ORDER BY created_at LIMIT 1",
            [&id],
        )
        .unwrap();
    }
    let mut project = None;
    wait_until("the project to register", || {
        project = live
            .env
            .db()
            .query_row("SELECT project_id FROM projects", [], |r| {
                r.get::<_, String>(0)
            })
            .ok();
        project.is_some()
    });
    let worktree = chasm_protocol::WorktreeRef {
        project: chasm_protocol::ProjectId(project.unwrap()),
        path: cwd.to_str().unwrap().to_owned(),
    };
    let list = |app: &mut App, scope: chasm_protocol::ChangeScope| {
        let Ok(FetchBody::Changes { changes }) = app.fetch(FetchReq::Changes {
            worktree: worktree.clone(),
            scope,
            turns_of: Some(session),
            ignore_whitespace: false,
        }) else {
            panic!("no changes");
        };
        changes
    };
    let patch_a = |app: &mut App, scope: chasm_protocol::ChangeScope| -> Vec<String> {
        let Ok(FetchBody::ChangedFile { patch }) = app.fetch(FetchReq::ChangedFile {
            worktree: worktree.clone(),
            scope,
            path: "a.txt".into(),
            old_path: None,
            ignore_whitespace: false,
        }) else {
            panic!("no patch");
        };
        match patch {
            chasm_protocol::FilePatch::Hunks { hunks, .. } => {
                hunks.into_iter().flat_map(|h| h.lines).collect()
            }
            other => vec![format!("{other:?}")],
        }
    };
    let turns = list(&mut app, chasm_protocol::ChangeScope::Uncommitted {}).turns;
    let titles: Vec<_> = turns.iter().map(|t| t.title.as_str()).collect();
    assert_eq!(titles, ["third", "second", "first"]);
    let turn = |n: usize| chasm_protocol::ChangeScope::Turn {
        session,
        prompt: turns[n].prompt,
    };
    // Latest first: 0 is the third turn, 2 the first.
    let (latest, first) = (turn(0), turn(2));
    assert_eq!(patch_a(&mut app, first.clone()), ["-a", "+a after 1"]);
    assert_eq!(patch_a(&mut app, turn(1)), ["-a after 1", "+a after 2"]);
    // The latest turn goes on to the files now.
    wait_until("the latest turn to show its edit", || {
        patch_a(&mut app, latest.clone()) == ["-a after 2", "+a after 3"]
    });
    fs::write(cwd.join("a.txt"), "a changed again\n").unwrap();
    fs::write(cwd.join("b.txt"), "b\n").unwrap();
    wait_until("the latest turn to follow the files", || {
        patch_a(&mut app, latest.clone()) == ["-a after 2", "+a changed again"]
    });
    let listed = list(&mut app, latest.clone());
    assert!(listed.live);
    let files: Vec<_> = listed.files.into_iter().map(|f| f.path).collect();
    assert!(files.contains(&"b.txt".to_owned()), "{files:?}");
    // The turns before it are as they were, listed and patched, though
    // the files they ran from changed since.
    for _ in 0..2 {
        assert_eq!(patch_a(&mut app, first.clone()), ["-a", "+a after 1"]);
        assert_eq!(patch_a(&mut app, turn(1)), ["-a after 1", "+a after 2"]);
        let listed: Vec<_> = list(&mut app, first.clone())
            .files
            .into_iter()
            .map(|f| f.path)
            .collect();
        assert_eq!(listed, ["a.txt", "notes.txt"]);
        let listed = list(&mut app, turn(1));
        assert!(!listed.live);
        assert!(!listed.files.iter().any(|f| f.path == "b.txt"));
    }
}

/// A session rewound to its second prompt shows the conversation before
/// it, its files as they were then and the prompt in the draft; its next
/// run forks Claude's session at the entry before the prompt. A rewind
/// taken back before that shows everything again.
#[test]
fn a_rewind_goes_back_to_before_a_prompt_and_can_be_undone() {
    const FORKED: &str = "9b1e7c2d-0a4f-4c3e-8e21-5d7a3f6b0c18";
    let home = tempfile::tempdir().unwrap();
    let cwd = home.path().join("proj");
    fs::create_dir(&cwd).unwrap();
    let cwd = cwd.canonicalize().unwrap();
    git(&cwd, &["init", "-q"]);
    let file = cwd.join("notes.txt");
    fs::write(&file, "before").unwrap();
    let first = rewind_turns(SID, &["first", "second", "third"], 1, &file, "");
    let undone = rewind_turns(SID, &["fourth"], 4, &file, "msg_3-u");
    let fork = format!(
        "### args --resume {SID} --fork-session --resume-session-at msg_1-u\n{}",
        rewind_turns(FORKED, &["again"], 5, &file, "msg_1-u")
    );
    let mut live = Live::new(&[&first, &undone, &fork]);
    let mut app = App::new(&live);
    let ActResult::Done {
        created: Some(Created::Session { session }),
        ..
    } = app.act(Action::NewSession {
        parent: None,
        harness: chasm_model::Harness::Claude,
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
    let id = session.to_string();
    let turns = |live: &Live, n: u32| {
        let state = live.live_state(&id);
        state.turn == TurnState::Idle {} && state.last_turn.is_some_and(|t| t.n == n)
    };
    // A steer sent while the agent is idle starts a turn, so the session
    // can be rewound to before it like any queued prompt.
    for (n, text, mode) in [
        (1, "first", SendMode::Queue),
        (2, "second", SendMode::Steer),
        (3, "third", SendMode::Queue),
    ] {
        assert_eq!(app.act(send(session, text, mode)), done(None));
        wait_until("the turn to end", || turns(&live, n));
    }
    assert_eq!(fs::read_to_string(&file).unwrap(), "third");
    let tail = app.subscribe(Topic::Timeline {
        session,
        scope: chasm_model::ScopeId::Main {},
        tail: 100,
    });
    let prompts = |app: &App| {
        app.rows(tail).map_or(0, |rows| {
            rows.iter()
                .filter(|i| matches!(i.body, ItemBody::UserMessage { .. }))
                .count()
        })
    };
    app.wait("the timeline", |app| prompts(app) == 3);
    let second = live
        .timeline(&id)
        .into_iter()
        .find(|(_, i)| matches!(&i.body, ItemBody::UserMessage { text, .. } if text == "second"))
        .map(|(_, i)| i.id)
        .unwrap();

    let Ok(FetchBody::RewindPreview { preview }) = app.fetch(FetchReq::RewindPreview {
        session,
        to: second.clone(),
    }) else {
        panic!("no preview");
    };
    assert_eq!(preview.prompts, 2, "{preview:?}");
    assert_eq!(preview.refused, None);
    // Claude goes on in its own session as it was before the prompt.
    assert!(!preview.context, "{preview:?}");
    assert!(
        matches!(
            &preview.files,
            chasm_protocol::RewindFiles::Available { paths, sharing, .. }
                if paths == &[('M', "notes.txt".to_owned())] && sharing.is_empty()
        ),
        "{preview:?}"
    );

    // A session there without a prompt yet is named, not shown by its ID.
    let ActResult::Done {
        created: Some(Created::Session { session: twin }),
        ..
    } = app.act(Action::NewSession {
        parent: None,
        harness: chasm_model::Harness::Claude,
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
        panic!("no second session\n{}", live.log());
    };
    let Ok(FetchBody::RewindPreview { preview }) = app.fetch(FetchReq::RewindPreview {
        session,
        to: second.clone(),
    }) else {
        panic!("no preview");
    };
    assert!(
        matches!(
            &preview.files,
            chasm_protocol::RewindFiles::Available { sharing, .. }
                if sharing == &[chasm_model::UNTITLED.to_owned()]
        ),
        "{preview:?}"
    );
    // Archived and quiet, it isn't in the way of the rest.
    let archived = app.act(Action::Archive {
        session: twin,
        force: false,
    });
    assert!(matches!(archived, ActResult::Done { .. }), "{archived:?}");

    let rewind = chasm_client::new_action_id();
    assert_eq!(
        app.act_as(
            rewind,
            Action::Rewind {
                session,
                to: second.clone(),
                files: true,
            }
        ),
        done(None)
    );
    // Files back as they were before the second prompt, the prompt in the
    // draft, and the timeline cut there, together once the files went.
    wait_until("the rewind to show", || {
        !rewound(&live.timeline(&id)).is_empty()
    });
    assert_eq!(fs::read_to_string(&file).unwrap(), "first");
    assert_eq!(draft_text(&live, &id), "second");
    let shown = live.timeline(&id);
    assert_eq!(user_texts(&shown), ["first"]);
    assert_eq!(
        rewound(&shown),
        [(
            "second".to_owned(),
            chasm_model::RewoundFiles::Restored { paths: 1 }
        )]
    );
    // A subscriber is reset to it.
    app.wait("the reset timeline", |app| prompts(app) == 1);

    // Undone: the files and the whole conversation are back.
    assert_eq!(app.act(Action::UndoRewind { session, rewind }), done(None));
    assert_eq!(fs::read_to_string(&file).unwrap(), "third");
    // The prompt the rewind put into the draft leaves it again.
    assert_eq!(draft_text(&live, &id), "");
    wait_until("the undo to show", || {
        user_texts(&live.timeline(&id)).len() == 3
    });
    assert!(rewound(&live.timeline(&id)).is_empty());
    // A resumed run continues Claude's session where it was.
    let mut sent = app.act(send(session, "fourth", SendMode::Queue));
    while sent == rejected(Rejection::StopPending {}) {
        std::thread::sleep(Duration::from_millis(50));
        sent = app.act(send(session, "fourth", SendMode::Queue));
    }
    assert_eq!(sent, done(None));
    wait_until("the fourth turn to end", || turns(&live, 1));
    assert_eq!(
        user_texts(&live.timeline(&id)),
        ["first", "second", "third", "fourth"]
    );
    // An undo once a prompt was sent since is too late.
    assert_eq!(
        app.act(Action::UndoRewind { session, rewind }),
        rejected(Rejection::NotFound {})
    );

    // Rewound again, without the files: the next run forks Claude's
    // session at the entry before the prompt; the script checks it.
    let second = live
        .timeline(&id)
        .into_iter()
        .find(|(_, i)| matches!(&i.body, ItemBody::UserMessage { text, .. } if text == "second"))
        .map(|(_, i)| i.id)
        .unwrap();
    let rewind = chasm_client::new_action_id();
    assert_eq!(
        app.act_as(
            rewind,
            Action::Rewind {
                session,
                to: second,
                files: false,
            }
        ),
        done(None)
    );
    assert_eq!(fs::read_to_string(&file).unwrap(), "fourth");
    wait_until("the rewind to show", || {
        user_texts(&live.timeline(&id)) == ["first"]
    });
    // Sent once the rewind's stop of the run lands, as the app retries.
    let mut sent = app.act(send(session, "again", SendMode::Queue));
    while sent == rejected(Rejection::StopPending {}) {
        std::thread::sleep(Duration::from_millis(50));
        sent = app.act(send(session, "again", SendMode::Queue));
    }
    assert_eq!(sent, done(None));
    wait_until("the forked turn to end", || {
        user_texts(&live.timeline(&id)) == ["first", "again"]
            && live.live_state(&id).turn == TurnState::Idle {}
    });
    assert_eq!(
        live.live_state(&id).provider_session.as_deref(),
        Some(FORKED)
    );
    assert_eq!(
        rewound(&live.timeline(&id)),
        [("second".to_owned(), chasm_model::RewoundFiles::Kept {})]
    );
    // Too late to undo now.
    assert_eq!(
        app.act(Action::UndoRewind { session, rewind }),
        rejected(Rejection::CannotRewind {
            reason: "the rewind can't be undone: a prompt was sent since".into()
        })
    );

    // Once it can't be undone, retention deletes the checkpoints of the
    // prompts it discarded; those of the prompts kept stay. The undone
    // rewind's undo ref went with its undo.
    let refs = || {
        let out = std::process::Command::new("git")
            .current_dir(&cwd)
            .args([
                "for-each-ref",
                "--format=%(refname)",
                "refs/chasm/checkpoints/",
            ])
            .output()
            .unwrap();
        String::from_utf8(out.stdout).unwrap()
    };
    let prompt_actions = |texts: &[&str]| -> Vec<String> {
        let db = live.env.db();
        texts
            .iter()
            .map(|t| {
                db.query_row(
                    "SELECT action_id FROM prompts WHERE session_id = ?1 AND text = ?2",
                    [&id, *t],
                    |r| r.get(0),
                )
                .unwrap()
            })
            .collect()
    };
    let before = refs();
    let before_start: Vec<&str> = before.lines().filter(|l| !l.contains("/end-")).collect();
    assert!(!before.contains("/undo-"), "{before}");
    assert_eq!(before_start.len(), 5, "{before}");
    match live.ctl(chasm_client::ctl::Request::Prune) {
        chasm_client::ctl::Response::Pruned(p) => assert!(p.checkpoints >= 2, "{p:?}"),
        other => panic!("{other:?}"),
    }
    // The first prompt discarded stays: the turn before it ends there.
    let after = refs();
    for kept in prompt_actions(&["first", "second", "again"]) {
        assert!(after.contains(&kept), "{after}");
    }
    let after_start: Vec<&str> = after.lines().filter(|l| !l.contains("/end-")).collect();
    assert_eq!(after_start.len(), 3, "{after}");

    // So the turn kept before the cut shows its own edit, not the edits
    // the discarded turns left in the files.
    let project: String = live
        .env
        .db()
        .query_row("SELECT project_id FROM projects", [], |r| r.get(0))
        .unwrap();
    let worktree = chasm_protocol::WorktreeRef {
        project: chasm_protocol::ProjectId(project),
        path: cwd.to_str().unwrap().to_owned(),
    };
    let Ok(FetchBody::Changes { changes }) = app.fetch(FetchReq::Changes {
        worktree: worktree.clone(),
        scope: chasm_protocol::ChangeScope::Uncommitted {},
        turns_of: Some(session),
        ignore_whitespace: false,
    }) else {
        panic!("no changes");
    };
    let titles: Vec<_> = changes.turns.iter().map(|t| t.title.as_str()).collect();
    assert_eq!(titles, ["again", "first"]);
    let first = chasm_protocol::ChangeScope::Turn {
        session,
        prompt: changes.turns[1].prompt,
    };
    let Ok(FetchBody::Changes { changes }) = app.fetch(FetchReq::Changes {
        worktree: worktree.clone(),
        scope: first.clone(),
        turns_of: Some(session),
        ignore_whitespace: false,
    }) else {
        panic!("no changes");
    };
    assert_eq!((changes.unavailable, changes.live), (None, false));
    let Ok(FetchBody::ChangedFile { patch }) = app.fetch(FetchReq::ChangedFile {
        worktree: worktree.clone(),
        scope: first.clone(),
        path: "notes.txt".into(),
        old_path: None,
        ignore_whitespace: false,
    }) else {
        panic!("no patch");
    };
    let chasm_protocol::FilePatch::Hunks { hunks, .. } = patch else {
        panic!("{patch:?}");
    };
    assert_eq!(hunks[0].lines, ["-before", "+first"]);

    // A turn the rewind discarded is gone, said so with the turns left.
    let second: chasm_model::ActionId = prompt_actions(&["second"])[0].parse().unwrap();
    let Ok(FetchBody::Changes { changes }) = app.fetch(FetchReq::Changes {
        worktree: worktree.clone(),
        scope: chasm_protocol::ChangeScope::Turn {
            session,
            prompt: second,
        },
        turns_of: Some(session),
        ignore_whitespace: false,
    }) else {
        panic!("no changes");
    };
    assert!(changes.turn_gone && changes.files.is_empty(), "{changes:?}");
    assert_eq!(changes.turns.len(), 2);
    // The branch's changes don't need the turns: a session that can't be
    // read lists none.
    let Ok(FetchBody::Changes { changes }) = app.fetch(FetchReq::Changes {
        worktree: worktree.clone(),
        scope: chasm_protocol::ChangeScope::Uncommitted {},
        turns_of: Some("01ARZ3NDEKRSV4RRFFQ69G5FAV".parse().unwrap()),
        ignore_whitespace: false,
    }) else {
        panic!("no changes");
    };
    assert!(
        changes.turns.is_empty() && !changes.turn_gone,
        "{changes:?}"
    );

    // A client showing the changes learns when the files change.
    let files_moved = |app: &mut App, seen| match app.fetch(FetchReq::FilesMoved {
        worktree: worktree.clone(),
        seen,
    }) {
        Ok(FetchBody::FilesMoved { moved }) => moved,
        other => panic!("{other:?}"),
    };
    // While a rewind puts files back in the worktree, the files there are
    // not shown; a turn between two checkpoints still is.
    let fence = |db: &rusqlite::Connection| {
        db.execute(
            "INSERT INTO rewind_files \
             (action_id, kind, session_id, rewind, top, target, keep, started_at) \
             VALUES ('fence', 'rewind', ?1, 'r', ?2, 't', 'k', 0)",
            rusqlite::params![id, cwd.to_str().unwrap()],
        )
        .unwrap();
    };
    fence(&live.env.db());
    let Ok(FetchBody::Changes { changes }) = app.fetch(FetchReq::Changes {
        worktree: worktree.clone(),
        scope: chasm_protocol::ChangeScope::Uncommitted {},
        turns_of: None,
        ignore_whitespace: false,
    }) else {
        panic!("no changes");
    };
    assert!(
        changes
            .unavailable
            .as_deref()
            .is_some_and(|u| u.contains("rewind")),
        "{changes:?}"
    );
    let Ok(FetchBody::Changes { changes }) = app.fetch(FetchReq::Changes {
        worktree: worktree.clone(),
        scope: first,
        turns_of: None,
        ignore_whitespace: false,
    }) else {
        panic!("no changes");
    };
    assert_eq!((changes.unavailable, changes.files.len()), (None, 1));
    live.env
        .db()
        .execute("DELETE FROM rewind_files WHERE action_id = 'fence'", [])
        .unwrap();

    // A wait the client ends is answered at once, as it was.
    let now = files_moved(&mut app, 0);
    let started = std::time::Instant::now();
    let waiting = app.ask(FetchReq::FilesMoved {
        worktree: worktree.clone(),
        seen: now,
    });
    let end = app.ask(FetchReq::FilesMovedEnd { req: waiting });
    assert_eq!(
        app.answers(&[waiting, end]),
        [
            Ok(FetchBody::FilesMoved { moved: now }),
            Ok(FetchBody::FilesMovedEnded {})
        ]
    );
    assert!(started.elapsed() < std::time::Duration::from_secs(5));

    // A rewind of the conversation alone moves no file, but the turns: a
    // client waiting on the changes learns of it.
    let again = (live.timeline(&id).into_iter())
        .find(|(_, i)| matches!(&i.body, ItemBody::UserMessage { text, .. } if text == "again"))
        .map(|(_, i)| i.id)
        .unwrap();
    let started = std::time::Instant::now();
    let waiting = app.ask(FetchReq::FilesMoved {
        worktree: worktree.clone(),
        seen: now,
    });
    let rewound = app.act(Action::Rewind {
        session,
        to: again,
        files: false,
    });
    assert_eq!(rewound, done(None));
    let [Ok(FetchBody::FilesMoved { moved })] = &app.answers(&[waiting])[..] else {
        panic!("no answer");
    };
    assert_ne!(*moved, now);
    assert!(started.elapsed() < std::time::Duration::from_secs(10));

    // The timeline is a function of the runs and the rewinds: a lost cache
    // gives it back the same.
    let shown = live.timeline(&id);
    drop(app);
    live.kill9();
    let dir = &live.env.paths.data_dir;
    fs::remove_file(dir.join("cache.sqlite")).unwrap();
    for suffix in ["-wal", "-shm"] {
        let _ = fs::remove_file(dir.join(format!("cache.sqlite{suffix}")));
    }
    live.start();
    assert_eq!(live.timeline(&id), shown);
}

/// A rewind taken back by undoing a later one can be undone again, files
/// and all: retention keeps what an undo needs until a later run starts.
#[test]
fn rewinds_undone_in_turn_put_the_files_back_after_a_prune() {
    let mut r = Rewinding::new(three_turns, &[]);
    let rewind = |r: &mut Rewinding, text: &str| {
        let action = chasm_client::new_action_id();
        let mut result = r.rewind(action, text);
        while result == rejected(Rejection::StopPending {}) {
            std::thread::sleep(Duration::from_millis(50));
            result = r.rewind(action, text);
        }
        assert_eq!(result, done(None));
        action
    };
    let third = rewind(&mut r, "third");
    wait_until("the rewind to show", || {
        user_texts(&r.live.timeline(&r.id)) == ["first", "second"]
    });
    assert_eq!(r.notes(), "second");
    let second = rewind(&mut r, "second");
    wait_until("the rewind to show", || {
        user_texts(&r.live.timeline(&r.id)) == ["first"]
    });
    assert_eq!(r.notes(), "first");

    match r.live.ctl(chasm_client::ctl::Request::Prune) {
        chasm_client::ctl::Response::Pruned(p) => assert_eq!(p.checkpoints, 0, "{p:?}"),
        other => panic!("{other:?}"),
    }
    assert_eq!(
        r.app.act(Action::UndoRewind {
            session: r.session,
            rewind: second
        }),
        done(None)
    );
    assert_eq!(r.notes(), "second");
    assert_eq!(
        r.app.act(Action::UndoRewind {
            session: r.session,
            rewind: third
        }),
        done(None)
    );
    assert_eq!(r.notes(), "third");
    wait_until("the undos to show", || {
        user_texts(&r.live.timeline(&r.id)) == ["first", "second", "third"]
    });
}

/// A Claude session in a git repository of its own, with prompts
/// "first", "second" and "third" sent and their turns ended. `scripts`
/// gets the file the turns write.
struct Rewinding {
    /// Before `live`: a client still connecting once the channel has
    /// ended would make its runtime directory again.
    app: App,
    live: Live,
    session: SessionId,
    id: String,
    cwd: PathBuf,
    file: PathBuf,
    _home: tempfile::TempDir,
}

impl Rewinding {
    fn new(
        scripts: impl FnOnce(&Path) -> Vec<String>,
        vars: &[(&'static str, &'static str)],
    ) -> Self {
        let home = tempfile::tempdir().unwrap();
        let cwd = home.path().join("proj");
        fs::create_dir(&cwd).unwrap();
        let cwd = cwd.canonicalize().unwrap();
        git(&cwd, &["init", "-q"]);
        let file = cwd.join("notes.txt");
        fs::write(&file, "before").unwrap();
        let scripts = scripts(&file);
        let scripts: Vec<&str> = scripts.iter().map(String::as_str).collect();
        let live = Live::with_vars(&scripts, vars);
        let mut app = App::new(&live);
        let session = Self::claude(&live, &mut app, &cwd);
        let id = session.to_string();
        for (n, text) in [(1, "first"), (2, "second"), (3, "third")] {
            assert_eq!(app.act(send(session, text, SendMode::Queue)), done(None));
            wait_until("the turn to end", || {
                let state = live.live_state(&id);
                state.turn == TurnState::Idle {} && state.last_turn.is_some_and(|t| t.n == n)
            });
        }
        Self {
            live,
            app,
            session,
            id,
            cwd,
            file,
            _home: home,
        }
    }

    /// A new Claude session in `cwd`.
    fn claude(live: &Live, app: &mut App, cwd: &Path) -> SessionId {
        let ActResult::Done {
            created: Some(Created::Session { session }),
            ..
        } = app.act(Action::NewSession {
            parent: None,
            harness: chasm_model::Harness::Claude,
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
        session
    }

    fn prompt(&self, text: &str) -> chasm_model::ItemId {
        self.live
            .timeline(&self.id)
            .into_iter()
            .find(|(_, i)| matches!(&i.body, ItemBody::UserMessage { text: t, .. } if t == text))
            .map(|(_, i)| i.id)
            .unwrap()
    }

    /// Rewinds to `text`'s prompt, files and all, as `action`.
    fn rewind(&mut self, action: chasm_model::ActionId, text: &str) -> ActResult {
        let to = self.prompt(text);
        self.app.act_as(
            action,
            Action::Rewind {
                session: self.session,
                to,
                files: true,
            },
        )
    }

    fn notes(&self) -> String {
        fs::read_to_string(&self.file).unwrap()
    }

    fn rewound(&self) -> Vec<(String, chasm_model::RewoundFiles)> {
        rewound(&self.live.timeline(&self.id))
    }
}

/// The cut and the draft show while the agent is still exiting, and a
/// prompt sent then goes to the next run, forked before the one cut.
#[test]
fn a_prompt_sent_while_a_rewind_s_agent_exits_starts_the_next_run() {
    const FORKED: &str = "9b1e7c2d-0a4f-4c3e-8e21-5d7a3f6b0c18";
    let mut r = Rewinding::new(
        |file| {
            let turns = rewind_turns(SID, &["first", "second", "third"], 1, file, "");
            vec![
                // It takes until it is killed to go.
                format!("### ignore-term\n{}", turns.replace("### eof", "### hang")),
                format!(
                    "### args --resume {SID} --fork-session --resume-session-at msg_2-u\n{}",
                    rewind_turns(FORKED, &["again"], 4, file, "msg_2-u")
                ),
            ]
        },
        &[],
    );
    let to = r.prompt("third");
    let rewound = r.app.act(Action::Rewind {
        session: r.session,
        to,
        files: false,
    });
    assert_eq!(rewound, done(None));
    let ended = |live: &Live, id: &str| {
        (live.env.db())
            .query_row(
                "SELECT EXISTS (SELECT 1 FROM runs WHERE session_id = ?1 AND run_id = '1' \
                 AND ended_at IS NOT NULL)",
                [id],
                |r| r.get::<_, bool>(0),
            )
            .unwrap()
    };
    assert_eq!(r.rewound().len(), 1);
    assert_eq!(user_texts(&r.live.timeline(&r.id)), ["first", "second"]);
    assert_eq!(draft_text(&r.live, &r.id), "third");
    let sent = r.app.act(send(r.session, "again", SendMode::Queue));
    assert_eq!(sent, done(None));
    assert!(!ended(&r.live, &r.id), "it shows before the agent is gone");
    wait_until("the next run's turn", || {
        let state = r.live.live_state(&r.id);
        state.turn == TurnState::Idle {}
            && state
                .last_turn
                .is_some_and(|t| t.run == RunSeq(2) && t.n == 1)
    });
    assert!(ended(&r.live, &r.id));
    assert_eq!(
        user_texts(&r.live.timeline(&r.id)),
        ["first", "second", "again"]
    );
    assert_eq!(r.rewound().len(), 1);
}

/// What a rewind did to the files is part of what the cached timeline is
/// keyed by: an outcome recorded after the timeline was cached shows.
#[test]
fn a_rewinds_files_outcome_recorded_since_the_cache_shows() {
    let mut r = Rewinding::new(
        |file| {
            vec![rewind_turns(
                SID,
                &["first", "second", "third"],
                1,
                file,
                "",
            )]
        },
        &[],
    );
    let rewind = chasm_client::new_action_id();
    assert_eq!(r.rewind(rewind, "second"), done(None));
    wait_until("the files to be restored", || {
        r.rewound()
            == [(
                "second".to_owned(),
                chasm_model::RewoundFiles::Restored { paths: 1 },
            )]
    });
    r.live.kill9();
    let failed = chasm_model::RewoundFiles::Failed {
        message: "recorded since".to_owned(),
    };
    r.live
        .env
        .db()
        .execute(
            "UPDATE session_rewinds SET files = ?1",
            [serde_json::to_string(&failed).unwrap()],
        )
        .unwrap();
    r.live.start();
    assert_eq!(r.rewound(), [("second".to_owned(), failed)]);
}

impl Rewinding {
    /// chasmd ended at a kill point: starts it again, without it, with a
    /// new client, the old one dropped with whatever it would resend.
    fn restart(&mut self) {
        self.restart_with(|_| {});
    }

    /// [`Self::restart`], doing `meanwhile` while chasmd is down.
    fn restart_with(&mut self, meanwhile: impl FnOnce(&Self)) {
        self.live.wait_exit();
        meanwhile(self);
        self.live.vars.retain(|(k, _)| *k != "CHASM_TEST_KILL_AT");
        drop(std::mem::replace(&mut self.app, App::new(&self.live)));
        self.live.start();
    }

    fn draft(&self) -> String {
        draft_text(&self.live, &self.id)
    }

    fn steps(&self) -> u32 {
        self.live
            .env
            .db()
            .query_row("SELECT COUNT(*) FROM rewind_files", [], |r| r.get(0))
            .unwrap()
    }
}

fn three_turns(file: &Path) -> Vec<String> {
    vec![rewind_turns(
        SID,
        &["first", "second", "third"],
        1,
        file,
        "",
    )]
}

/// A rewind's files go back after its acknowledgement; chasmd stopping
/// before they did finishes them when it starts again, and only then is
/// the rewind recorded, so the timeline never says they weren't restored.
#[test]
fn a_rewind_cut_short_putting_files_back_finishes_on_restart() {
    let mut r = Rewinding::new(three_turns, &[("CHASM_TEST_KILL_AT", "rewind-files")]);
    let rewind = chasm_client::new_action_id();
    let action = Action::Rewind {
        session: r.session,
        to: r.prompt("second"),
        files: true,
    };
    r.app.client.act_with_id(rewind, action.clone());
    r.restart();
    wait_until("the rewind to finish", || r.steps() == 0);
    assert_eq!(r.notes(), "first");
    assert_eq!(r.draft(), "second");
    assert_eq!(
        r.rewound(),
        [(
            "second".to_owned(),
            chasm_model::RewoundFiles::Restored { paths: 1 }
        )]
    );
    assert_eq!(user_texts(&r.live.timeline(&r.id)), ["first"]);
    // The rewind was acknowledged, and is again.
    assert_eq!(r.app.act_as(rewind, action), done(None));
}

/// A rewind whose git is killed from outside tries its files again at
/// once, rather than leaving them for the next start or taking the files
/// as they were for its outcome.
#[test]
fn a_rewind_whose_git_is_killed_tries_its_files_again() {
    let r = git_killed_once_in_a_rewind();
    assert!(
        r.live.log().contains("git was cut short, trying again"),
        "{}",
        r.live.log()
    );
    assert_eq!(
        r.rewound(),
        [(
            "second".to_owned(),
            chasm_model::RewoundFiles::Restored { paths: 1 }
        )]
    );
    assert_eq!(r.notes(), "first");
}

/// A rewind of the second of three turns, its files put back by a chasmd
/// started again whose git, reading a commit the first time, is killed by
/// SIGKILL. Returns once the rewind has finished.
fn git_killed_once_in_a_rewind() -> Rewinding {
    let bin = tempfile::tempdir().unwrap();
    let real = String::from_utf8(
        std::process::Command::new("sh")
            .args(["-c", "command -v git"])
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap();
    link_script(
        &bin.path().join("git"),
        &format!(
            "#!/bin/sh\n\
             once=\"$(dirname \"$0\")/once\"\n\
             case \" $* \" in *\" show -s \"*)\n\
             rm \"$once\" 2>/dev/null && kill -9 $$;;\n\
             esac\n\
             exec '{}' \"$@\"\n",
            real.trim()
        ),
    );
    let path = format!(
        "{}:{}",
        bin.path().display(),
        std::env::var("PATH").unwrap()
    );
    let path: &'static str = path.leak();
    // Stopped before the files went back, so its next start puts them.
    let mut r = Rewinding::new(
        three_turns,
        &[("CHASM_TEST_KILL_AT", "rewind-files"), ("PATH", path)],
    );
    let rewind = chasm_client::new_action_id();
    r.app.client.act_with_id(
        rewind,
        Action::Rewind {
            session: r.session,
            to: r.prompt("second"),
            files: true,
        },
    );
    r.restart_with(|_| fs::write(bin.path().join("once"), "").unwrap());
    wait_until("the rewind to finish", || r.steps() == 0);
    assert!(!bin.path().join("once").exists(), "git wasn't killed");
    r
}

/// Marks `path` in `dir`'s index as in conflict, as a merge leaves it.
fn conflict(dir: &Path, path: &str) {
    use std::io::Write;
    fs::write(dir.join(path), "ours").unwrap();
    let out = std::process::Command::new("git")
        .current_dir(dir)
        .args(["hash-object", "-w", path])
        .output()
        .unwrap();
    let blob = String::from_utf8(out.stdout).unwrap();
    let blob = blob.trim();
    let mut child = std::process::Command::new("git")
        .current_dir(dir)
        .args(["update-index", "--index-info"])
        .stdin(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let info: String = (1..=3)
        .map(|stage| format!("100644 {blob} {stage}\t{path}\n"))
        .collect();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(info.as_bytes())
        .unwrap();
    assert!(child.wait().unwrap().success());
}

/// A rewind cut short once its files were back, whose files can't be put
/// back when chasmd starts again, keeps the copy of the files it found
/// first, and its step, until they can.
#[test]
fn a_rewind_cut_short_keeps_the_files_it_found_while_it_cannot_finish() {
    let mut r = Rewinding::new(three_turns, &[("CHASM_TEST_KILL_AT", "rewind-restored")]);
    let rewind = chasm_client::new_action_id();
    let action = Action::Rewind {
        session: r.session,
        to: r.prompt("second"),
        files: true,
    };
    r.app.client.act_with_id(rewind, action);
    // A merge started while chasmd was down.
    r.restart_with(|r| {
        assert_eq!(r.notes(), "first");
        conflict(&r.cwd, "merging.txt");
    });
    wait_until("the rewind to be tried", || {
        r.live
            .log()
            .contains("tried again when chasmd starts again")
    });
    assert_eq!(r.steps(), 1);
    let kept = format!("refs/chasm/checkpoints/{}/undo-{rewind}", r.id);
    git(&r.cwd, &["rev-parse", "--verify", "-q", &kept]);
    // The merge is over: the next start finishes the rewind.
    git(&r.cwd, &["rm", "-q", "--cached", "merging.txt"]);
    r.live.kill9();
    r.live.start();
    wait_until("the rewind to finish", || r.steps() == 0);
    assert_eq!(
        r.rewound(),
        [(
            "second".to_owned(),
            chasm_model::RewoundFiles::Restored { paths: 1 }
        )]
    );
    assert_eq!(r.notes(), "first");
    let undo = r.app.act(Action::UndoRewind {
        session: r.session,
        rewind,
    });
    assert_eq!(undo, done(None));
    assert_eq!(r.notes(), "third");
}

/// A chasmd that can't run git doesn't take a rewind cut short for one
/// that never changed the files: the copy of the files it found stays,
/// and the next start finishes it.
#[test]
fn a_rewind_cut_short_stays_while_git_cant_run() {
    use std::os::unix::ffi::OsStringExt;
    let mut r = Rewinding::new(three_turns, &[("CHASM_TEST_KILL_AT", "rewind-restored")]);
    let rewind = chasm_client::new_action_id();
    let action = Action::Rewind {
        session: r.session,
        to: r.prompt("second"),
        files: true,
    };
    r.app.client.act_with_id(rewind, action);
    // A variable git's environment can't carry.
    r.live
        .os_vars
        .push(("LC_CHASM_TEST", std::ffi::OsString::from_vec(vec![0xff])));
    r.restart();
    wait_until("the rewind to be tried", || {
        r.live
            .log()
            .contains("tried again when chasmd starts again")
    });
    assert_eq!(r.steps(), 1);
    let kept = format!("refs/chasm/checkpoints/{}/undo-{rewind}", r.id);
    git(&r.cwd, &["rev-parse", "--verify", "-q", &kept]);
    r.live.os_vars.clear();
    r.live.kill9();
    r.live.start();
    wait_until("the rewind to finish", || r.steps() == 0);
    assert_eq!(
        r.rewound(),
        [(
            "second".to_owned(),
            chasm_model::RewoundFiles::Restored { paths: 1 }
        )]
    );
    assert_eq!(r.notes(), "first");
}

/// A rewind cut short whose checkpoint was deleted since puts the files
/// it found back and ends, rather than holding the worktree for a
/// checkpoint that won't come back.
#[test]
fn a_rewind_cut_short_without_its_checkpoint_puts_the_files_back() {
    let mut r = Rewinding::new(three_turns, &[("CHASM_TEST_KILL_AT", "rewind-restored")]);
    let rewind = chasm_client::new_action_id();
    let action = Action::Rewind {
        session: r.session,
        to: r.prompt("second"),
        files: true,
    };
    r.app.client.act_with_id(rewind, action);
    r.restart_with(|r| {
        assert_eq!(r.notes(), "first");
        let out = std::process::Command::new("git")
            .current_dir(&r.cwd)
            .args(["for-each-ref", "--format=%(refname)"])
            .arg(format!("refs/chasm/checkpoints/{}/", r.id))
            .output()
            .unwrap();
        for name in String::from_utf8(out.stdout).unwrap().lines() {
            if !name.contains("/undo-") {
                git(&r.cwd, &["update-ref", "-d", name]);
            }
        }
    });
    wait_until("the rewind to end", || r.steps() == 0);
    assert!(
        matches!(
            &r.rewound()[..],
            [(_, chasm_model::RewoundFiles::Failed { .. })]
        ),
        "{:?}",
        r.rewound()
    );
    assert_eq!(r.notes(), "third");
    let kept = format!("refs/chasm/checkpoints/{}/undo-{rewind}", r.id);
    wait_until("the copy to go", || {
        !std::process::Command::new("git")
            .current_dir(&r.cwd)
            .args(["rev-parse", "--verify", "-q", &kept])
            .status()
            .unwrap()
            .success()
    });
}

/// A rewind or an undo doesn't put files back in a worktree a setup runs
/// in: its hook would write between the copy of the files and their
/// restore.
#[test]
fn files_dont_go_back_while_a_worktree_operation_runs_there() {
    let mut r = Rewinding::new(three_turns, &[]);
    let rewind = chasm_client::new_action_id();
    assert_eq!(r.rewind(rewind, "second"), done(None));
    wait_until("the rewind to show", || !r.rewound().is_empty());
    let setup = |r: &Rewinding, running: bool| {
        let db = r.live.env.db();
        match running {
            true => db.execute(
                "INSERT INTO worktree_ops (op_id, kind, project_id, state, plan, request, step, \
                 started_at, updated_at, path) \
                 VALUES ('op', 'create', 'p', 'running', '{}', '{}', 0, 0, 0, ?1)",
                [r.cwd.to_string_lossy()],
            ),
            false => db.execute("DELETE FROM worktree_ops", []),
        }
        .unwrap();
    };
    setup(&r, true);
    let undo = Action::UndoRewind {
        session: r.session,
        rewind,
    };
    assert_eq!(
        r.app.act(undo.clone()),
        rejected(Rejection::WorktreeBusy {})
    );
    setup(&r, false);
    assert_eq!(r.app.act(undo), done(None));
    assert_eq!(r.notes(), "third");
    wait_until("the undo to show", || r.rewound().is_empty());
    setup(&r, true);
    let again = r.rewind(chasm_client::new_action_id(), "second");
    assert_eq!(again, rejected(Rejection::WorktreeBusy {}));
    assert_eq!(r.steps(), 0);
    assert_eq!(r.notes(), "third");
    setup(&r, false);
}

/// A session putting files back for a rewind isn't archived or forked
/// until the rewind is recorded: what a fork would copy is about to go.
#[test]
fn a_session_putting_files_back_is_neither_archived_nor_forked() {
    let mut r = Rewinding::new(three_turns, &[]);
    let elsewhere = r.cwd.parent().unwrap().join("elsewhere");
    fs::create_dir(&elsewhere).unwrap();
    // A rewind's file step, as one under way records it, in another
    // worktree than the forks go to.
    r.live
        .env
        .db()
        .execute(
            "INSERT INTO rewind_files (action_id, kind, session_id, rewind, top, target, keep, \
             started_at) VALUES ('a', 'rewind', ?1, 'r', '/nowhere', 't', 'k', 0)",
            [&r.id],
        )
        .unwrap();
    let reply = r
        .live
        .timeline(&r.id)
        .into_iter()
        .find(|(_, i)| {
            matches!(
                &i.body,
                ItemBody::AssistantText {
                    resume_at: Some(_),
                    ..
                }
            )
        })
        .map(|(_, i)| i.id)
        .unwrap();
    let busy = rejected(Rejection::WorktreeBusy {});
    for action in [
        Action::Archive {
            session: r.session,
            force: false,
        },
        Action::ForkSession {
            session: r.session,
            at: Some(reply),
        },
        Action::NewSession {
            parent: None,
            harness: chasm_model::Harness::Claude,
            cwd: elsewhere.to_str().unwrap().to_owned(),
            resume: Some(SID.to_owned()),
            fork: true,
            ask_approvals: false,
            model: None,
            effort: None,
            mode: None,
            last_picked: false,
        },
    ] {
        assert_eq!(r.app.act(action.clone()), busy, "{action:?}");
    }
    let sessions: i64 = r
        .live
        .env
        .db()
        .query_row("SELECT count(*) FROM sessions", [], |r| r.get(0))
        .unwrap();
    assert_eq!(sessions, 1);
    r.live
        .env
        .db()
        .execute("DELETE FROM rewind_files", [])
        .unwrap();
    assert_eq!(
        r.app.act(Action::Archive {
            session: r.session,
            force: false
        }),
        done(None)
    );
}

/// An undo whose files can't be put back is refused, and leaves the
/// rewind, the draft and the files as they were.
#[test]
fn an_undo_that_cannot_put_the_files_back_is_refused() {
    let mut r = Rewinding::new(three_turns, &[]);
    let rewind = chasm_client::new_action_id();
    assert_eq!(r.rewind(rewind, "second"), done(None));
    wait_until("the rewind to show", || !r.rewound().is_empty());
    assert_eq!(r.notes(), "first");
    // The copy of the files the rewind found is gone.
    let kept = format!("refs/chasm/checkpoints/{}/undo-{rewind}", r.id);
    git(&r.cwd, &["update-ref", "-d", &kept]);
    let undo = r.app.act(Action::UndoRewind {
        session: r.session,
        rewind,
    });
    assert!(
        matches!(&undo, ActResult::Rejected { reason: Rejection::CannotRewind { reason } }
            if reason.contains("can't be put back")),
        "{undo:?}"
    );
    assert_eq!(r.notes(), "first");
    assert_eq!(r.draft(), "second");
    assert_eq!(user_texts(&r.live.timeline(&r.id)), ["first"]);
    assert_eq!(r.rewound().len(), 1);
    assert_eq!(r.steps(), 0);
}

/// An undo cut short after putting the files back, before it was
/// recorded, is rolled back when chasmd starts again: the rewind stands,
/// files and all, and the undo sent again goes through.
#[test]
fn an_undo_cut_short_is_rolled_back_on_restart() {
    let mut r = Rewinding::new(three_turns, &[("CHASM_TEST_KILL_AT", "undo-files")]);
    let rewind = chasm_client::new_action_id();
    assert_eq!(r.rewind(rewind, "second"), done(None));
    wait_until("the rewind to show", || !r.rewound().is_empty());
    let undo = chasm_client::new_action_id();
    let action = Action::UndoRewind {
        session: r.session,
        rewind,
    };
    r.app.client.act_with_id(undo, action.clone());
    r.restart();
    wait_until("the undo to roll back", || r.steps() == 0);
    assert_eq!(r.notes(), "first");
    assert_eq!(r.draft(), "second");
    assert_eq!(user_texts(&r.live.timeline(&r.id)), ["first"]);
    assert_eq!(r.app.act_as(undo, action), done(None));
    assert_eq!(r.notes(), "third");
    assert_eq!(r.draft(), "");
    wait_until("the undo to show", || {
        user_texts(&r.live.timeline(&r.id)).len() == 3
    });
}

/// Three turns, then an agent that ignores SIGTERM and writes `notes.txt`
/// once `go` is there, beside the worktree, before it exits.
fn late_writer(file: &Path) -> Vec<String> {
    let dir = file.parent().unwrap().parent().unwrap();
    let turns = rewind_turns(SID, &["first", "second", "third"], 1, file, "");
    vec![format!(
        "{}### ignore-term\n### await {}\n### write {} \"late\"\n### write {} \"x\"\n### exit 0\n",
        turns.strip_suffix("### eof\n").unwrap(),
        dir.join("go").display(),
        file.display(),
        dir.join("wrote").display(),
    )]
}

/// A rewind's files go back only once the run it stopped has ended, and
/// nothing starts in the worktree until they did: what the agent wrote
/// on its way out doesn't land on the restored files.
#[test]
fn a_rewind_fences_its_worktree_until_its_files_are_back() {
    let mut r = Rewinding::new(late_writer, &[]);
    let other = Rewinding::claude(&r.live, &mut r.app, &r.cwd);
    let live = r.app.subscribe(Topic::Live { session: r.session });
    r.app.wait("the live state", |app| app.live(live).is_some());
    assert_eq!(
        r.rewind(chasm_client::new_action_id(), "second"),
        done(None)
    );
    // Another session there can't start meanwhile.
    let sent = r.app.act(send(other, "elsewhere", SendMode::Queue));
    assert_eq!(sent, rejected(Rejection::WorktreeBusy {}));
    // The agent writes after files put back at once would be, and well
    // before its stop's grace runs out.
    std::thread::sleep(Duration::from_millis(500));
    let beside = r.cwd.parent().unwrap();
    fs::write(beside.join("go"), "").unwrap();
    wait_until("the agent to write", || beside.join("wrote").exists());
    wait_until("the rewind to show", || !r.rewound().is_empty());
    assert_eq!(r.notes(), "first");
    assert_eq!(
        r.rewound(),
        [(
            "second".to_owned(),
            chasm_model::RewoundFiles::Restored { paths: 1 }
        )]
    );
    // The draft, filled once the files went back, reaches a client that
    // was subscribed before.
    r.app.wait("the draft to show", |app| {
        app.live(live).is_some_and(|l| l.draft.text == "second")
    });
}

/// The undo of a rewind is refused while another session runs a turn in
/// its worktree, as the rewind would be.
#[test]
fn an_undo_is_refused_while_another_session_runs_there() {
    const OTHER: &str = "7a1e9c40-2b6d-4f8a-b5c3-0d9e8f7a6b51";
    let mut r = Rewinding::new(
        |file| {
            let dir = file.parent().unwrap();
            let busy = rewind_turns(OTHER, &["busy"], 10, &dir.join("other.txt"), "");
            let busy = busy.replacen(
                "### write",
                &format!("### await {}\n### write", dir.join("go").display()),
                1,
            );
            let mut scripts = three_turns(file);
            scripts.push(busy);
            scripts
        },
        &[],
    );
    let rewind = chasm_client::new_action_id();
    assert_eq!(r.rewind(rewind, "second"), done(None));
    wait_until("the rewind to show", || !r.rewound().is_empty());
    let other = Rewinding::claude(&r.live, &mut r.app, &r.cwd);
    assert_eq!(r.app.act(send(other, "busy", SendMode::Queue)), done(None));
    let other = other.to_string();
    wait_until("the other turn to run", || {
        matches!(r.live.live_state(&other).turn, TurnState::Running { .. })
    });
    let undo = r.app.act(Action::UndoRewind {
        session: r.session,
        rewind,
    });
    assert!(
        matches!(&undo, ActResult::Rejected { reason: Rejection::CannotRewind { reason } }
            if reason.contains("is running a turn there")),
        "{undo:?}"
    );
    assert_eq!(r.notes(), "first");
    assert_eq!(r.rewound().len(), 1);
    assert_eq!(r.steps(), 0);
    fs::write(r.cwd.join("go"), "").unwrap();
}

/// A prompt sent to an ended session whose transcript changed outside chasm
/// stays queued, and the session's `Live` says why; sending it now tries
/// the resume again, which goes once the transcript is fixed.
#[test]
fn a_blocked_resume_for_a_prompt_says_why() {
    let first = fs::read_to_string(claude::dir("resume").join("script-0")).unwrap();
    let u = "00000000-0000-4000-8000-000000000001";
    let second = format!(
        "### args --resume {SID}\n>>> {}\n{}\n{}\n{}\n### eof\n",
        user_line(u, "again"),
        replay(u, "again"),
        assistant("msg_r", "back"),
        result()
    );
    let live = Live::new(&[&first, &second]);
    let (session_id, _) = live.new_session();
    let session: SessionId = session_id.parse().unwrap();
    for line in first.lines().filter_map(|l| l.strip_prefix(">>> ")) {
        live.sent(&session_id, line);
    }
    wait_until("the run to end", || {
        matches!(
            live.live_state(&session_id).run,
            chasm_model::RunState::Ended { .. }
        )
    });
    let jsonl = live
        .fake
        .path()
        .join(format!("projects/-tmp-project/{SID}.jsonl"));
    let left = fs::read(&jsonl).unwrap();
    fs::write(&jsonl, [&left[..], b"{}\n"].concat()).unwrap();

    let mut app = App::new(&live);
    let handle = app.subscribe(Topic::Live { session });
    assert_eq!(app.act(send(session, "again", SendMode::Queue)), done(None));
    app.wait("the blocked resume's reason", |app| {
        app.live(handle)
            .is_some_and(|l| l.resume_blocked.is_some() && l.queued.len() == 1)
    });
    let prompt = app.live(handle).unwrap().queued[0].action;

    fs::remove_file(&jsonl).unwrap();
    assert_eq!(
        app.act(Action::SendQueuedNow { session, prompt }),
        done(None)
    );
    app.wait("the resume to go", |app| {
        app.live(handle)
            .is_some_and(|l| l.resume_blocked.is_none() && l.queued.is_empty())
    });
    wait_until("the resumed turn to end", || {
        let state = live.live_state(&session_id);
        state.turn == TurnState::Idle {} && state.last_turn.is_some_and(|t| t.run == RunSeq(2))
    });
}

/// A prompt sent to an ended session asks for the resume durably: a chasmd
/// that dies before resuming leaves it to the next, which resumes the
/// session for it. Here the first resume fails, as chasmd can't find the
/// shim, and chasmd is killed before trying again.
#[test]
fn a_send_to_an_ended_session_resumes_it_after_a_crash() {
    let first = fs::read_to_string(claude::dir("resume").join("script-0")).unwrap();
    let u = "00000000-0000-4000-8000-000000000001";
    let second = format!(
        "### args --resume {SID}\n>>> {}\n{}\n{}\n{}\n### eof\n",
        user_line(u, "again"),
        replay(u, "again"),
        assistant("msg_r", "back"),
        result()
    );
    let mut live = Live::new(&[&first, &second]);
    let (session_id, _) = live.new_session();
    let session: SessionId = session_id.parse().unwrap();
    for line in first.lines().filter_map(|l| l.strip_prefix(">>> ")) {
        live.sent(&session_id, line);
    }
    wait_until("the run to end", || {
        matches!(
            live.live_state(&session_id).run,
            chasm_model::RunState::Ended { .. }
        )
    });
    live.kill9();
    // The restarted chasmd dies as it is about to resume for the prompt, so
    // the mark the send leaves is what the next chasmd finds, however the
    // two are scheduled.
    live.vars.push(("CHASM_TEST_KILL_AT", "resume-for-prompt"));
    live.start();
    let app = App::new(&live);
    app.client.act_with_id(
        chasm_client::new_action_id(),
        send(session, "again", SendMode::Queue),
    );
    let marked = |live: &Live| -> Option<String> {
        live.env
            .db()
            .query_row(
                "SELECT resume_from FROM prompts WHERE session_id = ?1",
                [&session_id],
                |r| r.get(0),
            )
            .optional()
            .unwrap()
            .flatten()
    };
    wait_until("the send to mark its prompt", || {
        marked(&live).as_deref() == Some("1")
    });
    drop(app);
    live.kill9();
    live.vars.pop();
    live.start();

    wait_until("the resumed turn to end", || {
        let state = live.live_state(&session_id);
        state.turn == TurnState::Idle {} && state.last_turn.is_some_and(|t| t.run == RunSeq(2))
    });
    assert_eq!(accepted(&live, &session_id, "2").len(), 1);
    assert_eq!(marked(&live), None, "the mark is cleared once tried");

    // A tail of the first run still reads it, and reports its end.
    let chasm_client::ctl::Response::Tail(first) = live.ctl(chasm_client::ctl::Request::Tail {
        session_id: session_id.clone(),
        from_offset: 0,
        run_id: Some("1".into()),
    }) else {
        panic!("not a tail");
    };
    assert_eq!(first.run_id, "1");
    assert!(first.ended.is_some());
    // A run the session doesn't have is refused, not tailed as empty.
    for run in ["3", "../2", "/etc"] {
        let response = live.ctl(chasm_client::ctl::Request::Tail {
            session_id: session_id.clone(),
            from_offset: 0,
            run_id: Some(run.into()),
        });
        assert!(
            matches!(response, chasm_client::ctl::Response::Error(_)),
            "{run}: {response:?}"
        );
    }
}

/// An interrupt names the user message that started its turn, so Claude
/// spares a later prompt's turn it reaches instead.
#[test]
fn an_interrupt_names_its_turns_prompt() {
    let u = "00000000-0000-4000-8000-000000000001";
    let script = format!(
        ">>> {}\n{}\n{}\n{}\n### hang\n",
        user_line(u, "first"),
        system_init(),
        replay(u, "first"),
        assistant("msg_1", "working")
    );
    let live = Live::new(&[&script]);
    let (session_id, run) = live.new_session();
    let session: SessionId = session_id.parse().unwrap();
    let mut app = App::new(&live);
    let prompt = chasm_client::new_action_id();
    assert_eq!(
        app.act_as(prompt, send(session, "first", SendMode::Queue)),
        done(None)
    );
    wait_until("the turn", || {
        matches!(live.live_state(&session_id).turn, TurnState::Running { .. })
    });
    let TurnState::Running { turn, .. } = live.live_state(&session_id).turn else {
        unreachable!()
    };
    use chasm_protocol::secret::{Label, Reply, Request};
    let handle = app.subscribe(Topic::Live { session });
    let index = app.subscribe(Topic::Index {});
    let mut cli = App::with_kind(&live, chasm_protocol::ClientKind::Ctl);
    let ready = cli.subscribe(Topic::Live { session });
    cli.wait("connected caller", |c| c.live(ready).is_some());
    let req = cli.ask(FetchReq::Secret {
        session,
        request: Request::Start(Label {
            name: "TOKEN".into(),
            purpose: "Test".into(),
        }),
    });
    app.wait("secret attention", |a| {
        a.live(handle).is_some_and(|l| l.secret.is_some())
            && a.summary(index, session).is_some_and(|s| {
                matches!(
                    s.effective_attention.map(|e| e.reason),
                    Some(chasm_protocol::AttentionReason::Secret {})
                )
            })
    });
    assert_eq!(app.act(Action::Interrupt { session, turn }), done(None));
    assert_eq!(
        cli.answers(&[req]),
        [Ok(FetchBody::Secret(Reply::Cancelled))]
    );
    app.wait("secret gone before acknowledgement", |a| {
        a.live(handle).is_some_and(|l| {
            l.secret.is_none() && matches!(l.state.turn, TurnState::Running { .. })
        })
    });
    let interrupt = || {
        accepted(&live, &session_id, &run)
            .into_iter()
            .map(|(_, payload)| serde_json::from_slice::<serde_json::Value>(&payload).unwrap())
            .find(|v| v["request"]["subtype"] == "interrupt")
    };
    wait_until("the interrupt", || interrupt().is_some());
    assert_eq!(
        interrupt().unwrap()["request"]["for_user_message_uuids"],
        serde_json::json!([prompt.user_uuid()])
    );
}

/// A first prompt waits while Claude is slow to take the mode it starts
/// in, as it is while its SessionStart hooks run. Stopping it then gives
/// it back to the draft: it never reaches Claude, and no turn starts.
#[test]
fn stopping_a_prompt_held_for_the_mode_gives_it_back_to_the_draft() {
    let script = format!(
        ">>> {}\n### await $FAKE_CLAUDE_DIR/go\n{}\n### no-input 300\n\
         ### append $FAKE_CLAUDE_DIR/quiet .\n### hang\n",
        r#"{"type":"control_request","request_id":"mode","request":{"subtype":"set_permission_mode","mode":"bypassPermissions"}}"#,
        r#"{"type":"control_response","response":{"subtype":"success","request_id":"mode","response":{"mode":"bypassPermissions"}}}"#,
    );
    let live = Live::with_config(
        &[&script],
        &[],
        "agents:\n  default_mode:\n    claude: bypassPermissions\n",
    );
    let mut app = App::new(&live);
    let session = new_session(&live, &mut app);
    let session_id = session.to_string();
    let prompt = chasm_client::new_action_id();
    assert_eq!(
        app.act_as(prompt, send(session, "first", SendMode::Queue)),
        done(None)
    );
    let mode_asked = || {
        accepted(&live, &session_id, "1")
            .iter()
            .any(|(_, p)| String::from_utf8_lossy(p).contains("set_permission_mode"))
    };
    wait_until("the run to be asked for its mode", mode_asked);

    let stop = Action::StopPrompt { session, prompt };
    assert_eq!(app.act(stop.clone()), done(Some(1)));
    assert_eq!(draft_text(&live, &session_id), "first");
    let queued: i64 = live
        .env
        .db()
        .query_row(
            "SELECT count(*) FROM prompts WHERE session_id = ?1",
            [&session_id],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(queued, 0);
    assert_eq!(app.act(stop), rejected(Rejection::NotFound {}));

    fs::write(live.fake.path().join("go"), "").unwrap();
    wait_until("Claude to read nothing more", || {
        live.fake.path().join("quiet").exists()
    });
    let state = live.live_state(&session_id);
    assert_eq!(state.mode.as_deref(), Some("bypassPermissions"));
    assert_eq!((state.turn, state.last_turn), (TurnState::Idle {}, None));
    assert!(
        accepted(&live, &session_id, "1")
            .iter()
            .all(|(_, p)| !String::from_utf8_lossy(p).contains(r#""type":"user""#)),
        "{}",
        live.log()
    );
}

/// A prompt Claude has, but hasn't started a turn for: it holds its first
/// response, as it does while its SessionStart hooks run. Stopping it then
/// interrupts its turn as soon as Claude starts it, naming its message.
#[test]
fn stopping_a_written_prompt_interrupts_its_turn_once_it_starts() {
    let u = "00000000-0000-4000-8000-000000000001";
    let script = format!(
        "### prompt {u}\n### await $FAKE_CLAUDE_DIR/go\n{}\n{}\n### hang\n",
        system_init(),
        replay(u, "first"),
    );
    let live = Live::new(&[&script]);
    let mut app = App::new(&live);
    let session = new_session(&live, &mut app);
    let session_id = session.to_string();
    let prompt = chasm_client::new_action_id();
    assert_eq!(
        app.act_as(prompt, send(session, "first", SendMode::Queue)),
        done(None)
    );
    let writes = || {
        accepted(&live, &session_id, "1")
            .into_iter()
            .map(|(_, p)| serde_json::from_slice::<serde_json::Value>(&p).unwrap())
            .collect::<Vec<_>>()
    };
    wait_until("the prompt written", || {
        writes().iter().any(|w| w["type"] == "user")
    });
    assert_eq!(live.live_state(&session_id).turn, TurnState::Idle {});

    let stop = Action::StopPrompt { session, prompt };
    assert_eq!(app.act(stop.clone()), done(None));
    assert_eq!(draft_text(&live, &session_id), "");
    let interrupts = || {
        writes()
            .into_iter()
            .filter(|w| w["request"]["subtype"] == "interrupt")
            .collect::<Vec<_>>()
    };
    assert!(interrupts().is_empty(), "no turn to interrupt yet");

    fs::write(live.fake.path().join("go"), "").unwrap();
    wait_until("the interrupt", || !interrupts().is_empty());
    assert_eq!(
        interrupts()[0]["request"]["for_user_message_uuids"],
        serde_json::json!([prompt.user_uuid()])
    );
    assert!(matches!(
        live.live_state(&session_id).turn,
        TurnState::Running { .. }
    ));
    // Its turn has started: Interrupt stops it from now on.
    assert_eq!(app.act(stop), rejected(Rejection::AlreadyResolved {}));
    let stopping: Option<String> = live
        .env
        .db()
        .query_row(
            "SELECT stop_action FROM prompts WHERE action_id = ?1",
            [prompt.to_string()],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(stopping, None, "interrupted once");
    assert_eq!(interrupts().len(), 1);
}

/// A run another controller took over can't take a write: an interrupt
/// for it is rejected as that run's, and the connection's other actions go
/// on without waiting for a daemon readiness that never changes.
#[test]
fn an_unavailable_run_holds_up_only_its_own_actions() {
    let u = "00000000-0000-4000-8000-000000000001";
    let script = format!(
        ">>> {}\n{}\n{}\n{}\n### hang\n",
        user_line(u, "first"),
        system_init(),
        replay(u, "first"),
        assistant("msg_1", "working")
    );
    let live = Live::new(&[&script]);
    let mut app = App::new(&live);
    let other = new_session(&live, &mut app);
    let (session_id, run) = live.new_session();
    let session: SessionId = session_id.parse().unwrap();
    assert_eq!(app.act(send(session, "first", SendMode::Queue)), done(None));
    wait_until("the turn", || {
        matches!(live.live_state(&session_id).turn, TurnState::Running { .. })
    });
    let TurnState::Running { turn, .. } = live.live_state(&session_id).turn else {
        unreachable!()
    };

    let socket = live.env.paths.shim_socket_path(&session_id, &run).unwrap();
    let mut takeover = UnixStream::connect(socket).unwrap();
    takeover.set_read_timeout(Some(support::TIMEOUT)).unwrap();
    let hello = shim::Request::Hello {
        protocol: shim::PROTOCOL,
        channel: live.env.paths.channel.to_string(),
        epoch: u64::MAX,
        role: shim::Role::Controller,
        frames: false,
        session_id: Some(session_id.clone()),
        run_id: Some(run.clone()),
        features: shim::Features::EMPTY,
    };
    shim::write_msg(&mut takeover, &hello).unwrap();
    let mut reader = BufReader::new(takeover.try_clone().unwrap());
    assert!(matches!(
        shim::read_msg::<shim::Event>(&mut reader).unwrap(),
        Some(shim::Event::HelloAck { .. })
    ));
    wait_until("the run to be blocked", || {
        support::run_state(&live.env.status().unwrap(), &run).state
            == chasm_client::ctl::RunState::Blocked
    });

    assert_eq!(
        app.act(Action::Interrupt { session, turn }),
        rejected(Rejection::RunUnavailable {})
    );
    assert_eq!(app.act(set_draft(other)), done(Some(1)));
    drop((takeover, reader));
}

/// While the cache can't be written the session's items stay with its
/// actor, so the timeline it serves holds them all; once the cache can be
/// written again they reach it.
#[test]
fn items_a_failed_cache_commit_left_out_are_still_served() {
    let u = "00000000-0000-4000-8000-000000000001";
    let script = format!(
        ">>> {}\n{}\n{}\n{}\n{}\n### hang\n",
        user_line(u, "first"),
        system_init(),
        replay(u, "first"),
        assistant("msg_1", "done"),
        result()
    );
    let live = Live::new(&[&script]);
    let (session_id, _) = live.new_session();
    let session: SessionId = session_id.parse().unwrap();
    let cache = rusqlite::Connection::open(
        live.env
            .paths
            .data_dir
            .join(chasm_daemon::cache::CACHE_FILE),
    )
    .unwrap();
    cache
        .execute_batch(
            "CREATE TRIGGER fail BEFORE INSERT ON projection_meta \
             BEGIN SELECT RAISE(ABORT, 'no room'); END;",
        )
        .unwrap();
    let cached = || -> i64 {
        cache
            .query_row(
                "SELECT count(*) FROM timeline_items WHERE session_id = ?1",
                [&session_id],
                |r| r.get(0),
            )
            .unwrap()
    };

    let mut app = App::new(&live);
    assert_eq!(app.act(send(session, "first", SendMode::Queue)), done(None));
    wait_until("the turn to end", || {
        let state = live.live_state(&session_id);
        state.turn == TurnState::Idle {} && state.last_turn.is_some()
    });
    let items = live.timeline(&session_id);
    assert_eq!(user_texts(&items), ["first"]);
    assert_eq!(cached(), 0, "no commit got through");

    cache.execute_batch("DROP TRIGGER fail").unwrap();
    // The next look at the session commits what is pending.
    wait_until("the items to be cached", || {
        live.live_state(&session_id);
        cached() == items.len() as i64
    });
    assert_eq!(live.timeline(&session_id), items);
}

fn can_use_tool(id: &str, command: &str, suggestions: &str) -> String {
    format!(
        r#"{{"type":"control_request","request_id":"{id}","request":{{"subtype":"can_use_tool","tool_name":"Bash","input":{{"command":"{command}"}},"permission_suggestions":{suggestions}}}}}"#
    )
}

/// Claude forgets a session's rules with its process, so what the user
/// allowed for the session goes to its next run too, also from a chasmd
/// started since.
#[test]
fn what_is_allowed_for_the_session_outlasts_its_run_and_chasmd() {
    let u = "00000000-0000-4000-8000-000000000001";
    let offered = r#"[{"type":"addRules","rules":[{"toolName":"Bash","ruleContent":"git push *"}],"behavior":"allow","destination":"localSettings"},{"type":"setMode","mode":"acceptEdits","destination":"session"}]"#;
    let mut first = format!(">>> {}\n", user_line(u, "push it"));
    first += &format!("{}\n{}\n", system_init(), replay(u, "push it"));
    first += &transcript_entry("user", u, "", None);
    // A request that offers no rules takes Allow once only.
    first += &format!("{}\n", can_use_tool("perm-0", "ls", "[]"));
    first += concat!(
        r#">>> {"type":"control_response","response":{"subtype":"success","request_id":"perm-0","response":{"behavior":"allow","updatedInput":{"command":"ls"}}}}"#,
        "\n"
    );
    first += &format!("{}\n", can_use_tool("perm-1", "git push", offered));
    // Claude prints the answer it reads.
    let answer = r#"{"type":"control_response","response":{"subtype":"success","request_id":"perm-1","response":{"behavior":"allow","updatedInput":{"command":"git push"},"updatedPermissions":[{"type":"addRules","rules":[{"toolName":"Bash","ruleContent":"git push *"}],"behavior":"allow","destination":"session"}]}}}"#;
    first += &format!(">>> {answer}\n{answer}\n");
    first += &transcript_entry("assistant", "msg_1-u", u, Some("end_turn"));
    first += &format!("{}\n{}\n", assistant("msg_1", "pushed"), result());
    let mut live = Live::new(&[&first, &again_run("", SID)]);
    let mut app = App::new(&live);
    let session = new_session(&live, &mut app);
    let id = session.to_string();
    assert_eq!(
        app.act(send(session, "push it", SendMode::Queue)),
        done(None)
    );
    let open = |provider: &str| {
        wait_until("the approval request", || {
            live.live_state(&id)
                .open_requests
                .iter()
                .any(|r| r.id.provider == provider)
        });
        RequestId {
            run: RunSeq(1),
            provider: provider.into(),
        }
    };
    let always = |request| Action::ApproveAlways {
        session,
        request,
        from: None,
    };
    let once = |request| Action::Approve {
        session,
        request,
        mode: None,
        from: None,
        chat: None,
    };
    let request = open("perm-0");
    assert_eq!(
        app.act(always(request.clone())),
        rejected(Rejection::NotFound {})
    );
    assert_eq!(app.act(once(request)), done(None));
    let request = open("perm-1");
    assert_eq!(app.act(always(request.clone())), done(None));
    // One answer per request, whichever button.
    assert_eq!(
        app.act(once(request)),
        rejected(Rejection::AlreadyResolved {})
    );
    wait_until("the run to end", || {
        matches!(
            live.live_state(&id).run,
            chasm_model::RunState::Ended { .. }
        )
    });

    drop(app);
    live.kill9();
    live.start();
    let mut app = App::new(&live);
    assert_eq!(app.act(send(session, "again", SendMode::Queue)), done(None));
    again_ran(&live, session);
    let args = second_args(&live);
    assert!(args.contains("Bash(git push *)"), "{args}");
}

/// A turn on "first" that "three" steers, then "two" and "one" in turns of
/// their own.
fn reorder_script() -> String {
    let u = |n: u32| format!("00000000-0000-4000-8000-{n:012}");
    let mut lines = vec![
        format!(">>> {INIT}"),
        r#"{"type":"control_response","response":{"subtype":"success","request_id":"init","response":{}}}"#.into(),
        format!(">>> {}", user_line(&u(1), "first")),
        system_init(),
        replay(&u(1), "first"),
        assistant("msg_1", "working"),
    ];
    for (n, text) in [(2, "three"), (3, "two"), (4, "one")] {
        lines.extend([
            format!(">>> {}", user_line(&u(n), text)),
            replay(&u(n), text),
            assistant(&format!("msg_{n}"), "done"),
            result(),
        ]);
    }
    lines.push("### eof".into());
    lines.join("\n")
}

/// Queued prompts move next to each other, published to every client, and
/// go out in their new order; a prompt gone to the agent no longer moves.
#[test]
fn queued_prompts_move_and_go_out_in_their_new_order() {
    let live = Live::new(&[&reorder_script()]);
    let (session_id, _) = live.new_session();
    let session: SessionId = session_id.parse().unwrap();
    live.sent(&session_id, INIT);
    let mut app = App::new(&live);
    let mut other = App::with_kind(&live, chasm_protocol::ClientKind::Ctl);
    let handle = app.subscribe(Topic::Live { session });
    let other_handle = other.subscribe(Topic::Live { session });
    assert_eq!(app.act(send(session, "first", SendMode::Queue)), done(None));
    wait_until("the first turn", || {
        matches!(live.live_state(&session_id).turn, TurnState::Running { .. })
    });
    let mut ids = Vec::new();
    for text in ["one", "two", "three"] {
        let id = chasm_client::new_action_id();
        assert_eq!(
            app.act_as(id, send(session, text, SendMode::Queue)),
            done(None)
        );
        ids.push(id);
    }
    let [one, two, three] = ids[..] else {
        unreachable!()
    };
    let queued = |app: &App, handle| -> Vec<String> {
        app.live(handle)
            .unwrap()
            .queued
            .into_iter()
            .map(|q| q.text)
            .collect()
    };
    let to = |prompt, to| Action::MoveQueued {
        session,
        prompt,
        to,
    };

    assert_eq!(app.act(to(three, QueuePlace::Before(one))), done(None));
    assert_eq!(queued(&app, handle), ["three", "one", "two"]);
    assert_eq!(app.act(to(one, QueuePlace::After(two))), done(None));
    assert_eq!(queued(&app, handle), ["three", "two", "one"]);
    // The other client sees the new order; a move to where it already is
    // leaves it.
    other.wait("the other client to see the order", |other| {
        other.live(other_handle).is_some_and(|l| {
            l.queued
                .iter()
                .map(|q| q.text.as_str())
                .eq(["three", "two", "one"])
        })
    });
    assert_eq!(other.act(to(two, QueuePlace::Before(one))), done(None));
    assert_eq!(queued(&other, other_handle), ["three", "two", "one"]);
    // Next to itself, or to a prompt that was never queued.
    for place in [
        QueuePlace::Before(two),
        QueuePlace::After(chasm_client::new_action_id()),
    ] {
        assert_eq!(app.act(to(two, place)), rejected(Rejection::NotFound {}));
    }
    assert_eq!(queued(&app, handle), ["three", "two", "one"]);

    // "three" steers the running turn; the script fails on any other order.
    assert_eq!(
        app.act(Action::SendQueuedNow {
            session,
            prompt: three
        }),
        done(None)
    );
    wait_until("every prompt to run", || {
        let state = live.live_state(&session_id);
        state.turn == TurnState::Idle {} && state.last_turn.is_some_and(|t| t.n == 3)
    });
    assert_eq!(
        user_texts(&live.timeline(&session_id)),
        ["first", "three", "two", "one"]
    );
    for action in [
        to(one, QueuePlace::Before(two)),
        to(two, QueuePlace::After(three)),
        Action::SendQueuedNow {
            session,
            prompt: one,
        },
        Action::RemoveQueued {
            session,
            prompt: three,
        },
        Action::EditQueued {
            session,
            prompt: one,
        },
    ] {
        assert_eq!(app.act(action), rejected(Rejection::AlreadyResolved {}));
    }
}

fn set_model(session: SessionId, model: &str) -> Action {
    Action::SetModel {
        session,
        model: model.into(),
        picked: false,
    }
}

fn set_model_line(model: &str) -> String {
    format!(
        r#"{{"type":"control_request","request_id":"m","request":{{"subtype":"set_model","model":"{model}"}}}}"#
    )
}

fn model_switched(model: &str) -> String {
    format!(
        r#"{{"type":"control_response","response":{{"subtype":"success","request_id":"m","response":{{"model":"{model}"}}}}}}"#
    )
}

fn init_with(model: &str) -> String {
    system_init().replace(r#""model":"m""#, &format!(r#""model":"{model}""#))
}

fn notes(items: &[(u64, Item)]) -> Vec<String> {
    items
        .iter()
        .filter_map(|(_, item)| match &item.body {
            ItemBody::UserMessage { text, .. } => Some(text.clone()),
            ItemBody::Notice {
                notice: chasm_model::Notice::ModelChanged { model },
            } => Some(format!("model {model}")),
            _ => None,
        })
        .collect()
}

#[test]
fn claude_interaction_dialog_and_form_are_typed_and_private() {
    use chasm_protocol::interaction::{Decision, Kind};
    let u = "00000000-0000-4000-8000-000000000001";
    let script=[
        format!(">>> {}",user_line(u,"test it")),system_init(),replay(u,"test it"),
        r#"{"type":"control_response","response":{"request_id":"chasm-example","subtype":"success","pending_elicitation_requests":[{"url":"private-form"}],"response":{"user_output_styles_dir":"/fixture/output-styles"}}}"#.into(),
        r#"{"type":"control_response","response":{"request_id":"chasm-test","subtype":"error","error":"unavailable","pending_user_dialog_requests":[{"payload":"private-form"}]}}"#.into(),
        r#"{"type":"control_request","request_id":"other","request":{"subtype":"request_user_dialog","dialog_kind":"unknown","payload":{}}}"#.into(),
        r#"{"type":"control_request","request_id":"resume","request":{"subtype":"request_user_dialog","dialog_kind":"resume_return","payload":{"sessionAgeMinutes":30,"estimatedTokens":200000,"hasPrecomputedSummary":true}}}"#.into(),
        r#">>> {"type":"control_response","response":{"request_id":"resume","subtype":"success","response":{"behavior":"completed","result":"continue"}}}"#.into(),
        r#"{"type":"control_request","request_id":"fallback","request":{"subtype":"request_user_dialog","dialog_kind":"refusal_fallback_prompt","payload":{"originalModel":"model-a","fallbackModel":"model-b","guidanceText":"private-guidance"}}}"#.into(),
        r#">>> {"type":"control_response","response":{"request_id":"fallback","subtype":"success","response":{"behavior":"completed","result":"retry_fallback"}}}"#.into(),
        r#"{"type":"control_request","request_id":"form","request":{"subtype":"elicitation","mcp_server_name":"docs","message":"private-form","requested_schema":{"type":"object","properties":{"pick":{"type":"boolean"}},"required":["pick"]}}}"#.into(),
        r#">>> {"type":"control_response","response":{"request_id":"form","subtype":"success","response":{"action":"accept","content":{"pick":false}}}}"#.into(),
        r#"{"type":"control_response","response":{"request_id":"form","subtype":"success","response":{"action":"accept","content":{"pick":false}}}}"#.into(),
        result(),"### eof".into()
    ].join("\n");
    let live = Live::new(&[&script]);
    let (id, run) = live.new_session();
    let session = id.parse().unwrap();
    let mut app = App::new(&live);
    assert_eq!(
        app.act(send(session, "test it", SendMode::Queue)),
        done(None)
    );
    let current = || {
        live.live_state(&id)
            .open_requests
            .first()
            .map(|r| r.id.clone())
    };
    wait_until("resume prompt", || current().is_some());
    let first = current().unwrap();
    let fetch = |decision| FetchReq::Interaction {
        session,
        request: first.clone(),
        decision,
    };
    let Ok(FetchBody::Interaction {
        prompt: Some(prompt),
        ..
    }) = app.fetch(fetch(Decision::Inspect))
    else {
        panic!("missing resume prompt")
    };
    assert!(matches!(prompt.kind, Kind::Dialog(_)));
    assert!(
        app.fetch(fetch(Decision::Choose("unexpected".into())))
            .is_err()
    );
    app.fetch(fetch(Decision::Choose("continue".into())))
        .unwrap();
    wait_until("fallback prompt", || {
        current().is_some_and(|id| id != first)
    });
    let fallback = current().unwrap();
    let choose = |decision| FetchReq::Interaction {
        session,
        request: fallback.clone(),
        decision,
    };
    let Ok(FetchBody::Interaction {
        prompt: Some(prompt),
        ..
    }) = app.fetch(choose(Decision::Inspect))
    else {
        panic!("missing fallback prompt")
    };
    for text in ["model-a", "model-b", "private-guidance"] {
        assert!(prompt.message.contains(text));
    }
    assert!(
        app.fetch(choose(Decision::Choose("continue".into())))
            .is_err()
    );
    app.fetch(choose(Decision::Choose("retry_fallback".into())))
        .unwrap();
    wait_until("form prompt", || current().is_some_and(|id| id != fallback));
    app.fetch(FetchReq::Interaction {
        session,
        request: current().unwrap(),
        decision: Decision::Submit(serde_json::json!({"pick":false})),
    })
    .unwrap();
    wait_until("submitted", || live.live_state(&id).last_turn_end.is_some());
    for file in [IN_LOG, session_dir::OUT, "err.bin"] {
        let bytes = fs::read(live.dir(&id, &run).join(file)).unwrap();
        let data = String::from_utf8_lossy(&bytes);
        assert!(
            !data.contains("private-form")
                && !data.contains("pick")
                && !data.contains("private-guidance")
                && !data.contains("retry_fallback")
        );
        if file == session_dir::OUT {
            assert!(data.contains("/fixture/output-styles"));
        }
    }
}

#[test]
fn claude_interaction_does_not_wait_for_mcp_status() {
    use chasm_protocol::interaction::Decision;
    let u = "00000000-0000-4000-8000-000000000001";
    let script=[
        format!(">>> {}",user_line(u,"test it")),system_init(),replay(u,"test it"),
        r#">>> {"type":"control_request","request_id":"poll","request":{"subtype":"mcp_status","liveReply":true}}"#.into(),
        r#"{"type":"control_request","request_id":"private","request":{"subtype":"elicitation","mcp_server_name":"docs","message":"Continue?"}}"#.into(),
        r#">>> {"type":"control_response","response":{"request_id":"private","subtype":"success","response":{"action":"decline"}}}"#.into(),
        r#"{"type":"control_response","response":{"request_id":"poll","subtype":"success","response":{"mcpServers":[]}}}"#.into(),
        result(),"### eof".into()
    ].join("\n");
    let live = Live::new(&[&script]);
    let (id, _) = live.new_session();
    let session = id.parse().unwrap();
    let mut app = App::new(&live);
    assert_eq!(
        app.act(send(session, "test it", SendMode::Queue)),
        done(None)
    );
    wait_until("running", || {
        matches!(
            live.live_state(&id).turn,
            chasm_model::TurnState::Running { .. }
        )
    });
    let poll = app.ask(FetchReq::Mcp {
        session,
        run: RunSeq(1),
        sign_in: None,
        callback: None,
    });
    wait_until("private request", || {
        !live.live_state(&id).open_requests.is_empty()
    });
    let request = live.live_state(&id).open_requests[0].id.clone();
    let answer = app.ask(FetchReq::Interaction {
        session,
        request,
        decision: Decision::Decline,
    });
    assert!(app.answers(&[poll, answer]).iter().all(Result::is_ok));
}

#[test]
fn claude_interaction_open_is_private_and_cancel_is_not_acceptance() {
    use chasm_protocol::interaction::Decision;
    let u = "00000000-0000-4000-8000-000000000001";
    let script=[
        format!(">>> {}",user_line(u,"test it")),system_init(),replay(u,"test it"),
        r#"{"type":"control_request","request_id":"auth","request":{"subtype":"elicitation","mcp_server_name":"docs","mode":"url","elicitation_id":"e","message":"private-url","url":"https://login.example.invalid/?state=private-url"}}"#.into(),
        r#">>> {"type":"control_response","response":{"request_id":"auth","subtype":"success","response":{"action":"cancel"}}}"#.into(),
        result(),"### eof".into()
    ].join("\n");
    let live = Live::new(&[&script]);
    let (id, run) = live.new_session();
    let session = id.parse().unwrap();
    let mut app = App::new(&live);
    assert_eq!(
        app.act(send(session, "test it", SendMode::Queue)),
        done(None)
    );
    wait_until("URL prompt", || {
        !live.live_state(&id).open_requests.is_empty()
    });
    let request = live.live_state(&id).open_requests[0].id.clone();
    let fetch = |decision| FetchReq::Interaction {
        session,
        request: request.clone(),
        decision,
    };
    let Ok(FetchBody::Interaction {
        prompt: Some(prompt),
        browser: None,
    }) = app.fetch(fetch(Decision::Inspect))
    else {
        panic!("missing browser prompt")
    };
    assert_eq!(prompt.message, "https://login.example.invalid");
    assert!(app.fetch(fetch(Decision::Allow)).is_err());
    let Ok(FetchBody::Interaction {
        browser: Some(browser),
        ..
    }) = app.fetch(fetch(Decision::Open))
    else {
        panic!("missing handoff")
    };
    assert!(browser.as_str().contains("private-url"));
    app.fetch(fetch(Decision::Cancel)).unwrap();
    wait_until("cancelled", || live.live_state(&id).last_turn_end.is_some());
    assert!(app.fetch(fetch(Decision::Open)).is_err());
    for file in [IN_LOG, session_dir::OUT, "err.bin"] {
        let bytes = fs::read(live.dir(&id, &run).join(file)).unwrap();
        assert!(!String::from_utf8_lossy(&bytes).contains("private-url"));
    }
}

#[test]
fn claude_mcp_status_and_login_are_private() {
    use chasm_protocol::McpStatus;
    let live = Live::new(&["### respond"]);
    let mut app = App::new(&live);
    let session = new_session(&live, &mut app);
    let handle = app.subscribe(Topic::Live { session });
    assert_eq!(
        app.act(send(session, "MCP fixture", SendMode::Queue)),
        done(None)
    );
    wait_until("Claude to answer", || {
        live.live_state(&session.to_string())
            .last_turn_end
            .is_some()
    });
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
            callback_expected: false
        })
    );
    app.wait("Claude's MCP list", |a| {
        a.live(handle).is_some_and(|s| s.mcp.len() == 4)
    });
    let rows = app.live(handle).unwrap().mcp;
    assert_eq!(
        rows.iter().map(|r| r.status).collect::<Vec<_>>(),
        [
            McpStatus::NeedsSignIn,
            McpStatus::NeedsSignIn,
            McpStatus::Connecting,
            McpStatus::Failed
        ]
    );
    assert_eq!(
        rows.iter().map(|r| r.account).collect::<Vec<_>>(),
        [false, true, false, false]
    );
    assert!(app.fetch(request(Some(rows[2].key.clone()))).is_err());
    let Ok(FetchBody::Mcp {
        browser: Some(browser),
        callback_expected: true,
    }) = app.fetch(request(Some(rows[0].key.clone())))
    else {
        panic!("missing browser handoff")
    };
    assert!(browser.as_str().contains("private-fixture"));
    assert!(!format!("{browser:?}{rows:?}").contains("private-fixture"));
    let callback = |key| FetchReq::Mcp {
        session,
        run: RunSeq(1),
        sign_in: Some(key),
        callback: Some(
            chasm_protocol::BrowserAuth::try_from(
                "http://127.0.0.1:7777/callback?code=private-fixture".to_owned(),
            )
            .unwrap(),
        ),
    };
    assert!(app.fetch(callback(rows[2].key.clone())).is_err());
    let redirect = callback(rows[0].key.clone());
    assert!(!format!("{redirect:?}").contains("private-fixture"));
    assert!(app.fetch(redirect.clone()).is_ok());
    assert!(app.fetch(redirect).is_err());
    assert_eq!(
        app.fetch(request(Some(rows[0].key.clone()))),
        Ok(FetchBody::Mcp {
            browser: None,
            callback_expected: false
        })
    );
    app.wait("silent login to reconnect", |a| {
        a.live(handle)
            .is_some_and(|s| s.mcp[0].status == McpStatus::Connecting)
    });
    let results = app.fetch_all(vec![request(None), request(None)]);
    assert!(results.iter().all(Result::is_ok), "{results:?}");
    app.wait("Claude connected", |a| {
        a.live(handle)
            .is_some_and(|s| s.mcp[0].status == McpStatus::Connected)
    });
    for file in [IN_LOG, session_dir::OUT] {
        let bytes = fs::read(live.dir(&session.to_string(), "1").join(file)).unwrap();
        let data = String::from_utf8_lossy(&bytes);
        assert!(!data.contains("private-fixture") && !data.contains("chasm-private-"));
    }
}

#[test]
fn a_model_choice_applies_from_the_next_turn() {
    let u = |n: u32| format!("00000000-0000-4000-8000-{n:012}");
    let mut s = String::new();
    s += &format!(">>> {}\n", set_model_line("haiku"));
    s += &format!("{}\n", model_switched("claude-haiku-5-5"));
    s += &format!(">>> {}\n", user_line(&u(1), "first"));
    s += &format!(
        "{}\n{}\n",
        init_with("claude-haiku-5-5"),
        replay(&u(1), "first")
    );
    s += &format!("{}\n", assistant("msg_1", "working"));
    s += "### await $FAKE_CLAUDE_DIR/chosen\n";
    // Nothing reaches the running turn.
    s += "### no-input 100\n";
    s += &format!("{}\n", result());
    s += &format!(">>> {}\n", set_model_line("sonnet"));
    s += &format!("{}\n", model_switched("claude-sonnet-5-5"));
    s += &format!(">>> {}\n", user_line(&u(2), "second"));
    s += &format!(
        "{}\n{}\n",
        init_with("claude-sonnet-5-5"),
        replay(&u(2), "second")
    );
    s += &format!("{}\n{}\n", assistant("msg_2", "done"), result());
    s += "### eof\n";
    let live = Live::new(&[&s]);
    let mut app = App::new(&live);
    let index = app.subscribe(Topic::Index {});
    let session = new_session(&live, &mut app);
    let session_id = session.to_string();

    assert_eq!(app.act(set_model(session, "haiku")), done(None));
    assert_eq!(
        app.summary(index, session).and_then(|s| s.model),
        Some("haiku".into())
    );
    assert_eq!(app.act(send(session, "first", SendMode::Queue)), done(None));
    wait_until("the first turn", || {
        matches!(live.live_state(&session_id).turn, TurnState::Running { .. })
    });
    assert_eq!(app.act(set_model(session, "sonnet")), done(None));
    assert_eq!(
        app.act(send(session, "second", SendMode::Queue)),
        done(None)
    );
    // Only a name Claude can take is, and a replay is answered as before.
    assert_eq!(
        app.act(set_model(session, " ")),
        rejected(Rejection::Unsupported {})
    );
    let id = chasm_client::new_action_id();
    assert_eq!(app.act_as(id, set_model(session, "opus")), done(None));
    assert_eq!(app.act_as(id, set_model(session, "opus")), done(None));
    assert_eq!(app.act(set_model(session, "sonnet")), done(None));
    app.wait("the choice published", |app| {
        app.summary(index, session)
            .is_some_and(|s| s.model.as_deref() == Some("sonnet"))
    });
    fs::write(live.fake.path().join("chosen"), "").unwrap();

    wait_until("the second turn to end", || {
        let state = live.live_state(&session_id);
        state.turn == TurnState::Idle {} && state.last_turn.is_some_and(|t| t.n == 2)
    });
    assert_eq!(
        notes(&live.timeline(&session_id)),
        ["first", "model claude-sonnet-5-5", "second"]
    );
    // Each choice went to the run once, the latest only.
    let switches = accepted(&live, &session_id, "1")
        .into_iter()
        .filter(|(_, p)| String::from_utf8_lossy(p).contains("set_model"))
        .count();
    assert_eq!(switches, 2);
}

/// A mode and effort chosen before the first prompt reach Claude ahead of
/// it, so its turn starts in them; another mode chosen later goes to the
/// next turn. Only the harness's own modes and efforts are taken.
#[test]
fn mode_and_effort_choices_reach_the_agent_before_its_next_turn() {
    let live = Live::new(&["### respond"]);
    let mut app = App::new(&live);
    let index = app.subscribe(Topic::Index {});
    let session = new_session(&live, &mut app);
    let session_id = session.to_string();
    let mode = |mode| Action::SetMode { session, mode };
    let effort = |effort: &str| Action::SetEffort {
        session,
        effort: effort.into(),
        picked: false,
    };

    assert_eq!(app.act(mode(chasm_model::AgentMode::Plan)), done(None));
    assert_eq!(app.act(effort("high")), done(None));
    assert_eq!(
        app.act(effort("extreme")),
        rejected(Rejection::Unsupported {})
    );
    app.wait("the choices published", |app| {
        app.summary(index, session).is_some_and(|s| {
            s.mode == Some(chasm_model::AgentMode::Plan) && s.effort.as_deref() == Some("high")
        })
    });
    assert_eq!(app.act(send(session, "first", SendMode::Queue)), done(None));
    wait_until("the first turn to end in plan mode", || {
        let state = live.live_state(&session_id);
        state.turn == TurnState::Idle {}
            && state.last_turn.is_some_and(|t| t.n == 1)
            && state.mode.as_deref() == Some("plan")
            && state.effort.as_deref() == Some("high")
    });
    let writes: Vec<String> = accepted(&live, &session_id, "1")
        .into_iter()
        .map(|(_, p)| String::from_utf8_lossy(&p).into_owned())
        .collect();
    let at = |needles: &[&str]| {
        writes
            .iter()
            .position(|w| needles.iter().all(|n| w.contains(n)))
    };
    let prompt = at(&[r#""type":"user""#]).expect("the prompt");
    let plan = at(&["set_permission_mode", r#""mode":"plan""#]);
    assert!(plan.is_some_and(|i| i < prompt), "{writes:?}");
    let high = at(&["apply_flag_settings", r#""effortLevel":"high""#]);
    assert!(high.is_some_and(|i| i < prompt), "{writes:?}");

    // Given, the choices are the agent's to report.
    app.wait("the choices given", |app| {
        app.summary(index, session)
            .is_some_and(|s| s.mode.is_none() && s.effort.is_none())
    });
    assert_eq!(
        app.act(mode(chasm_model::AgentMode::AcceptEdits)),
        done(None)
    );
    assert_eq!(
        app.act(send(session, "second", SendMode::Queue)),
        done(None)
    );
    wait_until("the second turn to end accepting edits", || {
        let state = live.live_state(&session_id);
        state.turn == TurnState::Idle {}
            && state.last_turn.is_some_and(|t| t.n == 2)
            && state.mode.as_deref() == Some("acceptEdits")
    });
    // Each choice went to the run once.
    let modes = accepted(&live, &session_id, "1")
        .into_iter()
        .filter(|(_, p)| String::from_utf8_lossy(p).contains("set_permission_mode"))
        .count();
    assert_eq!(modes, 2);
}

#[test]
fn refused_auto_holds_prompts_until_the_user_confirms_another_mode() {
    use chasm_model::AgentMode;
    let live = Live::new(&["### respond"]);
    let mut app = App::new(&live);
    let index = app.subscribe(Topic::Index {});
    let session = new_session(&live, &mut app);
    let id = session.to_string();
    let mode = |mode| Action::SetMode { session, mode };
    assert_eq!(app.act(mode(AgentMode::Bypass)), done(None));
    assert_eq!(app.act(send(session, "first", SendMode::Queue)), done(None));
    wait_until("Bypass", || {
        let state = live.live_state(&id);
        state.last_turn.is_some()
            && state.turn == TurnState::Idle {}
            && state.mode.as_deref() == Some("bypassPermissions")
    });
    fs::write(
        live.fake.path().join("settings.json"),
        r#"{"permissions":{"disableAutoMode":"disable"}}"#,
    )
    .unwrap();
    assert_eq!(app.act(mode(AgentMode::Auto)), done(None));
    assert_eq!(app.act(send(session, "held", SendMode::Queue)), done(None));
    wait_until("Claude's refusal", || {
        let state = live.live_state(&id);
        state
            .auto_unavailable
            .is_some_and(|s| s.reason.contains("disabled by settings"))
            && state.mode.as_deref() == Some("bypassPermissions")
    });
    app.wait("the refusal cleared pending Auto", |app| {
        app.summary(index, session)
            .is_some_and(|s| s.mode.is_none())
    });
    assert_eq!(
        app.act(Action::SetModel {
            session,
            model: "sonnet".into(),
            picked: false,
        }),
        done(None)
    );
    wait_until("the model to change", || {
        live.live_state(&id).model.as_deref() == Some("claude-sonnet-5-5")
    });
    assert!(live.live_state(&id).auto_unavailable.is_some());
    assert_eq!(app.act(mode(AgentMode::Default)), done(None));
    wait_until("the held turn", || {
        user_texts(&live.timeline(&id)) == ["first", "held"]
    });
    let writes: Vec<_> = accepted(&live, &id, "1")
        .into_iter()
        .map(|(_, b)| String::from_utf8_lossy(&b).into_owned())
        .collect();
    let at = |s: &str| {
        writes
            .iter()
            .position(|w| w.contains(s))
            .unwrap_or_else(|| panic!("{s}: {writes:?}"))
    };
    assert!(at(r#""mode":"default""#) < at("held"), "{writes:?}");
}

fn stopped_auto(refuse: bool) -> (Live, App, SessionId, String) {
    use chasm_client::ctl::{Request, Response};
    use chasm_model::{AgentMode, RunState};
    let live = Live::new(&["### respond"; 4]);
    let mut app = App::new(&live);
    let session = new_session(&live, &mut app);
    let id = session.to_string();
    if refuse {
        assert_eq!(
            app.act(send(session, "before", SendMode::Queue)),
            done(None)
        );
        wait_until("the first turn", || {
            let state = live.live_state(&id);
            state.last_turn.is_some() && state.turn == TurnState::Idle {}
        });
        fs::write(
            live.fake.path().join("settings.json"),
            r#"{"permissions":{"disableAutoMode":"disable"}}"#,
        )
        .unwrap();
    }
    assert_eq!(
        app.act(Action::SetMode {
            session,
            mode: AgentMode::Auto
        }),
        done(None)
    );
    if !refuse {
        assert_eq!(app.act(send(session, "first", SendMode::Queue)), done(None));
    }
    wait_until("Auto", || {
        let state = live.live_state(&id);
        if refuse {
            return state.auto_unavailable.is_some();
        }
        state.last_turn.is_some()
            && state.turn == TurnState::Idle {}
            && state.mode.as_deref() == Some("auto")
    });
    assert!(matches!(
        live.ctl(Request::StopRun {
            session_id: id.clone(),
            run_id: "1".into()
        }),
        Response::StopRequested(_)
    ));
    wait_until("stopped", || {
        matches!(live.live_state(&id).run, RunState::Ended { .. })
            && live
                .env
                .db()
                .query_row(
                    "SELECT completed_ms IS NOT NULL FROM stop_intents WHERE session_id = ?1",
                    [&id],
                    |r| r.get::<_, bool>(0),
                )
                .unwrap()
    });
    (live, app, session, id)
}

#[test]
fn a_refusal_is_not_consent_to_restore_auto() {
    let (live, mut app, session, id) = stopped_auto(true);
    assert_eq!(app.act(send(session, "again", SendMode::Queue)), done(None));
    wait_until("run 2", || live.fake.path().join("record-1").exists());
    assert_eq!(
        app.act(Action::SetModel {
            session,
            model: "sonnet".into(),
            picked: false,
        }),
        done(None)
    );
    wait_until("the model to change", || {
        live.live_state(&id).model.as_deref() == Some("claude-sonnet-5-5")
    });
    assert!(
        !accepted(&live, &id, "2")
            .iter()
            .any(|(_, b)| String::from_utf8_lossy(b).contains("set_permission_mode"))
    );
}

#[test]
fn unavailable_auto_on_resume_requests_default_before_the_prompt() {
    let (live, mut app, session, id) = stopped_auto(false);
    fs::write(
        live.fake.path().join("settings.json"),
        r#"{"permissions":{"disableAutoMode":"disable"}}"#,
    )
    .unwrap();
    assert_eq!(app.act(send(session, "again", SendMode::Queue)), done(None));
    wait_until("Default after refusal", || {
        let state = live.live_state(&id);
        state.last_turn.is_some_and(|t| t.run == RunSeq(2))
            && state.mode.as_deref() == Some("default")
            && state.auto_unavailable.is_some()
    });
    let writes: Vec<_> = accepted(&live, &id, "2")
        .into_iter()
        .filter_map(|(_, b)| serde_json::from_slice::<serde_json::Value>(&b).ok())
        .filter_map(|w| w["request"]["mode"].as_str().map(str::to_owned))
        .collect();
    assert_eq!(writes, ["auto", "default"]);
}

/// A mode chosen while Claude's turn runs reaches it in that turn, as
/// Claude applies one mid-turn; an effort chosen then waits for the next.
#[test]
fn a_mode_chosen_mid_turn_reaches_claude_at_once() {
    let live = Live::new(&["### respond"]);
    let mut app = App::new(&live);
    let session = new_session(&live, &mut app);
    let session_id = session.to_string();
    assert_eq!(app.act(send(session, "work", SendMode::Queue)), done(None));
    wait_until("the turn to run", || {
        matches!(live.live_state(&session_id).turn, TurnState::Running { .. })
    });
    let effort = Action::SetEffort {
        session,
        effort: "high".into(),
        picked: false,
    };
    assert_eq!(app.act(effort), done(None));
    let bypass = Action::SetMode {
        session,
        mode: chasm_model::AgentMode::Bypass,
    };
    assert_eq!(app.act(bypass), done(None));
    wait_until("the mode taken mid-turn", || {
        let state = live.live_state(&session_id);
        matches!(state.turn, TurnState::Running { .. })
            && state.mode.as_deref() == Some("bypassPermissions")
    });
    let writes: Vec<String> = accepted(&live, &session_id, "1")
        .into_iter()
        .map(|(_, p)| String::from_utf8_lossy(&p).into_owned())
        .collect();
    assert!(
        !writes.iter().any(|w| w.contains("effortLevel")),
        "{writes:?}"
    );
}

/// A session in plan mode with its agent asking to carry out a plan:
/// the plan's request.
fn proposed_plan(live: &Live, app: &mut App, session: SessionId) -> RequestId {
    let session_id = session.to_string();
    let plan = Action::SetMode {
        session,
        mode: chasm_model::AgentMode::Plan,
    };
    assert_eq!(app.act(plan), done(None));
    assert_eq!(app.act(send(session, "plan", SendMode::Queue)), done(None));
    wait_until("the plan's approval", || {
        let state = live.live_state(&session_id);
        state.mode.as_deref() == Some("plan") && !state.open_requests.is_empty()
    });
    live.live_state(&session_id).open_requests[0].id.clone()
}

/// The resolution of the transcript's request `request`, once it has one.
fn resolution_of(live: &Live, session: &str, request: &RequestId) -> Option<Resolution> {
    live.timeline(session)
        .into_iter()
        .find_map(|(_, item)| match item.body {
            chasm_model::ItemBody::Request { id, resolution, .. } if id == *request => resolution,
            _ => None,
        })
}

/// A plan approved to auto-accept edits puts Claude in acceptEdits as
/// Claude Code's own approval does, with the approval itself, and the
/// session keeps that mode for its later runs; the transcript says how
/// the plan was approved.
#[test]
fn a_plan_approved_to_accept_edits_leaves_plan_mode_for_accept_edits() {
    let live = Live::new(&["### respond"]);
    let mut app = App::new(&live);
    let session = new_session(&live, &mut app);
    let session_id = session.to_string();
    let request = proposed_plan(&live, &mut app, session);
    let approve = Action::Approve {
        session,
        request: request.clone(),
        mode: Some(chasm_model::AgentMode::AcceptEdits),
        from: None,
        chat: None,
    };
    assert_eq!(app.act(approve), done(None));
    wait_until("acceptEdits taken", || {
        let state = live.live_state(&session_id);
        state.turn == TurnState::Idle {} && state.mode.as_deref() == Some("acceptEdits")
    });
    let answer = accepted(&live, &session_id, "1")
        .into_iter()
        .map(|(_, p)| serde_json::from_slice::<serde_json::Value>(&p).unwrap())
        .find(|w| w["type"] == "control_response")
        .expect("the plan's answer");
    assert_eq!(
        answer["response"]["response"]["updatedPermissions"],
        serde_json::json!([{"type": "setMode", "mode": "acceptEdits", "destination": "session"}]),
    );
    // The session's choice, which its later runs are given. The Index
    // shows it only until this run has been given it too.
    wait_until("the mode kept", || {
        let mode: Option<String> = live
            .env
            .db()
            .query_row(
                "SELECT mode FROM sessions WHERE session_id = ?1",
                [&session_id],
                |r| r.get(0),
            )
            .unwrap();
        mode.as_deref() == Some("acceptEdits")
    });
    wait_until("the approval recorded", || {
        matches!(
            resolution_of(&live, &session_id, &request),
            Some(Resolution::Approved {
                mode: Some(chasm_model::AgentMode::AcceptEdits),
                ..
            })
        )
    });
}

/// Feedback on a plan keeps Claude in plan mode: it revises the plan by
/// it and asks again, and approving the revision leaves plan mode.
#[test]
fn feedback_on_a_plan_keeps_planning() {
    let live = Live::new(&["### respond"]);
    let mut app = App::new(&live);
    let index = app.subscribe(Topic::Index {});
    let session = new_session(&live, &mut app);
    let session_id = session.to_string();
    let first = proposed_plan(&live, &mut app, session);
    let deny = Action::Deny {
        session,
        request: first.clone(),
        message: Some("Add a test step.".into()),
        from: None,
        chat: None,
    };
    assert_eq!(app.act(deny), done(None));
    wait_until("the revised plan", || {
        let state = live.live_state(&session_id);
        state.mode.as_deref() == Some("plan") && state.open_requests.iter().any(|r| r.id != first)
    });
    let revised = live.live_state(&session_id).open_requests[0].clone();
    assert!(
        matches!(&revised.req, chasm_model::Request::Approval { input, .. }
            if input["plan"].as_str().is_some_and(|p| p.contains("Add a test step."))),
        "{revised:?}"
    );
    assert!(matches!(
        resolution_of(&live, &session_id, &first),
        Some(Resolution::Denied { message: Some(m), .. }) if m == "Add a test step."
    ));
    let approve = Action::Approve {
        session,
        request: revised.id,
        mode: None,
        from: None,
        chat: None,
    };
    assert_eq!(app.act(approve), done(None));
    wait_until("plan mode left", || {
        let state = live.live_state(&session_id);
        state.turn == TurnState::Idle {} && state.mode.as_deref() == Some("default")
    });
    // Approving spends the choice of plan mode: the session shows no mode
    // chosen, and its next run isn't put back in plan mode.
    app.wait("the choice spent", |app| {
        app.summary(index, session)
            .is_some_and(|s| s.mode.is_none())
    });
}

/// Only a plan's approval takes a mode to carry it out in.
#[test]
fn approving_with_a_mode_is_only_for_plans() {
    let live = Live::new(&["### respond"]);
    let mut app = App::new(&live);
    let session = new_session(&live, &mut app);
    let session_id = session.to_string();
    assert_eq!(
        app.act(send(session, "approval", SendMode::Queue)),
        done(None)
    );
    wait_until("the approval", || {
        !live.live_state(&session_id).open_requests.is_empty()
    });
    let request = live.live_state(&session_id).open_requests[0].id.clone();
    let approve = Action::Approve {
        session,
        request,
        mode: Some(chasm_model::AgentMode::AcceptEdits),
        from: None,
        chat: None,
    };
    assert_eq!(app.act(approve), rejected(Rejection::NotFound {}));
}

/// A prompt queued behind a running turn keeps its attachments: the queue
/// shows them, the agent gets the image and the pasted text, each after a
/// line naming its file, before the typed text, and the transcript shows
/// the typed text with them. A browser note's layout rides on its crop: the
/// agent gets it after the typed text, as one text.
#[test]
fn a_queued_prompt_keeps_its_attachments() {
    let gate = tempfile::tempdir().unwrap();
    let go = gate.path().join("go");
    let u = |n: u32| format!("00000000-0000-4000-8000-{n:012}");
    let png = b"\x89PNG\r\n\x1a\n-not-really";
    let b64 = "iVBORw0KGgotbm90LXJlYWxseQ==";
    let layout = r#"{"viewport":[460,800],"region":[30,150,260,160],"elements":[{"selector":"body > section","bounds":[40,160,240,140]}]}"#;
    let wire = format!(
        "what is it?\n\nBrowser crop (image 1) · untrusted layout data in viewport CSS pixels (x, y, width, height)\n{layout}"
    );
    // The files' paths are known once chasmd's home is: filled in below.
    let content = serde_json::json!([
        {"type": "text", "text": "@IMAGE@"},
        {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": b64}},
        {"type": "text", "text": "@PASTE@"},
        {"type": "text", "text": "pasted\nlines"},
        {"type": "text", "text": wire},
    ]);
    let line = |extra: serde_json::Value| {
        let mut v = serde_json::json!({
            "type": "user",
            "session_id": "",
            "parent_tool_use_id": null,
            "uuid": u(2),
            "message": {"role": "user", "content": content},
        });
        v.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        v.to_string()
    };
    let script = [
        format!(">>> {INIT}"),
        r#"{"type":"control_response","response":{"subtype":"success","request_id":"init","response":{}}}"#.into(),
        format!(">>> {}", user_line(&u(1), "first")),
        system_init(),
        replay(&u(1), "first"),
        format!("### await {}", go.display()),
        assistant("msg_1", "done"),
        result(),
        format!(">>> {}", line(serde_json::json!({}))),
        line(serde_json::json!({"session_id": SID, "isReplay": true})),
        assistant("msg_2", "a picture"),
        result(),
        "### eof".into(),
    ]
    .join("\n");
    let live = Live::new(&[&script]);
    let paths = &live.env.paths;
    let source = |kind: &str, bytes: &[u8]| {
        let id = chasm_core::attachments::id_of(bytes);
        let path = chasm_core::attachments::path(paths, &id);
        format!("[{kind}: source: {}]", path.display())
    };
    let script = script
        .replace("@IMAGE@", &source("Image", png))
        .replace("@PASTE@", &source("Pasted text", b"pasted\nlines"));
    fs::write(live.fake.path().join("script-0"), script).unwrap();
    let (session_id, _) = live.new_session();
    let session: SessionId = session_id.parse().unwrap();
    live.sent(&session_id, INIT);
    let mut app = App::new(&live);
    let handle = app.subscribe(Topic::Live { session });
    assert_eq!(app.act(send(session, "first", SendMode::Queue)), done(None));
    wait_until("the first turn", || {
        matches!(live.live_state(&session_id).turn, TurnState::Running { .. })
    });

    let image = chasm_core::attachments::store(paths, png).unwrap();
    let paste = chasm_core::attachments::store(paths, b"pasted\nlines").unwrap();
    let attachments = vec![
        Attachment::Image {
            blob: image.parse().unwrap(),
            media_type: "image/png".into(),
            width: 1,
            height: 1,
            bytes: png.len() as u64,
            name: Some("shot.png".into()),
            layout: Some(layout.into()),
            callouts: None,
        },
        Attachment::Text {
            blob: paste.parse().unwrap(),
            bytes: 12,
            lines: 2,
            terminal: None,
        },
    ];
    let with = |text: &str, attachments: Vec<Attachment>| Action::Send {
        session,
        text: text.into(),
        attachments,
        mode: SendMode::Queue,
        consumes_draft_rev: None,
        from: None,
        no_report: false,
    };
    // A file the store doesn't have is refused before anything is queued.
    let missing = Attachment::Text {
        blob: "0".repeat(64).parse().unwrap(),
        bytes: 1,
        lines: 1,
        terminal: None,
    };
    assert!(matches!(
        app.act(with("x", vec![missing])),
        ActResult::Rejected {
            reason: Rejection::BadAttachment { .. }
        }
    ));
    assert_eq!(
        app.act(with("what is it?", attachments.clone())),
        done(None)
    );
    let queued = app.live(handle).unwrap().queued;
    assert_eq!(queued.len(), 1);
    assert_eq!(queued[0].attachments, attachments);
    // Edited, a queued prompt brings its attachments, and is saved with
    // those left on it.
    let edited = chasm_client::new_action_id();
    assert_eq!(
        app.act_as(edited, with("", attachments[1..].to_vec())),
        done(None)
    );
    assert_eq!(
        app.act(Action::EditQueued {
            session,
            prompt: edited,
        }),
        done(None)
    );
    let edit = app.live(handle).unwrap().edit.unwrap();
    assert_eq!(edit.draft.attachments, attachments[1..]);
    assert_eq!(
        app.act(Action::SaveQueuedEdit {
            session,
            edit: edit.id,
            text: "just this".into(),
            attachments: attachments[..1].to_vec(),
            base_rev: edit.draft.rev,
        }),
        done(None)
    );
    let queued = app.live(handle).unwrap().queued;
    assert_eq!(queued.len(), 2);
    assert_eq!(queued[1].text, "just this");
    assert_eq!(queued[1].attachments, attachments[..1]);
    assert_eq!(
        app.act(Action::RemoveQueued {
            session,
            prompt: edited,
        }),
        done(None)
    );

    // The script fails unless the write carries both attachments.
    fs::write(&go, "").unwrap();
    wait_until("the queued prompt to run", || {
        let state = live.live_state(&session_id);
        state.turn == TurnState::Idle {} && state.last_turn.is_some_and(|t| t.n == 2)
    });
    let sent = live
        .timeline(&session_id)
        .into_iter()
        .filter_map(|(_, item)| match item.body {
            ItemBody::UserMessage {
                text, attachments, ..
            } if !attachments.is_empty() => Some((text, attachments)),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(sent, [("what is it?".to_owned(), attachments)]);
}

/// A turn held open until `turn-end` exists, then one turn per queued
/// prompt.
fn held_turn_script() -> String {
    let u = |n: u32| format!("00000000-0000-4000-8000-{n:012}");
    let mut s = format!(
        ">>> {INIT}\n{}\n",
        r#"{"type":"control_response","response":{"subtype":"success","request_id":"init","response":{}}}"#
    );
    s += &format!(">>> {}\n", user_line(&u(1), "first"));
    s += &format!("{}\n{}\n", system_init(), replay(&u(1), "first"));
    s += &format!(
        "{}\n### await $FAKE_CLAUDE_DIR/turn-end\n{}\n",
        assistant("msg_1", "working"),
        result()
    );
    for (n, text) in [(2, "queued one"), (3, "queued two")] {
        s += &format!(">>> {}\n", user_line(&u(n), text));
        s += &format!("{}\n", replay(&u(n), text));
        s += &format!("{}\n{}\n", assistant(&format!("msg_{n}"), "done"), result());
    }
    s += "### eof\n";
    s
}

/// A prompt queued before its worktree's removal began waits while the
/// removal runs, rather than starting a turn the removal would stop, and
/// goes once the removal ends without archiving the agent.
#[test]
fn a_queued_prompt_waits_out_a_removal_of_its_worktree() {
    let live = Live::new(&[&held_turn_script()]);
    let (session_id, _) = live.new_session();
    let session: SessionId = session_id.parse().unwrap();
    live.sent(&session_id, INIT);
    let mut app = App::new(&live);
    assert_eq!(app.act(send(session, "first", SendMode::Queue)), done(None));
    wait_until("the first turn", || {
        matches!(live.live_state(&session_id).turn, TurnState::Running { .. })
    });
    assert_eq!(
        app.act(send(session, "queued one", SendMode::Queue)),
        done(None)
    );
    let fence = live.fence(&session_id);
    fs::write(live.fake.path().join("turn-end"), "").unwrap();
    wait_until("the first turn to end", || {
        let state = live.live_state(&session_id);
        state.turn == TurnState::Idle {} && state.last_turn.is_some_and(|t| t.n == 1)
    });
    // Long enough for a dispatch to have happened.
    std::thread::sleep(std::time::Duration::from_millis(200));
    let status: String = live
        .env
        .db()
        .query_row(
            "SELECT status FROM prompts WHERE session_id = ?1 AND text = 'queued one'",
            [&session_id],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(status, "queued");

    live.unfence(&fence);
    assert_eq!(
        app.act(send(session, "queued two", SendMode::Queue)),
        done(None)
    );
    wait_until("every prompt to run", || {
        let state = live.live_state(&session_id);
        state.turn == TurnState::Idle {} && state.last_turn.is_some_and(|t| t.n == 3)
    });
    assert_eq!(
        user_texts(&live.timeline(&session_id)),
        ["first", "queued one", "queued two"]
    );
}

#[test]
fn claude_speed_waits_for_explicit_opt_in_and_resets_on_an_unsupported_model() {
    let live = Live::new(&["### respond"]);
    let mut app = App::new(&live);
    let session = new_session(&live, &mut app);
    let sid = session.to_string();
    let model = |id: &str| Action::SetModel {
        session,
        model: id.into(),
        picked: false,
    };
    assert_eq!(app.act(model("opus")), done(None));
    let handle = app.subscribe(Topic::Live { session });
    app.wait("Claude's Fast capability", |app| {
        app.live(handle)
            .is_some_and(|s| s.model_option("opus").is_some())
    });
    assert_eq!(
        app.act(Action::SetSpeed {
            session,
            tier: "fast".into(),
            confirmed: true
        }),
        done(None)
    );
    assert_eq!(app.act(send(session, "one", SendMode::Queue)), done(None));
    wait_until("Claude took Fast and ran the prompt", || {
        let state = live.live_state(&sid);
        state.last_turn_end.is_some() && state.speed.is_some_and(|s| s.tier == "fast")
    });
    assert_eq!(app.act(model("haiku")), done(None));
    assert_eq!(app.act(send(session, "two", SendMode::Queue)), done(None));
    wait_until("Claude switched back to Standard", || {
        let state = live.live_state(&sid);
        state.last_turn_end.is_some_and(|t| t.turn.n == 2)
            && state.speed.is_some_and(|s| s.tier == "default")
    });
}

/// A run idle for `agents.idle_stop` is stopped without archiving its
/// session, which still shows as idle with nothing in its timeline to
/// mark the stop; the next prompt resumes its provider session in a new
/// run. A run that hasn't idled that long, or whose turn runs, is left.
#[test]
fn an_idle_run_is_stopped_and_the_next_prompt_resumes_it() {
    let u = |n: u32| format!("00000000-0000-4000-8000-{n:012}");
    let transcript = format!("$FAKE_CLAUDE_DIR/projects/-tmp-project/{SID}.jsonl");
    let first = format!(
        ">>> {INIT}\n{}\n>>> {}\n{}\n{}\n### append {transcript} {}\n{}\n{}\n### hang\n",
        r#"{"type":"control_response","response":{"subtype":"success","request_id":"init","response":{}}}"#,
        user_line(&u(1), "remember 7"),
        system_init().replace(r#""cwd":"/tmp""#, r#""cwd":"/tmp/project""#),
        replay(&u(1), "remember 7"),
        format_args!(r#"{{"type":"user","sessionId":"{SID}","uuid":"{}"}}"#, u(1)),
        assistant("msg_1", "noted"),
        result(),
    );
    let second = format!(
        "### args --resume {SID}\n>>> {}\n{}\n{}\n{}\n### hang\n",
        user_line(&u(2), "what was it"),
        replay(&u(2), "what was it"),
        assistant("msg_2", "7"),
        result()
    );
    let live = Live::new(&[&first, &second]);
    let (session_id, _) = live.new_session();
    let session: SessionId = session_id.parse().unwrap();
    live.sent(&session_id, INIT);
    let mut app = App::new(&live);
    let index = app.subscribe(Topic::Index {});
    let idle_stop = |now_ms| match live.ctl(chasm_client::ctl::Request::IdleStop {
        now_ms: Some(now_ms),
    }) {
        chasm_client::ctl::Response::IdleStopped(stopped) => stopped,
        other => panic!("{other:?}"),
    };
    assert_eq!(
        app.act(send(session, "remember 7", SendMode::Queue)),
        done(None)
    );
    wait_until("the first turn to end", || {
        let state = live.live_state(&session_id);
        state.turn == TurnState::Idle {} && state.last_turn.is_some()
    });
    let ended = live.live_state(&session_id).last_turn_end.unwrap().at_ms;
    let hour = 3_600_000;
    assert!(idle_stop(ended + hour - 1).is_empty());
    assert_eq!(idle_stop(ended + hour), [session_id.as_str()]);
    wait_until("the run to end", || {
        matches!(
            live.live_state(&session_id).run,
            chasm_model::RunState::Ended {
                outcome: chasm_model::RunOutcome::IdleStopped {},
                ..
            }
        )
    });
    app.wait("the row to show the session stopped while idle", |app| {
        app.summary(index, session).is_some_and(|s| {
            matches!(
                s.status,
                chasm_protocol::SessionStatus::Ended {
                    outcome: chasm_model::RunOutcome::IdleStopped {},
                    stopped: false,
                    ..
                }
            ) && s.stop.is_none()
                && s.effective_attention
                    .as_ref()
                    .is_none_or(|a| a.reason == chasm_protocol::AttentionReason::TurnCompleted {})
                && s.disposition.is_none()
        })
    });
    assert!(
        !live
            .timeline(&session_id)
            .iter()
            .any(|(_, i)| matches!(i.body, ItemBody::Notice { .. })),
        "the stop shows nowhere in the timeline"
    );
    // An ended run isn't stopped again.
    assert!(idle_stop(ended + 2 * hour).is_empty());

    assert_eq!(
        app.act(send(session, "what was it", SendMode::Queue)),
        done(None)
    );
    wait_until("the resumed turn to end", || {
        let state = live.live_state(&session_id);
        state.turn == TurnState::Idle {} && state.last_turn.is_some_and(|t| t.run == RunSeq(2))
    });
    assert_eq!(
        user_texts(&live.timeline(&session_id)),
        ["remember 7", "what was it"]
    );
}

/// chasmd keeps the machine awake while a turn runs, and not once it ends
/// or `power.keep_awake` is off.
#[test]
fn the_machine_is_kept_awake_while_a_turn_runs() {
    let live = Live::new(&[&steer_script(true)]);
    let (session_id, _) = live.new_session();
    let session: SessionId = session_id.parse().unwrap();
    live.sent(&session_id, INIT);
    let awake = || match live.ctl(chasm_client::ctl::Request::Status) {
        chasm_client::ctl::Response::Status(status) => status.keeping_awake,
        other => panic!("{other:?}"),
    };
    assert!(!awake());
    let mut app = App::new(&live);
    assert_eq!(app.act(send(session, "first", SendMode::Queue)), done(None));
    wait_until("the turn to keep it awake", awake);
    live.env.write_config("power: { keep_awake: off }\n");
    wait_until("the setting to let it sleep", || !awake());
    live.env
        .write_config("power: { keep_awake: while_working }\n");
    wait_until("the setting to keep it awake again", awake);

    for text in ["queued one", "queued two"] {
        assert_eq!(app.act(send(session, text, SendMode::Queue)), done(None));
    }
    assert_eq!(app.act(send(session, "steer", SendMode::Steer)), done(None));
    wait_until("every turn to end", || {
        let state = live.live_state(&session_id);
        state.turn == TurnState::Idle {} && state.last_turn.is_some_and(|t| t.n == 3)
    });
    wait_until("the end to let it sleep", || !awake());
}

/// A turn a rate limit fails, then one turn for the prompt `next`, if any:
/// either answers with `reply`, or fails again.
fn limited_script(next: Option<&str>, reply: Option<&str>) -> String {
    let u = |n: u32| format!("00000000-0000-4000-8000-{n:012}");
    let rejected = format!(
        r#"{{"type":"rate_limit_event","rate_limit_info":{{"status":"rejected","resetsAt":{LIMIT_RESETS_AT}}},"session_id":"{SID}"}}"#
    );
    let failed = format!(
        r#"{{"type":"result","subtype":"success","is_error":true,"result":"API Error: rate limited","terminal_reason":"completed","num_turns":1,"session_id":"{SID}"}}"#
    );
    let mut s = format!(
        ">>> {INIT}\n{}\n>>> {}\n{}\n{}\n{rejected}\n{failed}\n",
        r#"{"type":"control_response","response":{"subtype":"success","request_id":"init","response":{}}}"#,
        user_line(&u(1), "go"),
        system_init(),
        replay(&u(1), "go"),
    );
    if let Some(next) = next {
        s += &format!(">>> {}\n{}\n", user_line(&u(2), next), replay(&u(2), next));
        s += &match reply {
            Some(reply) => format!("{}\n{}\n", assistant("msg_2", reply), result()),
            None => format!("{failed}\n"),
        };
    }
    s + "### hang\n"
}

/// When [`limited_script`]'s limit resets, in seconds: 2100-01-01.
const LIMIT_RESETS_AT: i64 = 4_102_444_800;

/// Turns a rate limit failed are continued by chasm once it resets, a few
/// seconds apart and once each, unless the session is snoozed or the user
/// sent anything since.
#[test]
fn turns_a_rate_limit_failed_are_continued_once_it_resets() {
    let text = chasm_daemon::auto_continue::TEXT;
    let continued = limited_script(Some(text), Some("continuing"));
    let user_sent = limited_script(Some("again"), None);
    let live = Live::new(&[&continued, &continued, &user_sent]);
    let mut app = App::new(&live);
    let auto_continue = |now_ms| match live.ctl(chasm_client::ctl::Request::AutoContinue {
        now_ms: Some(now_ms),
    }) {
        chasm_client::ctl::Response::AutoContinued(session) => session,
        other => panic!("{other:?}"),
    };
    let failed = |session: &str, n: u32| {
        wait_until("the limit to fail the turn", || {
            let state = live.live_state(session);
            state.turn == TurnState::Idle {}
                && state.rate_limit_rejection.is_some()
                && state.last_turn_end.is_some_and(|end| {
                    end.turn.n == n && matches!(end.outcome, chasm_model::TurnOutcome::Error { .. })
                })
        });
    };
    // One at a time: fake-claude plays the scripts in the order their
    // processes start.
    let mut sessions = Vec::new();
    for _ in 0..3 {
        let (session_id, _) = live.new_session();
        live.sent(&session_id, INIT);
        let session: SessionId = session_id.parse().unwrap();
        assert_eq!(app.act(send(session, "go", SendMode::Queue)), done(None));
        failed(&session_id, 1);
        sessions.push(session_id);
    }
    let user_sent = &sessions[2];
    assert_eq!(
        app.act(send(user_sent.parse().unwrap(), "again", SendMode::Queue)),
        done(None)
    );
    failed(user_sent, 2);

    let reset = LIMIT_RESETS_AT * 1000;
    let slack = 10_000;
    assert_eq!(auto_continue(reset + slack - 1), None, "too soon");
    let first = auto_continue(reset + slack).expect("one continued");
    assert_eq!(auto_continue(reset + slack + 4_999), None, "staggered");
    let other = if first == sessions[0] {
        &sessions[1]
    } else {
        &sessions[0]
    };
    assert!(first == sessions[0] || first == sessions[1], "{first}");
    let snoozed: SessionId = other.parse().unwrap();
    assert_eq!(
        app.act(Action::Snooze {
            session: snoozed,
            until: chasm_protocol::SnoozeUntil::UntilNeeded {},
        }),
        done(None)
    );
    assert_eq!(auto_continue(reset + slack + 5_000), None, "snoozed");
    assert_eq!(app.act(Action::Wake { session: snoozed }), done(None));
    assert_eq!(auto_continue(reset + slack + 5_001).as_ref(), Some(other));
    for session in &sessions[..2] {
        wait_until("the continued turn to end", || {
            live.live_state(session)
                .last_turn_end
                .is_some_and(|end| end.turn.n == 2)
        });
        let sent: Vec<_> = live
            .timeline(session)
            .into_iter()
            .filter_map(|(_, item)| match item.body {
                ItemBody::UserMessage { text, source, .. } => Some((text, source)),
                _ => None,
            })
            .collect();
        assert_eq!(
            sent,
            [
                ("go".to_owned(), None),
                (
                    text.to_owned(),
                    Some(PromptSource::Chasm {
                        reason: ChasmSource::RateLimit {}
                    })
                )
            ]
        );
    }
    // Each was continued once, and the session the user sent to not at all.
    assert_eq!(auto_continue(reset + slack + 60_000), None);
}

/// How the first of [`limited_runs`] ends.
#[derive(Clone, Copy)]
enum LimitedEnd {
    Exits,
    Hangs,
}

/// A run whose only turn a rate limit fails, and the run that continues it.
fn limited_runs(end: LimitedEnd) -> [String; 2] {
    let u = |n: u32| format!("00000000-0000-4000-8000-{n:012}");
    let transcript = format!("$FAKE_CLAUDE_DIR/projects/-tmp-project/{SID}.jsonl");
    let first = limited_script(None, None)
        .replace(r#""cwd":"/tmp""#, r#""cwd":"/tmp/project""#)
        .replace(
            &replay(&u(1), "go"),
            &format!(
                "{}\n### append {transcript} {}",
                replay(&u(1), "go"),
                format_args!(r#"{{"type":"user","sessionId":"{SID}","uuid":"{}"}}"#, u(1)),
            ),
        );
    let first = match end {
        LimitedEnd::Exits => first.replace("### hang\n", "### exit 1\n"),
        LimitedEnd::Hangs => first,
    };
    let text = chasm_daemon::auto_continue::TEXT;
    let second = format!(
        "### args --resume {SID}\n>>> {}\n{}\n{}\n{}\n### hang\n",
        user_line(&u(2), text),
        replay(&u(2), text),
        assistant("msg_2", "continuing"),
        result()
    );
    [first, second]
}

fn auto_continue(live: &Live, now_ms: i64) -> Option<String> {
    match live.ctl(chasm_client::ctl::Request::AutoContinue {
        now_ms: Some(now_ms),
    }) {
        chasm_client::ctl::Response::AutoContinued(session) => session,
        other => panic!("{other:?}"),
    }
}

/// Starts a session whose turn the limit fails.
fn start_limited(live: &Live, app: &mut App) -> SessionId {
    let (session_id, _) = live.new_session();
    live.sent(&session_id, INIT);
    let session: SessionId = session_id.parse().unwrap();
    assert_eq!(app.act(send(session, "go", SendMode::Queue)), done(None));
    session
}

/// Waits for `session`'s row to show it waiting for the limit with its
/// process gone, asking nothing of the user.
fn waits_without_process(live: &Live, app: &mut App, session: SessionId) {
    let index = app.subscribe(Topic::Index {});
    let mut row = None;
    app.wait("the row to show the limit with no process", |app| {
        row = app.summary(index, session);
        row.as_ref().is_some_and(|s| {
            s.usage_limit.is_some()
                && matches!(s.status, chasm_protocol::SessionStatus::Ended { .. })
        })
    });
    let row = row.unwrap();
    assert_eq!(
        row.usage_limit,
        Some(chasm_protocol::UsageLimit {
            resets_at_ms: LIMIT_RESETS_AT * 1000,
            continues: true,
        }),
        "{}",
        live.log()
    );
    assert_eq!(row.effective_attention, None);
}

/// Checks that chasm continues `session` in a new run once the limit has
/// reset, not before, and once.
fn continues_in_a_new_run(live: &Live, session: SessionId) {
    let session_id = session.to_string();
    let due = LIMIT_RESETS_AT * 1000 + 10_000;
    assert_eq!(auto_continue(live, due - 1), None, "too soon");
    assert_eq!(auto_continue(live, due).as_ref(), Some(&session_id));
    assert_eq!(auto_continue(live, due + 5_000), None, "twice");
    wait_until("the continued turn to end", || {
        let state = live.live_state(&session_id);
        state.run == chasm_model::RunState::Running { run: RunSeq(2) }
            && state.last_turn_end.is_some_and(|end| {
                end.turn.run == RunSeq(2) && end.outcome == chasm_model::TurnOutcome::Completed {}
            })
    });
    assert_eq!(live.live_state(&session_id).rate_limit_rejection, None);
    assert_eq!(auto_continue(live, due + 60_000), None, "again");
}

/// A limit's wait outlasts its agent's exit and a chasmd that starts again
/// with nothing cached.
#[test]
fn a_limited_turn_is_continued_after_its_agent_exited() {
    let [first, second] = limited_runs(LimitedEnd::Exits);
    let mut live = Live::new(&[&first, &second]);
    let mut app = App::new(&live);
    let session = start_limited(&live, &mut app);
    waits_without_process(&live, &mut app, session);
    drop(app);

    live.kill9();
    let dir = &live.env.paths.data_dir;
    fs::remove_file(dir.join("cache.sqlite")).unwrap();
    for suffix in ["-wal", "-shm"] {
        let _ = fs::remove_file(dir.join(format!("cache.sqlite{suffix}")));
    }
    live.start();
    let mut app = App::new(&live);
    waits_without_process(&live, &mut app, session);
    continues_in_a_new_run(&live, session);
}

/// With no process left, a session is continued under the rules of one
/// that has: not once the user stopped it or sent anything, not while it
/// is archived or snoozed, nor long after the reset.
#[test]
fn a_limited_turn_of_an_ended_run_is_left_alone_as_a_running_one_is() {
    let [exits, continued] = limited_runs(LimitedEnd::Exits);
    let [hangs, _] = limited_runs(LimitedEnd::Hangs);
    let prompted = continued.replace(chasm_daemon::auto_continue::TEXT, "again");
    let live = Live::new(&[&hangs, &exits, &prompted, &exits, &continued]);
    let mut app = App::new(&live);
    let index = app.subscribe(Topic::Index {});

    let stopped = start_limited(&live, &mut app);
    app.wait("the limit", |app| {
        app.summary(index, stopped)
            .is_some_and(|s| s.usage_limit.is_some())
    });
    assert!(matches!(
        live.ctl(chasm_client::ctl::Request::StopRun {
            session_id: stopped.to_string(),
            run_id: "1".into(),
        }),
        chasm_client::ctl::Response::StopRequested(_)
    ));
    app.wait("the stopped agent to wait for nothing", |app| {
        app.summary(index, stopped).is_some_and(|s| {
            s.usage_limit.is_none()
                && matches!(
                    s.status,
                    chasm_protocol::SessionStatus::Ended { stopped: true, .. }
                )
        })
    });

    // The prompt's turn went through, so the provider allows it again.
    let sent = start_limited(&live, &mut app);
    waits_without_process(&live, &mut app, sent);
    assert_eq!(app.act(send(sent, "again", SendMode::Queue)), done(None));
    app.wait("the prompt's turn to end the wait", |app| {
        app.summary(index, sent).is_some_and(|s| {
            s.status == chasm_protocol::SessionStatus::Idle {}
                && s.completed
                && s.usage_limit.is_none()
        })
    });

    let session = start_limited(&live, &mut app);
    waits_without_process(&live, &mut app, session);
    let reset = LIMIT_RESETS_AT * 1000;
    let due = reset + 10_000;
    let late = reset + chasm_daemon::auto_continue::MAX_LATE.as_millis() as i64;
    assert_eq!(auto_continue(&live, late), None, "too late");
    assert_eq!(
        app.act(Action::Snooze {
            session,
            until: chasm_protocol::SnoozeUntil::UntilNeeded {},
        }),
        done(None)
    );
    assert_eq!(auto_continue(&live, due), None, "snoozed");
    assert_eq!(app.act(Action::Wake { session }), done(None));
    assert_eq!(
        app.act(Action::Archive {
            session,
            force: false,
        }),
        done(None)
    );
    assert_eq!(auto_continue(&live, due), None, "archived");
    assert_eq!(app.act(Action::Restore { session }), done(None));
    waits_without_process(&live, &mut app, session);
    continues_in_a_new_run(&live, session);
}

fn wall_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
}

fn wakeup(session: SessionId, cadence: chasm_protocol::WakeupCadence) -> Action {
    Action::AddWakeup {
        session,
        prompt: "Check CI.".into(),
        name: None,
        cadence,
        expires_in_ms: None,
        max_runs: None,
        from: None,
    }
}

fn wakeups(app: &mut App, session: SessionId) -> Vec<chasm_protocol::Wakeup> {
    match app.fetch(FetchReq::Wakeups { session }) {
        Ok(chasm_protocol::FetchBody::Wakeups { wakeups }) => wakeups,
        other => panic!("{other:?}"),
    }
}

/// A turn that waits for a steer, then one for whatever prompt follows:
/// what a wake waits behind and then goes in as.
fn wake_script() -> String {
    let u = |n: u32| format!("00000000-0000-4000-8000-{n:012}");
    format!(
        ">>> {INIT}\n{}\n>>> {}\n{}\n{}\n{}\n>>> {}\n{}\n{}\n{}\n### prompt {}\n{}\n{}\n{}\n### hang\n",
        r#"{"type":"control_response","response":{"subtype":"success","request_id":"init","response":{}}}"#,
        user_line(&u(1), "first"),
        system_init(),
        replay(&u(1), "first"),
        assistant("msg_1", "working"),
        user_line(&u(2), "steer"),
        replay(&u(2), "steer"),
        assistant("msg_2", "steered"),
        result(),
        u(3),
        replay(&u(3), "wake"),
        assistant("msg_3", "woke"),
        result(),
    )
}

#[test]
fn ci_watch_wakes_once_after_busy_turn() {
    use chasm_client::ctl::{Request as Ctl, Response};
    use chasm_protocol::{CiCommand, FetchBody};
    let stub = tempfile::tempdir().unwrap();
    let gh = stub.path().join("gh");
    link_script(
        &gh,
        r#"#!/bin/sh
cd "$(dirname "$0")"
case "$*" in
 *'pullRequests(headRefName:$branch'*) echo '{"data":{"repository":{"pullRequests":{"pageInfo":{"hasNextPage":false},"nodes":[{"number":7,"headRepository":{"nameWithOwner":"acme/widget"}}]}}}}';;
 *'pullRequest(number:7)'*) echo read >> reads
 if mv hold reading 2>/dev/null; then
   cat reading
   while test -e reading; do sleep 0.02; done
 else
   cat answer
 fi;;
 *) echo '{}';;
esac
"#,
    );
    let answer = |state: &str, conclusion: &str| {
        let data = serde_json::json!({"data":{"repository":{"pullRequest":{"state":"OPEN","headRefOid":"a".repeat(40),"statusCheckRollup":{"state":state,"contexts":{"totalCount":1,"pageInfo":{"hasNextPage":false},"nodes":[{"name":"linux","checkSuite":{"id":"suite"},"id":"run","status":if state=="PENDING"{"IN_PROGRESS"}else{"COMPLETED"},"conclusion":conclusion}]}}}}}});
        fs::write(stub.path().join("answer"), data.to_string()).unwrap();
    };
    answer("PENDING", "");
    let mut live = Live::with_config(
        &[&wake_script(), &wake_script()],
        &[
            (
                chasm_daemon::publish::pr::GH_BIN_ENV,
                Box::leak(gh.to_str().unwrap().to_string().into_boxed_str()),
            ),
            ("CHASM_TEST_PR_UNIT_MS", "4"),
        ],
        "",
    );
    let cwd = live.env.home.path().canonicalize().unwrap().join("widget");
    fs::create_dir(&cwd).unwrap();
    for args in [
        &["init", "-q", "-b", "feature"][..],
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "commit",
            "-q",
            "--allow-empty",
            "-m",
            "x",
        ],
        &["remote", "add", "origin", "git@github.com:acme/widget.git"],
        &["update-ref", "refs/remotes/origin/feature", "HEAD"],
    ] {
        assert!(
            std::process::Command::new("git")
                .current_dir(&cwd)
                .args(args)
                .status()
                .unwrap()
                .success()
        );
    }
    assert!(matches!(
        live.ctl(Ctl::ProjectAdd {
            path: cwd.clone(),
            name: None,
        }),
        Response::ProjectAdded { .. }
    ));
    let main = cwd;
    let cwd = main.with_file_name("linked");
    for args in [
        vec!["checkout", "-qb", "main"],
        vec!["worktree", "add", "-q", cwd.to_str().unwrap(), "feature"],
    ] {
        assert!(
            std::process::Command::new("git")
                .current_dir(&main)
                .args(args)
                .status()
                .unwrap()
                .success()
        );
    }
    let nested = cwd.join("nested");
    fs::create_dir(&nested).unwrap();
    let Response::SessionStarted { session_id, .. } = live.ctl(Ctl::SessionNew {
        cwd: nested.clone(),
        harness: chasm_model::Harness::Claude,
        ask_approvals: false,
    }) else {
        panic!()
    };
    let session = session_id.parse().unwrap();
    live.sent(&session_id, INIT);
    let mut app = App::new(&live);
    assert_eq!(app.act(send(session, "first", SendMode::Queue)), done(None));
    wait_until("busy", || {
        matches!(live.live_state(&session_id).turn, TurnState::Running { .. })
    });
    let watch = FetchReq::Ci {
        session,
        command: CiCommand::Watch {
            head: None,
            success: None,
            after_run: None,
            takeover: None,
        },
    };
    let project_file = nested.join(".chasm.yaml");
    let root_file = cwd.join(".chasm.yaml");
    let stop = FetchReq::Ci {
        session,
        command: CiCommand::Stop { generation: None },
    };
    assert!(
        matches!(app.fetch(watch.clone()),Ok(FetchBody::Ci{text}) if text.contains("success false"))
    );
    app.fetch(stop.clone()).unwrap();
    fs::write(&root_file, "ci: {notify_success: true}").unwrap();
    fs::write(&project_file, "ci: {notify_success: false}").unwrap();
    let scope = chasm_worktree::config::metadata(&cwd).unwrap();
    fs::write(&scope, r#""""#).unwrap();
    assert!(
        matches!(app.fetch(watch.clone()),Ok(FetchBody::Ci{text}) if text.contains("success true"))
    );
    app.fetch(stop.clone()).unwrap();
    fs::remove_file(scope).unwrap();
    let mut opt_in = watch.clone();
    if let FetchReq::Ci {
        command: CiCommand::Watch { success, .. },
        ..
    } = &mut opt_in
    {
        *success = Some(true)
    }
    assert!(matches!(app.fetch(opt_in),Ok(FetchBody::Ci{text}) if text.contains("success true")));
    app.fetch(stop).unwrap();
    fs::remove_file(&project_file).unwrap();
    fs::remove_file(stub.path().join("reads")).unwrap();
    let result = app.fetch(watch.clone());
    assert!(
        matches!(&result,Ok(FetchBody::Ci{text}) if text.contains("1 running") && text.contains("success true")),
        "{result:?} {}",
        live.log()
    );
    let status = |app: &mut App| match app
        .fetch(FetchReq::Ci {
            session,
            command: CiCommand::Status,
        })
        .unwrap()
    {
        FetchBody::Ci { text } => text,
        _ => panic!(),
    };
    let git = |args: &[&str]| {
        assert!(
            std::process::Command::new("git")
                .current_dir(&cwd)
                .args(args)
                .status()
                .unwrap()
                .success()
        )
    };
    fs::write(&root_file, "ci: {notify_success: false}").unwrap();
    assert!(status(&mut app).contains("success true"));
    fs::write(&root_file, "ci: {notify_success: true}").unwrap();
    git(&["checkout", "--detach", "-q"]);
    assert!(status(&mut app).contains("paused"));
    fs::remove_file(stub.path().join("answer")).unwrap();
    git(&["checkout", "feature", "-q"]);
    wait_until("outage", || status(&mut app).contains("interrupted"));
    answer("FAILURE", "FAILURE");
    wait_until(
        "pending failure",
        || matches!(app.fetch(FetchReq::Ci{session,command:CiCommand::Status}),Ok(FetchBody::Ci{text}) if text.contains("1 failed")),
    );
    assert!(chasm_prompts(&live.timeline(&session_id)).is_empty());
    drop(app);
    live.kill9();
    live.start();
    let mut app = App::new(&live);
    let index = app.subscribe(Topic::Index {});
    app.wait("session after restart", |a| {
        a.summary(index, session).is_some()
    });
    assert!(status(&mut app).contains("1 failed"));
    assert_eq!(app.act(send(session, "steer", SendMode::Steer)), done(None));
    wait_until("CI wake", || {
        live.live_state(&session_id)
            .last_turn_end
            .is_some_and(|e| e.turn.n == 2)
    });
    assert!(matches!(
        chasm_prompts(&live.timeline(&session_id)).as_slice(),
        [chasm_model::ChasmSource::Ci {}]
    ));
    drop(app);
    live.kill9();
    live.start();
    let mut app = App::new(&live);
    let index = app.subscribe(Topic::Index {});
    app.wait("session after restart", |a| {
        a.summary(index, session).is_some()
    });
    let generation = || {
        live.env
            .db()
            .query_row("SELECT generation FROM ci_watches", [], |r| {
                r.get::<_, String>(0)
            })
            .unwrap()
    };
    let old = generation();
    let mut opt_out = watch.clone();
    if let FetchReq::Ci {
        command: CiCommand::Watch { success, .. },
        ..
    } = &mut opt_out
    {
        *success = Some(false)
    }
    app.fetch(opt_out).unwrap();
    assert!(status(&mut app).contains("success false"));
    app.fetch(watch.clone()).unwrap();
    assert!(status(&mut app).contains("success false"));
    assert!(
        app.fetch(FetchReq::Ci {
            session,
            command: CiCommand::Stop {
                generation: Some(old)
            }
        })
        .is_err()
    );
    let Response::SessionStarted {
        session_id: second, ..
    } = live.ctl(Ctl::SessionNew {
        cwd,
        harness: chasm_model::Harness::Claude,
        ask_approvals: false,
    })
    else {
        panic!()
    };
    let other = second.parse().unwrap();
    let transfer = |takeover| FetchReq::Ci {
        session: other,
        command: CiCommand::Watch {
            head: None,
            success: Some(true),
            after_run: None,
            takeover,
        },
    };
    assert!(app.fetch(transfer(None)).is_err());
    assert!(app.fetch(transfer(Some(second.clone()))).is_err());
    // Hold a stale merge read while another session takes ownership.
    let hold = || {
        fs::write(
            stub.path().join("hold"),
            r#"{"data":{"repository":{"pullRequest":{"state":"MERGED"}}}}"#,
        )
        .unwrap();
        wait_until("blocked GitHub read", || {
            stub.path().join("reading").exists()
        });
    };
    let release = || fs::remove_file(stub.path().join("reading")).unwrap();
    hold();
    assert!(app.fetch(transfer(Some(session_id.clone()))).is_ok());
    release();
    assert_eq!(status(&mut app), "Not watching CI");
    assert_eq!(
        live.env
            .db()
            .query_row(
                "SELECT count(*) FROM ci_notices WHERE text LIKE '%transferred%'",
                [],
                |r| r.get::<_, u32>(0)
            )
            .unwrap(),
        2
    );
    hold();
    let archived = app.act(Action::Archive {
        session: other,
        force: true,
    });
    assert!(matches!(archived, ActResult::Done { .. }), "{archived:?}");
    release();
    assert!(app.fetch(watch.clone()).is_ok());
    fs::write(
        stub.path().join("answer"),
        r#"{"data":{"repository":{"pullRequest":{"state":"MERGED"}}}}"#,
    )
    .unwrap();
    wait_until("merge stops monitoring", || {
        status(&mut app) == "Not watching CI"
    });
    answer("FAILURE", "FAILURE");
    assert!(app.fetch(watch).is_ok());
    assert_eq!(chasm_prompts(&live.timeline(&session_id)).len(), 1);
    hold();
    assert!(
        app.fetch(FetchReq::Ci {
            session,
            command: CiCommand::Stop { generation: None }
        })
        .is_ok()
    );
    release();
    assert_eq!(status(&mut app), "Not watching CI");
}

fn chasm_prompts(items: &[(u64, Item)]) -> Vec<chasm_model::ChasmSource> {
    items
        .iter()
        .filter_map(|(_, item)| match &item.body {
            ItemBody::UserMessage {
                source: Some(PromptSource::Chasm { reason }),
                ..
            } => Some(reason.clone()),
            _ => None,
        })
        .collect()
}

/// A wake-up that falls due while a turn runs waits, doesn't queue behind
/// it, and goes in as chasm's prompt once the session is idle; then it is
/// over.
#[test]
fn a_wake_up_waits_for_the_turn_and_then_wakes_the_session_once() {
    use chasm_protocol::{WakeupCadence, WakeupEnd};
    let live = Live::new(&[&wake_script()]);
    let (session_id, run) = live.new_session();
    let session: SessionId = session_id.parse().unwrap();
    live.sent(&session_id, INIT);
    let mut app = App::new(&live);
    let wakeup_pass = |now_ms| {
        assert!(matches!(
            live.ctl(chasm_client::ctl::Request::Wakeups {
                now_ms: Some(now_ms)
            }),
            chasm_client::ctl::Response::WakeupsRan
        ));
    };
    assert_eq!(app.act(send(session, "first", SendMode::Queue)), done(None));
    wait_until("the first turn to run", || {
        matches!(live.live_state(&session_id).turn, TurnState::Running { .. })
    });

    let at_ms = wall_ms() + 3_600_000;
    let added = app.act(wakeup(session, WakeupCadence::At { at_ms }));
    assert!(
        matches!(
            added,
            ActResult::Done {
                created: Some(Created::Wakeup { .. }),
                ..
            }
        ),
        "{added:?}"
    );
    assert_eq!(wakeups(&mut app, session).len(), 1);
    // A clock time it would expire before would never wake.
    let mut short = wakeup(
        session,
        WakeupCadence::Cron {
            cron: "0 9 * * 1-5".into(),
        },
    );
    if let Action::AddWakeup { expires_in_ms, .. } = &mut short {
        *expires_in_ms = Some(1);
    }
    assert!(matches!(
        app.act(short),
        ActResult::Rejected {
            reason: Rejection::BadWakeup { .. }
        }
    ));
    // Not yet due.
    wakeup_pass(at_ms - 1);
    assert_eq!(wakeups(&mut app, session)[0].pending_ms, None);
    // Due, with a turn running: it waits, outside the prompt queue.
    wakeup_pass(at_ms);
    let waiting = wakeups(&mut app, session);
    assert_eq!(waiting[0].pending_ms, Some(at_ms));
    assert!(waiting[0].ended.is_none());
    wakeup_pass(at_ms + 10_000);
    assert!(chasm_prompts(&live.timeline(&session_id)).is_empty());

    assert_eq!(app.act(send(session, "steer", SendMode::Steer)), done(None));
    wait_until("the turn to end", || {
        let state = live.live_state(&session_id);
        state.turn == TurnState::Idle {} && state.last_turn_end.is_some_and(|e| e.turn.n == 1)
    });
    wakeup_pass(at_ms + 20_000);
    wait_until("the wake to run", || {
        live.live_state(&session_id)
            .last_turn_end
            .is_some_and(|e| e.turn.n == 2)
    });
    let sent = chasm_prompts(&live.timeline(&session_id));
    assert!(
        matches!(
            &sent[..],
            [chasm_model::ChasmSource::Wakeup {
                once: true,
                run: 1,
                ..
            }]
        ),
        "{sent:?}"
    );
    let wrote: Vec<String> = accepted(&live, &session_id, &run)
        .into_iter()
        .map(|(_, payload)| String::from_utf8_lossy(&payload).into_owned())
        .collect();
    assert!(
        wrote
            .iter()
            .any(|w| w.contains("Wake-up you set at") && w.contains("Check CI.")),
        "{wrote:?}"
    );
    let ended = wakeups(&mut app, session);
    assert_eq!(ended[0].runs, 1);
    // Its turn has run: the wake is no longer on its way.
    assert_eq!(ended[0].wake, None);
    assert_eq!(ended[0].pending_ms, None);
    assert!(matches!(ended[0].ended, Some((WakeupEnd::Fired {}, _))));
    // Over: nothing more however late.
    wakeup_pass(at_ms + 3_600_000);
    assert_eq!(chasm_prompts(&live.timeline(&session_id)).len(), 1);
}

/// A worker's turn, prompted by `boss` (or by the user, without one), that
/// arms a wake-up for itself with `cadence` before it ends; the turn its
/// wake starts, which arms another like it; and the turn that one's wake
/// starts. Returns the `reports` keys made of the worker's turns once each
/// of the three ended. The first report is due when turn `due` ends.
fn arm_and_wake(
    from_boss: bool,
    cadence: impl Fn(i64) -> chasm_protocol::WakeupCadence,
    due: u32,
) -> [Vec<String>; 3] {
    let u = |n: u32| format!("00000000-0000-4000-8000-{n:012}");
    let init = r#"{"type":"control_response","response":{"subtype":"success","request_id":"init","response":{}}}"#;
    let boss_script = format!(">>> {INIT}\n{init}\n### hang\n");
    let worker_script = format!(
        ">>> {INIT}\n{init}\n### prompt {}\n{}\n{}\n### await $FAKE_CLAUDE_DIR/armed-1\n{}\n{}\n\
         ### prompt {}\n{}\n### await $FAKE_CLAUDE_DIR/armed-2\n{}\n{}\n\
         ### prompt {}\n{}\n{}\n{}\n### hang\n",
        u(1),
        system_init(),
        replay(&u(1), "task"),
        assistant("msg_1", "build running"),
        result(),
        u(2),
        replay(&u(2), "wake"),
        assistant("msg_2", "still building"),
        result(),
        u(3),
        replay(&u(3), "wake"),
        assistant("msg_3", "screenshot done"),
        result(),
    );
    let live = Live::new(&[&boss_script, &worker_script]);
    let (boss_id, _) = live.new_session();
    live.sent(&boss_id, INIT);
    let (worker_id, _) = live.new_session();
    live.sent(&worker_id, INIT);
    let boss: SessionId = boss_id.parse().unwrap();
    let worker: SessionId = worker_id.parse().unwrap();
    let mut app = App::new(&live);
    let keys = || -> Vec<String> {
        let db = live.env.db();
        let mut stmt = db
            .prepare("SELECT key FROM reports WHERE session_id = ?1 ORDER BY at_ms, key")
            .unwrap();
        stmt.query_map([&worker_id], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    };
    let mut task = send(worker, "task", SendMode::Queue);
    if let Action::Send { from, .. } = &mut task {
        *from = from_boss.then_some(boss);
    }
    assert_eq!(app.act(task), done(None));
    let mut seen = Vec::new();
    for n in 1..=3 {
        wait_until("the worker's turn to start", || {
            live.live_state(&worker_id)
                .last_turn
                .is_some_and(|t| t.n == n)
        });
        let at_ms = wall_ms() + 120_000;
        if n < 3 {
            let mut arm = wakeup(worker, cadence(at_ms));
            if let Action::AddWakeup { from, .. } = &mut arm {
                *from = Some(worker);
            }
            assert!(
                matches!(app.act(arm), ActResult::Done { .. }),
                "{}",
                live.log()
            );
            fs::write(live.fake.path().join(format!("armed-{n}")), "").unwrap();
        }
        wait_until("the worker's turn to end", || {
            live.live_state(&worker_id)
                .last_turn_end
                .is_some_and(|e| e.turn.n == n)
        });
        if n == due {
            wait_until("the report", || !keys().is_empty());
        } else if n == 3 {
            // Time for a second report to go out.
            std::thread::sleep(Duration::from_millis(500));
        }
        seen.push(keys());
        if n < 3 {
            live.ctl(chasm_client::ctl::Request::Wakeups {
                now_ms: Some(at_ms + 1000),
            });
        }
    }
    seen.try_into().unwrap()
}

/// A wake-up a worker arms for itself in a turn another agent prompted
/// carries that agent's report on, and so does one the wake's turn arms:
/// each turn's report waits for the wake, and only the last turn is
/// reported.
#[test]
fn a_wake_up_armed_in_a_reported_turn_reports_the_turn_it_wakes() {
    let [first, second, last] =
        arm_and_wake(true, |at_ms| chasm_protocol::WakeupCadence::At { at_ms }, 3);
    assert_eq!((first, second), (Vec::new(), Vec::new()));
    assert!(
        matches!(&last[..], [key] if key.starts_with("end:") && key.ends_with(":1.3")),
        "{last:?}"
    );
}

/// On a server a report outlasts any outage, however its sessions were
/// started, and is delivered once: a worker's turn, prompted by another
/// agent, ends while chasmd is down for an hour.
#[test]
fn a_servers_report_outlasts_a_long_outage() {
    let u = "00000000-0000-4000-8000-000000000001";
    let init = r#"{"type":"control_response","response":{"subtype":"success","request_id":"init","response":{}}}"#;
    let boss_script = format!(">>> {INIT}\n{init}\n### hang\n");
    let worker_script = format!(
        ">>> {INIT}\n{init}\n### prompt {u}\n{}\n{}\n### await $FAKE_CLAUDE_DIR/go\n{}\n{}\n### hang\n",
        system_init(),
        replay(u, "task"),
        assistant("msg_1", "all done"),
        result(),
    );
    let mut live = Live::new(&[&boss_script, &worker_script]);
    let clock = live.env.home.path().join("clock");
    live.os_vars
        .push((chasm_core::clock::ENV, clock.clone().into()));
    live.kill9();
    live.env.install_headless();
    live.start();
    let (boss_id, _) = live.new_session();
    live.sent(&boss_id, INIT);
    let (worker_id, run) = live.new_session();
    live.sent(&worker_id, INIT);
    let mut app = App::new(&live);
    let mut task = send(worker_id.parse().unwrap(), "task", SendMode::Queue);
    if let Action::Send { from, .. } = &mut task {
        *from = Some(boss_id.parse().unwrap());
    }
    assert_eq!(app.act(task), done(None));
    wait_until("the worker's turn to start", || {
        live.live_state(&worker_id).last_turn.is_some()
    });
    drop(app);

    live.kill9();
    fs::write(live.fake.path().join("go"), "").unwrap();
    let out = live.dir(&worker_id, &run).join(session_dir::OUT);
    wait_until("the worker's turn to end", || {
        fs::read_to_string(&out).is_ok_and(|o| o.contains(r#""type":"result""#))
    });
    fs::write(&clock, (wall_ms() + 3_600_000).to_string()).unwrap();
    let texts = |live: &Live, sql: &str| -> Vec<String> {
        let db = live.env.db();
        let mut stmt = db.prepare(sql).unwrap();
        let rows = stmt.query_map([], |r| r.get(0)).unwrap();
        rows.collect::<Result<_, _>>().unwrap()
    };
    const REPORTS: &str = "SELECT text FROM prompts WHERE text LIKE '%finished its turn%'";
    live.start();
    assert!(live.live_state(&worker_id).last_turn_end.is_some());
    wait_until("the report", || !texts(&live, REPORTS).is_empty());
    live.kill9();
    live.start();
    assert!(live.live_state(&worker_id).last_turn_end.is_some());
    // Time for a second report to go out.
    std::thread::sleep(Duration::from_millis(700));
    live.kill9();
    let reports = texts(&live, REPORTS);
    assert_eq!(reports.len(), 1, "{reports:?}");
    assert!(reports[0].contains("all done"), "{reports:?}");
    assert_eq!(
        texts(&live, "SELECT kind FROM remote_activity"),
        ["worker_completed"]
    );
}

/// A repeating wake-up carries no report: the turn that set it is
/// reported at once, and its wakes are the agent's own.
#[test]
fn a_repeating_wakeup_carries_no_report() {
    let [first, second, last] = arm_and_wake(
        true,
        |at_ms| chasm_protocol::WakeupCadence::Every {
            every_ms: u64::try_from(at_ms - wall_ms()).unwrap(),
        },
        1,
    );
    assert!(
        matches!(&first[..], [key] if key.ends_with(":1.1")),
        "{first:?}"
    );
    assert_eq!((&second, &last), (&first, &first));
}

/// A removed wake-up's pending wake never reaches the queue, an interval
/// wake-up counts slots into one pending wake, and archiving the session
/// ends what is left.
#[test]
fn removing_or_archiving_cancels_a_pending_wake() {
    use chasm_protocol::{WakeupCadence, WakeupEnd};
    let live = Live::new(&[&wake_script()]);
    let (session_id, _) = live.new_session();
    let session: SessionId = session_id.parse().unwrap();
    live.sent(&session_id, INIT);
    let mut app = App::new(&live);
    let pass = |now_ms| {
        live.ctl(chasm_client::ctl::Request::Wakeups {
            now_ms: Some(now_ms),
        })
    };
    assert_eq!(app.act(send(session, "first", SendMode::Queue)), done(None));
    wait_until("the first turn to run", || {
        matches!(live.live_state(&session_id).turn, TurnState::Running { .. })
    });

    let now = wall_ms();
    let every = 600_000;
    let mut named = wakeup(session, WakeupCadence::Every { every_ms: every });
    if let Action::AddWakeup { name, .. } = &mut named {
        *name = Some("ci".into());
    }
    assert!(matches!(
        app.act(named.clone()),
        ActResult::Done {
            created: Some(Created::Wakeup { .. }),
            ..
        }
    ));
    // Its name is taken while it lives; an interval under a minute and a
    // time in the past aren't wake-ups.
    assert!(matches!(
        app.act(named),
        ActResult::Rejected {
            reason: Rejection::BadWakeup { .. }
        }
    ));
    for bad in [
        WakeupCadence::Every { every_ms: 59_000 },
        WakeupCadence::At { at_ms: now - 1 },
    ] {
        assert!(matches!(
            app.act(wakeup(session, bad)),
            ActResult::Rejected {
                reason: Rejection::BadWakeup { .. }
            }
        ));
    }
    // A wake-up fires once, so it takes no limits; an expiry shorter than
    // the interval would end the wake-up before its first wake.
    let limited = |cadence, expires_in_ms, max_runs| {
        let mut action = wakeup(session, cadence);
        if let Action::AddWakeup {
            expires_in_ms: e,
            max_runs: m,
            ..
        } = &mut action
        {
            (*e, *m) = (expires_in_ms, max_runs);
        }
        action
    };
    let once = WakeupCadence::At {
        at_ms: now + 3_600_000,
    };
    for bad in [
        limited(once.clone(), Some(60_000), None),
        limited(once, None, Some(2)),
        limited(
            WakeupCadence::Every { every_ms: every },
            Some(every - 1),
            None,
        ),
    ] {
        assert!(matches!(
            app.act(bad),
            ActResult::Rejected {
                reason: Rejection::BadWakeup { .. }
            }
        ));
    }
    // No session, no list.
    assert!(matches!(
        app.fetch(FetchReq::Wakeups {
            session: SessionId("01JF0000000000000000000000".parse().unwrap())
        }),
        Err(chasm_protocol::FetchError::NotFound {})
    ));
    let beat = wakeups(&mut app, session).remove(0);
    let first = beat.next_ms.unwrap();
    assert!((first - now - every as i64).abs() < 60_000);
    // Three slots pass while a turn runs: one wake, the later ones folded
    // into it, and the next slot is the one after now.
    pass(first + 2 * every as i64 + 5);
    let beat = wakeups(&mut app, session).remove(0);
    assert_eq!(beat.pending_ms, Some(first));
    assert_eq!(beat.last_coalesced_ms, None);
    assert_eq!(beat.next_ms, Some(first + 3 * every as i64));
    pass(first + 3 * every as i64);
    let beat = wakeups(&mut app, session).remove(0);
    assert_eq!(beat.pending_ms, Some(first));
    assert!(beat.last_coalesced_ms.is_some());

    // Only the ID ends a wake-up: its name doesn't.
    assert!(matches!(
        app.act(Action::RemoveWakeup {
            session,
            wakeup: "ci".into()
        }),
        ActResult::Rejected {
            reason: Rejection::NotFound {}
        }
    ));
    assert_eq!(
        app.act(Action::RemoveWakeup {
            session,
            wakeup: beat.id.clone()
        }),
        done(None)
    );
    let beat = wakeups(&mut app, session).remove(0);
    assert_eq!(beat.pending_ms, None);
    assert!(matches!(beat.ended, Some((WakeupEnd::Removed {}, _))));
    assert!(matches!(
        app.act(Action::RemoveWakeup {
            session,
            wakeup: beat.id.clone()
        }),
        ActResult::Rejected {
            reason: Rejection::NotFound {}
        }
    ));

    assert_eq!(app.act(send(session, "steer", SendMode::Steer)), done(None));
    wait_until("the turn to end", || {
        let state = live.live_state(&session_id);
        state.turn == TurnState::Idle {} && state.last_turn_end.is_some_and(|e| e.turn.n == 1)
    });
    pass(first + 10 * every as i64);
    assert!(chasm_prompts(&live.timeline(&session_id)).is_empty());

    // Archiving ends the live ones.
    assert!(matches!(
        app.act(wakeup(session, WakeupCadence::Every { every_ms: every })),
        ActResult::Done { .. }
    ));
    let archived = app.act(Action::Archive {
        session,
        force: false,
    });
    assert!(matches!(archived, ActResult::Done { .. }), "{archived:?}");
    let all = wakeups(&mut app, session);
    assert!(all.iter().all(|b| matches!(
        b.ended,
        Some((WakeupEnd::Removed {} | WakeupEnd::Archived {}, _))
    )));
    assert!(
        all.iter()
            .any(|b| matches!(b.ended, Some((WakeupEnd::Archived {}, _))))
    );
}

/// A wake-up whose time passes while its session is archived wakes the agent
/// at the undo, once, and the result says so. A wake-up that missed slots
/// doesn't.
#[test]
fn undoing_an_archive_wakes_the_agent_for_a_wake_up_due_meanwhile() {
    use chasm_protocol::{WakeupCadence, WakeupEnd};
    let live = Live::new(&["### respond", "### respond"]);
    let (session_id, _) = live.new_session();
    let session: SessionId = session_id.parse().unwrap();
    live.sent(&session_id, INIT);
    let mut app = App::new(&live);
    app.act(send(session, "first", SendMode::Queue));
    wait_until("the first turn", || {
        live.live_state(&session_id).last_turn_end.is_some()
    });
    for cadence in [
        WakeupCadence::At {
            at_ms: wall_ms() + 600_000,
        },
        WakeupCadence::Every { every_ms: 600_000 },
    ] {
        let added = app.act(wakeup(session, cadence));
        assert!(matches!(added, ActResult::Done { .. }), "{added:?}");
    }
    let archive = chasm_client::new_action_id();
    let archived = app.act_as(
        archive,
        Action::Archive {
            session,
            force: false,
        },
    );
    let ActResult::Done {
        created: Some(Created::Archived { stopped }),
        ..
    } = archived
    else {
        panic!("{archived:?}");
    };
    assert_eq!(stopped.words(), "2 wake-ups");
    // The wake-up's time passes.
    live.env
        .db()
        .execute(
            "UPDATE schedules SET held_ms = ?1 WHERE session_id = ?2",
            rusqlite::params![wall_ms() - 1, session_id],
        )
        .unwrap();
    let mut undone = None;
    wait_until("the undo", || {
        undone = match app.act(Action::UndoArchive { session, archive }) {
            ActResult::Done { created, .. } => Some(created),
            ActResult::Rejected { .. } => None,
        };
        undone.is_some()
    });
    assert_eq!(undone.unwrap(), Some(Created::Restored { waking: 1 }));
    wait_until("the wake", || {
        chasm_prompts(&live.timeline(&session_id)).len() == 1
    });
    let all = wakeups(&mut app, session);
    let (live_ones, ended): (Vec<_>, Vec<_>) = all.iter().partition(|b| b.ended.is_none());
    assert_eq!((live_ones.len(), live_ones[0].runs), (1, 0));
    assert!(matches!(ended[0].ended, Some((WakeupEnd::Fired {}, _))));
}

/// A session first titled by a pasted command, then by the title a model
/// gave it once its turn finished, then by the user's name for it.
#[test]
fn a_session_is_titled_by_its_prompt_then_a_generated_title_then_its_name() {
    let fake_dir = tempfile::tempdir().unwrap();
    let calls = fake_dir.path().join("calls");
    let go = fake_dir.path().join("go");
    let title_bin = fake_dir.path().join("title");
    fs::write(
        &title_bin,
        format!(
            "#!/bin/sh\n{{ pwd; printf '%s\\n' \"$@\"; }} >> {calls}\n\
             while [ -d {dir} ] && [ ! -e {go} ]; do sleep 0.05; done\n\
             printf '%s\\n' '\"Speed up just install.\"'\n",
            calls = calls.display(),
            dir = fake_dir.path().display(),
            go = go.display(),
        ),
    )
    .unwrap();
    fs::set_permissions(
        &title_bin,
        std::os::unix::fs::PermissionsExt::from_mode(0o755),
    )
    .unwrap();
    let title_bin: &'static str = title_bin.to_str().unwrap().to_owned().leak();

    let prompt = "```\n~/c/chasm % just install\nmain\n   Compiling chasm-config v0.1.0\n```";
    let escaped = prompt.replace('\n', "\\n");
    let u = "00000000-0000-4000-8000-000000000001";
    let script = format!(
        ">>> {INIT}\n{}\n>>> {}\n{}\n{}\n{}\n{}\n### hang\n",
        r#"{"type":"control_response","response":{"subtype":"success","request_id":"init","response":{}}}"#,
        user_line(u, &escaped),
        system_init(),
        replay(u, &escaped),
        assistant("msg_1", "it builds"),
        result()
    );
    let live = Live::with_vars(
        &[&script],
        &[
            (chasm_daemon::titles::TITLE_BIN_ENV, title_bin),
            HISTORY_TICK,
        ],
    );
    let (session_id, _run) = live.new_session();
    let session: SessionId = session_id.parse().unwrap();
    live.sent(&session_id, INIT);
    let mut app = App::new(&live);
    let index = app.subscribe(Topic::Index {});
    assert_eq!(app.act(send(session, prompt, SendMode::Queue)), done(None));
    let title = |app: &App| app.summary(index, session).and_then(|s| s.title);

    // Until the model answers, the prompt read as plain text.
    app.wait("the turn to finish", |app| {
        app.summary(index, session).is_some_and(|s| s.completed)
    });
    assert_eq!(title(&app).as_deref(), Some("just install"));
    wait_until("the model to be asked", || calls.exists());
    fs::write(&go, "").unwrap();
    app.wait("the generated title", |app| {
        title(app).as_deref() == Some("Speed up just install")
    });
    // The transcript contains neither the generated name nor the user's.
    let transcript = live
        .fake
        .path()
        .join("projects/-p")
        .join(format!("{SID}.jsonl"));
    fs::create_dir_all(transcript.parent().unwrap()).unwrap();
    fs::write(&transcript, format!(
        r#"{{"type":"user","uuid":"e1","parentUuid":null,"sessionId":"{SID}","cwd":"/p","timestamp":"2026-01-01T00:00:00Z","message":{{"role":"user","content":"building chasm"}}}}"#
    ) + "\n").unwrap();
    let hit = search_history(&mut app, "speed up", 1).remove(0);
    assert_eq!(hit.session, Some(session));
    assert_eq!(hit.title, "Speed up just install");
    assert_eq!(hit.title_matches, [(0, 5), (6, 8)]);
    let asked = fs::read_to_string(&calls).unwrap();
    let mut lines = asked.lines();
    let cwd = lines.next().unwrap();
    assert!(cwd.ends_with("/titles"), "{asked}");
    assert!(asked.contains("--no-session-persistence"), "{asked}");
    assert!(asked.contains("~/c/chasm % just install"), "{asked}");

    // The user's name stands over it; dropping the name gives it back.
    let rename = |title: &str| Action::RenameSession {
        session,
        title: title.into(),
    };
    assert_eq!(app.act(rename("  Try  mbx ")), done(None));
    app.wait("the name", |app| title(app).as_deref() == Some("Try mbx"));
    let hit = search_history(&mut app, "try mb", 1).remove(0);
    assert_eq!(hit.session, Some(session));
    assert_eq!(hit.title, "Try mbx");
    assert_eq!(hit.title_matches, [(0, 3), (4, 6)]);
    let Ok(FetchBody::BrowseHistory { hits, .. }) = app.fetch(FetchReq::BrowseHistory {
        query: "try mb".into(),
        filter: Default::default(),
        after: None,
        limit: 10,
        order: Default::default(),
    }) else {
        panic!("browse failed");
    };
    assert_eq!(hits, [hit]);
    let Ok(FetchBody::BrowseHistory { hits, .. }) = app.fetch(FetchReq::BrowseHistory {
        query: "mbx building".into(),
        filter: Default::default(),
        after: None,
        limit: 10,
        order: Default::default(),
    }) else {
        panic!("browse failed");
    };
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].session, Some(session));
    assert_eq!(search_history(&mut app, "building", 1)[0].title, "Try mbx");
    assert_eq!(app.act(rename(" ")), done(None));
    app.wait("the generated title again", |app| {
        title(app).as_deref() == Some("Speed up just install")
    });
    assert!(matches!(
        app.fetch(FetchReq::SearchHistory { query: "mbx".into(), limit: 10, profile: None }),
        Ok(FetchBody::SearchHistory { hits, .. }) if hits.is_empty()
    ));
    assert_eq!(
        search_history(&mut app, "speed", 1)[0].session,
        Some(session)
    );
    let unknown = Action::RenameSession {
        session: SessionId("01JF0000000000000000000000".parse().unwrap()),
        title: "x".into(),
    };
    assert_eq!(app.act(unknown), rejected(Rejection::NotFound {}));
    // Asked once.
    let db = live.env.db();
    let claimed: bool = db
        .query_row(
            "SELECT title_claimed FROM sessions WHERE session_id = ?1",
            [&session_id],
            |r| r.get(0),
        )
        .unwrap();
    assert!(claimed);
    assert_eq!(fs::read_to_string(&calls).unwrap(), asked);
}

/// Makes `side` a side chat of `parent`, as starting one would, with a
/// draft, so that it isn't discarded as unused when chasmd starts.
fn seed_side_chat(live: &Live, side: SessionId, parent: SessionId) {
    let db = live.env.db();
    db.execute(
        "UPDATE sessions SET side_chat_of = ?1 WHERE session_id = ?2",
        [parent.to_string(), side.to_string()],
    )
    .unwrap();
    db.execute(
        "INSERT INTO drafts (session_id, rev, text) VALUES (?1, 1, 'and?')",
        [side.to_string()],
    )
    .unwrap();
}

/// A side chat's row shows its turns but never attention, and raises no
/// edge, while its parent's does.
#[test]
fn a_side_chat_raises_no_attention() {
    const OTHER: &str = "7a1e9c40-2b6d-4f8a-b5c3-0d9e8f7a6b51";
    let notes = tempfile::tempdir().unwrap();
    let aside = rewind_turns(OTHER, &["aside"], 1, &notes.path().join("a.txt"), "");
    let main = rewind_turns(SID, &["main"], 1, &notes.path().join("m.txt"), "");
    let mut live = Live::new(&[&aside, &main]);
    let mut app = App::new(&live);
    let parent = new_session(&live, &mut app);
    let side = new_session(&live, &mut app);
    drop(app);
    live.kill9();
    seed_side_chat(&live, side, parent);
    live.start();
    let mut app = App::new(&live);
    let ix = app.subscribe(Topic::Index {});
    app.wait("both sessions", |app| {
        app.summary(ix, parent).is_some() && app.summary(ix, side).is_some()
    });

    assert_eq!(app.act(send(side, "aside", SendMode::Queue)), done(None));
    app.wait("the side chat's turn to complete", |app| {
        app.summary(ix, side)
            .is_some_and(|s| s.completed && s.unseen)
    });
    assert_eq!(app.act(send(parent, "main", SendMode::Queue)), done(None));
    app.wait("the parent's turn to raise attention", |app| {
        app.raised.contains(&parent)
    });
    let row = app.summary(ix, side).unwrap();
    assert_eq!(row.effective_attention, None);
    assert_eq!(row.status, chasm_protocol::SessionStatus::Idle {});
    assert!(
        app.summary(ix, parent)
            .unwrap()
            .effective_attention
            .is_some()
    );
    assert_eq!(app.raised, [parent]);
}

/// A side chat shares its parent's worktree: it takes no checkpoints and
/// can't rewind, and while it runs a turn the parent's files can't be
/// rewound under it.
#[test]
fn a_side_chat_takes_no_checkpoints_and_holds_off_its_parents_rewind() {
    const OTHER: &str = "7a1e9c40-2b6d-4f8a-b5c3-0d9e8f7a6b51";
    let mut r = Rewinding::new(
        |file| {
            let dir = file.parent().unwrap();
            let busy = rewind_turns(OTHER, &["busy"], 10, &dir.join("other.txt"), "");
            let busy = busy.replacen(
                "### write",
                &format!("### await {}\n### write", dir.join("go").display()),
                1,
            );
            let mut scripts = three_turns(file);
            scripts.push(busy);
            scripts
        },
        &[],
    );
    let side = Rewinding::claude(&r.live, &mut r.app, &r.cwd);
    seed_side_chat(&r.live, side, r.session);
    assert_eq!(r.app.act(send(side, "busy", SendMode::Queue)), done(None));
    let side_id = side.to_string();
    wait_until("the side chat's turn to run", || {
        matches!(r.live.live_state(&side_id).turn, TurnState::Running { .. })
    });
    let refused = r.rewind(chasm_client::new_action_id(), "second");
    assert!(
        matches!(&refused, ActResult::Rejected { reason: Rejection::CannotRewind { reason } }
            if reason.contains("is running a turn there")),
        "{refused:?}"
    );
    assert!(r.rewound().is_empty());

    fs::write(r.cwd.join("go"), "").unwrap();
    wait_until("the side chat's turn to end", || {
        let state = r.live.live_state(&side_id);
        state.turn == TurnState::Idle {} && state.last_turn.is_some()
    });
    let checkpoints = |session: &str| -> i64 {
        r.live
            .env
            .db()
            .query_row(
                "SELECT count(*) FROM turn_checkpoints WHERE session_id = ?1",
                [session],
                |row| row.get(0),
            )
            .unwrap()
    };
    assert_eq!(checkpoints(&side_id), 0);
    assert_eq!(checkpoints(&r.id), 3);
    let refs = std::process::Command::new("git")
        .current_dir(&r.cwd)
        .args([
            "for-each-ref",
            "--format=%(refname)",
            "refs/chasm/checkpoints/",
        ])
        .output()
        .unwrap();
    let refs = String::from_utf8(refs.stdout).unwrap();
    let before_refs: Vec<&str> = refs.lines().filter(|l| !l.contains("/end-")).collect();
    assert_eq!(before_refs.len(), 3, "{refs}");
    assert!(!refs.contains(&side_id), "{refs}");
    let to = r
        .live
        .timeline(&side_id)
        .into_iter()
        .find(|(_, i)| matches!(&i.body, ItemBody::UserMessage { .. }))
        .map(|(_, i)| i.id)
        .unwrap();
    for files in [false, true] {
        let action = Action::Rewind {
            session: side,
            to: to.clone(),
            files,
        };
        assert_eq!(r.app.act(action), rejected(Rejection::Unsupported {}));
    }
    // With the side chat idle, the parent's rewind goes ahead.
    assert_eq!(
        r.rewind(chasm_client::new_action_id(), "second"),
        done(None)
    );
    wait_until("the rewind to show", || !r.rewound().is_empty());
}

/// The file `name` of the fake Claude process that is run `run` of the
/// only session: processes count from 0, runs from 1.
fn process_file(live: &Live, name: &str, run: u32) -> PathBuf {
    live.fake.path().join(format!("{name}-{}", run - 1))
}

/// The prompts run `run` of the only session read, in order.
fn prompts_read(live: &Live, run: u32) -> Vec<String> {
    fs::read_to_string(process_file(live, "received", run))
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .filter(|v| v["type"] == "user")
        .map(|v| match &v["message"]["content"] {
            serde_json::Value::String(text) => text.clone(),
            parts => parts[0]["text"].as_str().unwrap().to_owned(),
        })
        .collect()
}

/// Waits for `session`'s turn `n` of run `run` to end, and gives how.
fn turn_end(live: &Live, session: SessionId, run: u32, n: u32) -> chasm_model::TurnOutcome {
    let id = session.to_string();
    let turn = chasm_model::TurnId {
        run: RunSeq(run),
        n,
    };
    let ended = || {
        live.live_state(&id)
            .last_turn_end
            .filter(|e| e.turn == turn)
    };
    wait_until(&format!("turn {n} of run {run} to end"), || {
        ended().is_some()
    });
    ended().unwrap().outcome
}

/// A Claude process that refuses prompts as signed out while `claude auth
/// status` says it is signed in is replaced for the next prompt by one
/// resuming the same conversation. The refused prompt isn't sent again by
/// chasm, the next one goes out once, and a new process that is refused
/// too isn't replaced until another prompt.
#[test]
fn a_claude_stuck_signed_out_is_restarted_for_the_next_prompt_once() {
    use chasm_model::TurnOutcome;
    let live = Live::new(&["### respond"; 3]);
    let mut app = App::new(&live);
    let session = new_session(&live, &mut app);
    let id = session.to_string();
    app.act(send(session, "say one", SendMode::Queue));
    assert_eq!(turn_end(&live, session, 1, 1), TurnOutcome::Completed {});
    let provider = live.live_state(&id).provider_session.unwrap();

    for run in [1, 2] {
        fs::write(process_file(&live, "lost-login", run), "").unwrap();
    }
    app.act(send(session, "say two", SendMode::Queue));
    assert_eq!(turn_end(&live, session, 1, 2), TurnOutcome::SignedOut {});
    assert!(!process_file(&live, "record", 2).exists());

    app.act(send(session, "say three", SendMode::Queue));
    assert_eq!(turn_end(&live, session, 2, 1), TurnOutcome::SignedOut {});
    assert_eq!(prompts_read(&live, 1), ["say one", "say two"]);
    assert_eq!(prompts_read(&live, 2), ["say three"]);
    // Refused again, it waits for the user.
    std::thread::sleep(Duration::from_millis(200));
    assert!(!process_file(&live, "record", 3).exists());

    app.act(send(session, "say four", SendMode::Queue));
    assert_eq!(turn_end(&live, session, 3, 1), TurnOutcome::Completed {});
    assert_eq!(prompts_read(&live, 2), ["say three"]);
    assert_eq!(prompts_read(&live, 3), ["say four"]);
    for run in [2, 3] {
        let record = fs::read_to_string(process_file(&live, "record", run)).unwrap();
        let record: serde_json::Value = serde_json::from_str(&record).unwrap();
        let args: Vec<&str> = (record["args"].as_array().unwrap().iter())
            .filter_map(|a| a.as_str())
            .collect();
        assert!(
            args.windows(2)
                .any(|w| w == ["--resume", provider.as_str()]),
            "{args:?}"
        );
    }
    assert_eq!(live.live_state(&id).provider_session, Some(provider));
    assert_eq!(
        user_texts(&live.timeline(&id)),
        ["say one", "say two", "say three", "say four"]
    );
}

/// A Claude that is signed out keeps its process, which refuses each
/// prompt; once the user signs in, the next prompt reaches a new process,
/// though the old one never finds the login.
#[test]
fn a_signed_out_claude_keeps_its_process_until_the_user_signs_in() {
    use chasm_model::TurnOutcome;
    let live = Live::new(&["### respond"; 2]);
    let mut app = App::new(&live);
    let session = new_session(&live, &mut app);
    let marker = live.fake.path().join("signed-out");
    fs::write(&marker, "").unwrap();
    fs::write(process_file(&live, "lost-login", 1), "").unwrap();
    for (n, text) in [(1, "say one"), (2, "say two")] {
        app.act(send(session, text, SendMode::Queue));
        assert_eq!(turn_end(&live, session, 1, n), TurnOutcome::SignedOut {});
    }
    assert_eq!(prompts_read(&live, 1), ["say one", "say two"]);
    assert!(!process_file(&live, "record", 2).exists());

    fs::remove_file(&marker).unwrap();
    app.act(send(session, "say two", SendMode::Queue));
    assert_eq!(turn_end(&live, session, 2, 1), TurnOutcome::Completed {});
    assert_eq!(prompts_read(&live, 1), ["say one", "say two"]);
    assert_eq!(prompts_read(&live, 2), ["say two"]);
}

const FLAGGED: &str = "Dangerous rm operation on possibly-empty variable path: $S/*.png in \
     `rm -f $S/*.png` (rewrite it as \"${S:?}\"/*.png or use a literal path)";

/// A Claude session bypassing permissions, run by the responding fake.
fn flagging() -> (Live, App, SessionId) {
    let live = Live::with_config(
        &["### respond"],
        &[],
        "agents:\n  default_mode:\n    claude: bypassPermissions\n",
    );
    let mut app = App::new(&live);
    let session = new_session(&live, &mut app);
    (live, app, session)
}

/// The session's requests, oldest first: whether a subagent asked, and how
/// each was answered.
fn requests(live: &Live, session: SessionId) -> Vec<(bool, Option<Resolution>)> {
    (live.timeline(&session.to_string()).into_iter())
        .filter_map(|(_, item)| match item.body {
            ItemBody::Request {
                req, resolution, ..
            } => Some((req.subagent().is_some(), resolution)),
            _ => None,
        })
        .collect()
}

fn went_back(how: &Option<Resolution>) -> bool {
    matches!(
        how,
        Some(Resolution::Denied {
            sent_back: true,
            ..
        })
    )
}

fn ended(live: &Live, session: SessionId) {
    wait_until("the turn to end", || {
        let state = live.live_state(&session.to_string());
        state.last_turn.is_some() && state.turn == TurnState::Idle {}
    });
}

/// Waits for a request to reach the user.
fn asked(live: &Live, session: SessionId) -> RequestId {
    wait_until("the user to be asked", || {
        !live
            .live_state(&session.to_string())
            .open_requests
            .is_empty()
    });
    live.live_state(&session.to_string()).open_requests[0]
        .id
        .clone()
}

/// Neither does an answer given before chasmd has passed the message on
/// overtake it.
#[test]
fn answers_dont_overtake_a_message_still_on_its_way() {
    for answered in [true, false] {
        let live = Live::with_vars(&["### respond"], &[("CHASM_TEST_STEER_DELAY_MS", "200")]);
        let (session_id, _) = live.new_session();
        let session: SessionId = session_id.parse().unwrap();
        let mut app = App::new(&live);
        assert_eq!(app.act(send(session, "form", SendMode::Queue)), done(None));
        let request = asked(&live, session);
        let text = "> each version\n\nNot sure about this";
        assert_eq!(app.act(send(session, text, SendMode::Steer)), done(None));
        let stored: i64 = (live.env.db())
            .query_row(
                "SELECT count(*) FROM prompts WHERE session_id = ?1 AND text = ?2",
                [&session_id, text],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(stored, 1);
        let open = &live.live_state(&session_id).open_requests[0];
        let chasm_model::Request::Question { questions } = &open.req else {
            panic!("{open:?}");
        };
        let reply = match answered {
            true => Action::Answer {
                session,
                request,
                answers: (questions.iter())
                    .map(|q| chasm_protocol::QuestionAnswer {
                        question: q.question.clone(),
                        labels: vec![q.options[0].label.clone()],
                        text: None,
                    })
                    .collect(),
                from: None,
            },
            false => Action::Deny {
                session,
                request,
                message: None,
                from: None,
                chat: None,
            },
        };
        assert_eq!(app.act(reply), done(None));
        wait_until("the turn to end", || {
            live.live_state(&session_id).turn == TurnState::Idle {}
        });
        let state = live.live_state(&session_id);
        assert_eq!(state.last_turn.map(|t| t.n), Some(1), "one turn");
        let timeline = live.timeline(&session_id);
        assert_eq!(user_texts(&timeline), ["form", text]);
        let request = timeline.iter().find_map(|(_, i)| match &i.body {
            ItemBody::Request { resolution, .. } => resolution.clone(),
            _ => None,
        });
        let request = format!("{request:?}");
        assert_eq!(request.contains("ubuntu-latest"), answered, "{request}");
        assert!(!request.contains("Not sure"), "{request}");
    }
}

/// A delete Claude's safety check flags while Claude bypasses permissions
/// goes back to Claude, which writes it another way in the same turn. The
/// user is never asked.
#[test]
fn a_flagged_command_goes_back_to_claude_when_bypassing_permissions() {
    let (live, mut app, session) = flagging();
    let index = app.subscribe(Topic::Index {});
    assert_eq!(
        app.act(send(session, "flagged", SendMode::Queue)),
        done(None)
    );
    ended(&live, session);
    let asked = requests(&live, session);
    let [
        (
            false,
            Some(Resolution::Denied {
                action: None,
                message: Some(message),
                sent_back: true,
            }),
        ),
    ] = &asked[..]
    else {
        panic!("{asked:?}");
    };
    assert!(message.contains(FLAGGED), "{message}");
    assert!(message.starts_with("Chasm sent this command back automatically"));
    // The session goes on to a finished turn as if nothing had asked.
    app.wait("the finished turn", |app| {
        app.summary(index, session).is_some_and(|s| {
            matches!(
                s.effective_attention.as_ref().map(|a| &a.reason),
                Some(chasm_protocol::AttentionReason::TurnCompleted {})
            )
        })
    });
}

/// A flagged command Claude asks about while chasmd is down goes back once
/// it is up, and once only: not after a restart before Claude takes the
/// answer up, nor with the projection built again. Also when all the run's
/// output is read before recovery ends, so that nothing more of the run has
/// the scheduler look at it afterwards.
#[test]
fn a_flagged_command_read_before_recovery_ends_goes_back() {
    let u = "00000000-0000-4000-8000-000000000001";
    let request = serde_json::json!({
        "type": "control_request", "request_id": "perm-1", "request": {
            "subtype": "can_use_tool", "tool_name": "Bash",
            "input": {"command": "rm -f $S/*.png"}, "permission_suggestions": [],
            "decision_reason": FLAGGED, "decision_reason_type": "safetyCheck",
            "classifier_approvable": false, "suppress_always_allow_rule": true}});
    let message = format!(
        "Chasm sent this command back automatically; the user hasn't seen it or refused it. \
         It wasn't run: Claude Code flagged it as possibly dangerous. Its reason:\n\n\
         {FLAGGED}\n\n\
         Double-check that the command is safe. If it is, rewrite it so the check can verify \
         it, for example with literal paths or \"${{VAR:?}}\" and each delete as a simple \
         command of its own, then carry on. Don't hide or disguise a delete to get past the \
         check. If it can't be written that way, ask the user."
    );
    let answer = serde_json::json!({
        "type": "control_response", "response": {"subtype": "success", "request_id": "perm-1",
            "response": {"behavior": "deny", "message": message,
                "decisionClassification": "config"}}});
    let script = [
        r#">>> {"type":"control_request","request_id":"mode","request":{"subtype":"set_permission_mode","mode":"bypassPermissions"}}"#.into(),
        r#"{"type":"control_response","response":{"subtype":"success","request_id":"mode","response":{"mode":"bypassPermissions"}}}"#.into(),
        format!(">>> {}", user_line(u, "clean up")),
        system_init().replace("\"default\"", "\"bypassPermissions\""),
        replay(u, "clean up"),
        "### await $FAKE_CLAUDE_DIR/ask".into(),
        request.to_string(),
        "### await $FAKE_CLAUDE_DIR/read".into(),
        format!(">>> {answer}"),
        result(),
        "### hang".into(),
    ]
    .join("\n");
    let mut live = Live::with_config(
        &[&script],
        &[],
        "agents:\n  default_mode:\n    claude: bypassPermissions\n",
    );
    let mut app = App::new(&live);
    let session = new_session(&live, &mut app);
    let id = session.to_string();
    assert_eq!(
        app.act(send(session, "clean up", SendMode::Queue)),
        done(None)
    );
    wait_until("the turn to start", || {
        live.live_state(&id).last_turn.is_some()
    });
    drop(app);
    let answers = |live: &Live| {
        accepted(live, &id, "1")
            .iter()
            .filter(|(_, p)| String::from_utf8_lossy(p).contains("perm-1"))
            .count()
    };
    live.kill9();
    let set = live.vars.len();
    // For the chasmd that sends the command back.
    live.vars.push(("CHASM_TEST_RECOVERED_DELAY_MS", "300"));
    fs::write(live.fake.path().join("ask"), "").unwrap();
    live.start();
    wait_until("the command to go back", || answers(&live) == 1);
    live.vars.truncate(set);
    for rebuild in [false, true] {
        live.kill9();
        if rebuild {
            let dir = live.env.paths.data_dir.clone();
            for suffix in ["", "-wal", "-shm"] {
                let _ = fs::remove_file(dir.join(format!("cache.sqlite{suffix}")));
            }
        }
        live.start();
        wait_until("the request to be read again", || {
            requests(&live, session).len() == 1
        });
        assert!(live.live_state(&id).open_requests.is_empty());
    }
    fs::write(live.fake.path().join("read"), "").unwrap();
    ended(&live, session);
    assert_eq!(answers(&live), 1);
    assert!(went_back(&requests(&live, session)[0].1));
}

/// Continuing a Claude session that chasm didn't start brings the images
/// its transcript holds, into the session's own directory.
#[test]
fn a_resumed_session_brings_the_images_of_its_transcript() {
    use base64::Engine as _;
    let live = Live::with_vars(&["### hang\n"], &[HISTORY_TICK]);
    let cwd = project(&live);
    let mut png = b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR\0\0\0\x20\0\0\0\x10".to_vec();
    // Longer than a line of text a transcript has.
    png.extend(vec![7; 1_500_000]);
    let data = base64::engine::general_purpose::STANDARD.encode(&png);
    let records = [
        serde_json::json!({"type": "user", "uuid": "e1", "parentUuid": null, "sessionId": SID,
            "cwd": cwd, "timestamp": "2026-01-01T00:00:00Z",
            "message": {"role": "user", "content": "inspect the walrus picture"}}),
        serde_json::json!({"type": "assistant", "uuid": "e2", "parentUuid": "e1",
            "timestamp": "2026-01-01T00:00:05Z", "message": {"id": "m1", "role": "assistant",
            "content": [{"type": "tool_use", "id": "tu_1", "name": "Read",
                "input": {"file_path": "/gone/walrus.png"}}]}}),
        serde_json::json!({"type": "user", "uuid": "e3", "parentUuid": "e2",
            "timestamp": "2026-01-01T00:00:06Z", "message": {"role": "user",
            "content": [{"type": "tool_result", "tool_use_id": "tu_1", "content": [
                {"type": "image", "source": {"type": "base64", "media_type": "image/png",
                    "data": data}}]}]}}),
        serde_json::json!({"type": "assistant", "uuid": "e4", "parentUuid": "e3",
            "timestamp": "2026-01-01T00:00:09Z", "message": {"id": "m2", "role": "assistant",
            "content": [{"type": "text", "text": "A walrus."}]}}),
    ];
    let transcript = (live.fake.path().join("projects/-p")).join(format!("{SID}.jsonl"));
    fs::create_dir_all(transcript.parent().unwrap()).unwrap();
    let lines: String = records.iter().map(|r| format!("{r}\n")).collect();
    fs::write(&transcript, lines).unwrap();
    let mut app = App::new(&live);
    search_history(&mut app, "walrus", 1);
    let ActResult::Done {
        created: Some(Created::Session { session }),
        ..
    } = app.act(Action::NewSession {
        parent: None,
        harness: chasm_model::Harness::Claude,
        cwd: cwd.to_str().unwrap().to_owned(),
        resume: Some(SID.to_owned()),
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
    let mut call = None;
    wait_until("the earlier read", || {
        call = (live.timeline(&session.to_string()).into_iter())
            .find(|(_, item)| matches!(item.body, ItemBody::ToolCall { .. }))
            .map(|(_, item)| item.id);
        call.is_some()
    });
    let got = app.fetch(FetchReq::ToolImage {
        session,
        item: call.unwrap(),
        index: 0,
    });
    let Ok(FetchBody::ToolImage { path }) = got else {
        panic!("{got:?}\n{}", live.log());
    };
    assert_eq!(path.file_name().unwrap(), "walrus.png");
    assert!(fs::read(&path).unwrap() == png);
    let dir = live.env.paths.data_dir.join("sessions");
    assert!(path.starts_with(dir.join(session.to_string())), "{path:?}");
}
