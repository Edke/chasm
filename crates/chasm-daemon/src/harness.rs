//! What chasmd does differently per harness, behind one [`HarnessDriver`]
//! per agent it can run: the agent's command line, the bytes it writes to
//! the agent, the mapper that reads the agent's output back, and what it
//! keeps of a run once it ended. Everything else (the outbox, runs,
//! projection, recovery) is the same for every harness.
//!
//! A session's harness is fixed once it first runs ([`session_harness`]).
//! [`startable`] refuses a harness chasmd can't start agents of, so no
//! session of one is created, and none of one gets a new run.

mod acp;
pub(crate) mod agy;
pub(crate) mod claude;
pub(crate) mod codex;
pub(crate) mod defaults;
pub(crate) mod opencode;
pub(crate) mod pi;

use std::collections::BTreeMap;
use std::fmt;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use chasm_model::PromptContent;
use chasm_model::{
    ActionId, AgentMode, AlwaysOffer, Harness, LiveState, Question, Request, RunMapper, RunSeq,
    TaskId, TurnCause,
};
use chasm_protocol::{Availability, HarnessRow, QuestionAnswer, Rejection};
use rusqlite::{Connection, OptionalExtension};
use serde_json::Value;

use crate::Shared;
use crate::profile::Profile;
use crate::resume::Check;
use crate::source::RunSource;
use std::sync::Arc;

/// Reads through the last newline within the file's length at open time.
/// Returns the next offset and the complete lines, starting at zero if the
/// file is shorter than the previous offset.
fn read_complete_lines(path: &Path, from: u64) -> Option<(u64, Vec<u8>)> {
    let file = std::fs::File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    if len == from {
        return None;
    }
    complete_lines(file, from, len)
}

fn complete_lines(mut file: std::fs::File, from: u64, len: u64) -> Option<(u64, Vec<u8>)> {
    let from = if len < from { 0 } else { from };
    file.seek(SeekFrom::Start(from)).ok()?;
    let mut bytes = Vec::new();
    file.take(len - from).read_to_end(&mut bytes).ok()?;
    let whole = bytes.iter().rposition(|&b| b == b'\n').map_or(0, |i| i + 1);
    bytes.truncate(whole);
    Some((from + whole as u64, bytes))
}

/// Claude's configuration directory in `env`: `$CLAUDE_CONFIG_DIR`, else
/// `~/.claude`.
pub(crate) fn claude_config(env: &BTreeMap<String, String>) -> PathBuf {
    Harness::Claude.config_dir_from_env(env, &home(env))
}

/// Pi's agent directory in `env`: `$PI_CODING_AGENT_DIR`, else
/// `~/.pi/agent`.
pub(crate) fn pi_agent_dir(env: &BTreeMap<String, String>) -> PathBuf {
    Harness::Pi.config_dir_from_env(env, &home(env))
}

/// Codex's home in `env`: `$CODEX_HOME`, else `~/.codex`.
pub(crate) fn codex_home(env: &BTreeMap<String, String>) -> PathBuf {
    Harness::Codex.config_dir_from_env(env, &home(env))
}

/// `$HOME` in `env`.
pub(crate) fn home(env: &BTreeMap<String, String>) -> PathBuf {
    PathBuf::from(
        env.get("HOME")
            .filter(|h| !h.is_empty())
            .map_or("/", String::as_str),
    )
}

/// One harness's side of chasmd. Implementations hold no state: per-run
/// state lives in the [`RunMapper`] and the database.
pub(crate) trait HarnessDriver: Sync {
    /// The agent's command line for a run whose environment is `env`,
    /// started as `launch` says.
    fn argv(
        &self,
        env: &BTreeMap<String, String>,
        plugins: &crate::plugin::Plugins,
        launch: Launch<'_>,
    ) -> Result<Vec<String>, String>;

    /// Per-run environment overlays applied after profile and directory settings.
    fn configure(
        &self,
        _env: &mut BTreeMap<String, String>,
        _plugins: &crate::plugin::Plugins,
    ) -> Result<(), String> {
        Ok(())
    }

