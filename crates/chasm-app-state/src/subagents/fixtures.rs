//! Sessions with native subagents in every state, for tests: a lead
//! ("Fable 5.2") with one background subagent starting, working, needing
//! approval, finished, failed or stopped, or three at once; the lead idle
//! or busy; the launch item loaded or on an older page.
//!
//! A [`Scene`] is what chasmd would publish: the live state and the main
//! timeline's rows. [`Scene::snapshot`] makes the `Live` topic's
//! snapshot, [`Scene::summary`] the session's `Index` row, and
//! [`Scene::scope_rows`] a subagent's own transcript.

use chasm_model::{
    AgentInfo, FileStat, Item, ItemBody, ItemId, ItemStatus, LiveState, OpenRequest, Request,
    RequestId, RunSeq, RunState, ScopeId, Step, StepKind, StepState, StepTape, SubagentOutcome,
    SubagentStats, TaskId, TaskKind, TaskProgress, TaskState, TaskStatus, ToolOutcome, ToolResult,
    TurnCause, TurnId, TurnState, WorkClock,
};
use chasm_protocol::{
    ItemRev, SessionId, SessionStatus, SessionSummary, SubagentSummary, TimelinePos, TimelineRow,
    TurnClock,
};

/// The lead's model, and its name.
pub const LEAD_MODEL: &str = "fable";
pub const LEAD: &str = "Fable 5.2";
/// The run every scene's tasks belong to.
pub const RUN: RunSeq = RunSeq(1);
/// When every subagent started, and the clock's "now" for elapsed times.
pub const STARTED_MS: i64 = 1_000_000;
pub const NOW_MS: i64 = STARTED_MS + 150_000;

/// The live state of a Claude session before anything happens: the
/// models Claude lists, whose names chasm learns as a client does.
pub fn claude_live() -> LiveState {
    let model = |id: &str, name: &str, resolved: &str| chasm_model::ModelOption {
        id: id.into(),
        name: name.into(),
        resolved: Some(resolved.into()),
        efforts: ["low", "medium", "high", "xhigh", "max"]
            .map(str::to_owned)
            .to_vec(),
        ..Default::default()
    };
    let models = vec![
        model("opus", "Opus 5.5", "claude-opus-5-5"),
        model(LEAD_MODEL, LEAD, "claude-fable-5-2"),
        model("sonnet", "Sonnet 5.5", "claude-sonnet-5-5"),
        model("haiku", "Haiku 5.5", "claude-haiku-5-5"),
    ];
    chasm_model::learn_model_names(&models);
    LiveState {
        models,
        ..LiveState::default()
    }
}

/// Where a scene's one subagent is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    /// Its launch is still being written; no task yet.
    Starting,
    Working,
    NeedsApproval,
    Finished,
    Failed,
    Stopped,
}

impl State {
    pub const ALL: [Self; 6] = [
        Self::Starting,
        Self::Working,
        Self::NeedsApproval,
        Self::Finished,
        Self::Failed,
        Self::Stopped,
    ];
}

/// A session's live state and main timeline, as chasmd publishes them.
#[derive(Clone, Debug)]
pub struct Scene {
    pub live: LiveState,
    pub rows: Vec<TimelineRow>,
}

/// Subagent `n`'s task.
pub fn task_id(n: &str) -> TaskId {
    TaskId(format!("task-{n}"))
}

/// Subagent `n`'s launch item.
pub fn launch_id(n: &str) -> ItemId {
    ItemId::tool(RUN, &format!("toolu_{n}"))
}

/// Subagent `n`'s report item.
pub fn report_id(n: &str) -> ItemId {
    ItemId::subagent_report(RUN, &task_id(n))
}

/// Step `k` of subagent `n`: its tool call, in its own scope.
pub fn step_id(n: &str, k: usize) -> ItemId {
    ItemId::tool(RUN, &format!("toolu_{n}_{k}"))
}

/// A row of the main timeline at `pos`.
pub fn row(pos: u64, item: Item) -> TimelineRow {
    TimelineRow {
        pos: TimelinePos(pos),
        rev: ItemRev { epoch: 1, n: 1 },
        item,
        text_total: None,
    }
}

fn item(id: ItemId, scope: ScopeId, status: ItemStatus, at_ms: i64, body: ItemBody) -> Item {
    Item {
        id,
        scope,
        parent: None,
        turn: None,
        status,
        at_ms,
        body,
    }
}

