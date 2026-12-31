//! Subscriptions, their snapshots and the ops that update them.

use chasm_model::{ActionId, Item, ItemId, ScopeId, SessionId, TerminalId};
use serde::{Deserialize, Serialize};

use crate::device::DevicesSnapshot;
use crate::index::{
    DaemonRow, ProjectId, ProjectRow, SessionSummary, TerminalRow, WorktreeOpRow, WorktreeRef,
    WorktreeRow,
};
use crate::jobs::JobsSnapshot;
use crate::layout::{WorkspaceSelection, WorktreeLayout};
use crate::live::LiveSnapshot;
use crate::review::PullReview;
use crate::status_bar::StatusItemRow;

/// A subscription, chosen by the client.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct SubId(pub u32);

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Topic {
    /// Sessions, terminals, projects, worktrees, worktree operations and
    /// the daemon phase. Rows never change while an agent streams or a
    /// terminal prints; a worktree operation's change with its output.
    Index {},
    /// One session's [`LiveSnapshot`].
    Live { session: SessionId },
    /// The last `tail` items of one scope of a session, then its changes.
    Timeline {
        session: SessionId,
        scope: ScopeId,
        tail: u32,
    },
    /// Each worktree's window layout, the channel's selected worktree, an
    /// opaque blob of UI state chasmd stores for the app, and the settings
    /// of chasmd's config file the app uses.
    Workspace {},
    /// What the processes of chasm's agents and terminals, and those
    /// working in its worktrees, use: a whole [`JobsSnapshot`] at every
    /// sample, every 15 s, or every 2 s while a connection watches some
    /// worktree ([`ClientMsg::WatchJobs`](crate::ClientMsg::WatchJobs)),
    /// and when the ports chasm's jobs listen on change, read every 3 s
    /// while a connection shows ports. No `Delta` comes.
    Jobs {},
    /// The user's own status bar items, a [`Row::StatusItem`] for each
    /// program in the `statusbar` folder. The programs run while some
    /// connection holds this subscription.
    StatusBar {},
    /// The simulators chasmd owns: a whole [`DevicesSnapshot`] on every
    /// change. No `Delta` comes.
    Devices {},
    /// The review of the pull request of a worktree's branch: a whole
    /// [`PullReview`] at every change, and no `Delta`. GitHub is read while
    /// some connection holds this subscription.
    PullReview { worktree: WorktreeRef },
}

