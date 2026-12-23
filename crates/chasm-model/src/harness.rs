//! Which coding agent a session runs, and the trait its run decoder
//! implements.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::{CanonicalEvent, RunOutcome};

/// A coding agent: what a chasm session runs, and whose past sessions
/// search indexes. One ID for sessions, the protocol and the index.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum Harness {
    Claude,
    Pi,
    Agy,
    Codex,
    OpenCode,
}

impl Harness {
    pub const ALL: [Harness; 5] = [
        Self::Claude,
        Self::Pi,
        Self::Agy,
        Self::Codex,
        Self::OpenCode,
    ];

    /// Environment variable overriding Claude's configuration directory.
    pub const CLAUDE_CONFIG_ENV: &'static str = "CLAUDE_CONFIG_DIR";
    /// Environment variable overriding Pi's agent directory.
    pub const PI_CONFIG_ENV: &'static str = "PI_CODING_AGENT_DIR";
    /// Environment variable overriding Codex's home directory.
    pub const CODEX_CONFIG_ENV: &'static str = "CODEX_HOME";

    /// The environment variable that overrides this harness's configuration
    /// directory, if it has one.
    ///
    /// Antigravity intentionally returns `None`: `CHASM_AGY_STORE` is a
    /// transcript-store override (for history/demos) and must not redirect
    /// configuration or OAuth credential lookup.
    pub const fn config_env_var(self) -> Option<&'static str> {
        match self {
            Self::Claude => Some(Self::CLAUDE_CONFIG_ENV),
            Self::Pi => Some(Self::PI_CONFIG_ENV),
            Self::Codex => Some(Self::CODEX_CONFIG_ENV),
            Self::OpenCode => Some("OPENCODE_CONFIG_DIR"),
            Self::Agy => None,
        }
    }

    /// The default configuration directory subpath under `$HOME`.
    pub const fn default_config_subpath(self) -> &'static str {
        match self {
            Self::Claude => ".claude",
            Self::Pi => ".pi/agent",
            Self::Codex => ".codex",
            Self::OpenCode => ".config/opencode",
            Self::Agy => ".gemini/antigravity-cli",
        }
    }

    /// The default configuration directory under `home`.
    pub fn default_config_dir(self, home: &Path) -> PathBuf {
        home.join(self.default_config_subpath())
    }

    /// Resolves this harness's configuration directory from an optional
    /// environment override and an optional home directory. Empty overrides
    /// are treated as unset.
    pub fn resolve_config_dir(self, env_val: Option<&str>, home: Option<&Path>) -> Option<PathBuf> {
        if let Some(dir) = env_val.filter(|d| !d.is_empty()) {
            return Some(PathBuf::from(dir));
        }
        home.map(|h| self.default_config_dir(h))
    }

    /// Resolves this harness's configuration directory from a process/child
    /// environment map, falling back to `default_config_dir(home)`.
    pub fn config_dir_from_env(self, env: &BTreeMap<String, String>, home: &Path) -> PathBuf {
        let env_val = self
            .config_env_var()
            .and_then(|var| env.get(var))
            .map(String::as_str);
        self.resolve_config_dir(env_val, Some(home))
            .unwrap_or_else(|| self.default_config_dir(home))
    }

    /// The name stored in databases and taken on the command line.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Pi => "pi",
            Self::OpenCode => "opencode",
            Self::Agy => "agy",
            Self::Codex => "codex",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|h| h.as_str() == s)
    }

    /// The name people know the agent by.
    pub fn display_name(self) -> &'static str {
        match self {
            Self::Claude => "Claude Code",
            Self::Pi => "Pi",
            Self::OpenCode => "OpenCode",
            Self::Agy => "Antigravity",
            Self::Codex => "Codex",
        }
    }

    /// The arguments after the harness's own command that sign in to it
    /// interactively in a terminal. Pi signs in to each model provider from
    /// its own interface (`/login`), so it is started with none.
    pub fn sign_in_args(self) -> &'static [&'static str] {
        match self {
            Self::Claude | Self::OpenCode => &["auth", "login"],
            Self::Codex | Self::Agy => &["login"],
            Self::Pi => &[],
        }
    }

    /// The shell command that signs in to the harness, running `program`
    /// (the harness's own executable, quoted for a POSIX shell as needed).
    pub fn sign_in_command(self, program: &str) -> String {
        let program = if program
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "/._-+:@%,".contains(c))
            && !program.is_empty()
        {
            program.to_owned()
        } else {
            format!("'{}'", program.replace('\'', r"'\''"))
        };
        std::iter::once(program.as_str())
            .chain(self.sign_in_args().iter().copied())
            .collect::<Vec<_>>()
            .join(" ")
    }

    /// Whether a subagent can be stopped on its own, as a background
    /// command can where [`HarnessCaps::stop_task`] says so. Codex stops
    /// its commands that way, but not its subagents.
    pub fn stops_subagents(self) -> bool {
        matches!(self, Self::Claude)
    }

    /// Whether chasm learns a subagent's steps one by one for its tape.
    pub fn tells_steps(self) -> bool {
        matches!(self, Self::Claude | Self::Agy | Self::OpenCode)
    }

    /// What chasm can do with a session of this harness, for the controls a
    /// client offers. Whether one request offers always-allow is the
    /// request's own [`AlwaysOffer`](crate::AlwaysOffer).
    pub fn caps(self) -> HarnessCaps {
        match self {
            Self::Claude => HarnessCaps {
                interrupt_turn_scoped: true,
                stop_task: true,
                subagent_items: true,
                context_split: true,
                reported_models: true,
                approvals_mode: false,
                goals: false,
                side_chats: true,
            },
            Self::Agy => HarnessCaps {
                interrupt_turn_scoped: false,
                stop_task: false,
                // Read from each subagent's own transcript.
                subagent_items: true,
                context_split: false,
                reported_models: true,
                approvals_mode: true,
                goals: false,
                side_chats: true,
            },
            Self::Pi | Self::OpenCode => HarnessCaps {
                interrupt_turn_scoped: false,
                stop_task: false,
                subagent_items: true,
                context_split: false,
                reported_models: true,
                approvals_mode: false,
                goals: false,
                side_chats: true,
            },
            Self::Codex => HarnessCaps {
                interrupt_turn_scoped: true,
                stop_task: true,
                subagent_items: true,
                context_split: false,
                reported_models: true,
                approvals_mode: true,
                goals: true,
                side_chats: true,
            },
        }
    }

    /// Whether question `q` takes an answer in the user's own words. Pi's
    /// selection and confirmation dialogs take only one of their options.
    pub fn takes_own_answer(self, q: &crate::Question) -> bool {
        q.options.is_empty()
            || match self {
                Self::Pi => false,
                Self::OpenCode => q.id.as_deref().is_some_and(|id| id.ends_with("_custom")),
                _ => true,
            }
    }

    /// Whether the agent takes a prompt while one of its requests is
    /// open. Antigravity refuses a prompt while its running prompt waits
    /// for a permission or an answer.
    pub fn prompts_while_asking(self) -> bool {
        !matches!(self, Self::Agy | Self::OpenCode)
    }

    /// The context command a prompt is, when it is one alone with no
    /// arguments: its whole outcome is a notice, not a turn's work.
    pub fn context_command(self, prompt: &str) -> Option<ContextCommand> {
        match (self, prompt.trim()) {
            (Self::Claude, "/clear" | "/reset" | "/new")
            | (Self::Codex | Self::Agy, "/clear" | "/new") => Some(ContextCommand::Clear),
            (Self::Claude | Self::Codex | Self::OpenCode, "/compact") => {
                Some(ContextCommand::Compact)
            }
            _ => None,
        }
    }
}

