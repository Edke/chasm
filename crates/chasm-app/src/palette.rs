//! The action palette: every command with the keys that run it now, to run
//! one by name. It opens with `command-palette`, on ⇧⌘P and on `:` after the
//! prefix.
//!
//! A command's name in the config file finds it as its title does, and
//! hovering its keys shows that name, the one to write under `keys`, with
//! the lines of the file that set its keys. A command that can't run where
//! the window is stays listed, dimmed, with the reason in place of its
//! keys. The last [`RECENT`] commands run from here come first while
//! nothing is typed; a command run by its key doesn't count, being one the
//! user already knows.
//!
//! "Open port…" lists the ports Chasm's processes and the others in its
//! worktrees listen on instead, to open or copy one; "Stop process…" lists
//! the jobs, runaways first and then by memory, to stop one; "Watches…" lists the profile's watches, paused
//! ones too, to open the chat each checks for, and counts the paused ones
//! beside its entry; "Wake-ups…" lists its wake-ups, to open the chat each
//! wakes; "Open device…" lists the kinds of iOS Simulators and Android Emulators.
//! Esc goes back to the commands.
//!
//! What is listed, how a query matches and how the rows are laid out don't
//! need GPUI; the shell says which commands can't run and acts on the one
//! chosen.

use std::time::Duration;

use gpui::{
    Context, Entity, EventEmitter, FocusHandle, Focusable, FontWeight, MouseButton, ScrollHandle,
    SharedString, Subscription, Window, div, prelude::*,
};

use chasm_editor::{Editor, EditorEvent};
use chasm_ui::in_view::in_view;

use crate::chooser::{
    self, Complete, Confirm, ConfirmOther, ConfirmOutside, Dismiss, Next, Previous,
};
use crate::icons::{Icon, icon};
use crate::keymap::{Bound, Call, Keymap, Lost, display_key, prefix_label};
use crate::prefix::Cmd;
use crate::shell::DeviceKind as Kind;
use crate::sidebar::automation_acts::Act;
use crate::style::Typed as _;
use crate::style::{self, Pressable as _};
use crate::workspace::{AutomationKey, Selection};

/// How many commands the palette remembers.
pub const RECENT: usize = 5;

/// How tall a command's row is.
const ROW: f32 = 32.;

/// How long a refused row stays marked.
const REFUSED: Duration = Duration::from_millis(420);

/// What a command acts on, which is how the palette groups them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Group {
    Windows,
    Panes,
    Agents,
    Worktrees,
    View,
    Popups,
    Scripts,
    App,
}

const GROUPS: [Group; 8] = [
    Group::Windows,
    Group::Panes,
    Group::Agents,
    Group::Worktrees,
    Group::View,
    Group::Popups,
    Group::Scripts,
    Group::App,
];

impl Group {
    pub fn label(self) -> &'static str {
        match self {
            Group::Windows => "Windows",
            Group::Panes => "Panes",
            Group::Agents => "Agents",
            Group::Worktrees => "Worktrees",
            Group::View => "View",
            Group::Scripts => "Scripts",
            Group::Popups => "Popups",
            Group::App => "App",
        }
    }
}

/// What a toggle command does now, and what a command acts on, which
/// their titles say.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct State {
    pub zoomed: bool,
    pub changes_open: bool,
    pub changes_max: bool,
    pub beside_max: bool,
    /// A device shows beside the chat, which `maximise-browser` acts on.
    pub device: bool,
    /// The shown folding device is open (unfolded), so `fold-device` folds it.
    pub device_unfolded: bool,
    pub project_focus: bool,
    pub sidebar_hidden: bool,
    /// The chat shows each step on its own row.
    pub detailed_steps: bool,
    /// The selection is a folder project's folder, which `open-in-editor`
    /// opens.
    pub folder: bool,
    /// The selected worktree's base, which `rebase-worktree` rebases onto
    /// and `merge-worktree` merges into.
    pub base: Option<String>,
    /// The remote branch `update-main` updates the main checkout from, and
    /// what that does if the checkout has commits of its own.
    pub update_source: Option<String>,
    /// The finished turn of the session `toggle-read` acts on is unread,
    /// so it marks it read.
    pub unread: bool,
    /// The selected project is muted, so `mute-project` unmutes it.
    pub muted: bool,
    /// The shown session's move waits for its turn to end, so
    /// `move-to-worktree` calls it off.
    pub move_waits: bool,
    /// The titles of commands that act on rows chosen together in the
    /// sidebar, by their names.
    pub chosen: Vec<(&'static str, String)>,
}

/// A command the palette lists.
struct Spec {
    /// Its name in the config file.
    name: &'static str,
    title: &'static str,
    /// The title once the command's toggle is on, if it is one.
    on_title: Option<&'static str>,
    group: Group,
    /// Words that find it besides its title and name.
    keywords: &'static str,
}

const fn spec(
    name: &'static str,
    title: &'static str,
    group: Group,
    keywords: &'static str,
) -> Spec {
    Spec {
        name,
        title,
        on_title: None,
        group,
        keywords,
    }
}

const fn toggle(
    name: &'static str,
    title: &'static str,
    on_title: &'static str,
    group: Group,
    keywords: &'static str,
) -> Spec {
    Spec {
        name,
        title,
        on_title: Some(on_title),
        group,
        keywords,
    }
}

/// The commands a key can name that the palette leaves out, and why.
/// Every other command of the config file has a row, which the tests
/// hold to.
#[cfg(test)]
const UNLISTED: &[(&str, &str)] = &[
    ("tab-N", "the chooser and the tab numbers do it better"),
    ("line-N", "the sidebar's numbers do it better"),
    ("send-prefix", "it only means something after the prefix"),
    ("command-palette", "it is the palette"),
];

/// Whether [`UNLISTED`] leaves `name` out of the palette.
#[cfg(test)]
fn unlisted(name: &str) -> bool {
    let numbered = |prefix: &str| {
        name.strip_prefix(prefix)
            .is_some_and(|n| n.parse::<u8>().is_ok())
    };
    UNLISTED.iter().any(|(n, _)| *n == name) || numbered("tab-") || numbered("line-")
}