impl Topic {
    /// Its state comes on a schedule of its own and nothing depends on it,
    /// so a client is up to date without it.
    pub fn is_aside(&self) -> bool {
        matches!(
            self,
            Self::Jobs {} | Self::StatusBar {} | Self::Devices {} | Self::PullReview { .. }
        )
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum TopicSnapshot {
    /// The topic's state is still being built, for example while chasmd
    /// recovers; a further snapshot follows, and no `Delta` or `PageAdded`
    /// comes before it.
    Building {},
    Index {
        rows: Vec<Row>,
    },
    Live {
        live: Box<LiveSnapshot>,
    },
    /// The newest rows of the scope, oldest first.
    Timeline {
        rows: Vec<TimelineRow>,
        /// Items in the scope, shown or not.
        len: u64,
        /// The cursor for the page before `rows`; `None` if they start the
        /// scope.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        older: Option<PageCursor>,
    },
    Workspace {
        /// The stored UI state; `None` before the app stored any. It
        /// changes only by a further snapshot.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ui_state: Option<String>,
        /// The stored display preferences, one for every profile; `None`
        /// before the app stored any. It changes only by a further
        /// snapshot.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        display: Option<String>,
        /// The settings the app takes from chasmd's config file; chasmd
        /// always sends them. They change only by a further snapshot.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        config: Option<Box<AppConfig>>,
        /// The active profile, whose UI state and selected worktree these
        /// are; chasmd always sends it. It changes only by a further
        /// snapshot.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        profile: Option<String>,
        /// The projects the sidebar lists, in order; chasmd always sends
        /// them. They change only by a further snapshot.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        sidebar_projects: Vec<ProjectId>,
        /// [`Row::WorktreeLayout`]s and at most one
        /// [`Row::WorkspaceSelection`], changed by `Upsert` and `Remove`.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        rows: Vec<Row>,
    },
    Jobs {
        snapshot: Box<JobsSnapshot>,
    },
    /// [`Row::StatusItem`]s, changed by `Upsert` and `Remove`.
    StatusBar {
        rows: Vec<Row>,
    },
    Devices {
        snapshot: Box<DevicesSnapshot>,
    },
    PullReview {
        review: Box<PullReview>,
    },
}

/// The configured key bindings, personal scripts and popups.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Interaction {
    #[serde(default)]
    pub scripts: std::collections::BTreeMap<String, chasm_model::config::Script>,
    pub keys: chasm_model::config::Keys,
    pub popups: std::collections::BTreeMap<String, chasm_model::config::Popup>,
    pub popup_sizes: std::collections::BTreeMap<String, chasm_model::config::Dims>,
    /// `terminal.popup_size`, the popup shell's size.
    #[serde(default = "popup_shell_size")]
    pub popup_shell_size: chasm_model::config::SizeSpec,
    /// `terminal.popup_scope`, which popup shell ⌃F p shows; absent for
    /// the default, the worktree's own.
    #[serde(default, skip_serializing_if = "is_worktree_scope")]
    pub popup_shell_scope: chasm_model::config::PopupScope,
}

fn is_worktree_scope(scope: &chasm_model::config::PopupScope) -> bool {
    *scope == chasm_model::config::PopupScope::Worktree
}

fn popup_shell_size() -> chasm_model::config::SizeSpec {
    chasm_model::config::SizeSpec::Preset(chasm_model::config::POPUP_SHELL_PRESET.to_owned())
}

impl Default for Interaction {
    fn default() -> Self {
        Self {
            keys: Default::default(),
            scripts: Default::default(),
            popups: Default::default(),
            popup_sizes: Default::default(),
            popup_shell_size: popup_shell_size(),
            popup_shell_scope: Default::default(),
        }
    }
}

/// What the app uses of chasmd's config file (`chasm_config`), as chasmd
/// last read it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AppConfig {
    /// The file chasmd reads.
    pub path: String,
    /// `editor`, what opens a worktree or a file and where it runs.
    #[serde(default, skip_serializing_if = "is_default_editor")]
    pub editor: chasm_model::config::Editor,
    /// The themes of the user's theme files, which the next three can name.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub custom_themes: Vec<chasm_model::config::ThemeId>,
    /// `ui.theme`, the app's colour theme or `system` to follow the OS.
    #[serde(
        default,
        skip_serializing_if = "chasm_model::config::ThemeSetting::is_default"
    )]
    pub theme: chasm_model::config::ThemeSetting,
    /// `ui.light_theme`, the theme used when `ui.theme` is `system`
    /// and the OS appearance is light.
    #[serde(
        default = "default_light_theme",
        skip_serializing_if = "is_default_light_theme"
    )]
    pub light_theme: chasm_model::config::ThemeId,
    /// `ui.dark_theme`, the theme used when `ui.theme` is `system`
    /// and the OS appearance is dark.
    #[serde(
        default = "default_dark_theme",
        skip_serializing_if = "is_default_dark_theme"
    )]
    pub dark_theme: chasm_model::config::ThemeId,
    /// `ui.text_size`, the app's text size before ⌘= and ⌘- change it.
    pub text_size: u8,
    /// `terminal.cursor_blink`, whether a focused terminal's cursor blinks
    /// when its program hasn't asked for a blinking one.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub cursor_blink: bool,
    /// `terminal.option_as_meta`, whether Option chords reach a terminal's
    /// program as Meta (Esc-prefixed).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub option_as_meta: bool,
    /// `terminal.copy_on_select`, whether a finished mouse selection in a
    /// terminal is copied to the clipboard.
    #[serde(default = "yes", skip_serializing_if = "is_yes")]
    pub copy_on_select: bool,
    /// `terminal.padding_color`, what colours the space round a
    /// terminal's grid.
    #[serde(
        default,
        skip_serializing_if = "chasm_model::config::PaddingColor::is_default"
    )]
    pub padding_color: chasm_model::config::PaddingColor,
    /// `status_bar.left` and `status_bar.right`, what stands in the status
    /// bar.
    #[serde(
        default,
        skip_serializing_if = "chasm_model::config::BarLayout::is_default"
    )]
    pub status_bar: chasm_model::config::BarLayout,
    /// `status_bar.usage.style`, how the status bar draws plan usage.
    #[serde(
        default,
        skip_serializing_if = "chasm_model::config::UsageMeters::is_default"
    )]
    pub usage_meters: chasm_model::config::UsageMeters,
    /// `ui.project_icons`, whether projects have icons in the sidebar.
    #[serde(default = "yes", skip_serializing_if = "is_yes")]
    pub project_icons: bool,
    /// `ui.project_icon_size`, those icons' side at the default text size.
    #[serde(
        default = "project_icon_size",
        skip_serializing_if = "is_project_icon_size"
    )]
    pub project_icon_size: u8,
    /// `ui.spinner`, how working agents and spinners animate.
    #[serde(
        default,
        skip_serializing_if = "chasm_model::config::SpinnerStyle::is_default"
    )]
    pub spinner: chasm_model::config::SpinnerStyle,
    /// `ui.spinner_color`, the working-agent indicator's colour.
    #[serde(
        default,
        skip_serializing_if = "chasm_model::config::SpinnerColor::is_default"
    )]
    pub spinner_color: chasm_model::config::SpinnerColor,
    /// `ui.inactive_pane_opacity`, how opaque a split's unselected panes
    /// are drawn.
    #[serde(
        default = "inactive_pane_opacity",
        skip_serializing_if = "is_inactive_pane_opacity"
    )]
    pub inactive_pane_opacity: f32,
    /// The terminal colours `terminal.theme: ghostty` read from Ghostty's
    /// config; `None` while terminals take the app theme's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ghostty: Option<Box<chasm_model::config::GhosttyTerminal>>,
    /// `terminal.font_family`, `font_size` and `line_height`, the families
    /// those installed.
    pub terminal_font: chasm_model::config::TerminalFont,
    /// `keys`, `popups`, `popup_sizes`, `terminal.popup_size` and
    /// `terminal.popup_scope`.
    pub interaction: Box<Interaction>,
    /// `agents.idle_stop` in seconds: how long an agent waits for a prompt
    /// before chasm stops its process; `None` when it never does.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idle_stop_secs: Option<u64>,
    /// `sidebar.outside_processes`, which processes outside chasm get a
    /// line in the sidebar.
    #[serde(
        default,
        skip_serializing_if = "chasm_model::config::OutsideProcesses::is_default"
    )]
    pub outside_processes: chasm_model::config::OutsideProcesses,
    /// `github.issue_actions`, what an issue's row offers.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub github_issue_actions: Vec<chasm_model::config::GithubAction>,
    /// `github.pr_actions`, what a pull request's row offers.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub github_pr_actions: Vec<chasm_model::config::GithubAction>,
    /// `changes.commit_prompt`, what the Commit button sends; `None` for
    /// the default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit_prompt: Option<String>,
    /// `changes.review_prompt`, what is asked with a pull request's review
    /// comments; `None` for the default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_prompt: Option<String>,
    /// `sidebar.sort`, the sidebar's order unless the user overrides it.
    #[serde(
        default,
        skip_serializing_if = "chasm_model::config::SidebarSort::is_default"
    )]
    pub sidebar_sort: chasm_model::config::SidebarSort,
    /// `sidebar.hide_project_chevrons`: projects fold by their icons.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub hide_project_chevrons: bool,
    /// `sidebar.compact_worktrees`: a worktree with one agent is one row.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub compact_worktrees: bool,
    /// `ui.keep_running`: the app outlives its last window on Linux.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub keep_running: bool,
    /// `ui.detailed_steps`: chats start with each step on its own row.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub detailed_steps: bool,
    /// `notifications.banners`: which alerts show a banner.
    #[serde(
        default,
        skip_serializing_if = "chasm_model::config::BannerScope::is_default"
    )]
    pub banners: chasm_model::config::BannerScope,
    /// `notifications.sound`, per kind of alert.
    pub notification_sounds: chasm_model::config::NotificationSounds,
    /// `agents.default_mode`: the mode new sessions of each harness start
    /// in, where the file names one.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub default_modes: std::collections::BTreeMap<chasm_model::Harness, chasm_model::AgentMode>,
    /// `agents.hide_older_models.codex`, for the composer's model picker.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub hide_older_codex_models: bool,
    /// `agents.hide_older_models.claude`, likewise.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub hide_older_claude_models: bool,
    /// `agents.order`: the agents new sessions offer, in order; `None`
    /// offers every one in the default order.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_order: Option<Vec<chasm_model::Harness>>,
    /// The file's problems as of its last reading, for the app to show.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub diagnostics: Vec<chasm_model::config::Diagnostic>,
    /// Every setting in force with where the file sets it, for the
    /// settings page; those of the last reading that applied.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub settings: Vec<chasm_model::config::Setting>,
    /// Whether the real config file (after following symlinks) exists and
    /// has no write permission bit.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub read_only: bool,
}