/// A command that acts on the agent's context rather than asking it
/// anything ([`Harness::context_command`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ContextCommand {
    /// Drops the conversation for a new, empty one.
    Clear,
    /// Replaces the conversation with a summary of it.
    Compact,
}

/// What a harness supports beyond what every one does: sending prompts,
/// steering a running turn with one, answering approvals, interrupting,
/// resuming an ended session, rewinding it to before one of its prompts
/// and choosing its model ([`Harness::caps`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HarnessCaps {
    /// An interrupt stops only the turn it names; without, it stops
    /// whatever turn runs when it arrives.
    pub interrupt_turn_scoped: bool,
    /// A background command can be stopped on its own. Subagents may
    /// have a separate lifecycle.
    pub stop_task: bool,
    /// A subagent's own items show under it.
    pub subagent_items: bool,
    /// The context's split into system and conversation is reported.
    pub context_split: bool,
    /// The agent lists the models a session can switch to and their
    /// efforts ([`LiveState::models`](crate::LiveState::models)), which
    /// chasm doesn't know beforehand: a choice is one of those it listed.
    pub reported_models: bool,
    /// The session can switch between asking for approvals and skipping
    /// them ([`ApprovalMode`]).
    pub approvals_mode: bool,
    /// The agent can be given a goal to pursue across turns
    /// ([`Goal`](crate::Goal), `Action::SetGoal` in chasm-protocol).
    #[serde(default)]
    pub goals: bool,
    /// A side chat can be started beside the session: a session of its
    /// own that continues the conversation up to the session's last
    /// finished reply (`Action::StartSideChat` in chasm-protocol).
    pub side_chats: bool,
}

