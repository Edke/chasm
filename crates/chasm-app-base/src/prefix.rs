//! The ⌃F prefix, like tmux's: ⌃F arms it and the next key runs one
//! command of the keymap and is never typed.
//!
//! While armed, focus is on the prefix's own element, which takes no text
//! input, so the next key reaches neither the focused terminal nor an
//! input method. A command runs as an action dispatched from the focus the
//! prefix was armed from, as if bound there. Escape, an unknown key, a
//! click, a focus change or the window going inactive disarm it.
//!
//! A key that starts sequences, as `a` does `a c`, keeps the prefix armed
//! for the key after it. One whose commands all repeat, as `r` resizing
//! with `h j k l` does, stays on for more until any other key; its
//! commands run from the prefix itself, which keeps focus.
//!
//! While armed, a [`strip`] takes the status bar's place, naming the
//! sequence's keys once its first is pressed. `?`, unless a binding takes
//! it, opens the [`card`] of every key and leaves the prefix armed
//! for the key that follows.

use chasm_protocol::layout::{Axis, Direction};
use std::collections::BTreeMap;

use gpui::{
    App, Div, FocusHandle, FontWeight, KeyBinding, Keystroke, Modifiers, NoAction, Pixels,
    ScrollHandle, SharedString, actions, div, prelude::*, px,
};

use crate::keymap::{Keymap, Leader, Step};
use crate::style;
use crate::style::Typed as _;

actions!(
    prefix,
    [
        /// Arms the prefix.
        ArmPrefix,
    ]
);

/// A window command: what a prefix key or a direct shortcut asks for.
/// What it acts on is resolved when it runs: the selected worktree, its
/// active tab and that tab's selected pane.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cmd {
    /// A new shell tab in this worktree.
    NewShellTab,
    /// A new shell tab in a worktree picked from a list.
    NewShellIn,
    /// Resume a project or start its first agent tab.
    OpenProject,
    /// A new agent tab in this worktree.
    NewAgentTab,
    /// A new agent tab in a worktree picked from a list.
    NewAgentIn,
    /// A new shell, or agent, beside the selected pane: right of it or
    /// below it.
    Split {
        agent: bool,
        axis: Axis,
    },
    /// The next or previous tab, wrapping.
    StepTab {
        forward: bool,
    },
    /// The tab with this number, from 1, if there is one.
    Tab(u8),
    /// The tab selected before this one.
    LastTab,
    /// Picks a tab or a worktree from every worktree's.
    ChooseWindow,
    RenameTab,
    CloseTab,
    /// Closes the selected pane, an agent's or a terminal's.
    ClosePane,
    /// Closes the selected pane if it shows a terminal.
    CloseTerminal,
    /// The next or previous sidebar line, as a click on it.
    StepLine {
        forward: bool,
    },
    /// The sidebar line with this number, from 1, as a click on it, if
    /// there is one.
    Line(u8),
    /// The pane next to the selected one that way; it doesn't wrap.
    Focus(Direction),
    /// Retrace visits to chats and terminals in this profile.
    Navigate {
        forward: bool,
    },
    /// The next or previous pane, wrapping.
    Cycle {
        forward: bool,
    },
    ToggleZoom,
    /// Swaps the selected pane's place with the next or previous pane's,
    /// wrapping; the selection goes with it.
    SwapCycle {
        forward: bool,
    },
    /// Swaps the selected pane's place with that of the pane next to it
    /// that way; the selection goes with it.
    Swap(Direction),
    /// Moves every pane of the tab one place on in cycle order.
    RotatePanes,
    /// Rearranges the tab's panes as the next preset layout, wrapping.
    NextLayout,
    /// Moves the nearest divider of that direction's axis that way.
    Resize(Direction),
    /// Shows the worktree's popup shell, or hides it.
    TogglePopup,
    /// Sends a literal ⌃F where the prefix was armed.
    SendPrefix,
    /// The next agent that needs the user, wrapping within the active profile.
    NextAttention,
    /// Searches every harness's past sessions, to continue one.
    Search,
    /// Picks a file of the selected worktree by name, to view it.
    OpenFile,
    /// Searches the text of the selected worktree's files.
    SearchFiles,
    /// Opens the selected worktree in the user's editor.
    OpenInEditor,
    /// Asks to remove the selected worktree, as its menu's "Remove
    /// worktree…" does.
    RemoveWorktree,
    /// Opens the sheet that cleans up every project's worktrees.
    CleanUpWorktrees,
    /// Sets git up in the selected folder project's folder, as its menu's
    /// "Set up git…" does.
    SetUpGit,
    /// Rebases the selected worktree's branch onto its base, as `chasm
    /// worktree rebase` does.
    RebaseWorktree,
    /// Merges the selected worktree's branch into its base, as `chasm
    /// worktree merge --rebase` does, then offers to remove the worktree.
    MergeWorktree,
    /// Fetches the remote branch the project's main checkout tracks and
    /// moves the checkout forward to it.
    UpdateMain,
    /// Asks to merge the selected worktree into its base and then remove
    /// it, in the remove sheet.
    MergeAndRemoveWorktree,
    /// Copies the selected worktree's branch name.
    CopyBranchName,
    /// Edits the shown session's name in its pane's header, as its menu's
    /// "Rename" does.
    RenameSession,
    /// Copies the shown session's link, `chasm://session/<id>`, as its menu's
    /// "Copy session link" does.
    CopySessionLink,
    /// Edits the active project's display name in the sidebar, as its
    /// menu's "Rename" does.
    RenameProject,
    /// Opens a chat asking an agent to set up the active project's
    /// worktrees, as its menu does.
    SetUpWorktrees,
    /// Mutes the active project's banners and sounds, or unmutes them, as
    /// its menu does.
    MuteProject,
    /// Copies what chasmd knows of the shown session for a bug report, as
    /// its menu's "Copy debug info" does.
    CopyDebugInfo,
    /// Copies the last shell command the agent wrote in a reply.
    CopyLastCommand,
    /// Scrolls the chat to the next or previous prompt.
    StepMessage {
        forward: bool,
    },
    /// Shows each step of the chat on a row of its own, or folds them again.
    ToggleSteps,
    /// Shows the side chat whose pane was closed last again, beside its
    /// parent, one of the selected agent's first.
    ReopenSideChat,
    /// Lists only the current project in the sidebar, or every project
    /// again.
    ToggleFocus,
    /// Shows the changes panel beside the tabs, or hides it.
    ToggleChanges,
    /// Hides the sidebar, giving its width to the main area, or shows it.
    ToggleSidebar,
    /// Opens the Processes popover for every worktree, or closes it.
    ShowProcesses,
    /// Lists the ports Chasm's processes listen on, to open or copy one.
    OpenPort,
    /// Lists the jobs, runaways first, to stop one.
    StopProcess,
    /// Lists the built-in themes, showing each as it is highlighted, to
    /// keep one.
    SelectTheme,
    /// Shows the next or previous built-in theme in the picker's order,
    /// wrapping, and keeps it once the steps pause.
    StepTheme {
        forward: bool,
    },
    /// Shows the changes panel over the tabs, or back beside them.
    MaximiseChanges,
    /// Goes to the next comment in the changes panel, or the previous one.
    StepComment {
        forward: bool,
    },
    /// Shows all of the comment gone to in the changes panel, or closes it.
    OpenComment,
    /// Leaves the comment gone to out of what is sent, or takes it in again.
    ChooseComment,
    /// Opens the menu of who gets the comments in the changes panel.
    ChooseRecipient,
    /// Sends the comments chosen in the changes panel.
    SendComments,
    /// Asks for the name of a project's new worktree.
    NewWorktree,
    /// The picker of a project's branches and pull requests.
    OpenBranch,
    /// Opens the config file in the user's editor.
    OpenConfig,
    /// Looks for a newer release, or shows the one found.
    CheckForUpdates,
    /// Shows the notes of the releases this build brought.
    WhatsNew,
    /// Shows the settings page in the main area.
    ShowSettings,
    /// Checks the local installation and daemon.
    ShowDiagnostics,
    /// Shows what used up the plans, by project, model and chat.
    ShowUsage,
    /// Opens the docs site in the browser.
    OpenDocs,
    /// Opens the tutorial page in the browser.
    OpenTutorial,
    /// Shows the daemon log in the file manager.
    RevealLogs,
    /// Opens the daemon log in the system's app for it.
    OpenDaemonLog,
    /// Shows the channel's data folder in the file manager.
    RevealDataFolder,
    /// Shows the channel's crash reports in the file manager.
    RevealCrashReports,
    /// Copies the version, channel, OS and diagnostics report.
    CopySupportInfo,
    /// Opens the settings' project roots with a folder to add asked for.
    AddProjectRoot,
    /// Opens Settings → Servers with the Add server dialog open.
    AddServer,
    /// Lists every command with its keys, to run one.
    CommandPalette,
    /// Opens the profile switcher.
    SwitchProfile,
    /// Returns to the previous profile without opening the switcher.
    LastProfile,
    /// Picks a project to go back to where the user was in it.
    SwitchProject,
    /// Goes back to the project visited before this one.
    LastProject,
    /// Moves the current project a place up the sidebar, or down.
    StepProject {
        down: bool,
    },
    /// Opens the find bar of the focused chat or terminal, or selects its
    /// query.
    Find,
    /// The next match of the focused pane's find: down a chat, to the
    /// older match in a terminal.
    FindNext,
    /// The previous match of the focused pane's find.
    FindPrev,
    /// Selects the focused terminal's scrollback and screen.
    TerminalSelectAll,
    /// Drops the focused terminal's scrollback and the rows above its
    /// cursor.
    TerminalClear,
    /// Scrolls the focused terminal through its scrollback.
    TerminalScroll(chasm_terminal_view::Scroll),
    /// Adds the text selected in the terminal on screen to the draft of
    /// the chat beside it.
    TerminalAddToChat,
    /// Sends the text selected in the terminal on screen to the chat on
    /// screen beside it, as a message of its own.
    TerminalSendToChat,
    /// A step up in the text size.
    TextLarger,
    /// A step down in the text size.
    TextSmaller,
    /// The text size back to the default.
    TextReset,
    /// Opens the list of every key, without the prefix.
    ShowKeys,
    /// Archives the sessions chosen in the sidebar, else the shown one, as
    /// their menu's "Archive" does.
    ArchiveSession,
    /// Lists the archived sessions to restore one, as the sidebar's
    /// "Archived" does.
    RestoreSession,
    /// Opens the menu of the sessions chosen in the sidebar, else of the
    /// shown one, with its snoozes, as its line's "Snooze" does.
    SnoozeSession,
    /// Wakes the shown session from its snooze.
    WakeSession,
    /// Marks the shown session's finished turn read, or unread again; with
    /// several chosen in the sidebar, those unread read.
    ToggleRead,
    /// Stops the shown session's idle agent process, as its menu's "Stop
    /// the agent's process" does.
    StopAgent,
    /// Stops the shown session's running turn, as the composer's Stop does.
    StopTurn,
    /// Allows the request the agent in view waits on, once, as its card's
    /// Allow does.
    ApproveRequest,
    /// Denies it, as its card's Deny does.
    DenyRequest,
    /// Forks the shown session from its latest reply, as that reply's
    /// "Fork from here" does.
    ForkSession,
    /// Opens Rewind at the current position, as Esc Esc does.
    EditLastPrompt,
    /// Opens the latest queued prompt in the composer.
    EditQueuedPrompt,
    /// Lists the harnesses to hand the shown session over to, as its
    /// header's harness does.
    HandOver,
    /// Asks which worktree the shown session moves to, or calls off its
    /// move while that waits for its turn to end.
    MoveToWorktree,
    /// Opens the shown session's model menu in its composer.
    ChooseModel,
    /// Opens the shown session's mode menu in its composer.
    ChooseMode,
    /// Opens the menu of agents a session that hasn't started can run.
    ChooseAgent,
    /// Opens the shown session's reasoning effort menu in its composer.
    ChooseEffort,
    /// Gives the shown session's composer focus.
    FocusComposer,
    /// Picks files in the system's dialog for the shown session's
    /// composer, as its paperclip does.
    AttachFiles,
    /// Shows History, as the sidebar's "History" does.
    ShowHistory,
    /// Reveals the selected worktree in the file manager.
    RevealInFileManager,
    /// Lists the selected project's removed worktrees, as its menu's
    /// "Recently removed…" does.
    RecentlyRemoved,
    /// Archives and closes what the selected project has live, as its
    /// menu's "Close project" does.
    CloseProject,
    /// Freezes the local page shown beside the chat to mark an area of
    /// it, as its toolbar's Annotate does.
    AnnotatePage,
    /// Opens the notes kept on the local page beside the chat and gives
    /// the keyboard to the first.
    ToggleBrowserNotes,
    /// Opens or hides the local page beside the selected chat, as the
    /// globe in its header does.
    ToggleBrowser,
    /// Shows the local page over the tabs, or back beside its chat.
    MaximiseBrowser,
    /// Signs the project's local pages out: deletes their cookies and site
    /// data.
    ClearBrowserData,
    /// Shows or hides the selected worktree's device, starting one that is
    /// off. Hiding it leaves it running.
    ToggleDevice,
    /// Shuts the selected worktree's device down.
    CloseDevice,
    /// Looks back through what happened on the device beside the chat, or
    /// goes back to what it shows now.
    LookBackDevice,
    /// Points at something on the device beside the chat to get the code
    /// that made it, or goes back to using the device.
    InspectDevice,
    /// Folds or unfolds a folding device beside the chat.
    FoldDevice,
    /// Lists the kinds of devices to open one.
    ChooseDevice,
    /// Runs a configured popup: the call `n` of the keymap.
    Popup(u16),
    Script(usize),
}

