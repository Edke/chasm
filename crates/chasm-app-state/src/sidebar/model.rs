//! The sidebar's view-model, built from the `Index` topic's rows without
//! GPUI: projects, their worktrees, and one row per live agent and per
//! shell in each.

#[cfg(any(test, feature = "test-support"))]
use std::collections::HashSet;
use std::collections::{BTreeMap, BTreeSet, HashMap};
#[cfg(any(test, feature = "test-support"))]
use std::path::Path;
use std::rc::Rc;

use chasm_model::{ActionId, ApprovalMode, Harness, RunSeq, SessionId, TerminalId};
use chasm_protocol::{
    AttentionRank, AutomationRow, DaemonPhase, DiffStat, Disposition, EffectiveAttention,
    HarnessRow, ProfileRow, ProjectId, ProjectKind, PullRequest, Row, RunStop, SessionRole,
    SessionStatus, SessionSummary, SubagentSummary, TerminalKind, TerminalLifecycle, TerminalRow,
    TurnClock, UsageLimit, WorktreeOpRow, WorktreeRef, WorktreeRow,
};

use crate::paths::basename;
use crate::workspace::{AutomationKey, RunKey, Selection};

#[derive(Clone, Debug, Default, PartialEq)]
pub struct SidebarModel {
    pub projects: Vec<ProjectGroup>,
    pub origins: BTreeMap<SessionId, WorktreeRef>,
    pub merges: BTreeMap<ActionId, chasm_protocol::WorktreeMergeRow>,
    /// The setups of new worktrees that run or stopped short, oldest first.
    pub setups: Vec<WorktreeOpRow>,
    /// Agents outside every registered project.
    pub other: Vec<AgentRow>,
    /// Shells of projects no longer registered.
    pub other_shells: Vec<ShellRow>,
    /// Popup shells, which the sidebar doesn't list: at most one row per
    /// worktree, its live one, else its last.
    pub popups: Vec<ShellRow>,
    /// Each profile's global popup shell, by profile, which the sidebar
    /// doesn't list: its live one, else its last.
    pub global_popups: BTreeMap<String, ShellRow>,
    /// Terminals running a configured popup's command, which the sidebar
    /// doesn't list.
    pub command_popups: Vec<ShellRow>,
    /// Archived sessions, oldest first: not grouped, as the sidebar lists
    /// none of them.
    pub archived: Archived,
    /// Side chats and automations' runs, archived or not, oldest first: no
    /// list has them, as they show only beside their parents and under
    /// their automations.
    pub unlisted: Vec<AgentRow>,
    /// Oldest first.
    pub automations: Vec<AutomationRow>,
    /// It is a server's that isn't connected, as last known.
    pub away: bool,
    pub daemon: Option<DaemonPhase>,
    /// Whether chasmd can start each harness's agents, in the profile shown.
    pub harnesses: Vec<HarnessRow>,
    /// The profiles config.yaml sets, in its order.
    pub profiles: Vec<ProfileRow>,
    /// The profile whose rows alone it holds ([`Self::scoped`]); `None`
    /// when it holds every profile's.
    pub scope: Option<String>,
    /// The other profiles' projects and sessions it leaves out, which the
    /// `Workspace`'s tabs may still show.
    pub hidden: Hidden,
}

/// A live session update shares the archived rows and their indexes
/// with the previous model.
#[derive(Clone, Debug, Default)]
pub struct Archived(Rc<Archive>);

#[derive(Debug, Default)]
struct Archive {
    rows: Vec<AgentRow>,
    by_id: HashMap<SessionId, usize>,
    latest: HashMap<ProjectId, HashMap<String, i64>>,
    /// When a session of each worktree last changed state, but not one
    /// never prompted.
    changed: HashMap<WorktreeRef, i64>,
    /// The stop to report in the footer, preferring a failed one.
    stop: Option<usize>,
}

impl PartialEq for Archived {
    fn eq(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.0, &other.0) || self.0.rows == other.0.rows
    }
}

impl Archived {
    fn new(rows: Vec<AgentRow>) -> Self {
        let mut latest = HashMap::<_, HashMap<_, _>>::new();
        let mut changed = HashMap::new();
        let mut by_id = HashMap::with_capacity(rows.len());
        for (i, row) in rows.iter().enumerate() {
            by_id.insert(row.id, i);
            if let Some(w) = row.worktree.as_ref().filter(|_| !row.unprompted) {
                let at = row.last_activity_ms.max(row.created_ms);
                let seen = latest
                    .entry(w.project.clone())
                    .or_default()
                    .entry(w.path.clone())
                    .or_insert(at);
                *seen = (*seen).max(at);
                let at = row.changed_at_ms().max(row.created_ms);
                let seen = changed.entry(w.clone()).or_insert(at);
                *seen = (*seen).max(at);
            }
        }
        let stop = rows
            .iter()
            .enumerate()
            .filter_map(|(i, a)| Some((i, &a.stop.as_ref()?.state)))
            .max_by_key(|(_, state)| matches!(state, chasm_protocol::StopState::Failed { .. }))
            .map(|(i, _)| i);
        Self(Rc::new(Archive {
            rows,
            by_id,
            latest,
            changed,
            stop,
        }))
    }

    pub fn iter(&self) -> std::slice::Iter<'_, AgentRow> {
        self.0.rows.iter()
    }

    pub fn len(&self) -> usize {
        self.0.rows.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.rows.is_empty()
    }

    pub fn stop(&self) -> Option<&RunStop> {
        self.0.rows[self.0.stop?].stop.as_ref()
    }

    /// The `limit` sessions archived last, the latest first.
    pub fn recent(&self, limit: usize) -> Vec<&AgentRow> {
        let mut rows: Vec<_> = self.iter().collect();
        if rows.len() > limit {
            rows.select_nth_unstable_by_key(limit, |a| a.archive_order());
            rows.truncate(limit);
        }
        rows.sort_unstable_by_key(|a| a.archive_order());
        rows
    }

    /// Whether both share their rows, so nothing found in one changed in
    /// the other.
    pub fn same(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.0, &other.0)
    }

    /// Whether both hold the same sessions, however their rows changed.
    pub fn same_sessions(&self, other: &Self) -> bool {
        self.same(other)
            || self.len() == other.len()
                && self.0.by_id.keys().all(|id| other.0.by_id.contains_key(id))
    }

    /// When an archived session of `worktree` last changed state, but not
    /// one never prompted.
    pub fn changed_in(&self, worktree: &WorktreeRef) -> Option<i64> {
        self.0.changed.get(worktree).copied()
    }

    pub fn get(&self, id: SessionId) -> Option<&AgentRow> {
        self.0.by_id.get(&id).map(|&i| &self.0.rows[i])
    }
}

