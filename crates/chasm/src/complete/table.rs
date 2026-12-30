//! Which values each argument takes.

use clap::Arg;

/// What an argument's values are, for [`super::values::find`] to look up.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Values {
    /// Text of the user's own, a number, or an ID nothing lists: Tab
    /// offers nothing.
    Free,
    File,
    Dir,
    /// A directory in a project, the registered projects' first.
    ProjectPath,
    /// A worktree's directory, those chasmd lists first.
    WorktreePath,
    /// An agent by its address: `<agent>#<turn>` too for `agent read`.
    Agent,
    AgentTurn,
    /// An agent waiting for an answer.
    WaitingAgent,
    ArchivedAgent,
    /// An agent, or a worktree by its name.
    AgentOrWorktree,
    /// An agent, or a past session as `<harness>:<id>`.
    Past,
    /// A past session or an archived agent.
    Resumable,
    /// A session by its whole ID.
    Session,
    /// [`Self::Session`], or `current`.
    SessionOrCurrent,
    /// The number of one of the agent's open requests.
    RequestNumber,
    /// The options of the agent's open question.
    Choice,
    Wakeup,
    Automation,
    ReportKind,
    AgentMode,
    Watch,
    /// A worktree as `chasm agent` names it.
    Worktree,
    /// A worktree of the project here, as `chasm worktree` names it.
    LocalWorktree,
    /// [`Self::LocalWorktree`], or the main worktree.
    AnyLocalWorktree,
    ProjectName,
    ProjectId,
    /// A branch a new worktree can check out.
    Checkout,
    Branch,
    Tag,
    Revision,
    /// The commit checked out here.
    Head,
    PullRequest,
    Snapshot,
    CleanupReason,
    Harness,
    Preset,
    Model,
    Effort,
    Profile,
    Terminal,
    Pane,
    Window,
    Divider,
    DocsPage,
    Release,
    DevServer,
    Topic,
    /// A status bar item by its program's file.
    StatusItem,
    /// One of those, or of Chasm's own parts of the bar.
    StatusEntry,
    /// What can be clicked in the status bar item named.
    StatusPiece,
    /// For `chasm ctl act`: what a session's live state names.
    Run,
    Turn,
    Request,
    Task,
    Queued,
    QueuedEdit,
    Stashed,
    Intent,
    WorktreeOp,
    WorktreeAttempt,
    JobPid,
    JobStart,
}