/// Runs a [`Cmd`]: what prefix keys and direct shortcuts dispatch.
#[derive(Clone, Copy, Debug, PartialEq, Eq, gpui::Action)]
#[action(namespace = prefix, no_json)]
pub struct Run(pub Cmd);

/// The key context of the armed prefix's element.
pub const KEY_CONTEXT: &str = "Prefix";

/// Where a row's keys do something: the card dims a row whose keys do
/// nothing where the keyboard is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Needs {
    Always,
    /// A window of more than one pane.
    Panes,
    /// A second pane or a panel beside the tabs.
    Zoom,
    /// A worktree of more than one window.
    Windows,
    /// A pane to close.
    Closes,
}

/// A line of the card: the commands whose keys it shows and what they do.
/// The keys come from the keymap; `labels` are how the built-in keys are
/// shown, grouped, and `also` the built-in keys that do the same, shown
/// quieter under the text.
struct Row {
    commands: &'static [&'static str],
    labels: &'static [&'static str],
    also: &'static [&'static str],
    text: &'static str,
    needs: Needs,
}

const fn row(
    commands: &'static [&'static str],
    labels: &'static [&'static str],
    text: &'static str,
) -> Row {
    Row {
        commands,
        labels,
        also: &[],
        text,
        needs: Needs::Always,
    }
}

impl Row {
    const fn needs(self, needs: Needs) -> Self {
        Self { needs, ..self }
    }

    const fn also(self, also: &'static [&'static str]) -> Self {
        Self { also, ..self }
    }
}