impl<'a> IntoIterator for &'a Archived {
    type Item = &'a AgentRow;
    type IntoIter = std::slice::Iter<'a, AgentRow>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

/// What a scoped model leaves out.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Hidden {
    pub projects: BTreeSet<ProjectId>,
    pub sessions: BTreeSet<SessionId>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ProjectGroup {
    pub id: ProjectId,
    pub name: String,
    pub root: String,
    /// A git repository, or a folder project: a folder outside every
    /// repository, or Home, whose one worktree is the folder.
    pub kind: ProjectKind,
    /// The harness of its latest new session, if it had one.
    pub last_harness: Option<Harness>,
    /// Its profile; `None` until one is chosen for it.
    pub profile: Option<String>,
    /// Its repository on GitHub and what is new there, if it has one.
    pub github: Option<chasm_protocol::ProjectGithub>,
    /// The main worktree first, then by name.
    pub worktrees: Vec<WorktreeGroup>,
    /// See [`chasm_protocol::ProjectRow::worktrees_unread`].
    pub worktrees_unread: bool,
    pub former: Vec<chasm_protocol::FormerCheckout>,
    /// See [`chasm_protocol::ProjectRow::muted`].
    pub muted: bool,
    /// The icon the user chose for it.
    pub icon: Option<chasm_protocol::ProjectIcon>,
    /// The images in its repository that could be its icon.
    pub images: Vec<chasm_protocol::ProjectImage>,
    /// The project's agents in no listed worktree, such as one whose
    /// worktree was removed.
    pub loose: Vec<AgentRow>,
    /// The project's shells whose worktree is no longer listed.
    pub loose_shells: Vec<ShellRow>,
}

impl ProjectGroup {
    /// Why a folder project can't do what needs git, as chasmd says it;
    /// `None` for a git repository.
    pub fn no_git(&self) -> Option<String> {
        match self.kind {
            ProjectKind::Git => None,
            ProjectKind::Home => {
                Some("Home is a folder, not a git repository: Chasm never sets up git there".into())
            }
            ProjectKind::Folder => Some(format!(
                "{} is a folder, not a git repository: worktrees need git",
                self.name
            )),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct WorktreeGroup {
    pub path: String,
    /// The branch, the directory name for a detached HEAD, or a folder
    /// project's path.
    pub label: String,
    /// It has no branch: its HEAD is detached, or it is a folder
    /// project's folder.
    pub detached: bool,
    /// A folder project's folder, not a git worktree.
    pub folder: bool,
    pub main: bool,
    pub head: Option<String>,
    /// The branch it rebases onto; see [`WorktreeRow::base`].
    pub base: Option<String>,
    /// Everything since the base; see [`WorktreeRow::diff`].
    pub diff: Option<DiffStat>,
    /// The part not committed; see [`WorktreeRow::uncommitted`].
    pub uncommitted: Option<DiffStat>,
    /// Commits from the base to HEAD.
    pub commits: u64,
    pub pr: Option<PullRequest>,
    /// The GitHub issue it was made for.
    pub issue: Option<Issue>,
    /// How the main checkout's branch stands to its remote branch; see
    /// [`WorktreeRow::upstream`].
    pub upstream: Option<chasm_protocol::UpstreamRow>,
    /// When its HEAD commit was made; see [`WorktreeRow::committed_ms`].
    pub committed_ms: Option<i64>,
    /// When it was checked out; see [`WorktreeRow::created_ms`].
    pub created_ms: Option<i64>,
    /// The latest activity of any session chasmd places in it, archived
    /// ones and side chats included, but not those never prompted.
    pub sessions_ms: Option<i64>,
    pub agents: Vec<AgentRow>,
    /// The shells created in it, wherever they `cd` to.
    pub shells: Vec<ShellRow>,
}

/// A GitHub issue by its number.
#[derive(Clone, Debug, PartialEq)]
pub struct Issue {
    pub number: u64,
    /// Its web page, while the project's repository is known.
    pub url: Option<String>,
}

impl WorktreeGroup {
    /// When work last happened in it, as far as Chasm can tell: the
    /// latest of its HEAD commit, the activity of its sessions once prompted
    /// and its shells' creation. `None` when it knows of none.
    pub fn recent_ms(&self) -> Option<i64> {
        self.committed_ms.max(self.used_ms())
    }

    /// When Chasm was last used in it: the latest activity of its sessions
    /// once prompted, or its shells' creation. Commits don't count, as a
    /// pull brings others'.
    pub fn used_ms(&self) -> Option<i64> {
        let shells = self.shells.iter().map(|s| s.created_ms).max();
        self.sessions_ms.max(shells)
    }

    /// When something last happened in it besides opening sessions never
    /// prompted: its checkout or what [`Self::recent_ms`] tells.
    pub fn earlier_ms(&self) -> Option<i64> {
        self.recent_ms().max(self.created_ms)
    }
}

/// A shell's row: one the user created, listed in the sidebar, or a
/// worktree's popup shell, which isn't.
#[derive(Clone, Debug, PartialEq)]
pub struct ShellRow {
    pub id: TerminalId,
    pub worktree: WorktreeRef,
    pub run: RunSeq,
    pub lifecycle: TerminalLifecycle,
    /// Set by the shell (OSC 0/2).
    pub title: Option<String>,
    /// The shell's working directory as it reports it.
    pub cwd: Option<String>,
    pub foreground: Option<String>,
    /// Program label for command runs, even if they exit before reporting a title.
    pub program: Option<String>,
    /// The whole command, while its terminal waits for the worktree's setup.
    pub waits_to_run: Option<String>,
    pub bell_seq: u64,
    /// The run's count of finished commands, 0 before the first.
    pub command_seq: u64,
    pub created_ms: i64,
}

/// Label only simple invocations. A pipeline or shell expression need not
/// have failed in its first command, and arguments may be sensitive.
fn command_label(command: &str) -> &str {
    if command.contains([';', '|', '&', '(', ')', '\n', '`']) {
        return "command";
    }
    let mut words = command
        .split_whitespace()
        .skip_while(|word| word.contains('='));
    let mut program = words.next();
    if program == Some("exec") {
        program = words.next();
        if program == Some("--") {
            program = words.next();
        }
    }
    program
        .filter(|p| {
            p.len() <= 60
                && !p.starts_with('-')
                && p.chars()
                    .all(|c| c.is_alphanumeric() || "-_./+~".contains(c))
        })
        .unwrap_or("command")
}

impl ShellRow {
    pub fn new(t: &TerminalRow) -> Self {
        let text = |s: &Option<String>| s.clone().filter(|s| !s.trim().is_empty());
        let waits = (t.command.as_ref())
            .filter(|_| t.lifecycle == TerminalLifecycle::Waiting {})
            .map(|cmd| {
                let shell = chasm_config::worktree::THEN_SHELL;
                cmd.command.strip_suffix(shell).unwrap_or(&cmd.command)
            });
        Self {
            id: t.id,
            worktree: t.worktree.clone(),
            run: t.run,
            lifecycle: t.lifecycle.clone(),
            title: text(&t.title),
            cwd: text(&t.cwd),
            foreground: text(&t.foreground),
            program: (waits.or(t.command.as_ref().map(|cmd| cmd.command.as_str())))
                .map(|command| command_label(command).to_owned()),
            waits_to_run: waits.map(str::to_owned),
            bell_seq: t.bell_seq,
            command_seq: t.last_command.map_or(0, |c| c.seq),
            created_ms: t.created_ms,
        }
    }

    /// What the sidebar calls it: what it runs, as a terminal's tab does.
    pub fn name(&self) -> &str {
        self.foreground
            .as_deref()
            .or(self.title.as_deref())
            .or(self.program.as_deref())
            .unwrap_or("shell")
    }

    /// Whether its shell is still running or about to, or may be: a
    /// blocked shell chasmd can't reach can still serve its viewers.
    pub fn is_live(&self) -> bool {
        matches!(
            self.lifecycle,
            TerminalLifecycle::Waiting {}
                | TerminalLifecycle::Starting {}
                | TerminalLifecycle::Running {}
                | TerminalLifecycle::Blocked { .. }
        )
    }

    /// Whether it runs something, or couldn't start or be reached: a shell
    /// at its prompt and one that exited are at rest.
    pub fn busy(&self) -> bool {
        match self.lifecycle {
            TerminalLifecycle::Starting {} | TerminalLifecycle::Running {} => {
                self.program.is_some()
                    || (self.foreground.as_deref())
                        .is_some_and(|f| chasm_protocol::project_close_command(f).is_some())
            }
            TerminalLifecycle::Blocked { .. } | TerminalLifecycle::Failed { .. } => true,
            TerminalLifecycle::Waiting {} | TerminalLifecycle::Exited { .. } => false,
        }
    }
}

/// The setup of the new worktree a session was made in, which holds the
/// session's prompts until it ends.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Setup {
    Running,
    /// A step failed; it waits for a retry or to be continued.
    Failed,
    /// chasmd stopped while it ran; it waits likewise.
    Interrupted,
}

impl Setup {
    pub fn of(op: &WorktreeOpRow) -> Self {
        use chasm_protocol::WorktreeOpState as State;
        match op.state {
            State::Waiting {} | State::Running {} | State::Stopping {} => Self::Running,
            State::Failed { .. } => Self::Failed,
            State::Interrupted {} => Self::Interrupted,
        }
    }
}

/// Whether `op` is a session's move and the session is still where it was.
pub fn still_to_move(op: &WorktreeOpRow) -> bool {
    op.moves.as_ref().is_some_and(|m| !m.moved)
}

/// Whether `op` is a move that has yet to do anything in its worktree.
pub fn only_moves(op: &WorktreeOpRow) -> bool {
    still_to_move(op) && !op.placed
}

/// What the setup `op` is at, in as few words as a sidebar line has room
/// for.
pub fn setup_tag(op: &WorktreeOpRow) -> String {
    use chasm_protocol::SetupStage as Stage;
    let tag = match (Setup::of(op), &op.stage, &op.progress) {
        (Setup::Running, Some(Stage::Fetch { .. }), _) => "fetching…",
        (Setup::Running, Some(Stage::Checkout {}), Some(p)) => return format!("{}%", p.percent()),
        (Setup::Running, Some(Stage::Checkout {}), None) => "checking out…",
        (Setup::Running, Some(Stage::Move {}), _) => "moving…",
        (Setup::Running, ..) => "setting up…",
        (Setup::Failed, Some(Stage::Move {}), _) => "couldn't move",
        (Setup::Failed, Some(Stage::Fetch { .. }), _) => "couldn't fetch",
        (Setup::Failed, Some(Stage::Checkout {}), _) => "couldn't check out",
        (Setup::Failed, ..) => "setup failed",
        (Setup::Interrupted, ..) => "setup interrupted",
    };
    tag.to_owned()
}

#[derive(Clone, Debug, PartialEq)]
pub struct AgentRow {
    pub id: SessionId,
    pub harness: Harness,
    pub approvals: ApprovalMode,
    pub title: String,
    /// chasmd gave it a title: it has a conversation, its own or one it was
    /// forked or handed over with.
    pub titled: bool,
    pub cwd: String,
    /// The profile whose accounts it runs with; empty without profiles.
    pub profile: String,
    /// Where it works when that is another profile's project, which a
    /// scoped model doesn't list: the project's name and the profile's
    /// label.
    pub elsewhere: Option<(String, String)>,
    pub status: SessionStatus,
    /// How long its turn has worked, or its last turn worked.
    pub clock: Option<TurnClock>,
    /// The oldest open request, in one line.
    pub open_request: Option<String>,
    pub open_request_ids: Vec<chasm_model::RequestId>,
    pub unseen: bool,
    /// Its latest turn completed and no other has started.
    pub completed: bool,
    pub last_turn_failed: bool,
    /// It can't go on without the user.
    pub needs_you: bool,
    /// What it needs from the user, if anything; `None` while snoozed.
    pub effective: Option<EffectiveAttention>,
    /// The usage limit it waits out, which asks nothing of the user.
    pub usage_limit: Option<UsageLimit>,
    pub disposition: Option<Disposition>,
    /// A stop of its run chasmd hasn't seen through yet.
    pub stop: Option<RunStop>,
    /// It holds an unsent draft.
    pub draft: bool,
    pub queued: u32,
    /// A prompt has it at work before the `Index` says so
    /// ([`crate::actions::prompts::Underway`]).
    pub underway: bool,
    /// It was never sent a prompt; see [`SessionSummary::unprompted`].
    pub unprompted: bool,
    /// The setup of its new worktree, while that holds its prompts.
    pub setup: Option<Setup>,
    /// What can wake its agent without the user.
    pub armed: Option<chasm_protocol::Armed>,
    /// What the background command keeping its idle process up runs.
    pub background: Option<String>,
    /// Its project, if registered.
    pub project: Option<ProjectId>,
    /// The listed worktree its cwd is in, the innermost; `None` outside
    /// every listed worktree.
    pub worktree: Option<WorktreeRef>,
    pub created_ms: i64,
    /// When it last changed state, as its chasmd tells; see
    /// [`Self::changed_at_ms`].
    pub changed_ms: Option<i64>,
    /// When it was last active, background work included.
    pub last_activity_ms: i64,
    pub role: SessionRole,
    /// The automation's run it is the chat of.
    pub run_of: Option<(AutomationKey, RunKey)>,
    /// The agent that started it, when one did; it may be gone since.
    pub parent: Option<SessionId>,
    /// The model chosen for its lead, if one was.
    pub model: Option<String>,
    /// Its subagents at work, in the order they started.
    pub subagents: Vec<SubagentSummary>,
}

/// A session's status once its agent exited by itself, for tests.
#[cfg(any(test, feature = "test-support"))]
pub fn ended_status() -> SessionStatus {
    SessionStatus::Ended {
        outcome: chasm_model::RunOutcome::Exited {
            status: Some(0),
            signal: None,
        },
        at_ms: 0,
        stopped: false,
        rebooted: false,
        starting: false,
        lost: false,
    }
}

/// Whether the session has an agent to show: every one the user hasn't
/// archived, with a process or not.
pub fn is_live(s: &SessionSummary) -> bool {
    !matches!(s.disposition, Some(Disposition::Archived { .. }))
}

pub fn agent_title(s: &SessionSummary) -> String {
    // A side chat goes by what it is, whatever it asked.
    match s.role {
        SessionRole::SideChat { .. } => SIDE_CHAT.to_owned(),
        SessionRole::Ordinary {} | SessionRole::AutomationRun {} => {
            session_name(s.title.as_deref())
        }
    }
}

impl AgentRow {
    pub fn new(s: &SessionSummary) -> Self {
        Self {
            id: s.id,
            harness: s.harness,
            approvals: s.approvals,
            title: agent_title(s),
            titled: s.title.as_deref().is_some_and(|t| !t.trim().is_empty()),
            cwd: s.cwd.clone(),
            profile: s.profile.clone(),
            elsewhere: None,
            status: s.status.clone(),
            clock: s.clock,
            open_request: s.open_request.clone(),
            open_request_ids: s.open_request_ids.clone(),
            unseen: s.unseen,
            completed: s.completed,
            last_turn_failed: s.last_turn_failed,
            needs_you: s
                .effective_attention
                .as_ref()
                .is_some_and(|a| a.rank == AttentionRank::NeedsYou),
            effective: s.effective_attention.clone(),
            usage_limit: s.usage_limit,
            disposition: s.disposition.clone(),
            stop: s.stop.clone(),
            draft: s
                .draft_preview
                .as_deref()
                .is_some_and(|d| !d.trim().is_empty()),
            queued: s.queued,
            underway: false,
            unprompted: s.unprompted,
            setup: None,
            armed: s.armed.clone(),
            background: s.background.clone(),
            project: None,
            worktree: None,
            created_ms: s.created_ms,
            changed_ms: s.changed_ms,
            last_activity_ms: s.last_activity_ms,
            role: s.role,
            run_of: (s.run_of.as_ref())
                .and_then(|of| Some((AutomationKey::of(&of.automation)?, RunKey::of(&of.run)?))),
            parent: s.parent,
            model: s.model.clone(),
            subagents: s.subagents.clone(),
        }
    }

    /// When it last changed state, which its background work doesn't as it
    /// goes on: what its age counts from. Its latest activity where its
    /// chasmd doesn't say.
    pub fn changed_at_ms(&self) -> i64 {
        self.changed_ms.unwrap_or(self.last_activity_ms)
    }

    /// Whether its turn is over while subagents or commands it started
    /// work on.
    pub fn in_background(&self) -> bool {
        self.status == (SessionStatus::Idle {})
            && (self.background.is_some() || !self.subagents.is_empty())
    }

    /// Whether a prompt on its way has it at work, past what it says of an
    /// earlier turn: only what it still asks of the user stands.
    pub fn works_on_prompt(&self) -> bool {
        self.underway && !self.asks_the_user()
    }

    /// Whether it shows as at work.
    pub fn works(&self) -> bool {
        super::glyph::agent_glyph_tone(Some(self)).0 == crate::icons::Icon::StatusRunning
    }

    /// Whether its agent waits for an answer: an approval, a question.
    pub fn asks_the_user(&self) -> bool {
        self.needs_attention() && (self.effective.as_ref()).is_some_and(|e| e.reason.is_request())
    }

    /// Whether its session waits on the user, in the Index's word, and
    /// isn't set aside.
    pub fn needs_attention(&self) -> bool {
        self.disposition.is_none() && self.effective.is_some()
    }

    /// Whether its latest turn finished with nothing asked of the user,
    /// who hasn't looked at it: the agents that prompted it were told.
    pub fn finished_for_agents(&self) -> bool {
        self.disposition.is_none() && self.effective.is_none() && self.completed && self.unseen
    }

    /// The usage limit it waits out with nothing else going on in it; an
    /// unread turn aside, nothing it needs of the user either.
    pub fn waited_limit(&self) -> Option<super::limit::Limit> {
        let resting = self.disposition.is_none()
            && !self.needs_you
            && matches!(
                self.status,
                SessionStatus::Idle {}
                    | SessionStatus::Ended {
                        starting: false,
                        ..
                    }
            )
            && self.queued == 0
            && self.subagents.is_empty();
        super::limit::Limit::of(None, self.usage_limit.filter(|_| resting))
    }

    pub fn snoozed(&self) -> bool {
        matches!(self.disposition, Some(Disposition::Snoozed { .. }))
    }

    /// When it was archived, in Unix milliseconds, if it is.
    pub fn archived_ms(&self) -> Option<i64> {
        match self.disposition {
            Some(Disposition::Archived { since_ms }) => Some(since_ms),
            _ => None,
        }
    }

    /// Orders archived sessions, the latest archived first.
    pub fn archive_order(&self) -> (std::cmp::Reverse<Option<i64>>, SessionId) {
        (std::cmp::Reverse(self.archived_ms()), self.id)
    }

    pub fn archived(&self) -> bool {
        matches!(self.disposition, Some(Disposition::Archived { .. }))
    }

    /// Its lead and the subagents at work, as its row tells them.
    pub fn crew(&self) -> crate::subagents::Crew {
        use crate::subagents::status::{Crew, lead_busy, lead_name};
        Crew::of_parts(
            lead_name(self.model.as_deref(), self.harness),
            lead_busy(&self.status, self.clock.as_ref()),
            &self.subagents,
            self.harness,
        )
    }
}

pub use chasm_model::UNTITLED;

/// What a side chat is called.
pub const SIDE_CHAT: &str = "Side chat";

/// A session's name: its title, else [`UNTITLED`].
pub fn session_name(title: Option<&str>) -> String {
    match title {
        Some(t) if !t.trim().is_empty() => t.to_owned(),
        _ => UNTITLED.to_owned(),
    }
}

/// The name of an agent, `None` while its row hasn't arrived.
pub fn agent_name(row: Option<&AgentRow>) -> String {
    row.map_or_else(|| UNTITLED.to_owned(), |a| a.title.clone())
}

#[cfg(any(test, feature = "test-support"))]
thread_local! {
    static REBUILDS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

impl SidebarModel {
    #[cfg(any(test, feature = "test-support"))]
    pub fn rebuild_count() -> usize {
        REBUILDS.with(std::cell::Cell::get)
    }

    /// The setup of the worktree `session` was made in, while its prompts
    /// wait for it.
    pub fn setup_of(&self, session: SessionId) -> Option<&WorktreeOpRow> {
        let mut setups = self.setups.iter().rev();
        setups.find(|op| op.session == Some(session))
    }

    /// The setup of `worktree`, while that runs or once it stopped short.
    /// A session on its way to a worktree that is there changes nothing in
    /// it.
    pub fn setup_in(&self, worktree: &WorktreeRef) -> Option<&WorktreeOpRow> {
        let mut setups = self.setups.iter().rev();
        setups.find(|op| {
            op.project == worktree.project && op.path == worktree.path && !only_moves(op)
        })
    }

    /// The move `session` hasn't made yet: it waits for a turn to end, makes
    /// its worktree, or stopped short.
    pub fn move_of(&self, session: SessionId) -> Option<&WorktreeOpRow> {
        self.setup_of(session).filter(|op| still_to_move(op))
    }

    /// Builds the model from `Index` rows.
    #[cfg(any(test, feature = "test-support"))]
    pub fn build<'a>(rows: impl IntoIterator<Item = &'a Row>) -> Self {
        Self::rebuild(rows, None)
    }

    /// Reuse archived rows only within the same archive revision.
    pub fn rebuild<'a>(rows: impl IntoIterator<Item = &'a Row>, reuse: Option<&Archived>) -> Self {
        #[cfg(any(test, feature = "test-support"))]
        REBUILDS.with(|n| n.set(n.get() + 1));
        let mut projects = BTreeMap::new();
        let mut merges = BTreeMap::new();
        let mut worktrees: Vec<&WorktreeRow> = Vec::new();
        let mut sessions: Vec<&SessionSummary> = Vec::new();
        let mut terminals: Vec<&TerminalRow> = Vec::new();
        let mut popups: Vec<&TerminalRow> = Vec::new();
        let mut global_popups: Vec<&TerminalRow> = Vec::new();
        let mut command_popups: Vec<ShellRow> = Vec::new();
        let mut daemon = None;
        let mut harnesses = Vec::new();
        let mut profiles = Vec::new();
        let mut setups = Vec::new();
        let mut automations = Vec::new();
        for row in rows {
            match row {
                Row::Automation(a) => automations.push((**a).clone()),
                Row::WorktreeOp(op) => {
                    if op.kind != chasm_protocol::WorktreeOpKind::Remove {
                        setups.push((**op).clone());
                    }
                }
                Row::Project(p) => {
                    projects.insert(
                        p.id.clone(),
                        ProjectGroup {
                            id: p.id.clone(),
                            name: p.display_name().to_owned(),
                            root: p.root.clone(),
                            kind: p.kind,
                            last_harness: p.last_harness,
                            profile: p.profile.clone(),
                            github: p.github.clone(),
                            worktrees: Vec::new(),
                            worktrees_unread: p.worktrees_unread,
                            former: p.former.clone(),
                            muted: p.muted,
                            icon: p.icon.clone(),
                            images: p.images.clone(),
                            loose: Vec::new(),
                            loose_shells: Vec::new(),
                        },
                    );
                }
                Row::Worktree(w) => worktrees.push(w),
                Row::WorktreeMerge(m) => {
                    merges.insert(m.id, m.clone());
                }
                Row::Session(s) if reuse.is_some() && s.role.is_ordinary() && !is_live(s) => {}
                Row::Session(s) => sessions.push(s),
                Row::Terminal(t) if t.kind == TerminalKind::Shell => terminals.push(t),
                Row::Terminal(t) if t.kind == TerminalKind::Popup => popups.push(t),
                Row::Terminal(t) if t.kind == TerminalKind::GlobalPopup => global_popups.push(t),
                Row::Terminal(t) if t.kind == TerminalKind::CommandPopup => {
                    command_popups.push(ShellRow::new(t));
                }
                Row::Daemon(d) => {
                    daemon = Some(d.phase.clone());
                    harnesses = d.harnesses.clone();
                    profiles = d.profiles.clone();
                }
                _ => {}
            }
        }
        setups.sort_by_key(|op| (op.started_ms, op.id));
        automations.sort_by(|a, b| a.id.cmp(&b.id));
        for w in worktrees {
            if let Some(project) = projects.get_mut(&w.project) {
                let folder = project.kind.is_folder();
                let setup =
                    (setups.iter().rev()).find(|op| op.project == w.project && op.path == w.path);
                // Until it has its files, git has it on a branch that
                // stands in for the one it is for.
                let branch = (setup.filter(|op| op.placed))
                    .and_then(|op| op.branch.as_ref())
                    .or(w.branch.as_ref());
                project.worktrees.push(WorktreeGroup {
                    path: w.path.clone(),
                    label: match (branch, folder) {
                        (_, true) => crate::paths::tilde(&w.path),
                        (Some(branch), false) => branch.clone(),
                        (None, false) => basename(&w.path).to_owned(),
                    },
                    detached: branch.is_none(),
                    folder,
                    main: w.main,
                    head: w.head.clone(),
                    base: w.base.clone(),
                    diff: w.diff,
                    uncommitted: w.uncommitted,
                    commits: w.commits,
                    pr: w.pr.clone(),
                    issue: w.issue.map(|number| Issue {
                        number,
                        url: (project.github.as_ref())
                            .map(|g| format!("{}/issues/{number}", g.url.trim_end_matches('/'))),
                    }),
                    upstream: w.upstream.clone(),
                    committed_ms: w.committed_ms,
                    created_ms: w.created_ms,
                    sessions_ms: reuse.and_then(|archive| {
                        archive.0.latest.get(&w.project)?.get(&w.path).copied()
                    }),
                    agents: Vec::new(),
                    shells: Vec::new(),
                });
            }
        }
        sessions.sort_by_key(|s| (s.created_ms, s.id));
        let mut other = Vec::new();
        let mut archived = Vec::new();
        let mut unlisted = Vec::new();
        let origins: BTreeMap<_, _> = projects
            .values()
            .flat_map(|p| {
                p.former.iter().flat_map(move |f| {
                    f.sessions.iter().map(move |id| {
                        (
                            *id,
                            WorktreeRef {
                                project: p.id.clone(),
                                path: f.path.clone(),
                            },
                        )
                    })
                })
            })
            .collect();
        for s in sessions {
            let mut row = AgentRow::new(s);
            // One that waits for the turn to end leaves the agent at work.
            row.setup = (setups.iter().rev())
                .find(|op| op.session == Some(s.id))
                .filter(|op| op.state != chasm_protocol::WorktreeOpState::Waiting {})
                .map(Setup::of);
            let Some(project) = s
                .project
                .as_ref()
                .or_else(|| origins.get(&s.id).map(|w| &w.project))
                .and_then(|p| projects.get_mut(p))
            else {
                if !s.role.is_ordinary() {
                    unlisted.push(row);
                } else if is_live(s) {
                    other.push(row);
                } else {
                    archived.push(row);
                }
                continue;
            };
            row.project = Some(project.id.clone());
            // The worktree chasmd found the cwd in, if this project lists it.
            let mut worktree = (s.worktree.as_ref())
                .filter(|w| w.project == project.id)
                .and_then(|w| project.worktrees.iter_mut().find(|t| t.path == w.path));
            if let Some(w) = worktree.as_mut().filter(|_| !s.unprompted) {
                let at = s.last_activity_ms.max(s.created_ms);
                w.sessions_ms = w.sessions_ms.max(Some(at));
            }
            row.worktree = worktree.as_ref().map(|w| WorktreeRef {
                project: project.id.clone(),
                path: w.path.clone(),
            });
            match worktree {
                _ if !s.role.is_ordinary() => unlisted.push(row),
                _ if !is_live(s) => archived.push(row),
                Some(w) => w.agents.push(row),
                None => project.loose.push(row),
            }
        }
        // By the worktree a shell was created in, which chasmd records as
        // git lists it: never by where the shell is now.
        terminals.sort_by_key(|t| (t.created_ms, t.id));
        let mut other_shells = Vec::new();
        for t in terminals {
            let row = ShellRow::new(t);
            let Some(project) = projects.get_mut(&t.worktree.project) else {
                other_shells.push(row);
                continue;
            };
            match project
                .worktrees
                .iter_mut()
                .find(|w| w.path == t.worktree.path)
            {
                Some(w) => w.shells.push(row),
                None => project.loose_shells.push(row),
            }
        }
        // A worktree's or profile's live popup wins over its ended ones,
        // then the newest.
        let order = |t: &&TerminalRow| {
            let live = matches!(
                t.lifecycle,
                TerminalLifecycle::Starting {} | TerminalLifecycle::Running {}
            );
            (live, t.created_ms, t.id)
        };
        popups.sort_by_key(order);
        global_popups.sort_by_key(order);
        let mut by_worktree = BTreeMap::new();
        for t in popups {
            by_worktree.insert((&t.worktree.project, &t.worktree.path), ShellRow::new(t));
        }
        let popups = by_worktree.into_values().collect();
        let global_popups = (global_popups.into_iter())
            .map(|t| (t.profile.clone().unwrap_or_default(), ShellRow::new(t)))
            .collect();
        let mut projects: Vec<_> = projects.into_values().collect();
        for p in &mut projects {
            p.worktrees.sort_by(|a, b| {
                (!a.main, a.label.to_lowercase(), &a.path).cmp(&(
                    !b.main,
                    b.label.to_lowercase(),
                    &b.path,
                ))
            });
        }
        projects
            .sort_by(|a, b| (a.name.to_lowercase(), &a.id).cmp(&(b.name.to_lowercase(), &b.id)));
        Self {
            projects,
            merges,
            setups,
            other,
            other_shells,
            popups,
            global_popups,
            command_popups,
            archived: reuse.cloned().unwrap_or_else(|| Archived::new(archived)),
            unlisted,
            automations,
            away: false,
            daemon,
            harnesses,
            profiles,
            scope: None,
            origins,
            hidden: Hidden::default(),
        }
    }

    /// [`Self::build`], after placing each session of a project without a
    /// worktree as chasmd does: in the deepest of the project's worktrees
    /// holding its cwd, a folder project's only if it is the folder.
    #[cfg(any(test, feature = "test-support"))]
    pub fn build_placed<'a>(rows: impl IntoIterator<Item = &'a Row>) -> Self {
        let mut rows: Vec<Row> = rows.into_iter().cloned().collect();
        let folders: HashSet<ProjectId> = (rows.iter())
            .filter_map(|r| match r {
                Row::Project(p) if p.kind.is_folder() => Some(p.id.clone()),
                _ => None,
            })
            .collect();
        let worktrees: Vec<WorktreeRef> = (rows.iter())
            .filter_map(|r| match r {
                Row::Worktree(w) => Some(WorktreeRef {
                    project: w.project.clone(),
                    path: w.path.clone(),
                }),
                _ => None,
            })
            .collect();
        for row in &mut rows {
            let Row::Session(s) = row else { continue };
            let Some(project) = s.project.as_ref().filter(|_| s.worktree.is_none()) else {
                continue;
            };
            let folder = folders.contains(project);
            s.worktree = (worktrees.iter())
                .filter(|w| w.project == *project)
                .filter(|w| match folder {
                    true => s.cwd == w.path,
                    false => Path::new(&s.cwd).starts_with(&w.path),
                })
                .max_by_key(|w| w.path.len())
                .cloned();
        }
        Self::build(&rows)
    }