    /// Variables every run of the agent gets, over chasmd's own.
    fn env(&self) -> &'static [(&'static str, &'static str)] {
        &[]
    }

    /// Why a new session of the harness can't run on this machine, if it
    /// can't: its agent isn't installed, say. `env` is chasmd's
    /// environment as a run gets it.
    fn unavailable(&self, _env: &BTreeMap<String, String>) -> Option<String> {
        None
    }

    /// Whether the agent takes `key` from chasmd's environment, besides the
    /// variables every child takes (see [`child_env`](crate::launch::child_env)):
    /// its login, config and API settings.
    fn inherits(&self, key: &str) -> bool;

    /// Substrings of a stdout line that ends a turn (see
    /// [`Intent::sync_markers`](chasm_run::session_dir::Intent::sync_markers)).
    fn sync_markers(&self) -> Vec<String>;

    /// Stdout lines the shim cuts down before it spools them (see
    /// [`Intent::redact`](chasm_run::session_dir::Intent::redact)).
    fn redactions(&self) -> Vec<chasm_run::session_dir::Redaction> {
        Vec::new()
    }

    /// A mapper for run `run`'s evidence.
    fn mapper(&self, run: RunSeq) -> Box<dyn RunMapper>;

    /// The whole output of tool call `id`, if `line`, a line of a run's
    /// stdout, carries it: the line a tool result's
    /// [`full`](chasm_model::ToolResult::full) points at.
    fn tool_output(&self, line: &[u8], id: &str) -> Option<String>;

    /// Image `index` of those in the result of tool call `id` that `line`
    /// holds.
    fn tool_image(&self, line: &[u8], id: &str, index: usize) -> Option<Vec<u8>>;

    /// Whether `id` can name one of the harness's sessions, to resume.
    fn valid_native_id(&self, id: &str) -> bool;

    /// What run `run` has to write before it takes prompts, given what
    /// its evidence shows so far (`live`).
    fn handshake(&self, _run: &RunCtx<'_>, _live: &LiveState) -> Next {
        Next::Ready
    }

    /// Whether a run opens the agent's session itself, so a session whose
    /// agent never named one can go on in a run that opens a new one.
    fn opens_sessions(&self) -> bool {
        false
    }

    /// Whether chasmd refuses the agent's requests it doesn't support by
    /// itself, rather than leaving them to the user to deny.
    fn refuses_unsupported(&self) -> bool {
        false
    }

    /// The write of a prompt of `content` (see [`crate::attach::content`])
    /// as outbox intent `intent`, carrying `action`; `session` is the
    /// agent's session the run opened, if its handshake names one. `None`
    /// if the run can't take one yet. Codex takes the session's `mode`
    /// here, [`AgentMode::Bypass`] when it skips approvals.
    fn prompt(
        &self,
        intent: &str,
        action: ActionId,
        content: &[PromptContent],
        session: Option<&str>,
        harness_env: &BTreeMap<String, String>,
        mode: AgentMode,
    ) -> Option<Vec<u8>>;

    /// The write of a prompt joining the running turn, which the agent
    /// named `turn` if it did; as [`HarnessDriver::prompt`] otherwise.
    /// `None` while it can't go yet.
    fn steer(
        &self,
        intent: &str,
        action: ActionId,
        content: &[PromptContent],
        session: Option<&str>,
        _turn: Option<&str>,
        harness_env: &BTreeMap<String, String>,
    ) -> Option<Vec<u8>> {
        self.prompt(
            intent,
            action,
            content,
            session,
            harness_env,
            AgentMode::Default,
        )
    }

    /// The write interrupting the running turn, started by `cause`, in the
    /// agent's session `session` as for [`HarnessDriver::prompt`]; `turn`
    /// is the agent's own ID of it, once it named it. `intent` is the
    /// outbox intent that carries it, so writing it again is the same
    /// request. `None` if the run can't take one.
    fn interrupt(
        &self,
        intent: &str,
        cause: &TurnCause,
        session: Option<&str>,
        turn: Option<&str>,
    ) -> Option<Vec<u8>>;

    /// Whether an interrupt leaves the agent waiting on the requests it
    /// has open, so chasm refuses them in the same write: an agent waiting
    /// on one can't stop.
    fn interrupt_refuses_requests(&self) -> bool {
        false
    }

    /// The write stopping background task `task`; `None` if the harness
    /// can't stop one.
    fn stop_task(&self, intent: &str, task: &TaskId) -> Option<Vec<u8>>;

    /// Whether the agent starts a turn of its own when a background
    /// subagent or command it left running ends
    /// ([`TurnCause::Task`](chasm_model::TurnCause::Task)), so a turn that
    /// ended with one running is no stopping point ([`crate::report`]).
    fn wakes_for_tasks(&self) -> bool {
        false
    }

    /// The write making `change` to the goal of the agent's session
    /// `session`, as for [`HarnessDriver::prompt`]; a new objective
    /// `replacing` the goal the session has. `None` if the harness takes
    /// no goals ([`HarnessCaps::goals`](chasm_model::HarnessCaps)), or the
    /// session isn't ready.
    fn goal(
        &self,
        _intent: &str,
        _change: &chasm_model::GoalChange,
        _replacing: bool,
        _session: Option<&str>,
    ) -> Option<Vec<u8>> {
        None
    }

    /// The write asking for the context breakdown after a turn; `None` if
    /// the harness can't tell.
    fn probe_context(&self, intent: &str) -> Option<Vec<u8>>;

    /// Whether and when an idle run of this harness should be compacted while
    /// its prompt cache is still warm, given its latest turn end, context
    /// size, and prompt cache metadata. `None` for harnesses without idle
    /// compaction, small contexts, or caches too short to wait for.
    fn idle_compact_window(
        &self,
        _last_turn_end_ms: i64,
        _context_tokens: u64,
        _cache: Option<chasm_model::PromptCache>,
    ) -> Option<IdleCompactWindow> {
        None
    }

    /// The stdin write that compacts an idle run for outbox `intent`; `None`
    /// for harnesses without idle compaction.
    fn idle_compact(&self, _intent: &str) -> Option<Vec<u8>> {
        None
    }

    /// Whether settled idle-compaction message ID `uuid` corresponds to an
    /// outbox row with `req_id`.
    fn idle_compact_matches(&self, _req_id: u128, _uuid: &str) -> bool {
        false
    }

    /// The write asking a running agent for the slash commands, skills
    /// and agents a prompt can name, for a harness that reports them only
    /// when asked; `None` otherwise.
    fn list_commands(&self, _intent: &str, _interactions: bool) -> Option<Vec<u8>> {
        None
    }

    /// How chasmd lists the commands a prompt can name in `cwd` without a
    /// run of a session, by starting the agent only to ask it; `env` is
    /// the agent's as a run gets it. `None` if the harness can't be asked
    /// so.
    fn command_probe(
        &self,
        _env: &BTreeMap<String, String>,
        _plugins: &crate::plugin::Plugins,
        _cwd: &Path,
    ) -> Option<crate::slash::Probe> {
        None
    }

    /// The files and directories whose change can change what
    /// [`HarnessDriver::command_probe`] lists in `cwd`.
    fn command_sources(&self, _env: &BTreeMap<String, String>, _cwd: &Path) -> Vec<PathBuf> {
        Vec::new()
    }

    /// Whether the agent answers each [`choose`](Self::choose) write, and
    /// may still be applying one as it takes later writes: chasm then gives
    /// it one choice at a time and holds its prompts until it answered
    /// ([`LiveState::choices_answered`](chasm_model::LiveState)).
    fn answers_choices(&self) -> bool {
        false
    }

    /// Whether the agent, as chasm runs it, starts every session on a model
    /// and effort of its own instead of those its settings name, which
    /// chasm then gives it as choices. A session that a `/clear` opens
    /// starts so too, and is given the choices again.
    fn ignores_settings(&self) -> bool {
        false
    }

    /// The write giving the agent `choice` for its next turn, in the
    /// agent's session `session` as for [`HarnessDriver::prompt`]; `None`
    /// if chasm can't give it one, or not yet.
    fn choose(
        &self,
        _intent: &str,
        _choice: Choice<'_>,
        _session: Option<&str>,
    ) -> Option<Vec<u8>> {
        None
    }

    /// Whether approving a call of `tool` takes the agent out of plan
    /// mode.
    fn ends_plan(&self, _tool: &str) -> bool {
        false
    }

    /// The write answering the agent's request `req`, `provider` by its
    /// own ID, with `reply`; `None` if `reply` isn't one the request
    /// takes, such as another harness's always-allow offer.
    fn reply(&self, provider: &str, req: &Request, reply: Reply<'_>) -> Option<Vec<u8>>;

    /// The write sending the call that request `provider` asks about back
    /// to the agent, which flagged it for `reason`: a denial that reads as
    /// chasm's own, and leaves the turn running. `None` for a harness whose
    /// requests are never
    /// [flagged](chasm_model::Request::Approval::flagged).
    fn send_back(&self, _provider: &str, _reason: &str) -> Option<Vec<u8>> {
        None
    }

    /// Checks that the harness can still resume its session `native`, last
    /// run by `session`, restoring what it needs if it can: the check, a
    /// note on it, and the length of the transcript checked, if any.
    fn resume_check(
        &self,
        shared: &Shared,
        session: &str,
        native: &str,
    ) -> Result<(Check, String, Option<u64>), String>;

    /// Makes the harness's session `native` one of `cwd`, for a harness that
    /// keeps a session's directory itself and goes on in that one wherever it
    /// is run. Called before the first run of a session in the worktree it
    /// moved to, with the run's environment; may be called again if the run
    /// didn't start.
    fn relocate(
        &self,
        _env: &BTreeMap<String, String>,
        _native: &str,
        _cwd: &Path,
    ) -> Result<(), String> {
        Ok(())
    }

    /// Whether a new run in `profile` can fork the agent's session
    /// `native` of chasm session `session` (empty for one chasm never ran)
    /// at `at`, the profile's harness files holding it; restores what the
    /// fork needs if it can. `Err` says why not. A harness that can't fork
    /// there refuses.
    fn fork_check(
        &self,
        _shared: &Shared,
        _profile: &crate::profile::Profile,
        _session: &str,
        _native: &str,
        at: ForkAt<'_>,
    ) -> Result<(), String> {
        Err(match at {
            ForkAt::Reply(_) => "the agent can't continue from a reply".to_owned(),
            ForkAt::Whole => "the agent can't fork its sessions".to_owned(),
        })
    }

    /// Where a new run continues the agent's session `native` of chasm
    /// session `session` to have the conversation before `prompt` and
    /// nothing after: a position for a fork as [`HarnessDriver::fork_check`]
    /// takes, or `None` to start afresh: the prompt was the first, or the
    /// agent can't load what came before it any more. `Err` says why it
    /// can't.
    fn rewind_point(
        &self,
        _shared: &Shared,
        _session: &str,
        _native: &str,
        _prompt: &Prompt<'_>,
    ) -> Result<Option<String>, String> {
        Err("the agent can't go back to an earlier prompt".to_owned())
    }

    /// For `prompt`, which chasm sent while a turn of the agent's session
    /// `native` ran: whether it started a turn of its own after all, as
    /// one that reached the agent once that turn had nothing left to do.
    /// `None` if it joined the turn.
    fn own_turn(
        &self,
        _shared: &Shared,
        _session: &str,
        _native: &str,
        _prompt: &Prompt<'_>,
    ) -> Result<Option<OwnTurn>, String> {
        Ok(None)
    }

    /// Whether a rewind starts the agent afresh, with no way into its
    /// session at an earlier point: the next prompt then carries the
    /// conversation kept, as context ([`crate::carry`]).
    fn rewinds_afresh(&self) -> bool {
        false
    }

    /// Keeps what a resume of the ended `run` needs, once; `provider` is
    /// the harness session it reported, if any.
    fn capture(
        &self,
        db: &Connection,
        source: &RunSource,
        config: &chasm_config::Config,
        session: &str,
        run: RunSeq,
        provider: Option<&str>,
    ) -> Result<(), String> {
        let env = crate::profile::run_harness_env(db, source, config, session, run)?;
        let file = provider
            .filter(|p| self.valid_native_id(p))
            .and_then(|p| self.native_file(&env, p));
        crate::transcripts::record_linked(db, session, run, provider, file.as_deref())
    }

    /// The file the harness keeps its session `id` in, with `env`, for one
    /// whose own file is what a resume reads: [`capture`](Self::capture)
    /// then records where it is, without copying it.
    fn native_file(&self, _env: &BTreeMap<String, String>, _id: &str) -> Option<PathBuf> {
        None
    }

    /// Whether chasmd can offer a generated title while the turn started
    /// by `cause` is still running: the turn is one a prompt chasm wrote
    /// started or steered. The scheduler commits the dispatched prompt
    /// with that write's outbox row, so the title worker can read it by
    /// then. A turn the agent started itself, as after a handshake or a
    /// resume, doesn't qualify, so it can't spend the actor's one offer
    /// before the first prompt is sent.
    fn title_during_turn(&self, cause: &TurnCause) -> bool {
        matches!(
            cause,
            TurnCause::Prompt {
                action: Some(_),
                ..
            } | TurnCause::Steer { action: Some(_) }
        )
    }

    /// What reads the agent's own files beside `session`'s evidence, which
    /// `source` reads, for a harness that keeps something there its runs'
    /// output doesn't say: in the directories of the session's `profile`.
    /// `conversations` are the agent's sessions it has held
    /// ([`provider_sessions`]).
    fn observer(
        &self,
        _source: &Arc<RunSource>,
        _session: &str,
        _profile: &crate::profile::Profile,
        _conversations: Vec<String>,
    ) -> Option<Box<dyn Observer>> {
        None
    }
}

