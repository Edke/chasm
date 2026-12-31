//! chasm's settings: the file `config.yaml`, written by hand. chasm rewrites
//! one fixed key's line at a time, by [`with_setting`].
//!
//! - **Where**: [`CONFIG_ENV`] if set, else `$XDG_CONFIG_HOME/chasm/config.yaml`
//!   when that variable is an absolute path, else
//!   `~/.config/chasm/config.yaml` ([`path`]). Every channel reads the same
//!   file. No file means every key has its default.
//! - **Who reads it**: chasmd, which watches it and applies a saved change to
//!   what starts afterwards, and publishes what the app needs; and
//!   `chasm config`. The app never reads it. chasmd writes one setting
//!   into it when the app asks, keeping the rest of the file as it is
//!   ([`with_setting`]).
//! - **Merge**: a key's default, then its value at the top level, then its
//!   value under `channels.<channel>`, the running channel's entry:
//!
//!   ```yaml
//!   retention:
//!     keep: 7d
//!   channels:
//!     dev-foo:
//!       retention: { keep: 1h }
//!   ```
//!
//! - **Problems**: a file that isn't valid YAML, or whose top isn't a
//!   mapping, changes nothing: chasmd keeps what it read last ([`Parsed`]'s
//!   `config` is `None`). A key whose value is wrong is ignored and keeps
//!   the value from below it; the others apply. An unknown key is a
//!   warning. Each comes with its line ([`Diagnostic`]).
//!
//! The user's colour themes are files of their own, in `themes/` beside
//! this one ([`themes`]).
//!
//! Durations are written like `7d`, `10m`, `30s` or `1h 30m`, and paths
//! may start with `~/`. The keys are [`Config`]'s fields, grouped as
//! written.

mod edit;
mod editor;
mod fonts;
pub mod ghostty;
mod hidden;
pub use chasm_model::config::keys;
pub use chasm_model::config::popups;
pub use yaml::{flat_mapping as yaml_flat_mapping, within_diagnostic_limits};
mod profiles;
mod sections;
mod show;
pub mod themes;
use crate::sections::Table;
mod yaml;

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::fs;
use std::io;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use chasm_model::{AgentMode, Harness};

pub use crate::edit::{with_project_root, with_setting, with_status_bar};
pub use crate::editor::{Editor, Fill, Place, Template};
pub use crate::fonts::{Fonts, SystemFonts};
pub use crate::hidden::{HarnessOf, HiddenSource};
pub use crate::keys::{
    COMMAND_NAMES, COMPOSER_COMMAND_NAMES, DEFAULT_COMPOSER, DEFAULT_DIRECT, DEFAULT_PREFIX,
    DEFAULT_PREFIX_KEY, KeyBinding, Keys, PANE_KEYS, QUIT_KEY, RESTART_KEY, TOGGLE_STEPS,
    canonical, display_key, parse_key, parse_sequence, terminal_direct,
};
pub use crate::popups::{
    DEFAULT_PRESET, Dim, Dims, Dir, POPUP_SHELL_PRESET, PRESETS, Paste, Popup, SizeSpec,
};
pub use crate::profiles::{IMPLICIT as IMPLICIT_PROFILE, Profile, default_profile, profile_ids};
pub use crate::themes::Themes;
pub mod worktree;
use crate::yaml::{Entry, Kind, Node};
pub use chasm_model::config::{
    BannerScope, BarEntry, BarLayout, BarMove, BarPart, BarSide, CustomColors, CustomTerminal,
    CustomTheme, Diagnostic, GhosttyTerminal, GithubAction, GithubLevel, Lock, NotificationSound,
    NotificationSounds, OutsideProcesses, PaddingColor, PopupScope, Rgb, SYNTAX_ROLES, Script,
    Setting, Severity, SidebarSort, SoundPlatform, Source, SpinnerColor, SpinnerStyle,
    TerminalColors, TerminalFont, TerminalThemeSetting, ThemeId, ThemeSetting, UsageMeters,
};

/// Names the config file instead of the default location.
pub const CONFIG_ENV: &str = "CHASM_CONFIG";

/// The effective settings of one channel.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Config {
    /// `editor`: the command that opens a worktree, or a file at a line,
    /// in an editor, and where it runs ([`Editor`]). Written as a command,
    /// e.g. `zed`, `code --new-window` or `nvim`, the directory or file is
    /// appended as its last argument. A terminal editor (vim, nvim, hx,
    /// emacs, nano, kak, micro…) opens in a new terminal tab of the
    /// worktree. Default: the first of `$VISUAL` and `$EDITOR` that is an
    /// editor chasm knows, else an installed GUI editor found by command on
    /// Linux or by app bundle on macOS.
    pub editor: Editor,
    /// `project_roots`: the directories whose git repositories, those
    /// directly inside them, the app offers to open, e.g. `[~/code,
    /// ~/work]`. Default: none, as `None`.
    pub project_roots: Option<Vec<PathBuf>>,
    pub retention: Retention,
    pub terminal: Terminal,
    pub worktree: Worktree,
    pub ui: Ui,
    pub sidebar: Sidebar,
    pub status_bar: StatusBar,
    pub github: Github,
    pub changes: Changes,
    /// `notifications.banners`: which alerts show a banner.
    pub banners: BannerScope,
    pub notification_sounds: NotificationSounds,
    pub agents: Agents,
    pub power: Power,
    pub history: History,
    pub titles: Titles,
    pub updates: Updates,
    pub devices: Devices,
    /// `keys`: key bindings over the built-in ones.
    pub keys: Keys,
    /// `popups`: named commands a key can run over the window.
    pub popups: BTreeMap<String, Popup>,
    pub scripts: BTreeMap<String, Script>,
    /// `popup_sizes`: presets for a popup's `size`, over the built-in ones.
    pub popup_sizes: BTreeMap<String, Dims>,
    /// `profiles`: the sets of accounts, in the file's order, one of them
    /// the default. `None` without the section: one implicit profile,
    /// [`IMPLICIT_PROFILE`], whose children take chasmd's own environment.
    /// Empty when every profile written has an error.
    pub profiles: Option<Vec<Profile>>,
}

/// `retention`: how long chasmd keeps what it no longer needs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Retention {
    /// `retention.keep`: how old receipts, delivered prompts and other
    /// records no session reads any more get before they are deleted.
    /// Transcripts and sessions are kept. Default `7d`.
    pub keep: Duration,
    /// `retention.prune_every`: the time between deletion passes. Default
    /// `10m`.
    pub prune_every: Duration,
}

/// `terminal`: terminals started from then on, how every terminal
/// draws its cursor, and the font of every terminal.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Terminal {
    /// `terminal.shell`: the shell terminals run, an absolute path to an
    /// executable. Default: the user's login shell, else `/bin/zsh`.
    pub shell: Option<PathBuf>,
    /// `terminal.shell_integration`: whether zsh and bash terminals load a
    /// script that marks prompts and commands with OSC 133, so a finished
    /// command can mark its terminal. Default true.
    pub shell_integration: bool,
    /// `terminal.scrollback`: lines of scrollback history a terminal
    /// keeps, 0 for none, up to the terminal's limit. Default: the
    /// terminal's own, 10000.
    pub scrollback: Option<usize>,
    /// `terminal.cursor_blink`: whether a focused terminal's cursor blinks.
    /// A program can still ask for a blinking cursor when it is off, as
    /// shells and editors do through DECSCUSR. Default false.
    pub cursor_blink: bool,
    /// `terminal.option_as_meta`: whether Option chords reach a terminal's
    /// program as Meta (Esc-prefixed) instead of composing characters.
    /// Enabled by default on Linux, disabled on macOS.
    pub option_as_meta: bool,
    /// `terminal.padding_color`: what colours the space round a
    /// terminal's grid. Default `extend`.
    pub padding_color: PaddingColor,
    /// `terminal.theme`: where terminals take their colours from, `app`
    /// (the app theme's) or `ghostty`. With `ghostty`, a file load reads
    /// the user's Ghostty config ([`ghostty`]) into [`Terminal::ghostty`]
    /// and gives each of these keys Ghostty's value, its default where
    /// Ghostty's config sets none, unless chasm's file sets the key:
    /// `terminal.font_family` (`font-family`, every installed one),
    /// `terminal.font_size` (`font-size`), `terminal.line_height` (1, the
    /// font's own, as Ghostty draws it), `terminal.cursor_blink`
    /// (`cursor-style-blink`, on unless `false`) and
    /// `ui.inactive_pane_opacity` (`unfocused-split-opacity`). Without a
    /// Ghostty config terminals keep the app theme's colours, with a
    /// warning. Default `app`.
    pub theme: TerminalThemeSetting,
    /// The colours and sources `terminal.theme: ghostty` found; `None`
    /// otherwise, or without a Ghostty config.
    pub ghostty: Option<Box<GhosttyTerminal>>,
    pub font: TerminalFont,
    /// `terminal.remain_on_exit`: a terminal whose process exits by itself
    /// keeps its pane, showing how it ended, with ↵ to open a new shell
    /// there. Default `false`: its pane closes, and its tab with its last
    /// pane.
    pub remain_on_exit: bool,
    /// `terminal.copy_on_select`: whether selecting text in a terminal
    /// with the mouse copies it to the clipboard when the selection ends
    /// (the button is released), as ⌘C would. The selection stays.
    /// Default true.
    pub copy_on_select: bool,
    /// `terminal.popup_size`: the size of a worktree's popup shell (⌃F p),
    /// written as a popup's `size`: a preset's name (`small`, `medium`,
    /// `big`, `large` or one of `popup_sizes`), a share of the window like
    /// `70%`, or `{ width: 160, height: 80% }` in cells or percent. The
    /// window's size and the terminal font set it as the popup opens and
    /// whenever either changes. Default `big`.
    pub popup_size: SizeSpec,
    /// `terminal.popup_scope`: whether ⌃F p shows the selected worktree's
    /// own popup shell or one popup shell shared by every worktree and
    /// project. Default `worktree`.
    pub popup_scope: PopupScope,
}

/// Personal policy and defaults for worktree operations.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Worktree {
    pub defaults: worktree::Defaults,
    /// `worktree.hook_timeout`: how long one hook of a worktree's
    /// creation, merge or removal may run before it is stopped, and the
    /// `git fetch` of its creation. Default `10m`.
    pub hook_timeout: Duration,
    /// `worktree.cleanup.idle_after`: how long a worktree goes without
    /// activity before cleanup lists it as idle. Default `14d`.
    pub cleanup_idle_after: Duration,
    /// `worktree.cleanup.disposable`: names of ignored files and
    /// directories that removing a worktree may delete without asking,
    /// wherever they are in it: build output, dependencies, caches.
    /// Default [`chasm_model::config::DISPOSABLE`].
    pub cleanup_disposable: Vec<String>,
    /// `worktree.remove_on_merge`: names of the projects whose worktrees
    /// chasmd removes when their pull request merges and nothing holds
    /// them. Default none.
    pub remove_on_merge: Vec<String>,
}