    /// Whether there are profiles to tell apart: the app names none with
    /// fewer than two.
    pub fn multi(&self) -> bool {
        self.profiles.len() > 1
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn scoped(&self, active: &str) -> Self {
        self.scoped_with(active, None)
    }

    /// The rows of profile `active` alone, as the sidebar lists them: the
    /// projects that are its or have no profile yet, with their worktrees
    /// and shells, and its sessions. One of its sessions in another
    /// profile's project is listed outside every project, saying whose
    /// project it is. Its harnesses are those `active` can start.
    /// A previous model from the same archive revision can lend its filtered rows.
    pub fn scoped_with(&self, active: &str, previous: Option<&Self>) -> Self {
        let mine = |a: &&AgentRow| a.profile.is_empty() || a.profile == active;
        let ours = |p: &ProjectGroup| p.profile.as_deref().is_none_or(|id| id == active);
        let mut other: Vec<AgentRow> = self.other.iter().filter(mine).cloned().collect();
        let mut projects = Vec::new();
        for project in &self.projects {
            if ours(project) {
                let mut project = project.clone();
                for w in &mut project.worktrees {
                    w.agents.retain(|a| mine(&a));
                }
                project.loose.retain(|a| mine(&a));
                projects.push(project);
                continue;
            }
            let owner = project.profile.as_deref().unwrap_or_default();
            let label = self.profile(owner).map_or(owner, |p| p.label.as_str());
            let agents = (project.worktrees.iter())
                .flat_map(|w| &w.agents)
                .chain(&project.loose)
                .filter(mine);
            for agent in agents {
                other.push(AgentRow {
                    project: None,
                    worktree: None,
                    elsewhere: Some((project.name.clone(), label.to_owned())),
                    ..agent.clone()
                });
            }
        }
        other.sort_by_key(|a| (a.created_ms, a.id));
        let hidden = Hidden {
            projects: (self.projects.iter())
                .filter(|p| !ours(p))
                .map(|p| p.id.clone())
                .collect(),
            sessions: (self.agents().chain(&self.archived).chain(&self.unlisted))
                .filter(|a| !mine(a))
                .map(|a| a.id)
                .collect(),
        };
        let listed = |worktree: &WorktreeRef| {
            projects.iter().any(|p| p.id == worktree.project)
                || !self.projects.iter().any(|p| p.id == worktree.project)
        };
        let shells = |rows: &[ShellRow]| -> Vec<ShellRow> {
            rows.iter()
                .filter(|s| listed(&s.worktree))
                .cloned()
                .collect()
        };
        Self {
            setups: (self.setups.iter())
                .filter(|op| projects.iter().any(|p| p.id == op.project))
                .cloned()
                .collect(),
            merges: self
                .merges
                .iter()
                .filter(|(_, m)| listed(&m.worktree))
                .map(|(id, m)| (*id, m.clone()))
                .collect(),
            popups: shells(&self.popups),
            global_popups: self.global_popups.clone(),
            command_popups: shells(&self.command_popups),
            other_shells: self.other_shells.clone(),
            archived: if let Some(old) = previous.filter(|m| m.scope.as_deref() == Some(active)) {
                old.archived.clone()
            } else if self.archived.iter().all(|a| mine(&a)) {
                self.archived.clone()
            } else {
                Archived::new(self.archived.iter().filter(mine).cloned().collect())
            },
            unlisted: self.unlisted.iter().filter(mine).cloned().collect(),
            automations: (self.automations.iter())
                .filter(|a| a.profile.as_deref().is_none_or(|id| id == active))
                .cloned()
                .collect(),
            away: self.away,
            daemon: self.daemon.clone(),
            harnesses: self
                .profile(active)
                .map_or_else(|| self.harnesses.clone(), |p| p.harnesses.clone()),
            profiles: self.profiles.clone(),
            scope: Some(active.to_owned()),
            origins: self
                .origins
                .iter()
                .filter(|(id, w)| listed(w) && !hidden.sessions.contains(*id))
                .map(|(id, w)| (*id, w.clone()))
                .collect(),
            hidden,
            projects,
            other,
        }
    }

    /// The configured profile `id`.
    pub fn profile(&self, id: &str) -> Option<&ProfileRow> {
        self.profiles.iter().find(|p| p.id == id)
    }

    /// The project of `selection`: an agent's, a shell's worktree's.
    pub fn project_of(&self, selection: Selection) -> Option<&ProjectId> {
        match selection {
            Selection::Agent(id) => {
                let agent = self.agent(id)?;
                // The folder of a run whose worktree is gone is in none.
                let run_of = || Some(&self.automation(agent.run_of?.0)?.project);
                agent.project.as_ref().or_else(run_of)
            }
            Selection::Terminal(id) => Some(&self.shell(id)?.worktree.project),
            Selection::Automation { id, .. } => Some(&self.automation(id)?.project),
        }
    }

    pub fn automation(&self, id: AutomationKey) -> Option<&AutomationRow> {
        let id = id.id();
        self.automations.iter().find(|a| a.id == id)
    }

    /// The chat of a run of `id` that waits for the user, the newest first.
    pub fn asking_run(&self, id: AutomationKey) -> Option<&AgentRow> {
        (self.unlisted.iter().rev())
            .find(|a| a.run_of.is_some_and(|(of, _)| of == id) && a.asks_the_user())
    }

    /// The chat of a run of `row` that is over whose agent works on a reply
    /// of the user's, or else that did and wasn't looked at since: the
    /// newest.
    pub fn replying_run(&self, row: &AutomationRow) -> Option<&AgentRow> {
        // Nothing goes on there as far as is known, nor can be opened.
        if self.away {
            return None;
        }
        let id = AutomationKey::of(&row.id)?;
        let going = (row.latest.as_ref()).filter(|run| run.outcome.is_none());
        let going = going.and_then(|run| RunKey::of(&run.id));
        let over =
            |a: &&AgentRow| (a.run_of).is_some_and(|(of, run)| of == id && Some(run) != going);
        let all = || self.unlisted.iter().rev().filter(over);
        (all().find(|a| a.works()))
            .or_else(|| all().find(|a| a.needs_attention() && !a.asks_the_user()))
    }

    /// `selection`, or for the chat of an automation's run, that run in its
    /// automation, which is where it shows.
    pub fn shown_as(&self, selection: Selection) -> Selection {
        (selection.agent())
            .and_then(|id| self.agent(id)?.run_of)
            .filter(|(id, _)| self.automation(*id).is_some())
            .map_or(selection, |(id, run)| Selection::Automation {
                id,
                run: Some(run),
            })
    }

    /// The profile whose rows hold `selection`: an agent's own, a shell's
    /// project's. `None` when no profile is known for it.
    pub fn profile_of(&self, selection: Selection) -> Option<&str> {
        match selection {
            Selection::Automation { id, .. } => self.automation(id)?.profile.as_deref(),
            Selection::Agent(id) => {
                Some(self.agent(id)?.profile.as_str()).filter(|p| !p.is_empty())
            }
            Selection::Terminal(id) => {
                if let Some(profile) = self.global_popup_of(id) {
                    return Some(profile);
                }
                let shell = (self.shell(id))
                    .or_else(|| self.popups.iter().find(|p| p.id == id))
                    .or_else(|| self.command_popup(id))?;
                self.worktree_profile(&shell.worktree)
            }
        }
    }

    /// The profile of the project holding `worktree`, if it has one.
    pub fn worktree_profile(&self, worktree: &WorktreeRef) -> Option<&str> {
        let project = self.projects.iter().find(|p| p.id == worktree.project)?;
        project.profile.as_deref()
    }

    /// Profile `id`'s agents and automations' runs that wait on the user,
    /// and its agents not archived.
    pub fn counts(&self, id: &str) -> (usize, usize) {
        let agents = || self.agents().filter(|a| a.profile == id);
        let needs = agents()
            .filter(|a| a.disposition.is_none() && a.needs_you)
            .count();
        let runs = (self.runs_counted())
            .filter(|run| run.rank == AttentionRank::NeedsYou)
            .filter(|run| run.automation.profile.as_deref().is_none_or(|p| p == id))
            .count();
        (needs + runs, agents().count())
    }

    /// Marks the agents a prompt has at work before the `Index` says so.
    pub fn mark_underway(&mut self, sessions: &BTreeSet<SessionId>) {
        let agents = (self.projects.iter_mut())
            .flat_map(|p| (p.worktrees.iter_mut().flat_map(|w| &mut w.agents)).chain(&mut p.loose))
            .chain(&mut self.other)
            .chain(&mut self.unlisted);
        for agent in agents {
            agent.underway = sessions.contains(&agent.id);
        }
    }

    /// Every agent row, in display order.
    pub fn agents(&self) -> impl Iterator<Item = &AgentRow> {
        self.projects
            .iter()
            .flat_map(|p| p.worktrees.iter().flat_map(|w| &w.agents).chain(&p.loose))
            .chain(&self.other)
    }

    /// A session's row, in a list or not.
    pub fn agent(&self, id: SessionId) -> Option<&AgentRow> {
        self.agents()
            .find(|a| a.id == id)
            .or_else(|| self.archived.get(id))
            .or_else(|| self.unlisted.iter().find(|a| a.id == id))
    }

    /// The side chats of `parent` not archived, oldest first.
    pub fn side_chats_of(&self, parent: SessionId) -> impl Iterator<Item = &AgentRow> {
        (self.unlisted.iter())
            .filter(move |a| a.role.side_chat_of() == Some(parent) && !a.archived())
    }

    /// Where an agent works, as its pane's header names it: its project's
    /// name, optional base branch and current branch, or the directory
    /// name of its cwd outside every listed worktree.
    pub fn place(&self, agent: &AgentRow) -> Option<(&str, Option<&str>, String)> {
        let project = self
            .projects
            .iter()
            .find(|p| Some(&p.id) == agent.project.as_ref())?;
        let group = agent
            .worktree
            .as_ref()
            .and_then(|w| project.worktrees.iter().find(|g| g.path == w.path));
        let base = group.and_then(|g| g.base.as_deref().filter(|b| *b != g.label));
        let at = group.map_or_else(|| basename(&agent.cwd).to_owned(), |g| g.label.clone());
        Some((&project.name, base, at))
    }

    /// The pull request of the listed worktree `agent` works in.
    pub fn pr(&self, agent: &AgentRow) -> Option<&PullRequest> {
        self.worktree_pr(agent.worktree.as_ref()?)
    }

    /// The listed worktree and its owning project, matched by project and path.
    pub fn worktree(&self, worktree: &WorktreeRef) -> Option<(&ProjectGroup, &WorktreeGroup)> {
        let project = self.projects.iter().find(|p| p.id == worktree.project)?;
        let group = project.worktrees.iter().find(|w| w.path == worktree.path)?;
        Some((project, group))
    }

    /// The pull request of the listed worktree `at`.
    pub fn worktree_pr(&self, at: &WorktreeRef) -> Option<&PullRequest> {
        self.worktree(at)?.1.pr.as_ref()
    }

    /// Every shell row, in display order.
    pub fn shells(&self) -> impl Iterator<Item = &ShellRow> {
        self.projects
            .iter()
            .flat_map(|p| {
                p.worktrees
                    .iter()
                    .flat_map(|w| &w.shells)
                    .chain(&p.loose_shells)
            })
            .chain(&self.other_shells)
    }

    pub fn shell(&self, id: TerminalId) -> Option<&ShellRow> {
        self.shells().find(|s| s.id == id)
    }

    /// Terminal `id`'s row, whether a listed shell or a popup's.
    pub fn any_shell(&self, id: TerminalId) -> Option<&ShellRow> {
        (self.shell(id))
            .or_else(|| self.popups.iter().find(|p| p.id == id))
            .or_else(|| self.command_popup(id))
            .or_else(|| self.global_popups.values().find(|p| p.id == id))
    }

    /// The terminal that runs a configured popup's command.
    pub fn command_popup(&self, id: TerminalId) -> Option<&ShellRow> {
        self.command_popups.iter().find(|p| p.id == id)
    }

    /// The popup shell of `worktree`, live or the last one that ended.
    pub fn popup(&self, worktree: &WorktreeRef) -> Option<&ShellRow> {
        self.popups.iter().find(|p| p.worktree == *worktree)
    }

    /// The global popup shell of `profile`, live or the last one that
    /// ended; with no profile, that of the profile the model is scoped to.
    pub fn global_popup(&self, profile: Option<&str>) -> Option<&ShellRow> {
        let profile = profile.or(self.scope.as_deref())?;
        self.global_popups.get(profile)
    }

    /// Whether terminal `id` is a global popup shell, and whose.
    pub fn global_popup_of(&self, id: TerminalId) -> Option<&str> {
        (self.global_popups.iter())
            .find(|(_, p)| p.id == id)
            .map(|(profile, _)| profile.as_str())
    }

    /// The worktree the selection works in, as a popup shell needs one: a
    /// shell's own, fixed when it was created, the listed worktree an
    /// agent's cwd is in, ended or not, or the main one of an automation's
    /// project. None for an agent outside every
    /// listed worktree.
    pub fn selected_worktree(&self, selected: Option<Selection>) -> Option<WorktreeRef> {
        let selected = selected?;
        if let Selection::Agent(id) = selected {
            return self.agent(id)?.worktree.clone();
        }
        if let Selection::Automation { .. } = selected {
            let project = self.project_of(selected)?;
            let project = self.projects.iter().find(|p| p.id == *project)?;
            let main = project.worktrees.iter().find(|w| w.main)?;
            return Some(WorktreeRef {
                project: project.id.clone(),
                path: main.path.clone(),
            });
        }
        self.projects.iter().find_map(|p| {
            let w = p.worktrees.iter().find(|w| match selected {
                Selection::Terminal(id) => w.shells.iter().any(|s| s.id == id),
                Selection::Agent(_) | Selection::Automation { .. } => false,
            })?;
            Some(WorktreeRef {
                project: p.id.clone(),
                path: w.path.clone(),
            })
        })
    }

    /// Where a new agent goes: the selected shell's worktree, the selected
    /// agent's worktree or its own directory outside one, else the main
    /// worktree of the selected automation's project or the first listed
    /// one, else Home, which the empty state offers, else none. `listed`
    /// says which projects the sidebar lists.
    pub fn new_agent_target_in(
        &self,
        selected: Option<Selection>,
        listed: impl Fn(&ProjectGroup) -> bool,
    ) -> Option<Target> {
        if let Some(shell) = selected
            .and_then(Selection::terminal)
            .and_then(|id| self.shell(id))
        {
            let project = &shell.worktree.project;
            return Some(Target {
                project: self
                    .projects
                    .iter()
                    .any(|p| p.id == *project)
                    .then(|| project.clone()),
                cwd: shell.worktree.path.clone(),
            });
        }
        if let Some(a) = selected
            .and_then(Selection::agent)
            .and_then(|id| self.agent(id))
            // The folder of a run without its worktree is gone.
            .filter(|a| a.run_of.is_none() || a.worktree.is_some())
        {
            return Some(Target {
                project: a.project.clone(),
                cwd: a
                    .worktree
                    .as_ref()
                    .map_or_else(|| a.cwd.clone(), |w| w.path.clone()),
            });
        }
        let own = selected.and_then(|s| self.project_of(s));
        let p = (self.projects.iter().find(|p| Some(&p.id) == own))
            .or_else(|| self.projects.iter().find(|p| listed(p)))
            .or_else(|| self.projects.iter().find(|p| p.kind == ProjectKind::Home))?;
        Some(Target {
            project: Some(p.id.clone()),
            cwd: p
                .worktrees
                .iter()
                .find(|w| w.main)
                .map_or_else(|| p.root.clone(), |w| w.path.clone()),
        })
    }

    /// The git project a new worktree goes in: the selected shell's,
    /// agent's or automation's, else the first. A folder project has none.
    pub fn new_worktree_project(&self, selected: Option<Selection>) -> Option<&ProjectGroup> {
        let own = selected.and_then(|s| self.project_of(s));
        (self.projects.iter().find(|p| Some(&p.id) == own))
            .filter(|p| p.kind.is_git())
            .or_else(|| self.projects.iter().find(|p| p.kind.is_git()))
    }
}

/// Where a new agent starts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Target {
    pub project: Option<ProjectId>,
    pub cwd: String,
}

#[cfg(test)]
pub(crate) mod tests {
    use Selection::{Agent, Terminal};
    use chasm_protocol::DaemonRow;