/// Every command listed, in the order a tie keeps: each of the config
/// file's but those `UNLISTED` leaves out.
const SPECS: &[Spec] = &[
    spec(
        "new-shell-tab",
        "New shell window",
        Group::Windows,
        "terminal tab create",
    ),
    spec(
        "new-agent-tab",
        "New agent window",
        Group::Windows,
        "session tab create",
    ),
    spec(
        "open-project",
        "Open project…",
        Group::Windows,
        "add folder directory repository browse create",
    ),
    spec(
        "new-shell-in",
        "New shell window in…",
        Group::Windows,
        "terminal tab worktree project open",
    ),
    spec(
        "new-agent-in",
        "Open agent in project…",
        Group::Windows,
        "session tab worktree project new",
    ),
    spec(
        "choose-window",
        "Choose a window",
        Group::Windows,
        "tree switch tab jump",
    ),
    spec(
        "navigate-back",
        "Back",
        Group::Windows,
        "history previous chat terminal",
    ),
    spec(
        "navigate-forward",
        "Forward",
        Group::Windows,
        "history next chat terminal",
    ),
    spec("next-tab", "Next window", Group::Windows, "tab"),
    spec("prev-tab", "Previous window", Group::Windows, "tab"),
    spec(
        "last-tab",
        "Last window",
        Group::Windows,
        "tab recent toggle back",
    ),
    spec("rename-tab", "Rename window", Group::Windows, "tab title"),
    spec("close-tab", "Close window", Group::Windows, "tab kill"),
    spec(
        "split-right",
        "Split right",
        Group::Panes,
        "shell vertical beside",
    ),
    spec(
        "split-down",
        "Split down",
        Group::Panes,
        "shell horizontal below",
    ),
    spec(
        "split-agent-right",
        "Split right with an agent",
        Group::Panes,
        "vertical beside",
    ),
    spec(
        "split-agent-down",
        "Split down with an agent",
        Group::Panes,
        "horizontal below",
    ),
    spec("next-pane", "Next pane", Group::Panes, "cycle focus"),
    spec("prev-pane", "Previous pane", Group::Panes, "cycle focus"),
    spec(
        "focus-left",
        "Focus the pane to the left",
        Group::Panes,
        "move select",
    ),
    spec(
        "focus-down",
        "Focus the pane below",
        Group::Panes,
        "move select",
    ),
    spec(
        "focus-up",
        "Focus the pane above",
        Group::Panes,
        "move select",
    ),
    spec(
        "focus-right",
        "Focus the pane to the right",
        Group::Panes,
        "move select",
    ),
    spec(
        "swap-prev",
        "Swap with the previous pane",
        Group::Panes,
        "move reorder",
    ),
    spec(
        "swap-next",
        "Swap with the next pane",
        Group::Panes,
        "move reorder",
    ),
    spec(
        "swap-left",
        "Swap with the pane to the left",
        Group::Panes,
        "move reorder",
    ),
    spec(
        "swap-down",
        "Swap with the pane below",
        Group::Panes,
        "move reorder",
    ),
    spec(
        "swap-up",
        "Swap with the pane above",
        Group::Panes,
        "move reorder",
    ),
    spec(
        "swap-right",
        "Swap with the pane to the right",
        Group::Panes,
        "move reorder",
    ),
    spec(
        "rotate-panes",
        "Rotate panes",
        Group::Panes,
        "move reorder shift cycle",
    ),
    spec(
        "next-layout",
        "Next layout",
        Group::Panes,
        "split turn vertical horizontal side by side stacked main grid arrange direction",
    ),
    spec(
        "resize-left",
        "Move the divider left",
        Group::Panes,
        "resize grow shrink",
    ),
    spec(
        "resize-down",
        "Move the divider down",
        Group::Panes,
        "resize grow shrink",
    ),
    spec(
        "resize-up",
        "Move the divider up",
        Group::Panes,
        "resize grow shrink",
    ),
    spec(
        "resize-right",
        "Move the divider right",
        Group::Panes,
        "resize grow shrink",
    ),
    toggle(
        "toggle-zoom",
        "Zoom pane",
        "Unzoom pane",
        Group::Panes,
        "maximise fullscreen expand panel browser changes",
    ),
    spec("close-pane", "Close pane", Group::Panes, "kill"),
    spec(
        "close-terminal",
        "Close terminal",
        Group::Panes,
        "shell kill",
    ),
    spec(
        "annotate-page",
        "Annotate the local page",
        Group::Panes,
        "browser web page mark area region screenshot capture note comment selected text",
    ),
    spec(
        "toggle-browser",
        "Toggle the local page",
        Group::Panes,
        "browser web page localhost preview open hide show globe",
    ),
    toggle(
        "toggle-device",
        "Show device",
        "Hide device",
        Group::Panes,
        "ios android simulator emulator iphone ipad pixel open start phone screen",
    ),
    spec(
        "look-back-device",
        "Look back on device",
        Group::Panes,
        "ios android simulator emulator recording timeline replay history crash scrub past",
    ),
    spec(
        "inspect-device",
        "Inspect device",
        Group::Panes,
        "ios android simulator emulator element view source code annotate note point pick",
    ),
    toggle(
        "fold-device",
        "Unfold device",
        "Fold device",
        Group::Panes,
        "ios simulator iphone duo hinge open close screen",
    ),
    spec(
        "close-device",
        "Close device",
        Group::Panes,
        "ios android simulator emulator iphone ipad pixel shut down stop quit free memory",
    ),
    spec(
        "choose-device",
        "Open device…",
        Group::Panes,
        "ios android simulator emulator iphone ipad pixel choose kind model new",
    ),
    toggle(
        "maximise-browser",
        "Maximise the local page",
        "Put the local page beside the chat",
        Group::Panes,
        "browser web page localhost preview expand wider full",
    ),
    spec(
        "clear-browser-data",
        "Clear browser data",
        Group::Panes,
        "local page project cookies logins sign out site storage cache reset",
    ),
    spec(
        "toggle-browser-notes",
        "Show browser notes",
        Group::Panes,
        "browser web page annotate tray notes kept marked areas",
    ),
    spec(
        "toggle-popup",
        "Popup shell",
        Group::Panes,
        "scratch floating terminal",
    ),
    spec(
        "next-attention",
        "Next agent that needs you",
        Group::Agents,
        "attention waiting approval finished",
    ),
    spec(
        "rename-session",
        "Rename session",
        Group::Agents,
        "title name agent",
    ),
    spec(
        "copy-session-link",
        "Copy session link",
        Group::Agents,
        "mention chip reference paste id",
    ),
    spec(
        "copy-last-command",
        "Copy last command",
        Group::Agents,
        "shell terminal code block clipboard paste run reply",
    ),
    spec(
        "previous-message",
        "Previous message",
        Group::Agents,
        "jump prompt question turn up chat scroll",
    ),
    spec(
        "next-message",
        "Next message",
        Group::Agents,
        "jump prompt question turn down chat scroll end",
    ),
    toggle(
        "toggle-steps",
        "Show every step",
        "Fold steps",
        Group::Agents,
        "detail detailed verbose expand collapse commands reads edits tools transcript chat",
    ),
    spec(
        "copy-debug-info",
        "Copy session debug info",
        Group::Agents,
        "bug report diagnostics ids paths transcript",
    ),
    spec(
        "reopen-side-chat",
        "Reopen side chat",
        Group::Agents,
        "btw side question closed undo restore",
    ),
    spec(
        "search",
        "Search past sessions",
        Group::Agents,
        "history resume continue transcript find",
    ),
    spec(
        "show-history",
        "Show history",
        Group::Agents,
        "past sessions browse transcripts resume continue fork trash",
    ),
    spec(
        "focus-composer",
        "Focus composer",
        Group::Agents,
        "prompt input type write message reply chat",
    ),
    spec(
        "attach-files",
        "Attach files…",
        Group::Agents,
        "attachment upload image video picture screenshot paperclip file picker add",
    ),
    spec(
        "stop-turn",
        "Stop the turn",
        Group::Agents,
        "interrupt cancel abort halt esc agent",
    ),
    spec(
        "approve-request",
        "Allow the agent's request once",
        Group::Agents,
        "approve approval permission accept yes command tool",
    ),
    spec(
        "deny-request",
        "Deny the agent's request",
        Group::Agents,
        "reject refuse approval permission decline no command tool",
    ),
    spec(
        "fork-session",
        "Fork from the latest reply",
        Group::Agents,
        "session branch copy duplicate clone conversation here",
    ),
    spec(
        "edit-last-prompt",
        "Rewind to an earlier prompt…",
        Group::Agents,
        "rewind undo back retry redo here session",
    ),
    spec(
        "edit-queued-prompt",
        "Edit the latest queued prompt",
        Group::Agents,
        "queue change message follow-up waiting session",
    ),
    spec(
        "hand-over",
        "Continue in another agent…",
        Group::Agents,
        "hand over handover switch harness claude codex pi agy opencode session",
    ),
    toggle(
        "move-to-worktree",
        "Move to worktree…",
        "Don't move to worktree",
        Group::Agents,
        "continue chat session branch checkout main cancel",
    ),
    spec(
        "choose-model",
        "Choose model…",
        Group::Agents,
        "switch change set session opus sonnet gpt",
    ),
    spec(
        "choose-mode",
        "Choose mode…",
        Group::Agents,
        "switch change permission plan accept edits bypass approvals cycle",
    ),
    spec(
        "choose-agent",
        "Choose agent…",
        Group::Agents,
        "switch change harness provider claude codex pi agy opencode antigravity",
    ),
    spec(
        "choose-effort",
        "Choose reasoning effort…",
        Group::Agents,
        "switch change thinking think level",
    ),
    // Titled by what marking the session does now.
    toggle(
        "toggle-read",
        "Mark as unread",
        "Mark as read",
        Group::Agents,
        "seen unseen session finished",
    ),
    spec(
        "snooze-session",
        "Snooze session…",
        Group::Agents,
        "later defer remind postpone hide until",
    ),
    spec(
        "wake-session",
        "Wake session",
        Group::Agents,
        "unsnooze snoozed back now",
    ),
    spec(
        "stop-agent",
        "Stop the agent's process",
        Group::Agents,
        "kill quit free memory idle session",
    ),
    spec(
        "archive-session",
        "Archive session",
        Group::Agents,
        "settle done finish finished complete resolve dismiss hide archive close",
    ),
    spec(
        "restore-session",
        "Restore an archived session…",
        Group::Agents,
        "settled unsettle undo show list archived done unarchive",
    ),
    spec(
        "next-line",
        "Next sidebar line",
        Group::Worktrees,
        "down agent worktree",
    ),
    spec(
        "prev-line",
        "Previous sidebar line",
        Group::Worktrees,
        "up agent worktree",
    ),
    spec(
        "new-worktree",
        "New worktree",
        Group::Worktrees,
        "branch create",
    ),
    spec(
        "open-branch",
        "Open branch or PR…",
        Group::Worktrees,
        "pull request checkout check out switch remote worktree review",
    ),
    spec(
        "open-file",
        "Open file…",
        Group::Worktrees,
        "find go to quick name path view",
    ),
    spec(
        "search-files",
        "Search files…",
        Group::Worktrees,
        "find in text content grep regex code",
    ),
    // Not a toggle: titled by what is selected.
    toggle(
        "open-in-editor",
        "Open worktree in editor",
        "Open folder in editor",
        Group::Worktrees,
        "zed code vscode",
    ),
    spec(
        "reveal-in-finder",
        crate::open_in::REVEAL,
        Group::Worktrees,
        "worktree folder open files directory show",
    ),
    spec(
        "remove-worktree",
        "Remove worktree…",
        Group::Worktrees,
        "delete branch",
    ),
    spec(
        "rebase-worktree",
        "Rebase onto its base",
        Group::Worktrees,
        "branch update main sync",
    ),
    spec(
        "merge-worktree",
        "Merge into its base",
        Group::Worktrees,
        "branch land finish integrate main",
    ),
    spec(
        "update-main",
        "Update main checkout",
        Group::Worktrees,
        "pull fetch sync behind remote origin latest fast-forward branch",
    ),
    spec(
        "merge-and-remove-worktree",
        "Merge into its base and remove…",
        Group::Worktrees,
        "branch land finish integrate main delete done",
    ),
    spec(
        "copy-branch-name",
        "Copy branch name",
        Group::Worktrees,
        "clipboard git",
    ),
    spec(
        "set-up-worktrees",
        "Set up worktrees…",
        Group::Worktrees,
        "project chasm.yaml env copy files dependencies install hooks configure",
    ),
    spec(
        "clean-up-worktrees",
        "Clean up worktrees…",
        Group::Worktrees,
        "remove merged delete prune",
    ),
    spec(
        "recently-removed",
        "Recently removed…",
        Group::Worktrees,
        "restore deleted worktree snapshot undo",
    ),
    spec(
        "close-project",
        "Close project",
        Group::Worktrees,
        "archive end shells agents sidebar remove hide forget",
    ),
    spec(
        "set-up-git",
        "Set up git in this folder",
        Group::Worktrees,
        "init repository folder project",
    ),
    spec(
        "rename-project",
        "Rename project",
        Group::Worktrees,
        "title name label display sidebar custom",
    ),
    toggle(
        "mute-project",
        "Mute notifications",
        "Unmute notifications",
        Group::Worktrees,
        "project banners sounds alerts silence quiet",
    ),
    toggle(
        "toggle-changes",
        "Show changes",
        "Hide changes",
        Group::View,
        "diff review files",
    ),
    toggle(
        "toggle-sidebar",
        "Hide sidebar",
        "Show sidebar",
        Group::View,
        "projects sessions list panel collapse expand space wider",
    ),
    toggle(
        "maximise-changes",
        "Maximise changes",
        "Put changes beside the tabs",
        Group::View,
        "diff review full",
    ),
    spec(
        "next-comment",
        "Next comment",
        Group::View,
        "review thread changes pull request go",
    ),
    spec(
        "previous-comment",
        "Previous comment",
        Group::View,
        "review thread changes pull request go",
    ),
    spec(
        "open-comment",
        "Open or close comment",
        Group::View,
        "review thread changes show more less expand fold unfold",
    ),
    spec(
        "leave-out-comment",
        "Leave out or include comment",
        Group::View,
        "review thread changes check uncheck choose skip",
    ),
    spec(
        "choose-comment-chat",
        "Choose who gets the comments",
        Group::View,
        "review thread changes agent chat recipient send to",
    ),
    spec(
        "send-comments",
        "Send comments",
        Group::View,
        "review threads changes agent prompt",
    ),
    spec(
        "show-processes",
        "Show processes",
        Group::App,
        "memory cpu resources jobs stop",
    ),
    spec(
        "open-port",
        "Open port…",
        Group::App,
        "localhost server browser url web copy",
    ),
    spec(
        "stop-process",
        "Stop process…",
        Group::App,
        "kill job command runaway memory cpu end",
    ),
    spec(
        "select-theme",
        "Select theme…",
        Group::View,
        "colour color scheme appearance dark light preview try",
    ),
    spec(
        "next-theme",
        "Next theme",
        Group::View,
        "colour color scheme appearance cycle",
    ),
    spec(
        "previous-theme",
        "Previous theme",
        Group::View,
        "colour color scheme appearance cycle",
    ),
    toggle(
        "toggle-focus",
        "Focus on this project",
        "Show all projects",
        Group::View,
        "sidebar filter",
    ),
    spec(
        "switch-project",
        "Switch project…",
        Group::Windows,
        "project jump go back resume recent session tmux",
    ),
    spec(
        "move-project-up",
        "Move project up",
        Group::Windows,
        "sidebar reorder order sort",
    ),
    spec(
        "move-project-down",
        "Move project down",
        Group::Windows,
        "sidebar reorder order sort",
    ),
    spec(
        "last-project",
        "Last project",
        Group::Windows,
        "project previous recent toggle back",
    ),
    spec(
        "switch-profile",
        "Switch profile…",
        Group::App,
        "account work personal accounts",
    ),
    spec(
        "last-profile",
        "Last profile",
        Group::App,
        "account previous recent toggle back",
    ),
    spec(
        "show-usage",
        "Show usage",
        Group::App,
        "limit plan weekly quota tokens cost price spent statistics dashboard",
    ),
    spec(
        "open-docs",
        "Open documentation",
        Group::App,
        "docs help manual guide website",
    ),
    spec(
        "open-tutorial",
        "Open tutorial",
        Group::App,
        "tutorial onboarding walkthrough getting started guide help",
    ),
    spec(
        "show-diagnostics",
        "Open Diagnostics",
        Group::App,
        "doctor health check troubleshoot",
    ),
    spec(
        "copy-support-info",
        "Copy support info",
        Group::App,
        "bug report issue doctor diagnostics version debug help",
    ),
    spec(
        "reveal-logs",
        "Reveal logs",
        Group::App,
        "chasmd daemon log folder finder file manager debug bug report",
    ),
    spec(
        "open-daemon-log",
        "Open daemon log",
        Group::App,
        "chasmd log console debug bug report",
    ),
    spec(
        "reveal-data-folder",
        "Reveal data folder",
        Group::App,
        "chasm state database directory finder file manager",
    ),
    spec(
        "reveal-crash-reports",
        "Reveal crash reports",
        Group::App,
        "panic crashes logs folder finder file manager bug report",
    ),
    spec(
        "show-settings",
        "Settings…",
        Group::App,
        "preferences options config sound font text size terminal default mode status bar items",
    ),
    spec(
        "add-project-root",
        "Add project root…",
        Group::App,
        "projects folder scan repositories code directory list",
    ),
    spec(
        "add-server",
        "Add server…",
        Group::App,
        "ssh remote server host connect install linux",
    ),
    spec(
        "open-config",
        "Open config file",
        Group::App,
        "settings keys keybindings rebind yaml preferences",
    ),
    spec(
        "check-for-updates",
        "Check for updates",
        Group::App,
        "update upgrade release version new install",
    ),
    spec(
        "whats-new",
        "What's new",
        Group::App,
        "release notes changelog changes version update",
    ),
    spec(
        "show-keys",
        "Show keys",
        Group::App,
        "shortcuts keybindings help cheatsheet card",
    ),
    spec(
        "find",
        "Find in chat or terminal",
        Group::View,
        "search text scrollback transcript",
    ),
    spec("find-next", "Find next", Group::View, "search match result"),
    spec(
        "find-prev",
        "Find previous",
        Group::View,
        "search match result",
    ),
    spec(
        "terminal-select-all",
        "Select all in terminal",
        Group::View,
        "scrollback text copy everything",
    ),
    spec(
        "terminal-clear",
        "Clear terminal",
        Group::View,
        "scrollback history erase reset screen cls",
    ),
    spec(
        "terminal-page-up",
        "Scroll terminal up a page",
        Group::View,
        "scrollback history output older back",
    ),
    spec(
        "terminal-page-down",
        "Scroll terminal down a page",
        Group::View,
        "scrollback history output newer forward",
    ),
    spec(
        "terminal-top",
        "Scroll terminal to top",
        Group::View,
        "scrollback history output oldest start beginning home",
    ),
    spec(
        "terminal-bottom",
        "Scroll terminal to bottom",
        Group::View,
        "scrollback history output latest live end",
    ),
    spec(
        "terminal-add-to-chat",
        "Add terminal selection to chat",
        Group::View,
        "send output text agent draft attach context",
    ),
    spec(
        "terminal-send-to-chat",
        "Send terminal selection to chat",
        Group::View,
        "output text agent message prompt queue",
    ),
    spec(
        "text-larger",
        "Larger text",
        Group::View,
        "font size zoom bigger increase",
    ),
    spec(
        "text-smaller",
        "Smaller text",
        Group::View,
        "font size zoom decrease",
    ),
    spec(
        "text-reset",
        "Reset text size",
        Group::View,
        "font size zoom default",
    ),
];