impl AppConfig {
    /// Whether `harness`'s model picker leaves out the older versions of
    /// its models.
    pub fn hides_older_models(&self, harness: chasm_model::Harness) -> bool {
        match harness {
            chasm_model::Harness::Claude => self.hide_older_claude_models,
            chasm_model::Harness::Codex => self.hide_older_codex_models,
            _ => false,
        }
    }
}

/// A change to a subscription's state.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum Op {
    /// Inserts the row, or replaces the row with the same [`Key`].
    Upsert(Box<Row>),
    /// Appends `text` to the text of a streaming assistant text or reasoning
    /// item; nothing else is appended to (a tool call's input arrives whole,
    /// by `Upsert`). `base_len` is the length of that text before the append,
    /// in UTF-8 bytes; a mismatch is a bug and the client resubscribes. `rev`
    /// is the item's revision after it.
    Append {
        id: ItemId,
        rev: ItemRev,
        base_len: u32,
        text: String,
    },
    /// Removes the row with this key; nothing if there is none.
    Remove(Key),
    /// The timeline scope now holds `len` items.
    Len { len: u64 },
}

/// A whole published record. Each topic holds rows of some of these kinds.
// Most rows are sessions, so boxing the largest variant would save nothing.
#[allow(clippy::large_enum_variant)]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum Row {
    Session(SessionSummary),
    Project(ProjectRow),
    Worktree(WorktreeRow),
    Daemon(DaemonRow),
    Terminal(TerminalRow),
    WorktreeOp(Box<WorktreeOpRow>),
    WorktreeMerge(crate::WorktreeMergeRow),
    /// A `Live` topic's single row.
    Live(Box<LiveSnapshot>),
    Item(TimelineRow),
    /// A worktree's windows, replaced whole on every change.
    WorktreeLayout(WorktreeLayout),
    /// The `Workspace` topic's single selection row.
    WorkspaceSelection(WorkspaceSelection),
    /// One of the user's own status bar items.
    StatusItem(Box<StatusItemRow>),
    /// An automation with its latest state, in the `Index` topic.
    Automation(Box<crate::AutomationRow>),
}

