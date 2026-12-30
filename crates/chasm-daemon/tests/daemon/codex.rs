//! Codex sessions end to end: a real chasmd whose Codex runs are fake-codex
//! playing `chasm_codex`'s scenarios and recordings, driven as the app
//! drives them.

use crate::support;

use std::fs;
use std::path::PathBuf;

use chasm_client::ctl::{self, Request as Ctl, Response};
use chasm_fake::codex as scenario;
use chasm_model::{
    ActionId, Handshake, Harness, Item, ItemBody, Request, RunSeq, RunState, SessionId, ToolKind,
    ToolOutcome, TurnState,
};
use chasm_protocol::{ActResult, Action, Created, Rejection, SendMode};
use chasm_run::session_dir::{self, IN_LOG, InRecord};
use serde_json::Value;
use support::app::App;
use support::live::{Live, now_ns};
use support::wait_until;

/// The thread `session`'s and `resume`'s scripts open.
const THREAD: &str = "01a24df0-4e49-7532-a01e-c4730af5d480";

fn scripts(name: &str) -> Vec<String> {
    scenario::scripts(name).unwrap()
}

fn project(live: &Live) -> PathBuf {
    let cwd = live.env.home.path().join(format!("proj-{}", now_ns()));
    fs::create_dir(&cwd).unwrap();
    cwd
}