/// What choosing a row runs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Run {
    Cmd(Cmd),
    /// A popup of `popups`, with no arguments.
    Popup(Call),
    ToggleBanners,
    /// Lists the profile's watches.
    Watches,
    /// Lists the profile's wake-ups.
    Wakeups,
    /// Lists the automations.
    Automations,
    /// Does that with the automation whose page shows.
    Automation(AutomationKey, Act),
    /// Opens Settings at the devices.
    DeviceSettings,
    Script(Option<Box<chasm_protocol::pane::Launch>>),
}

/// A listed command, as the window has it now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Item {
    /// Its name in the config file; a popup's is `popup <name>`.
    pub name: String,
    pub title: String,
    pub group: Group,
    keywords: &'static str,
    pub run: Run,
    /// Why it can't run now.
    pub blocked: Option<SharedString>,
    /// The keys that run it, direct ones first.
    pub keys: Vec<Bound>,
    /// Built-in keys the config file took from it.
    pub lost: Vec<Lost>,
}

pub fn banner_toggle(enabled: bool) -> Item {
    Item {
        name: "notification-banners".into(),
        title: if enabled {
            "Turn off notification banners"
        } else if cfg!(target_os = "macos") {
            // A prompt explains them before macOS asks for permission.
            "Turn on notification banners…"
        } else {
            "Turn on notification banners"
        }
        .into(),
        group: Group::App,
        keywords: "desktop alerts",
        run: Run::ToggleBanners,
        blocked: None,
        keys: Vec::new(),
        lost: Vec::new(),
    }
}

/// The key that runs `cmd` while Changes has the keyboard, which the keymap
/// doesn't hold, written as the panel's key sheet has it: a bare `N` there
/// is another key than `⇧N`.
fn panel_key(cmd: Cmd) -> Option<&'static str> {
    match cmd {
        Cmd::StepComment { forward: true } => Some("⇧N"),
        Cmd::StepComment { forward: false } => Some("⇧P"),
        Cmd::OpenComment => Some("↵"),
        Cmd::ChooseComment => Some("X"),
        Cmd::ChooseRecipient => Some("S"),
        Cmd::SendComments => Some(chasm_editor::by_platform!("⌘↵", "Ctrl+↵")),
        _ => None,
    }
}

/// The commands to list: every one of [`SPECS`] that exists, then the
/// popups, with their keys from `keymap` and why each can't run, if
/// `blocked` says.
pub fn items(
    keymap: &Keymap,
    popups: &[String],
    state: &State,
    blocked: impl Fn(&Run) -> Option<SharedString>,
) -> Vec<Item> {
    let commands = SPECS.iter().filter_map(|spec| {
        let cmd = Cmd::from_name(spec.name)?;
        let on = match spec.name {
            "toggle-zoom" => state.zoomed || state.beside_max || state.changes_max,
            "toggle-changes" => state.changes_open,
            "maximise-changes" => state.changes_max,
            "maximise-browser" => state.beside_max,
            "toggle-device" => state.device,
            "fold-device" => state.device_unfolded,
            "toggle-focus" => state.project_focus,
            "toggle-sidebar" => state.sidebar_hidden,
            "toggle-steps" => state.detailed_steps,
            "open-in-editor" => state.folder,
            "toggle-read" => state.unread,
            "mute-project" => state.muted,
            "move-to-worktree" => state.move_waits,
            _ => false,
        };
        let chosen = state.chosen.iter().find(|(name, _)| *name == spec.name);
        let title = match (spec.on_title, &state.base) {
            _ if let Some((_, title)) = chosen => title.clone(),
            _ if spec.name == "toggle-zoom" && (state.beside_max || state.changes_max) => {
                "Unzoom".to_owned()
            }
            _ if spec.name == "maximise-browser" && state.device => match on {
                true => "Put the device beside the chat".to_owned(),
                false => "Maximise the device".to_owned(),
            },
            (Some(title), _) if on => title.to_owned(),
            (_, Some(base)) if spec.name == "rebase-worktree" => format!("Rebase onto {base}"),
            (_, Some(base)) if spec.name == "merge-worktree" => format!("Merge into {base}"),
            (_, Some(base)) if spec.name == "merge-and-remove-worktree" => {
                format!("Merge into {base} and remove…")
            }
            _ if spec.name == "update-main"
                && let Some(from) = &state.update_source =>
            {
                format!("Update main checkout from {from}")
            }
            _ => spec.title.to_owned(),
        };
        let mut keys = keymap.bound_to(cmd);
        keys.extend(panel_key(cmd).map(|key| Bound {
            key: key.to_owned(),
            direct: true,
            line: None,
        }));
        Some(Item {
            name: spec.name.to_owned(),
            title,
            group: spec.group,
            keywords: spec.keywords,
            run: Run::Cmd(cmd),
            blocked: None,
            keys,
            lost: keymap.lost_of(spec.name),
        })
    });
    let popups = popups.iter().map(|name| Item {
        name: format!("popup {name}"),
        title: name.clone(),
        group: Group::Popups,
        keywords: "",
        run: Run::Popup(Call {
            name: name.clone(),
            args: String::new(),
        }),
        blocked: None,
        keys: keymap.bound_to_popup(name),
        lost: keymap.lost_of(&format!("popup {name}")),
    });
    commands
        .chain(popups)
        .map(|mut item| {
            item.blocked = blocked(&item.run);
            item
        })
        .collect()
}

/// Where the command palette opened, kept across keymap reloads.
pub struct Origin {
    pub terminal: bool,
    pub script: Result<(crate::workspace::Place, String), &'static str>,
}

/// Script items carry the opening pane and the displayed definition.
pub fn scripts(
    keymap: &Keymap,
    capture: impl Fn(usize) -> Result<chasm_protocol::pane::Launch, &'static str>,
) -> Vec<Item> {
    keymap
        .scripts
        .iter()
        .enumerate()
        .map(|(i, (name, def))| {
            let captured = capture(i);
            Item {
                name: format!("script {name}"),
                title: def.title.clone(),
                group: Group::Scripts,
                keywords: "script",
                blocked: captured.as_ref().err().map(|why| SharedString::from(*why)),
                run: Run::Script(captured.ok().map(Box::new)),
                keys: keymap.bound_to(Cmd::Script(i)),
                lost: vec![],
            }
        })
        .collect()
}

/// How a query matches an item.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Match {
    score: u32,
    /// The byte ranges of the title's words the query starts.
    pub highlight: Vec<(usize, usize)>,
}

/// Whether every word of `query` starts a word of the item's title, or
/// else of its config name or keywords, and how well. A match in the
/// title ranks above one in the hidden words, and one at the title's
/// first word highest. There is no fuzziness: rows don't move as more is
/// typed. A query that is a hyphenated prefix of the config name matches
/// as a title word does.
pub fn matches(item: &Item, query: &str) -> Option<Match> {
    let mut score = 0;
    let mut highlight: Vec<(usize, usize)> = Vec::new();
    let lower = item.title.to_lowercase();
    let words = word_starts(&lower);
    let hidden: Vec<String> = format!("{} {}", item.name, item.keywords)
        .to_lowercase()
        .split(|c: char| c.is_whitespace() || c == '-')
        .map(str::to_owned)
        .collect();
    for term in query.to_lowercase().split_whitespace() {
        if term.len() > 2 && term.contains('-') && item.name.starts_with(term) {
            score += 3;
            continue;
        }
        let word = words
            .iter()
            .find(|(at, word)| word.starts_with(term) && !highlight.iter().any(|(h, _)| h == at));
        if let Some((at, _)) = word {
            score += if *at == 0 { 4 } else { 3 };
            highlight.push((*at, term.len()));
        } else if hidden.iter().any(|h| h.starts_with(term)) {
            score += 1;
        } else {
            return None;
        }
    }
    highlight.sort_unstable();
    Some(Match { score, highlight })
}

/// The alphanumeric words of `text` with their byte offsets.
fn word_starts(text: &str) -> Vec<(usize, &str)> {
    let mut out = Vec::new();
    let mut start = None;
    for (at, c) in text.char_indices() {
        match (c.is_alphanumeric(), start) {
            (true, None) => start = Some(at),
            (false, Some(from)) => {
                out.push((from, &text[from..at]));
                start = None;
            }
            _ => {}
        }
    }
    if let Some(from) = start {
        out.push((from, &text[from..]));
    }
    out
}

/// A line of the list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Line {
    /// A section's name.
    Header(&'static str),
    /// An item, by index, with its match and whether its group is named
    /// on it, as it is where no header says.
    Item {
        item: usize,
        highlight: Vec<(usize, usize)>,
        group: bool,
    },
}

/// The list for `query`. Nothing typed: the recent commands, then each
/// group's under its name, those that can't run last in their group.
/// Typed: the matches flat, best first, those that can't run after the
/// rest, ties in table order.
pub fn lines(items: &[Item], query: &str, recent: &[String]) -> Vec<Line> {
    if query.trim().is_empty() {
        let recents: Vec<usize> = recent
            .iter()
            .filter_map(|name| items.iter().position(|i| i.name == *name))
            .collect();
        let mut out = Vec::new();
        let item = |at: usize, group: bool| Line::Item {
            item: at,
            highlight: Vec::new(),
            group,
        };
        if !recents.is_empty() {
            out.push(Line::Header("Recent"));
            out.extend(recents.iter().map(|at| item(*at, true)));
        }
        for group in GROUPS {
            let mut in_group: Vec<usize> = (0..items.len())
                .filter(|at| items[*at].group == group && !recents.contains(at))
                .collect();
            if in_group.is_empty() {
                continue;
            }
            in_group.sort_by_key(|at| items[*at].blocked.is_some());
            out.push(Line::Header(group.label()));
            out.extend(in_group.into_iter().map(|at| item(at, false)));
        }
        return out;
    }
    let mut hits: Vec<(usize, Match)> = items
        .iter()
        .enumerate()
        .filter_map(|(at, i)| Some((at, matches(i, query)?)))
        .collect();
    hits.sort_by_key(|(at, m)| {
        (
            items[*at].blocked.is_some(),
            std::cmp::Reverse(m.score),
            *at,
        )
    });
    hits.into_iter()
        .map(|(item, m)| Line::Item {
            item,
            highlight: m.highlight,
            group: true,
        })
        .collect()
}