/// `ui`: the app's look.
#[derive(Clone, Debug, PartialEq)]
pub struct Ui {
    /// The themes of the user's theme files ([`themes`]), which the next
    /// three can name too. Not a key.
    pub custom_themes: Vec<ThemeId>,
    /// `ui.theme`: the app's colour theme: a built-in theme name, or `system`
    /// to follow the OS appearance using `ui.light_theme` and `ui.dark_theme`.
    /// Default `default`.
    pub theme: ThemeSetting,
    /// `ui.light_theme`: the built-in theme used when `ui.theme` is `system`
    /// and the OS appearance is light. Default `catppuccin-latte`.
    pub light_theme: ThemeId,
    /// `ui.dark_theme`: the built-in theme used when `ui.theme` is `system`
    /// and the OS appearance is dark. Default `default`.
    pub dark_theme: ThemeId,
    /// `ui.text_size`: the size in pixels of the app's body text, from
    /// [`Ui::MIN_TEXT_SIZE`] to [`Ui::MAX_TEXT_SIZE`]; the rest of its
    /// text, and the rows and icons around it, scale with it; terminals
    /// have their own size, `terminal.font_size`. ⌘= and ⌘- change the
    /// size from this unless a terminal has focus, and ⌘0 goes back to
    /// it. Default 14.
    pub text_size: u8,
    /// `ui.project_icons`: whether projects have icons beside their names in
    /// the sidebar. Without them each folds by its chevron, whatever
    /// `sidebar.hide_project_chevrons` says. Default `true`.
    pub project_icons: bool,
    /// `ui.project_icon_size`: the side of those icons in pixels at the
    /// default text size, from [`Ui::MIN_PROJECT_ICON_SIZE`] to
    /// [`Ui::MAX_PROJECT_ICON_SIZE`]; it scales with the interface.
    /// Undocumented. Default 18.
    pub project_icon_size: u8,
    /// `ui.spinner`: how working agents and spinners animate. Default `spinner`.
    pub spinner: SpinnerStyle,
    /// `ui.spinner_color`: the working-agent indicator's colour, either a
    /// theme-aware named colour or a `#rrggbb` hex value. Default `green`.
    pub spinner_color: SpinnerColor,
    /// `ui.inactive_pane_opacity`: how opaque the panes other than the
    /// selected one are drawn while a tab is split, from 0 to 1; 1 leaves
    /// them undimmed. Default [`Ui::DEFAULT_INACTIVE_PANE_OPACITY`].
    pub inactive_pane_opacity: f32,
    /// `ui.window_decorations`: who draws the window's title bar, border
    /// and resize edges on Linux, and its title bar on Windows. Read when
    /// the app starts. Default `client`.
    pub window_decorations: WindowDecorations,
    /// `ui.keep_running`: whether the app goes on on Linux once its last
    /// window closes, to notify the user, with an icon in the system tray.
    /// It always does on macOS and never on Windows. Default `false`.
    pub keep_running: bool,
    /// `ui.detailed_steps`: whether chats start with every command, read,
    /// search and edit on a row of its own rather than folded into
    /// summaries. `toggle-steps` switches the chat in view. Default `false`.
    pub detailed_steps: bool,
}

/// The values of `ui.window_decorations`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum WindowDecorations {
    /// `client`: the app draws its own controls, border, rounded corners
    /// and shadow, and the desktop adds no title bar.
    #[default]
    Client,
    /// `server`: the desktop draws its own title bar and frame around the
    /// window.
    Server,
}

impl WindowDecorations {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Client => "client",
            Self::Server => "server",
        }
    }

    /// Reads `client` or `server`.
    pub fn parse(text: &str) -> Option<Self> {
        match text.trim() {
            "client" => Some(Self::Client),
            "server" => Some(Self::Server),
            _ => None,
        }
    }
}

// The opacity is checked to be a finite number.
impl Eq for Ui {}

fn show_sound(sound: &Option<NotificationSound>) -> String {
    sound
        .as_ref()
        .map_or("none", NotificationSound::name)
        .to_owned()
}

fn notification_sound(node: &Node) -> Result<Option<NotificationSound>, String> {
    let text = scalar(node, "a sound name, a sound file or none")?;
    if text.trim() == "none" {
        Ok(None)
    } else {
        text.trim().parse().map(Some)
    }
}

/// `sidebar`: what the app's sidebar lists.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Sidebar {
    /// `sidebar.outside_processes`: which processes chasm didn't start,
    /// found working in a worktree, get a line in its card. A process and
    /// what it started are one, named by the process, or by what it runs
    /// if it is a shell. tmux, interactive shells such as a tmux pane's
    /// or a terminal tab's (what they run counts on its own) and
    /// workmux's own helpers are never among them. The worktree's hover
    /// card counts those without a line, and the Processes popover, Stop
    /// process…, the remove sheet, `chasm agent remove` and worktree
    /// cleanup list them all. Those in a removed worktree get a line only
    /// with `all` too. Default `none`.
    pub outside_processes: OutsideProcesses,
    /// `sidebar.sort`: the order of worktrees and their lines, `manual` as
    /// the user arranged them or `activity` as their agents last changed
    /// state, within projects that keep the user's order either way. The
    /// sidebar's sort button overrides it until it changes. Default
    /// `manual`.
    pub sort: SidebarSort,
    /// `sidebar.hide_project_chevrons`: leaves out the chevron before each
    /// project's icon; a click on the icon folds the project instead. No
    /// effect while `ui.project_icons` is off.
    /// Default `false`.
    pub hide_project_chevrons: bool,
    /// `sidebar.compact_worktrees`: a worktree with one agent and nothing
    /// else is one row, the agent's, with its branch on a second line.
    /// Default `false`.
    pub compact_worktrees: bool,
}

/// `status_bar`: what stands in the app's status bar. What the two lists
/// name is in the bar, in that order, and nothing else is, nor does a
/// program run that neither names.
///
/// ```yaml
/// status_bar:
///   left: [connection, agents, memory, pull_request, buildbox.py]
///   right: [disk.sh, update, usage]
///   usage:
///     style: stacked
/// ```
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StatusBar {
    /// `status_bar.left`: names of Chasm's own parts and of programs in the
    /// `statusbar` folder beside the config file ([`BarEntry`]). Default,
    /// as `None`: `[connection, agents, memory, pull_request]`, without
    /// those `status_bar.right` lists.
    pub left: Option<Vec<BarEntry>>,
    /// `status_bar.right`: as `status_bar.left`. Default `[update, usage]`,
    /// without those the left lists.
    pub right: Option<Vec<BarEntry>>,
    /// `status_bar.usage.style`: how `usage` draws each provider's plan
    /// usage. Default columns.
    pub usage_style: UsageMeters,
}

impl StatusBar {
    /// What the file lists for `side`.
    pub fn side(&self, side: BarSide) -> Option<&[BarEntry]> {
        match side {
            BarSide::Left => self.left.as_deref(),
            BarSide::Right => self.right.as_deref(),
        }
    }

    /// What stands in the bar.
    pub fn layout(&self) -> BarLayout {
        BarLayout::of(self.side(BarSide::Left), self.side(BarSide::Right))
    }
}

/// `github`: each project's new issues and pull requests in the sidebar, and
/// the agents to start on them. Only the config file sets it, never a
/// project's `.chasm.yaml`, so a cloned repository can't decide what runs.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Github {
    /// `github.show_new`: `everything`, `for_me` or `off`, for projects
    /// without their own choice. Default `auto`, as `None`: `everything` for
    /// repositories your account owns, `for_me` for others.
    pub show_new: Option<GithubLevel>,
    /// `github.issue_actions`: what an issue's row offers, the first on its
    /// button.
    pub issue_actions: Vec<GithubAction>,
    /// `github.pr_actions`: the same for a pull request's row.
    pub pr_actions: Vec<GithubAction>,
}

/// `changes`: the Changes panel. Only the config file sets it, never a
/// project's `.chasm.yaml`, so a cloned repository can't decide what an
/// agent is told.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Changes {
    /// `changes.commit_prompt`: what the Commit button sends to the agent,
    /// on one line or several. Default, also when empty:
    /// [`Changes::COMMIT_PROMPT`], as `None`.
    pub commit_prompt: Option<String>,
    /// `changes.review_prompt`: what the agent is asked to do with a pull
    /// request's review comments, on one line or several. Default, also when
    /// empty: [`Changes::REVIEW_PROMPT`], as `None`.
    pub review_prompt: Option<String>,
}

impl Changes {
    /// What Commit sends without `changes.commit_prompt`.
    pub const COMMIT_PROMPT: &str = "Commit the uncommitted changes.";

    /// What review comments ask without `changes.review_prompt`. The prompt
    /// itself also names the pull request.
    pub const REVIEW_PROMPT: &str = "Address these review comments. Don't reply on GitHub.";
}

/// `agents`: session defaults, model choices and agent lifecycle.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Agents {
    /// `agents.default_mode.<harness>`: the mode a new session of
    /// Claude Code, agy, OpenCode or Codex starts in. OpenCode takes
    /// `default` (Build) or `plan`. Claude Code and OpenCode keep their
    /// own defaults unless configured. agy and Codex start in
    /// `bypassPermissions`. The composer's Mode menu writes it for the
    /// session's harness ("Use … for new … sessions").
    pub default_mode: BTreeMap<Harness, AgentMode>,
    /// Set `agents.hide_older_models.codex` to show the newest version of
    /// each GPT family in the Codex model picker. It defaults to `false`.
    /// Saving `config.yaml` updates open sessions too.
    ///
    /// ```yaml
    /// agents:
    ///   hide_older_models:
    ///     codex: true
    /// ```
    ///
    /// For IDs like `gpt-6-sol` and `gpt-6.1-sol`, chasm groups by the full
    /// suffix (lowercase words separated by hyphens) and compares major
    /// and minor numbers, treating a missing minor as zero. For example,
    /// `gpt-6.10-sol` supersedes `gpt-6.9-sol`, while `gpt-6-sol-mini` stays
    /// separate. The picker keeps Codex's order and labels, leaves other
    /// IDs alone and always shows the next turn's model checked, even
    /// when it's an older default. Sessions, effort choices, presets and
    /// the CLI still use the full catalog.
    pub hide_older_codex_models: bool,
    /// Set `agents.hide_older_models.claude` to show the newest version of
    /// each Claude family (Opus, Sonnet and so on) in the Claude Code
    /// model picker. It defaults to `false`. Saving `config.yaml` updates
    /// open sessions too.
    ///
    /// ```yaml
    /// agents:
    ///   hide_older_models:
    ///     claude: true
    /// ```
    ///
    /// An alias such as `opus` counts as the version it resolves to, and
    /// versions compare by number, so `claude-opus-5-6` supersedes
    /// `claude-opus-5`. A model with a context window tag, such as
    /// `opus[1m]`, is only superseded by one with the same tag. As with
    /// Codex, the picker keeps the order and labels, leaves other IDs
    /// alone and always shows the next turn's model checked. Sessions,
    /// effort choices, presets and the CLI still use the full catalog.
    pub hide_older_claude_models: bool,
    /// `agents.idle_stop`: how long an agent waits for a prompt before
    /// chasmd stops its process to free its memory, or `off`. The session
    /// stays open, and its next prompt resumes the agent's conversation in
    /// a new process. An agent with background tasks, an open request or
    /// a prompt on its way is left running. Default `1h`.
    pub idle_stop: Option<Duration>,
    /// `agents.idle_compact`: compact a running Claude chat whose context is
    /// over 200,000 tokens after about 55 minutes idle, once, while its 1-hour
    /// prompt cache is still warm. Skips archived chats, chats with a composer
    /// draft, chats with a wake-up due before the cache expires, finished
    /// merged workers, and 5-minute API-key caches. Default `false`.
    pub idle_compact: bool,
    /// `agents.auto_continue`: once a rate limit whose reset time the
    /// agent gave ends the session's latest turn, chasmd sends it a short
    /// prompt to continue once the limit resets, unless the user sent it
    /// anything since or archived or snoozed it. Default `true`.
    pub auto_continue: bool,
    /// `agents.direnv`: start an agent in a folder with the environment
    /// direnv gives it, as a shell started there would, so a parent
    /// folder's `.envrc` setting `GH_HOST` reaches the agent. chasmd runs
    /// `direnv export json` in the run's directory when `direnv` is on its
    /// `PATH`, and the same for a command run in a terminal
    /// (`chasm terminal create --command`) or a popup; an interactive shell
    /// terminal loads direnv through the user's own shell hook instead.
    /// direnv's trust applies: an `.envrc` that isn't allowed is skipped,
    /// never allowed by Chasm (run `direnv allow`). A missing, failing or
    /// slow (over 3 seconds) direnv is skipped and the run starts without
    /// it. What chasm sets wins over direnv: a profile's variables (its
    /// harness directories and `env`), the agent login and API settings
    /// a configured profile keeps out, a harness's own variables, `CHASM_*`,
    /// and the `chasm` directory first on `PATH`. `chasm ctl session info` lists
    /// the names, never the values, of the variables applied to a session's
    /// latest run. Default `true`.
    pub direnv: bool,
    /// `agents.default_harness`: the agent `chasm agent new` starts when
    /// nothing else chooses one: `claude`, `agy`, `pi`, `codex` or `opencode`. A new
    /// agent's harness comes from `--harness`, else its `--agent` preset,
    /// else the agent session running the command, else this. Its model
    /// and effort come from `--model` and `--effort`, else the preset,
    /// else the harness's own settings, as for a new chat in the app;
    /// never from the session running the command. Default `claude`.
    pub default_harness: Option<Harness>,
    /// `agents.order`: the agents the app offers for a new session, in the
    /// order it lists them: its agent picker, ⇧⇥ in a new session's
    /// composer and the sidebar's Continue in… menu. An agent left out is
    /// hidden from them and skipped by ⇧⇥. A new session starts the
    /// project's last agent if it's listed and can run, else the first
    /// listed that can, and only when none can, an unlisted one that can.
    /// A session already running a hidden agent keeps it, and `chasm agent
    /// new`, `--harness` and `agents.default_harness` still start any
    /// agent. Each entry is `claude`, `agy`, `pi`, `codex` or `opencode`, at most once;
    /// a list naming no agent, another name or one twice is an error and
    /// the default applies. Default: every agent, in the order `claude`,
    /// `pi`, `agy`, `codex`, `opencode`.
    ///
    /// ```yaml
    /// agents:
    ///   order: [codex, claude, pi]
    /// ```
    pub order: Option<Vec<Harness>>,
    /// `agents.presets.<name>`: a named way to start an agent, which
    /// `chasm agent new --agent <name>` applies. Each has the optional keys
    /// `harness` (`claude`, `agy`, `pi`, `codex` or `opencode`; without it the harness
    /// `new` would take anyway, see `agents.default_harness`), `model` and
    /// `effort`, the last two ones its harness lists, Claude's where it
    /// names none. A flag
    /// given beside `--agent` overrides the preset's key. A name is
    /// letters, digits, `-` and `_`; a preset with an error is left out.
    ///
    /// ```yaml
    /// agents:
    ///   presets:
    ///     reviewer: { harness: codex, model: gpt-5.5, effort: high }
    /// ```
    pub presets: BTreeMap<String, AgentPreset>,
}