    use super::*;
    use crate::fixtures::*;

    #[test]
    fn an_agent_says_the_setup_its_prompts_wait_on() {
        use chasm_protocol::WorktreeOpState;
        let op = |n: u8, session: Option<u8>, state| {
            let action: ActionId = format!("01JEB6Q8Z3M4N5P6Q7R8S9T1{n:02}").parse().unwrap();
            Row::WorktreeOp(Box::new(WorktreeOpRow {
                session: session.map(id),
                ..setup_row(action, "/a/fix", state)
            }))
        };
        let rows = [
            project("p", "alpha", "/a"),
            worktree("p", "/a", Some("main"), true),
            worktree("p", "/a/fix", Some("fix"), false),
            session(1, "/a", Some("p"), SessionStatus::Idle {}),
            session(2, "/a", Some("p"), SessionStatus::Idle {}),
            session(3, "/a", Some("p"), SessionStatus::Idle {}),
            op(1, Some(1), WorktreeOpState::Stopping {}),
            op(2, Some(2), WorktreeOpState::Interrupted {}),
            // One that made no session holds none. A worktree says its latest.
            op(3, None, WorktreeOpState::Running {}),
        ];
        let model = SidebarModel::build_placed(&rows);
        let setups: Vec<_> = model.agents().map(|a| a.setup).collect();
        assert_eq!(
            setups,
            [Some(Setup::Running), Some(Setup::Interrupted), None]
        );
        let latest = model.setup_in(&WorktreeRef {
            project: ProjectId("p".into()),
            path: "/a/fix".into(),
        });
        assert_eq!(latest.map(Setup::of), Some(Setup::Running));
    }