/// Reads what an agent keeps of its session in its own files: facts chasmd
/// shows beside the live state the evidence gives, which the projection
/// never holds. One per session actor.
pub(crate) trait Observer: Send {
    /// Reads what changed of the agent's session `provider`. Returns
    /// whether what [`Observer::apply`] adds changed. Cheap when nothing
    /// did, as it runs whenever the actor publishes.
    fn refresh(&mut self, provider: &str) -> bool;

    /// During decoding, a batch can defer work until the next timer refresh.
    fn refresh_streaming(&mut self, provider: &str, _now: std::time::Instant) -> bool {
        self.refresh(provider)
    }

    /// Adds what it read to `live`.
    fn apply(&self, live: &mut LiveState);

    /// The timeline scopes it reads, which the projection doesn't hold.
    fn observed(&self) -> Option<&dyn crate::publish::session::Observed> {
        None
    }
}

/// Where a fork continues the agent's session it forks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ForkAt<'a> {
    /// At a reply: its [`resume_at`].
    ///
    /// [`resume_at`]: chasm_model::ItemBody::AssistantText
    Reply(&'a str),
    /// All of it, as the agent last left it.
    Whole,
}

impl<'a> ForkAt<'a> {
    /// The fork point `session_forks.resume_at` holds: empty for the
    /// whole session.
    pub fn stored(at: &'a str) -> Self {
        match at {
            "" => Self::Whole,
            at => Self::Reply(at),
        }
    }