/// The recent commands with `name` first, kept to [`RECENT`].
pub fn remember(recent: &mut Vec<String>, name: &str) {
    recent.retain(|n| n != name);
    recent.insert(0, name.to_owned());
    recent.truncate(RECENT);
}

/// A port "Open port…" lists.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PortItem {
    pub target: crate::resources::LinePort,
    /// Where it is, for a server's.
    pub place: Option<String>,
    /// The agent whose chat its page opens beside; Shift opens it in the
    /// system browser, as does choosing one without.
    pub beside: Option<String>,
    /// The command listening.
    pub command: String,
    /// Whose it is: an agent's name, a shell, or outside Chasm.
    pub owner: String,
}

impl PortItem {
    fn matches(&self, query: &str) -> bool {
        let text = format!(
            "{} {} {} {}",
            self.target.listener.port,
            self.target.raw_host(),
            self.command,
            self.owner
        );
        let Some(address) = self.target.named_address() else {
            return words_match(&text, query);
        };
        // Match a pasted origin or a prefix at a label boundary. A bare
        // number should find the listener, not a proxy port.
        query.split_whitespace().all(|term| {
            let term = term.trim_end_matches('/').to_lowercase();
            let name = term.strip_prefix("http://").unwrap_or(&term);
            words_match(&text, &term)
                || (!name.bytes().all(|b| b.is_ascii_digit())
                    && (address.starts_with(name)
                        || address
                            .match_indices(['.', '-'])
                            .any(|(i, _)| address[i + 1..].starts_with(name))))
        })
    }
}

/// The ports listed for `query`, by index.
pub fn port_lines(ports: &[PortItem], query: &str) -> Vec<usize> {
    (0..ports.len())
        .filter(|at| ports[*at].matches(query))
        .collect()
}

/// Whether every term of `query` starts a word of `text`.
pub fn words_match(text: &str, query: &str) -> bool {
    let text = text.to_lowercase();
    let split = |c: char| c.is_whitespace() || c == ':' || c == '/';
    let words: Vec<&str> = text.split(split).collect();
    let query = query.to_lowercase();
    (query.split(split).filter(|t| !t.is_empty()))
        .all(|term| words.iter().any(|w| w.starts_with(term)))
}

/// A job "Stop process…" lists.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JobItem {
    pub pid: i32,
    pub start_us: u64,
    pub command: String,
    /// Its CPU and memory, as `CPU · memory`.
    pub figures: String,
    /// It runs away, so its figures show red.
    pub runaway: bool,
    /// Where it runs and what it is: `project › branch · pid N`, or its
    /// processes and their group.
    pub place: String,
}

impl JobItem {
    fn matches(&self, query: &str) -> bool {
        words_match(
            &format!("{} {} {}", self.command, self.place, self.pid),
            query,
        )
    }
}

/// The palette's entry that lists the profile's watches.
pub fn watches_item() -> Item {
    Item {
        name: "watches".into(),
        title: "Watches…".into(),
        group: Group::Agents,
        keywords: "background checks monitor search paused alerts",
        run: Run::Watches,
        blocked: None,
        keys: Vec::new(),
        lost: Vec::new(),
    }
}

/// The palette's entry that lists the profile's wake-ups.
pub fn wakeups_item() -> Item {
    Item {
        name: "wake-ups".into(),
        title: "Wake-ups…".into(),
        group: Group::Agents,
        keywords: "wakeups schedule scheduled later timer reminder repeat",
        run: Run::Wakeups,
        blocked: None,
        keys: Vec::new(),
        lost: Vec::new(),
    }
}

/// The palette's entry for the automations.
pub fn automations_item() -> Item {
    Item {
        name: "automations".into(),
        title: "Automations…".into(),
        group: Group::Agents,
        keywords: "schedule scheduled cron daily weekly recurring repeat run now",
        run: Run::Automations,
        blocked: None,
        keys: Vec::new(),
        lost: Vec::new(),
    }
}

/// The palette's entry for `act` on the automation whose page shows.
pub fn automation_act_item(id: AutomationKey, act: Act, blocked: Option<String>) -> Item {
    let (name, title) = match act {
        Act::Edit => ("edit-automation", "Edit automation"),
        Act::RunNow => ("run-automation", "Run automation now"),
        Act::Pause => ("pause-automation", "Pause automation"),
        Act::Resume => ("resume-automation", "Resume automation"),
        Act::Delete => ("delete-automation", "Delete automation and results"),
    };
    Item {
        name: name.into(),
        title: title.into(),
        group: Group::Agents,
        keywords: "schedule",
        run: Run::Automation(id, act),
        blocked: blocked.map(Into::into),
        keys: Vec::new(),
        lost: Vec::new(),
    }
}

/// The palette's entry for the devices' section of Settings.
pub fn device_settings_item() -> Item {
    Item {
        name: "device-settings".into(),
        title: "Device settings…".into(),
        group: Group::App,
        keywords: "devices ios android simulator emulator iphone ipad pixel turn on off enable disable preferences",
        run: Run::DeviceSettings,
        blocked: None,
        keys: Vec::new(),
        lost: Vec::new(),
    }
}

/// What the palette shows of a watch or wake-up, which belong to a chat.
struct ChatItemRow<'a> {
    id: String,
    title: &'a str,
    status: &'a str,
    /// The status in full, as its tooltip.
    detail: &'a str,
    warns: bool,
    /// The title of its chat.
    parent: &'a str,
}

/// A watch "Watches…" lists.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WatchItem {
    pub session: chasm_model::SessionId,
    pub watch: chasm_protocol::WatchId,
    pub title: String,
    /// The title of the chat it checks for.
    pub parent: String,
    /// How it is doing, or why it is paused, short enough for its row.
    pub status: String,
    /// The same in full, as its details and its status's tooltip say it.
    pub detail: String,
    pub paused: bool,
    /// Paused for a problem to look at, rather than by hand.
    pub warns: bool,
}

impl WatchItem {
    fn matches(&self, query: &str) -> bool {
        words_match(
            &format!("{} {} {}", self.title, self.parent, self.detail),
            query,
        )
    }
}

/// A wake-up "Wake-ups…" lists.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WakeupItem {
    pub session: chasm_model::SessionId,
    pub id: String,
    /// Its name, else how its prompt starts.
    pub title: String,
    /// The title of the chat it wakes.
    pub parent: String,
    /// When it comes, and how often if it repeats.
    pub state: String,
    /// When it comes next; the list is in this order.
    pub next_ms: Option<i64>,
}

/// The wake-ups listed for `query`, by index.
fn wakeup_lines(wakeups: &[WakeupItem], query: &str) -> Vec<usize> {
    let text = |w: &WakeupItem| format!("{} {} {}", w.title, w.parent, w.state);
    (0..wakeups.len())
        .filter(|at| words_match(&text(&wakeups[*at]), query))
        .collect()
}

/// What the list of automations says while there is none.
const NO_AUTOMATIONS: &str = "No automations yet. Ask an agent for one in any chat, for example \
     “Every weekday at 9:00, check the error log and tell me what is new”.";

/// An automation "Automations…" lists.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AutomationItem {
    pub host: crate::hosts::HostId,
    pub id: AutomationKey,
    pub name: String,
    pub schedule: String,
    /// Its next run, or what keeps it from one.
    pub next: String,
    /// The project and machine it runs in.
    pub place: String,
    /// That machine, unless it is this one.
    pub machine: Option<String>,
    /// What opening it shows.
    pub page: Selection,
    /// Why it can't be run now.
    pub held_back: Option<String>,
}

/// The automations listed for `query`, by index.
pub fn automation_lines(automations: &[AutomationItem], query: &str) -> Vec<usize> {
    let text = |a: &AutomationItem| format!("{} {} {} {}", a.name, a.schedule, a.next, a.place);
    (0..automations.len())
        .filter(|at| words_match(&text(&automations[*at]), query))
        .collect()
}

/// The items fetched: none while on their way or if they couldn't be.
fn fetched<T>(items: &Option<Result<Vec<T>, String>>) -> &[T] {
    match items {
        Some(Ok(items)) => items,
        _ => &[],
    }
}

/// The watches listed for `query`, by index.
pub fn watch_lines(watches: &[WatchItem], query: &str) -> Vec<usize> {
    (0..watches.len())
        .filter(|at| watches[*at].matches(query))
        .collect()
}

/// The kinds of devices listed for `query`, by index.
pub fn device_lines(kinds: &[Kind], query: &str) -> Vec<usize> {
    let text = |k: &Kind| {
        let platform = match k.platform {
            chasm_protocol::DevicePlatform::Ios => "iOS",
            chasm_protocol::DevicePlatform::Android => "Android",
        };
        format!("{platform} {} {} {}", k.model, k.system, k.note)
    };
    (0..kinds.len())
        .filter(|at| words_match(&text(&kinds[*at]), query))
        .collect()
}

fn device_system_label(kind: &Kind) -> String {
    let platform = match kind.platform {
        chasm_protocol::DevicePlatform::Ios => "iOS",
        chasm_protocol::DevicePlatform::Android => "Android",
    };
    if kind
        .system
        .to_ascii_lowercase()
        .contains(&platform.to_ascii_lowercase())
    {
        kind.system.clone()
    } else if kind.system.is_empty() {
        platform.to_owned()
    } else {
        format!("{platform} · {}", kind.system)
    }
}

/// The jobs listed for `query`, by index.
pub fn job_lines(jobs: &[JobItem], query: &str) -> Vec<usize> {
    (0..jobs.len())
        .filter(|at| jobs[*at].matches(query))
        .collect()
}

/// What the palette lists instead of the commands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum List {
    /// "Open port…"'s ports.
    Ports,
    /// "Stop process…"'s jobs.
    Jobs,
    /// "Watches…"'s watches.
    Watches,
    /// "Wake-ups…"'s wake-ups.
    Wakeups,
    /// "Automations…"'s automations.
    Automations,
    /// "Open device…"'s kinds.
    Devices,
}