/// A tape of `kinds`, all done but those `last` says of the latest.
pub fn tape(kinds: &[StepKind], last: StepState) -> StepTape {
    let mut tape = StepTape::default();
    for (ix, &kind) in kinds.iter().enumerate() {
        let state = if ix + 1 == kinds.len() {
            last
        } else {
            StepState::Done
        };
        tape.push(Step { kind, state });
    }
    tape
}

/// Eight reads and searches, four edits and two commands: the tooltip's
/// "14 steps".
pub fn fourteen_steps() -> Vec<StepKind> {
    use StepKind::*;
    vec![
        Read, Search, Read, Read, Edit, Command, Read, Search, Edit, Read, Edit, Command, Read,
        Edit,
    ]
}

/// The launch item of background subagent `n` running `model`, at `pos`.
pub fn launch(n: &str, title: &str, model: Option<&str>, state: State) -> Item {
    let ended = !matches!(
        state,
        State::Starting | State::Working | State::NeedsApproval
    );
    let outcome = match state {
        State::Failed => ToolOutcome::Error,
        State::Stopped => ToolOutcome::Interrupted,
        _ => ToolOutcome::Success,
    };
    let agent = AgentInfo {
        requested_model: model.map(str::to_owned),
        agent_type: Some("general-purpose".into()),
        background: true,
        agent_id: Some(format!("agent-{n}")),
        output_file: Some(format!("/tmp/agents/{n}.output")),
        launch_ack: (state != State::Starting).then(|| "Async agent launched successfully".into()),
        report: ended.then(|| report_id(n)),
        ..AgentInfo::default()
    };
    item(
        launch_id(n),
        ScopeId::Main {},
        match state {
            State::Starting => ItemStatus::Streaming,
            _ => ItemStatus::Complete,
        },
        STARTED_MS,
        ItemBody::Subagent {
            task: (state != State::Starting).then(|| task_id(n)),
            description: title.into(),
            prompt: format!(
                "Please {}. Report back with what you changed.",
                title.to_lowercase()
            ),
            result: ended.then(|| ToolResult {
                outcome,
                preview: String::new(),
                full: None,
                exit_code: None,
                patch: Vec::new(),
                images: Vec::new(),
            }),
            ended_ms: ended.then_some(STARTED_MS + 120_000),
            agent,
        },
    )
}

/// The task of background subagent `n`.
pub fn task(n: &str, title: &str, model: Option<&str>, state: State) -> TaskState {
    let status = match state {
        State::Starting | State::Working | State::NeedsApproval => TaskStatus::Running,
        State::Finished => TaskStatus::Completed,
        State::Failed => TaskStatus::Failed,
        State::Stopped => TaskStatus::Stopped,
    };
    let last = match state {
        State::Working | State::NeedsApproval => StepState::Running,
        State::Failed => StepState::Failed,
        _ => StepState::Done,
    };
    TaskState {
        status,
        item: Some(launch_id(n)),
        started_ms: Some(STARTED_MS),
        backgrounded: true,
        model: model.map(str::to_owned),
        agent_type: Some("general-purpose".into()),
        progress: TaskProgress {
            activity: Some("Editing dock.rs".into()),
            tool: Some("Edit".into()),
            steps: Some(14),
            tokens: Some(48_200),
        },
        tape: tape(&fourteen_steps(), last),
        ..TaskState::started(task_id(n), TaskKind::Subagent, title)
    }
}

/// The report item of subagent `n`, ended as `outcome`.
pub fn report(n: &str, title: &str, model: Option<&str>, outcome: SubagentOutcome) -> Item {
    item(
        report_id(n),
        ScopeId::Main {},
        ItemStatus::Complete,
        STARTED_MS + 120_000,
        ItemBody::SubagentReport {
            task: task_id(n),
            launch: Some(launch_id(n)),
            title: title.into(),
            model: model.map(str::to_owned),
            agent_type: Some("general-purpose".into()),
            outcome,
            text: match outcome {
                SubagentOutcome::Finished => {
                    Some("Redesigned the question cards.\n\nThe picker now shares one card.".into())
                }
                SubagentOutcome::Failed => Some("cargo test failed: 3 tests".into()),
                SubagentOutcome::Stopped => None,
            },
            stats: SubagentStats {
                duration_ms: Some(120_000),
                steps: Some(14),
                tokens: Some(48_200),
                files: vec![
                    FileStat {
                        path: "crates/chasm-app/src/chat/dock.rs".into(),
                        added: 42,
                        removed: 7,
                    },
                    FileStat {
                        path: "crates/chasm-app/src/chat/rows.rs".into(),
                        added: 3,
                        removed: 1,
                    },
                ],
                more_files: None,
                tape: tape(
                    &fourteen_steps(),
                    match outcome {
                        SubagentOutcome::Failed => StepState::Failed,
                        _ => StepState::Done,
                    },
                ),
            },
            output_file: Some(format!("/tmp/agents/{n}.output")),
        },
    )
}