    #[test]
    fn only_the_same_profile_can_reuse_a_filtered_archive() {
        let archived = |n, profile: &str| {
            let mut row = of(profile, session(n, "/a", None, ended_status()));
            let Row::Session(s) = &mut row else {
                unreachable!()
            };
            s.disposition = Some(Disposition::Archived { since_ms: 10 });
            row
        };
        let rows = [archived(1, "home"), archived(2, "work")];
        let all = SidebarModel::build(&rows);
        let home = all.scoped("home");
        let again = all.scoped_with("home", Some(&home));
        assert!(std::ptr::eq(
            home.agent(id(1)).unwrap(),
            again.agent(id(1)).unwrap()
        ));
        let work = all.scoped_with("work", Some(&home));
        assert_eq!(work.archived.len(), 1);
        assert!(work.agent(id(1)).is_none());
        assert!(work.agent(id(2)).is_some());
        assert!(work.hidden.sessions.contains(&id(1)));
    }

    #[test]
    fn a_scoped_model_lists_one_profiles_rows() {
        let waiting = |row: Row| match row {
            Row::Session(s) => Row::Session(SessionSummary {
                effective_attention: Some(chasm_protocol::EffectiveAttention {
                    rank: AttentionRank::NeedsYou,
                    reason: chasm_protocol::AttentionReason::Question {},
                    cause_id: "q".into(),
                    cause_ms: 1,
                }),
                ..s
            }),
            row => row,
        };
        let rows = [
            Row::Daemon(DaemonRow {
                profiles: vec![profile_row("home", "Home"), profile_row("work", "Work")],
                phase: DaemonPhase::Ready {},
                harnesses: Vec::new(),
                usage: Vec::new(),
                plugin_problem: None,
                disk_full: false,
            }),
            of("home", project("p1", "alpha", "/a")),
            worktree("p1", "/a", Some("main"), true),
            of("work", project("p2", "beta", "/b")),
            worktree("p2", "/b", Some("main"), true),
            project("p3", "gamma", "/c"),
            worktree("p3", "/c", Some("main"), true),
            of("home", session(1, "/a", Some("p1"), SessionStatus::Idle {})),
            of(
                "work",
                waiting(session(2, "/b", Some("p2"), SessionStatus::Idle {})),
            ),
            // Home's, in Work's project.
            of("home", session(3, "/b", Some("p2"), SessionStatus::Idle {})),
            of("work", session(4, "/x", None, SessionStatus::Idle {})),
            terminal(5, "p2", "/b", TerminalKind::Shell),
            terminal(6, "p2", "/b", TerminalKind::Popup),
            terminal(7, "p1", "/a", TerminalKind::Popup),
        ];
        let all = SidebarModel::build_placed(&rows);
        assert!(all.multi());
        assert_eq!(all.counts("work"), (1, 2));
        assert_eq!(all.counts("home"), (0, 2));
        assert_eq!(all.profile_of(Agent(id(2))), Some("work"));
        assert_eq!(all.profile_of(Terminal(tid(5))), Some("work"));
        assert_eq!(all.profile_of(Terminal(tid(7))), Some("home"));

        let home = all.scoped("home");
        let names: Vec<_> = home.projects.iter().map(|p| p.name.as_str()).collect();
        // A project with no profile yet shows in every profile.
        assert_eq!(names, ["alpha", "gamma"]);
        assert_eq!(titles(&home.projects[0].worktrees[0].agents), [id(1)]);
        assert_eq!(titles(&home.other), [id(3)]);
        let elsewhere = &home.other[0];
        assert_eq!(elsewhere.project, None);
        assert_eq!(
            elsewhere.elsewhere,
            Some(("beta".to_owned(), "Work".to_owned()))
        );
        assert!(home.shell(tid(5)).is_none());
        assert_eq!(shells(&home.popups), [tid(7)]);
        assert_eq!(home.scope.as_deref(), Some("home"));
        assert_eq!(
            home.hidden.projects.iter().collect::<Vec<_>>(),
            [&ProjectId("p2".into())]
        );
        assert_eq!(
            home.hidden.sessions.iter().copied().collect::<Vec<_>>(),
            [id(2), id(4)]
        );

        let work = all.scoped("work");
        let names: Vec<_> = work.projects.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(names, ["beta", "gamma"]);
        assert_eq!(titles(&work.projects[0].worktrees[0].agents), [id(2)]);
        assert_eq!(titles(&work.other), [id(4)]);
        assert!(work.shell(tid(5)).is_some());
        assert_eq!(shells(&work.popups), [tid(6)]);
    }