/// One entry of `agents.presets`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AgentPreset {
    /// `harness`; `None` leaves the choice to `chasm agent new`'s other
    /// sources.
    pub harness: Option<Harness>,
    /// `model`, checked against the preset's harness.
    pub model: Option<String>,
    /// `effort`, checked against the preset's harness.
    pub effort: Option<String>,
}

impl Default for Agents {
    fn default() -> Self {
        Self {
            default_mode: BTreeMap::new(),
            hide_older_codex_models: false,
            hide_older_claude_models: false,
            idle_stop: Some(Duration::from_secs(3600)),
            idle_compact: false,
            auto_continue: true,
            direnv: true,
            default_harness: None,
            order: None,
            presets: BTreeMap::new(),
        }
    }
}

/// `titles`: how chasm names an unnamed session. The first prompt serves
/// as its title until a model supplies a short one. The agent's own title
/// takes precedence over both, and the user's Rename overrides all three.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Titles {
    /// `titles.generate`: whether chasmd asks a model for a session's title.
    /// It asks once the first prompt starts a turn. It runs [`Titles::harness`]
    /// once with the session profile's account in a directory of chasmd's
    /// own, with no tools or session persistence. The call stays out of
    /// chasm's history. On failure, chasmd logs a warning and retries the
    /// next time it loads the session. Until then the first prompt serves
    /// as the title. Default `true`.
    pub generate: bool,
    /// `titles.harness`: the agent asked for titles and for the names of
    /// branches made for a prompt, one of [`Titles::HARNESSES`]: `claude`
    /// (`claude -p`), `codex` (`codex exec`) or `pi` (`pi -p`). Unset, the
    /// first of them the profile can run and finds installed.
    pub harness: Option<Harness>,
    /// `titles.model`: the model the harness is given for it, an alias
    /// like `haiku` or a full model name. Default: `haiku` for Claude Code,
    /// the agent's own default model for Codex and Pi.
    pub model: Option<String>,
}

impl Titles {
    /// The model `claude` is given without `titles.model`.
    pub const CLAUDE_MODEL: &str = "haiku";

    /// The agents that can be asked, in the order an unset
    /// `titles.harness` tries them.
    pub const HARNESSES: [Harness; 3] = [Harness::Claude, Harness::Codex, Harness::Pi];

    /// The model `harness` is given: `titles.model`, else Claude Code's
    /// [`Titles::CLAUDE_MODEL`]; `None` for Codex's and Pi's own.
    pub fn model(&self, harness: Harness) -> Option<&str> {
        match (&self.model, harness) {
            (Some(model), _) => Some(model),
            (None, Harness::Claude) => Some(Self::CLAUDE_MODEL),
            (None, _) => None,
        }
    }

    /// The agents to try, in order: `titles.harness`, else
    /// [`Titles::HARNESSES`].
    pub fn candidates(&self) -> Vec<Harness> {
        self.harness.map_or(Self::HARNESSES.to_vec(), |h| vec![h])
    }
}

impl Default for Titles {
    fn default() -> Self {
        Self {
            generate: true,
            harness: None,
            model: None,
        }
    }
}

/// `updates`: how the app looks for new releases.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Updates {
    /// `updates.check`: whether an installed release of the app looks for
    /// a newer release on its own, 30 seconds after it starts and every
    /// six hours, and downloads one it finds, to install when the user
    /// restarts. Builds from source never do. Default `true`.
    pub check: bool,
}

impl Default for Updates {
    fn default() -> Self {
        Self { check: true }
    }
}

/// `devices`: the iOS Simulators Chasm gives worktrees. How a project's are
/// set up is in its own file, as [`worktree::Devices`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Devices {
    /// `devices.enabled`: whether worktrees can have an iOS Simulator
    /// of their own. While off, chasmd looks at no simulator, and turning
    /// it off shuts down those it booted. Default `false`.
    pub enabled: bool,
    /// `devices.max`: how many of Chasm's simulators may be
    /// booted at once. Default `auto`, `None` here: as many as the memory
    /// that is free has room for.
    pub max: Option<u8>,
}

impl Devices {
    /// How many of Chasm's devices may be booted at once, whatever is set.
    pub const LIMIT: u8 = 4;
}

/// `power`: what chasmd asks of the machine's power management.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Power {
    /// `power.keep_awake`: when chasmd keeps the machine from
    /// sleeping. Default `while_working`.
    pub keep_awake: KeepAwake,
}

/// The values of `power.keep_awake`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum KeepAwake {
    /// `while_working`: while any agent's turn runs and waits on no
    /// request. The display may still sleep, and closing the lid still
    /// sleeps the machine.
    #[default]
    WhileWorking,
    /// `off`: never.
    Off,
}

impl KeepAwake {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::WhileWorking => "while_working",
            Self::Off => "off",
        }
    }
}

/// `history`: which past sessions History and search list.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct History {
    /// `history.hidden_sources`: logs and run directories naming sessions
    /// other tools started in a harness chasm reads, which History, search
    /// and recent-session lists leave out; History's agent filter shows
    /// them again with "Tool sessions". A session chasm runs is never left
    /// out. Each entry is a [`HiddenSource`]; `[]` hides nothing. Default,
    /// as `None`: consult-llm's call log and running calls
    /// ([`HiddenSource::consult_llm`]).
    pub hidden_sources: Option<Vec<HiddenSource>>,
}

impl History {
    /// The sources in force: those set, else consult-llm's. `var` reads the
    /// environment.
    pub fn hidden_sources(
        &self,
        var: impl Fn(&str) -> Option<OsString>,
        home: &Path,
    ) -> Vec<HiddenSource> {
        match &self.hidden_sources {
            Some(sources) => sources.clone(),
            None => HiddenSource::consult_llm(var, home).into(),
        }
    }
}

impl Ui {
    pub const DEFAULT_LIGHT_THEME: ThemeId = chasm_model::config::DEFAULT_LIGHT_THEME;
    pub const DEFAULT_DARK_THEME: ThemeId = chasm_model::config::DEFAULT_DARK_THEME;
    pub const DEFAULT_TEXT_SIZE: u8 = 14;
    pub const MIN_TEXT_SIZE: u8 = 11;
    pub const MAX_TEXT_SIZE: u8 = 22;
    pub const DEFAULT_PROJECT_ICON_SIZE: u8 = chasm_model::config::DEFAULT_PROJECT_ICON_SIZE;
    /// The side of the slot the sidebar's other leading glyphs have.
    pub const MIN_PROJECT_ICON_SIZE: u8 = 14;
    /// What a project's 32 px heading holds with a little room around it.
    pub const MAX_PROJECT_ICON_SIZE: u8 = 28;
    pub const DEFAULT_INACTIVE_PANE_OPACITY: f32 =
        chasm_model::config::DEFAULT_INACTIVE_PANE_OPACITY;
}

impl Default for Config {
    fn default() -> Self {
        Self {
            editor: Editor::default(),
            project_roots: None,
            retention: Retention {
                keep: Duration::from_secs(7 * 24 * 3600),
                prune_every: Duration::from_secs(10 * 60),
            },
            terminal: Terminal {
                shell: None,
                shell_integration: true,
                scrollback: None,
                cursor_blink: false,
                option_as_meta: cfg!(target_os = "linux"),
                padding_color: PaddingColor::default(),
                theme: TerminalThemeSetting::default(),
                ghostty: None,
                font: TerminalFont::default(),
                remain_on_exit: false,
                copy_on_select: true,
                popup_size: SizeSpec::Preset(POPUP_SHELL_PRESET.to_owned()),
                popup_scope: PopupScope::default(),
            },
            worktree: Worktree {
                defaults: worktree::Defaults {
                    hook_shell: vec!["bash".into(), "-c".into()],
                    ..Default::default()
                },
                hook_timeout: Duration::from_secs(10 * 60),
                cleanup_idle_after: Duration::from_secs(14 * 86_400),
                cleanup_disposable: (chasm_model::config::DISPOSABLE.iter())
                    .map(|name| (*name).to_owned())
                    .collect(),
                remove_on_merge: Vec::new(),
            },
            ui: Ui {
                custom_themes: Vec::new(),
                theme: ThemeSetting::default(),
                light_theme: Ui::DEFAULT_LIGHT_THEME,
                dark_theme: Ui::DEFAULT_DARK_THEME,
                text_size: Ui::DEFAULT_TEXT_SIZE,
                project_icons: true,
                project_icon_size: Ui::DEFAULT_PROJECT_ICON_SIZE,
                spinner: SpinnerStyle::default(),
                spinner_color: SpinnerColor::default(),
                inactive_pane_opacity: Ui::DEFAULT_INACTIVE_PANE_OPACITY,
                window_decorations: WindowDecorations::default(),
                keep_running: false,
                detailed_steps: false,
            },
            sidebar: Sidebar::default(),
            status_bar: StatusBar::default(),
            github: Github::default(),
            changes: Changes::default(),
            banners: BannerScope::default(),
            notification_sounds: NotificationSounds::default(),
            agents: Agents::default(),
            power: Power::default(),
            history: History::default(),
            titles: Titles::default(),
            updates: Updates::default(),
            devices: Devices::default(),
            keys: Keys::default(),
            popups: BTreeMap::new(),
            scripts: BTreeMap::new(),
            popup_sizes: BTreeMap::new(),
            profiles: None,
        }
    }
}