/// The card's groups, in order; `Popups` follows them. tmux's own keys
/// (`%` `"` `&` `{` `}` `:`) and the sidebar's `(` `)` work but aren't
/// listed.
const GROUPS: &[(&str, &[Row])] = &[
    (
        "Panes",
        &[
            row(
                &["split-right", "split-down"],
                &["v", "s"],
                "split right / down",
            ),
            row(
                &["focus-left", "focus-down", "focus-up", "focus-right"],
                &["h", "j", "k", "l"],
                "focus pane",
            )
            .needs(Needs::Panes),
            row(
                &[
                    "swap-left",
                    "swap-down",
                    "swap-up",
                    "swap-right",
                    "swap-prev",
                    "swap-next",
                ],
                &["m"],
                "move pane…",
            )
            .needs(Needs::Panes),
            row(&["next-pane"], &["o"], "next pane").needs(Needs::Panes),
            row(&["toggle-zoom"], &["z"], "zoom").needs(Needs::Zoom),
            row(
                &["resize-left", "resize-right", "resize-up", "resize-down"],
                &["r"],
                "resize…",
            )
            .needs(Needs::Panes),
            row(&["next-layout"], &["."], "next layout").needs(Needs::Panes),
            row(&["close-pane"], &["x"], "close pane").needs(Needs::Closes),
        ],
    ),
    (
        "Windows",
        &[
            row(&["new-shell-tab"], &["c"], "shell window"),
            row(&["new-shell-in"], &["⌃I"], "shell in…"),
            row(
                &["next-tab", "prev-tab"],
                &["n", "b"],
                "next / previous window",
            )
            .needs(Needs::Windows),
            row(
                &[
                    "tab-1", "tab-2", "tab-3", "tab-4", "tab-5", "tab-6", "tab-7", "tab-8", "tab-9",
                ],
                &["1–9"],
                "window by number",
            )
            .needs(Needs::Windows),
            row(&["last-tab"], &["⇥"], "last window"),
            row(&["choose-window"], &["w"], "choose a window…"),
            row(&["rename-tab"], &[","], "rename window"),
            row(&["close-tab"], &["q"], "close window"),
        ],
    ),
    (
        "Agents: a, then",
        &[
            row(&["new-agent-tab"], &["a c"], "agent window"),
            row(
                &["split-agent-right", "split-agent-down"],
                &["a v", "a s"],
                "agent split right / down",
            ),
            row(&["new-agent-in"], &["a i"], "agent in…"),
            row(&["new-worktree"], &["a n"], "agent in a new worktree"),
        ],
    ),
    (
        "Project",
        &[
            row(&["next-attention"], &["Space"], "next agent that needs you"),
            row(
                &["approve-request", "deny-request"],
                &["y", "u"],
                "allow / deny the request",
            ),
            row(&["copy-last-command"], &["⌃Y"], "copy last command"),
            row(
                &["previous-message", "next-message"],
                &[],
                "previous / next message",
            ),
            row(&["toggle-steps"], &[], "every step / folded steps"),
            row(&["rename-session"], &["$"], "rename session"),
            row(&["archive-session"], &["⌃A"], "archive session"),
            row(&["open-branch"], &["g"], "open branch or PR…"),
            row(&["toggle-changes"], &["d"], "show changes"),
            row(&["toggle-sidebar"], &["⌃S"], "show / hide sidebar"),
            row(&["maximise-changes"], &["⌃E"], "maximise changes"),
            row(&["open-file"], &["f"], "open file…"),
            row(&["search-files"], &["/"], "search files…"),
            row(&["open-in-editor"], &["e"], "open in editor"),
            row(&["switch-project"], &["⌃J"], "switch project…"),
            row(&["last-project"], &["⌃L"], "last project"),
            row(
                &["move-project-up", "move-project-down"],
                &["m u", "m d"],
                "move project up / down",
            ),
            row(&["switch-profile"], &["⌃P"], "switch profile"),
            row(&["toggle-focus"], &["⌃O"], "focus on this project"),
            row(&["remove-worktree"], &["⌃X"], "remove worktree…"),
            row(&["clean-up-worktrees"], &["⌃W"], "clean up worktrees…"),
            row(&["select-theme"], &["t"], "select theme…"),
        ],
    ),
];

/// The card of every key's groups for the keys that run without the
/// prefix, which `show-keys` lists. `labels` are how the built-in keys
/// show, compactly; they stand for every built-in key of the commands.
const DIRECT_GROUPS: &[(&str, &[Row])] = &[
    (
        "Panes",
        &[
            row(
                &["split-right", "split-down"],
                &["⌘D", "⇧⌘D"],
                "split right / down",
            ),
            row(
                &["split-agent-right", "split-agent-down"],
                &["⌘\\", "⇧⌘\\"],
                "agent split right / down",
            ),
            row(
                &["focus-left", "focus-down", "focus-up", "focus-right"],
                &["⌃⌘←↓↑→"],
                "focus pane",
            )
            .also(&["⌥⌘←↓↑→", "⌃⌘HJKL"])
            .needs(Needs::Panes),
            row(
                &["next-pane", "prev-pane"],
                &["⌥⌘]", "⌥⌘["],
                "next / previous pane",
            )
            .needs(Needs::Panes),
            row(
                &["swap-left", "swap-down", "swap-up", "swap-right"],
                &["⌥⇧⌘←↓↑→"],
                "move pane",
            )
            .needs(Needs::Panes),
            row(
                &["resize-left", "resize-down", "resize-up", "resize-right"],
                &["⌃⇧⌘←↓↑→"],
                "resize",
            )
            .needs(Needs::Panes),
            row(&["toggle-zoom"], &["⌃⌘Z", "⇧⌘↩"], "zoom").needs(Needs::Zoom),
            row(&["close-pane"], &["⌘W"], "close pane").needs(Needs::Closes),
            row(&["annotate-page"], &["⇧⌘M"], "annotate the local page"),
        ],
    ),
    (
        "Windows",
        &[
            row(
                &["navigate-back", "navigate-forward"],
                &["⌘[", "⌘]"],
                "back / forward",
            ),
            row(&["new-agent-tab"], &["⌘T"], "agent window"),
            row(&["new-shell-tab"], &["⌥⌘T"], "shell window"),
            row(&["reopen-side-chat"], &["⇧⌘T"], "reopen side chat"),
            row(&["new-agent-in"], &["⌘I"], "agent in…"),
            row(&["new-shell-in"], &["⇧⌘I"], "shell in…"),
            row(
                &["next-tab", "prev-tab"],
                &["⇧⌘]", "⇧⌘["],
                "next / previous window",
            )
            .also(&["⌃⌘N", "⌃⌘P"])
            .needs(Needs::Windows),
            row(
                &[
                    "tab-1", "tab-2", "tab-3", "tab-4", "tab-5", "tab-6", "tab-7", "tab-8", "tab-9",
                ],
                &["⌘1–9"],
                "window by number",
            )
            .needs(Needs::Windows),
            row(&["choose-window"], &["⌘P"], "choose a window…"),
            row(&["rename-tab"], &["⇧⌘R"], "rename window"),
            row(&["close-tab"], &["⇧⌘W"], "close window"),
        ],
    ),
    (
        "Project",
        &[
            row(&["new-worktree"], &["⌘N"], "new worktree"),
            row(&["open-branch"], &["⇧⌘N"], "open branch or PR…"),
            row(
                &[
                    "line-1", "line-2", "line-3", "line-4", "line-5", "line-6", "line-7", "line-8",
                    "line-9",
                ],
                &["⌥⌘1–9"],
                "sidebar line by number",
            ),
            row(
                &["next-line", "prev-line"],
                &["⌥⌘J", "⌥⌘K"],
                "next / previous sidebar line",
            ),
            row(&["next-attention"], &["⇧⌘A"], "next agent that needs you"),
            row(
                &["approve-request", "deny-request"],
                &[],
                "allow / deny the request",
            ),
            row(&["copy-last-command"], &[], "copy last command"),
            row(
                &["previous-message", "next-message"],
                &["⌥PageUp", "⌥PageDown"],
                "previous / next message",
            ),
            row(&["toggle-steps"], &["⌃O"], "every step / folded steps"),
            row(&["rename-session"], &["⌃⌘R"], "rename session"),
            row(&["archive-session"], &["⌃⌘A"], "archive session"),
            row(&["toggle-changes"], &["⌘B"], "show changes"),
            row(&["toggle-sidebar"], &["⌃⌘S"], "show / hide sidebar"),
            row(&["maximise-changes"], &["⇧⌘B"], "maximise changes"),
            row(&["open-project"], &["⌘O"], "open project…"),
            row(&["open-file"], &["⌘E"], "open file…"),
            row(&["search-files"], &["⇧⌘F"], "search files…"),
            row(&["open-in-editor"], &["⇧⌘O"], "open in editor"),
            row(&["switch-project"], &["⌘J"], "switch project…"),
            row(
                &["move-project-up", "move-project-down"],
                &["⌥⇧⌘K", "⌥⇧⌘J"],
                "move project up / down",
            ),
            row(&["switch-profile"], &["⇧⌘U"], "switch profile"),
            row(&["last-profile"], &["⇧⌘J"], "last profile"),
        ],
    ),
    (
        "App",
        &[
            row(&["command-palette"], &["⇧⌘P"], "commands"),
            row(&["show-history"], &[], "history"),
            row(&["show-usage"], &[], "usage"),
            row(&["search"], &["⌘K"], "search past sessions"),
            row(&["find"], &["⌘F"], "find"),
            row(
                &["find-next", "find-prev"],
                &["⌘G", "⇧⌘G"],
                "next / previous match",
            ),
            row(
                &["terminal-page-up", "terminal-page-down"],
                &["⌘PageUp", "⌘PageDown"],
                "scroll terminal a page",
            ),
            row(
                &["terminal-top", "terminal-bottom"],
                &["⌘Home", "⌘End"],
                "top / bottom of terminal",
            ),
            row(
                &["terminal-send-to-chat"],
                &["⌘↩"],
                "send terminal selection",
            ),
            row(
                &["text-larger", "text-smaller"],
                &["⌘+", "⌘-"],
                "larger / smaller text",
            ),
            row(&["text-reset"], &["⌘0"], "actual text size"),
            row(&["show-keys"], &["⌘/"], "all keys"),
            row(&["show-settings"], &["⌘,"], "settings"),
            row(&["open-config"], &[], "open config file"),
        ],
    ),
];