/// Whether a session's agent asks before running commands and edits.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ApprovalMode {
    /// It runs them without asking.
    #[default]
    Skip,
    /// It asks for each one.
    Ask,
}

impl ApprovalMode {
    /// Its name in `chasm ctl`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Skip => "skip",
            Self::Ask => "ask",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "skip" => Some(Self::Skip),
            "ask" => Some(Self::Ask),
            _ => None,
        }
    }
}

/// How a session's agent treats its tools, for a harness that switches
/// between turns ([`Harness::modes`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum AgentMode {
    /// It asks before running commands and edits that need it.
    Default,
    /// It makes edits without asking.
    AcceptEdits,
    /// It explores and proposes a plan, changing nothing until the plan
    /// is approved.
    Plan,
    /// The agent's own reviewer decides on tool calls and can ask the
    /// user when unsure.
    Auto,
    /// It runs every tool without asking. A harness that takes it only
    /// at launch is restarted for it.
    Bypass,
}

impl AgentMode {
    pub const ALL: [AgentMode; 5] = [
        Self::Default,
        Self::AcceptEdits,
        Self::Plan,
        Self::Auto,
        Self::Bypass,
    ];

    /// Its name in `chasm ctl` and in Claude Code's `permissionMode`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::AcceptEdits => "acceptEdits",
            Self::Plan => "plan",
            Self::Auto => "auto",
            Self::Bypass => "bypassPermissions",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|m| m.as_str() == s)
    }

    /// Its short name, as a menu lists it.
    pub fn label(self) -> &'static str {
        match self {
            Self::Default => "Default",
            Self::AcceptEdits => "Accept edits",
            Self::Plan => "Plan",
            Self::Auto => "Auto",
            Self::Bypass => "Bypass permissions",
        }
    }
}

/// Permission modes in menu order.
const CLAUDE_MODES: &[AgentMode] = &AgentMode::ALL;
const AGY_MODES: &[AgentMode] = &[
    AgentMode::Default,
    AgentMode::AcceptEdits,
    AgentMode::Plan,
    AgentMode::Bypass,
];

/// Codex's, each an approval policy and sandbox for its turns: asking in
/// a read-only sandbox, writing the workspace unasked with the user or
/// Codex's own reviewer deciding what leaves it, or no sandbox.
const CODEX_MODES: &[AgentMode] = &[
    AgentMode::Default,
    AgentMode::AcceptEdits,
    AgentMode::Auto,
    AgentMode::Bypass,
];

/// Claude Code's reasoning efforts, lowest first, as its models list them
/// (`supportedEffortLevels`).
const CLAUDE_EFFORTS: &[&str] = &["low", "medium", "high", "xhigh", "max"];