impl Row {
    pub fn key(&self) -> Key {
        match self {
            Row::Session(s) => Key::Session { id: s.id },
            Row::Project(p) => Key::Project { id: p.id.clone() },
            Row::Worktree(w) => Key::Worktree {
                project: w.project.clone(),
                path: w.path.clone(),
            },
            Row::Daemon(_) => Key::Daemon {},
            Row::Terminal(t) => Key::Terminal { id: t.id },
            Row::WorktreeOp(o) => Key::WorktreeOp { id: o.id },
            Row::WorktreeMerge(m) => Key::WorktreeMerge { id: m.id },
            Row::Live(_) => Key::Live {},
            Row::Item(i) => Key::Item {
                id: i.item.id.clone(),
            },
            Row::WorktreeLayout(l) => Key::WorktreeLayout {
                worktree: l.worktree.clone(),
            },
            Row::WorkspaceSelection(_) => Key::WorkspaceSelection {},
            Row::StatusItem(i) => Key::StatusItem {
                file: i.file.clone(),
            },
            Row::Automation(a) => Key::Automation { id: a.id.clone() },
        }
    }
}

/// Identifies a row within its topic.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Key {
    Session { id: SessionId },
    Project { id: ProjectId },
    Worktree { project: ProjectId, path: String },
    Daemon {},
    Terminal { id: TerminalId },
    WorktreeOp { id: ActionId },
    WorktreeMerge { id: ActionId },
    Live {},
    Item { id: ItemId },
    WorktreeLayout { worktree: WorktreeRef },
    WorkspaceSelection {},
    StatusItem { file: String },
    Automation { id: crate::AutomationId },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TimelineRow {
    pub pos: TimelinePos,
    pub rev: ItemRev,
    pub item: Item,
    /// The length in UTF-8 bytes of the item's whole text, when its text
    /// (an assistant reply, reasoning, a prompt, a plan) is cut short to a
    /// preview; [`FetchReq::ItemContent`](crate::FetchReq::ItemContent)
    /// reads the whole. No [`Op::Append`] follows a cut text: the row is
    /// sent again if its preview changes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text_total: Option<u64>,
}