/// What the strip says of the keys after a sequence's first, by the
/// commands they run; `labels` are how the built-in ones show, grouped.
/// A key after it that runs none of these shows its command's name.
const AFTER: &[Row] = &[
    row(&["new-agent-tab"], &["c"], "agent window"),
    row(
        &["split-agent-right", "split-agent-down"],
        &["v", "s"],
        "agent split right / down",
    ),
    row(&["new-agent-in"], &["i"], "agent in…"),
    row(&["new-worktree"], &["n"], "in a new worktree"),
    row(
        &["resize-left", "resize-down", "resize-up", "resize-right"],
        &["h", "j", "k", "l"],
        "move the divider",
    ),
    row(
        &["swap-left", "swap-down", "swap-up", "swap-right"],
        &["h", "j", "k", "l"],
        "move",
    ),
    row(
        &["swap-next", "swap-prev"],
        &["n", "b"],
        "swap with next / previous",
    ),
    row(
        &["move-project-up", "move-project-down"],
        &["u", "d"],
        "move project up / down",
    ),
];

/// The most keycaps a line of the card shows beside its text; the rest of
/// its keys go under the text.
const MOST_KEYS: usize = 2;

/// A line's keys: the keycaps beside its text, then the keys that do the
/// same, shown quieter under it.
type Keys = (Vec<SharedString>, Vec<SharedString>);

/// The keys `commands` show as the keymap has them: `labels` and `also`,
/// the built-in keys' own grouping, while they are the built-in ones, else
/// the keys now bound, in order. Empty if none is bound.
fn shown(commands: &[&str], labels: &[&str], also: &[&str], keymap: &Keymap) -> Keys {
    let cmds: Vec<Cmd> = commands
        .iter()
        .filter_map(|name| Cmd::from_name(name))
        .collect();
    let bound: Vec<&str> = cmds.iter().flat_map(|cmd| keymap.keys_of(*cmd)).collect();
    let defaults = keymap.default_prefix();
    let defaults: Vec<&str> = (defaults.iter())
        .filter(|(_, name)| commands.contains(name))
        .map(|(key, _)| key.as_str())
        .collect();
    // Single prefix keys have no grouping to preserve.
    let labels = if cfg!(not(target_os = "macos")) && defaults.len() == 1 {
        &[][..]
    } else {
        labels
    };
    shown_keys(&bound, &defaults, labels, also)
}

/// Every key [`shown`] has for `commands`, for the strip.
fn strip_keys(commands: &[&str], labels: &[&str], keymap: &Keymap) -> Vec<SharedString> {
    let (mut keys, also) = shown(commands, labels, &[], keymap);
    keys.extend(also);
    keys
}

/// `labels` and `also` while `bound` are the keys of `defaults`, else
/// `bound` as keycaps, in order, past [`MOST_KEYS`] of them under the
/// text.
fn shown_keys(bound: &[&str], defaults: &[&str], labels: &[&str], also: &[&str]) -> Keys {
    // Nothing bound, as when there is no prefix, shows nothing.
    if bound.is_empty() {
        return (Vec::new(), Vec::new());
    }
    let same = |a: &[&str], b: &[&str]| {
        let set = |keys: &[&str]| -> std::collections::BTreeSet<String> {
            keys.iter().map(|k| chasm_config::canonical(k)).collect()
        };
        set(a) == set(b)
    };
    let owned = |keys: &[&str]| -> Vec<SharedString> {
        keys.iter()
            .map(|l| SharedString::from((*l).to_owned()))
            .collect()
    };
    if !labels.is_empty() && same(bound, defaults) {
        return (owned(labels), owned(also));
    }
    let mut seen = Vec::new();
    for key in bound.iter().copied() {
        let label = SharedString::from(crate::keymap::display_key(key));
        if !seen.contains(&label) {
            seen.push(label);
        }
    }
    split_keys(seen)
}

/// `keys` as a line shows them: [`MOST_KEYS`] beside its text, the rest
/// under it.
fn split_keys(mut keys: Vec<SharedString>) -> Keys {
    let also = keys.split_off(keys.len().min(MOST_KEYS));
    (keys, also)
}

/// The keys without the prefix that run `commands`, as [`shown`] has them.
fn shown_direct(commands: &[&str], labels: &[&str], also: &[&str], keymap: &Keymap) -> Keys {
    let cmds: Vec<Cmd> = commands
        .iter()
        .filter_map(|name| Cmd::from_name(name))
        .collect();
    // Show one key per command before listing alternative bindings.
    let mut bound = Vec::new();
    let mut aliases = Vec::new();
    for cmd in cmds {
        let mut keys = keymap
            .direct_keys()
            .filter(|(_, c)| *c == cmd)
            .map(|(key, _)| key);
        bound.extend(keys.next());
        aliases.extend(keys);
    }
    bound.extend(aliases);
    let defaults: Vec<&str> = (keymap.default_direct().iter())
        .filter(|(_, name)| commands.contains(name))
        .map(|(key, _)| key.as_str())
        .collect();
    // The compact direct labels describe the macOS defaults.
    let labels = chasm_editor::by_platform!(labels, &[][..]);
    shown_keys(&bound, &defaults, labels, also)
}

/// The lines of `rows` as `keys` shows each one's keys, the rows left
/// without keys dropped.
fn lines_of(rows: &[Row], here: &Here, keys: impl Fn(&Row) -> Keys) -> Vec<Line> {
    rows.iter()
        .filter_map(|r| {
            let (keys, also) = keys(r);
            (!keys.is_empty()).then(|| Line {
                keys,
                also,
                text: r.text.into(),
                args: None,
                dim: (!here.has(r.needs)).then_some(r.needs),
            })
        })
        .collect()
}

/// The groups of the keys without the prefix as the keymap has them, the
/// popups they open last. A row left without keys is dropped, and a group
/// without rows.
fn direct_groups(
    keymap: &Keymap,
    popups: &BTreeMap<String, chasm_config::Popup>,
    here: &Here,
) -> Vec<(&'static str, Vec<Line>)> {
    let mut out: Vec<(&'static str, Vec<Line>)> = (DIRECT_GROUPS.iter())
        .map(|(name, rows)| {
            let lines = lines_of(rows, here, |r| {
                shown_direct(r.commands, r.labels, r.also, keymap)
            });
            (*name, lines)
        })
        .collect();
    out.push(("Scripts", script_lines(keymap, false)));
    out.push(("Popups", popup_lines(keymap, popups, false)));
    out.retain(|(_, lines)| !lines.is_empty());
    out
}

/// Where the keyboard is when the card opens, which its heading names and
/// its dimming follows.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Here {
    /// What the selected pane shows: a terminal's program, or "this chat".
    pub title: Option<String>,
    /// The panes of the active window.
    pub panes: usize,
    /// The active window's number, from 1, and how many the worktree has.
    pub window: Option<(usize, usize)>,
    /// Whether there is a pane for `x` to close.
    pub closes: bool,
    /// Whether `toggle-zoom` has a pane or panel to expand or put back.
    pub zooms: bool,
}

impl Here {
    fn has(&self, needs: Needs) -> bool {
        match needs {
            Needs::Always => true,
            Needs::Panes => self.panes > 1,
            Needs::Zoom => self.zooms || self.panes > 1,
            Needs::Windows => self.window.is_some_and(|(_, n)| n > 1),
            Needs::Closes => self.closes,
        }
    }

    /// The card's heading: "⌃F in zsh · 2 panes · window 1 of 4", or
    /// "Keys in zsh" for the list of every key, which `lead` is "Keys" for.
    fn heading(&self, lead: &str) -> String {
        let mut text = match &self.title {
            Some(title) => format!("{lead} in {title}"),
            None => lead.to_owned(),
        };
        if self.panes > 1 {
            text.push_str(&format!(" · {} panes", self.panes));
        }
        if let Some((at, n)) = self.window.filter(|(_, n)| *n > 1) {
            text.push_str(&format!(" · window {at} of {n}"));
        }
        text
    }
}

