//! What the tests of several modules are set up with: rows as chasmd sends
//! them, and a server that isn't there.

use std::cell::Cell;

use chasm_client::{ConnState, Event};
use chasm_model::{ActionId, RunSeq, SessionId, TerminalId};
use chasm_protocol::*;
use gpui::{Entity, VisualTestContext};

use crate::hosts::{HostId, HostRegistry};
use crate::servers::{CheckResult, InstallationStatus, Preflight, Versions};
use crate::sidebar::model::AgentRow;
use crate::sync::SyncHub;

mod forwards;

pub use forwards::FakeForwards;

pub fn id(n: u8) -> SessionId {
    format!("01JEB6Q8Z3M4N5P6Q7R8S9T0{:02}", n).parse().unwrap()
}

pub fn project(id: &str, name: &str, root: &str) -> Row {
    Row::Project(ProjectRow {
        former: Vec::new(),
        worktrees_unread: false,
        muted: false,
        env_hint_hidden: false,
        images_unread: false,
        profile: None,
        id: ProjectId(id.into()),
        name: name.into(),
        renamed: None,
        root: root.into(),
        common_git_dir: Some(format!("{root}/.git")),
        kind: Default::default(),
        last_harness: None,
        icon: None,
        images: Vec::new(),
        github: None,
    })
}

pub fn worktree(project: &str, path: &str, branch: Option<&str>, main: bool) -> Row {
    Row::Worktree(WorktreeRow {
        project: ProjectId(project.into()),
        path: path.into(),
        branch: branch.map(Into::into),
        head: None,
        main,
        base: None,
        locked: false,
        prunable: false,
        diff: None,
        uncommitted: None,
        commits: 0,
        committed_ms: None,
        created_ms: None,
        pr: None,
        issue: None,
        upstream: None,
    })
}

pub fn session(n: u8, cwd: &str, project: Option<&str>, status: SessionStatus) -> Row {
    Row::Session(SessionSummary {
        parent: None,
        role: Default::default(),
        run_of: None,
        profile: String::new(),
        harness: chasm_protocol::Harness::Claude,
        approvals: Default::default(),
        model: None,
        mode: None,
        effort: None,
        defaults: None,
        run_approvals: None,
        id: id(n),
        cwd: cwd.into(),
        project: project.map(|p| ProjectId(p.into())),
        worktree: None,
        title: None,
        status,
        clock: None,
        effective_attention: None,
        disposition: None,
        stop: None,
        usage_limit: None,
        unseen: false,
        completed: false,
        last_turn_failed: false,
        draft_preview: None,
        queued: 0,
        armed: None,
        unprompted: false,
        background: None,
        subagents: Vec::new(),
        open_request: None,
        open_request_ids: Vec::new(),
        created_ms: i64::from(n),
        changed_ms: None,
        last_activity_ms: 0,
    })
}

pub fn of(profile: &str, row: Row) -> Row {
    match row {
        Row::Project(p) => Row::Project(ProjectRow {
            profile: Some(profile.into()),
            ..p
        }),
        Row::Session(s) => Row::Session(SessionSummary {
            profile: profile.into(),
            ..s
        }),
        row => row,
    }
}

pub fn profile_row(id: &str, label: &str) -> ProfileRow {
    ProfileRow {
        id: id.into(),
        label: label.into(),
        color: "#7aa2f7".into(),
        roots: Vec::new(),
        default: false,
        harnesses: Vec::new(),
    }
}

/// The create `op` of the worktree at `path` in project `p`, at its
/// hook.
pub fn setup_row(
    op: ActionId,
    path: &str,
    state: chasm_protocol::WorktreeOpState,
) -> WorktreeOpRow {
    WorktreeOpRow {
        id: op,
        kind: chasm_protocol::WorktreeOpKind::Create,
        project: ProjectId("p".into()),
        path: path.into(),
        branch: Some("new".into()),
        steps: vec!["Run hook".into()],
        step: 0,
        state,
        attempt: op,
        session: None,
        lead: None,
        moves: None,
        stage: Some(chasm_protocol::SetupStage::Hook {}),
        hook: None,
        progress: None,
        step_started_ms: 0,
        placed: false,
        can_continue: false,
        log: Vec::new(),
        log_truncated: false,
        warning: None,
        started_ms: 0,
    }
}

