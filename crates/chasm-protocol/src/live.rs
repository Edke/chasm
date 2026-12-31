//! The `Live` topic: a session's state beside its transcript.

use chasm_model::{ActionId, AgentCommand, Attachment, LiveState, ModelOption};
use serde::{Deserialize, Serialize};

use crate::action::{DraftRev, SendMode};

/// What the user chose and explicitly confirmed for this session.
/// Provider reports never grant consent.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpeedSelection {
    pub tier: Option<String>,
    pub confirmed: Vec<String>,
}

impl SpeedSelection {
    fn is_empty(&self) -> bool {
        self.tier.is_none() && self.confirmed.is_empty()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct McpKey {
    pub name: String,
    pub environment: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum McpStatus {
    Connecting,
    Connected,
    NeedsSignIn,
    Failed,
    Disabled,
    Unknown,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpServer {
    pub key: McpKey,
    pub status: McpStatus,
    pub can_sign_in: bool,
    pub sign_in_failed: bool,
    /// The server comes with the user's provider account, like Claude Code's
    /// claude.ai connectors, rather than from the user's own MCP settings.
    /// Waiting for sign-in is its resting state.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub account: bool,
}

/// A one-shot browser handoff. Never include it in a snapshot or receipt.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String")]
pub struct BrowserAuth(String);

fn loopback(url: &url::Url) -> bool {
    match url.host() {
        Some(url::Host::Domain("localhost")) => true,
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        _ => false,
    }
}

/// A local page for the embedded browser. A URL may contain private
/// query parameters, so keep it out of diagnostics.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String")]
pub struct BrowserUrl(String);

impl TryFrom<String> for BrowserUrl {
    type Error = &'static str;

    fn try_from(raw: String) -> Result<Self, Self::Error> {
        const INVALID: &str = "expected a loopback HTTP(S) URL without credentials";
        if raw.len() > 8192 || raw.chars().any(|c| c.is_control() || c.is_whitespace()) {
            return Err(INVALID);
        }
        let url = url::Url::parse(&raw).map_err(|_| INVALID)?;
        if !matches!(url.scheme(), "http" | "https")
            || !loopback(&url)
            || !url.username().is_empty()
            || url.password().is_some()
            || url.port() == Some(0)
            || url.as_str().len() > 8192
        {
            return Err(INVALID);
        }
        Ok(Self(url.into()))
    }
}

impl BrowserUrl {
    /// Check a named worktree HTTP origin (no path). The backend port lives in the job.
    /// Validate the literal authority before any URL normalization. This
    /// checks syntax only. Embedded navigation must guarantee loopback at
    /// connection time, including on redirects, or use the raw local URL.
    pub fn is_named_origin(origin: &str) -> bool {
        fn slug(s: &str) -> bool {
            s.len() <= 63
                && s.split('-').all(|part| {
                    !part.is_empty()
                        && part
                            .bytes()
                            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
                })
        }

        let Some((host, proxy)) = origin
            .strip_prefix("http://")
            .and_then(|s| s.rsplit_once(':'))
        else {
            return false;
        };
        let Some(name) = host.strip_suffix(".localhost") else {
            return false;
        };
        !proxy.starts_with('0')
            && proxy.bytes().all(|b| b.is_ascii_digit())
            && proxy.parse::<u16>().is_ok_and(|port| port >= 1024)
            && matches!(name.split('.').count(), 2 | 3)
            && name.split('.').all(slug)
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// What an agent has a page see as the user's preference, by
/// `prefers-color-scheme` and its `color-scheme`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum PageTheme {
    Light,
    Dark,
}

/// The size an agent has a page lay itself out at, in CSS pixels, written
/// as `390x844`. Bounded so that its picture, at two pixels to the point,
/// is one the browsers can take.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "(u32, u32)", into = "(u32, u32)")]
pub struct PageSize {
    width: u32,
    height: u32,
}

impl PageSize {
    pub const MIN_SIDE: u32 = 100;
    pub const MAX_SIDE: u32 = 4000;
    pub const MAX_AREA: u32 = 4_000_000;

    pub fn width(self) -> u32 {
        self.width
    }

    pub fn height(self) -> u32 {
        self.height
    }
}

impl TryFrom<(u32, u32)> for PageSize {
    type Error = String;

    fn try_from((width, height): (u32, u32)) -> Result<Self, String> {
        let sides = Self::MIN_SIDE..=Self::MAX_SIDE;
        if !sides.contains(&width) || !sides.contains(&height) {
            return Err(format!(
                "each side must be from {} to {} pixels",
                Self::MIN_SIDE,
                Self::MAX_SIDE
            ));
        }
        if width * height > Self::MAX_AREA {
            return Err(format!(
                "{width}x{height} is too large: width times height may be at most {}, as in 2500x1600",
                Self::MAX_AREA
            ));
        }
        Ok(Self { width, height })
    }
}

impl From<PageSize> for (u32, u32) {
    fn from(size: PageSize) -> Self {
        (size.width, size.height)
    }
}

impl std::str::FromStr for PageSize {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, String> {
        let sides = text.split_once(['x', 'X']);
        let sides = sides.and_then(|(w, h)| Some((w.parse().ok()?, h.parse().ok()?)));
        Self::try_from(sides.ok_or("expected WIDTHxHEIGHT, such as 390x844")?)
    }
}

impl std::fmt::Display for PageSize {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}x{}", self.width, self.height)
    }
}

impl std::fmt::Debug for BrowserUrl {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("<private browser URL>")
    }
}

impl TryFrom<String> for BrowserAuth {
    type Error = &'static str;

    fn try_from(raw: String) -> Result<Self, Self::Error> {
        const INVALID: &str = "invalid sign-in destination";
        if raw.chars().any(|c| c.is_control() || c.is_whitespace()) {
            return Err(INVALID);
        }
        let url = url::Url::parse(&raw).map_err(|_| INVALID)?;
        let local = loopback(&url);
        if !url.username().is_empty()
            || url.password().is_some()
            || !(url.scheme() == "https" || (url.scheme() == "http" && local))
        {
            return Err(INVALID);
        }
        Ok(Self(url.into()))
    }
}

impl BrowserAuth {
    pub fn origin(&self) -> String {
        url::Url::parse(&self.0)
            .expect("validated browser destination")
            .origin()
            .ascii_serialization()
    }

    pub fn is_callback(&self) -> bool {
        url::Url::parse(&self.0).is_ok_and(|url| {
            loopback(&url)
                && url.query_pairs().any(|(key, value)| {
                    matches!(key.as_ref(), "code" | "error") && !value.is_empty()
                })
        })
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for BrowserAuth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("<private browser URL>")
    }
}

/// The tokens a session's agent reported using, over all its turns. Those
/// of turns a rewind took back count: they were used.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ChatUsage {
    /// All input, `cached` included.
    pub input: u64,
    /// Input read from the provider's cache.
    #[serde(default)]
    pub cached: u64,
    pub output: u64,
    /// What the agent says the tokens cost at API prices; `None` for one
    /// that doesn't say.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_usd: Option<f64>,
    /// `cost_usd` leaves out some of the tokens, whose cost isn't known.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub cost_partial: bool,
    /// The session goes on from a conversation whose tokens aren't counted.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub continued: bool,
}

/// How a session's agent worked over all its turns, those that a rewind took
/// back included. Subagents' own work isn't in it.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ChatPace {
    /// Turns that called the model.
    pub turns: u32,
    /// Model calls; 0 if it isn't known how many.
    #[serde(default)]
    pub calls: u32,
    /// How long the model took, from each request to its answer's end.
    #[serde(default)]
    pub model_ms: u64,
    /// How long tools ran while the model didn't, without waits for the
    /// user. Tools that ran at once count once.
    #[serde(default)]
    pub tool_ms: u64,
    /// The times of some turns are missing.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub partial: bool,
    /// How long the model took to begin its answer, on average; `None` for
    /// an agent that doesn't show it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_token_ms: Option<u64>,
    /// Tokens the model wrote per second of writing; `None` likewise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tokens_per_s: Option<f64>,
}