/// What ended the palette, with the key that did, if one did: it is
/// still down when the palette goes.
pub enum PaletteEvent {
    Chose(Item, Option<&'static str>),
    /// A port of "Open port…", and whether it was listed from the
    /// commands rather than opened straight.
    Port(PortItem, Option<&'static str>, bool),
    /// Such a port, for the system browser.
    PortOutside(PortItem, Option<&'static str>, bool),
    /// A job of "Stop process…", likewise.
    Stop(JobItem, Option<&'static str>, bool),
    /// A watch of "Watches…", likewise.
    Watch(WatchItem, Option<&'static str>, bool),
    /// A wake-up of "Wake-ups…", likewise.
    Wakeup(WakeupItem, Option<&'static str>, bool),
    /// An automation of "Automations…", likewise.
    Automation(AutomationItem, AutomationChoice),
    /// A kind of "Open device…", likewise.
    Device(Kind, Option<&'static str>, bool),
    Dismissed(Option<&'static str>),
}

/// What was chosen of an automation in the palette.
pub struct AutomationChoice {
    pub run: bool,
    pub key: Option<&'static str>,
    pub from_commands: bool,
}

pub struct Palette {
    pub origin: Origin,
    items: Vec<Item>,
    ports: Vec<PortItem>,
    jobs: Vec<JobItem>,
    /// The profile's watches, once fetched: why they couldn't be, if
    /// they couldn't.
    watches: Option<Result<Vec<WatchItem>, String>>,
    /// Its wake-ups, likewise.
    wakeups: Option<Result<Vec<WakeupItem>, String>>,
    automations: Vec<AutomationItem>,
    /// The kinds of devices, and what is said without any.
    devices: (Vec<Kind>, SharedString),
    /// It lists [`Self::ports`] or [`Self::jobs`]
    /// rather than the commands, by index.
    listing: Option<(List, Vec<usize>)>,
    /// It opened on that list, so Esc closes it.
    straight: bool,
    recent: Vec<String>,
    /// The keys' labels: the prefix's, and the config file's name.
    prefix: SharedString,
    file: SharedString,
    query: Entity<Editor>,
    lines: Vec<Line>,
    /// The highlighted item's index in `lines`.
    selected: usize,
    /// A row that can't run was asked to, until a moment later.
    refused: Option<usize>,
    refusal: Option<gpui::Task<()>>,
    scroll: ScrollHandle,
    focus: FocusHandle,
    _edits: Subscription,
}

impl EventEmitter<PaletteEvent> for Palette {}

impl Focusable for Palette {
    fn focus_handle(&self, _: &gpui::App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Palette {
    pub fn new(
        (origin, items): (Origin, Vec<Item>),
        (ports, jobs): (Vec<PortItem>, Vec<JobItem>),
        recent: Vec<String>,
        keymap: &Keymap,
        file: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let query = cx.new(|cx| chasm_ui::theme::editor("", |_| chooser::query_style(), cx));
        let edits = cx.subscribe(&query, |this, _, event, cx| {
            if matches!(event, EditorEvent::Edited) {
                this.refilter(cx);
            }
        });
        window.focus(&query.read(cx).focus_handle(cx), cx);
        let mut this = Self {
            origin,
            items,
            ports,
            jobs,
            watches: None,
            wakeups: None,
            automations: Vec::new(),
            devices: Default::default(),
            listing: None,
            straight: false,
            recent,
            prefix: prefix_label(keymap),
            file: file.to_owned().into(),
            query,
            lines: Vec::new(),
            selected: 0,
            refused: None,
            refusal: None,
            scroll: ScrollHandle::new(),
            focus: cx.focus_handle(),
            _edits: edits,
        };
        this.lines = lines(&this.items, "", &this.recent);
        this.selected = this.first_item();
        this
    }

    /// Keep the query editor and any open port or job list in place.
    pub fn refresh(&mut self, items: Vec<Item>, keymap: &Keymap, cx: &mut Context<Self>) {
        let selected = match self.lines.get(self.selected) {
            Some(Line::Item { item, .. }) => Some(self.items[*item].name.clone()),
            _ => None,
        };
        self.items = items;
        self.prefix = prefix_label(keymap);
        self.refusal = None;
        self.refused = None;
        if self.listing.is_none() {
            self.lines = lines(&self.items, self.query.read(cx).text(), &self.recent);
            self.selected = self.lines.iter().position(|line| matches!(line,
                Line::Item { item, .. } if Some(&self.items[*item].name) == selected.as_ref()
            )).unwrap_or_else(|| self.first_item());
            self.scroll_to_selected();
        }
        cx.notify();
    }

    fn first_item(&self) -> usize {
        self.lines
            .iter()
            .position(|l| matches!(l, Line::Item { .. }))
            .unwrap_or(0)
    }

    fn refilter(&mut self, cx: &mut Context<Self>) {
        let query = self.query.read(cx).text().to_owned();
        if let Some((list, listed)) = &mut self.listing {
            *listed = match list {
                List::Ports => port_lines(&self.ports, &query),
                List::Jobs => job_lines(&self.jobs, &query),
                List::Watches => watch_lines(fetched(&self.watches), &query),
                List::Wakeups => wakeup_lines(fetched(&self.wakeups), &query),
                List::Automations => automation_lines(&self.automations, &query),
                List::Devices => device_lines(&self.devices.0, &query),
            };
            self.selected = 0;
            self.lines.clear();
        } else {
            self.lines = lines(&self.items, &query, &self.recent);
            self.selected = self.first_item();
        }
        self.scroll_to_selected();
        cx.notify();
    }

    /// The profile's watches as fetched: none while on their way.
    fn watch_items(&self) -> &[WatchItem] {
        fetched(&self.watches)
    }

    /// How many of the profile's watches are paused, once fetched.
    pub fn paused_watches(&self) -> usize {
        self.watch_items().iter().filter(|w| w.paused).count()
    }

    /// Takes the profile's watches as fetched, keeping what is typed and
    /// highlighted unless they are listed.
    pub fn set_watches(&mut self, watches: Result<Vec<WatchItem>, String>, cx: &mut Context<Self>) {
        self.watches = Some(watches);
        if self.list() == Some(List::Watches) {
            self.refilter(cx);
        } else {
            cx.notify();
        }
    }

    /// Takes the profile's wake-ups, as [`Self::set_watches`] does its
    /// watches.
    pub fn set_wakeups(
        &mut self,
        wakeups: Result<Vec<WakeupItem>, String>,
        cx: &mut Context<Self>,
    ) {
        self.wakeups = Some(wakeups);
        if self.list() == Some(List::Wakeups) {
            self.refilter(cx);
        } else {
            cx.notify();
        }
    }

    /// Takes the automations as they are now, keeping the highlighted one.
    pub fn set_automations(&mut self, automations: Vec<AutomationItem>, cx: &mut Context<Self>) {
        if self.automations == automations {
            return;
        }
        let chosen = |this: &Self| match &this.listing {
            Some((List::Automations, listed)) => {
                Some(this.automations.get(*listed.get(this.selected)?)?.id)
            }
            _ => None,
        };
        let before = chosen(self);
        self.automations = automations;
        if self.list() != Some(List::Automations) {
            return;
        }
        self.refilter(cx);
        if let Some((_, listed)) = &self.listing {
            let same = |i: &usize| Some(self.automations[*i].id) == before;
            self.selected = listed.iter().position(same).unwrap_or(0);
            self.scroll_to_selected();
        }
    }

    /// Runs the highlighted automation, unless something keeps it from
    /// that, which the line under the list says.
    fn run_listed(&mut self, cx: &mut Context<Self>) {
        if let Some((List::Automations, listed)) = &self.listing
            && let Some(at) = listed.get(self.selected)
            && let automation = &self.automations[*at]
            && automation.held_back.is_none()
        {
            let how = AutomationChoice {
                run: true,
                key: Some("enter"),
                from_commands: !self.straight,
            };
            cx.emit(PaletteEvent::Automation(automation.clone(), how));
        }
    }

    /// Takes the kinds of devices, and what to say without any, keeping
    /// what is highlighted.
    pub fn set_devices(&mut self, devices: (Vec<Kind>, SharedString), cx: &mut Context<Self>) {
        if self.devices == devices {
            return;
        }
        let chosen = |this: &Self| {
            let (list, listed) = this.listing.as_ref()?;
            let at = *listed
                .get(this.selected)
                .filter(|_| *list == List::Devices)?;
            this.devices
                .0
                .get(at)
                .map(|k| (k.model.clone(), k.system.clone()))
        };
        let before = chosen(self);
        self.devices = devices;
        if self.list() != Some(List::Devices) {
            return;
        }
        self.refilter(cx);
        if let Some((_, listed)) = &self.listing {
            let same = |i: &usize| {
                let k = &self.devices.0[*i];
                before
                    .as_ref()
                    .is_some_and(|(m, s)| (m, s) == (&k.model, &k.system))
            };
            self.selected = listed.iter().position(same).unwrap_or(0);
            self.scroll_to_selected();
        }
    }

    /// Opens on `list`, as its command run by its key does: Esc closes
    /// it.
    pub fn open_on(&mut self, list: List, cx: &mut Context<Self>) {
        self.straight = true;
        self.show(Some(list), cx);
    }

    /// Lists `list`, or the commands again, with nothing typed.
    pub fn show(&mut self, list: Option<List>, cx: &mut Context<Self>) {
        self.listing = list.map(|l| (l, Vec::new()));
        self.refused = None;
        self.query.update(cx, |q, cx| q.set_text("", cx));
        self.refilter(cx);
    }

    /// The list shown, if not the commands.
    fn list(&self) -> Option<List> {
        self.listing.as_ref().map(|(l, _)| *l)
    }

    /// Opens or copies the port, or stops the job, at `at` of those
    /// listed.
    fn choose_listed(&mut self, at: usize, key: Option<&'static str>, cx: &mut Context<Self>) {
        let Some((list, i)) =
            (self.listing.as_ref()).and_then(|(l, at_)| Some((*l, *at_.get(at)?)))
        else {
            return;
        };
        let from_commands = !self.straight;
        cx.emit(match list {
            List::Ports => PaletteEvent::Port(self.ports[i].clone(), key, from_commands),
            List::Jobs => PaletteEvent::Stop(self.jobs[i].clone(), key, from_commands),
            List::Watches => PaletteEvent::Watch(self.watch_items()[i].clone(), key, from_commands),
            List::Wakeups => {
                let wakeup = fetched(&self.wakeups)[i].clone();
                PaletteEvent::Wakeup(wakeup, key, from_commands)
            }
            List::Automations => {
                let how = AutomationChoice {
                    run: false,
                    key,
                    from_commands,
                };
                PaletteEvent::Automation(self.automations[i].clone(), how)
            }
            List::Devices => PaletteEvent::Device(self.devices.0[i].clone(), key, from_commands),
        });
    }

    /// Opens the highlighted port in the system browser.
    fn choose_port_outside(&mut self, key: Option<&'static str>, cx: &mut Context<Self>) {
        if let Some((List::Ports, listed)) = &self.listing
            && let Some(at) = listed.get(self.selected)
        {
            let port = self.ports[*at].clone();
            cx.emit(PaletteEvent::PortOutside(port, key, !self.straight));
        }
    }

    fn scroll_to_selected(&self) {
        self.scroll.scroll_to_item(self.selected);
    }

    /// Moves to the next or previous item, wrapping, over a disabled one
    /// as over any other: its row says why it can't run.
    fn step(&mut self, by: isize, cx: &mut Context<Self>) {
        if let Some((_, listed)) = &self.listing {
            if !listed.is_empty() {
                let n = listed.len() as isize;
                self.selected = (self.selected as isize + by).rem_euclid(n) as usize;
                self.scroll_to_selected();
                cx.notify();
            }
            return;
        }
        let at: Vec<usize> = (0..self.lines.len())
            .filter(|i| matches!(self.lines[*i], Line::Item { .. }))
            .collect();
        let Some(now) = at.iter().position(|i| *i == self.selected) else {
            return;
        };
        let n = at.len() as isize;
        self.selected = at[(now as isize + by).rem_euclid(n) as usize];
        self.scroll_to_selected();
        cx.notify();
    }

    /// Runs the item at line `at`, or marks it if it can't run.
    fn choose(&mut self, at: usize, key: Option<&'static str>, cx: &mut Context<Self>) {
        let Some(Line::Item { item, .. }) = self.lines.get(at) else {
            return;
        };
        let item = self.items[*item].clone();
        if item.blocked.is_some() {
            self.refused = Some(at);
            self.refusal = Some(cx.spawn(async move |this, cx| {
                cx.background_executor().timer(REFUSED).await;
                let _ = this.update(cx, |this, cx| {
                    this.refused = None;
                    cx.notify();
                });
            }));
            cx.notify();
            return;
        }
        match item.run {
            Run::Cmd(Cmd::OpenPort) => return self.show(Some(List::Ports), cx),
            Run::Cmd(Cmd::StopProcess) => return self.show(Some(List::Jobs), cx),
            Run::Cmd(Cmd::ChooseDevice) => return self.show(Some(List::Devices), cx),
            Run::Watches => return self.show(Some(List::Watches), cx),
            Run::Wakeups => return self.show(Some(List::Wakeups), cx),
            Run::Automations => return self.show(Some(List::Automations), cx),
            _ => {}
        }
        cx.emit(PaletteEvent::Chose(item, key));
    }

    fn cap(&self, bound: &Bound) -> impl IntoElement + use<> {
        let mine = bound.line.is_some();
        let label = SharedString::from(display_key(&bound.key));
        div()
            .flex()
            .items_center()
            .gap(style::r(4.))
            .when(!bound.direct, |d| {
                d.child(
                    div()
                        .text_color(style::faint())
                        .child(self.prefix.clone())
                        .beside(style::ty::CAPTION, style::ty::UI),
                )
            })
            .child(keycap(label, mine))
    }

    fn row(
        &self,
        at: usize,
        item: &Item,
        highlight: &[(usize, usize)],
        group: bool,
        cx: &Context<Self>,
    ) -> impl IntoElement + use<> {
        let selected = at == self.selected;
        let dimmed = item.blocked.is_some();
        let mut parts = Vec::new();
        let mut from = 0;
        for (start, len) in highlight {
            let end = (start + len).min(item.title.len());
            if *start < from
                || !item.title.is_char_boundary(*start)
                || !item.title.is_char_boundary(end)
            {
                continue;
            }
            parts.push((&item.title[from..*start], false));
            parts.push((&item.title[*start..end], true));
            from = end;
        }
        parts.push((&item.title[from..], false));
        let title = div()
            .flex_1()
            .min_w_0()
            .flex()
            .overflow_hidden()
            .whitespace_nowrap()
            .ty(style::ty::UI)
            .text_color(if dimmed {
                style::faint()
            } else {
                style::text()
            })
            .children(
                parts
                    .into_iter()
                    .filter(|(t, _)| !t.is_empty())
                    .map(|(text, bold)| {
                        div()
                            .when(bold, |d| {
                                d.font_weight(FontWeight::SEMIBOLD)
                                    .text_color(style::accent())
                            })
                            .child(SharedString::from(text.to_owned()))
                    }),
            );
        let paused = match self.paused_watches() {
            0 => None,
            n if item.run == Run::Watches => Some(format!("{n} paused")),
            _ => None,
        };
        let end = match &item.blocked {
            _ if item.run == Run::Watches => div()
                .flex_none()
                .debug_selector(|| "palette-watches-paused".to_owned())
                .text_color(style::faint())
                .children(paused)
                .beside(style::ty::CAPTION, style::ty::UI)
                .into_any_element(),
            Some(why) => div()
                .overflow_hidden()
                .whitespace_nowrap()
                .text_color(style::faint())
                .child(why.clone())
                .beside(style::ty::CAPTION, style::ty::UI)
                .into_any_element(),
            None if item.keys.is_empty() => div()
                .flex_none()
                .text_color(style::faint())
                .child("no key")
                .beside(style::ty::CAPTION, style::ty::UI)
                .into_any_element(),
            None => div()
                .flex_none()
                .flex()
                .items_center()
                .gap(style::r(8.))
                .children(item.keys.iter().take(2).map(|k| self.cap(k)))
                .into_any_element(),
        };
        let tip = key_tip(item, &self.prefix, &self.file);
        let end = div()
            .id(("palette-keys", at))
            .flex_none()
            .max_w(gpui::relative(0.52))
            .overflow_hidden()
            .child(end)
            .tooltip(move |_, cx| crate::tooltip::text(tip.clone(), cx));
        div()
            .id(("palette-row", at))
            .flex_none()
            .h(style::r(ROW))
            .px(style::r(10.))
            .flex()
            .items_center()
            .gap(style::r(10.))
            .rounded(style::radius::R7)
            .cursor_pointer()
            .when(selected, |d| d.bg(style::sel()))
            .when(!selected, |d| d.tinted_with(style::hover(), style::sel()))
            .when(self.refused == Some(at), |d| {
                d.border_1().border_color(style::wait())
            })
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, _, _, cx| {
                    cx.stop_propagation();
                    this.selected = at;
                    this.choose(at, None, cx);
                }),
            )
            .child(title)
            .when(group && !dimmed, |d| {
                d.child(
                    div()
                        .flex_none()
                        .text_color(style::faint())
                        .child(item.group.label())
                        .beside(style::ty::CAPTION, style::ty::UI),
                )
            })
            .child(end)
    }

    /// A port's row: `:PORT`, the command listening, and whose it is.
    fn port_row(&self, at: usize, port: &PortItem, cx: &Context<Self>) -> impl IntoElement + use<> {
        let selected = at == self.selected;
        div()
            .id(("palette-port", at))
            .flex_none()
            .h(style::r(32.))
            .px(style::r(10.))
            .flex()
            .items_center()
            .gap(style::r(10.))
            .rounded(style::radius::R7)
            .cursor_pointer()
            .when(selected, |d| d.bg(style::sel()))
            .when(!selected, |d| d.tinted_with(style::hover(), style::sel()))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, event: &gpui::MouseDownEvent, _, cx| {
                    cx.stop_propagation();
                    this.selected = at;
                    match event.modifiers.shift {
                        true => this.choose_port_outside(None, cx),
                        false => this.choose_listed(at, None, cx),
                    }
                }),
            )
            .child(
                div()
                    .flex_none()
                    .w(style::r(56.))
                    .ty(style::ty::UI.mono())
                    .text_color(if port.target.is_web() {
                        style::accent()
                    } else {
                        style::text()
                    })
                    .child(SharedString::from(format!(
                        ":{}",
                        port.target.listener.port
                    ))),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .text_color(style::text2())
                    .child(SharedString::from(port.command.clone()))
                    .beside(style::ty::CAPTION.mono(), style::ty::UI.mono()),
            )
            .child(
                div()
                    .flex_none()
                    .max_w(gpui::relative(0.4))
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .text_color(style::faint())
                    .child(SharedString::from(port.owner.clone()))
                    .beside(style::ty::CAPTION, style::ty::UI.mono()),
            )
    }

    /// A job's row: "Stop" and its command, its CPU and memory, and
    /// under them where it runs.
    fn job_row(&self, at: usize, job: &JobItem, cx: &Context<Self>) -> impl IntoElement + use<> {
        let selected = at == self.selected;
        div()
            .id(("palette-job", at))
            .flex_none()
            .py(style::r(5.))
            .px(style::r(10.))
            .flex()
            .flex_col()
            .gap(style::r(1.))
            .rounded(style::radius::R7)
            .cursor_pointer()
            .when(selected, |d| d.bg(style::sel()))
            .when(!selected, |d| d.tinted_with(style::hover(), style::sel()))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, _, _, cx| {
                    cx.stop_propagation();
                    this.selected = at;
                    this.choose_listed(at, None, cx);
                }),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(style::r(10.))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .ty(style::ty::UI)
                            .text_color(style::text())
                            .child(SharedString::from(format!("Stop {}", job.command))),
                    )
                    .child(
                        div()
                            .flex_none()
                            .text_color(if job.runaway {
                                style::fail()
                            } else {
                                style::muted()
                            })
                            .child(SharedString::from(job.figures.clone()))
                            .beside(style::ty::CAPTION.mono(), style::ty::UI),
                    ),
            )
            .child(
                div()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .ty(style::ty::CAPTION)
                    .text_color(style::faint())
                    .child(SharedString::from(job.place.clone())),
            )
    }

    /// A watch's row: its title and how it is doing, and under them the
    /// chat it checks for.
    fn watch_row(
        &self,
        at: usize,
        watch: &WatchItem,
        cx: &Context<Self>,
    ) -> impl IntoElement + use<> {
        let row = ChatItemRow {
            id: format!("palette-watch-{}", watch.watch.0),
            title: &watch.title,
            status: &watch.status,
            detail: &watch.detail,
            warns: watch.warns,
            parent: &watch.parent,
        };
        self.chat_item_row(at, row, cx)
    }

    /// A wake-up's row: its name or prompt and when it comes, and under them
    /// the chat it wakes.
    fn wakeup_row(
        &self,
        at: usize,
        wakeup: &WakeupItem,
        cx: &Context<Self>,
    ) -> impl IntoElement + use<> {
        let row = ChatItemRow {
            id: format!("palette-wake-up-{}", wakeup.id),
            title: &wakeup.title,
            status: &wakeup.state,
            detail: &wakeup.state,
            warns: false,
            parent: &wakeup.parent,
        };
        self.chat_item_row(at, row, cx)
    }

    fn chat_item_row(
        &self,
        at: usize,
        row: ChatItemRow<'_>,
        cx: &Context<Self>,
    ) -> impl IntoElement + use<> {
        let selected = at == self.selected;
        let selector = row.id;
        div()
            .id(("palette-chat-item", at))
            .debug_selector(move || selector.clone())
            .flex_none()
            .py(style::r(5.))
            .px(style::r(10.))
            .flex()
            .flex_col()
            .gap(style::r(1.))
            .rounded(style::radius::R7)
            .cursor_pointer()
            .when(selected, |d| d.bg(style::sel()))
            .when(!selected, |d| d.tinted_with(style::hover(), style::sel()))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, _, _, cx| {
                    cx.stop_propagation();
                    this.selected = at;
                    this.choose_listed(at, None, cx);
                }),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(style::r(10.))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .ty(style::ty::UI)
                            .text_color(style::text())
                            .child(SharedString::from(row.title.to_owned())),
                    )
                    .child({
                        let detail = SharedString::from(row.detail.to_owned());
                        div()
                            .id(("palette-chat-item-status", at))
                            .flex_none()
                            .max_w(gpui::relative(0.5))
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .text_color(if row.warns {
                                style::wait()
                            } else {
                                style::muted()
                            })
                            .child(SharedString::from(row.status.to_owned()))
                            .tooltip(move |_, cx| crate::tooltip::text(detail.clone(), cx))
                            .beside(style::ty::CAPTION, style::ty::UI)
                    }),
            )
            .child(
                div()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .ty(style::ty::CAPTION)
                    .text_color(style::faint())
                    .child(SharedString::from(row.parent.to_owned())),
            )
    }

