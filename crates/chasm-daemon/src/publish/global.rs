//! The global actor: owns the `Index` and `Workspace` topics, welcomes
//! connections and broadcasts connection-wide messages.
//!
//! Index rows are whole records, published only when they differ from what
//! was published last. Session rows combine the `sessions` table with the
//! [`SessionFacts`] each session actor reports when they change, including
//! coalesced activity; sessions without a running actor start from
//! their cache checkpoint. A discarded session's row is dropped on
//! [`GlobalMsg::Discarded`], which goes before the discarding action's
//! `Ack`.
//!
//! Attention edges compare each session's causes in force with those last
//! published, whenever its row is computed, and go out after the row
//! update: `AttentionCleared` for a cause that went, `AttentionRaised` for
//! one new since chasmd started that arose, in evidence time, after the
//! startup scan finished. What the scan, recovery replay, catching up or a
//! rebuilt cache finds arose before, so it seeds the baseline silently;
//! snapshots and reconnects carry no edges. The actor wakes when a cause
//! lapses, so a rate limit clears at its reset time.
//!
//! A snoozed or archived session's row shows no attention and raises no
//! edges: what it showed clears when it is set aside, and what comes into
//! force meanwhile is known, so waking or restoring raises nothing old.
//! A finish that is other agents' to act on ([`crate::finish`]) is no
//! cause at all. A side chat's row never shows attention, nor raises
//! edges.
//!
//! The actor ends a snooze ([`crate::disposition`]) at its deadline, also
//! one that passed while chasmd was down, and when a session actor reports
//! an urgent cause that wasn't open when it began, which is then raised.
//! Facts from a checkpoint short of its run's end, and those of a session
//! being caught up, wake nothing until recovery or catching up makes them
//! whole; what wakes a snooze then arose before chasmd started, and isn't
//! raised.
//!
//! Project rows come from the `projects` table and
//! their worktrees from git, read on the catalog thread, never here.
//!
//! The open terminals' rows are folded and published by `terminals`.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, LazyLock, Weak};
use std::time::{Duration, Instant};

use chasm_history::index::INDEX_FILE;
use chasm_model::{
    ActionId, AgentMode, ApprovalMode, Harness, InstanceId, LiveState, RunSeq, SessionId,
    TerminalId,
};
use chasm_protocol::layout::{WorkspaceSelection, WorktreeLayout};
use chasm_protocol::{
    AppConfig, AttentionReason, AutomationId, AutomationRow, AutomationRunRef, DaemonPhase,
    DaemonRow, DiffStat, HarnessRow, HarnessUsage, Key, Op, Preset, ProfileRow, ProjectIcon,
    ProjectId, ProjectImage, ProjectKind, ProjectRow, PullRequest, Row, RunStop, ServerMsg,
    SessionRole, SessionStatus, SessionSummary, StartDefaults, StartPick, SubId, TerminalRow,
    Topic, TopicSnapshot, WorktreeMergeRow, WorktreeOpRow, WorktreeRef, WorktreeRow,
};
use rusqlite::{Connection, OptionalExtension};

use self::agent_titles::AgentTitles;
use self::attention::Attention;
use self::terminals::Terminals;
use super::SessionFacts;
use super::out::{Conn, ConnId};
use crate::asks::Asks;
use crate::ctl::RunState;
use crate::outbox::IntentId;
use crate::projector::Projector;
use crate::source::parse_run;
use crate::{Shared, cache, disposition, now_ms, seal};

mod agent_titles;
mod attention;
mod browser;
mod db;
mod machines;
mod projects;
pub(crate) mod terminals;
mod workspace;

pub use self::db::projects;
use self::db::{
    Chosen, approvals, chosen, harnesses, pending_choices_sql, profiles, run_approvals,
    session_profile,
};
pub(crate) use self::db::{PROJECT_COLUMNS, last_harness, project_row};
pub use self::terminals::MetaInbox;
use self::workspace::WorkspaceState;

/// The longest wait for a wall-clock deadline, such as a snooze's end:
/// the monotonic clock waited on stops while the machine sleeps.
const WALL_CLOCK_WAIT: Duration = Duration::from_secs(30);

/// How long after a session's catching up failed it is tried again, the
/// first time; each further failure doubles it, up to [`CATCH_UP_RETRY_MAX`].
const CATCH_UP_RETRY: Duration = Duration::from_secs(2);
const CATCH_UP_RETRY_MAX: Duration = Duration::from_secs(300);

/// A worktree's diff stats and base, as read.
pub struct WorktreeDiffs {
    pub path: String,
    pub diff: Option<DiffStat>,
    pub uncommitted: Option<DiffStat>,
    pub commits: u64,
    pub committed_ms: Option<i64>,
    /// The commit they are of, if they could be read.
    pub head: Option<String>,
    pub base: Option<String>,
}

pub enum GlobalMsg {
    Ci,
    /// Queues `Welcome` with the current phase and starts broadcasting to
    /// `conn`; answers on `done` once queued.
    Welcome {
        conn: Arc<Conn>,
        protocol: u16,
        done: Sender<()>,
    },
    Closed(ConnId),
    /// Forward a private, transient request only to the channel's app;
    /// `reply` as for a [`Self::BrowserCall`].
    OpenBrowser {
        open: chasm_protocol::OpenBrowser,
        reply: Sender<Result<chasm_protocol::BrowserReply, String>>,
    },
    /// Forward an agent's browser call to the channel's app; `reply`
    /// gets the app's answer, or is dropped if the app or the `caller`
    /// goes first.
    BrowserCall {
        request: chasm_protocol::BrowserCall,
        caller: Arc<Conn>,
        reply: Sender<Result<chasm_protocol::BrowserReply, String>>,
    },
    /// The app's answer to browser call `call`, on connection `conn`.
    BrowserReply {
        conn: ConnId,
        call: u64,
        result: Result<chasm_protocol::BrowserReply, String>,
    },
    /// Forward a call on other machines to the channel's app; `reply` gets
    /// the answer, or is dropped if the app goes first.
    MachineCall {
        call: Box<chasm_protocol::MachineCall>,
        reply: Sender<machines::Answer>,
    },
    /// The answer of the app on `conn` to the call `id`.
    MachineReply {
        conn: ConnId,
        id: ActionId,
        result: machines::Answer,
    },
    /// Sends `msg` to every welcomed connection.
    Broadcast(ServerMsg),
    /// The settings changed: merge removal sees the open pull requests
    /// again.
    Rearm,
    /// A session was created, or its harness or approval mode changed.
    Session(SessionId),
    /// What its agent says it starts with may have changed: its row is
    /// built again.
    StartDefaults(SessionId),
    /// A project's stored row changed: its last harness.
    Projects,
    /// An automation or one of its runs changed.
    Automations,
    /// A project's worktrees couldn't be read.
    Unreadable(ProjectId),
    /// One project's stored row changed (e.g. its custom display name).
    RereadProject(ProjectId),
    /// The images found in a project's repository; `None` if it couldn't be
    /// searched, which leaves those known.
    Images {
        project: ProjectId,
        images: Option<Vec<ProjectImage>>,
    },
    /// What the daemon row reports of chasmd itself may have changed.
    Daemon,
    /// Whether each harness's agents can start may have changed: the
    /// daemon row is published as looked at again.
    Harnesses,
    /// An `Index` or `Workspace` subscription.
    Subscribe {
        conn: Arc<Conn>,
        sub: SubId,
        topic: Topic,
    },
    Unsubscribe {
        conn: ConnId,
        sub: SubId,
    },
    /// A session actor's view of its session changed.
    Facts {
        session: SessionId,
        facts: Box<SessionFacts>,
    },
    /// The session's queue or outbox may have moved, even with its facts
    /// unchanged.
    QueueMoved(SessionId),
    /// A project was loaded: its row and current worktrees, as of the
    /// catalog's load `generation`, which grows with each load.
    Project {
        row: ProjectRow,
        worktrees: Vec<WorktreeRow>,
        generation: u64,
    },
    /// A project's worktree diff stats and bases, by worktree path, read
    /// from the catalog's load `generation`.
    Diffs {
        project: ProjectId,
        generation: u64,
        diffs: Vec<WorktreeDiffs>,
    },
    /// Pull requests of a project's worktrees, by worktree path, for the
    /// branch it had when they were read.
    Prs {
        project: ProjectId,
        prs: Vec<(String, Option<String>, Option<PullRequest>)>,
    },
    /// What a project's row says of its repository on GitHub may have
    /// changed.
    Github(ProjectId),
    /// How a project's main checkout stands to its remote branch changed.
    Upstream(ProjectId),
    /// The issues recorded for a project's worktrees may have changed.
    IssueLinks(ProjectId),
    /// Reload every project's worktrees.
    Refresh,
    /// The profiles in config.yaml, or a project's profile, changed.
    Profiles,
    /// Reload the project at this root: its worktrees changed on disk.
    Reload(PathBuf),
    /// The engine reports facts: have actors decode the sessions whose
    /// checkpoint falls short of their current run's recorded end.
    CatchUp,
    /// A session's actor reported the facts it caught up to.
    CaughtUp(SessionId),
    /// A session couldn't be caught up: it is tried again later.
    CatchUpFailed(SessionId),
    /// The poller read `harness`'s plan usage for the account of `profile`,
    /// or `None` when the account is signed out and any cached reading should
    /// be cleared.
    PlanUsage {
        profile: String,
        harness: Harness,
        usage: Option<chasm_model::PlanUsage>,
    },
    /// The poller read who `profile` is signed in to `harness` as: `None`
    /// when no account is named.
    Account {
        profile: String,
        harness: Harness,
        account: Option<chasm_protocol::Account>,
    },
    /// The daemon phase may have changed, or chasmd is gone.
    Phase,
    /// Answers once every message sent before it is handled.
    Fence(Sender<()>),
    Panes(
        WorktreeRef,
        Sender<Result<Option<chasm_protocol::pane::Snapshot>, String>>,
    ),
    /// Answers who owns which process ([`crate::jobs`]).
    /// Answers with the jobs thread's current owners when they differ from
    /// `known_rev`, or `None` when unchanged so steady-state ticks avoid cloning.
    JobOwners {
        known_rev: Option<u64>,
        reply: Sender<Option<(u64, crate::jobs::Owners)>>,
    },
    RouteOwners(Sender<crate::jobs::Owners>),
    /// A stop of a run of the session was asked for, failed or completed
    /// ([`crate::stop`]).
    Stop(SessionId),
    /// The session's disposition changed other than by an action's `Ack`:
    /// a removal archived it.
    Disposition(SessionId),
    /// Records the directory run `run` of terminal `terminal` last
    /// reported, if it isn't recorded yet, without waiting out
    /// [`terminals::META_INTERVAL`]; answers whether nothing is left unrecorded. A
    /// run no longer current had it recorded when it stopped being.
    RecordCwd {
        terminal: TerminalId,
        run: RunSeq,
        done: Sender<bool>,
    },
    /// The stored UI state, a layout record or the config may have
    /// changed: the `Workspace` topic is read again. Changed rows go out as
    /// ops, a changed UI state or config as a further snapshot.
    Workspace,
    /// Queues an action's `Ack` behind every row update sent before it.
    Ack(Ack),
    /// A terminal was created, given a new run or closed: its row is read
    /// again from the `terminals` table.
    Terminal(TerminalId),
    /// Terminals may have been closed: rows of terminals no longer open
    /// are dropped.
    ClosedTerminals,
    /// Sessions may have been discarded ([`crate::discard`]): rows of
    /// sessions no longer stored are dropped.
    Discarded,
    /// A run's state changed. Only a terminal's current run matters.
    RunState {
        session: String,
        run: String,
        state: RunState,
        detail: String,
    },
    /// The [`MetaInbox`] has metadata of a PTY run.
    TerminalMeta {
        terminal: String,
        run: String,
    },
    /// A worktree operation's row changed, or with `None` is gone.
    WorktreeOp {
        id: ActionId,
        row: Option<Box<WorktreeOpRow>>,
    },
    /// A merge's row changed, or with `None` is gone.
    WorktreeMerge {
        id: ActionId,
        row: Option<Box<WorktreeMergeRow>>,
    },
}