/// An item's place in its scope: increasing in timeline order, fixed for the
/// item while the projection epoch holds. Not dense.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct TimelinePos(pub u64);

/// An item's revision: `n` grows with every change to the item within
/// projection epoch `epoch`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct ItemRev {
    pub epoch: u64,
    pub n: u64,
}

/// Where the next older page starts: rows strictly before `before`.
/// Clients pass it back unchanged.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct PageCursor {
    pub epoch: u64,
    pub before: TimelinePos,
}

// Its opacity is a number chasmd checked, and JSON has no NaN.
impl Eq for AppConfig {}

fn default_light_theme() -> chasm_model::config::ThemeId {
    chasm_model::config::DEFAULT_LIGHT_THEME
}

fn is_default_light_theme(theme: &chasm_model::config::ThemeId) -> bool {
    *theme == default_light_theme()
}

fn default_dark_theme() -> chasm_model::config::ThemeId {
    chasm_model::config::DEFAULT_DARK_THEME
}

fn is_default_dark_theme(theme: &chasm_model::config::ThemeId) -> bool {
    *theme == default_dark_theme()
}

fn inactive_pane_opacity() -> f32 {
    chasm_model::config::DEFAULT_INACTIVE_PANE_OPACITY
}

fn is_inactive_pane_opacity(o: &f32) -> bool {
    *o == inactive_pane_opacity()
}

fn project_icon_size() -> u8 {
    chasm_model::config::DEFAULT_PROJECT_ICON_SIZE
}

fn is_project_icon_size(size: &u8) -> bool {
    *size == project_icon_size()
}

fn yes() -> bool {
    true
}

fn is_yes(b: &bool) -> bool {
    *b
}

fn is_default_editor(editor: &chasm_model::config::Editor) -> bool {
    *editor == chasm_model::config::Editor::default()
}