    /// As `session_forks.resume_at` holds it.
    pub fn to_stored(self) -> &'a str {
        match self {
            Self::Reply(at) => at,
            Self::Whole => "",
        }
    }
}

/// A prompt chasm sent, as a rewind goes back to it.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Prompt<'a> {
    pub action: ActionId,
    /// The run it was written to.
    pub run: RunSeq,
    /// The `obs_seq` of the write.
    pub seq: u64,
    /// The bytes the shim accepted for the prompt.
    pub payload: &'a [u8],
}

/// The turn a prompt sent while another ran started
/// ([`HarnessDriver::own_turn`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct OwnTurn {
    /// The `obs_seq` its run's evidence of the turn before ends ahead of,
    /// if the evidence shows that end.
    pub from: Option<u64>,
}

/// When an idle run should be compacted while its prompt cache is still warm.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct IdleCompactWindow {
    /// Earliest time (Unix ms) to send the compaction.
    pub start_ms: i64,
    /// Latest time (Unix ms) at which compacting is still worthwhile.
    pub latest_ms: i64,
    /// When the prompt cache expires (Unix ms): wake-ups due before this
    /// renew the cache.
    pub expires_ms: i64,
}

/// How a run starts.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Launch<'a> {
    /// The directory it runs in, where its session has moved from another.
    pub moved_to: Option<&'a Path>,
    /// The harness's session it continues.
    pub resume: Option<&'a str>,
    /// Where in `resume` it continues from, as a new session forked
    /// there: a [`HarnessDriver::fork_check`]ed position.
    pub fork_at: Option<ForkAt<'a>>,
    /// The session asks the user before the agent runs a tool, for a
    /// harness that can run tools without asking.
    pub ask_approvals: bool,
    /// Disable the harness's own idle compaction so Chasm's doesn't race it.
    pub disable_idle_compact: bool,
    /// True when starting the agent only to probe its commands and models.
    pub probe: bool,
    /// The rules the user allowed calls by in the session's earlier runs,
    /// which the run starts with.
    pub allow_rules: &'a [chasm_model::PermissionRule],
}