/// A file read for one channel.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Parsed {
    /// `None` when the file couldn't be read as a whole, so nothing of it
    /// applies.
    pub config: Option<Config>,
    /// Each key's source, by dotted path; absent ones are defaults.
    pub sources: BTreeMap<&'static str, Source>,
    /// The source of each entry of a section keyed by the user's own
    /// names, which a later layer replaces one at a time: `keys.prefix_key`,
    /// `keys.<table>.<canonical key>`, `popups.<name>`,
    /// `popup_sizes.<name>` and `agents.presets.<name>`.
    pub entries: BTreeMap<String, Source>,
    /// The line of the entry that gives each fixed key its value, for
    /// those the file or the channel's entry sets.
    pub lines: BTreeMap<&'static str, u32>,
    /// The line of each key at the file's top level.
    pub sections: BTreeMap<String, u32>,
    /// The line of each key at the top of the running channel's entry.
    pub channel_sections: BTreeMap<String, u32>,
    /// The fixed keys [`with_setting`], or [`with_project_root`] for
    /// `project_roots`, can't write as the file spells them or their
    /// section, in a flow mapping or as a quoted scalar.
    pub unwritable: BTreeSet<&'static str>,
    pub diagnostics: Vec<Diagnostic>,
    /// Other files whose change changes what this reading gives: the
    /// Ghostty config and theme files `terminal.theme: ghostty` reads or
    /// would read, the directory of the user's themes and the files in it.
    pub watch: Vec<PathBuf>,
}

impl Parsed {
    /// No file: every key has its default.
    pub fn defaults() -> Self {
        Self {
            config: Some(Config::default()),
            sources: BTreeMap::new(),
            entries: BTreeMap::new(),
            lines: BTreeMap::new(),
            sections: BTreeMap::new(),
            channel_sections: BTreeMap::new(),
            unwritable: BTreeSet::new(),
            diagnostics: Vec::new(),
            watch: Vec::new(),
        }
    }

    fn broken(diagnostic: Diagnostic) -> Self {
        Self {
            config: None,
            sources: BTreeMap::new(),
            entries: BTreeMap::new(),
            lines: BTreeMap::new(),
            sections: BTreeMap::new(),
            channel_sections: BTreeMap::new(),
            unwritable: BTreeSet::new(),
            diagnostics: vec![diagnostic],
            watch: Vec::new(),
        }
    }

    pub fn has_errors(&self) -> bool {
        self.diagnostics
            .iter()
            .any(|d| d.severity == Severity::Error)
    }

    pub fn source(&self, key: &str) -> Source {
        self.sources.get(key).copied().unwrap_or(Source::Default)
    }
}

/// The config file: [`CONFIG_ENV`], else under `XDG_CONFIG_HOME` when it
/// is absolute, else under `~/.config`. `var` reads the environment.
pub fn path(var: impl Fn(&str) -> Option<OsString>, home: &Path) -> PathBuf {
    if let Some(path) = var(CONFIG_ENV).filter(|p| !p.is_empty()) {
        return PathBuf::from(path);
    }
    config_home(var("XDG_CONFIG_HOME"), home)
        .join("chasm")
        .join("config.yaml")
}

fn config_home(xdg: Option<OsString>, home: &Path) -> PathBuf {
    xdg.map(PathBuf::from)
        .filter(|dir| dir.is_absolute())
        .unwrap_or_else(|| home.join(".config"))
}

/// [`path`] from this process's environment; `None` without a home directory.
pub fn path_from_process() -> Option<PathBuf> {
    let home = chasm_core::os::home_dir()?;
    Some(path(|name| std::env::var_os(name), Path::new(&home)))
}

/// Reads the file for `channel`, resolving the terminal family from the
/// user's terminal configs even when there is no chasm file.
pub fn load(path: &Path, channel: &str, home: &Path) -> Parsed {
    reload(path, channel, home, &[])
}

/// [`load`] after an earlier reading gave the user's `themes`: a theme file
/// that no longer reads keeps its theme from them.
pub fn reload(path: &Path, channel: &str, home: &Path, themes: &[ThemeId]) -> Parsed {
    let xdg = config_home(std::env::var_os("XDG_CONFIG_HOME"), home);
    let env = ghostty::Env::from_process(home, &xdg);
    let themes = themes::read(path, themes);
    load_with_fonts(path, channel, home, &env, &SystemFonts, themes)
}

fn load_with_fonts(
    path: &Path,
    channel: &str,
    home: &Path,
    env: &ghostty::Env,
    fonts: &dyn Fonts,
    themes: Themes,
) -> Parsed {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == io::ErrorKind::NotFound => String::new(),
        Err(e) => {
            return Parsed::broken(Diagnostic::error(None, None, format!("cannot read: {e}")));
        }
    };
    parse_inner(&text, channel, home, fonts, Some(env), themes)
}

/// Reads `text` for `channel`; `home` is what `~` stands for. The fonts
/// it names are looked for among those installed.
pub fn parse(text: &str, channel: &str, home: &Path) -> Parsed {
    parse_with_fonts(text, channel, home, &SystemFonts)
}

/// [`parse`] with the user's theme files as read, whose problems join the
/// text's.
pub fn parse_with_themes(text: &str, channel: &str, home: &Path, themes: Themes) -> Parsed {
    parse_inner(text, channel, home, &SystemFonts, None, themes)
}

/// [`parse`], checking the fonts it names against `fonts`, which is asked
/// only if the file names one.
pub fn parse_with_fonts(text: &str, channel: &str, home: &Path, fonts: &dyn Fonts) -> Parsed {
    parse_inner(text, channel, home, fonts, None, Themes::default())
}

fn parse_inner(
    text: &str,
    channel: &str,
    home: &Path,
    fonts: &dyn Fonts,
    env: Option<&ghostty::Env>,
    themes: Themes,
) -> Parsed {
    let (root, more) = match yaml::parse(text) {
        Ok(parsed) => parsed,
        Err(e) => return Parsed::broken(Diagnostic::error(e.line, None, e.message)),
    };
    let (entries, more): (&[Entry], bool) = match root.as_ref().filter(|root| !root.is_null()) {
        None => (&[], false),
        Some(Node {
            kind: Kind::Map(entries),
            ..
        }) => (entries, more),
        Some(root) => {
            return Parsed::broken(Diagnostic::error(
                Some(root.line),
                None,
                format!("expected a mapping of keys, not {}", root.kind_name()),
            ));
        }
    };
    let mut merge = Merge {
        config: Config::default(),
        sources: BTreeMap::new(),
        entries: BTreeMap::new(),
        lines: BTreeMap::new(),
        sections: BTreeMap::new(),
        channel_sections: BTreeMap::new(),
        diagnostics: Vec::new(),
        binding_lines: BTreeMap::new(),
        font_lines: None,
        bar_lines: Default::default(),
        github_actions: Default::default(),
        profile_lines: Default::default(),
        fonts,
        home,
    };
    merge.config.ui.custom_themes = themes.themes;
    if more {
        merge.diagnostics.push(Diagnostic {
            severity: Severity::Warning,
            line: None,
            key: None,
            message: "only the first YAML document is read".to_owned(),
            file: None,
        });
    }
    merge.mapping(entries, "", "", Source::File);
    if let Some(channels) = entries.iter().rfind(|e| e.key == CHANNELS) {
        merge.channels(&channels.value, channel);
    }
    merge.resolve_github_actions();
    merge.check_bindings();
    merge.check_status_bar();
    let follow = merge.config.terminal.theme == TerminalThemeSetting::Ghostty;
    let ghostty = env.and_then(ghostty::read);
    let mut watch = match env {
        Some(env) if follow => merge.follow_ghostty(env, ghostty.as_ref()),
        _ => Vec::new(),
    };
    merge.check_fonts(env, ghostty.as_ref(), follow);
    merge.check_profiles();
    watch.extend(themes.watch);
    // Errors first, then by line, as the banner lists them; a theme's file
    // before the config, whose use of that theme can be wrong because of it.
    merge.diagnostics.sort_by_key(|d| d.line);
    merge.diagnostics.splice(0..0, themes.diagnostics);
    merge
        .diagnostics
        .sort_by_key(|d| d.severity != Severity::Error);
    let unwritable = KEYS
        .iter()
        .filter(|key| merge.sources.get(key.path) != Some(&Source::Channel))
        .filter(|key| {
            let path: Vec<&str> = key.path.split('.').collect();
            more || match key.path {
                "project_roots" => edit::roots_unwritable(text, root.as_ref(), home),
                "status_bar.left" => edit::bar_unwritable(text, root.as_ref(), BarSide::Left),
                "status_bar.right" => edit::bar_unwritable(text, root.as_ref(), BarSide::Right),
                _ => edit::unwritable(text, root.as_ref(), &path),
            }
        })
        .map(|key| key.path)
        .collect();
    let sources = merge.sources;
    merge.lines.retain(|key, _| sources.contains_key(key));
    Parsed {
        config: Some(merge.config),
        sources,
        entries: merge.entries,
        lines: merge.lines,
        sections: merge.sections,
        channel_sections: merge.channel_sections,
        unwritable,
        diagnostics: merge.diagnostics,
        watch,
    }
}

const CHANNELS: &str = "channels";

type Setter = fn(&mut Config, &Node, &Path) -> Result<(), String>;
type Getter = fn(&Config) -> Option<String>;

/// A key: its dotted path, how it is set and shown, and what its default
/// is when that has no value of its own.
struct Key {
    path: &'static str,
    set: Setter,
    get: Getter,
    default: &'static str,
}

/// Keys of [`KEYS`] that work from the file but that the docs and the
/// app's settings leave out: fine tuning few people want. [`show`] lists
/// one only where the file sets it.
const UNDOCUMENTED: &[&str] = &["ui.project_icon_size"];