/// An approval subagent `n` asks for its latest step.
pub fn approval(n: &str) -> OpenRequest {
    OpenRequest {
        id: RequestId {
            run: RUN,
            provider: format!("ask-{n}"),
        },
        req: Request::Approval {
            tool: "Bash".into(),
            input: serde_json::json!({"command": "cargo test -p chasm-app"}),
            item: Some(step_id(n, 13)),
            always: None,
            options: None,
            subagent: Some(task_id(n)),
            flagged: None,
        },
        opened_ms: STARTED_MS + 100_000,
    }
}

/// The lead's prompt that launched the subagents, at position 0.
fn prompt() -> TimelineRow {
    row(
        0,
        item(
            ItemId::user("prompt"),
            ScopeId::Main {},
            ItemStatus::Complete,
            STARTED_MS - 1_000,
            ItemBody::UserMessage {
                text: "Hand the question cards to a Sonnet agent".into(),
                action: None,
                attachments: Vec::new(),
                source: None,
                steers: None,
            },
        ),
    )
}

fn running(live: &mut LiveState) {
    live.run = RunState::Running { run: RUN };
    live.model = Some(LEAD_MODEL.into());
}

/// One background subagent, "Implement redesigned question cards" on
/// Sonnet, in `state`, with the lead idle.
pub fn one(state: State) -> Scene {
    let (n, title, model) = ("a", "Implement redesigned question cards", Some("sonnet"));
    let mut live = claude_live();
    running(&mut live);
    let mut rows = vec![prompt(), row(1, launch(n, title, model, state))];
    if state != State::Starting {
        live.tasks.push(task(n, title, model, state));
    }
    if state == State::NeedsApproval {
        live.open_requests.push(approval(n));
    }
    let outcome = match state {
        State::Finished => Some(SubagentOutcome::Finished),
        State::Failed => Some(SubagentOutcome::Failed),
        State::Stopped => Some(SubagentOutcome::Stopped),
        _ => None,
    };
    if let Some(outcome) = outcome {
        rows.push(row(2, report(n, title, model, outcome)));
    }
    Scene { live, rows }
}

/// One detached subagent, as agy's are, working on call `c2` or settled
/// as `status`, having sent the lead `messages`: its launch never learns
/// a task, and its call only starts it. What it does is its own work,
/// which names its task, with six steps on its tape: its task's while it
/// works, its work's once settled.
pub fn detached(status: chasm_model::ChildStatus, messages: &[&str]) -> Scene {
    let mut scene = one(State::Starting);
    let launch = &mut scene.rows[1].item;
    launch.status = chasm_model::ItemStatus::Complete;
    let ItemBody::Subagent { agent, result, .. } = &mut launch.body else {
        unreachable!()
    };
    agent.detached = true;
    agent.call = Some("c2".into());
    *result = Some(chasm_model::ToolResult {
        outcome: chasm_model::ToolOutcome::Success,
        preview: "Subagent started.".into(),
        full: None,
        exit_code: None,
        patch: Vec::new(),
        images: Vec::new(),
    });
    let working = status == chasm_model::ChildStatus::Working;
    let steps = {
        use StepKind::*;
        let last = if working {
            StepState::Running
        } else {
            StepState::Done
        };
        tape(&[Read, Search, Read, Command, Edit, Read], last)
    };
    scene.live.children.push(chasm_model::ChildWork {
        call: "c2".into(),
        status,
        started_ms: Some(STARTED_MS + 1_000),
        ended_ms: (!working).then_some(STARTED_MS + 61_000),
        model: Some("gemini-4-neon-high".into()),
        step_count: 6,
        tape: if working {
            StepTape::default()
        } else {
            steps.clone()
        },
        messages: (messages.iter().enumerate())
            .map(|(n, text)| chasm_model::ChildMessage {
                id: format!("m{n}"),
                at_ms: None,
                text: (*text).to_owned(),
            })
            .collect(),
    });
    // chasmd stands a task for the child while it works.
    if working {
        let mut task = chasm_model::TaskState::started(
            TaskId::detached("c2"),
            chasm_model::TaskKind::Subagent,
            "Parser Scout",
        );
        task.item = Some(launch.id.clone());
        task.backgrounded = true;
        task.progress.steps = Some(6);
        task.tape = steps;
        scene.live.tasks.push(task);
    }
    scene
}