    /// An automation's row: its name and schedule, and its next run.
    fn automation_row(
        &self,
        at: usize,
        automation: &AutomationItem,
        cx: &Context<Self>,
    ) -> impl IntoElement + use<> {
        let selected = at == self.selected;
        div()
            .id(("palette-automation", at))
            .debug_selector(move || format!("palette-automation-{at}"))
            .flex_none()
            .h(style::r(32.))
            .px(style::r(10.))
            .flex()
            .items_center()
            .gap(style::r(8.))
            .rounded(style::radius::R7)
            .cursor_pointer()
            .whitespace_nowrap()
            .when(selected, |d| d.bg(style::sel()))
            .when(!selected, |d| d.tinted_with(style::hover(), style::sel()))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, _, _, cx| {
                    cx.stop_propagation();
                    this.selected = at;
                    this.choose_listed(at, None, cx);
                }),
            )
            .child(
                div()
                    .min_w_0()
                    .truncate()
                    .ty(style::ty::UI)
                    .text_color(style::text())
                    .child(SharedString::from(automation.name.clone())),
            )
            .child(
                div()
                    .flex_none()
                    .ty(style::ty::CAPTION)
                    .text_color(style::muted())
                    .child(SharedString::from(automation.schedule.clone())),
            )
            .children(automation.machine.clone().map(|name| {
                div()
                    .min_w_0()
                    .flex()
                    .items_center()
                    .gap(style::space::S4)
                    .ty(style::ty::CAPTION)
                    .text_color(style::faint())
                    .child(icon(Icon::Server, style::icon::I11).text_color(style::faint()))
                    .child(div().min_w_0().truncate().child(SharedString::from(name)))
            }))
            .child(div().flex_1())
            .child(
                div()
                    .flex_none()
                    .max_w(gpui::relative(0.5))
                    .truncate()
                    .ty(style::ty::CAPTION)
                    .text_color(style::faint())
                    .child(SharedString::from(automation.next.clone())),
            )
    }

    /// A kind's row: its model and system, and what tells it from the
    /// others.
    fn device_row(&self, at: usize, kind: &Kind, cx: &Context<Self>) -> impl IntoElement + use<> {
        let selected = at == self.selected;
        div()
            .id(("palette-device", at))
            .debug_selector(move || format!("palette-device-{at}"))
            .flex_none()
            .h(style::r(32.))
            .px(style::r(10.))
            .flex()
            .items_center()
            .gap(style::r(8.))
            .rounded(style::radius::R7)
            .cursor_pointer()
            .whitespace_nowrap()
            .when(selected, |d| d.bg(style::sel()))
            .when(!selected, |d| d.tinted_with(style::hover(), style::sel()))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, _, _, cx| {
                    cx.stop_propagation();
                    this.selected = at;
                    this.choose_listed(at, None, cx);
                }),
            )
            .child(
                div()
                    .min_w_0()
                    .truncate()
                    .ty(style::ty::UI)
                    .text_color(style::text())
                    .child(SharedString::from(kind.model.clone())),
            )
            .child(
                div()
                    .flex_none()
                    .ty(style::ty::CAPTION)
                    .text_color(style::muted())
                    .child(SharedString::from(device_system_label(kind))),
            )
            .child(div().flex_1())
            .child(
                div()
                    .flex_none()
                    .max_w(gpui::relative(0.5))
                    .truncate()
                    .ty(style::ty::CAPTION)
                    .text_color(style::faint())
                    .child(SharedString::from(kind.note.clone())),
            )
    }

    /// What Enter does to the highlighted row.
    fn enter_does(&self) -> &'static str {
        let Some((list, listed)) = &self.listing else {
            return "run";
        };
        match (list, listed.get(self.selected).copied()) {
            (List::Jobs, _) => "stop",
            (List::Watches | List::Wakeups | List::Automations | List::Devices, _) => "open",
            (List::Ports, Some(i)) if !self.ports[i].target.can_open() => "copy",
            (List::Ports, _) => "open",
        }
    }

    /// Whether the highlighted row is a port that opens beside a chat.
    fn opens_beside(&self) -> bool {
        matches!(&self.listing, Some((List::Ports, listed))
            if listed.get(self.selected).is_some_and(|i| self.ports[*i].beside.is_some()))
    }

    /// The line under a list: what choosing the highlighted row does.
    fn listed_details(&self) -> gpui::Div {
        let Some((list, i)) =
            (self.listing.as_ref()).and_then(|(l, listed)| Some((*l, *listed.get(self.selected)?)))
        else {
            return div();
        };
        let text = match list {
            List::Ports => {
                let port = &self.ports[i];
                match (port.target.can_open(), &port.place) {
                    (true, place) => match (&port.beside, place) {
                        (Some(name), None) => format!(
                            "Opens {} in Chasm's browser beside {name}",
                            port.target.raw_host()
                        ),
                        (Some(name), Some(place)) => {
                            format!("Opens {place} in Chasm's browser beside {name}")
                        }
                        (None, None) => format!("Opens {}", port.target.external_url()),
                        (None, Some(place)) => format!("Opens {place}"),
                    },
                    (false, None) => {
                        format!("Copies {} · not a web page", port.target.raw_host())
                    }
                    (false, Some(place)) => {
                        format!("Copies its address on this machine · {place} · not a web page")
                    }
                }
            }
            List::Jobs => format!("Stops {} and what it started", self.jobs[i].command),
            List::Watches => {
                let watch = &self.watch_items()[i];
                match watch.paused {
                    true => format!("{} · Opens {}", watch.detail, watch.parent),
                    false => format!("Opens {}", watch.parent),
                }
            }
            List::Wakeups => format!("Opens {}", fetched(&self.wakeups)[i].parent),
            List::Automations => match &self.automations[i].held_back {
                Some(why) => format!("Can't be run now: {}", chasm_protocol::lower_first(why)),
                None => self.automations[i].place.clone(),
            },
            List::Devices => {
                let kind = &self.devices.0[i];
                match &kind.replaces {
                    Some(old) => format!(
                        "Deletes this worktree's {} with its apps and data. Asks first.",
                        old.model
                    ),
                    None if kind.ready => format!("Opens {} for this worktree", kind.model),
                    None => format!(
                        "Prepares {} first, which takes a minute or more. After that it opens in seconds.",
                        kind.model
                    ),
                }
            }
        };
        div().min_w_0().truncate().child(SharedString::from(text))
    }
}