const KEYS: &[Key] = &[
    Key {
        path: "worktree.directory",
        set: |c, n, _| worktree::set(&mut c.worktree.defaults, "worktree.directory", n),
        get: |c| {
            let d = &c.worktree.defaults;
            d.directory.clone()
        },
        default: "../{project}__worktrees",
    },
    Key {
        path: "worktree.naming",
        set: |c, n, _| worktree::set(&mut c.worktree.defaults, "worktree.naming", n),
        get: |c| {
            let d = &c.worktree.defaults;
            Some(if d.basename { "basename" } else { "full" }.into())
        },
        default: "full",
    },
    Key {
        path: "worktree.prefix",
        set: |c, n, _| worktree::set(&mut c.worktree.defaults, "worktree.prefix", n),
        get: |c| {
            let d = &c.worktree.defaults;
            Some(d.prefix.clone())
        },
        default: "",
    },
    Key {
        path: "worktree.hook_shell",
        set: |c, n, _| worktree::set(&mut c.worktree.defaults, "worktree.hook_shell", n),
        get: |c| {
            let d = &c.worktree.defaults;
            Some(format!("{:?}", d.hook_shell))
        },
        default: "[bash, -c]",
    },
    Key {
        path: "worktree.main_branch",
        set: |c, n, _| worktree::set(&mut c.worktree.defaults, "worktree.main_branch", n),
        get: |c| {
            let d = &c.worktree.defaults;
            d.main_branch.clone()
        },
        default: "auto",
    },
    Key {
        path: "worktree.base_branch",
        set: |c, n, _| worktree::set(&mut c.worktree.defaults, "worktree.base_branch", n),
        get: |c| {
            let d = &c.worktree.defaults;
            d.base_branch.clone()
        },
        default: "current branch",
    },
    Key {
        path: "worktree.rebase",
        set: |c, n, _| worktree::set(&mut c.worktree.defaults, "worktree.rebase", n),
        get: |c| {
            let d = &c.worktree.defaults;
            Some(d.rebase.unwrap_or(true).to_string())
        },
        default: "true",
    },
    Key {
        path: "worktree.batch_merge",
        set: |c, n, _| worktree::set(&mut c.worktree.defaults, "worktree.batch_merge", n),
        get: |c| {
            let d = &c.worktree.defaults;
            Some(d.batch_merge.unwrap_or(false).to_string())
        },
        default: "false",
    },
    Key {
        path: "worktree.panes",
        set: |c, n, _| worktree::set(&mut c.worktree.defaults, "worktree.panes", n),
        get: |c| {
            let d = &c.worktree.defaults;
            serde_json::to_string(&d.panes).ok()
        },
        default: "[]",
    },
    Key {
        path: "worktree.files.copy",
        set: |c, n, _| worktree::set(&mut c.worktree.defaults, "worktree.files.copy", n),
        get: |c| {
            let d = &c.worktree.defaults;
            Some(format!("{:?}", d.copy))
        },
        default: "[]",
    },
    Key {
        path: "worktree.files.symlink",
        set: |c, n, _| worktree::set(&mut c.worktree.defaults, "worktree.files.symlink", n),
        get: |c| {
            let d = &c.worktree.defaults;
            Some(format!("{:?}", d.symlink))
        },
        default: "[]",
    },
    Key {
        path: "worktree.hooks.post_create",
        set: |c, n, _| worktree::set(&mut c.worktree.defaults, "worktree.hooks.post_create", n),
        get: |c| {
            let d = &c.worktree.defaults;
            Some(format!("{:?}", d.post_create))
        },
        default: "[]",
    },
    Key {
        path: "worktree.hooks.pre_merge",
        set: |c, n, _| worktree::set(&mut c.worktree.defaults, "worktree.hooks.pre_merge", n),
        get: |c| {
            let d = &c.worktree.defaults;
            Some(format!("{:?}", d.pre_merge))
        },
        default: "[]",
    },
    Key {
        path: "worktree.hooks.pre_remove",
        set: |c, n, _| worktree::set(&mut c.worktree.defaults, "worktree.hooks.pre_remove", n),
        get: |c| {
            let d = &c.worktree.defaults;
            Some(format!("{:?}", d.pre_remove))
        },
        default: "[]",
    },
    Key {
        path: "editor",
        set: |c, n, _| {
            c.editor = editor::parse(n)?;
            Ok(())
        },
        get: |c| editor::show(&c.editor),
        default: if cfg!(windows) {
            "$VISUAL or $EDITOR"
        } else if cfg!(target_os = "linux") {
            "$VISUAL or $EDITOR, a terminal editor in a new tab, else an installed GUI editor on PATH"
        } else {
            "$VISUAL or $EDITOR, a terminal editor in a new tab, else Zed, Cursor, VS Code or Sublime Text"
        },
    },
    Key {
        path: "project_roots",
        set: |c, n, home| {
            c.project_roots = Some(directories(n, home)?);
            Ok(())
        },
        get: |c| {
            let roots = c.project_roots.as_ref()?;
            let shown: Vec<_> = roots.iter().map(|p| p.display().to_string()).collect();
            Some(format!("[{}]", shown.join(", ")))
        },
        default: "none",
    },
    Key {
        path: "retention.keep",
        set: |c, n, _| {
            c.retention.keep = duration(n)?;
            Ok(())
        },
        get: |c| Some(format_duration(c.retention.keep)),
        default: "",
    },
    Key {
        path: "retention.prune_every",
        set: |c, n, _| {
            c.retention.prune_every = duration(n)?;
            Ok(())
        },
        get: |c| Some(format_duration(c.retention.prune_every)),
        default: "",
    },
    Key {
        path: "terminal.shell",
        set: |c, n, home| {
            c.terminal.shell = Some(executable(n, home)?);
            Ok(())
        },
        get: |c| c.terminal.shell.as_ref().map(|p| p.display().to_string()),
        default: "the login shell, else /bin/zsh",
    },
    Key {
        path: "terminal.shell_integration",
        set: |c, n, _| {
            c.terminal.shell_integration = boolean(n)?;
            Ok(())
        },
        get: |c| Some(c.terminal.shell_integration.to_string()),
        default: "",
    },
    Key {
        path: "terminal.scrollback",
        set: |c, n, _| {
            c.terminal.scrollback = Some(lines(n)?);
            Ok(())
        },
        get: |c| c.terminal.scrollback.map(|n| n.to_string()),
        default: "10000",
    },
    Key {
        path: "terminal.cursor_blink",
        set: |c, n, _| {
            c.terminal.cursor_blink = boolean(n)?;
            Ok(())
        },
        get: |c| Some(c.terminal.cursor_blink.to_string()),
        default: "",
    },
    Key {
        path: "terminal.option_as_meta",
        set: |c, n, _| {
            c.terminal.option_as_meta = boolean(n)?;
            Ok(())
        },
        get: |c| Some(c.terminal.option_as_meta.to_string()),
        default: "",
    },
    Key {
        path: "terminal.padding_color",
        set: |c, n, _| {
            let text = scalar(n, "background, extend or extend-always")?;
            c.terminal.padding_color = match text.trim() {
                "background" => PaddingColor::Background,
                "extend" => PaddingColor::Extend,
                "extend-always" => PaddingColor::ExtendAlways,
                _ => {
                    return Err(format!(
                        "expected background, extend or extend-always, not {text:?}"
                    ));
                }
            };
            Ok(())
        },
        get: |c| Some(c.terminal.padding_color.as_str().to_owned()),
        default: "",
    },
    Key {
        path: "terminal.theme",
        set: |c, n, _| {
            let text = scalar(n, "app or ghostty")?;
            c.terminal.theme = match text.trim() {
                "app" => TerminalThemeSetting::App,
                "ghostty" => TerminalThemeSetting::Ghostty,
                _ => return Err(format!("expected app or ghostty, not {text:?}")),
            };
            Ok(())
        },
        get: |c| Some(c.terminal.theme.as_str().to_owned()),
        default: "",
    },
    Key {
        path: TerminalFont::FAMILY_KEY,
        set: |c, n, _| {
            c.terminal.font.family = fonts::families(n)?;
            Ok(())
        },
        get: |c| {
            let family = &c.terminal.font.family;
            match family.as_slice() {
                [] => None,
                [one] => Some(one.clone()),
                _ => Some(format!("[{}]", family.join(", "))),
            }
        },
        default: "the first installed of JetBrains Mono, SF Mono and Menlo",
    },
    Key {
        path: "terminal.font_size",
        set: |c, n, _| {
            c.terminal.font.size = number(
                n,
                "a size in points",
                TerminalFont::MIN_SIZE,
                TerminalFont::MAX_SIZE,
            )?;
            Ok(())
        },
        get: |c| Some(c.terminal.font.size.to_string()),
        default: "",
    },
    Key {
        path: "terminal.line_height",
        set: |c, n, _| {
            c.terminal.font.line_height = number(
                n,
                "a multiple of the font size",
                TerminalFont::MIN_LINE_HEIGHT,
                TerminalFont::MAX_LINE_HEIGHT,
            )?;
            Ok(())
        },
        get: |c| Some(c.terminal.font.line_height.to_string()),
        default: "",
    },
    Key {
        path: "terminal.remain_on_exit",
        set: |c, n, _| {
            c.terminal.remain_on_exit = boolean(n)?;
            Ok(())
        },
        get: |c| Some(c.terminal.remain_on_exit.to_string()),
        default: "",
    },
    Key {
        path: "terminal.copy_on_select",
        set: |c, n, _| {
            c.terminal.copy_on_select = boolean(n)?;
            Ok(())
        },
        get: |c| Some(c.terminal.copy_on_select.to_string()),
        default: "",
    },
    Key {
        path: "terminal.popup_size",
        set: |c, n, _| {
            c.terminal.popup_size = sections::size(n, true)?;
            Ok(())
        },
        get: |c| Some(popups::show_size(&c.terminal.popup_size)),
        default: "",
    },
    Key {
        path: "terminal.popup_scope",
        set: |c, n, _| {
            let text = scalar(n, "worktree or global")?;
            c.terminal.popup_scope = match text.trim() {
                "worktree" => PopupScope::Worktree,
                "global" => PopupScope::Global,
                _ => return Err(format!("expected worktree or global, not {text:?}")),
            };
            Ok(())
        },
        get: |c| Some(c.terminal.popup_scope.as_str().to_owned()),
        default: "",
    },
    Key {
        path: "worktree.hook_timeout",
        set: |c, n, _| {
            c.worktree.hook_timeout = duration(n)?;
            Ok(())
        },
        get: |c| Some(format_duration(c.worktree.hook_timeout)),
        default: "",
    },
    Key {
        path: "worktree.cleanup.idle_after",
        set: |c, n, _| {
            c.worktree.cleanup_idle_after = duration(n)?;
            Ok(())
        },
        get: |c| Some(format_duration(c.worktree.cleanup_idle_after)),
        default: "",
    },
    Key {
        path: "worktree.cleanup.disposable",
        set: |c, n, _| {
            c.worktree.cleanup_disposable = names(n)?;
            Ok(())
        },
        get: |c| Some(format!("[{}]", c.worktree.cleanup_disposable.join(", "))),
        default: "",
    },
    Key {
        path: "worktree.remove_on_merge",
        set: |c, n, _| {
            c.worktree.remove_on_merge = names(n)?;
            Ok(())
        },
        get: |c| Some(format!("[{}]", c.worktree.remove_on_merge.join(", "))),
        default: "",
    },
    Key {
        path: "ui.theme",
        set: |c, n, _| {
            c.ui.theme = theme_setting(n, &c.ui.custom_themes)?;
            Ok(())
        },
        get: |c| Some(c.ui.theme.as_str().to_owned()),
        default: "",
    },
    Key {
        path: "ui.light_theme",
        set: |c, n, _| {
            c.ui.light_theme = theme_id(n, &c.ui.custom_themes)?;
            Ok(())
        },
        get: |c| Some(c.ui.light_theme.as_str().to_owned()),
        default: "",
    },
    Key {
        path: "ui.dark_theme",
        set: |c, n, _| {
            c.ui.dark_theme = theme_id(n, &c.ui.custom_themes)?;
            Ok(())
        },
        get: |c| Some(c.ui.dark_theme.as_str().to_owned()),
        default: "",
    },
    Key {
        path: "ui.text_size",
        set: |c, n, _| {
            let (min, max) = (Ui::MIN_TEXT_SIZE, Ui::MAX_TEXT_SIZE);
            c.ui.text_size = whole(n, "a text size", min, max)?;
            Ok(())
        },
        get: |c| Some(c.ui.text_size.to_string()),
        default: "",
    },
    Key {
        path: "ui.project_icons",
        set: |c, n, _| {
            c.ui.project_icons = boolean(n)?;
            Ok(())
        },
        get: |c| Some(c.ui.project_icons.to_string()),
        default: "",
    },
    Key {
        path: "ui.project_icon_size",
        set: |c, n, _| {
            let (min, max) = (Ui::MIN_PROJECT_ICON_SIZE, Ui::MAX_PROJECT_ICON_SIZE);
            c.ui.project_icon_size = whole(n, "an icon size", min, max)?;
            Ok(())
        },
        get: |c| Some(c.ui.project_icon_size.to_string()),
        default: "",
    },
    Key {
        path: "ui.spinner",
        set: |c, n, _| {
            c.ui.spinner = spinner_style(n)?;
            Ok(())
        },
        get: |c| Some(c.ui.spinner.as_str().to_owned()),
        default: "",
    },
    Key {
        path: "ui.spinner_color",
        set: |c, n, _| {
            c.ui.spinner_color = spinner_color(n)?;
            Ok(())
        },
        get: |c| Some(c.ui.spinner_color.to_string()),
        default: "",
    },
    Key {
        path: "ui.inactive_pane_opacity",
        set: |c, n, _| {
            c.ui.inactive_pane_opacity = number(n, "an opacity", 0., 1.)?;
            Ok(())
        },
        get: |c| Some(c.ui.inactive_pane_opacity.to_string()),
        default: "",
    },
    Key {
        path: "ui.window_decorations",
        set: |c, n, _| {
            let text = scalar(n, "client or server")?;
            c.ui.window_decorations = WindowDecorations::parse(&text)
                .ok_or_else(|| format!("expected client or server, not {text:?}"))?;
            Ok(())
        },
        get: |c| Some(c.ui.window_decorations.as_str().to_owned()),
        default: "",
    },
    Key {
        path: "ui.keep_running",
        set: |c, n, _| {
            c.ui.keep_running = boolean(n)?;
            Ok(())
        },
        get: |c| Some(c.ui.keep_running.to_string()),
        default: "",
    },
    Key {
        path: "ui.detailed_steps",
        set: |c, n, _| {
            c.ui.detailed_steps = boolean(n)?;
            Ok(())
        },
        get: |c| Some(c.ui.detailed_steps.to_string()),
        default: "",
    },
    Key {
        path: "agents.default_mode.claude",
        set: |c, n, _| set_mode(c, Harness::Claude, n),
        get: |c| get_mode(c, Harness::Claude),
        default: "Claude Code's own",
    },
    Key {
        path: "agents.default_mode.opencode",
        set: |c, n, _| set_mode(c, Harness::OpenCode, n),
        get: |c| get_mode(c, Harness::OpenCode),
        default: "OpenCode's own",
    },
    Key {
        path: "agents.default_mode.agy",
        set: |c, n, _| set_mode(c, Harness::Agy, n),
        get: |c| get_mode(c, Harness::Agy),
        default: "bypassPermissions",
    },
    Key {
        path: "agents.default_mode.codex",
        set: |c, n, _| set_mode(c, Harness::Codex, n),
        get: |c| get_mode(c, Harness::Codex),
        default: "bypassPermissions",
    },
    Key {
        path: "agents.hide_older_models.codex",
        set: |c, n, _| {
            c.agents.hide_older_codex_models = boolean(n)?;
            Ok(())
        },
        get: |c| Some(c.agents.hide_older_codex_models.to_string()),
        default: "",
    },
    Key {
        path: "agents.hide_older_models.claude",
        set: |c, n, _| {
            c.agents.hide_older_claude_models = boolean(n)?;
            Ok(())
        },
        get: |c| Some(c.agents.hide_older_claude_models.to_string()),
        default: "",
    },
    Key {
        path: "agents.idle_stop",
        set: |c, n, _| {
            c.agents.idle_stop = match scalar(n, "a duration like 1h or 30m, or off")?.trim() {
                "off" => None,
                _ => Some(duration(n)?),
            };
            Ok(())
        },
        get: |c| {
            Some(
                c.agents
                    .idle_stop
                    .map_or_else(|| "off".to_owned(), format_duration),
            )
        },
        default: "",
    },
    Key {
        path: "agents.idle_compact",
        set: |c, n, _| {
            c.agents.idle_compact = boolean(n)?;
            Ok(())
        },
        get: |c| Some(c.agents.idle_compact.to_string()),
        default: "",
    },
    Key {
        path: "agents.auto_continue",
        set: |c, n, _| {
            c.agents.auto_continue = boolean(n)?;
            Ok(())
        },
        get: |c| Some(c.agents.auto_continue.to_string()),
        default: "",
    },
    Key {
        path: "agents.direnv",
        set: |c, n, _| {
            c.agents.direnv = boolean(n)?;
            Ok(())
        },
        get: |c| Some(c.agents.direnv.to_string()),
        default: "",
    },
    Key {
        path: "agents.default_harness",
        set: |c, n, _| {
            let text = scalar(n, "claude, agy, pi, codex or opencode")?;
            let harness = (text.trim().parse::<Harness>()).map_err(|_| {
                format!("expected claude, agy, pi, codex or opencode, not {text:?}")
            })?;
            c.agents.default_harness = Some(harness);
            Ok(())
        },
        get: |c| c.agents.default_harness.map(|h| h.as_str().to_owned()),
        default: "claude",
    },
    Key {
        path: "agents.order",
        set: |c, n, _| {
            c.agents.order = Some(harnesses(n)?);
            Ok(())
        },
        get: |c| {
            let order = c.agents.order.as_ref()?;
            let names: Vec<_> = order.iter().map(|h| h.as_str()).collect();
            Some(format!("[{}]", names.join(", ")))
        },
        default: "[claude, pi, agy, codex, opencode]",
    },
    Key {
        path: "titles.generate",
        set: |c, n, _| {
            c.titles.generate = boolean(n)?;
            Ok(())
        },
        get: |c| Some(c.titles.generate.to_string()),
        default: "",
    },
    Key {
        path: "updates.check",
        set: |c, n, _| {
            c.updates.check = boolean(n)?;
            Ok(())
        },
        get: |c| Some(c.updates.check.to_string()),
        default: "",
    },
    Key {
        path: "devices.enabled",
        set: |c, n, _| {
            c.devices.enabled = boolean(n)?;
            Ok(())
        },
        get: |c| Some(c.devices.enabled.to_string()),
        default: "",
    },
    Key {
        path: "devices.max",
        set: |c, n, _| {
            let max = Devices::LIMIT;
            let auto = scalar(n, "auto or a number of devices")?.trim() == "auto";
            c.devices.max = if auto {
                None
            } else {
                Some(whole(n, "auto or a number of devices", 1, max)?)
            };
            Ok(())
        },
        get: |c| {
            let max = c.devices.max;
            Some(max.map_or("auto".to_owned(), |n| n.to_string()))
        },
        default: "",
    },
    Key {
        path: "titles.model",
        set: |c, n, _| {
            let model = scalar(n, "a model name")?.trim().to_owned();
            if model.is_empty() {
                return Err("expected a model name, not an empty string".to_owned());
            }
            if model.starts_with('-') || model.contains(char::is_whitespace) {
                return Err(format!("expected a model name, not {model:?}"));
            }
            c.titles.model = Some(model);
            Ok(())
        },
        get: |c| c.titles.model.clone(),
        default: "haiku for claude, the agent's default model for codex and pi",
    },
    Key {
        path: "titles.harness",
        set: |c, n, _| {
            let text = scalar(n, "claude, codex or pi")?;
            c.titles.harness = match text.trim().parse::<Harness>() {
                Ok(harness) if Titles::HARNESSES.contains(&harness) => Some(harness),
                _ => return Err(format!("expected claude, codex or pi, not {text:?}")),
            };
            Ok(())
        },
        get: |c| c.titles.harness.map(|h| h.as_str().to_owned()),
        default: "the first of claude, codex and pi installed",
    },
    Key {
        path: "sidebar.outside_processes",
        set: |c, n, _| {
            let text = scalar(n, "all or none")?;
            c.sidebar.outside_processes = match text.trim() {
                "all" => OutsideProcesses::All,
                "none" => OutsideProcesses::None,
                _ => return Err(format!("expected all or none, not {text:?}")),
            };
            Ok(())
        },
        get: |c| Some(c.sidebar.outside_processes.as_str().to_owned()),
        default: "",
    },
    Key {
        path: "sidebar.sort",
        set: |c, n, _| {
            let text = scalar(n, "manual or activity")?;
            c.sidebar.sort = SidebarSort::parse(text.trim())
                .ok_or_else(|| format!("expected manual or activity, not {text:?}"))?;
            Ok(())
        },
        get: |c| Some(c.sidebar.sort.as_str().to_owned()),
        default: "",
    },
    Key {
        path: "sidebar.hide_project_chevrons",
        set: |c, n, _| {
            c.sidebar.hide_project_chevrons = boolean(n)?;
            Ok(())
        },
        get: |c| Some(c.sidebar.hide_project_chevrons.to_string()),
        default: "",
    },
    Key {
        path: "sidebar.compact_worktrees",
        set: |c, n, _| {
            c.sidebar.compact_worktrees = boolean(n)?;
            Ok(())
        },
        get: |c| Some(c.sidebar.compact_worktrees.to_string()),
        default: "",
    },
    Key {
        path: STATUS_BAR[0],
        set: |c, n, _| {
            c.status_bar.left = Some(bar_entries(n)?.0.into_iter().map(|(e, _)| e).collect());
            Ok(())
        },
        get: |c| Some(show_entries(&c.status_bar.layout().left)),
        default: "",
    },
    Key {
        path: STATUS_BAR[1],
        set: |c, n, _| {
            c.status_bar.right = Some(bar_entries(n)?.0.into_iter().map(|(e, _)| e).collect());
            Ok(())
        },
        get: |c| Some(show_entries(&c.status_bar.layout().right)),
        default: "",
    },
    Key {
        path: "status_bar.usage.style",
        set: |c, n, _| {
            let text = scalar(n, "columns or stacked")?;
            c.status_bar.usage_style = match text.trim() {
                "columns" => UsageMeters::Columns,
                "stacked" => UsageMeters::Stacked,
                _ => return Err(format!("expected columns or stacked, not {text:?}")),
            };
            Ok(())
        },
        get: |c| Some(c.status_bar.usage_style.as_str().to_owned()),
        default: "",
    },
    Key {
        path: "github.show_new",
        set: |c, n, _| {
            let text = scalar(n, "auto, everything, for_me or off")?;
            c.github.show_new = match text.trim() {
                "auto" => None,
                other => Some(GithubLevel::parse(other).ok_or_else(|| {
                    format!("expected auto, everything, for_me or off, not {text:?}")
                })?),
            };
            Ok(())
        },
        get: |c| {
            let level = c.github.show_new;
            Some(level.map_or("auto", GithubLevel::as_str).to_owned())
        },
        default: "",
    },
    Key {
        path: "changes.commit_prompt",
        set: |c, n, _| {
            let text = scalar(n, "a prompt")?.trim().to_owned();
            c.changes.commit_prompt = (!text.is_empty()).then_some(text);
            Ok(())
        },
        get: |c| c.changes.commit_prompt.clone(),
        default: Changes::COMMIT_PROMPT,
    },
    Key {
        path: "changes.review_prompt",
        set: |c, n, _| {
            let text = scalar(n, "a prompt")?.trim().to_owned();
            c.changes.review_prompt = (!text.is_empty()).then_some(text);
            Ok(())
        },
        get: |c| c.changes.review_prompt.clone(),
        default: Changes::REVIEW_PROMPT,
    },
    Key {
        path: "notifications.banners",
        set: |c, n, _| {
            let text = scalar(n, "everything or needs_you")?;
            c.banners = BannerScope::parse(text.trim())
                .ok_or_else(|| format!("expected everything or needs_you, not {text:?}"))?;
            Ok(())
        },
        get: |c| Some(c.banners.as_str().to_owned()),
        default: "",
    },
    Key {
        path: "notifications.sound.needs_you",
        set: |c, n, _| {
            c.notification_sounds.needs_you = notification_sound(n)?;
            Ok(())
        },
        get: |c| Some(show_sound(&c.notification_sounds.needs_you)),
        default: "",
    },
    Key {
        path: "notifications.sound.finished",
        set: |c, n, _| {
            c.notification_sounds.finished = notification_sound(n)?;
            Ok(())
        },
        get: |c| Some(show_sound(&c.notification_sounds.finished)),
        default: "",
    },
    Key {
        path: "notifications.sound.shell",
        set: |c, n, _| {
            c.notification_sounds.shell = notification_sound(n)?;
            Ok(())
        },
        get: |c| Some(show_sound(&c.notification_sounds.shell)),
        default: "",
    },
    Key {
        path: "power.keep_awake",
        set: |c, n, _| {
            let text = scalar(n, "while_working or off")?;
            c.power.keep_awake = match text.trim() {
                "while_working" => KeepAwake::WhileWorking,
                "off" => KeepAwake::Off,
                _ => return Err(format!("expected while_working or off, not {text:?}")),
            };
            Ok(())
        },
        get: |c| Some(c.power.keep_awake.as_str().to_owned()),
        default: "",
    },
    Key {
        path: "history.hidden_sources",
        set: |c, n, home| {
            c.history.hidden_sources = Some(hidden::hidden_sources(n, home)?);
            Ok(())
        },
        get: |c| {
            let sources = c.history.hidden_sources.as_ref()?;
            let shown: Vec<_> = sources.iter().map(HiddenSource::render).collect();
            Some(format!("[{}]", shown.join(", ")))
        },
        default: "consult-llm's call log and running calls",
    },
];