/// agy's thinking levels (its `thought_level` option), lowest first:
/// the most any of its models offers, which lists its own.
const AGY_EFFORTS: &[&str] = &["low", "medium", "high", "xhigh"];

/// Pi's thinking levels, lowest first. Pi takes any of them for any model
/// and uses the nearest one the model supports.
const PI_EFFORTS: &[&str] = &["off", "minimal", "low", "medium", "high", "xhigh", "max"];

impl Harness {
    /// The modes a session of this harness can be switched to, in
    /// cycling order; none for a harness that has none (Pi, which never
    /// asks). For a harness with [`HarnessCaps::approvals_mode`],
    /// [`AgentMode::Bypass`] is skipping approvals and every other mode
    /// asks for them.
    pub fn modes(self) -> &'static [AgentMode] {
        match self {
            Self::Claude => CLAUDE_MODES,
            Self::Agy => AGY_MODES,
            Self::OpenCode => &[AgentMode::Default, AgentMode::Plan],
            Self::Codex => CODEX_MODES,
            Self::Pi => &[],
        }
    }

    /// Whether a mode given while a turn runs takes effect in that turn,
    /// as Claude Code's `set_permission_mode` does; others take it from
    /// their next turn.
    pub fn mode_mid_turn(self) -> bool {
        matches!(self, Self::Claude)
    }

    /// Whether switching approvals requires a new process.
    pub fn approvals_require_restart(self) -> bool {
        matches!(self, Self::Agy)
    }

    /// Whether the agent itself switches between its modes between turns,
    /// as Claude Code and agy do; Codex takes its mode with each turn.
    pub fn agent_modes(self) -> bool {
        matches!(self, Self::Claude | Self::Agy | Self::OpenCode)
    }

    /// The reasoning efforts a session of this harness can be given,
    /// lowest first, as known without an agent running; none for a
    /// harness that takes none, or whose efforts are each model's own
    /// (Codex's), which its agent lists. For Pi, the levels it clamps a
    /// model's to: the model's own are the agent's to list.
    pub fn efforts(self) -> &'static [&'static str] {
        match self {
            Self::Claude => CLAUDE_EFFORTS,
            Self::Agy => AGY_EFFORTS,
            Self::Pi => PI_EFFORTS,
            Self::Codex | Self::OpenCode => &[],
        }
    }
}

impl std::fmt::Display for Harness {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for Harness {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, String> {
        Self::parse(s).ok_or_else(|| {
            let names: Vec<_> = Self::ALL.iter().map(|h| h.as_str()).collect();
            format!("unknown harness {s:?}; one of {}", names.join(", "))
        })
    }
}

/// One piece of a run's evidence, as the shim recorded it.
#[derive(Clone, Copy, Debug)]
pub enum RunEvidence<'a> {
    /// A complete line of the agent's stdout at `offset` in `out.bin`.
    Out {
        offset: u64,
        line: &'a [u8],
        at_ms: i64,
    },
    /// Bytes chasmd wrote to the agent's stdin, as write `req_id`.
    In {
        req_id: u128,
        bytes: &'a [u8],
        at_ms: i64,
    },
}