/// What hovering a command's keys says: its name under `keys` (`keys.direct`
/// when `prefix` is empty) in the config file `file`, every key that runs it, and the built-in keys the
/// file took from it, with the lines that did.
fn key_tip(item: &Item, prefix: &str, file: &str) -> String {
    if item.run == Run::ToggleBanners {
        return "Notification banners for this channel".into();
    }
    if item.run == Run::DeviceSettings {
        return "Settings, at the devices".into();
    }
    if item.run == Run::Watches {
        return "The watches that check for this profile's chats".into();
    }
    if item.run == Run::Wakeups {
        return "The wake-ups set in this profile's chats".into();
    }
    if matches!(item.run, Run::Automations | Run::Automation(..)) {
        return "Prompts that agents run on a schedule".into();
    }
    let key = |key: &str, direct: bool| match direct {
        true => display_key(key),
        false => format!("{prefix} {}", display_key(key)),
    };
    // Without a prefix every key is a direct one.
    let table = if prefix.is_empty() {
        "keys.direct"
    } else {
        "keys"
    };
    let mut lines = vec![format!("{} under {table} in {file}", item.name)];
    for bound in &item.keys {
        let shown = key(&bound.key, bound.direct);
        lines.push(match bound.line {
            Some(line) => format!("{shown}, set at {file}:{line}"),
            None => shown,
        });
    }
    for lost in &item.lost {
        let shown = key(&lost.key, lost.direct);
        let at = format!("{file}:{}", lost.line);
        lines.push(match (&lost.now, &lost.by) {
            (None, _) => format!("{shown} unbound at {at}"),
            (Some(now), None) => format!("{shown} runs {now} at {at}"),
            (Some(now), Some(by)) => {
                format!(
                    "{shown} gave way to {}, which runs {now}, at {at}",
                    key(by, lost.direct)
                )
            }
        });
    }
    lines.join("\n")
}

/// A section's name over its rows.
fn list_header(name: &'static str) -> gpui::Div {
    div()
        .flex_none()
        .px(style::r(10.))
        .pt(style::r(8.))
        .pb(style::r(3.))
        .ty(style::ty::CAPTION)
        .font_weight(FontWeight::MEDIUM)
        .text_color(style::muted())
        .child(name)
}

/// A key's cap, outlined in the accent when the config file set it.
fn keycap(label: SharedString, mine: bool) -> impl IntoElement {
    div()
        .min_w(style::r(18.))
        .h(style::r(18.))
        .px(style::r(5.))
        .flex()
        .items_center()
        .justify_center()
        .rounded(style::radius::R4)
        .border_1()
        .border_color(if mine { style::accent() } else { style::edge() })
        .bg(style::panel2())
        .ty(style::ty::MICRO)
        .font_weight(FontWeight::MEDIUM)
        .text_color(if mine { style::text() } else { style::muted() })
        .child(label)
}

impl Palette {
    /// The commands under their headers, each built only while in view.
    fn command_rows(&self, cx: &Context<Self>) -> Vec<gpui::AnyElement> {
        self.lines
            .iter()
            .enumerate()
            .map(|(at, line)| match line {
                Line::Header(name) => list_header(name).into_any_element(),
                Line::Item { .. } => {
                    let this = cx.entity();
                    in_view(style::r(ROW), move |_, cx| {
                        div().children(this.update(cx, |this, cx| this.command_row(at, cx)))
                    })
                    .into_any_element()
                }
            })
            .collect()
    }

    fn command_row(&self, at: usize, cx: &Context<Self>) -> Option<impl IntoElement + use<>> {
        let Some(Line::Item {
            item,
            highlight,
            group,
        }) = self.lines.get(at)
        else {
            return None;
        };
        Some(self.row(at, self.items.get(*item)?, highlight, *group, cx))
    }
}