/// A line of the card as it shows now.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Line {
    /// The keycaps beside its text.
    keys: Vec<SharedString>,
    /// More keys that do the same, under its text.
    also: Vec<SharedString>,
    text: SharedString,
    /// A popup binding's arguments, shown in mono after its text.
    args: Option<SharedString>,
    /// What its keys need that isn't here, when they do nothing here.
    dim: Option<Needs>,
}

/// The card's groups of the prefix's keys as the keymap has them, the
/// popups they open last, the rows whose keys do nothing `here` dimmed. A
/// row without keys left is dropped, and a group without rows.
fn groups(
    keymap: &Keymap,
    popups: &BTreeMap<String, chasm_config::Popup>,
    here: &Here,
) -> Vec<(&'static str, Vec<Line>)> {
    let mut out: Vec<(&'static str, Vec<Line>)> = (GROUPS.iter())
        .map(|(name, rows)| {
            let lines = lines_of(rows, here, |r| shown(r.commands, r.labels, r.also, keymap));
            (*name, lines)
        })
        .collect();
    out.push(("Scripts", script_lines(keymap, true)));
    out.push(("Popups", popup_lines(keymap, popups, true)));
    out.retain(|(_, lines)| !lines.is_empty());
    out
}

fn script_lines(keymap: &Keymap, prefix: bool) -> Vec<Line> {
    keymap
        .scripts
        .iter()
        .enumerate()
        .filter_map(|(i, (_, script))| {
            let keys: Vec<_> = keymap
                .bound_to(Cmd::Script(i))
                .into_iter()
                .filter(|b| b.direct != prefix)
                .map(|b| SharedString::from(crate::keymap::display_key(&b.key)))
                .collect();
            if keys.is_empty() {
                return None;
            }
            let (keys, also) = split_keys(keys);
            Some(Line {
                keys,
                also,
                text: script.title.clone().into(),
                args: None,
                dim: None,
            })
        })
        .collect()
}

/// The popups the prefix's keys open, when `prefix`, else those the keys
/// without it do: the popup shell first, for the prefix, then a line for
/// each distinct popup call bound, with every key bound to it, sorted by
/// popup, then arguments, so a popup's variants sit together. A popup
/// reads as its `title`, else its name.
fn popup_lines(
    keymap: &Keymap,
    popups: &BTreeMap<String, chasm_config::Popup>,
    prefix: bool,
) -> Vec<Line> {
    let mut calls: BTreeMap<(&str, &str), Vec<SharedString>> = BTreeMap::new();
    let bound: Vec<(&str, Cmd)> = if prefix {
        keymap.prefix_keys().collect()
    } else {
        keymap.direct_keys().collect()
    };
    for (key, cmd) in bound {
        let Some(call) = keymap.call(cmd) else {
            continue;
        };
        let keys = calls.entry((&call.name, &call.args)).or_default();
        let key = SharedString::from(crate::keymap::display_key(key));
        if !keys.contains(&key) {
            keys.push(key);
        }
    }
    // A plain key before a chord.
    for keys in calls.values_mut() {
        keys.sort_by(|a, b| (a.chars().count(), a).cmp(&(b.chars().count(), b)));
    }
    let shell = if prefix {
        shown(&["toggle-popup"], &["p"], &[], keymap)
    } else {
        Default::default()
    };
    let shell = (!shell.0.is_empty()).then(|| Line {
        keys: shell.0,
        also: shell.1,
        text: "shell".into(),
        args: None,
        dim: None,
    });
    shell
        .into_iter()
        .chain(calls.into_iter().map(|((name, args), keys)| {
            let title = (popups.get(name).and_then(|p| p.title.as_deref())).unwrap_or(name);
            let (keys, also) = split_keys(keys);
            Line {
                keys,
                also,
                text: SharedString::from(title.to_owned()),
                args: (!args.is_empty()).then(|| SharedString::from(args.to_owned())),
                dim: None,
            }
        }))
        .collect()
}

/// The key that opens the card while the prefix stays armed, unless the
/// keymap binds it.
const CARD_KEY: &str = "?";

/// Whether `keystroke` is [`CARD_KEY`], unbound, which opens the card.
pub fn asks_for_card(keymap: &Keymap, keystroke: &Keystroke) -> bool {
    keymap.step(None, keystroke) == Step::None
        && Keystroke::parse(CARD_KEY)
            .is_ok_and(|k| keystroke.should_match(&gpui::KeybindingKeystroke::from_keystroke(k)))
}

/// [`CARD_KEY`], if the keymap leaves it to open the card.
fn card_key(keymap: &Keymap) -> Option<&'static str> {
    Keystroke::parse(CARD_KEY)
        .is_ok_and(|k| keymap.step(None, &k) == Step::None)
        .then_some(CARD_KEY)
}

/// Binds the keys no binding may take from the armed prefix: `global` are
/// the keys bound outside every context, which the armed prefix unbinds so
/// they reach it as unknown keys and only disarm it. The prefix key and
/// the shortcuts are bound by [`crate::keymap::apply`].
pub fn bind_keys(global: &[&'static str], cx: &mut App) {
    cx.bind_keys(
        global
            .iter()
            .map(|key| KeyBinding::new(key, NoAction, Some(KEY_CONTEXT))),
    );
}

/// The prefix's state, kept by the window's shell.
pub struct Prefix {
    pub focus: FocusHandle,
    /// Armed, with what had focus before.
    armed: Option<Option<FocusHandle>>,
    /// Whether the armed prefix shows its card, as `?` asks.
    card: bool,
    /// Whether it isn't the prefix at all but the list of every key, which
    /// `show-keys` opens and which keeps the keyboard until it is closed.
    keys: bool,
    /// The first key of a sequence, pressed: the prefix waits for the key
    /// after it.
    leader: Option<Leader>,
    /// A key the prefix took and that is still down: its repeats are
    /// swallowed too, wherever focus went.
    pub held: Option<Held>,
    /// Where the card's keys are scrolled to.
    pub card_scroll: ScrollHandle,
}

/// A key the prefix took, as gpui named it, and the modifiers held with
/// it.
pub struct Held {
    key: String,
    modifiers: Modifiers,
}

impl Held {
    /// `key`, pressed with `modifiers`, as the window has them.
    pub fn new(key: &str, modifiers: Modifiers) -> Self {
        Self {
            key: key.to_owned(),
            modifiers,
        }
    }

    /// Whether `key` is this key.
    pub fn is(&self, key: &str) -> bool {
        self.key == key
    }

    /// Whether the modifiers changing to `modifiers` ends the hold. gpui
    /// names a key by what it types, so a Shift or Option let go of first
    /// renames its release (`!` comes up as `1`), and a ⌘ chord's release
    /// never comes: the key is let go of, as far as can be told.
    pub fn ended_by(&self, modifiers: Modifiers) -> bool {
        let m = (modifiers.shift, modifiers.alt, modifiers.platform);
        let held = &self.modifiers;
        m != (held.shift, held.alt, held.platform)
    }
}

impl Prefix {
    pub fn new(focus: FocusHandle) -> Self {
        Self {
            focus,
            armed: None,
            card: false,
            keys: false,
            leader: None,
            held: None,
            card_scroll: ScrollHandle::new(),
        }
    }

    pub fn origin(&self) -> Option<&FocusHandle> {
        self.armed.as_ref()?.as_ref()
    }

    pub fn is_armed(&self) -> bool {
        self.armed.is_some()
    }

    pub fn arm(&mut self, origin: Option<FocusHandle>) {
        // The origin is never the prefix itself.
        let origin = origin.filter(|o| *o != self.focus);
        self.armed = Some(origin);
        self.card = false;
        self.keys = false;
        self.leader = None;
        // The card opens at its top.
        self.card_scroll.set_offset(gpui::Point::default());
    }

    /// Shows the list of every key, which takes the keyboard as the armed
    /// prefix does.
    pub fn open_keys(&mut self, origin: Option<FocusHandle>) {
        self.arm(origin);
        self.card = true;
        self.keys = true;
    }

    /// Whether the list of every key is open.
    pub fn viewing_keys(&self) -> bool {
        self.keys && self.is_armed()
    }

    /// Waits for the key after `leader`, the card closed.
    pub fn lead(&mut self, leader: Leader) {
        if self.is_armed() {
            self.card = false;
            self.leader = Some(leader);
        }
    }

    /// The first key of a sequence the armed prefix waits after.
    pub fn leader(&self) -> Option<&Leader> {
        self.leader.as_ref().filter(|_| self.is_armed())
    }

    /// Shows the card of every key; the prefix stays armed.
    pub fn show_card(&mut self) {
        self.card = self.is_armed();
    }

    /// Whether the armed prefix shows its card.
    pub fn card_open(&self) -> bool {
        self.card && self.is_armed()
    }

    /// Gives focus back to `origin` instead when it disarms, as when the
    /// view it was armed from went away.
    pub fn retarget(&mut self, origin: Option<FocusHandle>) {
        if let Some(armed) = &mut self.armed {
            *armed = origin;
        }
    }

    /// Disarms it, giving back what had focus before, if it was armed.
    pub fn disarm(&mut self) -> Option<Option<FocusHandle>> {
        self.card = false;
        self.keys = false;
        self.leader = None;
        self.armed.take()
    }
}

/// What the armed prefix is over, which sets what its strip offers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Over {
    /// The panes: every key works, and `?` opens the card.
    Panes,
    /// A popup, where only the keys that act on it work; `shell` if it is
    /// the popup shell, which `p` hides.
    Popup { shell: bool },
}