/// [`LiveState`] from the evidence, plus chasmd's durable state for the
/// session.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LiveSnapshot {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secret: Option<crate::secret::Pending>,
    pub state: LiveState,
    /// `None` while the agent has reported none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<ChatUsage>,
    /// `None` until a turn called the model.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pace: Option<ChatPace>,
    #[serde(default, skip_serializing_if = "SpeedSelection::is_empty")]
    pub speed: SpeedSelection,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mcp: Vec<McpServer>,
    pub draft: Draft,
    /// Prompts waiting for the turn to end, in the order they go out.
    #[serde(default)]
    pub queued: Vec<QueuedPrompt>,
    /// The queued prompt being edited.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub edit: Option<QueuedEdit>,
    /// Drafts set aside with `StashDraft`, newest first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub stash: Vec<StashedDraft>,
    /// Writes to the agent not yet written, and those whose delivery
    /// failed or is uncertain. Written ones are left out.
    #[serde(default)]
    pub outbox: Vec<OutboxRow>,
    /// Why the last resume from the session's current run, which has
    /// ended, was blocked, such as by a transcript changed outside Chasm,
    /// and what can be done, for the user.
    /// Prompts queued meanwhile wait until a resume is tried again, as
    /// sending one now does.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume_blocked: Option<String>,
    /// The session's wake-ups: the live ones by next slot, then the
    /// latest ended ones, so a wake-up the agent set shows how it ended.
    #[serde(rename = "heartbeats", default, skip_serializing_if = "Vec::is_empty")]
    pub wakeups: Vec<crate::Wakeup>,
    /// Recent passive CI notices in transcript order (row, timestamp, text).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ci_notices: Vec<(i64, i64, String)>,
    /// The session's watches: active and paused ones, then a few
    /// of the latest ended ones. Republished when a watch's state or
    /// findings change, not with each check, so the times and counts of
    /// its checks may be behind: `FetchReq::Watch` reads them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub watches: Vec<crate::WatchSummary>,
    /// The automations made in this chat, oldest first, deleted ones too.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub automations: Vec<crate::AutomationCard>,
    /// The session's latest findings, oldest first, bounded, each with
    /// its first few items.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub findings: Vec<crate::WatchFinding>,
    /// Older findings than those in `findings` remain, for
    /// `FetchReq::WatchFindings` with `before` the first one's ID.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub findings_older: bool,
    /// What chasmd lists a prompt can name, for a session whose agent hasn't
    /// reported its commands (`state.commands` is empty): read off a run
    /// of the agent started only to list them, or off its files. `None`
    /// for a harness chasmd can't list commands of that way.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub catalog: Option<CommandCatalog>,
}