impl Render for Palette {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let list = self.list();
        let rows: Vec<gpui::AnyElement> = match &self.listing {
            Some((List::Ports, listed)) => (listed.iter().enumerate())
                .map(|(at, i)| self.port_row(at, &self.ports[*i], cx).into_any_element())
                .collect(),
            Some((List::Jobs, listed)) => (listed.iter().enumerate())
                .map(|(at, i)| self.job_row(at, &self.jobs[*i], cx).into_any_element())
                .collect(),
            Some((List::Watches, listed)) => (listed.iter().enumerate())
                .map(|(at, i)| (self.watch_row(at, &self.watch_items()[*i], cx)).into_any_element())
                .collect(),
            Some((List::Wakeups, listed)) => (listed.iter().enumerate())
                .map(|(at, i)| {
                    let wakeup = &fetched(&self.wakeups)[*i];
                    self.wakeup_row(at, wakeup, cx).into_any_element()
                })
                .collect(),
            Some((List::Automations, listed)) => (listed.iter().enumerate())
                .map(|(at, i)| {
                    (self.automation_row(at, &self.automations[*i], cx)).into_any_element()
                })
                .collect(),
            Some((List::Devices, listed)) => (listed.iter().enumerate())
                .map(|(at, i)| (self.device_row(at, &self.devices.0[*i], cx)).into_any_element())
                .collect(),
            None => self.command_rows(cx),
        };
        let none = rows.is_empty();
        let max_h = chooser::list_max_h(window);
        let placeholder = match list {
            Some(List::Ports) => "Open a port",
            Some(List::Jobs) => "Stop a process",
            Some(List::Watches) => "Open a watch's chat",
            Some(List::Wakeups) => "Open a wake-up's chat",
            Some(List::Automations) => "Open an automation",
            Some(List::Devices) => "Open a device",
            None => "Run a command",
        };
        self.query
            .update(cx, |e, _| e.sync_placeholder(placeholder));
        let query_field = self.query.clone().into_any_element();
        crate::sheet::modal_shell(
            crate::sheet::ModalShell {
                backdrop_id: "palette-backdrop".into(),
                panel_id: "palette".into(),
                key_context: chooser::KEY_CONTEXT,
                focus: &self.focus,
                width: style::r(620.),
                align: crate::sheet::ModalAlign::Top(0.13),
                clip: true,
                stop_panel_click: true,
                in_place: false,
            },
            window,
            |panel| {
                panel
                    .child(crate::sheet::picker_header(
                        match list {
                            Some(List::Devices) => Icon::Device,
                            Some(List::Automations) => Icon::Automation,
                            _ => Icon::Terminal,
                        },
                        query_field,
                        None,
                    ))
                    .child(
                        div()
                            .id("palette-list")
                            .track_scroll(&self.scroll)
                            .max_h(max_h)
                            .overflow_y_scroll()
                            .p(style::r(6.))
                            .flex()
                            .flex_col()
                            .gap(style::r(2.))
                            .border_t_1()
                            .border_color(style::border())
                            .when(none, |d| {
                                d.child(
                                    div()
                                        .debug_selector(|| "palette-empty".to_owned())
                                        .px(style::r(14.))
                                        .py(style::r(18.))
                                        .ty(style::ty::LABEL)
                                        .text_color(style::faint())
                                        .child(match list {
                                            Some(List::Devices) if self.devices.0.is_empty() => {
                                                self.devices.1.clone()
                                            }
                                            _ => SharedString::from(match list {
                                                Some(List::Ports) if self.ports.is_empty() => {
                                                    "Nothing listens on a port."
                                                }
                                                Some(List::Ports) => "No port matches.",
                                                Some(List::Jobs) if self.jobs.is_empty() => {
                                                    "Nothing Chasm can stop is running."
                                                }
                                                Some(List::Jobs) => "No process matches.",
                                                Some(List::Watches) => match &self.watches {
                                                    None => "Loading watches…",
                                                    Some(Err(_)) => "Couldn't load the watches.",
                                                    Some(Ok(w)) if w.is_empty() => {
                                                        "No watch checks for this profile's chats."
                                                    }
                                                    Some(Ok(_)) => "No watch matches.",
                                                },
                                                Some(List::Wakeups) => match &self.wakeups {
                                                    None => "Loading wake-ups…",
                                                    Some(Err(_)) => "Couldn't load the wake-ups.",
                                                    Some(Ok(w)) if w.is_empty() => {
                                                        "No wake-up is set in this profile's chats."
                                                    }
                                                    Some(Ok(_)) => "No wake-up matches.",
                                                },
                                                Some(List::Automations)
                                                    if self.automations.is_empty() =>
                                                {
                                                    NO_AUTOMATIONS
                                                }
                                                Some(List::Automations) => "No automation matches.",
                                                Some(List::Devices) => "No device matches.",
                                                None => "No matching command.",
                                            }),
                                        }),
                                )
                            })
                            .children(rows)
                            .child(chasm_ui::scroll_edges::scroll_edges(
                                "palette-edges",
                                &self.scroll,
                            )),
                    )
                    .when(list.is_some(), |d| {
                        d.child(
                            div()
                                .flex_none()
                                .min_h(style::r(30.))
                                .px(style::r(16.))
                                .py(style::r(6.))
                                .border_t_1()
                                .border_color(style::border())
                                .ty(style::ty::CAPTION)
                                .text_color(style::muted())
                                .child(self.listed_details()),
                        )
                    })
                    .child(
                        crate::sheet::picker_footer()
                            .child(chooser::key_hint(&["↑", "↓"], "choose"))
                            .child(chooser::key_hint(&["↵"], self.enter_does()))
                            .when(list == Some(List::Automations) && !none, |d| {
                                let keys = chasm_editor::by_platform!(&["⌘↵"], &["Ctrl+↵"]);
                                d.child(chooser::key_hint(keys, "run now"))
                            })
                            .when(self.opens_beside(), |d| {
                                let keys = chasm_editor::by_platform!(&["⇧↵"], &["Shift+↵"]);
                                d.child(chooser::key_hint(keys, "open in the system browser"))
                            })
                            .child(div().flex_1())
                            .child(chooser::key_hint(
                                &["esc"],
                                if list.is_some() && !self.straight {
                                    "back"
                                } else {
                                    "close"
                                },
                            )),
                    )
                    .into_any_element()
            },
        )
        .on_action(cx.listener(|this, _: &Next, _, cx| this.step(1, cx)))
        .on_action(cx.listener(|this, _: &Previous, _, cx| this.step(-1, cx)))
        .on_action(cx.listener(|this, _: &Confirm, _, cx| {
            if this.listing.is_some() {
                this.choose_listed(this.selected, Some("enter"), cx)
            } else {
                this.choose(this.selected, Some("enter"), cx)
            }
        }))
        .on_action(cx.listener(|this, _: &ConfirmOther, _, cx| this.run_listed(cx)))
        .on_action(cx.listener(|this, _: &ConfirmOutside, _, cx| {
            this.choose_port_outside(Some("enter"), cx)
        }))
        .on_action(cx.listener(|this, _: &Dismiss, _, cx| {
            if this.listing.is_some() && !this.straight {
                this.show(None, cx)
            } else {
                cx.emit(PaletteEvent::Dismissed(Some("escape")))
            }
        }))
        .on_action(cx.listener(|_, _: &Complete, _, _| {}))
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(|_, _, _, cx| cx.emit(PaletteEvent::Dismissed(None))),
        )
    }
}

#[cfg(test)]
mod tests {
    use chasm_config::COMMAND_NAMES;
    use chasm_protocol::Interaction;

    use super::*;

    fn listed(blocked: impl Fn(&Run) -> Option<SharedString>) -> Vec<Item> {
        items(
            &Keymap::default(),
            &["files".to_owned()],
            &State::default(),
            blocked,
        )
    }

    fn names(items: &[Item], lines: &[Line]) -> Vec<String> {
        lines
            .iter()
            .map(|l| match l {
                Line::Header(h) => format!("# {h}"),
                Line::Item { item, .. } => items[*item].name.clone(),
            })
            .collect()
    }

    fn never(_: &Run) -> Option<SharedString> {
        None
    }

    #[test]
    fn every_command_is_listed_unless_left_out() {
        let items = listed(never);
        for name in COMMAND_NAMES {
            let out = unlisted(name);
            assert_eq!(
                items.iter().any(|i| i.name == *name),
                !out,
                "{name} is {}listed",
                if out { "" } else { "not " }
            );
        }
        for spec in SPECS {
            assert!(COMMAND_NAMES.contains(&spec.name), "{}", spec.name);
        }
        assert!(items.iter().any(|i| i.name == "popup files"));
        for (name, _) in UNLISTED {
            let numbered = name.ends_with("-N");
            assert!(numbered || COMMAND_NAMES.contains(name), "{name}");
        }
    }

    #[test]
    fn watches_are_found_by_title_chat_and_status() {
        let watch = |title: &str, parent: &str, status: &str| WatchItem {
            session: "00000000000000000000000001".parse().unwrap(),
            watch: chasm_protocol::WatchId(title.into()),
            title: title.into(),
            parent: parent.into(),
            status: status.into(),
            detail: status.into(),
            paused: false,
            warns: false,
        };
        let watches = [
            watch("Crash reports", "Bug triage", "Active · every 15 minutes"),
            watch("Releases", "Chasm", "Paused: a source is blocked (sign in)"),
        ];
        assert_eq!(watch_lines(&watches, ""), [0, 1]);
        assert_eq!(watch_lines(&watches, "crash"), [0]);
        assert_eq!(watch_lines(&watches, "triage"), [0]);
        assert_eq!(watch_lines(&watches, "paused"), [1]);
    }

    #[gpui::test]
    fn refreshing_keeps_the_filtered_selection_and_editor(cx: &mut gpui::TestAppContext) {
        cx.update(chasm_ui::theme::init);
        cx.update(chasm_editor::init);
        let keymap = Keymap::default();
        let origin = Origin {
            terminal: true,
            script: Err("offline"),
        };
        let (palette, mut cx) = cx.add_window_view(|window, cx| {
            Palette::new(
                (origin, listed(never)),
                (vec![], vec![]),
                vec![],
                &keymap,
                "config.yaml",
                window,
                cx,
            )
        });
        let cx = &mut cx;
        palette.update_in(cx, |p, window, cx| {
            p.query.update(cx, |q, cx| q.set_text("window", cx));
            p.refilter(cx);
            p.step(1, cx);
            let name = names(&p.items, &p.lines)[p.selected].clone();
            let editor = p.query.clone();
            let mut items = listed(never);
            items.reverse();
            p.refresh(items, &keymap, cx);
            assert_eq!(names(&p.items, &p.lines)[p.selected], name);
            assert_eq!(p.query, editor);
            assert_eq!(editor.read(cx).text(), "window");
            assert!(editor.focus_handle(cx).is_focused(window));
            assert!(p.origin.terminal);
            p.show(Some(List::Ports), cx);
            p.refresh(vec![], &keymap, cx);
            p.refresh(vec![], &keymap, cx);
            assert_eq!(p.list(), Some(List::Ports));
        });
    }

    #[test]
    fn the_file_s_keys_show_with_their_lines_and_what_they_took() {
        let choose_key = chasm_editor::by_platform!("cmd-p", "ctrl-shift-space");
        let split_key = chasm_editor::by_platform!("cmd-d", "ctrl-shift-d");
        let parsed = chasm_config::parse(
            &"popups: { files: { command: x } }\nkeys:\n  prefix:\n    y: choose-window\n    w: none\n    g: popup files\n  direct:\n    cmd-e: toggle-changes\n    cmd-d: toggle-zoom\n".replace("cmd-d",split_key),
            "",
            std::path::Path::new("/"),
        );
        let config = parsed.config.unwrap();
        let interaction = Interaction {
            keys: config.keys,
            scripts: config.scripts,
            popups: config.popups,
            popup_sizes: config.popup_sizes,
            ..Default::default()
        };
        let keymap = Keymap::new(&interaction);
        let items = items(&keymap, &["files".to_owned()], &State::default(), never);
        let get = |name: &str| items.iter().find(|i| i.name == name).unwrap();
        let choose = get("choose-window");
        let keys: Vec<_> = choose.keys.iter().map(|k| (&*k.key, k.line)).collect();
        // ⌘P is the built-in key; the file's `y` comes after it.
        assert_eq!(keys, [(choose_key, None), ("y", Some(4))]);
        // The panel's own key counts as one.
        let shown = |name| display_key(&get(name).keys[0].key);
        assert_eq!(shown("next-comment"), "⇧N");
        assert_eq!(shown("open-comment"), "↵");
        assert_eq!(shown("leave-out-comment"), "X");
        assert_eq!(shown("choose-comment-chat"), "S");
        assert_eq!(
            shown("send-comments"),
            chasm_editor::by_platform!("⌘↵", "Ctrl+↵")
        );
        // `w` was taken away and unbound.
        assert_eq!(
            choose.lost,
            [Lost {
                key: "w".into(),
                direct: false,
                line: 5,
                now: None,
                by: None
            }]
        );
        // cmd-d went to another command.
        assert_eq!(
            get("split-right").lost,
            [Lost {
                key: split_key.into(),
                direct: true,
                line: 9,
                now: Some("toggle-zoom".into()),
                by: None
            }]
        );
        assert_eq!(get("popup files").keys[0].key, "g");
        assert_eq!(get("popup files").keys[0].line, Some(6));
        // Hovering the keys says the name and where the file set them.
        let tip = |name: &str| key_tip(get(name), "^F", "config.yaml");
        let (y, w) = (display_key("y"), display_key("w"));
        assert_eq!(
            tip("choose-window"),
            format!(
                "choose-window under keys in config.yaml\n{}\n^F {y}, set at config.yaml:4\n\
                 ^F {w} unbound at config.yaml:5",
                display_key(choose_key)
            )
        );
        assert!(
            tip("split-right").ends_with(&format!(
                "\n{} runs toggle-zoom at config.yaml:9",
                display_key(split_key)
            )),
            "{}",
            tip("split-right")
        );
    }

    #[test]
    fn a_query_matches_word_starts_only() {
        let items = listed(never);
        let found = |q: &str| -> Vec<String> {
            let list = lines(&items, q, &[]);
            names(&items, &list)
        };
        assert_eq!(found("project")[0], "open-project");
        assert_eq!(found("open project")[0], "open-project");
        assert_eq!(found("doctor")[0], "show-diagnostics");
        assert_eq!(found("spl ri")[0], "split-right");
        assert!(found("spl ri").contains(&"split-agent-right".to_owned()));
        // A keyword, a config name, and no subsequence fuzz.
        assert!(found("diff").contains(&"toggle-changes".to_owned()));
        assert_eq!(found("split-right")[0], "split-right");
        assert!(found("sr").is_empty());
        assert!(found("xyz").is_empty());
        // Every word has to match.
        assert!(found("split zzz").is_empty());
        // A title match beats a keyword one: "window" is in titles of
        // tab commands and in no keywords of the others.
        let first = &found("zoom")[0];
        assert_eq!(first, "toggle-zoom");
    }
}