pub fn tid(n: u8) -> TerminalId {
    format!("01JEB6Q8Z3M4N5P6Q7R8S9T1{:02}", n).parse().unwrap()
}

pub fn terminal(n: u8, project: &str, path: &str, kind: TerminalKind) -> Row {
    Row::Terminal(TerminalRow {
        id: tid(n),
        worktree: WorktreeRef {
            project: ProjectId(project.into()),
            path: path.into(),
        },
        kind,
        profile: None,
        run: RunSeq(1),
        lifecycle: TerminalLifecycle::Running {},
        title: None,
        // Wherever it went since.
        cwd: Some("/somewhere/else".into()),
        foreground: Some("zsh".into()),
        created_ms: i64::from(n),
        last_activity_ms: 0,
        bell_seq: 0,
        last_command: None,
        command: None,
    })
}

pub fn agent_row(status: SessionStatus) -> AgentRow {
    AgentRow {
        id: "01JEB6Q8Z3M4N5P6Q7R8S9T001".parse().unwrap(),
        harness: chasm_model::Harness::Claude,
        approvals: Default::default(),
        title: "agent".into(),
        titled: true,
        cwd: "/a".into(),
        profile: String::new(),
        elsewhere: None,
        status,
        clock: None,
        open_request: None,
        open_request_ids: Vec::new(),
        unseen: false,
        completed: false,
        last_turn_failed: false,
        needs_you: false,
        effective: None,
        usage_limit: None,
        disposition: None,
        stop: None,
        draft: false,
        queued: 0,
        underway: false,
        armed: None,
        unprompted: false,
        setup: None,
        background: None,
        project: None,
        worktree: None,
        created_ms: 0,
        changed_ms: None,
        last_activity_ms: 0,
        role: Default::default(),
        run_of: None,
        parent: None,
        model: None,
        subagents: Vec::new(),
    }
}

pub fn welcome(phase: DaemonPhase) -> Event {
    Event::Welcome {
        instance: "01JEB6Q8Z3M4N5P6Q7R8S9T0VW".parse().unwrap(),
        build_id: "b".into(),
        build_seq: 1,
        projection_epoch: 1,
        phase,
        store_id: String::new(),
    }
}

pub fn live(rev: u64, text: &str) -> chasm_protocol::LiveSnapshot {
    chasm_protocol::LiveSnapshot {
        state: chasm_model::LiveState::default(),
        usage: None,
        pace: None,
        draft: chasm_protocol::Draft {
            attachments: Vec::new(),
            rev: chasm_protocol::DraftRev(rev),
            text: text.into(),
        },
        queued: Vec::new(),
        edit: None,
        stash: Vec::new(),
        outbox: Vec::new(),
        resume_blocked: None,
        wakeups: Vec::new(),
        ci_notices: Vec::new(),
        watches: Vec::new(),
        findings: Vec::new(),
        automations: Vec::new(),
        findings_older: false,
        speed: Default::default(),
        secret: None,
        mcp: Vec::new(),
        catalog: None,
    }
}

pub fn make_payload(request_id: LaunchRequestId, store_id: &str, channel: &str) -> RemoteLaunch {
    RemoteLaunch {
        request_id,
        store_id: store_id.into(),
        channel: channel.into(),
        digest: None,
        project: ProjectId("proj-1".into()),
        target: chasm_protocol::LaunchTarget::NewWorktree {
            start: None,
            base: Some("main".into()),
            name: Some("fix-csv".into()),
        },
        agent: chasm_protocol::LaunchAgent {
            harness: chasm_model::Harness::Claude,
            profile: None,
            model: None,
            effort: None,
            mode: None,
            approvals: Some(chasm_model::ApprovalMode::Ask),
            tier: None,
            confirm_tier: false,
        },
        prompt: "Fix CSV imports".into(),
        attachments: Vec::new(),
        snapshot: None,
        trust_setup: false,
    }
}