/// The lists of the status bar's sides, the left one first.
const STATUS_BAR: [&str; 2] = ["status_bar.left", "status_bar.right"];

fn show_entries(entries: &[BarEntry]) -> String {
    let names: Vec<_> = entries.iter().map(BarEntry::to_string).collect();
    edit::flow(&names)
}

/// Sets `harness`'s `agents.default_mode` from `node`, one of its modes.
fn set_mode(c: &mut Config, harness: Harness, node: &Node) -> Result<(), String> {
    let text = scalar(node, "a mode")?;
    let modes = harness.modes();
    let mode = AgentMode::parse(text.trim())
        .filter(|m| modes.contains(m))
        .ok_or_else(|| {
            let names: Vec<_> = modes.iter().map(|m| m.as_str()).collect();
            format!("expected one of {}, not {text:?}", names.join(", "))
        })?;
    c.agents.default_mode.insert(harness, mode);
    Ok(())
}

fn get_mode(c: &Config, harness: Harness) -> Option<String> {
    (c.agents.default_mode.get(&harness)).map(|m| m.as_str().to_owned())
}

/// A key as `chasm config show` lists it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Shown {
    pub key: String,
    /// The value in force, or what the default is when it has no value of
    /// its own.
    pub value: String,
    pub source: Source,
}