    fn shells(rows: &[ShellRow]) -> Vec<TerminalId> {
        rows.iter().map(|s| s.id).collect()
    }

    #[test]
    fn groups_shells_by_the_worktree_they_were_created_in() {
        let rows = [
            project("p1", "alpha", "/a"),
            worktree("p1", "/a", Some("main"), true),
            worktree("p1", "/a-wt/fix", Some("fix"), false),
            session(1, "/a", Some("p1"), SessionStatus::Idle {}),
            terminal(3, "p1", "/a-wt/fix", TerminalKind::Shell),
            terminal(1, "p1", "/a-wt/fix", TerminalKind::Shell),
            terminal(2, "p1", "/a", TerminalKind::Shell),
            terminal(4, "p1", "/a", TerminalKind::Popup),
            terminal(5, "p1", "/a-wt/gone", TerminalKind::Shell),
            terminal(6, "nope", "/x", TerminalKind::Shell),
        ];
        let model = SidebarModel::build_placed(&rows);
        let alpha = &model.projects[0];
        assert_eq!(shells(&alpha.worktrees[0].shells), [tid(2)]);
        // An agent-free worktree lists its shells, oldest first.
        assert!(alpha.worktrees[1].agents.is_empty());
        assert_eq!(shells(&alpha.worktrees[1].shells), [tid(1), tid(3)]);
        assert_eq!(shells(&alpha.loose_shells), [tid(5)]);
        assert_eq!(shells(&model.other_shells), [tid(6)]);
        // A shell of an unregistered project names none.
        let target = model
            .new_agent_target_in(Some(Terminal(tid(6))), |_| true)
            .unwrap();
        assert_eq!((target.project, target.cwd.as_str()), (None, "/x"));
        // Popups aren't listed.
        assert!(model.shell(tid(4)).is_none());
        assert_eq!(model.shell(tid(1)).unwrap().name(), "zsh");
        // A shell's worktree is where new agents and worktrees go.
        let target = model
            .new_agent_target_in(Some(Terminal(tid(3))), |_| true)
            .unwrap();
        assert_eq!(target.cwd, "/a-wt/fix");
        assert_eq!(
            model
                .new_worktree_project(Some(Terminal(tid(3))))
                .unwrap()
                .name,
            "alpha"
        );
    }