/// An action's `Ack`, for the actors that publish what the action changed
/// to queue on `conn` after it. `done` is told once it is queued.
pub struct Ack {
    pub conn: Arc<Conn>,
    pub msg: ServerMsg,
    pub done: Sender<()>,
    /// The session whose disposition or name the action may have changed,
    /// to be read again first. Its session actor's facts went ahead of the
    /// `Ack`, so they are as new as those the action decided on.
    pub disposition: Option<SessionId>,
}

/// What the actor needs from the rest of chasmd.
pub struct Setup {
    pub shared: Weak<Shared>,
    pub db: Connection,
    pub cache_path: PathBuf,
    pub instance: InstanceId,
    pub store_id: String,
    pub projection_epoch: u64,
    pub catalog: Sender<super::catalog::Load>,
    pub meta: Arc<MetaInbox>,
    pub settings: Arc<crate::config::Settings>,
    /// Whether each profile's harnesses are signed in.
    pub logins: Arc<crate::signin::Logins>,
    /// This actor's own inbox, for what its poller reports.
    pub global: Sender<GlobalMsg>,
    /// What the inbox thread read of each project's repository.
    pub github: Arc<super::inbox::GithubState>,
    /// How each project's main checkout stands to its remote branch.
    pub upstream: Arc<super::upstream::UpstreamState>,
}

struct SessionEntry {
    harness: Harness,
    /// The profile whose session it is.
    profile: String,
    approvals: ApprovalMode,
    /// The model, mode and effort chosen for its next turns.
    chosen: Chosen,
    /// The mode its current run was launched with, if not `approvals`.
    run_approvals: Option<ApprovalMode>,
    cwd: String,
    /// The agent that started the session, if one did.
    parent: Option<SessionId>,
    role: SessionRole,
    /// The automation's run it is the chat of.
    run_of: Option<AutomationRunRef>,
    /// The request that run was last recorded as waiting on, once one was
    /// looked for.
    asked: Option<Option<String>>,
    /// `cwd` with symlinks resolved, as git reports worktree paths.
    real_cwd: PathBuf,
    created_ms: i64,
    facts: SessionFacts,
    disposition: disposition::Stored,
    /// A stop of one of its runs that hasn't completed.
    stop: Option<RunStop>,
    /// The effort it started with where nothing chose one, as last read
    /// for a session that ran: read again when the app opens it or its
    /// agent tells, not each time its row is built.
    start_effort: Option<Preset>,
    /// Last `facts.display_title()` indexed in `Actor::mentions_of`, so
    /// unchanged titles aren't re-parsed on every `summarize`.
    indexed_title: Option<String>,
}

/// The automation's run `session`, of `role`, is the chat of.
fn run_of(db: &Connection, session: &str, role: SessionRole) -> Option<AutomationRunRef> {
    if role != (SessionRole::AutomationRun {}) {
        return None;
    }
    crate::automation::run_of(db, session)
        .inspect_err(|e| eprintln!("chasmd: cannot read the run of session {session}: {e}"))
        .ok()?
}

/// Whether the user wrote in the chat of `run` since it ended.
fn replied_since(db: &Connection, run: &chasm_protocol::AutomationRunId) -> bool {
    crate::automation::replied_since(db, run).unwrap_or_else(|e| {
        eprintln!("chasmd: cannot tell if run {} was replied to: {e}", run.0);
        false
    })
}

/// `cwd` with symlinks resolved, if it is there. One on a drive that
/// doesn't answer stays as it is, which sessions' directories mostly are
/// resolved as.
fn resolved(cwd: &str) -> PathBuf {
    static ASKS: LazyLock<Asks<String, Option<PathBuf>>> = LazyLock::new(Asks::default);
    let of = cwd.to_owned();
    let until = Instant::now() + RESOLVE_WAIT;
    (ASKS.ask(cwd.to_owned(), until, move |_| {
        chasm_core::os::canonicalize(&of).ok()
    }))
    .flatten()
    .unwrap_or_else(|| PathBuf::from(cwd))
}

/// How long the actor, which every app waits on, waits for a session's
/// directory.
const RESOLVE_WAIT: Duration = Duration::from_millis(250);

impl SessionEntry {
    fn new(
        harness: Harness,
        cwd: String,
        created_ms: i64,
        facts: SessionFacts,
        disposition: disposition::Stored,
    ) -> Self {
        let real_cwd = resolved(&cwd);
        Self {
            harness,
            profile: String::new(),
            approvals: ApprovalMode::default(),
            chosen: Chosen::default(),
            run_approvals: None,
            cwd,
            parent: None,
            role: SessionRole::default(),
            run_of: None,
            asked: None,
            real_cwd,
            created_ms,
            facts,
            disposition,
            stop: None,
            start_effort: None,
            indexed_title: None,
        }
    }

    fn snooze(&self) -> Option<&disposition::Snooze> {
        self.disposition.snooze.as_ref()
    }
}

/// The Index topic's rows.
#[derive(Default)]
struct Index {
    phase: Option<DaemonPhase>,
    sessions: BTreeMap<SessionId, SessionSummary>,
    projects: BTreeMap<ProjectId, ProjectRow>,
    worktrees: BTreeMap<(ProjectId, String), WorktreeRow>,
    terminals: BTreeMap<TerminalId, TerminalRow>,
    worktree_ops: BTreeMap<ActionId, WorktreeOpRow>,
    merges: BTreeMap<ActionId, WorktreeMergeRow>,
    automations: BTreeMap<AutomationId, AutomationRow>,
    usage: Vec<HarnessUsage>,
    /// Why the last agent started without chasm's plugin, as published.
    plugin_problem: Option<String>,
    /// Whether the disk is full, as published.
    disk_full: bool,
    /// The profiles config.yaml sets, whose rows are shown; the rows of
    /// others are kept but not published.
    known: BTreeSet<String>,
    /// The config in force, for the profiles and harnesses it sets.
    settings: Arc<crate::config::Settings>,
    /// Whether each profile's harnesses are signed in.
    logins: Arc<crate::signin::Logins>,
}

impl Index {
    fn daemon(&self) -> Option<DaemonRow> {
        let config = self.settings.config();
        Some(DaemonRow {
            phase: self.phase.clone()?,
            harnesses: harnesses(&config, &self.logins),
            usage: self.usage.clone(),
            plugin_problem: self.plugin_problem.clone(),
            disk_full: self.disk_full,
            profiles: profiles(&config, &self.logins),
        })
    }

    /// Whether project `id`'s rows are published: no profile is chosen
    /// for it yet, or config.yaml sets the one that is.
    fn project_shown(&self, id: &ProjectId) -> bool {
        (self.projects.get(id))
            .is_none_or(|p| (p.profile.as_ref()).is_none_or(|id| self.known.contains(id)))
    }

    /// `row` as published, or the key to remove for one that isn't: the
    /// rows of a profile config.yaml doesn't set, and their links to
    /// them, are left out.
    fn shown(&self, row: Row) -> Result<Row, Key> {
        match row {
            Row::WorktreeMerge(m) if !self.project_shown(&m.worktree.project) => {
                Err(Key::WorktreeMerge { id: m.id })
            }
            Row::Automation(a) if !self.project_shown(&a.project) => {
                Err(Key::Automation { id: a.id })
            }
            Row::Project(p) if !self.project_shown(&p.id) => Err(Key::Project { id: p.id }),
            Row::Worktree(w) if !self.project_shown(&w.project) => Err(Key::Worktree {
                project: w.project,
                path: w.path,
            }),
            Row::Session(s) if !self.known.contains(&s.profile) => Err(Key::Session { id: s.id }),
            Row::Session(mut s) => {
                if s.project.as_ref().is_some_and(|p| !self.project_shown(p)) {
                    s.project = None;
                    s.worktree = None;
                }
                Ok(Row::Session(s))
            }
            row => Ok(row),
        }
    }

    /// `op` as published ([`Self::shown`]).
    fn op(&self, op: Op) -> Op {
        match op {
            Op::Upsert(row) => match self.shown(*row) {
                Ok(row) => Op::Upsert(Box::new(row)),
                Err(key) => Op::Remove(key),
            },
            op => op,
        }
    }

    fn snapshot(&self) -> TopicSnapshot {
        let mut rows = Vec::new();
        rows.extend(self.daemon().map(Row::Daemon));
        let shown = |row| self.shown(row).ok();
        rows.extend(
            self.projects
                .values()
                .cloned()
                .map(Row::Project)
                .filter_map(shown),
        );
        rows.extend(
            self.worktrees
                .values()
                .cloned()
                .map(Row::Worktree)
                .filter_map(shown),
        );
        rows.extend(
            self.sessions
                .values()
                .cloned()
                .map(Row::Session)
                .filter_map(shown),
        );
        rows.extend(self.terminals.values().cloned().map(Row::Terminal));
        rows.extend(
            self.merges
                .values()
                .cloned()
                .map(Row::WorktreeMerge)
                .filter_map(shown),
        );
        rows.extend(
            self.worktree_ops
                .values()
                .cloned()
                .map(|o| Row::WorktreeOp(Box::new(o))),
        );
        rows.extend(
            self.automations
                .values()
                .cloned()
                .map(|row| Row::Automation(Box::new(row)))
                .filter_map(shown),
        );
        TopicSnapshot::Index { rows }
    }
}