/// The strip in the status bar's place while the prefix is armed: the
/// prefix, then on the right the keys that leave it. It takes no focus,
/// keeps to one line and is as tall as the status bar it covers. With
/// the card open it no longer offers `/`; after a sequence's first key it
/// names the keys that may follow.
pub fn strip(keymap: &Keymap, over: Over, card: bool, leader: Option<&Leader>) -> Div {
    let prefix = crate::keymap::prefix_label(keymap);
    if let Some(leader) = leader {
        return leader_strip(keymap, leader);
    }
    let send = |to: &str| {
        entry(
            strip_keys(&["send-prefix"], &[&prefix], keymap),
            format!("send {prefix} to the {to}").into(),
        )
    };
    let entries = match over {
        Over::Popup { shell } => vec![
            entry(
                strip_keys(&["toggle-popup"], &["p"], keymap),
                "hide the popup".into(),
            )
            .filter(|_| shell),
            send("popup"),
        ],
        Over::Panes => vec![
            card_key(keymap)
                .filter(|_| !card)
                .and_then(|k| entry(vec![k.into()], "all keys".into())),
            entry(
                strip_keys(&["command-palette"], &[":"], keymap),
                "commands".into(),
            ),
            send("pane"),
        ],
    };
    bar()
        .child(strip_cell(prefix))
        .child(div().flex_1().min_w_0())
        .children(entries.into_iter().flatten())
        .children(entry(vec!["esc".into()], "cancel".into()))
}

/// The strip after a sequence's first key: what it is, then each key that
/// may follow and what it does.
fn leader_strip(keymap: &Keymap, leader: &Leader) -> Div {
    let (title, entries, end) = after_leader(keymap, leader);
    bar()
        .child(strip_cell(title))
        .child(div().flex_1().min_w_0())
        .children(
            entries
                .into_iter()
                .filter_map(|(keys, text)| entry(keys, text)),
        )
        .children(entry(vec!["esc".into()], end.into()))
}

/// What the strip after `leader` says: its name, the keys that may follow
/// with what they do, and what Escape does: "done" for one that stays on,
/// "cancel" for one that waits for one key.
fn after_leader(
    keymap: &Keymap,
    leader: &Leader,
) -> (
    SharedString,
    Vec<(Vec<SharedString>, SharedString)>,
    &'static str,
) {
    let prefix = crate::keymap::prefix_label(keymap);
    let after: Vec<(&str, Cmd)> = keymap.keys_after(leader).collect();
    let defaults: Vec<(&str, &str)> = keymap.defaults_after(leader).collect();
    let mut covered: Vec<Cmd> = Vec::new();
    let mut entries = Vec::new();
    for row in AFTER {
        let cmds: Vec<Cmd> = (row.commands.iter())
            .filter_map(|n| Cmd::from_name(n))
            .collect();
        let bound: Vec<&str> = (after.iter())
            .filter(|(_, c)| cmds.contains(c))
            .map(|(k, _)| *k)
            .collect();
        if bound.is_empty() {
            continue;
        }
        let built_in: Vec<&str> = (defaults.iter())
            .filter(|(_, n)| row.commands.contains(n))
            .map(|(k, _)| *k)
            .collect();
        covered.extend(cmds);
        let (mut keys, also) = shown_keys(&bound, &built_in, row.labels, row.also);
        keys.extend(also);
        entries.push((keys, row.text.into()));
    }
    for (key, cmd) in after.iter().filter(|(_, c)| !covered.contains(c)) {
        entries.push((
            vec![crate::keymap::display_key(key).into()],
            keymap.name_of(*cmd).into(),
        ));
    }
    let only = |is: fn(&Cmd) -> bool| after.iter().all(|(_, c)| is(c));
    let title: SharedString = if leader.sticky && only(|c| matches!(c, Cmd::Resize(_))) {
        "Resize".into()
    } else if leader.sticky
        && only(|c| {
            matches!(
                c,
                Cmd::Swap(_) | Cmd::SwapCycle { .. } | Cmd::StepProject { .. }
            )
        })
    {
        "Move".into()
    } else {
        format!("{prefix} {}", crate::keymap::display_key(&leader.key)).into()
    };
    (
        title,
        entries,
        if leader.sticky { "done" } else { "cancel" },
    )
}

/// A strip's entry: its keycaps, then what they do; `None` without keys.
fn entry(keys: Vec<SharedString>, text: SharedString) -> Option<Div> {
    (!keys.is_empty()).then(|| {
        div()
            .flex_none()
            .flex()
            .items_center()
            .gap(style::r(5.))
            .child(
                div()
                    .flex()
                    .gap(style::r(2.))
                    .children(keys.into_iter().map(kbd)),
            )
            .child(text)
    })
}

/// The strip's name for what is armed, in the accent.
fn strip_cell(text: SharedString) -> Div {
    div()
        .flex_none()
        .h(style::r(18.))
        .px(style::r(7.))
        .flex()
        .items_center()
        .rounded(style::radius::R4)
        .bg(style::accent())
        .text_color(style::on_accent())
        .font_weight(FontWeight::SEMIBOLD)
        .child(text)
}

/// A brief word in the status bar's place, as for a command that can't run.
pub fn hint(text: SharedString) -> Div {
    bar().child(div().text_color(style::text2()).child(text))
}

fn bar() -> Div {
    div()
        .absolute()
        .left_0()
        .right_0()
        .bottom_0()
        .h(style::height::H26)
        .flex()
        .items_center()
        .gap(style::r(14.))
        .px(style::r(13.))
        .border_t_1()
        .border_color(style::border())
        .bg(style::panel2())
        .text_color(style::muted())
        .ty(style::ty::CAPTION)
        .whitespace_nowrap()
        .overflow_hidden()
        .child(chasm_ui::float::mark())
}

fn kbd(label: SharedString) -> Div {
    div()
        .min_w(style::r(16.))
        .h(style::r(16.))
        .px(style::r(4.))
        .flex()
        .items_center()
        .justify_center()
        .rounded(style::radius::R4)
        .bg(style::wash())
        .text_color(style::text2())
        .ty(style::ty::MICRO)
        .font_weight(FontWeight::MEDIUM)
        .children(steps(&label))
}

/// A keycap's keys: one, or a sequence's, spaced apart within the cap.
fn steps(label: &str) -> impl Iterator<Item = Div> + use<> {
    let parts: Vec<SharedString> = label.split(' ').map(|p| p.to_owned().into()).collect();
    let spaced = parts.len() > 1;
    (parts.into_iter().enumerate()).map(move |(i, part)| {
        div()
            .when(spaced && i > 0, |d| d.ml(style::r(4.)))
            .child(part)
    })
}

/// The narrowest a column of the card gets, the widest, the room between
/// two, the most columns it has, and its padding at either side.
const COLUMN: f32 = 230.;
const WIDEST_COLUMN: f32 = 290.;
const COLUMN_GAP: f32 = 24.;
const MOST_COLUMNS: usize = 4;
const CARD_PAD: f32 = 16.;