pub fn job(owner: JobOwner, role: JobRole, pid: i32, footprint: u64) -> Job {
    Job {
        owner,
        worktree: None,
        role,
        run: None,
        pid,
        start_us: 1,
        pgid: pid,
        command: format!("cmd{pid}"),
        procs: Vec::new(),
        cpu: Some(1.),
        cpu5: None,
        footprint,
        growing: false,
        runaway: None,
        dismissed: false,
        ports: Vec::new(),
    }
}

/// What a server that can take Chasm answers.
pub fn base_preflight(dest: &str, installation: InstallationStatus) -> Preflight {
    Preflight {
        destination: dest.into(),
        channel: "stable".into(),
        account: "dev".into(),
        platform: Some("linux-x86_64".into()),
        remote_bin: None,
        installation,
        systemd_user: CheckResult::Ok,
        linger: CheckResult::Ok,
        git: CheckResult::Ok,
        versions: Versions {
            libc: "glibc 2.35".into(),
            python: "Python 3.10.12".into(),
            git: "git version 2.36.0".into(),
        },
        refused: None,
    }
}

pub fn jobs_snapshot(jobs: Vec<Job>, pressure: Option<MemoryPressure>) -> JobsSnapshot {
    JobsSnapshot {
        daemon_footprint: None,
        sampled_at_ms: 0,
        host: chasm_protocol::Host {
            cpus: 8,
            memory: 16 * 1024 * (1 << 20),
            used: None,
            pressure,
        },
        jobs,
        removed: Vec::new(),
    }
}

pub fn daemon_ready_events(store_id: &str) -> Vec<Event> {
    vec![
        Event::Welcome {
            instance: InstanceId(chasm_client::new_action_id().0),
            build_id: chasm_build::BUILD_ID.to_owned(),
            build_seq: chasm_build::BUILD_SEQ,
            projection_epoch: 1,
            phase: DaemonPhase::Ready {},
            store_id: store_id.to_owned(),
        },
        Event::State(ConnState::Ready),
        Event::DaemonReady,
    ]
}

pub fn bring_ready(
    reg: &Entity<HostRegistry>,
    host: &HostId,
    store_id: &str,
    cx: &mut gpui::TestAppContext,
) {
    let hub = reg.read_with(cx, |r, _| r.entry(host).unwrap().handle().hub().clone());
    hub.update(cx, |h, cx| {
        h.apply_events(daemon_ready_events(store_id), cx);
    });
    cx.run_until_parked_with_frame();
}

thread_local! {
    /// The next subscription to serve a chat under.
    static SERVED: Cell<u32> = const { Cell::new(300) };
}

/// Serves the chats of `hub`'s host that were newly opened, each session in
/// the state `live`.
pub fn serve_chats_of(hub: &Entity<SyncHub>, live: LiveSnapshot, cx: &mut VisualTestContext) {
    let stale = hub.update(cx, |hub, _| hub.stale());
    let events = stale.into_iter().flat_map(|(handle, topic)| {
        let body = match topic {
            Topic::Live { .. } => TopicSnapshot::Live {
                live: Box::new(live.clone()),
            },
            Topic::Timeline { .. } => TopicSnapshot::Timeline {
                rows: Vec::new(),
                len: 0,
                older: None,
            },
            _ => return Vec::new(),
        };
        // Never one served before: a client ignores those.
        let sub = SubId(SERVED.replace(SERVED.get() + 1));
        vec![
            Event::Resubscribed { handle, sub },
            Event::Topic {
                handle,
                msg: ServerMsg::Snapshot { sub, seq: 0, body },
            },
        ]
    });
    let events = events.collect();
    hub.update(cx, |hub, cx| hub.apply_events(events, cx));
    cx.run_until_parked_with_frame();
}