struct Actor {
    setup: Setup,
    welcomed: HashMap<ConnId, Arc<Conn>>,
    subs: Vec<(Arc<Conn>, SubId)>,
    /// `Workspace` subscriptions.
    workspace: Vec<(Arc<Conn>, SubId)>,
    /// Browser calls the app hasn't answered, by call.
    browser_calls: HashMap<u64, browser::Asked>,
    /// Calls on other machines: the connection of the app that was asked, and
    /// who waits.
    machine_calls: HashMap<ActionId, (ConnId, Sender<machines::Answer>)>,
    next_browser_call: u64,
    sessions: BTreeMap<SessionId, SessionEntry>,
    /// Working directories handed to the catalog.
    cataloged: HashSet<String>,
    /// Open terminals, as folded; their rows in `index` are as published.
    terminals: Terminals,
    index: Index,
    /// The `Workspace` topic as published.
    published: WorkspaceState,
    /// Sessions loaded from a checkpoint short of their run's end, until
    /// [`GlobalMsg::CatchUp`].
    stale: Vec<SessionId>,
    /// Sessions whose catching up failed: when each is tried again, while
    /// it waits to be, and how long it waits after its next failure.
    catch_up_retry: HashMap<SessionId, (Option<Instant>, Duration)>,
    /// The sessions whose published row says they work.
    working: HashSet<SessionId>,
    /// Sessions whose title mentions one whose title changed or that is
    /// gone, to publish again with the next ops.
    mentioning: BTreeSet<SessionId>,
    /// Reverse index of session mentions in own titles: session -> targets
    /// mentioned, and target -> sessions mentioning it.
    mentions_of: HashMap<SessionId, Vec<SessionId>>,
    mentioned_by: HashMap<SessionId, HashSet<SessionId>>,
    /// Path-based index of worktrees for O(depth) `worktree_of` lookups.
    worktree_index: projects::WorktreeIndex,
    /// When the keep-awake assertion is looked at again, while it is
    /// wanted.
    awake_check: Option<Instant>,
    /// Each project's latest catalog load generation, whose worktree rows
    /// are published.
    generations: HashMap<ProjectId, u64>,
    /// The commit each worktree's diff stats were last read of.
    stat_heads: HashMap<(ProjectId, String), String>,
    /// Each project's kind and profile, as its sessions were last placed
    /// by.
    listed: HashMap<ProjectId, (ProjectKind, Option<String>)>,
    /// The sessions' attention edges, lapses and snooze wakes.
    attention: Attention,
    /// Reads Claude's plan usage from Anthropic.
    usage_poll: Sender<crate::claude_usage::Poll>,
    /// Reads Antigravity's plan usage from `agy`.
    agy_usage_poll: Sender<crate::agy_usage::Poll>,
    /// The newest usage the poller read, by profile and harness.
    polled: BTreeMap<(String, Harness), chasm_model::PlanUsage>,
    /// Who each profile is signed in to each harness as, where known.
    accounts: BTreeMap<(String, Harness), chasm_protocol::Account>,
}

/// The ID of the cause that says `facts`' session ended a turn signed out.
fn signed_out_cause(facts: &SessionFacts) -> Option<&str> {
    (facts.causes.iter())
        .find(|c| matches!(c.attention.reason, AttentionReason::SignedOut {}))
        .map(|c| c.attention.cause_id.as_str())
}

pub fn run(setup: Setup, rx: Receiver<GlobalMsg>) {
    let settings = setup.settings.clone();
    let logins = setup.logins.clone();
    let global = setup.global.clone();
    let mut actor = Actor {
        setup,
        welcomed: HashMap::new(),
        subs: Vec::new(),
        workspace: Vec::new(),
        browser_calls: HashMap::new(),
        machine_calls: HashMap::new(),
        next_browser_call: 0,
        sessions: BTreeMap::new(),
        cataloged: HashSet::new(),
        terminals: Terminals::default(),
        index: Index {
            settings,
            logins,
            ..Index::default()
        },
        published: WorkspaceState::default(),
        stale: Vec::new(),
        mentioning: BTreeSet::new(),
        mentions_of: HashMap::new(),
        mentioned_by: HashMap::new(),
        worktree_index: projects::WorktreeIndex::default(),
        catch_up_retry: HashMap::new(),
        working: HashSet::new(),
        awake_check: None,
        generations: HashMap::new(),
        stat_heads: HashMap::new(),
        listed: HashMap::new(),
        attention: Attention::default(),
        usage_poll: crate::claude_usage::spawn(global.clone()),
        agy_usage_poll: crate::agy_usage::spawn(global),
        polled: BTreeMap::new(),
        accounts: BTreeMap::new(),
    };
    actor.index.phase = Some(actor.phase());
    actor.load();
    actor.reload_workspace();
    actor.keep_awake();
    loop {
        let next = actor.next_deadline();
        let msg = match next {
            Some(at) => match rx.recv_timeout(at.saturating_duration_since(Instant::now())) {
                Ok(msg) => Some(msg),
                Err(RecvTimeoutError::Timeout) => None,
                Err(RecvTimeoutError::Disconnected) => return,
            },
            None => match rx.recv() {
                Ok(msg) => Some(msg),
                Err(_) => return,
            },
        };
        if let Some(msg) = msg {
            actor.handle(msg);
        }
        if actor.setup.shared.strong_count() == 0 {
            return;
        }
        actor.flush_terminals();
        actor.lapse_attention();
        actor.retry_catch_up();
        actor.update_phase();
        actor.keep_awake();
    }
}

impl Actor {
    /// When the actor next has something to do unasked: a terminal change
    /// to flush, a cause that lapses, a session to catch up again or the
    /// keep-awake assertion to look at.
    fn next_deadline(&self) -> Option<Instant> {
        let lapse = self.attention.next_lapse().map(|at| {
            let left = u64::try_from(at.saturating_sub(now_ms())).unwrap_or(0);
            Instant::now() + Duration::from_millis(left).min(WALL_CLOCK_WAIT)
        });
        let retry = self.catch_up_retry.values().filter_map(|(at, _)| *at);
        [self.terminals.next_flush(), lapse, self.awake_check]
            .into_iter()
            .flatten()
            .chain(retry)
            .min()
    }

    /// Holds the machine awake while a session works, as `power.keep_awake`
    /// says ([`crate::power`]), and looks at it again in a while if so, in
    /// case its holder exited on its own.
    fn keep_awake(&mut self) {
        let Some(shared) = self.setup.shared.upgrade() else {
            return;
        };
        let setting = shared.settings.config().power.keep_awake;
        let want = crate::power::wanted(setting, !self.working.is_empty());
        shared.awake.set(want);
        self.awake_check = want.then(|| Instant::now() + crate::power::CHECK);
    }

    /// Has the pollers read the usage of the active profile's accounts.
    fn point_usage_poll(&mut self) {
        let id = self.published.profile.clone();
        let config = self.setup.settings.config();
        if let Ok(profile) = crate::profile::Profile::resolve(&config, &id) {
            let claude_dir = profile.claude_dir();
            let _ = (self.usage_poll).send(crate::claude_usage::Poll::Profile {
                id: id.clone(),
                claude_dir,
                config_file: crate::account::claude_config_file(&profile.harness_env()),
            });
            self.read_codex_account(&profile);
            let agy_env = profile
                .unavailable(Harness::Agy)
                .is_none()
                .then(|| {
                    crate::launch::child_env(
                        &profile,
                        None,
                        std::env::vars_os(),
                        crate::harness::agy::inherits,
                    )
                    .ok()
                })
                .flatten();
            let kept = if agy_env.is_some() {
                super::usage::read(&self.setup.db, &id, Harness::Agy)
            } else {
                self.drop_polled(id.clone(), Harness::Agy);
                None
            };
            let _ = (self.agy_usage_poll).send(crate::agy_usage::Poll::Profile {
                id,
                env: agy_env,
                kept,
            });
        }
    }

    /// Forgets the usage a poller read for `harness` in `profile`, the
    /// stored reading too.
    fn drop_polled(&mut self, profile: String, harness: Harness) {
        if let Err(e) = super::usage::delete(&self.setup.db, &profile, harness) {
            eprintln!("chasmd: cannot delete the stored plan usage: {e}");
        }
        if self.polled.remove(&(profile, harness)).is_some() {
            self.update_usage();
        }
    }

    /// Reads who the active profile is signed in to Codex as; Codex has
    /// no poller of its own, and its login file is small.
    fn refresh_codex_account(&mut self) {
        let config = self.setup.settings.config();
        if let Ok(profile) = crate::profile::Profile::resolve(&config, &self.published.profile) {
            self.read_codex_account(&profile);
        }
    }

    fn read_codex_account(&mut self, profile: &crate::profile::Profile) {
        let account = (profile.unavailable(Harness::Codex).is_none())
            .then(|| crate::account::codex(&profile.harness_env()))
            .flatten();
        self.set_account(self.published.profile.clone(), Harness::Codex, account);
    }

    fn set_account(
        &mut self,
        profile: String,
        harness: Harness,
        account: Option<chasm_protocol::Account>,
    ) {
        let key = (profile, harness);
        let changed = match account {
            Some(account) => self.accounts.insert(key, account.clone()) != Some(account),
            None => self.accounts.remove(&key).is_some(),
        };
        if changed {
            self.update_usage();
        }
    }

    /// Order-independent fingerprint of the fields [`GlobalMsg::JobOwners`]
    /// exposes, computed without heap allocations.
    fn job_owners_fingerprint(&self) -> u64 {
        use std::collections::hash_map::DefaultHasher;
        use std::hash::{Hash, Hasher};

        let hash_one = |f: &dyn Fn(&mut DefaultHasher)| -> u64 {
            let mut h = DefaultHasher::new();
            f(&mut h);
            h.finish()
        };
        let mut sessions_xor = 0u64;
        for (id, e) in &self.sessions {
            sessions_xor ^= hash_one(&|h| {
                id.hash(h);
                e.real_cwd.hash(h);
                e.facts.turn_since_ms.hash(h);
                e.harness.hash(h);
            });
        }
        let mut terminals_xor = 0u64;
        for t in self.index.terminals.values() {
            terminals_xor ^= hash_one(&|h| {
                t.id.hash(h);
                t.worktree.hash(h);
            });
        }
        let mut projects_xor = 0u64;
        for p in self.index.projects.values() {
            projects_xor ^= hash_one(&|h| {
                p.id.hash(h);
                p.name.hash(h);
                p.kind.hash(h);
            });
        }
        let mut worktrees_xor = 0u64;
        for w in self.index.worktrees.values() {
            worktrees_xor ^= hash_one(&|h| {
                w.project.hash(h);
                w.path.hash(h);
                w.prunable.hash(h);
            });
        }
        let mut h = DefaultHasher::new();
        self.sessions.len().hash(&mut h);
        sessions_xor.hash(&mut h);
        self.index.terminals.len().hash(&mut h);
        terminals_xor.hash(&mut h);
        self.index.projects.len().hash(&mut h);
        projects_xor.hash(&mut h);
        self.index.worktrees.len().hash(&mut h);
        worktrees_xor.hash(&mut h);
        h.finish()
    }