fn new_session(live: &Live, app: &mut App, ask_approvals: bool) -> SessionId {
    let cwd = project(live);
    match app.act(Action::NewSession {
        parent: None,
        harness: Harness::Codex,
        cwd: cwd.to_str().unwrap().to_owned(),
        resume: None,
        fork: false,
        ask_approvals,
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

fn send(app: &mut App, session: SessionId, text: &str) -> ActionId {
    send_as(app, session, text, SendMode::Queue)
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

/// The JSON chasm wrote to the run, in order, each with how much of
/// Codex's output there was as it was written.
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
        // A write may hold more than one message.
        .flat_map(|(at, payload)| {
            payload
                .split(|b| *b == b'\n')
                .filter(|l| !l.is_empty())
                .map(|l| (at, serde_json::from_slice::<Value>(l).unwrap()))
                .collect::<Vec<_>>()
        })
        .collect()
}

fn written(live: &Live, session: &str, run: &str) -> Vec<Value> {
    accepted(live, session, run)
        .into_iter()
        .map(|(_, w)| w)
        .collect()
}

/// The methods of what chasm wrote, a reply to Codex as `reply`.
fn methods(writes: &[Value]) -> Vec<String> {
    writes
        .iter()
        .map(|w| w["method"].as_str().unwrap_or("reply").to_owned())
        .collect()
}

/// Where Codex's output holds the line `pred` picks, from its end.
fn out_end(live: &Live, session: &str, run: &str, pred: impl Fn(&Value) -> bool) -> u64 {
    let out = fs::read(live.dir(session, run).join(session_dir::OUT)).unwrap();
    let mut end = 0;
    for line in out.split_inclusive(|b| *b == b'\n') {
        end += line.len() as u64;
        if let Ok(msg) = serde_json::from_slice::<Value>(line)
            && pred(&msg)
        {
            return end;
        }
    }
    panic!("no such line from Codex")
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

#[test]
fn codex_mcp_refresh_orders_notifications_and_rejects_non_browser_urls() {
    use chasm_protocol::{FetchReq, McpStatus, Topic};
    let mut script = scripts("unsupported").remove(0);
    script.push_str(r#"
{"dir":"in","msg":{"id":"a","method":"mcpServerStatus/list"}}
{"dir":"out","msg":{"method":"mcpServer/startupStatus/updated","params":{"threadId":"01a24def-bd19-7ba1-b239-cfdfe316bbf7","name":"docs","status":"starting"}}}
{"dir":"out","msg":{"id":"a","result":{"data":[{"name":"docs","runtimeStatus":"connected"},{"name":"search","runtimeStatus":"failed","authStatus":"notLoggedIn"},{"name":"wiki","runtimeStatus":"authenticationRequired","authStatus":"oAuth"}],"nextCursor":"more"}}}
{"dir":"out","msg":{"method":"mcpServer/startupStatus/updated","params":{"threadId":"01a24def-bd19-7ba1-b239-cfdfe316bbf7","name":"wiki","status":"ready"}}}
{"dir":"in","msg":{"id":"b","method":"mcpServerStatus/list"}}
{"dir":"out","msg":{"id":"b","result":{"data":[{"name":"web","runtimeStatus":"authenticationRequired","authStatus":"notLoggedIn"}]}}}
{"dir":"in","msg":{"id":"c","method":"mcpServer/oauth/login"}}
{"dir":"out","msg":{"id":"c","result":{"authorizationUrl":"file:///tmp/fixture"}}}
{"dir":"in","msg":{"id":"d","method":"mcpServerStatus/list"}}
{"do":"exit","code":0}
"#);
    let live = Live::codex(&[script]);
    let mut app = App::new(&live);
    let session = new_session(&live, &mut app, false);
    let handle = app.subscribe(Topic::Live { session });
    send(&mut app, session, "MCP fixture");
    wait_turn(&live, &session.to_string(), RunSeq(1), 1);
    let request = |sign_in| FetchReq::Mcp {
        session,
        run: RunSeq(1),
        sign_in,
        callback: None,
    };
    app.fetch(request(None)).unwrap();
    app.wait("list", |a| a.live(handle).is_some_and(|s| s.mcp.len() == 4));
    let rows = app.live(handle).unwrap().mcp;
    let unsafe_url = app.fetch(request(Some(rows[2].key.clone())));
    let start = std::time::Instant::now();
    let closed = app.fetch(request(None));
    let elapsed = start.elapsed();
    assert!(
        rows[0].status == McpStatus::Connected
            && rows[1].status == McpStatus::Failed
            && rows[3].status == McpStatus::Connected
            && rows[3].can_sign_in
            && unsafe_url.is_err()
            && closed.is_err()
            && elapsed.as_secs() < 10,
        "{rows:?} {unsafe_url:?} {closed:?} {elapsed:?}"
    );
}

#[test]
fn codex_mcp_scopes_status_and_sign_in_to_the_thread_and_environment() {
    use chasm_protocol::{FetchBody, FetchReq, McpStatus, Topic};
    let mut script = scripts("unsupported").remove(0);
    script.push_str(r#"
{"dir":"in","msg":{"id":"a","method":"mcpServerStatus/list"},"match":{"params":{"threadId":"01a24def-bd19-7ba1-b239-cfdfe316bbf7","detail":"toolsAndAuthOnly"}}}
{"dir":"out","msg":{"id":"a","result":{"data":[{"name":"docs","runtimeStatus":"connected","authStatus":"notLoggedIn"}],"nextCursor":"page2"}}}
{"dir":"in","msg":{"id":"b","method":"mcpServerStatus/list"},"match":{"params":{"cursor":"page2"}}}
{"dir":"out","msg":{"id":"b","result":{"data":[{"name":"docs","environmentId":"remote","runtimeStatus":"authenticationRequired","authStatus":"notLoggedIn","httpUrl":"private-fixture"}]}}}
{"dir":"in","msg":{"id":"c","method":"mcpServer/oauth/login"},"match":{"params":{"name":"docs","environmentId":"remote","threadId":"01a24def-bd19-7ba1-b239-cfdfe316bbf7"}}}
{"dir":"out","msg":{"id":"c","result":{"authorizationUrl":"https://example.invalid/?state=private-fixture","loginId":"login"}}}
{"do":"wait","file":"complete"}
{"dir":"out","msg":{"method":"mcpServer/oauthLogin/completed","params":{"threadId":"01a24def-bd19-7ba1-b239-cfdfe316bbf7","name":"docs","loginId":"login","success":false,"error":"private-fixture"}}}
{"dir":"out","msg":{"method":"mcpServer/startupStatus/updated","params":{"threadId":"01a24def-bd19-7ba1-b239-cfdfe316bbf7","name":"docs","status":"failed","error":"private-fixture"}}}
"#);
    let live = Live::codex(&[script]);
    let mut app = App::new(&live);
    let session = new_session(&live, &mut app, false);
    let handle = app.subscribe(Topic::Live { session });
    send(&mut app, session, "MCP fixture");
    wait_turn(&live, &session.to_string(), RunSeq(1), 1);
    let request = |sign_in| FetchReq::Mcp {
        session,
        run: RunSeq(1),
        sign_in,
        callback: None,
    };
    app.fetch(request(None)).unwrap();
    app.wait("MCP pages", |a| {
        a.live(handle).is_some_and(|s| s.mcp.len() == 2)
    });
    let rows = app.live(handle).unwrap().mcp;
    assert_eq!(rows[0].status, McpStatus::Connected);
    assert_eq!(rows[1].status, McpStatus::NeedsSignIn);
    let Ok(FetchBody::Mcp {
        browser: Some(browser),
        callback_expected: false,
    }) = app.fetch(request(Some(rows[1].key.clone())))
    else {
        panic!("no sign-in")
    };
    assert!(browser.as_str().contains("private-fixture"));
    fs::write(live.codex_dir().join("complete"), "").unwrap();
    app.wait("MCP notifications", |a| {
        a.live(handle)
            .is_some_and(|s| s.mcp[0].status == McpStatus::Failed && s.mcp[1].sign_in_failed)
    });
    let out =
        fs::read_to_string(live.dir(&session.to_string(), "1").join(session_dir::OUT)).unwrap();
    assert!(!out.contains("private-fixture"));
}

fn args(live: &Live, n: usize) -> Vec<String> {
    live.codex_record(n)["args"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a.as_str().unwrap().to_owned())
        .collect()
}

/// A session that asks for approvals runs Codex read-only and on request:
/// the command Codex asks to run is an approval card, approved, and the
/// command's call and the reply show in the timeline. chasm's skill is
/// Codex's extra skills root.
#[test]
fn a_command_codex_asks_to_run_is_approved() {
    let live = Live::codex(&scripts("tool-approval"));
    let mut app = App::new(&live);
    let session = new_session(&live, &mut app, true);
    let session_id = session.to_string();
    let sent = send(&mut app, session, "Run the shell command `touch b.txt`.");
    let open = wait_request(&live, &session_id);
    let Request::Approval { tool, input, .. } = &open.req else {
        panic!("{open:?}");
    };
    assert_eq!(
        (tool.as_str(), input["command"].as_str()),
        ("Bash", Some("touch b.txt"))
    );
    done(app.act(Action::Approve {
        session,
        request: open.id.clone(),
        mode: None,
        from: None,
        chat: None,
    }));
    wait_turn(&live, &session_id, RunSeq(1), 1);

    assert_eq!(
        args(&live, 0),
        [
            "app-server",
            "-c",
            r#"approval_policy="on-request""#,
            "-c",
            r#"sandbox_mode="read-only""#
        ]
    );
    let writes = written(&live, &session_id, "1");
    assert_eq!(
        methods(&writes),
        [
            "initialize",
            "initialized",
            "skills/extraRoots/set",
            "model/list",
            "config/read",
            "thread/start",
            "turn/start",
            "reply"
        ]
    );
    let skills = live
        .env
        .paths
        .data_dir
        .join(chasm_daemon::plugin::CODEX.dir)
        .join("skills");
    assert_eq!(
        writes[2]["params"]["extraRoots"],
        serde_json::json!([skills.to_str().unwrap()])
    );
    assert!(skills.join("chasm/SKILL.md").is_file());
    assert_eq!(writes[6]["params"]["clientUserMessageId"], sent.to_string());
    assert_eq!(
        writes[7],
        serde_json::json!({"id": 0, "result": {"decision": "accept"}})
    );
    let state = live.live_state(&session_id);
    assert_eq!(
        state.handshake.map(|h| h.stage),
        Some(Handshake::Ready {
            session: "01a24def-bd19-7ba1-b239-cfdfe316bbf7".into()
        })
    );
    assert_eq!(state.model.as_deref(), Some("gpt-6-astra"));
    let timeline = live.timeline(&session_id);
    let tools: Vec<_> = timeline
        .iter()
        .filter_map(|(_, i)| match &i.body {
            ItemBody::ToolCall {
                tool,
                result: Some(result),
                ..
            } => Some((*tool, result.outcome)),
            _ => None,
        })
        .collect();
    assert_eq!(tools, [(ToolKind::Bash, ToolOutcome::Success)]);
    assert_eq!(texts(&timeline).last().unwrap().1, "done");
}

#[test]
fn project_close_rechecks_a_queued_reply_to_the_second_approval() {
    project_close_rechecks_second_approval(true);
}

#[test]
fn project_close_rechecks_a_projected_reply_to_the_second_approval() {
    project_close_rechecks_second_approval(false);
}

fn new_close_project(live: &Live, app: &mut App) -> (chasm_protocol::ProjectId, SessionId) {
    let cwd = project(live)
        .canonicalize()
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned();
    let ActResult::Done {
        created: Some(Created::Project { project, .. }),
        ..
    } = app.act(Action::OpenProject { path: cwd.clone() })
    else {
        panic!("could not open project")
    };
    let ActResult::Done {
        created: Some(Created::Session { session }),
        ..
    } = app.act(Action::NewSession {
        parent: None,
        harness: Harness::Codex,
        cwd,
        resume: None,
        fork: false,
        ask_approvals: true,
        model: None,
        effort: None,
        mode: None,
        last_picked: false,
    })
    else {
        panic!("could not create agent")
    };
    done(app.act(Action::KeepSidebarProjects {
        projects: vec![project.clone()],
    }));
    (project, session)
}

fn close_plan(
    app: &App,
    index: chasm_client::TopicHandle,
    workspace: chasm_client::TopicHandle,
    project: &chasm_protocol::ProjectId,
    session: SessionId,
) -> chasm_protocol::ProjectClosePlan {
    use chasm_client::View;
    use chasm_protocol::{ProjectCloseActivity, ProjectClosePlan, ProjectCloseTab, SessionStatus};

    let summary = app.summary(index, session).unwrap();
    let View::Workspace(view) = &app.store.get(workspace).unwrap().view else {
        panic!("no workspace");
    };
    assert!(view.sidebar_projects.contains(project));
    ProjectClosePlan {
        agents: vec![session],
        tabs: view
            .layouts
            .values()
            .flat_map(|l| {
                l.windows.iter().map(|w| ProjectCloseTab {
                    worktree: l.worktree.clone(),
                    window: w.id,
                    panes: w
                        .root
                        .leaves()
                        .into_iter()
                        .map(|(p, b)| (p, b.clone()))
                        .collect(),
                })
            })
            .collect(),
        active_agents: ProjectCloseActivity::observed(
            summary.clock,
            summary.status == SessionStatus::Working {},
            summary.open_request.is_some(),
        )
        .into_iter()
        .map(|activity| (session, activity))
        .collect(),
        open_requests: summary
            .open_request_ids
            .into_iter()
            .map(|request| (session, request))
            .collect(),
        ..Default::default()
    }
}

/// Whether a SIGSTOP sent to `pid` has taken effect. `kill` returns before
/// it has: until the thread that takes the signal is scheduled, the others
/// go on running, and each stops only on its way out of the kernel.
fn all_threads_stopped(pid: i32) -> bool {
    #[cfg(target_os = "linux")]
    return fs::read_dir(format!("/proc/{pid}/task"))
        .unwrap()
        .all(|task| {
            // The state follows the name, which is in parentheses. A thread
            // that ended meanwhile was still running.
            fs::read_to_string(task.unwrap().path().join("stat")).is_ok_and(|stat| {
                stat.rsplit_once(')')
                    .is_some_and(|(_, rest)| rest.trim_start().starts_with('T'))
            })
        });
    #[cfg(not(target_os = "linux"))]
    {
        let ps = std::process::Command::new("ps")
            .args(["-o", "state=", "-p", &pid.to_string()])
            .output()
            .unwrap();
        assert!(ps.status.success(), "no process {pid}");
        ps.stdout.trim_ascii_start().starts_with(b"T")
    }
}

/// A stopped shim, which goes on once this is dropped.
struct Paused(i32);

impl Drop for Paused {
    fn drop(&mut self) {
        unsafe { libc::kill(self.0, libc::SIGCONT) };
    }
}

/// Stops the shim of `session`'s first run.
fn pause_shim(live: &Live, session: &str) -> Paused {
    let child: session_dir::ChildInfo =
        session_dir::read_json(&live.dir(session, "1"), session_dir::CHILD)
            .unwrap()
            .unwrap();
    let pid = chasm_run::sample::proc(child.pid).unwrap().ppid;
    assert!(pid > 1);
    assert_eq!(unsafe { libc::kill(pid, libc::SIGSTOP) }, 0);
    let paused = Paused(pid);
    wait_until("the shim to stop", || all_threads_stopped(pid));
    paused
}

fn project_close_rechecks_second_approval(queued: bool) {
    use chasm_client::View;
    use chasm_protocol::Topic;

    let script = scripts("tool-approval").remove(0);
    let mut steps = String::new();
    for line in script.lines() {
        let mut step: Value = serde_json::from_str(line).unwrap();
        if step["dir"] == "in" && step["msg"]["id"] == 0 {
            step["msg"]["id"] = 1.into();
            steps += &format!("{step}\n");
            break;
        }
        steps += line;
        steps.push('\n');
        if step["msg"]["method"] == "item/commandExecution/requestApproval" {
            step["msg"]["id"] = 1.into();
            steps += &format!("{step}\n");
        }
    }
    let live = Live::codex(&[steps]);
    let mut app = App::new(&live);
    let index = app.subscribe(Topic::Index {});
    let workspace = app.subscribe(Topic::Workspace {});
    let (project, session) = new_close_project(&live, &mut app);
    send(&mut app, session, "Ask twice");
    let detail = app.subscribe(Topic::Live { session });
    app.wait("two approvals", |app| {
        app.live(detail)
            .is_some_and(|s| s.state.open_requests.len() == 2)
            && app
                .summary(index, session)
                .is_some_and(|s| s.open_request_ids.len() == 2)
    });
    let requests = app.live(detail).unwrap().state.open_requests;
    let plan = |app: &App| close_plan(app, index, workspace, &project, session);
    let stale = plan(&app);
    let sid = session.to_string();
    // Pausing the disposable shim keeps the real Approve action's reply
    // committed in the outbox without a matching projected input.
    let paused = queued.then(|| pause_shim(&live, &sid));
    done(app.act(Action::Approve {
        session,
        request: requests[1].id.clone(),
        mode: None,
        from: None,
        chat: None,
    }));
    let reply_projected = |app: &App| {
        app.live(detail).is_some_and(|s| {
            s.state.open_requests.len() == 1 && s.state.open_requests[0].id == requests[0].id
        })
    };
    if queued {
        let status: String = live
            .env
            .db()
            .query_row(
                "SELECT status FROM outbox WHERE intent_id = ?1",
                [chasm_daemon::outbox::IntentId::approve(
                    &sid,
                    "1",
                    &requests[1].id.provider,
                )],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(status, "pending");
        assert_eq!(app.live(detail).unwrap().state.open_requests.len(), 2);
    } else {
        app.wait("second reply projected", reply_projected);
    }
    let close = |plan| Action::CloseProject {
        project: project.clone(),
        plan,
    };
    assert_eq!(
        app.act(close(stale.clone())),
        ActResult::Rejected {
            reason: Rejection::ProjectCloseChanged {}
        }
    );
    assert_eq!(plan(&app).tabs, stale.tabs);
    assert!(app.summary(index, session).unwrap().disposition.is_none());
    drop(paused);
    app.wait("second reply projected", reply_projected);
    app.wait("one approval in the sidebar", |app| {
        app.summary(index, session)
            .is_some_and(|s| s.open_request_ids == [requests[0].id.clone()])
    });
    done(app.act(close(plan(&app))));
    assert!(matches!(
        app.summary(index, session).unwrap().disposition,
        Some(chasm_protocol::Disposition::Archived { .. })
    ));
    assert!(matches!(
        &app.store.get(workspace).unwrap().view,
        View::Workspace(view) if !view.sidebar_projects.contains(&project) && view.layouts.is_empty()
    ));
}

fn speed_handshake() -> String {
    let capture = &scripts("choose")[0];
    let (handshake, _) = capture.split_once("\"method\": \"turn/start\"").unwrap();
    handshake.rsplit_once('\n').unwrap().0.to_owned()
}

#[test]
fn an_unrequested_paid_speed_is_cleared_before_a_turn() {
    let mut script = speed_handshake().replace(
        "\"serviceTier\": \"default\"",
        "\"serviceTier\": \"priority\"",
    );
    script.push_str(r#"
{"dir":"in","msg":{"method":"thread/settings/update","id":"clear"},"match":{"params":{"serviceTier":null}}}
{"dir":"out","msg":{"id":"clear","result":{}}}
{"dir":"in","msg":{"method":"turn/start","id":"one"}}
"#);
    let live = Live::codex(&[script]);
    let mut app = App::new(&live);
    let session = new_session(&live, &mut app, false);
    send(&mut app, session, "first");
    wait_until("Standard and prompt", || {
        written(&live, &session.to_string(), "1").len() >= 8
    });
    let writes = written(&live, &session.to_string(), "1");
    assert_eq!(writes[6]["params"].get("serviceTier"), Some(&Value::Null));
}

#[test]
fn a_failed_speed_change_holds_the_prompt_until_a_successful_retry() {
    let mut script = speed_handshake();
    script.push_str(r#"
{"dir":"in","msg":{"method":"thread/settings/update","id":"denied"}}
{"dir":"out","msg":{"id":"denied","error":{"message":"fast refused"}}}
{"dir":"in","msg":{"method":"thread/settings/update","id":"fast"},"match":{"params":{"serviceTier":"priority"}}}
{"dir":"out","msg":{"id":"fast","result":{}}}
{"dir":"in","msg":{"method":"turn/start","id":"one"}}
{"dir":"out","msg":{"id":"one","error":{"message":"turn refused"}}}
{"dir":"in","msg":{"method":"thread/settings/update","id":"slow"},"match":{"params":{"serviceTier":null}}}
{"dir":"out","msg":{"id":"slow","error":{"message":"tier refused"}}}
{"dir":"in","msg":{"method":"thread/settings/update","id":"retry"}}
{"dir":"out","msg":{"id":"retry","result":{}}}
{"dir":"in","msg":{"method":"turn/start","id":"two"}}
"#);
    let live = Live::codex(&[script]);
    let mut app = App::new(&live);
    let session = new_session(&live, &mut app, false);
    let sid = session.to_string();
    let handle = app.subscribe(chasm_protocol::Topic::Live { session });
    app.wait("Codex catalog", |app| {
        app.live(handle).is_some_and(|s| !s.models().is_empty())
    });
    let speed = |id: &str| Action::SetSpeed {
        session,
        tier: id.into(),
        confirmed: id == "priority",
    };
    done(app.act(speed("priority")));
    send(&mut app, session, "first");
    wait_until("Fast refused", || {
        live.live_state(&sid).choices_answered == 1
    });
    done(app.act(speed("priority")));
    wait_turn(&live, &sid, RunSeq(1), 1);
    done(app.act(speed("default")));
    send(&mut app, session, "second");
    wait_until("tier refused", || {
        live.live_state(&sid).choices_answered == 3
    });
    done(app.act(speed("default")));
    wait_until("second turn", || written(&live, &sid, "1").len() >= 12);
    let writes = written(&live, &sid, "1");
    assert_eq!(
        methods(&writes)[6..],
        [
            "thread/settings/update",
            "thread/settings/update",
            "turn/start",
            "thread/settings/update",
            "thread/settings/update",
            "turn/start"
        ]
    );
    assert_eq!(writes[6]["params"]["serviceTier"], "priority");
    assert_eq!(writes[9]["params"].get("serviceTier"), Some(&Value::Null));
}

/// A model and an effort chosen while a turn runs, and a steer sent then,
/// wait for the turn's end: Codex can't steer. The choices are written
/// first, each once Codex answered the one before, and the prompt after
/// them; an interrupt then stops the turn mid-stream.
#[test]
fn choices_and_prompts_wait_for_the_turn_and_an_interrupt_stops_it() {
    let mut runs = scripts("choose");
    // The first turn stays open until what waits for its end is chosen.
    let held = r#"{"do": "wait", "file": "go"}"#;
    runs[0] = runs[0].replace(r#"{"do": "sleep", "ms": 3000}"#, held);
    let live = Live::codex(&runs);
    let mut app = App::new(&live);
    let session = new_session(&live, &mut app, false);
    let session_id = session.to_string();
    send(&mut app, session, "Reply with one word: pong.");
    wait_until("the first turn and the models", || {
        let state = live.live_state(&session_id);
        matches!(state.turn, TurnState::Running { .. }) && !state.models.is_empty()
    });
    let unsupported = ActResult::Rejected {
        reason: Rejection::Unsupported {},
    };
    assert_eq!(
        app.act(Action::SetModel {
            session,
            model: "nope".into(),
            picked: false,
        }),
        unsupported
    );
    done(app.act(Action::SetModel {
        session,
        model: "gpt-6.2-sol".into(),
        picked: false,
    }));
    done(app.act(Action::SetEffort {
        session,
        effort: "low".into(),
        picked: false,
    }));
    send_as(
        &mut app,
        session,
        "Write a 600-word essay about rivers. Do not use any tools.",
        SendMode::Queue,
    );
    fs::write(live.codex_dir().join("go"), "").unwrap();
    wait_until("the second turn to stream", || {
        let state = live.live_state(&session_id);
        matches!(state.turn, TurnState::Running { .. })
            && state.last_turn.is_some()
            && texts(&live.timeline(&session_id))
                .iter()
                .filter(|(who, _)| who == "agent")
                .count()
                > 1
    });
    let TurnState::Running { turn, .. } = live.live_state(&session_id).turn else {
        unreachable!();
    };
    done(app.act(Action::Interrupt { session, turn }));
    wait_turn(&live, &session_id, RunSeq(1), 2);

    let (at, writes): (Vec<u64>, Vec<Value>) =
        accepted(&live, &session_id, "1").into_iter().unzip();
    assert_eq!(
        methods(&writes)[6..],
        [
            "turn/start",
            "thread/settings/update",
            "thread/settings/update",
            "turn/start",
            "turn/interrupt"
        ]
    );
    assert_eq!(writes[7]["params"]["model"], "gpt-6.2-sol");
    assert_eq!(writes[8]["params"]["effort"], "low");
    // The interrupt names the turn Codex started for the essay.
    assert_eq!(
        writes[10]["params"]["turnId"],
        "01a24df5-bc9c-7040-9dc3-75f654bf9182"
    );
    // Nothing went into the first turn.
    let first_ended = out_end(&live, &session_id, "1", |m| m["method"] == "turn/completed");
    assert!(at[7] >= first_ended);
    // Each choice and the prompt wait for the answer to the one before.
    for ix in [7, 8] {
        let id = writes[ix]["id"].clone();
        let answered = out_end(&live, &session_id, "1", |m| {
            m["id"] == id && m.get("method").is_none()
        });
        assert!(at[ix + 1] >= answered, "{id}");
    }
    let state = live.live_state(&session_id);
    assert_eq!(state.model.as_deref(), Some("gpt-6.2-sol"));
    assert_eq!(state.effort.as_deref(), Some("low"));
    let ended: Vec<_> = live
        .timeline(&session_id)
        .into_iter()
        .filter_map(|(_, i)| match i.body {
            ItemBody::Notice {
                notice: chasm_model::Notice::Interrupted {},
            } => Some(()),
            _ => None,
        })
        .collect();
    assert_eq!(ended.len(), 1);
}

#[test]
fn codex_stops_only_the_selected_background_terminal() {
    use chasm_model::TaskStatus;
    let live =
        Live::codex(&[include_str!("../../../chasm-codex/scenarios/terminals.ndjson").into()]);
    let mut app = App::new(&live);
    let session = new_session(&live, &mut app, false);
    let id = session.to_string();
    let state = || live.live_state(&id);
    send(&mut app, session, "Start both");
    wait_until("the idle thread's terminals and late output", || {
        state().tasks.len() == 2 && live.timeline(&id).iter().any(|(_, item)| matches!(
            &item.body, ItemBody::ToolCall { result: None, live_tail: Some(tail), .. } if tail == "late\n"))
    });
    let idle = state();
    assert_eq!(idle.turn, TurnState::Idle {});
    assert!(
        idle.tasks
            .iter()
            .all(|t| t.backgrounded && t.status == TaskStatus::Running)
    );
    let server = idle
        .tasks
        .iter()
        .find(|t| t.description == "server")
        .unwrap();
    let stop = Action::StopTask {
        session,
        run: RunSeq(1),
        task: server.id.clone(),
    };
    done(app.act(stop.clone()));
    wait_until("only the server stopped", || {
        let tasks = state().tasks;
        tasks
            .iter()
            .any(|t| t.id == server.id && t.status == TaskStatus::Stopped)
            && tasks
                .iter()
                .any(|t| t.description == "watch" && t.status == TaskStatus::Running)
    });
    assert!(matches!(
        app.act(stop),
        ActResult::Rejected {
            reason: Rejection::TaskNotRunning {},
            ..
        }
    ));
    send(&mut app, session, "Next");
    wait_turn(&live, &id, RunSeq(1), 2);
    assert!(
        state()
            .tasks
            .iter()
            .any(|t| t.description == "watch" && t.status == TaskStatus::Completed)
    );
    let timeline = live.timeline(&id);
    for (command, outcome, output) in [
        ("server", ToolOutcome::Interrupted, "starting\n"),
        ("watch", ToolOutcome::Success, "late\nfinished\n"),
    ] {
        let matches: Vec<_> = timeline.iter().filter(|(_, item)| matches!(&item.body, ItemBody::ToolCall { input, .. } if input["command"] == command)).collect();
        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0].1.turn, idle.last_turn);
        assert!(
            matches!(&matches[0].1.body, ItemBody::ToolCall { result: Some(r), .. } if r.outcome == outcome && r.preview == output)
        );
    }
}

#[test]
fn late_items_keep_the_interrupted_turn_while_the_next_prompt_runs() {
    let live =
        Live::codex(&[include_str!("../../../chasm-codex/scenarios/stop-late.ndjson").into()]);
    let mut app = App::new(&live);
    let session = new_session(&live, &mut app, false);
    let session_id = session.to_string();
    let state = || live.live_state(&session_id);
    let timeline = || live.timeline(&session_id);
    let completed_check = |item: &Item| {
        matches!(&item.body, ItemBody::ToolCall { result: Some(result), .. }
            if result.preview == "cleanup finished" && result.exit_code == Some(1))
    };

    send(&mut app, session, "Run the checks");
    wait_until("the first turn and its tool", || {
        state().native_turn.as_deref() == Some("turn-a")
            && timeline()
                .iter()
                .any(|(_, item)| matches!(item.body, ItemBody::ToolCall { result: None, .. }))
    });
    let turn = state().last_turn.unwrap();
    done(app.act(Action::Interrupt { session, turn }));
    wait_turn(&live, &session_id, RunSeq(1), 1);
    wait_until(
        "the command to be absent from Codex's terminal list",
        || {
            timeline().iter().any(|(_, item)| {
                matches!(&item.body, ItemBody::ToolCall {
            result: Some(result), .. } if result.outcome == ToolOutcome::Interrupted)
            })
        },
    );
    let interrupted = timeline();
    let (check_seq, check) = interrupted
        .iter()
        .find(|(_, item)| {
            matches!(&item.body, ItemBody::ToolCall { result: Some(result), .. }
            if result.outcome == ToolOutcome::Interrupted)
        })
        .unwrap();
    assert_eq!(check.turn, Some(turn));

    fs::write(live.codex_dir().join("late-command"), "").unwrap();
    wait_until("the late command result in the transcript", || {
        timeline().iter().any(|(_, item)| completed_check(item))
    });
    assert_eq!(state().turn, TurnState::Idle {});
    assert_eq!(state().last_turn, Some(turn));
    assert!(timeline().iter().any(|(seq, item)| {
        seq == check_seq && item.id == check.id && item.turn == Some(turn) && completed_check(item)
    }));

    send(&mut app, session, "Try again");
    wait_until("the previous turn's late reply in the transcript", || {
        timeline().iter().any(|(_, item)| {
            item.turn == Some(turn)
                && matches!(&item.body, ItemBody::AssistantText { text, .. } if text == "Checking stopped")
        })
    });
    assert_eq!(state().native_turn.as_deref(), Some("turn-b"));
    assert!(matches!(state().turn, TurnState::Running { turn, .. } if turn.n == 2));
    fs::write(live.codex_dir().join("finish-followup"), "").unwrap();
    wait_turn(&live, &session_id, RunSeq(1), 2);
    assert_eq!(texts(&timeline()).last().unwrap().1, "Follow-up finished");
    assert_eq!(
        timeline()
            .iter()
            .filter(|(_, item)| {
                matches!(
                    item.body,
                    ItemBody::Notice {
                        notice: chasm_model::Notice::Interrupted {}
                    }
                )
            })
            .count(),
        1
    );
}

#[test]
fn codex_compact_runs_on_an_idle_thread_and_recovers_from_refusal() {
    use chasm_model::Notice;
    let mut script = scripts("resume").remove(0);
    script.push_str(r#"
{"dir":"in","msg":{"id":"a","method":"thread/compact/start"}}
{"dir":"out","msg":{"id":"a","result":{}}}
{"dir":"out","msg":{"method":"turn/started","params":{"turn":{"id":"manual"}}}}
{"dir":"out","msg":{"method":"item/started","params":{"turnId":"manual","item":{"type":"contextCompaction","id":"c"}}}}
{"do":"wait","file":"finish"}
{"dir":"out","msg":{"method":"item/completed","params":{"turnId":"manual","item":{"type":"contextCompaction","id":"c"}}}}
{"dir":"out","msg":{"method":"turn/completed","params":{"turn":{"id":"manual","status":"completed"}}}}
{"dir":"in","msg":{"id":"b","method":"thread/compact/start"}}
{"dir":"out","msg":{"id":"b","error":{"code":-32601,"message":"unsupported"}}}
{"dir":"in","msg":{"id":"next","method":"turn/start"}}
{"dir":"out","msg":{"id":"next","result":{"turn":{"id":"after"}}}}
{"dir":"out","msg":{"method":"turn/completed","params":{"turn":{"id":"after","status":"completed"}}}}
"#);
    let live = Live::codex(&[script]);
    let mut app = App::new(&live);
    let session = new_session(&live, &mut app, false);
    let id = session.to_string();
    let compact = || Action::Send {
        session,
        text: " /compact \n".into(),
        attachments: vec![],
        mode: SendMode::Steer,
        consumes_draft_rev: None,
        from: None,
        no_report: false,
    };
    send(&mut app, session, "Reply with one word: pong.");
    wait_turn(&live, &id, RunSeq(1), 1);
    done(app.act(compact()));
    let notices = || {
        live.timeline(&id)
            .into_iter()
            .filter_map(|(_, item)| match item.body {
                ItemBody::Notice { notice }
                    if matches!(
                        notice,
                        Notice::Compacting { .. }
                            | Notice::Compacted { .. }
                            | Notice::CompactFailed { .. }
                    ) =>
                {
                    Some(notice)
                }
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    wait_until("manual compaction", || {
        notices() == [Notice::Compacting { idle: false }]
    });
    assert!(matches!(
        app.act(compact()),
        ActResult::Rejected {
            reason: Rejection::Busy { .. }
        }
    ));
    fs::write(live.codex_dir().join("finish"), "").unwrap();
    wait_turn(&live, &id, RunSeq(1), 2);
    done(app.act(compact()));
    wait_turn(&live, &id, RunSeq(1), 3);
    assert_eq!(
        notices(),
        [
            Notice::Compacted {
                pre_tokens: None,
                post_tokens: None,
                idle: false,
            },
            Notice::CompactFailed {
                message: Some("unsupported".into()),
                idle: false,
            }
        ]
    );
    send(&mut app, session, "/compact this file");
    wait_turn(&live, &id, RunSeq(1), 4);
    let writes = written(&live, &id, "1");
    let last = &writes[writes.len() - 3..];
    assert_eq!(
        methods(last),
        ["thread/compact/start", "thread/compact/start", "turn/start"]
    );
    for msg in &last[..2] {
        assert_eq!(msg["params"], serde_json::json!({"threadId": THREAD}));
    }
    assert_eq!(last[2]["params"]["input"][0]["text"], "/compact this file");
    assert_eq!(
        live.timeline(&id)
            .iter()
            .filter(|(_, i)| matches!(i.body, ItemBody::UserMessage { .. }))
            .count(),
        2
    );
}

/// The user's `/compact` to a Codex that no longer runs resumes its thread
/// and compacts it, with no prompt of its own.
#[test]
fn compacting_a_codex_that_exited_resumes_its_thread_first() {
    use chasm_model::Notice;
    let mut runs = scripts("resume");
    runs[0].push_str("{\"do\": \"exit\", \"code\": 0}\n");
    let mut script = runs[1]
        .lines()
        .take_while(|line| !line.contains("turn/start"))
        .collect::<Vec<_>>()
        .join("\n");
    script.push_str(r#"
{"dir":"in","msg":{"id":"a","method":"thread/compact/start"},"match":{"params":{"threadId":"01a24df0-4e49-7532-a01e-c4730af5d480"}}}
{"dir":"out","msg":{"id":"a","result":{}}}
{"dir":"out","msg":{"method":"turn/started","params":{"turn":{"id":"manual"}}}}
{"dir":"out","msg":{"method":"item/started","params":{"turnId":"manual","item":{"type":"contextCompaction","id":"c"}}}}
{"dir":"out","msg":{"method":"item/completed","params":{"turnId":"manual","item":{"type":"contextCompaction","id":"c"}}}}
{"dir":"out","msg":{"method":"turn/completed","params":{"turn":{"id":"manual","status":"completed"}}}}
"#);
    runs[1] = script;
    let live = Live::codex(&runs);
    let file = rollout(&live);
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    fs::write(file, "{}\n").unwrap();
    let mut app = App::new(&live);
    let session = new_session(&live, &mut app, false);
    let id = session.to_string();
    send(&mut app, session, "Reply with one word: pong.");
    wait_until("Codex to exit", || {
        matches!(live.live_state(&id).run, RunState::Ended { .. })
    });
    done(app.act(Action::Send {
        session,
        text: "/compact".into(),
        attachments: vec![],
        mode: SendMode::Steer,
        consumes_draft_rev: None,
        from: None,
        no_report: false,
    }));
    wait_turn(&live, &id, RunSeq(2), 1);
    let writes = written(&live, &id, "2");
    assert_eq!(
        &methods(&writes)[5..],
        ["thread/resume", "thread/compact/start"]
    );
    let notices: Vec<Notice> = live
        .timeline(&id)
        .into_iter()
        .filter_map(|(_, item)| match item.body {
            ItemBody::Notice { notice }
                if matches!(
                    notice,
                    Notice::Compacted { .. } | Notice::CompactFailed { .. }
                ) =>
            {
                Some(notice)
            }
            _ => None,
        })
        .collect();
    assert_eq!(
        notices,
        [Notice::Compacted {
            pre_tokens: None,
            post_tokens: None,
            idle: false,
        }]
    );
    // Only the first prompt is the user's.
    assert_eq!(
        texts(&live.timeline(&id))
            .iter()
            .filter(|(who, _)| who == "user")
            .count(),
        1
    );
    assert!(matches!(live.live_state(&id).turn, TurnState::Idle {}));
}

/// Codex refuses to steer a manual compaction's turn: a prompt sent while
/// one runs, steer or not, waits for it to end and then starts a turn.
#[test]
fn a_prompt_sent_during_a_manual_compaction_waits_for_it() {
    let mut script = scripts("resume").remove(0);
    script.push_str(r#"
{"dir":"in","msg":{"id":"a","method":"thread/compact/start"}}
{"dir":"out","msg":{"id":"a","result":{}}}
{"dir":"out","msg":{"method":"turn/started","params":{"turn":{"id":"manual"}}}}
{"dir":"out","msg":{"method":"item/started","params":{"turnId":"manual","item":{"type":"contextCompaction","id":"c"}}}}
{"do":"wait","file":"finish"}
{"dir":"out","msg":{"method":"item/completed","params":{"turnId":"manual","item":{"type":"contextCompaction","id":"c"}}}}
{"dir":"out","msg":{"method":"turn/completed","params":{"turn":{"id":"manual","status":"completed"}}}}
{"dir":"in","msg":{"id":"next","method":"turn/start"}}
{"dir":"out","msg":{"id":"next","result":{"turn":{"id":"after"}}}}
{"dir":"out","msg":{"method":"turn/completed","params":{"turn":{"id":"after","status":"completed"}}}}
"#);
    let live = Live::codex(&[script]);
    let mut app = App::new(&live);
    let session = new_session(&live, &mut app, false);
    let id = session.to_string();
    send(&mut app, session, "Reply with one word: pong.");
    wait_turn(&live, &id, RunSeq(1), 1);
    done(app.act(Action::Send {
        session,
        text: "/compact".into(),
        attachments: vec![],
        mode: SendMode::Queue,
        consumes_draft_rev: None,
        from: None,
        no_report: false,
    }));
    wait_until("the compaction's turn", || {
        matches!(
            live.live_state(&id).turn,
            TurnState::Running {
                cause: chasm_model::TurnCause::Compact { idle: false },
                ..
            }
        )
    });
    let steered = send_as(&mut app, session, "$implement", SendMode::Steer);
    let user_messages = || {
        live.timeline(&id)
            .iter()
            .filter(|(_, i)| matches!(i.body, ItemBody::UserMessage { .. }))
            .count()
    };
    // The prompt stays queued, and out of the transcript, while it runs.
    std::thread::sleep(std::time::Duration::from_millis(300));
    assert!(matches!(
        live.live_state(&id).turn,
        TurnState::Running { .. }
    ));
    let prompts = |writes: &[Value]| {
        writes
            .iter()
            .filter(|w| w["method"] == "turn/start" || w["method"] == "turn/steer")
            .cloned()
            .collect::<Vec<_>>()
    };
    assert_eq!(prompts(&written(&live, &id, "1")).len(), 1);
    assert_eq!(user_messages(), 1);
    fs::write(live.codex_dir().join("finish"), "").unwrap();
    wait_turn(&live, &id, RunSeq(1), 3);
    let prompts = prompts(&written(&live, &id, "1"));
    assert_eq!(methods(&prompts), ["turn/start", "turn/start"]);
    assert_eq!(prompts[1]["params"]["input"][0]["text"], "$implement");
    assert!(
        live.timeline(&id)
            .iter()
            .any(|(_, i)| i.id == chasm_model::ItemId::for_action(steered))
    );
    assert_eq!(user_messages(), 2);
}

/// `/clear` waits for the running turn, then has Codex start a new thread
/// as the run's own opened, which the session goes on in: the next prompt
/// goes to it, and the transcript shows the clear as a notice.
#[test]
fn codex_clear_goes_on_in_a_new_thread() {
    use chasm_model::{Notice, ResetCause};
    const NEW: &str = "01a24df0-4e49-7532-a01e-c4730af5d481";
    let mut script = scripts("resume").remove(0);
    script.push_str(&format!(
        r#"
{{"dir":"in","msg":{{"id":"c","method":"thread/start"}},"match":{{"params":{{"sessionStartSource":"clear"}}}}}}
{{"dir":"out","msg":{{"id":"c","result":{{"thread":{{"id":"{NEW}"}},"model":"gpt-5.5","cwd":"/w"}}}}}}
{{"dir":"in","msg":{{"id":"next","method":"turn/start"}},"match":{{"params":{{"threadId":"{NEW}"}}}}}}
{{"dir":"out","msg":{{"id":"next","result":{{"turn":{{"id":"after"}}}}}}}}
{{"dir":"out","msg":{{"method":"turn/completed","params":{{"threadId":"{NEW}","turn":{{"id":"after","status":"completed"}}}}}}}}
"#
    ));
    let live = Live::codex(&[script]);
    let mut app = App::new(&live);
    let session = new_session(&live, &mut app, false);
    let id = session.to_string();
    send(&mut app, session, "Reply with one word: pong.");
    // Sent as a steer, it still waits for the turn to end.
    send_as(&mut app, session, " /clear\n", SendMode::Steer);
    wait_turn(&live, &id, RunSeq(1), 2);
    assert_eq!(live.live_state(&id).provider_session.as_deref(), Some(NEW));
    send(&mut app, session, "hello again");
    wait_turn(&live, &id, RunSeq(1), 3);
    let writes = written(&live, &id, "1");
    let n = writes.len();
    assert_eq!(
        methods(&writes[n - 3..]),
        ["turn/start", "thread/start", "turn/start"]
    );
    let opened = writes
        .iter()
        .find(|w| w["method"] == "thread/start")
        .unwrap();
    let clear = &writes[n - 2];
    let mut expected = opened["params"].clone();
    expected["sessionStartSource"] = "clear".into();
    assert_eq!(clear["params"], expected);
    assert_eq!(writes[n - 1]["params"]["threadId"], NEW);
    let timeline = live.timeline(&id);
    assert_eq!(
        texts(&timeline)
            .into_iter()
            .filter(|(who, _)| who == "user")
            .map(|(_, text)| text)
            .collect::<Vec<_>>(),
        ["Reply with one word: pong.", "hello again"]
    );
    assert!(timeline.iter().any(|(_, item)| matches!(
        item.body,
        ItemBody::Notice {
            notice: Notice::ContextReset {
                cause: ResetCause::Clear
            }
        }
    )));
}

#[test]
fn a_goal_starts_or_resumes_codex_without_a_user_message() {
    for resume in [false, true] {
        let mut runs = scripts("resume");
        runs[0].push_str("{\"do\": \"exit\", \"code\": 0}\n");
        let open = &runs[usize::from(resume)];
        let mut script = open
            .lines()
            .take_while(|line| !line.contains("turn/start"))
            .collect::<Vec<_>>()
            .join("\n");
        script.push('\n');
        let goal = scripts("goal")
            .remove(0)
            .replace("01a24df5-b011-7451-8a20-37a47ca63405", THREAD);
        if !resume {
            script.push_str(r#"{"dir":"in","msg":{"method":"thread/settings/update","id":"mode"},"match":{"params":{"sandboxPolicy":{"type":"workspaceWrite"},"approvalsReviewer":"auto_review"}}}
{"dir":"out","msg":{"id":"mode","result":{}}}
"#);
        }
        for line in goal
            .lines()
            .skip_while(|line| !line.contains("thread/goal/set"))
        {
            script.push_str(line);
            script.push('\n');
        }
        runs.truncate(usize::from(resume));
        runs.push(script);
        let live = Live::codex(&runs);
        let mut app = App::new(&live);
        let session = new_session(&live, &mut app, true);
        let id = session.to_string();
        if !resume {
            done(app.act(Action::SetMode {
                session,
                mode: chasm_model::AgentMode::Auto,
            }));
        }
        if resume {
            let file = rollout(&live);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, "{}\n").unwrap();
            send(&mut app, session, "Reply with one word: pong.");
            wait_until("Codex to exit", || {
                matches!(live.live_state(&id).run, RunState::Ended { .. })
            });
        }
        done(app.act(Action::SetGoal {
            session,
            change: chasm_model::GoalChange::Set {
                objective: "Make the tests pass".into(),
            },
        }));
        let run = if resume { 2 } else { 1 };
        wait_turn(&live, &id, RunSeq(run), 1);
        wait_until("Codex to complete its goal", || {
            live.live_state(&id)
                .goal
                .is_some_and(|g| g.status == chasm_model::GoalStatus::Complete)
        });
        let writes = written(&live, &id, &run.to_string());
        if resume {
            assert_eq!(&methods(&writes)[5..], ["thread/resume", "thread/goal/set"]);
        } else {
            assert_eq!(
                &methods(&writes)[5..],
                ["thread/start", "thread/settings/update", "thread/goal/set"]
            );
        }
        assert_eq!(writes[5]["params"]["approvalPolicy"], "on-request");
        assert_eq!(live.live_state(&id).last_turn.unwrap().n, 1);
        assert_eq!(
            texts(&live.timeline(&id))
                .iter()
                .filter(|(who, _)| who == "user")
                .count(),
            usize::from(resume)
        );
    }
}

/// The user's goal goes to Codex as theirs: a goal set on the idle thread
/// has Codex start turns of its own until it is complete, a new objective
/// replaces it, stopping its turn pauses it, and clearing it leaves none.
/// Each change shows in the timeline and the goal in the live state.
#[test]
fn a_goal_goes_to_codex_and_each_change_of_it_shows() {
    use chasm_model::{GoalChange, GoalStatus, Notice};
    let live = Live::codex(&scripts("goal"));
    let mut app = App::new(&live);
    let session = new_session(&live, &mut app, false);
    let session_id = session.to_string();
    let goal = |live: &Live| live.live_state(&session_id).goal;
    let set_goal = |app: &mut App, change| app.act(Action::SetGoal { session, change });
    let set = |objective: &str| GoalChange::Set {
        objective: objective.into(),
    };
    // Nothing to pause.
    assert_eq!(
        set_goal(&mut app, GoalChange::Pause {}),
        ActResult::Rejected {
            reason: Rejection::NotFound {}
        }
    );
    send(&mut app, session, "Reply with one word: pong.");
    wait_turn(&live, &session_id, RunSeq(1), 1);

    done(set_goal(&mut app, set("Make the tests pass")));
    wait_until("Codex to complete the goal in a turn of its own", || {
        goal(&live).is_some_and(|g| g.status == GoalStatus::Complete)
    });
    wait_turn(&live, &session_id, RunSeq(1), 2);
    assert_eq!(goal(&live).unwrap().tokens_used, 1200);

    done(set_goal(&mut app, set("Ship the release")));
    wait_until("the turn Codex starts for the new goal", || {
        let state = live.live_state(&session_id);
        matches!(state.turn, TurnState::Running { .. })
            && state.last_turn.is_some_and(|t| t.n == 3)
            && state.native_turn.as_deref() == Some("goal-turn-2")
    });
    let TurnState::Running { turn, .. } = live.live_state(&session_id).turn else {
        unreachable!();
    };
    done(app.act(Action::Interrupt { session, turn }));
    wait_until("the goal to pause", || {
        goal(&live).is_some_and(|g| g.status == GoalStatus::Paused)
    });
    wait_turn(&live, &session_id, RunSeq(1), 3);
    done(set_goal(&mut app, GoalChange::Clear {}));
    wait_until("the goal to clear", || goal(&live).is_none());

    let writes = written(&live, &session_id, "1");
    let goals: Vec<_> = writes
        .iter()
        .filter(|w| {
            w["method"]
                .as_str()
                .is_some_and(|m| m.starts_with("thread/goal/") || m == "turn/interrupt")
        })
        .collect();
    let methods: Vec<_> = goals.iter().map(|w| w["method"].clone()).collect();
    assert_eq!(
        methods,
        [
            "thread/goal/set",
            "thread/goal/clear",
            "thread/goal/set",
            "thread/goal/set",
            "turn/interrupt",
            "thread/goal/clear",
        ]
    );
    assert!(
        goals
            .iter()
            .filter(|w| w["method"] != "turn/interrupt")
            .all(|w| w["params"]["origin"] == "user")
    );
    assert_eq!(goals[3]["params"]["status"], "paused");
    let noted: Vec<_> = live
        .timeline(&session_id)
        .into_iter()
        .filter_map(|(_, i)| match i.body {
            ItemBody::Notice {
                notice: Notice::Goal { objective, status },
            } => Some((objective, status)),
            _ => None,
        })
        .collect();
    let tests = "Make the tests pass".to_owned();
    let release = "Ship the release".to_owned();
    assert_eq!(
        noted,
        [
            (tests.clone(), Some(GoalStatus::Active)),
            (tests.clone(), Some(GoalStatus::Complete)),
            (tests, None),
            (release.clone(), Some(GoalStatus::Active)),
            (release.clone(), Some(GoalStatus::Paused)),
            (release, None),
        ]
    );
}

/// With `titles.harness: codex`, the title comes from a one-shot
/// `codex exec` that keeps no session and reads no user config.
#[test]
fn codex_is_titled_once_while_the_first_turn_is_running() {
    use chasm_protocol::{SessionStatus, Topic};

    // The script can't complete the turn until it receives a steer.
    let mut live = Live::unstarted_codex(&scripts("steer"));
    let bin = live.fake.path().join("title");
    support::live::link_script(
        &bin,
        "#!/bin/sh\nprintf '%s\\n' \"$@\" >> \"$0.calls\"\necho 'Choose a colour'\n",
    );
    live.os_vars
        .push((chasm_daemon::titles::TITLE_BIN_ENV, bin.into_os_string()));
    live.env.write_config("titles: { harness: codex }\n");
    live.start();
    let mut app = App::new(&live);
    let index = app.subscribe(Topic::Index {});
    let session = new_session(&live, &mut app, false);
    let sid = session.to_string();
    send(&mut app, session, "Pick a colour.");
    wait_until("Codex to name its turn", || {
        live.live_state(&sid).native_turn.is_some()
    });
    app.wait("the generated title during the first turn", |app| {
        app.summary(index, session).is_some_and(|s| {
            s.status == SessionStatus::Working {} && s.title.as_deref() == Some("Choose a colour")
        })
    });
    let state = live.live_state(&sid);
    assert!(matches!(state.turn, TurnState::Running { .. }));
    assert!(state.last_turn_end.is_none());
    send_as(&mut app, session, "Make it teal.", SendMode::Steer);
    wait_turn(&live, &sid, RunSeq(1), 2);

    // Codex can still name the thread after the generated title appeared.
    let thread = state.provider_session.unwrap();
    fs::create_dir_all(live.codex_home()).unwrap();
    fs::write(
        live.codex_home().join("session_index.jsonl"),
        format!("{{\"id\":\"{thread}\",\"thread_name\":\"Colour palette\"}}\n"),
    )
    .unwrap();
    app.wait("Codex's own title", |app| {
        app.summary(index, session).and_then(|s| s.title).as_deref() == Some("Colour palette")
    });
    let calls = fs::read_to_string(live.fake.path().join("title.calls")).unwrap();
    assert_eq!(calls.matches("<message>").count(), 1);
    assert!(calls.contains("<message>\nPick a colour.\n</message>"));
    let args: Vec<&str> = calls.lines().take(5).collect();
    assert_eq!(
        args,
        [
            "exec",
            "--ephemeral",
            "--ignore-user-config",
            "--ignore-rules",
            "--skip-git-repo-check"
        ]
    );
    assert!(!calls.contains("--model"), "{calls}");
    assert!(calls.contains("Write a title for a coding agent session"));
}

/// A prompt sent as a steer while Codex's turn runs joins that turn,
/// once Codex has named it.
#[test]
fn a_steer_joins_the_turn_codex_runs() {
    let live = Live::codex(&scripts("steer"));
    let mut app = App::new(&live);
    let session = new_session(&live, &mut app, false);
    let session_id = session.to_string();
    send(&mut app, session, "Pick a colour.");
    wait_until("Codex to name its turn", || {
        live.live_state(&session_id).native_turn.is_some()
    });
    done(app.act(Action::SetApprovals {
        session,
        mode: chasm_model::ApprovalMode::Ask,
    }));
    send_as(&mut app, session, "Make it teal.", SendMode::Steer);
    wait_turn(&live, &session_id, RunSeq(1), 2);
    let writes = written(&live, &session_id, "1");
    let steer = writes
        .iter()
        .find(|w| w["method"] == "turn/steer")
        .expect("a steer");
    assert_eq!(
        steer["params"]["expectedTurnId"],
        "01a24e00-0000-7000-8000-000000000001"
    );
    assert_eq!(steer["params"]["input"][0]["text"], "Make it teal.");
    assert!(steer["params"].get("approvalPolicy").is_none());
    assert!(steer["params"].get("sandboxPolicy").is_none());
    assert_eq!(
        live.live_state(&session_id).mode.as_deref(),
        Some("bypassPermissions")
    );
    assert_eq!(
        writes
            .iter()
            .filter(|w| w["method"] == "turn/start")
            .count(),
        1
    );
    let said = texts(&live.timeline(&session_id));
    assert!(
        said.contains(&("user".to_owned(), "Make it teal.".to_owned())),
        "{said:?}"
    );
    assert_eq!(said.last().unwrap().1, "Teal it is.");

    // The configuration Codex answered with held a credential: only the
    // instructions are spooled, and the thread carries them with chasm's.
    let spooled = fs::read_to_string(live.dir(&session_id, "1").join(session_dir::OUT)).unwrap();
    assert!(
        !spooled.contains("sk-test-SECRET") && !spooled.contains("mcp_servers"),
        "{spooled}"
    );
    let start = writes
        .iter()
        .find(|w| w["method"] == "thread/start")
        .unwrap();
    let instructions = start["params"]["developerInstructions"].as_str().unwrap();
    assert!(instructions.starts_with(&format!("Be brief.\n\n{}\n", chasm_daemon::skill::HINT)));
    assert!(instructions.contains("request_user_input_async"));
    assert!(instructions.contains("end your turn"));
}

/// A prompt steered into a running Codex turn can be rewound to: Codex
/// can only go back to where a turn starts, so the new run forks the thread
/// before the turn the steer joined, and the next prompt carries that turn
/// up to the steer.
#[test]
fn a_rewind_to_a_steer_forks_codex_before_its_turn_and_carries_the_turn() {
    use chasm_protocol::{FetchBody, FetchReq};
    const STEER_THREAD: &str = "01a24def-bd19-7ba1-b239-cfdfe316bbf7";
    const STEER_TURN: &str = "01a24e00-0000-7000-8000-000000000001";
    let live = Live::codex(&[scripts("steer").remove(0), forked_run()]);
    let file = live
        .codex_home()
        .join("sessions/2026/12/07")
        .join(format!("rollout-2026-12-07T02-40-00-{STEER_THREAD}.jsonl"));
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    fs::write(&file, "{}\n").unwrap();
    let mut app = App::new(&live);
    let session = new_session(&live, &mut app, false);
    let id = session.to_string();
    send(&mut app, session, "Pick a colour.");
    wait_until("Codex to name its turn", || {
        live.live_state(&id).native_turn.is_some()
    });
    let steer = send_as(&mut app, session, "Make it teal.", SendMode::Steer);
    wait_turn(&live, &id, RunSeq(1), 2);
    let to = chasm_model::ItemId::for_action(steer);
    let Ok(FetchBody::RewindPreview { preview }) = app.fetch(FetchReq::RewindPreview {
        session,
        to: to.clone(),
    }) else {
        panic!("no preview");
    };
    assert_eq!(preview.refused, None, "{preview:?}");
    assert!(preview.joined_turn && !preview.context, "{preview:?}");
    let rewind = app.act(Action::Rewind {
        session,
        to,
        files: false,
    });
    assert!(
        matches!(rewind, ActResult::Done { .. }),
        "{rewind:?}\n{}",
        live.log()
    );
    wait_until("the rewound run to end", || {
        matches!(live.live_state(&id).run, RunState::Ended { .. })
    });
    let typed = "Which colour?";
    let action = || Action::Send {
        attachments: Vec::new(),
        session,
        text: typed.into(),
        mode: SendMode::Queue,
        consumes_draft_rev: None,
        from: None,
        no_report: false,
    };
    let mut sent = app.act(action());
    while sent
        == (ActResult::Rejected {
            reason: Rejection::StopPending {},
        })
    {
        std::thread::sleep(std::time::Duration::from_millis(50));
        sent = app.act(action());
    }
    assert!(matches!(sent, ActResult::Done { .. }), "{sent:?}");
    wait_turn(&live, &id, RunSeq(2), 1);
    let writes = written(&live, &id, "2");
    let fork = writes
        .iter()
        .find(|w| w["method"] == "thread/fork")
        .expect("a fork");
    assert_eq!(fork["params"]["threadId"], STEER_THREAD);
    assert_eq!(fork["params"]["beforeTurnId"], STEER_TURN);
    let start = writes.iter().find(|w| w["method"] == "turn/start").unwrap();
    let input = start["params"]["input"].to_string();
    assert!(input.contains("<earlier-conversation>"), "{input}");
    assert!(input.contains("partway through a turn"), "{input}");
    assert!(input.contains("User: Pick a colour."), "{input}");
    assert!(!input.contains("Make it teal."), "{input}");
    assert!(input.contains(typed), "{input}");
}

/// An agent prompted by another reports to it when its turn ends: the
/// report, with its reply, is steered into the running Codex turn of the
/// agent that sent the prompt. That agent still owes its own caller a report.
#[test]
fn a_report_steers_into_the_running_codex_turn_of_the_sender() {
    let pi = chasm_fake::pi::scripts("simple-turn").unwrap();
    let live = Live::pi_and_codex(&[pi.clone(), pi].concat(), &scripts("steer"));
    let mut app = App::new(&live);
    let new_pi = |app: &mut App, parent| match app.act(Action::NewSession {
        parent,
        harness: Harness::Pi,
        cwd: project(&live).to_str().unwrap().to_owned(),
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
    };
    let prompt = |app: &mut App, from, session, text: &str| {
        done(app.act(Action::Send {
            attachments: Vec::new(),
            session,
            text: text.into(),
            mode: SendMode::Queue,
            consumes_draft_rev: None,
            from: Some(from),
            no_report: false,
        }));
    };
    let coordinator = new_pi(&mut app, None);
    let boss = new_session(&live, &mut app, false);
    let boss_id = boss.to_string();
    prompt(&mut app, coordinator, boss, "Pick a colour.");
    wait_until("Codex to name its turn", || {
        live.live_state(&boss_id).native_turn.is_some()
    });
    let worker = new_pi(&mut app, Some(boss));
    prompt(&mut app, boss, worker, "Say hello.");
    // The worker's turn ends, and its report lands in the boss's turn.
    wait_turn(&live, &boss_id, RunSeq(1), 2);
    let writes = written(&live, &boss_id, "1");
    let steer = writes
        .iter()
        .find(|w| w["method"] == "turn/steer")
        .unwrap_or_else(|| panic!("no steer: {writes:?}\n{}", live.log()));
    let text = steer["params"]["input"][0]["text"].as_str().unwrap();
    assert!(
        text.contains("finished its turn, sent through chasm.]\n\nHello!"),
        "{text}"
    );
    let report = live
        .timeline(&boss_id)
        .into_iter()
        .find_map(|(_, i)| match i.body {
            ItemBody::UserMessage {
                source: Some(source @ chasm_model::PromptSource::Chasm { .. }),
                ..
            } => Some(source),
            _ => None,
        });
    assert_eq!(
        report,
        Some(chasm_model::PromptSource::Chasm {
            reason: chasm_model::ChasmSource::Report {
                session: worker,
                request: None
            },
        })
    );
    let id = coordinator.to_string();
    wait_turn(&live, &id, RunSeq(1), 1);
    assert!(live.timeline(&id).into_iter().any(|(_, item)| matches!(
        item.body,
        ItemBody::UserMessage {
            source: Some(chasm_model::PromptSource::Chasm {
                reason: chasm_model::ChasmSource::Report { session, .. },
            }),
            text, ..
        } if session == boss && text.ends_with("Teal it is.")
    )));
}

#[test]
fn async_questions_take_prompts_after_completion_and_during_work() {
    use chasm_protocol::{AttentionReason, SessionStatus, Topic};

    let live = Live::codex(&[include_str!("async-questions.ndjson").into()]);
    let mut app = App::new(&live);
    let index = app.subscribe(Topic::Index {});
    let session = new_session(&live, &mut app, false);
    let id = session.to_string();
    let question = |app: &App, status: SessionStatus| {
        let row = app.summary(index, session)?;
        let attention = row.effective_attention?;
        (row.status == status && attention.reason == AttentionReason::Question {})
            .then_some(attention.cause_id)
    };
    send(&mut app, session, "Choose an accent colour");
    wait_turn(&live, &id, RunSeq(1), 1);
    app.wait("an idle session with a question", |app| {
        question(app, SessionStatus::Idle {}).is_some()
    });
    let cause = question(&app, SessionStatus::Idle {}).unwrap();
    done(app.act(Action::MarkSeen {
        session,
        turn: live.live_state(&id).last_turn,
    }));
    app.wait("the completed turn marked seen", |app| {
        app.summary(index, session).is_some_and(|s| !s.unseen)
    });
    assert_eq!(
        question(&app, SessionStatus::Idle {}).as_ref(),
        Some(&cause)
    );
    let questions = || {
        live.timeline(&id)
            .into_iter()
            .filter_map(|(_, item)| match item.body {
                ItemBody::AsyncQuestions { context, questions } => {
                    assert!(context.is_empty());
                    Some(questions)
                }
                _ => None,
            })
            .flatten()
            .collect::<Vec<_>>()
    };
    let first = questions();
    assert_eq!(first.len(), 1);
    assert_eq!(first[0].options, ["Teal", "Blue", "Green", "Red"]);
    assert!(live.live_state(&id).open_requests.is_empty());
    assert_eq!(
        texts(&live.timeline(&id)).last().unwrap().1,
        "Waiting for your choice."
    );
    send(
        &mut app,
        session,
        &chasm_model::async_questions::reply(&first[0], &first[0].options[1]),
    );
    wait_until("a second question while Codex runs", || {
        questions().len() == 2
    });
    let second = questions().pop().unwrap();
    assert!(second.options.is_empty());
    assert!(live.live_state(&id).open_requests.is_empty());
    app.wait("a new question while working", |app| {
        question(app, SessionStatus::Working {}).is_some_and(|next| next != cause)
    });
    send_as(
        &mut app,
        session,
        &chasm_model::async_questions::reply(&second, "Keep it light."),
        SendMode::Steer,
    );
    wait_turn(&live, &id, RunSeq(1), 3);
    app.wait("only the unread completion after answering", |app| {
        app.summary(index, session)
            .and_then(|s| s.effective_attention)
            .is_some_and(|a| a.reason == AttentionReason::TurnCompleted {})
    });
    let writes = written(&live, &id, "1");
    let prompts = writes
        .iter()
        .filter(|w| matches!(w["method"].as_str(), Some("turn/start" | "turn/steer")))
        .collect::<Vec<_>>();
    assert_eq!(prompts.len(), 3);
    assert_eq!(prompts[1]["method"], "turn/start");
    assert_eq!(prompts[2]["method"], "turn/steer");
    assert_eq!(prompts[2]["params"]["expectedTurnId"], "t2");
    for (prompt, call, title, answer) in [
        (prompts[1], "call_color", "Which accent?", "Blue"),
        (prompts[2], "call_notes", "Any notes?", "Keep it light."),
    ] {
        let text = prompt["params"]["input"][0]["text"].as_str().unwrap();
        let body = text
            .strip_prefix("<send_user_message_question_reply>\n")
            .unwrap()
            .strip_suffix("\n</send_user_message_question_reply>")
            .unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(body).unwrap(),
            serde_json::json!([{
                "questionItemId": format!("[\"request_user_input_async\",\"{call}\",0]"),
                "question": title, "answer": answer
            }])
        );
    }
    assert_eq!(
        texts(&live.timeline(&id)).last().unwrap().1,
        "Updated the palette."
    );
}

#[test]
fn async_questions_report_to_parent_survive_restart_and_refuse_second_answer() {
    let mut live = Live::unstarted_codex(&[include_str!("async-questions.ndjson").into()]);
    fs::write(live.fake.path().join("script-0"), "### respond\n").unwrap();
    live.start();
    let mut app = App::new(&live);
    let cwd = project(&live).to_str().unwrap().to_owned();
    let parent = match app.act(Action::NewSession {
        parent: None,
        harness: Harness::Claude,
        cwd: cwd.clone(),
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
    };
    let worker = match app.act(Action::NewSession {
        parent: Some(parent),
        harness: Harness::Codex,
        cwd,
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
    };
    let parent_id = parent.to_string();
    let worker_id = worker.to_string();
    let reports = |live: &Live| -> Vec<String> {
        live.timeline(&parent_id)
            .into_iter()
            .filter_map(|(_, item)| match item.body {
                ItemBody::UserMessage {
                    text,
                    source:
                        Some(chasm_model::PromptSource::Chasm {
                            reason: chasm_model::ChasmSource::Report { session, .. },
                        }),
                    ..
                } if session == worker => Some(text),
                _ => None,
            })
            .collect()
    };

    // Parent starts the worker; Turn 1 asks Q1 ("Which accent?") and ends.
    done(app.act(Action::Send {
        session: worker,
        text: "Choose an accent colour".into(),
        attachments: Vec::new(),
        mode: SendMode::Queue,
        consumes_draft_rev: None,
        from: Some(parent),
        no_report: false,
    }));
    wait_turn(&live, &worker_id, RunSeq(1), 1);
    wait_until("parent told of unanswered question at turn end", || {
        reports(&live).iter().any(|t| {
            t.contains("finished its turn")
                && t.contains("unanswered question")
                && t.contains("Which accent?")
                && t.contains("1) Teal")
                && t.contains("2) Blue")
                && t.contains("chasm agent answer")
        })
    });
    let after_turn_1 = reports(&live).len();

    // Restart while Q1 is still open: report is not repeated.
    drop(app);
    live.kill9();
    live.start();
    let mut app = App::new(&live);
    let q1 = live.live_state(&worker_id).pending_questions[0].clone();
    assert_eq!(q1.title, "Which accent?");
    assert_eq!(q1.options, ["Teal", "Blue", "Green", "Red"]);
    assert_eq!(reports(&live).len(), after_turn_1);

    // Parent answers Q1 after Turn 1 ended: reaches worker via turn/start.
    let answer_q1 = chasm_model::async_questions::reply(&q1.as_question(), "Blue");
    done(app.act(Action::Send {
        session: worker,
        text: answer_q1.clone(),
        attachments: Vec::new(),
        mode: SendMode::Steer,
        consumes_draft_rev: None,
        from: Some(parent),
        no_report: false,
    }));
    // Second answer to Q1 is refused immediately.
    assert_eq!(
        app.act(Action::Send {
            session: worker,
            text: answer_q1,
            attachments: Vec::new(),
            mode: SendMode::Steer,
            consumes_draft_rev: None,
            from: Some(parent),
            no_report: false,
        }),
        ActResult::Rejected {
            reason: chasm_protocol::Rejection::AlreadyResolved {}
        }
    );

    // Turn 2 asks Q2 ("Any notes?") while STILL RUNNING and waits for steer.
    wait_until("Q2 pending while turn 2 runs", || {
        live.live_state(&worker_id)
            .pending_questions
            .iter()
            .any(|q| q.title == "Any notes?")
    });
    wait_until(
        "parent told of Q2 at once while worker keeps working",
        || {
            reports(&live).iter().any(|t| {
                t.contains("asked a question, sent through chasm.]")
                    && t.contains("It keeps working meanwhile:")
                    && t.contains("Any notes?")
                    && t.contains("chasm agent answer")
            })
        },
    );
    let q2_reports = |live: &Live| {
        reports(live)
            .into_iter()
            .filter(|t| t.contains("Any notes?"))
            .count()
    };
    assert_eq!(q2_reports(&live), 1);
    assert!(matches!(
        live.live_state(&worker_id).turn,
        chasm_model::TurnState::Running { .. }
    ));

    // Restart while Q2 is open: not repeated when already recorded, and
    // delivered on restart if chasmd crashed before recording it.
    drop(app);
    live.kill9();
    live.start();
    let app = App::new(&live);
    wait_until("worker reattached after restart", || {
        matches!(
            live.live_state(&worker_id).turn,
            chasm_model::TurnState::Running { .. }
        )
    });
    assert_eq!(q2_reports(&live), 1);

    drop(app);
    live.kill9();
    live.env
        .db()
        .execute("DELETE FROM reports WHERE key LIKE 'async_question:%'", [])
        .unwrap();
    live.start();
    let mut app = App::new(&live);
    wait_until("unsent Q2 report recovered on restart", || {
        q2_reports(&live) == 2
    });

    // Parent answers Q2 while Turn 2 is running: reaches worker via turn/steer.
    let q2 = live.live_state(&worker_id).pending_questions[0].clone();
    let answer_q2 = chasm_model::async_questions::reply(&q2.as_question(), "Keep it light.");
    done(app.act(Action::Send {
        session: worker,
        text: answer_q2.clone(),
        attachments: Vec::new(),
        mode: SendMode::Steer,
        consumes_draft_rev: None,
        from: Some(parent),
        no_report: false,
    }));
    // Second answer to Q2 is refused.
    assert_eq!(
        app.act(Action::Send {
            session: worker,
            text: answer_q2,
            attachments: Vec::new(),
            mode: SendMode::Steer,
            consumes_draft_rev: None,
            from: Some(parent),
            no_report: false,
        }),
        ActResult::Rejected {
            reason: chasm_protocol::Rejection::AlreadyResolved {}
        }
    );

    // Worker finishes Turn 2 and reports the clean final reply to parent.
    wait_turn(&live, &worker_id, RunSeq(1), 3);
    wait_until("parent told of clean finish", || {
        reports(&live).iter().any(|t| {
            t.contains("finished its turn")
                && t.contains("Updated the palette.")
                && !t.contains("unanswered question")
        })
    });
    let writes = written(&live, &worker_id, "1");
    let prompts: Vec<_> = writes
        .iter()
        .filter(|w| matches!(w["method"].as_str(), Some("turn/start" | "turn/steer")))
        .collect();
    assert_eq!(prompts.len(), 3);
    assert_eq!(prompts[1]["method"], "turn/start");
    assert_eq!(prompts[2]["method"], "turn/steer");
    assert_eq!(prompts[2]["params"]["expectedTurnId"], "t2");
}

#[test]
fn async_questions_stop_reporting_after_user_answers() {
    let script = r#"{"dir":"in","msg":{"method":"initialize","id":1}}
{"dir":"out","msg":{"id":1,"result":{}}}
{"dir":"in","msg":{"method":"initialized"}}
{"dir":"in","msg":{"method":"skills/extraRoots/set","id":2}}
{"dir":"out","msg":{"id":2,"result":{}}}
{"dir":"in","msg":{"method":"model/list","id":3}}
{"dir":"out","msg":{"id":3,"result":{"data":[]}}}
{"dir":"in","msg":{"method":"config/read","id":4}}
{"dir":"out","msg":{"id":4,"result":{"config":{}}}}
{"dir":"in","msg":{"method":"thread/start","id":5}}
{"dir":"out","msg":{"id":5,"result":{"thread":{"id":"22222222-3333-4444-8555-666666666666"},"model":"demo"}}}
{"dir":"in","msg":{"method":"turn/start","id":6}}
{"dir":"out","msg":{"id":6,"result":{"turn":{"id":"t1"}}}}
{"dir":"out","msg":{"method":"turn/started","params":{"threadId":"22222222-3333-4444-8555-666666666666","turn":{"id":"t1","status":"inProgress","items":[]}}}}
{"dir":"out","msg":{"method":"item/completed","params":{"threadId":"22222222-3333-4444-8555-666666666666","turnId":"t1","item":{"type":"agentMessage","id":"q1","phase":"final_answer","delivery":"async","text":"First?","questions":[{"title":"First?","options":["A","B"]}]}}}}
{"dir":"in","msg":{"method":"turn/steer","id":7}}
{"dir":"out","msg":{"id":7,"result":{"turnId":"t1"}}}
{"dir":"out","msg":{"method":"item/completed","params":{"threadId":"22222222-3333-4444-8555-666666666666","turnId":"t1","item":{"type":"agentMessage","id":"q2","phase":"final_answer","delivery":"async","text":"Second?","questions":[{"title":"Second?"}]}}}}
{"dir":"in","msg":{"method":"turn/steer","id":8}}
{"dir":"out","msg":{"id":8,"result":{"turnId":"t1"}}}
{"dir":"out","msg":{"method":"item/completed","params":{"threadId":"22222222-3333-4444-8555-666666666666","turnId":"t1","item":{"type":"agentMessage","id":"done","phase":"final_answer","text":"All done."}}}}
{"dir":"out","msg":{"method":"turn/completed","params":{"threadId":"22222222-3333-4444-8555-666666666666","turn":{"id":"t1","status":"completed","items":[]}}}}
"#;
    let mut live = Live::unstarted_codex(&[script.into()]);
    fs::write(live.fake.path().join("script-0"), "### respond\n").unwrap();
    live.start();
    let mut app = App::new(&live);
    let cwd = project(&live).to_str().unwrap().to_owned();
    let parent = match app.act(Action::NewSession {
        parent: None,
        harness: Harness::Claude,
        cwd: cwd.clone(),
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
    };
    let worker = match app.act(Action::NewSession {
        parent: Some(parent),
        harness: Harness::Codex,
        cwd,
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
    };
    let parent_id = parent.to_string();
    let worker_id = worker.to_string();
    let reports = |live: &Live| -> Vec<String> {
        live.timeline(&parent_id)
            .into_iter()
            .filter_map(|(_, item)| match item.body {
                ItemBody::UserMessage {
                    text,
                    source:
                        Some(chasm_model::PromptSource::Chasm {
                            reason: chasm_model::ChasmSource::Report { session, .. },
                        }),
                    ..
                } if session == worker => Some(text),
                _ => None,
            })
            .collect()
    };

    done(app.act(Action::Send {
        session: worker,
        text: "Go".into(),
        attachments: Vec::new(),
        mode: SendMode::Queue,
        consumes_draft_rev: None,
        from: Some(parent),
        no_report: false,
    }));
    wait_until("parent told of Q1", || {
        reports(&live).iter().any(|t| t.contains("First?"))
    });

    // The user answers Q1 directly in the app (`from: None`).
    let q1 = live.live_state(&worker_id).pending_questions[0].clone();
    let answer_q1 = chasm_model::async_questions::reply(&q1.as_question(), "A");
    done(app.act(Action::Send {
        session: worker,
        text: answer_q1.clone(),
        attachments: Vec::new(),
        mode: SendMode::Steer,
        consumes_draft_rev: None,
        from: None,
        no_report: false,
    }));
    // Parent's late answer to Q1 is refused.
    assert_eq!(
        app.act(Action::Send {
            session: worker,
            text: answer_q1,
            attachments: Vec::new(),
            mode: SendMode::Steer,
            consumes_draft_rev: None,
            from: Some(parent),
            no_report: false,
        }),
        ActResult::Rejected {
            reason: chasm_protocol::Rejection::AlreadyResolved {}
        }
    );

    // Worker asks Q2 in the same turn; because the user answered Q1, Q2 is
    // NOT reported to the parent.
    wait_until("Q2 pending", || {
        live.live_state(&worker_id)
            .pending_questions
            .iter()
            .any(|q| q.title == "Second?")
    });
    let q2 = live.live_state(&worker_id).pending_questions[0].clone();
    done(app.act(Action::Send {
        session: worker,
        text: chasm_model::async_questions::reply(&q2.as_question(), "None"),
        attachments: Vec::new(),
        mode: SendMode::Steer,
        consumes_draft_rev: None,
        from: None,
        no_report: false,
    }));
    wait_turn(&live, &worker_id, RunSeq(1), 3);
    wait_until("turn end still reported to parent", || {
        reports(&live).iter().any(|t| t.contains("All done."))
    });
    assert!(
        reports(&live).iter().all(|t| !t.contains("Second?")),
        "Q2 was reported after the user took over: {:?}",
        reports(&live)
    );
}

fn git(dir: &std::path::Path, args: &[&str]) {
    let out = std::process::Command::new("git")
        .current_dir(dir)
        .args(["-c", "user.name=t", "-c", "user.email=t@t"])
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {out:?}");
}

/// A repository at `base/repo` with a worktree at `base/feature` one commit
/// ahead, whose merge into `main` blocks in a `pre_merge` hook until
/// [`PausedMerge::release`], or until the hook gives up after a few
/// minutes. Dropping it releases the hook, so a failed test leaves no
/// merge waiting.
struct PausedMerge {
    base: PathBuf,
    root: PathBuf,
    feature: PathBuf,
    project: chasm_protocol::ProjectId,
}

impl PausedMerge {
    fn new(live: &Live) -> Self {
        let base = live.env.home.path().join(format!("merge-{}", now_ns()));
        fs::create_dir_all(base.join("repo")).unwrap();
        // The paths git reports, which chasmd knows worktrees by: macOS's
        // temporary directory is behind a symlink.
        let base = fs::canonicalize(&base).unwrap();
        let (root, feature) = (base.join("repo"), base.join("feature"));
        git(&root, &["init", "-q", "-b", "main"]);
        fs::write(
            root.join(".chasm.yaml"),
            r#"worktree:
  hooks:
    pre_merge:
      - |
        echo $$ > "$CHASM_PROJECT_ROOT/../merge.pid"
        n=0
        while [ -d "$CHASM_PROJECT_ROOT/.." ] && [ ! -e "$CHASM_PROJECT_ROOT/../release" ] && [ $n -lt 6000 ]; do
          sleep 0.05
          n=$((n + 1))
        done
"#,
        )
        .unwrap();
        git(&root, &["add", "-A"]);
        git(&root, &["commit", "-q", "-m", "init"]);
        git(
            &root,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "feature",
                feature.to_str().unwrap(),
            ],
        );
        git(
            &feature,
            &["commit", "-q", "--allow-empty", "-m", "feature"],
        );
        let project = match live.ctl(Ctl::ProjectAdd {
            path: root.clone(),
            name: None,
        }) {
            Response::ProjectAdded { project_id, .. } => chasm_protocol::ProjectId(project_id),
            other => panic!("{other:?}"),
        };
        Self {
            base,
            root,
            feature,
            project,
        }
    }

    /// Starts merging the worktree and returns once its `pre_merge` hook
    /// runs, holding the worktree.
    fn start(&self, app: &App) -> ActionId {
        let merge = chasm_client::new_action_id();
        app.client.act_with_id(
            merge,
            Action::MergeWorktree {
                worktree: chasm_protocol::WorktreeRef {
                    project: self.project.clone(),
                    path: self.feature.to_str().unwrap().to_owned(),
                },
                wait: false,
                into: None,
                rebase: Some(true),
                no_verify: false,
                from: None,
                remove: false,
                rebase_busy: false,
            },
        );
        wait_until("the pre_merge hook to start", || {
            self.base.join("merge.pid").exists()
        });
        merge
    }

    fn release(&self) {
        let _ = fs::write(self.base.join("release"), "");
    }

    /// Lets the hook end and checks the merge went through.
    fn finish(&self, app: &mut App, merge: ActionId) {
        self.release();
        let result = app.ack(merge);
        assert!(
            matches!(
                result,
                ActResult::Done {
                    created: Some(Created::Merged { .. }),
                    ..
                }
            ),
            "{result:?}"
        );
    }
}

impl Drop for PausedMerge {
    fn drop(&mut self) {
        self.release();
    }
}

fn new_codex_session(live: &Live, app: &mut App, cwd: &std::path::Path) -> SessionId {
    match app.act(Action::NewSession {
        parent: None,
        harness: Harness::Codex,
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

fn turn_starts(live: &Live, session: &str) -> usize {
    written(live, session, "1")
        .iter()
        .filter(|w| w["method"] == "turn/start")
        .count()
}

/// A Codex agent in a project's main checkout that ended its turn on an
/// async question takes a plain follow-up at once while another worktree
/// merges into that checkout: the merge's pre_merge hook still runs when
/// `turn/start` goes out. So does an agent whose directory holds that
/// repository's checkouts, such as the home directory: only a turn in the
/// worktree being rewritten waits.
#[test]
fn a_prompt_starts_a_turn_while_a_worktree_merges_into_its_checkout() {
    let script: String = include_str!("async-questions.ndjson").into();
    // Two agents can't hold one thread.
    let below = script.replace(
        "11111111-2222-4333-8444-555555555555",
        "66666666-2222-4333-8444-555555555555",
    );
    let live = Live::codex(&[script, below]);
    let mut app = App::new(&live);
    let merge = PausedMerge::new(&live);
    let session = new_codex_session(&live, &mut app, &merge.root);
    let id = session.to_string();
    send(&mut app, session, "Choose an accent colour");
    wait_turn(&live, &id, RunSeq(1), 1);
    wait_until("the async question", || {
        live.timeline(&id)
            .iter()
            .any(|(_, item)| matches!(item.body, ItemBody::AsyncQuestions { .. }))
    });
    let above = new_codex_session(&live, &mut app, &merge.base);
    let above_id = above.to_string();
    send(&mut app, above, "Choose an accent colour");
    wait_turn(&live, &above_id, RunSeq(1), 1);

    let merging = merge.start(&app);
    send(&mut app, session, "What would the second option look like?");
    send(&mut app, above, "What would the second option look like?");
    // The hook waits for `release`, so the merge still runs.
    wait_until("the follow-ups' turn/start", || {
        turn_starts(&live, &id) == 2 && turn_starts(&live, &above_id) == 2
    });
    merge.finish(&mut app, merging);
}

/// Answering Codex's question takes it off the index at once, while the
/// turn it paused goes on, and the answer goes back by the question's ID.
#[test]
fn an_answered_codex_question_leaves_the_index_at_once() {
    use chasm_protocol::{AttentionReason, SessionStatus, Topic};

    let mut script = scripts("question").remove(0);
    let end = script.find("serverRequest/resolved").unwrap();
    script.truncate(script[..end].rfind('\n').unwrap() + 1);
    let live = Live::codex(&[script]);
    let mut app = App::new(&live);
    let index = app.subscribe(Topic::Index {});
    let session = new_session(&live, &mut app, false);
    let session_id = session.to_string();
    send(&mut app, session, "Ask me which colour.");
    let open = wait_request(&live, &session_id);
    let Request::Question { questions } = &open.req else {
        panic!("{open:?}");
    };
    app.wait("the question in the index", |app| {
        app.summary(index, session).is_some_and(|s| {
            s.status == (SessionStatus::Blocked {})
                && s.effective_attention
                    .is_some_and(|a| a.reason == AttentionReason::Question {})
        })
    });
    done(app.act(Action::Answer {
        session,
        request: open.id.clone(),
        answers: vec![chasm_protocol::QuestionAnswer {
            question: questions[0].question.clone(),
            labels: vec!["Teal".into()],
            text: None,
        }],
        from: None,
    }));
    app.wait("the turn working on", |app| {
        app.summary(index, session).is_some_and(|s| {
            s.status == (SessionStatus::Working {}) && s.effective_attention.is_none()
        })
    });
    let mut answer = None;
    wait_until("the answer", || {
        answer = written(&live, &session_id, "1")
            .into_iter()
            .find(|w| w["id"] == 7);
        answer.is_some()
    });
    let answer = answer.unwrap();
    assert_eq!(answer["result"]["answers"]["colour"]["answers"][0], "Teal");
}

#[test]
fn codex_interaction_permissions_are_retired_on_disconnect_or_withdrawal() {
    use chasm_protocol::{
        FetchBody, FetchReq,
        interaction::{Decision, Kind},
    };
    for disconnect in [true, false] {
        let mut script = scripts("unsupported")
            .remove(0)
            .lines()
            .take_while(|line| !line.contains("mcpServer/futureThing/request"))
            .collect::<Vec<_>>()
            .join("\n");
        script.push_str(r#"
{"dir":"out","msg":{"id":"grant","method":"item/permissions/requestApproval","params":{"threadId":"01a24def-bd19-7ba1-b239-cfdfe316bbf7","turnId":"01a24e00-0000-7000-8000-000000000001","reason":"Read the fixture","permissions":{"fileSystem":{"read":["/fixture"]}}}}}
{"do":"wait","file":"proceed"}
"#);
        if disconnect {
            script.push_str("{\"do\":\"exit\",\"code\":1}\n");
        } else {
            script.push_str(r#"{"dir":"out","msg":{"method":"serverRequest/resolved","params":{"threadId":"01a24def-bd19-7ba1-b239-cfdfe316bbf7","requestId":"grant"}}}
"#);
        }
        let live = Live::codex(&[script]);
        let mut app = App::new(&live);
        let session = new_session(&live, &mut app, false);
        let id = session.to_string();
        send(&mut app, session, "Read it.");
        let open = wait_request(&live, &id);
        let fetch = |decision| FetchReq::Interaction {
            session,
            request: open.id.clone(),
            decision,
        };
        let Ok(FetchBody::Interaction {
            prompt: Some(prompt),
            ..
        }) = app.fetch(fetch(Decision::Inspect))
        else {
            panic!("missing permission prompt")
        };
        assert!(matches!(prompt.kind, Kind::Permissions));
        assert!(matches!(
            app.act(Action::Approve {
                session,
                request: open.id.clone(),
                mode: None,
                from: None,
                chat: None,
            }),
            ActResult::Rejected { .. }
        ));
        fs::write(live.codex_dir().join("proceed"), "").unwrap();
        wait_until("permission request to expire", || {
            live.live_state(&id).open_requests.is_empty()
        });
        assert!(app.fetch(fetch(Decision::Allow)).is_err());
    }
}

#[test]
fn codex_interaction_interrupt_refuses_pending_permissions_first() {
    let mut script = scripts("unsupported")
        .remove(0)
        .lines()
        .take_while(|line| !line.contains("mcpServer/futureThing/request"))
        .collect::<Vec<_>>()
        .join("\n");
    script.push_str(r#"
{"dir":"out","msg":{"id":"grant","method":"item/permissions/requestApproval","params":{"threadId":"01a24def-bd19-7ba1-b239-cfdfe316bbf7","turnId":"01a24e00-0000-7000-8000-000000000001","permissions":{"network":{"enabled":true}}}}}
{"dir":"in","msg":{"id":"grant"},"match":{"result":{"permissions":{},"scope":"turn"}}}
{"dir":"in","msg":{"id":"chasm-int","method":"turn/interrupt"}}
{"dir":"out","msg":{"method":"turn/completed","params":{"threadId":"01a24def-bd19-7ba1-b239-cfdfe316bbf7","turn":{"id":"01a24e00-0000-7000-8000-000000000001","status":"interrupted","items":[],"error":null}}}}
"#);
    let live = Live::codex(&[script]);
    let mut app = App::new(&live);
    let session = new_session(&live, &mut app, false);
    let id = session.to_string();
    send(&mut app, session, "Read it.");
    let _ = wait_request(&live, &id);
    let TurnState::Running { turn, .. } = live.live_state(&id).turn else {
        panic!()
    };
    done(app.act(Action::Interrupt { session, turn }));
    wait_turn(&live, &id, RunSeq(1), 1);
    assert!(live.live_state(&id).open_requests.is_empty());
    assert!(
        fs::read_to_string(live.dir(&id, "1").join(session_dir::OUT))
            .unwrap()
            .contains("turn/completed")
    );
}

#[test]
fn codex_interaction_sends_only_explicit_permission_grants() {
    use chasm_protocol::{FetchReq, interaction::Decision};
    use serde_json::json;
    let profile = json!({"network":{"enabled":true},"fileSystem":{
        "read":["/fixture"],"write":null,
        "entries":[{"path":{"type":"path","path":"/fixture"},"access":"read"}]
    }});
    for (decision, scope, granted) in [
        (Decision::AllowSession, "session", profile.clone()),
        (Decision::Decline, "turn", json!({})),
    ] {
        let script = scripts("unsupported").remove(0).lines().map(|line| {
            if line.contains("doesn't serve") {
                return json!({"dir":"in","msg":{"id":7},"match":{"result":{"permissions":granted,"scope":scope}}}).to_string();
            }
            if line.contains("mcpServer/futureThing/request") {
                let mut row: serde_json::Value = serde_json::from_str(line).unwrap();
                row["msg"]["method"] = json!("item/permissions/requestApproval");
                row["msg"]["params"]["permissions"] = profile.clone();
                return row.to_string();
            }
            line.to_owned()
        }).collect::<Vec<_>>().join("\n");
        let live = Live::codex(&[script]);
        let mut app = App::new(&live);
        let session = new_session(&live, &mut app, false);
        let id = session.to_string();
        send(&mut app, session, "Read it.");
        let request = wait_request(&live, &id).id;
        app.fetch(FetchReq::Interaction {
            session,
            request,
            decision,
        })
        .unwrap();
        wait_turn(&live, &id, RunSeq(1), 1);
        assert!(live.live_state(&id).open_requests.is_empty());
        assert_eq!(texts(&live.timeline(&id)).last().unwrap().1, "Teal.");
    }
}

/// Codex asking a private form, which takes only `private-response`.
fn form_script() -> String {
    use serde_json::json;
    scripts("unsupported").remove(0).lines().map(|line| {
        if line.contains("doesn't serve") {
            return json!({"dir":"in","msg":{"id":7},"match":{"result":{"action":"accept","content":{"colour":"private-response"}}}}).to_string();
        }
        line.replace("mcpServer/futureThing/request", "mcpServer/elicitation/request")
            .replace("Which colour?", "private-question")
    }).collect::<Vec<_>>().join("\n")
}

/// A form answered while chasmd can't attach to its run is refused at once
/// and stays open; the same answer is taken, once, when chasmd is attached.
#[test]
fn a_form_answer_is_refused_until_chasmd_is_attached_to_the_run_again() {
    use chasm_protocol::{FetchReq, interaction::Decision};
    let mut live = Live::unstarted_codex(&[form_script()]);
    live.vars.push(("CHASM_TEST_HELLO_TIMEOUT_MS", "1000"));
    live.start();
    let mut app = App::new(&live);
    let session = new_session(&live, &mut app, false);
    let id = session.to_string();
    send(&mut app, session, "Ask me which colour.");
    let open = wait_request(&live, &id);
    drop(app);
    live.kill9();
    let paused = pause_shim(&live, &id);
    live.start();
    let state = |live: &Live| support::run_state(&live.env.status().unwrap(), "1").state;
    assert_eq!(state(&live), chasm_client::ctl::RunState::Blocked);
    let mut app = App::new(&live);
    let submit = FetchReq::Interaction {
        session,
        request: open.id.clone(),
        decision: Decision::Submit(serde_json::json!({"colour":"private-response"})),
    };
    assert_eq!(
        app.fetch(submit.clone()),
        Err(chasm_protocol::FetchError::Internal {
            message: "MCP request failed".into()
        })
    );
    drop(paused);
    wait_until("chasmd to attach", || {
        matches!(state(&live), chasm_client::ctl::RunState::Attached { .. })
    });
    assert_eq!(wait_request(&live, &id).id, open.id);
    app.fetch(submit.clone()).unwrap();
    wait_turn(&live, &id, RunSeq(1), 1);
    assert!(app.fetch(submit).is_err());
    assert_eq!(texts(&live.timeline(&id)).last().unwrap().1, "Teal.");
}

#[test]
fn codex_interaction_survives_daemon_restart_and_never_replays_a_form_answer() {
    use chasm_protocol::{
        FetchBody, FetchReq,
        interaction::{Decision, Kind},
    };
    use serde_json::json;
    let mut live = Live::codex(&[form_script()]);
    let mut app = App::new(&live);
    let session = new_session(&live, &mut app, false);
    let id = session.to_string();
    send(&mut app, session, "Ask me which colour.");
    let open = wait_request(&live, &id);
    assert!(matches!(open.req, Request::Interactive {}));
    let fetch = |decision| FetchReq::Interaction {
        session,
        request: open.id.clone(),
        decision,
    };
    let Ok(FetchBody::Interaction {
        prompt: Some(prompt),
        ..
    }) = app.fetch(fetch(Decision::Inspect))
    else {
        panic!("missing form")
    };
    assert!(matches!(prompt.kind, Kind::Form(_)));
    assert!(app.fetch(fetch(Decision::Allow)).is_err());
    assert!(
        app.fetch(fetch(Decision::Submit(json!({"colour":true}))))
            .is_err()
    );
    drop(app);
    live.kill9();
    live.start();
    let mut app = App::new(&live);
    assert_eq!(wait_request(&live, &id).id, open.id);
    let submit = fetch(Decision::Submit(json!({"colour":"private-response"})));
    assert!(!format!("{submit:?}").contains("private-response"));
    app.fetch(submit.clone()).unwrap();
    wait_turn(&live, &id, RunSeq(1), 1);
    assert!(app.fetch(submit).is_err());
    assert!(live.live_state(&id).open_requests.is_empty());
    assert_eq!(texts(&live.timeline(&id)).last().unwrap().1, "Teal.");
    for file in [IN_LOG, session_dir::OUT, "err.bin"] {
        let bytes = fs::read(live.dir(&id, "1").join(file)).unwrap();
        let data = String::from_utf8_lossy(&bytes);
        assert!(!data.contains("private-question") && !data.contains("private-response"));
    }
}

/// Where the test's Codex keeps thread [`THREAD`].
fn rollout(live: &Live) -> PathBuf {
    live.codex_home()
        .join("sessions/2026/12/07")
        .join(format!("rollout-2026-12-07T02-40-00-{THREAD}.jsonl"))
}

/// A thread Codex kept continues in a new run, which resumes it over the
/// app server; once its rollout is gone, resuming is refused.
#[test]
fn a_send_after_codex_exits_resumes_its_thread() {
    let mut runs = scripts("resume");
    runs[0].push_str("{\"do\": \"exit\", \"code\": 0}\n");
    let live = Live::codex(&runs);
    let file = rollout(&live);
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    fs::write(&file, "{}\n").unwrap();
    let mut app = App::new(&live);
    let session = new_session(&live, &mut app, false);
    let session_id = session.to_string();
    send(&mut app, session, "Reply with one word: pong.");
    wait_until("the run to end", || {
        matches!(live.live_state(&session_id).run, RunState::Ended { .. })
    });
    let resume = || {
        live.ctl(Ctl::Resume {
            session_id: session_id.clone(),
        })
    };
    fs::remove_file(&file).unwrap();
    match resume() {
        Response::ResumeBlocked {
            check: ctl::Check::Unavailable,
            ..
        } => {}
        other => panic!("{other:?}"),
    }
    fs::write(&file, "{}\n").unwrap();
    send(
        &mut app,
        session,
        "What one word did you reply in your last turn?",
    );
    wait_turn(&live, &session_id, RunSeq(2), 1);
    let writes = written(&live, &session_id, "2");
    assert_eq!(
        methods(&writes),
        [
            "initialize",
            "initialized",
            "skills/extraRoots/set",
            "model/list",
            "config/read",
            "thread/resume",
            "turn/start"
        ]
    );
    assert_eq!(writes[5]["params"]["threadId"], THREAD);
    assert_eq!(writes[5]["params"]["excludeTurns"], true);
    assert_eq!(writes[6]["params"]["threadId"], THREAD);
    let said = texts(&live.timeline(&session_id));
    assert_eq!(said.iter().filter(|(who, _)| who == "agent").count(), 2);
}

/// A thread Codex kept outside chasm resumes in a new session, which shows
/// the thread's earlier conversation above its own turns, once, however
/// the rollout grows.
#[test]
fn a_thread_kept_outside_chasm_resumes_with_its_conversation() {
    let live = Live::codex(&[scripts("resume").remove(1)]);
    let file = rollout(&live);
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    let line = |kind: &str, payload: Value| {
        let mut payload = payload;
        payload["type"] = kind.into();
        serde_json::json!({"timestamp": "2026-12-07T02:40:00.000Z", "type": "event_msg",
            "payload": payload})
        .to_string()
            + "\n"
    };
    let item = |item: Value| {
        line(
            "item_completed",
            serde_json::json!({"thread_id": THREAD, "turn_id": TURN, "item": item}),
        )
    };
    // What the model saw, which the search reads.
    let seen = |text: &str| {
        serde_json::json!({"timestamp": "2026-12-07T02:40:00.000Z", "type": "response_item",
            "payload": {"type": "message", "role": "user",
                "content": [{"type": "input_text", "text": text}]}})
        .to_string()
            + "\n"
    };
    let rolled_back = [
        seen("untangle the giraffe parser"),
        line(
            "item_completed",
            serde_json::json!({"thread_id": THREAD, "turn_id": "t0", "item":
                {"type": "UserMessage", "id": "u0",
                    "content": [{"type": "text", "text": "untangle the giraffe parser"}]}}),
        ),
        line("thread_rolled_back", serde_json::json!({"num_turns": 1})),
    ]
    .concat();
    let earlier = [
        serde_json::json!({"timestamp": "2026-12-07T02:40:00.000Z", "type": "session_meta",
            "payload": {"id": THREAD, "cwd": "/w"}})
        .to_string()
            + "\n",
        rolled_back,
        seen("untangle the zebra parser"),
        item(serde_json::json!({"type": "UserMessage", "id": "u1",
            "content": [{"type": "text", "text": "untangle the zebra parser"}]})),
        item(
            serde_json::json!({"type": "CommandExecution", "id": "c1", "status": "completed",
            "command": ["/bin/zsh", "-lc", "ls"], "cwd": "/w",
            "aggregated_output": "parser.rs", "exit_code": 0}),
        ),
        item(serde_json::json!({"type": "AgentMessage", "id": "a1",
            "content": [{"type": "Text", "text": "Untangled."}]})),
    ]
    .concat();
    fs::write(&file, &earlier).unwrap();
    let mut app = App::new(&live);
    let cwd = project(&live);
    let ActResult::Done {
        created: Some(Created::Session { session }),
        ..
    } = app.act(Action::NewSession {
        parent: None,
        harness: Harness::Codex,
        cwd: cwd.to_str().unwrap().to_owned(),
        resume: Some(THREAD.to_owned()),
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
    let session_id = session.to_string();
    let shown = |live: &Live| -> Vec<String> {
        live.timeline(&session_id)
            .into_iter()
            .filter_map(|(_, item)| match item.body {
                ItemBody::UserMessage { text, .. } => Some(format!("user: {text}")),
                ItemBody::AssistantText { text, .. } => Some(format!("agent: {text}")),
                ItemBody::ToolCall {
                    tool: ToolKind::Bash,
                    ..
                } => Some("bash".to_owned()),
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
                "user: untangle the zebra parser",
                "bash",
                "agent: Untangled.",
                "note: Codex",
            ]
    });
    // A search leads to the message in it, and nowhere for one that was
    // rolled back.
    let mut find = |query: &str| {
        let mut hits = Vec::new();
        wait_until("the thread to be found", || {
            let found = app.fetch(chasm_protocol::FetchReq::SearchHistory {
                query: query.into(),
                limit: 10,
                profile: None,
            });
            if let Ok(chasm_protocol::FetchBody::SearchHistory { hits: found, .. }) = found {
                hits = found;
            }
            hits.first().is_some_and(|h| h.snippet.is_some())
        });
        let snippet = hits[0].snippet.clone().unwrap();
        app.fetch(chasm_protocol::FetchReq::FindMessage {
            session,
            harness: hits[0].harness,
            native_id: hits[0].native_id.clone(),
            message: snippet.message.unwrap(),
            find: snippet.find,
        })
    };
    let first = live.timeline(&session_id)[0].1.id.clone();
    let found = find("zebra");
    assert!(
        matches!(&found, Ok(chasm_protocol::FetchBody::FindMessage { item, .. }) if *item == first),
        "{found:?}"
    );
    assert_eq!(
        find("giraffe"),
        Err(chasm_protocol::FetchError::NotFound {})
    );
    send(
        &mut app,
        session,
        "What one word did you reply in your last turn?",
    );
    wait_turn(&live, &session_id, RunSeq(1), 1);
    let writes = written(&live, &session_id, "1");
    assert_eq!(methods(&writes)[5], "thread/resume");
    assert_eq!(writes[5]["params"]["threadId"], THREAD);
    // The rollout the run appends to isn't read again: its turn shows once.
    fs::write(
        &file,
        earlier
            + &item(serde_json::json!({"type": "UserMessage", "id": "u2",
                "content": [{"type": "text", "text": "appended"}]})),
    )
    .unwrap();
    let said = shown(&live);
    assert_eq!(said.len(), 6, "{said:?}");
    assert_eq!(said[3], "note: Codex");
    assert_eq!(
        said[4],
        "user: What one word did you reply in your last turn?"
    );
    assert!(said[5].starts_with("agent: "), "{said:?}");
}

/// The thread a fork of [`THREAD`] opens.
const CHILD: &str = "01a24f00-0000-7000-8000-0000000000c1";

/// The Codex turn `resume`'s first script runs.
const TURN: &str = "01a24df0-75af-79f2-9dac-73839d6d4b54";

/// `resume`'s second script, as Codex forking [`THREAD`] into [`CHILD`].
fn forked_run() -> String {
    scripts("resume")[1]
        .replace(THREAD, CHILD)
        .replace(r#""method": "thread/resume""#, r#""method": "thread/fork""#)
}

/// A rewind goes on in a fork of the thread before the prompt's turn,
/// leaving the thread rewound from as it was.
#[test]
fn a_rewind_forks_codex_s_thread_before_the_prompt_s_turn() {
    let live = Live::codex(&[scripts("resume").remove(0), forked_run()]);
    let file = rollout(&live);
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    fs::write(&file, "{}\n").unwrap();
    let mut app = App::new(&live);
    let session = new_session(&live, &mut app, false);
    let id = session.to_string();
    let first = send(&mut app, session, "Reply with one word: pong.");
    wait_turn(&live, &id, RunSeq(1), 1);
    let rewind_to_first = || Action::Rewind {
        session,
        to: chasm_model::ItemId::for_action(first),
        files: false,
    };
    // Without the thread's rollout there is nothing to fork.
    let kept = fs::read(&file).unwrap();
    fs::remove_file(&file).unwrap();
    let refused = app.act(rewind_to_first());
    assert!(
        matches!(&refused, ActResult::Rejected { reason: Rejection::CannotRewind { reason } }
            if reason.contains("no rollout")),
        "{refused:?}"
    );
    fs::write(&file, kept).unwrap();
    // The intent key alone needn't reproduce the IDs recorded by the
    // shim and Codex. Keep the write and its response under a different key.
    let mut db = live.env.db();
    let tx = db.transaction().unwrap();
    for sql in [
        "UPDATE outbox SET intent_id = 'recorded' WHERE intent_id = \
         (SELECT intent_id FROM prompts WHERE action_id = ?1)",
        "UPDATE prompts SET intent_id = 'recorded' WHERE action_id = ?1",
    ] {
        assert_eq!(tx.execute(sql, [first.to_string()]).unwrap(), 1);
    }
    tx.commit().unwrap();
    let rewind = app.act(rewind_to_first());
    assert!(
        matches!(rewind, ActResult::Done { .. }),
        "{rewind:?}\n{}",
        live.log()
    );
    wait_until("the rewound run to end", || {
        matches!(live.live_state(&id).run, RunState::Ended { .. })
    });
    let action = || Action::Send {
        attachments: Vec::new(),
        session,
        text: "What one word did you reply in your last turn?".into(),
        mode: SendMode::Queue,
        consumes_draft_rev: None,
        from: None,
        no_report: false,
    };
    let mut sent = app.act(action());
    while sent
        == (ActResult::Rejected {
            reason: Rejection::StopPending {},
        })
    {
        std::thread::sleep(std::time::Duration::from_millis(50));
        sent = app.act(action());
    }
    assert!(matches!(sent, ActResult::Done { .. }), "{sent:?}");
    wait_turn(&live, &id, RunSeq(2), 1);
    let writes = written(&live, &id, "2");
    assert_eq!(methods(&writes)[5], "thread/fork");
    assert_eq!(writes[5]["params"]["threadId"], THREAD);
    assert_eq!(writes[5]["params"]["beforeTurnId"], TURN);
    assert!(writes[5]["params"].get("lastTurnId").is_none());
    assert_eq!(writes[6]["params"]["threadId"], CHILD);
    // Only the prompt sent since shows.
    let users: Vec<String> = texts(&live.timeline(&id))
        .into_iter()
        .filter(|(who, _)| who == "user")
        .map(|(_, t)| t)
        .collect();
    assert_eq!(users, ["What one word did you reply in your last turn?"]);
}

/// A thread Codex never kept, which it does once the thread has a turn,
/// can't be resumed: the new run starts a thread.
#[test]
fn a_thread_codex_never_kept_starts_afresh() {
    let mut first = scripts("resume").remove(0);
    let second = first.clone();
    first.push_str("{\"do\": \"exit\", \"code\": 0}\n");
    let live = Live::codex(&[first, second]);
    let mut app = App::new(&live);
    let session = new_session(&live, &mut app, false);
    let session_id = session.to_string();
    send(&mut app, session, "Reply with one word: pong.");
    wait_until("the run to end", || {
        matches!(live.live_state(&session_id).run, RunState::Ended { .. })
    });
    send(&mut app, session, "Reply with one word: pong.");
    wait_turn(&live, &session_id, RunSeq(2), 1);
    assert_eq!(
        methods(&written(&live, &session_id, "2"))[5],
        "thread/start"
    );
}

/// Codex's modes are each turn's approvals, sandbox and reviewer:
/// bypassing permissions skips approvals unsandboxed, the default asks in
/// a read-only sandbox, accepting edits writes the workspace and auto has
/// Codex's own reviewer decide what leaves it.
#[test]
fn codex_modes_are_each_turn_s_approvals_and_sandbox() {
    use chasm_model::{AgentMode, ApprovalMode};
    let mut script = scripts("tool-approval").remove(0);
    let start = script
        .lines()
        .find(|line| line.contains("turn/start"))
        .unwrap();
    script.insert_str(script.find(start).unwrap(), r#"{"dir":"in","msg":{"method":"thread/settings/update","id":"fast"},"match":{"params":{"serviceTier":"priority"}}}
{"dir":"out","msg":{"id":"fast","result":{}}}
"#);
    script.push_str(r#"
{"dir":"in","msg":{"method":"turn/start","id":"two"}}
{"dir":"out","msg":{"id":"two","result":{"turn":{"id":"two"}}}}
{"dir":"out","msg":{"method":"turn/completed","params":{"turn":{"id":"two","status":"completed"}}}}
{"dir":"in","msg":{"method":"turn/start","id":"three"}}
{"dir":"out","msg":{"id":"three","result":{"turn":{"id":"three"}}}}
{"dir":"out","msg":{"method":"turn/completed","params":{"turn":{"id":"three","status":"completed"}}}}
{"dir":"in","msg":{"method":"turn/start","id":"four"}}
{"dir":"out","msg":{"id":"four","result":{"turn":{"id":"four"}}}}
{"dir":"out","msg":{"method":"turn/completed","params":{"turn":{"id":"four","status":"completed"}}}}
{"dir":"in","msg":{"method":"turn/start","id":"five"}}
{"dir":"out","msg":{"id":"five","result":{"turn":{"id":"five"}}}}
{"dir":"out","msg":{"method":"turn/completed","params":{"turn":{"id":"five","status":"completed"}}}}
"#);
    let live = Live::codex(&[script]);
    let mut app = App::new(&live);
    let session = new_session(&live, &mut app, true);
    let sid = session.to_string();
    let index = app.subscribe(chasm_protocol::Topic::Index {});
    let handle = app.subscribe(chasm_protocol::Topic::Live { session });
    app.wait("Codex catalog", |app| {
        app.live(handle).is_some_and(|s| !s.models().is_empty())
    });
    done(app.act(Action::SetSpeed {
        session,
        tier: "priority".into(),
        confirmed: true,
    }));
    let select = |app: &mut App, mode, approvals| {
        done(app.act(Action::SetMode { session, mode }));
        app.wait("the approvals published", |app| {
            app.summary(index, session).is_some_and(|s| {
                s.mode == Some(mode) && s.approvals == approvals && s.run_approvals.is_none()
            })
        });
    };
    send(&mut app, session, "Run the shell command `touch b.txt`.");
    let open = wait_request(&live, &sid);
    send(&mut app, session, "queued");
    select(&mut app, AgentMode::Bypass, ApprovalMode::Skip);
    assert_eq!(live.live_state(&sid).mode.as_deref(), Some("default"));
    done(app.act(Action::Approve {
        session,
        request: open.id,
        mode: None,
        from: None,
        chat: None,
    }));
    wait_turn(&live, &sid, RunSeq(1), 2);
    assert_eq!(
        live.live_state(&sid).mode.as_deref(),
        Some("bypassPermissions")
    );

    select(&mut app, AgentMode::Default, ApprovalMode::Ask);
    send(&mut app, session, "ask again");
    wait_turn(&live, &sid, RunSeq(1), 3);
    let state = live.live_state(&sid);
    assert_eq!(state.mode.as_deref(), Some("default"));
    assert_eq!(state.speed.unwrap().tier, "priority");
    select(&mut app, AgentMode::AcceptEdits, ApprovalMode::Ask);
    send(&mut app, session, "edit");
    wait_turn(&live, &sid, RunSeq(1), 4);
    assert_eq!(live.live_state(&sid).mode.as_deref(), Some("acceptEdits"));
    select(&mut app, AgentMode::Auto, ApprovalMode::Ask);
    send(&mut app, session, "review");
    wait_turn(&live, &sid, RunSeq(1), 5);
    assert_eq!(live.live_state(&sid).mode.as_deref(), Some("auto"));
    let writes = written(&live, &sid, "1");
    assert_eq!(
        methods(&writes)[5..],
        [
            "thread/start",
            "thread/settings/update",
            "turn/start",
            "reply",
            "turn/start",
            "turn/start",
            "turn/start",
            "turn/start"
        ]
    );
    assert_eq!(writes[5]["params"]["sandbox"], "read-only");
    assert_eq!(writes[6]["params"]["serviceTier"], "priority");
    assert_eq!(writes[8]["result"]["decision"], "accept");
    assert_eq!(writes[9]["params"]["input"][0]["text"], "queued");
    for (i, policy, sandbox, reviewer) in [
        (7, "on-request", "readOnly", "user"),
        (9, "never", "dangerFullAccess", "user"),
        (10, "on-request", "readOnly", "user"),
        (11, "on-request", "workspaceWrite", "user"),
        (12, "on-request", "workspaceWrite", "auto_review"),
    ] {
        let params = &writes[i]["params"];
        assert_eq!(params["threadId"], writes[7]["params"]["threadId"]);
        assert_eq!(params["approvalPolicy"], policy);
        assert_eq!(params["approvalsReviewer"], reviewer);
        assert_eq!(
            params["sandboxPolicy"],
            serde_json::json!({"type": sandbox})
        );
        for key in ["sandbox", "serviceTier", "collaborationMode"] {
            assert!(params.get(key).is_none());
        }
    }
    let plan = app.act(Action::SetMode {
        session,
        mode: AgentMode::Plan,
    });
    assert_eq!(
        plan,
        ActResult::Rejected {
            reason: Rejection::Unsupported {}
        }
    );
}