    #[test]
    fn popups_are_kept_per_worktree_and_found_from_the_selection() {
        let mut ended = terminal(7, "p1", "/a", TerminalKind::Popup);
        if let Row::Terminal(t) = &mut ended {
            t.lifecycle = TerminalLifecycle::Exited {
                status: Some(0),
                signal: None,
            };
        }
        let rows = [
            project("p1", "alpha", "/a"),
            worktree("p1", "/a", Some("main"), true),
            worktree("p1", "/a-wt/fix", Some("fix"), false),
            session(1, "/a-wt/fix", Some("p1"), SessionStatus::Idle {}),
            session(2, "/elsewhere", Some("p1"), SessionStatus::Idle {}),
            terminal(1, "p1", "/a", TerminalKind::Shell),
            terminal(4, "p1", "/a", TerminalKind::Popup),
            ended,
        ];
        let model = SidebarModel::build_placed(&rows);
        let wt = |path: &str| WorktreeRef {
            project: ProjectId("p1".into()),
            path: path.into(),
        };
        // The live popup wins over a newer ended one.
        assert_eq!(model.popups.len(), 1);
        assert_eq!(model.popup(&wt("/a")).unwrap().id, tid(4));
        assert!(model.popup(&wt("/a-wt/fix")).is_none());
        assert_eq!(
            model.selected_worktree(Some(Terminal(tid(1)))),
            Some(wt("/a"))
        );
        assert_eq!(
            model.selected_worktree(Some(Agent(id(1)))),
            Some(wt("/a-wt/fix"))
        );
        // An agent outside every worktree has none.
        assert_eq!(model.selected_worktree(Some(Agent(id(2)))), None);
        assert_eq!(model.selected_worktree(None), None);
    }