    fn route_owners(&self) -> crate::jobs::Owners {
        crate::jobs::Owners {
            projects: self
                .index
                .projects
                .values()
                .map(|p| (p.id.clone(), p.name.clone()))
                .collect(),
            prunable: self
                .index
                .worktrees
                .values()
                .filter(|w| w.prunable)
                .map(|w| w.path.clone())
                .collect(),
            // Not a folder project's: every process in `~` isn't
            // Home's, and no removed worktree is beside one.
            worktrees: self
                .index
                .worktrees
                .values()
                .filter(|w| {
                    self.index
                        .projects
                        .get(&w.project)
                        .is_some_and(|p| p.kind.is_git())
                })
                .map(|w| WorktreeRef {
                    project: w.project.clone(),
                    path: w.path.clone(),
                })
                .collect(),
            ..Default::default()
        }
    }

    fn phase(&self) -> DaemonPhase {
        self.setup
            .shared
            .upgrade()
            .map_or(DaemonPhase::ShuttingDown {}, |shared| shared.daemon_phase())
    }

    /// Reads every session and project chasmd knows, and asks the catalog
    /// for their worktrees.
    fn load(&mut self) {
        self.index.known = crate::ownership::known(&self.setup.settings.config());
        if let Err(e) = self.load_sessions() {
            eprintln!("chasmd: cannot list sessions for the index: {e}");
        }
        match projects(&self.setup.db) {
            Ok(rows) => {
                for mut row in rows {
                    self.set_github(&mut row);
                    row.worktrees_unread = true;
                    // A folder project's are never looked for.
                    row.images_unread = row.kind.is_git();
                    let (id, root) = (row.id.clone(), row.root.clone());
                    self.index.projects.insert(row.id.clone(), row);
                    // A registered project is read whatever else is listed;
                    // by its id, as each profile's Home is at the same path.
                    self.cataloged.insert(root.clone());
                    let _ = (self.setup.catalog).send(super::catalog::Load::project(id, root));
                }
            }
            Err(e) => eprintln!("chasmd: cannot list projects: {e}"),
        }
        match crate::worktree::rows(&self.setup.db) {
            Ok(rows) => self.index.worktree_ops = rows.into_iter().map(|r| (r.id, r)).collect(),
            Err(e) => eprintln!("chasmd: cannot list worktree operations: {e}"),
        }
        let _ = self.reread_automations();
        self.terminals
            .load(&self.setup.db, &mut self.index.terminals);
        let cwds: Vec<String> = self.sessions.values().map(|s| s.cwd.clone()).collect();
        for cwd in cwds {
            self.catalog(&cwd);
        }
        let ids: Vec<SessionId> = self.sessions.keys().copied().collect();
        for id in ids {
            self.summarize(id);
        }
        self.update_usage();
    }