/// Decodes one run's evidence into canonical events. A mapper is a pure
/// function of the evidence fed to it, in order: feeding a run's evidence
/// again from the start leaves it in the same state, which is how a
/// restored projection rebuilds one.
pub trait RunMapper: Send {
    fn evidence(&mut self, ev: RunEvidence<'_>) -> Vec<CanonicalEvent>;

    /// Latest observed background shell launch without a corresponding
    /// task lifecycle. A receipt is evidence of activity, not liveness.
    fn background_shell_ms(&self) -> Option<i64> {
        None
    }

    /// Steers the agent explicitly refused because their turn was over.
    fn missed_steers(&self) -> &[crate::ActionId] {
        &[]
    }

    /// A follow-up request prompted by the evidence, keyed once per run.
    /// The write itself comes back through ordinary input evidence.
    fn pending_control(&self) -> Option<(String, Vec<u8>)> {
        None
    }

    /// Ends the run as `outcome`, after its last evidence.
    fn end(&mut self, outcome: RunOutcome) -> Vec<CanonicalEvent>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn context_commands_are_the_harness_s_own() {
        use ContextCommand::{Clear, Compact};
        for (harness, prompt, command) in [
            (Harness::Claude, "/clear", Some(Clear)),
            (Harness::Claude, " /reset ", Some(Clear)),
            (Harness::Claude, "/new", Some(Clear)),
            (Harness::Claude, "/compact", Some(Compact)),
            (Harness::Codex, "/clear", Some(Clear)),
            (Harness::Codex, "/new", Some(Clear)),
            (Harness::Codex, "/reset", None),
            (Harness::Codex, "/compact", Some(Compact)),
            (Harness::OpenCode, "/compact", Some(Compact)),
            (Harness::Codex, "/clear now", None),
            (Harness::Pi, "/clear", None),
            (Harness::Agy, "/clear", Some(Clear)),
            (Harness::Agy, "/new", Some(Clear)),
            (Harness::Agy, "/compact", None),
        ] {
            assert_eq!(
                harness.context_command(prompt),
                command,
                "{harness:?} {prompt}"
            );
        }
    }

    #[test]
    fn config_dir_resolution_and_env_precedence() {
        let home = Path::new("/Users/alice");
        assert_eq!(
            Harness::Claude.default_config_dir(home),
            PathBuf::from("/Users/alice/.claude")
        );
        assert_eq!(
            Harness::Pi.default_config_dir(home),
            PathBuf::from("/Users/alice/.pi/agent")
        );
        assert_eq!(
            Harness::Codex.default_config_dir(home),
            PathBuf::from("/Users/alice/.codex")
        );
        assert_eq!(
            Harness::Agy.default_config_dir(home),
            PathBuf::from("/Users/alice/.gemini/antigravity-cli")
        );

        let mut env = BTreeMap::from([
            ("CLAUDE_CONFIG_DIR".to_owned(), "/custom/claude".to_owned()),
            ("PI_CODING_AGENT_DIR".to_owned(), "".to_owned()),
            ("CODEX_HOME".to_owned(), "/custom/codex".to_owned()),
            ("CHASM_AGY_STORE".to_owned(), "/custom/agy-store".to_owned()),
        ]);
        assert_eq!(
            Harness::Claude.config_dir_from_env(&env, home),
            PathBuf::from("/custom/claude")
        );
        // Empty env var falls back to default under home.
        assert_eq!(
            Harness::Pi.config_dir_from_env(&env, home),
            PathBuf::from("/Users/alice/.pi/agent")
        );
        assert_eq!(
            Harness::Codex.config_dir_from_env(&env, home),
            PathBuf::from("/custom/codex")
        );
        // CHASM_AGY_STORE is a transcript-store override, never a config/credential dir.
        assert_eq!(Harness::Agy.config_env_var(), None);
        assert_eq!(
            Harness::Agy.config_dir_from_env(&env, home),
            PathBuf::from("/Users/alice/.gemini/antigravity-cli")
        );

        env.remove("CLAUDE_CONFIG_DIR");
        assert_eq!(Harness::Claude.resolve_config_dir(None, None), None);
        assert_eq!(
            Harness::Claude.resolve_config_dir(Some("/override"), None),
            Some(PathBuf::from("/override"))
        );
    }

    #[test]
    fn sign_in_commands_quote_their_program() {
        assert_eq!(
            Harness::Claude.sign_in_command("claude"),
            "claude auth login"
        );
        assert_eq!(
            Harness::Codex.sign_in_command("/opt/bin/codex"),
            "/opt/bin/codex login"
        );
        assert_eq!(
            Harness::Agy.sign_in_command("/Users/a b/it's/agy"),
            r"'/Users/a b/it'\''s/agy' login"
        );
        assert_eq!(Harness::Pi.sign_in_command("pi"), "pi");
        assert_eq!(
            Harness::OpenCode.sign_in_command("opencode"),
            "opencode auth login"
        );
    }
}