    fn titles(agents: &[AgentRow]) -> Vec<SessionId> {
        agents.iter().map(|a| a.id).collect()
    }

    #[test]
    fn a_new_agent_goes_in_the_selected_agents_worktree() {
        let rows = [
            project("p1", "alpha", "/a"),
            project("p2", "beta", "/b"),
            worktree("p1", "/a", Some("main"), true),
            worktree("p1", "/a-wt/fix", Some("fix"), false),
            session(1, "/a-wt/fix/src", Some("p1"), SessionStatus::Idle {}),
            session(2, "/elsewhere", None, SessionStatus::Idle {}),
            session(3, "/b/sub", Some("p2"), SessionStatus::Idle {}),
            session(
                4,
                "/b/old",
                Some("p2"),
                crate::sidebar::model::ended_status(),
            ),
        ];
        let model = SidebarModel::build_placed(rows.iter());
        let target = |s| model.new_agent_target_in(s, |_| true).unwrap();
        assert_eq!(target(Some(Agent(id(1)))).cwd, "/a-wt/fix");
        assert_eq!(
            target(Some(Agent(id(1)))).project,
            Some(ProjectId("p1".into()))
        );
        assert_eq!(target(Some(Agent(id(2)))).cwd, "/elsewhere");
        assert_eq!(target(Some(Agent(id(2)))).project, None);
        // Outside any worktree of its project, its own directory.
        assert_eq!(target(Some(Agent(id(3)))).cwd, "/b/sub");
        assert_eq!(target(None).cwd, "/a");
        // An ended session still places it.
        assert_eq!(target(Some(Agent(id(4)))).cwd, "/b/old");
        assert_eq!(
            model.new_worktree_project(Some(Agent(id(4)))).unwrap().name,
            "beta"
        );
        assert_eq!(
            model.new_worktree_project(Some(Agent(id(3)))).unwrap().name,
            "beta"
        );
        assert_eq!(
            model.new_worktree_project(Some(Agent(id(2)))).unwrap().name,
            "alpha"
        );
    }

    #[test]
    fn a_new_agent_never_goes_to_a_project_that_is_not_listed() {
        let mut home = project("h", "Home", "/home/me");
        if let Row::Project(p) = &mut home {
            p.kind = ProjectKind::Home;
        }
        let rows = [
            project("p1", "alpha", "/a"),
            worktree("p1", "/a", Some("main"), true),
            project("p2", "beta", "/b"),
            worktree("p2", "/b", Some("main"), true),
            home,
            worktree("h", "/home/me", None, true),
        ];
        let model = SidebarModel::build_placed(&rows);
        // The first project that is listed, not the first project.
        let t = model.new_agent_target_in(None, |p| p.id.0 == "p2").unwrap();
        assert_eq!(t.cwd, "/b");
        // None listed: Home, as the empty state offers.
        let t = model.new_agent_target_in(None, |_| false).unwrap();
        assert_eq!(t.cwd, "/home/me");
        // Neither listed nor a Home: nowhere.
        let rows = [
            project("p1", "alpha", "/a"),
            worktree("p1", "/a", Some("main"), true),
        ];
        let model = SidebarModel::build_placed(&rows);
        assert!(model.new_agent_target_in(None, |_| false).is_none());
    }

    #[test]
    fn groups_agents_by_project_and_worktree() {
        let rows = vec![
            project("p2", "zeta", "/src/zeta"),
            project("p1", "Alpha", "/private/tmp/alpha"),
            worktree("p1", "/private/tmp/alpha-wt/fix", Some("fix"), false),
            worktree("p1", "/private/tmp/alpha", Some("main"), true),
            worktree("p1", "/private/tmp/alpha-wt/auth", Some("Auth"), false),
            worktree("p1", "/private/tmp/alpha/nested", None, false),
            worktree("p2", "/src/zeta", Some("main"), true),
            // Where chasmd found an unresolved cwd: by the worktree it
            // names, not by the cwd.
            match session(
                1,
                "/tmp/alpha-wt/fix/src",
                Some("p1"),
                SessionStatus::Working {},
            ) {
                Row::Session(s) => Row::Session(SessionSummary {
                    worktree: Some(WorktreeRef {
                        project: ProjectId("p1".into()),
                        path: "/private/tmp/alpha-wt/fix".into(),
                    }),
                    ..s
                }),
                _ => unreachable!(),
            },
            session(2, "/private/tmp/alpha", Some("p1"), SessionStatus::Idle {}),
            // The innermost worktree wins.
            session(
                3,
                "/private/tmp/alpha/nested/x",
                Some("p1"),
                SessionStatus::Blocked {},
            ),
            // A sibling with a common prefix is no match.
            session(
                4,
                "/private/tmp/alpha-old",
                Some("p1"),
                SessionStatus::New {},
            ),
            session(5, "/home/x", None, SessionStatus::Idle {}),
            session(6, "/private/tmp/alpha", Some("p1"), ended_status()),
            match session(8, "/private/tmp/alpha", Some("p1"), ended_status()) {
                Row::Session(s) => Row::Session(SessionSummary {
                    disposition: Some(Disposition::Archived { since_ms: 1 }),
                    ..s
                }),
                _ => unreachable!(),
            },
            session(
                7,
                "/src/zeta",
                Some("p2"),
                SessionStatus::Failed {
                    message: "boom".into(),
                },
            ),
            Row::Daemon(DaemonRow {
                profiles: Vec::new(),
                phase: DaemonPhase::Ready {},
                harnesses: Vec::new(),
                usage: Vec::new(),
                plugin_problem: None,
                disk_full: false,
            }),
        ];
        let model = SidebarModel::build_placed(&rows);
        let names: Vec<_> = model.projects.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(names, ["Alpha", "zeta"]);
        let alpha = &model.projects[0];
        let labels: Vec<_> = alpha.worktrees.iter().map(|w| w.label.as_str()).collect();
        assert_eq!(labels, ["main", "Auth", "fix", "nested"]);
        // Listed with a process or not.
        assert_eq!(titles(&alpha.worktrees[0].agents), [id(2), id(6)]);
        assert_eq!(titles(&alpha.worktrees[1].agents), []);
        assert_eq!(titles(&alpha.worktrees[2].agents), [id(1)]);
        assert_eq!(titles(&alpha.worktrees[3].agents), [id(3)]);
        assert_eq!(titles(&alpha.loose), [id(4)]);
        assert_eq!(titles(&model.projects[1].worktrees[0].agents), [id(7)]);
        assert_eq!(titles(&model.other), [id(5)]);
        assert_eq!(model.daemon, Some(DaemonPhase::Ready {}));
        // Archived sessions aren't listed, but a pane may still show one.
        assert_eq!(model.agents().count(), 7);
        assert!(model.agents().all(|a| a.id != id(8)));
        assert!(model.agent(id(8)).unwrap().archived());
    }

    #[test]
    fn a_session_of_an_unknown_project_is_other() {
        let rows = vec![session(1, "/x", Some("gone"), SessionStatus::Idle {})];
        let model = SidebarModel::build_placed(&rows);
        assert_eq!(titles(&model.other), [id(1)]);
        assert_eq!(model.other[0].title, UNTITLED);
    }

    #[test]
    fn side_chats_and_automation_runs_are_listed_nowhere_but_are_found() {
        for role in [
            SessionRole::SideChat { of: id(1) },
            SessionRole::AutomationRun {},
        ] {
            let side = matches!(role, SessionRole::SideChat { .. });
            let unlisted = |n: u8, cwd: &str, project: Option<&str>, archived: bool| {
                let mut row = session(n, cwd, project, SessionStatus::Working {});
                if let Row::Session(s) = &mut row {
                    s.role = role;
                    if !side {
                        s.title = Some("Nightly check".into());
                    }
                    s.disposition = archived.then_some(Disposition::Archived { since_ms: 0 });
                }
                row
            };
            let rows = vec![
                project("p1", "alpha", "/a"),
                worktree("p1", "/a", Some("main"), true),
                session(1, "/a", Some("p1"), SessionStatus::Idle {}),
                unlisted(2, "/a", Some("p1"), false),
                unlisted(3, "/elsewhere", None, false),
                unlisted(4, "/a", Some("p1"), true),
            ];
            let model = SidebarModel::build(&rows);
            for scoped in [&model, &model.scoped("")] {
                let listed: Vec<_> = (scoped.agents().chain(&scoped.archived))
                    .map(|a| a.id)
                    .collect();
                assert_eq!(listed, [id(1)], "only the parent is listed");
                assert_eq!(scoped.counts("").1, 1);
                for n in [2, 3, 4] {
                    let found = scoped.agent(id(n)).expect("found, also when archived");
                    assert_eq!(found.role, role);
                    let title = if side { SIDE_CHAT } else { "Nightly check" };
                    assert_eq!(found.title, title);
                }
                let open: Vec<_> = scoped.side_chats_of(id(1)).map(|a| a.id).collect();
                let of_parent = if side { vec![id(2), id(3)] } else { vec![] };
                assert_eq!(open, of_parent, "the parent's, archived aside");
                assert!(scoped.side_chats_of(id(2)).next().is_none());
            }
        }
    }
}