/// A run of a session, as the scheduler looks at it.
pub(crate) struct RunCtx<'a> {
    pub session: &'a str,
    pub run: RunSeq,
    pub cwd: &'a str,
    /// The harness's session the run continues, if any.
    pub resume: Option<&'a str>,
    /// Where the run forks `resume`, for a harness that forks in its
    /// handshake: the session is a fork, or was rewound, and its agent
    /// hasn't named a session of its own since.
    pub fork_at: Option<ForkAt<'a>>,
    /// The channel's guide bundles.
    pub plugins: &'a crate::plugin::Plugins,
    /// The approvals mode the run was launched with.
    pub ask_approvals: bool,
    /// Where the session's profile keeps the agent's files
    /// ([`crate::profile::Profile::harness_env`]).
    pub harness_env: &'a BTreeMap<String, String>,
}

/// What a run's handshake needs next.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Next {
    /// Nothing: the run takes prompts.
    Ready,
    /// Write `payload` as outbox intent `intent`, unless it is written
    /// already, and wait for the agent's answer. A step that couldn't be
    /// written stops the run as `Failed` does.
    Write { intent: String, payload: Vec<u8> },
    /// The handshake failed: the run can't take prompts and is stopped.
    Failed,
}

/// What the user chose for a session's next turns, as a run is given it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Choice<'a> {
    /// One of the models the harness's agent lists.
    Model(&'a str),
    /// One of its [`modes`](chasm_model::Harness::modes).
    Mode(chasm_model::AgentMode),
    /// One of its [`efforts`](chasm_model::Harness::efforts).
    Effort(&'a str),
    Speed(&'a str),
}

/// An answer to an agent's blocking request.
pub(crate) enum Reply<'a> {
    /// Approves; `mode`, for a request that [ends plan
    /// mode](HarnessDriver::ends_plan), is the mode the agent carries the
    /// plan out in.
    Approve {
        input: &'a Value,
        mode: Option<chasm_model::AgentMode>,
    },
    /// Approves, and takes the request's offer to allow calls like it.
    ApproveAlways {
        input: &'a Value,
        offer: &'a AlwaysOffer,
    },
    Deny {
        message: Option<&'a str>,
    },
    Answer {
        questions: &'a [Question],
        answers: &'a [QuestionAnswer],
    },
    /// Refuses a request chasm doesn't support.
    Refuse,
}

/// A harness chasmd can't run sessions of.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Unavailable {
    pub harness: Harness,
    pub reason: String,
}

impl fmt::Display for Unavailable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.reason)
    }
}

impl From<Unavailable> for Rejection {
    fn from(u: Unavailable) -> Self {
        Rejection::HarnessUnavailable {
            harness: u.harness,
            reason: u.reason,
        }
    }
}