/// The values of `arg` of the command `path`, given without `chasm`;
/// `None` if nobody decided.
pub fn values(path: &[&str], arg: &Arg) -> Option<Values> {
    use Values::*;
    let id = arg.get_id().as_str();
    Some(match (path, id) {
        (["agent", "read"], "agent") => AgentTurn,
        (["agent", "approve" | "deny" | "answer"], "agent") => WaitingAgent,
        (["agent", "restore"], "agent") => ArchivedAgent,
        (["agent", "remove"], "agent") => AgentOrWorktree,
        (["agent", "resume"], "reference") => Resumable,
        (["agent", "ci", "watch"], "takeover") => Session,
        (["agent", "ci", "watch"], "head") => Head,
        (["agent", "ci", "watch"], "after_run" | "run") => Free,
        (["agent", "ci", "watch"], "branch") => Branch,
        (["agent", "ci", "watch"], "tag") => Tag,
        (["agent", "answer"], "choices") => Choice,
        (["agent", _], "request") => RequestNumber,
        (["agent", _], "agents") => Agent,
        (["agent", "wakeup", "rm"], "wakeup") => Wakeup,
        (["agent", "watch", ..], "watch" | "replaces") => Watch,
        (["agent" | "browser", ..], "agent") => Agent,
        (["agent", "new" | "move"], "worktree") => Worktree,
        (["agent", ..], "project") => ProjectName,
        (["agent", "handoff"], "to") => Harness,
        (["history", "show"], "reference") => Past,

        (["device", _], "app") => File,
        (["device", "build"], "project" | "workspace") => Dir,
        (["device", "build"], "scheme" | "configuration" | "module" | "variant" | "extra") => Free,
        (["device", "bases", "add"], "app") => File,
        (["device", _], "base") => Free,
        (["device", _], "bundle" | "env" | "args") => Free,
        (["device", "screenshot"], "file") | (["device", "type"], "from") => File,
        (
            ["device", _],
            "target" | "on" | "text" | "key" | "url" | "why" | "hold" | "until" | "expect"
            | "expect_gone" | "limit" | "since" | "find" | "lines",
        ) => Free,
        (["device", "bases", _], "id" | "device_model" | "system" | "ios" | "android") => Free,
        (["device", _], "worktree") => WorktreePath,

        (["add"] | ["worktree", "add"], "branch") => Checkout,
        (["agent", "new"], "branch") => Checkout,
        (["worktree", "merge"], "into") => Branch,
        (["agent", "move"] | ["ctl", "act", "move-session"], "branch") => Free,
        (["worktree", "set-base"], "rev") => Revision,
        (["worktree", "rebase"], "onto") => Revision,
        (_, "base") => Revision,
        (_, "pr") => PullRequest,
        (["worktree", "restore"] | ["ctl", "act", "restore-worktree"], "snapshot") => Snapshot,
        (["worktree", "clean"], "include") => CleanupReason,
        (["worktree", "path"], "worktree") => AnyLocalWorktree,
        (["worktree", _], "worktree") => LocalWorktree,

        (["pane" | "ctl", ..] | ["terminal", _], "worktree") => WorktreePath,
        (["pane", ..] | ["ctl", "layout", _], "agent") => Session,
        (_, "terminal") => Terminal,
        (["pane", "swap"] | ["ctl", "layout", "swap"], "a" | "b") => Pane,
        (_, "pane" | "beside") => Pane,
        (["ctl", "layout", "move"], "before") => Window,
        (_, "window") => Window,
        (_, "divider") => Divider,

        (["ctl", "act", "rename-project" | "set-project-icon"], "project") => ProjectId,
        (_, "project_id") => ProjectId,
        (["ctl", "act", "hand-over"], "to") => Harness,
        (["ctl", "act", "ensure-global-popup"], "profile") => Profile,
        (["ctl", "act", _], "op") => WorktreeOp,
        (["ctl", "act", _], "attempt") => WorktreeAttempt,
        (["ctl", "act", _], "pid") => JobPid,
        (["ctl", "act", _], "start_us") => JobStart,
        (["ctl", "act", "reopen-terminal"], "run") => Free,
        (["ctl", "act", _], "run") => Run,
        (["ctl", "act", _], "n") => Turn,
        (["ctl", "act", _], "request") => Request,
        (["ctl", "act", _], "task") => Task,
        (["ctl", "act", "new-worktree"], "prompt") => Free,
        (["ctl", "act", _], "prompt" | "anchor") => Queued,
        (["ctl", "act", _], "stash") => Stashed,
        (["ctl", "act", _], "edit") => QueuedEdit,
        (["ctl", "act", _], "intent") => Intent,
        (["ctl", "profile", _], "profile") => Profile,
        (["ctl", "session", "info"], "session") => SessionOrCurrent,
        (["ctl", ..], "session") => Session,
        (["ctl", "watch"], "topic") => Topic,

        (["statusbar", "on" | "off"], "item") => StatusEntry,
        (["statusbar", _], "item") => StatusItem,
        (["statusbar", "click"], "id") => StatusPiece,

        (["docs"], "page") => DocsPage,
        (["changelog"], "since") => Release,
        (["browser", "open"], "url") => DevServer,

        (["automation", _], "automation") => Automation,
        (["automation", _], "project") => ProjectName,
        (["automation", "report"], "kind") => ReportKind,
        (["automation", _], "mode") => AgentMode,
        (["automation", _], "on" | "in" | "again") => Free,
        (_, "harness") => Harness,
        (_, "preset") => Preset,
        (_, "model") => Model,
        (_, "effort") => Effort,
        // The app fills these in over SSH.
        (
            ["bridge"],
            "channel"
            | "store_id"
            | "run"
            | "transfer_upload"
            | "transfer_download"
            | "transfer_kind"
            | "expected_bytes"
            | "expected_sha256"
            | "max_bytes"
            | "offset"
            | "heartbeat_ms"
            | "heartbeat_timeout_ms"
            | "write_timeout_ms",
        ) => Free,

        (["open"] | ["ctl", "profile", _], "path") => ProjectPath,
        (["ctl", "project", "rename"], "path") => ProjectPath,
        (["ctl", "act", "set-project-icon"] | ["browser", "screenshot"], "path") => File,
        (_, "project") => ProjectPath,
        (_, "cwd" | "root" | "path") => Dir,
        (_, "file" | "image") => File,

        // The user's own words, and code.
        (
            _,
            "prompt" | "text" | "name" | "title" | "message" | "reason" | "question" | "purpose"
            | "search" | "query" | "words" | "command" | "code" | "json" | "emoji" | "answers"
            | "target" | "ui_state",
        ) => Free,
        // What only the page, or only the agent's transcript, holds.
        (["browser", ..], "element" | "key" | "expect" | "expect_gone") => Free,
        (["ctl", "act", _], "at" | "to" | "resume" | "token") => Free,
        // Actions, revisions and places that a command printed.
        (
            _,
            "action_id" | "rewind" | "snooze" | "archive" | "rev" | "draft_rev" | "base_rev"
            | "consumes_rev" | "after" | "scope",
        ) => Free,
        (["ctl", "fetch"], "request") => Free,
        (["ctl", "stop-run"], "run") => Free,
        // Numbers, times and sizes.
        (
            _,
            "timeout" | "turns" | "lines" | "limit" | "days" | "from" | "tail" | "before"
            | "now_ms" | "until_ms" | "every" | "cron" | "inside" | "at" | "expires_in"
            | "max_runs" | "size" | "width" | "height" | "permille",
        ) => Free,
        _ => return None,
    })
}