    /// Reads every stored session, in one transaction, each table at once.
    fn load_sessions(&mut self) -> rusqlite::Result<()> {
        let cache = cache::open_reader(&self.setup.cache_path)?;
        let db = self.setup.db.unchecked_transaction()?;
        let mut controls = crate::command::index_controls(&db)
            .inspect_err(|e| eprintln!("chasmd: cannot read the sessions' composers: {e}"))
            .ok();
        let mut dispositions = disposition::all(&db)?;
        // Few sessions have a stop that hasn't completed.
        let stopping: HashSet<String> = db
            .prepare("SELECT session_id FROM stop_intents WHERE completed_ms IS NULL")?
            .query_map([], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        let mut stmt = db.prepare(&format!(
            "SELECT session_id, cwd, current_run, created_at, harness, ask_approvals, model, \
                 run_ask_approvals, profile_id, parent_session, {}, side_chat_of, \
                 automation_run \
             FROM sessions ORDER BY session_id",
            pending_choices_sql()
        ))?;
        let rows = stmt.query_map([], |r| {
            Ok((
                (
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, Option<String>>(2)?,
                    r.get::<_, i64>(3)?,
                    crate::harness::column(r, 4)?,
                ),
                (
                    approvals(r, 5)?,
                    chosen(r, 6, 10, 11)?,
                    run_approvals(r, 5, 7)?,
                    r.get::<_, String>(8)?,
                    r.get::<_, Option<String>>(9)?,
                    crate::role::of_row(r, 12)?,
                ),
            ))
        })?;
        let config = self.setup.settings.config();
        let mut agent_titles =
            AgentTitles::new(self.setup.cache_path.with_file_name(INDEX_FILE), &config);
        for row in rows {
            let (
                (id, cwd, run, created_ms, harness),
                (approvals, chosen, run_approvals, profile, parent, role),
            ) = row?;
            let Ok(session) = id.parse::<SessionId>() else {
                continue;
            };
            // Facts of a run that is over, read to its end, are whole.
            let mut whole = true;
            let mut finish_due = None;
            let (mut live, last_activity_ms, state_ms) = match run {
                Some(run) => {
                    let (live, stale, (last_activity_ms, state_ms), due) =
                        cold_live(&db, &cache, session, harness, &run);
                    finish_due = due;
                    if stale {
                        self.stale.push(session);
                    }
                    whole = !stale && matches!(live.run, chasm_model::RunState::Ended { .. });
                    (live, last_activity_ms, state_ms)
                }
                None => (LiveState::default(), 0, None),
            };
            if let Some(provider) = &live.provider_session {
                live.title = agent_titles.get(harness, &profile, provider);
            }
            let facts = SessionFacts {
                state_ms,
                ..SessionFacts::from_live(&session, &live, created_ms.max(last_activity_ms))
            };
            let control = match controls.as_mut().and_then(|c| c.remove(&id)) {
                Some(control) => Ok(control),
                None => crate::command::control(&db, &id),
            };
            let facts = match control {
                Ok(control) => {
                    let control = crate::command::Control {
                        finish_due,
                        ..control
                    };
                    facts.with_control(&session, &live, &control)
                }
                Err(e) => {
                    eprintln!("chasmd: session {id}: {e}");
                    facts
                }
            };
            let disposition = dispositions.remove(&id).unwrap_or_default();
            let mut entry = SessionEntry::new(harness, cwd, created_ms, facts, disposition);
            entry.profile = profile;
            entry.parent = parent.and_then(|p| p.parse().ok());
            entry.role = role;
            entry.run_of = run_of(&db, &id, role);
            entry.approvals = approvals;
            entry.chosen = chosen;
            entry.run_approvals = run_approvals;
            if stopping.contains(&id) {
                entry.stop = crate::stop::pending(&db, &id)?;
            }
            self.attention.loaded(session, whole);
            let own_title = entry.facts.display_title();
            entry.indexed_title.clone_from(&own_title);
            self.sessions.insert(session, entry);
        }
        drop(stmt);
        db.finish()?;
        let loaded_titles: Vec<(SessionId, Option<String>)> = self
            .sessions
            .iter()
            .map(|(id, e)| (*id, e.indexed_title.clone()))
            .collect();
        for (session, title) in loaded_titles {
            self.update_mentions(session, title.as_deref());
        }
        Ok(())
    }

    fn handle(&mut self, msg: GlobalMsg) {
        match msg {
            GlobalMsg::Welcome {
                conn,
                protocol,
                done,
            } => {
                let phase = self.phase();
                conn.push_global(ServerMsg::Welcome {
                    protocol,
                    instance: self.setup.instance,
                    build_id: chasm_build::BUILD_ID.to_owned(),
                    build_seq: chasm_build::BUILD_SEQ,
                    projection_epoch: self.setup.projection_epoch,
                    phase,
                    store_id: self.setup.store_id.clone(),
                });
                self.welcomed.insert(conn.id, conn);
                let _ = done.send(());
            }
            GlobalMsg::OpenBrowser { mut open, reply } => {
                self.ask_app(open.session, None, reply, |call| {
                    open.call = Some(call);
                    ServerMsg::OpenBrowser(open)
                });
            }
            GlobalMsg::BrowserCall {
                request,
                caller,
                reply,
            } => {
                let session = request.session;
                self.ask_app(session, Some(&caller), reply, |call| {
                    ServerMsg::BrowserCall { call, request }
                });
            }
            GlobalMsg::BrowserReply { conn, call, result } => self.app_answered(conn, call, result),
            GlobalMsg::MachineCall { call, reply } => self.call_machines(call, reply),
            GlobalMsg::MachineReply { conn, id, result } => {
                self.machines_answered(conn, id, result)
            }
            GlobalMsg::Broadcast(msg) => self.broadcast(msg),
            GlobalMsg::Rearm => self.rearm(),
            GlobalMsg::Closed(id) => {
                self.welcomed.remove(&id);
                self.end_browser_calls(id);
                self.machine_calls.retain(|_, (app, _)| *app != id);
                self.subs.retain(|(conn, _)| conn.id != id);
                self.workspace.retain(|(conn, _)| conn.id != id);
            }
            GlobalMsg::Subscribe { conn, sub, topic } => match topic {
                Topic::Index {} => {
                    if conn.subscribe(sub, self.index.snapshot()) {
                        self.subs.push((conn, sub));
                    }
                }
                Topic::Workspace {} => {
                    if conn.subscribe(sub, self.published.snapshot()) {
                        self.workspace.push((conn, sub));
                    }
                }
                _ => unreachable!("session topics go to their session"),
            },
            GlobalMsg::Workspace => self.reload_workspace(),
            GlobalMsg::Unsubscribe { conn, sub } => {
                self.workspace.retain(|(c, s)| !(c.id == conn && *s == sub));
                if let Some(ix) = self
                    .subs
                    .iter()
                    .position(|(c, s)| c.id == conn && *s == sub)
                {
                    let (conn, _) = self.subs.remove(ix);
                    conn.unsubscribe(sub);
                } else if let Some(conn) = self.welcomed.get(&conn) {
                    conn.unsubscribe(sub);
                }
            }
            GlobalMsg::Session(session) => {
                if let Some(entry) = self.sessions.get_mut(&session) {
                    let row = self
                        .setup
                        .db
                        .query_row(
                            &format!(
                                "SELECT harness, ask_approvals, model, run_ask_approvals, {}, \
                                 cwd FROM sessions WHERE session_id = ?1",
                                pending_choices_sql()
                            ),
                            [session.to_string()],
                            |r| {
                                Ok((
                                    crate::harness::column(r, 0)?,
                                    approvals(r, 1)?,
                                    chosen(r, 2, 4, 5)?,
                                    run_approvals(r, 1, 3)?,
                                    r.get::<_, String>("cwd")?,
                                ))
                            },
                        )
                        .optional();
                    let current = (
                        entry.harness,
                        entry.approvals,
                        entry.chosen.clone(),
                        entry.run_approvals,
                        entry.cwd.clone(),
                    );
                    match row {
                        Ok(Some(choice)) if choice != current => {
                            (
                                entry.harness,
                                entry.approvals,
                                entry.chosen,
                                entry.run_approvals,
                                entry.cwd,
                            ) = choice;
                            let moved = entry.cwd != current.4;
                            if moved {
                                entry.real_cwd = resolved(&entry.cwd);
                                let cwd = entry.cwd.clone();
                                self.catalog(&cwd);
                            }
                            // The effort it starts with goes with its model.
                            let entry = &self.sessions[&session];
                            if entry.chosen.model != current.2.model
                                && !matches!(entry.facts.status, SessionStatus::New {})
                            {
                                let effort = self.start_defaults(session).and_then(|d| d.effort);
                                let entry = self.sessions.get_mut(&session).expect("tracked");
                                entry.start_effort = effort;
                            }
                            self.publish_session(session);
                        }
                        Ok(_) => {}
                        Err(e) => eprintln!("chasmd: cannot read session {session}: {e}"),
                    }
                } else {
                    // A session can be created with a queued prompt.
                    let live = LiveState::default();
                    let mut facts = SessionFacts::from_live(&session, &live, 0);
                    match crate::command::control(&self.setup.db, &session.to_string()) {
                        Ok(control) => facts = facts.with_control(&session, &live, &control),
                        Err(e) => eprintln!("chasmd: session {session}: {e}"),
                    }
                    if self.adopt(session, facts) {
                        self.publish_session(session);
                    }
                }
            }
            GlobalMsg::QueueMoved(session) => {
                if let Some(shared) = self.setup.shared.upgrade() {
                    shared.reviews().tell(crate::review::Msg::Session(session));
                }
            }
            GlobalMsg::Facts { session, facts } => {
                let mut facts = *facts;
                match self.sessions.get_mut(&session) {
                    Some(entry) => {
                        // Keep activity monotonic across actor loads and replays.
                        facts.last_activity_ms =
                            facts.last_activity_ms.max(entry.facts.last_activity_ms);
                        facts.state_ms = facts.state_ms.max(entry.facts.state_ms);
                        // Nor does a title the actor couldn't read yet go.
                        if facts.title.is_none() {
                            facts.title.clone_from(&entry.facts.title);
                        }
                        // Even unchanged, they are whole now, which may
                        // wake its snooze, or tell what a run asks.
                        self.attention.reported(session);
                        let unasked = entry.run_of.is_some() && entry.asked.is_none();
                        if entry.facts == facts && entry.snooze().is_none() && !unasked {
                            return;
                        }
                        let usage = entry.facts.plan_usage != facts.plan_usage;
                        if usage
                            && let Some(plan) = &facts.plan_usage
                            && let Some(shared) = self.setup.shared.upgrade()
                        {
                            shared.usage.limits(&entry.profile, entry.harness, plan);
                        }
                        let agy_turn_ended = entry.harness == Harness::Agy
                            && entry.facts.turn_since_ms.is_some()
                            && facts.turn_since_ms.is_none();
                        let signed_out = (signed_out_cause(&facts))
                            .is_some_and(|id| signed_out_cause(&entry.facts) != Some(id))
                            .then(|| (entry.profile.clone(), entry.harness));
                        let worked = (facts.worked.is_some() && facts.worked != entry.facts.worked)
                            .then(|| (entry.profile.clone(), entry.harness));
                        entry.facts = facts;
                        if usage {
                            // A turn reported: Claude's own figure has
                            // likely moved too.
                            let _ = self.usage_poll.send(crate::claude_usage::Poll::Now);
                            if entry.harness == Harness::Codex {
                                // Codex has no poller to notice a new login.
                                self.refresh_codex_account();
                            }
                            self.update_usage();
                        }
                        if agy_turn_ended {
                            // An agy turn ended: its quota has likely moved.
                            let _ = self.agy_usage_poll.send(crate::agy_usage::Poll::Now);
                        }
                        if let Some((profile, harness)) = signed_out {
                            // A turn ended for want of a login: what was
                            // known of it is stale, so it is checked again.
                            self.index.logins.forget(&profile, harness);
                            self.push_daemon();
                        }
                        if let Some((profile, harness)) = worked
                            && self.index.logins.worked(&profile, harness)
                        {
                            self.push_daemon();
                        }
                    }
                    None => {
                        if !self.adopt(session, facts) {
                            return;
                        }
                        self.attention.reported(session);
                        self.update_usage();
                    }
                }
                self.publish_session(session);
            }
            GlobalMsg::Project {
                row,
                worktrees,
                generation,
            } => {
                self.generations.insert(row.id.clone(), generation);
                self.project(row, worktrees);
            }
            GlobalMsg::Unreadable(id) => self.unreadable(&id),
            GlobalMsg::Profiles => self.reprofile(),
            GlobalMsg::Harnesses => self.push_daemon(),
            GlobalMsg::Daemon => {
                let shared = self.setup.shared.upgrade();
                let problem = (shared.as_ref()).and_then(|s| s.engine().plugins().problem());
                let full =
                    shared.is_some_and(|s| s.disk_full.load(std::sync::atomic::Ordering::Relaxed));
                if problem != self.index.plugin_problem || full != self.index.disk_full {
                    self.index.plugin_problem = problem;
                    self.index.disk_full = full;
                    self.push_daemon();
                }
            }
            GlobalMsg::Projects => match projects(&self.setup.db) {
                Ok(rows) => {
                    let ops = (rows.into_iter())
                        .filter_map(|row| self.reread_project(row))
                        .flatten()
                        .collect();
                    self.push(ops);
                }
                Err(e) => eprintln!("chasmd: cannot read projects: {e}"),
            },
            GlobalMsg::Automations => {
                let mut ops = self.reread_automations();
                // A run that is over no longer waits for its usage limit.
                let limited: Vec<SessionId> = (self.sessions.iter())
                    .filter(|(_, entry)| entry.facts.any_time)
                    .map(|(id, _)| *id)
                    .collect();
                ops.extend(limited.into_iter().filter_map(|id| self.summarize(id)));
                self.push(ops);
            }
            GlobalMsg::RereadProject(id) => match self::db::project_by_id(&self.setup.db, &id) {
                Ok(Some(row)) => {
                    if let Some(ops) = self.reread_project(row) {
                        self.push(ops);
                    }
                }
                Ok(None) => {}
                Err(e) => eprintln!("chasmd: cannot read project {}: {e}", id.0),
            },
            GlobalMsg::Images { project, images } => self.images(&project, images),
            GlobalMsg::Diffs {
                project,
                generation,
                diffs,
            } => {
                // Diffs arrive in FIFO generation order from `spawn_diffs`.
                // A newer `Project` load can overtake an in-flight diff read
                // for unchanged worktrees that `queue()` won't re-diff; accept
                // entries from an older generation only when their `head` still
                // matches the published worktree row.
                if self.generations.get(&project) == Some(&generation) {
                    self.diffs(project, diffs);
                } else {
                    let matching: Vec<WorktreeDiffs> = diffs
                        .into_iter()
                        .filter(|d| {
                            d.head.is_some()
                                && self
                                    .index
                                    .worktrees
                                    .get(&(project.clone(), d.path.clone()))
                                    .is_some_and(|w| w.head == d.head)
                        })
                        .collect();
                    if !matching.is_empty() {
                        self.diffs(project, matching);
                    }
                }
            }
            GlobalMsg::Ci => {
                let mut ops = Vec::new();
                for w in self.index.worktrees.values_mut() {
                    if let Some(pr) = &mut w.pr {
                        let watch = crate::ci::watcher(&self.setup.db, &pr.url);
                        if pr.watch != watch {
                            pr.watch = watch;
                            ops.push(Op::Upsert(Box::new(Row::Worktree(w.clone()))));
                        }
                    }
                }
                self.push(ops);
            }
            GlobalMsg::Prs { project, prs } => self.prs(project, prs),
            GlobalMsg::Github(project) => self.github(&project),
            GlobalMsg::Upstream(project) => self.upstream(&project),
            GlobalMsg::IssueLinks(project) => self.issue_links(&project),
            GlobalMsg::Refresh => {
                self.republish_new_sessions();
                let projects: Vec<(ProjectId, String)> = (self.index.projects.values())
                    .map(|p| (p.id.clone(), p.root.clone()))
                    .collect();
                for (id, root) in projects {
                    let _ = (self.setup.catalog).send(super::catalog::Load::project(id, root));
                }
            }
            GlobalMsg::Reload(root) => {
                let _ = self.setup.catalog.send(super::catalog::Load::path(root));
            }
            GlobalMsg::PlanUsage {
                profile,
                harness,
                usage,
            } => {
                let Some(usage) = usage else {
                    self.drop_polled(profile, harness);
                    return;
                };
                let config = self.setup.settings.config();
                if harness == Harness::Agy
                    && crate::profile::Profile::resolve(&config, &profile)
                        .is_ok_and(|p| p.unavailable(Harness::Agy).is_some())
                {
                    return;
                }
                let key = (profile, harness);
                if self.polled.get(&key) == Some(&usage) {
                    return;
                }
                // Claude's sessions report usage of their own, which stands
                // in after a restart; agy's report none.
                if harness == Harness::Agy
                    && let Some(account) = self.accounts.get(&key)
                    && let Err(e) =
                        super::usage::write(&self.setup.db, &key.0, harness, account, &usage)
                {
                    eprintln!("chasmd: cannot store the plan usage: {e}");
                }
                if let Some(shared) = self.setup.shared.upgrade() {
                    shared.usage.limits(&key.0, harness, &usage);
                }
                self.polled.insert(key, usage);
                self.update_usage();
            }
            GlobalMsg::Account {
                profile,
                harness,
                account,
            } => self.set_account(profile, harness, account),
            GlobalMsg::Phase => {}
            GlobalMsg::CatchUp => self.catch_up(),
            GlobalMsg::CaughtUp(session) => {
                self.catch_up_retry.remove(&session);
                self.attention.caught_up(session);
                // Its facts are whole now: a cause that arose while chasmd
                // was down wakes its snooze.
                if self.sessions.contains_key(&session) {
                    self.publish_session(session);
                }
            }
            GlobalMsg::CatchUpFailed(session) => self.catch_up_failed(session),
            GlobalMsg::Panes(worktree, reply) => {
                let snapshot = crate::layout::panes::snapshot(
                    &self.setup.db,
                    &self.setup.settings.config(),
                    worktree,
                    &self.index.terminals,
                );
                let _ = reply.send(snapshot.map_err(|e| e.to_string()));
            }
            GlobalMsg::Fence(done) => {
                let _ = done.send(());
            }
            GlobalMsg::RouteOwners(reply) => {
                if matches!(self.phase(), DaemonPhase::Ready {}) {
                    let _ = reply.send(self.route_owners());
                }
            }
            GlobalMsg::JobOwners { known_rev, reply } => {
                let rev = self.job_owners_fingerprint();
                if known_rev == Some(rev) {
                    let _ = reply.send(None);
                } else {
                    let _ = reply.send(Some((
                        rev,
                        crate::jobs::Owners {
                            sessions: (self.sessions.iter())
                                .map(|(id, e)| {
                                    (*id, e.real_cwd.clone(), e.facts.turn_since_ms, e.harness)
                                })
                                .collect(),
                            terminals: (self.index.terminals.values())
                                .map(|t| (t.id, t.worktree.clone()))
                                .collect(),
                            ..self.route_owners()
                        },
                    )));
                }
            }
            GlobalMsg::Stop(id) => {
                // Unread, the row keeps the stop it shows.
                let Ok(stop) = crate::stop::pending(&self.setup.db, &id.to_string())
                    .inspect_err(|e| eprintln!("chasmd: cannot read session {id}'s stop: {e}"))
                else {
                    return;
                };
                if let Some(entry) = self.sessions.get_mut(&id) {
                    entry.stop = stop;
                    self.publish_session(id);
                }
            }
            GlobalMsg::RecordCwd {
                terminal,
                run,
                done,
            } => {
                let recorded = self.terminals.record_now(&self.setup.db, terminal, run);
                let _ = done.send(recorded);
            }
            GlobalMsg::Ack(ack) => {
                if let Some(session) = ack.disposition {
                    self.reload_disposition(session);
                }
                ack.conn.push_global(ack.msg);
                let _ = ack.done.send(());
            }
            GlobalMsg::Disposition(session) => self.reload_disposition(session),
            GlobalMsg::StartDefaults(session) => {
                let Some(entry) = self.sessions.get(&session) else {
                    return;
                };
                if !matches!(entry.facts.status, SessionStatus::New {}) {
                    let effort = self.start_defaults(session).and_then(|d| d.effort);
                    let entry = self.sessions.get_mut(&session).expect("tracked");
                    if entry.start_effort == effort {
                        return;
                    }
                    entry.start_effort = effort;
                }
                self.publish_session(session);
            }
            GlobalMsg::Terminal(id) => {
                let op = self
                    .terminals
                    .reload(&self.setup.db, &mut self.index.terminals, id);
                self.push_op(op);
            }
            GlobalMsg::ClosedTerminals => {
                let ops = self
                    .terminals
                    .drop_closed(&self.setup.db, &mut self.index.terminals);
                if !ops.is_empty() {
                    self.push(ops);
                }
            }
            GlobalMsg::Discarded => self.drop_discarded_sessions(),
            GlobalMsg::RunState {
                session,
                run,
                state,
                detail,
            } => {
                let op = self.terminals.state(
                    &self.setup.db,
                    &mut self.index.terminals,
                    &session,
                    &run,
                    &state,
                    &detail,
                );
                self.push_op(op);
            }
            GlobalMsg::TerminalMeta { terminal, run } => {
                let folded = self.terminals.meta(
                    &self.setup.db,
                    &mut self.index.terminals,
                    &self.setup.meta,
                    &terminal,
                    &run,
                    Instant::now(),
                );
                if let Some(notice) = folded.notice {
                    self.broadcast(notice);
                }
                self.push_op(folded.op);
            }
            GlobalMsg::WorktreeMerge { id, row } => match row {
                Some(row) => {
                    self.index.merges.insert(id, (*row).clone());
                    self.push(vec![Op::Upsert(Box::new(Row::WorktreeMerge(*row)))]);
                }
                None => {
                    self.index.merges.remove(&id);
                    self.push(vec![Op::Remove(Key::WorktreeMerge { id })]);
                }
            },
            GlobalMsg::WorktreeOp { id, row } => match row {
                Some(row) => {
                    if self.index.worktree_ops.get(&id) != Some(&*row) {
                        self.index.worktree_ops.insert(id, (*row).clone());
                        self.push(vec![Op::Upsert(Box::new(Row::WorktreeOp(row)))]);
                    }
                }
                None => {
                    if self.index.worktree_ops.remove(&id).is_some() {
                        self.push(vec![Op::Remove(Key::WorktreeOp { id })]);
                    }
                }
            },
        }
    }

    fn drop_discarded_sessions(&mut self) {
        let stored = self
            .setup
            .db
            .prepare_cached("SELECT session_id FROM sessions")
            .and_then(|mut stmt| {
                stmt.query_map([], |r| r.get::<_, String>(0))?
                    .collect::<rusqlite::Result<HashSet<String>>>()
            });
        let stored = match stored {
            Ok(stored) => stored,
            Err(e) => return eprintln!("chasmd: cannot list the sessions: {e}"),
        };
        let gone: Vec<SessionId> = (self.sessions.keys())
            .filter(|id| !stored.contains(&id.to_string()))
            .copied()
            .collect();
        let mut ops = Vec::new();
        for id in gone {
            self.sessions.remove(&id);
            self.update_mentions(id, None);
            self.attention.forget(id);
            self.stale.retain(|s| *s != id);
            self.catch_up_retry.remove(&id);
            self.working.remove(&id);
            if let Some(shared) = self.setup.shared.upgrade() {
                shared.limited.set(id, false);
            }
            if let Some(old) = self.index.sessions.remove(&id) {
                if old.title.is_some()
                    && !old.role.is_side_chat()
                    && let Some(shared) = self.setup.shared.upgrade()
                {
                    if old.role.is_ordinary() {
                        shared.history.set_title(id, None);
                    }
                    shared.usage.set_title(id, None);
                }
                ops.push(Op::Remove(Key::Session { id }));
            }
            self.mentioning.extend(self.mentioning(id));
        }
        if !ops.is_empty() {
            self.push(ops);
        }
    }

    /// Publishes the terminal changes whose wait is over.
    fn flush_terminals(&mut self) {
        let ops = self
            .terminals
            .flush(&self.setup.db, &mut self.index.terminals, Instant::now());
        for op in ops {
            self.push(vec![op]);
        }
    }

    /// Publishes `op`, if there is one.
    fn push_op(&mut self, op: Option<Op>) {
        if let Some(op) = op {
            self.push(vec![op]);
        }
    }

    /// Starts tracking a session created since the actor started, from its
    /// `sessions` row. Sessions chasmd didn't create have none and stay out
    /// of the index.
    fn adopt(&mut self, session: SessionId, facts: SessionFacts) -> bool {
        let row = self
            .setup
            .db
            .query_row(
                &format!(
                    "SELECT cwd, created_at, harness, ask_approvals, model, run_ask_approvals, \
                     profile_id, parent_session, {}, side_chat_of, automation_run \
                     FROM sessions \
                     WHERE session_id = ?1",
                    pending_choices_sql()
                ),
                [session.to_string()],
                |r| {
                    Ok((
                        (
                            r.get::<_, String>(0)?,
                            r.get::<_, i64>(1)?,
                            crate::harness::column(r, 2)?,
                            approvals(r, 3)?,
                        ),
                        (
                            chosen(r, 4, 8, 9)?,
                            run_approvals(r, 3, 5)?,
                            r.get::<_, String>(6)?,
                            r.get::<_, Option<String>>(7)?,
                            crate::role::of_row(r, 10)?,
                        ),
                    ))
                },
            )
            .optional()
            .inspect_err(|e| eprintln!("chasmd: cannot read session {session}: {e}"));
        let Ok(Some((
            (cwd, created_ms, harness, approvals),
            (chosen, run_approvals, profile, parent, role),
        ))) = row
        else {
            return false;
        };
        let disposition = match disposition::read(&self.setup.db, &session.to_string()) {
            Ok(d) => d,
            Err(e) => {
                eprintln!("chasmd: cannot read session {session}'s disposition: {e}");
                disposition::Stored::default()
            }
        };
        self.catalog(&cwd);
        let mut entry = SessionEntry::new(harness, cwd, created_ms, facts, disposition);
        entry.profile = profile;
        entry.parent = parent.and_then(|p| p.parse().ok());
        entry.role = role;
        entry.run_of = run_of(&self.setup.db, &session.to_string(), role);
        entry.approvals = approvals;
        entry.chosen = chosen;
        entry.run_approvals = run_approvals;
        entry.stop = self.read_stop(session);
        let own_title = entry.facts.display_title();
        entry.indexed_title.clone_from(&own_title);
        self.sessions.insert(session, entry);
        self.update_mentions(session, own_title.as_deref());
        true
    }

    fn catalog(&mut self, path: &str) {
        if self.cataloged.insert(path.to_owned()) {
            let load = super::catalog::Load::unless_listed(path);
            let _ = self.setup.catalog.send(load);
        }
    }

    /// Has the sessions whose catching up failed, and whose wait is over,
    /// caught up again.
    fn retry_catch_up(&mut self) {
        let now = Instant::now();
        for (id, (at, _)) in &mut self.catch_up_retry {
            if at.is_some_and(|at| at <= now) {
                *at = None;
                self.stale.push(*id);
            }
        }
        self.catch_up();
    }

    /// Has actors decode, one at a time, the sessions whose index facts
    /// came from a checkpoint short of their current run's end. Each
    /// reports its facts when done; one that fails is tried again later.
    fn catch_up(&mut self) {
        let stale = std::mem::take(&mut self.stale);
        if stale.is_empty() {
            return;
        }
        self.attention.seed(stale.iter().copied());
        let shared = self.setup.shared.clone();
        let batch = stale.clone();
        let spawned = std::thread::Builder::new()
            .name("chasmd-catch-up".into())
            .spawn(move || {
                for session in batch {
                    let Some(shared) = shared.upgrade() else {
                        return;
                    };
                    match shared.engine().catch_up(&session.to_string()) {
                        Ok(()) => shared.publish(GlobalMsg::CaughtUp(session)),
                        Err(e) => {
                            eprintln!("chasmd: cannot catch up session {session}: {e}");
                            shared.publish(GlobalMsg::CatchUpFailed(session));
                        }
                    }
                }
            });
        if let Err(e) = spawned {
            eprintln!("chasmd: cannot catch up sessions: {e}");
            for session in stale {
                self.catch_up_failed(session);
            }
        }
    }

    /// Has session `session`, whose catching up failed, tried again after
    /// a wait twice as long as the last.
    fn catch_up_failed(&mut self, session: SessionId) {
        // Its facts stay short of whole: they wake nothing and raise
        // nothing until it is caught up.
        if self.sessions.contains_key(&session) {
            let entry = (self.catch_up_retry.entry(session)).or_insert((None, CATCH_UP_RETRY));
            entry.0 = Some(Instant::now() + entry.1);
            entry.1 = (entry.1 * 2).min(CATCH_UP_RETRY_MAX);
        }
    }

    /// Republishes the sessions with a cause that lapsed, such as a rate
    /// limit at its reset time.
    fn lapse_attention(&mut self) {
        for id in self.attention.lapsed(now_ms()) {
            self.publish_session(id);
        }
    }

    fn publish_session(&mut self, id: SessionId) {
        let mut ops: Vec<Op> = self.summarize(id).into_iter().collect();
        ops.extend(self.record_asked(id));
        self.push(ops);
    }

    /// What session `id` starts with where nothing chooses: its
    /// harness's settings as read now, and the effort its agent said it
    /// starts on while listing its commands.
    fn start_defaults(&self, id: SessionId) -> Option<StartDefaults> {
        let entry = self.sessions.get(&id)?;
        let config = self.setup.settings.config();
        let profile = crate::profile::of_session(&self.setup.db, &config, &id.to_string())
            .inspect_err(|e| eprintln!("chasmd: session {id}: {e}"))
            .ok()?;
        let mut defaults = self.harness_defaults(
            entry,
            entry.harness,
            entry.chosen.model.as_deref(),
            &profile,
        );
        if matches!(entry.facts.status, SessionStatus::New {}) {
            let picked = self.last_picked(entry, entry.harness, &profile);
            defaults.picked = Some(picked).filter(|p| *p != StartPick::default());
            defaults.others = (Harness::ALL.into_iter())
                .filter(|h| *h != entry.harness)
                .map(|h| {
                    let picked = self.last_picked(entry, h, &profile);
                    let model = picked.model.as_deref();
                    let mut defaults = self.harness_defaults(entry, h, model, &profile);
                    defaults.picked = Some(picked).filter(|p| *p != StartPick::default());
                    (h, defaults)
                })
                .collect();
        }
        Some(defaults)
    }

    /// What `entry`'s session would choose of the user's last picks on a
    /// change to `harness`.
    fn last_picked(
        &self,
        entry: &SessionEntry,
        harness: Harness,
        profile: &crate::profile::Profile,
    ) -> StartPick {
        let cwd = Path::new(&entry.cwd);
        let models = || {
            let shared = self.setup.shared.upgrade();
            shared.map_or_else(Vec::new, |shared| {
                (shared.engine().slash()).shown_models(harness, cwd, profile)
            })
        };
        // Its own settings', else the one its list marks.
        let default = |models: &[chasm_model::ModelOption]| {
            let set = self.harness_defaults(entry, harness, None, profile).model;
            set.map(|m| m.value().to_owned())
                .or_else(|| models.iter().find(|m| m.default).map(|m| m.id.clone()))
        };
        crate::last_pick::start_in(&self.setup.db, profile, harness, models, default)
    }

    /// What `entry`'s session would start with running `harness` on
    /// `chosen`, or its default model.
    fn harness_defaults(
        &self,
        entry: &SessionEntry,
        harness: Harness,
        chosen: Option<&str>,
        profile: &crate::profile::Profile,
    ) -> StartDefaults {
        crate::harness::defaults::of_new(
            self.setup.shared.upgrade().as_deref(),
            &self.setup.db,
            profile,
            harness,
            Path::new(&entry.cwd),
            chosen,
        )
    }

    /// Updates the session's summary row; the op to publish if it changed.
    fn summarize(&mut self, id: SessionId) -> Option<Op> {
        let now = now_ms();
        let entry = &self.sessions[&id];
        let worktree = self.worktree_of(&entry.real_cwd, &entry.profile);
        let auto_continue = self.setup.settings.config().agents.auto_continue;
        let entry = self.sessions.get_mut(&id).expect("tracked");
        entry.facts.auto_continue = auto_continue && !entry.disposition.set_aside();
        entry.facts.any_time = entry.run_of.is_some()
            && entry.facts.limit.is_some()
            && crate::auto_continue::any_time(&self.setup.db, &id.to_string()).unwrap_or(false);
        if let Some(shared) = self.setup.shared.upgrade() {
            let waits = entry.facts.limit.is_some_and(|limit| limit.continuable);
            shared.limited.set(id, waits);
        }
        self.attention.reconcile(
            id,
            now,
            &entry.facts,
            &mut entry.disposition,
            &self.setup.db,
            recovered(&self.setup.shared),
        );
        let entry = self.sessions.get_mut(&id).expect("tracked");
        let quiet = entry.disposition.set_aside() || entry.role.is_side_chat();
        // What an automation's run comes to is told of the run
        // ([`crate::automation::notices`]). Only the user's replies after it
        // are turns like any chat's.
        let of_run =
            (entry.run_of.as_ref()).is_some_and(|of| !replied_since(&self.setup.db, &of.run));
        self.attention.track(
            id,
            &entry.facts,
            quiet || of_run,
            now,
            recovered(&self.setup.shared),
        );
        self.attention
            .schedule(id, &entry.facts, entry.disposition.snooze.as_ref(), now);
        // Until it runs and its agent reports its own; read each time
        // the row is built, so it follows edits of the harness's settings.
        // One that ran keeps its effort, which its agent may not report.
        let defaults = match entry.facts.status {
            SessionStatus::New {} => {
                let defaults = self.start_defaults(id);
                let entry = self.sessions.get_mut(&id).expect("tracked");
                entry.start_effort = defaults.as_ref().and_then(|d| d.effort.clone());
                defaults
            }
            _ => (entry.start_effort.clone()).map(|effort| StartDefaults {
                effort: Some(effort),
                ..StartDefaults::default()
            }),
        };
        let own_title = self.sessions[&id].facts.display_title();
        if self.sessions[&id].indexed_title != own_title {
            self.sessions.get_mut(&id).expect("tracked").indexed_title = own_title.clone();
            self.update_mentions(id, own_title.as_deref());
        }
        let title = self.shown_title(id);
        let entry = self.sessions.get_mut(&id).expect("tracked");
        let summary = SessionSummary {
            id,
            harness: entry.harness,
            approvals: entry.approvals,
            model: entry.chosen.model.clone(),
            mode: entry.chosen.mode,
            effort: entry.chosen.effort.clone(),
            defaults,
            run_approvals: entry
                .run_approvals
                .filter(|_| entry.harness.approvals_require_restart()),
            cwd: entry.cwd.clone(),
            parent: entry.parent,
            role: entry.role,
            run_of: entry.run_of.clone(),
            project: worktree.as_ref().map(|w| w.project.clone()),
            worktree,
            profile: entry.profile.clone(),
            title,
            status: entry.facts.status.clone(),
            clock: entry.facts.clock,
            effective_attention: match of_run {
                true => entry.facts.asking_at(now),
                false => entry.facts.effective_at(now),
            }
            .filter(|_| !quiet)
            .cloned(),
            usage_limit: entry.facts.usage_limit_at(now).filter(|_| !quiet),
            unseen: entry.facts.unseen,
            completed: entry.facts.completed,
            last_turn_failed: entry.facts.last_turn_failed,
            disposition: entry.disposition.disposition(),
            stop: entry.stop.clone(),
            draft_preview: entry.facts.draft_preview.clone(),
            queued: entry.facts.queued,
            armed: entry.facts.armed.clone(),
            background: entry.facts.background.clone(),
            subagents: entry.facts.subagents.clone(),
            open_request: entry.facts.open_request.clone(),
            open_request_ids: entry.facts.open_request_ids.clone(),
            unprompted: entry.facts.unprompted,
            created_ms: entry.created_ms,
            changed_ms: entry.facts.changed_ms(),
            last_activity_ms: entry.facts.last_activity_ms.max(entry.created_ms),
        };
        let old = self.index.sessions.get(&id);
        if old == Some(&summary) {
            return None;
        }
        if old.is_some_and(|old| old.title != summary.title || old.profile != summary.profile) {
            self.mentioning.extend(self.mentioning(id));
        }
        if !summary.role.is_side_chat()
            && old.and_then(|s| s.title.as_ref().map(|t| (t, &s.profile)))
                != summary.title.as_ref().map(|t| (t, &summary.profile))
            && let Some(shared) = self.setup.shared.upgrade()
        {
            shared.usage.set_title(id, summary.title.clone());
            if summary.role.is_ordinary() {
                shared.history.set_title(
                    id,
                    summary
                        .title
                        .as_ref()
                        .map(|text| crate::history::DisplayTitle {
                            text: text.clone(),
                            profile: summary.profile.clone(),
                        }),
                );
            }
        }
        if summary.status == (SessionStatus::Working {}) {
            self.working.insert(id);
        } else {
            self.working.remove(&id);
        }
        self.index.sessions.insert(id, summary.clone());
        Some(Op::Upsert(Box::new(Row::Session(summary))))
    }

    /// Records what the run whose chat is session `id` asks the user, if
    /// that isn't recorded: the automation's op if the user is to be told.
    fn record_asked(&mut self, id: SessionId) -> Vec<Op> {
        let Some(entry) = self.sessions.get(&id) else {
            return Vec::new();
        };
        let Some(of) = &entry.run_of else {
            return Vec::new();
        };
        if !(self.attention).settled(id, recovered(&self.setup.shared)) {
            return Vec::new();
        }
        let now = now_ms();
        let asks = entry.facts.asking_at(now).map(|a| a.cause_id.clone());
        if entry.asked.as_ref() == Some(&asks) {
            return Vec::new();
        }
        let told = crate::automation::notices::asks(&self.setup.db, &of.run, asks.as_deref());
        match told {
            Ok(changed) => {
                self.sessions.get_mut(&id).expect("tracked").asked = Some(asks);
                match changed {
                    true => self.reread_automations(),
                    false => Vec::new(),
                }
            }
            // It is tried again with the next of its facts.
            Err(e) => {
                eprintln!("chasmd: cannot record what the run of session {id} asks: {e}");
                Vec::new()
            }
        }
    }

    /// Session `id`'s title as its row shows it: its own
    /// ([`SessionFacts::display_title`]), each session it mentions named
    /// by that session's own title within the same profile. Side chats,
    /// other profiles and mentions in the referenced title use IDs.
    fn shown_title(&self, id: SessionId) -> Option<String> {
        let session = self.sessions.get(&id)?;
        let title = session.facts.display_title()?;
        Some(chasm_model::with_session_titles(&title, |other| {
            let referenced = self.sessions.get(&other)?;
            if referenced.role.is_side_chat() || referenced.profile != session.profile {
                return None;
            }
            let title = referenced.facts.display_title()?;
            Some(chasm_model::with_session_titles(&title, |_| None))
        }))
    }

    /// Updates the reverse mention index for `id` when its own display title
    /// changes (or `None` when removed).
    fn update_mentions(&mut self, id: SessionId, title: Option<&str>) {
        let mut targets: Vec<SessionId> = title
            .map(|t| {
                chasm_model::session_mentions(t)
                    .into_iter()
                    .map(|(_, m)| m.session)
                    .collect()
            })
            .unwrap_or_default();
        targets.sort_unstable();
        targets.dedup();
        if self.mentions_of.get(&id).map(Vec::as_slice) == Some(targets.as_slice())
            || (targets.is_empty() && !self.mentions_of.contains_key(&id))
        {
            return;
        }
        if let Some(old) = self.mentions_of.remove(&id) {
            for target in old {
                if let Some(set) = self.mentioned_by.get_mut(&target) {
                    set.remove(&id);
                    if set.is_empty() {
                        self.mentioned_by.remove(&target);
                    }
                }
            }
        }
        if !targets.is_empty() {
            for &target in &targets {
                self.mentioned_by.entry(target).or_default().insert(id);
            }
            self.mentions_of.insert(id, targets);
        }
    }

    /// The sessions whose own title mentions session `id`.
    fn mentioning(&self, id: SessionId) -> Vec<SessionId> {
        self.mentioned_by
            .get(&id)
            .map(|set| set.iter().copied().collect())
            .unwrap_or_default()
    }

    /// Session `id`'s stop that hasn't completed, if it has one.
    fn read_stop(&self, id: SessionId) -> Option<RunStop> {
        crate::stop::pending(&self.setup.db, &id.to_string())
            .inspect_err(|e| eprintln!("chasmd: cannot read session {id}'s stop: {e}"))
            .ok()
            .flatten()
    }

    /// Reads session `id`'s disposition, stop and titles again, after an
    /// action, and publishes its row. The facts it has are as new as those the
    /// action decided on, so a cause in them the snooze's baseline lacks
    /// is new.
    fn reload_disposition(&mut self, id: SessionId) {
        if !self.sessions.contains_key(&id) {
            return;
        }
        let session = id.to_string();
        // Unread, the row keeps what it shows.
        let stop = crate::stop::pending(&self.setup.db, &session)
            .inspect_err(|e| eprintln!("chasmd: cannot read session {id}'s stop: {e}"));
        let read = disposition::read(&self.setup.db, &session)
            .inspect_err(|e| eprintln!("chasmd: cannot read session {id}'s disposition: {e}"));
        let titles = crate::command::titles(&self.setup.db, &session)
            .inspect_err(|e| eprintln!("chasmd: cannot read session {id}'s titles: {e}"));
        let entry = self.sessions.get_mut(&id).expect("tracked");
        if let Ok(titles) = titles {
            entry.facts.renamed = titles.renamed;
            entry.facts.generated_title = titles.generated;
        }
        if let Ok(stop) = stop {
            entry.stop = stop;
        }
        if let Ok(d) = read {
            if d.archived_ms.is_some() != entry.disposition.archived_ms.is_some()
                && let Some(shared) = self.setup.shared.upgrade()
            {
                crate::ci::reread(&shared);
            }
            entry.disposition = d;
            self.attention
                .disposition_read(id, entry.snooze().is_some());
        }
        self.publish_session(id);
    }

    fn update_phase(&mut self) {
        // Recovery's facts are whole: they may wake snoozes, and tell what
        // automations' runs ask.
        let sessions = &self.sessions;
        let woken = self.attention.recheck(recovered(&self.setup.shared), |id| {
            sessions[&id].snooze().is_some() || sessions[&id].run_of.is_some()
        });
        for id in woken {
            self.publish_session(id);
        }
        let phase = self.phase();
        if self.index.phase.as_ref() == Some(&phase) {
            return;
        }
        let ready = matches!(phase, DaemonPhase::Ready {});
        self.index.phase = Some(phase);
        self.push_daemon();
        if ready {
            self.broadcast(ServerMsg::DaemonReady {});
        }
    }

    /// Reads the automations again: what changed of their rows.
    fn reread_automations(&mut self) -> Vec<Op> {
        let rows = match crate::automation::rows(&self.setup.db) {
            Ok(rows) => rows,
            Err(e) => {
                eprintln!("chasmd: cannot list automations: {e}");
                return Vec::new();
            }
        };
        let rows: BTreeMap<_, _> = rows.into_iter().map(|a| (a.id.clone(), a)).collect();
        let old = std::mem::replace(&mut self.index.automations, rows);
        let rows = &self.index.automations;
        let gone = (old.keys())
            .filter(|id| !rows.contains_key(*id))
            .map(|id| Op::Remove(Key::Automation { id: id.clone() }));
        let changed = (rows.iter())
            .filter(|(id, row)| old.get(*id) != Some(*row))
            .map(|(_, row)| Op::Upsert(Box::new(Row::Automation(Box::new(row.clone())))));
        gone.chain(changed).collect()
    }

    /// The profiles, or a project's, changed: reads the projects' and
    /// sessions' profiles again and sends every Index subscription a whole
    /// new snapshot, the rows of profiles config.yaml no longer sets gone
    /// and those it sets again back.
    fn reprofile(&mut self) {
        self.index.known = crate::ownership::known(&self.setup.settings.config());
        match projects(&self.setup.db) {
            // The snapshot below carries the new rows.
            Ok(rows) => {
                for row in rows {
                    let _ = self.reread_project(row);
                }
            }
            Err(e) => eprintln!("chasmd: cannot read projects: {e}"),
        }
        let _ = self.reread_automations();
        let ids: Vec<SessionId> = self.sessions.keys().copied().collect();
        for id in ids {
            match session_profile(&self.setup.db, &id.to_string()) {
                Ok(profile) if profile != self.sessions[&id].profile => {
                    self.sessions.get_mut(&id).expect("tracked").profile = profile;
                    // The snapshot below carries the new summary.
                    let _ = self.summarize(id);
                }
                // Its profile's defaults may have changed.
                Ok(_) if self.sessions[&id].facts.status == (SessionStatus::New {}) => {
                    let _ = self.summarize(id);
                }
                // `agents.auto_continue` may have changed.
                Ok(_) if self.sessions[&id].facts.limit.is_some() => {
                    let _ = self.summarize(id);
                }
                Ok(_) => {}
                Err(e) => eprintln!("chasmd: cannot read session {id}'s profile: {e}"),
            }
        }
        let snapshot = self.index.snapshot();
        self.subs
            .retain(|(conn, sub)| conn.push_snapshot(*sub, snapshot.clone()));
        // The attention edges its rows queued.
        self.push(Vec::new());
        // Profile settings (claude_dir, agy, env) may have changed.
        self.point_usage_poll();
    }

    fn push_daemon(&mut self) {
        let row = self
            .index
            .daemon()
            .map(|d| Op::Upsert(Box::new(Row::Daemon(d))));
        self.push(row.into_iter().collect());
    }

    /// Takes each harness's newest plan usage among what the active
    /// profile's sessions reported and what the poller read for its
    /// account, by when it was observed, and publishes the daemon row if
    /// that changed. Another profile's account has its own usage.
    fn update_usage(&mut self) {
        let active = &self.published.profile;
        let mut newest: BTreeMap<Harness, &chasm_model::PlanUsage> = BTreeMap::new();
        let reported = (self.sessions.values())
            .filter(|entry| entry.profile == *active)
            .filter_map(|entry| Some((entry.harness, entry.facts.plan_usage.as_ref()?)));
        let polled = (self.polled.iter())
            .filter(|((profile, _), _)| profile == active)
            .map(|((_, harness), usage)| (*harness, usage));
        for (harness, usage) in reported.chain(polled) {
            let slot = newest.entry(harness).or_insert(usage);
            if usage.at_ms > slot.at_ms {
                *slot = usage;
            }
        }
        let usage: Vec<HarnessUsage> = (newest.into_iter())
            .map(|(harness, usage)| HarnessUsage {
                harness,
                usage: usage.clone(),
                account: self.accounts.get(&(active.clone(), harness)).cloned(),
            })
            .collect();
        if usage != self.index.usage {
            self.index.usage = usage;
            self.push_daemon();
        }
    }

    /// Publishes `ops`, then the attention edges waiting for them.
    fn push(&mut self, mut ops: Vec<Op>) {
        // Each title shown names mentioned sessions by their own titles,
        // which don't depend on it, so this ends.
        while let Some(id) = self.mentioning.pop_first() {
            if self.sessions.contains_key(&id) {
                ops.extend(self.summarize(id));
            }
        }
        if !ops.is_empty() {
            let index = &self.index;
            let ops: Vec<Op> = ops.into_iter().map(|op| index.op(op)).collect();
            self.subs.retain(|(conn, sub)| {
                conn.push_ops(*sub, ops.clone(), || index.snapshot())
                    .is_some()
            });
        }
        for edge in self.attention.take_edges() {
            self.broadcast(edge);
        }
    }

    fn broadcast(&mut self, msg: ServerMsg) {
        self.welcomed
            .retain(|_, conn| conn.push_global(msg.clone()));
    }
}

/// Reads when the startup scan finished from chasmd, if it is still up.
fn recovered(shared: &Weak<Shared>) -> impl FnOnce() -> Option<i64> + '_ {
    move || shared.upgrade().and_then(|s| s.recovered_at())
}