/// The driver of `harness`, which projects its runs and speaks to its
/// agents. chasmd may still be unable to start new ones ([`startable`]).
pub(crate) fn driver(harness: Harness) -> &'static dyn HarnessDriver {
    match harness {
        Harness::Claude => &claude::Claude,
        Harness::OpenCode => &opencode::OpenCode,
        Harness::Agy => &agy::Agy,
        Harness::Pi => &pi::Pi,
        Harness::Codex => &codex::Codex,
    }
}

/// The driver of `harness`, if a new session of it can run on this
/// machine in `profile`: its agent is installed, say, and the profile
/// has what it needs.
pub(crate) fn startable(
    harness: Harness,
    profile: &Profile,
) -> Result<&'static dyn HarnessDriver, Unavailable> {
    let driver = driver(harness);
    if let Some(reason) = profile.unavailable(harness) {
        return Err(Unavailable { harness, reason });
    }
    let env = crate::launch::child_env(profile, None, std::env::vars_os(), |k| driver.inherits(k))
        .map_err(|reason| Unavailable { harness, reason })?;
    match driver.unavailable(&env) {
        None => Ok(driver),
        Some(reason) => Err(Unavailable { harness, reason }),
    }
}

/// Answers [`FetchReq::StartModels`](chasm_protocol::FetchReq::StartModels):
/// the models a new session of `harness` in `cwd` can start on, and the
/// one its agent's settings name. None for a harness chasm knows the
/// models of without its agent; `Internal` with why for one it can't
/// start in `cwd`'s profile.
pub(crate) fn start_models(
    shared: &Shared,
    harness: Harness,
    cwd: &Path,
) -> Result<chasm_protocol::FetchBody, chasm_protocol::FetchError> {
    if !harness.caps().reported_models {
        return Ok(chasm_protocol::FetchBody::StartModels {
            models: Vec::new(),
            default: None,
        });
    }
    let internal = |message: String| chasm_protocol::FetchError::Internal { message };
    let profile = crate::profile::for_new(shared, cwd).map_err(|e| internal(e.into()))?;
    startable(harness, &profile).map_err(|e| internal(e.to_string()))?;
    let default = defaults::of_session(&profile, harness, cwd, None, None)
        .model
        .map(|m| m.value().to_owned());
    let models = shared.engine().start_models(harness, cwd, profile);
    Ok(chasm_protocol::FetchBody::StartModels { models, default })
}

/// Answers `StartDefaults`: what a new session of `harness` in `cwd`, a
/// worktree of `project` or its root, starts with here on `model` if one is
/// chosen. With `wait` it lists the agent's models first if need be.
pub(crate) fn start_defaults(
    shared: &Shared,
    project: &chasm_protocol::ProjectId,
    cwd: Option<&str>,
    harness: Harness,
    model: Option<&str>,
    wait: bool,
) -> Result<chasm_protocol::FetchBody, chasm_protocol::FetchError> {
    let internal = |message: String| chasm_protocol::FetchError::Internal { message };
    let profile = crate::profile::of_project(shared, project).map_err(internal)?;
    let cwd = match cwd {
        Some(cwd) => cwd.to_owned(),
        None => (shared.db())
            .query_row(
                "SELECT root FROM projects WHERE project_id = ?1",
                [&project.0],
                |r| r.get(0),
            )
            .map_err(|e| internal(e.to_string()))?,
    };
    let cwd = Path::new(&cwd);
    if wait && harness.caps().reported_models && startable(harness, &profile).is_ok() {
        (shared.engine()).start_models(harness, cwd, profile.clone());
    }
    let defaults = defaults::of_new(Some(shared), &shared.db(), &profile, harness, cwd, model);
    Ok(chasm_protocol::FetchBody::StartDefaults {
        defaults: Box::new(defaults),
        mode: crate::command::default_mode(shared, harness),
    })
}

/// Whether chasmd can start `harness`'s agents in `profile`, and how to
/// sign in to it there.
pub(crate) fn row(
    harness: Harness,
    profile: &Profile,
    logins: &Arc<crate::signin::Logins>,
) -> HarnessRow {
    let row = |availability, sign_in| HarnessRow {
        harness,
        availability,
        sign_in,
    };
    if let Some(reason) = profile.unavailable(harness) {
        return row(Availability::Unavailable { reason }, String::new());
    }
    if startable(harness, profile).is_err() {
        let path = searched_path(harness, profile);
        return row(Availability::Missing { path }, String::new());
    }
    let Some(check) = located(harness, profile) else {
        return row(Availability::Ready {}, String::new());
    };
    let sign_in = harness.sign_in_command(&check.program);
    match crate::signin::checks(harness) && logins.signed_out(check) {
        true => row(Availability::SignedOut {}, sign_in),
        false => row(Availability::Ready {}, sign_in),
    }
}