impl LiveSnapshot {
    /// What a prompt can name: what the agent reported, else the catalog.
    pub fn commands(&self) -> &[AgentCommand] {
        match &self.catalog {
            Some(catalog) if self.state.commands.is_empty() => &catalog.commands,
            _ => &self.state.commands,
        }
    }

    /// Whether chasmd is still listing the commands, so the list may grow.
    pub fn commands_pending(&self) -> bool {
        self.state.commands.is_empty() && self.catalog.as_ref().is_some_and(|c| c.pending)
    }

    /// The models a session can switch to: what the agent reported, else
    /// the catalog's, which is read before the agent runs.
    pub fn models(&self) -> &[ModelOption] {
        match &self.catalog {
            Some(catalog) if self.state.models.is_empty() => &catalog.models,
            _ => &self.state.models,
        }
    }

    /// The model of this ID among [`models`](Self::models), as
    /// [`ModelOption::find`] has it.
    pub fn model_option(&self, id: &str) -> Option<&ModelOption> {
        ModelOption::find(self.models(), id)
    }

    /// The inline questions still open once queued prompts and unwritten
    /// outbox prompts are accounted for.
    pub fn open_pending_questions(&self) -> Vec<chasm_model::PendingQuestion> {
        let mut open = self.state.pending_questions.clone();
        if open.is_empty() {
            return open;
        }
        let outbox = self.outbox.iter().filter_map(|o| o.text.as_deref());
        let queued = self.queued.iter().map(|p| p.text.as_str());
        for text in outbox.chain(queued) {
            if chasm_model::Harness::Codex.context_command(text).is_none() {
                chasm_model::async_questions::settle(&mut open, text);
            }
        }
        open
    }
}

/// The commands chasmd listed for a session's harness in its directory.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandCatalog {
    /// The latest list; empty before the first is read.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub commands: Vec<AgentCommand>,
    /// The models a session can start on, for a harness that lists them
    /// only to a running agent; empty before the first list is read.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub models: Vec<ModelOption>,
    /// A new list is being read, which replaces this one once read.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub pending: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Draft {
    pub rev: DraftRev,
    pub text: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<Attachment>,
}

impl Draft {
    /// Whether it has nothing to send.
    pub fn is_blank(&self) -> bool {
        self.text.trim().is_empty() && self.attachments.is_empty()
    }
}

/// A draft set aside from the composer, to restore later.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StashedDraft {
    /// The action that stashed it.
    pub id: ActionId,
    pub text: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<Attachment>,
    pub stashed_ms: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueuedPrompt {
    /// The `Send` that queued it.
    pub action: ActionId,
    pub text: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<Attachment>,
    pub mode: SendMode,
    pub queued_ms: i64,
    /// Who sent it, when not the user.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<chasm_model::PromptSource>,
    /// Whether `EditQueued` takes it: the user's own prompts, not those of
    /// agents or chasm.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub editable: bool,
}

/// An open edit of a queued prompt, which keeps its text and place in the
/// queue until the edit is saved.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueuedEdit {
    /// The `EditQueued` that began it.
    pub id: ActionId,
    /// The prompt, by the `Send` that queued it.
    pub prompt: ActionId,
    /// The prompt as edited so far, under revisions of its own.
    pub draft: Draft,
    /// The prompt and those after it wait for the edit. Off once the edit
    /// had no change for a while, until its next one.
    pub holds: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutboxRow {
    pub intent_id: String,
    pub kind: String,
    pub status: OutboxStatus,
    pub created_ms: i64,
    /// A prompt's text, so an uncertain prompt can be shown and resent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    /// A prompt's attachments.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<Attachment>,
    /// The action that caused the write.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action: Option<ActionId>,
}

/// Delivery state of a write, as chasmd's outbox records it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum OutboxStatus {
    Pending,
    Written,
    /// It may or may not have reached the agent; the UI offers Resend.
    Uncertain,
    Failed,
    /// Its run ended before it was written.
    Unsent,
}