/// Every setting in force in `config`: the fixed keys in the order of
/// [`Config`]'s fields, then each entry of the sections keyed by the
/// user's own names, built-in key bindings among them. An undocumented
/// key is listed only where the file sets it.
pub fn show(config: &Config, parsed: &Parsed) -> Vec<Shown> {
    let mut rows: Vec<Shown> = KEYS
        .iter()
        .filter(|key| {
            !UNDOCUMENTED.contains(&key.path) || parsed.source(key.path) != Source::Default
        })
        .map(|key| Shown {
            key: key.path.to_owned(),
            value: (key.get)(config).unwrap_or_else(|| format!("({})", key.default)),
            source: parsed.source(key.path),
        })
        .collect();
    show::sections(config, parsed, &mut rows);
    rows
}

/// Every setting in force in `config`, as [`show`] lists them, with where
/// the file sets each and whether chasm can write it. Undocumented keys
/// are left out.
pub fn settings(config: &Config, parsed: &Parsed) -> Vec<Setting> {
    let mut rows: Vec<Setting> = KEYS
        .iter()
        .filter(|key| !UNDOCUMENTED.contains(&key.path))
        .map(|key| {
            let source = parsed.source(key.path);
            let value = (key.get)(config);
            let lock = match source {
                Source::Channel => Some(Lock::Channel),
                _ if parsed.unwritable.contains(key.path) => Some(Lock::Form),
                _ => None,
            };
            Setting {
                key: key.path.to_owned(),
                unset: value.is_none(),
                value: value.unwrap_or_else(|| key.default.to_owned()),
                source,
                line: (parsed.lines.get(key.path).copied())
                    .filter(|_| matches!(source, Source::File | Source::Channel)),
                lock,
            }
        })
        .collect();
    let mut named = Vec::new();
    show::sections(config, parsed, &mut named);
    // The built-in key bindings are the keys sheet's to list, and far
    // outnumber everything else here.
    named.retain(|row| {
        let binding = ["keys.prefix.", "keys.direct.", "keys.composer."]
            .iter()
            .any(|table| row.key.starts_with(table));
        !(binding && row.source == Source::Default)
    });
    rows.extend(named.into_iter().map(|row| {
        let section = row.key.split('.').next().unwrap_or_default();
        let lines = match row.source {
            Source::File => Some(&parsed.sections),
            Source::Channel => Some(&parsed.channel_sections),
            _ => None,
        };
        Setting {
            line: lines.and_then(|lines| lines.get(section).copied()),
            key: row.key,
            value: row.value,
            unset: false,
            source: row.source,
            lock: None,
        }
    }));
    rows
}

/// A key binding as the file wrote it.
struct Written {
    line: u32,
    /// The binding's dotted path, as the file spells it.
    label: String,
    source: Source,
}

struct Merge<'a> {
    config: Config,
    sources: BTreeMap<&'static str, Source>,
    entries: BTreeMap<String, Source>,
    lines: BTreeMap<&'static str, u32>,
    sections: BTreeMap<String, u32>,
    channel_sections: BTreeMap<String, u32>,
    diagnostics: Vec<Diagnostic>,
    /// Where each key binding was written, by table and canonical key.
    binding_lines: BTreeMap<(Table, String), Written>,
    /// The label and item lines of the `terminal.font_family` in force.
    font_lines: Option<(String, Vec<u32>)>,
    /// The label of each of [`STATUS_BAR`] in force and what it names, each
    /// with its line.
    bar_lines: [Option<(String, BarNames)>; 2],
    /// The lists of [`sections::GITHUB_ACTIONS`] in force, each with its
    /// label and layer, read once every layer's `agents.presets` is in.
    github_actions: [Option<(Node, String, Source)>; 2],
    profile_lines: profiles::ProfileLines,
    fonts: &'a dyn Fonts,
    home: &'a Path,
}

impl Merge<'_> {
    /// Applies the keys of a mapping at `prefix`, a dotted path within
    /// the schema, `label` the path as the file spells it.
    fn mapping(&mut self, entries: &[Entry], prefix: &str, label: &str, source: Source) {
        for entry in entries {
            let path = format!("{prefix}{}", entry.key);
            let shown = format!("{label}{}", entry.key);
            match source {
                Source::File if prefix.is_empty() => {
                    self.sections.insert(entry.key.clone(), entry.line);
                }
                Source::Channel if prefix.is_empty() => {
                    self.channel_sections.insert(entry.key.clone(), entry.line);
                }
                _ => {}
            }
            if prefix.is_empty() && entry.key == CHANNELS {
                if source == Source::File {
                    continue;
                }
                self.warn(entry, &shown, "channels can't be set per channel");
                continue;
            }
            if path == "agents.presets" {
                self.presets(entry, &shown, source);
                continue;
            }
            if let Some(list) = sections::GITHUB_ACTIONS.iter().position(|a| *a == path) {
                if matches!(entry.value.kind, Kind::Seq(_)) {
                    self.github_actions[list] = Some((entry.value.clone(), shown, source));
                } else if !entry.value.is_null() {
                    let kind = entry.value.kind_name();
                    self.error(
                        entry.value.line,
                        &shown,
                        format!("expected a list, not {kind}"),
                    );
                }
                continue;
            }
            if prefix.is_empty() && sections::SECTIONS.contains(&entry.key.as_str()) {
                self.section(entry, &shown, source);
                continue;
            }
            if let Some(key) = KEYS.iter().find(|k| k.path == path) {
                if entry.value.is_null() {
                    continue;
                }
                match (key.set)(&mut self.config, &entry.value, self.home) {
                    Ok(()) => {
                        self.sources.insert(key.path, source);
                        self.lines.insert(key.path, entry.line);
                        if key.path == TerminalFont::FAMILY_KEY {
                            self.note_font_family(&entry.value, &shown);
                        }
                        if let Some(side) = STATUS_BAR.iter().position(|k| *k == key.path) {
                            self.note_status_bar(side, &entry.value, &shown);
                        }
                    }
                    Err(message) => self.diagnostics.push(Diagnostic::error(
                        Some(entry.value.line),
                        Some(shown),
                        message,
                    )),
                }
                continue;
            }
            let group = format!("{path}.");
            if !KEYS.iter().any(|k| k.path.starts_with(&group)) {
                let message = if worktree::has(&path) {
                    "unknown key here, set it in a project's .chasm.yaml"
                } else {
                    "unknown key"
                };
                self.warn(entry, &shown, message);
                continue;
            }
            match &entry.value.kind {
                Kind::Map(inner) => self.mapping(inner, &group, &format!("{shown}."), source),
                _ if entry.value.is_null() => {}
                _ => self.diagnostics.push(Diagnostic::error(
                    Some(entry.value.line),
                    Some(shown),
                    format!("expected a mapping, not {}", entry.value.kind_name()),
                )),
            }
        }
    }

    /// Applies `channels.<channel>`. Other channels' entries are theirs to
    /// check.
    fn channels(&mut self, channels: &Node, channel: &str) {
        let Kind::Map(entries) = &channels.kind else {
            if !channels.is_null() {
                self.diagnostics.push(Diagnostic::error(
                    Some(channels.line),
                    Some(CHANNELS.to_owned()),
                    format!(
                        "expected a mapping of channel names, not {}",
                        channels.kind_name()
                    ),
                ));
            }
            return;
        };
        let Some(entry) = entries.iter().rfind(|e| e.key == channel) else {
            return;
        };
        let label = format!("{CHANNELS}.{channel}.");
        match &entry.value.kind {
            Kind::Map(inner) => self.mapping(inner, "", &label, Source::Channel),
            _ if entry.value.is_null() => {}
            _ => self.diagnostics.push(Diagnostic::error(
                Some(entry.value.line),
                Some(format!("{CHANNELS}.{channel}")),
                format!("expected a mapping, not {}", entry.value.kind_name()),
            )),
        }
    }

    /// Reports the names in one of [`STATUS_BAR`] that name nothing, which
    /// the rest of the list does without.
    fn note_status_bar(&mut self, side: usize, value: &Node, label: &str) {
        let Ok((entries, problems)) = bar_entries(value) else {
            return;
        };
        for (line, message) in problems {
            self.error(line, label, message);
        }
        self.bar_lines[side] = Some((label.to_owned(), entries));
    }

    /// Reports what the status bar's lists name again: it is in the bar
    /// where it is named first.
    fn check_status_bar(&mut self) {
        let mut first: Vec<(BarEntry, String)> = Vec::new();
        for (label, entries) in std::mem::take(&mut self.bar_lines).into_iter().flatten() {
            for (entry, line) in entries {
                match first.iter().find(|(e, _)| *e == entry) {
                    Some((_, at)) => {
                        let message = format!("{entry} is already in {at}");
                        self.error(line, &label, message);
                    }
                    None => first.push((entry, label.clone())),
                }
            }
        }
    }

    fn warn(&mut self, entry: &Entry, key: &str, message: &str) {
        self.diagnostics.push(Diagnostic {
            severity: Severity::Warning,
            line: Some(entry.line),
            key: Some(key.to_owned()),
            message: message.to_owned(),
            file: None,
        });
    }
}