/// `harness`'s command in `profile`, with the environment it runs in
/// there, if it is installed.
fn located(harness: Harness, profile: &Profile) -> Option<crate::signin::Check> {
    let driver = driver(harness);
    let env = crate::launch::child_env(profile, None, std::env::vars_os(), |k| driver.inherits(k))
        .ok()?;
    let program = find_bin(
        harness.as_str(),
        std::env::var_os(bin_env(harness)).as_deref(),
        &env,
    )
    .ok()?;
    Some(crate::signin::Check {
        profile: profile.id.clone(),
        harness,
        program,
        env,
    })
}

/// Whether a new Claude process could go on with `session`'s conversation
/// `native` signed in: its status command says now that its profile is,
/// and its transcript is there to resume. Waits for the command.
pub(crate) fn claude_can_restart(
    shared: &Shared,
    session: &str,
    native: &str,
) -> Result<bool, String> {
    let (_, profile) = session_launcher(&shared.db(), &shared.settings.config(), session)?;
    Ok(claude::has_transcript(shared, &profile, session, native)
        && located(Harness::Claude, &profile)
            .is_some_and(|check| crate::signin::claude_signed_in(&check)))
}

/// Checks again whether each harness is signed in, in every profile, and
/// waits for the answers.
pub(crate) fn recheck_logins(shared: &Shared) {
    let config = shared.settings.config();
    let mut profiles: Vec<Profile> = crate::profile::Profile::default_of(&config)
        .into_iter()
        .collect();
    for p in config.profiles.iter().flatten() {
        if let Ok(profile) = Profile::resolve(&config, &p.id)
            && !profiles.contains(&profile)
        {
            profiles.push(profile);
        }
    }
    let checks = (profiles.iter())
        .flat_map(|p| Harness::ALL.into_iter().map(move |h| (h, p)))
        .filter(|(h, p)| crate::signin::checks(*h) && p.unavailable(*h).is_none())
        .filter_map(|(h, p)| located(h, p))
        .collect();
    shared.logins.recheck(checks);
}

/// The variable naming `harness`'s command in place of the one on `PATH`.
fn bin_env(harness: Harness) -> &'static str {
    match harness {
        Harness::Claude => claude::CLAUDE_BIN_ENV,
        Harness::Codex => chasm_codex::launch::BIN_ENV,
        Harness::Pi => chasm_pi::launch::BIN_ENV,
        Harness::OpenCode => opencode::BIN_ENV,
        Harness::Agy => chasm_agy::launch::BIN_ENV,
    }
}

/// The `PATH` chasmd looks for `harness`'s command in, in `profile`;
/// empty if a variable names the command instead, or its environment
/// can't be made.
fn searched_path(harness: Harness, profile: &Profile) -> String {
    if std::env::var_os(bin_env(harness)).is_some() {
        return String::new();
    }
    let driver = driver(harness);
    crate::launch::child_env(profile, None, std::env::vars_os(), |k| driver.inherits(k))
        .ok()
        .and_then(|mut env| env.remove("PATH"))
        .unwrap_or_default()
}

/// The driver of the harness `session` runs, if chasmd can start its
/// agents now, with the session's profile, which they start in.
pub(crate) fn session_launcher(
    db: &Connection,
    config: &chasm_config::Config,
    session: &str,
) -> Result<(&'static dyn HarnessDriver, Profile), String> {
    let harness = session_harness(db, session).map_err(|e| e.to_string())?;
    let profile = crate::profile::of_session(db, config, session)
        .map_err(|e| format!("session {session}: {e}"))?;
    let driver = startable(harness, &profile).map_err(|e| format!("session {session}: {e}"))?;
    Ok((driver, profile))
}

/// The harness `session` runs. A session without a row, which chasmd
/// didn't create, is taken as Claude's.
pub(crate) fn session_harness(db: &Connection, session: &str) -> rusqlite::Result<Harness> {
    db.query_row(
        "SELECT harness FROM sessions WHERE session_id = ?1",
        [session],
        |r| column(r, 0),
    )
    .optional()
    .map(|harness| harness.unwrap_or(Harness::Claude))
}

/// Column `idx` of `row`, a `sessions.harness`.
pub(crate) fn column(row: &rusqlite::Row<'_>, idx: usize) -> rusqlite::Result<Harness> {
    let name: String = row.get(idx)?;
    Harness::parse(&name).ok_or_else(|| {
        rusqlite::Error::FromSqlConversionFailure(
            idx,
            rusqlite::types::Type::Text,
            format!("unknown harness {name:?}").into(),
        )
    })
}

/// The driver of the harness `session` runs.
pub(crate) fn session_driver(
    db: &Connection,
    session: &str,
) -> Result<&'static dyn HarnessDriver, String> {
    let harness = session_harness(db, session).map_err(|e| e.to_string())?;
    Ok(driver(harness))
}