/// A session's live state as of its last checkpoint, with its current
/// run's recorded end folded in, for a session no actor has reported on;
/// and whether the checkpoint fell short of that end or couldn't be read,
/// so that only an actor decoding the run's evidence knows its facts for
/// sure. Short of the end, a turn the checkpoint shows running may have
/// finished in the evidence after it, so it isn't taken as cut off.
/// Then when it was last active and when it last changed state. Last, the completed turn whose report its actor is yet to offer, while
/// one is to come: for a run still up or a checkpoint short of its end.
fn cold_live(
    db: &Connection,
    cache: &Connection,
    id: SessionId,
    harness: Harness,
    run: &str,
) -> (
    LiveState,
    bool,
    (i64, Option<i64>),
    Option<chasm_model::TurnId>,
) {
    let session = &id.to_string();
    let driver = crate::harness::driver(harness);
    let restored = match cache::checkpoint(cache, session) {
        // Of the run it folds only the end, which looks up no item.
        Ok(Some(c)) => Projector::restore(driver, &c.state, |_| Ok(Vec::new())).ok(),
        Ok(None) => Some(Projector::new(driver)),
        Err(_) => None,
    };
    let readable = restored.is_some();
    let mut projector = restored.unwrap_or_else(|| Projector::new(driver));
    let times = |projector: &Projector| (projector.last_activity_ms(), projector.changed_ms());
    let due = |projector: &Projector| {
        let (report, live) = (projector.report(), projector.live());
        let end = live.last_turn_end.as_ref()?;
        (crate::publish::completed(live)
            && report.agents_only(id)
            && crate::session::finish_open(db, id, report, end.turn))
        .then_some(end.turn)
    };
    let (Some(seq), Ok(Some(end))) = (parse_run(run), seal::ended(db, session, run)) else {
        return (
            projector.live().clone(),
            !readable,
            times(&projector),
            due(&projector),
        );
    };
    let cursor = projector.cursor();
    if cursor.run > Some(seq) || (cursor.run == Some(seq) && cursor.ended) {
        return (projector.live().clone(), false, times(&projector), None);
    }
    let ended_ms = seal::ended_ms(db, session, run).ok().flatten().unwrap_or(0);
    if cursor.run < Some(seq) {
        projector.begin_run(seq);
    }
    let by_chasm = seal::stopped_by_chasm(db, session, run).ok().flatten();
    let detail = seal::detail(db, session, run).ok().flatten();
    let outcome = crate::session::outcome(end, by_chasm, detail, harness);
    projector.end(outcome, ended_ms);
    let mut live = projector.live().clone();
    // What was open at the checkpoint may have finished in the tail not
    // projected yet, so nothing is known to be cut.
    if let chasm_model::RunState::Ended {
        cut_turn,
        cut_tasks,
        ..
    } = &mut live.run
    {
        *cut_turn = None;
        *cut_tasks = false;
    }
    (live, true, times(&projector), due(&projector))
}