/// How wide the card is given `room`, at `rem_size`, and how many columns
/// of groups it has: as many as fit, up to [`MOST_COLUMNS`], none wider
/// than [`WIDEST_COLUMN`].
pub fn card_size(room: Pixels, rem_size: Pixels) -> (Pixels, usize) {
    let column = style::r(COLUMN).to_pixels(rem_size);
    let widest = style::r(WIDEST_COLUMN).to_pixels(rem_size);
    let gap = style::r(COLUMN_GAP).to_pixels(rem_size);
    let pad = style::r(CARD_PAD).to_pixels(rem_size) * 2.;
    let inner = (room - pad).max(px(0.));
    let fit = ((inner + gap) / (column + gap)).floor();
    // Truncation is intended: `fit` is a small whole number.
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let n = (fit.max(1.) as usize).min(MOST_COLUMNS);
    #[allow(clippy::cast_precision_loss)]
    let most = widest * n as f32 + gap * (n - 1) as f32 + pad;
    (room.min(most), n)
}

/// Splits groups `heights` tall, in order, into at most `n` columns,
/// keeping the tallest column as short as it can be.
fn columns(heights: &[usize], n: usize) -> Vec<std::ops::Range<usize>> {
    let len = heights.len();
    let n = n.clamp(1, len.max(1));
    // Each way to cut between groups, as bits, of which there are a few.
    let mut best: Option<(usize, Vec<usize>)> = None;
    for cuts in 0u32..1 << len.saturating_sub(1) {
        if cuts.count_ones() as usize != n - 1 {
            continue;
        }
        let bounds: Vec<usize> = std::iter::once(0)
            .chain((1..len).filter(|at| cuts & 1 << (at - 1) != 0))
            .chain(std::iter::once(len))
            .collect();
        let tallest = (bounds.windows(2))
            .map(|w| heights[w[0]..w[1]].iter().sum::<usize>())
            .max()
            .unwrap_or(0);
        if best.as_ref().is_none_or(|(t, _)| tallest < *t) {
            best = Some((tallest, bounds));
        }
    }
    let bounds = best.map_or_else(|| vec![0, len], |(_, b)| b);
    bounds.windows(2).map(|w| w[0]..w[1]).collect()
}

/// A part of the card: what it is, if it says, and its groups.
struct Band {
    title: Option<Div>,
    groups: Vec<(&'static str, Vec<Line>)>,
}

/// The card `?` opens over the panes: every key of the prefix, grouped,
/// the groups flowing into `n` columns, headed with where they act. Keys
/// that do nothing `here` are dimmed, and its foot says why. Its keys
/// scroll when the card is given less height than they need.
pub fn card(
    keymap: &Keymap,
    popups: &BTreeMap<String, chasm_config::Popup>,
    here: &Here,
    n: usize,
    scroll: &ScrollHandle,
    cx: &gpui::App,
) -> Div {
    card_of(
        here.heading(&crate::keymap::prefix_label(keymap)),
        vec![Band {
            title: None,
            groups: groups(keymap, popups, here),
        }],
        n,
        scroll,
        cx,
    )
}

/// The card `show-keys` opens: the keys that run without the prefix,
/// grouped, then, when there is a prefix, its keys, under a title that
/// names it.
pub fn keys_card(
    keymap: &Keymap,
    popups: &BTreeMap<String, chasm_config::Popup>,
    here: &Here,
    n: usize,
    scroll: &ScrollHandle,
    cx: &gpui::App,
) -> Div {
    let prefix = crate::keymap::prefix_label(keymap);
    let prefixed = groups(keymap, popups, here);
    let mut bands = vec![Band {
        title: (!prefixed.is_empty()).then(|| band_title("Shortcuts", None, cx)),
        groups: direct_groups(keymap, popups, here),
    }];
    if !prefixed.is_empty() {
        bands.push(Band {
            title: Some(band_title(
                "Prefix keys",
                Some(format!(
                    "tmux style: press {prefix}, release it, then a key"
                )),
                cx,
            )),
            groups: prefixed,
        });
    }
    bands.retain(|band| !band.groups.is_empty());
    card_of(here.heading("Keys"), bands, n, scroll, cx)
}

/// A band's title, and a muted note after it if it has one.
fn band_title(text: &'static str, note: Option<String>, cx: &gpui::App) -> Div {
    div()
        .flex()
        .items_center()
        .gap(style::r(8.))
        .child(
            div()
                .text_color(style::text())
                .font_weight(FontWeight::MEDIUM)
                .child(text),
        )
        .children(note.map(|note| {
            div()
                .min_w_0()
                .ty_beside(style::ty::CAPTION, CARD, cx)
                .text_color(style::muted())
                .child(note)
        }))
}

/// What the dimmed lines' keys need, as the card's foot says it: "Dimmed
/// keys do nothing here: they need a second pane or a second window."
fn dim_note(needs: &[Needs]) -> Option<String> {
    let mut words: Vec<&str> = Vec::new();
    for (need, word) in [
        (Needs::Panes, "a second pane"),
        (Needs::Windows, "a second window"),
        (Needs::Closes, "a pane to close"),
    ] {
        if needs.contains(&need) {
            words.push(word);
        }
    }
    if needs.contains(&Needs::Zoom) && !needs.contains(&Needs::Panes) {
        words.push("a second pane or an open panel");
    }
    let list = match words.as_slice() {
        [] => return None,
        [one] => (*one).to_owned(),
        [rest @ .., last] => format!("{} or {last}", rest.join(", ")),
    };
    Some(format!("Dimmed keys do nothing here: they need {list}."))
}

fn card_of(
    heading: String,
    bands: Vec<Band>,
    n: usize,
    scroll: &ScrollHandle,
    cx: &gpui::App,
) -> Div {
    let needs: Vec<Needs> = (bands.iter())
        .flat_map(|band| &band.groups)
        .flat_map(|(_, lines)| lines)
        .filter_map(|line| line.dim)
        .collect();
    let note = dim_note(&needs);
    let bands = bands.into_iter().enumerate().map(|(i, band)| {
        let heights: Vec<usize> = (band.groups.iter())
            .map(|(_, lines)| {
                1 + lines
                    .iter()
                    .map(|l| 1 + usize::from(!l.also.is_empty()))
                    .sum::<usize>()
            })
            .collect();
        let ranges = columns(&heights, n);
        let mut groups = band.groups.into_iter();
        let cols = (0..n.max(1)).map(|c| {
            let take = ranges.get(c).map_or(0, ExactSizeIterator::len);
            div().flex_1().min_w_0().flex().flex_col().children(
                groups
                    .by_ref()
                    .take(take)
                    .map(|(name, lines)| group(name, lines, cx)),
            )
        });
        div()
            .flex()
            .flex_col()
            .gap(style::r(8.))
            .when(i > 0, |d| {
                d.mt(style::r(6.))
                    .pt(style::r(12.))
                    .border_t_1()
                    .border_color(style::border())
            })
            .children(band.title)
            .child(div().flex().gap(style::r(COLUMN_GAP)).children(cols))
    });
    div()
        .flex()
        .flex_col()
        .gap(style::r(8.))
        .pt(style::r(10.))
        .px(style::r(CARD_PAD))
        .pb(style::r(10.))
        .bg(style::panel())
        .border_1()
        .border_color(style::edge())
        .rounded(style::radius::R10)
        .overflow_hidden()
        .shadow(crate::style::modal_shadow())
        .text_color(style::text2())
        .ty(CARD)
        .child(
            div()
                .flex_none()
                .flex()
                .items_center()
                .gap(style::r(12.))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_color(style::text())
                        .font_weight(FontWeight::MEDIUM)
                        .child(heading),
                )
                .child(
                    div()
                        .flex_none()
                        .flex()
                        .items_center()
                        .gap(style::r(5.))
                        .ty(style::ty::CAPTION)
                        .text_color(style::muted())
                        .child(card_kbd("esc".into()))
                        .child("close"),
                ),
        )
        .child(
            div()
                .id("prefix-card-keys")
                .min_h_0()
                .overflow_y_scroll()
                .track_scroll(scroll)
                .flex()
                .flex_col()
                .children(bands)
                .child(chasm_ui::scroll_edges::scroll_edges("prefix-edges", scroll)),
        )
        .children(note.map(|note| {
            div()
                .flex_none()
                .ty(style::ty::CAPTION)
                .text_color(style::muted())
                .child(note)
        }))
}

/// A group: its name, then its lines.
fn group(name: &str, lines: Vec<Line>, cx: &gpui::App) -> Div {
    div()
        .pb(style::r(10.))
        .flex()
        .flex_col()
        .child(
            div()
                .pt(style::r(2.))
                .pb(style::r(3.))
                .text_color(style::faint())
                .ty(style::ty::MICRO)
                .font_weight(FontWeight::SEMIBOLD)
                .child(name.to_uppercase()),
        )
        .children(lines.into_iter().map(|line| line_view(line, cx)))
}