/// The agent's sessions chasm `session` has held, as its runs named them:
/// more than one where it went on in a new one, as after a rewind the
/// agent can't continue from.
pub(crate) fn provider_sessions(db: &Connection, session: &str) -> rusqlite::Result<Vec<String>> {
    let mut stmt = db.prepare_cached(
        "SELECT provider_session_id FROM provider_sessions WHERE session_id = ?1 \
         ORDER BY provider_session_id",
    )?;
    stmt.query_map([session], |r| r.get(0))?.collect()
}

/// Whether `driver`'s write of a prompt of `content` takes at most `max`
/// bytes, in an agent session with the longest ID chasm takes.
pub(crate) fn prompt_fits(
    driver: &dyn HarnessDriver,
    action: ActionId,
    content: &[PromptContent],
    max: usize,
    harness_env: &BTreeMap<String, String>,
) -> bool {
    // Size for Codex's longest turn settings (Auto's).
    let longest = "0".repeat(agy::MAX_SESSION_ID);
    driver
        .prompt(
            "",
            action,
            content,
            Some(&longest),
            harness_env,
            AgentMode::Auto,
        )
        .is_some_and(|w| w.len() <= max)
}

/// The JSON-RPC ID of a request chasm writes as outbox intent `intent`: the
/// intent's `req_id`, so writing the intent again is the same request.
/// The outbox intent of the request opening run `run`'s conversation.
pub(crate) fn open_intent(session: &str, run: RunSeq) -> String {
    format!("open:{session}:{run}")
}

/// The messages of the write that opened run `run`'s conversation
/// ([`open_intent`]), as its log keeps them. `None` if it has none.
pub(crate) fn opened(source: &RunSource, session: &str, run: RunSeq) -> Option<Vec<Value>> {
    let opening = crate::outbox::req_id(&open_intent(session, run));
    let mut opened = None;
    let mut log = crate::spool::Follower::default();
    source
        .visit_in(session, run, &mut log, 0, &mut |record| {
            if let chasm_run::session_dir::InRecord::Accepted {
                req_id, payload, ..
            } = record
                && req_id == opening
            {
                opened = Some(payload);
            }
        })
        .ok()?;
    Some(
        opened?
            .split(|b| *b == b'\n')
            .filter_map(|line| serde_json::from_slice(line).ok())
            .collect(),
    )
}

pub(crate) fn rpc_id(intent: &str) -> String {
    format!("chasm-{:032x}", crate::outbox::req_id(intent))
}

/// Provider credentials and settings shared by multi-provider harnesses.
fn provider_env(key: &str) -> bool {
    const PROVIDERS: &[&str] = &[
        "ANTHROPIC_",
        "OPENAI_",
        "AZURE_",
        "AWS_",
        "GOOGLE_",
        "GEMINI_",
        "VERTEX_",
        "DEEPSEEK_",
        "OPENROUTER_",
        "XAI_",
        "GROQ_",
        "MISTRAL_",
        "CEREBRAS_",
        "FIREWORKS_",
        "TOGETHER_",
        "MINIMAX_",
        "MOONSHOT_",
        "ZAI_",
        "OLLAMA_",
        "COPILOT_",
        "GITHUB_TOKEN",
        "HF_TOKEN",
    ];
    key.ends_with("_API_KEY") || PROVIDERS.iter().any(|p| key.starts_with(p))
}

/// The first absolute-path `name` on `env`'s `PATH`, or `override_bin`
/// resolved against chasmd's directory if given; executable, as UTF-8.
pub(crate) fn find_bin(
    name: &str,
    override_bin: Option<&std::ffi::OsStr>,
    env: &BTreeMap<String, String>,
) -> Result<String, String> {
    #[cfg(unix)]
    use crate::launch::is_executable;
    #[cfg(windows)]
    let extensions = env.get("PATHEXT").map(String::as_str);
    #[cfg(windows)]
    let is_executable = |path: &Path| crate::launch::executable_on(path, extensions);
    let program = match override_bin {
        Some(bin) => {
            let bin = std::path::absolute(bin)
                .map_err(|e| format!("{}: {e}", Path::new(bin).display()))?;
            if !is_executable(&bin) {
                return Err(format!("{} is not an executable", bin.display()));
            }
            bin
        }
        None => {
            let path = env.get("PATH").map_or("", String::as_str);
            std::env::split_paths(path)
                .filter(|dir| dir.is_absolute())
                .find_map(|dir| {
                    #[cfg(unix)]
                    return Some(dir.join(name)).filter(|bin| is_executable(bin));
                    #[cfg(windows)]
                    crate::launch::executable_extensions(extensions)
                        .map(|ext| dir.join(format!("{name}{ext}")))
                        .find(|bin| bin.is_file())
                })
                .ok_or_else(|| format!("no {name} on PATH {path:?}"))?
        }
    };
    program
        .into_os_string()
        .into_string()
        .map_err(|p| format!("{p:?} is not UTF-8"))
}