/// Three background subagents at once: Sonnet working, Haiku needing
/// approval, and one whose model nobody named, working; the lead idle.
pub fn three() -> Scene {
    let agents = [
        (
            "a",
            "Implement redesigned question cards",
            Some("sonnet"),
            State::Working,
        ),
        (
            "b",
            "Audit tooltip hotkeys",
            Some("haiku"),
            State::NeedsApproval,
        ),
        ("c", "Profile the sidebar", None, State::Working),
    ];
    let mut live = claude_live();
    running(&mut live);
    let mut rows = vec![prompt()];
    for (ix, (n, title, model, state)) in agents.into_iter().enumerate() {
        let mut launch = launch(n, title, model, state);
        launch.at_ms += ix as i64;
        rows.push(row(1 + ix as u64, launch));
        let mut task = task(n, title, model, state);
        task.started_ms = task.started_ms.map(|ms| ms + ix as i64);
        live.tasks.push(task);
        if state == State::NeedsApproval {
            live.open_requests.push(approval(n));
        }
    }
    Scene { live, rows }
}

impl Scene {
    /// The same with the lead's turn running.
    pub fn lead_busy(mut self) -> Self {
        self.live.turn = TurnState::Running {
            turn: TurnId { run: RUN, n: 2 },
            cause: TurnCause::Prompt {
                action: None,
                message: None,
            },
            since_ms: STARTED_MS + 60_000,
            work: WorkClock::start(STARTED_MS + 60_000),
        };
        self
    }

    /// The same with its launch items on an older page, not loaded.
    pub fn launch_unloaded(mut self) -> Self {
        self.rows
            .retain(|r| !matches!(r.item.body, ItemBody::Subagent { .. }));
        self
    }

    /// The same once a later run began: its tasks are gone.
    pub fn next_run(mut self) -> Self {
        self.live.tasks.clear();
        self.live.open_requests.clear();
        self.live.run = RunState::Running { run: RunSeq(2) };
        self
    }

    /// The `Live` topic's snapshot of it.
    pub fn snapshot(&self) -> chasm_protocol::LiveSnapshot {
        chasm_protocol::LiveSnapshot {
            usage: None,
            pace: None,
            state: self.live.clone(),
            draft: chasm_protocol::Draft {
                attachments: Vec::new(),
                rev: chasm_protocol::DraftRev(1),
                text: String::new(),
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
            catalog: None,
            speed: Default::default(),
            secret: None,
            mcp: Vec::new(),
        }
    }

    /// Session `id`'s row in the `Index`, as chasmd would fill it.
    pub fn summary(&self, id: SessionId) -> SessionSummary {
        let busy = matches!(self.live.turn, TurnState::Running { .. });
        let waits = !self.live.open_requests.is_empty();
        SessionSummary {
            parent: None,
            role: Default::default(),
            run_of: None,
            profile: String::new(),
            harness: chasm_model::Harness::Claude,
            approvals: Default::default(),
            model: Some(LEAD_MODEL.into()),
            mode: None,
            effort: None,
            defaults: None,
            run_approvals: None,
            id,
            cwd: "/work".into(),
            project: None,
            worktree: None,
            title: Some("Native subagents".into()),
            status: match (waits, busy) {
                (true, _) => SessionStatus::Blocked {},
                (false, true) => SessionStatus::Working {},
                (false, false) => SessionStatus::Idle {},
            },
            clock: Some(match (waits, busy) {
                (true, busy) => TurnClock::Waiting {
                    since_ms: STARTED_MS + 100_000,
                    worked_ms: busy.then_some(40_000),
                },
                (false, true) => TurnClock::Working {
                    since_ms: STARTED_MS + 60_000,
                    prior_ms: 0,
                },
                (false, false) => TurnClock::Ended { worked_ms: 30_000 },
            }),
            effective_attention: None,
            disposition: None,
            usage_limit: None,
            unseen: false,
            completed: false,
            last_turn_failed: false,
            draft_preview: None,
            queued: 0,
            armed: None,
            unprompted: false,
            background: None,
            subagents: (self.live.live_subagents())
                .map(|t| SubagentSummary::of(t, &self.live))
                .collect(),
            open_request: None,
            open_request_ids: Vec::new(),
            stop: None,
            created_ms: 0,
            changed_ms: None,
            last_activity_ms: STARTED_MS,
        }
    }
}