/// A line: what it does, wrapping, with any more keys for it under that,
/// and its keycaps at the right. A dimmed line's keys do nothing here.
fn line_view(line: Line, cx: &gpui::App) -> Div {
    // Tops aligned, so a text that wraps keeps its arguments on its first
    // line: they take its line height to share its baseline.
    let args = line.args.map(|args| {
        div()
            .min_w_0()
            .ty_beside(style::ty::CAPTION.mono(), CARD, cx)
            .line_height(CARD.line)
            .text_color(style::muted())
            .child(args)
    });
    let also = (!line.also.is_empty()).then(|| {
        let keys: Vec<&str> = line.also.iter().map(|k| &**k).collect();
        div()
            .ty(style::ty::CAPTION)
            .text_color(style::faint())
            .child(format!("also {}", keys.join("  ")))
    });
    div()
        .min_h(style::r(LINE))
        .py(style::r(2.))
        .flex()
        .items_start()
        .gap(style::r(12.))
        .when(line.dim.is_some(), |d| d.opacity(0.4))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .items_start()
                        .gap_x(style::r(5.))
                        .child(div().min_w_0().child(line.text))
                        .children(args),
                )
                .children(also),
        )
        .child(
            div()
                .flex_none()
                .flex()
                .when(
                    cfg!(not(target_os = "macos")) && line.keys.iter().any(|k| k.len() > 8),
                    |d| d.flex_col(),
                )
                .gap(style::r(3.))
                .children(line.keys.into_iter().map(card_kbd)),
        )
}

/// A line of the card is at least this tall.
const LINE: f32 = 22.;

/// The text role of the card's lines.
const CARD: style::ty::Type = style::ty::LABEL;

fn card_kbd(label: SharedString) -> Div {
    div()
        .min_w(style::r(18.))
        .h(style::r(18.))
        .px(style::r(5.))
        .flex()
        .items_center()
        .justify_center()
        .rounded(style::radius::R4)
        .bg(style::wash())
        .text_color(style::text())
        .ty(style::ty::CAPTION)
        .children(steps(&label))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ks(s: &'static str) -> Keystroke {
        Keystroke::parse(s).unwrap()
    }

    /// A key as macOS reports it: shifted symbols lose their shift, a
    /// shifted letter keeps it, a Ctrl chord types nothing.
    fn typed(key: &str, modifiers: Modifiers, key_char: Option<&str>) -> Keystroke {
        Keystroke {
            modifiers,
            key: key.into(),
            key_char: key_char.map(Into::into),
        }
    }

    const fn split(agent: bool, axis: Axis) -> Cmd {
        Cmd::Split { agent, axis }
    }

    /// The keymap and popups of a config file.
    fn configured(yaml: &str) -> (Keymap, BTreeMap<String, chasm_config::Popup>) {
        let parsed = chasm_config::parse(yaml, "", std::path::Path::new("/"));
        let config = parsed.config.unwrap();
        let interaction = chasm_protocol::Interaction {
            keys: config.keys,
            scripts: config.scripts,
            popups: config.popups,
            popup_sizes: config.popup_sizes,
            ..Default::default()
        };
        (Keymap::new(&interaction), interaction.popups)
    }

    fn line<'a>(groups: &'a [(&str, Vec<Line>)], text: &str) -> &'a Line {
        (groups.iter().flat_map(|(_, lines)| lines))
            .find(|l| l.text == text)
            .unwrap_or_else(|| panic!("no line {text:?}"))
    }

    /// A line's keys, those beside its text, then those under it.
    fn keys(line: &Line) -> Vec<&str> {
        line.keys.iter().chain(&line.also).map(|k| &**k).collect()
    }

    const SPLIT: Here = Here {
        title: None,
        panes: 2,
        window: Some((1, 3)),
        closes: true,
        zooms: true,
    };

    #[test]
    fn a_rebound_row_shows_the_keys_now_bound() {
        let (keymap, popups) = configured(
            "keys:\n  prefix:\n    '|': split-right\n    v: none\n    '%': none\n    y: choose-window\n    p: none\n  direct:\n    cmd-b: none\n    ctrl-shift-b: none\n    cmd-e: toggle-changes\n",
        );
        let groups = groups(&keymap, &popups, &SPLIT);
        // Its commands lost their grouping: the keys bound now, in order,
        // two beside the text.
        let split = line(&groups, "split right / down");
        assert_eq!(keys(split), ["|", "s", "\""]);
        assert_eq!(split.also, ["\""]);
        assert_eq!(keys(line(&groups, "choose a window…")), ["w", "y"]);
        // Untouched rows keep their own grouping.
        assert_eq!(
            keys(line(&groups, "agent split right / down")),
            ["a v", "a s"]
        );
        // A row left without keys goes, and a group left without rows.
        assert!(groups.iter().all(|(name, _)| *name != "Popups"));

        for (_, rows) in DIRECT_GROUPS {
            for name in rows.iter().flat_map(|row| row.commands) {
                assert!(Cmd::from_name(name).is_some(), "{name}");
            }
        }
        let direct = direct_groups(&keymap, &popups, &SPLIT);
        assert_eq!(
            keys(line(&direct, "show changes")),
            [chasm_editor::by_platform!("⌘E", "Super+E")]
        );
    }

    #[test]
    fn question_mark_opens_the_card_and_keeps_the_prefix_armed() {
        let keymap = Keymap::default();
        let slash = typed("/", Modifiers::none(), Some("/"));
        let question = typed("/", Modifiers::shift(), Some("?"));
        assert!(asks_for_card(&keymap, &question));
        assert!(!asks_for_card(&keymap, &slash), "/ is left free");
        assert!(!asks_for_card(&keymap, &ks("x")));
        assert_eq!(card_key(&keymap), Some("?"));
        // A binding wins, and the strip offers no key for the card.
        let (keymap, _) = configured("keys:\n  prefix:\n    '?': toggle-zoom\n");
        assert!(!asks_for_card(&keymap, &question));
        assert_eq!(card_key(&keymap), None);

        let mut prefix = Prefix::new(gpui::TestAppContext::single().update(|cx| cx.focus_handle()));
        prefix.show_card();
        assert!(!prefix.card_open(), "only an armed prefix shows it");
        prefix.arm(None);
        prefix.show_card();
        assert!(prefix.is_armed() && prefix.card_open());
        // A sequence's first key closes it.
        prefix.lead(Leader {
            key: "a".into(),
            sticky: false,
        });
        assert!(!prefix.card_open() && prefix.leader().is_some());
        prefix.disarm();
        assert!(!prefix.card_open() && prefix.leader().is_none());
        prefix.arm(None);
        assert!(!prefix.card_open(), "arming again starts without it");
        prefix.lead(Leader {
            key: "r".into(),
            sticky: true,
        });
        prefix.arm(None);
        assert!(prefix.leader().is_none(), "nor waits after a key");
    }

    #[test]
    fn a_held_key_ends_when_its_modifiers_change() {
        let shift = Modifiers::shift();
        let none = Modifiers::default();
        // Shift+1 arrives as `!`; with Shift let go of first, `1` comes up.
        assert!(Held::new("!", shift).ended_by(none));
        // ⌘K's release never comes; letting go of ⌘ ends it.
        assert!(Held::new("k", Modifiers::command()).ended_by(none));
        assert!(Held::new("π", Modifiers::alt()).ended_by(none));
        // Control is no part of a key's name.
        assert!(!Held::new("p", none).ended_by(Modifiers::control()));
        assert!(!Held::new("!", shift).ended_by(shift));
    }

    #[test]
    fn other_keys_run_nothing() {
        for key in [
            "shift-p",
            "escape",
            "0",
            "shift-tab",
            "shift-c",
            "shift-x",
            "cmd-c",
            "ctrl-c",
            "alt-h",
            "enter",
        ] {
            assert_eq!(Keymap::default().step(None, &ks(key)), Step::None, "{key}");
        }
        // A symbol typed with a modifier on another layout matches by what it
        // types.
        let shift = Modifiers::shift();
        for (key, cmd) in [
            (typed("4", shift, Some("$")), Cmd::RenameSession),
            (typed("5", shift, Some("%")), split(false, Axis::LeftRight)),
            (
                typed("]", shift, Some("}")),
                Cmd::SwapCycle { forward: true },
            ),
        ] {
            let step = Keymap::default().step(None, &key);
            assert_eq!(step, Step::Run(cmd), "{key:?}");
        }
    }
}