/// Whether `config.yaml` has the key or section `path`.
pub(crate) fn has(path: &str) -> bool {
    let within = |key: &str| {
        let rest = key.strip_prefix(path);
        rest.is_some_and(|rest| rest.is_empty() || rest.starts_with('.'))
    };
    sections::SECTIONS.contains(&path) || KEYS.iter().any(|k| within(k.path))
}

pub(crate) fn scalar(node: &Node, expected: &str) -> Result<String, String> {
    match &node.kind {
        Kind::Scalar { text, .. } => Ok(text.clone()),
        _ => Err(format!("expected {expected}, not {}", node.kind_name())),
    }
}

pub(crate) fn command(node: &Node) -> Result<String, String> {
    let text = scalar(node, "a command")?;
    if text.trim().is_empty() {
        return Err("expected a command, not an empty string".to_owned());
    }
    Ok(text)
}

fn duration(node: &Node) -> Result<Duration, String> {
    const EXPECTED: &str = "expected a duration like 7d, 10m or 30s";
    let text = scalar(node, EXPECTED.trim_start_matches("expected "))?;
    let duration =
        humantime::parse_duration(text.trim()).map_err(|_| format!("{EXPECTED}, not {text:?}"))?;
    if duration.is_zero() {
        return Err("must be longer than 0".to_owned());
    }
    Ok(duration)
}

/// A list of file names, each without a `/`; an empty list is allowed.
fn names(node: &Node) -> Result<Vec<String>, String> {
    const EXPECTED: &str = "a list of file names";
    let Kind::Seq(items) = &node.kind else {
        return Err(format!("expected {EXPECTED}"));
    };
    items
        .iter()
        .map(|item| {
            let name = scalar(item, EXPECTED)?.trim().to_owned();
            if name.is_empty() || name.contains('/') || name == "." || name == ".." {
                return Err(format!("expected {EXPECTED}, not {name:?}"));
            }
            Ok(name)
        })
        .collect()
}

/// What a list of the status bar names, each with its line.
type BarNames = Vec<(BarEntry, u32)>;

/// What the list `node` names, and what is wrong with its other items, by
/// line.
fn bar_entries(node: &Node) -> Result<(BarNames, Vec<(u32, String)>), String> {
    const EXPECTED: &str = "a name such as agents or disk.sh";
    let Kind::Seq(items) = &node.kind else {
        return Err(format!("expected a list, not {}", node.kind_name()));
    };
    let (mut entries, mut problems) = (Vec::new(), Vec::new());
    for item in items {
        let entry = scalar(item, EXPECTED).and_then(|text| text.trim().parse());
        match entry {
            Ok(entry) => entries.push((entry, item.line)),
            Err(message) => problems.push((item.line, message)),
        }
    }
    Ok((entries, problems))
}

/// A list of harnesses, each named once, with at least one.
fn harnesses(node: &Node) -> Result<Vec<Harness>, String> {
    const EXPECTED: &str = "a list of claude, agy, pi, codex or opencode";
    let Kind::Seq(items) = &node.kind else {
        return Err(format!("expected {EXPECTED}"));
    };
    let mut out = Vec::new();
    for item in items {
        let text = scalar(item, EXPECTED)?;
        let harness = (text.trim().parse::<Harness>())
            .map_err(|_| format!("expected claude, agy, pi, codex or opencode, not {text:?}"))?;
        if out.contains(&harness) {
            return Err(format!("{} is listed twice", harness.as_str()));
        }
        out.push(harness);
    }
    if out.is_empty() {
        return Err("expected at least one agent".to_owned());
    }
    Ok(out)
}

fn boolean(node: &Node) -> Result<bool, String> {
    let text = scalar(node, "true or false")?;
    match text.trim() {
        "true" => Ok(true),
        "false" => Ok(false),
        _ => Err(format!("expected true or false, not {text:?}")),
    }
}

fn lines(node: &Node) -> Result<usize, String> {
    let text = scalar(node, "a number of lines")?;
    text.trim()
        .parse()
        .map_err(|_| format!("expected a number of lines, not {text:?}"))
}

/// A number from `min` to `max`, as `expected` describes it.
fn number(node: &Node, expected: &str, min: f32, max: f32) -> Result<f32, String> {
    let text = scalar(node, expected)?;
    text.trim()
        .parse::<f32>()
        .ok()
        .filter(|n| (min..=max).contains(n))
        .ok_or_else(|| format!("expected {expected} from {min} to {max}, not {text:?}"))
}

fn join_or(names: &[&str]) -> String {
    match names.split_last() {
        Some((last, rest)) if !rest.is_empty() => format!("{} or {last}", rest.join(", ")),
        Some((only, _)) => (*only).to_owned(),
        None => String::new(),
    }
}

fn theme_setting(node: &Node, custom: &[ThemeId]) -> Result<ThemeSetting, String> {
    let Kind::Scalar { text, .. } = &node.kind else {
        return Err(format!(
            "expected a theme's name or system, not {}",
            node.kind_name()
        ));
    };
    ThemeSetting::find(text.trim(), custom)
        .ok_or_else(|| unknown_theme("a theme's name or system", text, custom))
}

fn theme_id(node: &Node, custom: &[ThemeId]) -> Result<ThemeId, String> {
    let Kind::Scalar { text, .. } = &node.kind else {
        return Err(format!("expected a theme's name, not {}", node.kind_name()));
    };
    ThemeId::find(text.trim(), custom).ok_or_else(|| unknown_theme("a theme's name", text, custom))
}

/// Says that `text` names no theme, and which it may be meant to.
fn unknown_theme(expected: &str, text: &str, custom: &[ThemeId]) -> String {
    let name = text.trim().to_lowercase().replace([' ', '_'], "-");
    let names = || (ThemeId::ALL.iter().chain(custom)).map(ThemeId::as_str);
    // A family's name, such as `gruvbox`, means one of its themes.
    let mut near: Vec<_> = names()
        .filter(|n| !name.is_empty() && n.starts_with(&name))
        .collect();
    if near.is_empty() {
        near.extend(chasm_model::config::nearest(&name, names()));
    }
    let hint = match near.is_empty() || near.len() > 6 {
        true => "Select theme… in the command palette lists them".to_owned(),
        false => format!("did you mean {}?", join_or(&near)),
    };
    format!("expected {expected}, not {text:?}; {hint}")
}

fn spinner_style(node: &Node) -> Result<SpinnerStyle, String> {
    let expected = || {
        let names: Vec<_> = SpinnerStyle::ALL.iter().map(|s| s.as_str()).collect();
        join_or(&names)
    };
    let text = match &node.kind {
        Kind::Scalar { text, .. } => text.as_str(),
        _ => return Err(format!("expected {}, not {}", expected(), node.kind_name())),
    };
    SpinnerStyle::parse(text.trim()).ok_or_else(|| format!("expected {}, not {text:?}", expected()))
}

fn spinner_color(node: &Node) -> Result<SpinnerColor, String> {
    let expected = || {
        let mut names: Vec<_> = SpinnerColor::NAMED
            .iter()
            .filter_map(|c| c.named_str())
            .collect();
        names.push("a #rrggbb colour");
        join_or(&names)
    };
    let text = match &node.kind {
        Kind::Scalar { text, .. } => text.as_str(),
        _ => return Err(format!("expected {}, not {}", expected(), node.kind_name())),
    };
    SpinnerColor::parse(text.trim()).ok_or_else(|| format!("expected {}, not {text:?}", expected()))
}

/// A whole number from `min` to `max`.
fn whole(node: &Node, expected: &str, min: u8, max: u8) -> Result<u8, String> {
    let expected = format!("{expected} from {min} to {max}");
    let text = scalar(node, &expected)?;
    text.trim()
        .parse()
        .ok()
        .filter(|n| (min..=max).contains(n))
        .ok_or_else(|| format!("expected {expected}, not {text:?}"))
}

/// A list of absolute directories; one that doesn't exist (yet) is kept.
fn directories(node: &Node, home: &Path) -> Result<Vec<PathBuf>, String> {
    let Kind::Seq(items) = &node.kind else {
        return Err(format!(
            "expected a list of directories, not {}",
            node.kind_name()
        ));
    };
    items
        .iter()
        .map(|item| {
            let text = scalar(item, "a directory")?;
            let path = expand_home(&text, home);
            if !path.is_absolute() {
                return Err(format!("expected an absolute directory, not {text:?}"));
            }
            Ok(path)
        })
        .collect()
}

fn executable(node: &Node, home: &Path) -> Result<PathBuf, String> {
    let text = scalar(node, "a path")?;
    let path = expand_home(&text, home);
    if !path.is_absolute() {
        return Err(format!("expected an absolute path, not {text:?}"));
    }
    match fs::metadata(&path) {
        #[cfg(windows)]
        Ok(meta)
            if meta.is_file()
                && path.extension().is_some_and(|ext| {
                    ["exe", "com"]
                        .iter()
                        .any(|e| ext.eq_ignore_ascii_case(std::ffi::OsStr::new(e)))
                }) =>
        {
            Ok(path)
        }
        #[cfg(unix)]
        Ok(meta) if meta.is_file() && meta.permissions().mode() & 0o111 != 0 => Ok(path),
        Ok(_) => Err(format!("{} is not an executable file", path.display())),
        Err(e) => Err(format!("{}: {e}", path.display())),
    }
}

/// `path` with a leading `~` or `~/` standing for `home`.
pub fn expand_home(path: &str, home: &Path) -> PathBuf {
    if path == "~" {
        return home.to_owned();
    }
    match path
        .strip_prefix('~')
        .and_then(|s| s.strip_prefix(std::path::is_separator))
    {
        Some(rest) => home.join(rest),
        None => PathBuf::from(path),
    }
}

/// `d` in the largest unit it is a whole number of, as the file would
/// spell it: `7d`, `90s`, `1500ms`.
pub fn format_duration(d: Duration) -> String {
    let ms = d.as_millis();
    if !ms.is_multiple_of(1000) {
        return format!("{ms}ms");
    }
    let secs = d.as_secs();
    for (unit, size) in [("d", 86_400), ("h", 3_600), ("m", 60)] {
        if secs != 0 && secs.is_multiple_of(size) {
            return format!("{}{unit}", secs / size);
        }
    }
    format!("{secs}s")
}

#[cfg(test)]
mod tests;
